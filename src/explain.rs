//! `ttam explain`: why each provider candidate is shown, rejected or
//! unknown, plus missing or unreadable sources. Plain text or a versioned JSON
//! report, passive, and built from the same collection as every other mode.
//! Command lines and content are never printed; candidates are identified by
//! PID, creation token and IDs.

use crate::model::{Diagnostic, HomeInfo, Provider, Severity, Snapshot, Verdict, VerdictStatus};
use serde::Serialize;
use std::fmt::Write;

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

/// Groups of at least this many identical identity-only verdicts print once.
const GROUP_AT: usize = 3;

/// The text of `ttam explain` for the pass that made `snapshot` and
/// `verdicts`. Each home is described as that pass saw it.
pub fn render(
    snapshot: &Snapshot,
    verdicts: &[Verdict],
    filter: Option<&str>,
) -> Result<String, String> {
    let selected: Vec<&Verdict> = verdicts.iter().filter(|v| matches(v, filter)).collect();
    if let Some(id) = filter
        && selected.is_empty()
    {
        return Err(format!(
            "no {} candidate matches {id:?} (use a row ID, a session ID or prefix, or a PID)",
            crate::providers::joined_where(Provider::sessions_collected, |spec| spec.label, "or")
        ));
    }
    let mut out = String::new();
    let count = |status| selected.iter().filter(|v| v.status == status).count();
    let _ = writeln!(out, "TTAM explain — passive observation");
    let _ = writeln!(
        out,
        "Platform: {} / {} | collection: {} ms",
        std::env::consts::OS,
        std::env::consts::ARCH,
        snapshot.collection_ms
    );
    let _ = writeln!(
        out,
        "Candidates: {} ({} shown, {} rejected, {} unknown){}",
        selected.len(),
        count(VerdictStatus::Shown),
        count(VerdictStatus::Rejected),
        count(VerdictStatus::Unknown),
        filter
            .map(|f| format!(" matching {f:?}"))
            .unwrap_or_default()
    );
    for provider in Provider::ALL {
        let mut items: Vec<&Verdict> = selected
            .iter()
            .copied()
            .filter(|v| v.provider == provider)
            .collect();
        let _ = writeln!(out, "\n{}", provider.label());
        if !provider.sessions_collected() {
            let _ = writeln!(out, "  sessions are not collected; only plan usage is read");
            continue;
        }
        if items.is_empty() {
            let _ = writeln!(out, "  no candidates observed");
            continue;
        }
        items.sort_by_key(|v| {
            (
                match v.status {
                    VerdictStatus::Shown => 0,
                    VerdictStatus::Unknown => 1,
                    VerdictStatus::Rejected => 2,
                },
                v.process.map(|p| p.pid),
                v.session_id.clone(),
                v.subject.clone(),
            )
        });
        let mut grouped: Vec<(&Verdict, Vec<u32>)> = Vec::new();
        for verdict in items {
            let groupable = verdict.session_id.is_none()
                && verdict.row_id.is_none()
                && verdict.details.is_empty();
            if groupable
                && let Some((_, pids)) = grouped.iter_mut().find(|(g, _)| {
                    g.session_id.is_none()
                        && g.row_id.is_none()
                        && g.details.is_empty()
                        && g.status == verdict.status
                        && g.subject == verdict.subject
                        && g.reason == verdict.reason
                })
            {
                pids.extend(verdict.process.map(|p| p.pid));
                continue;
            }
            grouped.push((
                verdict,
                verdict.process.map(|p| p.pid).into_iter().collect(),
            ));
        }
        for (verdict, pids) in grouped {
            if pids.len() >= GROUP_AT {
                let _ = writeln!(
                    out,
                    "  {:<9} {} ×{}  pids {}",
                    verdict.status.label(),
                    verdict.subject,
                    pids.len(),
                    pids.iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                let _ = writeln!(out, "            why: {}", verdict.reason);
                continue;
            }
            for pid in pids_or_once(&pids) {
                write_verdict(&mut out, verdict, pid);
            }
        }
    }
    let _ = writeln!(out, "\nSources");
    for provider in Provider::ALL {
        let homes: Vec<&HomeInfo> = snapshot
            .homes
            .iter()
            .filter(|home| home.provider == provider)
            .collect();
        if homes.is_empty() {
            let _ = writeln!(out, "  {}: no home found", provider.label());
        }
        for home in homes {
            let state = match home.present {
                None => "could not be looked at",
                Some(false) => "not present",
                Some(true) => "present",
            };
            let _ = writeln!(
                out,
                "  {} home {:?} ({}): {state}",
                provider.label(),
                home.label,
                home.path,
            );
        }
    }
    let _ = writeln!(out, "\nCoverage diagnostics");
    if snapshot.diagnostics.is_empty() {
        let _ = writeln!(out, "  none reported by this observation");
    }
    let mut seen = std::collections::HashSet::new();
    for d in &snapshot.diagnostics {
        if !seen.insert((&d.source, &d.message)) {
            continue;
        }
        let severity = match d.severity {
            Severity::Info => "INFO",
            Severity::Warning => "WARN",
            Severity::Error => "ERROR",
        };
        let _ = writeln!(out, "  [{severity}] {}: {}", d.source, d.message);
    }
    Ok(out)
}

fn pids_or_once(pids: &[u32]) -> Vec<Option<u32>> {
    if pids.len() <= 1 {
        vec![pids.first().copied()]
    } else {
        pids.iter().copied().map(Some).collect()
    }
}

fn write_verdict(out: &mut String, verdict: &Verdict, pid: Option<u32>) {
    let mut head = format!("  {:<9} {}", verdict.status.label(), verdict.subject);
    if let Some(key) = verdict
        .process
        .filter(|k| Some(k.pid) == pid || pid.is_none())
    {
        let _ = write!(head, "  pid {} (created {})", key.pid, key.started);
    } else if let Some(pid) = pid {
        let _ = write!(head, "  pid {pid}");
    }
    if let Some(session) = &verdict.session_id {
        let _ = write!(head, "  session {session}");
    }
    let _ = writeln!(out, "{head}");
    let _ = writeln!(out, "            why: {}", verdict.reason);
    for detail in &verdict.details {
        let _ = writeln!(out, "            {detail}");
    }
    if let Some(row) = &verdict.row_id {
        let _ = writeln!(out, "            row: {row}");
    }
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
    use crate::model::{Home, PerProvider, ProcessKey};

    fn sample() -> Vec<Verdict> {
        let key = |pid| ProcessKey { pid, started: 7 };
        let mut verdicts = vec![
            Verdict::new(
                Provider::Claude,
                "session",
                VerdictStatus::Shown,
                "registration",
            )
            .process(key(10))
            .session("11111111-2222-4333-8444-555555555555")
            .row("claude:row")
            .detail("capacity 1000000 (documented model table)"),
            Verdict::new(
                Provider::Claude,
                "registration 99.json",
                VerdictStatus::Rejected,
                "stale",
            )
            .session("22222222-2222-4333-8444-555555555555"),
        ];
        for pid in [20, 21, 22] {
            verdicts.push(
                Verdict::new(
                    Provider::Claude,
                    "process",
                    VerdictStatus::Rejected,
                    "desktop",
                )
                .process(key(pid)),
            );
        }
        verdicts
    }

    #[test]
    fn renders_every_status_groups_identity_only_rejections_and_sources() {
        let snapshot = Snapshot::empty();
        let text = render(&snapshot, &sample(), None).unwrap();
        assert!(text.contains("Candidates: 5 (1 shown, 4 rejected, 0 unknown)"));
        assert!(text.contains("SHOWN     session  pid 10 (created 7)"));
        assert!(text.contains("capacity 1000000"));
        assert!(text.contains("REJECTED  registration 99.json  session 2222"));
        assert!(text.contains("process ×3  pids 20, 21, 22"));
        assert!(text.contains("Codex\n  no candidates observed"));
        assert!(text.contains("Claude: no home found"));
    }

    /// A snapshot of a pass that listed `homes` and saw nothing else.
    fn with_homes(homes: &PerProvider<Vec<Home>>) -> Snapshot {
        let mut snapshot = Snapshot::empty();
        snapshot.homes = crate::collector::home_infos(homes, &mut crate::homes::Looks::default());
        snapshot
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
    fn filters_by_row_session_prefix_or_pid_and_reports_no_match() {
        let snapshot = Snapshot::empty();
        let verdicts = sample();
        for filter in ["claude:row", "11111111", "10"] {
            let text = render(&snapshot, &verdicts, Some(filter)).unwrap();
            assert!(text.contains("Candidates: 1 (1 shown"), "{filter}: {text}");
        }
        assert!(render(&snapshot, &verdicts, Some("33333333")).is_err());
    }

    /// A home is described as the pass saw it, whatever is at its path when
    /// the text is made.
    #[test]
    fn a_home_is_described_as_the_pass_saw_it() {
        let dir = tempfile::tempdir().unwrap();
        let home = |label: &str, path: std::path::PathBuf| Home {
            label: label.into(),
            path,
            origin: crate::model::Origin::Named,
        };
        let mut homes = PerProvider::<Vec<Home>>::default();
        std::fs::create_dir_all(dir.path().join("here").join("sessions")).unwrap();
        homes[Provider::Claude] = vec![
            home("here", dir.path().join("here")),
            home("later", dir.path().join("later")),
            home("share", dir.path().join("share").join("claude")),
        ];
        let snapshot = with_homes(&homes);
        std::fs::remove_dir_all(dir.path().join("here")).unwrap();
        std::fs::create_dir_all(dir.path().join("later").join("sessions")).unwrap();
        std::fs::create_dir_all(dir.path().join("share").join("claude")).unwrap();
        let text = render(&snapshot, &[], None).unwrap();
        let line = |label: &str| {
            text.lines()
                .find(|line| line.contains(&format!("Claude home {label:?}")))
                .unwrap()
        };
        assert!(line("here").ends_with(": present"), "{text}");
        assert!(line("later").ends_with(": not present"), "{text}");
        assert!(
            line("share").ends_with(": could not be looked at"),
            "{text}"
        );
    }
}
