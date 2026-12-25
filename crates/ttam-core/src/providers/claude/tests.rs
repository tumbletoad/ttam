mod gaps;
mod turns;

use super::fixtures::*;
use super::registration::registration_evidence;
use super::*;
use crate::claude_status::StatuslineReading;
use crate::model::{Home, VerdictStatus, now_ms};
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::io::Write;

/// A record dates the output it reports, however late a pass reads it.
/// One without a time was written since the reading before. Half a record
/// is no reading.
#[test]
fn a_record_dates_the_output_it_reports() {
    let new = call_at("new", 190);
    let undated = new.replace("\"timestamp\":11400000,", "");
    assert_ne!(new, undated);
    let half = |line: &str| line[..40].to_owned();
    for (passes, tokens) in [
        (vec![], None),
        (vec![(191, String::new())], Some(0)),
        (vec![(191, call_at("late", 110) + &new)], Some(10)),
        (vec![(190, String::new()), (191, undated)], Some(10)),
        (vec![(191, half(&new))], None),
        (vec![(191, half(&new)), (192, new[40..].into())], Some(10)),
    ] {
        let passes = [vec![(100, call_at("first", 10))], passes].concat();
        assert_eq!(wrote(&passes).0, tokens, "{passes:?}");
    }
}

/// A compaction writes old calls again after the newest one, under the
/// same ID or another. However many they are, that takes nothing from the
/// newest, whether or not a pass read it before.
#[test]
fn a_compaction_leaves_the_newest_output_in_its_minute() {
    let new = call_at("new", 400);
    for (calls, name, one_minute) in [
        (1, "a", None),
        (1, "b", None),
        (256, "a", None),
        (256, "b", None),
        // Too many for the first read, and in the hour before it.
        (55, "a", Some(390)),
        (55, "b", Some(390)),
    ] {
        let old = |name: &str| -> String {
            let call = |n| call_at(&format!("{name} {n}"), one_minute.unwrap_or(n));
            (1..=calls).map(call).collect()
        };
        let first = (399, old("a") + &filler(398 * 60_000, 52 * 1024));
        let compacted = boundary(401 * 60_000, 9_000) + &old(name) + &new;
        let ten = (Some(10), Some(10));
        let once = [first.clone(), (402, new.clone() + &compacted)];
        assert_eq!(wrote(&once), ten, "{calls} {name}");
        let twice = [first.clone(), (400, new.clone()), (402, compacted)];
        assert_eq!(wrote(&twice), ten, "{calls} {name}");
        // No call came before it that TTAM read.
        let alone = [first, (402, boundary(401 * 60_000, 9_000) + &old(name))];
        assert_eq!(wrote(&alone), (Some(0), Some(0)), "{calls} {name}");
    }
}

/// Nor does anybody know what came before a stream that begins anew.
#[test]
fn a_transcript_read_anew_begins_the_hour_anew() {
    let f = Fixture::new();
    let path = transcript(&f, &[call_at("first", 398)]);
    let mut collector = ClaudeCollector::new();
    let mut row = crate::output::Output::default();
    let mut pass = |collector: &mut ClaudeCollector, minute: u64, call| {
        append(&path, &call_at(call, minute));
        let result = f.collect(collector);
        let at = minute * 60_000;
        row.read(result.output_written.get(&result.agents[0].id), at);
        let from = crate::output::hour_from([&row].into_iter(), at);
        (row.hour(from.unwrap_or(0)).tokens, from)
    };
    assert_eq!(pass(&mut collector, 400, "a"), (0, None));
    assert_eq!(pass(&mut collector, 401, "b"), (10, None));
    collector.streams.clear();
    let anew = Some(403 * 60_000);
    assert_eq!(pass(&mut collector, 403, "c"), (0, anew));
    assert_eq!(pass(&mut collector, 404, "d"), (10, anew));
}

/// Two processes that show one session never count a call twice between
/// them. A call before the second reading of a process may count for none.
#[test]
fn a_session_in_two_processes_counts_no_call_twice() {
    let f = Fixture::new();
    let path = transcript(&f, &[]);
    let mut collector = ClaudeCollector::new();
    let mut rows: HashMap<String, crate::output::Output> = HashMap::new();
    let open = ["a", "a", "ab", "ab", "b", "b", "", "a", "a"];
    let told = open.iter().zip(1..).map(|(open, minute)| {
        append(&path, &call_at(&format!("call {minute}"), minute));
        let process = |pid: char| {
            let mut process = f.process.clone();
            process.key.pid = pid.into();
            process
        };
        let processes: Vec<_> = open.chars().map(process).collect();
        let result = collector.collect(&f.home, &processes);
        assert_eq!(result.agents.len(), processes.len());
        for agent in result.agents {
            let written = result.output_written.get(&agent.id);
            rows.entry(agent.id)
                .or_default()
                .read(written, minute * 60_000);
        }
        rows.values().map(|row| row.hour(0).tokens).sum::<u64>() / 10
    });
    assert_eq!(told.collect::<Vec<_>>(), [0, 1, 1, 2, 3, 4, 4, 4, 5]);
}

/// A tool can return more between two passes than a stream's share of
/// one, and a call can write as much.
#[test]
fn a_large_result_hides_no_call() {
    let first = (399, call_at("first", 398));
    let result = |kib: usize| filler(400 * 60_000, kib * 1024);
    for between in [
        result(80),
        result(900),
        // Longer than any line that TTAM keeps.
        result(3000),
        result(20).repeat(100),
    ] {
        let added = call_at("a", 400) + &between + &call_at("b", 401);
        let said = wrote(&[first.clone(), (402, added)]);
        assert_eq!(said, (Some(20), Some(20)), "{}", between.len());
    }
    let write = call_at("a", 400).replace("ignored", &"x".repeat(200 * 1024));
    let said = wrote(&[first, (402, write + &call_at("b", 401))]);
    assert_eq!(said, (Some(20), Some(20)));
}

/// Nor does a copy of a call that the first reading did not read, for the
/// length of what came after it.
#[test]
fn a_copy_of_a_call_before_the_first_reading_counts_nothing() {
    let at = |second: u64| 400 * 60_000 + second * 1000;
    let line = |id: &str, second| call(id, at(second), "synthetic-model", 10);
    let long = |second| filler(at(second), 40 * 1024).repeat(2);
    let calls = line("a", 1) + &line("b", 2);
    let compaction = boundary(at(4), 9_000);
    for start in [
        calls.clone() + &long(3),
        calls.clone() + &compaction + &long(5),
        // Further back than it looks.
        calls.clone() + &long(3).repeat(55),
        // Only the compaction, which it looks back for, is newer.
        calls.clone() + &compaction + &long(1),
    ] {
        for id in ["b", "c"] {
            let copy = line(id, 2);
            let new = line("new", 7);
            for (added, tokens) in [(copy.clone(), 0), (copy + &new, 10)] {
                let said = wrote(&[(400, start.clone()), (400, added)]);
                assert_eq!(said, (Some(tokens), Some(tokens)), "{id}: {start:.400}");
            }
        }
    }
}

#[test]
fn output_since_start_belongs_to_the_row_not_the_transcript_stream() {
    let mut f = Fixture::new();
    let path = f.project.join(format!("{SESSION}.jsonl"));
    fs::write(&path, assistant("first", 100)).unwrap();
    let mut collector = ClaudeCollector::new();
    assert_eq!(
        f.collect(&mut collector).agents[0].usage.output_since_start,
        Some(0)
    );
    let append = |id: &str| {
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(assistant(id, 100).as_bytes()).unwrap();
    };
    append("second");
    let first = f.collect(&mut collector);
    assert_eq!(first.agents[0].usage.output_since_start, Some(10));
    // The same conversation in a restarted process is a new row: it
    // starts at zero although the transcript stream continues.
    f.process.key.started += 1;
    append("third");
    let restarted = f.collect(&mut collector);
    assert_ne!(restarted.agents[0].id, first.agents[0].id);
    assert_eq!(restarted.agents[0].usage.output_since_start, Some(0));
    // Explain reports the same per-row value as the snapshot.
    let verdict = restarted
        .verdicts
        .iter()
        .find(|v| v.row_id.as_deref() == Some(restarted.agents[0].id.as_str()))
        .unwrap();
    assert!(
        verdict
            .details
            .iter()
            .any(|d| d == "output since start 0 tokens"),
        "{:?}",
        verdict.details
    );
    append("fourth");
    assert_eq!(
        f.collect(&mut collector).agents[0].usage.output_since_start,
        Some(10)
    );
}

#[test]
fn another_homes_collection_keeps_this_homes_streams() {
    let f = Fixture::new();
    let path = f.project.join(format!("{SESSION}.jsonl"));
    fs::write(&path, assistant("first", 100)).unwrap();
    let other = Home {
        label: "other".into(),
        path: f.home.path.with_file_name(".claude-other"),
        origin: crate::model::Origin::Named,
    };
    fs::create_dir_all(&other.path).unwrap();
    let mut collector = ClaudeCollector::new();
    f.collect(&mut collector);
    collector.collect(&other, &[]);
    append(&path, &assistant("second", 100));
    assert_eq!(
        f.collect(&mut collector).agents[0].usage.output_since_start,
        Some(10)
    );
}

/// A home's roots and children rotate by its own passes: another home's
/// collection between them takes no turn, so no root goes first always.
#[test]
fn a_homes_turn_advances_by_its_own_passes() {
    let f = Fixture::new();
    let other = Home {
        label: "other".into(),
        path: f.home.path.with_file_name(".claude-other"),
        origin: crate::model::Origin::Named,
    };
    fs::create_dir_all(&other.path).unwrap();
    let mut collector = ClaudeCollector::new();
    let mut turns = Vec::new();
    for _ in 0..3 {
        f.collect(&mut collector);
        turns.push(collector.turn);
        collector.collect(&other, &[]);
    }
    assert_eq!(turns, [1, 2, 3]);
}

#[test]
fn row_output_carries_over_a_recreated_stream() {
    let (row, since) = RowOutput::observe(None, 40);
    assert_eq!(since, 0);
    let (row, since) = RowOutput::observe(Some(row), 55);
    assert_eq!(since, 15);
    // The stream was dropped and re-created, counting from zero.
    let (row, since) = RowOutput::observe(Some(row), 0);
    assert_eq!(since, 15);
    let (_, since) = RowOutput::observe(Some(row), 7);
    assert_eq!(since, 22);
}

#[test]
fn repeated_assistant_blocks_use_latest_call_context_not_cumulative_totals() {
    let f = Fixture::new();
    fs::write(
        f.project.join(format!("{SESSION}.jsonl")),
        assistant("message-one", 100).repeat(16),
    )
    .unwrap();
    // Cumulative snapshots are not added to request totals.
    fs::write(
        f.session.join("cost-state.json"),
        "{\"totalInputTokens\":999999}",
    )
    .unwrap();
    let result = f.collect(&mut ClaudeCollector::new());
    let usage = &result.agents[0].usage;
    assert_eq!(usage.input_tokens, Some(170));
    assert_eq!(usage.output_tokens, Some(10));
    assert_eq!(usage.cache_read_tokens, Some(20));
    assert_eq!(usage.cache_write_tokens, Some(50));
    assert_eq!(usage.context_tokens, Some(180));
    assert_eq!(usage.context_observed_at_ms, Some(2000));
    assert_eq!(usage.context_capacity, None);
    assert_eq!(usage.output_since_start, Some(0));
}

#[test]
fn newest_call_and_positive_output_deltas_exclude_history_and_duplicate_blocks() {
    let f = Fixture::new();
    let path = f.project.join(format!("{SESSION}.jsonl"));
    fs::write(&path, assistant("first", 100).repeat(16)).unwrap();
    let mut collector = ClaudeCollector::new();
    let baseline = f.collect(&mut collector);
    assert_eq!(baseline.agents[0].usage.output_since_start, Some(0));
    let mut updated: serde_json::Value = serde_json::from_str(&assistant("first", 100)).unwrap();
    updated["message"]["usage"]["output_tokens"] = json!(25);
    let mut newest: serde_json::Value = serde_json::from_str(&assistant("newest", 3)).unwrap();
    newest["timestamp"] = json!(3000);
    newest["message"]["model"] = json!("synthetic[1m]");
    newest["message"]["effort"] = json!("high");
    newest["message"]["content"] = json!([
        {"type":"text","text":"private text must be discarded"},
        {"type":"tool_use","name":"mcp__synthetic__check","input":{"secret":"private tool input"}}
    ]);
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{updated}\n{updated}\n{newest}\n{newest}").unwrap();
    // A late duplicate of an older call must not replace fresh occupancy.
    file.write_all(assistant("first", 100).as_bytes()).unwrap();
    let result = f.collect(&mut collector);
    let root = &result.agents[0];
    assert_eq!(root.usage.input_tokens, Some(243));
    assert_eq!(root.usage.output_tokens, Some(35));
    assert_eq!(root.usage.context_tokens, Some(83));
    assert_eq!(root.usage.context_observed_at_ms, Some(3000));
    assert_eq!(root.usage.context_capacity, Some(1_000_000));
    assert_eq!(root.usage.output_since_start, Some(25));
    assert_eq!(root.effort.as_deref(), Some("high"));
    assert_eq!(root.model.as_deref(), Some("synthetic[1m]"));
    assert_eq!(root.last_tool.as_deref(), Some("mcp__synthetic__check"));
    let exported = serde_json::to_string(root).unwrap();
    assert!(!exported.contains("private text"));
    assert!(!exported.contains("private tool input"));
    assert_eq!(
        f.collect(&mut collector).agents[0].usage.output_since_start,
        Some(25)
    );
}

#[test]
fn compacted_sdk_session_shows_post_compaction_context_and_capacity() {
    // After a manual compaction the transcript ends in about 114 KiB of
    // records without a call, so the 48 KiB recent sample holds none. The
    // newest call (60,000 tokens) predates the boundary (postTokens
    // 15,000): the context comes from the boundary, the model from the
    // call, and the capacity from the model table. The boundary lies
    // beyond the first 64 KiB bootstrap chunk, and a record straddles
    // that chunk's start, so the search reads a second chunk through its
    // carry.
    let (mut collector, home, process, manifest) = replay_fixture("compacted-sdk-session");
    assert_eq!(manifest["registration_matched_live_process"], true);
    let result = collector.collect_with(&home, std::slice::from_ref(&process), &[], now_ms());
    assert_eq!(result.agents.len(), 1, "{:#?}", result.verdicts);
    let root = &result.agents[0];
    assert_eq!(root.evidence, registration_evidence(&collector.domain));
    assert_eq!(root.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(root.usage.context_tokens, Some(15_000));
    assert!(
        root.usage
            .context_source
            .as_deref()
            .unwrap()
            .contains("compact boundary postTokens before the recent sample")
    );
    assert_eq!(root.usage.context_capacity, Some(1_000_000));
    assert!(
        root.usage
            .context_capacity_source
            .as_deref()
            .unwrap()
            .contains("claude-opus-5-5")
    );
    assert_eq!(root.usage.output_since_start, Some(0));
    assert!(
        result
            .verdicts
            .iter()
            .any(|v| v.status == VerdictStatus::Shown
                && v.details.iter().any(|d| d.starts_with("capacity 1000000")))
    );
}

#[test]
fn compaction_boundary_is_current_context_until_the_next_call() {
    let f = Fixture::new();
    let path = transcript(
        &f,
        &[
            call("before", 2000, "claude-opus-5-5", 58_000),
            boundary(3000, 15_000),
            // Preserved history may be re-appended after the boundary with
            // its original timestamp; it must not become current again.
            call("before", 2000, "claude-opus-5-5", 58_000),
        ],
    );
    let mut collector = ClaudeCollector::new();
    let usage = f.collect(&mut collector).agents[0].usage.clone();
    assert_eq!(usage.context_tokens, Some(15_000));
    assert_eq!(usage.context_observed_at_ms, Some(3000));
    assert!(usage.context_source.unwrap().contains("compact boundary"));
    assert_eq!(usage.context_capacity, Some(1_000_000));
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(call("after", 4000, "claude-opus-5-5", 20_000).as_bytes())
        .unwrap();
    let root = f.collect(&mut collector).agents[0].clone();
    assert_eq!(root.usage.context_tokens, Some(21_110));
    assert!(
        root.usage
            .context_source
            .unwrap()
            .contains("assistant call")
    );
    assert_eq!(root.usage.output_since_start, Some(10));
}

#[test]
fn synthetic_api_error_records_keep_real_model_and_context() {
    let f = Fixture::new();
    let error = format!(
        "{}\n",
        json!({"type":"assistant","timestamp":5000,"isApiErrorMessage":true,
                "message":{"id":"error-one","model":"<synthetic>","content":[{"type":"text","text":"ignored"}],
                "usage":{"input_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":0}}})
    );
    transcript(&f, &[call("real", 2000, "claude-fable-5-2", 40_000), error]);
    let root = f.collect(&mut ClaudeCollector::new()).agents[0].clone();
    assert_eq!(root.model.as_deref(), Some("claude-fable-5-2"));
    assert_eq!(root.usage.context_tokens, Some(41_110));
    assert_eq!(root.usage.input_tokens, Some(41_100));
}

#[test]
fn capacity_prefers_session_statusline_then_documented_table_never_below_context() {
    let f = Fixture::new();
    transcript(&f, &[call("one", 2000, "claude-opus-5-5", 50_000)]);
    let reading = |capacity| StatuslineReading {
        session_id: SESSION.into(),
        written_at_ms: now_ms(),
        context_capacity: capacity,
        windows: Vec::new(),
    };
    let collect = |readings: &[StatuslineReading]| {
        ClaudeCollector::new()
            .collect_with(
                &f.home,
                std::slice::from_ref(&f.process),
                readings,
                now_ms(),
            )
            .agents[0]
            .clone()
    };
    let measured = collect(&[reading(Some(200_000))]);
    assert_eq!(measured.usage.context_capacity, Some(200_000));
    assert!(
        measured
            .usage
            .context_capacity_source
            .unwrap()
            .contains("statusline")
    );
    let table = collect(&[reading(None)]);
    assert_eq!(table.usage.context_capacity, Some(1_000_000));
    transcript(
        &f,
        &[call("one", 2000, "claude-haiku-4-5-20251001", 250_000)],
    );
    let exceeded = collect(&[]);
    assert_eq!(exceeded.usage.context_tokens, Some(251_110));
    assert_eq!(exceeded.usage.context_capacity, None);
    assert_eq!(exceeded.usage.context_capacity_source, None);
    assert!(
        exceeded
            .notes
            .iter()
            .any(|n| n.contains("exceeds the window"))
    );
    transcript(&f, &[call("one", 2000, "synthetic-model", 5)]);
    assert_eq!(collect(&[]).usage.context_capacity, None);
}
