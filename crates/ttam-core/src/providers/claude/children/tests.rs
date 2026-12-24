mod discovery;
mod recovery;
mod scheduling;

use super::super::{
    fixtures::*,
    hierarchy::{Candidate, parent_key},
    read::RECENT_BYTES,
    stream::MAX_LINE,
};
use super::*;
use crate::model::{
    Activity, Agent, Conversation, Prompt, Provider, ProviderResult, RowKind, VerdictStatus, now_ms,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

#[test]
fn child_rows_have_own_row_ids_the_root_conversation_and_stable_ids() {
    let f = Fixture::new();
    f.native("parent", None, 2000, false);
    f.native("nested", Some("parent"), 2100, false);
    f.workflow(
        "running",
        "{\"type\":\"started\",\"key\":\"one\",\"agentId\":\"child\"}\n",
    );
    let mut collector = ClaudeCollector::new();
    let first = f.collect(&mut collector);
    assert_eq!(first.agents.len(), 4, "{:#?}", first.verdicts);
    let root = first.agents.iter().find(|a| a.child_id.is_none()).unwrap();
    let by_child = |id: &str| {
        first
            .agents
            .iter()
            .find(|a| a.child_id.as_deref() == Some(id))
            .unwrap()
    };
    let (parent, nested, member) = (by_child("parent"), by_child("nested"), by_child("child"));
    let home_id = f.home.id(Provider::Claude);
    assert_eq!(root.kind, RowKind::Session);
    assert_eq!(
        root.conversation,
        Conversation::new(Provider::Claude, home_id.clone(), SESSION)
    );
    assert_eq!(parent.kind, RowKind::Subagent);
    assert_eq!(nested.kind, RowKind::Subagent);
    assert_eq!(member.kind, RowKind::WorkflowAgent);
    assert_eq!(parent.parent_id.as_deref(), Some(root.id.as_str()));
    assert_eq!(nested.parent_id.as_deref(), Some(parent.id.as_str()));
    assert_eq!(member.parent_id.as_deref(), Some(root.id.as_str()));
    let ids: HashSet<_> = first.agents.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(ids.len(), 4);
    for agent in &first.agents {
        // Children join through the root's conversation, not their own.
        assert_eq!(agent.conversation, root.conversation);
        assert_eq!(agent.home_id, home_id);
        assert_eq!(agent.owner, f.process.key);
        assert!(!agent.id.contains(&*f.home.path.to_string_lossy()));
    }
    let second = f.collect(&mut collector);
    let again: HashSet<_> = second.agents.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(again, ids, "row IDs are stable across collections");
    let schemas = crate::wire::schema_check::Schemas::load();
    for agent in &first.agents {
        let value = serde_json::to_value(agent).unwrap();
        schemas.assert_valid(crate::wire::schema_check::SNAPSHOT, Some("Agent"), &value);
        assert_eq!(value["owner"]["started"], "900");
    }
    for verdict in &first.verdicts {
        let value = serde_json::to_value(verdict).unwrap();
        schemas.assert_valid(crate::wire::schema_check::EXPLAIN, Some("Verdict"), &value);
    }
    // A restarted process is a new row, even for the same conversation.
    let mut restarted = f.process.clone();
    restarted.key.started += 1;
    let result = ClaudeCollector::new().collect(&f.home, &[restarted]);
    let root_again = result.agents.iter().find(|a| a.child_id.is_none()).unwrap();
    assert_eq!(root_again.conversation, root.conversation);
    assert_ne!(root_again.id, root.id);
}

#[test]
fn workflow_runs_that_reuse_agent_ids_keep_their_own_hierarchy() {
    let f = Fixture::new();
    let workflows = f.session.join("workflows");
    fs::create_dir_all(&workflows).unwrap();
    for run in ["run-one", "run-two"] {
        fs::write(
            workflows.join(format!("{run}.json")),
            json!({"runId":run,"status":"running","startTime":1500,"workflowProgress":[
                    {"agentId":"child","state":"running","startedAt":1600},
                    {"agentId":"nested","state":"running","startedAt":1700}]})
            .to_string(),
        )
        .unwrap();
        let members = f.session.join("subagents/workflows").join(run);
        fs::create_dir_all(&members).unwrap();
        // The nested member starts first in the journal: admission order
        // must not decide its parent.
        fs::write(
            members.join("journal.jsonl"),
            "{\"type\":\"started\",\"key\":\"b\",\"agentId\":\"nested\"}\n\
                 {\"type\":\"started\",\"key\":\"a\",\"agentId\":\"child\"}\n",
        )
        .unwrap();
        for (id, parent, at) in [("child", None, 1600), ("nested", Some("child"), 1700)] {
            fs::write(
                    members.join(format!("agent-{id}.jsonl")),
                    format!(
                        "{}\n",
                        json!({"type":"user","sessionId":SESSION,"agentId":id,"parentAgentId":parent,"timestamp":at})
                    ),
                )
                .unwrap();
        }
    }
    // A native subagent that names the repeated ID cannot guess a run.
    f.native("native", Some("child"), 1800, false);
    let result = f.collect(&mut ClaudeCollector::new());
    let members: Vec<_> = result
        .agents
        .iter()
        .filter(|a| a.kind == RowKind::WorkflowAgent)
        .collect();
    assert_eq!(members.len(), 4, "{:#?}", result.verdicts);
    let ids: HashSet<_> = members.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(ids.len(), 4);
    let root = result.agents.iter().find(|a| a.child_id.is_none()).unwrap();
    for run in ["run-one", "run-two"] {
        let member = |id: &str| {
            members
                .iter()
                .find(|a| a.id.ends_with(&format!(":{run}/{id}")))
                .unwrap_or_else(|| panic!("{run}/{id} missing"))
        };
        let (child, nested) = (member("child"), member("nested"));
        assert_eq!(child.parent_id.as_deref(), Some(root.id.as_str()));
        assert_eq!(
            nested.parent_id.as_deref(),
            Some(child.id.as_str()),
            "{run}"
        );
        assert_eq!(nested.child_id.as_deref(), Some("nested"));
    }
    assert!(
        result
            .agents
            .iter()
            .all(|a| a.child_id.as_deref() != Some("native"))
    );
    assert!(
        result
            .verdicts
            .iter()
            .any(|v| v.status == VerdictStatus::Rejected
                && v.details.iter().any(|d| d == "child native"))
    );
}

#[test]
fn a_native_subagent_may_name_a_member_of_exactly_one_run() {
    let candidate = |run: Option<&str>, id: &str| Candidate {
        subject: "synthetic",
        key: (run.map(str::to_owned), id.to_owned()),
        parent: None,
        started: 0,
        agent: None,
    };
    let one = [candidate(Some("run-one"), "child")];
    assert_eq!(
        parent_key(&one, &None, "child"),
        Some((Some("run-one".into()), "child".into()))
    );
    let two = [
        candidate(Some("run-one"), "child"),
        candidate(Some("run-two"), "child"),
    ];
    assert_eq!(parent_key(&two, &None, "child"), None);
    // A member never resolves into another run.
    assert_eq!(parent_key(&one, &Some("run-two".into()), "child"), None);
    let native = [
        candidate(None, "child"),
        candidate(Some("run-one"), "child"),
    ];
    assert_eq!(
        parent_key(&native, &Some("run-two".into()), "child"),
        Some((None, "child".into()))
    );
    assert_eq!(
        parent_key(&native, &Some("run-one".into()), "child"),
        Some((Some("run-one".into()), "child".into()))
    );
}

#[test]
fn native_completion_resumed_parent_and_actual_nested_hierarchy() {
    let mut f = Fixture::new();
    f.native("parent", None, 2000, false);
    fs::write(
        f.session.join("subagents/agent-parent.meta.json"),
        "{\"agentType\":\"synthetic\"}",
    )
    .unwrap();
    f.native("nested", Some("parent"), 2100, false);
    f.native("orphan", Some("missing"), 2100, false);
    f.native("finished", None, 2000, true);
    let mut collector = ClaudeCollector::new();
    let result = f.collect(&mut collector);
    assert_eq!(result.agents.len(), 3);
    let parent = result
        .agents
        .iter()
        .find(|a| a.id.ends_with(":parent"))
        .unwrap();
    let nested = result
        .agents
        .iter()
        .find(|a| a.id.ends_with(":nested"))
        .unwrap();
    assert_eq!(nested.parent_id.as_deref(), Some(parent.id.as_str()));
    f.native("parent", None, 2000, true);
    assert_eq!(f.collect(&mut collector).agents.len(), 1);
    f.native("parent", None, 2000, false);
    f.process.key.started += 1;
    f.process.started_at_ms = 3000;
    let result = f.collect(&mut collector);
    assert_eq!(result.agents.len(), 1);
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.message.contains("resumed-run liveness is unknown"))
    );
}

/// A session resumed at 3000 with an unfinished subagent of before, and the
/// rows of its subagents as a collector then shows them, long after 3000: each
/// one's ID, since when it runs, its last record and its state.
struct Resumed(Fixture);

impl Resumed {
    fn new(child: &str) -> Self {
        let mut f = Fixture::new();
        f.native(child, None, 2000, false);
        f.process.key.started += 1;
        f.process.started_at_ms = 3000;
        Self(f)
    }

    fn write(&self, child: &str, record: Value) {
        let transcript = self
            .0
            .session
            .join(format!("subagents/agent-{child}.jsonl"));
        append(&transcript, &format!("{record}\n"));
    }

    fn rows(&self) -> Vec<String> {
        self.rows_of(&mut ClaudeCollector::new())
    }

    fn rows_of(&self, collector: &mut ClaudeCollector) -> Vec<String> {
        let mut rows = Vec::new();
        for a in self.agents_of(collector) {
            // The row says so where its run did not begin in this process.
            let (id, since) = (a.child_id.as_ref().unwrap(), a.started_at_ms.unwrap());
            let sent_on = a.evidence.contains("a record of it since");
            assert_eq!(sent_on, since == 3000, "{}", a.evidence);
            let last = a.last_activity_ms.unwrap();
            rows.push(format!("{id} {since} {last} {:?}", a.activity));
        }
        rows.sort();
        rows
    }

    fn agents_of(&self, collector: &mut ClaudeCollector) -> Vec<Agent> {
        let processes = std::slice::from_ref(&self.0.process);
        let mut result = collector.collect_with(&self.0.home, processes, &[], RESUMED_NOW);
        result.agents.retain(|a| a.child_id.is_some());
        result.agents
    }
}

const RESUMED_NOW: u64 = 10_000_000;
/// A record's time that shows its subagent at work.
const LATELY: u64 = RESUMED_NOW - 60_000;

fn message(session: &str, child: &str, at: u64, len: usize) -> Value {
    json!({"type":"user","sessionId":session,"agentId":child,"message":{"content":"s".repeat(len)},"timestamp":at})
}

fn call(session: &str, child: &str, at: u64, tool: &str, len: usize) -> Value {
    json!({"type":"assistant","sessionId":session,"agentId":child,"timestamp":at,"message":{
        "id":format!("{tool} {at}"),"model":format!("model of {tool}"),
        "usage":{"input_tokens":7,"output_tokens":30},
        "content":[{"type":"text","text":"s".repeat(len)},{"type":"tool_use","name":tool}]}})
}

#[test]
fn a_subagent_that_a_resumed_session_sends_on_shows_again() {
    let mut s = Resumed::new("sent");
    s.0.native("left", None, 2000, false);
    assert!(s.rows().is_empty());
    s.write("sent", message(SESSION, "sent", 3500, 9));
    s.0.native("nested", Some("sent"), 3600, false);
    let nested = "nested 3600 3600 Unknown";
    assert_eq!(s.rows(), [nested, "sent 3000 3500 Unknown"]);
    s.write("sent", message(SESSION, "sent", LATELY, 9));
    let working = format!("sent 3000 {LATELY} Working");
    assert_eq!(s.rows(), [nested, &working]);
    // The record can be of the earlier process where the start is not exact.
    s.0.process.start_uncertainty_ms = RESUMED_NOW;
    assert!(s.rows().is_empty());
}

#[test]
fn only_its_own_records_say_anything_about_a_subagent() {
    for len in [9, RECENT_BYTES] {
        let s = Resumed::new("sent");
        let others = || {
            s.write("sent", call(SESSION, "other", LATELY, "Edit", len));
            s.write("sent", call("other", "sent", LATELY, "Edit", len));
            s.write("sent", json!({"timestamp":LATELY}));
        };
        others();
        let mut kept = ClaudeCollector::new();
        assert!(s.rows_of(&mut kept).is_empty() && s.rows().is_empty());
        s.write("sent", call(SESSION, "sent", 3500, "Read", 9));
        others();
        // A tool and the sum are of what was read, and not of what was only
        // searched for the newest record, model and context.
        let read = (Some("Read".to_owned()), Some(30));
        for (mut collector, read) in [
            (kept, read.clone()),
            (
                ClaudeCollector::new(),
                if len == 9 { read } else { (None, None) },
            ),
        ] {
            assert_eq!(s.rows_of(&mut collector), ["sent 3000 3500 Unknown"]);
            let agent = s.agents_of(&mut collector).remove(0);
            assert_eq!((agent.last_tool, agent.usage.output_tokens), read, "{len}");
            assert_eq!(agent.model.as_deref(), Some("model of Read"));
            assert_eq!(agent.usage.context_tokens, Some(37));
        }
    }
}

#[test]
fn a_transcript_reads_the_same_before_and_after_it_says_whose_it_is() {
    let call_without = |keys: &[&str]| {
        let mut record = call(SESSION, "sent", LATELY, "Edit", 9);
        for key in keys {
            record.as_object_mut().unwrap().remove(*key);
        }
        record
    };
    for (first, output) in [
        (call_without(&["sessionId", "agentId"]), 30),
        (call_without(&["timestamp"]), 60),
    ] {
        let s = Resumed::new("sent");
        let transcript = s.0.session.join("subagents/agent-sent.jsonl");
        fs::write(transcript, format!("{first}\n")).unwrap();
        let mut kept = ClaudeCollector::new();
        assert!(s.rows_of(&mut kept).is_empty());
        s.write("sent", message(SESSION, "sent", 2000, 9));
        assert!(s.rows_of(&mut kept).is_empty() && s.rows().is_empty());
        s.write("sent", call(SESSION, "sent", 3500, "Read", 9));
        for collector in [&mut kept, &mut ClaudeCollector::new()] {
            assert_eq!(s.rows_of(collector), ["sent 3000 3500 Unknown"]);
            let agent = s.agents_of(collector).remove(0);
            assert_eq!(agent.last_tool.as_deref(), Some("Read"));
            assert_eq!(agent.usage.output_tokens, Some(output));
        }
    }
}

#[test]
fn a_large_record_shows_that_a_subagent_was_sent_on() {
    let longest = MAX_LINE - message(SESSION, "sent", LATELY, 0).to_string().len();
    for len in [RECENT_BYTES / 2, 2 * RECENT_BYTES, longest] {
        let s = Resumed::new("sent");
        let mut kept = ClaudeCollector::new();
        assert!(s.rows_of(&mut kept).is_empty());
        for at in [3500, LATELY] {
            s.write("sent", message(SESSION, "sent", at, len));
            let activity = if at == LATELY { "Working" } else { "Unknown" };
            let sent = [format!("sent 3000 {at} {activity}")];
            assert_eq!(s.rows_of(&mut kept), sent, "{len}");
            assert_eq!(s.rows(), sent, "{len}");
        }
    }
    // The reader takes no longer line than that.
    let s = Resumed::new("sent");
    s.write("sent", message(SESSION, "sent", LATELY, longest + 1));
    assert!(s.rows().is_empty());
}

#[test]
fn records_written_again_after_a_compaction_do_not_hide_that_a_subagent_was_sent_on() {
    for len in [RECENT_BYTES / 8, 2 * RECENT_BYTES] {
        let s = Resumed::new("sent");
        let mut kept = ClaudeCollector::new();
        for (at, activity) in [(3500, "Unknown"), (LATELY, "Working")] {
            s.write("sent", json!({"type":"system","subtype":"compact_boundary",
                "sessionId":SESSION,"agentId":"sent","timestamp":at,"compactMetadata":{"postTokens":11}}));
            for old in 2200..2212 {
                s.write("sent", call(SESSION, "sent", old, "Read", len));
            }
            let sent = [format!("sent 3000 {at} {activity}")];
            assert_eq!(s.rows_of(&mut kept), sent, "{len}");
            assert_eq!(s.rows(), sent, "{len}");
        }
    }
}

#[test]
fn a_record_counts_once_all_of_it_is_written() {
    for len in [9, 2 * RECENT_BYTES] {
        let s = Resumed::new("sent");
        let transcript = s.0.session.join("subagents/agent-sent.jsonl");
        let line = format!("{}\n", message(SESSION, "sent", 3500, len));
        let mut kept = ClaudeCollector::new();
        for part in [&line[..5], &line[5..line.len() - 5]] {
            append(&transcript, part);
            assert!(s.rows_of(&mut kept).is_empty() && s.rows().is_empty());
        }
        append(&transcript, &line[line.len() - 5..]);
        assert_eq!(s.rows_of(&mut kept), ["sent 3000 3500 Unknown"], "{len}");
    }
}

#[test]
fn many_subagents_sent_on_with_large_records_all_show() {
    let s = Resumed::new("c0");
    let ids: Vec<String> = (0..22).map(|n| format!("c{n}")).collect();
    for id in &ids[1..] {
        s.0.native(id, None, 2000, false);
    }
    let mut kept = ClaudeCollector::new();
    for at in [3500, LATELY] {
        for id in &ids {
            s.write(id, message(SESSION, id, at, 900_000));
        }
        // One pass reads no more than its allowance.
        let shown = (0..4).map(|_| {
            let rows = s.rows_of(&mut kept);
            rows.iter()
                .filter(|row| row.contains(&format!(" 3000 {at} ")))
                .count()
        });
        let shown: Vec<usize> = shown.collect();
        assert!(shown[0] < 22 && shown[3] == 22, "{shown:?}");
    }
}

#[test]
fn a_long_history_of_many_subagents_hides_nothing_of_them_at_the_first_look() {
    let s = Resumed::new("c0");
    let ids: Vec<String> = (0..20).map(|n| format!("c{n}")).collect();
    for id in &ids {
        s.0.native(id, None, 2000, false);
        s.write(id, message(SESSION, id, 2100, 1024 * 1024));
        s.write(id, call(SESSION, id, LATELY, "Read", 9));
    }
    let agents = s.agents_of(&mut ClaudeCollector::new());
    assert_eq!(agents.len(), ids.len());
    for agent in agents {
        assert_eq!(agent.last_activity_ms, Some(LATELY));
        assert_eq!(agent.usage.context_tokens, Some(37));
    }
}

#[test]
fn a_record_counts_for_the_process_and_the_transcript_it_was_written_in() {
    let mut s = Resumed::new("sent");
    let mut kept = ClaudeCollector::new();
    s.write("sent", message(SESSION, "sent", 3600, 9));
    assert_eq!(s.rows_of(&mut kept), ["sent 3000 3600 Unknown"]);
    s.0.process.key.started += 1;
    s.0.process.started_at_ms = 4000;
    assert!(s.rows_of(&mut kept).is_empty());
    s.0.process.started_at_ms = 3000;
    assert_eq!(s.rows_of(&mut kept).len(), 1);
    s.0.native("sent", None, 2000, false);
    assert!(s.rows_of(&mut kept).is_empty());
}

#[test]
fn a_subagent_of_this_process_shows_its_newest_record_wherever_that_stands() {
    let s = Resumed::new("old");
    s.0.native("new", None, 4500, false);
    s.write("new", message(SESSION, "new", 4700, 2 * RECENT_BYTES));
    s.write("new", message(SESSION, "new", 2000, 9));
    assert_eq!(s.rows(), ["new 4500 4700 Unknown"]);
}

#[test]
fn a_subagent_older_than_the_one_it_names_as_its_parent_never_shows() {
    let s = Resumed::new("parent");
    s.0.native("child", Some("parent"), 1900, false);
    for id in ["parent", "child"] {
        s.write(id, message(SESSION, id, 3500, 9));
    }
    assert_eq!(s.rows(), ["parent 3000 3500 Unknown"]);
}

#[test]
fn an_unfinished_native_child_works_while_its_transcript_grows() {
    // Background subagents, as T3 Code starts them, keep `finished`
    // unset while they run and write their transcript as they work.
    let f = Fixture::new();
    let now = now_ms();
    f.native("busy", None, 2000, false);
    f.native("silent", None, 2000, false);
    let busy = f.session.join("subagents/agent-busy.jsonl");
    let mut transcript = fs::read_to_string(&busy).unwrap();
    transcript.push_str(&format!("{}
", json!({"type":"user","sessionId":SESSION,"agentId":"busy","timestamp":now,"message":{"content":"synthetic"}})));
    fs::write(&busy, transcript).unwrap();
    let result = f.collect(&mut ClaudeCollector::new());
    let activity = |id: &str| {
        result
            .agents
            .iter()
            .find(|a| a.child_id.as_deref() == Some(id))
            .map(|a| a.activity)
    };
    assert_eq!(activity("busy"), Some(Activity::Working));
    assert_eq!(activity("silent"), Some(Activity::Unknown));
}

#[test]
fn native_finished_parent_does_not_promote_nested_child() {
    let f = Fixture::new();
    f.native("parent", None, 2000, true);
    f.native("nested", Some("parent"), 2100, false);
    assert_eq!(f.collect(&mut ClaudeCollector::new()).agents.len(), 1);
}

#[test]
fn version_named_native_cli_uses_the_shared_classifier() {
    let mut f = Fixture::new();
    f.process.executable = PathBuf::from("/home/synthetic/.local/share/claude/versions/2.1.322");
    let result = f.collect(&mut ClaudeCollector::new());
    assert_eq!(result.agents.len(), 1);
    assert_eq!(result.agents[0].liveness, crate::model::Liveness::Confirmed);
}

#[test]
fn suspended_workflow_is_reported_without_inventing_working_children() {
    let mut f = Fixture::new();
    f.process.suspended = true;
    f.workflow(
        "running",
        "{\"type\":\"started\",\"key\":\"one\",\"agentId\":\"child\"}\n",
    );
    let result = f.collect(&mut ClaudeCollector::new());
    assert_eq!(result.agents.len(), 2);
    assert!(
        result
            .agents
            .iter()
            .all(|a| a.activity == Activity::Suspended)
    );
    assert_eq!(
        result
            .agents
            .iter()
            .filter(|a| a.liveness == crate::model::Liveness::Confirmed)
            .count(),
        1
    );
}

#[test]
fn workflow_exact_key_pair_and_terminal_summary_override() {
    let f = Fixture::new();
    let started = "{\"type\":\"started\",\"key\":\"one\",\"agentId\":\"child\"}\n";
    let mut collector = ClaudeCollector::new();
    f.workflow("running", started);
    assert_eq!(f.collect(&mut collector).agents.len(), 2);
    f.workflow("running", &format!("{started}{{\"type\":\"result\",\"key\":\"other\",\"agentId\":\"child\",\"result\":{{\"ignored\":true}}}}\n"));
    assert_eq!(f.collect(&mut collector).agents.len(), 2);
    f.workflow(
        "running",
        &format!("{started}{{\"type\":\"result\",\"key\":\"one\",\"agentId\":\"child\"}}\n"),
    );
    assert_eq!(f.collect(&mut collector).agents.len(), 1);
    for status in ["completed", "killed", "failed"] {
        f.workflow(status, started);
        assert_eq!(f.collect(&mut collector).agents.len(), 1);
    }
}

#[test]
fn workflow_progress_phase_items_do_not_hide_running_members() {
    let f = Fixture::new();
    f.workflow(
        "running",
        "{\"type\":\"launched\"}
{\"type\":\"started\",\"key\":\"v2:one\",\"agentId\":\"child\",\"label\":\"Synthetic member\"}
",
    );
    fs::write(
            f.session.join("workflows/run-one.json"),
            json!({"runId":"run-one","status":"running","startTime":1500,"defaultModel":"claude-haiku-5-5",
                "workflowProgress":[
                    {"type":"workflow_phase","index":0,"title":"Synthetic phase"},
                    {"type":"workflow_agent","index":1,"agentId":"child","state":"running","startedAt":1600,"model":"claude-opus-5-5"}
                ]})
            .to_string(),
        )
        .unwrap();
    let result = f.collect(&mut ClaudeCollector::new());
    assert_eq!(result.agents.len(), 2, "{:#?}", result.verdicts);
    let member = result
        .agents
        .iter()
        .find(|a| a.parent_id.is_some())
        .unwrap();
    assert_eq!(member.name, "Synthetic member");
    assert_eq!(member.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(member.usage.context_capacity, Some(1_000_000));
    assert!(
        result
            .verdicts
            .iter()
            .any(|v| v.subject == "workflow member" && v.status == VerdictStatus::Shown)
    );
}

#[test]
fn an_unchanged_summary_is_not_reread_and_a_rewrite_is() {
    let f = Fixture::new();
    let started = "{\"type\":\"started\",\"key\":\"one\",\"agentId\":\"child\"}
";
    let summary = f.session.join("workflows/run-one.json");
    // Same length and mtime: what was read is used without a read, so even
    // unreadable bytes are not parsed.
    let spoil = || {
        let before = fs::metadata(&summary).unwrap();
        fs::write(&summary, "x".repeat(before.len() as usize)).unwrap();
        let file = fs::File::options().write(true).open(&summary).unwrap();
        file.set_modified(before.modified().unwrap()).unwrap();
    };
    let mut collector = ClaudeCollector::new();
    f.workflow("completed", started);
    assert_eq!(f.collect(&mut collector).agents.len(), 1);
    assert!(matches!(
        collector.parsed.get(&summary),
        Some((_, Parsed::Terminal, _))
    ));
    spoil();
    let result = f.collect(&mut collector);
    assert_eq!(result.agents.len(), 1);
    assert!(
        result
            .verdicts
            .iter()
            .any(|v| v.subject == "workflow runs" && v.reason.starts_with("1 terminal"))
    );
    assert!(
        !result
            .verdicts
            .iter()
            .any(|v| v.reason.contains("invalid JSON"))
    );
    // A resumed run rewrites the summary and is read again.
    f.workflow("running", started);
    assert_eq!(f.collect(&mut collector).agents.len(), 2);
    assert!(matches!(
        collector.parsed.get(&summary),
        Some((_, Parsed::Summary(_), _))
    ));
    spoil();
    assert_eq!(f.collect(&mut collector).agents.len(), 2);
}

/// The second pass knows from the first that the child has finished.
#[test]
fn a_finished_child_is_told_as_history_in_every_pass() {
    let f = Fixture::new();
    f.native("done", None, 1500, true);
    let mut collector = ClaudeCollector::new();
    for _ in 0..2 {
        let result = f.collect(&mut collector);
        assert_eq!(result.agents.len(), 1);
        let told = "1 finished native child runs are history, not live agents";
        assert!(result.verdicts.iter().any(|v| v.reason == told));
    }
}

#[test]
fn a_file_among_the_workflow_runs_is_no_run() {
    let f = Fixture::new();
    let runs = f.session.join("subagents/workflows");
    fs::create_dir_all(&runs).unwrap();
    fs::write(runs.join("notes"), "synthetic").unwrap();
    let result = f.collect(&mut ClaudeCollector::new());
    let about_runs = result.verdicts.iter().filter(|v| v.subject.contains("run"));
    assert_eq!(about_runs.count(), 0, "{:?}", result.verdicts);
}

/// Without a look for the summary nothing says whether the run has ended.
#[cfg(unix)]
#[test]
fn a_run_whose_summary_cannot_be_looked_for_shows_no_member() {
    let f = Fixture::new();
    let journal = format!("{LAUNCHED}{}", started("child"));
    f.unsummarized("run-one", &journal, &[("child", 1600, 1700)]);
    let mut collector = ClaudeCollector::new();
    assert_eq!(f.collect(&mut collector).agents.len(), 2);
    // A file in the place of the directory of summaries.
    fs::write(f.session.join("workflows"), "synthetic").unwrap();
    let result = f.collect(&mut collector);
    assert_eq!(result.agents.len(), 1);
    let told = "whether this run has a summary could not be checked";
    assert!(result.verdicts.iter().any(|v| v.reason == told));
    // It keeps its turn before more changed files than a pass reads.
    fs::remove_file(f.session.join("workflows")).unwrap();
    f.workflow("running", &journal);
    for n in 0..2 * super::super::read::MAX_FILES {
        f.native(&format!("k{n:03}"), None, 1500, true);
    }
    assert_eq!(f.collect(&mut collector).agents.len(), 2);
}

#[test]
fn workflow_unknown_partial_and_old_incarnation_have_no_live_claims() {
    let mut f = Fixture::new();
    let mut collector = ClaudeCollector::new();
    let started = "{\"type\":\"started\",\"key\":\"one\",\"agentId\":\"child\"}\n";
    for journal in [
        format!("{started}{{\"type\":\"result\""),
        format!("{started}{{\"type\":\"unknown\"}}\n"),
        format!("{started}not-json\n"),
    ] {
        f.workflow("running", &journal);
        let result = f.collect(&mut collector);
        assert_eq!(result.agents.len(), 1);
        assert!(!result.diagnostics.is_empty());
    }
    f.workflow("running", started);
    f.process.started_at_ms = 3000;
    assert_eq!(f.collect(&mut collector).agents.len(), 1);
}

#[test]
fn a_workflow_agent_whose_label_shows_nothing_goes_by_its_id() {
    let f = Fixture::new();
    let started = started("child").replace("Synthetic child", " \u{200e}");
    let journal = format!("{LAUNCHED}{started}");
    f.unsummarized("wf_live-001", &journal, &[("child", 1600, now_ms())]);
    let agents = f.collect(&mut ClaudeCollector::new()).agents;
    assert_eq!(agents[1].name, "Workflow agent child", "{agents:?}");
}

#[test]
fn running_run_without_a_summary_shows_its_member_under_the_session() {
    // Observed on Claude Code 2.1.323: a running run has only a journal
    // (`launched`, `started`) and member files. The summary is written
    // when the run ends, so the summary rule alone never showed it.
    let f = Fixture::new();
    let now = now_ms();
    f.unsummarized(
        "wf_live-001",
        &format!("{LAUNCHED}{}", started("child")),
        &[("child", 1600, now)],
    );
    let result = f.collect(&mut ClaudeCollector::new());
    assert_eq!(result.agents.len(), 2, "{:#?}", result.verdicts);
    let root = result
        .agents
        .iter()
        .find(|a| a.parent_id.is_none())
        .unwrap();
    let member = result
        .agents
        .iter()
        .find(|a| a.parent_id.is_some())
        .unwrap();
    assert_eq!(member.kind, RowKind::WorkflowAgent);
    assert_eq!(member.parent_id.as_deref(), Some(root.id.as_str()));
    assert_eq!(member.conversation, root.conversation);
    assert_eq!(member.child_id.as_deref(), Some("child"));
    assert!(member.id.ends_with(":wf_live-001/child"), "{}", member.id);
    assert_eq!(member.name, "Synthetic child");
    assert_eq!(member.evidence, UNSUMMARIZED_EVIDENCE);
    assert_eq!(member.liveness, crate::model::Liveness::Reported);
    assert_eq!(member.prompt, Prompt::Seen);
    assert_eq!(member.activity, Activity::Working);
    assert_eq!(member.started_at_ms, Some(1600));
    // Model and context come from the member transcript, as for native
    // children.
    assert_eq!(member.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(member.usage.context_tokens, Some(1350));
    assert_eq!(member.usage.context_capacity, Some(1_000_000));
    assert_eq!(member.last_tool.as_deref(), Some("Read"));
    let shown = result
        .verdicts
        .iter()
        .find(|v| v.subject == "workflow member" && v.status == VerdictStatus::Shown)
        .unwrap();
    assert_eq!(shown.reason, UNSUMMARIZED_EVIDENCE);
    assert_eq!(shown.row_id.as_deref(), Some(member.id.as_str()));
    assert!(shown.details.iter().any(|d| d.contains("no summary yet")));
}

#[test]
fn unsummarized_run_stops_showing_when_it_completes_or_is_killed() {
    let f = Fixture::new();
    let now = now_ms();
    let open = format!("{LAUNCHED}{}{}", started("one"), started("two"));
    let journal = f.unsummarized(
        "wf_multi-001",
        &open,
        &[("one", 1600, now), ("two", 1700, now)],
    );
    let mut collector = ClaudeCollector::new();
    assert_eq!(f.collect(&mut collector).agents.len(), 3);
    // A member's result ends that member only.
    fs::write(&journal, format!("{open}{}", result("one"))).unwrap();
    let result_one = f.collect(&mut collector);
    assert_eq!(result_one.agents.len(), 2);
    assert!(
        result_one
            .agents
            .iter()
            .any(|a| a.child_id.as_deref() == Some("two"))
    );
    // All results but no summary yet (the instant before Claude Code
    // writes it, or between agents): no live members.
    fs::write(
        &journal,
        format!("{open}{}{}", result("one"), result("two")),
    )
    .unwrap();
    let settled = f.collect(&mut collector);
    assert_eq!(settled.agents.len(), 1);
    assert!(settled.verdicts.iter().any(|v| {
        v.subject == "workflow runs"
            && v.reason
                .starts_with("1 workflow runs without a summary have no started member")
    }));
    // A completed summary, and a killed one that leaves unmatched starts
    // and members in state `progress` (both observed), end the run.
    fs::write(&journal, &open).unwrap();
    let summaries = f.session.join("workflows");
    fs::create_dir_all(&summaries).unwrap();
    for status in ["completed", "killed", "failed"] {
        fs::write(
            summaries.join("wf_multi-001.json"),
            json!({"runId":"wf_multi-001","status":status,"startTime":1500,"workflowProgress":[
                    {"type":"workflow_agent","agentId":"one","state":"done"},
                    {"type":"workflow_agent","agentId":"two","state":"progress"}]})
            .to_string(),
        )
        .unwrap();
        let ended = f.collect(&mut collector);
        assert_eq!(ended.agents.len(), 1, "{status}");
        assert!(
            !ended
                .verdicts
                .iter()
                .any(|v| v.details.iter().any(|d| d.contains("no summary"))),
            "{status}"
        );
    }
}

#[test]
fn unsummarized_runs_of_an_earlier_incarnation_are_not_resurrected() {
    let mut f = Fixture::new();
    let now = now_ms();
    // A member that started before the live parent process (observed:
    // runs abandoned when an earlier process exited, never summarized).
    f.unsummarized(
        "wf_old-001",
        &format!("{LAUNCHED}{}", started("old")),
        &[("old", 500, 900)],
    );
    f.unsummarized(
        "wf_live-001",
        &format!("{LAUNCHED}{}", started("live")),
        &[("live", 1600, now)],
    );
    let mut collector = ClaudeCollector::new();
    let result = f.collect(&mut collector);
    assert_eq!(result.agents.len(), 2, "{:#?}", result.verdicts);
    assert!(
        result
            .agents
            .iter()
            .all(|a| a.child_id.as_deref() != Some("old"))
    );
    assert!(
        result
            .verdicts
            .iter()
            .any(|v| v.status == VerdictStatus::Rejected
                && v.subject == "workflow member"
                && v.reason.contains("earlier process incarnation")
                && v.details.iter().any(|d| d.contains("wf_old-001/old")))
    );
    // The session resumed in a new process: neither run comes back.
    f.process.key.started += 1;
    f.process.started_at_ms = 3000;
    let resumed = f.collect(&mut collector);
    assert_eq!(resumed.agents.len(), 1, "{:#?}", resumed.verdicts);
    // Journals last written before the live process started are history
    // and are not read at all: these bytes would be invalid.
    let journal = f
        .session
        .join("subagents/workflows/wf_old-001/journal.jsonl");
    fs::write(&journal, "not-json\n").unwrap();
    f.process.started_at_ms = now_ms() + 600_000;
    let skipped = f.collect(&mut collector);
    assert_eq!(skipped.agents.len(), 1);
    assert!(skipped.verdicts.iter().any(|v| {
        v.subject == "workflow runs"
            && v.status == VerdictStatus::Rejected
            && v.reason
                .starts_with("2 workflow runs without a summary were last written before")
    }));
    assert!(
        !skipped
            .diagnostics
            .iter()
            .any(|d| d.message.contains("journal JSON/schema is invalid"))
    );
}

#[test]
fn same_second_restart_never_adopts_the_previous_process_members() {
    // The previous process started children 100 and 50 ms before its
    // replacement was created, in the same wall-clock second. sysinfo
    // exposes only that second, which admitted them.
    let second = 1_794_000_000_000;
    let created = second + 900;
    let boot_s = 1_793_990_000;
    let windows = crate::platform::filetime_window_ms(
        crate::platform::FILETIME_UNIX_EPOCH + created * 10_000 + 5_000,
    )
    .unwrap();
    let linux =
        crate::platform::start_ticks_window_ms((created / 1_000 - boot_s) * 100 + 90, boot_s, 100)
            .unwrap();
    assert_eq!(windows.0, created);
    assert_eq!(linux.0, created);
    let now = now_ms();
    for (platform, (earliest, latest)) in [("windows", windows), ("linux", linux)] {
        let mut f = Fixture::new();
        f.process.started_at_ms = earliest;
        f.process.start_uncertainty_ms = latest - earliest;
        f.unsummarized(
            "wf_prev-001",
            &format!("{LAUNCHED}{}", started("prev")),
            &[("prev", second + 800, now)],
        );
        f.native("prev-native", None, second + 850, false);
        f.unsummarized(
            "wf_next-001",
            &format!("{LAUNCHED}{}", started("next")),
            &[("next", latest + 50, now)],
        );
        // Inside the interval that holds the creation instant: the same
        // millisecond on Windows, about a second on Linux.
        f.unsummarized(
            "wf_edge-001",
            &format!("{LAUNCHED}{}", started("edge")),
            &[("edge", earliest, now)],
        );
        let result = f.collect(&mut ClaudeCollector::new());
        let children: Vec<_> = result
            .agents
            .iter()
            .filter_map(|a| a.child_id.as_deref())
            .collect();
        assert_eq!(children, ["next"], "{platform}: {:#?}", result.verdicts);
        let verdict = |status: VerdictStatus, member: &str| {
            result
                .verdicts
                .iter()
                .any(|v| v.status == status && v.details.iter().any(|d| d.contains(member)))
        };
        assert!(
            verdict(VerdictStatus::Rejected, "wf_prev-001/prev"),
            "{platform}"
        );
        assert!(
            verdict(VerdictStatus::Unknown, "child prev-native"),
            "{platform}"
        );
        assert!(
            result
                .verdicts
                .iter()
                .any(|v| v.status == VerdictStatus::Unknown
                    && v.reason == START_UNCERTAIN
                    && v.details.iter().any(|d| d.contains("wf_edge-001/edge"))),
            "{platform}"
        );
    }
}

#[test]
fn running_run_past_the_directory_entry_limit_is_found_and_kept() {
    // More run directories than one cycle may list. The running run sorts
    // last (NTFS lists by name), so a listing cut at the same place every
    // cycle never reached it.
    let f = Fixture::new();
    let summaries = f.session.join("workflows");
    fs::create_dir_all(&summaries).unwrap();
    for n in 0..MAX_ENTRIES + 100 {
        let run = format!("wf_done-{n:04}");
        fs::create_dir_all(f.session.join("subagents/workflows").join(&run)).unwrap();
        fs::write(
            summaries.join(format!("{run}.json")),
            json!({"runId":run,"status":"completed","startTime":1500}).to_string(),
        )
        .unwrap();
    }
    f.unsummarized(
        "wf_zzz-live",
        &format!("{LAUNCHED}{}", started("live")),
        &[("live", 1600, now_ms())],
    );
    let shown = |result: &ProviderResult| {
        result
            .agents
            .iter()
            .any(|a| a.child_id.as_deref() == Some("live"))
    };
    let mut collector = ClaudeCollector::new();
    let first = f.collect(&mut collector);
    assert!(first.verdicts.iter().any(|v| v.subject == "workflow runs"
        && v.status == VerdictStatus::Unknown
        && v.reason.starts_with("workflow run discovery is partial")));
    // A one-shot snapshot says it is not a complete census.
    assert!(
        first
            .diagnostics
            .iter()
            .any(|d| d.message.starts_with("workflow run discovery is partial"))
    );
    let mut found = shown(&first);
    for _ in 0..2 {
        if found {
            break;
        }
        found = shown(&f.collect(&mut collector));
    }
    assert!(
        found,
        "the cursor reaches every run directory within a bounded number of cycles"
    );
    // Once found it is rechecked every cycle, whatever the window lists.
    for _ in 0..4 {
        let result = f.collect(&mut collector);
        assert!(shown(&result), "{:#?}", result.verdicts);
    }
    // Ending the run releases it.
    let journal = f
        .session
        .join("subagents/workflows/wf_zzz-live/journal.jsonl");
    fs::write(
        &journal,
        format!("{LAUNCHED}{}{}", started("live"), result("live")),
    )
    .unwrap();
    assert!(!shown(&f.collect(&mut collector)));
}

#[test]
fn a_deferred_context_search_does_not_hide_the_next_workflow_member() {
    let f = Fixture::new();
    let other = f.project.join("other.jsonl");
    fs::write(&other, filler(2100, 60 * 1024).repeat(2)).unwrap();
    let journal = f.workflow("running", &started("child"));
    let root = Root {
        process: f.process.clone(),
        registration: None,
        resumed: false,
        session: SESSION.into(),
        evidence: "synthetic".into(),
    };
    let mut expired = roomy_startup();
    expired.history.time = Duration::ZERO;
    for startup in [history_budget(8192), expired] {
        let mut collector = ClaudeCollector::new();
        collector.startup = startup;
        collector.generation = 1;
        let mut out = ProviderResult::default();
        collector.scan(
            &other,
            StreamKind::RootTranscript,
            1,
            &mut small_share(),
            &mut out,
        );
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.message.contains("bootstrap context search deferred"))
        );
        let run = WorkflowRun {
            run: "run-one".into(),
            dir: journal.parent().unwrap().into(),
            summary_path: f.session.join("workflows/run-one.json"),
            summary: None,
        };
        let member = collector.member(
            &f.home,
            &root,
            Member::open(
                &run,
                "child".into(),
                StartEvent {
                    label: None,
                    at: None,
                },
            )
            .unwrap(),
            &mut small_share(),
            &mut out,
        );
        assert!(member.is_some(), "{:?}", out.diagnostics);
    }
}

#[test]
fn deferred_workflow_member_header_is_a_coverage_diagnostic() {
    // Two 8.5 MiB original headers exceed the shared 16 MiB startup
    // allowance: one member waits for the next cycle, and the snapshot
    // says so instead of implying a complete census.
    let f = Fixture::new();
    let dir = f.session.join("subagents/workflows/wf_big-001");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("journal.jsonl"),
        format!("{LAUNCHED}{}{}", started("big1"), started("big2")),
    )
    .unwrap();
    for id in ["big1", "big2"] {
        huge_first_record(
            &dir.join(format!("agent-{id}.jsonl")),
            17 * 512 * 1024,
            id,
            2000,
        );
    }
    let mut collector = ClaudeCollector::new();
    let first = f.collect(&mut collector);
    let members = |r: &ProviderResult| {
        r.agents
            .iter()
            .filter(|a| a.kind == RowKind::WorkflowAgent)
            .count()
    };
    assert_eq!(members(&first), 1, "{:#?}", first.verdicts);
    for expected in [
        "child original-header probe deferred",
        "workflow member transcript identity is unverified; member omitted",
    ] {
        assert!(
            first
                .diagnostics
                .iter()
                .any(|d| d.message.starts_with(expected)),
            "{expected}: {:#?}",
            first.diagnostics
        );
    }
    assert_eq!(members(&f.collect(&mut collector)), 2);
}

#[test]
fn summaries_written_before_the_parent_started_are_history_without_a_read() {
    let mut f = Fixture::new();
    let started_line = "{\"type\":\"started\",\"key\":\"one\",\"agentId\":\"child\"}\n";
    f.workflow("running", started_line);
    fs::write(f.session.join("workflows/run-one.json"), "not-json").unwrap();
    f.process.started_at_ms = now_ms() + 600_000;
    let result = f.collect(&mut ClaudeCollector::new());
    assert_eq!(result.agents.len(), 1);
    assert!(result.verdicts.iter().any(|v| {
        v.subject == "workflow runs"
            && v.reason
                .starts_with("1 workflow summaries were last written before")
    }));
    assert!(
        !result
            .verdicts
            .iter()
            .any(|v| v.reason.contains("invalid JSON"))
    );
}

#[test]
fn quiet_or_suspended_unsummarized_members_do_not_claim_work() {
    let mut f = Fixture::new();
    // The newest member record is far older than 15 minutes.
    f.unsummarized(
        "wf_quiet-001",
        &format!("{LAUNCHED}{}", started("quiet")),
        &[("quiet", 1600, 1700)],
    );
    let result = f.collect(&mut ClaudeCollector::new());
    assert_eq!(result.agents.len(), 2);
    let member = result
        .agents
        .iter()
        .find(|a| a.parent_id.is_some())
        .unwrap();
    assert_eq!(member.activity, Activity::Unknown);
    assert!(member.notes.iter().any(|n| n.contains("paused")));
    f.process.suspended = true;
    let suspended = f.collect(&mut ClaudeCollector::new());
    assert!(
        suspended
            .agents
            .iter()
            .all(|a| a.activity == Activity::Suspended)
    );
}

#[test]
fn running_runs_are_not_starved_by_large_terminal_history() {
    // Observed: a session with 60+ finished summaries (each 7-70 KiB)
    // exhausted a one-shot read budget before any running run.
    let f = Fixture::new();
    let summaries = f.session.join("workflows");
    fs::create_dir_all(summaries.join("scripts")).unwrap();
    for n in 0..70 {
        let run = format!("wf_done-{n:03}");
        fs::write(
            summaries.join(format!("{run}.json")),
            json!({"runId":run,"script":"x".repeat(20 * 1024),"status":"completed",
                    "startTime":1500,"workflowProgress":[
                        {"type":"workflow_agent","agentId":"a","state":"done"}]})
            .to_string(),
        )
        .unwrap();
        let dir = f.session.join("subagents/workflows").join(&run);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("journal.jsonl"),
            format!("{LAUNCHED}{}{}", started("a"), result("a")),
        )
        .unwrap();
    }
    let now = now_ms();
    f.unsummarized(
        "wf_live-001",
        &format!("{LAUNCHED}{}", started("child")),
        &[("child", 1600, now)],
    );
    let mut collector = ClaudeCollector::new();
    let first = f.collect(&mut collector);
    let member = first
        .agents
        .iter()
        .find(|a| a.kind == RowKind::WorkflowAgent)
        .unwrap_or_else(|| panic!("{:#?}", first.verdicts));
    assert_eq!(member.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(member.usage.context_tokens, Some(1350));
    // Deferred history is one aggregate decision, not one per summary.
    assert!(
        !first
            .verdicts
            .iter()
            .any(|v| v.subject == "workflow run" && v.reason.contains("budget"))
    );
    assert_eq!(
        first
            .verdicts
            .iter()
            .filter(|v| v.subject == "workflow runs" && v.status == VerdictStatus::Unknown)
            .count(),
        1
    );
    // Later cycles read the rest once and then keep it as cached history.
    let mut last = first;
    for _ in 0..8 {
        last = f.collect(&mut collector);
        if !last.verdicts.iter().any(|v| v.reason.contains("not read")) {
            break;
        }
    }
    assert_eq!(last.agents.len(), 2);
    assert!(last.verdicts.iter().any(|v| {
        v.subject == "workflow runs"
            && v.reason
                .starts_with("70 terminal workflow runs are history")
    }));
    assert!(
        !last.verdicts.iter().any(|v| v.reason.contains("not read")),
        "{:#?}",
        last.verdicts
    );
}

#[test]
fn workflow_runs_show_only_the_running_member() {
    // Claude Code 2.1.323's layout: the running run has no summary yet;
    // finished and killed runs have one; a run may have all results and
    // no summary; an earlier incarnation's run was never summarized.
    let (mut collector, home, process, manifest) = replay_fixture("workflow-runs-2.1.323");
    let result = collector.collect_with(&home, std::slice::from_ref(&process), &[], now_ms());
    let root = result
        .agents
        .iter()
        .find(|a| a.parent_id.is_none())
        .unwrap_or_else(|| panic!("{:#?}", result.verdicts));
    let members: Vec<_> = result
        .agents
        .iter()
        .filter(|a| a.kind == RowKind::WorkflowAgent)
        .collect();
    let expected: Vec<&str> = manifest["expected"]["workflow_agent_rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        result.agents.len(),
        1 + expected.len(),
        "{:#?}",
        result.verdicts
    );
    for (member, segment) in members.iter().zip(&expected) {
        assert!(member.id.ends_with(&format!(":{segment}")), "{}", member.id);
        assert_eq!(member.parent_id.as_deref(), Some(root.id.as_str()));
        assert_eq!(member.evidence, UNSUMMARIZED_EVIDENCE);
        assert_eq!(member.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(member.usage.context_tokens, Some(1350));
        // The synthetic records are long past: activity is not claimed.
        assert_eq!(member.activity, Activity::Unknown);
    }
    let has = |subject: &str, status: VerdictStatus, text: &str| {
        result
            .verdicts
            .iter()
            .any(|v| v.subject == subject && v.status == status && v.reason.contains(text))
    };
    assert!(has(
        "workflow runs",
        VerdictStatus::Rejected,
        "2 terminal workflow runs"
    ));
    assert!(has(
        "workflow runs",
        VerdictStatus::Rejected,
        "1 workflow runs without a summary have no started member"
    ));
    assert!(has(
        "workflow member",
        VerdictStatus::Rejected,
        "earlier process incarnation"
    ));
    assert!(
        !result
            .verdicts
            .iter()
            .any(|v| v.status == VerdictStatus::Unknown && v.subject.starts_with("workflow"))
    );
}
