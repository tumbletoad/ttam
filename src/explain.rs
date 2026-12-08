//! `ttam explain`: why each provider candidate is shown, rejected or
//! unknown, plus missing or unreadable sources, as a versioned report built
//! from the same collection as every other mode. Command lines and content
//! are never in it; candidates are identified by PID, creation token and IDs.

use crate::model::{Diagnostic, HomeInfo, Snapshot, Verdict};
use serde::Serialize;

/// `ttam explain --json`: the decisions of one collection, with the homes
/// and coverage diagnostics that explain missing sources.
#[derive(Debug, Clone, Serialize)]
pub struct ExplainReport {
    pub schema_version: u32,
    #[serde(with = "crate::wire::safe")]
    pub captured_at_ms: u64,
    pub homes: Vec<HomeInfo>,
    pub verdicts: Vec<Verdict>,
    pub diagnostics: Vec<Diagnostic>,
}

/// The JSON report for the verdicts matching `filter` (all when `None`).
pub fn report(snapshot: &Snapshot, verdicts: &[Verdict], filter: Option<&str>) -> ExplainReport {
    ExplainReport {
        schema_version: crate::wire::SCHEMA_VERSION,
        captured_at_ms: snapshot.captured_at_ms,
        homes: snapshot.homes.clone(),
        verdicts: verdicts
            .iter()
            .filter(|v| matches(v, filter))
            .cloned()
            .collect(),
        diagnostics: snapshot.diagnostics.clone(),
    }
}

/// The explain detail that says which evidence named a row's surface.
pub fn surface_detail(agent: &crate::model::Agent) -> String {
    match (&agent.surface, &agent.surface_source) {
        (Some(surface), Some(source)) => format!("surface {surface} ({source})"),
        (Some(surface), None) => format!("surface {surface} (source unknown)"),
        (None, _) => "surface unknown: no evidence names it".into(),
    }
}

/// How [`row_details`] begins the output count, so a later count can
/// replace it.
pub const OUTPUT_DETAIL: &str = "output since start ";

/// Explain details for a shown row: identifiers and sources, never content.
pub fn row_details(mut verdict: Verdict, agent: &crate::model::Agent) -> Verdict {
    let usage = &agent.usage;
    verdict = verdict.detail(format!(
        "model {}",
        agent.model.as_deref().unwrap_or("unknown")
    ));
    if agent.kind == crate::model::RowKind::Session {
        verdict = verdict.detail(surface_detail(agent));
    }
    verdict = verdict.detail(match usage.context_tokens {
        Some(tokens) => format!(
            "context {tokens} tokens ({})",
            usage.context_source.as_deref().unwrap_or("source unknown")
        ),
        None => "context unknown".into(),
    });
    verdict = verdict.detail(
        match (usage.context_capacity, &usage.context_capacity_source) {
            (Some(capacity), Some(source)) => format!("capacity {capacity} ({source})"),
            _ => "capacity unknown".into(),
        },
    );
    if let Some(out) = usage.output_since_start {
        verdict = verdict.detail(format!("{OUTPUT_DETAIL}{out} tokens"));
    }
    for note in agent.notes.iter().take(6) {
        verdict = verdict.detail(format!("note: {note}"));
    }
    verdict
}

/// Whether a verdict matches a row ID, a session ID or prefix, or a PID.
pub fn matches(verdict: &Verdict, filter: Option<&str>) -> bool {
    let Some(id) = filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    if verdict.row_id.as_deref() == Some(id) {
        return true;
    }
    if verdict
        .session_id
        .as_deref()
        .is_some_and(|s| s.to_ascii_lowercase().starts_with(&id.to_ascii_lowercase()))
    {
        return true;
    }
    id.parse::<u32>()
        .is_ok_and(|pid| verdict.process.is_some_and(|k| k.pid == pid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ProcessKey, Provider, VerdictStatus};

    fn sample() -> Vec<Verdict> {
        let key = |pid| ProcessKey { pid, started: 7 };
        vec![
            Verdict::new(
                Provider::Claude,
                "session",
                VerdictStatus::Shown,
                "registration",
            )
            .process(key(10))
            .session("11111111-2222-4333-8444-555555555555")
            .row("claude:row"),
            Verdict::new(
                Provider::Claude,
                "registration 99.json",
                VerdictStatus::Rejected,
                "stale",
            )
            .session("22222222-2222-4333-8444-555555555555"),
        ]
    }

    #[test]
    fn json_report_is_versioned_filtered_and_keeps_string_identities() {
        let mut snapshot = Snapshot::empty();
        snapshot
            .diagnostics
            .push(Diagnostic::info("synthetic", "gap"));
        let mut verdicts = sample();
        verdicts[0].process = Some(ProcessKey {
            pid: 10,
            started: 133_456_789_012_345_678,
        });
        let all = report(&snapshot, &verdicts, None);
        assert_eq!(all.schema_version, crate::wire::SCHEMA_VERSION);
        assert_eq!(all.verdicts.len(), verdicts.len());
        assert_eq!(all.diagnostics.len(), 1);
        let one = report(&snapshot, &verdicts, Some("11111111"));
        assert_eq!(one.verdicts.len(), 1);
        let value = serde_json::to_value(&one).unwrap();
        assert_eq!(
            value["verdicts"][0]["process"]["started"],
            "133456789012345678"
        );
    }

    #[test]
    fn filters_by_row_session_prefix_or_pid() {
        let snapshot = Snapshot::empty();
        let verdicts = sample();
        for filter in ["claude:row", "11111111", "10"] {
            let rows: Vec<_> = report(&snapshot, &verdicts, Some(filter))
                .verdicts
                .into_iter()
                .map(|v| v.row_id)
                .collect();
            assert_eq!(rows, [Some("claude:row".to_owned())], "{filter}");
        }
        assert!(
            report(&snapshot, &verdicts, Some("33333333"))
                .verdicts
                .is_empty()
        );
    }
}
