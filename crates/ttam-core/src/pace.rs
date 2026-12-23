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
    /// Oldest first.
    readings: Vec<Reading>,
}

struct Reading {
    share: EarlierShare,
    /// When its window ends, as far as it or the reading before it says.
    ends_at_ms: Option<u64>,
}

impl Paces {
    /// Take the readings `rows` show at `at_ms`, and set beside each the
    /// oldest one of the same window that is old enough.
    pub(crate) fn record(&mut self, rows: &mut [AccountUsage], at_ms: u64) {
        let kept = |observed_at_ms: u64| {
            at_ms
                .checked_sub(observed_at_ms)
                .is_some_and(|age| age <= KEPT_MS)
        };
        self.0.retain_mut(|limit| {
            limit.readings.retain(|r| kept(r.share.observed_at_ms));
            !limit.readings.is_empty()
        });
        for row in rows {
            let Some(sign_in) = row.sign_in.filter(|s| s.is_one_account()) else {
                continue;
            };
            let current = row.windows.iter_mut();
            for window in current.filter(|w| kept(w.observed_at_ms)) {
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
                window.earlier = self.0[index].before(window);
            }
        }
    }
}

impl Limit {
    fn take(&mut self, window: &UsageWindow) {
        let at = window.observed_at_ms;
        let last = self.readings.last();
        if last.is_some_and(|last| at <= last.share.observed_at_ms) {
            return;
        }
        // Before that end it is still the same window.
        let known = last.and_then(|last| last.ends_at_ms.filter(|&end| end > at));
        // A status line can write every few seconds: one reading a minute
        // is kept, and the latest.
        if let [.., before, last] = &self.readings[..]
            && last.share.observed_at_ms < before.share.observed_at_ms + MINUTE_MS
        {
            self.readings.pop();
        }
        self.readings.push(Reading {
            share: EarlierShare {
                used_percent: window.used_percent,
                observed_at_ms: at,
            },
            ends_at_ms: window.resets_at_ms.or(known),
        });
    }

    /// The oldest reading with no reset between it and `window`. Going back
    /// from that, a reset shows in the first reading that is from before the
    /// window began, is of a window that has ended, or has a point or more
    /// used than a later one. Less than a point is none: two sources round
    /// one share differently.
    fn before(&self, window: &UsageWindow) -> Option<EarlierShare> {
        let at = window.observed_at_ms;
        let length = window.window_minutes.map(|m| m.saturating_mul(MINUTE_MS));
        let began = window.resets_at_ms.zip(length);
        let began = began.map_or(0, |(reset, length)| reset.saturating_sub(length));
        let mut least = window.used_percent;
        let earlier = self.readings.iter().rev();
        earlier
            .skip_while(|r| r.share.observed_at_ms >= at)
            .take_while(|r| {
                let used = r.share.used_percent;
                let reset = r.share.observed_at_ms < began
                    || r.ends_at_ms.is_some_and(|end| end <= at)
                    || used >= least + 1.0;
                least = least.min(used);
                !reset
            })
            .last()
            .map(|r| r.share)
            .filter(|share| share.observed_at_ms + APART_MS <= at)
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

    /// A reading of `used` percent at `minute`, of a window that says
    /// neither its length nor a reset but `resets`.
    fn bare(used: f64, minute: u64, resets: Option<u64>) -> UsageWindow {
        UsageWindow {
            window_minutes: None,
            resets_at_ms: resets.map(|minute| NOW + minute * MINUTE_MS),
            ..five(used, minute)
        }
    }

    #[test]
    fn no_reset_lies_between_a_reading_and_the_one_beside_it() {
        let last = |readings: &[(UsageWindow, u64)]| {
            let mut paces = Paces::default();
            let passes = readings.iter().cloned();
            passes.fold(None, |_, (window, at)| beside(&mut paces, 1, window, at))
        };
        // A slow fall is one all the same: each lies within the point that
        // rounding explains, and the first not.
        let slow = |end| {
            [
                (five(31.0, 0), 0),
                (five(30.3, 10), 10),
                (five(end, 30), 30),
            ]
        };
        assert_eq!(last(&slow(30.1)), Some((31.0, 0)));
        assert_eq!(last(&slow(29.7)), Some((30.3, 10)));
        // Also in a record older than what was read since.
        let old = |used| {
            [
                (five(60.0, 0), 0),
                (five(90.0, 40), 40),
                (five(used, 25), 42),
            ]
        };
        assert_eq!(last(&old(70.0)), Some((60.0, 0)));
        assert_eq!(last(&old(12.0)), None);
        // The window before ended, as it said itself or the reading before.
        let ended = |end| [(bare(2.0, 0, Some(end)), 0), (bare(6.0, 35, None), 35)];
        assert_eq!(last(&ended(36)), Some((2.0, 0)));
        assert_eq!(last(&ended(35)), None);
        let [first, now] = ended(10);
        assert_eq!(last(&[first, (bare(3.0, 5, None), 5), now]), None);
        let [first, _] = ended(10);
        assert_eq!(last(&[first, (bare(6.0, 35, Some(280)), 35)]), None);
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
    fn a_busy_status_line_leaves_one_reading_a_minute() {
        let mut paces = Paces::default();
        for second in 0..2 * 60 * 60 {
            let at = NOW + second * 1000;
            let mut window = five(second as f64 / 100.0, 0);
            window.observed_at_ms = at;
            paces.record(&mut [row(Some(1), vec![window])], at);
        }
        let readings = &paces.0[0].readings;
        assert!((55..=62).contains(&readings.len()), "{}", readings.len());
        assert_eq!(readings.last().unwrap().share.used_percent, 71.99);
        // An account that is gone is forgotten.
        paces.record(&mut [], NOW + 4 * KEPT_MS);
        assert!(paces.0.is_empty());
    }
}
