use super::databases::{STEP_DONE, STEP_RUN_COMMAND, STEP_RUNNING, STEP_USER_INPUT};
use super::transcript::{MAX_ABSENT, MAX_APPEND};
use super::*;
use crate::model::{Liveness, unix_ms};
use crate::providers::database;
use rusqlite::{Connection, params};
use std::fs;

pub(super) const ROOT: &str = "1a2b3c4d-0000-4000-8000-000000000001";
const CHILD: &str = "1a2b3c4d-0000-4000-8000-000000000002";
const THIRD: &str = "1a2b3c4d-0000-4000-8000-0000000000f3";
pub(super) const QUIET: &str = "1a2b3c4d-0000-4000-8000-000000000003";

pub(super) fn args(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

pub(super) fn process(pid: u32, line: &[&str], parent: Option<(u32, &str)>) -> ProcessInfo {
    ProcessInfo {
        parent_pid: parent.map(|(pid, _)| pid),
        launcher: parent.map(|(_, name)| name.to_owned()),
        cwd: Some("/work/from-cwd".into()),
        started_at_ms: 1_000,
        ..ProcessInfo::new(
            ProcessKey {
                pid,
                started: u64::from(pid) * 10,
            },
            "/opt/agy/bin/agy",
            args(line),
        )
    }
}

/// A home as agy 1.5.14 lays it out, with only the tables and columns
/// TTAM reads.
pub(super) struct Fixture {
    _dir: tempfile::TempDir,
    pub(super) home: Home,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("antigravity-cli");
        fs::create_dir_all(path.join("conversations")).unwrap();
        database::fixture(path.join("conversation_summaries.db"))
            .execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id text, title text NOT NULL DEFAULT '',
                    status text NOT NULL DEFAULT '', workspace_uris text NOT NULL,
                    agent_name text NOT NULL DEFAULT '',
                    parent_conversation_id text NOT NULL DEFAULT '',
                    not_fully_idle numeric NOT NULL DEFAULT false,
                    killed numeric NOT NULL DEFAULT false,
                    PRIMARY KEY (conversation_id));",
            )
            .unwrap();
        Self {
            _dir: dir,
            home: Home {
                label: "antigravity-cli".into(),
                path,
                origin: crate::model::Origin::Named,
            },
        }
    }

    fn database(&self, id: &str) -> Connection {
        database::fixture(
            self.home
                .path
                .join("conversations")
                .join(format!("{id}.db")),
        )
    }

    /// A conversation with its summary row: status, not fully idle,
    /// parent and title.
    pub(super) fn conversation(&self, id: &str, summary: Option<(&str, bool, &str, &str)>) {
        self.database(id)
            .execute_batch(
                "CREATE TABLE steps (idx integer, step_type integer NOT NULL DEFAULT 0,
                    status integer NOT NULL DEFAULT 0, PRIMARY KEY (idx));",
            )
            .unwrap();
        if let Some((status, busy, parent, title)) = summary {
            database::fixture(self.home.path.join("conversation_summaries.db"))
                .execute(
                    "INSERT INTO conversation_summaries (conversation_id, title, status,
                        workspace_uris, parent_conversation_id, not_fully_idle)
                     VALUES (?1, ?2, ?3, '[\"file:///work/synthetic%20project\"]', ?4, ?5)",
                    params![id, title, status, parent, busy],
                )
                .unwrap();
        }
    }

    pub(super) fn step(&self, id: &str, idx: i64, kind: i64, status: i64) {
        self.database(id)
            .execute(
                "INSERT OR REPLACE INTO steps (idx, step_type, status) VALUES (?1, ?2, ?3)",
                params![idx, kind, status],
            )
            .unwrap();
    }

    fn transcript(&self, id: &str, records: &[serde_json::Value]) {
        let logs = brain(&self.home.path, id).join("logs");
        fs::create_dir_all(&logs).unwrap();
        let mut text = String::new();
        for record in records {
            text.push_str(&record.to_string());
            text.push('\n');
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs.join("transcript.jsonl"))
            .unwrap();
        std::io::Write::write_all(&mut file, text.as_bytes()).unwrap();
    }
}

fn planner(
    at: &str,
    input: u64,
    cached: u64,
    output: u64,
    tool: Option<&str>,
) -> serde_json::Value {
    let mut record = serde_json::json!({"step_index": 1, "source": "MODEL",
        "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": at,
        "model": "synthetic-flash", "input_tokens": input, "cache_read_tokens": cached,
        "output_tokens": output, "content": "Synthetic answer."});
    if let Some(tool) = tool {
        record["tool_calls"] = serde_json::json!([{"name": tool, "args": {"CommandLine": "x"}}]);
    }
    record
}

fn owner(id: &str, process: &ProcessInfo) -> SessionOwner {
    SessionOwner {
        session_id: id.into(),
        owner: process.key,
        evidence: crate::platform::ANTIGRAVITY_OWNER.into(),
        rollout_path: None,
    }
}

#[test]
fn a_title_reaches_the_question_with_what_turns_its_text() {
    let f = Fixture::new();
    let title = "read\u{202e}me";
    f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_RUNNING", true, "", title)));
    let cli = process(4100, &["agy"], Some((90, "pwsh.exe")));
    let result = AntigravityCollector::new().collect(
        &f.home,
        std::slice::from_ref(&cli),
        &Missed::default(),
        &[owner(ROOT, &cli)],
    );
    let mut snapshot = crate::model::Snapshot::empty();
    crate::collector::absorb(&mut snapshot, &mut Vec::new(), "synthetic".into(), result);
    let runs = crate::model::OwnerProcess::cli(Provider::Antigravity);
    snapshot.owners.insert(cli.key, runs);
    let target = crate::kill::check_row(&snapshot, &snapshot.agents[0].id, &[]).unwrap();
    assert_eq!(crate::kill::shown(&target.name), "read<U+202E>me");
}

#[test]
fn a_row_whose_steps_database_is_not_in_wal_mode_says_so() {
    let f = Fixture::new();
    f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_RUNNING", true, "", "")));
    // The same steps table in a database in rollback-journal mode.
    let path = f.home.path.join("conversations").join(format!("{ROOT}.db"));
    fs::remove_file(&path).unwrap();
    let _ = fs::remove_file(path.with_extension("db-wal"));
    let _ = fs::remove_file(path.with_extension("db-shm"));
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE steps (idx integer, step_type integer NOT NULL DEFAULT 0,
                status integer NOT NULL DEFAULT 0, PRIMARY KEY (idx));
             INSERT INTO steps VALUES (0, 15, 3);",
        )
        .unwrap();
    let cli = process(4100, &["agy"], Some((90, "pwsh.exe")));
    let result = AntigravityCollector::new().collect(
        &f.home,
        std::slice::from_ref(&cli),
        &Missed::default(),
        &[owner(ROOT, &cli)],
    );
    let row = &result.agents[0];
    assert_eq!(row.activity, Activity::Unknown);
    assert!(
        row.activity_source.contains("not in a mode TTAM reads"),
        "{}",
        row.activity_source
    );
}

/// agy 1.5.14 can create a CLI's conversation before any prompt, and
/// writes its first step, the user's input, with the first prompt, and
/// a transcript record per step. A subagent exists because of a prompt,
/// so a summary row that names a parent shows one too.
#[test]
fn a_step_a_turn_in_the_transcript_or_a_named_parent_shows_a_prompt() {
    let f = Fixture::new();
    f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
    f.conversation(CHILD, Some(("CASCADE_RUN_STATUS_IDLE", false, ROOT, "")));
    f.conversation(THIRD, None);
    let cli = process(4100, &["agy"], Some((90, "pwsh.exe")));
    let mut collector = AntigravityCollector::new();
    let owners = [owner(ROOT, &cli), owner(CHILD, &cli), owner(THIRD, &cli)];
    let mut collect = || {
        let result = collector.collect(
            &f.home,
            std::slice::from_ref(&cli),
            &Missed::default(),
            &owners,
        );
        result
            .agents
            .into_iter()
            .map(|a| (a.conversation.session_id.clone(), a.prompt))
            .collect::<HashMap<_, _>>()
    };
    let seen = collect();
    assert_eq!(
        (&seen[ROOT], &seen[CHILD]),
        (
            &Prompt::NotSeen(vec![
                "steps: shows none".into(),
                "transcript: none found".into(),
                "summary: names no parent".into(),
            ]),
            &Prompt::Seen
        )
    );
    f.step(ROOT, 0, STEP_USER_INPUT, STEP_DONE);
    assert_eq!(collect()[ROOT], Prompt::Seen);
    // Summaries that cannot be read name no parent.
    fs::write(
        f.home.path.join("conversation_summaries.db"),
        "not a database",
    )
    .unwrap();
    assert_ne!(collect()[CHILD], Prompt::Seen);
    // Neither can steps that cannot be read, but the transcript can.
    fs::write(
        f.home
            .path
            .join("conversations")
            .join(format!("{THIRD}.db")),
        "not a database",
    )
    .unwrap();
    f.transcript(
        THIRD,
        &[serde_json::json!({"type": "CONVERSATION_HISTORY", "status": "DONE"})],
    );
    assert_eq!(
        collect()[THIRD],
        Prompt::NotSeen(vec![
            "steps: not read (the steps database could not be read)".into(),
            "transcript: shows no user input or model reply in what was read".into(),
            "summary: not read (the summaries could not be read)".into(),
        ])
    );
    f.transcript(
        THIRD,
        &[serde_json::json!({"type": "PLANNER_RESPONSE", "status": "DONE"})],
    );
    assert_eq!(collect()[THIRD], Prompt::Seen);
    // It stays seen in a pass that cannot read the transcript.
    let logs = brain(&f.home.path, THIRD).join("logs");
    fs::remove_file(logs.join("transcript.jsonl")).unwrap();
    assert_eq!(collect()[THIRD], Prompt::Seen);
}

#[test]
fn a_live_conversation_and_its_subagent_show_with_state_model_and_context() {
    let f = Fixture::new();
    f.conversation(
        ROOT,
        Some(("CASCADE_RUN_STATUS_RUNNING", true, "", "Synthetic task")),
    );
    f.conversation(CHILD, Some(("CASCADE_RUN_STATUS_IDLE", false, ROOT, "")));
    f.step(ROOT, 0, STEP_USER_INPUT, STEP_DONE);
    f.step(ROOT, 1, 15, STEP_DONE);
    f.step(ROOT, 2, STEP_RUN_COMMAND, STEP_RUNNING);
    f.step(CHILD, 0, 15, STEP_DONE);
    f.transcript(
        ROOT,
        &[planner(
            "2026-11-22T05:41:38Z",
            2_000,
            9_000,
            40,
            Some("run_command"),
        )],
    );
    let subagents = brain(&f.home.path, ROOT).join("subagents");
    fs::create_dir_all(&subagents).unwrap();
    fs::write(
        subagents.join(format!("{CHILD}.json")),
        serde_json::json!({"conversationId": CHILD, "state": "SUBAGENT_STATE_RUNNING",
            "subagentDescriptor": {"role": "Reviewer"}})
        .to_string(),
    )
    .unwrap();
    let cli = process(4100, &["agy"], Some((90, "pwsh.exe")));
    let mut collector = AntigravityCollector::new();
    let owners = [owner(ROOT, &cli), owner(CHILD, &cli)];
    let result = collector.collect(
        &f.home,
        std::slice::from_ref(&cli),
        &Missed::default(),
        &owners,
    );
    assert_eq!(result.agents.len(), 2, "{:?}", result.diagnostics);
    let row = |id: &str| {
        result
            .agents
            .iter()
            .find(|a| a.conversation.session_id == id)
            .unwrap()
    };
    let (root, child) = (row(ROOT), row(CHILD));
    assert_eq!(root.activity, Activity::Working);
    assert_eq!(root.last_tool.as_deref(), Some("run_command"));
    assert_eq!(root.name, "Synthetic task");
    assert_eq!(root.project.as_deref(), Some("/work/synthetic project"));
    assert_eq!(root.surface.as_deref(), Some("cli"));
    assert_eq!(root.model.as_deref(), Some("synthetic-flash"));
    assert_eq!(root.usage.context_tokens, Some(11_000));
    // No source records a capacity.
    assert_eq!(root.usage.context_capacity, None);
    assert_eq!(root.usage.output_since_start, Some(0));
    assert_eq!(root.liveness, Liveness::Confirmed);
    assert_eq!(child.parent_id.as_deref(), Some(root.id.as_str()));
    assert_eq!(child.agent_type.as_deref(), Some("Reviewer"));
    assert_eq!(child.activity, Activity::Idle);
    assert_eq!(child.name, "synthetic project");
    assert!(result.unchecked_parents.is_empty() && result.unobserved_parents.is_empty());
    assert!(
        result
            .verdicts
            .iter()
            .all(|v| v.status == VerdictStatus::Shown)
    );

    // The tool ends and the model answers: idle, and the new output is
    // counted.
    f.step(ROOT, 3, 15, STEP_DONE);
    database::fixture(f.home.path.join("conversation_summaries.db"))
        .execute(
            "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE',
                not_fully_idle = 0 WHERE conversation_id = ?1",
            [ROOT],
        )
        .unwrap();
    f.transcript(
        ROOT,
        &[planner("2026-11-22T05:41:52Z", 2_300, 9_100, 56, None)],
    );
    let result = collector.collect(
        &f.home,
        std::slice::from_ref(&cli),
        &Missed::default(),
        &owners[..1],
    );
    let root = &result.agents[0];
    assert_eq!(root.activity, Activity::Idle);
    assert_eq!(root.usage.context_tokens, Some(11_400));
    assert_eq!(root.usage.output_since_start, Some(56));
    assert_eq!(root.last_tool.as_deref(), Some("run_command"));

    // A model and a tool of which nothing shows leave none before them.
    let mut newest = planner("2026-11-22T05:42:52Z", 500, 20, 1, Some("\u{202e}"));
    newest["model"] = "\u{202e}".into();
    f.transcript(ROOT, &[newest]);
    let result = collector.collect(
        &f.home,
        std::slice::from_ref(&cli),
        &Missed::default(),
        &owners[..1],
    );
    let root = &result.agents[0];
    assert_eq!(root.usage.context_tokens, Some(520));
    for shown in [&root.model, &root.last_tool] {
        assert_eq!(shown.as_deref(), Some("\u{202e}"));
    }
}

#[test]
fn a_conversation_without_a_live_owner_has_no_row() {
    let f = Fixture::new();
    f.conversation(QUIET, Some(("CASCADE_RUN_STATUS_RUNNING", true, "", "")));
    let gone = process(4200, &["agy"], None);
    let mut collector = AntigravityCollector::new();
    // Its process exited: the RUNNING summary proves nothing.
    let result = collector.collect(&f.home, &[], &Missed::default(), &[owner(QUIET, &gone)]);
    assert!(result.agents.is_empty());
    assert_eq!(result.verdicts[0].status, VerdictStatus::Rejected);
}

#[test]
fn a_home_without_a_live_conversation_is_not_read_and_can_be_forgotten() {
    let f = Fixture::new();
    fs::remove_file(f.home.path.join("conversation_summaries.db")).unwrap();
    let mut collector = AntigravityCollector::new();
    let result = collector.collect(&f.home, &[], &Missed::default(), &[]);
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    crate::providers::Sessions::forget(&mut collector, &f.home.path);
    assert!(collector.homes.is_empty());
}

#[test]
fn a_conversation_without_a_row_says_why() {
    let f = Fixture::new();
    let first = process(4200, &["agy"], None);
    let second = process(4201, &["agy"], None);
    let mut owners = vec![
        owner("../elsewhere", &first),
        owner(ROOT, &first),
        owner(ROOT, &second),
    ];
    owners.extend(
        (1..=MAX_SESSIONS).map(|n| owner(&format!("1a2b3c4d-0000-4000-9000-{n:012}"), &first)),
    );
    let result =
        AntigravityCollector::new().collect(&f.home, &[first, second], &Missed::default(), &owners);
    assert_eq!(result.agents.len(), MAX_SESSIONS);
    let without: Vec<(VerdictStatus, &str)> = result
        .verdicts
        .iter()
        .filter(|v| v.status != VerdictStatus::Shown)
        .map(|v| (v.status, v.reason.as_str()))
        .collect();
    assert_eq!(
        without,
        [
            (VerdictStatus::Rejected, "invalid conversation identity"),
            (
                VerdictStatus::Rejected,
                "another process holds the same conversation database; the conversation is shown through its first owner"
            ),
            (
                VerdictStatus::Unknown,
                "live conversation limit (64) reached; not collected"
            ),
        ]
    );
}

#[test]
fn a_row_whose_parent_has_none_is_a_root_that_says_why() {
    let invalid = "Invalid parent metadata ignored.";
    let not_live =
        "Parent conversation is not among the live sessions in this home; shown as a root.";
    for (parent, note) in [
        (ROOT, invalid),
        ("../elsewhere", invalid),
        (THIRD, not_live),
    ] {
        let f = Fixture::new();
        f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_IDLE", false, parent, "")));
        let cli = process(4200, &["agy"], None);
        let owners = [owner(ROOT, &cli)];
        let result =
            AntigravityCollector::new().collect(&f.home, &[cli], &Missed::default(), &owners);
        let row = &result.agents[0];
        assert_eq!(row.parent_id, None);
        assert_eq!(result.unobserved_parents, std::slice::from_ref(&row.id));
        assert!(row.notes.iter().any(|n| n == note), "{:?}", row.notes);
    }
}

#[test]
fn a_parent_that_cannot_be_read_leaves_the_row_unchecked() {
    let f = Fixture::new();
    f.conversation(QUIET, None);
    let server = process(4300, &["agy", "acp"], Some((91, "T3 Code (Beta).exe")));
    let mut collector = AntigravityCollector::new();
    let result = collector.collect(
        &f.home,
        std::slice::from_ref(&server),
        &Missed::default(),
        &[owner(QUIET, &server)],
    );
    let row = &result.agents[0];
    assert_eq!(row.surface.as_deref(), Some("t3-code"));
    assert_eq!(row.activity, Activity::Unknown);
    assert_eq!(result.unchecked_parents, std::slice::from_ref(&row.id));
    // Before its first prompt the conversation has no transcript.
    assert_eq!(row.model, None);
    assert_eq!(row.usage.context_tokens, None);
    // The server's own folder is not its session's.
    assert_eq!(row.project, None);
    assert_eq!(row.name, "Antigravity 1a2b3c4d");
    // The CLI's is.
    let cli = process(4301, &["agy"], None);
    let result = collector.collect(
        &f.home,
        std::slice::from_ref(&cli),
        &Missed::default(),
        &[owner(QUIET, &cli)],
    );
    assert_eq!(result.agents[0].name, "from-cwd");
    // A process whose arguments could not be read keeps its proven row,
    // and its surface and its folder are not known.
    let unread = process(4302, &[], None);
    let result = collector.collect(
        &f.home,
        std::slice::from_ref(&unread),
        &Missed::default(),
        &[owner(QUIET, &unread)],
    );
    let row = &result.agents[0];
    assert_eq!(
        (row.surface.as_deref(), row.project.as_deref()),
        (None, None)
    );
    assert!(
        row.surface_source
            .as_deref()
            .is_some_and(|why| why.contains("not known"))
    );
}

#[test]
fn a_session_served_by_an_acp_server_has_no_start_of_the_server() {
    let f = Fixture::new();
    f.conversation(QUIET, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
    let mut collector = AntigravityCollector::new();
    let row = |collector: &mut AntigravityCollector, process: &ProcessInfo| {
        let result = collector.collect(
            &f.home,
            std::slice::from_ref(process),
            &Missed::default(),
            &[owner(QUIET, process)],
        );
        result.agents.into_iter().next().unwrap()
    };
    // A server may have run for an hour before the client opened this
    // conversation in it, and another process may have begun it after
    // the server started: its first record dates neither.
    f.transcript(
        QUIET,
        &[planner("2026-11-22T05:41:38Z", 1_000, 0, 10, None)],
    );
    let served = row(&mut collector, &process(4600, &["agy", "acp"], None));
    assert_eq!(served.started_at_ms, None);
    assert!(
        served.notes.iter().any(|n| n.contains("uptime is unknown")),
        "{:?}",
        served.notes
    );
    // A worker runs this one session, and the CLI opens its
    // conversation as it starts.
    for line in [&["agy", "acp", "--worker"][..], &["agy"]] {
        let own = row(&mut collector, &process(4601, line, None));
        assert_eq!(own.started_at_ms, Some(1_000), "{line:?}");
    }
}

/// Records of a step that is no model call, together longer than one
/// pass reads.
fn filler(at: &str) -> Vec<serde_json::Value> {
    let content = "x".repeat(1024);
    (0..=MAX_APPEND / 1024)
        .map(|n| {
            serde_json::json!({"step_index": n + 2, "type": "GENERIC", "status": "DONE",
                "created_at": at, "content": content})
        })
        .collect()
}

#[test]
fn a_skipped_stretch_leaves_model_and_context_unknown_until_a_later_call() {
    let f = Fixture::new();
    f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
    f.transcript(
        ROOT,
        &[planner(
            "2026-11-22T05:41:38Z",
            1_000,
            0,
            10,
            Some("run_command"),
        )],
    );
    let cli = process(4700, &["agy"], None);
    let owners = [owner(ROOT, &cli)];
    let mut collector = AntigravityCollector::new();
    let mut collect = || {
        collector
            .collect(
                &f.home,
                std::slice::from_ref(&cli),
                &Missed::default(),
                &owners,
            )
            .agents
            .remove(0)
    };
    let first = collect();
    assert_eq!(first.usage.context_tokens, Some(1_000));
    // A newer call, then more than a pass reads: the newer call is in
    // the stretch skipped.
    let mut newer = planner("2026-11-22T05:42:00Z", 5_000, 0, 20, None);
    newer["model"] = "synthetic-pro".into();
    f.transcript(ROOT, &[newer]);
    f.transcript(ROOT, &filler("2026-11-22T05:42:10Z"));
    let skipped = collect();
    assert_eq!(
        (
            skipped.model,
            skipped.usage.context_tokens,
            skipped.last_tool
        ),
        (None, None, None)
    );
    assert!(
        skipped
            .notes
            .iter()
            .any(|n| n.contains("skipped") && n.contains("model")),
        "{:?}",
        skipped.notes
    );
    // A call read after the skip settles them again.
    f.transcript(ROOT, &[planner("2026-11-22T05:43:00Z", 7_000, 0, 30, None)]);
    let settled = collect();
    assert_eq!(settled.model.as_deref(), Some("synthetic-flash"));
    assert_eq!(settled.usage.context_tokens, Some(7_000));
    assert!(
        !settled.notes.iter().any(|n| n.contains("model")),
        "{:?}",
        settled.notes
    );
}

#[test]
fn a_transcript_left_unread_this_pass_leaves_its_fields_unknown() {
    let f = Fixture::new();
    // More rows than one pass's byte budget reads a full stretch of.
    let ids: Vec<String> = (0..=BYTE_BUDGET / MAX_APPEND)
        .map(|n| format!("1a2b3c4d-0000-4000-8000-3{n:011}"))
        .collect();
    for id in &ids {
        f.conversation(id, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
        f.transcript(id, &[planner("2026-11-22T05:41:38Z", 1_000, 0, 10, None)]);
    }
    let cli = process(5300, &["agy"], None);
    let owners: Vec<SessionOwner> = ids.iter().map(|id| owner(id, &cli)).collect();
    let mut collector = AntigravityCollector::new();
    let mut collect = || {
        collector.collect(
            &f.home,
            std::slice::from_ref(&cli),
            &Missed::default(),
            &owners,
        )
    };
    let first = collect();
    assert!(
        first
            .agents
            .iter()
            .all(|a| a.usage.context_tokens == Some(1_000))
    );
    let newer = unix_ms("2026-11-22T05:42:10Z");
    for id in &ids {
        f.transcript(id, &filler("2026-11-22T05:42:10Z"));
    }
    let unread = |agent: &Agent| agent.notes.iter().any(|n| n.contains("later pass"));
    let second = collect();
    let left: Vec<&Agent> = second.agents.iter().filter(|a| unread(a)).collect();
    assert!(!left.is_empty(), "{:?}", second.diagnostics);
    for agent in &left {
        assert_eq!(
            (
                &agent.model,
                agent.usage.context_tokens,
                &agent.last_tool,
                agent.last_activity_ms
            ),
            (&None, None, &None, None)
        );
    }
    // The next pass reads where the row's read stopped.
    let third = collect();
    assert!(third.agents.iter().all(|a| !unread(a)));
    assert!(third.agents.iter().all(|a| a.last_activity_ms == newer));
    // A read that fails.
    let logs = brain(&f.home.path, &ids[0]).join("logs");
    fs::remove_file(logs.join("transcript.jsonl")).unwrap();
    fs::create_dir(logs.join("transcript.jsonl")).unwrap();
    let failed = collect();
    let row = failed
        .agents
        .iter()
        .find(|a| a.conversation.session_id == ids[0])
        .unwrap();
    assert_eq!((row.model.as_deref(), row.last_activity_ms), (None, None));
    assert!(
        row.notes.iter().any(|n| n.contains("could not be read")),
        "{:?}",
        row.notes
    );
}

#[test]
fn a_transcript_that_is_gone_leaves_its_fields_unknown() {
    let f = Fixture::new();
    f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
    let cli = process(5400, &["agy"], None);
    let mut collector = AntigravityCollector::new();
    let mut collect = || {
        collector
            .collect(
                &f.home,
                std::slice::from_ref(&cli),
                &Missed::default(),
                &[owner(ROOT, &cli)],
            )
            .agents
            .remove(0)
    };
    let missing = |agent: &Agent| agent.notes.iter().any(|n| n.contains("missing"));
    // Before its first prompt there is none, which is no loss.
    let before = collect();
    assert!(!missing(&before), "{:?}", before.notes);
    f.transcript(
        ROOT,
        &[planner(
            "2026-11-22T05:41:38Z",
            1_000,
            0,
            10,
            Some("run_command"),
        )],
    );
    let read = collect();
    assert_eq!(read.model.as_deref(), Some("synthetic-flash"));
    fs::remove_file(
        brain(&f.home.path, ROOT)
            .join("logs")
            .join("transcript.jsonl"),
    )
    .unwrap();
    let gone = collect();
    assert_eq!(
        (
            gone.model.as_deref(),
            gone.usage.context_tokens,
            gone.last_tool.as_deref(),
            gone.last_activity_ms
        ),
        (None, None, None, None)
    );
    assert!(missing(&gone), "{:?}", gone.notes);
}

#[test]
fn output_since_start_survives_a_pass_without_the_row() {
    let f = Fixture::new();
    f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
    f.transcript(ROOT, &[planner("2026-11-22T05:41:38Z", 1_000, 0, 10, None)]);
    let server = process(4800, &["agy", "acp"], None);
    let processes = std::slice::from_ref(&server);
    let owners = [owner(ROOT, &server)];
    let mut collector = AntigravityCollector::new();
    let seen = collector.collect(&f.home, processes, &Missed::default(), &owners);
    assert_eq!(seen.agents[0].usage.output_since_start, Some(0));
    // agy lets the idle conversation's database go: no row this pass.
    assert!(
        collector
            .collect(&f.home, processes, &Missed::default(), &[])
            .agents
            .is_empty()
    );
    f.transcript(ROOT, &[planner("2026-11-22T05:45:00Z", 2_000, 0, 54, None)]);
    let back = collector.collect(&f.home, processes, &Missed::default(), &owners);
    assert_eq!(back.agents[0].usage.output_since_start, Some(54));
    // The record dates it.
    let written = &back.output_written[&back.agents[0].id];
    for (at, tokens) in [("06:45:59", 54), ("06:46:00", 0)] {
        let at_ms = unix_ms(&format!("2026-11-22T{at}Z")).unwrap();
        assert_eq!(written.hour(at_ms), (tokens, None));
    }
    // One without a time was written at any time since the last reading.
    let mut undated = planner("", 2_000, 0, 7, None);
    undated.as_object_mut().unwrap().remove("created_at");
    f.transcript(ROOT, &[undated]);
    let later = collector.collect(&f.home, processes, &Missed::default(), &owners);
    assert_eq!(later.agents[0].usage.output_since_start, Some(61));
    let written = &later.output_written[&later.agents[0].id];
    let at_ms = unix_ms("2026-11-22T05:46:00Z").unwrap();
    assert_eq!(written.hour(at_ms), (0, Some(0)));
    // Half a record is no reading, which waits for the rest.
    let path = brain(&f.home.path, ROOT).join("logs/transcript.jsonl");
    let line = planner("2026-11-22T05:47:00Z", 2_000, 0, 9, None).to_string() + "\n";
    for (part, tokens) in [(&line[..50], None), (&line[50..], Some(9))] {
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut file, part.as_bytes()).unwrap();
        let pass = collector.collect(&f.home, processes, &Missed::default(), &owners);
        let written = pass.output_written.get(&pass.agents[0].id);
        let at_ms = unix_ms("2026-11-22T05:47:00Z").unwrap();
        assert_eq!(written.map(|written| written.hour(at_ms).0), tokens);
    }
}

#[test]
fn output_since_start_survives_a_pass_that_missed_the_process() {
    let f = Fixture::new();
    f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
    f.transcript(ROOT, &[planner("2026-11-22T05:41:38Z", 1_000, 0, 10, None)]);
    let server = process(4810, &["agy", "acp"], None);
    let processes = std::slice::from_ref(&server);
    let owners = [owner(ROOT, &server)];
    let none = Missed::default();
    // A scan that could not read the process's creation identity, and
    // one that took no inventory at all.
    for (n, missed) in [Missed::Pids([server.key.pid].into()), Missed::All]
        .into_iter()
        .enumerate()
    {
        let at = |minute: usize| format!("2026-11-22T06:{:02}:00Z", 10 * n + minute);
        let mut collector = AntigravityCollector::new();
        collector.collect(&f.home, processes, &none, &owners);
        f.transcript(ROOT, &[planner(&at(1), 2_000, 0, 54, None)]);
        let seen = collector.collect(&f.home, processes, &none, &owners);
        assert_eq!(seen.agents[0].usage.output_since_start, Some(54));
        assert!(
            collector
                .collect(&f.home, &[], &missed, &[])
                .agents
                .is_empty()
        );
        f.transcript(ROOT, &[planner(&at(2), 3_000, 0, 7, None)]);
        let back = collector.collect(&f.home, processes, &none, &owners);
        assert_eq!(
            back.agents[0].usage.output_since_start,
            Some(61),
            "{missed:?}"
        );
    }
}

#[test]
fn output_since_start_is_unknown_for_a_row_whose_reading_was_let_go() {
    let f = Fixture::new();
    f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
    let server = process(4900, &["agy", "acp"], None);
    let processes = std::slice::from_ref(&server);
    let mut collector = AntigravityCollector::new();
    collector.collect(
        &f.home,
        processes,
        &Missed::default(),
        &[owner(ROOT, &server)],
    );
    // More conversations come and go than are remembered while absent.
    let others: Vec<SessionOwner> = (0..=MAX_ABSENT)
        .map(|n| owner(&format!("1a2b3c4d-0000-4000-8000-1{n:011}"), &server))
        .collect();
    for owners in others.chunks(MAX_SESSIONS) {
        collector.collect(&f.home, processes, &Missed::default(), owners);
    }
    collector.collect(&f.home, processes, &Missed::default(), &[]);
    let back = collector.collect(
        &f.home,
        processes,
        &Missed::default(),
        &[owner(ROOT, &server)],
    );
    let row = &back.agents[0];
    assert_eq!(row.usage.output_since_start, None);
    assert!(
        row.notes.iter().any(|n| n.contains("Output since start")),
        "{:?}",
        row.notes
    );
    // A conversation the process opens later cannot be told from one
    // that was let go, so its count is unknown too.
    let new = "1a2b3c4d-0000-4000-8000-200000000000";
    let fresh = collector.collect(
        &f.home,
        processes,
        &Missed::default(),
        &[owner(new, &server)],
    );
    assert_eq!(fresh.agents[0].usage.output_since_start, None);
    // Another process's conversations keep theirs.
    let other = process(4901, &["agy", "acp"], None);
    let elsewhere = collector.collect(
        &f.home,
        &[server.clone(), other.clone()],
        &Missed::default(),
        &[owner(new, &other)],
    );
    assert_eq!(elsewhere.agents[0].usage.output_since_start, Some(0));
}

#[test]
fn output_since_start_counts_a_transcript_that_began_after_the_row_was_seen() {
    let f = Fixture::new();
    f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
    let cli = process(4500, &["agy"], None);
    let owners = [owner(ROOT, &cli)];
    let mut collector = AntigravityCollector::new();
    let seen = collector.collect(
        &f.home,
        std::slice::from_ref(&cli),
        &Missed::default(),
        &owners,
    );
    assert_eq!(seen.agents[0].usage.output_since_start, Some(0));
    f.transcript(
        ROOT,
        &[planner("2026-11-22T05:41:38Z", 10_996, 0, 54, None)],
    );
    let after = collector.collect(
        &f.home,
        std::slice::from_ref(&cli),
        &Missed::default(),
        &owners,
    );
    assert_eq!(after.agents[0].usage.output_since_start, Some(54));
}

#[test]
fn up_counts_from_the_session_s_own_start_not_from_a_process_that_serves_more() {
    let f = Fixture::new();
    f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_RUNNING", true, "", "")));
    f.conversation(CHILD, Some(("CASCADE_RUN_STATUS_RUNNING", true, ROOT, "")));
    f.conversation(QUIET, Some(("CASCADE_RUN_STATUS_IDLE", false, ROOT, "")));
    let prompt = |at: &str| {
        serde_json::json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT",
            "status": "DONE", "created_at": at, "content": "Synthetic prompt."})
    };
    f.transcript(ROOT, &[prompt("2026-11-22T05:00:00Z")]);
    // Longer than the first read's tail, which starts after its first
    // record.
    let calls: Vec<_> = (0..400)
        .map(|_| planner("2026-11-22T05:45:00Z", 2_000, 9_000, 40, None))
        .collect();
    f.transcript(CHILD, &[prompt("2026-11-22T05:40:00Z")]);
    f.transcript(CHILD, &calls);
    let at = |text: &str| unix_ms(text).unwrap();
    let up = |process: &ProcessInfo| {
        let owners = [
            owner(ROOT, process),
            owner(CHILD, process),
            owner(QUIET, process),
        ];
        let result = AntigravityCollector::new().collect(
            &f.home,
            std::slice::from_ref(process),
            &Missed::default(),
            &owners,
        );
        [ROOT, CHILD, QUIET].map(|id| {
            result
                .agents
                .iter()
                .find(|a| a.conversation.session_id == id)
                .unwrap()
                .started_at_ms
        })
    };
    let mut server = process(4600, &["agy", "acp"], Some((92, "T3 Code (Beta).exe")));
    server.started_at_ms = at("2026-11-22T04:00:00Z");
    // Nothing dates when the server took up a conversation it serves,
    // which another process may have begun. A subagent begins in the
    // process that runs it, and one with no transcript yet has no start
    // on record.
    assert_eq!(up(&server), [None, Some(at("2026-11-22T05:40:00Z")), None]);
    // A subagent whose first record may be older than its process,
    // whose start Linux knows to within a tick and a second.
    server.started_at_ms = at("2026-11-22T05:39:59Z");
    server.start_uncertainty_ms = 2_000;
    assert_eq!(up(&server)[1], None);
    // A CLI runs its own conversation from its start, before any prompt.
    let mut cli = process(4601, &["agy"], None);
    cli.started_at_ms = at("2026-11-22T04:00:00Z");
    assert_eq!(
        up(&cli),
        [
            Some(at("2026-11-22T04:00:00Z")),
            Some(at("2026-11-22T05:40:00Z")),
            None
        ]
    );
}
