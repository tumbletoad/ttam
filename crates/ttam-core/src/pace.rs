//! What the passes of the last hour read of each limit, so that a view can
//! say how fast one fills now and not only since its window began.

use crate::{
    model::{AccountUsage, EarlierShare, UsageWindow},
    sign_in::Generation,
};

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
    /// Oldest first, also those that were shown later than a newer one.
    readings: Vec<Reading>,
}

#[derive(Clone, Copy)]
struct Reading {
    share: EarlierShare,
    /// Its window began then or later.
    began_ms: u64,
    /// Its window ends then or sooner.
    ends_ms: u64,
}

impl Paces {
    /// Take the readings `rows` show at `at_ms`, and set beside each the
    /// oldest one of the same window that is old enough.
    pub(crate) fn record(&mut self, rows: &mut [AccountUsage], at_ms: u64) {
        let oldest_ms = at_ms.saturating_sub(KEPT_MS);
        self.0.retain_mut(|limit| {
            // The last one stays for as long as the end of its window
            // matters: the next one may not say when that is.
            let old = limit.readings.partition_point(|r| r.at() < oldest_ms);
            let old = old.min(limit.readings.len() - 1);
            limit.readings.drain(..old);
            let first = limit.readings[0];
            first.at() >= oldest_ms || (oldest_ms..u64::MAX).contains(&first.ends_ms)
        });
        for row in rows {
            let Some(sign_in) = row.sign_in.filter(|s| s.is_one_account()) else {
                continue;
            };
            let read = row.windows.iter_mut();
            for window in read.filter(|w| w.observed_at_ms <= at_ms) {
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
                self.0[index].take(window);
                window.earlier = self.0[index].before(window, oldest_ms);
            }
        }
    }
}

impl Reading {
    fn at(&self) -> u64 {
        self.share.observed_at_ms
    }

    /// Whether `other` says the same, but for its time.
    fn repeats(&self, other: &Self) -> bool {
        let said = |r: &Self| (r.share.used_percent, r.began_ms, r.ends_ms);
        said(self) == said(other)
    }
}

impl Limit {
    /// Put the reading of `window` in its place, with what it and the one
    /// before it say of when its window began and ends.
    fn take(&mut self, window: &UsageWindow) {
        let at = window.observed_at_ms;
        let share = EarlierShare {
            used_percent: window.used_percent,
            observed_at_ms: at,
        };
        if self.readings.iter().any(|r| r.share == share) {
            return;
        }
        let length = window.window_minutes.map(|m| m.saturating_mul(MINUTE_MS));
        let began = window.resets_at_ms.zip(length);
        let began = began.map_or(0, |(reset, length)| reset.saturating_sub(length));
        let mut reading = Reading {
            share,
            began_ms: began.min(at),
            ends_ms: window.ends_by_ms().unwrap_or(u64::MAX),
        };
        let index = self.readings.partition_point(|r| r.at() <= at);
        let before = self.readings[..index].last();
        if let Some(before) = before.filter(|before| before.ends_ms > at) {
            if window.resets_at_ms.is_none() {
                reading.ends_ms = reading.ends_ms.min(before.ends_ms);
            } else if reading.ends_ms > before.ends_ms.saturating_add(MINUTE_MS) {
                // A later end is of a later window. Two sources can differ
                // by some seconds in the end of one.
                reading.began_ms = reading.began_ms.max(before.at() + 1);
            }
        }
        self.readings.insert(index, reading);
        // A status line can write the same every few seconds: of what is
        // said again within a minute the first and the last reading stay.
        if let [.., first, again, last] = &self.readings[..]
            && again.at() < first.at() + MINUTE_MS
            && again.repeats(first)
            && again.repeats(last)
        {
            self.readings.remove(self.readings.len() - 2);
        }
    }

    /// The oldest reading since `oldest_ms` of the same window as `window`,
    /// if it is old enough. Going back from that reading, the first of
    /// another window is one from before a later one's window began, one
    /// whose window has ended since, or one with a point or more used than a
    /// later one. Less than a point is no reset: two sources round one share
    /// differently.
    fn before(&self, window: &UsageWindow, oldest_ms: u64) -> Option<EarlierShare> {
        let at = window.observed_at_ms;
        let (mut began, mut least) = (oldest_ms, window.used_percent);
        let back = self.readings.iter().rev().skip_while(|r| r.at() > at);
        let same_window = back.take_while(|r| {
            let same = r.at() >= began && r.ends_ms > at && r.share.used_percent < least + 1.0;
            began = began.max(r.began_ms);
            least = least.min(r.share.used_percent);
            same
        });
        let first = same_window.last()?;
        (first.at() + APART_MS <= at).then_some(first.share)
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
    fn no_reset_lies_between_a_reading_and_the_one_beside_it() {
        // Each reading's share, second, reset and length in minutes, in the
        // order they are shown, and what is set beside the last.
        type Read = (f64, u64, Option<u64>, Option<u64>);
        let beside_last = |readings: &[Read]| {
            let (mut paces, mut latest, mut last) = (Paces::default(), 0, None);
            for &(used, second, resets, window_minutes) in readings {
                let window = UsageWindow {
                    resets_at_ms: resets.map(|minute| NOW + minute * MINUTE_MS),
                    window_minutes,
                    observed_at_ms: NOW + second * 1000,
                    ..five(used, 0)
                };
                latest = latest.max(window.observed_at_ms);
                let mut rows = [row(Some(1), vec![window])];
                paces.record(&mut rows, latest);
                last = rows[0].windows[0]
                    .earlier
                    .map(|earlier| earlier.used_percent);
            }
            last
        };
        const M: u64 = 60;
        let (r, l) = (Some(170), Some(300));
        for (readings, expected) in [
            // A slow fall is one all the same: each step lies within the
            // point that rounding explains, and the first reading not.
            (
                &[(31.0, 0, r, l), (30.3, 10 * M, r, l), (30.1, 30 * M, r, l)][..],
                Some(31.0),
            ),
            (
                &[(31.0, 0, r, l), (30.3, 10 * M, r, l), (29.7, 30 * M, r, l)],
                Some(30.3),
            ),
            // A peak of seconds.
            (
                &[
                    (10.0, 0, r, l),
                    (39.0, 1200, r, l),
                    (39.5, 1220, r, l),
                    (39.0, 1240, r, l),
                ],
                Some(10.0),
            ),
            (
                &[
                    (10.0, 0, r, l),
                    (39.0, 1200, r, l),
                    (41.0, 1220, r, l),
                    (39.0, 1240, r, l),
                ],
                None,
            ),
            // A record that is shown after a newer one.
            (
                &[(60.0, 0, r, l), (90.0, 40 * M, r, l), (70.0, 25 * M, r, l)],
                Some(60.0),
            ),
            (
                &[(60.0, 0, r, l), (90.0, 40 * M, r, l), (12.0, 25 * M, r, l)],
                None,
            ),
            (
                &[
                    (10.0, 0, r, l),
                    (39.0, 1200, r, l),
                    (50.0, 1100, r, l),
                    (40.0, 1300, r, l),
                ],
                None,
            ),
            // The end a reading names, also for the next one that names none.
            (
                &[(2.0, 0, Some(36), None), (6.0, 35 * M, None, None)],
                Some(2.0),
            ),
            (&[(2.0, 0, Some(35), None), (6.0, 35 * M, None, None)], None),
            (
                &[(2.0, 0, Some(10), None), (6.0, 35 * M, Some(280), None)],
                None,
            ),
            (
                &[
                    (2.0, 0, Some(10), None),
                    (3.0, 5 * M, None, None),
                    (6.0, 35 * M, None, None),
                ],
                None,
            ),
            (
                &[
                    (2.0, 0, Some(70), None),
                    (3.0, 65 * M, None, None),
                    (6.0, 85 * M, None, None),
                ],
                None,
            ),
            // Its length says when it has ended at the latest.
            (
                &[(2.0, 0, None, Some(36)), (6.0, 35 * M, None, Some(36))],
                Some(2.0),
            ),
            (
                &[(2.0, 0, None, Some(35)), (6.0, 35 * M, None, Some(35))],
                None,
            ),
            // The start that one between them tells, and a later end.
            (
                &[
                    (10.0, 0, None, l),
                    (30.0, 20 * M, Some(300), l),
                    (40.0, 25 * M, None, l),
                ],
                Some(10.0),
            ),
            (
                &[
                    (10.0, 0, None, l),
                    (30.0, 20 * M, Some(310), l),
                    (40.0, 25 * M, None, l),
                ],
                None,
            ),
            (&[(10.0, 0, r, None), (30.0, 20 * M, r, None)], Some(10.0)),
            (&[(10.0, 0, r, None), (30.0, 20 * M, Some(190), None)], None),
        ] {
            assert_eq!(beside_last(readings), expected, "{readings:?}");
        }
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
    fn a_busy_status_line_leaves_a_reading_a_minute_and_each_change() {
        let mut paces = Paces::default();
        for second in 0..2 * 60 * 60 {
            let at = NOW + second * 1000;
            let mut window = five((second / 300) as f64, 0);
            window.observed_at_ms = at;
            paces.record(&mut [row(Some(1), vec![window])], at);
        }
        let readings = &paces.0[0].readings;
        assert!((55..=90).contains(&readings.len()), "{}", readings.len());
        assert_eq!(readings.last().unwrap().share.used_percent, 23.0);
        // An account that is gone is forgotten.
        paces.record(&mut [], NOW + 6 * KEPT_MS);
        assert!(paces.0.is_empty());
    }
}
