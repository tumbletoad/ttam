use super::super::tests::{Fixture, process, rollout_with_tokens, token_line};
use super::super::{COLLECTION_BUDGET, CodexCollector, diagnostics};
use super::*;
use crate::model::{Home, ProviderResult, SessionOwner};
use rusqlite::params;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use tempfile::TempDir;

type Hook = Box<dyn FnMut(&Path)>;

thread_local! {
    static BEFORE_READ: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

/// Called before each read of a Codex database.
pub(super) fn before_read(path: &Path) {
    let Some(mut hook) = BEFORE_READ.with(|hook| hook.borrow_mut().take()) else {
        return;
    };
    hook(path);
    BEFORE_READ.with(|slot| *slot.borrow_mut() = Some(hook));
}

/// A pass over `ids` that runs `disturb` once, before its `at`-th read
/// of the history database, counted from 0, with the number of reads it
/// made of that database.
fn collect_disturbed(
    fixture: &Fixture,
    ids: &[&str],
    at: usize,
    disturb: impl FnOnce(&Path) + 'static,
) -> (ProviderResult, usize) {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            BEFORE_READ.with(|hook| *hook.borrow_mut() = None);
        }
    }
    let count = Rc::new(Cell::new(0));
    let counter = Rc::clone(&count);
    let mut disturb = Some(disturb);
    let history = fixture.home.path.join("thread_history_1.sqlite");
    BEFORE_READ.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |path: &Path| {
            if path != history {
                return;
            }
            if counter.get() == at
                && let Some(disturb) = disturb.take()
            {
                disturb(path);
            }
            counter.set(counter.get() + 1);
        }))
    });
    let _clear = Clear;
    let result = fixture.collect(ids);
    (result, count.get())
}

#[test]
fn stored_tokens_are_never_context_or_request_tokens() {
    let fixture = Fixture::new();
    fixture.thread("session");
    let result = fixture.collect(&["session"]);
    let agent = &result.agents[0];
    assert_eq!(agent.activity, Activity::Unknown);
    assert_eq!(agent.usage.stored_total_tokens, Some(987654));
    assert_eq!(agent.usage.observed_at_ms, Some(1794378000000));
    assert_eq!(agent.usage.context_tokens, None);
    assert_eq!(agent.usage.context_capacity, None);
    assert_eq!(agent.usage.input_tokens, None);
    assert_eq!(agent.usage.output_tokens, None);
}

/// Each detail of a session comes from its own column.
#[test]
fn a_session_shows_the_details_of_its_row() {
    let fixture = Fixture::new();
    fixture.thread("session");
    let result = fixture.collect(&["session"]);
    let agent = &result.agents[0];
    assert_eq!(agent.name, "Synthetic title");
    assert_eq!(agent.project.as_deref(), Some("/synthetic/project"));
    assert_eq!(agent.model.as_deref(), Some("synthetic-model"));
    assert_eq!(agent.effort.as_deref(), Some("high"));
    assert_eq!(agent.version.as_deref(), Some("0.167.1"));
    assert_eq!(agent.agent_type.as_deref(), Some("worker"));
    assert_eq!(agent.usage.stored_total_tokens, Some(987654));
    assert_eq!(agent.usage.observed_at_ms, Some(1794378000000));
    for note in [
        "Role: worker",
        "Model provider: synthetic-provider",
        "History mode: paginated",
    ] {
        assert!(agent.notes.iter().any(|n| n == note), "{:?}", agent.notes);
    }
}

#[test]
fn readable_names_are_bounded_clean_display_metadata_only() {
    let fixture = Fixture::new();
    fixture.thread("session");
    fixture.state.execute_batch("ALTER TABLE threads ADD COLUMN name TEXT; ALTER TABLE threads ADD COLUMN agent_type TEXT;").unwrap();
    let cases = [
        (
            Some(" \u{1b}Named\n thread\u{202e} "),
            Some("Title"),
            Some("Nickname"),
            "/synthetic/project",
            "Named thread",
        ),
        (
            Some("\n"),
            Some("Readable title"),
            Some("Nickname"),
            "/synthetic/project",
            "Readable title",
        ),
        (
            None,
            Some(" \u{200e} "),
            Some("Nickname"),
            "/synthetic/project",
            "Nickname",
        ),
        (None, None, None, "C:\\synthetic\\project\\", "project"),
        (None, None, None, "/", "Codex session"),
    ];
    for (name, title, nickname, cwd, expected) in cases {
        fixture.state.execute("UPDATE threads SET name=?1,title=?2,agent_nickname=?3,cwd=?4,agent_type='reviewer'", params![name, title, nickname, cwd]).unwrap();
        let result = fixture.collect(&["session"]);
        let agent = &result.agents[0];
        assert_eq!(agent.name, expected);
        assert_eq!(agent.version.as_deref(), Some("0.167.1"));
        assert_eq!(agent.agent_type.as_deref(), Some("reviewer"));
        assert!(
            !serde_json::to_string(agent)
                .unwrap()
                .contains("PRIVATE CONTENT SENTINEL")
        );
    }
    fixture
        .state
        .execute("UPDATE threads SET name=?1", ["🦎".repeat(200)])
        .unwrap();
    assert!(fixture.collect(&["session"]).agents[0].name.len() <= 128);
    let mut diagnostics = diagnostics(&fixture.home);
    let empty = Connection::open_in_memory().unwrap();
    assert!(
        StateDatabase::new(&empty, &mut diagnostics)
            .thread_sql
            .is_none()
    );
    let sql = read_database(
        &fixture.home.path.join("state_5.sqlite"),
        Instant::now() + COLLECTION_BUDGET,
        &mut diagnostics,
        "test",
        |conn, diagnostics| StateDatabase::new(conn, diagnostics).thread_sql,
    )
    .flatten()
    .unwrap();
    assert!(!sql.contains("first_user_message"));
    assert!(!sql.contains("preview"));
    assert!(!sql.contains("SELECT *"));
}

#[test]
/// A state database without the turn history, as a Codex before
/// paginated history leaves it, names the thread but gives no activity
/// or context: the rollout's events are not read for them.
fn a_state_database_without_turn_history_leaves_activity_and_context_unknown() {
    let temp = TempDir::new().unwrap();
    let home = Home {
        label: "synthetic".into(),
        path: temp.path().into(),
        origin: crate::model::Origin::Named,
    };
    let path = home.path.join("synthetic.jsonl");
    let state = database::fixture(home.path.join("state_5.sqlite"));
    state.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY,title TEXT,history_mode TEXT,rollout_path TEXT,cli_version TEXT);").unwrap();
    state
        .execute(
            "INSERT INTO threads VALUES ('session','Readable title','legacy',?1,'0.164.0')",
            [path.to_str().unwrap()],
        )
        .unwrap();
    fs::write(
        &path,
        rollout_with_tokens("2026-11-11T06:20:00Z", 42, 500).replace("native_paginated", "legacy")
            + "{\"type\":\"event_msg\",\"payload\":{\"type\":\"exec_approval_request\"}}\n",
    )
    .unwrap();
    let process = process();
    let owner = SessionOwner {
        session_id: "session".into(),
        owner: process.key,
        evidence: "synthetic exact open file".into(),
        rollout_path: None,
    };
    let result = CodexCollector::new().collect(&home, &[process], &[owner]);
    let agent = &result.agents[0];
    assert_eq!(agent.name, "Readable title");
    assert_eq!(agent.version.as_deref(), Some("0.164.0"));
    assert_eq!(agent.activity, Activity::Unknown);
    assert_eq!(agent.usage.context_tokens, None);
    assert_eq!(agent.usage.output_tokens, None);
}

#[test]
fn wal_completion_is_visible_while_writer_remains_open() {
    let fixture = Fixture::new();
    fixture.thread("session");
    fixture
        .history
        .pragma_update(None, "wal_autocheckpoint", 0)
        .unwrap();
    fixture.turn("session", 1, "inProgress");
    let owners = [fixture.owner("session")];
    let mut collector = CodexCollector::new();
    let before = collector.collect(
        &fixture.home,
        std::slice::from_ref(&fixture.process),
        &owners,
    );
    assert_eq!(before.agents[0].activity, Activity::Working);
    fixture.history.execute("UPDATE thread_turns SET status='completed',completed_at=1794378600 WHERE thread_id='session'", []).unwrap();
    assert!(
        fixture
            .home
            .path
            .join("thread_history_1.sqlite-wal")
            .exists()
    );
    let after = collector.collect(
        &fixture.home,
        std::slice::from_ref(&fixture.process),
        &owners,
    );
    assert_eq!(after.agents[0].activity, Activity::Idle);
    assert_eq!(after.agents[0].last_activity_ms, Some(1794378600000));
}

#[test]
fn unsupported_schema_still_keeps_live_identity_and_available_metadata() {
    let temp = TempDir::new().unwrap();
    let home = Home {
        label: "schema-drift".into(),
        path: temp.path().into(),
        origin: crate::model::Origin::Named,
    };
    let state = database::fixture(home.path.join("state_11.sqlite"));
    state.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY,model TEXT); INSERT INTO threads VALUES ('session','future-model');").unwrap();
    let history = database::fixture(home.path.join("thread_history_3.sqlite"));
    history.execute_batch("CREATE TABLE thread_turns (thread_id TEXT,rollout_ordinal INTEGER,status TEXT); INSERT INTO thread_turns VALUES ('session',1,'inProgress');").unwrap();
    let process = process();
    let owner = SessionOwner {
        session_id: "session".into(),
        owner: process.key,
        evidence: "synthetic".into(),
        rollout_path: None,
    };
    let result = CodexCollector::new().collect(&home, &[process], &[owner]);
    assert_eq!(result.agents.len(), 1);
    assert_eq!(result.agents[0].model.as_deref(), Some("future-model"));
    assert_eq!(result.agents[0].activity, Activity::Unknown);
    assert_eq!(
        notes(&result),
        [
            "Sessions can lack some details: the database of this Codex home does not have them all.",
            "A subagent can show on its own: TTAM cannot look up in the database of this Codex home which session started it.",
            "How long a session has been in its state, and its context, can be unknown: the database of this Codex home does not have all times of a turn.",
            "Sessions can lack a state and context: TTAM cannot look up turns in the database of this Codex home.",
            "Sessions lack a latest tool: TTAM cannot look up tool calls in the database of this Codex home.",
            "The context of a Codex session is unknown: TTAM could not look up its latest turn.",
        ]
    );
}

/// The notes of a pass, in order.
fn notes(result: &ProviderResult) -> Vec<&str> {
    let notes = result.diagnostics.iter();
    notes.map(|note| note.message.as_str()).collect()
}

/// Only what TTAM looked up can be said to be missing.
#[test]
fn a_note_says_why_the_context_of_a_session_is_unknown() {
    let fixture = Fixture::new();
    fixture.thread("session");
    let why = |expected: &str| {
        let result = fixture.collect(&["session"]);
        let note = format!("The context of a Codex session is unknown: {expected}.");
        assert_eq!(notes(&result).last(), Some(&note.as_str()));
        let note = format!("Context unknown: {expected}.");
        let told = &result.agents[0].notes;
        assert!(told.contains(&note), "{told:?}");
    };
    let unreadable = |database: &Connection| {
        let mode = database.pragma_update(None, "journal_mode", "DELETE");
        mode.unwrap();
    };
    why("the turn database of its home has no entry for it");
    fixture.turn("session", 1, "completed");
    why("the database of its home names no rollout of it");
    unreadable(&fixture.state);
    why("TTAM could not look up its rollout");
    unreadable(&fixture.history);
    why("TTAM could not look up its latest turn");
}

/// Of a home whose files cannot be listed it is not known which database is
/// the newest, so none is read.
#[test]
fn a_home_that_cannot_be_listed_says_what_its_sessions_can_lack() {
    let fixture = Fixture::new();
    fixture.thread("session");
    let home = Home {
        path: fixture.home.path.join("missing"),
        ..fixture.home.clone()
    };
    let process = std::slice::from_ref(&fixture.process);
    let result = CodexCollector::new().collect(&home, process, &[fixture.owner("session")]);
    assert_eq!(result.agents[0].model, None);
    assert_eq!(
        notes(&result),
        [
            "Sessions can lack a model, state and context: TTAM could not look at every file of this Codex home, so it read none of its databases.",
            "The context of a Codex session is unknown: TTAM could not look up its latest turn.",
        ]
    );
}

#[test]
fn schema_requiring_scan_or_sort_is_not_used() {
    let temp = TempDir::new().unwrap();
    let home = Home {
        label: "unindexed".into(),
        path: temp.path().into(),
        origin: crate::model::Origin::Named,
    };
    let state = database::fixture(home.path.join("state_5.sqlite"));
    state.execute_batch("CREATE TABLE threads (id TEXT,model TEXT); INSERT INTO threads VALUES ('session','must-not-read');").unwrap();
    let history = database::fixture(home.path.join("thread_history_1.sqlite"));
    history.execute_batch("CREATE TABLE thread_turns(thread_id TEXT,rollout_ordinal INTEGER,status TEXT); CREATE INDEX incomplete_index ON thread_turns(thread_id); INSERT INTO thread_turns VALUES ('session',1,'inProgress');").unwrap();
    let process = process();
    let owner = SessionOwner {
        session_id: "session".into(),
        owner: process.key,
        evidence: "synthetic".into(),
        rollout_path: None,
    };
    let result = CodexCollector::new().collect(&home, &[process], &[owner]);
    assert_eq!(result.agents[0].model, None);
    assert_eq!(result.agents[0].activity, Activity::Unknown);
}

#[test]
fn an_unknown_status_is_unknown_and_an_ended_turn_idle_or_failed() {
    let fixture = Fixture::new();
    for (index, status) in ["newFutureStatus", "interrupted", "failed", "in_progress"]
        .into_iter()
        .enumerate()
    {
        let id = format!("session-{index}");
        fixture.thread(&id);
        fixture.turn(&id, 1, status);
    }
    let result = fixture.collect(&["session-0", "session-1", "session-2", "session-3"]);
    let states: Vec<_> = result
        .agents
        .iter()
        .map(|a| (a.activity, a.activity_since_ms))
        .collect();
    let ended = Some(1_794_378_600_000);
    assert_eq!(
        states,
        [
            (Activity::Unknown, None),
            (Activity::Idle, ended),
            (Activity::Failed, ended),
            (Activity::Unknown, None)
        ]
    );
    assert_eq!(
        result
            .diagnostics
            .iter()
            .filter(|d| d.message.contains("no status that TTAM knows"))
            .count(),
        1
    );
}

#[test]
fn a_failed_turn_names_its_error_until_the_next_turn() {
    let info = |info: serde_json::Value| {
        serde_json::json!({"message": "PRIVATE CONTENT SENTINEL", "codexErrorInfo": info})
            .to_string()
    };
    let answer = |status: serde_json::Value| {
        info(serde_json::json!({"httpConnectionFailed": {"httpStatusCode": status}}))
    };
    let fixture = Fixture::new();
    fixture.thread("session");
    fixture.turn("session", 1, "failed");
    let named = |name: &str| Some(info(name.into()));
    for (error, failure) in [
        (named("usageLimitExceeded"), TurnFailure::UsageLimit),
        (named("apiKeySpendLimitExceeded"), TurnFailure::UsageLimit),
        (named("projectSpendLimitExceeded"), TurnFailure::UsageLimit),
        (
            named("organizationSpendLimitExceeded"),
            TurnFailure::UsageLimit,
        ),
        (named("gatewaySpendLimitExceeded"), TurnFailure::UsageLimit),
        (named("rateLimitExceeded"), TurnFailure::RateLimit),
        (named("internalServerError"), TurnFailure::ServerError),
        (named("serverOverloaded"), TurnFailure::ServerError),
        (named("unauthorized"), TurnFailure::SignIn),
        (Some(answer(503.into())), TurnFailure::ServerError),
        (Some(answer(429.into())), TurnFailure::RateLimit),
        (Some(answer(401.into())), TurnFailure::SignIn),
        (Some(answer(404.into())), TurnFailure::Other),
        (Some(answer(serde_json::Value::Null)), TurnFailure::Other),
        (named("contextWindowExceeded"), TurnFailure::Other),
        (Some(info(serde_json::json!([429]))), TurnFailure::Other),
        (
            Some(info(serde_json::json!({
                "httpConnectionFailed": {"httpStatusCode": 429},
                "another": {"httpStatusCode": 429},
            }))),
            TurnFailure::Other,
        ),
        (Some(info(serde_json::Value::Null)), TurnFailure::Other),
        (Some("{}".into()), TurnFailure::Other),
        (Some("not JSON".into()), TurnFailure::Other),
        (None, TurnFailure::Other),
    ] {
        fixture
            .history
            .execute("UPDATE thread_turns SET error_json = ?1", [&error])
            .unwrap();
        let result = fixture.collect(&["session"]);
        let agent = &result.agents[0];
        assert_eq!(
            (agent.activity, agent.failure),
            (Activity::Failed, Some(failure)),
            "{error:?}"
        );
        assert_eq!(agent.error_id.as_deref(), Some("turn-1"));
        let row = serde_json::to_string(agent).unwrap();
        assert!(!row.contains("PRIVATE CONTENT SENTINEL"));
    }
    let mut stopped = fixture.process.clone();
    stopped.suspended = true;
    let owner = fixture.owner("session");
    let result = CodexCollector::new().collect(&fixture.home, &[stopped], &[owner]);
    let agent = &result.agents[0];
    assert_eq!((agent.activity, agent.failure), (Activity::Suspended, None));
    assert_eq!(agent.error_id, None);
    fixture.turn("session", 2, "inProgress");
    let agent = fixture.collect(&["session"]).agents.remove(0);
    assert_eq!((agent.activity, agent.failure), (Activity::Working, None));
}

#[test]
fn unreadable_native_database_never_uses_rollout_activity_fallback() {
    let fixture = Fixture::new();
    fixture.thread("session");
    let path = fixture.home.path.join("synthetic-rollout.jsonl");
    fs::write(
        &path,
        concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session\"}}\n",
            "{\"type\":\"turn_context\",\"payload\":{\"model\":\"stale-rollout-model\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n",
        ),
    )
    .unwrap();
    let mut owner = fixture.owner("session");
    owner.rollout_path = Some(path);
    // A newer, unreadable version must not fall back to either an older DB
    // or the stale native rollout file.
    fs::write(
        fixture.home.path.join("state_6.sqlite"),
        b"synthetic invalid SQLite",
    )
    .unwrap();
    let result = CodexCollector::new().collect(
        &fixture.home,
        std::slice::from_ref(&fixture.process),
        &[owner],
    );
    assert_eq!(result.agents[0].activity, Activity::Unknown);
    assert_eq!(result.agents[0].model, None);
}

#[test]
fn typed_item_class_and_millisecond_timestamp_without_content() {
    let fixture = Fixture::new();
    fixture.thread("session");
    fixture.turn("session", 1, "completed");
    fixture.history.execute(
        "INSERT INTO thread_items VALUES ('session','turn-1','item-1',1,'commandExecution',20,1794378660000,1794378720000,'PRIVATE CONTENT SENTINEL')", []
    ).unwrap();
    let result = fixture.collect(&["session"]);
    let agent = &result.agents[0];
    assert_eq!(agent.activity, Activity::Idle);
    assert_eq!(agent.last_tool.as_deref(), Some("commandExecution"));
    assert_eq!(agent.last_activity_ms, Some(1794378720000));
    assert!(
        !serde_json::to_string(agent)
            .unwrap()
            .contains("PRIVATE CONTENT SENTINEL")
    );
}

#[test]
fn read_only_connection_rejects_mutations() {
    let fixture = Fixture::new();
    let mut diagnostics = diagnostics(&fixture.home);
    let insert = read_database(
        &fixture.home.path.join("state_5.sqlite"),
        Instant::now() + COLLECTION_BUDGET,
        &mut diagnostics,
        "test",
        |conn, _| conn.execute("INSERT INTO threads(id) VALUES ('forbidden')", []),
    );
    assert!(matches!(insert, Some(Err(_))), "{insert:?}");
    assert_eq!(
        fixture
            .state
            .query_row("SELECT count(*) FROM threads", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn surface_names_the_client_from_the_originator_and_never_guesses_from_vscode() {
    let cases: &[(Option<&str>, Option<&str>, Option<&str>)] = &[
        (Some("T3 Code"), Some("vscode"), Some("t3-code")),
        (Some("codex_exec"), Some("exec"), Some("exec")),
        (Some("codex-tui"), Some("vscode"), Some("cli")),
        (Some("codex_vscode"), Some("vscode"), Some("vscode")),
        (Some("Codex Desktop"), Some("vscode"), Some("codex-desktop")),
        (
            Some("Synthetic Client"),
            Some("vscode"),
            Some("Synthetic Client"),
        ),
        (Some("  "), Some("vscode"), Some("app-server")),
        (None, Some("vscode"), Some("app-server")),
        (None, Some("exec"), Some("exec")),
        (None, Some("cli"), Some("cli")),
        (None, Some("subagent"), None),
        (None, Some(r#"{"subagent":{"other":"guardian"}}"#), None),
        (Some("T3 Code"), Some(r#"{"subagent":{}}"#), Some("t3-code")),
        (None, None, None),
    ];
    for &(originator, source, expected) in cases {
        let found = codex_surface(originator, source, "thread row");
        assert_eq!(
            found.as_ref().map(|(surface, _)| surface.as_str()),
            expected,
            "{originator:?} {source:?}"
        );
        if let Some((_, evidence)) = found {
            match originator.map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) => assert!(evidence.contains(&format!("originator {raw:?}"))),
                None => {
                    assert!(evidence.contains("source") && evidence.contains("no originator"))
                }
            }
        }
    }

    // Through the state database, with and without the column.
    let fixture = Fixture::new();
    fixture.thread("session");
    fixture
        .state
        .execute("UPDATE threads SET source = 'vscode'", [])
        .unwrap();
    let result = fixture.collect(&["session"]);
    assert_eq!(result.agents[0].surface.as_deref(), Some("app-server"));
    fixture
        .state
        .execute_batch(
            "ALTER TABLE threads ADD COLUMN originator TEXT;
             UPDATE threads SET originator = 'T3 Code';",
        )
        .unwrap();
    let result = fixture.collect(&["session"]);
    let agent = &result.agents[0];
    assert_eq!(agent.surface.as_deref(), Some("t3-code"));
    assert_eq!(
        agent.surface_source.as_deref(),
        Some(r#"Codex thread row originator "T3 Code""#)
    );
    let verdict = result.verdicts.iter().find(|v| v.row_id.is_some()).unwrap();
    assert!(
        verdict
            .details
            .iter()
            .any(|d| d == r#"surface t3-code (Codex thread row originator "T3 Code")"#),
        "{:?}",
        verdict.details
    );
}

#[test]
fn timestamp_parser_and_integer_seconds_preserve_units() {
    assert_eq!(unix_ms("2026-11-11T06:20:00Z"), Some(1794378000000));
    assert_eq!(unix_ms("not-a-time"), None);
    assert_eq!(unix_ms("1900-01-01T00:00:00Z"), None);
    let conn = Connection::open_in_memory().unwrap();
    let timestamps = conn
        .query_row(
            "SELECT 1794378000,9223372036854775807,-1,'2026-11-11T06:20:00Z'",
            [],
            |row| {
                Ok((
                    sql_timestamp(row, 0)?,
                    sql_timestamp(row, 1)?,
                    sql_timestamp(row, 2)?,
                    sql_timestamp(row, 3)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        timestamps,
        (Some(1794378000000), None, None, Some(1794378000000))
    );
}

/// `count` native threads, each with a completed turn and a rollout
/// whose newest reading, `1000 + index` tokens, follows the turn's start.
fn native_threads(fixture: &Fixture, count: usize) -> Vec<String> {
    let ids: Vec<_> = (0..count).map(|i| format!("thread-{i}")).collect();
    for (index, id) in ids.iter().enumerate() {
        fixture.thread(id);
        fixture.turn(id, 1, "completed");
        let path = fixture.home.path.join(format!("{id}.jsonl"));
        let header = format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"session_id\":\"{id}\",\"history_mode\":\"paginated\"}}}}
"
        );
        let reading = token_line("2026-11-11T06:20:10Z", 1000 + index as u64, 10);
        fs::write(&path, format!("{header}{reading}")).unwrap();
        fixture
            .state
            .execute(
                "UPDATE threads SET rollout_path=?1 WHERE id=?2",
                params![path.to_str().unwrap(), id],
            )
            .unwrap();
    }
    ids
}

#[test]
fn one_read_of_the_history_rechecks_every_thread_of_a_pass() {
    for count in [1, 4] {
        let fixture = Fixture::new();
        let ids = native_threads(&fixture, count);
        let ids: Vec<_> = ids.iter().map(String::as_str).collect();
        let (result, reads) = collect_disturbed(&fixture, &ids, 1, |_| {});
        // One read for the pass's rows, one that rechecks every thread's
        // latest turn after its rollout was read.
        assert_eq!(reads, 2, "{count} threads");
        assert_eq!(result.agents.len(), count);
        for (index, agent) in result.agents.iter().enumerate() {
            assert_eq!(agent.usage.context_tokens, Some(1000 + index as u64));
        }
    }
}

#[test]
fn a_turn_that_starts_before_the_recheck_leaves_only_its_thread_unknown() {
    let fixture = Fixture::new();
    let ids = native_threads(&fixture, 3);
    let ids: Vec<_> = ids.iter().map(String::as_str).collect();
    // Every rollout has been read when the history is read again. The new
    // turn starts in the second of the one before it, so only its ID tells.
    let (result, _) = collect_disturbed(&fixture, &ids, 1, |path| {
        database::fixture(path)
            .execute(
                "INSERT INTO thread_turns (thread_id,turn_id,rollout_ordinal,status,started_at) VALUES ('thread-1','turn-2',2,'inProgress',1794378000)",
                [],
            )
            .unwrap();
    });
    let [first, changed, last] = &result.agents[..] else {
        panic!("three rows");
    };
    assert_eq!(first.usage.context_tokens, Some(1000));
    assert_eq!(last.usage.context_tokens, Some(1002));
    assert_eq!(changed.usage.context_tokens, None);
    assert!(
        changed
            .notes
            .iter()
            .any(|n| n.contains("its latest turn changed during this scan")),
        "{:?}",
        changed.notes
    );
}

#[test]
fn a_recheck_that_gives_no_answer_leaves_every_thread_unknown() {
    let fixture = Fixture::new();
    let ids = native_threads(&fixture, 3);
    let ids: Vec<_> = ids.iter().map(String::as_str).collect();
    let (result, _) = collect_disturbed(&fixture, &ids, 1, |path| {
        // A rollback journal beside the database: no read answers.
        let mut journal = path.as_os_str().to_owned();
        journal.push("-journal");
        fs::write(journal, [1; 512]).unwrap();
    });
    assert_eq!(result.agents.len(), 3);
    for agent in &result.agents {
        // What the pass's first read gave stands.
        assert_eq!(agent.activity, Activity::Idle);
        assert_eq!(agent.usage.context_tokens, None);
        assert!(
            agent
                .notes
                .iter()
                .any(|n| n.contains("could not read its latest turn again after its rollout")),
            "{:?}",
            agent.notes
        );
    }
    assert!(
        !result
            .diagnostics
            .iter()
            .any(|d| d.message.contains("a database of this Codex home")),
        "{:?}",
        result.diagnostics
    );
}
