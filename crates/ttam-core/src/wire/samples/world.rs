//! The machine the synthetic samples are read from: a Claude, a Codex, an
//! Antigravity, a Cursor and a Grok home in a temporary user home, filled
//! along one invented timeline, a set of invented processes, and TTAM's own
//! readers over them. Only what a reader takes as input is written here: the
//! records, the process facts (PID, creation token, start time, CPU and
//! memory), and what a provider answers a usage query. Every field a reader
//! or the account query service decides is theirs.
//!
//! The readers see the homes at their temporary paths. A home's ID and the
//! row IDs derive from its path by the same rule wherever the home is, so
//! each row and account entry is moved to the home path of the sample's
//! platform style ([`relocate`]), and no temporary path reaches a sample.

#![allow(
    clippy::disallowed_methods,
    reason = "it writes the provider's databases"
)]

use super::{DAY, HOUR, MIN, NOW, SESSION, Style, THREADS};
use crate::account_usage::AccountUsageCollector;
use crate::collector::{History, hosts, rejected, settle_order, working};
use crate::http::{Cancel, HttpError, Request, Transport};
use crate::live_usage::{Admission, LiveUsageService, Starts};
use crate::model::*;
use crate::output::Written;
use crate::platform::{FileOwners, Holders, PidDomain, provider_for_process};
use crate::providers::{
    Sessions,
    antigravity::AntigravityCollector,
    claude::ClaudeCollector,
    codex::CodexCollector,
    cursor::{CursorCollector, fixture as cursor_files},
    database,
    grok::{GrokCollector, fixture as grok_files},
};
use crate::sign_in::SignIns;
use crate::usage::UsageReport;
use rusqlite::{Connection, params};
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

const EXPLORE: &str = "a1b2c3d4e5f60718";
const SCOUT: &str = "b2c3d4e5f6071829";
const LINT: &str = "d4e5f60718293a4b";
const RUN: &str = "wf_synthetic-0001";
const CHECK: &str = "c3d4e5f60718293a";
const TESTS: &str = "e5f60718293a4b5c";
/// The session of a registration whose process has exited.
const STALE_SESSION: &str = "22222222-3333-4444-8555-666666666666";
/// The session of a CLI that has not started a prompt yet.
const WAITING_SESSION: &str = "44444444-3333-4444-8555-666666666666";
const CLAUDE_VERSION: &str = "2.1.330";
const CODEX_VERSION: &str = "0.167.1";
const CODEX_MODEL: &str = "gpt-6.1-sol";
const CODEX_WINDOW: u64 = 400_000;
/// The Antigravity conversation, which T3 Code runs through `agy acp`.
const AGY: &str = "5c0ffee0-1234-4abc-8def-000000000001";
const AGY_MODEL: &str = "gemini-synthetic-flash";
/// The agy step types of a user input, a planner response and a
/// `run_command` call, and the step statuses running and done.
const AGY_INPUT: i64 = 14;
const AGY_PLANNER: i64 = 15;
const AGY_COMMAND: i64 = 132;
const AGY_RUNNING: i64 = 2;
const AGY_DONE: i64 = 3;
/// The Grok TUI's session, in the folder of its working directory.
const GROK_SESSION: &str = "01a20000-9abc-7def-8123-000000000004";
const GROK_MODEL: &str = "grok-synthetic-build";
const GROK_WINDOW: u64 = 256_000;
/// The Cursor CLI's chat, in the folder of its working directory.
const CURSOR_CHAT: &str = "c0ffee00-5678-4abc-8def-000000000003";
const CURSOR_BUCKET: &str = "00112233445566778899aabbccddeeff";
const CURSOR_MODEL: &str = "cursor-synthetic-high";
const CURSOR_WINDOW: u64 = 256_000;
/// The CLI's install, a version folder as its launcher names one.
const CURSOR_INSTALL: &str = "cursor-agent/versions/2026.11.22-e9042b2";
/// The invented account IDs the sign-ins name. Only a hash of one is kept,
/// and none reaches a sample.
const CLAUDE_ACCOUNT: &str = "synthetic-claude-account";
const CLAUDE_ORGANIZATION: &str = "synthetic-claude-organization";
/// The invented token of the Claude sign-in, which no sample may hold.
const CLAUDE_TOKEN: &str = "sk-ant-oat01-synthetic-sample-token";
const CODEX_ACCOUNT: &str = "synthetic-codex-account";
const CODEX_FREE_ACCOUNT: &str = "synthetic-codex-free-account";
const CURSOR_ACCOUNT: &str = "synthetic|cursor-account";
/// When the Claude status line export last wrote.
const STATUSLINE_AT: u64 = NOW - 2_000;
/// The reset of the Claude five-hour window.
const CLAUDE_FIVE_HOURS: u64 = NOW + 146 * MIN;

/// One assistant call of a Claude transcript: its message ID, model, the
/// tool it used and its input, cache read, cache write and output tokens.
#[derive(Clone, Copy)]
struct Call {
    id: &'static str,
    model: &'static str,
    tool: &'static str,
    tokens: [u64; 4],
}

const OPUS: &str = "claude-opus-5-5";

const fn call(id: &'static str, tool: &'static str, tokens: [u64; 4]) -> Call {
    Call {
        id,
        model: OPUS,
        tool,
        tokens,
    }
}

/// One model call of a Codex thread: input (cached included), cached input
/// and output tokens.
#[derive(Clone, Copy)]
struct Turn(u64, u64, u64);

/// Something that happens on the machine. Each step writes what the
/// provider writes at that moment.
enum Step {
    /// The writer's registration, with its status as of this moment.
    Registration(&'static str),
    /// The registration of a process that has exited since.
    StaleRegistration,
    /// The registration of a CLI that waits for its first prompt.
    WaitingRegistration,
    /// The root transcript's first record.
    RootStarted,
    RootCall(Call),
    /// A native subagent starts: its metadata and its transcript's first
    /// record, which names the session, the agent and its parent.
    NativeStarted {
        id: &'static str,
        agent_type: &'static str,
        description: Option<&'static str>,
        parent: Option<&'static str>,
    },
    NativeCall(&'static str, Call),
    /// A native subagent ends: its metadata says it finished.
    NativeFinished(&'static str),
    /// A workflow member starts in the run that has no summary while it
    /// runs: the journal's start, its metadata and its transcript's first
    /// record.
    MemberStarted {
        id: &'static str,
        label: &'static str,
    },
    MemberCall(&'static str, Call),
    /// A Codex thread is created: its row, its rollout's header and, for a
    /// spawned thread, the spawn edge.
    ThreadCreated {
        thread: usize,
        title: &'static str,
        source: serde_json::Value,
        originator: Option<&'static str>,
        role: Option<&'static str>,
        parent: Option<usize>,
    },
    TurnStarted(usize, i64),
    TurnCompleted(usize, i64),
    /// A model call of the thread's open turn, as its rollout's token count,
    /// with the rate limits of the bucket that metered it when Codex wrote
    /// them.
    Tokens(usize, Turn, Option<serde_json::Value>),
    /// Claude Code writes its account file: the signed-in account, and the
    /// usage it fetched at this moment when it gives one. It saves its
    /// sign-in of that account beside, for eight hours.
    ClaudeAccount(Option<serde_json::Value>),
    /// The status line export writes the root session's record.
    Statusline,
    /// Antigravity saves a sign-in that lives an hour.
    AntigravitySignIn,
    /// An Antigravity conversation is created: its database and its idle
    /// summary row.
    AgyCreated,
    /// The conversation's user sends a prompt: a user input step, and the
    /// summary says it runs.
    AgyPrompt,
    /// A model call of the conversation with its uncached input, cache read
    /// and output tokens: its transcript record, a planner step, and the
    /// `run_command` step it starts when it calls the tool.
    AgyCall([u64; 3], bool),
    /// The conversation's turn ends: its summary is idle again.
    AgyIdle,
    /// The Cursor CLI's chat after its first turn: its metadata and its
    /// store.
    CursorChat,
    /// Another turn of the chat ends, its answer with the context it took.
    CursorTurn,
    /// The Grok TUI's session after its first turn: its summary, its events
    /// and its signals.
    GrokSession,
    /// The session's next turn begins and streams its answer.
    GrokTurn,
    /// The thread's newest typed item.
    Item(usize, &'static str),
}

/// The machine's timeline, in time order. The standalone samples observe
/// it up to [`NOW`], a recorded conversation from [`NOW`] on.
fn timeline() -> Vec<(u64, Step)> {
    use Step::*;
    let s = 1_000;
    let thread_created = |thread, title, source, originator, role, parent| ThreadCreated {
        thread,
        title,
        source,
        originator,
        role,
        parent,
    };
    vec![
        (NOW - 20 * HOUR, StaleRegistration),
        (
            NOW - 3 * HOUR,
            thread_created(
                0,
                "API documentation",
                json!("vscode"),
                Some("T3 Code"),
                None,
                None,
            ),
        ),
        (NOW - 3 * HOUR, TurnStarted(0, 1)),
        (
            NOW - 3 * HOUR + 4 * MIN,
            Tokens(0, Turn(48_000, 30_000, 2_100), None),
        ),
        (NOW - 3 * HOUR + 5 * MIN, Item(0, "fileChange")),
        (NOW - 3 * HOUR + 6 * MIN, TurnCompleted(0, 1)),
        (NOW - 2 * HOUR, AgyCreated),
        (NOW - 2 * HOUR + MIN, AgyPrompt),
        (NOW - 2 * HOUR + 2 * MIN, AgyCall([9_000, 0, 600], true)),
        (
            NOW - 2 * HOUR + 3 * MIN,
            AgyCall([2_100, 9_200, 300], false),
        ),
        (NOW - 2 * HOUR + 3 * MIN, AgyIdle),
        (NOW - 90 * MIN, ClaudeAccount(None)),
        (NOW - 90 * MIN, Registration("idle")),
        (NOW - 88 * MIN, RootStarted),
        (
            NOW - 87 * MIN,
            RootCall(call("msg_01", "Read", [3, 0, 24_000, 1_200])),
        ),
        (
            NOW - 60 * MIN,
            RootCall(call("msg_02", "Edit", [8, 25_203, 30_000, 9_600])),
        ),
        (
            NOW - 50 * MIN,
            thread_created(2, "Release checklist", json!("vscode"), None, None, None),
        ),
        (NOW - 45 * MIN, TurnStarted(2, 1)),
        (
            NOW - 40 * MIN - 30 * s,
            Tokens(2, Turn(49_200, 41_000, 800), None),
        ),
        (NOW - 40 * MIN, TurnCompleted(2, 1)),
        (NOW - 40 * MIN, CursorChat),
        (NOW - 40 * MIN, GrokSession),
        (NOW - 30 * MIN, WaitingRegistration),
        (
            NOW - 25 * MIN,
            RootCall(call("msg_03", "Bash", [5, 64_811, 60_000, 14_000])),
        ),
        (
            NOW - 15 * MIN,
            thread_created(
                1,
                "Map endpoints",
                json!({"subagent": {"thread_spawn": {"parent_thread_id": THREADS[0], "depth": 1}}}),
                Some("T3 Code"),
                Some("explorer"),
                Some(0),
            ),
        ),
        (NOW - 15 * MIN, TurnStarted(1, 1)),
        (NOW - 12 * MIN, Tokens(1, Turn(21_000, 9_000, 1_400), None)),
        (NOW - 10 * MIN, AntigravitySignIn),
        (
            NOW - 10 * MIN,
            NativeStarted {
                id: EXPLORE,
                agent_type: "Explore",
                description: Some("Survey the fixtures"),
                parent: None,
            },
        ),
        (
            NOW - 9 * MIN,
            NativeCall(EXPLORE, call("msg_11", "Glob", [4, 0, 18_000, 900])),
        ),
        (NOW - 9 * MIN, TurnCompleted(1, 1)),
        (
            NOW - 8 * MIN,
            NativeStarted {
                id: LINT,
                agent_type: "general-purpose",
                description: Some("Lint the workspace"),
                parent: None,
            },
        ),
        (
            NOW - 7 * MIN,
            NativeCall(LINT, call("msg_21", "Bash", [3, 0, 15_000, 700])),
        ),
        (
            NOW - 6 * MIN,
            NativeCall(EXPLORE, call("msg_12", "Read", [6, 18_904, 6_400, 1_700])),
        ),
        (NOW - 6 * MIN, TurnStarted(0, 2)),
        (
            NOW - 5 * MIN,
            ClaudeAccount(Some(json!({
                "five_hour": {"utilization": 5, "resets_at": iso(CLAUDE_FIVE_HOURS)},
                "model_scoped": [{"display_name": "Synthetic model", "utilization": 40,
                    "resets_at": iso(NOW + 2 * DAY)}],
            }))),
        ),
        (
            NOW - 4 * MIN,
            NativeStarted {
                id: SCOUT,
                agent_type: "scout",
                description: None,
                parent: Some(EXPLORE),
            },
        ),
        (
            NOW - 3 * MIN,
            NativeCall(
                SCOUT,
                Call {
                    model: "claude-haiku-5-5",
                    ..call("msg_31", "Grep", [3, 0, 9_000, 450])
                },
            ),
        ),
        (
            NOW - 2 * MIN,
            Tokens(
                0,
                Turn(61_000, 47_000, 2_600),
                Some(
                    json!({"limit_id": "codex_synthetic", "limit_name": "synthetic-bucket",
                    "primary": {"used_percent": 100, "window_minutes": 300},
                    "rate_limit_reached_type": "rate_limit_reached"}),
                ),
            ),
        ),
        (NOW - 100 * s, Registration("busy")),
        // Standalone pass 1.
        (
            NOW - 80 * s,
            RootCall(call("msg_04", "Read", [6, 138_816, 17_000, 4_178])),
        ),
        (
            NOW - 76 * s,
            NativeCall(LINT, call("msg_22", "Bash", [4, 15_703, 2_100, 380])),
        ),
        (NOW - 75 * s, NativeFinished(LINT)),
        (NOW - 70 * s, AgyPrompt),
        // Standalone pass 2.
        (NOW - 55 * s, TurnStarted(1, 2)),
        (
            NOW - 50 * s,
            RootCall(call("msg_05", "Grep", [4, 160_000, 13_636, 7_360])),
        ),
        (
            NOW - 50 * s,
            Tokens(
                0,
                Turn(66_000, 61_000, 1_850),
                Some(
                    json!({"limit_id": "codex", "plan_type": "plus", "primary": null,
                    "secondary": {"used_percent": 100, "window_minutes": 10_080,
                        "resets_at": (NOW + 3 * DAY) / 1_000},
                    "credits": {"has_credits": true, "unlimited": false, "balance": "1,200"},
                    "rate_limit_reached_type": "weekly"}),
                ),
            ),
        ),
        (NOW - 50 * s, AgyCall([2_400, 11_000, 800], true)),
        (
            NOW - 45 * s,
            MemberStarted {
                id: CHECK,
                label: "Check the build",
            },
        ),
        (
            NOW - 40 * s,
            MemberCall(CHECK, call("msg_41", "Bash", [5, 0, 12_000, 600])),
        ),
        (NOW - 35 * s, Item(0, "commandExecution")),
        // Standalone pass 3.
        (NOW - 20 * s, Item(1, "mcpToolCall")),
        (
            NOW - 2 * s,
            RootCall(call("msg_06", "Edit", [12, 181_000, 1_400, 840])),
        ),
        (STATUSLINE_AT, Statusline),
        // Standalone pass 4, and pass 1 of the conversations.
        (
            NOW + 600,
            MemberStarted {
                id: TESTS,
                label: "Run the tests",
            },
        ),
        (
            NOW + 900,
            MemberCall(TESTS, call("msg_51", "Bash", [5, 0, 10_500, 520])),
        ),
        (NOW + 900, AgyCall([2_600, 12_900, 450], false)),
        (NOW + 950, AgyIdle),
        // Pass 2 of the conversation with usage on.
        (
            NOW + 2_200,
            RootCall(call("msg_07", "Bash", [6, 183_252, 900, 1_260])),
        ),
        // Pass 4 shows the context it took.
        (NOW + 3_000, CursorTurn),
        (NOW + 3_000, GrokTurn),
    ]
}

/// A process as the platform's scan gives it, with the CPU rate a scan
/// reads once it has seen the process before.
struct Process {
    info: ProcessInfo,
    cpu: f32,
}

/// A home of the machine: where the readers find it, and how the sample
/// lists it.
struct Place {
    reader: Home,
    sample: HomeInfo,
}

pub(super) struct Machine {
    /// The user home, which holds the default homes.
    dir: tempfile::TempDir,
    style: Style,
    claude: Place,
    codex: Place,
    spare: Place,
    antigravity: Place,
    cursor: Place,
    grok: Place,
    /// The homes only the usage report lists ([`Machine::with_more_accounts`]).
    more: Vec<Place>,
    project: String,
    transcript: PathBuf,
    session_dir: PathBuf,
    state: Connection,
    history: Connection,
    processes: Vec<Process>,
    owners: Vec<SessionOwner>,
    /// The process that holds the Antigravity conversation's database open.
    agy_owners: Vec<SessionOwner>,
    /// The Antigravity home's summary database.
    agy_summaries: Connection,
    /// The Antigravity conversation's database and its next step's index.
    agy_steps: (Connection, i64),
    /// The Cursor CLI that holds the chat's store open once it exists.
    cursor_cli: ProcessKey,
    /// What the platform of the machine's style names as the ownership
    /// evidence of a Cursor chat.
    cursor_evidence: &'static str,
    /// The Cursor chat as its store keeps it.
    cursor_chat: cursor_files::Chat,
    /// The Grok TUI that holds the session's events open once it exists.
    grok_cli: ProcessKey,
    /// What the platform of the machine's style names as the ownership
    /// evidence of a Grok session.
    grok_evidence: &'static str,
    /// Per thread: its rollout and the cumulative input, cached input and
    /// output its token counts reached.
    rollouts: HashMap<usize, (PathBuf, [u64; 3])>,
    script: VecDeque<(u64, Step)>,
}

impl Machine {
    pub(super) fn new(windows: bool) -> Self {
        let style = Style { windows };
        let dir = tempfile::tempdir().unwrap();
        let place = |provider, label: &str, rel: &str, present: bool| {
            let path = dir.path().join(rel);
            if present {
                fs::create_dir_all(&path).unwrap();
            }
            Place {
                reader: Home {
                    label: label.into(),
                    path,
                    origin: crate::model::Origin::Named,
                },
                sample: style.home(provider, label, rel, present),
            }
        };
        let claude = place(Provider::Claude, "claude", ".claude", true);
        let codex = place(Provider::Codex, "codex", ".codex", true);
        let spare = place(Provider::Codex, "spare", ".codex-spare", false);
        let antigravity = place(
            Provider::Antigravity,
            "antigravity-cli",
            ".gemini/antigravity-cli",
            true,
        );
        let cursor = place(Provider::Cursor, "cursor", ".cursor", true);
        let grok = place(Provider::Grok, "grok", ".grok", true);
        codex_sign_in(&codex.reader.path, CODEX_ACCOUNT);
        cursor_sign_in(dir.path());
        grok_sign_in(&grok.reader.path, GROK_EXPIRES);
        // The status line export is installed.
        fs::create_dir_all(statusline(dir.path())).unwrap();
        let project = style.path("projects/synthetic-project");
        // Claude Code names a project's directory after its working
        // directory, every character but a letter or digit a dash.
        let encoded: String = project
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let project_dir = claude.reader.path.join("projects").join(encoded);
        let session_dir = project_dir.join(SESSION);
        fs::create_dir_all(&session_dir).unwrap();
        let state = database::fixture(codex.reader.path.join("state_5.sqlite"));
        state
            .execute_batch(
                "CREATE TABLE threads (
                    id TEXT PRIMARY KEY, cwd TEXT, source TEXT, agent_path TEXT,
                    agent_nickname TEXT, agent_role TEXT, model TEXT, model_provider TEXT,
                    reasoning_effort TEXT, cli_version TEXT, history_mode TEXT,
                    tokens_used INTEGER, updated_at_ms INTEGER, rollout_path TEXT,
                    title TEXT, originator TEXT, first_user_message TEXT
                );
                CREATE TABLE thread_spawn_edges (
                    child_thread_id TEXT PRIMARY KEY, parent_thread_id TEXT, status TEXT
                );",
            )
            .unwrap();
        let history = database::fixture(codex.reader.path.join("thread_history_1.sqlite"));
        history
            .execute_batch(
                "CREATE TABLE thread_turns (
                    thread_id TEXT, turn_id TEXT, rollout_ordinal INTEGER, status TEXT,
                    started_at INTEGER, completed_at INTEGER, root_turn_id TEXT,
                    error_json TEXT, preview TEXT,
                    PRIMARY KEY(thread_id, turn_id)
                );
                CREATE INDEX idx_thread_turns_page ON thread_turns(thread_id, rollout_ordinal);
                CREATE TABLE thread_items (
                    thread_id TEXT, turn_id TEXT, item_id TEXT, rollout_ordinal INTEGER,
                    item_type TEXT, updated_at_ordinal INTEGER, started_at_ms INTEGER,
                    completed_at_ms INTEGER, item_json TEXT,
                    PRIMARY KEY(thread_id, turn_id, item_id)
                );
                CREATE INDEX idx_thread_items_updated_page
                    ON thread_items(thread_id, updated_at_ordinal);",
            )
            .unwrap();
        // agy 1.5.14's tables, with only the columns the reader takes.
        let agy_summaries =
            database::fixture(antigravity.reader.path.join("conversation_summaries.db"));
        agy_summaries
            .execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id text, title text NOT NULL DEFAULT '',
                    step_count integer NOT NULL DEFAULT 0, workspace_uris text NOT NULL,
                    status text NOT NULL DEFAULT '', agent_name text NOT NULL DEFAULT '',
                    parent_conversation_id text NOT NULL DEFAULT '',
                    not_fully_idle numeric NOT NULL DEFAULT false,
                    killed numeric NOT NULL DEFAULT false,
                    PRIMARY KEY (conversation_id));",
            )
            .unwrap();
        let conversations = antigravity.reader.path.join("conversations");
        fs::create_dir_all(&conversations).unwrap();
        let agy_steps = database::fixture(conversations.join(format!("{AGY}.db")));
        agy_steps
            .execute_batch(
                "CREATE TABLE steps (idx integer, step_type integer NOT NULL DEFAULT 0,
                    status integer NOT NULL DEFAULT 0, metadata blob, step_payload blob,
                    PRIMARY KEY (idx));",
            )
            .unwrap();
        let mut processes = processes(&style, &project, &claude.reader.path);
        for process in &mut processes[6..WAITING] {
            process.info.provider_home = Some(crate::model::ProcessHome::Resolved(
                cursor.reader.path.clone(),
            ));
        }
        let server = processes[2].info.key;
        let agy_server = processes[5].info.key;
        let cursor_cli = processes[6].info.key;
        processes[GROK].info.provider_home = Some(crate::model::ProcessHome::Resolved(
            grok.reader.path.clone(),
        ));
        let grok_cli = processes[GROK].info.key;
        let grok_evidence = if windows {
            crate::platform::GROK_OWNER_WINDOWS
        } else {
            crate::platform::GROK_OWNER_LINUX
        };
        let evidence = if windows {
            crate::platform::CODEX_WRITER_OWNER_WINDOWS
        } else {
            crate::platform::CODEX_WRITER_OWNER_LINUX
        };
        let agy_owners = vec![SessionOwner {
            session_id: AGY.into(),
            owner: agy_server,
            evidence: if windows {
                crate::platform::ANTIGRAVITY_OWNER_WINDOWS
            } else {
                crate::platform::ANTIGRAVITY_OWNER_LINUX
            }
            .into(),
            rollout_path: None,
        }];
        let cursor_evidence = if windows {
            crate::platform::CURSOR_OWNER_WINDOWS
        } else {
            crate::platform::CURSOR_OWNER_LINUX
        };
        let owners = THREADS
            .iter()
            .map(|thread| SessionOwner {
                session_id: (*thread).into(),
                owner: server,
                evidence: evidence.into(),
                rollout_path: None,
            })
            .collect();
        Self {
            transcript: project_dir.join(format!("{SESSION}.jsonl")),
            dir,
            style,
            claude,
            codex,
            spare,
            antigravity,
            cursor,
            grok,
            more: Vec::new(),
            project,
            session_dir,
            state,
            history,
            processes,
            owners,
            agy_owners,
            agy_summaries,
            agy_steps: (agy_steps, 0),
            cursor_cli,
            cursor_evidence,
            grok_cli,
            grok_evidence,
            cursor_chat: cursor_files::Chat {
                messages: Vec::new(),
                in_flight: None,
                context: None,
                run: Some(cursor_files::Run::new(1, Some(1), None)),
            },
            rollouts: HashMap::new(),
            script: {
                let steps = timeline();
                assert!(
                    steps.is_sorted_by_key(|(at, _)| *at),
                    "the timeline is in time order"
                );
                steps.into()
            },
        }
    }

    /// Everything the timeline makes happen up to `at`.
    pub(super) fn until(&mut self, at: u64) {
        while self.script.front().is_some_and(|(when, _)| *when <= at) {
            let (when, step) = self.script.pop_front().unwrap();
            self.happen(when, step);
        }
    }

    /// The collector's note on the home that is missing.
    pub(super) fn absent(&self) -> Vec<Diagnostic> {
        crate::homes::absent(
            Provider::Codex,
            std::slice::from_ref(&self.spare.reader),
            &mut crate::homes::Looks::default(),
        )
    }

    /// The machine of the usage report: also a Claude home whose own settings
    /// hand Claude Code a gateway, a Codex home on the Free plan,
    /// an Antigravity profile whose sign-in has expired, one whose sign-in
    /// names no account, and a Grok home of the Grok account whose request
    /// the service turns away. TTAM finds none of these, so they are
    /// configured.
    pub(super) fn with_more_accounts(mut self) -> Self {
        let place = |provider, label: &str, rel: &str| {
            let path = self.dir.path().join(rel);
            fs::create_dir_all(&path).unwrap();
            Place {
                reader: Home {
                    label: label.into(),
                    path,
                    origin: crate::model::Origin::Named,
                },
                sample: self.style.home(provider, label, rel, true),
            }
        };
        let hub = place(Provider::Claude, "hub", ".claude-hub");
        crate::claude_settings::tests::save(
            &hub.reader.path,
            &crate::claude_settings::tests::gateway(),
        );
        let free = place(Provider::Codex, "free", ".codex-free");
        codex_sign_in(&free.reader.path, CODEX_FREE_ACCOUNT);
        let expired = place(
            Provider::Antigravity,
            "expired",
            "profiles/expired/antigravity-acp",
        );
        antigravity_sign_in(&expired.reader.path, true, NOW - 2 * HOUR);
        let shared = place(
            Provider::Antigravity,
            "shared",
            "profiles/shared/antigravity-acp",
        );
        antigravity_sign_in(&shared.reader.path, false, NOW - 10 * MIN);
        let busy = place(Provider::Grok, "busy", ".grok-busy");
        grok_sign_in(&busy.reader.path, BUSY_EXPIRES);
        self.more = vec![hub, free, expired, shared, busy];
        self
    }

    /// The homes in the order TTAM lists them: by provider, the configured
    /// homes first. The missing home and those of the usage report are
    /// configured; the default homes are found.
    fn places(&self) -> Vec<&Place> {
        let mut places: Vec<&Place> = std::iter::once(&self.spare).chain(&self.more).collect();
        places.extend([
            &self.claude,
            &self.codex,
            &self.antigravity,
            &self.cursor,
            &self.grok,
        ]);
        places.sort_by_key(|place| {
            Provider::ALL
                .iter()
                .position(|provider| *provider == place.sample.provider)
        });
        places
    }

    /// The homes as a snapshot lists them.
    pub(super) fn homes(&self) -> Vec<HomeInfo> {
        self.places()
            .into_iter()
            .map(|place| place.sample.clone())
            .collect()
    }

    /// The homes as the readers see them.
    fn reader_homes(&self) -> PerProvider<Vec<Home>> {
        let mut homes = PerProvider::<Vec<Home>>::default();
        for place in self.places() {
            homes[place.sample.provider].push(place.reader.clone());
        }
        homes
    }

    /// Who signs in: the user home that holds the default homes, and no
    /// `CLAUDE_CONFIG_DIR`.
    fn sign_ins(&self) -> SignIns {
        SignIns::new(Some(self.dir.path().into()), None)
    }

    /// `usage --json` made at [`NOW`]: it reads the accounts and starts
    /// every home's query a moment before, and the answers come a second
    /// before the report.
    pub(super) fn usage_report(&mut self) -> UsageReport {
        const STARTED: u64 = NOW - 1_500;
        fn answered() -> u64 {
            NOW - 1_000
        }
        self.until(STARTED);
        let mut sign_ins = self.sign_ins();
        let service = scripted_service(self, answered);
        let base = Instant::now();
        // The report reads the clock as it reads the accounts, starts the
        // queries, and is made.
        let reads = std::cell::Cell::new(0);
        let clock = || {
            reads.set(reads.get() + 1);
            if reads.get() <= 2 {
                Moment {
                    at_ms: STARTED,
                    at: base,
                }
            } else {
                Moment {
                    at_ms: NOW,
                    at: base + Duration::from_millis(NOW - STARTED),
                }
            }
        };
        let mut report = crate::usage::report(
            &self.reader_homes(),
            &mut crate::homes::Looks::default(),
            &mut sign_ins,
            AccountUsageCollector::with_cache_home(None),
            Some(service),
            self.absent(),
            &clock,
        );
        let homes = self.places();
        let sample = |provider: Provider, id: &str| {
            homes
                .iter()
                .find(|place| place.sample.provider == provider && place.reader.id(provider) == id)
                .map(|place| place.sample.clone())
                .unwrap_or_else(|| panic!("{id} is no home of the machine"))
        };
        for home in &mut report.homes {
            *home = sample(home.provider, &home.id);
        }
        for account in &mut report.account_usage {
            account.home_id = sample(account.provider, &account.home_id).id;
            account.same_account = account
                .same_account
                .take()
                .map(|id| sample(account.provider, &id).id);
        }
        let text = serde_json::to_string(&report).unwrap();
        self.assert_private_text(&text);
        report
    }

    fn happen(&mut self, at: u64, step: Step) {
        match step {
            Step::Registration(status) => {
                let writer = &self.processes[0].info;
                let registration = json!({
                    "pid": writer.key.pid,
                    "sessionId": SESSION,
                    "cwd": self.project,
                    "procStart": writer.key.started.to_string(),
                    "pidDomain": self.pid_domain(),
                    "kind": "interactive",
                    "entrypoint": "cli",
                    "status": status,
                    "version": CLAUDE_VERSION,
                    "startedAt": writer.started_at_ms,
                    "statusUpdatedAt": at,
                });
                let path = self.sessions().join(format!("{}.json", writer.key.pid));
                write(&path, &registration.to_string(), at);
            }
            Step::StaleRegistration => {
                let gone = self.style.key(4100, 7);
                let registration = json!({
                    "pid": gone.pid,
                    "sessionId": STALE_SESSION,
                    "cwd": self.project,
                    "procStart": gone.started.to_string(),
                    "pidDomain": self.pid_domain(),
                    "kind": "interactive",
                    "entrypoint": "cli",
                    "status": "idle",
                    "version": CLAUDE_VERSION,
                    "startedAt": at - 2 * HOUR,
                    "statusUpdatedAt": at,
                });
                let path = self.sessions().join(format!("{}.json", gone.pid));
                write(&path, &registration.to_string(), at);
            }
            Step::WaitingRegistration => {
                let waiting = &self.processes[WAITING].info;
                let registration = json!({
                    "pid": waiting.key.pid,
                    "sessionId": WAITING_SESSION,
                    "cwd": self.project,
                    "procStart": waiting.key.started.to_string(),
                    "pidDomain": self.pid_domain(),
                    "kind": "interactive",
                    "entrypoint": "cli",
                    "status": "idle",
                    "version": CLAUDE_VERSION,
                    "startedAt": waiting.started_at_ms,
                    "statusUpdatedAt": at,
                });
                let path = self.sessions().join(format!("{}.json", waiting.key.pid));
                write(&path, &registration.to_string(), at);
            }
            Step::RootStarted => {
                let record = json!({"type": "user", "sessionId": SESSION, "cwd": self.project,
                    "version": CLAUDE_VERSION, "timestamp": iso(at),
                    "message": {"role": "user", "content": "Synthetic request."}});
                append(&self.transcript.clone(), &record.to_string(), at);
            }
            Step::RootCall(call) => {
                let mut record = assistant(&call, at, None);
                record["message"]["effort"] = json!("high");
                append(&self.transcript.clone(), &record.to_string(), at);
            }
            Step::NativeStarted {
                id,
                agent_type,
                description,
                parent,
            } => {
                let mut meta = json!({"agentType": agent_type, "parentAgentId": parent});
                if let Some(description) = description {
                    meta["description"] = json!(description);
                }
                let dir = self.session_dir.join("subagents");
                fs::create_dir_all(&dir).unwrap();
                write(
                    &dir.join(format!("agent-{id}.meta.json")),
                    &meta.to_string(),
                    at,
                );
                append(
                    &dir.join(format!("agent-{id}.jsonl")),
                    &child_header(id, parent, at).to_string(),
                    at,
                );
            }
            Step::NativeCall(id, call) => {
                let path = self.session_dir.join(format!("subagents/agent-{id}.jsonl"));
                append(&path, &assistant(&call, at, Some(id)).to_string(), at);
            }
            Step::NativeFinished(id) => {
                let path = self
                    .session_dir
                    .join(format!("subagents/agent-{id}.meta.json"));
                let mut meta: serde_json::Value =
                    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
                meta["finished"] = json!(true);
                write(&path, &meta.to_string(), at);
            }
            Step::MemberStarted { id, label } => {
                let run = self.run();
                let journal = run.join("journal.jsonl");
                if !journal.exists() {
                    fs::create_dir_all(&run).unwrap();
                    append(&journal, r#"{"type":"launched"}"#, at);
                }
                let started = json!({"type": "started", "key": format!("v2:{id}"), "agentId": id,
                    "label": label, "phase": "Verify"});
                append(&journal, &started.to_string(), at);
                let meta = json!({"agentType": "workflow-agent", "description": label,
                    "isBuiltIn": true, "model": "opus", "requestNonInteractive": true,
                    "requestShape": "foreground", "spawnDepth": 1, "workflowPhase": "Verify"});
                write(
                    &run.join(format!("agent-{id}.meta.json")),
                    &meta.to_string(),
                    at,
                );
                append(
                    &run.join(format!("agent-{id}.jsonl")),
                    &child_header(id, None, at).to_string(),
                    at,
                );
            }
            Step::MemberCall(id, call) => {
                let path = self.run().join(format!("agent-{id}.jsonl"));
                append(&path, &assistant(&call, at, Some(id)).to_string(), at);
            }
            Step::ThreadCreated {
                thread,
                title,
                source,
                originator,
                role,
                parent,
            } => {
                let id = THREADS[thread];
                let day = iso(at);
                let rollout = self.codex.reader.path.join(format!(
                    "sessions/{}/{}/{}/rollout-{}-{id}.jsonl",
                    &day[0..4],
                    &day[5..7],
                    &day[8..10],
                    day[..19].replace(':', "-"),
                ));
                fs::create_dir_all(rollout.parent().unwrap()).unwrap();
                let root = parent.map_or(id, |parent| THREADS[parent]);
                let header = json!({"timestamp": iso(at), "type": "session_meta", "payload": {
                    "id": id, "session_id": root, "timestamp": iso(at), "cwd": self.project,
                    "originator": originator, "cli_version": CODEX_VERSION, "source": source,
                    "model_provider": "openai"}});
                append(&rollout, &header.to_string(), at);
                let source = match source {
                    serde_json::Value::String(text) => text,
                    other => other.to_string(),
                };
                self.state
                    .execute(
                        "INSERT INTO threads (id, cwd, source, agent_role, model, model_provider,
                            reasoning_effort, cli_version, history_mode, tokens_used, updated_at_ms,
                            rollout_path, title, originator, first_user_message)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'openai', 'high', ?6, 'paginated', 0, ?7, ?8,
                            ?9, ?10, 'Synthetic request.')",
                        params![
                            id,
                            self.project,
                            source,
                            role,
                            CODEX_MODEL,
                            CODEX_VERSION,
                            at as i64,
                            rollout.to_str().unwrap(),
                            title,
                            originator,
                        ],
                    )
                    .unwrap();
                if let Some(parent) = parent {
                    self.state
                        .execute(
                            "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'open')",
                            params![id, THREADS[parent]],
                        )
                        .unwrap();
                }
                self.rollouts.insert(thread, (rollout, [0; 3]));
            }
            Step::TurnStarted(thread, ordinal) => {
                self.history
                    .execute(
                        "INSERT INTO thread_turns (thread_id, turn_id, rollout_ordinal, status,
                            started_at, root_turn_id)
                         VALUES (?1, ?2, ?3, 'inProgress', ?4, ?2)",
                        params![
                            THREADS[thread],
                            turn_id(thread, ordinal),
                            ordinal,
                            (at / 1_000) as i64
                        ],
                    )
                    .unwrap();
                self.thread_updated(thread, at);
            }
            Step::TurnCompleted(thread, ordinal) => {
                self.history
                    .execute(
                        "UPDATE thread_turns SET status = 'completed', completed_at = ?3
                         WHERE thread_id = ?1 AND turn_id = ?2",
                        params![
                            THREADS[thread],
                            turn_id(thread, ordinal),
                            (at / 1_000) as i64
                        ],
                    )
                    .unwrap();
                self.thread_updated(thread, at);
            }
            Step::Tokens(thread, Turn(input, cached, output), rate_limits) => {
                let (rollout, total) = self.rollouts.get_mut(&thread).unwrap();
                for (sum, add) in total.iter_mut().zip([input, cached, output]) {
                    *sum += add;
                }
                let usage = |[input, cached, output]: [u64; 3]| {
                    json!({"input_tokens": input, "cached_input_tokens": cached,
                        "cache_write_input_tokens": 0, "output_tokens": output,
                        "reasoning_output_tokens": 0, "total_tokens": input + output})
                };
                let mut record = json!({"timestamp": iso(at), "type": "event_msg", "payload": {
                    "type": "token_count", "info": {
                        "total_token_usage": usage(*total),
                        "last_token_usage": usage([input, cached, output]),
                        "last_usage_includes_reasoning": true,
                        "model_context_window": CODEX_WINDOW}}});
                if let Some(rate_limits) = rate_limits {
                    record["payload"]["rate_limits"] = rate_limits;
                }
                let rollout = rollout.clone();
                let tokens = total[0] + total[2];
                append(&rollout, &record.to_string(), at);
                self.state
                    .execute(
                        "UPDATE threads SET tokens_used = ?2 WHERE id = ?1",
                        params![THREADS[thread], tokens as i64],
                    )
                    .unwrap();
                self.thread_updated(thread, at);
            }
            Step::ClaudeAccount(usage) => {
                let mut account = json!({"oauthAccount": {"accountUuid": CLAUDE_ACCOUNT,
                    "organizationUuid": CLAUDE_ORGANIZATION, "organizationType": "claude_max"}});
                if let Some(utilization) = usage {
                    account["cachedUsageUtilization"] = json!({"accountUuid": CLAUDE_ACCOUNT,
                        "fetchedAtMs": at, "utilization": utilization});
                }
                // Beside the default home, as Claude Code keeps it.
                let path = self.dir.path().join(".claude.json");
                write(&path, &account.to_string(), at);
                let credentials = json!({"claudeAiOauth": {"accessToken": CLAUDE_TOKEN,
                    "refreshToken": "sk-ant-ort01-synthetic-sample-refresh",
                    "expiresAt": at + 8 * HOUR, "scopes": ["user:inference", "user:profile"],
                    "subscriptionType": "max", "accountUuid": CLAUDE_ACCOUNT,
                    "organizationUuid": CLAUDE_ORGANIZATION}});
                let path = self
                    .claude
                    .reader
                    .path
                    .join(crate::claude_sign_in::CREDENTIALS_FILE);
                write(&path, &credentials.to_string(), at);
            }
            Step::Statusline => {
                let record = json!({"session_id": SESSION, "written_at": at,
                    "context_window_size": null, "rate_limits": {
                        "five_hour": {"used_percentage": 6, "resets_at": CLAUDE_FIVE_HOURS / 1_000},
                        "seven_day": null}});
                let path = statusline(self.dir.path()).join(format!("{SESSION}.json"));
                write(&path, &record.to_string(), at);
            }
            Step::AntigravitySignIn => {
                antigravity_sign_in(&self.antigravity.reader.path, true, at);
            }
            Step::AgyCreated => {
                let conversations = self.antigravity.reader.path.join("conversations");
                // The open connection keeps them beside the database, as agy
                // does while it has the conversation loaded.
                for suffix in ["db-wal", "db-shm"] {
                    touch(&conversations.join(format!("{AGY}.{suffix}")), at);
                }
                let uri = format!(
                    "file:///{}",
                    self.project.trim_start_matches('/').replace('\\', "/")
                );
                self.agy_summaries
                    .execute(
                        "INSERT INTO conversation_summaries (conversation_id, title,
                            workspace_uris, status)
                         VALUES (?1, 'Port the parser', ?2, 'CASCADE_RUN_STATUS_IDLE')",
                        params![AGY, json!([uri]).to_string()],
                    )
                    .unwrap();
            }
            Step::AgyPrompt => {
                self.agy_step(AGY_INPUT, AGY_DONE);
                self.agy_summary("CASCADE_RUN_STATUS_RUNNING", true);
            }
            Step::AgyCall([input, cached, output], tool) => {
                let mut record = json!({"step_index": self.agy_steps.1, "source": "MODEL",
                    "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": agy_time(at),
                    "model": AGY_MODEL, "input_tokens": input, "cache_read_tokens": cached,
                    "output_tokens": output, "content": "Synthetic answer."});
                if tool {
                    record["tool_calls"] = json!([{"name": "run_command",
                        "args": {"CommandLine": "cargo test", "toolSummary": "Run the tests"}}]);
                }
                let logs = self
                    .antigravity
                    .reader
                    .path
                    .join("brain")
                    .join(AGY)
                    .join(".system_generated/logs");
                fs::create_dir_all(&logs).unwrap();
                append(&logs.join("transcript.jsonl"), &record.to_string(), at);
                self.agy_step(AGY_PLANNER, AGY_DONE);
                if tool {
                    self.agy_step(AGY_COMMAND, AGY_RUNNING);
                }
            }
            Step::AgyIdle => self.agy_summary("CASCADE_RUN_STATUS_IDLE", false),
            Step::CursorChat => {
                let store = cursor_store(&self.cursor.reader.path);
                fs::create_dir_all(store.parent().unwrap()).unwrap();
                let meta = json!({"schemaVersion": 1, "createdAtMs": at, "hasConversation": true,
                    "title": "Sort the import queue", "updatedAtMs": at, "cwd": self.project});
                write(&store.with_file_name("meta.json"), &meta.to_string(), at);
                self.cursor_chat
                    .messages
                    .push(json!({"role": "system", "content": "…"}));
                self.cursor_turn(12_400);
            }
            Step::CursorTurn => self.cursor_turn(13_100),
            Step::GrokSession => {
                let dir = grok_files::dir(&self.grok.reader.path, &self.project, GROK_SESSION);
                grok_files::summary(
                    &dir,
                    GROK_SESSION,
                    &self.project,
                    GROK_MODEL,
                    Some("Write the changelog"),
                    &iso(at),
                );
                let mut events = grok_files::start();
                events.extend(grok_files::turn(GROK_MODEL, None, &iso(at + MIN)));
                for event in events {
                    append(&dir.join("events.jsonl"), &event.to_string(), at + MIN);
                }
                grok_files::signals(&dir, 1, 18_400, GROK_WINDOW);
            }
            Step::GrokTurn => {
                let dir = grok_files::dir(&self.grok.reader.path, &self.project, GROK_SESSION);
                for event in grok_files::turn(GROK_MODEL, Some("streaming_text"), &iso(at)) {
                    append(&dir.join("events.jsonl"), &event.to_string(), at);
                }
            }
            Step::Item(thread, kind) => {
                let ordinal: i64 = self
                    .history
                    .query_row(
                        "SELECT COUNT(*) FROM thread_items WHERE thread_id = ?1",
                        [THREADS[thread]],
                        |row| row.get(0),
                    )
                    .unwrap();
                let turn: String = self
                    .history
                    .query_row(
                        "SELECT turn_id FROM thread_turns WHERE thread_id = ?1
                         ORDER BY rollout_ordinal DESC LIMIT 1",
                        [THREADS[thread]],
                        |row| row.get(0),
                    )
                    .unwrap();
                self.history
                    .execute(
                        "INSERT INTO thread_items (thread_id, turn_id, item_id, rollout_ordinal,
                            item_type, updated_at_ordinal, started_at_ms, completed_at_ms,
                            item_json)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?4, ?6, ?7, '{}')",
                        params![
                            THREADS[thread],
                            turn,
                            format!("item-{ordinal}"),
                            ordinal + 1,
                            kind,
                            (at - 4_000) as i64,
                            at as i64
                        ],
                    )
                    .unwrap();
                self.thread_updated(thread, at);
            }
        }
    }

    /// A turn of the Cursor chat that ended, its answer with the `context`
    /// tokens it took.
    fn cursor_turn(&mut self, context: u64) {
        let chat = &mut self.cursor_chat;
        chat.messages.push(cursor_files::prompt());
        chat.messages.push(cursor_files::answer(CURSOR_MODEL));
        chat.context = Some((context, CURSOR_WINDOW));
        cursor_files::store(&cursor_store(&self.cursor.reader.path), CURSOR_CHAT, chat);
    }

    /// The Antigravity conversation's next step. A step that a later one
    /// follows is done.
    fn agy_step(&mut self, kind: i64, status: i64) {
        let (db, next) = &mut self.agy_steps;
        db.execute(
            "UPDATE steps SET status = ?1 WHERE status = ?2",
            params![AGY_DONE, AGY_RUNNING],
        )
        .unwrap();
        db.execute(
            "INSERT INTO steps (idx, step_type, status) VALUES (?1, ?2, ?3)",
            params![*next, kind, status],
        )
        .unwrap();
        *next += 1;
    }

    fn agy_summary(&self, status: &str, busy: bool) {
        self.agy_summaries
            .execute(
                "UPDATE conversation_summaries SET status = ?2, not_fully_idle = ?3,
                    step_count = ?4 WHERE conversation_id = ?1",
                params![AGY, status, busy, self.agy_steps.1],
            )
            .unwrap();
    }

    fn thread_updated(&self, thread: usize, at: u64) {
        self.state
            .execute(
                "UPDATE threads SET updated_at_ms = ?2 WHERE id = ?1",
                params![THREADS[thread], at as i64],
            )
            .unwrap();
    }

    fn sessions(&self) -> PathBuf {
        let path = self.claude.reader.path.join("sessions");
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn run(&self) -> PathBuf {
        self.session_dir.join("subagents/workflows").join(RUN)
    }

    /// The `pidDomain` Claude Code writes on this style's platform.
    fn pid_domain(&self) -> String {
        if self.style.windows {
            "win32:synthetic-host".into()
        } else {
            "linux:0123456789abcdef0123456789abcdef:pid:[4026531836]".into()
        }
    }

    /// The PID domain of this style's platform, as TTAM reads it there.
    fn domain(&self) -> PidDomain {
        PidDomain {
            platform: if self.style.windows { "win32" } else { "linux" },
            host: None,
            namespace: None,
        }
    }
}

/// The status line export's directory under the user home `user`.
fn statusline(user: &Path) -> PathBuf {
    crate::claude_status::directory(None, user)
}

/// Sign the Codex home `home` in to the invented account `account`.
fn codex_sign_in(home: &Path, account: &str) {
    let auth = json!({"auth_mode": "chatgpt", "tokens": {"account_id": account}});
    fs::write(home.join("auth.json"), auth.to_string()).unwrap();
}

/// Save an Antigravity sign-in in `home` at `at` that lives an hour, for
/// the invented account when `named`.
fn antigravity_sign_in(home: &Path, named: bool, at: u64) {
    let mut saved: serde_json::Value = serde_json::from_str(
        &crate::antigravity_sign_in::tests::saved_json("consumer", &iso(at + HOUR)),
    )
    .unwrap();
    if !named {
        saved.as_object_mut().unwrap().remove("id_token_email");
    }
    let path = home.join(crate::antigravity_sign_in::TOKEN_FILE);
    write(&path, &saved.to_string(), at);
}

/// Sign the user `user` in to the invented Cursor account, as an older CLI
/// saves it on every platform: the tokens in `auth.json`, whose access
/// token lives 60 days.
fn cursor_sign_in(user: &Path) {
    let path = crate::cursor_sign_in::tests::auth_file(user);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let token = crate::cursor_sign_in::tests::token_of(CURSOR_ACCOUNT, (NOW + 60 * DAY) / 1_000);
    fs::write(&path, crate::cursor_sign_in::tests::plain(&token)).unwrap();
}

/// When the token the Grok CLI renewed an hour ago expires, and that of
/// the Grok home whose request the service turns away.
const GROK_EXPIRES: u64 = NOW + 5 * HOUR;
const BUSY_EXPIRES: u64 = NOW + 4 * HOUR;

/// Sign the Grok home `home` in to the invented account, with a token the
/// CLI renewed an hour ago, which expires at `expires`.
fn grok_sign_in(home: &Path, expires: u64) {
    use crate::grok_sign_in::tests::{USER, login, saved};
    let at = NOW - HOUR;
    let path = home.join(crate::grok_sign_in::AUTH_FILE);
    let token = grok_token(expires);
    write(&path, &saved(&login(&token, USER, &iso(expires))), at);
}

fn grok_token(expires: u64) -> String {
    crate::grok_sign_in::tests::token_of(crate::grok_sign_in::tests::USER, expires / 1_000)
}

/// What a provider's executable writes to a usage query of `home`: Claude
/// Code's two control responses, or the Codex app server's three replies.
/// The Codex home on the Free plan has a monthly window.
fn provider_lines(provider: Provider, home: &Home) -> Vec<String> {
    let lines = match provider {
        Provider::Claude => vec![
            json!({"type": "control_response", "response": {"subtype": "success",
                "request_id": "init", "response": {"account": {
                    "subscriptionType": "Claude Max", "apiProvider": "firstParty"}}}}),
            json!({"type": "control_response", "response": {"subtype": "success",
                "request_id": "usage", "response": {"rate_limits_available": true,
                    "rate_limits": {
                        "five_hour": {"utilization": 6, "resets_at": iso(CLAUDE_FIVE_HOURS)},
                        "seven_day": null,
                        "model_scoped": [{"display_name": "Synthetic model", "utilization": 40,
                            "resets_at": iso(NOW + 2 * DAY)}]}}}}),
        ],
        Provider::Codex => {
            let (plan, limits) = if home.label == "free" {
                (
                    "free",
                    json!({"codex": {"limitId": "codex", "planType": "free",
                        "primary": {"usedPercent": 12, "windowDurationMins": null}}}),
                )
            } else {
                (
                    "plus",
                    json!({"codex": {"limitId": "codex", "planType": "plus", "primary": null,
                            "secondary": {"usedPercent": 100, "windowDurationMins": 10_080,
                                "resetsAt": (NOW + 3 * DAY) / 1_000},
                            "credits": {"hasCredits": true, "unlimited": false,
                                "balance": "1,200"},
                            "rateLimitReachedType": "weekly"},
                        "codex_synthetic": {"limitId": "codex_synthetic",
                            "limitName": "synthetic-bucket",
                            "primary": {"usedPercent": 100, "windowDurationMins": 300},
                            "rateLimitReachedType": "rate_limit_reached"}}),
                )
            };
            vec![
                json!({"id": 0, "result": {"userAgent": "codex_app_server/0.167.1"}}),
                json!({"id": 1, "result": {"account": {"type": "chatgpt", "planType": plan}}}),
                json!({"id": 2, "result": {"rateLimitsByLimitId": limits}}),
            ]
        }
        Provider::Antigravity | Provider::Cursor | Provider::Grok => {
            unreachable!("{provider:?} is asked through its usage endpoint")
        }
    };
    lines.iter().map(|line| line.to_string()).collect()
}

/// Google's quota summary for the invented Antigravity account, in the
/// shape it gave on 2026-11-22: three model families, each with a
/// five-hour and a weekly bucket. The third family's buckets are untouched,
/// so their resets lie one full window after the request.
struct QuotaSummary {
    requested: fn() -> u64,
}

impl Transport for QuotaSummary {
    fn send(&self, _: Request, _: Cancel<'_>) -> Result<crate::http::Response, HttpError> {
        let requested = (self.requested)();
        let bucket = |id: &str, window: &str, reset: u64, remaining: f64| {
            json!({"bucketId": id, "window": window, "resetTime": iso(reset),
                "remainingFraction": remaining})
        };
        let summary = json!({"groups": [
            {"displayName": "Gemini Models", "buckets": [
                bucket("gemini-5h", "5h", NOW + 3 * HOUR, 0.75),
                bucket("gemini-weekly", "weekly", NOW + 4 * DAY, 0.5)]},
            {"displayName": "Claude and GPT models", "buckets": [
                bucket("3p-5h", "5h", NOW + HOUR, 0.1875),
                bucket("3p-weekly", "weekly", NOW + 5 * DAY, 0.6875)]},
            {"buckets": [
                bucket("gemini-argon-5h", "5h", requested + 5 * HOUR, 1.0),
                bucket("gemini-argon-weekly", "weekly", requested + 7 * DAY, 1.0)]}]});
        Ok(summary.to_string().into_bytes().into())
    }
}

/// Claude's usage service for the invented Claude account: the profile of
/// its token, and its usage with its resets: one grant of two resets that
/// ends in four days, and one of a reset that has none left.
struct ClaudeService;

impl Transport for ClaudeService {
    fn send(&self, request: Request, _: Cancel<'_>) -> Result<crate::http::Response, HttpError> {
        if request.route == crate::claude_usage::PROFILE {
            let profile = json!({"account": {"uuid": CLAUDE_ACCOUNT},
                "organization": {"uuid": CLAUDE_ORGANIZATION}});
            return Ok(profile.to_string().into_bytes().into());
        }
        let grant = |id: &str, left: u64, ends: u64| {
            json!({"id": id, "resets_left": left, "resets_total": 2, "ends_at": iso(ends),
                "paused": false, "usable_now": true, "type": "weekly", "clears": ["seven_day"]})
        };
        let answer = json!({
            "five_hour": {"utilization": 6.0, "resets_at": iso(CLAUDE_FIVE_HOURS)},
            "seven_day": null,
            "limits": [{"kind": "weekly_scoped", "group": "weekly", "percent": 40.0,
                "resets_at": iso(NOW + 2 * DAY),
                "scope": {"model": {"display_name": "Synthetic model"}}}],
            "cedar_ember": {"eligible": true, "next_grant_id": "synthetic-grant-1", "grants": [
                grant("synthetic-grant-1", 2, NOW + 4 * DAY),
                grant("synthetic-grant-0", 0, NOW + DAY)]}});
        Ok(crate::http::Response::with_kept(
            answer.to_string().into_bytes(),
            &[(crate::claude_usage::ORGANIZATION_ID, CLAUDE_ORGANIZATION)],
        ))
    }
}

/// Cursor's usage of the current period for the invented Cursor account, in
/// the shape it gave on 2026-11-22: a billing cycle of 30 days that began
/// ten days ago, with the plan's whole share and its two parts.
struct PeriodUsage;

impl Transport for PeriodUsage {
    fn send(&self, _: Request, _: Cancel<'_>) -> Result<crate::http::Response, HttpError> {
        let usage = json!({
            "billingCycleStart": (NOW - 10 * DAY).to_string(),
            "billingCycleEnd": (NOW + 20 * DAY).to_string(),
            "planUsage": {"totalSpend": 840, "includedSpend": 840, "autoPercentUsed": 31.5,
                "apiPercentUsed": 12, "totalPercentUsed": 21},
            "spendLimitUsage": {"pooledLimit": "0", "limitType": "user"},
            "displayThreshold": 200});
        Ok(usage.to_string().into_bytes().into())
    }
}

/// The billing of the invented Grok account, in the shape a free account's
/// gave on 2026-11-22: one weekly period that began two days ago, with the
/// plan's share and the one product that used it. A request with the token
/// of the home "busy" is turned away for 30 seconds.
struct Billing;

impl Transport for Billing {
    fn send(&self, request: Request, _: Cancel<'_>) -> Result<crate::http::Response, HttpError> {
        if request.bearer.is(&grok_token(BUSY_EXPIRES)) {
            return Err(HttpError::Status {
                status: 429,
                retry_after: Some(Duration::from_secs(30)),
            });
        }
        let (start, end) = (iso(NOW - 2 * DAY), iso(NOW + 5 * DAY));
        let billing = json!({"config": {
            "currentPeriod": {"type": "USAGE_PERIOD_TYPE_WEEKLY", "start": start, "end": end},
            "creditUsagePercent": 22.0,
            "productUsage": [{"product": "GrokBuild", "usagePercent": 22.0}],
            "isUnifiedBillingUser": true,
            "prepaidBalance": {"val": 0},
            "topUpMethod": "TOP_UP_METHOD_SAVED_PAYMENT_METHOD",
            "billingPeriodStart": start,
            "billingPeriodEnd": end}});
        Ok(billing.to_string().into_bytes().into())
    }
}

/// The account query service of a monitor on `machine` with usage queries
/// on, whose providers answer at the time `answered` gives.
fn scripted_service(machine: &Machine, answered: fn() -> u64) -> LiveUsageService {
    LiveUsageService::scripted(
        Some(machine.dir.path().into()),
        machine.reader_homes(),
        &PerProvider::default(),
        Arc::new(provider_lines),
        answered,
        |provider| -> Box<dyn Transport> {
            match provider {
                Provider::Antigravity => Box::new(QuotaSummary {
                    requested: answered,
                }),
                Provider::Cursor => Box::new(PeriodUsage),
                Provider::Grok => Box::new(Billing),
                Provider::Claude => Box::new(ClaudeService),
                Provider::Codex => unreachable!("Codex is asked through its executable"),
            }
        },
    )
}

/// The invented processes: the writer and a second CLI of the Claude
/// conversation, the Codex app server and a Codex helper, a Claude desktop
/// process, which is no candidate, the Antigravity ACP server, the Cursor
/// CLI with its worker server and a second Cursor CLI, a Claude CLI that
/// waits for its first prompt ([`WAITING`]), and the Grok TUI ([`GROK`]).
fn processes(style: &Style, project: &str, claude: &Path) -> Vec<Process> {
    let bin = |name: &str| {
        PathBuf::from(if style.windows {
            style.path(&format!(".local/bin/{name}.exe"))
        } else {
            style.path(&format!(".local/bin/{name}"))
        })
    };
    let install = if style.windows {
        style.path(&format!("AppData/Local/{CURSOR_INSTALL}"))
    } else {
        style.path(&format!(".local/share/{CURSOR_INSTALL}"))
    };
    let cursor_node = PathBuf::from(if style.windows {
        format!("{install}\\node.exe")
    } else {
        format!("{install}/node")
    });
    let cursor_script = if style.windows {
        format!("{install}\\index.js")
    } else {
        format!("{install}/index.js")
    };
    let desktop = PathBuf::from(if style.windows {
        style.path("AppData/Local/AnthropicClaude/app-1.0.0/claude.exe")
    } else {
        "/opt/claude-desktop/claude".into()
    });
    let process =
        |pid: u32, n: u64, executable: PathBuf, args: &[&str], started: u64, mib: u64, cpu: f32| {
            Process {
                info: ProcessInfo {
                    key: style.key(pid, n),
                    parent_pid: None,
                    launcher: None,
                    executable,
                    args: args.iter().map(|arg| (*arg).into()).collect(),
                    cwd: Some(PathBuf::from(project)),
                    started_at_ms: started,
                    start_uncertainty_ms: if style.windows { 0 } else { 10 },
                    cpu_percent: None,
                    rss_bytes: mib * 1024 * 1024,
                    suspended: false,
                    provider_home: None,
                },
                cpu,
            }
        };
    let mut writer = process(
        4242,
        11,
        bin("claude"),
        &["claude"],
        NOW - 90 * MIN,
        412,
        23.5,
    );
    let mut reader = process(
        4343,
        22,
        bin("claude"),
        &["claude", "--resume", SESSION],
        NOW - 20 * MIN,
        380,
        0.0,
    );
    let mut waiting = process(
        4444,
        99,
        bin("claude"),
        &["claude"],
        NOW - 30 * MIN,
        190,
        0.0,
    );
    // Their environment names the home they use.
    for cli in [&mut writer, &mut reader, &mut waiting] {
        cli.info.provider_home = Some(crate::model::ProcessHome::Resolved(claude.into()));
    }
    vec![
        writer,
        reader,
        process(
            7700,
            33,
            bin("codex"),
            &["codex", "app-server"],
            NOW - 5 * HOUR,
            340,
            6.8,
        ),
        process(
            7690,
            44,
            bin("codex"),
            &["codex", "daemon"],
            NOW - 5 * HOUR,
            24,
            0.0,
        ),
        process(5100, 5, desktop, &["claude"], NOW - 6 * HOUR, 210, 0.4),
        // T3 Code runs the Antigravity conversation through the ACP server.
        // Only Windows proves which program started it.
        Process {
            info: ProcessInfo {
                parent_pid: Some(3900),
                launcher: style.windows.then(|| "T3 Code.exe".into()),
                ..process(
                    6100,
                    55,
                    bin("agy"),
                    &["agy", "acp"],
                    NOW - 2 * HOUR - MIN,
                    290,
                    3.1,
                )
                .info
            },
            cpu: 3.1,
        },
        // The Cursor CLI, which runs its chat, and the worker server it
        // starts beside itself.
        // Their environment names the Cursor home, which the machine sets.
        process(
            9310,
            66,
            cursor_node.clone(),
            &[&cursor_node.to_string_lossy(), &cursor_script],
            NOW - 45 * MIN,
            310,
            2.4,
        ),
        process(
            9311,
            77,
            cursor_node.clone(),
            &[
                &cursor_node.to_string_lossy(),
                &cursor_script,
                "worker-server",
            ],
            NOW - 45 * MIN,
            118,
            0.3,
        ),
        // A Cursor CLI before its first prompt, which holds no chat file.
        process(
            9330,
            88,
            cursor_node.clone(),
            &[&cursor_node.to_string_lossy(), &cursor_script],
            NOW - 2 * MIN,
            140,
            0.0,
        ),
        waiting,
        process(9410, 110, bin("grok"), &["grok"], NOW - 41 * MIN, 260, 4.2),
    ]
}

/// The index of the Claude CLI that waits for its first prompt among the
/// invented processes.
const WAITING: usize = 9;
/// The index of the Grok TUI among the invented processes.
const GROK: usize = 10;

/// The store of the Cursor chat in the Cursor home `home`.
fn cursor_store(home: &Path) -> PathBuf {
    home.join("chats")
        .join(CURSOR_BUCKET)
        .join(CURSOR_CHAT)
        .join("store.db")
}

/// What one pass of a monitor shows, and its decisions.
pub(super) struct Pass {
    pub(super) snapshot: Snapshot,
    pub(super) verdicts: Vec<Verdict>,
    /// Whether the pass settles, by the collector's rule.
    pub(super) settling: bool,
    /// Whether it came after a gap.
    gap: bool,
    /// When each row wrote its output, by row ID.
    written: HashMap<String, Written>,
}

/// One TTAM process watching the machine: its readers, its account readers
/// and query service, and the collector's own rules for CPU rates, settling
/// and lifecycle events.
pub(super) struct Monitor {
    claude: ClaudeCollector,
    codex: CodexCollector,
    antigravity: AntigravityCollector,
    cursor: CursorCollector,
    grok: GrokCollector,
    history: History,
    /// Per process: the CPU rates of the passes since its first.
    cpu: HashMap<ProcessKey, VecDeque<f32>>,
    sign_ins: SignIns,
    accounts: AccountUsageCollector,
    /// With usage queries on.
    live: Option<LiveUsageService>,
    /// The steady clock at [`NOW`].
    base: Instant,
    /// When the pass before finished.
    finished: Option<u64>,
}

impl Monitor {
    /// A monitor with usage queries on when `answered` gives the time the
    /// providers answer at.
    pub(super) fn new(machine: &Machine, answered: Option<fn() -> u64>) -> Self {
        Self {
            claude: ClaudeCollector::in_domain(machine.domain()),
            codex: CodexCollector::new(),
            antigravity: AntigravityCollector::new(),
            cursor: CursorCollector::new(),
            grok: GrokCollector::new(),
            history: History::default(),
            cpu: HashMap::new(),
            sign_ins: machine.sign_ins(),
            accounts: AccountUsageCollector::with_cache_home(None),
            live: answered.map(|answered| scripted_service(machine, answered)),
            // Ahead of now, so that the passes before NOW have a moment on
            // the steady clock too.
            base: Instant::now() + Duration::from_secs(86_400),
            finished: None,
        }
    }

    /// `at_ms` on both clocks.
    fn moment(&self, at_ms: u64) -> Moment {
        let at = if at_ms >= NOW {
            self.base + Duration::from_millis(at_ms - NOW)
        } else {
            self.base - Duration::from_millis(NOW - at_ms)
        };
        Moment { at_ms, at }
    }

    /// The pass `generation` that finishes at `captured` after
    /// `collection_ms`, over the machine as its timeline stands when the
    /// pass starts, and that may start the account queries `starts` says.
    /// Every query started before has answered by then. The caller adds the
    /// events ([`Self::events`]).
    pub(super) fn pass(
        &mut self,
        machine: &mut Machine,
        generation: u64,
        captured: u64,
        collection_ms: u64,
        starts: Starts,
    ) -> Pass {
        let began = captured - collection_ms;
        let gap = self.finished.is_some_and(|finished| {
            Duration::from_millis(began.saturating_sub(finished)) > crate::collector::DEFAULT_GAP
        });
        machine.until(began);
        let processes: Vec<ProcessInfo> =
            machine.processes.iter().map(|p| p.info.clone()).collect();
        let (statusline, _) = crate::claude_status::read_directory(
            machine.dir.path(),
            &machine.claude.reader,
            &statusline(machine.dir.path()),
            captured,
        );
        let claude =
            self.claude
                .collect_with(&machine.claude.reader, &processes, &statusline, captured);
        let codex = self
            .codex
            .collect(&machine.codex.reader, &processes, &machine.owners);
        let antigravity = self.antigravity.collect(
            &machine.antigravity.reader,
            &processes,
            &Default::default(),
            &machine.agy_owners,
        );
        // A real pass's two steps, as `Sessions::collect` takes them, with
        // the evidence of the machine's platform.
        let store = cursor_store(&machine.cursor.reader.path);
        let mut ownership =
            self.cursor
                .owners_with(&machine.cursor.reader, &processes, |files, candidates| {
                    FileOwners {
                        answers: files
                            .iter()
                            .map(|file| Holders {
                                owners: [machine.cursor_cli]
                                    .into_iter()
                                    .filter(|key| *file == store && candidates.contains(key))
                                    .collect(),
                                complete: true,
                            })
                            .collect(),
                        ..FileOwners::default()
                    }
                });
        for held in &mut ownership.sessions {
            held.evidence = machine.cursor_evidence;
        }
        let mut cursor =
            self.cursor
                .collect(&machine.cursor.reader, &processes, &ownership.sessions);
        cursor.diagnostics.splice(0..0, ownership.diagnostics);
        let events = grok_files::dir(&machine.grok.reader.path, &machine.project, GROK_SESSION)
            .join("events.jsonl");
        let mut ownership =
            self.grok
                .owners_with(&machine.grok.reader, &processes, |files, candidates| {
                    FileOwners {
                        answers: files
                            .iter()
                            .map(|file| Holders {
                                owners: [machine.grok_cli]
                                    .into_iter()
                                    .filter(|key| *file == events && candidates.contains(key))
                                    .collect(),
                                complete: true,
                            })
                            .collect(),
                        ..FileOwners::default()
                    }
                });
        for held in &mut ownership.sessions {
            held.evidence = machine.grok_evidence;
        }
        let mut grok = self
            .grok
            .collect(&machine.grok.reader, &processes, &ownership.sessions);
        grok.diagnostics.splice(0..0, ownership.diagnostics);
        let incomplete = claude.incomplete
            || codex.incomplete
            || antigravity.incomplete
            || cursor.incomplete
            || grok.incomplete;
        let mut s = Snapshot::empty();
        s.generation = generation;
        s.captured_at_ms = captured;
        s.collection_ms = collection_ms;
        s.host = "synthetic-host".into();
        s.load_average = (!machine.style.windows).then_some([0.42, 0.37, 0.31]);
        s.homes = machine.homes();
        s.diagnostics = machine.absent();
        let mut verdicts = Vec::new();
        let mut moved = HashMap::new();
        let mut written = HashMap::new();
        for (place, mut result) in [
            (&machine.claude, claude),
            (&machine.codex, codex),
            (&machine.antigravity, antigravity),
            (&machine.cursor, cursor),
            (&machine.grok, grok),
        ] {
            for mut agent in result.agents {
                let id = relocate(&mut agent, place, machine.style);
                if let Some(output) = result.output_written.remove(&id) {
                    written.insert(agent.id.clone(), output);
                }
                moved.insert(id, agent.id.clone());
                s.agents.push(agent);
            }
            s.diagnostics.extend(result.diagnostics);
            for mut verdict in result.verdicts {
                verdict.home_id.get_or_insert(place.sample.id.clone());
                verdicts.push(verdict);
            }
        }
        for agent in &mut s.agents {
            if let Some(parent) = &mut agent.parent_id {
                *parent = moved[parent.as_str()].clone();
            }
        }
        for verdict in &mut verdicts {
            if let Some(row) = &mut verdict.row_id {
                *row = moved[row.as_str()].clone();
            }
        }
        self.history.settle(&mut s, &mut verdicts);
        let owners: HashSet<ProcessKey> = s.agents.iter().map(|a| a.owner).collect();
        let decided: HashSet<ProcessKey> = s
            .agents
            .iter()
            .chain(&s.promptless)
            .map(|a| a.owner)
            .collect();
        for process in processes.iter().filter(|p| !decided.contains(&p.key)) {
            verdicts.extend(match provider_for_process(process) {
                Some(Provider::Codex) => {
                    self.codex
                        .unowned(process, &[], &[], &mut crate::homes::Looks::default())
                }
                Some(Provider::Cursor) => {
                    let present = std::slice::from_ref(&machine.cursor.reader);
                    self.cursor.unowned(
                        process,
                        present,
                        present,
                        &mut crate::homes::Looks::default(),
                    )
                }
                Some(Provider::Grok) => {
                    let present = std::slice::from_ref(&machine.grok.reader);
                    self.grok.unowned(
                        process,
                        present,
                        present,
                        &mut crate::homes::Looks::default(),
                    )
                }
                Some(provider) => panic!("every {provider:?} candidate of the machine owns a row"),
                None => rejected(process),
            });
        }
        // A scan knows a process's CPU rate from its second look at it on.
        let scanned: Vec<ProcessInfo> = machine
            .processes
            .iter()
            .map(|p| ProcessInfo {
                cpu_percent: self.cpu.contains_key(&p.info.key).then_some(p.cpu),
                ..p.info.clone()
            })
            .collect();
        for process in scanned.iter().filter(|p| owners.contains(&p.key)) {
            s.owners
                .insert(process.key, crate::platform::owner_process(process));
        }
        crate::kill::list_actions(&mut s, &[]);
        hosts(&mut s, &scanned, &[], &owners, &[], &mut self.cpu, gap);
        settle_order(&mut s);
        let now = self.moment(captured);
        let mut looks = crate::homes::Looks::default();
        let (passive, diagnostics) =
            self.accounts
                .collect(&mut self.sign_ins, &machine.reader_homes(), &mut looks, now);
        s.diagnostics.extend(diagnostics);
        let readings = match &mut self.live {
            Some(live) => {
                live.settle();
                live.poll(
                    &mut self.sign_ins,
                    &mut looks,
                    now.at,
                    starts,
                    Admission::AtOnce,
                    &passive,
                    &working(&s.agents),
                )
            }
            None => passive,
        };
        let places = machine.places();
        s.account_usage = readings
            .iter()
            .map(|reading| {
                let mut account = reading.resolve(captured);
                let place = places
                    .iter()
                    .find(|place| {
                        place.sample.provider == account.provider
                            && place.reader.id(account.provider) == account.home_id
                    })
                    .expect("an account entry of a home of the machine");
                account.home_id = place.sample.id.clone();
                account
            })
            .collect();
        self.finished = Some(captured);
        machine.assert_private(&s, &verdicts);
        Pass {
            snapshot: s,
            verdicts,
            settling: crate::collector::settles(generation, gap, incomplete),
            gap,
            written,
        }
    }

    /// What `pass` says against the passes before, by the collector's own
    /// rule: its events, and when the state of each row began.
    pub(super) fn events(&mut self, pass: &mut Pass) {
        let (held, paused) = Default::default();
        self.history
            .record(&mut pass.snapshot, &pass.written, pass.gap, &held, &paused);
    }
}

/// Move `agent` from the home's temporary path to its path in the sample:
/// its home ID and its row ID, which derive from the path by one rule.
/// Returns the row ID the reader gave.
fn relocate(agent: &mut Agent, place: &Place, style: Style) -> String {
    let read = agent.id.clone();
    let base = crate::wire::row_id(&agent.conversation, agent.owner, None);
    let child = read
        .strip_prefix(&base)
        .unwrap_or_else(|| panic!("{read} is no row ID of {base}"))
        .to_owned();
    agent.home_id = place.sample.id.clone();
    agent.conversation.home_id = place.sample.id.clone();
    agent.id = crate::wire::row_id_in(
        style.boot().as_deref(),
        &agent.conversation,
        agent.owner,
        None,
    ) + &child;
    read
}

impl Machine {
    /// Nothing of the temporary directory or the host reaches a sample: not
    /// its path, not a home ID derived from it, not the host's boot, and no
    /// invented secret or account.
    fn assert_private(&self, s: &Snapshot, verdicts: &[Verdict]) {
        self.assert_private_text(&serde_json::to_string(&(s, verdicts)).unwrap());
    }

    fn assert_private_text(&self, text: &str) {
        let root = self.dir.path();
        let mut forms = vec![
            root.display().to_string(),
            root.display().to_string().replace('\\', "/"),
            serde_json::to_string(&root.display().to_string()).unwrap(),
            crate::antigravity_sign_in::tests::TOKEN.into(),
            crate::antigravity_sign_in::tests::EMAIL.into(),
            crate::token_usage::tests::SIGNATURE.into(),
            crate::grok_sign_in::tests::USER.into(),
            CLAUDE_ACCOUNT.into(),
            CLAUDE_ORGANIZATION.into(),
            CLAUDE_TOKEN.into(),
            CODEX_ACCOUNT.into(),
            CODEX_FREE_ACCOUNT.into(),
        ];
        forms.extend(
            self.places()
                .into_iter()
                .map(|place| place.reader.id(place.sample.provider)),
        );
        // Row IDs on a Linux host name its boot.
        forms.extend(crate::platform::boot_namespace().map(String::from));
        for form in forms {
            let form = form.trim_matches('"');
            assert!(!text.contains(form), "the sample holds {form}");
        }
    }
}

/// Write `text` to `path` as the provider does at `at`, its modification
/// time `at`.
fn write(path: &Path, text: &str, at: u64) {
    fs::write(path, text).unwrap();
    touch(path, at);
}

/// Append the record `line` to `path` at `at`.
fn append(path: &Path, line: &str, at: u64) {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{line}").unwrap();
    drop(file);
    touch(path, at);
}

fn touch(path: &Path, at: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(at))
        .unwrap();
}

/// A transcript's assistant record of `call`, of the subagent `agent` when
/// it is one.
fn assistant(call: &Call, at: u64, agent: Option<&str>) -> serde_json::Value {
    let [input, read, write, output] = call.tokens;
    let mut record = json!({"type": "assistant", "sessionId": SESSION, "timestamp": iso(at),
        "message": {"id": call.id, "role": "assistant", "model": call.model,
            "content": [{"type": "text", "text": "Synthetic answer."},
                {"type": "tool_use", "name": call.tool, "input": {}}],
            "usage": {"input_tokens": input, "cache_read_input_tokens": read,
                "cache_creation_input_tokens": write, "output_tokens": output}}});
    if let Some(agent) = agent {
        record["isSidechain"] = json!(true);
        record["agentId"] = json!(agent);
    }
    record
}

/// A subagent transcript's first record: it names the session, the agent
/// and its parent.
fn child_header(id: &str, parent: Option<&str>, at: u64) -> serde_json::Value {
    json!({"type": "user", "isSidechain": true, "sessionId": SESSION, "agentId": id,
        "parentAgentId": parent, "timestamp": iso(at),
        "message": {"role": "user", "content": "Synthetic task."}})
}

fn turn_id(thread: usize, ordinal: i64) -> String {
    format!(
        "019a0000-0000-7000-9000-{:012x}",
        thread as i64 * 0x100 + ordinal
    )
}

/// `ms` as agy writes a moment: RFC 3339 in UTC, to the second.
fn agy_time(ms: u64) -> String {
    let mut at = iso(ms - ms % 1_000);
    at.replace_range(at.len() - 5.., "Z");
    at
}

/// `ms` as Claude Code and Codex write a moment: RFC 3339 in UTC with
/// milliseconds.
fn iso(ms: u64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).unwrap();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        ms % 1_000
    )
}
