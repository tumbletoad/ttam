//! What COVERAGE says of a session, and that it says nothing of one that TTAM
//! can follow whole.

use super::*;

fn gaps(result: &ProviderResult) -> Vec<&str> {
    let notes = result.diagnostics.iter();
    notes.map(|note| note.message.as_str()).collect()
}

fn registered(status_updated_at: Option<u64>) -> Fixture {
    let mut f = Fixture::new();
    f.process.started_at_ms = 3000;
    register(
        &f,
        json!({"pid":55,"procStart":"900","sessionId":SESSION,"cwd":"/fixture","startedAt":3000,"status":"idle",
            "statusUpdatedAt":status_updated_at}),
    );
    f
}

fn answer(id: &str, at: u64, input: u64) -> String {
    call(id, at, "synthetic-model", input)
}

/// It is idle since long ago, a process before it left a subagent at work, its
/// transcript is longer than TTAM reads at first, and it is read while half a
/// record is written.
#[test]
fn an_ordinary_session_has_no_gap() {
    for records in [1, 300] {
        let f = registered(Some(4000));
        f.native("left", None, 2000, false);
        let history = filler(3100, 4000).repeat(records);
        let path = transcript(&f, &[answer("first", 3200, 1), history]);
        let mut collector = ClaudeCollector::new();
        let (next, last) = (answer("next", 3300, 2), answer("last", 3400, 3));
        for (written, context) in [
            ("", 1111),
            (&next, 1112),
            (&last[..60], 1112),
            (&last[60..], 1113),
        ] {
            append(&path, written);
            let result = f.collect(&mut collector);
            assert_eq!(gaps(&result), [""; 0], "{records}: {context}");
            let [row] = &result.agents[..] else {
                panic!("{:#?}", result.verdicts);
            };
            assert_eq!(row.usage.context_tokens, Some(context), "{records}");
            let gap = row.notes.iter().find(|note| note.contains("TTAM"));
            assert_eq!(gap, None, "{records}: {context}");
        }
    }
}

#[test]
fn a_registration_without_a_time_leaves_the_age_of_a_state_unknown() {
    let f = registered(None);
    transcript(&f, &[answer("first", 3200, 1)]);
    let result = f.collect(&mut ClaudeCollector::new());
    assert_eq!(
        gaps(&result),
        ["TTAM cannot tell since when a session is in its state: its registration does not say."]
    );
    assert_eq!(
        result.agents[0].notes,
        ["TTAM cannot tell since when it is in its state: its registration does not say."]
    );
}

/// Its process started within the moments that `started_by_ms` allows for.
#[test]
fn a_subagent_from_about_its_process_start_can_be_missing() {
    for (last, gap) in [(2999, false), (3000, true), (3499, true)] {
        let mut f = registered(Some(4000));
        f.process.start_uncertainty_ms = 500;
        f.native("left", None, 2000, false);
        let child = f.session.join("subagents/agent-left.jsonl");
        append(&child, &of("left", &answer("call", last, 1)));
        transcript(&f, &[answer("first", 3200, 1)]);
        let result = f.collect(&mut ClaudeCollector::new());
        assert_eq!(result.agents.len(), 1, "{last}");
        let missing = "A subagent can be missing: it last wrote at about the start of its session's process, so it can be of an earlier one.";
        let said = if gap { vec![missing] } else { vec![] };
        assert_eq!(gaps(&result), said, "{last}");
    }
}
