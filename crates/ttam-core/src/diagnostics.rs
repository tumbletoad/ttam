//! What a reader has to report of a pass.

use crate::model::Diagnostic;
use std::collections::HashSet;

/// The diagnostics of a reader, up to a limit. `warn` and `info` name its own
/// source.
#[derive(Clone)]
pub(crate) struct Diagnostics {
    source: String,
    max: usize,
    given: HashSet<&'static str>,
    pub(crate) items: Vec<Diagnostic>,
}

impl Diagnostics {
    pub(crate) fn new(source: impl Into<String>, max: usize) -> Self {
        Self {
            source: source.into(),
            max,
            given: HashSet::new(),
            items: Vec::new(),
        }
    }

    /// The first warning of the kind `key`.
    pub(crate) fn warn(&mut self, key: &'static str, message: impl Into<String>) {
        if self.given.insert(key) {
            self.push(Diagnostic::warning(&self.source, message));
        }
    }

    /// The first note of the kind `key`.
    pub(crate) fn info(&mut self, key: &'static str, message: impl Into<String>) {
        if self.given.insert(key) {
            self.push(Diagnostic::info(&self.source, message));
        }
    }

    pub(crate) fn push(&mut self, diagnostic: Diagnostic) {
        if self.items.len() < self.max {
            self.items.push(diagnostic);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_is_reported_once_and_no_more_than_the_limit() {
        let mut diagnostics = Diagnostics::new("reader", 3);
        diagnostics.warn("a", "first");
        diagnostics.warn("a", "again");
        diagnostics.info("b", "note");
        diagnostics.info("b", "again");
        diagnostics.push(Diagnostic::warning("other", "pushed"));
        diagnostics.warn("c", "over the limit");
        diagnostics.push(Diagnostic::warning("other", "over it too"));
        let given: Vec<_> = diagnostics
            .items
            .iter()
            .map(|d| (d.severity, &*d.source, &*d.message))
            .collect();
        use crate::model::Severity::{Info, Warning};
        assert_eq!(
            given,
            [
                (Warning, "reader", "first"),
                (Info, "reader", "note"),
                (Warning, "other", "pushed")
            ]
        );
    }
}
