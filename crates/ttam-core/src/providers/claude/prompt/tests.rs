use super::super::{
    fixtures::*,
    read::{CYCLE_BYTES, MAX_ENTRIES},
};
use super::*;
use crate::model::{Activity, Prompt, ProviderResult, RowKind, TurnFailure, now_ms};
use serde_json::json;
use std::fs;
use std::path::Path;

/// A prompt, which Claude Code writes as a `user` record.
const PROMPT: &str =
    "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"synthetic prompt\"}}\n";

/// The model's reply to a prompt.
const REPLY: &str = "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-synthetic-1\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"synthetic reply\"}]}}\n";

/// What Claude Code writes before or without a turn: a title, `user`
/// records of a meta line, a local command, a tool result and a
/// compaction summary, and a reply that came from no request.
const NO_TURN: &str = concat!(
    "{\"type\":\"custom-title\"}\n",
    "{\"type\":\"user\",\"isMeta\":true,\"message\":{\"role\":\"user\",\"content\":\"synthetic\"}}\n",
    "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"<command-name>/synthetic</command-name>\"}}\n",
    "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"<local-command-stdout>synthetic</local-command-stdout>\"}}\n",
    "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"content\":\"synthetic\"}]}}\n",
    "{\"type\":\"user\",\"isCompactSummary\":true,\"message\":{\"role\":\"user\",\"content\":\"synthetic\"}}\n",
    "{\"type\":\"system\",\"subtype\":\"local_command\"}\n",
    "{\"type\":\"assistant\",\"message\":{\"model\":\"<synthetic>\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"synthetic\"}]}}\n",
);

/// Whether the pass's row of `session` showed a prompt.
fn seen(result: &ProviderResult, session: &str) -> bool {
    result
        .agents
        .iter()
        .find(|a| a.kind == RowKind::Session && a.conversation.session_id == session)
        .unwrap_or_else(|| panic!("no row of {session}: {:?}", result.verdicts))
        .prompt
        == Prompt::Seen
}

/// Only a turn writes a request to the model, its reply or the error that
/// came instead: `user` records, another `<synthetic>` reply and the error
/// of a subagent show no prompt.
#[test]
fn a_request_to_the_model_or_its_reply_shows_a_prompt() {
    let f = Fixture::new();
    let path = f.project.join(format!("{SESSION}.jsonl"));
    let mut collector = ClaudeCollector::new();
    assert!(!seen(&f.collect(&mut collector), SESSION));
    fs::write(&path, NO_TURN).unwrap();
    assert!(!seen(&f.collect(&mut collector), SESSION));
    append(&path, PROMPT);
    append(&path, &api_error(json!({"isSidechain":true})));
    assert!(!seen(&f.collect(&mut collector), SESSION));
    append(&path, REPLY);
    assert!(seen(&f.collect(&mut collector), SESSION));
    fs::write(
        &path,
        format!("{NO_TURN}{PROMPT}{{\"type\":\"api-request\",\"sessionId\":\"{SESSION}\"}}\n"),
    )
    .unwrap();
    assert!(seen(&f.collect(&mut ClaudeCollector::new()), SESSION));
}

/// Claude Code 2.1.330 shows a turn in a registration with `busy`, or
/// with `idle` updated after the start. It keeps the status when `/clear`
/// changes the session, so that late `idle` counts only for a process
/// that keeps no transcript. A `--resume` shows nothing by itself.
#[test]
fn a_registration_shows_a_turn_by_busy_or_without_a_transcript_by_a_late_idle() {
    let mut f = Fixture::new();
    fs::write(f.project.join(format!("{SESSION}.jsonl")), NO_TURN).unwrap();
    let start = now_ms() - 60_000;
    let registration = |status: Option<&str>, updated: u64| {
        let mut registration = json!({"pid":55,"procStart":"900","sessionId":SESSION,
                "cwd":"/fixture","startedAt":start,"statusUpdatedAt":updated});
        if let Some(status) = status {
            registration["status"] = json!(status);
        }
        registration
    };
    let keeps: Vec<String> = vec!["claude".into(), "--session-id".into(), SESSION.into()];
    let mut probe = keeps.clone();
    probe.extend(["--print".into(), "--no-session-persistence".into()]);
    for (args, status, updated, shown) in [
        (&keeps, Some("idle"), start - 6, false),
        (&keeps, None, start + 4_000, false),
        (&keeps, Some("waiting"), start + 4_000, false),
        (&keeps, Some("busy"), start - 2, true),
        (&keeps, Some("idle"), start + 4_000, false),
        (&probe, Some("idle"), start - 6, false),
        (&probe, Some("busy"), start - 2, true),
        (&probe, Some("idle"), start + 4_000, true),
    ] {
        f.process.args = args.clone();
        register(&f, registration(status, updated));
        let result = f.collect(&mut ClaudeCollector::new());
        assert_eq!(
            seen(&result, SESSION),
            shown,
            "{args:?} {status:?} {updated}"
        );
    }
    // A conversation that does not exist, which Claude Code fails to
    // load.
    fs::remove_file(f.project.join(format!("{SESSION}.jsonl"))).unwrap();
    fs::remove_file(f.home.path.join("sessions/55.json")).unwrap();
    f.process.args = vec!["claude".into(), "--resume".into(), SESSION.into()];
    let result = f.collect(&mut ClaudeCollector::new());
    assert!(!seen(&result, SESSION));
    let Prompt::NotSeen(why) = &result.agents[0].prompt else {
        unreachable!()
    };
    assert_eq!(why, &["registration: none found", "transcript: none found"]);
}

/// The read that builds the row starts at the transcript's end: a reply
/// there shows the prompt in that pass, however long the first prompt, and
/// so does the error that came instead. Another placeholder reply shows
/// none.
#[test]
fn a_reply_the_row_reads_shows_a_prompt_in_its_first_pass() {
    let f = Fixture::new();
    let path = f.project.join(format!("{SESSION}.jsonl"));
    let long = PROMPT.replace("synthetic prompt", &"x".repeat(MAX_PROMPT_RECORD));
    fs::write(&path, format!("{long}{NO_TURN}")).unwrap();
    assert!(!seen(&f.collect(&mut ClaudeCollector::new()), SESSION));
    for answer in [REPLY, &api_error(json!({"error":"server_error"}))] {
        fs::write(&path, format!("{long}{answer}")).unwrap();
        assert!(seen(&f.collect(&mut ClaudeCollector::new()), SESSION));
    }
}

/// A session whose first turn failed is no helper, also where the scan
/// from the start finds the error behind the transcript's recent end.
#[test]
fn a_session_whose_first_turn_failed_shows_a_prompt() {
    let f = Fixture::new();
    let error = api_error(json!({"error":"authentication_failed"}));
    let path = transcript(&f, &[PROMPT.into(), error]);
    assert_eq!(
        failure_as(&f, &mut ClaudeCollector::new(), "idle"),
        (Activity::Failed, Some(TurnFailure::SignIn))
    );
    assert!(seen(&f.collect(&mut ClaudeCollector::new()), SESSION));
    append(&path, &filler(3100, 24 * 1024).repeat(3));
    assert!(seen(&f.collect(&mut ClaudeCollector::new()), SESSION));
}

/// A listing of the project folders that was cut short shows no
/// transcript is missing: it says the rest was not read.
#[test]
fn an_incomplete_project_listing_is_not_none_found() {
    let f = Fixture::new();
    let projects = f.home.path.join("projects");
    for n in 0..MAX_ENTRIES {
        fs::create_dir(projects.join(format!("-more-{n}"))).unwrap();
    }
    let why = |result: ProviderResult| match &result.agents[0].prompt {
        Prompt::NotSeen(why) => why.clone(),
        Prompt::Seen => panic!("a prompt seen"),
    };
    let unlisted = "not read (the home's project folders could not all be listed)";
    assert_eq!(
        why(f.collect(&mut ClaudeCollector::new())),
        [
            "registration: none found".to_owned(),
            "transcript: shows no request to the model or reply from it".into(),
            format!("another transcript: {unlisted}"),
        ]
    );
    fs::remove_file(f.project.join(format!("{SESSION}.jsonl"))).unwrap();
    assert_eq!(
        why(f.collect(&mut ClaudeCollector::new())),
        [
            "registration: none found".to_owned(),
            format!("transcript: {unlisted}"),
        ]
    );
}

/// A registration that shows a turn settles it: no transcript is read
/// for a prompt.
#[test]
fn a_turn_in_the_registration_reads_no_transcript_for_a_prompt() {
    let f = Fixture::new();
    fs::write(f.project.join(format!("{SESSION}.jsonl")), NO_TURN).unwrap();
    let mut collector = ClaudeCollector::new();
    register(
        &f,
        json!({"pid":55,"procStart":"900","sessionId":SESSION,"cwd":"/fixture","status":"busy"}),
    );
    assert!(seen(&f.collect(&mut collector), SESSION));
    assert!(collector.prompt_scans.is_empty());
    register(
        &f,
        json!({"pid":55,"procStart":"900","sessionId":SESSION,"cwd":"/fixture","status":"idle"}),
    );
    assert!(!seen(&f.collect(&mut collector), SESSION));
    assert_eq!(collector.prompt_scans.len(), 1);
}

/// Any transcript of the session that shows a turn shows the prompt,
/// also one in another project folder than the one the row reads. A
/// session with none says what each transcript showed or why it was not
/// read.
#[test]
fn a_second_transcript_of_the_session_shows_its_prompt() {
    let f = Fixture::new();
    fs::write(f.project.join(format!("{SESSION}.jsonl")), NO_TURN).unwrap();
    let mut collector = ClaudeCollector::new();
    let elsewhere = f.home.path.join("projects").join("-elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    // Longer than one pass reads of a transcript.
    let long = PROMPT.replace("synthetic prompt", &"x".repeat(PROMPT_READ_BYTES));
    fs::write(
        elsewhere.join(format!("{SESSION}.jsonl")),
        format!("{long}{REPLY}"),
    )
    .unwrap();
    let result = f.collect(&mut collector);
    assert_eq!(
        result.agents[0].prompt,
        Prompt::NotSeen(vec![
            "registration: none found".into(),
            "transcript: shows no request to the model or reply from it".into(),
            "another transcript: not read to its end yet (the rest is left for a later pass)"
                .into(),
        ])
    );
    assert!(seen(&f.collect(&mut collector), SESSION));
}

/// One cycle's scan of a transcript for a prompt: whether it showed one
/// and the bytes it read.
fn scan(collector: &mut ClaudeCollector, path: &Path) -> (bool, usize) {
    collector.generation += 1;
    let mut budget = Budget::default();
    let shown = collector.prompt_in(path, &mut budget).is_ok();
    (shown, CYCLE_BYTES - budget.remaining)
}

/// A first record longer than one cycle reads is read on across cycles
/// until it shows the turn. A transcript that did not change is not
/// read again, and one that shrank is read from its start.
#[test]
fn a_transcript_is_scanned_once_from_its_start() {
    let f = Fixture::new();
    let path = f.project.join(format!("{SESSION}.jsonl"));
    let mut collector = ClaudeCollector::new();
    assert_eq!(scan(&mut collector, &path), (false, 0));
    let record = REPLY.replace("synthetic reply", &"x".repeat(3 * PROMPT_READ_BYTES));
    fs::write(&path, &record).unwrap();
    let cycles = record.len().div_ceil(PROMPT_READ_BYTES);
    for _ in 1..cycles {
        assert_eq!(scan(&mut collector, &path), (false, PROMPT_READ_BYTES));
    }
    assert!(scan(&mut collector, &path).0);
    assert_eq!(scan(&mut collector, &path), (true, 0));
    fs::write(&path, NO_TURN).unwrap();
    assert_eq!(scan(&mut collector, &path), (false, NO_TURN.len()));
    assert_eq!(scan(&mut collector, &path), (false, 0));
}

/// A first prompt too long to keep is passed over, and the reply after
/// it shows the turn.
#[test]
fn a_prompt_too_long_to_keep_is_passed_over_for_its_reply() {
    let f = Fixture::new();
    let path = f.project.join(format!("{SESSION}.jsonl"));
    let long = PROMPT.replace("synthetic prompt", &"x".repeat(MAX_PROMPT_RECORD));
    fs::write(&path, format!("{long}{REPLY}")).unwrap();
    let mut collector = ClaudeCollector::new();
    let cycles = (long.len() + REPLY.len()).div_ceil(PROMPT_READ_BYTES);
    let shown: Vec<bool> = (0..cycles).map(|_| scan(&mut collector, &path).0).collect();
    assert_eq!(shown.iter().filter(|shown| **shown).count(), 1, "{shown:?}");
    assert!(shown[cycles - 1]);
}
