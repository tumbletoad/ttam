use super::*;
use crate::model::{ProviderResult, TurnFailure};
use serde_json::json;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::time::Duration;

#[test]
fn a_skip_never_exports_readings_taken_before_it_while_its_search_waits() {
    // A stream that was never evicted, for members and roots alike: its
    // observed context must not stay current across a skipped compaction
    // while the search behind the skip is deferred.
    for kind in [StreamKind::Transcript, StreamKind::RootTranscript] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("transcript.jsonl");
        fs::write(
            &path,
            format!("{}{}", header_line(), sized_call("aaaa", 100, 2000)),
        )
        .unwrap();
        let mut stream = Stream::new(kind);
        let mut out = ProviderResult::default();
        stream.update(&path, &mut Budget::default(), &mut out);
        assert_eq!(stream.data().usage.context_tokens, Some(101));
        append(&path, &boundary(3000, 777));
        append(&path, &filler(3100, 96 * 1024));
        stream.update_scoped(&path, &mut small_share(), &mut history_budget(0), &mut out);
        let pending = stream.data();
        assert!(pending.history_omitted);
        assert_eq!(pending.usage.context_tokens, None);
        assert_eq!(pending.model, None);
        stream.update_scoped(
            &path,
            &mut small_share(),
            &mut StartupBudget::default(),
            &mut out,
        );
        let recovered = stream.data();
        assert_eq!(recovered.usage.context_tokens, Some(777));
        assert_eq!(recovered.model.as_deref(), Some("synthetic-model"));
    }
}

#[test]
fn an_older_replayed_model_never_replaces_a_newer_observed_one() {
    // The model observed at 4000 is newer than a call replayed with its
    // old timestamp (2000) after a skipped compaction, whether the replay
    // keeps the call's ID or not. Whichever source supplies a reading,
    // the newest wins, for roots and members alike, and the effort comes
    // with its model.
    let with_effort = |line: String, effort: &str| {
        let mut value: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        value["effort"] = json!(effort);
        format!(
            "{value}
"
        )
    };
    for kind in [StreamKind::Transcript, StreamKind::RootTranscript] {
        for replayed_id in ["erly", "copy"] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("transcript.jsonl");
            fs::write(
                &path,
                format!(
                    "{}{}{}",
                    header_line(),
                    with_effort(call("erly", 2000, "older-model", 100), "low"),
                    with_effort(call("seen", 4000, "newer-model", 150), "high")
                ),
            )
            .unwrap();
            let mut stream = Stream::new(kind);
            let mut out = ProviderResult::default();
            stream.update(&path, &mut Budget::default(), &mut out);
            assert_eq!(stream.data().model.as_deref(), Some("newer-model"));
            append(&path, &boundary(5000, 777));
            append(&path, &filler(5100, 96 * 1024));
            append(
                &path,
                &with_effort(call(replayed_id, 2000, "older-model", 100), "low"),
            );
            skip(&mut stream, &path);
            let data = stream.data();
            assert!(data.history_omitted);
            assert_eq!(data.usage.context_tokens, Some(777), "{replayed_id}");
            assert_eq!(data.model.as_deref(), Some("newer-model"), "{replayed_id}");
            assert_eq!(data.effort.as_deref(), Some("high"), "{replayed_id}");
        }
    }
}

#[test]
fn an_unfinished_search_never_exports_the_model_it_found() {
    // The search behind a skip finds a replayed older model (1000) early,
    // then runs out of allowance before reaching the newest one (4000).
    // Nothing it found counts until it completes; then the newest wins.
    for kind in [StreamKind::Transcript, StreamKind::RootTranscript] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("transcript.jsonl");
        fs::write(
            &path,
            format!(
                "{}{}",
                header_line(),
                call("aaaa", 2000, "first-model", 100)
            ),
        )
        .unwrap();
        let mut stream = Stream::new(kind);
        let mut out = ProviderResult::default();
        stream.update(&path, &mut Budget::default(), &mut out);
        assert_eq!(stream.data().model.as_deref(), Some("first-model"));
        let mut burst = vec![call("newr", 4000, "newest-model", 300)];
        burst.extend((0..4).map(|i| filler(4100 + i, 60 * 1024)));
        burst.push(call("rply", 1000, "replayed-model", 50));
        burst.extend((0..2).map(|i| filler(4200 + i, 60 * 1024)));
        append(&path, &burst.concat());
        // Enough for the two chunks that reach the replayed call, not
        // for the newest one.
        let mut short = history_budget(160 * 1024);
        stream.update_scoped(&path, &mut small_share(), &mut short, &mut out);
        assert!(stream.bootstrap_from.is_some(), "the search was deferred");
        assert_eq!(short.history.remaining, 0);
        let pending = stream.data();
        assert_eq!(pending.model, None);
        assert_eq!(pending.effort, None);
        assert_eq!(pending.usage.context_tokens, None);
        skip(&mut stream, &path);
        let done = stream.data();
        assert_eq!(done.model.as_deref(), Some("newest-model"));
        assert_eq!(done.usage.context_tokens, Some(1410));
    }
}

#[test]
fn a_record_partly_read_before_a_skip_is_examined_before_marks_lift() {
    // A newer call was half written when the stream last read. It then
    // completed and just over 4 MiB followed, so the search's 4 MiB floor
    // falls inside that call, which is never examined. The context and
    // model taken before the skip must not come back.
    for kind in [StreamKind::Transcript, StreamKind::RootTranscript] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("transcript.jsonl");
        let prefix = format!(
            "{}{}",
            header_line(),
            call("aaaa", 2000, "first-model", 100)
        );
        let newer = format!(
            "{}\n",
            json!({"type":"assistant","sessionId":SESSION,"agentId":"child","timestamp":3000,"_pad":"x".repeat(2048),
                    "message":{"id":"bbbb","model":"second-model","content":[],
                    "usage":{"input_tokens":200,"output_tokens":1}}})
        );
        let half = newer.len() / 2;
        fs::write(&path, format!("{prefix}{}", &newer[..half])).unwrap();
        let mut stream = Stream::new(kind);
        let mut out = ProviderResult::default();
        stream.update(&path, &mut Budget::default(), &mut out);
        assert_eq!(stream.data().usage.context_tokens, Some(1210));
        // Lay out the rest so that the floor, 4 MiB before the end, falls
        // a quarter of the way into the call.
        let last = filler(9000, 60 * 1024);
        let size = filler(5000, 60 * 1024).len();
        let overhead = filler(5000, 0).len();
        let mut left = BOOTSTRAP_SEARCH_BYTES as usize + half / 2 - newer.len() - last.len();
        let mut middle = Vec::new();
        while left >= 2 * size {
            middle.push(filler(5000 + middle.len() as u64, 60 * 1024));
            left -= size;
        }
        let first = left / 2;
        middle.push(filler(5000 + middle.len() as u64, first - overhead));
        middle.push(filler(5000 + middle.len() as u64, left - first - overhead));
        append(
            &path,
            &format!("{}{}{last}", &newer[half..], middle.concat()),
        );
        let record_start = prefix.len() as u64;
        let floor = fs::metadata(&path).unwrap().len() - BOOTSTRAP_SEARCH_BYTES;
        assert!(
            record_start < floor && floor <= record_start + half as u64,
            "layout"
        );
        skip(&mut stream, &path);
        let data = stream.data();
        assert!(data.history_omitted);
        assert_eq!(data.usage.context_tokens, None);
        assert_eq!(data.model, None);
    }
}

#[test]
fn a_search_that_falls_short_never_exports_a_reading_older_than_a_marked_one() {
    // The recent sample holds only a call replayed with its old timestamp
    // (2000), and the search behind the skip ends 4 MiB back without
    // reaching where the skip began. The observed reading (4000) is
    // newer, but newer ones may hide in what was never read: context and
    // model are unknown rather than the replayed, older ones.
    for kind in [StreamKind::Transcript, StreamKind::RootTranscript] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("transcript.jsonl");
        fs::write(
            &path,
            format!(
                "{}{}{}",
                header_line(),
                filler(3000, 100 * 1024),
                call("seen", 4000, "newer-model", 100)
            ),
        )
        .unwrap();
        let mut stream = Stream::new(kind);
        let mut out = ProviderResult::default();
        stream.update(&path, &mut Budget::default(), &mut out);
        assert_eq!(stream.data().usage.context_tokens, Some(1210));
        let mut burst: Vec<String> = (0..72).map(|i| filler(5000 + i, 60 * 1024)).collect();
        burst.push(call("olde", 2000, "older-model", 200));
        append(&path, &burst.concat());
        skip(&mut stream, &path);
        let data = stream.data();
        assert!(data.history_omitted);
        assert_eq!(data.usage.context_tokens, None);
        assert_eq!(data.model, None);
    }
}

/// What a skip leaves unread can hold the next message, until the search
/// behind it has looked.
#[test]
fn an_error_is_the_newest_message_after_a_skip_only_if_nothing_came_after_it() {
    let failed = Some(TurnFailure::ServerError);
    let prompt = "{\"type\":\"user\",\"timestamp\":3050,\"message\":{\"content\":\"next\"}}\n";
    for (next, found) in [("", failed), (prompt, None)] {
        let f = Fixture::new();
        let path = transcript(&f, &[api_error(json!({"error":"server_error"}))]);
        let mut stream = Stream::new(StreamKind::RootTranscript);
        let mut failure = |mut startup| {
            let mut out = ProviderResult::default();
            stream.update_scoped(&path, &mut small_share(), &mut startup, &mut out);
            stream.data().failure.map(|failure| failure.kind)
        };
        assert_eq!(failure(roomy_startup()), failed);
        append(&path, next);
        append(&path, &filler(3100, 40 * 1024).repeat(3));
        assert_eq!(failure(history_budget(0)), None);
        assert_eq!(failure(roomy_startup()), found);
    }
}

#[test]
fn bootstrap_search_recovers_context_and_model_behind_a_large_recent_tail() {
    // The newest call is followed by more than the 48 KiB recent sample of
    // attachment records, as after a compaction with large attachments. The
    // file's order tells it from one of the same millisecond.
    for with_boundary in [false, true] {
        let f = Fixture::new();
        let mut records = vec![
            call("old", 2000, "claude-haiku-5-5", 1),
            call("newest", 2000, "claude-opus-5-5", 58_890),
        ];
        if with_boundary {
            records.push(boundary(3000, 15_000));
        }
        records.extend((0..4).map(|i| filler(3100 + i, 24 * 1024)));
        transcript(&f, &records);
        let mut collector = ClaudeCollector::new();
        let root = f.collect(&mut collector).agents[0].clone();
        assert_eq!(root.model.as_deref(), Some("claude-opus-5-5"));
        let (tokens, source) = if with_boundary {
            (
                15_000,
                "compact boundary postTokens before the recent sample",
            )
        } else {
            (60_000, "newest assistant call before the recent sample")
        };
        assert_eq!(root.usage.context_tokens, Some(tokens));
        assert!(
            root.usage
                .context_source
                .as_deref()
                .unwrap()
                .contains(source)
        );
        assert_eq!(root.usage.context_capacity, Some(1_000_000));
        assert!(
            root.usage
                .context_capacity_source
                .as_deref()
                .unwrap()
                .contains("model table")
        );
        // History is not replayed into totals or output deltas.
        assert_eq!(root.usage.input_tokens, None);
        assert_eq!(root.usage.output_since_start, Some(0));
        // The search ran once and is not repeated on the next poll.
        assert!(
            collector
                .streams
                .values()
                .all(|s| s.bootstrap_from.is_none())
        );
    }
}

#[test]
fn compaction_in_a_large_append_replaces_cached_context() {
    // Cached calls from before a large append must not suppress recovery
    // of a compaction boundary that the recent sample skipped.
    let f = Fixture::new();
    let path = transcript(&f, &[call("before", 1000, "claude-opus-5-5", 58_000)]);
    let mut collector = ClaudeCollector::new();
    let root = f.collect(&mut collector).agents[0].clone();
    assert_eq!(root.usage.context_tokens, Some(59_110));
    let mut appended = boundary(3000, 15_000);
    appended.extend((0..4).map(|i| filler(3100 + i, 24 * 1024)));
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(appended.as_bytes()).unwrap();
    let root = f.collect(&mut collector).agents[0].clone();
    assert_eq!(root.usage.context_tokens, Some(15_000));
    assert!(
        root.usage
            .context_source
            .unwrap()
            .contains("compact boundary")
    );
}

#[test]
fn re_appended_call_after_a_live_compaction_does_not_hide_the_boundary() {
    // The boundary arrives in a large append after a cached call, and the
    // recent sample holds that call again as re-appended history.
    let f = Fixture::new();
    let path = transcript(&f, &[call("before", 2000, "claude-opus-5-5", 58_000)]);
    let mut collector = ClaudeCollector::new();
    assert_eq!(
        f.collect(&mut collector).agents[0].usage.context_tokens,
        Some(59_110)
    );
    let mut tail = vec![boundary(3000, 15_000)];
    tail.extend((0..3).map(|i| filler(3100 + i, 24 * 1024)));
    tail.push(call("before", 2000, "claude-opus-5-5", 58_000));
    tail.push(filler(3200, 24 * 1024));
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(tail.concat().as_bytes()).unwrap();
    let root = f.collect(&mut collector).agents[0].clone();
    assert_eq!(root.usage.context_tokens, Some(15_000));
}

#[test]
fn bootstrap_search_reads_the_call_cut_by_the_recent_sample() {
    // The 48 KiB sample starts inside the newest call, or after it, at the
    // first look and after a jump. It must not fall back to an older call's
    // context, also where the call writes a large file.
    for (size, fillers) in [(20 * 1024, 2), (200 * 1024, 0), (200 * 1024, 3)] {
        for first_look in [true, false] {
            let f = Fixture::new();
            let old = call("old", 1000, "claude-haiku-5-5", 1);
            let path = transcript(&f, &[filler(500, 40 * 1024), old]);
            let mut stream = Stream::new(StreamKind::RootTranscript);
            if !first_look {
                let out = &mut ProviderResult::default();
                stream.update(&path, &mut Budget::default(), out);
                assert_eq!(stream.data().usage.context_tokens, Some(1111));
            }
            let newest = json!({"type":"assistant","sessionId":SESSION,"agentId":"child","timestamp":2000,"_pad":"x".repeat(size),
                "message":{"id":"newest","model":"claude-opus-5-5","content":[],
                "usage":{"input_tokens":58_890,"cache_read_input_tokens":1000,"cache_creation_input_tokens":100,"output_tokens":10}}});
            append(&path, &filler(1500, 40 * 1024));
            append(&path, &format!("{newest}\n"));
            for i in 0..fillers {
                append(&path, &filler(3000 + i, 20 * 1024));
            }
            skip(&mut stream, &path);
            let data = stream.data();
            assert!(data.history_omitted);
            assert_eq!(data.usage.context_tokens, Some(60_000));
            assert_eq!(data.model.as_deref(), Some("claude-opus-5-5"));
        }
    }
}

#[test]
fn a_replayed_call_in_a_cold_sample_does_not_hide_compaction() {
    let f = Fixture::new();
    let replay = call("old", 2000, "synthetic-model", 58_000);
    let mut records = vec![replay.clone(), boundary(3000, 15_000)];
    records.extend((0..6).map(|i| filler(2100 + i, 24 * 1024)));
    records.push(replay);
    let path = transcript(&f, &records);
    let mut collector = ClaudeCollector::new();
    let first = f.collect(&mut collector);
    let usage = &first.agents[0].usage;
    assert_eq!(usage.context_tokens, Some(15_000));
    assert_eq!(usage.context_observed_at_ms, Some(3000));
    assert_eq!(usage.output_since_start, Some(0));
    assert_eq!(usage.output_tokens, Some(10));

    append(&path, &call("new", 4000, "synthetic-model", 16_000));
    let second = f.collect(&mut collector);
    let usage = &second.agents[0].usage;
    assert_eq!(usage.context_tokens, Some(17_110));
    assert_eq!(usage.output_since_start, Some(10));
    assert_eq!(usage.output_tokens, Some(20));
}

#[test]
fn a_complete_sample_checks_for_replay_after_the_last_history_byte() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("transcript.jsonl");
    let filler = filler(2100, 40 * 1024).repeat(3);
    let call = sized_call("last", 200, 3000);
    // Another stream took the last decoder byte in this pass.
    let mut startup = history_budget(0);
    let mut out = ProviderResult::default();
    for (marker, expected) in [(String::new(), 201), (boundary(4000, 20), 20)] {
        fs::write(&path, format!("{call}{marker}{filler}{call}")).unwrap();
        let mut stream = Stream::new(StreamKind::RootTranscript);
        stream.update_scoped(&path, &mut small_share(), &mut startup, &mut out);
        assert!(stream.data().history_omitted);
        assert_eq!(stream.data().usage.context_tokens, Some(expected));
    }
}

#[test]
fn a_deferred_cold_search_withholds_replayed_context_until_the_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("transcript.jsonl");
    let replay = sized_call("old", 100, 2000);
    let mut data = vec![header_line(), replay.clone(), boundary(3000, 20)];
    data.extend((0..5).map(|i| filler(2100 + i, 32 * 1024)));
    data.push(replay);
    fs::write(&path, data.concat()).unwrap();

    for kind in [StreamKind::Transcript, StreamKind::RootTranscript] {
        let mut stream = Stream::new(kind);
        let mut out = ProviderResult::default();
        let mut expired = roomy_startup();
        expired.history.time = Duration::ZERO;
        stream.update_scoped(&path, &mut small_share(), &mut expired, &mut out);
        assert_eq!(stream.data().usage.context_tokens, None);
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.message.contains("deferred"))
        );

        stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
        assert_eq!(stream.data().usage.context_tokens, Some(20));
        let mut again = roomy_startup();
        stream.update_scoped(&path, &mut small_share(), &mut again, &mut out);
        assert_eq!(again.bytes_read(), 0);
        assert_eq!(stream.data().usage.context_tokens, Some(20));
    }
}

#[test]
fn a_replay_check_reads_the_first_skipped_record_but_not_earlier_history() {
    use std::io::{self, Cursor};

    struct Log {
        bytes: Cursor<Vec<u8>>,
        first_allowed: u64,
    }
    impl Seek for Log {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.bytes.seek(pos)
        }
    }
    impl Read for Log {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            assert!(self.bytes.position() >= self.first_allowed);
            self.bytes.read(buf)
        }
    }

    let prior = filler(1000, 40 * 1024);
    let skipped = boundary(3000, 20) + &filler(1500, 24 * 1024).repeat(4);
    let start = prior.len() as u64;
    let before = start + skipped.len() as u64;
    let mut file = Log {
        first_allowed: start - 1, // The separating newline.
        bytes: Cursor::new((prior + &skipped).into_bytes()),
    };
    let mut stream = Stream::new(StreamKind::RootTranscript);
    let mut out = ProviderResult::default();
    stream.skip_history(start, before);
    stream.record(sized_call("old", 100, 2000).as_bytes(), true, &mut out);
    let complete = history_budget(0)
        .history
        .spend(|budget| stream.bootstrap_search(&mut file, before, budget, &mut out));
    assert!(complete);
    assert_eq!(stream.current_context().unwrap().tokens, 20);
}

#[test]
fn another_burst_does_not_move_the_start_of_an_unchecked_gap() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("transcript.jsonl");
    let mut stream = Stream::new(StreamKind::RootTranscript);
    let mut out = ProviderResult::default();
    let prior = filler(1000, 40 * 1024).repeat(16);
    fs::write(&path, prior).unwrap();
    stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);

    append(&path, &boundary(5000, 20));
    append(&path, &filler(1500, 40 * 1024).repeat(3));
    append(&path, &sized_call("one", 100, 2000));
    let mut expired = roomy_startup();
    expired.history.time = Duration::ZERO;
    stream.update_scoped(&path, &mut small_share(), &mut expired, &mut out);
    assert_eq!(stream.data().usage.context_tokens, None);

    append(&path, &filler(2200, 40 * 1024).repeat(3));
    append(&path, &sized_call("two", 200, 3000));
    let mut retry = history_budget(0);
    stream.update_scoped(&path, &mut small_share(), &mut retry, &mut out);
    assert_eq!(stream.data().usage.context_tokens, Some(20));
}

#[test]
fn a_partial_final_write_does_not_hide_the_last_complete_reading() {
    let f = Fixture::new();
    let replay = sized_call("old1", 100, 2000);
    let mut unrelated: serde_json::Value = serde_json::from_str(&boundary(5000, 900)).unwrap();
    unrelated["isSidechain"] = json!(true);
    let records = [
        replay.clone(),
        boundary(3000, 20),
        format!("{unrelated}\n"),
        filler(2200, 40 * 1024),
        filler(2300, 40 * 1024),
        replay,
        "{".to_owned(),
    ];
    let path = transcript(&f, &records);
    let mut collector = ClaudeCollector::new();
    assert_eq!(
        f.collect(&mut collector).agents[0].usage.context_tokens,
        Some(20)
    );
    append(&path, &sized_call("new1", 200, 4000)[1..]);
    assert_eq!(
        f.collect(&mut collector).agents[0].usage.context_tokens,
        Some(201)
    );
}

/// A burst can end in half a call. The one before it counts until the rest is
/// there, once the search has looked at all in between.
#[test]
fn a_burst_that_ends_in_half_a_call_keeps_the_context_until_the_rest() {
    let f = Fixture::new();
    let path = transcript(&f, &[sized_call("old1", 100, 2000)]);
    let mut stream = Stream::new(StreamKind::RootTranscript);
    let mut context = |history| {
        let mut out = ProviderResult::default();
        let mut startup = history_budget(history);
        stream.update_scoped(&path, &mut small_share(), &mut startup, &mut out);
        stream.data().usage.context_tokens
    };
    assert_eq!(context(1 << 20), Some(101));
    let mut long: serde_json::Value = serde_json::from_str(&sized_call("new1", 200, 4000)).unwrap();
    long["message"]["content"] = json!([{"type":"text","text":"x".repeat(92_000)}]);
    let long = format!("{long}\n");
    let (written, rest) = long.split_at(long.len() - 20);
    append(&path, &(filler(3000, 40 * 1024) + written));
    assert_eq!(context(0), None);
    assert_eq!(context(1 << 20), Some(101));
    append(&path, rest);
    append(
        &path,
        "{\"type\":\"user\",\"message\":{\"content\":\"next\"}}\n",
    );
    assert_eq!(context(0), None);
    assert_eq!(context(1 << 20), Some(201));
}

#[test]
fn a_sidechain_record_in_skipped_history_is_no_time_of_its_session() {
    for skipped in [boundary(9_940_000, 991), sized_call("side", 990, 9_940_000)] {
        let f = Fixture::new();
        let mut sidechain: serde_json::Value = serde_json::from_str(&skipped).unwrap();
        sidechain["isSidechain"] = json!(true);
        let records = [
            format!("{sidechain}\n"),
            filler(2200, 40 * 1024),
            filler(2300, 40 * 1024),
            sized_call("old1", 100, 2000),
        ];
        let path = transcript(&f, &records);
        let mut collector = ClaudeCollector::new();
        for _ in 0..2 {
            let root = f.collect(&mut collector).agents[0].clone();
            assert_eq!(root.last_activity_ms, Some(2300));
        }
        append(&path, &sized_call("own1", 111, 3000));
        let root = f.collect(&mut collector).agents[0].clone();
        assert_eq!(root.last_activity_ms, Some(3000));
        assert_eq!(root.usage.context_tokens, Some(112));
        assert_eq!(root.usage.output_since_start, Some(1));
    }
}

#[test]
fn bootstrap_search_prefers_a_boundary_over_re_appended_history() {
    // Preserved history re-appended after the boundary keeps its old
    // timestamp; the physically last call is not the current context.
    let f = Fixture::new();
    let mut records = vec![
        call("before", 2000, "claude-opus-5-5", 58_000),
        boundary(3000, 15_000),
        call("before", 2000, "claude-opus-5-5", 58_000),
    ];
    records.extend((0..4).map(|i| filler(3100 + i, 24 * 1024)));
    transcript(&f, &records);
    let root = f.collect(&mut ClaudeCollector::new()).agents[0].clone();
    assert_eq!(root.usage.context_tokens, Some(15_000));
}

#[test]
fn bootstrap_search_skips_oversized_records() {
    let f = Fixture::new();
    let mut records = vec![call("newest", 2000, "claude-haiku-5-5", 9_000)];
    records.push(filler(2500, MAX_LINE));
    records.extend((0..3).map(|i| filler(3000 + i, 24 * 1024)));
    transcript(&f, &records);
    let root = f.collect(&mut ClaudeCollector::new()).agents[0].clone();
    assert_eq!(root.usage.context_tokens, Some(10_110));
    assert_eq!(root.model.as_deref(), Some("claude-haiku-5-5"));
}

#[test]
fn bootstrap_search_charges_a_short_read_and_retries_it() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("synthetic.jsonl");
    let record = call("latest", 2000, "synthetic-model", 9_000);
    let mut stream = Stream::new(StreamKind::RootTranscript);
    let mut out = ProviderResult::default();
    let mut search = |startup: &mut StartupBudget| {
        let mut file = File::open(&path).unwrap();
        startup.history.spend(|budget| {
            stream.bootstrap_search(&mut file, record.len() as u64, budget, &mut out)
        })
    };

    // The size came from metadata before the file shrank by one byte.
    fs::write(&path, &record[..record.len() - 1]).unwrap();
    let mut startup = history_budget(record.len());
    assert!(!search(&mut startup));
    assert!(startup.history.remaining <= 1);
    assert_eq!(startup.headers.remaining, STARTUP_BYTES);

    fs::write(&path, &record).unwrap();
    assert!(search(&mut roomy_startup()));
    assert_eq!(stream.data().usage.context_tokens, Some(10_110));
}

#[test]
fn bootstrap_search_is_bounded_deferred_by_the_startup_budget_and_retried() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("synthetic.jsonl");
    let mut records = vec![call("far", 1000, "claude-opus-5-5", 5)];
    records.extend((0..180).map(|i| filler(2000 + i, 24 * 1024)));
    fs::write(&path, records.concat()).unwrap();
    let stream_budget = || Budget {
        remaining: STREAM_READ_BYTES,
        ..Budget::default()
    };
    // Expired deadline: deferred, nothing read, retried next cycle.
    let mut stream = Stream::new(StreamKind::RootTranscript);
    let mut out = ProviderResult::default();
    let mut expired = roomy_startup();
    expired.history.time = Duration::ZERO;
    stream.update_scoped(&path, &mut stream_budget(), &mut expired, &mut out);
    assert_eq!(expired.bytes_read(), 0);
    assert!(stream.bootstrap_from.is_some());
    assert!(
        out.diagnostics
            .iter()
            .any(|d| d.message.contains("deferred"))
    );
    // Next cycle: searches at most 4 MiB; the far call stays unknown.
    let mut startup = roomy_startup();
    stream.update_scoped(&path, &mut stream_budget(), &mut startup, &mut out);
    let read = startup.bytes_read();
    assert!(read as u64 <= BOOTSTRAP_SEARCH_BYTES, "{read}");
    assert!(read > 4 * 1024 * 1024 - BOOTSTRAP_CHUNK, "{read}");
    assert_eq!(stream.bootstrap_from, None);
    assert_eq!(stream.data().usage.context_tokens, None);
    assert!(
        out.diagnostics
            .iter()
            .any(|d| d.message.contains("bounded 4 MiB bootstrap search"))
    );
    // Unchanged file: no further startup reads.
    let mut again = roomy_startup();
    stream.update_scoped(&path, &mut stream_budget(), &mut again, &mut out);
    assert_eq!(again.bytes_read(), 0);
}

/// The first read takes the end of the file, and the search behind it finds
/// the tool on its way to the last compaction. A call from before that, or one
/// that the compaction wrote again, is not known to be the latest. However the
/// file grew, no other tool shows as the latest.
#[test]
fn the_latest_tool_is_found_behind_the_sample_or_is_missing() {
    let reply = call("reply", 4000, "synthetic", 9);
    let compaction = boundary(3500, 9_000);
    let copy = tool_call("a", 3100, "Read");
    let copied = compaction.clone() + &copy;
    let long = filler(3600, 70_000);
    let before = copy.clone() + &tool_call("b", 3200, "Bash");
    for (after, latest, found) in [
        (long.clone(), "Bash", true),
        (filler(3600, 3000).repeat(30), "Bash", true),
        (long.clone() + &reply, "Bash", true),
        (
            compaction.clone() + &tool_call("c", 3550, "Grep") + &long,
            "Grep",
            true,
        ),
        (long.clone() + &compaction + &reply, "Bash", false),
        (compaction.clone() + &long + &reply, "Bash", false),
        (compaction.clone() + &long + &copy, "Bash", false),
        (
            boundary(3300, 9_000) + &copy + &compaction + &long,
            "Bash",
            false,
        ),
        (copied.clone() + &long, "Bash", false),
        (copied.clone() + &long + &reply, "Bash", false),
        (
            compaction.clone() + &filler(3600, 40_000) + &copy + &filler(3600, 40_000),
            "Bash",
            false,
        ),
        (long.clone() + &copied + &reply, "Bash", false),
    ] {
        let file = before.clone() + &after;
        let ends = file.match_indices('\n').map(|(end, _)| end + 1);
        // The last of these is the whole file at once.
        let splits = ends.flat_map(|end| [end.saturating_sub(65), end]);
        // The search can lack the time for its turn at the first scan.
        for (split, in_time) in splits.flat_map(|split| [(split, false), (split, true)]) {
            let f = Fixture::new();
            let path = transcript(&f, &[file[..split].to_owned()]);
            let mut stream = Stream::new(StreamKind::RootTranscript);
            let mut noted = false;
            let mut tool = |in_time: bool| {
                let mut out = ProviderResult::default();
                let mut startup = roomy_startup();
                if !in_time {
                    startup.history.time = Duration::ZERO;
                }
                stream.update_scoped(&path, &mut small_share(), &mut startup, &mut out);
                noted |= out
                    .diagnostics
                    .iter()
                    .any(|note| note.message == TOOL_MISSING);
                let tool = stream.data().last_tool;
                let place = format!("{tool:?} at {split} of {}", file.len());
                (tool, noted, place)
            };
            let (first, _, place) = tool(in_time);
            if split == file.len() {
                assert!(
                    first.is_none() || first.as_deref() == Some(latest),
                    "{place}"
                );
            }
            append(&path, &file[split..]);
            for _ in 0..2 {
                let (shown, noted, place) = tool(true);
                assert!(shown.is_some() || noted, "{place}");
                assert!(
                    shown.is_none() || shown.as_deref() == Some(latest),
                    "{place}"
                );
                assert!(split < file.len() || shown.is_some() == found, "{place}");
            }
            append(&path, &tool_call("d", 4100, "Edit"));
            assert_eq!(tool(true).0.as_deref(), Some("Edit"), "{place}");
        }
    }
}

/// Where only the tool is missing, no history is read for it.
#[test]
fn a_missing_tool_costs_no_reading() {
    let f = Fixture::new();
    let path = transcript(
        &f,
        &[
            tool_call("a", 3200, "Bash"),
            filler(3250, 180_000),
            boundary(3300, 9_000),
            call("reply", 3500, "synthetic", 9),
        ],
    );
    let mut stream = Stream::new(StreamKind::RootTranscript);
    let mut startup = roomy_startup();
    let mut out = ProviderResult::default();
    stream.update_scoped(&path, &mut small_share(), &mut startup, &mut out);
    assert_eq!(startup.bytes_read(), 0);
    assert_eq!(stream.data().last_tool, None);
    assert_eq!(stream.data().usage.context_tokens, Some(1119));
    let notes: Vec<_> = out
        .diagnostics
        .iter()
        .map(|note| &note.message[..])
        .collect();
    assert_eq!(notes, [TOOL_MISSING]);
}

/// What later scans leave out can have a later call. Where it has none, or one
/// that a compaction wrote again, the tool known before is still the latest.
#[test]
fn a_burst_hides_no_newer_tool() {
    let copy = tool_call("a", 3100, "Read");
    let known = copy.clone() + &tool_call("b", 3200, "Bash") + &boundary(3300, 9_000);
    let long = filler(3500, 4000).repeat(50);
    for (between, latest) in [
        (tool_call("c", 3400, "Grep"), "Grep"),
        (copy.clone(), "Bash"),
        (String::new(), "Bash"),
    ] {
        let f = Fixture::new();
        let path = transcript(&f, std::slice::from_ref(&known));
        let mut stream = Stream::new(StreamKind::RootTranscript);
        let mut tool = |history| {
            let mut out = ProviderResult::default();
            let mut startup = history_budget(history);
            stream.update_scoped(&path, &mut small_share(), &mut startup, &mut out);
            stream.data().last_tool
        };
        assert_eq!(tool(0).as_deref(), Some("Bash"));
        for burst in [between + &long, long.clone()] {
            append(&path, &burst);
            tool(0);
        }
        // The search behind the sample has its turn at this scan only.
        assert_eq!(tool(1 << 20).as_deref(), Some(latest));
    }
}

/// TTAM does not keep a record this long as it comes in. The start of it tells
/// whether it is a call, also where that ends inside a character.
#[test]
fn a_long_new_record_hides_the_tool_if_it_calls_one() {
    let long = "é".repeat(MAX_LINE / 2);
    for (kind, latest, before) in [
        ("tool_use", None, ""),
        ("tool_use", None, "x"),
        ("tool_result", Some("Read"), ""),
        ("tool_result", Some("Read"), "x"),
    ] {
        let f = Fixture::new();
        let path = transcript(&f, &[tool_call("a", 3100, "Read")]);
        let mut stream = Stream::new(StreamKind::RootTranscript);
        let mut tool = || {
            let mut out = ProviderResult::default();
            let mut budget = Budget {
                remaining: 4 * MAX_LINE,
                ..small_share()
            };
            stream.update_scoped(&path, &mut budget, &mut history_budget(0), &mut out);
            stream.data().last_tool
        };
        assert_eq!(tool().as_deref(), Some("Read"));
        append(
            &path,
            &format!(
                "{{\"message\":{{\"content\":[{{\"type\":\"{kind}\",\"input\":\"{before}{long}\"}}]}}}}\n"
            ),
        );
        assert_eq!(tool().as_deref(), latest);
    }
}
