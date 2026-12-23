//! What the passes of the last hour read of each limit, so that a view can
//! say how fast one fills now and not only since its window began.

use crate::{
    model::{AccountUsage, EarlierShare, SHARE_ERROR, UsageWindow},
    sign_in::Generation,
};
use std::ops::Range;

const MINUTE_MS: u64 = 60_000;
/// How old a reading set beside a newer one can be.
const KEPT_MS: u64 = 60 * MINUTE_MS;
/// How much older than the newer one it is at least. Most providers give
/// whole percents, and over less time a single one would make the rate.
const APART_MS: u64 = 15 * MINUTE_MS;

/// The readings of the last hour of every limit, for the sign-ins that name
/// their account: of another one the next reading may be another account's.
#[derive(Default)]
pub(crate) struct Paces(Vec<Limit>);

struct Limit {
    home_id: String,
    sign_in: Generation,
    /// Its first reading, which says what limit it is.
    window: UsageWindow,
    /// One for each moment, oldest first. An older record can be shown after
    /// a newer one, and what is shown last of a moment corrects the rest.
    readings: Vec<Reading>,
}

struct Reading {
    at_ms: u64,
    used_percent: f64,
    window_minutes: Option<u64>,
    /// The window it names: from the reset less the length, or from 0 where
    /// it names no length, to the reset. Without a reset it is empty.
    window: Range<u64>,
}

impl Paces {
    /// Take the readings `rows` show at `at_ms`, and set beside each the
    /// oldest one of the same window that is old enough.
    pub(crate) fn record(&mut self, rows: &mut [AccountUsage], at_ms: u64) {
        let kept = at_ms.saturating_sub(KEPT_MS)..=at_ms;
        self.0.retain_mut(|limit| {
            limit.readings.retain(|r| kept.contains(&r.at_ms));
            !limit.readings.is_empty()
        });
        for row in rows {
            let Some(sign_in) = row.sign_in.filter(|s| s.is_one_account()) else {
                continue;
            };
            let current = row.windows.iter_mut();
            for window in current.filter(|w| kept.contains(&w.observed_at_ms)) {
                let index = self.0.iter().position(|limit| {
                    limit.sign_in == sign_in
                        && limit.home_id == row.home_id
                        && limit.window.same_limit(window)
                });
                let index = index.unwrap_or_else(|| {
                    self.0.push(Limit {
                        home_id: row.home_id.clone(),
                        sign_in,
                        window: window.clone(),
                        readings: Vec::new(),
                    });
                    self.0.len() - 1
                });
                window.earlier = self.0[index].take(window);
            }
        }
    }
}

impl Limit {
    /// Keep the reading in `window`, and give the oldest one of the same
    /// window, if it is old enough. Going back from the one given, a reading
    /// is of the same window while each names that length and that reset, lies
    /// both in the window it names and in the one given, and none has a point
    /// or more used than a later one, since a provider can reset the usage
    /// within a window. Two sources can differ by some seconds in the reset,
    /// and by less than a point in the share, which they round.
    fn take(&mut self, window: &UsageWindow) -> Option<EarlierShare> {
        let at = window.observed_at_ms;
        let reset = window.resets_at_ms.unwrap_or(0);
        let length = window.window_minutes.map(|m| m.saturating_mul(MINUTE_MS));
        let named = reset.saturating_sub(length.unwrap_or(u64::MAX))..reset;
        let reading = Reading {
            at_ms: at,
            used_percent: window.used_percent,
            window_minutes: window.window_minutes,
            window: named.clone(),
        };
        let index = self.readings.partition_point(|r| r.at_ms < at);
        match self.readings.get_mut(index) {
            Some(known) if known.at_ms == at => *known = reading,
            _ => self.readings.insert(index, reading),
        }
        let mut least = window.used_percent;
        let back = self.readings[..=index].iter().rev();
        let same_window = back.take_while(|r| {
            let same = r.window_minutes == window.window_minutes
                && r.window.end.abs_diff(named.end) <= MINUTE_MS
                && r.window.contains(&r.at_ms)
                && named.contains(&r.at_ms)
                && r.used_percent < least + 1.0 - SHARE_ERROR;
            least = least.min(r.used_percent);
            same
        });
        let first = same_window.last()?;
        (first.at_ms + APART_MS <= at).then_some(EarlierShare {
            used_percent: first.used_percent,
            observed_at_ms: first.at_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Provider, WindowKind};

    const NOW: u64 = 1_800_000_000_000;

    /// A five-hour limit read at `minute`, with `used` percent of it used
    /// and its reset at minute 280.
    fn five(used: f64, minute: u64) -> UsageWindow {
        let at = |minute| NOW + minute * MINUTE_MS;
        crate::demo::window(None, used, 300, Some(at(280)), at(minute))
    }

    fn row(sign_in: Option<u64>, windows: Vec<UsageWindow>) -> AccountUsage {
        let mut row = crate::demo::snapshot().account_usage.remove(0);
        row.sign_in = sign_in.map(Generation::synthetic);
        row.windows = windows;
        row
    }

    /// What a pass at `minute` sets beside `window`, as percent and minute.
    fn beside(
        paces: &mut Paces,
        sign_in: u64,
        window: UsageWindow,
        minute: u64,
    ) -> Option<(f64, u64)> {
        let mut rows = [row(Some(sign_in), vec![window])];
        paces.record(&mut rows, NOW + minute * MINUTE_MS);
        let earlier = rows[0].windows[0].earlier?;
        let minute = (earlier.observed_at_ms - NOW) / MINUTE_MS;
        Some((earlier.used_percent, minute))
    }

    #[test]
    fn a_reading_has_the_oldest_of_the_last_hour_beside_it() {
        let mut paces = Paces::default();
        let mut pass = |used, read, at| beside(&mut paces, 1, five(used, read), at);
        assert_eq!(pass(10.0, 0, 0), None);
        assert_eq!(pass(12.0, 14, 14), None);
        assert_eq!(pass(20.0, 15, 15), Some((10.0, 0)));
        // Shown again by later passes, until the earlier one is too old.
        assert_eq!(pass(20.0, 15, 60), Some((10.0, 0)));
        assert_eq!(pass(20.0, 15, 61), None);
        assert_eq!(pass(30.0, 62, 62), Some((12.0, 14)));
        assert_eq!(pass(30.0, 70, 70), Some((12.0, 14)));
        // An older record shown again takes nothing back.
        assert_eq!(pass(20.0, 15, 70), None);
        assert_eq!(pass(31.0, 71, 71), Some((12.0, 14)));
    }

    #[test]
    fn a_reading_and_the_one_beside_it_are_of_one_window() {
        // The share, second, reset and length of the readings, and what is
        // set beside the last.
        type Read = (f64, u64, Option<u64>, Option<u64>);
        let beside_last = |shown: &[&Read]| {
            let mut paces = Paces::default();
            let latest = shown.iter().map(|read| read.1).max().unwrap();
            let show = |&&(used, second, resets, window_minutes): &&Read| {
                let window = UsageWindow {
                    resets_at_ms: resets.map(|second| NOW + second * 1000),
                    window_minutes,
                    observed_at_ms: NOW + second * 1000,
                    ..five(used, 0)
                };
                let mut rows = [row(Some(1), vec![window])];
                paces.record(&mut rows, NOW + latest * 1000);
                rows[0].windows[0].earlier.map(|e| e.used_percent)
            };
            shown.iter().map(show).last().unwrap()
        };
        const M: u64 = 60;
        let left = |share: f64| (1.0 - share) * 100.0;
        let (r, l) = (Some(170 * M), Some(300));
        for (readings, expected) in [
            // Two sources differ a little in the reset.
            (
                [
                    (10.0, 0, r, l),
                    (30.0, 20 * M, Some(171 * M), l),
                    (40.0, 25 * M, r, l),
                ],
                Some(10.0),
            ),
            (
                [
                    (10.0, 0, r, l),
                    (30.0, 20 * M, Some(172 * M), l),
                    (40.0, 25 * M, r, l),
                ],
                None,
            ),
            // The next window, in the last reading or before it.
            (
                [
                    (10.0, 0, r, l),
                    (30.0, 20 * M, r, l),
                    (40.0, 25 * M, Some(310 * M), l),
                ],
                None,
            ),
            // Without a reset nothing says that it is one window.
            (
                [
                    (10.0, 0, None, l),
                    (30.0, 20 * M, r, l),
                    (40.0, 25 * M, r, l),
                ],
                None,
            ),
            (
                [
                    (10.0, 0, r, l),
                    (30.0, 20 * M, None, l),
                    (40.0, 25 * M, r, l),
                ],
                None,
            ),
            (
                [
                    (10.0, 0, r, l),
                    (30.0, 20 * M, r, l),
                    (40.0, 25 * M, None, l),
                ],
                None,
            ),
            // The length that one names and the others not.
            (
                [
                    (10.0, 0, r, None),
                    (30.0, 20 * M, r, None),
                    (40.0, 25 * M, r, None),
                ],
                Some(10.0),
            ),
            (
                [
                    (10.0, 0, r, None),
                    (30.0, 20 * M, r, l),
                    (40.0, 25 * M, r, None),
                ],
                None,
            ),
            (
                [
                    (10.0, 0, r, Some(299)),
                    (30.0, 20 * M, r, l),
                    (40.0, 25 * M, r, l),
                ],
                None,
            ),
            // Before the window it names, or after it.
            (
                [
                    (10.0, 0, r, Some(160)),
                    (30.0, 9 * M, r, Some(160)),
                    (40.0, 25 * M, r, Some(160)),
                ],
                None,
            ),
            (
                [
                    (10.0, 0, r, Some(160)),
                    (30.0, 10 * M, r, Some(160)),
                    (40.0, 25 * M, r, Some(160)),
                ],
                Some(30.0),
            ),
            // Before its own window and in the one of the last reading.
            (
                [
                    (10.0, 9 * M + 30, Some(170 * M), Some(160)),
                    (30.0, 10 * M, Some(169 * M), Some(160)),
                    (40.0, 25 * M, Some(169 * M), Some(160)),
                ],
                Some(30.0),
            ),
            (
                [
                    (10.0, 0, Some(9 * M), l),
                    (30.0, 9 * M, Some(9 * M), l),
                    (40.0, 25 * M, Some(9 * M), l),
                ],
                None,
            ),
            // A slow fall is one all the same: each step lies within the
            // point that rounding explains, and the first reading not.
            (
                [(31.0, 0, r, l), (30.3, 10 * M, r, l), (30.1, 30 * M, r, l)],
                Some(31.0),
            ),
            (
                [(31.0, 0, r, l), (30.3, 10 * M, r, l), (29.7, 30 * M, r, l)],
                Some(30.3),
            ),
            // A fall of just a point, and of just less, from the shares left
            // that a provider gives.
            (
                [
                    (left(0.9), 0, r, l),
                    (left(0.34), 15 * M, r, l),
                    (left(0.35), 30 * M, r, l),
                ],
                None,
            ),
            (
                [
                    (left(0.9), 0, r, l),
                    (left(0.34), 15 * M, r, l),
                    (left(0.3499), 30 * M, r, l),
                ],
                Some(left(0.9)),
            ),
            // A peak of seconds.
            (
                [(10.0, 0, r, l), (39.5, 1220, r, l), (39.0, 1240, r, l)],
                Some(10.0),
            ),
            (
                [(10.0, 0, r, l), (41.0, 1220, r, l), (39.0, 1240, r, l)],
                None,
            ),
        ] {
            let [a, b, last] = &readings;
            // A record can be shown after a newer one, and again.
            for shown in [
                &[a, b, last][..],
                &[b, a, last],
                &[last, b, a, last],
                &[last, a, b, last],
            ] {
                assert_eq!(beside_last(shown), expected, "{readings:?}");
            }
        }
        // What is shown last of one moment counts.
        let (first, right, last) = ((10.0, 0, None, l), (39.0, 0, r, l), (40.0, 20 * M, r, l));
        assert_eq!(beside_last(&[&first, &right, &last]), Some(39.0));
        assert_eq!(beside_last(&[&right, &first, &last]), None);
        assert_eq!(
            beside_last(&[&right, &(40.0, 20 * M, None, l), &last]),
            Some(39.0)
        );
    }

    #[test]
    fn a_reading_of_another_window_account_or_limit_is_not_set_beside_it() {
        let start = || {
            let mut paces = Paces::default();
            beside(&mut paces, 1, five(40.0, 0), 0);
            paces
        };
        assert_eq!(beside(&mut start(), 1, five(39.5, 30), 30), Some((40.0, 0)));
        // The usage was reset within the window.
        assert_eq!(beside(&mut start(), 1, five(39.0, 30), 30), None);
        // The window began after the earlier reading.
        let mut next = five(45.0, 30);
        next.resets_at_ms = Some(NOW + 301 * MINUTE_MS);
        assert_eq!(beside(&mut start(), 1, next, 30), None);
        assert_eq!(beside(&mut start(), 2, five(45.0, 30), 30), None);
        for (scope, kind) in [
            (Some("Fable"), WindowKind::Session),
            (None, WindowKind::Weekly),
        ] {
            let other = UsageWindow {
                scope: scope.map(str::to_owned),
                kind,
                ..five(45.0, 30)
            };
            assert_eq!(beside(&mut start(), 1, other, 30), None);
        }
        // An account that is not known has none.
        let mut paces = Paces::default();
        for minute in [0, 30] {
            let mut rows = [row(None, vec![five(40.0, minute)])];
            paces.record(&mut rows, NOW + minute * MINUTE_MS);
            assert_eq!(rows[0].windows[0].earlier, None);
        }
        assert!(paces.0.is_empty());
        // Homes of one provider keep their own.
        let mut other = row(Some(1), vec![five(45.0, 30)]);
        other.provider = Provider::Codex;
        other.home_id = "codex-0000000000000001".into();
        let mut rows = [other];
        start().record(&mut rows, NOW + 30 * MINUTE_MS);
        assert_eq!(rows[0].windows[0].earlier, None);
    }

    #[test]
    fn readings_are_kept_for_an_hour() {
        let mut paces = Paces::default();
        for minute in 0..180 {
            beside(&mut paces, 1, five((minute / 3) as f64, minute), minute);
        }
        assert_eq!(paces.0[0].readings.len(), 61);
        // An account that is gone is forgotten.
        paces.record(&mut [], NOW + 240 * MINUTE_MS);
        assert!(paces.0.is_empty());
    }
}
