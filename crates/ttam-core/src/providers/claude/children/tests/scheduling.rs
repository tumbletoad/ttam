use super::*;
use crate::model::{Activity, Agent, RowKind, VerdictStatus};
use crate::providers::claude::read::MAX_FILES;
use serde_json::json;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

#[test]
fn cold_discovery_tries_recent_children_but_checks_their_start() {
    let f = Fixture::new();
    let dir = f.session.join("subagents");
    for n in 0..300 {
        let id = format!("done-{n:03}");
        f.native(&id, None, 1500, true);
        f.date_metadata(&id, 1_700_000_000);
    }
    for (id, start, modified) in [
        ("z-old", 1600, 1_700_000_000),
        ("z-recent", 1900, 1_700_000_060),
        ("z-stale", 500, 1_700_000_120),
    ] {
        f.native(id, None, start, false);
        if id == "z-recent" {
            fs::write(
                dir.join("agent-z-recent.meta.json"),
                json!({"finished":false, "description":"x".repeat(3000)}).to_string(),
            )
            .unwrap();
        }
        f.date_metadata(id, modified);
    }
    let mut collector = ClaudeCollector::new();
    for pass in 1..=4 {
        let result = f.collect(&mut collector);
        let visible = |id: &str| {
            result
                .agents
                .iter()
                .any(|a| a.child_id.as_deref() == Some(id))
        };
        assert!(visible("z-recent"), "missing recent child on pass {pass}");
        assert!(
            !visible("z-stale"),
            "the newest file describes a previous run"
        );
        if pass == 1 {
            assert!(result.verdicts.iter().any(|v| {
                v.status == VerdictStatus::Unknown
                    && v.reason.contains("started before the live parent")
                    && v.details.iter().any(|d| d == "child z-stale")
            }));
            let deferred: Vec<_> = result
                .verdicts
                .iter()
                .filter(|v| v.reason.contains(NOT_READ_FILES))
                .collect();
            assert_eq!(deferred.len(), 1);
            assert_eq!(deferred[0].status, VerdictStatus::Unknown);
            assert!(deferred[0].reason.starts_with("175 native child records"));
        }
        if pass == 4 {
            assert!(
                visible("z-old"),
                "later passes still reach old, current children"
            );
        }
    }
}

#[test]
fn a_newer_child_can_still_read_its_whole_metadata() {
    let f = Fixture::new();
    let dir = f.session.join("subagents");
    let same = 1_700_000_000;
    for n in 0..=MAX_FILES {
        let id = format!("k{n:03}");
        f.native(&id, None, 2000, n != 100);
        if n == 100 {
            fs::write(
                dir.join("agent-k100.meta.json"),
                json!({"finished":false, "description":"x".repeat(3900)}).to_string(),
            )
            .unwrap();
        }
        f.date_metadata(&id, same);
    }
    for time in [same, same + 1] {
        f.date_metadata("k100", time);
        let result = f.collect(&mut ClaudeCollector::new());
        assert!(
            result
                .agents
                .iter()
                .any(|a| a.child_id.as_deref() == Some("k100"))
        );
    }
}

#[test]
fn finished_siblings_take_no_share_of_a_live_childs_transcript_or_journal() {
    let f = Fixture::new();
    let same = 1_700_000_000;
    let now = 1_700_000_000_000;
    for i in 0..MAX_FILES {
        let id = format!("k{i:04}");
        f.native(&id, None, now - 20_000, !(1..=7).contains(&i));
        f.date_metadata(&id, same);
    }
    // The two newest records need much more than an equal share.
    // Both fit comfortably after the seven short transcripts.
    f.native("k0100x", None, now - 20 * 60_000, false);
    f.date_metadata("k0100x", same + 2);
    let path = f.session.join("subagents/agent-k0100x.jsonl");
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(
        file,
        "{}",
        json!({"type":"user","sessionId":SESSION,"agentId":"k0100x","timestamp":now-1000,
                "message":{"content":"x".repeat(63_000)}})
    )
    .unwrap();
    drop(file);
    // A running summary needs its journal through the last unmatched
    // start, even with a large result from an earlier member.
    let done = result("done").replace("ignored", &"x".repeat(88_000));
    f.workflow(
        "running",
        &format!("{LAUNCHED}{}{done}{}", started("done"), started("child")),
    );
    fs::File::options()
        .write(true)
        .open(f.session.join("workflows/run-one.json"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(same + 1))
        .unwrap();
    let result = ClaudeCollector::new().collect_with(&f.home, &[f.process], &[], now);
    assert_eq!(result.agents.len(), 10);
    assert!(
        result
            .verdicts
            .iter()
            .any(|v| v.reason.starts_with("119 finished native"))
    );
    let child = result
        .agents
        .iter()
        .find(|a| a.child_id.as_deref() == Some("k0100x"))
        .unwrap();
    assert_eq!(child.last_activity_ms, Some(now - 1000));
    assert_eq!(child.activity, Activity::Working);
    assert!(
        result
            .agents
            .iter()
            .any(|a| a.kind == RowKind::WorkflowAgent)
    );
}

#[test]
fn one_workflow_cannot_spend_anothers_share_on_its_members() {
    let now = 1_700_000_000_000;
    let old = now - 20 * 60_000;
    // A small journal opens eight large logs, a larger one four small
    // logs. Four runs of the same size need to share their samples too.
    let uneven = [(100, 8, true), (88_000, 4, false)];
    let even = [(6_000, 4, true); 4];
    for runs in [uneven.as_slice(), even.as_slice()] {
        let f = Fixture::new();
        let mut expected = 0;
        for (i, &(padding, count, large)) in runs.iter().enumerate() {
            let name = format!("run-{i}");
            let ids: Vec<_> = (0..count).map(|j| format!("m{i}-{j}")).collect();
            let members: Vec<_> = ids.iter().map(|id| (id.as_str(), old, old)).collect();
            let journal = f.run_after_result(&name, padding, &members);
            for id in ids {
                let path = journal.parent().unwrap().join(format!("agent-{id}.jsonl"));
                if large {
                    append(&path, &of(&id, &filler(old, 60_000)));
                    append(&path, &of(&id, &filler(old, 56_000)));
                }
                append(
                    &path,
                    &of(&id, &filler(now - 1000, if large { 4000 } else { 1000 })),
                );
                expected += 1;
            }
        }
        let result = ClaudeCollector::new().collect_with(&f.home, &[f.process], &[], now);
        let children = result
            .agents
            .iter()
            .filter(|a| a.kind == RowKind::WorkflowAgent);
        assert_eq!(children.clone().count(), expected);
        for child in children {
            assert_eq!(child.last_activity_ms, Some(now - 1000), "{}", child.id);
            assert_eq!(child.activity, Activity::Working, "{}", child.id);
        }
    }
}

#[test]
fn completed_members_do_not_take_a_share_of_the_remaining_logs() {
    let now = 1_700_000_000_000;
    let old = now - 20 * 60_000;
    let f = Fixture::new();
    // The summary already says which starts no longer need a log.
    let ids: Vec<_> = (0..109).map(|i| format!("g{i:03}")).collect();
    let members: Vec<_> = ids.iter().map(|id| (id.as_str(), old, old)).collect();
    let path = f.run_after_result("run-sum", 100, &members);
    let dir = f.session.join("workflows");
    fs::create_dir_all(&dir).unwrap();
    let mut progress = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        let log = path.parent().unwrap().join(format!("agent-{id}.jsonl"));
        let state = if i < 9 {
            append(&log, &of(id, &filler(now - 1000, 50_000)));
            "running"
        } else {
            append(&log, &of(id, &filler(old, 60_000)));
            "completed"
        };
        progress.push(json!({"agentId":id,"startedAt":old,"state":state}));
    }
    let summary =
        json!({"runId":"run-sum","status":"running","startTime":old,"workflowProgress":progress});
    fs::write(dir.join("run-sum.json"), summary.to_string()).unwrap();
    let result = ClaudeCollector::new().collect_with(&f.home, &[f.process], &[], now);
    let members = result
        .agents
        .iter()
        .filter(|a| a.kind == RowKind::WorkflowAgent);
    assert_eq!(members.clone().count(), 9);
    for agent in members {
        assert_eq!(agent.last_activity_ms, Some(now - 1000), "{}", agent.id);
    }
}

#[test]
fn newly_opened_logs_get_their_turn_alongside_cached_logs() {
    let f = Fixture::new();
    let now = 1_700_000_000_000;
    let old = now - 20 * 60_000;
    // The two journals and eight logs fit across two passes. On the
    // second pass some logs have no cursor and some need only a recheck.
    for run in ["run-a", "run-b"] {
        let ids: Vec<_> = (0..4).map(|i| format!("{run}-{i}")).collect();
        let members: Vec<_> = ids.iter().map(|id| (id.as_str(), old, old)).collect();
        let journal = f.run_after_result(run, 210_000, &members);
        for id in ids {
            let path = journal.parent().unwrap().join(format!("agent-{id}.jsonl"));
            append(&path, &of(&id, &filler(old, 59_000)));
            append(&path, &of(&id, &filler(now - 1000, 1000)));
        }
    }
    let mut collector = ClaudeCollector::new();
    collector.collect_with(&f.home, std::slice::from_ref(&f.process), &[], now);
    let result = collector.collect_with(&f.home, &[f.process], &[], now + 1000);
    let members = result
        .agents
        .iter()
        .filter(|a| a.kind == RowKind::WorkflowAgent);
    assert_eq!(members.clone().count(), 8);
    for agent in members {
        assert_eq!(agent.last_activity_ms, Some(now - 1000));
        assert_eq!(agent.activity, Activity::Working);
    }
}

fn four_finished_results(bytes: usize) -> String {
    let mut journal = String::new();
    for id in ["a", "b", "c", "d"] {
        journal.push_str(&started(id));
        journal.push_str(&result(id).replace("ignored", &"x".repeat(bytes)));
    }
    journal
}

#[test]
fn finished_workflows_leave_room_for_the_active_transcripts() {
    let now = 1_700_000_000_000;
    let old = now - 20 * 60_000;
    // Either journal fits. Spending the full allowance on both would
    // leave current work unread, even after an earlier quiet scan.
    let results = four_finished_results(58_750);
    for (size, warm) in [(4000, false), (20_000, false), (20_000, true)] {
        let f = Fixture::new();
        let logs = (0..8)
            .map(|i| {
                let id = format!("k{i:04}");
                f.native(&id, None, old, false);
                let log = f.session.join(format!("subagents/agent-{id}.jsonl"));
                (id, log)
            })
            .collect::<Vec<_>>();
        let journals = ["run-a", "run-b"].map(|run| f.unsummarized(run, LAUNCHED, &[]));
        let mut collector = ClaudeCollector::new();
        let procs = &[f.process];
        if warm {
            collector.collect_with(&f.home, procs, &[], now - 5000);
        }
        for journal in journals {
            append(&journal, &results);
        }
        for (id, log) in logs {
            append(&log, &of(&id, &filler(now - 1000, size)));
        }
        let result = collector.collect_with(&f.home, procs, &[], now);
        let children = result.agents.iter().filter(|a| a.child_id.is_some());
        assert_eq!(children.clone().count(), 8);
        for child in children {
            assert_eq!(
                child.last_activity_ms,
                Some(now - 1000),
                "{size} warm={warm}"
            );
            assert_eq!(child.activity, Activity::Working);
        }
    }
}

/// Either two workflow journals or eight shorter transcripts leave only a
/// small part of the ordinary read allowance for the last, long transcript.
fn busy_log(now: u64, workflows: bool) -> (Fixture, PathBuf) {
    let old = now - 20 * 60_000;
    let f = Fixture::new();
    if workflows {
        let journal = format!("{LAUNCHED}{}", four_finished_results(60_000));
        for run in ["run-a", "run-b"] {
            f.unsummarized(run, &journal, &[]);
        }
    } else {
        for i in 0..8 {
            let id = format!("k{i:04}");
            f.native(&id, None, old, false);
            let path = f.session.join(format!("subagents/agent-{id}.jsonl"));
            append(&path, &of(&id, &filler(now - 1000, 59_035)));
        }
    }
    f.native("k0008", None, old, false);
    let log = f.session.join("subagents/agent-k0008.jsonl");
    append(&log, &of("k0008", &filler(old, 60_000)));
    append(&log, &of("k0008", &filler(old, 56_000)));
    (f, log)
}

fn last_child(f: &Fixture, collector: &mut ClaudeCollector, at: u64) -> Agent {
    collector
        .collect_with(&f.home, std::slice::from_ref(&f.process), &[], at)
        .agents
        .into_iter()
        .find(|a| a.child_id.as_deref() == Some("k0008"))
        .expect("last child")
}

#[test]
fn a_busy_first_scan_still_finds_the_childs_last_tool_before_an_undated_attachment() {
    let now = 1_700_000_000_000;
    for (workflows, attachment) in [(true, 0), (true, 160), (false, 0), (false, 1200)] {
        let (f, log) = busy_log(now, workflows);
        append(&log, &of("k0008", &tool_call("call", now - 1000, "Read")));
        if attachment > 0 {
            let note = json!({"type":"attachment","attachment":{"content":"x".repeat(attachment)}});
            append(&log, &format!("{note}\n"));
        }
        let mut collector = ClaudeCollector::new();
        for at in [now, now + 1000] {
            let child = last_child(&f, &mut collector, at);
            assert_eq!(child.last_activity_ms, Some(now - 1000));
            assert_eq!(child.activity, Activity::Working);
            assert_eq!(child.last_tool.as_deref(), Some("Read"));
        }
    }
}

#[test]
fn a_busy_first_scan_keeps_a_partial_tool_and_the_call_before_a_partial_attachment() {
    let now = 1_700_000_000_000;
    let call = |tool| of("k0008", &tool_call("call", now - 1000, tool));
    let mut write: serde_json::Value = serde_json::from_str(&call("Write")).unwrap();
    write["message"]["content"][0]["input"] = json!({"comment":"x".repeat(4096)});
    let attachment = json!({"type":"attachment","attachment":{"content":"x".repeat(4096)}});
    let read = format!("{}{attachment}\n", call("Read"));
    for (record, split, tool) in [
        (format!("{write}\n"), 3000, "Write"),
        (read.clone(), read.len() - 1, "Read"),
    ] {
        for workflows in [false, true] {
            let (f, log) = busy_log(now, workflows);
            let mut collector = ClaudeCollector::new();
            append(&log, &record[..split]);
            let _ = last_child(&f, &mut collector, now);
            append(&log, &record[split..]);
            for at in [now + 1000, now + 2000] {
                let child = last_child(&f, &mut collector, at);
                assert_eq!(child.last_activity_ms, Some(now - 1000));
                assert_eq!(child.activity, Activity::Working);
                assert_eq!(child.last_tool.as_deref(), Some(tool));
                assert_eq!(child.usage.output_since_start, Some(0));
            }
        }
    }
}

#[test]
fn a_busy_first_scan_only_counts_growth_of_an_existing_call() {
    let now = 1_700_000_000_000;
    for workflows in [false, true] {
        for repeat in [now - 1000, now] {
            let (f, log) = busy_log(now, workflows);
            let mut collector = ClaudeCollector::new();
            let mut at = now;
            for (id, stamp, output, expected) in [
                ("call", now - 1000, 10, 0),
                ("call", repeat, 10, 0),
                ("call", repeat, 25, 15),
                ("call", repeat, 25, 15),
                ("new", now + 3000, 10, 25),
            ] {
                let call = of("k0008", &tool_call(id, stamp, "Read"));
                let mut msg: serde_json::Value = serde_json::from_str(&call).unwrap();
                msg["message"]["usage"]["output_tokens"] = json!(output);
                append(&log, &format!("{msg}\n"));
                let child = last_child(&f, &mut collector, at);
                assert_eq!(child.usage.output_since_start, Some(expected), "at {at}");
                at += 1000;
            }
        }
    }
}

#[test]
fn full_records_and_tail_samples_fit_together_on_the_first_scan() {
    let now = 1_700_000_000_000;
    let old = now - 20 * 60_000;
    // Eight tail samples and one shorter file read in full fit together.
    // So do four tails, a large journal and its member's whole file.
    for (native, members, padding, finished, second_run) in [
        (9, 0, 0, 0, false),
        (0, 9, 0, 0, false),
        // The smaller journal opens nine members. It needs the
        // spare bytes left by a run with just one short member.
        (0, 9, 0, 0, true),
        (8, 1, 0, 0, false),
        (4, 1, 192_000, 0, false),
        // The workflow and 50 large metadata records need two batches.
        (0, 4, 0, 50, false),
    ] {
        let f = Fixture::new();
        let dir = f.session.join("subagents");
        if members > 0 {
            let ids: Vec<_> = (0..members).map(|i| format!("k{i:04}")).collect();
            let entries: Vec<_> = ids.iter().map(|id| (id.as_str(), old, old)).collect();
            f.run_after_result("run-one", padding, &entries);
        }
        if second_run {
            f.run_after_result("run-two", 6_000, &[("short", old, now - 1000)]);
        }
        for i in 0..finished {
            fs::write(
                dir.join(format!("agent-z{i:04}.meta.json")),
                json!({"finished":true,"padding":"z".repeat(5000)}).to_string(),
            )
            .unwrap();
        }
        for i in 0..native + members {
            let id = format!("k{i:04}");
            let path = if i < members {
                dir.join("workflows/run-one")
            } else {
                f.native(&id, None, old, false);
                dir.clone()
            };
            let path = path.join(format!("agent-{id}.jsonl"));
            append(&path, &of(&id, &filler(old, 60_000)));
            if i > 0 {
                append(&path, &of(&id, &filler(old, 56_000)));
            }
            append(&path, &of(&id, &filler(now - 1000, 3000)));
        }
        let result = ClaudeCollector::new().collect_with(&f.home, &[f.process], &[], now);
        let children = result.agents.iter().filter(|a| a.child_id.is_some());
        let expected = native + members + usize::from(second_run);
        assert_eq!(children.clone().count(), expected);
        for child in children {
            assert_eq!(
                child.last_activity_ms,
                Some(now - 1000),
                "{native} + {members}"
            );
            assert_eq!(child.activity, Activity::Working);
        }
    }
}

#[test]
fn opening_native_tails_leave_room_for_the_journal_and_its_members() {
    let now = 1_700_000_000_000;
    let old = now - 20 * 60_000;
    // The journal may be larger than the space left by full tail
    // samples. Even a small journal can open many member transcripts.
    for (writers, native, padding, members, summarized, pass) in [
        (1, 8, 88_000, 16, false, 1),
        (1, 8, 88_000, 16, true, 1),
        (2, 4, 10_000, 3, false, 1),
        (1, 8, 240_000, 3, false, 2),
    ] {
        let f = Fixture::new();
        let mut procs = vec![f.process.clone()];
        if writers == 2 {
            procs.push(f.other_writer("00000000-2222-4333-8444-555555555555", 1, 0));
        }
        for i in 0..native {
            let id = format!("n{i}");
            f.native(&id, None, old, false);
            let path = f.session.join(format!("subagents/agent-{id}.jsonl"));
            append(&path, &of(&id, &filler(old, 60_000)));
            append(&path, &of(&id, &filler(old, 56_000)));
            append(&path, &of(&id, &filler(now - 1000, 4000)));
        }
        let ids: Vec<_> = (0..members).map(|i| format!("m{i}")).collect();
        let entries: Vec<_> = ids.iter().map(|id| (id.as_str(), old, old)).collect();
        let path = f.run_after_result("run-one", padding, &entries);
        if summarized {
            let dir = f.session.join("workflows");
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("run-one.json"),
                json!({"runId":"run-one","status":"running","startTime":old}).to_string(),
            )
            .unwrap();
        }
        for id in ids {
            let log = path.parent().unwrap().join(format!("agent-{id}.jsonl"));
            if members == 3 {
                append(&log, &of(&id, &filler(old, 19_000)));
            }
            append(&log, &of(&id, &filler(now - 1000, 1000)));
        }
        let mut collector = ClaudeCollector::new();
        if pass == 2 {
            collector.collect_with(&f.home, &procs, &[], now);
        }
        let result = collector.collect_with(&f.home, &procs, &[], now + (pass - 1) * 1000);
        let fresh = result
            .agents
            .iter()
            .filter(|a| a.child_id.is_some() && a.last_activity_ms == Some(now - 1000))
            .count();
        assert_eq!(
            fresh,
            native + members,
            "{writers} writers, {padding} padding"
        );
    }
}

#[test]
fn medium_records_fit_once_the_small_siblings_return_their_spare_bytes() {
    let f = Fixture::new();
    let now = 1_700_000_000_000;
    let old = now - 20 * 60_000;
    // There is room for both medium transcripts, even the one
    // after the large ones, but not for all of their siblings.
    for i in 0..19 {
        let id = format!("k{i:04}");
        f.native(&id, None, old, false);
        let path = f.session.join(format!("subagents/agent-{id}.jsonl"));
        let bytes = match i {
            1 | 10 => 44_000,
            11.. => 100,
            _ => 55_000,
        };
        append(&path, &of(&id, &filler(now - 1000, bytes)));
    }
    let result = ClaudeCollector::new().collect_with(&f.home, &[f.process], &[], now);
    for id in ["k0001", "k0010"] {
        let medium = result
            .agents
            .iter()
            .find(|a| a.child_id.as_deref() == Some(id))
            .unwrap();
        assert_eq!(medium.last_activity_ms, Some(now - 1000), "{id}");
    }
}

#[test]
fn finishing_short_logs_leaves_a_sample_for_the_last_child() {
    // Finishing all eight short transcripts would leave the last
    // child just 65 bytes or none at all.
    for (first, other) in [(59_058, 59_058), (59_067, 59_066)] {
        let f = Fixture::new();
        let now = 1_700_000_000_000;
        let old = now - 20 * 60_000;
        for i in 0..9 {
            let id = format!("k{i:04}");
            f.native(&id, None, old, false);
            let path = f.session.join(format!("subagents/agent-{id}.jsonl"));
            if i < 8 {
                let bytes = if i == 0 { first } else { other };
                append(&path, &of(&id, &filler(now - 1000, bytes)));
            } else {
                append(&path, &of(&id, &filler(old, 60_000)));
                append(&path, &of(&id, &filler(old, 56_000)));
                append(&path, &of(&id, &filler(now - 1000, 640)));
                let note = json!({"type":"attachment","attachment":{"content":"x".repeat(75)}});
                append(&path, &format!("{note}\n"));
            }
        }
        let result = ClaudeCollector::new().collect_with(&f.home, &[f.process], &[], now);
        let last = result
            .agents
            .iter()
            .find(|a| a.child_id.as_deref() == Some("k0008"))
            .unwrap();
        assert_eq!(last.last_activity_ms, Some(now - 1000));
        assert_eq!(last.activity, Activity::Working);
    }
}

#[test]
fn a_journal_too_long_to_finish_yields_to_one_that_fits() {
    let f = Fixture::new();
    let now = 1_700_000_000_000;
    let old = now - 20 * 60_000;
    // A journal can never take a tail sample. Two exceed the per-file
    // limit, but the smaller one can finish on the first scan.
    for (run, id, padding) in [
        ("run-a", "small", 190_000),
        ("run-b", "large", 300_000),
        ("run-c", "larger", 300_000),
    ] {
        f.run_after_result(run, padding, &[(id, old, now - 1000)]);
    }
    let mut collector = ClaudeCollector::new();
    let result = collector.collect_with(&f.home, std::slice::from_ref(&f.process), &[], now);
    let small = result
        .agents
        .iter()
        .find(|a| a.child_id.as_deref() == Some("small"))
        .unwrap();
    assert_eq!(small.last_activity_ms, Some(now - 1000));
    assert_eq!(small.activity, Activity::Working);
    let result = collector.collect_with(&f.home, &[f.process], &[], now + 1000);
    assert_eq!(
        result
            .agents
            .iter()
            .filter(|a| a.kind == RowKind::WorkflowAgent)
            .count(),
        3
    );
}

#[test]
fn busy_children_share_the_first_pass_with_later_metadata() {
    let now = 1_700_000_000_000;
    for (writers, total, active, padding, records, size) in [
        // Long logs compete with the metadata of the last child.
        (2, 13, &[0, 5, 9][..], 12_000, 30, 4_000),
        // Two records fit together if the next large metadata read waits.
        (4, 4, &[1][..], 20_000, 1, 16_000),
        // The one remaining metadata read costs less than half the batch.
        (1, 35, &[1][..], 12_000, 1, 45_000),
    ] {
        let f = Fixture::new();
        // The busy session is the first writer on this pass.
        let mut processes = vec![f.process.clone()];
        for i in 1..writers {
            let prefix = if i == 1 { 0 } else { i };
            let key = format!("{prefix}0000000-2222-4333-8444-555555555555");
            processes.push(f.other_writer(&key, i, 0));
        }
        let dir = f.session.join("subagents");
        for i in 0..total {
            let id = format!("k{i:04}");
            let finished = !active.contains(&i);
            f.native(&id, None, now - 20 * 60_000, finished);
            fs::write(
                dir.join(format!("agent-{id}.meta.json")),
                json!({"finished":finished,"padding":"x".repeat(padding)}).to_string(),
            )
            .unwrap();
            if !finished {
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(dir.join(format!("agent-{id}.jsonl")))
                    .unwrap();
                let line = json!({"type":"user","sessionId":SESSION,"agentId":id,
                        "timestamp":now-1000,"message":{"content":"x".repeat(size)}});
                for _ in 0..records {
                    writeln!(file, "{line}").unwrap();
                }
            }
        }
        let result = ClaudeCollector::new().collect_with(&f.home, &processes, &[], now);
        let children: Vec<_> = result
            .agents
            .iter()
            .filter(|a| a.child_id.is_some())
            .collect();
        assert_eq!(children.len(), active.len());
        for child in children {
            assert_eq!(child.last_activity_ms, Some(now - 1000));
            assert_eq!(child.activity, Activity::Working);
        }
    }
}

#[test]
fn a_changed_child_keeps_its_read_when_another_writer_is_busy() {
    let f = Fixture::new();
    f.native("current", None, 2000, false);
    let mut collector = ClaudeCollector::new();
    let first = f.collect(&mut collector);
    assert_eq!(first.agents.len(), 2);
    let path = f.session.join("subagents/agent-current.meta.json");
    fs::write(path, r#"{"finished":false,"description":"Updated"}"#).unwrap();
    let busy = f.other_writer("01000000-2222-4333-8444-555555555555", 1, MAX_FILES);
    let result = collector.collect(&f.home, &[f.process, busy]);
    assert!(result.agents.iter().any(|a| a.name == "Updated"));
}
