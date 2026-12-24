mod records;

use super::super::DAY;
use super::{CLAUDE_FIVE_HOURS, HOUR, MIN, NOW, THREADS, iso};
use serde_json::json;

const EXPLORE: &str = "a1b2c3d4e5f60718";
const SCOUT: &str = "b2c3d4e5f6071829";
const LINT: &str = "d4e5f60718293a4b";

const CHECK: &str = "c3d4e5f60718293a";
const TESTS: &str = "e5f60718293a4b5c";

/// When the Claude status line export last wrote.
const STATUSLINE_AT: u64 = NOW - 2_000;

/// One assistant call of a Claude transcript: its message ID, model, the
/// tool it used and its input, cache read, cache write and output tokens.
#[derive(Clone, Copy)]
pub(super) struct Call {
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
pub(super) struct Turn(u64, u64, u64);

/// Something that happens on the machine. Each step writes what the
/// provider writes at that moment.
pub(super) enum Step {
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
pub(super) fn timeline() -> Vec<(u64, Step)> {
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
