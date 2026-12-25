use super::*;
use crate::model::{Activity, Agent, ProcessKey, Prompt, RowKind};
use crate::providers::database;
use rusqlite::{Connection, params};
use std::collections::HashSet;
use std::fs;
use tempfile::TempDir;

pub(super) struct Fixture {
    _temp: TempDir,
    pub(super) home: Home,
    pub(super) state: Connection,
    pub(super) history: Connection,
    pub(super) process: ProcessInfo,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let home = Home {
            label: "synthetic".into(),
            path: temp.path().into(),
            origin: crate::model::Origin::Named,
        };
        let state = database::fixture(home.path.join("state_5.sqlite"));
        state
            .execute_batch(
                "CREATE TABLE threads (
                id TEXT PRIMARY KEY, cwd TEXT, source TEXT, agent_path TEXT,
                agent_nickname TEXT, agent_role TEXT, model TEXT, model_provider TEXT,
                reasoning_effort TEXT, cli_version TEXT, history_mode TEXT, tokens_used INTEGER,
                updated_at_ms INTEGER, rollout_path TEXT,
                title TEXT, first_user_message TEXT
            );
            CREATE TABLE thread_spawn_edges (
                child_thread_id TEXT PRIMARY KEY, parent_thread_id TEXT, status TEXT
            );",
            )
            .unwrap();
        let history = database::fixture(home.path.join("thread_history_1.sqlite"));
        history.execute_batch(
            "CREATE TABLE thread_turns (
                thread_id TEXT, turn_id TEXT, rollout_ordinal INTEGER, status TEXT,
                started_at INTEGER, completed_at INTEGER, root_turn_id TEXT,
                error_json TEXT, preview TEXT,
                PRIMARY KEY(thread_id,turn_id)
            );
            CREATE INDEX idx_thread_turns_page ON thread_turns(thread_id,rollout_ordinal);
            CREATE TABLE thread_items (
                thread_id TEXT, turn_id TEXT, item_id TEXT, rollout_ordinal INTEGER,
                item_type TEXT, updated_at_ordinal INTEGER, started_at_ms INTEGER,
                completed_at_ms INTEGER, item_json TEXT,
                PRIMARY KEY(thread_id,turn_id,item_id)
            );
            CREATE INDEX idx_thread_items_updated_page ON thread_items(thread_id,updated_at_ordinal);"
        ).unwrap();
        Self {
            _temp: temp,
            home,
            state,
            history,
            process: process(),
        }
    }

    pub(super) fn thread(&self, id: &str) {
        self.state.execute(
            "INSERT INTO threads (id,cwd,source,agent_nickname,agent_role,model,model_provider,reasoning_effort,cli_version,history_mode,tokens_used,updated_at_ms,title,first_user_message)
             VALUES (?1,'/synthetic/project','appServer','Synthetic agent','worker','synthetic-model','synthetic-provider','high','0.167.1','paginated',987654,1794378000000,'Synthetic title','PRIVATE CONTENT SENTINEL')",
            [id],
        ).unwrap();
    }

    pub(super) fn turn(&self, id: &str, ordinal: i64, status: &str) {
        self.history.execute(
            "INSERT INTO thread_turns (thread_id,turn_id,rollout_ordinal,status,started_at,completed_at,root_turn_id,error_json,preview)
             VALUES (?1,?2,?3,?4,1794378000,?5,'synthetic-root','PRIVATE CONTENT SENTINEL','PRIVATE CONTENT SENTINEL')",
            params![id, format!("turn-{ordinal}"), ordinal, status, (status != "inProgress").then_some(1794378600_i64)],
        ).unwrap();
    }

    pub(super) fn owner(&self, id: &str) -> SessionOwner {
        SessionOwner {
            session_id: id.into(),
            owner: self.process.key,
            evidence: "synthetic exact writer ownership".into(),
            rollout_path: None,
        }
    }

    pub(super) fn collect(&self, ids: &[&str]) -> ProviderResult {
        let owners: Vec<_> = ids.iter().map(|id| self.owner(id)).collect();
        CodexCollector::new().collect(&self.home, std::slice::from_ref(&self.process), &owners)
    }

    /// The same in a pass whose time budget is gone when it begins.
    fn collect_late(&self, ids: &[&str]) -> ProviderResult {
        let owners: Vec<_> = ids.iter().map(|id| self.owner(id)).collect();
        let mut collector = CodexCollector::new();
        collector.budget = Some(Duration::ZERO);
        collector.collect(&self.home, std::slice::from_ref(&self.process), &owners)
    }
}

pub(super) fn process() -> ProcessInfo {
    ProcessInfo {
        started_at_ms: 1794377000000,
        rss_bytes: 4096,
        ..ProcessInfo::new(
            ProcessKey {
                pid: 4242,
                started: 123456,
            },
            "synthetic-codex",
            vec![],
        )
    }
}

#[test]
fn retained_completed_writer_is_loaded_idle_not_working() {
    let fixture = Fixture::new();
    fixture.thread("session");
    fixture.turn("session", 1, "inProgress");
    fixture.turn("session", 2, "completed");
    let result = fixture.collect(&["session"]);
    assert_eq!(result.agents.len(), 1);
    let agent = &result.agents[0];
    assert_eq!(agent.activity, Activity::Idle);
    assert_eq!(agent.last_activity_ms, Some(1794378600000));
    assert_eq!(agent.model.as_deref(), Some("synthetic-model"));
    assert!(agent.activity_source.contains("persisted"));
    assert!(
        !serde_json::to_string(&agent)
            .unwrap()
            .contains("PRIVATE CONTENT SENTINEL")
    );
}

#[test]
fn stale_in_progress_rows_and_open_spawn_edges_create_no_agents() {
    let fixture = Fixture::new();
    fixture.thread("ghost-parent");
    fixture.thread("ghost-child");
    fixture.turn("ghost-child", 1, "inProgress");
    fixture
        .state
        .execute(
            "INSERT INTO thread_spawn_edges VALUES ('ghost-child','ghost-parent','open')",
            [],
        )
        .unwrap();
    assert!(fixture.collect(&[]).agents.is_empty());
    let result = fixture.collect(&["ghost-child"]);
    assert_eq!(result.agents.len(), 1);
    assert_eq!(result.agents[0].activity, Activity::Working);
    assert_eq!(result.agents[0].parent_id, None);
    assert!(
        result.agents[0]
            .notes
            .iter()
            .any(|n| n.contains("shows no row for its parent"))
    );
}

#[test]
fn a_child_thread_without_its_parent_row_cannot_be_killed() {
    let fixture = Fixture::new();
    fixture.thread("absent-parent");
    fixture.thread("lone-child");
    fixture
        .state
        .execute(
            "INSERT INTO thread_spawn_edges VALUES ('lone-child','absent-parent','closed')",
            [],
        )
        .unwrap();
    // The parent thread is not collected, so the child is the only row
    // in its Codex CLI process.
    let result = fixture.collect(&["lone-child"]);
    assert_eq!(result.agents.len(), 1);
    let child = result.agents[0].id.clone();
    assert_eq!(result.agents[0].parent_id, None);
    assert_eq!(result.unobserved_parents, std::slice::from_ref(&child));
    // The collector's handling of a Codex result.
    let mut snapshot = crate::model::Snapshot::empty();
    snapshot.agents = result.agents;
    snapshot
        .unobserved_parents
        .extend(result.unobserved_parents);
    snapshot.owners.insert(
        fixture.process.key,
        crate::model::OwnerProcess::cli(Provider::Codex),
    );
    assert!(matches!(
        crate::kill::check_row(&snapshot, &child, &[]),
        Err(crate::kill::Refusal::Unverified(why, _)) if why.contains("parent")
    ));
    let pid = fixture.process.key.pid.to_string();
    assert!(crate::kill::resolve(&snapshot, &pid, &[]).is_err());
}

/// Codex 0.171.0 writes a thread's row and its turn with the first
/// prompt, and a child thread exists because of one: each alone shows a
/// prompt, and a thread with none of them shows none.
#[test]
fn a_thread_row_a_turn_or_a_spawn_edge_shows_a_prompt() {
    let seen = |setup: &dyn Fn(&Fixture)| {
        let fixture = Fixture::new();
        setup(&fixture);
        fixture.collect(&["solo"]).agents[0].prompt == Prompt::Seen
    };
    assert!(!seen(&|_| {}));
    assert!(seen(&|f| f.thread("solo")));
    assert!(seen(&|f| f.turn("solo", 1, "inProgress")));
    for parent in [Some("parent"), None] {
        assert!(seen(&|f| {
            f.state
                .execute(
                    "INSERT INTO thread_spawn_edges VALUES ('solo', ?1, 'open')",
                    [parent],
                )
                .unwrap();
        }));
    }
}

/// The rows and decisions of a result after the collector settled which
/// sessions showed a prompt.
fn settled(result: ProviderResult) -> (Vec<Agent>, Vec<Verdict>) {
    let mut snapshot = crate::model::Snapshot::empty();
    snapshot.agents = result.agents;
    let mut verdicts = result.verdicts;
    crate::collector::History::default().settle(&mut snapshot, &mut verdicts);
    (snapshot.agents, verdicts)
}

/// A thread with no prompt seen explains each source: what it showed,
/// why it was not read, or that it was not looked at. A lookup that
/// could not be made is not one that found nothing.
#[test]
fn a_thread_with_no_prompt_seen_names_what_each_source_showed() {
    let fixture = Fixture::new();
    let (rows, verdicts) = settled(fixture.collect(&["solo"]));
    assert!(rows.is_empty());
    let details = &verdicts
        .iter()
        .find(|v| v.reason == crate::model::NO_PROMPT_SEEN)
        .unwrap()
        .details;
    assert_eq!(
        details[1..],
        [
            "state database: shows no thread row or spawn edge",
            "turn history: shows no turn",
            "rollout: not read (no rollout path is known)",
        ]
    );
    assert_eq!(
        fixture.collect_late(&["solo"]).agents[0].prompt,
        Prompt::NotSeen(vec![
            "state database: not read (it could not be read this pass)".into(),
            "turn history: not read (it could not be read this pass)".into(),
            "rollout: not looked at".into(),
        ])
    );
    fixture
        .history
        .execute_batch("DROP TABLE thread_turns")
        .unwrap();
    fixture
        .state
        .execute_batch("DROP TABLE thread_spawn_edges")
        .unwrap();
    let result = fixture.collect(&["solo"]);
    assert_eq!(
        result.agents[0].prompt,
        Prompt::NotSeen(vec![
            "state database: not read (its lookup could not be made)".into(),
            "turn history: not read (its lookup could not be made)".into(),
            "rollout: not read (no rollout path is known)".into(),
        ])
    );
}

/// A turn in the thread's identity-checked rollout shows a prompt also
/// where the home's databases were read and hold no row of the thread, so
/// the notes speak of the databases alone.
#[test]
fn a_turn_in_the_rollout_shows_a_prompt_beside_databases_without_the_thread() {
    let fixture = Fixture::new();
    let path = fixture.home.path.join("synthetic-solo.jsonl");
    let owner = SessionOwner {
        rollout_path: Some(path.clone()),
        ..fixture.owner("solo")
    };
    let collect = |rollout: &str| {
        fs::write(&path, rollout).unwrap();
        CodexCollector::new().collect(
            &fixture.home,
            std::slice::from_ref(&fixture.process),
            std::slice::from_ref(&owner),
        )
    };
    let header = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"solo\",\"source\":\"cli\"}}
";
    assert_eq!(
        collect(header).agents[0].prompt,
        Prompt::NotSeen(vec![
            "state database: shows no thread row or spawn edge".into(),
            "turn history: shows no turn".into(),
            "rollout: shows no turn in what was read".into(),
        ])
    );
    let turn = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}
";
    let result = collect(&format!("{header}{turn}"));
    assert_eq!(result.agents[0].prompt, Prompt::Seen);
    assert_eq!(
        result.agents[0].notes,
        [
            "Context unknown: the turn database of its home has no entry for it.",
            "TTAM cannot tell whether another session started it.",
        ]
    );
    let messages: Vec<_> = result.diagnostics.iter().map(|d| &d.message).collect();
    assert_eq!(
        messages,
        [
            "TTAM cannot tell if a session is working: the turn database has no entry for it.",
            "The context of a Codex session is unknown: the turn database of its home has no entry for it.",
        ]
    );
    // Another thread's rollout shows nothing of this one.
    let other = header.replace("solo", "other");
    assert!(matches!(
        &collect(&format!("{other}{turn}")).agents[0].prompt,
        Prompt::NotSeen(why) if why[2].starts_with("rollout: not read")
    ));
}

/// A spawn edge that names no parent shows a prompt, and leaves the
/// parent unknown, so kill refuses the thread.
#[test]
fn a_spawn_edge_without_a_parent_leaves_the_parent_unchecked() {
    let fixture = Fixture::new();
    fixture.thread("solo");
    fixture
        .state
        .execute_batch("INSERT INTO thread_spawn_edges VALUES ('solo', NULL, 'open')")
        .unwrap();
    let result = fixture.collect(&["solo"]);
    assert_eq!(result.agents[0].prompt, Prompt::Seen);
    assert!(refused_as_unchecked(&kill_check(result)));
}

/// Apply the collector's handling of a Codex result, treating the test
/// processes as CLI instances.
fn cli_snapshot(result: ProviderResult) -> crate::model::Snapshot {
    let mut snapshot = crate::model::Snapshot::empty();
    crate::collector::absorb(&mut snapshot, &mut Vec::new(), "synthetic".into(), result);
    for agent in &snapshot.agents {
        snapshot.owners.insert(
            agent.owner,
            crate::model::OwnerProcess::cli(Provider::Codex),
        );
    }
    snapshot
}

fn kill_check(result: ProviderResult) -> Result<crate::kill::Target, crate::kill::Refusal> {
    let snapshot = cli_snapshot(result);
    assert_eq!(snapshot.agents.len(), 1);
    crate::kill::check_row(&snapshot, &snapshot.agents[0].id, &[])
}

fn check_session(
    snapshot: &crate::model::Snapshot,
    session_id: &str,
) -> Result<crate::kill::Target, crate::kill::Refusal> {
    let row = snapshot
        .agents
        .iter()
        .find(|a| a.conversation.session_id == session_id)
        .unwrap();
    crate::kill::check_row(snapshot, &row.id, &[])
}

#[test]
fn an_omitted_session_keeps_only_its_process_from_being_ended() {
    let fixture = Fixture::new();
    fixture.thread(ROOT);
    fixture.thread("other");
    let mut other = process();
    other.key.pid += 1;
    let mut filler = process();
    filler.key.pid += 2;
    let mut owners = vec![fixture.owner(ROOT), fixture.owner("other")];
    owners[1].owner = other.key;
    owners.extend((2..MAX_SESSIONS).map(|n| SessionOwner {
        owner: filler.key,
        ..fixture.owner(&format!("filler-{n}"))
    }));
    owners.push(fixture.owner(CHILD));
    let offered = kill_check(fixture.collect(&[ROOT])).unwrap();
    let result = CodexCollector::new().collect(
        &fixture.home,
        &[fixture.process.clone(), other, filler],
        &owners,
    );
    let snapshot = cli_snapshot(result);
    assert_eq!(snapshot.agents.len(), MAX_SESSIONS);
    assert!(check_session(&snapshot, "other").is_ok());
    assert!(matches!(
        crate::kill::check_row(&snapshot, &offered.row_id, &[]),
        Err(crate::kill::Refusal::Unverified(why, _)) if why.contains("ownership")
    ));
    assert!(crate::kill::still_stands(&offered, &snapshot, &[]).is_err());
}

#[test]
fn an_unreadable_home_vetoes_an_otherwise_single_session() {
    let mut fixture = Fixture::new();
    fixture.thread(ROOT);
    let locks = fixture.home.path.join("thread-writer-locks");
    fs::create_dir(&locks).unwrap();
    let file = locks.join(format!("{ROOT}.lock"));
    fs::write(&file, "").unwrap();
    let holder = crate::platform::tests::Holder::start(&[&file]);
    fixture.process.key = holder.key();
    fixture.process.executable = "codex".into();
    // A bad path forces the native scan to fail after home discovery,
    // without relying on filesystem permissions or a scheduling race.
    let unreadable = Home {
        path: fixture.home.path.join("unreadable\0"),
        ..fixture.home.clone()
    };
    let homes = crate::homes::PassHomes {
        read: vec![fixture.home.clone(), unreadable],
        ..Default::default()
    };
    let mut results = crate::providers::Sessions::collect(
        &mut CodexCollector::new(),
        &homes,
        std::slice::from_mut(&mut fixture.process),
        &Default::default(),
        &AtomicBool::new(false),
    );
    let (home, gap) = results.pop().unwrap();
    assert!(gap.agents.is_empty());
    let mut snapshot = cli_snapshot(results.pop().unwrap().1);
    let offered = check_session(&snapshot, ROOT).unwrap();
    crate::collector::absorb(&mut snapshot, &mut Vec::new(), home, gap);
    assert!(matches!(
        crate::kill::check_row(&snapshot, &offered.row_id, &[]),
        Err(crate::kill::Refusal::Unverified(why, _)) if why.contains("ownership")
    ));
}

#[test]
fn beyond_the_owner_input_cap_only_codex_processes_are_uncertain() {
    let mut fixture = Fixture::new();
    fixture.thread(ROOT);
    fixture.process.executable = "codex".into();
    let mut other = process();
    other.executable = "claude".into();
    other.key.pid += 1;
    let mut owners = vec![fixture.owner(ROOT); MAX_HOME_ENTRIES];
    owners.push(fixture.owner(CHILD));
    let result =
        CodexCollector::new().collect(&fixture.home, &[fixture.process.clone(), other], &owners);
    assert_eq!(result.unchecked_owners, [fixture.process.key].into());
}

#[test]
fn repeated_ownership_is_safe_only_for_the_same_process() {
    let fixture = Fixture::new();
    fixture.thread(ROOT);
    fixture.thread(CHILD);
    assert!(kill_check(fixture.collect(&[ROOT, ROOT])).is_ok());
    let mut other = process();
    other.key.pid += 1;
    let mut owners = [
        fixture.owner(ROOT),
        fixture.owner(ROOT),
        fixture.owner(CHILD),
    ];
    owners[1].owner = other.key;
    owners[2].owner = other.key;
    let result =
        CodexCollector::new().collect(&fixture.home, &[fixture.process.clone(), other], &owners);
    let snapshot = cli_snapshot(result);
    assert!(check_session(&snapshot, ROOT).is_ok());
    assert!(matches!(
        check_session(&snapshot, CHILD),
        Err(crate::kill::Refusal::Unverified(why, _)) if why.contains("ownership")
    ));
}

fn refused_as_unchecked(check: &Result<crate::kill::Target, crate::kill::Refusal>) -> bool {
    matches!(
        check,
        Err(crate::kill::Refusal::Unverified(why, _)) if why.contains("could not be checked")
    )
}

#[test]
fn an_unavailable_parent_read_keeps_a_lone_thread_from_being_killed() {
    // A healthy root whose parent lookup succeeded stays killable.
    let fixture = Fixture::new();
    fixture.thread("solo");
    let healthy = fixture.collect(&["solo"]);
    assert!(healthy.unchecked_parents.is_empty());
    assert!(kill_check(healthy).is_ok());

    // A thread row marked as a subagent, with no spawn edge.
    for source in ["subagent", r#"{"subagent":{"thread_spawn":{}}}"#] {
        let fixture = Fixture::new();
        fixture.thread("solo");
        fixture
            .state
            .execute("UPDATE threads SET source = ?1", [source])
            .unwrap();
        let check = kill_check(fixture.collect(&["solo"]));
        assert!(refused_as_unchecked(&check), "{source}: {check:?}");
    }

    // The thread row's source is not known: it is absent, or the
    // threads table has no indexed lookup and so was not read.
    let fixture = Fixture::new();
    fixture.thread("solo");
    fixture
        .state
        .execute_batch("UPDATE threads SET source = NULL")
        .unwrap();
    let check = kill_check(fixture.collect(&["solo"]));
    assert!(refused_as_unchecked(&check), "{check:?}");
    let fixture = Fixture::new();
    fixture.thread("solo");
    fixture
        .state
        .execute_batch(
            "UPDATE threads SET source = 'subagent';
            ALTER TABLE threads RENAME TO synthetic_threads;
            CREATE TABLE threads AS SELECT * FROM synthetic_threads;",
        )
        .unwrap();
    let check = kill_check(fixture.collect(&["solo"]));
    assert!(refused_as_unchecked(&check), "{check:?}");

    // The state database has no parent lookup.
    let fixture = Fixture::new();
    fixture.thread("solo");
    fixture
        .state
        .execute_batch("DROP TABLE thread_spawn_edges")
        .unwrap();
    let check = kill_check(fixture.collect(&["solo"]));
    assert!(refused_as_unchecked(&check), "{check:?}");

    // The parent query fails at run time.
    let fixture = Fixture::new();
    fixture.thread("solo");
    fixture
        .state
        .execute_batch(
            "DROP TABLE thread_spawn_edges;
            CREATE TABLE synthetic_edges (child_thread_id TEXT PRIMARY KEY, parent_thread_id TEXT);
            CREATE VIEW thread_spawn_edges AS SELECT child_thread_id,
                json_extract(parent_thread_id,'$.id') AS parent_thread_id FROM synthetic_edges;
            INSERT INTO synthetic_edges VALUES ('solo','synthetic malformed json');",
        )
        .unwrap();
    let result = fixture.collect(&["solo"]);
    assert!(result.diagnostics.iter().any(|d| {
        d.message
            .contains("parent of a Codex session could not be read")
    }));
    let check = kill_check(result);
    assert!(refused_as_unchecked(&check), "{check:?}");

    // The newest state database cannot be opened.
    let fixture = Fixture::new();
    fixture.thread("solo");
    fs::write(
        fixture.home.path.join("state_6.sqlite"),
        b"synthetic invalid SQLite",
    )
    .unwrap();
    let check = kill_check(fixture.collect(&["solo"]));
    assert!(refused_as_unchecked(&check), "{check:?}");
}

#[test]
fn a_skipped_parent_read_keeps_a_lone_thread_from_being_killed() {
    // The time budget ran out before the row's metadata was read.
    let fixture = Fixture::new();
    fixture.thread("solo");
    let result = fixture.collect_late(&["solo"]);
    assert!(
        result.agents[0]
            .notes
            .iter()
            .any(|n| n.contains("ran out before this session"))
    );
    let check = kill_check(result);
    assert!(refused_as_unchecked(&check), "{check:?}");
}

#[test]
fn hierarchy_uses_only_live_owners_in_same_home_and_ignores_edge_status() {
    let fixture = Fixture::new();
    fixture.thread("parent");
    fixture.thread("child");
    fixture
        .state
        .execute(
            "INSERT INTO thread_spawn_edges VALUES ('child','parent','closed')",
            [],
        )
        .unwrap();
    let result = fixture.collect(&["parent", "child"]);
    let (parent, child) = (&result.agents[0], &result.agents[1]);
    assert_eq!(child.parent_id.as_deref(), Some(parent.id.as_str()));
    // A child thread is its own conversation, linked by row ID.
    assert_eq!(parent.conversation.session_id, "parent");
    assert_eq!(child.conversation.session_id, "child");
    assert_eq!(child.kind, RowKind::Session);
    assert_eq!(child.child_id, None);
    let home_id = fixture.home.id(Provider::Codex);
    for agent in [parent, child] {
        assert_eq!(agent.home_id, home_id);
        assert_eq!(agent.conversation.home_id, home_id);
        assert_eq!(agent.conversation.provider, Provider::Codex);
    }
    assert_ne!(parent.id, child.id);
    assert_eq!(
        fixture.collect(&["parent", "child"]).agents[1].id,
        child.id,
        "row IDs are stable across collections"
    );
    let schemas = crate::wire::schema_check::Schemas::load();
    for agent in [parent, child] {
        let value = serde_json::to_value(agent).unwrap();
        schemas.assert_valid(crate::wire::schema_check::SNAPSHOT, Some("Agent"), &value);
    }
    fixture
        .state
        .execute(
            "INSERT INTO thread_spawn_edges VALUES ('parent','child','open')",
            [],
        )
        .unwrap();
    let cyclic = fixture.collect(&["parent", "child"]);
    assert!(cyclic.agents.iter().all(|agent| agent.parent_id.is_none()));
}

pub(super) fn rollout_with_tokens(at: &str, last: u64, cumulative_output: u64) -> String {
    format!(
        "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"session\",\"history_mode\":\"native_paginated\",\"base_instructions\":\"PRIVATE CONTENT SENTINEL\"}}}}\n{}",
        token_line(at, last, cumulative_output)
    )
}

pub(super) fn token_line(at: &str, last: u64, cumulative_output: u64) -> String {
    format!(
        "{{\"timestamp\":\"{at}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"total_tokens\":{last}}},\"total_token_usage\":{{\"total_tokens\":999999,\"output_tokens\":{cumulative_output}}},\"model_context_window\":200000}},\"content\":\"PRIVATE CONTENT SENTINEL\"}}}}\n"
    )
}

pub(super) fn append(path: &Path, text: &str) {
    use std::io::Write;
    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

#[test]
fn ownership_requires_exact_process_creation_identity() {
    let fixture = Fixture::new();
    fixture.thread("session");
    fixture.turn("session", 1, "inProgress");
    let mut owner = fixture.owner("session");
    owner.owner.started += 1;
    let result = CodexCollector::new().collect(
        &fixture.home,
        std::slice::from_ref(&fixture.process),
        &[owner],
    );
    assert!(result.agents.is_empty());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.message.contains("did not find the process"))
    );
}

/// A home without the state and history databases, as an older Codex
/// leaves it, keeps its exactly owned row with what those databases
/// would have given unknown. A turn in its identity-checked rollout
/// still shows the prompt.
#[test]
fn a_home_without_databases_keeps_the_row_with_unknown_activity_and_parent() {
    let temp = TempDir::new().unwrap();
    let home = Home {
        label: "synthetic".into(),
        path: temp.path().into(),
        origin: crate::model::Origin::Named,
    };
    let path = home.path.join("synthetic.jsonl");
    let records = concat!(
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session\",\"cwd\":\"/synthetic/rollout\",\"source\":\"cli\",\"base_instructions\":\"PRIVATE CONTENT SENTINEL\"}}
",
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"content\":[{\"text\":\"PRIVATE CONTENT SENTINEL\"}]}}
",
        "{\"type\":\"turn_context\",\"payload\":{\"model\":\"rollout-model\",\"effort\":\"high\",\"instructions\":\"PRIVATE CONTENT SENTINEL\"}}
",
        "{\"timestamp\":\"2026-11-11T06:20:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}
",
        "{\"timestamp\":\"2026-11-11T06:21:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":100,\"output_tokens\":20,\"cached_input_tokens\":80,\"total_tokens\":120},\"last_token_usage\":{\"total_tokens\":120},\"model_context_window\":200000}}}
",
        "{\"timestamp\":\"2026-11-11T06:30:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"exec_approval_request\",\"command\":\"PRIVATE CONTENT SENTINEL\"}}
"
    );
    fs::write(&path, records).unwrap();
    let process = process();
    let collect = || {
        let owner = SessionOwner {
            session_id: "session".into(),
            owner: process.key,
            evidence: "synthetic exact open file".into(),
            rollout_path: Some(path.clone()),
        };
        CodexCollector::new().collect(&home, std::slice::from_ref(&process), &[owner])
    };
    let (rows, _) = settled(collect());
    let agent = &rows[0];
    assert_eq!(agent.activity, Activity::Unknown);
    assert_eq!(agent.model, None);
    assert_eq!(agent.surface, None);
    assert_eq!(agent.usage.context_tokens, None);
    assert_eq!(agent.usage.input_tokens, None);
    assert!(
        agent
            .notes
            .iter()
            .any(|n| n.contains("TTAM could not look up its latest turn"))
    );
    assert!(
        !serde_json::to_string(agent)
            .unwrap()
            .contains("PRIVATE CONTENT SENTINEL")
    );
    // Its parent is unknown, so it is not offered for ending.
    let check = kill_check(collect());
    assert!(refused_as_unchecked(&check), "{check:?}");
}

#[test]
fn verbatim_working_directories_reach_the_row_without_their_prefix() {
    let fixture = Fixture::new();
    fixture.thread("session");
    for (cwd, expected) in [
        (
            r"\\?\C:\Users\u\Projects\thing",
            r"C:\Users\u\Projects\thing",
        ),
        (r"\\?\UNC\server\share\thing", r"\\server\share\thing"),
    ] {
        fixture
            .state
            .execute("UPDATE threads SET cwd = ?1", [cwd])
            .unwrap();
        let result = fixture.collect(&["session"]);
        assert_eq!(result.agents[0].project.as_deref(), Some(expected));
    }
}

#[test]
fn caps_live_rows_and_deduplicates_coverage_diagnostics() {
    let fixture = Fixture::new();
    let ids: Vec<_> = (0..300).map(|index| format!("session-{index}")).collect();
    let refs: Vec<_> = ids.iter().map(String::as_str).collect();
    let result = fixture.collect(&refs);
    assert_eq!(result.agents.len(), MAX_SESSIONS);
    assert!(result.diagnostics.len() <= MAX_DIAGNOSTICS);
    let messages: HashSet<_> = result.diagnostics.iter().map(|d| &d.message).collect();
    assert_eq!(messages.len(), result.diagnostics.len());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.message.contains("reads at most 256 of a home"))
    );
}

pub(super) const ROOT: &str = "019a0000-0000-7000-8000-00000000a001";
pub(super) const CHILD: &str = "019a0000-0000-7000-8000-00000000c001";
