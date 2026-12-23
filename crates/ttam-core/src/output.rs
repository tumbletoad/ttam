//! The output tokens that a row wrote in the last hour, with those of its
//! subagents.

const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;

/// What the passes saw a row write.
#[derive(Clone, Default)]
pub(crate) struct Output {
    /// The row's own count, as a pass last read it.
    count: Option<u64>,
    /// When a pass first read it, or the count of a subagent that ended.
    since_ms: Option<u64>,
    /// The tokens of each minute in which a pass found some, oldest first,
    /// with those of its subagents that ended.
    minutes: Vec<(u64, u64)>,
}

impl Output {
    /// Take the row's `count` at `at_ms`, if a pass could read it.
    pub(crate) fn read(&mut self, count: Option<u64>, at_ms: u64) {
        // The clock can have gone back.
        self.minutes
            .retain(|(minute, _)| *minute <= at_ms && at_ms - minute < HOUR_MS + MINUTE_MS);
        let Some(count) = count else { return };
        let before = self.count.replace(count).unwrap_or(count);
        // A row that begins again counts from zero.
        let wrote = count.checked_sub(before).unwrap_or(count);
        self.add(at_ms - at_ms % MINUTE_MS, wrote);
        self.since_ms = earlier(self.since_ms, Some(at_ms));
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

    /// Its part of an hour's sum.
    pub(crate) fn hour(&self) -> Hour {
        let tokens = self.minutes.iter().map(|(_, tokens)| *tokens);
        Hour {
            tokens: tokens.fold(0, u64::saturating_add),
            since_ms: self.since_ms,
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

fn earlier(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    a.into_iter().chain(b).min()
}
