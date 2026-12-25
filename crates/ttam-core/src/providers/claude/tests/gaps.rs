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

fn prompt(at: u64) -> String {
    let record = json!({"type":"user","timestamp":at,"message":{"content":"next"}});
    format!("{record}\n")
}

const INVALID: &str = "transcript record schema/JSON is invalid";
const OVERSIZED: &str = "oversized stream record skipped; coverage is partial";
const TOOL_MISSING: &str = "The latest tool of a session can be missing.";

/// It is idle since long ago, a process before it left a subagent at work, its
/// transcript can be longer than TTAM reads at first, and it is read while
/// half a record is written.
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

/// Its last message is an error, and what comes after that is no message. It
/// can be longer than all that TTAM reads at first of a long transcript, and
/// can have no end yet.
#[test]
fn a_turn_that_failed_is_known_or_there_is_a_gap() {
    let output = |size| {
        let text = "x".repeat(size);
        format!("{{\"type\":\"user\",\"message\":{{\"content\":\"<bash-stdout>{text}\"}}}}\n")
    };
    for size in [300, 92_000, 400_000] {
        for after in [filler(3400, size), output(size)] {
            for unwritten in [0, 20] {
                let f = registered(Some(4000));
                let (written, rest) = after.split_at(after.len() - unwritten);
                let error = api_error(json!({"error":"server_error","timestamp":3300}));
                let path = transcript(&f, &[tool_call("a", 3200, "Bash"), error, written.into()]);
                let mut collector = ClaudeCollector::new();
                let mut scan = || {
                    let result = f.collect(&mut collector);
                    let row = &result.agents[0];
                    assert_eq!(row.usage.context_tokens, Some(1410), "{size}");
                    assert_eq!(row.model.as_deref(), Some("synthetic"), "{size}");
                    assert_eq!(row.last_tool.as_deref(), Some("Bash"), "{size}");
                    let said: Vec<String> = gaps(&result).into_iter().map(str::to_owned).collect();
                    (row.activity, said)
                };
                if unwritten > 0 {
                    let gap = "A session shown idle can have failed: its last message is an error, and the record after that is not complete.";
                    for _ in 0..2 {
                        assert_eq!(scan(), (Activity::Idle, vec![gap.into()]), "{size}");
                    }
                    append(&path, rest);
                }
                for _ in 0..2 {
                    assert_eq!(scan(), (Activity::Failed, vec![]), "{size} {unwritten}");
                }
            }
        }
    }
}

/// The error is in what TTAM reads at first, and only the rest is behind it.
#[test]
fn a_turn_that_failed_at_the_end_of_a_long_transcript_is_known() {
    let f = registered(Some(4000));
    let error = api_error(json!({"error":"server_error","timestamp":3300}));
    let records = [tool_call("a", 3100, "Bash"), filler(3200, 92_000), error];
    transcript(&f, &records);
    let result = f.collect(&mut ClaudeCollector::new());
    let row = &result.agents[0];
    assert_eq!(row.activity, Activity::Failed);
    assert_eq!(row.last_tool.as_deref(), Some("Bash"));
    assert_eq!(row.usage.context_tokens, Some(1410));
    assert_eq!(gaps(&result), [""; 0]);
}

/// One gap is enough where a scan did not come to the end of the file.
#[test]
fn a_scan_that_stops_early_says_only_that() {
    let f = registered(Some(4000));
    let error = api_error(json!({"error":"server_error","timestamp":3300}));
    let path = transcript(&f, &[answer("first", 3200, 1), error]);
    let mut collector = ClaudeCollector::new();
    assert_eq!(gaps(&f.collect(&mut collector)), [""; 0]);
    append(&path, &read_in_parts("<bash-stdout>", 0));
    let result = f.collect(&mut collector);
    assert_eq!(result.agents[0].activity, Activity::Idle);
    assert_eq!(
        gaps(&result),
        ["Sessions can lack what they did last: this scan did not read all that they wrote."]
    );
}

/// The record with no end yet is the next message, and TTAM reads it once it
/// has one.
#[test]
fn a_long_message_counts_once_it_is_whole() {
    let f = registered(Some(4000));
    let mut next: serde_json::Value = serde_json::from_str(&answer("next", 3400, 2)).unwrap();
    next["message"]["content"] = json!([{"type":"text","text":"x".repeat(92_000)}]);
    let next = format!("{next}\n");
    let (written, rest) = next.split_at(next.len() - 20);
    let error = api_error(json!({"error":"server_error","timestamp":3300}));
    let path = transcript(&f, &[answer("first", 3200, 1), error, written.into()]);
    let mut collector = ClaudeCollector::new();
    let context = |result: &ProviderResult| result.agents[0].usage.context_tokens;
    assert_eq!(context(&f.collect(&mut collector)), Some(1111));
    append(&path, rest);
    let result = f.collect(&mut collector);
    assert_eq!(context(&result), Some(1112));
    assert_eq!(result.agents[0].activity, Activity::Idle);
    assert_eq!(gaps(&result), [""; 0]);
}

/// A record after the error that TTAM cannot read can be the next message.
#[test]
fn a_record_that_is_not_read_leaves_a_gap_behind_the_sample_too() {
    let long = "x".repeat(1024 * 1024);
    for (unread, gap) in [
        ("{\"type\":\"user\",\"message\":7}\n".to_owned(), INVALID),
        (filler(3350, long.len()), OVERSIZED),
    ] {
        let f = registered(Some(4000));
        let error = api_error(json!({"error":"server_error","timestamp":3300}));
        let records = [
            tool_call("a", 3200, "Bash"),
            error,
            unread,
            filler(3400, 92_000),
        ];
        transcript(&f, &records);
        let result = f.collect(&mut ClaudeCollector::new());
        assert_eq!(gaps(&result), [gap]);
        let row = &result.agents[0];
        assert_eq!(row.activity, Activity::Idle);
        assert_eq!(row.last_tool.as_deref(), Some("Bash"));
        let partial = row.notes.iter().find(|note| note.contains("TTAM"));
        assert!(partial.is_some(), "{:?}", row.notes);
    }
}

/// The context and the model are then those of the call before it.
#[test]
fn a_call_that_is_not_read_leaves_a_gap_also_before_a_later_message() {
    let mut long: serde_json::Value = serde_json::from_str(&answer("b", 3200, 2)).unwrap();
    long["message"]["content"] = json!([{"type":"text","text":"x".repeat(1024 * 1024)}]);
    let cut_off = answer("b", 3200, 2)[..20].to_owned() + &prompt(3250);
    for (call, said) in [
        (format!("{long}\n"), vec![OVERSIZED]),
        (cut_off, vec![TOOL_MISSING, INVALID]),
    ] {
        let f = registered(Some(4000));
        let records = [
            answer("a", 3100, 1),
            call,
            filler(3300, 92_000),
            prompt(3400),
        ];
        transcript(&f, &records);
        let result = f.collect(&mut ClaudeCollector::new());
        assert_eq!(result.agents[0].usage.context_tokens, Some(1111));
        assert_eq!(gaps(&result), said);
    }
}

/// The latest tool call can be one that TTAM cannot read, also where a reply
/// came after it. An older one is then not the latest, wherever they stand.
#[test]
fn a_tool_from_before_a_call_that_is_not_read_is_not_the_latest() {
    let write = tool_call("b", 3200, "Write");
    let long = |size| write.replace("{}", &format!("{{\"content\":\"{}\"}}", "x".repeat(size)));
    // One that is cut off, with the next record on its line, may not even tell
    // that it was a call.
    let cut_off = |at| write[..at].to_owned() + &prompt(3250);
    let marker = write.find("\"tool_use\"").unwrap();
    let (missing, invalid) = (TOOL_MISSING, INVALID);
    let other = "{\"type\":\"user\",\"message\":7}\n".to_owned();
    let mut cases = vec![
        (300, long(900_000), 300, Some("Write"), vec![]),
        (300, long(900_000), 92_000, Some("Write"), vec![]),
        (300, long(1024 * 1024), 300, None, vec![missing]),
        (300, long(1024 * 1024), 92_000, None, vec![missing]),
        (300, write.replace("{}", "{"), 92_000, None, vec![missing]),
        (300, write.replace("{}", "{"), 300, None, vec![invalid]),
        (
            92_000,
            write.replace("{}", "{"),
            300,
            None,
            vec![invalid, missing],
        ),
        (300, other.clone(), 92_000, Some("Read"), vec![]),
        (300, other, 300, Some("Read"), vec![invalid]),
    ];
    for at in [1, marker / 2, marker, marker + 10, write.len() - 1] {
        cases.push((300, cut_off(at), 92_000, None, vec![missing]));
        cases.push((300, cut_off(at), 300, None, vec![invalid]));
        cases.push((92_000, cut_off(at), 300, None, vec![invalid, missing]));
    }
    for (between, latest, after, tool, said) in cases {
        let f = registered(Some(4000));
        let records = [
            tool_call("a", 3100, "Read"),
            filler(3150, between),
            latest,
            answer("c", 3300, 1),
            filler(3400, after),
        ];
        transcript(&f, &records);
        let mut collector = ClaudeCollector::new();
        let result = f.collect(&mut collector);
        let row = &result.agents[0];
        assert_eq!(row.last_tool.as_deref(), tool, "{between} {after}");
        assert_eq!(row.usage.context_tokens, Some(1111));
        assert_eq!(gaps(&result), said, "{between} {after}");
        let row = f.collect(&mut collector).agents.remove(0);
        assert_eq!(row.last_tool.as_deref(), tool, "{between} {after}");
    }
}

/// A call that does not name its tool, or say when it was, hides an older one
/// too. What else it says counts, also against a copy of the older one.
#[test]
fn a_call_without_a_name_or_a_time_leaves_the_tool_unknown() {
    let write = tool_call("b", 3200, "Write")
        .replace("\"synthetic\"", "\"later\"")
        .replace(":300,", ":301,");
    let block = |name| format!("{{\"input\":{{}},{name}\"type\":\"tool_use\"}}");
    let named = block("\"name\":\"Write\",");
    assert!(write.contains(&named));
    for latest in [
        write.replace(&named, &block("")),
        write.replace(&named, &block("\"name\":null,")),
        write.replace(&named, &block("\"name\":\"\",")),
        write.replace(&named, &format!("{named},{}", block(""))),
        write.replace("\"timestamp\":3200,", ""),
    ] {
        assert_ne!(latest, write);
        let dated = latest.contains("3200");
        for (between, after) in [(300, 300), (300, 92_000), (92_000, 300)] {
            let f = registered(Some(4000));
            let records = [
                tool_call("a", 3100, "Read"),
                filler(3150, between),
                latest.clone(),
                filler(3400, after),
            ];
            let path = transcript(&f, &records);
            let mut collector = ClaudeCollector::new();
            let first = f.collect(&mut collector);
            assert!(!gaps(&first).is_empty(), "{between} {after} {latest}");
            for result in [first, f.collect(&mut collector)] {
                let row = &result.agents[0];
                assert_eq!(row.last_tool, None, "{between} {after} {latest}");
                if dated {
                    assert_eq!(row.usage.context_tokens, Some(1411));
                    assert_eq!(row.model.as_deref(), Some("later"));
                }
            }
            if dated {
                append(&path, &tool_call("a", 3100, "Read"));
                let row = f.collect(&mut collector).agents.remove(0);
                assert_eq!(row.last_tool, None, "{between} {after} {latest}");
            }
            append(&path, &tool_call("c", 3500, "Edit"));
            let row = f.collect(&mut collector).agents.remove(0);
            assert_eq!(row.last_tool.as_deref(), Some("Edit"));
        }
    }
}

/// TTAM reads such a call: what is broken is in its input, or in the text of a
/// reply.
#[test]
fn a_call_with_a_broken_character_is_the_latest() {
    for after in [300, 92_000] {
        let f = registered(Some(4000));
        let write = tool_call("b", 3200, "Write").replace("{}", "{\"content\":\"?\"}");
        let reply = answer("c", 3300, 1).replace("ignored", "?");
        let records = [
            tool_call("a", 3100, "Read"),
            write,
            reply,
            prompt(3350),
            filler(3400, after),
        ];
        let path = transcript(&f, &records);
        let mut bytes = fs::read(&path).unwrap();
        let broken = bytes.iter_mut().filter(|byte| **byte == b'?');
        assert_eq!(broken.map(|byte| *byte = 0xff).count(), 2);
        fs::write(&path, bytes).unwrap();
        let result = f.collect(&mut ClaudeCollector::new());
        let row = &result.agents[0];
        assert_eq!(row.last_tool.as_deref(), Some("Write"));
        assert_eq!(row.usage.context_tokens, Some(1111));
        assert_eq!(gaps(&result), [""; 0], "{after}");
    }
}

/// The transcript dates an error itself.
#[test]
fn a_state_without_a_time_leaves_a_gap() {
    let error = api_error(json!({"error":"server_error","timestamp":3300}));
    for (last, since, gap, note) in [
        (
            String::new(),
            None,
            "The registration of a session has no usable time for its state. TTAM knows since when only if it saw the change.",
            "Its registration has no usable time for its state.",
        ),
        (error, Some(3300), "", ""),
    ] {
        let f = registered(None);
        let undated = filler(0, 92_000).replace("\"timestamp\":0,", "");
        transcript(&f, &[answer("first", 3200, 1), last, undated]);
        let result = f.collect(&mut ClaudeCollector::new());
        let row = &result.agents[0];
        assert_eq!(row.activity_since_ms, since);
        assert_eq!(row.last_activity_ms, since.or(Some(3200)));
        let said = |text: &'static str| Vec::from_iter((!text.is_empty()).then_some(text));
        assert_eq!(gaps(&result), said(gap));
        let notes = row
            .notes
            .iter()
            .filter(|note| note.contains("registration"));
        assert_eq!(Vec::from_iter(notes), said(note));
    }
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
