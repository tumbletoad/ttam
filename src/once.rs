//! The one-shot commands that print a report: `--once`, `--json`, `doctor`,
//! `explain` and `usage`. Each collects with what it reads watched, and
//! writes only once its collection has ended (see [`crate::watch::one_shot`]),
//! so a command that gives up has written nothing.

use crate::collector::Collector;
use crate::config::Config;
use crate::live_usage::Admission;
use crate::model::{Liveness, Severity, Snapshot};
use crate::usage::UsageReport;
use crate::watch::{GIVE_UP, Watch, collecting, one_shot};
use anyhow::Result;
use std::io::Write;
use std::sync::Arc;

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
    Report(Box<crate::explain::ExplainReport>),
    /// What text `explain` shows: the pass and its verdicts.
    Explained {
        snapshot: Box<Snapshot>,
        verdicts: Vec<crate::model::Verdict>,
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
            let mut config = load()?;
            config.live_usage = Some(config.live_usage_for(false));
            let mut collector = Collector::new(config, Admission::AtOnce);
            let snapshot = collector.collect_once();
            let collected = match &report {
                Report::Explain { filter, json: true } => Collected::Report(Box::new(
                    crate::explain::report(&snapshot, collector.verdicts(), filter.as_deref()),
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
            let text = crate::explain::render(&snapshot, &verdicts, filter)
                .map_err(|e| anyhow::anyhow!(e))?;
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
            writeln!(out, "TTAM doctor — passive observation")?;
            writeln!(
                out,
                "Platform: {} / {}",
                std::env::consts::OS,
                std::env::consts::ARCH
            )?;
            writeln!(
                out,
                "Verified loaded sessions: {} | helpers: {} | collection: {} ms",
                snapshot
                    .agents
                    .iter()
                    .filter(|a| a.liveness == Liveness::Confirmed)
                    .count(),
                snapshot.helpers.len(),
                snapshot.collection_ms
            )?;
            writeln!(
                out,
                "Loaded is not the same as working. Context is unavailable unless directly measured."
            )?;
            if snapshot.diagnostics.is_empty() {
                writeln!(out, "No coverage gaps reported by the current observation.")?;
            }
            for d in &snapshot.diagnostics {
                let severity = match d.severity {
                    Severity::Info => "INFO",
                    Severity::Warning => "WARN",
                    Severity::Error => "ERROR",
                };
                writeln!(out, "[{severity}] {}: {}", d.source, d.message)?;
            }
        }
        Report::Text | Report::Explain { .. } => {
            write!(out, "{}", crate::ui::format_once(snapshot))?;
        }
    }
    Ok(())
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
            let mut config = load()?;
            let live = !cached && config.live_usage_for(true);
            Ok(crate::usage::collect(&mut config, live))
        })
    })?;
    print_usage(&report, json, out)
}

/// Print `report` on `out`, and exit with [`crate::usage::EXIT_NO_READING`]
/// when it is not complete.
pub fn print_usage(report: &UsageReport, json: bool, out: &mut dyn Write) -> Result<()> {
    if json {
        serde_json::to_writer_pretty(&mut *out, report)?;
        writeln!(out)?;
    } else {
        write!(
            out,
            "{}",
            crate::ui::format_usage(&report.account_usage, report.captured_at_ms)
        )?;
        // Stdout keeps one line per account. Coverage gaps that can leave an
        // account out or unread go to stderr; the JSON report has them all.
        for d in report
            .diagnostics
            .iter()
            .filter(|d| d.severity != Severity::Info)
        {
            eprintln!("ttam: {}: {}", d.source, d.message);
        }
    }
    out.flush()?;
    if !report.complete() {
        std::process::exit(crate::usage::EXIT_NO_READING);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::EXIT_GAVE_UP;
    use crate::watch::tests::{after_begin, child, child_case, stand_still, until};
    use std::time::Duration;

    /// A configuration with no home, which reads nothing of the machine.
    fn config() -> Config {
        Config {
            homes: Default::default(),
            interval: Duration::from_secs(1),
            diagnostics: vec![],
            theme: "auto".into(),
            live_usage: Some(false),
            keychain: false,
            queries: Default::default(),
            layout: Default::default(),
            loaded_from: None,
            save_path: None,
            file: Default::default(),
        }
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
        crate::platform::tests::NO_PROCESSES.set(true);
        let watch = Watch::new();
        stand_still(&watch, "the process list", GIVE_UP, false);
        crate::watch::tests::begin();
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
        assert_eq!(json["schema_version"], crate::wire::SCHEMA_VERSION);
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
        crate::platform::tests::NO_PROCESSES.set(true);
        let watch = Watch::new();
        let mut out = Unread {
            watch: &watch,
            file: std::fs::File::create(written).unwrap(),
            read: false,
        };
        command("--json", &watch, &mut out).unwrap();
    }
}
