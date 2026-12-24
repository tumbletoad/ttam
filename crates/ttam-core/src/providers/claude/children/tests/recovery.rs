use super::*;
use crate::model::{ProviderResult, RowKind};
use crate::providers::claude::read::{CYCLE_BYTES, StartupBudget};
use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

#[test]
fn an_evicted_member_recovers_a_compaction_behind_a_burst() {
    // The member's context was observed, its stream evicted, and then a
    // compaction boundary followed by 96 KiB of attachments was written.
    // The carried context must not stay displayed as current.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("agent-child.jsonl");
    let mut collector = observed_then_evicted(&path, &assistant("first", 100));
    append(&path, &boundary(3000, 777));
    append(&path, &filler(3100, 96 * 1024));
    let mut out = ProviderResult::default();
    let data = collector.scan(
        &path,
        StreamKind::Transcript,
        2,
        &mut small_share(),
        &mut out,
    );
    assert!(data.history_omitted, "the recent sample skipped history");
    assert_eq!(data.usage.context_tokens, Some(777));
    assert!(data.usage.context_source.unwrap().contains("compact"));
    // Deferred recovery leaves context unknown, never the old value.
    let mut collector = observed_then_evicted(&path, &assistant("first", 100));
    append(&path, &boundary(3000, 777));
    append(&path, &filler(3100, 96 * 1024));
    collector.startup = history_budget(0);
    let deferred = collector.scan(
        &path,
        StreamKind::Transcript,
        2,
        &mut small_share(),
        &mut out,
    );
    assert_eq!(deferred.usage.context_tokens, None);
    collector.startup = StartupBudget::default();
    let recovered = collector.scan(
        &path,
        StreamKind::Transcript,
        3,
        &mut small_share(),
        &mut out,
    );
    assert_eq!(recovered.usage.context_tokens, Some(777));
}

#[test]
fn a_large_gap_starts_fresh_and_recovers_context_and_model() {
    // Observed with no assistant call yet, evicted, then a call and a
    // 96 KiB burst: more than one in-order read, so the stream starts
    // fresh and finds both behind its recent sample.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("agent-child.jsonl");
    let mut collector = observed_then_evicted(&path, &filler(1600, 60 * 1024));
    append(&path, &assistant("later", 300));
    append(&path, &filler(3100, 96 * 1024));
    let mut out = ProviderResult::default();
    let data = collector.scan(
        &path,
        StreamKind::Transcript,
        2,
        &mut small_share(),
        &mut out,
    );
    assert!(data.history_omitted);
    assert_eq!(data.usage.context_tokens, Some(380));
    assert_eq!(data.model.as_deref(), Some("synthetic-model"));
}

#[test]
fn an_evicted_transcript_that_fits_one_read_is_read_whole_without_searching() {
    // Observed without context or model, evicted, then a call is
    // appended. The whole file fits one in-order read, so the new stream
    // reads the call itself: no search at all.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("agent-child.jsonl");
    let mut collector = observed_then_evicted(&path, &filler(1600, 60 * 1024));
    append(&path, &assistant("later", 300));
    collector.startup = StartupBudget::default();
    let mut out = ProviderResult::default();
    let data = collector.scan(
        &path,
        StreamKind::Transcript,
        2,
        &mut small_share(),
        &mut out,
    );
    assert_eq!(data.usage.context_tokens, Some(380));
    assert_eq!(data.model.as_deref(), Some("synthetic-model"));
    assert_eq!(collector.startup.bytes_read(), 0, "nothing searched");
}

#[test]
fn consecutive_deferrals_never_show_the_old_context_or_model() {
    // A large gap whose recovery is deferred twice: context and model stay
    // unknown, never the previous observation's. The new history changes
    // the model, and recovery then shows the new one.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("agent-child.jsonl");
    let old_call = format!(
        "{}
",
        json!({"type":"assistant","sessionId":SESSION,"agentId":"child","timestamp":1800,"message":{"id":"old","model":"claude-opus-5-5",
                "content":[],"usage":{"input_tokens":1,"output_tokens":1}}})
    );
    let mut collector = observed_then_evicted(&path, &old_call);
    append(&path, &assistant("later", 300));
    append(&path, &filler(3100, 96 * 1024));
    let mut out = ProviderResult::default();
    for generation in [2, 3] {
        collector.startup = history_budget(0);
        let deferred = collector.scan(
            &path,
            StreamKind::Transcript,
            generation,
            &mut small_share(),
            &mut out,
        );
        assert_eq!(deferred.usage.context_tokens, None, "cycle {generation}");
        assert_eq!(deferred.model, None, "cycle {generation}");
    }
    collector.startup = StartupBudget::default();
    let recovered = collector.scan(
        &path,
        StreamKind::Transcript,
        4,
        &mut small_share(),
        &mut out,
    );
    assert_eq!(recovered.usage.context_tokens, Some(380));
    assert_eq!(recovered.model.as_deref(), Some("synthetic-model"));
}

#[test]
fn a_transcript_rewritten_while_evicted_is_read_fresh() {
    // The member was observed (context 101), its stream evicted, and the
    // file then truncated and rewritten in place. The old readings must
    // never come back, whatever the new length.
    let rewrites = [
        (
            "equal length",
            sized_call("bbbb", 200, 2001),
            Some(201),
            false,
        ),
        (
            "equal length, old mtime",
            sized_call("bbbb", 200, 2001),
            Some(201),
            true,
        ),
        (
            "longer",
            format!(
                "{}{}",
                sized_call("cccc", 300, 2002),
                sized_call("dddd", 400, 2003)
            ),
            Some(401),
            false,
        ),
        ("shorter", String::new(), None, false),
    ];
    for (case, body, context, keep_mtime) in rewrites {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("agent-child.jsonl");
        let mut collector = observed_then_evicted(&path, &sized_call("aaaa", 100, 2000));
        let observed = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, format!("{}{body}", header_line())).unwrap();
        if keep_mtime {
            // Same length and mtime: only the bytes before the resume
            // point show the rewrite.
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(observed)
                .unwrap();
        }
        let mut out = ProviderResult::default();
        let data = collector.scan(
            &path,
            StreamKind::Transcript,
            2,
            &mut Budget::default(),
            &mut out,
        );
        assert_eq!(data.usage.context_tokens, context, "{case}");
    }
}

#[test]
fn rechecking_identity_with_a_tiny_share_preserves_activity_and_new_output() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("child.jsonl");
    for remaining in [0, 1, 127, 128] {
        let mut reader = ClaudeCollector::new();
        let mut scan = |generation, remaining| {
            reader.scan(
                &path,
                StreamKind::Transcript,
                generation,
                &mut Budget {
                    remaining,
                    ..Budget::default()
                },
                &mut ProviderResult::default(),
            )
        };
        fs::write(&path, header_line() + &assistant("first", 100)).unwrap();
        let first = scan(1, CYCLE_BYTES);
        assert_eq!(first.usage.output_since_start, Some(0));
        append(&path, &assistant("second", 200));
        let small = scan(2, remaining);
        assert_eq!(small.agent_id.as_deref(), Some("child"));
        assert_eq!(small.model.as_deref(), Some("synthetic-model"));
        assert_eq!(small.usage.context_tokens, first.usage.context_tokens);
        assert_eq!(small.last_at, first.last_at);
        assert_eq!(scan(3, CYCLE_BYTES).usage.output_since_start, Some(10));
        append(&path, &assistant("third", 300));
        assert_eq!(scan(4, CYCLE_BYTES).usage.output_since_start, Some(20));
    }
}

fn nested_pair(f: &Fixture, workflow: bool) -> [PathBuf; 2] {
    let parent = if workflow {
        let journal = started("child") + &started("nested");
        f.unsummarized("run", &journal, &[("child", 1600, 1700)])
            .with_file_name("agent-child.jsonl")
    } else {
        f.native("child", None, 1600, false);
        f.native("nested", Some("child"), 1700, false);
        f.session.join("subagents/agent-child.jsonl")
    };
    let nested = parent.with_file_name("agent-nested.jsonl");
    if workflow {
        let header = json!({"type":"user","sessionId":SESSION,"agentId":"nested",
                                "parentAgentId":"child","timestamp":1700});
        fs::write(&nested, format!("{header}\n")).unwrap();
    }
    [parent, nested]
}

#[test]
fn nested_child_keeps_its_output_while_its_parent_is_unreadable() {
    for workflow in [false, true] {
        let f = Fixture::new();
        let [parent, nested] = nested_pair(&f, workflow);
        let mut reader = ClaudeCollector::new();
        let mut check = |expected| {
            let pass = f.collect(&mut reader);
            for id in ["child", "nested"] {
                let output = pass
                    .agents
                    .iter()
                    .find(|a| a.child_id.as_deref() == Some(id))
                    .map(|a| a.usage.output_since_start.unwrap());
                assert_eq!(output, expected, "{workflow} {id}");
            }
        };
        for (id, path) in [("child", &parent), ("nested", &nested)] {
            append(path, &of(id, &assistant("first", 100)));
        }
        check(Some(0));
        for (id, path) in [("child", &parent), ("nested", &nested)] {
            append(path, &of(id, &assistant("second", 200)));
        }
        check(Some(10));
        let parked = parent.with_extension("parked");
        fs::rename(&parent, &parked).unwrap();
        append(&nested, &of("nested", &assistant("third", 300)));
        check(None);
        check(None);
        fs::rename(&parked, &parent).unwrap();
        append(&parent, &assistant("third", 300));
        check(Some(20));
        for (id, path) in [("child", &parent), ("nested", &nested)] {
            append(path, &of(id, &assistant("fourth", 400)));
        }
        check(Some(30));
    }
}

#[test]
fn a_child_read_gap_survives_eviction_but_a_replaced_stream_loses_its_baseline() {
    for evict in [false, true] {
        let f = Fixture::new();
        let [parent, nested] = nested_pair(&f, false);
        let mut reader = ClaudeCollector::new();
        let first = f.collect(&mut reader);
        let ids: HashSet<_> = first
            .agents
            .iter()
            .filter(|a| a.child_id.is_some())
            .map(|a| a.id.clone())
            .collect();
        assert_eq!(ids.len(), 2);
        let output = |pass: ProviderResult| {
            pass.agents
                .iter()
                .find(|a| a.child_id.as_deref() == Some("nested"))
                .and_then(|a| a.usage.output_since_start)
        };
        append(&nested, &of("nested", &assistant("first", 100)));
        assert_eq!(output(f.collect(&mut reader)), Some(10));
        let parked = parent.with_extension("parked");
        fs::rename(&parent, &parked).unwrap();
        if evict {
            reader.streams.clear();
        } else {
            // Same row ID, but a new header and a shorter file during the gap.
            f.native("nested", Some("child"), 1800, false);
        }
        for _ in 0..2 {
            let gap = f.collect(&mut reader);
            assert_eq!(gap.agents.len(), 1);
            assert_eq!(gap.unread_rows, ids);
            if evict {
                reader.streams.clear();
            }
        }
        fs::rename(&parked, &parent).unwrap();
        assert_eq!(output(f.collect(&mut reader)), Some(0));
        append(&nested, &of("nested", &assistant("next", 200)));
        assert_eq!(output(f.collect(&mut reader)), Some(10));
    }
}

#[test]
fn interrupted_child_output_resumes_only_for_the_same_child_and_process() {
    for workflow in [false, true] {
        for change in ["none", "process", "header", "consumed bytes"] {
            let mut f = Fixture::new();
            let path = if workflow {
                f.workflow("running", &started("child"))
                    .with_file_name("agent-child.jsonl")
            } else {
                f.native("child", None, 1500, false);
                f.session.join("subagents/agent-child.jsonl")
            };
            let mut reader = ClaudeCollector::new();
            let mut output = |f: &Fixture| {
                f.collect(&mut reader)
                    .agents
                    .iter()
                    .find(|a| a.child_id.as_deref() == Some("child"))
                    .and_then(|a| a.usage.output_since_start)
            };
            append(&path, &assistant("first", 100));
            assert_eq!(output(&f), Some(0));
            append(&path, &assistant("second", 200));
            assert_eq!(output(&f), Some(10));
            append(&path, &assistant("third", 300));
            let parked = path.with_extension("parked");
            fs::rename(&path, &parked).unwrap();
            assert_eq!(output(&f), None);
            assert_eq!(output(&f), None);
            match change {
                "process" => f.process.key.started += 1,
                "header" => {
                    let stamp = if workflow { "1600" } else { "1500" };
                    let text = fs::read_to_string(&parked).unwrap();
                    fs::write(&parked, text.replacen(stamp, "1700", 1)).unwrap();
                }
                "consumed bytes" => {
                    let text = fs::read_to_string(&parked).unwrap();
                    let updated = text.replace("input_tokens\":200", "input_tokens\":201");
                    assert_ne!(text, updated);
                    fs::write(&parked, updated).unwrap();
                }
                _ => {}
            }
            fs::rename(&parked, &path).unwrap();
            let expected = if change == "none" { 20 } else { 0 };
            assert_eq!(output(&f), Some(expected), "workflow={workflow} {change}");
            assert_eq!(output(&f), Some(expected));
            append(&path, &assistant("fourth", 400));
            assert_eq!(output(&f), Some(expected + 10));
        }
    }
}

#[test]
fn a_rewrite_with_a_matching_tail_after_a_failed_read_rechecks_the_child_id() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("child.jsonl");
    let parked = tmp.path().join("parked");
    let before = header_line() + &filler(2200, 256);
    fs::write(&path, &before).unwrap();
    let mut reader = ClaudeCollector::new();
    let mut scan = |generation| {
        reader.scan(
            &path,
            StreamKind::Transcript,
            generation,
            &mut Budget::default(),
            &mut ProviderResult::default(),
        )
    };
    assert_eq!(scan(1).agent_id.as_deref(), Some("child"));
    fs::rename(&path, &parked).unwrap();
    assert_eq!(scan(2).first_at, None);
    // Same file, increased length, last 128 previously consumed bytes intact.
    fs::write(
        &parked,
        before.replace("child", "other") + &filler(2300, 128),
    )
    .unwrap();
    fs::rename(parked, &path).unwrap();
    assert_eq!(scan(3).agent_id.as_deref(), Some("other"));
}

#[test]
fn a_changed_original_record_is_checked_even_after_stream_eviction() {
    for evict in [false, true] {
        for (grew, first, next) in [
            (false, CYCLE_BYTES, CYCLE_BYTES),
            (false, CYCLE_BYTES, 0),
            (true, CYCLE_BYTES, CYCLE_BYTES),
            (true, CYCLE_BYTES, 0),
            (true, 1, CYCLE_BYTES),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("child.jsonl");
            let scan = |reader: &mut ClaudeCollector, generation, remaining| {
                reader.scan(
                    &path,
                    StreamKind::Transcript,
                    generation,
                    &mut Budget {
                        remaining,
                        ..Budget::default()
                    },
                    &mut ProviderResult::default(),
                )
            };
            let mut reader = ClaudeCollector::new();
            fs::write(&path, header_line()).unwrap();
            assert_eq!(
                scan(&mut reader, 1, first).agent_id.as_deref(),
                Some("child")
            );
            if evict {
                reader.streams.clear();
            }
            let observed = fs::metadata(&path).unwrap().modified().unwrap();
            let mut new = header_line().replace("child", "other");
            if grew {
                new.push_str(&filler(2300, 128));
            }
            fs::write(&path, new).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(observed)
                .unwrap();
            assert_eq!(
                scan(&mut reader, 2, next).agent_id.as_deref(),
                Some("other"),
                "evict={evict} grew={grew} first={first} next={next}"
            );
        }
    }
}

#[test]
fn a_deferred_header_recheck_cannot_restore_an_identity_from_before_a_rewrite() {
    for initially_valid in [false, true] {
        let f = Fixture::new();
        let journal = f.workflow("running", &started("child"));
        let path = journal.with_file_name("agent-child.jsonl");
        let header = |valid| {
            if valid {
                header_line()
            } else {
                header_line().replace("child", "other")
            }
        };
        let visible = |reader: &mut ClaudeCollector| {
            f.collect(reader)
                .agents
                .iter()
                .any(|a| a.kind == RowKind::WorkflowAgent)
        };
        let mut reader = ClaudeCollector::new();
        fs::write(&path, header(initially_valid)).unwrap();
        assert_eq!(visible(&mut reader), initially_valid);
        fs::write(&path, header(!initially_valid) + &filler(2300, 128)).unwrap();

        // The changed tail invalidates the first scan. No allowance
        // remains to learn the replacement identity on this pass.
        reader.startup.headers.remaining = 0;
        let data = reader.scan(
            &path,
            StreamKind::Transcript,
            2,
            &mut Budget::default(),
            &mut ProviderResult::default(),
        );
        assert!(data.first_at.is_none());
        let expected = visible(&mut ClaudeCollector::new());
        assert_ne!(expected, initially_valid);
        for _ in 0..2 {
            assert_eq!(visible(&mut reader), expected);
        }
    }
}
