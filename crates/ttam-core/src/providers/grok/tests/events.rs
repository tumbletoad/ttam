use super::*;
use crate::providers::grok::events::{Event, TAIL, turn_state};

#[test]
fn the_tail_of_the_events_tells_the_turn_s_state() {
    const ASKED: &str = "2026-11-24T08:02:00.000Z";
    const ANSWERED: &str = "2026-11-24T08:05:00.000Z";
    let state = |lines: Vec<serde_json::Value>| {
        let events: Vec<Event> = lines
            .into_iter()
            .map(|l| serde_json::from_value(l).unwrap())
            .collect();
        turn_state(&events, None).map(|state| (state.activity, state.since_ms))
    };
    assert_eq!(state(start()), None);
    assert_eq!(
        state(turn(MODEL, None, TS)),
        Some((Activity::Idle, unix_ms(TS)))
    );
    assert_eq!(
        state(turn(MODEL, Some("streaming_reasoning"), TS)),
        Some((Activity::Working, unix_ms(TS)))
    );
    let mut approval = turn(MODEL, Some("streaming_text"), TS);
    approval.extend([
        json!({"ts": ASKED, "type": "tool_started"}),
        json!({"ts": ASKED, "type": "phase_changed", "phase": "permission_prompt"}),
        json!({"ts": ASKED, "type": "permission_requested"}),
    ]);
    assert_eq!(
        state(approval.clone()),
        Some((Activity::Waiting, unix_ms(ASKED)))
    );
    approval.extend([
        json!({"ts": ANSWERED, "type": "permission_resolved", "decision": "allow", "wait_ms": 0}),
        json!({"ts": ANSWERED, "type": "phase_changed", "phase": "tool_execution"}),
        json!({"ts": ANSWERED, "type": "mcp_server_connected"}),
    ]);
    assert_eq!(
        state(approval.clone()),
        Some((Activity::Working, unix_ms(ANSWERED)))
    );
    // Grok asks and answers at once for a call that needs no approval.
    let mut allowed = turn(MODEL, Some("streaming_text"), TS);
    allowed.extend([
        json!({"ts": ASKED, "type": "permission_requested"}),
        json!({"ts": ASKED, "type": "permission_resolved", "decision": "allow", "wait_ms": 0}),
        json!({"ts": ANSWERED, "type": "phase_changed", "phase": "tool_execution"}),
    ]);
    assert_eq!(
        state(allowed.clone()),
        Some((Activity::Working, unix_ms(TS)))
    );
    // A tail that begins within the turn does not say when it began.
    assert_eq!(
        state(allowed.split_off(10)),
        Some((Activity::Working, None))
    );
}

#[test]
fn a_long_event_log_is_read_from_its_end() {
    let f = Fixture::new();
    let dir = f.dir(SESSION);
    let mut all = start();
    for _ in 0..30 {
        all.extend(turn(MODEL, None, TS));
    }
    all.extend(turn(
        "grok-newer",
        Some("streaming_text"),
        "2026-11-24T09:00:00.000Z",
    ));
    events(&dir, &all);
    assert!(fs::metadata(dir.join("events.jsonl")).unwrap().len() > TAIL);
    let tail = read_tail(&dir.join("events.jsonl"), None).unwrap();
    assert_eq!(
        tail.state.map(|state| state.activity),
        Some(Activity::Working)
    );
    assert_eq!(tail.model.as_deref(), Some("grok-newer"));
    assert_eq!(tail.last_ms, unix_ms("2026-11-24T09:00:00.000Z"));
}

/// Its state is what its events say, also where one of them holds
/// something else than a name, and the tool before is never named.
#[test]
fn a_session_that_waits_for_approval_names_the_tool_it_asks_for() {
    let f = Fixture::new();
    let dir = f.session(SESSION, None, Some("streaming_text"));
    let cli = f.cli();
    let held = [(SESSION, cli.key)];
    let mut collector = GrokCollector::new();
    for (name, tool) in [
        (json!("run_terminal_command"), Some("run_terminal_command")),
        (json!(null), None),
        (json!(" \u{0}"), None),
        (json!({ "unexpected": 1 }), None),
    ] {
        let mut all = turn(MODEL, Some("streaming_text"), TS);
        all.extend([
            json!({"ts": TS, "type": "tool_started", "tool_name": "read_file"}),
            json!({"ts": TS, "type": "tool_completed", "tool_name": "read_file"}),
            json!({"ts": TS, "type": "tool_started", "tool_name": name}),
            json!({"ts": TS, "type": "phase_changed", "phase": "permission_prompt"}),
            json!({"ts": TS, "type": "permission_requested", "tool_name": name}),
        ]);
        let mut shown = |all: &[serde_json::Value]| {
            events(&dir, all);
            let (result, _) = f.pass(&mut collector, std::slice::from_ref(&cli), &held);
            let row = &result.agents[0];
            (row.activity, row.waiting_for, row.last_tool.clone())
        };
        let tool = tool.map(String::from);
        let approval = Some(WaitingFor::Approval);
        assert_eq!(
            shown(&all),
            (Activity::Waiting, approval, tool.clone()),
            "{name}"
        );
        all.push(json!({"ts": TS, "type": "permission_resolved", "tool_name": name}));
        assert_eq!(shown(&all), (Activity::Working, None, tool), "{name}");
    }
}

#[test]
fn a_session_resumed_after_a_stop_mid_tool_is_idle_until_its_new_process_starts_a_turn() {
    let f = Fixture::new();
    let dir = f.dir(SESSION);
    summary(&dir, SESSION, CWD, MODEL, Some("Resumed"), TS);
    // The process stopped mid-tool, which writes no end event; an hour
    // later a new one resumed the session and started its MCP servers.
    let resumed_at = "2026-11-24T09:00:00.000Z";
    let mut all = start();
    all.extend(turn(
        MODEL,
        Some("tool_execution"),
        "2026-11-24T08:01:00.000Z",
    ));
    all.extend([
        // Nothing says which process this is of.
        json!({"ts": 1_795_507_260_000_u64, "type": "permission_requested"}),
        json!({"ts": resumed_at, "type": "mcp_config_resolved", "servers": [], "disabled": []}),
        json!({"ts": resumed_at, "type": "mcp_init_completed", "total_servers": 0}),
    ]);
    events(&dir, &all);
    let row = |started: &str| {
        let holder = ProcessInfo {
            started_at_ms: unix_ms(started).unwrap(),
            ..f.cli()
        };
        let (result, _) = f.pass(
            &mut GrokCollector::new(),
            std::slice::from_ref(&holder),
            &[(SESSION, holder.key)],
        );
        result.agents.into_iter().next().expect("a row")
    };
    let resumed = row("2026-11-24T08:59:59.500Z");
    assert_eq!(
        resumed.activity,
        Activity::Idle,
        "{}",
        resumed.activity_source
    );
    // The turn before is still evidence of a prompt.
    assert_eq!(resumed.prompt, Prompt::Seen);
    assert_eq!(resumed.last_activity_ms, unix_ms(resumed_at));
    // The process that wrote the turn shows it as it was left.
    assert_eq!(row(TS).activity, Activity::Working);
}
