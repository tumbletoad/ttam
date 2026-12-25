use super::super::tests::{CHILD, Fixture, ROOT, append, process, rollout_with_tokens, token_line};
use super::super::{CodexCollector, diagnostics};
use super::*;
use crate::model::{Activity, Home, ProcessInfo, ProcessKey, ProviderResult, SessionOwner};
use rusqlite::params;
use std::time::Duration;
use tempfile::TempDir;

/// A warm pass whose one owner started before the deadline and met it
/// in its rollout read is incomplete.
#[test]
fn a_rollout_read_that_meets_the_deadline_leaves_a_warm_pass_incomplete() {
    let temp = TempDir::new().unwrap();
    let home = Home {
        label: "synthetic".into(),
        path: temp.path().into(),
        origin: crate::model::Origin::Named,
    };
    let path = home.path.join("synthetic.jsonl");
    let process = process();
    let owner = SessionOwner {
        session_id: "session".into(),
        owner: process.key,
        evidence: "synthetic exact open file".into(),
        rollout_path: Some(path.clone()),
    };
    let header =
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session\",\"source\":\"cli\"}}\n";
    let event = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n";
    fs::write(&path, format!("{header}{event}")).unwrap();
    let mut collector = CodexCollector::new();
    let warm = collector.collect(
        &home,
        std::slice::from_ref(&process),
        std::slice::from_ref(&owner),
    );
    assert!(!warm.incomplete);
    // Grown by a tail that takes far longer to read than the budget,
    // which the owner's start is well within.
    let mut tail = String::from(header);
    while tail.len() < MAX_ROLLOUT_TAIL {
        tail.push_str(event);
    }
    fs::write(&path, tail).unwrap();
    collector.budget = Some(Duration::from_millis(2));
    let result = collector.collect(
        &home,
        std::slice::from_ref(&process),
        std::slice::from_ref(&owner),
    );
    assert_eq!(result.agents.len(), 1);
    assert!(result.incomplete, "{:?}", result.diagnostics);
}

#[test]
fn native_context_requires_latest_turn_start_and_reading_timestamp() {
    let fixture = Fixture::new();
    fixture.thread("session");
    fixture.turn("session", 1, "completed");
    let path = fixture.home.path.join("native.jsonl");
    fixture
        .state
        .execute(
            "UPDATE threads SET rollout_path=?1",
            [path.to_str().unwrap()],
        )
        .unwrap();
    for at in ["2026-11-11T06:19:59Z", "invalid", ""] {
        fs::write(&path, rollout_with_tokens(at, 33000, 500)).unwrap();
        let agent = &fixture.collect(&["session"]).agents[0];
        assert_eq!(agent.activity, Activity::Idle);
        assert_eq!(agent.usage.context_tokens, None);
        assert_eq!(agent.usage.output_tokens, None);
        assert!(agent.notes.iter().any(|n| n.contains("Context unknown")));
    }
    fs::write(
        &path,
        rollout_with_tokens("2026-11-11T06:20:00Z", 33000, 500),
    )
    .unwrap();
    let fresh = fixture.collect(&["session"]);
    assert_eq!(fresh.agents[0].usage.context_tokens, Some(33000));
    assert_eq!(fresh.agents[0].usage.context_capacity, Some(200000));
    assert_eq!(
        fresh.agents[0].usage.context_observed_at_ms,
        Some(1794378000000)
    );
    assert_eq!(fresh.agents[0].usage.output_since_start, Some(0));
    assert_eq!(fresh.agents[0].activity, Activity::Idle);
    assert!(
        !serde_json::to_string(&fresh.agents[0])
            .unwrap()
            .contains("PRIVATE CONTENT SENTINEL")
    );
    fixture
        .history
        .execute("UPDATE thread_turns SET started_at=1794378001", [])
        .unwrap();
    assert_eq!(
        fixture.collect(&["session"]).agents[0].usage.context_tokens,
        None
    );
    fixture
        .history
        .execute("UPDATE thread_turns SET started_at=NULL", [])
        .unwrap();
    assert_eq!(
        fixture.collect(&["session"]).agents[0].usage.context_tokens,
        None
    );
}

#[test]
fn native_output_baseline_survives_missing_reading_and_never_replays_history() {
    let fixture = Fixture::new();
    fixture.thread("session");
    fixture.turn("session", 1, "inProgress");
    let path = fixture.home.path.join("native.jsonl");
    let mut owner = fixture.owner("session");
    owner.rollout_path = Some(path.clone());
    let mut collector = CodexCollector::new();
    // Rollouts are append-only; each cycle sees what was added.
    fs::write(&path, rollout_with_tokens("2026-11-11T06:19:59Z", 42, 1)).unwrap();
    let begins_again: Vec<u64> = std::iter::once(1_008).chain(1..=300).collect();
    for (at, totals, expected) in [
        ("06:20:00", &[500][..], 0),
        ("06:20:01", &[520], 20),
        ("06:20:02", &[5], 20),
        ("06:20:03", &[8], 23),
        ("06:20:04", &begins_again, 1_322),
    ] {
        for (ms, total) in totals.iter().enumerate() {
            let at = format!("2026-11-11T{at}.{ms:03}Z");
            append(&path, &token_line(&at, 42, *total));
        }
        let result = collector.collect(
            &fixture.home,
            std::slice::from_ref(&fixture.process),
            std::slice::from_ref(&owner),
        );
        assert_eq!(result.agents[0].usage.output_since_start, Some(expected));
    }
    fixture
        .history
        .execute("UPDATE thread_turns SET started_at=1794378060", [])
        .unwrap();
    let result = collector.collect(
        &fixture.home,
        std::slice::from_ref(&fixture.process),
        &[owner],
    );
    assert_eq!(result.agents[0].usage.context_tokens, None);
    assert_eq!(result.agents[0].usage.output_since_start, Some(1_322));
}

/// Its token counts date the output, however late a pass reads them. A
/// pass that reads none, for its budget, a new turn or a record still being
/// written, moves nothing.
#[test]
fn a_rollout_dates_its_output() {
    let fixture = Fixture::new();
    fixture.thread("session");
    fixture.turn("session", 1, "inProgress");
    let path = fixture.home.path.join("native.jsonl");
    let mut owner = fixture.owner("session");
    owner.rollout_path = Some(path.clone());
    let mut collector = CodexCollector::new();
    let mut row = crate::output::Output::default();
    let date = |time: &str| format!("2026-11-11T{time}Z");
    let at = |time: &str| unix_ms(&date(time)).unwrap();
    let wrote = |time, total| append(&path, &token_line(&date(time), 42, total));
    // The tokens of the hour, since when they are counted, and whether
    // the row has been read twice.
    let mut pass = |time: &str, budget| {
        collector.budget = budget;
        let (home, owners) = (&fixture.home, std::slice::from_ref(&owner));
        let result = collector.collect(home, std::slice::from_ref(&fixture.process), owners);
        let agent = &result.agents[0];
        row.read(result.output_written.get(&agent.id), at(time));
        let from_ms = crate::output::hour_from([&row].into_iter(), at(time));
        let hour = row.hour(from_ms.unwrap_or(0));
        (hour.tokens, hour.since_ms, row.is_counted())
    };
    fs::write(&path, rollout_with_tokens(&date("06:20:00"), 42, 500)).unwrap();
    let first = Some(at("06:20:05"));
    assert_eq!(pass("06:20:05", None), (0, first, false));
    let (none, all) = (Some(Duration::ZERO), None);
    let line = token_line(&date("06:21:00"), 42, 3_500);
    append(&path, &line[..150]);
    assert_eq!(pass("06:21:00", all), (0, first, false));
    append(&path, &line[150..]);
    assert_eq!(pass("06:22:00", none), (0, first, false));
    assert_eq!(pass("08:20:05", all), (0, first, true));
    // A copy of an older count.
    wrote("06:20:30", 9_000);
    wrote("08:20:10", 3_510);
    assert_eq!(pass("08:20:10", all), (10, first, true));
    let turn = |started: u64| {
        let sql = "UPDATE thread_turns SET started_at=?1";
        let started = i64::try_from(started / 1_000).unwrap();
        fixture.history.execute(sql, [started]).unwrap();
    };
    wrote("08:21:00", 3_600);
    turn(at("08:22:00"));
    assert_eq!(pass("08:22:00", all), (10, first, true));
    wrote("08:23:00", 3_607);
    assert_eq!(pass("08:23:00", all), (107, first, true));
    // More than a pass may read: what the bounded tail does not show has no
    // date but the last count and the next.
    wrote("08:24:00", 3_700);
    append(&path, &format!("{}\n", "x".repeat(ROLLOUT_BYTE_BUDGET)));
    wrote("08:50:00", 4_000);
    wrote("08:51:00", 4_001);
    assert_eq!(pass("08:52:00", all), (501, first, true));
    assert_eq!(pass("09:24:00", all), (1, Some(at("08:50:00")), true));
}

#[test]
fn output_since_start_restarts_when_another_process_takes_the_thread_over() {
    let fixture = Fixture::new();
    fixture.thread("session");
    fixture.turn("session", 1, "inProgress");
    let path = fixture.home.path.join("native.jsonl");
    let mut owner = fixture.owner("session");
    owner.rollout_path = Some(path.clone());
    let mut collector = CodexCollector::new();
    fs::write(&path, rollout_with_tokens("2026-11-11T06:19:59Z", 42, 1)).unwrap();
    let mut process = fixture.process.clone();
    let mut collect = |process: &ProcessInfo, owner: &SessionOwner| {
        collector.collect(
            &fixture.home,
            std::slice::from_ref(process),
            std::slice::from_ref(owner),
        )
    };
    append(&path, &token_line("2026-11-11T06:20:00Z", 42, 500));
    assert_eq!(
        collect(&process, &owner).agents[0].usage.output_since_start,
        Some(0)
    );
    append(&path, &token_line("2026-11-11T06:20:01Z", 42, 520));
    let first = collect(&process, &owner);
    assert_eq!(first.agents[0].usage.output_since_start, Some(20));
    // Another process now owns the thread: a new row with its own count.
    process.key = ProcessKey {
        pid: 4343,
        started: 223_456,
    };
    owner.owner = process.key;
    append(&path, &token_line("2026-11-11T06:20:02Z", 42, 530));
    let taken = collect(&process, &owner);
    let row = &taken.agents[0];
    assert_ne!(row.id, first.agents[0].id);
    assert_eq!(row.conversation, first.agents[0].conversation);
    assert_eq!(row.usage.output_since_start, Some(0));
    // The rollout cache stays with the conversation.
    assert_eq!(row.usage.context_tokens, Some(42));
    append(&path, &token_line("2026-11-11T06:20:03Z", 42, 545));
    let mut since_start =
        |process: &ProcessInfo, owner| collect(process, owner).agents[0].usage.output_since_start;
    assert_eq!(since_start(&process, &owner), Some(15));
    // The first process has it for a turn that no pass read a count of.
    let started = unix_ms("2026-11-11T06:21:00Z").unwrap() / 1_000;
    fixture
        .history
        .execute(
            "UPDATE thread_turns SET started_at=?1",
            [i64::try_from(started).unwrap()],
        )
        .unwrap();
    let mut before = owner.clone();
    before.owner = fixture.process.key;
    assert_eq!(since_start(&fixture.process, &before), None);
    append(&path, &token_line("2026-11-11T06:21:01Z", 42, 900));
    append(&path, &token_line("2026-11-11T06:21:02Z", 42, 910));
    assert_eq!(since_start(&process, &owner), Some(0));
    append(&path, &token_line("2026-11-11T06:21:03Z", 42, 914));
    assert_eq!(since_start(&process, &owner), Some(4));
}

#[test]
fn latest_call_context_never_uses_cumulative_total_or_cross_record_capacity() {
    let mut meta = RolloutReading::default();
    let observe = |meta: &mut RolloutReading, info: &str, at: &str| {
        let record = serde_json::from_str::<RolloutRecord>(&format!(r#"{{"type":"event_msg","timestamp":"{at}","payload":{{"type":"token_count","info":{info},"content":"PRIVATE CONTENT SENTINEL"}}}}"#)).unwrap();
        meta.observe_tokens(record.payload.info, unix_ms(at));
    };
    observe(
        &mut meta,
        r#"{"last_token_usage":{"total_tokens":42},"total_token_usage":{"total_tokens":987654,"output_tokens":500},"model_context_window":200000}"#,
        "2026-11-11T06:20:00Z",
    );
    assert_eq!(meta.usage.context_tokens, Some(42));
    assert_eq!(meta.usage.context_capacity, Some(200000));
    assert_eq!(meta.usage.stored_total_tokens, Some(987654));
    assert_eq!(meta.usage.context_observed_at_ms, Some(1794378000000));
    observe(
        &mut meta,
        r#"{"last_token_usage":{"total_tokens":50}}"#,
        "2026-11-11T06:20:01Z",
    );
    assert_eq!(meta.usage.context_tokens, Some(50));
    assert_eq!(meta.usage.context_capacity, None);
    observe(
        &mut meta,
        r#"{"total_token_usage":{"total_tokens":999999},"model_context_window":400000}"#,
        "2026-11-11T06:20:02Z",
    );
    assert_eq!(meta.usage.context_tokens, None);
    assert_eq!(meta.usage.context_capacity, None);
    observe(
        &mut meta,
        r#"{"last_token_usage":{"total_tokens":100},"model_context_window":200000}"#,
        "invalid",
    );
    assert_eq!(meta.usage.context_tokens, None);
    observe(&mut meta, "null", "2026-11-11T06:20:03Z");
    assert_eq!(meta.usage.context_tokens, None);
}

#[test]
fn output_since_start_counts_only_positive_post_baseline_deltas_and_rebaselines_resets() {
    let mut counter = OutputCounter::default();
    let row = process().key;
    let mut dated = 0;
    for (totals, expected) in [
        (&[(9, 400), (10, 500)][..], 0),
        (&[(10, 500)], 0),
        (&[(10, 500), (11, 520)], 20),
        // An older record is a copy, now and in every later pass.
        (&[(11, 520), (9, 10_000)], 20),
        (&[(11, 520), (9, 10_000), (9, 490), (12, 530)], 30),
        (&[(12, 530), (13, 5)], 30),
        (&[(13, 5), (14, 8)], 33),
        // It also began again between two passes.
        (&[(14, 8), (15, 30), (16, 2), (17, 9)], 62),
        (&[(17, 9), (18, 12), (16, 2), (17, 9)], 65),
        // A copy in the same millisecond, in every pass that reads it.
        (&[(18, 12), (18, 15), (18, 12)], 68),
        (&[(18, 12), (18, 15), (18, 12)], 68),
        (&[], 68),
    ] {
        totals.iter().for_each(|total| counter.read(*total));
        dated += counter.tell(row, true).unwrap().hour(20).0;
        assert_eq!(counter.since_start(row), Some(expected), "{totals:?}");
        assert_eq!(dated, expected, "{totals:?}");
    }
}

/// Loads a synthetic paginated-history fixture: rollouts in the record
/// shapes observed from Codex 0.167 app-servers (2026-11-14), with matching
/// thread, spawn-edge and turn rows. Rollouts are copied into the temporary
/// home so tests can append to them.
fn paginated(fixture: &Fixture) -> serde_json::Value {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex/paginated-0.167");
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("fixture.json")).unwrap()).unwrap();
    for thread in manifest["threads"].as_array().unwrap() {
        let id = thread["id"].as_str().unwrap();
        let file = thread["rollout"].as_str().unwrap();
        let path = fixture.home.path.join(file);
        fs::copy(dir.join(file), &path).unwrap();
        fixture.state.execute(
            "INSERT INTO threads (id,source,model,cli_version,history_mode,tokens_used,updated_at_ms,rollout_path,first_user_message)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'PRIVATE CONTENT SENTINEL')",
            params![
                id,
                thread["source"].as_str(),
                thread["model"].as_str(),
                thread["cli_version"].as_str(),
                thread["history_mode"].as_str(),
                thread["tokens_used"].as_i64(),
                thread["updated_at_ms"].as_i64(),
                path.to_str().unwrap(),
            ],
        ).unwrap();
        if let Some(parent) = thread["parent"].as_str() {
            fixture
                .state
                .execute(
                    "INSERT INTO thread_spawn_edges VALUES (?1,?2,'open')",
                    params![id, parent],
                )
                .unwrap();
        }
    }
    for turn in manifest["turns"].as_array().unwrap() {
        fixture.history.execute(
            "INSERT INTO thread_turns (thread_id,turn_id,rollout_ordinal,status,started_at,completed_at,root_turn_id)
             VALUES (?1,?2,?3,?4,?5,?6,?2)",
            params![
                turn["thread"].as_str(),
                turn["turn_id"].as_str(),
                turn["ordinal"].as_i64(),
                turn["status"].as_str(),
                turn["started_at"].as_i64(),
                turn["completed_at"].as_i64(),
            ],
        ).unwrap();
    }
    manifest
}

fn no_private_content(result: &ProviderResult) {
    for agent in &result.agents {
        assert!(
            !serde_json::to_string(agent)
                .unwrap()
                .contains("PRIVATE CONTENT SENTINEL")
        );
    }
    for verdict in &result.verdicts {
        assert!(
            !verdict
                .details
                .iter()
                .any(|d| d.contains("PRIVATE CONTENT SENTINEL"))
        );
    }
}

#[test]
fn paginated_rollouts_with_thread_and_root_session_ids_supply_native_context() {
    // Codex 0.150+ session_meta carries both `id` (the thread) and
    // `session_id` (the root session; a subagent's parent). Both the
    // hosted root and its child must yield their own latest-call context.
    let fixture = Fixture::new();
    paginated(&fixture);
    let result = fixture.collect(&[ROOT, CHILD]);
    no_private_content(&result);
    // Nothing is missing, so no note says that something is.
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    let root = &result.agents[0];
    // This schema has no originator column, and `vscode` names no client.
    assert_eq!(root.surface.as_deref(), Some("app-server"));
    assert!(result.agents[1].surface.is_none());
    assert_eq!(root.activity, Activity::Idle);
    assert_eq!(root.usage.context_tokens, Some(42500));
    assert_eq!(root.usage.context_capacity, Some(475000));
    assert_eq!(
        root.usage.context_observed_at_ms,
        unix_ms("2026-11-11T06:10:12.750Z")
    );
    let source = root.usage.context_source.as_deref().unwrap();
    assert!(source.contains("last_token_usage") && source.contains("latest persisted turn start"));
    assert!(
        root.usage
            .context_capacity_source
            .as_deref()
            .unwrap()
            .contains("model_context_window")
    );
    assert_eq!(root.usage.output_tokens, Some(1600));
    assert_eq!(root.usage.output_since_start, Some(0));
    let child = &result.agents[1];
    assert_eq!(child.parent_id.as_deref(), Some(root.id.as_str()));
    assert_ne!(child.id, root.id);
    assert_eq!(child.usage.context_tokens, Some(18250));
    assert_eq!(child.usage.context_capacity, Some(272000));
    let shown = result
        .verdicts
        .iter()
        .find(|v| v.session_id.as_deref() == Some(ROOT))
        .unwrap();
    for said in [
        "model synthetic-model",
        "context 42500 tokens",
        "capacity 475000",
    ] {
        assert!(shown.details.iter().any(|d| d.starts_with(said)), "{said}");
    }
}

#[test]
fn cached_reading_is_rechecked_against_each_new_turn_and_explains_unknown() {
    let fixture = Fixture::new();
    paginated(&fixture);
    let path = fixture.home.path.join("root.jsonl");
    let mut collector = CodexCollector::new();
    let owners = [fixture.owner(ROOT)];
    let collect = |collector: &mut CodexCollector| {
        collector.collect(
            &fixture.home,
            std::slice::from_ref(&fixture.process),
            &owners,
        )
    };
    assert_eq!(
        collect(&mut collector).agents[0].usage.context_tokens,
        Some(42500)
    );
    // A new turn is persisted before its rollout records are visible: the
    // unchanged, cached reading predates it and is no longer current.
    fixture.history.execute(
        "INSERT INTO thread_turns (thread_id,turn_id,rollout_ordinal,status,started_at) VALUES (?1,'turn-3',60,'inProgress',1794377500)",
        [ROOT],
    ).unwrap();
    let waiting = collect(&mut collector);
    let agent = &waiting.agents[0];
    assert_eq!(agent.activity, Activity::Working);
    assert_eq!(agent.usage.context_tokens, None);
    assert_eq!(agent.usage.context_capacity, None);
    assert_eq!(agent.usage.output_tokens, None);
    assert_eq!(agent.usage.output_since_start, Some(0));
    let note = agent
        .notes
        .iter()
        .find(|n| n.starts_with("Context unknown"))
        .unwrap();
    assert!(
        note.contains("no context size from its latest turn yet"),
        "{note}"
    );
    let details = &waiting.verdicts[0].details;
    assert!(details.iter().any(|d| d == "context unknown"));
    assert!(
        details
            .iter()
            .any(|d| d.contains("no context size from its latest turn yet"))
    );
    // The turn's first completed call lands in the rollout.
    append(&path, &token_line("2026-11-11T06:11:45.000Z", 47000, 2100));
    let fresh = collect(&mut collector);
    let usage = &fresh.agents[0].usage;
    assert_eq!(usage.context_tokens, Some(47000));
    assert_eq!(usage.context_capacity, Some(200000));
    assert_eq!(usage.output_since_start, Some(500));
    no_private_content(&fresh);
}

#[test]
fn rollout_is_read_once_per_change_and_reverified_when_replaced() {
    let fixture = Fixture::new();
    paginated(&fixture);
    let path = fixture.home.path.join("root.jsonl");
    let length = fs::metadata(&path).unwrap().len() as usize;
    let mut rollout = Rollout::default();
    let mut diagnostics = diagnostics(&fixture.home);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut read = |budget: &mut usize| {
        read_rollout(
            &mut rollout,
            &path,
            ROOT,
            budget,
            deadline,
            &mut diagnostics,
        )
        .map(|meta| meta.usage.context_tokens)
    };
    // First read: bounded header plus the (whole, small) tail.
    let mut budget = ROLLOUT_BYTE_BUDGET;
    assert_eq!(read(&mut budget), Ok(Some(42500)));
    assert_eq!(ROLLOUT_BYTE_BUDGET - budget, 2 * length);
    // Unchanged: the cached reading costs no bytes.
    let mut budget = ROLLOUT_BYTE_BUDGET;
    assert_eq!(read(&mut budget), Ok(Some(42500)));
    assert_eq!(budget, ROLLOUT_BYTE_BUDGET);
    // Appended: only what is new is read; identity stays verified.
    append(&path, &token_line("2026-11-11T06:10:20.000Z", 43000, 1700));
    let grown = fs::metadata(&path).unwrap().len() as usize;
    let mut budget = ROLLOUT_BYTE_BUDGET;
    assert_eq!(read(&mut budget), Ok(Some(43000)));
    assert_eq!(ROLLOUT_BYTE_BUDGET - budget, grown - length);
    // Replaced by a shorter file with another identity: re-verified.
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/codex/paginated-0.167/child.jsonl"),
        &path,
    )
    .unwrap();
    let mut budget = ROLLOUT_BYTE_BUDGET;
    assert_eq!(
        read(&mut budget),
        Err("the rollout recorded for it names another session")
    );
    // Which session it is of is unknown where the header names none, where
    // what it names is no session's ID, and where the ID is beyond what is
    // read.
    let long = "x".repeat(MAX_ROLLOUT_HEADER);
    for payload in [
        "{}".to_owned(),
        r#"{"id":""}"#.to_owned(),
        r#"{"id":"  "}"#.to_owned(),
        format!("{{\"id\":\"{ROOT}\",\"base_instructions\":{{\"text\":\"{long}\"}}}}"),
    ] {
        let line = token_line("2026-11-11T06:10:20.000Z", 43000, 1700);
        let text = format!("{{\"type\":\"session_meta\",\"payload\":{payload}}}\n{line}");
        fs::write(&path, text).unwrap();
        let mut budget = ROLLOUT_BYTE_BUDGET;
        assert_eq!(
            read(&mut budget),
            Err("TTAM could not read from the start of its rollout which session that is of")
        );
    }
}

/// A record that is still written is read once it is whole. One that is too
/// long to matter is passed over, and what did not change is not read again.
#[test]
fn a_read_goes_on_where_the_last_one_stopped() {
    let fixture = Fixture::new();
    let path = fixture.home.path.join("rollout.jsonl");
    let mut diagnostics = diagnostics(&fixture.home);
    let mut rollout = Rollout::default();
    let mut read = |rollout: &mut Rollout, deadline: Instant| {
        let mut budget = ROLLOUT_BYTE_BUDGET;
        let reading = read_rollout(
            rollout,
            &path,
            "session",
            &mut budget,
            deadline,
            &mut diagnostics,
        );
        let whole = rollout.cache.as_ref().unwrap().whole();
        let shown = reading.map(|reading| (reading.usage.context_tokens, whole));
        (shown, ROLLOUT_BYTE_BUDGET - budget)
    };
    let later = Instant::now() + Duration::from_secs(60);
    fs::write(&path, rollout_with_tokens("2026-11-11T06:20:00Z", 42, 10)).unwrap();
    assert_eq!(read(&mut rollout, later).0, Ok((Some(42), true)));
    let line = token_line("2026-11-11T06:20:10Z", 43, 20);
    append(&path, &line[..150]);
    assert_eq!(read(&mut rollout, later), (Ok((Some(42), false)), 150));
    assert_eq!(read(&mut rollout, later), (Ok((Some(42), false)), 0));
    append(&path, &line[150..]);
    let late = "this scan reached its limit for reading Codex rollouts";
    assert_eq!(read(&mut rollout, Instant::now()), (Err(late), 0));
    assert_eq!(
        read(&mut rollout, later),
        (Ok((Some(43), true)), line.len())
    );

    // The longest record that is read, and one that is longer.
    let long = |context, length| {
        let line = token_line("2026-11-11T06:20:15Z", context, 25);
        let record = line.trim_end();
        format!("{record}{}\n", " ".repeat(length - record.len()))
    };
    append(&path, &long(44, MAX_ROLLOUT_LINE));
    append(&path, &long(45, MAX_ROLLOUT_LINE + 1));
    assert_eq!(read(&mut rollout, later).0, Ok((Some(44), true)));

    let picture = "x".repeat(MAX_ROLLOUT_LINE + 1);
    append(&path, &picture);
    assert_eq!(
        read(&mut rollout, later),
        (Ok((Some(44), false)), picture.len())
    );
    append(&path, "x");
    assert_eq!(read(&mut rollout, later), (Ok((Some(44), false)), 1));
    let end = format!("\n{}", token_line("2026-11-11T06:20:20Z", 45, 30));
    append(&path, &end);
    assert_eq!(
        read(&mut rollout, later),
        (Ok((Some(45), true)), 1 + end.len())
    );

    // The time can also end between two records.
    let line = token_line("2026-11-11T06:20:30Z", 46, 40);
    append(&path, &line);
    let Rollout { cache, output } = &mut rollout;
    let known = cache.as_mut().unwrap();
    known.length = fs::metadata(&path).unwrap().len();
    let done = known.read_on(
        &mut File::open(&path).unwrap(),
        output,
        &mut { ROLLOUT_BYTE_BUDGET },
        Instant::now(),
        &mut super::super::diagnostics(&fixture.home),
    );
    assert!(!done.unwrap());
    let read = read(&mut rollout, later);
    assert_eq!(read, (Ok((Some(46), true)), line.len()));
}

/// Also one that is still longer than its last whole record, and when the pass
/// that saw its length did not read it to the end.
#[test]
fn a_rollout_that_got_shorter_is_verified_again() {
    let fixture = Fixture::new();
    let path = fixture.home.path.join("rollout.jsonl");
    let mut diagnostics = diagnostics(&fixture.home);
    let later = Instant::now() + Duration::from_secs(60);
    let session = rollout_with_tokens("2026-11-11T06:20:00Z", 42, 10);
    let line = token_line("2026-11-11T06:20:10Z", 43, 20);
    for (longer, deadline) in [
        (&line[..line.len() - 1], later),
        (&line.repeat(2), Instant::now()),
    ] {
        let mut rollout = Rollout::default();
        let mut read = |deadline| {
            let mut budget = ROLLOUT_BYTE_BUDGET;
            read_rollout(
                &mut rollout,
                &path,
                "session",
                &mut budget,
                deadline,
                &mut diagnostics,
            )
            .map(|reading| reading.usage.context_tokens)
        };
        fs::write(&path, &session).unwrap();
        assert_eq!(read(later), Ok(Some(42)));
        append(&path, longer);
        let _ = read(deadline);
        let mut other = session.replace("\"session\"", "\"another\"");
        other.push_str(&line[..line.len() - 2]);
        fs::write(&path, other).unwrap();
        assert_eq!(
            read(later),
            Err("the rollout recorded for it names another session")
        );
    }
}

/// Every record since the last read is read, so the newest reading stands also
/// behind a record as long as the tail, such as a picture.
#[test]
fn a_long_record_does_not_hide_the_newest_reading() {
    let fixture = Fixture::new();
    let path = fixture.home.path.join("rollout.jsonl");
    let mut diagnostics = diagnostics(&fixture.home);
    let deadline = Instant::now() + Duration::from_secs(60);
    let line = token_line("2026-11-11T06:20:00Z", 42, 10);
    let picture = "x".repeat(MAX_ROLLOUT_TAIL - line.len()) + "\n";
    let mut read = |rollout: &mut Rollout, budget: usize| {
        read_rollout(
            rollout,
            &path,
            "session",
            &mut { budget },
            deadline,
            &mut diagnostics,
        )
        .map(|reading| reading.usage.context_tokens)
    };
    fs::write(&path, rollout_with_tokens("2026-11-11T06:20:00Z", 42, 10)).unwrap();
    let mut warm = Rollout::default();
    assert_eq!(read(&mut warm, ROLLOUT_BYTE_BUDGET), Ok(Some(42)));
    append(&path, &picture);
    // It waits for a cycle that can read all of it.
    assert!(read(&mut warm, picture.len() - 1).is_err());
    assert_eq!(read(&mut warm, ROLLOUT_BYTE_BUDGET), Ok(Some(42)));
    // A first read has the tail alone, which begins within the reading.
    let mut first = Rollout::default();
    assert_eq!(read(&mut first, ROLLOUT_BYTE_BUDGET), Ok(None));
    append(&path, &token_line("2026-11-11T06:20:10Z", 43, 20));
    for rollout in [&mut warm, &mut first] {
        assert_eq!(read(rollout, ROLLOUT_BYTE_BUDGET), Ok(Some(43)));
    }
    let messages: Vec<_> = diagnostics.items.iter().map(|d| &*d.message).collect();
    assert_eq!(messages, [BUDGET_SPENT]);
}

/// Each has a context in the first pass, which is the only one of a one-shot
/// command, and while all of them write.
#[test]
fn nine_busy_sessions_keep_their_context() {
    let fixture = Fixture::new();
    let filler = format!(
        "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"content\":\"{}\"}}}}\n",
        "PRIVATE CONTENT SENTINEL ".repeat(1600)
    );
    let ids: Vec<_> = (0..9).map(|i| format!("session-{i}")).collect();
    let path = |id: &str| fixture.home.path.join(format!("{id}.jsonl"));
    for id in &ids {
        fixture.thread(id);
        fixture.turn(id, 1, "completed");
        let header = format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"session_id\":\"{id}\"}}}}\n"
        );
        fs::write(path(id), header + &filler.repeat(8)).unwrap();
        fixture
            .state
            .execute(
                "UPDATE threads SET rollout_path=?1 WHERE id=?2",
                params![path(id).to_str().unwrap(), id],
            )
            .unwrap();
    }
    let owners: Vec<_> = ids.iter().map(|id| fixture.owner(id)).collect();
    let mut collector = CodexCollector::new();
    for context in [1_000, 2_000, 3_000] {
        for id in &ids {
            append(&path(id), &token_line("2026-11-11T06:20:10Z", context, 10));
        }
        let result = collector.collect(
            &fixture.home,
            std::slice::from_ref(&fixture.process),
            &owners,
        );
        let shown: Vec<_> = result
            .agents
            .iter()
            .map(|agent| agent.usage.context_tokens)
            .collect();
        assert_eq!(shown, [Some(context); 9]);
        no_private_content(&result);
    }
}

#[test]
fn future_source_variants_do_not_drop_session_identity() {
    for source in [
        r#"{"subagent":"future-subagent-kind"}"#,
        r#"{"futureSource":true}"#,
    ] {
        let record = format!(
            r#"{{"type":"session_meta","payload":{{"id":"session","source":{source},"unknownContent":{{"text":"PRIVATE CONTENT SENTINEL"}}}}}}"#
        );
        let identity: IdentityRecord = serde_json::from_str(&record).unwrap();
        assert_eq!(identity.payload.thread().as_deref(), Some("session"));
    }
    // The thread identity is `id`; `session_id` names the root session and
    // is consulted only in a payload without `id`.
    for (payload, expected) in [
        (r#"{"id":"child","session_id":"root"}"#, Some("child")),
        (r#"{"session_id":"root","id":"child"}"#, Some("child")),
        (r#"{"session_id":"root"}"#, Some("root")),
        (r#"{"id":null,"session_id":"root"}"#, Some("root")),
        (r#"{}"#, None),
    ] {
        let record = format!(r#"{{"type":"session_meta","payload":{payload}}}"#);
        let identity: IdentityRecord = serde_json::from_str(&record).unwrap();
        assert_eq!(identity.payload.thread().as_deref(), expected, "{payload}");
    }
    let invalid: RolloutRecord = serde_json::from_str(r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":50,"output_tokens":2,"total_tokens":12}}}}"#).unwrap();
    let mut meta = RolloutReading::default();
    meta.observe_tokens(invalid.payload.info, Some(1));
    assert_eq!(meta.usage.stored_total_tokens, None);
}
