//! The output tokens that a row wrote in the last hour, with those of its
//! subagents.

use crate::collector::LATELY_MS;

const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;

/// What the passes saw a row write.
#[derive(Clone, Default)]
pub(crate) struct Output {
    /// The row's own count, as a pass last read it, and when.
    count: Option<(u64, u64)>,
    /// When a pass first read it, or the count of a subagent that ended.
    since_ms: Option<u64>,
    /// The tokens by the minute of the reading before the one that found
    /// them, oldest first, with those of its subagents that ended. They were
    /// written since, so they leave the hour before they can be too old.
    minutes: Vec<(u64, u64)>,
}

impl Output {
    /// Take the row's `count` at `at_ms`, if a pass could read it. Says when
    /// it was read before, if the row wrote since and that is too long ago to
    /// date it.
    pub(crate) fn read(&mut self, count: Option<u64>, at_ms: u64) -> Option<u64> {
        let mut undated = None;
        if let Some(count) = count {
            let (before, read_ms) = self.count.replace((count, at_ms)).unwrap_or((count, at_ms));
            // A row that begins again counts from zero.
            let wrote = count.checked_sub(before).unwrap_or(count);
            let from_ms = read_ms.min(at_ms);
            self.add(minute(from_ms), wrote);
            self.since_ms = earlier(self.since_ms, Some(at_ms));
            undated = (wrote > 0 && at_ms - from_ms > LATELY_MS).then_some(from_ms);
        }
        // The clock can have gone back.
        self.minutes
            .retain(|(minute, _)| *minute <= at_ms && !is_over(*minute, at_ms));
        undated
    }

    /// Go on in a new process, whose count is another one.
    pub(crate) fn resumed(&self) -> Self {
        let count = None;
        Self {
            count,
            ..self.clone()
        }
    }

    /// Take over what a subagent that ended wrote.
    pub(crate) fn absorb(&mut self, ended: &Self) {
        for &(minute, tokens) in &ended.minutes {
            self.add(minute, tokens);
        }
        self.since_ms = earlier(self.since_ms, ended.since_ms);
    }

    fn add(&mut self, minute: u64, tokens: u64) {
        if tokens == 0 {
            return;
        }
        match self.minutes.binary_search_by_key(&minute, |(at, _)| *at) {
            Ok(index) => {
                let known = &mut self.minutes[index].1;
                *known = known.saturating_add(tokens);
            }
            Err(index) => self.minutes.insert(index, (minute, tokens)),
        }
    }

    /// Its part of an hour's sum, which counts from `from_ms`.
    pub(crate) fn hour(&self, from_ms: u64) -> Hour {
        let counted = self.minutes.iter().filter(|(at, _)| *at >= minute(from_ms));
        Hour {
            tokens: counted.fold(0, |sum, (_, tokens)| sum.saturating_add(*tokens)),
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

/// The rests of the hour that are too long to date what was written in them,
/// for all rows together: the machine slept, a consumer asked for no pass, or
/// a home could not be read.
#[derive(Default)]
pub(crate) struct Rests {
    passed_ms: Option<u64>,
    /// From one pass to a later one, by the later one.
    long: Vec<(u64, u64)>,
}

impl Rests {
    /// Take the pass at `at_ms`. It found something written since `undated`
    /// that has no date, if anything.
    pub(crate) fn pass(&mut self, undated: Option<u64>, at_ms: u64) {
        let passed_ms = self.passed_ms.replace(at_ms);
        let rest = passed_ms.filter(|then| at_ms.saturating_sub(*then) > LATELY_MS);
        self.long
            .retain(|(_, to_ms)| at_ms.checked_sub(*to_ms).is_some_and(|ms| ms < HOUR_MS));
        let from_ms = earlier(rest, undated);
        self.long.extend(from_ms.map(|from_ms| (from_ms, at_ms)));
    }

    /// Since when the hour of the last pass is counted. Nobody knows what of a
    /// rest that is only partly in the hour belongs to it, so it begins after
    /// that.
    pub(crate) fn hour_from(&self) -> u64 {
        let at_ms = self.passed_ms.unwrap_or(0);
        let over = self.long.iter();
        let over = over.filter(|(from_ms, _)| is_over(minute(*from_ms), at_ms));
        over.map(|(_, to_ms)| *to_ms).max().unwrap_or(0)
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
