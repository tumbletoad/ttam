use super::super::store::MAX_MESSAGE;
use super::*;
use crate::model::now_ms;

#[test]
fn a_store_that_is_not_in_wal_mode_leaves_what_it_holds_unknown() {
    let f = Fixture::new();
    f.meta(CHAT, None, false);
    let path = f.dir(BUCKET, CHAT).join("store.db");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
        )
        .unwrap();
    fs::write(path.with_file_name("store.db-wal"), b"").unwrap();
    let cli = cli(&f.home);
    let (result, _) = f.pass(
        &mut CursorCollector::new(),
        std::slice::from_ref(&cli),
        &[(CHAT, cli.key)],
    );
    let row = &result.agents[0];
    assert!(
        row.notes
            .iter()
            .any(|n| n.contains("store could not be read this pass")),
        "{:?}",
        row.notes
    );
    assert_eq!(
        (row.model.as_deref(), row.usage.context_tokens),
        (None, None)
    );
    // The folder and title come from meta.json, which does not depend on
    // the store.
    assert_eq!(row.project.as_deref(), Some(CWD));
}

#[test]
fn a_live_chat_shows_what_its_store_and_meta_json_say_and_its_state_unknown() {
    let f = Fixture::new();
    f.meta(CHAT, Some("Synthetic task"), false);
    let cli = cli(&f.home);
    let processes = std::slice::from_ref(&cli);
    let holds = [(CHAT, cli.key)];
    let record =
        |role: &str| json!({"role": role, "message": {"content": [{"type": "text", "text": "…"}]}});
    let ended = json!({"type": "turn_ended", "status": "success"});
    let system = json!({"role": "system", "content": "…"});
    let mut collector = CursorCollector::new();
    for (chat, records, model) in [
        // A finished turn.
        (
            Chat {
                messages: vec![system.clone(), prompt(), answer("synthetic-model-high")],
                in_flight: None,
                context: Some((12_800, 256_000)),
                run: None,
            },
            vec![record("user"), record("assistant"), ended.clone()],
            Some("synthetic-model-high"),
        ),
        // A turn with a tool call pending.
        (
            Chat {
                messages: vec![
                    system.clone(),
                    prompt(),
                    answer("synthetic-model-high"),
                    prompt(),
                ],
                in_flight: Some(answer("synthetic-model-low")),
                context: Some((13_400, 256_000)),
                run: None,
            },
            vec![
                record("user"),
                record("assistant"),
                ended.clone(),
                record("user"),
            ],
            Some("synthetic-model-low"),
        ),
        // A first prompt, and no transcript.
        (
            Chat {
                messages: vec![system.clone(), prompt()],
                in_flight: None,
                context: None,
                run: None,
            },
            Vec::new(),
            None,
        ),
    ] {
        f.store(CHAT, &chat);
        if !records.is_empty() {
            transcript(&f, CHAT, &records);
        }
        // A second pass sees what the first saw, and no more.
        for _ in 0..2 {
            let (result, _) = f.pass(&mut collector, processes, &holds);
            assert_eq!(result.agents.len(), 1, "{:?}", result.diagnostics);
            let row = &result.agents[0];
            assert_eq!(
                (row.activity, row.activity_source.as_str()),
                (Activity::Unknown, Turn::Unrecorded.source())
            );
            assert_eq!(row.model.as_deref(), model);
            assert_eq!(row.usage.context_tokens, chat.context.map(|(used, _)| used));
            assert_eq!(row.last_tool, None);
        }
    }
    f.store(
        CHAT,
        &Chat {
            messages: vec![prompt(), answer("synthetic-model-high")],
            in_flight: None,
            context: Some((12_800, 256_000)),
            run: None,
        },
    );
    let (result, _) = f.pass(&mut collector, processes, &holds);
    let row = &result.agents[0];
    assert_eq!(row.provider, Provider::Cursor);
    assert_eq!(row.conversation.session_id, CHAT);
    assert_eq!(row.liveness, Liveness::Confirmed);
    assert_eq!(row.evidence, crate::platform::CURSOR_OWNER);
    assert_eq!(row.name, "Synthetic task");
    assert_eq!(row.project.as_deref(), Some(CWD));
    assert_eq!(row.surface.as_deref(), Some("cli"));
    assert_eq!(row.usage.context_capacity, Some(256_000));
    assert!(row.usage.context_capacity_source.is_some());
    // Nothing on disk counts the output, dates the last activity or
    // gives an effort.
    assert_eq!(row.usage.output_since_start, None);
    assert_eq!(row.last_activity_ms, None);
    assert_eq!(row.effort, None);
    assert_eq!(row.started_at_ms, Some(1_000));
    assert!(row.notes.is_empty(), "{:?}", row.notes);
    assert!(
        result
            .verdicts
            .iter()
            .any(|v| v.status == VerdictStatus::Shown
                && v.row_id.as_deref() == Some(row.id.as_str()))
    );
}

/// A turn that was stopped leaves its run as it was, and a prompt is stored
/// before the root moves: neither shows as idle, nor as working. A record
/// that does not hold together proves nothing and hides nothing else.
#[test]
fn a_chat_is_idle_once_its_newest_turn_has_a_recorded_end() {
    const START: u64 = 1_000;
    let f = Fixture::new();
    a_chat(&f, CHAT);
    let cli = cli(&f.home);
    assert_eq!(cli.started_at_ms, START);
    let mut collector = CursorCollector::new();
    let journal = f.dir(BUCKET, CHAT).join("store.db-journal");
    let mut state = |run: Option<Run>, read: bool| {
        let chat = Chat {
            messages: vec![prompt(), answer("synthetic-model-high")],
            in_flight: None,
            context: Some((12_800, 256_000)),
            run,
        };
        f.store(CHAT, &chat);
        if !read {
            fs::write(&journal, [0; 512]).unwrap();
        }
        let (result, _) = f.pass(
            &mut collector,
            std::slice::from_ref(&cli),
            &[(CHAT, cli.key)],
        );
        let _ = fs::remove_file(&journal);
        let row = &result.agents[0];
        assert_eq!(row.model.is_some(), read);
        assert_eq!(row.usage.context_tokens.is_some(), read);
        let turn = [
            Turn::Unread,
            Turn::Unrecorded,
            Turn::Open,
            Turn::Ended { at_ms: 0 },
        ]
        .map(Turn::source)
        .iter()
        .position(|source| *source == row.activity_source);
        let since = row.activity_since_ms.zip(row.last_activity_ms);
        (row.activity, turn.unwrap(), since)
    };
    let run = |status, start, end| Some(Run::new(status, Some(start), Some(end)));
    for status in [2, 3, 4] {
        let idle = (Activity::Idle, 3, Some((5_000, 5_000)));
        assert_eq!(state(run(status, 1, 5_000), true), idle);
    }
    // The chat a process resumed was idle before the process began.
    let resumed = (Activity::Idle, 3, Some((START, 500)));
    assert_eq!(state(run(2, 1, 500), true), resumed);
    let later = now_ms() + 3_600_000;
    // A completed run from 1 to 5,000, then what no message can hold, and
    // an end that is cut off, too large by 2^64 and no number.
    let damaged = [
        &[0x20, 0x88, 0x27, 0x00, 0x00][..],
        &[0x20, 0x88],
        &[
            0x20, 0x88, 0xa7, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02,
        ],
        &[0x20, 0x88, 0x27, 0x22, 0x00],
    ]
    .map(|end| Run {
        record: [&[0x10, 0x02, 0x18, 0x01], end].concat(),
        ..Run::default()
    });
    let prompted = Run {
        prompted: true,
        ..Run::new(2, Some(1), Some(5_000))
    };
    for (run, turn) in [
        (None, 1),
        (Some(Run::new(1, Some(1), None)), 2),
        (run(1, 1, 5_000), 2),
        (Some(prompted), 2),
        (Some(Run::new(2, Some(1), None)), 0),
        (Some(Run::new(2, None, Some(5_000))), 0),
        (run(2, 1, 0), 0),
        (run(2, 7_000, 5_000), 0),
        (run(2, 1, later), 0),
        (run(2, 1, u64::MAX), 0),
        (run(0, 1, 5_000), 0),
        (run(9, 1, 5_000), 0),
    ] {
        assert_eq!(state(run, true), (Activity::Unknown, turn, None));
    }
    for run in damaged {
        let record = run.record.clone();
        let shown = state(Some(run), true);
        assert_eq!(shown, (Activity::Unknown, 0, None), "{record:x?}");
    }
    let unread = (Activity::Unknown, 0, None);
    assert_eq!(state(run(2, 1, 5_000), false), unread);
}

#[test]
fn a_root_that_was_not_read_leaves_the_model_and_context_unknown_and_says_so() {
    let f = Fixture::new();
    f.meta(CHAT, None, false);
    f.store(
        CHAT,
        &Chat {
            messages: vec![prompt(), answer("synthetic-model")],
            in_flight: None,
            context: Some((12_800, 256_000)),
            run: None,
        },
    );
    let store = f.dir(BUCKET, CHAT).join("store.db");
    let conn = rusqlite::Connection::open(&store).unwrap();
    conn.execute("UPDATE meta SET value = 'not hex' WHERE key = '0'", [])
        .unwrap();
    drop(conn);
    fs::write(store.with_file_name("store.db-wal"), b"").unwrap();
    let row = first_row(&f, CHAT);
    assert_eq!(
        (row.model.as_deref(), row.usage.context_tokens),
        (None, None)
    );
    assert!(
        row.notes
            .iter()
            .any(|n| n.contains("holds no root TTAM reads")),
        "{:?}",
        row.notes
    );
}

#[test]
fn the_model_of_an_older_answer_is_not_shown_past_a_newer_message_that_was_not_read() {
    let f = Fixture::new();
    f.meta(CHAT, None, false);
    let mut large = answer("synthetic-model-new");
    large["content"][1]["text"] = json!("a".repeat(MAX_MESSAGE as usize));
    f.store(
        CHAT,
        &Chat {
            messages: vec![prompt(), answer("synthetic-model-old"), prompt(), large],
            in_flight: None,
            context: None,
            run: None,
        },
    );
    let row = first_row(&f, CHAT);
    assert_eq!(row.model, None);
    assert!(
        row.notes.iter().any(|n| n
            == "A newer message of the chat's store could not be read, so its model is unknown."),
        "{:?}",
        row.notes
    );
}
