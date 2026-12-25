mod arguments;
mod chat_store;
mod search;

use super::super::held::{self, ASKED_PER_PASS, Held, MAX_META, MAX_SESSIONS, MAX_TEXT};
use super::super::listing::MAX_ENTRIES;
use super::fixture::{Chat, Run, answer, prompt};
use super::*;
use crate::model::{Agent, Liveness, Missed};
use crate::platform::Holders;
use serde_json::json;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

const CHAT: &str = "5c0ffee0-0000-4000-8000-000000000001";
const OTHER: &str = "5c0ffee0-0000-4000-8000-000000000002";
const OLD: &str = "5c0ffee0-0000-4000-8000-000000000003";
const BUCKET: &str = "0123456789abcdef0123456789abcdef";
const SECOND: &str = "fedcba9876543210fedcba9876543210";
const VERSION: &str = "/opt/cursor-agent/versions/2026.11.22-e9042b2";
const CWD: &str = "/work/synthetic project";

fn args(words: &[&str]) -> Vec<String> {
    ["node".to_owned(), format!("{VERSION}/index.js")]
        .into_iter()
        .chain(words.iter().map(|word| (*word).to_owned()))
        .collect()
}

fn process(pid: u32, words: &[&str]) -> ProcessInfo {
    ProcessInfo {
        cwd: Some("/work/from-cwd".into()),
        started_at_ms: 1_000,
        ..ProcessInfo::new(
            ProcessKey {
                pid,
                started: u64::from(pid) * 10,
            },
            format!("{VERSION}/node"),
            args(words),
        )
    }
}

/// A Cursor home as the CLI 2026.11.22 lays it out, with what TTAM reads.
struct Fixture {
    _dir: tempfile::TempDir,
    home: Home,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = fs::canonicalize(dir.path()).unwrap().join(".cursor");
        fs::create_dir_all(path.join("chats")).unwrap();
        Self {
            _dir: dir,
            home: Home {
                label: "cursor".into(),
                path,
                origin: crate::model::Origin::Named,
            },
        }
    }

    fn dir(&self, bucket: &str, id: &str) -> PathBuf {
        let dir = self.home.path.join("chats").join(bucket).join(id);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn meta(&self, id: &str, title: Option<&str>, subagent: bool) {
        let mut meta = json!({"schemaVersion": 1, "createdAtMs": 1, "hasConversation": true,
            "updatedAtMs": 2, "cwd": CWD});
        if let Some(title) = title {
            meta["title"] = json!(title);
        }
        if subagent {
            meta["isSubagent"] = json!(true);
        }
        fs::write(self.dir(BUCKET, id).join("meta.json"), meta.to_string()).unwrap();
    }

    /// The chat's store, written anew.
    fn store(&self, id: &str, chat: &Chat) {
        fixture::store(&self.dir(BUCKET, id).join("store.db"), id, chat);
    }

    /// A pass in which each chat of `holds` is held by its process.
    fn pass(
        &self,
        collector: &mut CursorCollector,
        processes: &[ProcessInfo],
        holds: &[(&str, ProcessKey)],
    ) -> (ProviderResult, Vec<PathBuf>) {
        self.pass_answered(collector, processes, holds, true)
    }

    /// [`Self::pass`], with `complete` telling whether each question
    /// answered for every candidate.
    fn pass_answered(
        &self,
        collector: &mut CursorCollector,
        processes: &[ProcessInfo],
        holds: &[(&str, ProcessKey)],
        complete: bool,
    ) -> (ProviderResult, Vec<PathBuf>) {
        held::fixture::pass(collector, &self.home, processes, holds, complete)
    }
}

/// A pass that reads `home`.
fn read(home: &Home) -> crate::homes::PassHomes {
    crate::homes::PassHomes {
        read: vec![home.clone()],
        unknown: Vec::new(),
    }
}

fn cli(home: &Home) -> ProcessInfo {
    ProcessInfo {
        provider_home: Some(crate::model::ProcessHome::Resolved(home.path.clone())),
        ..process(4100, &[])
    }
}

/// Passes until `found` holds of a pass's result. No note promises a
/// number of passes; this one only ends a test that would not.
fn until(mut pass: impl FnMut() -> ProviderResult, found: impl Fn(&ProviderResult) -> bool) {
    for _ in 0..2_000 {
        if found(&pass()) {
            return;
        }
    }
    panic!("never found");
}

/// The note on stores a pass left unasked.
fn unasked(result: &ProviderResult) -> Option<&str> {
    result.diagnostics.iter().find_map(|d| {
        (d.message.starts_with("A Cursor chat may not be shown yet:")
            && d.severity == crate::model::Severity::Warning)
            .then_some(d.message.as_str())
    })
}

/// Dates a chat folder, as a process that changed it then would have.
fn set_folder_written(dir: &Path, at_ms: u64) {
    let mut options = fs::File::options();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
        };
        options
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    }
    #[cfg(not(windows))]
    options.read(true);
    options
        .open(dir)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_millis(at_ms))
        .unwrap();
}

/// A chat folder with a store and its log, and no chat TTAM reads.
fn a_store(chats: &Path, bucket: &str, id: &str) -> PathBuf {
    let dir = chats.join(bucket).join(id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("store.db"), b"").unwrap();
    fs::write(dir.join("store.db-wal"), b"").unwrap();
    dir
}

#[test]
fn a_chat_whose_process_exited_has_no_row() {
    let f = Fixture::new();
    f.meta(CHAT, None, false);
    f.store(
        CHAT,
        &Chat {
            messages: vec![prompt()],
            in_flight: None,
            context: None,
            run: None,
        },
    );
    let cli = cli(&f.home);
    let mut collector = CursorCollector::new();
    let ownership =
        collector.owners_with(&f.home, std::slice::from_ref(&cli), |files, _| FileOwners {
            answers: files
                .iter()
                .map(|_| Holders {
                    owners: vec![cli.key],
                    complete: true,
                })
                .collect(),
            ..FileOwners::default()
        });
    // It exited after the question: the store left behind proves nothing.
    let result = collector.collect(&f.home, &[], &ownership.sessions);
    assert!(result.agents.is_empty());
    assert_eq!(result.verdicts.len(), 1);
    assert_eq!(result.verdicts[0].status, VerdictStatus::Rejected);
}

#[test]
fn a_store_is_asked_about_only_with_its_log_and_an_older_one_only_while_a_cli_shows_no_chat() {
    let f = Fixture::new();
    a_chat(&f, CHAT);
    // A clean exit checkpointed and removed the log.
    let other = f.dir(BUCKET, OTHER);
    fs::write(other.join("store.db"), b"").unwrap();
    // Another working directory's chat, still with its log.
    let old = f.dir(SECOND, OLD);
    fs::write(old.join("store.db"), b"").unwrap();
    fs::write(old.join("store.db-wal"), b"").unwrap();
    // Not a chat folder.
    fs::create_dir_all(f.home.path.join("chats").join("not-a-bucket").join(CHAT)).unwrap();
    let chats = f.home.path.join("chats");
    let both = [
        chats.join(BUCKET).join(CHAT).join("store.db"),
        chats.join(SECOND).join(OLD).join("store.db"),
    ];
    let cli = cli(&f.home);
    let (result, asked) = f.pass(&mut CursorCollector::new(), std::slice::from_ref(&cli), &[]);
    assert_eq!(asked, both);
    // The CLI holds none of them: no row, and a note says so.
    assert!(result.agents.is_empty());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.message.starts_with("1 Cursor CLI process shows no chat.")),
        "{:?}",
        result.diagnostics
    );
    claims_nothing(&result);

    // Every folder was last changed before a CLI that started now: they
    // are asked about as older stores while it shows no chat.
    let late = ProcessInfo {
        started_at_ms: crate::model::now_ms() + 60_000,
        ..cli
    };
    let mut collector = CursorCollector::new();
    let (_, asked) = f.pass(&mut collector, std::slice::from_ref(&late), &[]);
    assert_eq!(asked, both);
    // It resumes one of them, found when they are looked at again; then
    // the older ones wait.
    until(
        || {
            f.pass(
                &mut collector,
                std::slice::from_ref(&late),
                &[(OLD, late.key)],
            )
            .0
        },
        |result| result.agents.len() == 1,
    );
    let (_, asked) = f.pass(
        &mut collector,
        std::slice::from_ref(&late),
        &[(OLD, late.key)],
    );
    assert_eq!(asked, [both[1].clone()]);
}

#[test]
fn a_cli_without_a_chat_is_explained_and_so_is_one_whose_chats_are_elsewhere() {
    let f = Fixture::new();
    let mut collector = CursorCollector::new();
    let home = std::slice::from_ref(&f.home);
    let cli = cli(&f.home);
    let _ = f.pass(&mut collector, std::slice::from_ref(&cli), &[]);
    let verdict = super::super::Sessions::unowned(
        &collector,
        &cli,
        home,
        home,
        &mut crate::homes::Looks::default(),
    )
    .unwrap();
    assert_eq!(verdict.status, VerdictStatus::Unknown);
    assert_eq!(verdict.reason, format!("Cursor CLI: {NOT_FOUND}"));
    let elsewhere = ProcessInfo {
        provider_home: Some(crate::model::ProcessHome::Resolved(
            "/srv/other-cursor".into(),
        )),
        ..cli.clone()
    };
    let verdict = super::super::Sessions::unowned(
        &collector,
        &elsewhere,
        home,
        home,
        &mut crate::homes::Looks::default(),
    )
    .unwrap();
    assert!(
        verdict.reason.contains("keeps its chats in"),
        "{}",
        verdict.reason
    );
    let worker = process(4101, &["worker-server"]);
    let verdict = super::super::Sessions::unowned(
        &collector,
        &worker,
        home,
        home,
        &mut crate::homes::Looks::default(),
    )
    .unwrap();
    assert_eq!(verdict.status, VerdictStatus::Rejected);
    assert_eq!(verdict.reason, "Cursor worker server");
}

#[test]
fn a_chat_cursor_marks_as_a_subagent_s_is_shown_without_a_parent_it_could_run_in() {
    let f = Fixture::new();
    f.meta(CHAT, None, true);
    f.store(
        CHAT,
        &Chat {
            messages: vec![prompt()],
            in_flight: None,
            context: None,
            run: None,
        },
    );
    let cli = cli(&f.home);
    let (result, _) = f.pass(
        &mut CursorCollector::new(),
        std::slice::from_ref(&cli),
        &[(CHAT, cli.key)],
    );
    let row = &result.agents[0];
    assert_eq!(result.unobserved_parents, std::slice::from_ref(&row.id));
    assert!(
        row.notes.iter().any(|n| n.contains("subagent")),
        "{:?}",
        row.notes
    );
}

/// The kill check of `row`, on a snapshot that holds `result` as the
/// collector adds it, with each process labelled as the platform labels
/// it.
fn kill_check(
    result: ProviderResult,
    processes: &[ProcessInfo],
    row: &str,
) -> Result<crate::kill::Target, crate::kill::Refusal> {
    let mut snapshot = crate::model::Snapshot::empty();
    crate::collector::absorb(&mut snapshot, &mut Vec::new(), "cursor-home".into(), result);
    for process in processes {
        snapshot
            .owners
            .insert(process.key, crate::platform::owner_process(process));
    }
    crate::kill::check_row(&snapshot, row, &[])
}

fn a_chat(f: &Fixture, id: &str) {
    f.meta(id, None, false);
    f.store(
        id,
        &Chat {
            messages: vec![prompt()],
            in_flight: None,
            context: None,
            run: None,
        },
    );
}

#[test]
fn a_cursor_cli_is_never_ended_even_when_no_coverage_note_shows() {
    let f = Fixture::new();
    a_chat(&f, CHAT);
    let cli = cli(&f.home);
    let processes = std::slice::from_ref(&cli);
    let (result, _) = f.pass(&mut CursorCollector::new(), processes, &[(CHAT, cli.key)]);
    assert!(
        !result
            .diagnostics
            .iter()
            .any(|d| d.severity == crate::model::Severity::Warning),
        "{:?}",
        result.diagnostics
    );
    let row = result.agents[0].id.clone();
    let refusal = kill_check(result, processes, &row).unwrap_err();
    assert_eq!(refusal, crate::kill::CURSOR);
    assert!(
        refusal
            .to_string()
            .contains("cannot establish, at the moment it acts, that a Cursor CLI process holds only the chat shown"),
        "{refusal}"
    );
}

#[test]
fn a_chat_whose_meta_json_names_no_folder_has_no_project_and_its_id_as_name() {
    let f = Fixture::new();
    let cli = cli(&f.home);
    let processes = std::slice::from_ref(&cli);
    let meta = f.dir(BUCKET, CHAT).join("meta.json");
    for (written, read) in [
        (Some(b"{\"cwd\": ".to_vec()), false),
        (
            Some(format!("{{\"cwd\": \"{}\"}}", "x".repeat(MAX_META as usize)).into_bytes()),
            false,
        ),
        (None, false),
        (Some(b"{\"schemaVersion\": 1}".to_vec()), true),
    ] {
        a_chat(&f, CHAT);
        match &written {
            Some(bytes) => fs::write(&meta, bytes).unwrap(),
            None => fs::remove_file(&meta).unwrap(),
        }
        let (result, _) = f.pass(&mut CursorCollector::new(), processes, &[(CHAT, cli.key)]);
        let row = &result.agents[0];
        assert_eq!(
            row.notes
                .iter()
                .any(|n| n.contains("meta.json could not be read")),
            !read,
            "{written:?}: {:?}",
            row.notes
        );
        // The process's working directory is not the chat's: one CLI
        // can hold chats of several folders.
        assert_eq!(row.project, None, "{written:?}");
        assert_eq!(row.name, CHAT, "{written:?}");
    }
}

#[test]
fn a_long_working_directory_is_the_whole_project_and_names_an_untitled_chat() {
    let f = Fixture::new();
    a_chat(&f, CHAT);
    let cwd = format!("/work/{}synthetic folder", "deep/".repeat(40));
    assert!(cwd.chars().count() > MAX_TEXT);
    fs::write(
        f.dir(BUCKET, CHAT).join("meta.json"),
        json!({"cwd": cwd}).to_string(),
    )
    .unwrap();
    let row = first_row(&f, CHAT);
    assert_eq!(row.project.as_deref(), Some(cwd.as_str()));
    assert_eq!(row.name, "synthetic folder");
}

/// What a CLI's first pass shows of `id`.
fn first_row(f: &Fixture, id: &str) -> Agent {
    let cli = cli(&f.home);
    let (result, _) = f.pass(
        &mut CursorCollector::new(),
        std::slice::from_ref(&cli),
        &[(id, cli.key)],
    );
    assert_eq!(result.agents.len(), 1, "{:?}", result.diagnostics);
    result.agents.into_iter().next().unwrap()
}

/// The first process found holding it exited before the rows were made.
#[test]
fn a_chat_is_shown_through_its_first_holder_that_still_lives() {
    let f = Fixture::new();
    a_chat(&f, CHAT);
    let (gone, lives) = (cli(&f.home), second(&f.home));
    let held = [Held {
        id: CHAT.into(),
        dir: f.dir(BUCKET, CHAT),
        holders: vec![gone.key, lives.key],
        evidence: crate::platform::CURSOR_OWNER,
    }];
    let result = CursorCollector::new().collect(&f.home, std::slice::from_ref(&lives), &held);
    let owners: Vec<ProcessKey> = result.agents.iter().map(|a| a.owner).collect();
    assert_eq!(owners, [lives.key]);
}

/// A second CLI of the fixture's home.
fn second(home: &Home) -> ProcessInfo {
    ProcessInfo {
        key: ProcessKey {
            pid: 4200,
            started: 42_000,
        },
        ..cli(home)
    }
}

/// A transcript where the CLI writes one for the chat `id` of the
/// fixture's working directory.
fn transcript(f: &Fixture, id: &str, records: &[serde_json::Value]) {
    let path = f
        .home
        .path
        .join("projects/work-synthetic-project/agent-transcripts")
        .join(id)
        .join(format!("{id}.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text: String = records.iter().map(|r| format!("{r}\n")).collect();
    fs::write(path, text).unwrap();
}

/// Asserts that nothing a pass says claims to have seen everything: that
/// a process holds no chat, that a pass was whole or that a holder is
/// the only one.
fn claims_nothing(result: &ProviderResult) {
    let texts = result
        .diagnostics
        .iter()
        .map(|d| d.message.as_str())
        .chain(result.verdicts.iter().map(|v| v.reason.as_str()))
        .chain(
            result
                .agents
                .iter()
                .flat_map(|row| row.notes.iter().map(String::as_str)),
        );
    for text in texts {
        for word in ["verified", "eligible", "complete", "alone", "no other"] {
            assert!(!text.contains(word), "{word:?} in {text:?}");
        }
    }
}

#[test]
fn a_row_s_state_is_unknown_whatever_its_process_and_a_suspension_is_a_note() {
    let f = Fixture::new();
    a_chat(&f, CHAT);
    let b = second(&f.home);
    let note = "The process it is shown through is suspended.";
    let mut collector = CursorCollector::new();
    // Suspended or not, the only holder found or one of two, in answers
    // that may or may not have missed a holder.
    for (suspended, both, whole) in [
        (false, false, true),
        (true, false, true),
        (true, true, true),
        (true, false, false),
    ] {
        let a = ProcessInfo {
            suspended,
            ..cli(&f.home)
        };
        let mut holds = vec![(CHAT, a.key)];
        if both {
            holds.push((CHAT, b.key));
        }
        let (result, _) = f.pass_answered(&mut collector, &[a.clone(), b.clone()], &holds, whole);
        claims_nothing(&result);
        let row = result.agents.iter().find(|row| row.owner == a.key).unwrap();
        assert_eq!(
            (row.activity, row.activity_source.as_str()),
            (Activity::Unknown, Turn::Unrecorded.source())
        );
        assert_eq!(
            row.notes.iter().any(|n| n == note),
            suspended,
            "{:?}",
            row.notes
        );
    }
}

#[test]
fn a_cli_without_a_row_gets_one_verdict_whatever_a_pass_asked_and_a_second_holder_its_own() {
    let f = Fixture::new();
    a_chat(&f, CHAT);
    let home = std::slice::from_ref(&f.home);
    let hour_ago = crate::model::now_ms() - 3_600_000;
    let started = |pid: u32| ProcessInfo {
        started_at_ms: hour_ago,
        key: ProcessKey {
            pid,
            started: u64::from(pid) * 10,
        },
        ..cli(&f.home)
    };
    let (a, b, c) = (started(4100), started(4200), started(4300));
    let processes = [a.clone(), b.clone(), c.clone()];
    let unowned = |collector: &CursorCollector, process: &ProcessInfo| {
        super::super::Sessions::unowned(
            collector,
            process,
            home,
            home,
            &mut crate::homes::Looks::default(),
        )
        .map(|v| v.reason)
    };
    let one = format!("Cursor CLI: {NOT_FOUND}");
    let holds = [(CHAT, a.key), (CHAT, b.key)];
    let mut collector = CursorCollector::new();
    // A pass that asked about every store there is.
    let (result, _) = f.pass(&mut collector, &processes, &holds);
    assert_eq!(unasked(&result), None);
    assert_eq!(unowned(&collector, &c), Some(one.clone()));
    // The second holder's decision is on the chat it holds.
    assert_eq!(unowned(&collector, &b), None);
    assert!(
        result.verdicts.iter().any(|v| v.process == Some(b.key)
            && v.status == VerdictStatus::Rejected
            && v.reason == "another process holds the same chat store"),
        "{:?}",
        result.verdicts
    );
    // Older stores, more than a pass asks about while a CLI shows no
    // chat, and answers that may have missed a holder.
    let chats = f.home.path.join("chats");
    for n in 0..ASKED_PER_PASS + 2 {
        let dir = a_store(&chats, SECOND, &format!("5c0ffee3-0000-4000-8000-{n:012}"));
        set_folder_written(&dir, hour_ago - 3_600_000);
    }
    for whole in [false, true] {
        let (result, _) = f.pass_answered(&mut collector, &processes, &holds, whole);
        claims_nothing(&result);
        assert!(unasked(&result).is_some(), "{:?}", result.diagnostics);
        assert_eq!(unowned(&collector, &c), Some(one.clone()));
    }
    // A pass that stopped before the home.
    collector.collect_homes(
        &read(&f.home),
        &processes,
        &AtomicBool::new(true),
        |_, _| unreachable!("no home is asked about"),
    );
    assert_eq!(unowned(&collector, &c), Some(one));
}

#[cfg(unix)]
#[test]
fn a_chat_folder_that_could_not_be_read_gives_the_unreadable_note() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    a_chat(&f, CHAT);
    let dir = f.dir(BUCKET, CHAT);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
    // A user that reads it anyway, such as root, cannot run this check.
    let readable = fs::symlink_metadata(dir.join("store.db-wal")).is_ok();
    let cli = cli(&f.home);
    let (result, asked) = f.pass(
        &mut CursorCollector::new(),
        std::slice::from_ref(&cli),
        &[(CHAT, cli.key)],
    );
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    if readable {
        return;
    }
    assert!(asked.is_empty(), "{asked:?}");
    assert!(
        result.diagnostics.iter().any(|d| d
            .message
            .starts_with("The Cursor chats directory, or a folder in it, could not be read")),
        "{:?}",
        result.diagnostics
    );
}

#[test]
fn holders_beyond_the_row_limit_are_said_once_and_not_taken_for_clis_without_a_chat() {
    let f = Fixture::new();
    let home = std::slice::from_ref(&f.home);
    let processes: Vec<ProcessInfo> = (0..MAX_SESSIONS as u32 + 2)
        .map(|n| ProcessInfo {
            key: ProcessKey {
                pid: 5000 + n,
                started: u64::from(5000 + n) * 10,
            },
            ..cli(&f.home)
        })
        .collect();
    let stores: Vec<Held> = processes
        .iter()
        .enumerate()
        .map(|(n, process)| {
            let id = format!("5c0ffee4-0000-4000-8000-{n:012}");
            Held {
                dir: f.home.path.join("chats").join(BUCKET).join(&id),
                id,
                holders: vec![process.key],
                evidence: crate::platform::CURSOR_OWNER,
            }
        })
        .collect();
    let mut collector = CursorCollector::new();
    let result = collector.collect(&f.home, &processes, &stores);
    assert_eq!(result.agents.len(), MAX_SESSIONS);
    let said = result
        .diagnostics
        .iter()
        .filter(|d| {
            d.message
                .starts_with(&format!("More than {MAX_SESSIONS} live"))
        })
        .count();
    assert_eq!(said, 1);
    for process in &processes[MAX_SESSIONS..] {
        assert!(
            result
                .verdicts
                .iter()
                .any(|v| v.process == Some(process.key)
                    && v.status == VerdictStatus::Unknown
                    && v.reason.starts_with("live chat limit")),
            "{:?}",
            result.verdicts
        );
        assert!(
            super::super::Sessions::unowned(
                &collector,
                process,
                home,
                home,
                &mut crate::homes::Looks::default()
            )
            .is_none()
        );
    }
}

#[test]
fn explain_states_on_each_row_that_a_chat_resumed_in_place_may_not_be_found() {
    let f = Fixture::new();
    a_chat(&f, CHAT);
    let (a, b) = (cli(&f.home), second(&f.home));
    let said = |result: &ProviderResult| {
        result.verdicts.iter().any(|v| {
            v.status == VerdictStatus::Shown
                && v.process == Some(a.key)
                && v.details
                    .iter()
                    .any(|d| d == "limit: a chat that a Cursor CLI process resumed in place may not have been found")
        })
    };
    // Whatever the pass asked: with a CLI that shows no chat, and
    // without.
    let mut collector = CursorCollector::new();
    let (result, _) = f.pass(&mut collector, &[a.clone(), b.clone()], &[(CHAT, a.key)]);
    assert!(said(&result));
    let (result, _) = f.pass(&mut collector, std::slice::from_ref(&a), &[(CHAT, a.key)]);
    assert!(said(&result));
}

#[test]
fn stores_whose_holder_may_have_been_missed_are_counted_with_the_reads_that_failed() {
    let f = Fixture::new();
    a_chat(&f, CHAT);
    a_chat(&f, OTHER);
    let cli = cli(&f.home);
    let mut results = CursorCollector::new().collect_homes(
        &read(&f.home),
        std::slice::from_ref(&cli),
        &AtomicBool::new(false),
        |files, _| FileOwners {
            answers: files
                .iter()
                .map(|file| {
                    if file.parent().unwrap().ends_with(CHAT) {
                        Holders {
                            owners: vec![cli.key],
                            complete: true,
                        }
                    } else {
                        Holders {
                            owners: Vec::new(),
                            complete: false,
                        }
                    }
                })
                .collect(),
            failed: 1,
            ..FileOwners::default()
        },
    );
    let (_, result) = results.pop().unwrap();
    assert_eq!(result.agents.len(), 1);
    let missed: Vec<&str> = result
        .diagnostics
        .iter()
        .filter(|d| d.message.starts_with("No holder was found"))
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(
        missed,
        [
            "No holder was found for 1 Cursor chat store, and one may have been missed: 1 failed read. A chat may not be shown."
        ]
    );
}

#[test]
fn a_worker_or_acp_process_owns_no_chat_and_a_one_word_prompt_leaves_the_surface_unknown() {
    let f = Fixture::new();
    a_chat(&f, CHAT);
    for words in [&["worker-server"][..], &["acp"]] {
        let server = ProcessInfo {
            provider_home: Some(crate::model::ProcessHome::Resolved(f.home.path.clone())),
            ..process(4102, words)
        };
        let (result, asked) = f.pass(
            &mut CursorCollector::new(),
            std::slice::from_ref(&server),
            &[(CHAT, server.key)],
        );
        assert!(result.agents.is_empty(), "{words:?}");
        assert!(asked.is_empty(), "{words:?}: {asked:?}");
    }
    // A one-word prompt, or a subcommand: the CLI's own list tells.
    let word = ProcessInfo {
        provider_home: Some(crate::model::ProcessHome::Resolved(f.home.path.clone())),
        ..process(4103, &["-p", "summarize"])
    };
    assert_eq!(label(&word), "Cursor CLI or command");
    let processes = std::slice::from_ref(&word);
    let (result, _) = f.pass(&mut CursorCollector::new(), processes, &[(CHAT, word.key)]);
    assert_eq!(result.agents.len(), 1);
    let row = &result.agents[0];
    // The wire promises no source without a surface; a note says why,
    // which `explain` and both detail views show.
    assert_eq!((&row.surface, &row.surface_source), (&None, &None));
    assert!(
        row.notes
            .iter()
            .any(|n| n.contains("may be a subcommand or a one-word prompt")),
        "{:?}",
        row.notes
    );
    let details: Vec<&String> = result
        .verdicts
        .iter()
        .filter(|v| v.row_id.as_deref() == Some(row.id.as_str()))
        .flat_map(|v| &v.details)
        .collect();
    assert!(
        details
            .iter()
            .any(|d| d.starts_with("note: ") && d.contains("one-word prompt")),
        "{details:?}"
    );
}

/// A chat is shown while a running process holds its store, as the
/// system answers it, and not once that process has ended.
#[test]
fn a_chat_is_shown_while_a_running_process_holds_its_store() {
    let f = Fixture::new();
    let chat = Chat {
        messages: vec![prompt()],
        in_flight: None,
        context: None,
        run: None,
    };
    for id in [CHAT, OTHER] {
        f.meta(id, None, false);
        f.store(id, &chat);
    }
    let store = f.dir(BUCKET, CHAT).join("store.db");
    let holder = crate::platform::tests::Holder::start(&[&store]);
    let cli = ProcessInfo {
        key: holder.key(),
        ..cli(&f.home)
    };
    let mut collector = CursorCollector::new();
    let stop = AtomicBool::new(false);
    let mut pass = || {
        let mut results = collector.collect_homes(
            &read(&f.home),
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
    assert_eq!(row.conversation.session_id, CHAT);
    assert_eq!(row.liveness, Liveness::Confirmed);
    assert_eq!(row.evidence, crate::platform::CURSOR_OWNER);
    drop(holder);
    assert!(pass().agents.is_empty());
}
