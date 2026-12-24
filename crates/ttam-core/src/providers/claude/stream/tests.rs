mod history;

use super::super::{fixtures::*, read::CYCLE_BYTES, rows::apply_transcript};
use super::*;
use crate::model::{Activity, ProviderResult, RowKind, Usage, now_ms};
use crate::output::Written;
use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

#[test]
fn streams_kept_from_earlier_cycles_cannot_lock_out_new_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("new.jsonl");
    fs::write(&path, "").unwrap();
    let mut collector = ClaudeCollector::new();
    for n in 0..MAX_FILES {
        let mut stream = Stream::new(StreamKind::Transcript);
        stream.generation = 1;
        collector
            .streams
            .insert(tmp.path().join(format!("old{n}.jsonl")), stream);
    }
    let mut out = ProviderResult::default();
    let mut budget = Budget::default();
    // A stream not yet used this cycle makes room.
    collector.scan(&path, StreamKind::Transcript, 2, &mut budget, &mut out);
    assert!(collector.streams.contains_key(&path));
    assert_eq!(collector.streams.len(), MAX_FILES);
    // Once every stream was used this cycle, the next path is read
    // without keeping a stream.
    for stream in collector.streams.values_mut() {
        stream.generation = 2;
    }
    let late = tmp.path().join("late.jsonl");
    fs::write(
        &late,
        format!(
            "{}
",
            json!({"type":"user","sessionId":SESSION,"agentId":"late","timestamp":1})
        ),
    )
    .unwrap();
    let data = collector.scan(&late, StreamKind::Transcript, 2, &mut budget, &mut out);
    assert_eq!(data.last_at, Some(1));
    assert!(!collector.streams.contains_key(&late));
    assert_eq!(collector.streams.len(), MAX_FILES);
}

#[test]
fn journals_cannot_take_every_stream_slot_from_members() {
    // 130 running runs: one journal and one member each, more than the
    // 128 stream slots. Runs are units (journal, then members), and a
    // file that finds no slot is read without keeping a stream.
    let f = Fixture::new();
    let now = now_ms();
    let runs: Vec<String> = (0..130).map(|n| format!("wf_run-{n:03}")).collect();
    for run in &runs {
        let id = format!("m{}", &run[7..]);
        f.unsummarized(
            run,
            &format!("{LAUNCHED}{}", started(&id)),
            &[(&id, 1600, now)],
        );
    }
    let mut seen = HashSet::new();
    let mut collector = ClaudeCollector::new();
    let mut cycles = 0;
    while seen.len() < runs.len() && cycles < 4 {
        let result = f.collect(&mut collector);
        seen.extend(
            result
                .agents
                .iter()
                .filter(|a| a.kind == RowKind::WorkflowAgent)
                .filter_map(|a| a.child_id.clone()),
        );
        cycles += 1;
    }
    assert_eq!(seen.len(), runs.len(), "after {cycles} cycles");
}

/// A pass in which the home's allowance is spent, so the stream skips to
/// the end of a burst, and the next, which searches what it skipped.
fn skip(stream: &mut Stream, path: &Path) {
    for mut startup in [history_budget(0), roomy_startup()] {
        let out = &mut ProviderResult::default();
        stream.update_scoped(path, &mut small_share(), &mut startup, out);
    }
    assert!(stream.bootstrap_from.is_none(), "the search completed");
}

#[test]
fn a_member_without_a_kept_stream_is_sampled_again() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("agent-child.jsonl");
    let mut collector = observed_then_evicted(&path, &assistant("first", 100));
    let fill = |collector: &mut ClaudeCollector, generation: u64| {
        for n in 0..MAX_FILES {
            let mut stream = Stream::new(StreamKind::Transcript);
            stream.generation = generation;
            collector
                .streams
                .insert(tmp.path().join(format!("busy{n}")), stream);
        }
    };
    let mut out = ProviderResult::default();
    fill(&mut collector, 2);
    let same = collector.scan(
        &path,
        StreamKind::Transcript,
        2,
        &mut Budget::default(),
        &mut out,
    );
    assert_eq!(same.usage.context_tokens, Some(180));
    // Grown since: the new sample shows the newer call.
    append(&path, &assistant("later", 300));
    collector.streams.clear();
    fill(&mut collector, 3);
    let grown = collector.scan(
        &path,
        StreamKind::Transcript,
        3,
        &mut Budget::default(),
        &mut out,
    );
    assert_eq!(grown.first_at, Some(1500));
    assert_eq!(grown.usage.context_tokens, Some(380));
    assert!(!collector.streams.contains_key(&path));
}

#[test]
fn children_never_evict_a_root_transcript() {
    let tmp = tempfile::tempdir().unwrap();
    let mut collector = ClaudeCollector::new();
    // Sorts before every child, so a by-name tiebreak would pick it.
    let root = tmp.path().join("a-root.jsonl");
    let mut stream = Stream::new(StreamKind::RootTranscript);
    stream.generation = 1;
    collector.streams.insert(root.clone(), stream);
    for n in 1..MAX_FILES {
        let mut stream = Stream::new(StreamKind::Transcript);
        stream.generation = 1;
        collector
            .streams
            .insert(tmp.path().join(format!("child{n}.jsonl")), stream);
    }
    let child = tmp.path().join("new.jsonl");
    fs::write(&child, "").unwrap();
    let mut out = ProviderResult::default();
    collector.scan(
        &child,
        StreamKind::Transcript,
        2,
        &mut Budget::default(),
        &mut out,
    );
    assert!(collector.streams.contains_key(&root));
    assert!(collector.streams.contains_key(&child));
}

#[test]
fn a_member_without_a_new_observation_is_not_called_working() {
    // A member whose transcript has been quiet for over 15 minutes shows
    // unknown activity. Under stream pressure its last observation is
    // reused; without one, activity stays unknown rather than working.
    let f = Fixture::new();
    f.unsummarized(
        "wf_quiet-001",
        &format!("{LAUNCHED}{}", started("quiet")),
        &[("quiet", 1600, 1700)],
    );
    let mut collector = ClaudeCollector::new();
    let member = |r: &ProviderResult| {
        r.agents
            .iter()
            .find(|a| a.child_id.as_deref() == Some("quiet"))
            .map(|a| a.activity)
    };
    assert_eq!(member(&f.collect(&mut collector)), Some(Activity::Unknown));
    // Every stream slot is taken this cycle: the member keeps its header
    // and its last observation, so it stays quiet, not working.
    collector.streams.clear();
    let next = collector.generation + 1;
    for n in 0..MAX_FILES {
        let mut stream = Stream::new(StreamKind::Transcript);
        stream.generation = next;
        collector
            .streams
            .insert(f.session.join(format!("busy{n}")), stream);
    }
    let journal = f
        .session
        .join("subagents/workflows/wf_quiet-001/journal.jsonl");
    let mut parked = Stream::new(StreamKind::Journal);
    parked.generation = next;
    collector.streams.remove(&f.session.join("busy0"));
    collector.streams.insert(journal, parked);
    let pressured = f.collect(&mut collector);
    assert_eq!(
        member(&pressured),
        Some(Activity::Unknown),
        "{:#?}",
        pressured.verdicts
    );
}

#[test]
fn header_results_survive_stream_eviction() {
    let tmp = tempfile::tempdir().unwrap();
    // 64 complete records without identity: can never yield it.
    let never = tmp.path().join("never.jsonl");
    let lines: String = (0..HEADER_RECORDS)
        .map(|n| format!("{}\n", json!({"type":"user","timestamp":n})))
        .collect();
    fs::write(&never, &lines).unwrap();
    let known = tmp.path().join("known.jsonl");
    fs::write(
        &known,
        format!(
            "{}\n",
            json!({"type":"user","sessionId":SESSION,"agentId":"known","timestamp":2000})
        ),
    )
    .unwrap();
    let mut collector = ClaudeCollector::new();
    let mut out = ProviderResult::default();
    for path in [&never, &known] {
        collector.startup = roomy_startup();
        collector.scan(
            path,
            StreamKind::Transcript,
            1,
            &mut Budget::default(),
            &mut out,
        );
        assert!(
            collector.startup.headers.remaining < STARTUP_BYTES,
            "first probe reads"
        );
    }
    // Eviction drops the streams but not what their headers showed.
    collector.streams.clear();
    for (path, identity) in [(&never, None), (&known, Some(2000))] {
        collector.startup = roomy_startup();
        let data = collector.scan(
            path,
            StreamKind::Transcript,
            2,
            &mut Budget::default(),
            &mut out,
        );
        assert_eq!(collector.startup.bytes_read(), 0, "no second probe");
        assert_eq!(data.first_at, identity);
    }
    // With every slot used this cycle, a read without a kept stream
    // still starts from the header result.
    collector.streams.clear();
    for n in 0..MAX_FILES {
        let mut stream = Stream::new(StreamKind::Transcript);
        stream.generation = 3;
        collector
            .streams
            .insert(tmp.path().join(format!("busy{n}")), stream);
    }
    let data = collector.scan(
        &known,
        StreamKind::Transcript,
        3,
        &mut Budget::default(),
        &mut out,
    );
    assert_eq!(data.first_at, Some(2000));
    collector.startup = roomy_startup();
    let data = collector.scan(
        &never,
        StreamKind::Transcript,
        3,
        &mut Budget::default(),
        &mut out,
    );
    assert_eq!(data.first_at, None);
    assert_eq!(
        collector.startup.bytes_read(),
        0,
        "no probe without a kept stream either"
    );
    // A replaced (shrunk) file is probed again.
    collector.streams.clear();
    fs::write(&never, "").unwrap();
    collector.startup = roomy_startup();
    collector.scan(
        &never,
        StreamKind::Transcript,
        4,
        &mut Budget::default(),
        &mut out,
    );
    assert!(!matches!(
        collector.headers.get(&never).map(|m| &m.outcome),
        Some(HeaderOutcome::Never)
    ));
}

#[test]
fn a_failed_header_read_retries_without_waiting_for_more_bytes() {
    let f = Fixture::new();
    let journal = f.workflow("running", &started("child"));
    let path = journal.with_file_name("agent-child.jsonl");
    let mut stream = Stream::new(StreamKind::Transcript);
    let mut out = ProviderResult::default();
    // A write-only handle gives a read error on every platform.
    let mut denied = fs::OpenOptions::new().write(true).open(&path).unwrap();
    let len = denied.metadata().unwrap().len();
    roomy_startup().headers.spend(|budget| {
        stream.probe_identity(&mut denied, len, budget, &mut out);
    });
    assert!(stream.data().first_at.is_none());
    drop(denied);

    stream.update(
        &path,
        &mut Budget::default(),
        &mut ProviderResult::default(),
    );
    let data = stream.data();
    assert_eq!(data.first_at, Some(1600));
    assert_eq!(data.session.as_deref(), Some(SESSION));
    assert_eq!(data.agent_id.as_deref(), Some("child"));
    assert!(
        out.diagnostics
            .iter()
            .any(|d| d.message.contains("header read failed"))
    );
}

/// A call counts once, also where a compaction writes it again under
/// another ID, whether or not a pass read it before, and where so much
/// came at once that no pass read the compaction's boundary.
#[test]
fn a_copy_under_another_id_counts_nothing() {
    let first = (399, call_at("first", 398));
    let two = |a, b| call_at(a, 400) + &call_at(b, 401);
    for burst in [0, CYCLE_BYTES] {
        let burst: String = (0..burst / (40 * 1024) + 1)
            .map(|_| filler(402 * 60_000, burst.min(40 * 1024)))
            .collect();
        let copies = boundary(402 * 60_000, 9_000) + &burst + &two("c", "d");
        let new = call_at("new", 403);
        for (passes, tokens) in [
            (vec![(401, two("a", "b")), (403, copies.clone())], 20),
            (vec![(401, two("a", "b")), (403, copies.clone() + &new)], 30),
            (
                vec![
                    (401, two("a", "b")),
                    (402, copies.clone()),
                    (403, copies.clone() + &new),
                ],
                30,
            ),
            (vec![(403, two("a", "b") + &copies + &new)], 30),
        ] {
            let passes = [vec![first.clone()], passes].concat();
            let said = wrote(&passes);
            assert_eq!(said, (Some(tokens), Some(tokens)), "{}", burst.len());
        }
    }
    // Nor where TTAM skips the calls, or the compaction's boundary.
    let long = filler(401 * 60_000, 40 * 1024).repeat(2);
    let boundary = boundary(402 * 60_000, 9_000);
    for (read, skipped, counted) in [
        (String::new(), two("a", "b") + &long + &boundary, 0),
        (two("a", "b"), boundary + &long, 20),
    ] {
        for (new, tokens) in [(String::new(), 0), (call_at("new", 403), 10)] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("transcript.jsonl");
            fs::write(&path, &first.1).unwrap();
            let mut stream = Stream::new(StreamKind::RootTranscript);
            for lines in [&read, ""] {
                let out = &mut ProviderResult::default();
                stream.update(&path, &mut Budget::default(), out);
                append(&path, lines);
            }
            stream.output_written = Written::default();
            append(&path, &(skipped.clone() + &two("c", "d") + &new));
            skip(&mut stream, &path);
            let data = stream.data();
            assert_eq!(data.usage.output_since_start, Some(counted + tokens));
            // And nobody knows how much was in it.
            let hour = data.output_written.unwrap().hour(403 * 60_000);
            assert_eq!(hour, (tokens, Some(0)));
        }
    }
}

/// However many calls a session makes while TTAM runs, each counts, and
/// once, also one that another began before its last record, and the
/// oldest that a compaction writes again.
#[test]
fn a_call_counts_after_thousands_of_others() {
    let calls = MAX_MESSAGES as u64 + 10;
    let whole = |n: u64| call(&n.to_string(), 400 * 60_000 + n, "synthetic-model", 10);
    let part = |n| whole(n).replace("\"output_tokens\":10", "\"output_tokens\":4");
    let rest = (0..calls).map(|n| part(n + 1) + &whole(n));
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("transcript.jsonl");
    let mut stream = Stream::new(StreamKind::RootTranscript);
    let mut update = |lines: String| {
        append(&path, &lines);
        let out = &mut ProviderResult::default();
        stream.update(&path, &mut Budget::default(), out);
        assert!(stream.messages.len() <= MAX_MESSAGES);
        stream.data().usage
    };
    let output = |usage: &Usage| (usage.output_since_start, usage.output_tokens);
    fs::write(&path, "").unwrap();
    assert_eq!(output(&update(call_at("first", 398))), (Some(0), Some(10)));
    let all = update(part(0) + &rest.collect::<String>());
    let tokens = 10 * calls + 4;
    assert_eq!(output(&all), (Some(tokens), Some(10 + tokens)));
    let again: String = (1..4).map(whole).collect();
    let compacted = update(boundary(500 * 60_000, 9_000) + &again);
    let totals = |usage: &Usage| {
        [
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_write_tokens,
        ]
    };
    assert_eq!(totals(&compacted), totals(&all));
    assert_eq!(output(&compacted), output(&all));
    let next = update(call_at("next", 501));
    assert_eq!(output(&next), (Some(tokens + 10), Some(20 + tokens)));
}

#[test]
fn first_poll_partial_record_is_baseline_when_completed_later() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("partial.jsonl");
    fs::write(&path, assistant("old", 4).trim_end()).unwrap();
    let mut stream = Stream::new(StreamKind::RootTranscript);
    let mut out = ProviderResult::default();
    stream.update(&path, &mut Budget::default(), &mut out);
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file).unwrap();
    file.write_all(assistant("new", 5).as_bytes()).unwrap();
    stream.update(&path, &mut Budget::default(), &mut out);
    assert_eq!(stream.data().usage.output_since_start, Some(10));
    assert_eq!(stream.data().usage.output_tokens, Some(20));
}

/// The first read counts no output, so what it leaves out is no gap.
#[test]
fn output_that_a_scan_did_not_read_can_be_missing() {
    let f = Fixture::new();
    let much = filler(3300, 4000).repeat(50);
    let path = transcript(&f, std::slice::from_ref(&much));
    let mut stream = Stream::new(StreamKind::RootTranscript);
    let mut missing = || {
        let mut out = ProviderResult::default();
        stream.update_scoped(&path, &mut small_share(), &mut history_budget(0), &mut out);
        out.diagnostics.iter().any(|note| {
            note.message
                == "The output of a session can be too low: it wrote more since the last scan than TTAM reads in one."
        })
    };
    assert!(!missing());
    append(&path, &much);
    assert!(missing());
    assert!(!missing());
}

#[test]
fn a_transcript_that_was_not_read_to_its_end_can_say_more() {
    let f = Fixture::new();
    let path = transcript(
        &f,
        &[
            call("first", 3200, "synthetic-model", 1),
            filler(3300, 4000),
        ],
    );
    let mut row = f.collect(&mut ClaudeCollector::new()).agents.remove(0);
    row.notes.clear();
    let mut stream = Stream::new(StreamKind::RootTranscript);
    let mut read = |remaining| {
        let mut budget = Budget {
            remaining,
            ..Budget::default()
        };
        let mut startup = history_budget(0);
        let mut out = ProviderResult::default();
        stream.update_scoped(&path, &mut budget, &mut startup, &mut out);
        let mut row = row.clone();
        apply_transcript(&mut row, &stream.data(), &mut out);
        (out.diagnostics.pop().map(|note| note.message), row.notes)
    };
    let less =
        "Sessions can show less than they did last: this scan did not read all that they wrote.";
    let low = "TTAM did not read all of its transcript, so its token counts can be too low.";
    let (home, notes) = read(1000);
    assert_eq!(home.as_deref(), Some(less));
    assert!(notes.iter().any(|note| note == low), "{notes:?}");
    let (home, notes) = read(10_000);
    assert_eq!(home, None);
    assert!(!notes.iter().any(|note| note == low), "{notes:?}");
}

#[test]
fn a_cut_record_after_the_opening_does_not_hide_new_output() {
    let f = Fixture::new();
    f.native("child", None, 2000, false);
    let path = f.session.join("subagents/agent-child.jsonl");
    let mut stream = Stream::new(StreamKind::Transcript);
    let mut out = ProviderResult::default();
    stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);

    // A later attachment can have a newer date than the model call
    // that is still arriving. It cannot date the opening history.
    append(&path, &filler(3000, 60_000));
    append(&path, &filler(3000, 10_000));
    append(&path, &filler(6000, 4000));
    let mut startup = roomy_startup();
    startup.history.remaining = 0;
    let mut budget = Budget {
        remaining: 512,
        ..Budget::default()
    };
    stream.update_scoped(&path, &mut budget, &mut startup, &mut out);
    stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
    append(&path, &call("new", 5000, "test-model", 100));
    stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
    assert_eq!(stream.data().usage.output_since_start, Some(10));
}

#[test]
fn a_small_first_read_can_defer_the_date_without_counting_a_copy() {
    for suffix in ["", "{\"type\":\"custom-title\",\"customTitle\":\"demo\"}\n"] {
        let f = Fixture::new();
        f.native("child", None, 2000, false);
        let path = f.session.join("subagents/agent-child.jsonl");
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        write!(
            file,
            "{}{}{suffix}",
            filler(3000, 70_000),
            filler(6000, 4000)
        )
        .unwrap();
        drop(file);
        let mut stream = Stream::new(StreamKind::Transcript);
        let mut out = ProviderResult::default();
        let mut startup = roomy_startup();
        startup.history.remaining = 0;
        let mut budget = Budget {
            remaining: 512,
            ..Budget::default()
        };
        stream.update_scoped(&path, &mut budget, &mut startup, &mut out);
        assert_ne!(stream.data().last_at, Some(6000));
        stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
        assert_eq!(stream.data().last_at, Some(6000));
        assert_eq!(stream.data().first_at, Some(2000));
        // A re-appended call from before that date is still history.
        append(&path, &call("copy", 5000, "test-model", 100));
        append(&path, &call("new", 7000, "test-model", 100));
        stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
        assert_eq!(stream.data().usage.output_since_start, Some(10));
    }
}

#[test]
fn child_tools_stay_inside_the_opening_sample_window_even_after_compaction() {
    for (tail, expected) in [(43_000, Some("Read")), (53_000, None)] {
        let f = Fixture::new();
        f.native("child", None, 2000, false);
        let path = f.session.join("subagents/agent-child.jsonl");
        append(&path, &filler(3000, 60_000));
        append(&path, &tool_call("first", 5000, "Read"));
        let note = json!({"type":"attachment","attachment":{"content":"x".repeat(tail)}});
        append(&path, &format!("{note}\n"));
        append(&path, &boundary(6000, 200));
        append(&path, &call("final", 7000, "synthetic", 300));

        let mut stream = Stream::new(StreamKind::Transcript);
        let mut out = ProviderResult::default();
        let mut budget = Budget {
            remaining: 640,
            ..Budget::default()
        };
        stream.update_scoped(&path, &mut budget, &mut roomy_startup(), &mut out);
        assert_eq!(stream.data().last_tool.as_deref(), expected, "tail {tail}");
        assert_eq!(stream.data().last_at, Some(7000));
        assert_eq!(stream.data().usage.context_tokens, Some(1410));
    }
}

// Append before the first sample has caught up. Its last line can also
// be split across writes, and the next scan can be short of bytes too.
fn resume_child(opening: &str, last: &str, update: &str, check: impl Fn(&StreamData)) {
    for (share, history, split, defer_again) in [
        (512, 0, last.len(), false),
        (512, 4096, last.len() / 2, false),
        (0, 0, last.len() / 2, true),
        (512, 0, last.len(), true),
    ] {
        let f = Fixture::new();
        f.native("child", None, 2000, false);
        let path = f.session.join("subagents/agent-child.jsonl");
        append(&path, opening);
        append(&path, &last[..split]);
        let mut stream = Stream::new(StreamKind::Transcript);
        let mut out = ProviderResult::default();
        let mut budget = Budget {
            remaining: share,
            ..Budget::default()
        };
        stream.update_scoped(&path, &mut budget, &mut history_budget(history), &mut out);
        append(&path, &last[split..]);
        append(&path, update);
        if defer_again {
            budget.remaining = 512;
            stream.update_scoped(&path, &mut budget, &mut history_budget(0), &mut out);
        }
        stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
        let child = stream.data();
        check(&child);
        let previous = child.usage.output_since_start.unwrap();
        append(&path, &tool_call("third", 12_000, "Write"));
        stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
        assert_eq!(stream.data().usage.output_since_start, Some(previous + 10));
    }
}

#[test]
fn a_tool_before_a_large_result_survives_a_deferred_first_scan() {
    let opening = filler(3000, 60_000) + &filler(4000, 56_000);
    let last = tool_call("first", 5000, "Read");
    for size in [52_000, 90_000] {
        let result = json!({"type":"attachment","attachment":{"content":"x".repeat(size)}});
        let update = tool_call("second", 10_000, "Edit") + &format!("{result}\n");
        resume_child(&opening, &last, &update, |child| {
            assert_eq!(child.last_tool.as_deref(), Some("Edit"));
            assert_eq!(child.usage.output_since_start, Some(10));
        });
    }
}

#[test]
fn a_result_larger_than_one_read_does_not_hide_a_half_written_call() {
    let f = Fixture::new();
    f.native("child", None, 2000, false);
    let path = f.session.join("subagents/agent-child.jsonl");
    let mut stream = Stream::new(StreamKind::Transcript);
    let mut out = ProviderResult::default();
    stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);

    let call = tool_call("second", 10_000, "Edit");
    let (start, rest) = call.split_at(call.len() / 2);
    append(&path, start);
    stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
    append(&path, rest);
    let result = json!({"type":"attachment","attachment":{"content":"x".repeat(90_000)}});
    append(&path, &format!("{result}\n"));
    stream.update_scoped(&path, &mut small_share(), &mut history_budget(0), &mut out);
    stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
    let child = stream.data();
    assert_eq!(child.last_tool.as_deref(), Some("Edit"));
    assert_eq!(child.usage.output_since_start, Some(10));
}

#[test]
fn a_copy_after_a_deferred_first_scan_is_not_new_output() {
    let call = tool_call("first", 5000, "Read");
    let opening = filler(3000, 60_000) + &call + &filler(6000, 60_000);
    resume_child(&opening, &filler(7000, 140), &call, |child| {
        assert_eq!(child.usage.output_since_start, Some(0));
    });
}

#[test]
fn a_delayed_sample_keeps_tool_order_and_ignores_copied_usage() {
    for (append_at, expected, total) in [
        (None, "Edit", 10),
        (Some(6000), "Write", 10),
        (Some(6001), "Write", 20),
    ] {
        let f = Fixture::new();
        f.native("child", None, 2000, false);
        let path = f.session.join("subagents/agent-child.jsonl");
        append(&path, &filler(3000, 60_000));
        append(&path, &filler(4000, 20_000));
        append(&path, &tool_call("first", 6000, "Read"));
        append(&path, &tool_call("second", 6000, "Edit"));
        let note = json!({"type":"attachment","attachment":{"content":"x".repeat(1200)}});
        append(&path, &format!("{note}\n"));

        let mut stream = Stream::new(StreamKind::Transcript);
        let mut out = ProviderResult::default();
        let mut budget = Budget {
            remaining: 512,
            ..Budget::default()
        };
        stream.update_scoped(&path, &mut budget, &mut history_budget(0), &mut out);
        assert!(stream.data().last_tool.is_none());
        let mut next = small_share();
        if let Some(at) = append_at {
            append(&path, &tool_call("third", at, "Write"));
        } else {
            // The home can stay just as busy on the next scan.
            next.remaining = 512;
        }
        stream.update_scoped(&path, &mut next, &mut roomy_startup(), &mut out);
        assert_eq!(stream.data().last_tool.as_deref(), Some(expected));
        assert_eq!(stream.data().last_at, Some(append_at.unwrap_or(6000)));
        // A new ID no newer than the opening calls can be a copy.
        assert_eq!(stream.data().usage.output_since_start, Some(total - 10));
        append(&path, &call("new", 7000, "synthetic", 100));
        stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
        assert_eq!(stream.data().usage.output_since_start, Some(total));
    }
}

#[test]
fn fresh_large_record_is_not_discarded_as_bootstrap_history() {
    for record_size in [50 * 1024, MAX_RECORD] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("synthetic.jsonl");
        fs::write(&path, assistant("old", 10)).unwrap();
        let mut stream = Stream::new(StreamKind::RootTranscript);
        let mut out = ProviderResult::default();
        stream.update(&path, &mut Budget::default(), &mut out);
        let mut value: serde_json::Value = serde_json::from_str(&assistant("fresh", 200)).unwrap();
        value["timestamp"] = json!(6000);
        value["message"]["model"] = json!("fresh-model");
        value["message"]["content"] = json!("");
        let padding = record_size - serde_json::to_vec(&value).unwrap().len();
        value["message"]["content"] = json!("x".repeat(padding));
        let record = serde_json::to_vec(&value).unwrap();
        assert_eq!(record.len(), record_size);
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&record).unwrap();
        file.write_all(b"\n").unwrap();
        for _ in 0..2 {
            let mut budget = Budget {
                remaining: STREAM_READ_BYTES,
                ..Budget::default()
            };
            stream.update(&path, &mut budget, &mut out);
        }
        assert!(stream.state.complete);
        assert!(!stream.state.history_omitted);
        assert_eq!(stream.state.last_at, Some(6000));
        assert_eq!(stream.state.model.as_deref(), Some("fresh-model"));
        assert_eq!(stream.data().usage.input_tokens, Some(350));
    }
}

#[test]
fn stream_incremental_partial_shrink_and_replacement_recover() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("synthetic.jsonl");
    let mut stream = Stream::new(StreamKind::Transcript);
    let mut out = ProviderResult::default();
    let record = assistant("a", 10);
    fs::write(&path, record.trim_end()).unwrap();
    stream.update(&path, &mut Budget::default(), &mut out);
    assert!(!stream.data().complete);
    assert_eq!(stream.data().usage.input_tokens, None);
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"\n")
        .unwrap();
    stream.update(&path, &mut Budget::default(), &mut out);
    assert_eq!(stream.data().usage.input_tokens, Some(80));
    let mut budget = Budget::default();
    stream.update(&path, &mut budget, &mut out);
    assert!(
        CYCLE_BYTES - budget.remaining <= 128,
        "unchanged streams only validate bounded tail bytes"
    );
    fs::write(&path, assistant("b", 1)).unwrap();
    stream.update(&path, &mut Budget::default(), &mut out);
    assert_eq!(stream.data().usage.input_tokens, Some(71));
    let replacement = tmp.path().join("replacement");
    fs::write(&replacement, assistant("c", 300)).unwrap();
    fs::remove_file(&path).unwrap();
    fs::rename(replacement, &path).unwrap();
    stream.update(&path, &mut Budget::default(), &mut out);
    assert_eq!(stream.data().usage.input_tokens, Some(370));
}

#[test]
fn oversized_records_skip_without_huge_buffers_and_recover_recent_metadata_immediately() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("synthetic.jsonl");
    fs::write(
        &path,
        format!(
            "{{\"ignored\":\"{}\"}}\n{}",
            "x".repeat(CYCLE_BYTES + 100),
            assistant("after", 5)
        ),
    )
    .unwrap();
    let mut stream = Stream::new(StreamKind::RootTranscript);
    let mut out = ProviderResult::default();
    let mut budget = Budget::default();
    stream.update(&path, &mut budget, &mut out);
    assert!(CYCLE_BYTES - budget.remaining <= RECENT_BYTES);
    assert!(stream.partial.len() <= MAX_RECORD);
    assert!(stream.data().complete);
    assert_eq!(stream.data().usage.input_tokens, Some(75));
    assert!(stream.data().history_omitted);
    assert!(!stream.data().invalid);
    assert!(stream.partial.len() <= MAX_RECORD);
}

#[test]
fn huge_first_root_does_not_starve_second_root_or_child_metadata() {
    let f = Fixture::new();
    huge_first_record(
        &f.project.join(format!("{SESSION}.jsonl")),
        17 * 512 * 1024,
        "unused",
        2000,
    );
    f.native("native-child", None, 2000, false);
    f.workflow(
        "running",
        "{\"type\":\"started\",\"key\":\"one\",\"agentId\":\"child\"}\n",
    );
    const SECOND: &str = "22222222-2222-4333-8444-555555555555";
    fs::write(
        f.project.join(format!("{SECOND}.jsonl")),
        assistant("second-fresh", 200),
    )
    .unwrap();
    let mut second = f.process.clone();
    second.key.pid += 1;
    second.key.started += 1;
    second.args[1] = SECOND.into();
    let mut collector = ClaudeCollector::new();
    let result = collector.collect(&f.home, &[f.process.clone(), second]);
    let roots: Vec<_> = result
        .agents
        .iter()
        .filter(|a| a.parent_id.is_none())
        .collect();
    assert_eq!(roots.len(), 2);
    assert_eq!(
        roots
            .iter()
            .find(|a| a.conversation.session_id == SESSION)
            .unwrap()
            .usage
            .input_tokens,
        Some(75)
    );
    assert_eq!(
        roots
            .iter()
            .find(|a| a.conversation.session_id == SECOND)
            .unwrap()
            .usage
            .input_tokens,
        Some(270)
    );
    assert_eq!(
        result.agents.len(),
        4,
        "both native/workflow metadata discovered before the root log"
    );
    assert!(
        !result
            .diagnostics
            .iter()
            .any(|d| d.message.contains("collection read budget exhausted")
                || d.message.contains("metadata omitted"))
    );
    assert!(
        STARTUP_BYTES - collector.startup.headers.remaining < 1024,
        "only small child identity headers use the identity allowance"
    );
    assert_eq!(collector.startup.history.remaining, STARTUP_BYTES);
}

#[test]
fn eight_and_half_mib_child_header_streams_identity_at_end_without_retaining_content() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("synthetic.jsonl");
    huge_first_record(&path, 17 * 512 * 1024, "huge-child", 2000);
    let mut stream = Stream::new(StreamKind::Transcript);
    let mut out = ProviderResult::default();
    let mut startup = roomy_startup();
    let mut budget = Budget::default();
    let began = Instant::now();
    stream.update_scoped(&path, &mut budget, &mut startup, &mut out);
    assert_eq!(stream.state.session.as_deref(), Some(SESSION));
    assert_eq!(stream.state.agent_id.as_deref(), Some("huge-child"));
    assert_eq!(stream.state.first_at, Some(2000));
    assert_eq!(stream.data().usage.input_tokens, Some(75));
    assert!(STARTUP_BYTES - startup.headers.remaining < 9 * 1024 * 1024);
    assert_eq!(startup.history.remaining, STARTUP_BYTES);
    assert!(CYCLE_BYTES - budget.remaining <= RECENT_BYTES);
    assert!(stream.partial.is_empty());
    assert!(stream.partial.capacity() <= MAX_RECORD);
    assert!(stream.tail.bytes.len() <= 128);
    assert_eq!(stream.messages.len(), 1);
    let mut next_startup = StartupBudget::default();
    stream.update_scoped(&path, &mut Budget::default(), &mut next_startup, &mut out);
    assert_eq!(
        next_startup.bytes_read(),
        0,
        "successful header identity is cached"
    );
    eprintln!(
        "8.5 MiB selective child probe: {:?}, startup bytes={}, steady bytes={}",
        began.elapsed(),
        startup.bytes_read(),
        CYCLE_BYTES - budget.remaining
    );
}

#[test]
fn a_child_whose_header_is_read_later_misses_no_record() {
    let f = Fixture::new();
    f.native("child", None, 2000, false);
    let path = f.session.join("subagents/agent-child.jsonl");
    append(&path, &tool_call("first", 5000, "Read"));
    let mut stream = Stream::new(StreamKind::Transcript);
    let mut out = ProviderResult::default();
    let mut expired = roomy_startup();
    expired.headers.time = Duration::ZERO;
    stream.update_scoped(&path, &mut small_share(), &mut expired, &mut out);
    assert!(stream.data().interrupted);
    append(&path, &tool_call("second", 6000, "Edit"));
    stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
    let child = stream.data();
    assert_eq!(child.last_at, Some(6000));
    assert_eq!(child.last_tool.as_deref(), Some("Edit"));
    assert_eq!(child.usage.output_tokens, Some(20));
    // The first call stood there before.
    assert_eq!(child.usage.output_since_start, Some(10));
}

#[test]
fn over_limit_or_deferred_child_identity_never_comes_from_recent_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("synthetic.jsonl");
    huge_first_record(&path, STARTUP_BYTES + 1024, "huge-child", 500);
    writeln!(
        fs::OpenOptions::new().append(true).open(&path).unwrap(),
        "{}",
        json!({"type":"user","sessionId":SESSION,"agentId":"huge-child","timestamp":5000})
    )
    .unwrap();
    let mut stream = Stream::new(StreamKind::Transcript);
    let mut out = ProviderResult::default();
    let mut startup = roomy_startup();
    stream.update_scoped(&path, &mut Budget::default(), &mut startup, &mut out);
    assert_eq!(startup.headers.remaining, 0);
    // Nor is the call at the end known to be this child's.
    assert_eq!(stream.state.first_at, None);
    assert_eq!(stream.data().usage.input_tokens, None);
    let mut next_startup = StartupBudget::default();
    stream.update_scoped(&path, &mut Budget::default(), &mut next_startup, &mut out);
    assert_eq!(
        next_startup.bytes_read(),
        0,
        "unchanged over-limit headers cache unknown"
    );
    // Appends cannot shrink the original header: a growing child is not
    // probed again, so it cannot spend every cycle's header allowance.
    writeln!(
        fs::OpenOptions::new().append(true).open(&path).unwrap(),
        "{}",
        json!({"type":"user","sessionId":SESSION,"agentId":"huge-child","timestamp":6000})
    )
    .unwrap();
    let mut grown = StartupBudget::default();
    stream.update_scoped(&path, &mut Budget::default(), &mut grown, &mut out);
    assert_eq!(grown.bytes_read(), 0, "growing over-limit header");
    let mut deferred = Stream::new(StreamKind::Transcript);
    let mut expired = roomy_startup();
    expired.headers.time = Duration::ZERO;
    deferred.update_scoped(&path, &mut Budget::default(), &mut expired, &mut out);
    assert_eq!(expired.bytes_read(), 0);
    assert_eq!(deferred.state.first_at, None);
    assert_eq!(deferred.data().usage.input_tokens, None);
}

#[test]
fn startup_header_budget_is_shared_and_deferred_child_recovers_next_cycle() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.jsonl");
    let b = tmp.path().join("b.jsonl");
    for path in [&a, &b] {
        huge_first_record(path, 17 * 512 * 1024, "large-child", 2000);
    }
    let mut first = Stream::new(StreamKind::Transcript);
    let mut second = Stream::new(StreamKind::Transcript);
    let mut out = ProviderResult::default();
    let mut budget = Budget::default();
    let mut startup = roomy_startup();
    first.update_scoped(&a, &mut budget, &mut startup, &mut out);
    second.update_scoped(&b, &mut budget, &mut startup, &mut out);
    assert_eq!(first.state.first_at, Some(2000));
    assert_eq!(second.state.first_at, None);
    assert_eq!(
        startup.headers.remaining, 0,
        "all child streams share one 16 MiB header allowance"
    );
    assert!(CYCLE_BYTES - budget.remaining <= 2 * RECENT_BYTES);
    let mut next = roomy_startup();
    second.update_scoped(&b, &mut Budget::default(), &mut next, &mut out);
    assert_eq!(second.state.first_at, Some(2000));
    let read = next.bytes_read();
    first.update_scoped(&a, &mut Budget::default(), &mut next, &mut out);
    assert_eq!(
        next.bytes_read(),
        read,
        "the successful first child stays cached"
    );
}
