//! The output tokens that a row wrote in the last hour, with those of its
//! subagents. An app's own records date them. When a pass read them says
//! nothing of when they were written.

use std::collections::VecDeque;

const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;
/// More than what an hour of records in their order needs.
const MAX_WRITTEN: usize = 256;

/// Tokens written in one minute, or in a gap: the time between two minutes
/// further apart, when nobody knows where in it they were written.
#[derive(Clone, Copy, Debug)]
struct Part {
    from_ms: u64,
    to_ms: u64,
    tokens: u64,
}

impl Part {
    fn is_gap(&self) -> bool {
        self.from_ms < self.to_ms
    }
}

/// Each minute once, and gaps that do not overlap, so an hour has few.
#[derive(Clone, Debug, Default)]
struct Parts(Vec<Part>);

impl Parts {
    /// Add `part` to the known one of its minute, or make it one gap with
    /// those that it overlaps.
    fn add(&mut self, mut part: Part) {
        if part.tokens == 0 {
            return;
        }
        self.0.retain(|known| {
            let apart = if part.is_gap() && known.is_gap() {
                known.to_ms <= part.from_ms || part.to_ms <= known.from_ms
            } else {
                (known.from_ms, known.to_ms) != (part.from_ms, part.to_ms)
            };
            if !apart {
                part.from_ms = part.from_ms.min(known.from_ms);
                part.to_ms = part.to_ms.max(known.to_ms);
                part.tokens = part.tokens.saturating_add(known.tokens);
            }
            apart
        });
        self.0.push(part);
    }
}

/// What a session wrote last, in the order in which its reader found it. The
/// times can go back: Claude Code writes old messages again as it compacts.
#[derive(Clone, Debug, Default)]
pub(crate) struct Written(VecDeque<Part>);

impl Written {
    /// Add the `tokens` that a record of `at_ms` reports.
    pub(crate) fn add(&mut self, at_ms: u64, tokens: u64) {
        self.add_between(at_ms, at_ms, tokens);
    }

    /// Add what was written between two records with others between them that
    /// the reader did not read.
    pub(crate) fn add_between(&mut self, from_ms: u64, to_ms: u64, tokens: u64) {
        if tokens == 0 {
            return;
        }
        let (from_ms, to_ms) = (minute(from_ms.min(to_ms)), minute(to_ms));
        let near = to_ms - from_ms <= MINUTE_MS;
        let to_ms = if near { from_ms } else { to_ms };
        match self.0.back_mut() {
            Some(last) if (last.from_ms, last.to_ms) == (from_ms, to_ms) => {
                last.tokens = last.tokens.saturating_add(tokens);
            }
            _ => self.0.push_back(Part {
                from_ms,
                to_ms,
                tokens,
            }),
        }
        if self.0.len() > MAX_WRITTEN {
            self.0.pop_front();
        }
    }
}

/// What the passes saw a row write.
#[derive(Clone, Default)]
pub(crate) struct Output {
    /// The row's own count, as a pass last read it.
    count: Option<u64>,
    /// A second pass read it, so it tells what is new.
    counted: bool,
    /// When a pass first read it, or the count of a subagent that ended.
    since_ms: Option<u64>,
    /// With what its subagents wrote that ended.
    parts: Parts,
}

impl Output {
    /// Take the row's `count` at `at_ms`, if a pass could read it. `written`
    /// dates what is new in it.
    pub(crate) fn read(&mut self, count: Option<u64>, written: &Written, at_ms: u64) {
        if let Some(count) = count {
            let before = self.count.replace(count);
            self.counted |= before.is_some();
            // A row that begins again counts from zero.
            let mut new = count.checked_sub(before.unwrap_or(count)).unwrap_or(count);
            // A reader dates all that it counts, so what `written` no longer
            // holds is older than the hour.
            for part in written.0.iter().rev() {
                let tokens = part.tokens.min(new);
                new -= tokens;
                self.parts.add(Part { tokens, ..*part });
            }
            self.since_ms = earlier(self.since_ms, Some(at_ms));
        }
        // The clock can have gone back.
        let parts = &mut self.parts.0;
        parts.retain(|part| part.from_ms <= at_ms && !is_over(part.to_ms, at_ms));
    }

    /// Go on in a new process, whose count is another one.
    pub(crate) fn resumed(&self) -> Self {
        Self {
            count: None,
            ..self.clone()
        }
    }

    /// Take over what a subagent that ended wrote.
    pub(crate) fn absorb(&mut self, ended: &Self) {
        for part in &ended.parts.0 {
            self.parts.add(*part);
        }
        self.since_ms = earlier(self.since_ms, ended.since_ms);
    }

    /// Its part of an hour's sum, which counts from `from_ms`.
    pub(crate) fn hour(&self, from_ms: u64) -> Hour {
        let counted = self.parts.0.iter().filter(|part| part.from_ms >= from_ms);
        Hour {
            tokens: counted.fold(0, |sum, part| sum.saturating_add(part.tokens)),
            since_ms: self.since_ms.map(|since_ms| since_ms.max(from_ms)),
        }
    }

    /// Whether the row's own count tells what it wrote.
    pub(crate) fn is_counted(&self) -> bool {
        self.counted
    }
}

/// Since when the hour before `at_ms` can be counted for all `rows`, if not
/// from its begin. Nobody knows what of a gap that is only partly in the hour
/// belongs to it, so the hour begins after that. Gaps that overlap, of any
/// rows, are joined first, so that it begins in none.
pub(crate) fn hour_from<'a>(rows: impl Iterator<Item = &'a Output>, at_ms: u64) -> Option<u64> {
    let mut gaps = Parts::default();
    for part in rows.flat_map(|row| &row.parts.0) {
        if part.is_gap() {
            gaps.add(*part);
        }
    }
    let begun = gaps.0.iter().filter(|gap| is_over(gap.from_ms, at_ms));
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
            row.read(Some(0), &Self::default(), 0);
            row.read(Some(u64::MAX), self, at_ms);
            let from_ms = hour_from([&row].into_iter(), at_ms);
            let ago = from_ms.map(|from_ms| (at_ms - from_ms) / MINUTE_MS);
            (row.hour(from_ms.unwrap_or(0)).tokens, ago)
        }
    }

    /// An app that has a record of each count at once.
    #[derive(Default)]
    pub(crate) struct Records {
        count: Option<u64>,
        written: Written,
    }

    impl Records {
        /// Count for `usage`, and tell when it was written.
        pub(crate) fn count(
            &mut self,
            usage: &mut Usage,
            count: Option<u64>,
            at_ms: u64,
        ) -> Written {
            if let Some(count) = count {
                let before = self.count.replace(count).unwrap_or(count);
                let new = count.checked_sub(before).unwrap_or(count);
                self.written.add(at_ms, new);
            }
            usage.output_since_start = count;
            self.written.clone()
        }
    }

    const MIN: u64 = MINUTE_MS;

    /// Each pass is a minute, the count it read, if any, and the tokens and
    /// the first and last minute of what was recorded before it.
    type Pass<'a> = (u64, Option<u64>, &'a [(u64, u64, u64)]);

    /// What a row wrote counts from when it was recorded, however long no
    /// pass read it. Where even the records do not say when, it counts while
    /// all of that time is in the hour, and then the hour begins after it.
    #[test]
    fn records_date_what_was_written_and_passes_do_not() {
        let first: Pass = (0, Some(500), &[]);
        let cases: [(&[Pass], _, _); 9] = [
            (&[(120, Some(3_500), &[(3_000, 1, 1)])], 0, None),
            (&[(120, Some(3_500), &[(3_000, 119, 119)])], 3_000, None),
            // A pass that could not read the count takes nothing.
            (
                &[
                    (120, None, &[(3_000, 1, 1)]),
                    (121, Some(3_500), &[]),
                    (122, Some(3_510), &[(10, 122, 122)]),
                ],
                10,
                None,
            ),
            (&[(120, None, &[(3_000, 119, 119)])], 0, None),
            // Records of before the first count are not the row's.
            (&[(9, Some(510), &[(400, 0, 0), (10, 9, 9)])], 10, None),
            (&[(60, Some(520), &[(20, 0, 40)])], 20, None),
            (&[(70, Some(525), &[(20, 0, 40), (5, 50, 50)])], 5, Some(40)),
            (&[(70, Some(525), &[(20, 0, 1), (5, 1, 1)])], 0, None),
            // The clock went back, so what is after it leaves the hour now.
            (&[(9, Some(510), &[(10, 9, 9)]), (3, None, &[])], 0, None),
        ];
        for (passes, tokens, from) in cases {
            let (mut row, mut written) = (Output::default(), Written::default());
            let mut last_ms = 0;
            for (minute, count, records) in [&[first], passes].concat() {
                for &(tokens, from, to) in records {
                    written.add_between(from * MIN, to * MIN, tokens);
                }
                last_ms = minute * MIN;
                row.read(count, &written, last_ms);
            }
            let from_ms = hour_from([&row].into_iter(), last_ms);
            assert_eq!(from_ms, from.map(|from| from * MIN), "{passes:?}");
            let hour = row.hour(from_ms.unwrap_or(0));
            assert_eq!(hour.tokens, tokens, "{passes:?}");
            assert_eq!(hour.since_ms, from_ms.or(Some(0)), "{passes:?}");
        }
    }

    #[test]
    fn a_reader_keeps_more_than_an_hour_of_records() {
        let mut written = Written::default();
        for minute in 0..500 {
            written.add(minute * MIN, 1);
            written.add(minute * MIN + 59_999, 1);
        }
        assert_eq!(written.0.len(), MAX_WRITTEN);
        assert_eq!(written.hour(499 * MIN), (122, None));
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
                ended.read(Some(0), &Written::default(), 0);
                ended.read(Some(1), &written, 43 * MIN);
                row.absorb(&ended);
            }
            assert_eq!(row.parts.0.len(), 1);
            for (minute, from, tokens) in [(60, None, tokens), (61, Some(42), 0)] {
                let from_ms = hour_from([&row].into_iter(), minute * MIN);
                assert_eq!(from_ms, from.map(|from| from * MIN));
                assert_eq!(row.hour(from_ms.unwrap_or(0)).tokens, tokens);
            }
        }
    }
}
