//! The one-shot commands that print a report: `--once`, `--json`, `doctor`,
//! `explain` and `usage`. Each collects with what it reads watched, and
//! writes only once its collection has ended (see [`ttam_core::watch::one_shot`]),
//! so a command that gives up has written nothing.

use crate::config::Config;
use anyhow::Result;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write;
use std::sync::Arc;
use ttam_core::collector::Collector;
use ttam_core::live_usage::Admission;
use ttam_core::model::{
    Diagnostic, HomeInfo, Provider, Severity, Snapshot, Verdict, VerdictStatus, line_text,
};
use ttam_core::usage::UsageReport;
use ttam_core::watch::{GIVE_UP, Watch, collecting, one_shot};

/// What a snapshot command prints.
pub enum Report {
    /// The snapshot as text: `--once` or output that is not a terminal.
    Text,
    /// `--json`.
    Json,
    /// `doctor`.
    Doctor,
    /// `explain`, for the candidates `filter` matches, or every one.
    Explain { filter: Option<String>, json: bool },
}

/// What a snapshot command has collected, to be printed.
enum Collected {
    Snapshot(Box<Snapshot>),
    /// `explain --json`'s report.
    Report(Box<ttam_core::explain::ExplainReport>),
    /// What text `explain` shows: the pass and its verdicts.
    Explained {
        snapshot: Box<Snapshot>,
        verdicts: Vec<ttam_core::model::Verdict>,
    },
}

/// Collect once, with the configuration `load` reads, and print `report`
/// on `out`.
pub fn snapshot(
    watch: &Arc<Watch>,
    load: impl FnOnce() -> Result<Config>,
    report: Report,
    out: &mut dyn Write,
) -> Result<()> {
    let collected = one_shot(watch, GIVE_UP, || {
        collecting(|| -> Result<_> {
            let mut settings = load()?.settings;
            settings.live_usage = Some(settings.live_usage_for(false));
            let mut collector = Collector::new(settings, Admission::AtOnce);
            let snapshot = collector.collect_once();
            let collected = match &report {
                Report::Explain { filter, json: true } => Collected::Report(Box::new(
                    ttam_core::explain::report(&snapshot, collector.verdicts(), filter.as_deref()),
                )),
                Report::Explain { json: false, .. } => Collected::Explained {
                    verdicts: collector.verdicts().to_vec(),
                    snapshot: Box::new(snapshot),
                },
                _ => Collected::Snapshot(Box::new(snapshot)),
            };
            // Ending the account queries waits for their workers.
            drop(collector);
            Ok(collected)
        })
    })?;
    match collected {
        Collected::Snapshot(snapshot) => print(&snapshot, &report, out),
        Collected::Report(report) => {
            serde_json::to_writer_pretty(&mut *out, &report)?;
            Ok(writeln!(out)?)
        }
        Collected::Explained { snapshot, verdicts } => {
            let filter = match &report {
                Report::Explain { filter, .. } => filter.as_deref(),
                _ => None,
            };
            let text =
                explain_text(&snapshot, &verdicts, filter).map_err(|e| anyhow::anyhow!(e))?;
            Ok(write!(out, "{text}")?)
        }
    }
}

/// Print `snapshot` as `report` says on `out`.
pub fn print(snapshot: &Snapshot, report: &Report, out: &mut dyn Write) -> Result<()> {
    match report {
        Report::Json => {
            serde_json::to_writer_pretty(&mut *out, snapshot)?;
            writeln!(out)?;
        }
        Report::Doctor => {
            write!(out, "{}", doctor_text(snapshot))?;
        }
        Report::Text | Report::Explain { .. } => {
            write!(out, "{}", crate::ui::format_once(snapshot))?;
        }
    }
    Ok(())
}

fn severity(d: &Diagnostic) -> &'static str {
    match d.severity {
        Severity::Info => "INFO",
        Severity::Warning => "WARN",
        Severity::Error => "ERROR",
    }
}

fn note(d: &Diagnostic) -> String {
    line_text(&format!(
        "{}: {}",
        crate::ui::source_name(&d.source),
        d.message
    ))
}

/// `ttam usage`: read the accounts, with the configuration `load` reads and
/// live unless `cached`, and print them on `out`.
pub fn usage(
    watch: &Arc<Watch>,
    load: impl FnOnce() -> Result<Config>,
    cached: bool,
    json: bool,
    out: &mut dyn Write,
) -> Result<()> {
    let report = one_shot(watch, GIVE_UP, || {
        collecting(|| -> Result<_> {
            let mut settings = load()?.settings;
            let live = !cached && settings.live_usage_for(true);
            Ok(ttam_core::usage::collect(&mut settings, live))
        })
    })?;
    print_usage(&report, json, out)
}

/// Print `report` on `out`, and exit with [`ttam_core::usage::EXIT_NO_READING`]
/// when it is not complete.
pub fn print_usage(report: &UsageReport, json: bool, out: &mut dyn Write) -> Result<()> {
    if json {
        serde_json::to_writer_pretty(&mut *out, report)?;
        writeln!(out)?;
    } else {
        write!(
            out,
            "{}",
            crate::ui::format_usage(&report.account_usage, &report.homes, report.captured_at_ms)
        )?;
        // Coverage gaps that can leave an account out or unread go to stderr;
        // the JSON report has them all.
        for d in report
            .diagnostics
            .iter()
            .filter(|d| d.severity != Severity::Info)
        {
            eprintln!("ttam: {}", note(d));
        }
    }
    out.flush()?;
    if !report.complete() {
        std::process::exit(ttam_core::usage::EXIT_NO_READING);
    }
    Ok(())
}

/// The text of `ttam doctor`: the homes of the pass that made `snapshot`, how
/// many sessions of each are shown, and its notes.
fn doctor_text(snapshot: &Snapshot) -> String {
    let mut out = Lines::default();
    let sessions = snapshot.agents.iter().filter(|a| a.parent_id.is_none());
    let sessions = sessions.count();
    out.line("TTAM doctor — passive observation");
    out.line(platform(snapshot));
    out.line(format_args!(
        "Sessions: {sessions} | subagents: {} | helpers: {}",
        snapshot.agents.len() - sessions,
        snapshot.helpers.len()
    ));
    write_sources(&mut out, snapshot);
    write_coverage(&mut out, snapshot);
    out.line("");
    out.line("`ttam explain` says why each candidate is shown, rejected or unknown.");
    out.0
}

/// Groups of at least this many identical identity-only verdicts print once.
const GROUP_AT: usize = 3;

/// The text of `ttam explain` for the pass that made `snapshot` and
/// `verdicts`. Each home is described as that pass saw it.
pub fn explain_text(
    snapshot: &Snapshot,
    verdicts: &[Verdict],
    filter: Option<&str>,
) -> Result<String, String> {
    let selected: Vec<&Verdict> = verdicts
        .iter()
        .filter(|v| ttam_core::explain::matches(v, filter))
        .collect();
    if let Some(id) = filter
        && selected.is_empty()
    {
        return Err(format!(
            "no {} candidate matches {id:?} (use a row ID, a session ID or prefix, or a PID)",
            ttam_core::providers::joined(|spec| spec.label, "or")
        ));
    }
    let mut out = Lines::default();
    let count = |status| selected.iter().filter(|v| v.status == status).count();
    out.line("TTAM explain — passive observation");
    out.line(platform(snapshot));
    out.line(format_args!(
        "Candidates: {} ({} shown, {} rejected, {} unknown){}",
        selected.len(),
        count(VerdictStatus::Shown),
        count(VerdictStatus::Rejected),
        count(VerdictStatus::Unknown),
        filter
            .map(|f| format!(" matching {f:?}"))
            .unwrap_or_default()
    ));
    for provider in Provider::ALL {
        out.line("");
        out.line(provider.label());
        let homes = snapshot.homes.iter().filter(|h| h.provider == provider);
        write_candidates(
            &mut out,
            selected.iter().copied().filter(|v| v.provider == provider),
            &homes.collect::<Vec<_>>(),
        );
    }
    write_sources(&mut out, snapshot);
    write_coverage(&mut out, snapshot);
    Ok(out.0)
}

fn platform(snapshot: &Snapshot) -> String {
    format!(
        "Platform: {} / {} | collection: {} ms",
        std::env::consts::OS,
        std::env::consts::ARCH,
        snapshot.collection_ms
    )
}

/// A report whose lines each stay one, whatever the names in them hold.
#[derive(Default)]
struct Lines(String);

impl Lines {
    fn line(&mut self, line: impl std::fmt::Display) {
        self.0 += &line_text(&line.to_string());
        self.0.push('\n');
    }
}

/// Whether two verdicts are the same apart from which process they name, and
/// have nothing to say of a session.
fn alike(a: &Verdict, b: &Verdict) -> bool {
    let bare = |v: &Verdict| v.session_id.is_none() && v.row_id.is_none() && v.details.is_empty();
    bare(a)
        && bare(b)
        && (a.status, &a.subject, &a.reason) == (b.status, &b.subject, &b.reason)
        && a.home_id == b.home_id
        && a.process.is_some() == b.process.is_some()
}

/// The candidates of one provider: those shown, then the unknown and the
/// rejected ones. One with a `home_id` shows that home's label, when the
/// provider has several `homes`.
fn write_candidates<'a>(
    out: &mut Lines,
    verdicts: impl Iterator<Item = &'a Verdict>,
    homes: &[&HomeInfo],
) {
    let mut verdicts: Vec<_> = verdicts.collect();
    if verdicts.is_empty() {
        out.line("  no candidates observed");
    }
    verdicts.sort_by_key(|v| {
        let status = match v.status {
            VerdictStatus::Shown => 0,
            VerdictStatus::Unknown => 1,
            VerdictStatus::Rejected => 2,
        };
        let pid = v.process.map(|p| p.pid);
        (status, pid, v.session_id.clone(), v.subject.clone())
    });
    let mut groups: Vec<Vec<&Verdict>> = Vec::new();
    for verdict in verdicts {
        match groups.iter_mut().find(|group| alike(group[0], verdict)) {
            Some(group) => group.extend(verdict.process.map(|_| verdict)),
            None => groups.push(vec![verdict]),
        }
    }
    for group in groups {
        let home = homes
            .iter()
            .find(|home| homes.len() > 1 && group[0].home_id.as_ref() == Some(&home.id))
            .map(|home| format!("  home {:?}", home.label))
            .unwrap_or_default();
        if group.len() < GROUP_AT {
            for verdict in group {
                write_verdict(out, verdict, &home);
            }
            continue;
        }
        let (verdict, processes) = (group[0], group.iter().filter_map(|v| v.process));
        let pids: Vec<_> = processes.map(|key| key.pid.to_string()).collect();
        out.line(format_args!(
            "  {:<9} {} ×{}  pids {}{home}",
            verdict.status.label(),
            verdict.subject,
            pids.len(),
            pids.join(", ")
        ));
        out.line(format_args!("            why: {}", verdict.reason));
    }
}

/// The homes of each provider, whether they are there, and how many sessions
/// of each are shown.
fn write_sources(out: &mut Lines, snapshot: &Snapshot) {
    out.line("");
    out.line("Sources");
    for provider in Provider::ALL {
        let label = provider.label();
        let homes = snapshot.homes.iter().filter(|h| h.provider == provider);
        let mut homes = homes.peekable();
        if homes.peek().is_none() {
            out.line(format_args!("  {label}: no home found"));
        }
        for home in homes {
            let state = match home.present {
                None => "could not be looked at",
                Some(false) => "not present",
                Some(true) => "present",
            };
            let sessions = snapshot.agents.iter().filter(|a| a.home_id == home.id);
            let shown = match sessions.filter(|a| a.parent_id.is_none()).count() {
                0 if home.present != Some(true) => String::new(),
                0 => ", no session shown".into(),
                1 => ", 1 session shown".into(),
                n => format!(", {n} sessions shown"),
            };
            out.line(format_args!(
                "  {label} home {:?} ({}): {state}{shown}",
                home.label, home.path
            ));
        }
    }
}

/// Each note of the pass once, gaps first.
fn write_coverage(out: &mut Lines, snapshot: &Snapshot) {
    out.line("");
    out.line("Coverage diagnostics");
    if snapshot.diagnostics.is_empty() {
        out.line("  none reported by this observation");
    }
    let mut seen = HashSet::new();
    for d in crate::ui::sorted_diagnostics(snapshot) {
        if seen.insert((&d.source, &d.message)) {
            out.line(format_args!("  [{}] {}", severity(d), note(d)));
        }
    }
}

fn write_verdict(out: &mut Lines, verdict: &Verdict, home: &str) {
    let mut head = format!("  {:<9} {}", verdict.status.label(), verdict.subject);
    if let Some(key) = verdict.process {
        let _ = write!(head, "  pid {} (created {})", key.pid, key.started);
    }
    if let Some(session) = &verdict.session_id {
        let _ = write!(head, "  session {session}");
    }
    out.line(head + home);
    out.line(format_args!("            why: {}", verdict.reason));
    for detail in &verdict.details {
        out.line(format_args!("            {detail}"));
    }
    if let Some(row) = &verdict.row_id {
        out.line(format_args!("            row: {row}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use ttam_core::model::{Agent, Home, PerProvider, ProcessKey};
    use ttam_core::watch::EXIT_GAVE_UP;
    use ttam_core::watch::test_support::{after_begin, child, child_case, stand_still, until};

    /// A configuration with no home, which reads nothing of the machine.
    fn config() -> Config {
        Config::unsaved(ttam_core::settings::Settings {
            homes: Default::default(),
            interval: Duration::from_secs(1),
            diagnostics: vec![],
            live_usage: Some(false),
            keychain: false,
            requests: true,
            programs: true,
            queries: Default::default(),
        })
    }

    /// Run the command `case` names, printing on `out`.
    fn command(case: &str, watch: &Arc<Watch>, out: &mut dyn Write) -> Result<()> {
        let load = || Ok(config());
        let explain = |json| Report::Explain { filter: None, json };
        match case {
            "usage" => usage(watch, load, true, false, out),
            "usage --json" => usage(watch, load, true, true, out),
            "--once" => snapshot(watch, load, Report::Text, out),
            "--json" => snapshot(watch, load, Report::Json, out),
            "doctor" => snapshot(watch, load, Report::Doctor, out),
            "explain" => snapshot(watch, load, explain(false), out),
            "explain --json" => snapshot(watch, load, explain(true), out),
            _ => unreachable!("{case}"),
        }
    }

    /// Each report command that stands still past the limit in its
    /// collection gives up, says so on standard error, and has written
    /// nothing on standard output.
    #[test]
    fn a_report_command_that_gives_up_has_written_nothing() {
        for case in [
            "--once",
            "--json",
            "doctor",
            "explain",
            "explain --json",
            "usage",
            "usage --json",
        ] {
            let out = child("once::tests::held_child", case);
            let (stdout, stderr) = (
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            assert_eq!(out.status.code(), Some(EXIT_GAVE_UP), "{case}: {stderr}");
            assert!(
                stderr.contains("ttam: gave up after 30 s waiting for the process list\n"),
                "{case}: {stderr}"
            );
            assert_eq!(after_begin(&stdout), "", "{case}");
        }
    }

    #[test]
    #[ignore = "a child of a_report_command_that_gives_up_has_written_nothing"]
    fn held_child() {
        let Some(case) = child_case() else { return };
        ttam_core::platform::test_support::NO_PROCESSES.set(true);
        let watch = Watch::new();
        stand_still(&watch, "the process list", GIVE_UP, false);
        ttam_core::watch::test_support::begin();
        command(&case, &watch, &mut std::io::stdout()).unwrap();
    }

    /// A consumer that does not read the output for longer than the limit
    /// gets all of it, and the command ends with code 0: the output is
    /// written once collection has ended, where nothing gives up.
    #[test]
    fn a_report_whose_output_is_not_read_for_long_is_written_whole() {
        let dir = tempfile::tempdir().unwrap();
        let written = dir.path().join("out");
        let out = child("once::tests::unread_child", written.to_str().unwrap());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&written).unwrap()).unwrap();
        assert_eq!(json["schema_version"], ttam_core::wire::SCHEMA_VERSION);
    }

    #[test]
    #[ignore = "a child of a_report_whose_output_is_not_read_for_long_is_written_whole"]
    fn unread_child() {
        /// Output whose consumer reads nothing for twice the limit, on the
        /// controlled clock, before it takes the first bytes.
        struct Unread<'a> {
            watch: &'a Watch,
            file: std::fs::File,
            read: bool,
        }
        impl Write for Unread<'_> {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if !std::mem::replace(&mut self.read, true) {
                    self.watch.expire(GIVE_UP * 2);
                    until("the write stood in a mark", || {
                        self.watch.still(Duration::ZERO).is_none()
                    });
                }
                self.file.write(data)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.file.flush()
            }
        }
        let Some(written) = child_case() else { return };
        ttam_core::platform::test_support::NO_PROCESSES.set(true);
        let watch = Watch::new();
        let mut out = Unread {
            watch: &watch,
            file: std::fs::File::create(written).unwrap(),
            read: false,
        };
        command("--json", &watch, &mut out).unwrap();
    }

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
        let text = explain_text(&snapshot, &sample(), None).unwrap();
        assert!(text.contains("Candidates: 5 (1 shown, 4 rejected, 0 unknown)"));
        assert!(text.contains("SHOWN     session  pid 10 (created 7)"));
        assert!(text.contains("row: claude:row"));
        assert!(text.contains("capacity 1000000"));
        assert!(text.contains("REJECTED  registration 99.json  session 2222"));
        assert!(text.contains("process ×3  pids 20, 21, 22\n            why: desktop"));
        assert!(text.contains("Codex\n  no candidates observed"));
        assert!(text.contains("Claude: no home found"));
        assert!(text.contains("Coverage diagnostics\n  none reported"));
    }

    /// Fewer than three alike are listed one by one, each with its own process.
    /// One that has a session or no process is not alike to the others.
    #[test]
    fn fewer_than_three_alike_are_listed_one_by_one() {
        let bare = |pid| {
            Verdict::new(
                Provider::Codex,
                "process",
                VerdictStatus::Rejected,
                "a helper",
            )
            .process(ProcessKey {
                pid,
                started: 90 - u64::from(pid),
            })
        };
        let session = |pid| bare(pid).session("synthetic");
        let mut without = bare(30);
        without.process = None;
        for verdicts in [
            vec![bare(30), bare(31)],
            vec![without, bare(31), bare(32)],
            vec![session(30), bare(31), bare(32)],
            vec![bare(30), bare(31), session(32)],
            vec![session(30), session(31), session(32)],
        ] {
            let text = explain_text(&Snapshot::empty(), &verdicts, None).unwrap();
            for key in verdicts.iter().filter_map(|verdict| verdict.process) {
                let (pid, started) = (key.pid, key.started);
                let line = format!("  REJECTED  process  pid {pid} (created {started})");
                assert!(text.contains(&line), "{text}");
            }
        }
    }

    /// A candidate that names one of a provider's two homes shows its label,
    /// and those of two homes are not alike. One that names none has no label.
    #[test]
    fn a_candidate_names_its_home_where_the_provider_has_two() {
        let home = |provider: Provider, label: &str| HomeInfo {
            id: format!("{}-{label}", provider.id()),
            label: label.into(),
            path: label.into(),
            provider,
            present: Some(true),
        };
        let mut snapshot = Snapshot::empty();
        let (claude, codex) = (Provider::Claude, Provider::Codex);
        snapshot.homes = vec![home(claude, "a"), home(claude, "b"), home(codex, "c")];
        let seen = |home: usize, subject: &str, pid: Option<u32>| {
            let home = &snapshot.homes[home];
            let status = VerdictStatus::Unknown;
            let mut verdict = Verdict::new(home.provider, subject, status, "a gap");
            verdict.home_id = Some(home.id.clone());
            verdict.process = pid.map(|pid| ProcessKey { pid, started: 7 });
            verdict
        };
        let mut supervisor = seen(0, "process", Some(25));
        supervisor.home_id = None;
        let verdicts = [
            supervisor,
            seen(0, "registration", None),
            seen(1, "registration", None),
            seen(0, "process", Some(20)),
            seen(1, "process", Some(21)),
            seen(1, "process", Some(22)),
            seen(1, "process", Some(23)),
            seen(2, "process", Some(24)),
        ];
        let text = explain_text(&snapshot, &verdicts, None).unwrap();
        for line in [
            "registration  home \"a\"",
            "registration  home \"b\"",
            "process  pid 20 (created 7)  home \"a\"",
            "process ×3  pids 21, 22, 23  home \"b\"",
            "process  pid 24 (created 7)",
            "process  pid 25 (created 7)",
        ] {
            assert!(text.contains(&format!("  UNKNOWN   {line}\n")), "{text}");
        }
    }

    /// What is shown comes first and what is rejected last. Candidates of
    /// another status, subject or reason are not grouped, and a note that two
    /// readers gave is said once.
    #[test]
    fn candidates_are_in_order_and_a_note_is_said_once() {
        use VerdictStatus::{Rejected, Shown, Unknown};
        let verdicts = [
            (3, "process", Rejected, "a helper"),
            (4, "process", Rejected, "no prompt"),
            (5, "process", Rejected, "a helper"),
            (6, "native child", Rejected, "a helper"),
            (7, "process", Unknown, "a helper"),
            (8, "process", Shown, "a helper"),
        ]
        .map(|(pid, subject, status, reason)| {
            Verdict::new(Provider::Grok, subject, status, reason)
                .process(ProcessKey { pid, started: 1 })
        });
        let mut snapshot = Snapshot::empty();
        snapshot.diagnostics = vec![Diagnostic::warning("grok", "A gap."); 2];
        let text = explain_text(&snapshot, &verdicts, None).unwrap();
        let pids = [8, 7, 3, 5, 4, 6].map(|pid| text.find(&format!("pid {pid} (")).unwrap());
        assert!(pids.is_sorted(), "{text}");
        assert!(
            text.ends_with("\nCoverage diagnostics\n  [WARN] grok: A gap.\n"),
            "{text}"
        );
    }

    #[test]
    fn no_name_or_note_in_a_report_steers_the_terminal() {
        let hostile = "a\u{1b}]0;b\u{7}\r\n\u{202e}c";
        let mut snapshot = Snapshot::empty();
        let gap = Diagnostic::warning(hostile, hostile);
        snapshot.diagnostics.push(gap);
        let shown = VerdictStatus::Shown;
        let verdict = Verdict::new(Provider::Claude, hostile, shown, hostile).detail(hostile);
        let mut doctor = Vec::new();
        print(&snapshot, &Report::Doctor, &mut doctor).unwrap();
        let explained = explain_text(&snapshot, &[verdict], None).unwrap();
        for (text, names) in [(String::from_utf8(doctor).unwrap(), 2), (explained, 5)] {
            assert_eq!(text.matches("a ]0;b   c").count(), names, "{text:?}");
        }
    }

    /// A snapshot of a pass that listed `homes` and saw nothing else.
    fn with_homes(homes: &PerProvider<Vec<Home>>) -> Snapshot {
        let mut snapshot = Snapshot::empty();
        snapshot.homes =
            ttam_core::collector::home_infos(homes, &mut ttam_core::homes::Looks::default());
        snapshot
    }

    #[test]
    fn filters_by_row_session_prefix_or_pid_and_reports_no_match() {
        let snapshot = Snapshot::empty();
        let verdicts = sample();
        for filter in ["claude:row", "11111111", "10"] {
            let text = explain_text(&snapshot, &verdicts, Some(filter)).unwrap();
            assert!(text.contains("Candidates: 1 (1 shown"), "{filter}: {text}");
        }
        assert!(explain_text(&snapshot, &verdicts, Some("33333333")).is_err());
    }

    /// `doctor` lists the homes of every provider with the sessions shown of
    /// each, not their subagents, and then each note once, gaps first.
    #[test]
    fn doctor_lists_each_home_with_its_sessions_and_the_gaps_first() {
        let mut snapshot = ttam_core::demo::snapshot();
        let kept = |a: &Agent| match a.provider {
            Provider::Codex => a.id == "codex-work-api",
            _ => a.id != "agy-uploader",
        };
        snapshot.agents.retain(kept);
        snapshot.homes[2].present = Some(false);
        let gap = || Diagnostic::warning("codex:codex-work", "A gap.");
        snapshot.diagnostics = vec![Diagnostic::info("demo", "Good to know."), gap(), gap()];
        let mut text = Vec::new();
        print(&snapshot, &Report::Doctor, &mut text).unwrap();
        let text = String::from_utf8(text).unwrap();
        let (_, report) = text.split_once(" ms\n").unwrap();
        assert_eq!(
            report,
            r#"Sessions: 7 | subagents: 4 | helpers: 5

Sources
  Claude home "claude" (/home/demo/.claude): present, 5 sessions shown
  Codex home "codex-work" (/home/demo/.codex-work): present, 1 session shown
  Codex home "codex-personal" (/home/demo/.codex-personal): not present
  Antigravity home "antigravity-cli" (/home/demo/.gemini/antigravity-cli): present, 1 session shown
  Cursor: no home found
  Grok: no home found

Coverage diagnostics
  [WARN] codex-work: A gap.
  [INFO] demo: Good to know.

`ttam explain` says why each candidate is shown, rejected or unknown.
"#
        );
    }

    /// A home is described as the pass saw it, whatever is at its path when
    /// the text is made.
    #[test]
    fn a_home_is_described_as_the_pass_saw_it() {
        let dir = tempfile::tempdir().unwrap();
        let home = |label: &str, path: std::path::PathBuf| Home {
            label: label.into(),
            path,
            origin: ttam_core::model::Origin::Named,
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
        let text = explain_text(&snapshot, &[], None).unwrap();
        let line = |label: &str| {
            text.lines()
                .find(|line| line.contains(&format!("Claude home {label:?}")))
                .unwrap()
        };
        assert!(
            line("here").ends_with(": present, no session shown"),
            "{text}"
        );
        assert!(line("later").ends_with(": not present"), "{text}");
        assert!(
            line("share").ends_with(": could not be looked at"),
            "{text}"
        );
    }
}
