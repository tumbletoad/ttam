mod arguments;
mod events;
mod search;
mod subagents;

use super::super::held::{self, REDISCOVER_AFTER};
use super::fixture::{TS, events, session_kind, set, signals, start, subagent, summary, turn};
use super::*;
use crate::model::{Liveness, Missed};
use serde_json::json;
use std::fs;
use std::sync::atomic::AtomicBool;

const SESSION: &str = "01a20000-0000-7000-8000-000000000001";
const OTHER: &str = "01a20000-0000-7000-8000-000000000002";
const CWD: &str = "/work/synthetic project";
const MODEL: &str = "grok-synthetic";

fn process(pid: u32, args: &[&str]) -> ProcessInfo {
    ProcessInfo {
        cwd: Some("/work/from-cwd".into()),
        started_at_ms: 1_000,
        ..ProcessInfo::new(
            ProcessKey {
                pid,
                started: u64::from(pid) * 10,
            },
            "/home/someone/.grok/bin/grok",
            args.iter().map(|a| (*a).to_owned()).collect(),
        )
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    home: Home,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = fs::canonicalize(dir.path()).unwrap().join(".grok");
        fs::create_dir_all(path.join("sessions")).unwrap();
        // Files beside the folders, as Grok keeps them.
        fs::write(path.join("sessions").join("session_search.sqlite"), b"").unwrap();
        Self {
            _dir: dir,
            home: Home {
                label: "grok".into(),
                path,
                origin: crate::model::Origin::Named,
            },
        }
    }

    fn dir(&self, id: &str) -> PathBuf {
        fixture::dir(&self.home.path, CWD, id)
    }

    /// A session after `turns` ended turns, and a newest one in `phase`.
    fn session(&self, id: &str, title: Option<&str>, phase: Option<&str>) -> PathBuf {
        let dir = self.dir(id);
        summary(&dir, id, CWD, MODEL, title, TS);
        let mut all = start();
        all.extend(turn(MODEL, phase, "2026-11-24T08:01:00.000Z"));
        events(&dir, &all);
        signals(&dir, 1, 12_800, 256_000);
        dir
    }

    fn cli(&self) -> ProcessInfo {
        ProcessInfo {
            provider_home: Some(crate::model::ProcessHome::Resolved(self.home.path.clone())),
            ..process(4100, &["grok"])
        }
    }

    /// A pass in which each session of `holds` is held by its process.
    fn pass(
        &self,
        collector: &mut GrokCollector,
        processes: &[ProcessInfo],
        holds: &[(&str, ProcessKey)],
    ) -> (ProviderResult, Vec<PathBuf>) {
        held::fixture::pass(collector, &self.home, processes, holds, true)
    }
}

#[test]
fn a_held_session_shows_what_its_folder_says() {
    let f = Fixture::new();
    f.session(SESSION, Some("Synthetic task"), None);
    let cli = f.cli();
    let (result, asked) = f.pass(
        &mut GrokCollector::new(),
        std::slice::from_ref(&cli),
        &[(SESSION, cli.key)],
    );
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    let row = &result.agents[0];
    assert_eq!(row.provider, Provider::Grok);
    assert_eq!(row.conversation.session_id, SESSION);
    assert_eq!(row.liveness, Liveness::Confirmed);
    assert_eq!(row.evidence, crate::platform::GROK_OWNER);
    assert_eq!(row.name, "Synthetic task");
    assert_eq!(row.project.as_deref(), Some(CWD));
    assert_eq!(
        (
            row.surface.as_deref(),
            row.model.as_deref(),
            row.effort.as_deref()
        ),
        (Some("cli"), Some(MODEL), Some("high"))
    );
    assert_eq!(row.activity, Activity::Idle);
    assert_eq!(
        (row.usage.context_tokens, row.usage.context_capacity),
        (Some(12_800), Some(256_000))
    );
    assert_eq!(row.last_activity_ms, unix_ms("2026-11-24T08:01:00.000Z"));
    // The session was made after its process started, as `/new` makes one.
    assert_eq!(row.started_at_ms, unix_ms(TS));
    assert_eq!(row.prompt, Prompt::Seen);
    assert!(row.notes.is_empty(), "{:?}", row.notes);
    assert!(
        result
            .verdicts
            .iter()
            .any(|v| v.status == VerdictStatus::Shown)
    );
}

#[test]
fn a_session_before_its_first_prompt_has_no_context_and_shows_no_prompt() {
    let f = Fixture::new();
    let dir = f.dir(SESSION);
    let verbatim = r"\\?\C:\work\synthetic project";
    summary(&dir, SESSION, verbatim, MODEL, None, TS);
    events(&dir, &start());
    let cli = f.cli();
    let (result, _) = f.pass(
        &mut GrokCollector::new(),
        std::slice::from_ref(&cli),
        &[(SESSION, cli.key)],
    );
    let row = &result.agents[0];
    assert!(matches!(row.prompt, Prompt::NotSeen(_)));
    assert_eq!(row.project.as_deref(), Some(r"C:\work\synthetic project"));
    assert_eq!(row.activity, Activity::Unknown);
    assert_eq!(
        (row.usage.context_tokens, row.usage.context_capacity),
        (None, None)
    );
    assert_eq!(row.name, "synthetic project");
}

#[test]
fn a_session_whose_process_exited_or_that_nobody_holds_has_no_row() {
    let f = Fixture::new();
    f.session(SESSION, None, Some("tool_execution"));
    let cli = f.cli();
    // The events end mid-turn, and no process holds them.
    let (result, _) = f.pass(&mut GrokCollector::new(), std::slice::from_ref(&cli), &[]);
    assert!(result.agents.is_empty());
    // A process that exited after the question proves nothing either.
    let (result, _) = f.pass(&mut GrokCollector::new(), &[], &[(SESSION, cli.key)]);
    assert!(result.agents.is_empty());
}

#[test]
fn a_process_of_another_app_is_not_asked_about() {
    let f = Fixture::new();
    f.session(SESSION, None, None);
    let other = ProcessInfo {
        executable: "/tools/claude".into(),
        args: vec!["claude".into()],
        provider_home: None,
        ..f.cli()
    };
    let (result, asked) = f.pass(
        &mut GrokCollector::new(),
        std::slice::from_ref(&other),
        &[(SESSION, other.key)],
    );
    assert!(result.agents.is_empty() && asked.is_empty(), "{asked:?}");
}

#[test]
fn one_process_with_two_sessions_shows_both_through_it() {
    let f = Fixture::new();
    f.session(SESSION, Some("First"), None);
    f.session(OTHER, Some("Second"), Some("streaming_text"));
    let cli = f.cli();
    let (result, _) = f.pass(
        &mut GrokCollector::new(),
        std::slice::from_ref(&cli),
        &[(SESSION, cli.key), (OTHER, cli.key)],
    );
    assert_eq!(result.agents.len(), 2);
    assert!(result.agents.iter().all(|a| a.owner == cli.key));
    let mut snapshot = crate::model::Snapshot::empty();
    crate::collector::absorb(&mut snapshot, &mut Vec::new(), "grok-home".into(), result);
    snapshot
        .owners
        .insert(cli.key, crate::platform::owner_process(&cli));
    let row = snapshot.agents[0].id.clone();
    assert_eq!(
        crate::kill::check_row(&snapshot, &row, &[]).unwrap_err(),
        crate::kill::GROK
    );
}

/// A session is shown while a running process holds its events file, as
/// the system answers it, and not once that process has ended.
#[test]
fn a_session_is_shown_while_a_running_process_holds_its_events_file() {
    let f = Fixture::new();
    let dir = f.session(SESSION, Some("Synthetic task"), None);
    f.session(OTHER, None, None);
    let holder = crate::platform::tests::Holder::start(&[&dir.join("events.jsonl")]);
    let cli = ProcessInfo {
        key: holder.key(),
        ..f.cli()
    };
    let mut collector = GrokCollector::new();
    let stop = AtomicBool::new(false);
    let mut pass = || {
        let homes = crate::homes::PassHomes {
            read: vec![f.home.clone()],
            unknown: Vec::new(),
        };
        let mut results = collector.collect_homes(
            &homes,
            std::slice::from_ref(&cli),
            &stop,
            |files, candidates| {
                crate::platform::file_owners(files, candidates, &Missed::default(), &stop)
            },
        );
        results.pop().expect("the home's result").1
    };
    let result = pass();
    assert_eq!(result.agents.len(), 1, "{:?}", result.diagnostics);
    let row = &result.agents[0];
    assert_eq!(row.conversation.session_id, SESSION);
    assert_eq!(row.liveness, Liveness::Confirmed);
    assert_eq!(row.evidence, crate::platform::GROK_OWNER);
    drop(holder);
    assert!(pass().agents.is_empty());
}
