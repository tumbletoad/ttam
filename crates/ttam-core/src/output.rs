//! The output tokens that a row wrote in the last hour, with those of its
//! subagents.

const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;

/// What the passes saw a row write.
#[derive(Clone, Default)]
pub(crate) struct Output {
    /// The row's own count, which begins at the first pass that saw it, when
    /// a pass last read it, and when it was first read.
    counted: Option<(u64, u64)>,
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
        let (before, since_ms) = self.counted.unwrap_or((count, at_ms));
        // A row that begins again counts from zero.
        let wrote = count.checked_sub(before).unwrap_or(count);
        self.add(at_ms - at_ms % MINUTE_MS, wrote);
        self.counted = Some((count, since_ms.min(at_ms)));
    }

    /// Take over what a subagent that ended wrote.
    pub(crate) fn absorb(&mut self, ended: &Self) {
        for &(minute, tokens) in &ended.minutes {
            self.add(minute, tokens);
        }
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

    /// The tokens of the last hour, to the minute.
    pub(crate) fn tokens(&self) -> u64 {
        let tokens = self.minutes.iter().map(|(_, tokens)| *tokens);
        tokens.fold(0, u64::saturating_add)
    }

    /// Since when it is counted. `None` for a row whose output no pass read.
    pub(crate) fn since_ms(&self) -> Option<u64> {
        self.counted.map(|(_, since_ms)| since_ms)
    }
}
