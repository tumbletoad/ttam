use super::super::stream::MAX_LINE;
use super::*;
use crate::model::{Activity, TurnFailure, WaitingFor};
use serde_json::json;
use std::fs;
use std::io::Write;

#[test]
fn a_waiting_session_says_what_it_asks_of_you() {
    let mut f = Fixture::new();
    let mut collector = ClaudeCollector::default();
    for (waiting_for, asks) in [
        (json!("permission prompt"), Some(WaitingFor::Approval)),
        (json!("sandbox request"), Some(WaitingFor::Approval)),
        (json!("input needed"), Some(WaitingFor::Question)),
        (json!("dialog open"), Some(WaitingFor::Dialog)),
        (json!("something of a later build"), None),
        (json!({"kind": "permission prompt"}), None),
        (json!(null), None),
    ] {
        for (status, suspended, expected) in [
            ("waiting", false, (Activity::Waiting, asks)),
            ("waiting", true, (Activity::Suspended, None)),
            ("busy", false, (Activity::Working, None)),
        ] {
            register(
                &f,
                json!({"pid":55,"procStart":"900","sessionId":SESSION,"cwd":"/fixture","status":status,"waitingFor":waiting_for,"statusUpdatedAt":4000}),
            );
            f.process.suspended = suspended;
            let result = f.collect(&mut collector);
            let agent = &result.agents[0];
            assert_eq!(
                (agent.activity, agent.waiting_for),
                expected,
                "{waiting_for}"
            );
        }
    }
}

#[test]
fn an_idle_session_names_the_error_that_ended_its_last_turn() {
    for (fields, failure) in [
        (
            json!({"error":"rate_limit","apiErrorParams":{"rate_limit_info":{"status":"rejected"}}}),
            TurnFailure::UsageLimit,
        ),
        (json!({"error":"rate_limit"}), TurnFailure::RateLimit),
        (
            json!({"error":"rate_limit","apiErrorParams":{"rate_limit_info":null}}),
            TurnFailure::RateLimit,
        ),
        (json!({"error":"billing_error"}), TurnFailure::UsageLimit),
        (json!({"error":"server_error"}), TurnFailure::ServerError),
        (
            json!({"error":"authentication_failed"}),
            TurnFailure::SignIn,
        ),
        (
            json!({"error":"oauth_org_not_allowed"}),
            TurnFailure::SignIn,
        ),
        (json!({"error":"unknown"}), TurnFailure::Other),
        (
            json!({"error":{"type":"new"},"apiErrorParams":"new"}),
            TurnFailure::Other,
        ),
        (json!({}), TurnFailure::Other),
    ] {
        let f = Fixture::new();
        transcript(
            &f,
            &[call("real", 2000, "claude-opus-5-5", 1), api_error(fields)],
        );
        assert_eq!(
            failure_as(&f, &mut ClaudeCollector::new(), "idle"),
            (Activity::Failed, Some(failure))
        );
    }
}

#[test]
fn an_error_is_the_state_of_an_idle_session_until_its_next_message() {
    let f = Fixture::new();
    let mut collector = ClaudeCollector::new();
    let path = transcript(&f, &[call("real", 2000, "claude-opus-5-5", 1)]);
    let mut then = |record: &str, status: &str| {
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(record.as_bytes()).unwrap();
        failure_as(&f, &mut collector, status)
    };
    let error = api_error(json!({"error":"server_error"}));
    let failed = (Activity::Failed, Some(TurnFailure::ServerError));
    // The error of a subagent leaves the session's own turn as it was.
    let of_subagent = api_error(json!({"error":"server_error","isSidechain":true}));
    assert_eq!(then(&of_subagent, "idle"), (Activity::Idle, None));
    // While the turn goes on, the session works or waits.
    assert_eq!(then(&error, "busy"), (Activity::Working, None));
    assert_eq!(then("", "waiting"), (Activity::Waiting, None));
    assert_eq!(then("", "idle"), failed);
    // What Claude Code itself notes after the turn is no message, nor is a
    // command it runs, such as the menu it opens on a limit of the plan.
    assert_eq!(then(&filler(3100, 10), "idle"), failed);
    for (note, content) in [
        (
            "\"isMeta\":true,",
            "<local-command-caveat>synthetic</local-command-caveat>",
        ),
        ("", "<command-name>/synthetic</command-name>"),
        ("", "<local-command-stdout>synthetic</local-command-stdout>"),
        ("", "<bash-input>synthetic</bash-input>"),
        ("", "<bash-stdout>synthetic</bash-stdout>"),
        ("\"isMeta\":true,", "synthetic"),
    ] {
        let record = format!(
            "{{\"type\":\"user\",{note}\"timestamp\":3150,\"message\":{{\"content\":\"{content}\"}}}}\n"
        );
        assert_eq!(then(&record, "idle"), failed, "{content}");
    }
    assert_eq!(then(&call("own", 3160, "<synthetic>", 0), "idle"), failed);
    let subagent_reply =
        call("child", 3200, "claude-opus-5-5", 1).replacen('{', "{\"isSidechain\":true,", 1);
    assert_eq!(then(&subagent_reply, "idle"), failed);
    let prompt = "{\"type\":\"user\",\"timestamp\":3300,\"message\":{\"content\":\"next\"}}\n";
    assert_eq!(then(prompt, "idle"), (Activity::Idle, None));
    assert_eq!(then(&error, "idle"), failed);
    let reply = call("next", 3400, "claude-opus-5-5", 1);
    assert_eq!(then(&reply, "idle"), (Activity::Idle, None));
}

/// A record that is too long, such as a prompt with images, or that TTAM
/// cannot read may be the next message, so the error is not the newest.
#[test]
fn an_error_does_not_come_back_after_a_message_that_is_not_read() {
    let long = format!(
        "{{\"type\":\"user\",\"message\":{{\"content\":\"{}\"}}}}\n",
        "x".repeat(MAX_LINE)
    );
    for next in [long.as_str(), "{\"type\":\"user\",\"message\":7}\n"] {
        let f = Fixture::new();
        let mut collector = ClaudeCollector::new();
        let error = api_error(json!({"error":"server_error"}));
        let path = transcript(&f, &[call("real", 2000, "claude-opus-5-5", 1), error]);
        assert_eq!(
            failure_as(&f, &mut collector, "idle"),
            (Activity::Failed, Some(TurnFailure::ServerError))
        );
        append(&path, next);
        assert_eq!(
            failure_as(&f, &mut collector, "busy"),
            (Activity::Working, None)
        );
        for _ in 0..3 {
            assert_eq!(
                failure_as(&f, &mut collector, "idle"),
                (Activity::Idle, None)
            );
        }
    }
}

#[test]
fn an_error_is_told_only_from_a_transcript_read_to_its_end() {
    let f = Fixture::new();
    let mut collector = ClaudeCollector::new();
    let error = api_error(json!({"error":"server_error"}));
    let path = transcript(&f, &[call("real", 2000, "claude-opus-5-5", 1), error]);
    let failed = (Activity::Failed, Some(TurnFailure::ServerError));
    assert_eq!(failure_as(&f, &mut collector, "idle"), failed);
    assert_eq!(
        failure_since(&f, &mut collector, "busy", 5000),
        (Activity::Working, None)
    );
    append(&path, &read_in_parts("synthetic", 0));
    let idle = (Activity::Idle, None);
    assert_eq!(failure_since(&f, &mut collector, "idle", 6000), idle);
    append(&path, &call("next", 3400, "claude-opus-5-5", 1));
    assert_eq!(failure_since(&f, &mut collector, "idle", 6000), idle);
    // An error comes back once the output of a command after it is read.
    let error = api_error(json!({"error":"server_error"}));
    append(&path, &error);
    append(&path, &read_in_parts("<bash-stdout>", error.len()));
    assert_eq!(failure_since(&f, &mut collector, "idle", 7000), idle);
    assert_eq!(failure_since(&f, &mut collector, "idle", 7000), failed);
    // The first look at a session does not tell it either.
    let f = Fixture::new();
    let error = api_error(json!({"error":"server_error"}));
    let next = read_in_parts("synthetic", error.len());
    transcript(&f, &[error, next]);
    assert_eq!(failure_as(&f, &mut ClaudeCollector::new(), "idle"), idle);
}
