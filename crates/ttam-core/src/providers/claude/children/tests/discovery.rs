use super::*;
use crate::model::{ProviderResult, RowKind, now_ms};
use crate::providers::claude::read::{CYCLE_BYTES, MAX_FILES, followed, listing};
use crate::providers::claude::stream::MAX_LINE;
use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

#[test]
fn newer_metadata_that_keeps_changing_cannot_starve_older_children() {
    let f = Fixture::new();
    let dir = f.session.join("subagents");
    f.native("z-old", None, 2000, false);
    f.date_metadata("z-old", 1_700_000_000);
    let mut collector = ClaudeCollector::new();
    for pass in 1..=2 {
        for n in 0..MAX_FILES {
            let id = format!("k{n:03}");
            fs::write(
                dir.join(format!("agent-{id}.meta.json")),
                r#"{"finished":true}"#,
            )
            .unwrap();
            f.date_metadata(&id, 1_700_000_000 + 10 * pass);
        }
        let result = f.collect(&mut collector);
        let visible = result
            .agents
            .iter()
            .any(|a| a.child_id.as_deref() == Some("z-old"));
        assert_eq!(visible, pass == 2);
    }
}

/// A running subagent and a running workflow's member stay in the table while
/// the files of both, and of more finished children than a pass reads, keep
/// changing.
#[test]
fn what_was_live_is_read_before_more_changed_files_than_a_pass_reads() {
    let f = Fixture::new();
    f.native("live", None, 1500, false);
    f.workflow("running", &format!("{LAUNCHED}{}", started("child")));
    let summary = f.session.join("workflows/run-one.json");
    let mut collector = ClaudeCollector::new();
    assert_eq!(f.collect(&mut collector).agents.len(), 3);
    for pass in 1..=3 {
        for n in 0..2 * MAX_FILES {
            let id = format!("k{n:03}");
            fs::write(
                f.session.join(format!("subagents/agent-{id}.meta.json")),
                r#"{"finished":true}"#,
            )
            .unwrap();
            f.date_metadata(&id, 1_700_000_000 + pass);
        }
        f.date_metadata("live", 1_700_000_000 + pass);
        fs::File::options()
            .write(true)
            .open(&summary)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + pass))
            .unwrap();
        let result = f.collect(&mut collector);
        assert_eq!(result.agents.len(), 3, "pass {pass}");
    }
}

#[test]
fn a_writer_without_children_reserves_no_metadata_reads() {
    let f = Fixture::new();
    for n in 0..MAX_FILES {
        let id = format!("k{n:03}");
        f.native(&id, None, 2000, n != 21);
        f.date_metadata(&id, 1_700_000_005);
    }
    // The current child is the oldest. All the files fit in one pass.
    f.date_metadata("k021", 1_700_000_000);
    let idle = f.other_writer("00000000-2222-4333-8444-555555555555", 1, 0);
    let mut processes = vec![f.process.clone(), idle];
    let visible = |result: &ProviderResult| {
        result
            .agents
            .iter()
            .any(|a| a.child_id.as_deref() == Some("k021"))
    };
    let result = ClaudeCollector::new().collect(&f.home, &processes);
    assert!(visible(&result));
    assert!(
        !result
            .verdicts
            .iter()
            .any(|v| v.reason.contains(NOT_READ_FILES))
    );
    // Two busy writers now have 64 reads each. The new one goes first.
    // With 50 more recent siblings, the current child still fits.
    processes.push(f.other_writer("01000000-2222-4333-8444-555555555555", 2, MAX_FILES));
    for n in 51..MAX_FILES {
        f.date_metadata(&format!("k{n:03}"), 1_699_999_995);
    }
    assert!(visible(
        &ClaudeCollector::new().collect(&f.home, &processes)
    ));
}

#[test]
fn child_metadata_reads_leave_room_for_other_sessions() {
    let f = Fixture::new();
    f.native("current", None, 2000, false);
    // This conversation is scanned first on the cold pass. It could
    // spend the whole metadata allowance on terminal children.
    let busy = f.other_writer("22222222-2222-4333-8444-555555555555", 1, MAX_FILES);
    let mut collector = ClaudeCollector::new();
    let result = collector.collect(&f.home, &[f.process.clone(), busy]);
    assert!(
        result
            .agents
            .iter()
            .any(|a| a.child_id.as_deref() == Some("current"))
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.message.contains("metadata file limit"))
    );
}

#[test]
fn native_history_cannot_starve_workflow_discovery() {
    // Even counting just the metadata files, native children alone
    // exceed the whole entry allowance. Workflows still need a turn.
    let f = Fixture::new();
    for n in 0..MAX_ENTRIES {
        f.native(&format!("done{n:03}"), None, 1500, true);
    }
    // Sorts after every finished child (NTFS lists by name).
    f.native("zzzlive", None, 1700, false);
    let summaries = f.session.join("workflows");
    fs::create_dir_all(&summaries).unwrap();
    for n in 0..50 {
        let run = format!("wf_done-{n:03}");
        fs::create_dir_all(f.session.join("subagents/workflows").join(&run)).unwrap();
        fs::write(
            summaries.join(format!("{run}.json")),
            json!({"runId":run,"status":"completed","startTime":1500}).to_string(),
        )
        .unwrap();
    }
    f.unsummarized(
        "wf_zzz-live",
        &format!("{LAUNCHED}{}", started("member")),
        &[("member", 1600, now_ms())],
    );
    let shown = |result: &ProviderResult, id: &str| {
        result
            .agents
            .iter()
            .any(|a| a.child_id.as_deref() == Some(id))
    };
    let mut collector = ClaudeCollector::new();
    let first = f.collect(&mut collector);
    assert!(
        shown(&first, "member"),
        "workflow discovery keeps its share: {:#?}",
        first.verdicts
    );
    assert!(first.diagnostics.iter().any(|d| {
        d.message
            .starts_with("native subagent discovery is partial")
    }));
    let mut native_found = shown(&first, "zzzlive");
    for _ in 0..4 {
        if native_found {
            break;
        }
        native_found = shown(&f.collect(&mut collector), "zzzlive");
    }
    assert!(native_found, "the native cursor reaches every child");
    for _ in 0..4 {
        let result = f.collect(&mut collector);
        assert!(shown(&result, "member") && shown(&result, "zzzlive"));
    }
}

#[test]
fn large_journal_results_do_not_hide_running_members() {
    // Observed: a running multi-agent run's journal held an 88 KiB
    // `result` line for a finished member. Over the 64 KiB transcript
    // record limit it made the whole journal invalid, hiding the run's
    // running members.
    let f = Fixture::new();
    let big = json!({"type":"result","key":"v2:done","agentId":"done",
            "result":{"summary":"x".repeat(100 * 1024)},"toolsUsed":3});
    f.unsummarized(
        "wf_big-001",
        &format!("{LAUNCHED}{}{big}\n{}", started("done"), started("live")),
        &[("done", 1600, 1700), ("live", 1800, now_ms())],
    );
    let result = f.collect(&mut ClaudeCollector::new());
    let children: Vec<_> = result
        .agents
        .iter()
        .filter_map(|a| a.child_id.as_deref())
        .collect();
    assert_eq!(children, ["live"], "{:#?}", result.verdicts);
    assert!(
        !result
            .diagnostics
            .iter()
            .any(|d| d.message.contains("oversized stream record"))
    );
    // A record over the journal limit still makes the journal unusable.
    let huge = json!({"type":"result","key":"v2:done","agentId":"done",
            "result":"x".repeat(MAX_LINE)});
    f.unsummarized(
        "wf_big-001",
        &format!("{LAUNCHED}{}{huge}\n{}", started("done"), started("live")),
        &[],
    );
    let mut collector = ClaudeCollector::new();
    let mut last = f.collect(&mut collector);
    for _ in 0..8 {
        last = f.collect(&mut collector);
    }
    assert_eq!(last.agents.len(), 1, "{:#?}", last.verdicts);
}

#[test]
fn large_unchanged_child_metadata_cannot_starve_new_children() {
    // Eight unfinished children with 60,000-byte metadata. Rereading
    // seven tracked ones every cycle would use enough of the child budget
    // that the eighth never fits. Unchanged metadata costs no bytes.
    let f = Fixture::new();
    let ids: Vec<String> = (0..8).map(|n| format!("big{n}")).collect();
    for id in &ids {
        f.native(id, None, 2000, false);
        fs::write(
            f.session.join(format!("subagents/agent-{id}.meta.json")),
            json!({"agentType":"synthetic","padding":"x".repeat(60_000)}).to_string(),
        )
        .unwrap();
    }
    let shown = |r: &ProviderResult| {
        ids.iter()
            .filter(|id| r.agents.iter().any(|a| a.child_id.as_deref() == Some(id)))
            .count()
    };
    let mut collector = ClaudeCollector::new();
    let first = f.collect(&mut collector);
    assert!(
        first
            .verdicts
            .iter()
            .any(|v| v.reason.contains(NOT_READ_BUDGET)),
        "the first cycle cannot read all eight"
    );
    // Seven fit in one pass if unused transcript bytes go back to discovery.
    assert_eq!(shown(&first), 7);
    let mut all_at = None;
    for cycle in 2..=4 {
        if shown(&f.collect(&mut collector)) == 8 {
            all_at = Some(cycle);
            break;
        }
    }
    assert!(all_at.is_some(), "every child is read within a few cycles");
    for _ in 0..4 {
        let result = f.collect(&mut collector);
        assert_eq!(shown(&result), 8, "{:#?}", result.verdicts);
        assert!(
            !result
                .verdicts
                .iter()
                .any(|v| v.reason.contains(NOT_READ_BUDGET))
        );
    }
}

#[test]
fn busy_native_transcripts_cannot_starve_workflow_journals() {
    // Eight active native children append 60 KB each per cycle, more
    // than the whole child budget. A running run's 100 KiB journal must
    // still be read: each kind may use at most half when it goes first.
    let f = Fixture::new();
    let ids: Vec<String> = (0..8).map(|n| format!("busy{n}")).collect();
    for id in &ids {
        f.native(id, None, 2000, false);
    }
    let big = json!({"type":"result","key":"v2:done","agentId":"done",
            "result":{"summary":"x".repeat(100 * 1024)},"toolsUsed":3});
    f.unsummarized(
        "wf_live-001",
        &format!("{LAUNCHED}{}{big}\n{}", started("done"), started("live")),
        &[("done", 1600, 1700), ("live", 1800, now_ms())],
    );
    let append = |cycle: u64| {
        for id in &ids {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(f.session.join(format!("subagents/agent-{id}.jsonl")))
                .unwrap();
            writeln!(
                    file,
                    "{}",
                    json!({"type":"user","timestamp":3000 + cycle,"message":{"content":"x".repeat(60_000)}})
                )
                .unwrap();
        }
    };
    let mut collector = ClaudeCollector::new();
    let mut found = false;
    for cycle in 0..4 {
        append(cycle);
        let result = f.collect(&mut collector);
        if result
            .agents
            .iter()
            .any(|a| a.child_id.as_deref() == Some("live"))
        {
            found = true;
            break;
        }
    }
    assert!(found, "the workflow journal gets its share of the bytes");
}

#[test]
fn listing_resumes_from_a_snapshot_without_replaying_the_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("children");
    fs::create_dir_all(&dir).unwrap();
    for n in 0..100 {
        fs::write(dir.join(format!("f{n:03}")), "").unwrap();
    }
    let mut collector = ClaudeCollector::new();
    let mut out = ProviderResult::default();
    // The shared allowance is spent: each cycle selects the floor of 16.
    let spent = || Budget {
        remaining: 0,
        entries: MAX_ENTRIES,
        files_left: MAX_FILES,
    };
    let list = |collector: &mut ClaudeCollector, path: &Path, out: &mut ProviderResult| {
        let directory = collector.listing(path, run_name, out);
        collector.window(directory, 0, &mut spent(), out)
    };
    let (first, complete) = list(&mut collector, &dir, &mut out);
    assert_eq!(first.len(), MIN_LISTING_STEP);
    assert!(!complete);
    assert_eq!(collector.traversed, 100);
    let mut seen = first;
    for _ in 0..6 {
        seen.extend(list(&mut collector, &dir, &mut out).0);
    }
    assert_eq!(
        collector.traversed, 100,
        "resuming never re-reads the directory"
    );
    let expected: Vec<PathBuf> = (0..100).map(|n| dir.join(format!("f{n:03}"))).collect();
    assert_eq!(
        seen, expected,
        "one pass selects every entry once, in order"
    );
    // The next pass starts from a fresh snapshot.
    list(&mut collector, &dir, &mut out);
    assert_eq!(collector.traversed, 200);
    // A full snapshot must fit the per-cycle traversal limit; otherwise
    // the previous snapshot serves and a new directory waits.
    collector.traversed = MAX_TRAVERSE - MAX_LISTING + 1;
    let (window, _) = list(&mut collector, &dir, &mut out);
    assert_eq!(window.len(), MIN_LISTING_STEP);
    let other = tmp.path().join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("x"), "").unwrap();
    let (waiting, complete) = list(&mut collector, &other, &mut out);
    assert!(waiting.is_empty() && !complete);
    assert_eq!(collector.traversed, MAX_TRAVERSE - MAX_LISTING + 1);
    assert!(
        out.diagnostics
            .iter()
            .any(|d| d.message.contains("per-cycle traversal limit"))
    );
    collector.traversed = 0;
    let (later, complete) = list(&mut collector, &other, &mut out);
    assert_eq!(later.len(), 1);
    assert!(complete);
}

#[test]
fn stream_slots_rotate_across_roots_and_kinds() {
    // Two roots whose children together need far more than 128 stream
    // slots: 70 running workflow runs (journal and member each) in one,
    // 100 running native children in the other. A root or kind that could
    // not be served goes first next cycle, so every child is reached.
    let f = Fixture::new();
    let now = now_ms();
    for n in 0..70 {
        let id = format!("m{n:03}");
        f.unsummarized(
            &format!("wf_run-{n:03}"),
            &format!("{LAUNCHED}{}", started(&id)),
            &[(&id, 1600, now)],
        );
    }
    const SECOND: &str = "22222222-2222-4333-8444-555555555555";
    fs::write(f.project.join(format!("{SECOND}.jsonl")), "").unwrap();
    let native = f.project.join(SECOND).join("subagents");
    fs::create_dir_all(&native).unwrap();
    for n in 0..100 {
        let id = format!("n{n:03}");
        fs::write(
            native.join(format!("agent-{id}.meta.json")),
            json!({"agentType":"synthetic"}).to_string(),
        )
        .unwrap();
        fs::write(
            native.join(format!("agent-{id}.jsonl")),
            format!(
                "{}\n",
                json!({"type":"user","sessionId":SECOND,"agentId":id,"timestamp":2000})
            ),
        )
        .unwrap();
    }
    let mut second = f.process.clone();
    second.key.pid += 1;
    second.key.started += 1;
    second.args[1] = SECOND.into();
    let mut collector = ClaudeCollector::new();
    let mut seen = HashSet::new();
    let mut cycles = 0;
    while seen.len() < 170 && cycles < 8 {
        let result = collector.collect(&f.home, &[f.process.clone(), second.clone()]);
        seen.extend(result.agents.iter().filter_map(|a| a.child_id.clone()));
        cycles += 1;
    }
    assert_eq!(seen.len(), 170, "after {cycles} cycles");
}

#[test]
fn evicted_journals_keep_their_progress_across_roots() {
    // 10 roots, 2 running runs each, 8 members per run, static 100 KiB
    // journals. Each journal needs several cycles of its share, and with
    // 190 streams wanted per cycle its stream is evicted between reads.
    // Dropping the journal's offset with the stream left members hidden
    // for good; parked progress lets every member show.
    let f = Fixture::new();
    let now = now_ms();
    let mut processes = Vec::new();
    for r in 0..10u32 {
        let session = format!("{:08x}-2222-4333-8444-555555555555", 0x30 + r);
        fs::write(f.project.join(format!("{session}.jsonl")), "").unwrap();
        for run in 0..2 {
            let dir = f
                .project
                .join(&session)
                .join(format!("subagents/workflows/wf_r{r}-{run}"));
            fs::create_dir_all(&dir).unwrap();
            let mut journal = String::from(LAUNCHED);
            for m in 0..8 {
                let id = format!("m{r}x{run}x{m}");
                journal.push_str(&format!(
                    "{}\n",
                    json!({"type":"started","key":format!("v2:{id}"),"agentId":id,
                            "label":"x".repeat(12_900),"phase":"Synthetic"})
                ));
                fs::write(
                    dir.join(format!("agent-{id}.jsonl")),
                    format!(
                        "{}\n{}\n",
                        json!({"type":"user","sessionId":session,"agentId":id,"timestamp":1600}),
                        json!({"type":"user","sessionId":session,"agentId":id,"timestamp":now})
                    ),
                )
                .unwrap();
            }
            assert!(journal.len() > 100 * 1024);
            fs::write(dir.join("journal.jsonl"), journal).unwrap();
        }
        let mut process = f.process.clone();
        process.key.pid = 100 + r;
        process.key.started = 2000 + u64::from(r);
        process.args = vec!["--session-id".into(), session];
        processes.push(process);
    }
    let mut collector = ClaudeCollector::new();
    let mut seen = HashSet::new();
    let mut cycles = 0;
    // Stated bound: every member within 30 cycles.
    while seen.len() < 160 && cycles < 30 {
        let result = collector.collect(&f.home, &processes);
        seen.extend(
            result
                .agents
                .iter()
                .filter(|a| a.kind == RowKind::WorkflowAgent)
                .filter_map(|a| a.child_id.clone()),
        );
        cycles += 1;
    }
    assert_eq!(seen.len(), 160, "after {cycles} cycles");
}

#[test]
fn large_journal_records_complete_across_evictions() {
    // The observed live case: an 88 KiB `result` line for a finished
    // member, here in every run of 10 roots with 2 runs and 8 busy
    // members each. A run's share per cycle is far below 88 KiB, and
    // stream pressure evicts journals between reads. Discarding the
    // partly read record at every eviction kept the journals unread.
    let f = Fixture::new();
    let mut processes = Vec::new();
    let mut transcripts = Vec::new();
    for r in 0..10u32 {
        let session = format!("{:08x}-2222-4333-8444-555555555555", 0x50 + r);
        fs::write(f.project.join(format!("{session}.jsonl")), "").unwrap();
        for run in 0..2 {
            let dir = f
                .project
                .join(&session)
                .join(format!("subagents/workflows/wf_r{r}-{run}"));
            fs::create_dir_all(&dir).unwrap();
            let big = json!({"type":"result","key":"v2:done","agentId":"done",
                    "result":{"summary":"x".repeat(88 * 1024)},"toolsUsed":3});
            let mut journal = format!("{LAUNCHED}{}{big}\n", started("done"));
            for m in 0..8 {
                let id = format!("m{r}x{run}x{m}");
                journal.push_str(&started(&id));
                let transcript = dir.join(format!("agent-{id}.jsonl"));
                fs::write(
                    &transcript,
                    format!(
                        "{}\n",
                        json!({"type":"user","sessionId":session,"agentId":id,"timestamp":1600})
                    ),
                )
                .unwrap();
                transcripts.push(transcript);
            }
            fs::write(dir.join("journal.jsonl"), journal).unwrap();
        }
        let mut process = f.process.clone();
        process.key.pid = 200 + r;
        process.key.started = 3000 + u64::from(r);
        process.args = vec!["--session-id".into(), session];
        processes.push(process);
    }
    let mut collector = ClaudeCollector::new();
    let mut seen = HashSet::new();
    let mut cycles = 0;
    // Stated bound: every member within 40 cycles.
    while seen.len() < 160 && cycles < 40 {
        // Members are busy: half of the transcripts grow each cycle, in
        // turn, so every one changes every other cycle.
        for transcript in transcripts.iter().skip(cycles % 2).step_by(2) {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(transcript)
                .unwrap();
            writeln!(
                file,
                "{}",
                json!({"type":"user","timestamp":now_ms(),"message":{"content":"x".repeat(200)}})
            )
            .unwrap();
        }
        let result = collector.collect(&f.home, &processes);
        seen.extend(
            result
                .agents
                .iter()
                .filter(|a| a.kind == RowKind::WorkflowAgent)
                .filter_map(|a| a.child_id.clone()),
        );
        cycles += 1;
    }
    assert_eq!(seen.len(), 160, "after {cycles} cycles");
}

#[test]
fn deferred_summaries_are_read_over_later_cycles() {
    // More summaries than one cycle can read: the deferred ones are one
    // aggregate decision, and later cycles read them all.
    let f = Fixture::new();
    let summaries = f.session.join("workflows");
    fs::create_dir_all(&summaries).unwrap();
    for n in 0..240 {
        let run = format!("wf_done-{n:03}");
        fs::create_dir_all(f.session.join("subagents/workflows").join(&run)).unwrap();
        fs::write(
            summaries.join(format!("{run}.json")),
            json!({"runId":run,"status":"completed","startTime":1500,
                    "script":"x".repeat(8 * 1024)})
            .to_string(),
        )
        .unwrap();
    }
    let mut collector = ClaudeCollector::new();
    let result = f.collect(&mut collector);
    assert!(
        result
            .verdicts
            .iter()
            .any(|v| v.subject == "workflow runs" && v.reason.contains("not read this cycle")),
        "some summaries are deferred"
    );
    // They are all read over the following cycles.
    let mut cycles = 1;
    let mut last = result;
    while last
        .verdicts
        .iter()
        .any(|v| v.reason.contains("not read this cycle"))
        && cycles < 12
    {
        last = f.collect(&mut collector);
        cycles += 1;
    }
    assert!(
        last.verdicts
            .iter()
            .any(|v| v.reason.starts_with("240 terminal workflow runs")),
        "after {cycles} cycles: {:#?}",
        last.verdicts
    );
}

#[test]
fn metadata_reads_charge_exactly_the_file_length() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("meta.json");
    let body = format!("{{\"padding\":\"{}\"}}", "x".repeat(MAX_RECORD - 14));
    assert_eq!(body.len(), MAX_RECORD);
    fs::write(&path, &body).unwrap();
    let mut budget = Budget::default();
    let mut out = ProviderResult::default();
    assert!(read_metadata::<serde_json::Value>(&path, &mut budget, &mut out).is_ok());
    assert_eq!(CYCLE_BYTES - budget.remaining, MAX_RECORD);
}

#[test]
fn busy_newer_summary_run_cannot_starve_an_older_live_run() {
    // Two nonterminal summaries. The newer run's eight members append
    // 60 KB each per cycle. Newest-first order would give it every byte,
    // so the older run's 100 KiB journal would never be read. Each run has
    // an equal share.
    let f = Fixture::new();
    let summaries = f.session.join("workflows");
    fs::create_dir_all(&summaries).unwrap();
    let busy: Vec<String> = (0..8).map(|n| format!("busy{n}")).collect();
    let write_summary = |run: &str, ids: &[&str]| {
        let progress: Vec<_> = ids
                .iter()
                .map(|id| json!({"type":"workflow_agent","agentId":id,"state":"running","startedAt":1600}))
                .collect();
        fs::write(
            summaries.join(format!("{run}.json")),
            json!({"runId":run,"status":"running","startTime":1500,"workflowProgress":progress})
                .to_string(),
        )
        .unwrap();
    };
    let big = json!({"type":"result","key":"v2:done","agentId":"done",
            "result":{"summary":"x".repeat(100 * 1024)},"toolsUsed":3});
    f.unsummarized(
        "wf_old-001",
        &format!("{LAUNCHED}{}{big}\n{}", started("done"), started("older")),
        &[("done", 1600, 1700), ("older", 1600, now_ms())],
    );
    write_summary("wf_old-001", &["done", "older"]);
    let journal: String = busy.iter().map(|id| started(id)).collect();
    let members: Vec<(&str, u64, u64)> = busy
        .iter()
        .map(|id| (id.as_str(), 1600, now_ms()))
        .collect();
    f.unsummarized("wf_new-001", &format!("{LAUNCHED}{journal}"), &members);
    let busy_refs: Vec<&str> = busy.iter().map(String::as_str).collect();
    let mut collector = ClaudeCollector::new();
    let mut found = false;
    for cycle in 0..3 {
        // The newer run is busy and its summary is rewritten every cycle.
        write_summary("wf_new-001", &busy_refs);
        for id in &busy {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(
                    f.session
                        .join(format!("subagents/workflows/wf_new-001/agent-{id}.jsonl")),
                )
                .unwrap();
            writeln!(
                    file,
                    "{}",
                    json!({"type":"user","timestamp":3000 + cycle,"message":{"content":"x".repeat(60_000)}})
                )
                .unwrap();
        }
        let result = f.collect(&mut collector);
        if result
            .agents
            .iter()
            .any(|a| a.child_id.as_deref() == Some("older"))
        {
            found = true;
            break;
        }
    }
    assert!(found, "the older live run gets its share");
}

#[test]
fn bounded_iteration_never_fetches_past_its_limit() {
    let calls = std::cell::Cell::new(0);
    let counted = || (0..5).inspect(|_| calls.set(calls.get() + 1));
    let (items, limited) = bounded(counted(), 3);
    assert_eq!((items.len(), limited, calls.get()), (3, true, 3));
    calls.set(0);
    let (items, limited) = bounded(counted(), 8);
    assert_eq!((items.len(), limited, calls.get()), (5, false, 5));
    // Ordinary listings charge exactly what they traverse.
    let tmp = tempfile::tempdir().unwrap();
    for n in 0..5 {
        fs::write(tmp.path().join(format!("f{n}")), "").unwrap();
    }
    let mut budget = Budget {
        remaining: 0,
        entries: MAX_ENTRIES - 2,
        files_left: MAX_FILES,
    };
    let mut out = ProviderResult::default();
    assert_eq!(listing(tmp.path(), &mut budget, &mut out).0.len(), 2);
    assert_eq!(budget.entries, MAX_ENTRIES);
}

#[test]
fn an_entry_of_unknown_type_is_not_read_and_leaves_the_listing_incomplete() {
    assert_eq!(followed(Ok(false)), Some(true));
    assert_eq!(followed(Ok(true)), Some(false));
    let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    assert_eq!(followed(Err(denied)), None);
}
