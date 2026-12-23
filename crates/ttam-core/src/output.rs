//! The output tokens that a row wrote in the last hour, with those of its
//! subagents. An app's own records date them. When a pass read them says
//! nothing of when they were written.

const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;
/// More than an hour of records in their order can need.
const MAX_PARTS: usize = 256;

/// Tokens written in one minute, or between two that are further apart.
#[derive(Clone, Copy, Debug)]
struct Part {
    from_ms: u64,
    to_ms: u64,
    tokens: u64,
}

/// What a session wrote in the hour before its newest record, in the order
/// in which a reader found it.
#[derive(Clone, Debug, Default)]
pub struct Written(Vec<Part>);

impl Written {
    /// Add the `tokens` that a record of `at_ms` reports.
    pub(crate) fn add(&mut self, at_ms: u64, tokens: u64) {
        self.add_between(at_ms, at_ms, tokens);
    }

    /// Add what was written between two records with others between them that
    /// the reader did not read.
    pub(crate) fn add_between(&mut self, from_ms: u64, to_ms: u64, tokens: u64) {
        let (from_ms, to_ms) = (minute(from_ms.min(to_ms)), minute(to_ms));
        let near = to_ms - from_ms <= MINUTE_MS;
        let part = Part {
            from_ms,
            to_ms: if near { from_ms } else { to_ms },
            tokens,
        };
        let last = self.0.len().saturating_sub(1);
        add(&mut self.0, last, part);
        let over = self.0.iter().take_while(|part| is_over(part.to_ms, to_ms));
        let over = over.count().max(self.0.len().saturating_sub(MAX_PARTS));
        self.0.drain(..over);
    }
}

/// What the passes saw a row write.
#[derive(Clone, Default)]
pub(crate) struct Output {
    /// The row's own count, as a pass last read it.
    count: Option<u64>,
    /// When a pass first read it, or the count of a subagent that ended.
    since_ms: Option<u64>,
    /// With what its subagents wrote that ended.
    parts: Vec<Part>,
}

impl Output {
    /// Take the row's `count` at `at_ms`, if a pass could read it. `written`
    /// dates what is new in it.
    pub(crate) fn read(&mut self, count: Option<u64>, written: &Written, at_ms: u64) {
        if let Some(count) = count {
            let before = self.count.replace(count).unwrap_or(count);
            // A row that begins again counts from zero.
            let mut new = count.checked_sub(before).unwrap_or(count);
            // The rest is older than the hour of its reader.
            for part in written.0.iter().rev() {
                let tokens = part.tokens.min(new);
                new -= tokens;
                add(&mut self.parts, 0, Part { tokens, ..*part });
            }
            self.since_ms = earlier(self.since_ms, Some(at_ms));
        }
        // The clock can have gone back.
        self.parts
            .retain(|part| part.from_ms <= at_ms && !is_over(part.to_ms, at_ms));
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
        for part in &ended.parts {
            add(&mut self.parts, 0, *part);
        }
        self.since_ms = earlier(self.since_ms, ended.since_ms);
    }

    /// Since when the hour before `at_ms` can be counted, if not from its
    /// begin. Nobody knows what of a part that is only partly in the hour
    /// belongs to it, so the hour begins after that.
    pub(crate) fn hour_from(&self, at_ms: u64) -> Option<u64> {
        let over = self
            .parts
            .iter()
            .filter(|part| is_over(part.from_ms, at_ms));
        over.map(|part| part.to_ms).max()
    }

    /// Its part of an hour's sum, which counts from `from_ms`.
    pub(crate) fn hour(&self, from_ms: u64) -> Hour {
        let counted = self.parts.iter().filter(|part| part.from_ms >= from_ms);
        Hour {
            tokens: counted.fold(0, |sum, part| sum.saturating_add(part.tokens)),
            since_ms: self.since_ms.map(|since_ms| since_ms.max(from_ms)),
        }
    }

    /// Whether a pass read the row's own count.
    pub(crate) fn is_read(&self) -> bool {
        self.count.is_some()
    }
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

/// Add `part` to the one of `parts` from `index` on with the same time.
fn add(parts: &mut Vec<Part>, index: usize, part: Part) {
    if part.tokens == 0 {
        return;
    }
    let time = |part: &Part| (part.from_ms, part.to_ms);
    match parts[index..].iter_mut().find(|p| time(p) == time(&part)) {
        Some(known) => known.tokens = known.tokens.saturating_add(part.tokens),
        None => parts.push(part),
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
            let from_ms = row.hour_from(at_ms);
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
        pub(crate) fn count(&mut self, usage: &mut Usage, count: Option<u64>, at_ms: u64) {
            if let Some(count) = count {
                let before = self.count.replace(count).unwrap_or(count);
                let new = count.checked_sub(before).unwrap_or(count);
                self.written.add(at_ms, new);
            }
            usage.output_since_start = count;
            usage.output_written = self.written.clone();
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
        let cases: [(&[Pass], _, _); 8] = [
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
            let from_ms = row.hour_from(last_ms);
            assert_eq!(from_ms, from.map(|from| from * MIN), "{passes:?}");
            let hour = row.hour(from_ms.unwrap_or(0));
            assert_eq!(hour.tokens, tokens, "{passes:?}");
            assert_eq!(hour.since_ms, from_ms.or(Some(0)), "{passes:?}");
        }
    }

    #[test]
    fn a_reader_keeps_an_hour_of_records() {
        let mut written = Written::default();
        for minute in 0..500 {
            written.add(minute * MIN, 1);
            written.add(minute * MIN + 59_999, 1);
        }
        assert_eq!(written.0.len(), 61);
        assert_eq!(written.hour(499 * MIN), (122, None));
        // Records whose times go back and forth are bounded too.
        for n in 0..5_000 {
            written.add((499 - n % 2) * MIN, 1);
        }
        assert_eq!(written.0.len(), MAX_PARTS);
    }
}
