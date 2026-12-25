//! The output tokens that a row wrote in the last hour, with those of its
//! subagents. An app's own records date them. When a pass read them says
//! nothing of when they were written.

use std::collections::BTreeMap;

const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;
/// More minutes than an hour has, so one that is older than all of these is
/// over.
const MAX_MINUTES: usize = 64;

/// The time between two minutes further apart, when nobody knows where in it
/// the tokens were written.
#[derive(Clone, Copy, Debug)]
struct Gap {
    from_ms: u64,
    to_ms: u64,
    tokens: u64,
}

impl Gap {
    /// All that was before a pass, when nobody knows what was written in it.
    /// No hour begins before its end.
    fn until(at_ms: u64) -> Self {
        Self {
            from_ms: 0,
            to_ms: minute(at_ms),
            tokens: 0,
        }
    }
}

/// Tokens by the minute in which they were written, and gaps that do not
/// overlap, so an hour has few.
#[derive(Clone, Debug, Default)]
struct Parts {
    minutes: BTreeMap<u64, u64>,
    gaps: Vec<Gap>,
}

impl Parts {
    fn is_empty(&self) -> bool {
        self.minutes.is_empty() && self.gaps.is_empty()
    }

    /// Add `tokens` to their minute, or make them one gap with those that
    /// they overlap.
    fn add(&mut self, from_ms: u64, to_ms: u64, tokens: u64) {
        if tokens == 0 {
            return;
        }
        let (from_ms, to_ms) = (minute(from_ms.min(to_ms)), minute(to_ms));
        if to_ms - from_ms <= MINUTE_MS {
            let known = self.minutes.entry(from_ms).or_default();
            *known = known.saturating_add(tokens);
            if self.minutes.len() > MAX_MINUTES {
                self.minutes.pop_first();
            }
            return;
        }
        self.join(Gap {
            from_ms,
            to_ms,
            tokens,
        });
    }

    /// Make a gap one with those that it overlaps.
    fn join(&mut self, mut gap: Gap) {
        self.gaps.retain(|known| {
            let apart = known.to_ms <= gap.from_ms || gap.to_ms <= known.from_ms;
            if !apart {
                gap.from_ms = gap.from_ms.min(known.from_ms);
                gap.to_ms = gap.to_ms.max(known.to_ms);
                gap.tokens = gap.tokens.saturating_add(known.tokens);
            }
            apart
        });
        self.gaps.push(gap);
    }

    /// Add what `other` has from the minute of `from_ms` on.
    fn extend(&mut self, other: &Self, from_ms: u64) {
        let from_ms = minute(from_ms);
        for (&at_ms, &tokens) in other.minutes.range(from_ms..) {
            self.add(at_ms, at_ms, tokens);
        }
        for &gap in other.gaps.iter().filter(|gap| gap.to_ms >= from_ms) {
            self.join(Gap {
                from_ms: gap.from_ms.max(from_ms),
                ..gap
            });
        }
    }
}

/// What a reader counted of a row since it last told, by when the app
/// recorded it. A reader tells it only of a row whose records it read to
/// their end.
#[derive(Clone, Debug, Default)]
pub(crate) struct Written {
    dated: Parts,
    undated: u64,
    skipped: bool,
}

impl Written {
    /// Add the `tokens` that a record of `at_ms` reports, if it says when.
    pub(crate) fn add(&mut self, at_ms: Option<u64>, tokens: u64) {
        match at_ms {
            Some(at_ms) => self.dated.add(at_ms, at_ms, tokens),
            None => self.undated = self.undated.saturating_add(tokens),
        }
    }

    /// Add what was written between two records with others between them that
    /// the reader did not read.
    pub(crate) fn add_between(&mut self, from_ms: u64, to_ms: u64, tokens: u64) {
        self.dated.add(from_ms, to_ms, tokens);
    }

    /// Tell that there are records which the reader will not read.
    pub(crate) fn skip(&mut self) {
        self.skipped = true;
    }
}

/// When a pass first told what one reader counted, and last.
#[derive(Clone, Copy)]
struct Told {
    first_ms: u64,
    last_ms: u64,
}

/// Of a row's output, what agents of one home wrote.
#[derive(Clone, Default)]
struct Share {
    /// When a pass first read the records of one of them.
    since_ms: Option<u64>,
    parts: Parts,
}

impl Share {
    fn hour(&self, from_ms: u64) -> Hour {
        let minutes = self.parts.minutes.range(from_ms..);
        let gaps = self.parts.gaps.iter().filter(|gap| gap.from_ms >= from_ms);
        let counted = minutes
            .map(|(_, tokens)| tokens)
            .chain(gaps.map(|gap| &gap.tokens));
        Hour {
            tokens: counted.fold(0, |sum, tokens| sum.saturating_add(*tokens)),
            since_ms: self.since_ms.map(|since_ms| since_ms.max(from_ms)),
        }
    }
}

/// What the passes saw a row write.
#[derive(Clone, Default)]
pub(crate) struct Output {
    /// The reader of the row's own records. All else stands without it.
    reader: Option<Told>,
    /// When a pass last read them after an earlier one, so that they told
    /// what was new, if that is in the last hour.
    counted_ms: Option<u64>,
    /// When a pass first read them, or those of a subagent that ended.
    since_ms: Option<u64>,
    /// Its own, with what its subagents of the same home wrote that ended.
    own: Share,
    /// What its subagents of other homes wrote that ended, by home, while any
    /// of it can be in an hour.
    others: BTreeMap<String, Share>,
}

impl Output {
    /// Take what a reader counted since it last told, if it could tell at
    /// `at_ms`. What it counted before the first time is not the row's.
    pub(crate) fn read(&mut self, written: Option<&Written>, at_ms: u64) {
        if let Some(written) = written {
            let told = Told {
                first_ms: self.reader.map_or(at_ms, |told| told.first_ms.min(at_ms)),
                last_ms: at_ms,
            };
            if let Some(before) = self.reader.replace(told) {
                self.counted_ms = Some(at_ms);
                // An older record is a copy: a compaction writes calls again
                // that the reader never saw.
                self.own.parts.extend(&written.dated, told.first_ms);
                // A record without a time came between the two readings.
                let parts = &mut self.own.parts;
                parts.add(before.last_ms, at_ms, written.undated);
                if written.skipped {
                    parts.join(Gap::until(at_ms));
                }
            }
            self.own.since_ms = earlier(self.own.since_ms, Some(at_ms));
            self.since_ms = earlier(self.since_ms, Some(at_ms));
        }
        self.counted_ms = self.counted_ms.filter(|&ms| !is_over(minute(ms), at_ms));
        // The clock can have gone back.
        let stays = |from_ms, to_ms| from_ms <= at_ms && !is_over(to_ms, at_ms);
        for share in std::iter::once(&mut self.own).chain(self.others.values_mut()) {
            let parts = &mut share.parts;
            parts.minutes.retain(|&at_ms, _| stays(at_ms, at_ms));
            parts.gaps.retain(|gap| stays(gap.from_ms, gap.to_ms));
        }
        self.others.retain(|_, share| !share.parts.is_empty());
    }

    /// Go on with another reader, which begins anew.
    pub(crate) fn resumed(&self) -> Self {
        Self {
            reader: None,
            ..self.clone()
        }
    }

    /// Take over, for a row of the home `home`, what a subagent of the home
    /// `from` wrote that ended.
    pub(crate) fn absorb(&mut self, home: &str, ended: &Self, from: &str) {
        self.since_ms = earlier(self.since_ms, ended.since_ms);
        for (from, theirs) in ended.shares(from) {
            let share = if from == home {
                &mut self.own
            } else {
                self.others.entry(from.to_owned()).or_default()
            };
            share.parts.extend(&theirs.parts, 0);
            share.since_ms = earlier(share.since_ms, theirs.since_ms);
        }
    }

    /// What it wrote, by home, for a row of the home `home`.
    fn shares<'a>(&'a self, home: &'a str) -> impl Iterator<Item = (&'a str, &'a Share)> {
        let others = self.others.iter();
        std::iter::once((home, &self.own)).chain(others.map(|(home, share)| (home.as_str(), share)))
    }

    /// Its part of an hour's sum, which counts from `from_ms`.
    pub(crate) fn hour(&self, from_ms: u64) -> Hour {
        let mut hour = Hour::default();
        for (_, share) in self.shares("") {
            hour.add(share.hour(from_ms));
        }
        hour.since_ms = self.since_ms.map(|since_ms| since_ms.max(from_ms));
        hour
    }

    /// The part of [`Self::hour`] that agents of the home `of` wrote, for a
    /// row of the home `home`.
    pub(crate) fn hour_of(&self, home: &str, of: &str, from_ms: u64) -> Hour {
        self.shares(home)
            .find(|(home, _)| *home == of)
            .map_or_else(Hour::default, |(_, share)| share.hour(from_ms))
    }

    /// Whether the row's own records tell what it wrote.
    pub(crate) fn is_counted(&self) -> bool {
        self.counted_ms.is_some()
    }
}

/// Since when the hour before `at_ms` can be counted for all `rows`, if not
/// from its begin.
pub(crate) fn hour_from<'a>(rows: impl Iterator<Item = &'a Output>, at_ms: u64) -> Option<u64> {
    after_gaps(rows, |from_ms| is_over(from_ms, at_ms))
}

/// Since when what `rows` wrote can be counted for an account that was found
/// signed in at `at_ms`: the minute before may have tokens of another one.
pub(crate) fn account_from<'a>(rows: impl Iterator<Item = &'a Output>, at_ms: u64) -> u64 {
    let next = minute(at_ms) + MINUTE_MS;
    after_gaps(rows, |from_ms| from_ms < next).map_or(next, |to_ms| to_ms.max(next))
}

/// The end of the last gap that `began` too early. Nobody knows what of a gap
/// that is only partly in a time belongs to it, so the time begins after
/// that. Gaps that overlap, of any rows, are joined first, so that it begins
/// in none.
fn after_gaps<'a>(
    rows: impl Iterator<Item = &'a Output>,
    began: impl Fn(u64) -> bool,
) -> Option<u64> {
    let mut all = Parts::default();
    for gap in rows.flat_map(|row| row.shares("").flat_map(|(_, share)| &share.parts.gaps)) {
        all.join(*gap);
    }
    let begun = all.gaps.iter().filter(|gap| began(gap.from_ms));
    begun.map(|gap| gap.to_ms).max()
}

/// The tokens of the last hour, to the minute, of one or more rows.
#[derive(Clone, Copy, Default)]
pub(crate) struct Hour {
    pub(crate) tokens: u64,
    /// Since when the first of them is counted, if any is.
    pub(crate) since_ms: Option<u64>,
}

impl Hour {
    pub(crate) fn add(&mut self, other: Self) {
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.since_ms = earlier(self.since_ms, other.since_ms);
    }
}

fn minute(at_ms: u64) -> u64 {
    at_ms - at_ms % MINUTE_MS
}

/// Whether all of a `minute` is more than an hour before `at_ms`.
fn is_over(minute: u64, at_ms: u64) -> bool {
    at_ms.saturating_sub(minute) >= HOUR_MS + MINUTE_MS
}

fn earlier(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    a.into_iter().chain(b).min()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::Usage;

    impl Written {
        /// The tokens of the hour before `at_ms`, and the minutes since when
        /// it can be counted, if not from its begin.
        pub(crate) fn hour(&self, at_ms: u64) -> (u64, Option<u64>) {
            let mut row = Output::default();
            row.read(Some(&Self::default()), 0);
            row.read(Some(self), at_ms);
            let from_ms = hour_from([&row].into_iter(), at_ms);
            let ago = from_ms.map(|from_ms| (at_ms - from_ms) / MINUTE_MS);
            (row.hour(from_ms.unwrap_or(0)).tokens, ago)
        }
    }

    /// An app that has a record of each count at once.
    #[derive(Default)]
    pub(crate) struct Records(Option<u64>);

    impl Records {
        /// Count for `usage`, and tell what is new.
        pub(crate) fn count(
            &mut self,
            usage: &mut Usage,
            count: Option<u64>,
            at_ms: u64,
        ) -> Option<Written> {
            usage.output_since_start = count;
            count.map(|count| {
                let before = self.0.replace(count).unwrap_or(count);
                let mut written = Written::default();
                written.add(Some(at_ms), count - before);
                written
            })
        }
    }

    const MIN: u64 = MINUTE_MS;

    /// What a reader told at a minute, if it could: tokens, and the first and
    /// last minute of when they were recorded, if anything says so.
    type Pass<'a> = (u64, Option<&'a [(u64, Option<(u64, u64)>)]>);

    /// What a row wrote counts from when it was recorded, however long no
    /// pass read it. Where even the records do not say when, it counts while
    /// all of that time is in the hour, and then the hour begins after it.
    #[test]
    fn records_date_what_was_written_and_passes_do_not() {
        let at = |minute| Some((minute, minute));
        let first: Pass = (0, Some(&[(500, Some((0, 0)))]));
        let cases: [(&[Pass], _, _, _); 14] = [
            // One reading says nothing of what is new, whatever came after it.
            (&[], 0, None, false),
            (&[(1, None)], 0, None, false),
            (&[(120, Some(&[(3_000, at(1))]))], 0, None, true),
            (&[(120, Some(&[(3_000, at(119))]))], 3_000, None, true),
            (
                &[(120, None), (121, Some(&[(3_000, at(1)), (10, at(121))]))],
                10,
                None,
                true,
            ),
            // No pass read any of the last hour.
            (&[(1, Some(&[])), (61, None)], 0, None, true),
            (&[(1, Some(&[])), (62, None)], 0, None, false),
            (
                &[(1, Some(&[])), (62, None), (63, Some(&[(10, at(40))]))],
                10,
                None,
                true,
            ),
            // A record without a time came between the two readings.
            (&[(9, Some(&[])), (10, Some(&[(7, None)]))], 7, None, true),
            (&[(60, Some(&[(20, None)]))], 20, None, true),
            (
                &[(70, Some(&[(20, Some((0, 40))), (5, at(50))]))],
                5,
                Some(40),
                true,
            ),
            (&[(70, Some(&[(20, None), (5, at(50))]))], 0, Some(70), true),
            (
                &[(70, Some(&[(20, Some((0, 1))), (5, at(1))]))],
                0,
                None,
                true,
            ),
            // The clock went back, so what is after it leaves the hour now.
            (&[(9, Some(&[(10, at(9))])), (3, None)], 0, None, true),
        ];
        for (passes, tokens, from, counted) in cases {
            let mut row = Output::default();
            let mut last_ms = 0;
            for (minute, records) in [&[first], passes].concat() {
                last_ms = minute * MIN;
                let written = records.map(|records| {
                    let mut written = Written::default();
                    for &(tokens, between) in records {
                        match between {
                            Some((from, to)) => written.add_between(from * MIN, to * MIN, tokens),
                            None => written.add(None, tokens),
                        }
                    }
                    written
                });
                row.read(written.as_ref(), last_ms);
            }
            let from_ms = hour_from([&row].into_iter(), last_ms);
            assert_eq!(from_ms, from.map(|from| from * MIN), "{passes:?}");
            let hour = row.hour(from_ms.unwrap_or(0));
            assert_eq!(hour.tokens, tokens, "{passes:?}");
            assert_eq!(hour.since_ms, from_ms.or(Some(0)), "{passes:?}");
            assert_eq!(row.is_counted(), counted, "{passes:?}");

            // A reader that begins anew counts nothing at first, and what was
            // counted stands for its hour, also where that is nothing.
            let mut row = row.resumed();
            let mut written = Written::default();
            written.add(Some(last_ms), 900);
            row.read(Some(&written), last_ms);
            assert_eq!(row.hour(from_ms.unwrap_or(0)).tokens, tokens, "{passes:?}");
            assert_eq!(row.is_counted(), counted, "{passes:?}");
            row.read(None, last_ms + 2 * 62 * MIN);
            assert!(!row.is_counted(), "{passes:?}");
        }
    }

    /// Nobody knows what a reader skipped, so no hour begins before the pass
    /// that did, also not that of the row whose subagent it was.
    #[test]
    fn an_hour_begins_after_what_a_reader_skipped() {
        let written = |minutes: &[u64], skips| {
            let mut written = Written::default();
            minutes.iter().for_each(|m| written.add(Some(m * MIN), 10));
            if skips {
                written.skip();
            }
            written
        };
        let mut row = Output::default();
        let mut host = Output::default();
        // Nothing before the first reading counts, skipped or not.
        for (minute, minutes, skips, tokens, from) in [
            (100, &[][..], true, 0, None),
            (110, &[105], false, 10, None),
            (120, &[106, 120], true, 10, Some(120)),
            (130, &[125], false, 20, Some(120)),
            (180, &[], false, 20, Some(120)),
            (181, &[], false, 10, None),
        ] {
            row.read(Some(&written(minutes, skips)), minute * MIN);
            host.read(Some(&Written::default()), minute * MIN);
            let mut with = host.clone();
            with.absorb("home", &row, "another");
            for row in [&row, &with] {
                let from_ms = hour_from([row].into_iter(), minute * MIN);
                assert_eq!(from_ms, from.map(|from: u64| from * MIN), "{minute}");
                let hour = row.hour(from_ms.unwrap_or(0));
                assert_eq!(hour.tokens, tokens, "{minute}");
                assert_eq!(hour.since_ms, from_ms.or(Some(100 * MIN)), "{minute}");
            }
        }
    }

    /// A row that outlasts many subagents of other homes keeps nothing of one
    /// that wrote nothing or whose hour is over, except since when its own
    /// hour is counted.
    #[test]
    fn what_subagents_wrote_in_other_homes_goes_with_its_hour() {
        let mut row = Output::default();
        for minute in 0..300 {
            let mut ended = Output::default();
            ended.read(Some(&Written::default()), minute * MIN);
            if minute % 2 == 0 {
                let mut written = Written::default();
                written.add(Some(minute * MIN), 1);
                ended.read(Some(&written), minute * MIN);
            }
            row.absorb("own", &ended, &format!("home {minute}"));
            row.read(None, minute * MIN);
            assert!(row.others.len() <= 31, "{minute}");
        }
        row.read(None, 400 * MIN);
        assert!(row.others.is_empty());
        let hour = row.hour(0);
        assert_eq!((hour.tokens, hour.since_ms), (0, Some(0)));
    }

    /// What a row wrote before the first reading is not told, however late a
    /// pass reads it.
    #[test]
    fn a_record_from_before_the_first_reading_counts_nothing() {
        let mut row = Output::default();
        row.read(Some(&Written::default()), 100 * MIN);
        let mut written = Written::default();
        written.add(Some(99 * MIN), 1_000);
        written.add(Some(100 * MIN), 10);
        row.read(Some(&written), 101 * MIN);
        assert_eq!(row.hour(0).tokens, 10);
    }

    /// The order of the records does not matter: a compaction writes old ones
    /// again after the newest.
    #[test]
    fn a_reader_keeps_the_newest_minutes() {
        let mut minutes: Vec<u64> = (0..500).collect();
        for _ in 0..2 {
            let mut written = Written::default();
            for minute in &minutes {
                written.add(Some(minute * MIN), 1);
                written.add(Some(minute * MIN + 59_999), 1);
            }
            assert_eq!(written.dated.minutes.len(), MAX_MINUTES);
            assert_eq!(written.hour(499 * MIN), (122, None));
            minutes.reverse();
        }
    }

    /// Gaps that overlap are one, whose tokens count while all of it is in
    /// the hour. So a row with many subagents keeps few, and no other gap is
    /// partly in an hour that begins after one.
    #[test]
    fn gaps_that_overlap_are_one() {
        let minutes = |all: std::ops::Range<u64>| all.map(|minute| minute * MIN);
        let pairs = minutes(0..24).flat_map(|from| minutes(30..43).map(move |to| (from, to)));
        let chain = minutes(0..40).map(|from| (from, from + 3 * MIN));
        for (gaps, tokens) in [(pairs.collect::<Vec<_>>(), 312), (chain.collect(), 40)] {
            let mut row = Output::default();
            for (from_ms, to_ms) in gaps {
                let mut ended = Output::default();
                let mut written = Written::default();
                written.add_between(from_ms, to_ms, 1);
                ended.read(Some(&Written::default()), 0);
                ended.read(Some(&written), 43 * MIN);
                row.absorb("", &ended, "");
            }
            assert_eq!(row.own.parts.gaps.len(), 1);
            for (minute, from, tokens) in [(60, None, tokens), (61, Some(42), 0)] {
                let from_ms = hour_from([&row].into_iter(), minute * MIN);
                assert_eq!(from_ms, from.map(|from| from * MIN));
                assert_eq!(row.hour(from_ms.unwrap_or(0)).tokens, tokens);
            }
        }
    }
}
