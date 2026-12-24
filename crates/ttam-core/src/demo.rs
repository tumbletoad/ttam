//! Synthetic demo data. Invented values only: no processes, transcripts,
//! homes or account caches are read.
//!
//! One fixture serves `--demo`, the UI golden frames and the review exports.
//! It covers 4 groups and 17 rows, a grandchild, every display state, a
//! conversation shared by two processes, a host process with 3 threads,
//! an Antigravity CLI and an `agy acp` server with a session and its
//! subagent, known, unknown and missing context (green, yellow and red
//! meters, every capacity source, output deltas), 4 usage accounts (live,
//! cached and limited with credits, one expired window, one with a line per
//! model family), 5 helpers, one of them a session with no prompt seen,
//! 2 coverage gaps, an Antigravity coverage note and the lifecycle events of
//! five hours, made from the rows' own times.
//!
//! Row IDs are short synthetic strings rather than the collector's
//! composite form: they are opaque to consumers, and the golden frames
//! depend on them (the spinner phase is derived from the row ID).

use crate::model::*;

/// The frozen clock used by exports and golden frames: 2026-11-11 08:30:00 UTC.
pub const FROZEN_NOW_MS: u64 = 1_794_385_800_000;
/// The user home that the demo's homes and projects are in.
pub const HOME: &str = "/home/demo";

const MB: u64 = 1024 * 1024;
const S: u64 = 1000;
const MIN: u64 = 60 * S;
const HOUR: u64 = 60 * MIN;
const DAY: u64 = 24 * HOUR;

/// The settings of `--demo`, which reads no configuration file and no
/// home, and queries no account.
pub fn config(interval: std::time::Duration) -> crate::settings::Settings {
    crate::settings::Settings {
        homes: PerProvider::default(),
        interval,
        diagnostics: vec![],
        live_usage: Some(false),
        keychain: false,
        requests: true,
        programs: true,
        queries: PerProvider::default(),
    }
}

/// Demo data relative to the current time, so ages in `--demo` start fresh.
pub fn snapshot() -> Snapshot {
    snapshot_at(now_ms())
}

fn key(pid: u32) -> ProcessKey {
    ProcessKey {
        pid,
        started: 7_000 + u64::from(pid),
    }
}

/// A context window and where its size came from.
type Window = (u64, &'static str);

/// The demo's configured homes: label and synthetic POSIX path.
const HOMES: [(Provider, &str, &str); 4] = [
    (Provider::Claude, "claude", "/home/demo/.claude"),
    (Provider::Codex, "codex-work", "/home/demo/.codex-work"),
    (
        Provider::Codex,
        "codex-personal",
        "/home/demo/.codex-personal",
    ),
    (
        Provider::Antigravity,
        "antigravity-cli",
        "/home/demo/.gemini/antigravity-cli",
    ),
];

fn home_id(provider: Provider, label: &str) -> String {
    let (_, _, path) = HOMES
        .iter()
        .find(|(p, l, _)| *p == provider && *l == label)
        .expect("demo rows use configured homes");
    crate::wire::home_id_in_style(provider, path, false)
}

/// An invented usage window, its kind from its length.
pub fn window(
    scope: Option<&str>,
    used_percent: f64,
    minutes: u64,
    resets_at_ms: Option<u64>,
    observed_at_ms: u64,
) -> UsageWindow {
    UsageWindow {
        scope: scope.map(str::to_owned),
        kind: WindowKind::of_minutes(minutes),
        label: None,
        used_percent,
        window_minutes: Some(minutes),
        resets_at_ms,
        limited: None,
        observed_at_ms,
        earlier: None,
    }
}

/// The row whose conversation a row belongs to. Claude children run inside
/// their root's conversation, and the reader shares dev-72's conversation.
/// Codex child threads and Antigravity subagents are their own
/// conversations.
fn conversation_owner<'a>(rows: &'a [Row], row: &'a Row) -> &'a Row {
    let by_id = |id: &str| rows.iter().find(|r| r.id == id).expect("demo parent");
    match (row.provider, row.parent, row.id) {
        (_, _, "claude-dev-72-reader") => by_id("claude-dev-72"),
        (Provider::Claude, Some(parent), _) => conversation_owner(rows, by_id(parent)),
        _ => row,
    }
}

struct Row {
    id: &'static str,
    provider: Provider,
    profile: &'static str,
    name: &'static str,
    agent_type: Option<&'static str>,
    parent: Option<&'static str>,
    pid: u32,
    liveness: Liveness,
    activity: Activity,
    activity_source: &'static str,
    /// How long it has been so, where that is known.
    since: Option<u64>,
    project: &'static str,
    surface: Option<&'static str>,
    model: &'static str,
    effort: Option<&'static str>,
    last: Option<(u64, Option<&'static str>)>,
    /// How long ago the row began, where something dates it.
    up: Option<u64>,
    /// Tokens, capacity with its source, and the context source.
    context: Option<(u64, Option<Window>, &'static str)>,
    out: Option<u64>,
}

fn rows() -> Vec<Row> {
    use Activity::*;
    use Liveness::*;
    use Provider::*;
    let claude = "persisted session registration status";
    let child = "provider-reported subagent transcript";
    let rollout = "rollout turn events";
    let claude_ctx = "newest assistant call in the transcript";
    let codex_ctx = "rollout token_count last_token_usage";
    let agy_ctx = "agy transcript: input and cache-read tokens of the newest model call";
    // Capacity sources, worded as the providers record them.
    let status_line = "statusline cache context_window_size for this session";
    let opus_table = "documented model table: claude-opus-5-5 (2026-11)";
    let codex_window = "Codex token_count.info.model_context_window (same reading)";
    vec![
        Row {
            id: "claude-ttam-ui",
            provider: Claude,
            profile: "claude",
            name: "ttam-ui",
            agent_type: None,
            parent: None,
            pid: 41230,
            liveness: Confirmed,
            activity: Working,
            activity_source: claude,
            since: Some(26 * MIN),
            project: WORKTREE,
            surface: Some("t3-code"),
            model: "claude-opus-5-5",
            effort: Some("high"),
            last: Some((3 * S, Some("Edit"))),
            up: Some(HOUR + 12 * MIN),
            context: Some((182_400, Some((1_000_000, status_line)), claude_ctx)),
            out: Some(12_400),
        },
        Row {
            id: "claude-ttam-ui-explore",
            provider: Claude,
            profile: "claude",
            name: "Audit renderer parity",
            agent_type: Some("Explore"),
            parent: Some("claude-ttam-ui"),
            pid: 41230,
            liveness: Reported,
            activity: Working,
            activity_source: child,
            since: Some(10 * MIN),
            project: WORKTREE,
            surface: None,
            model: "claude-opus-5-5",
            effort: Some("high"),
            last: Some((S, Some("Read"))),
            up: Some(10 * MIN),
            context: Some((64_000, Some((1_000_000, opus_table)), claude_ctx)),
            out: Some(3_100),
        },
        Row {
            id: "claude-ttam-ui-scout",
            provider: Claude,
            profile: "claude",
            name: "scan fixtures",
            agent_type: Some("scout"),
            parent: Some("claude-ttam-ui-explore"),
            pid: 41230,
            liveness: Reported,
            activity: Working,
            activity_source: child,
            since: Some(4 * MIN),
            project: WORKTREE,
            surface: None,
            model: "claude-haiku-5-5",
            effort: Some("low"),
            last: Some((S, Some("Grep"))),
            up: Some(4 * MIN),
            context: Some((18_200, Some((200_000, status_line)), claude_ctx)),
            out: Some(900),
        },
        Row {
            id: "claude-ttam-ui-general",
            provider: Claude,
            profile: "claude",
            name: "Check resize behaviour",
            agent_type: Some("general-purpose"),
            parent: Some("claude-ttam-ui"),
            pid: 41230,
            liveness: Reported,
            activity: Working,
            activity_source: child,
            since: Some(25 * MIN),
            project: WORKTREE,
            surface: None,
            model: "claude-opus-5-5",
            effort: Some("high"),
            last: Some((18 * MIN, Some("Bash"))),
            up: Some(25 * MIN),
            context: Some((41_000, Some((1_000_000, opus_table)), claude_ctx)),
            out: None,
        },
        Row {
            id: "claude-dev-72",
            provider: Claude,
            profile: "claude",
            name: "dev-72",
            agent_type: None,
            parent: None,
            pid: 3812,
            liveness: Confirmed,
            activity: Idle,
            activity_source: claude,
            since: Some(12 * HOUR),
            project: "~/Dev",
            surface: Some("cli"),
            model: "claude-opus-5-5",
            effort: Some("high"),
            last: Some((12 * HOUR, Some("Bash"))),
            up: Some(DAY + 12 * HOUR),
            context: Some((646_000, Some((1_000_000, opus_table)), claude_ctx)),
            out: Some(0),
        },
        Row {
            id: "claude-sdk-docs",
            provider: Claude,
            profile: "claude",
            name: "sdk-docs-6f",
            agent_type: None,
            parent: None,
            pid: 5520,
            liveness: Confirmed,
            activity: Waiting,
            activity_source: claude,
            since: Some(12 * MIN),
            project: "~/Dev/Bookstore/docs/sdk/reference",
            surface: Some("sdk-ts"),
            model: "claude-sonnet-5-5",
            effort: Some("medium"),
            last: Some((12 * MIN, Some("mcp__playwright__browser_snapshot"))),
            up: Some(45 * MIN),
            context: Some((185_000, Some((1_000_000, status_line)), claude_ctx)),
            out: Some(2_200),
        },
        Row {
            id: "claude-notes",
            provider: Claude,
            profile: "claude",
            name: "notes",
            agent_type: None,
            parent: None,
            pid: 5120,
            liveness: Confirmed,
            activity: Suspended,
            activity_source: "process stopped (SIGSTOP)",
            since: Some(2 * HOUR),
            project: "~/notes",
            surface: Some("cli"),
            model: "claude-haiku-5-5",
            effort: Some("low"),
            last: Some((2 * HOUR, Some("Write"))),
            up: Some(2 * HOUR + 30 * MIN),
            context: Some((12_000, Some((200_000, status_line)), claude_ctx)),
            out: Some(0),
        },
        Row {
            id: "claude-dev-72-reader",
            provider: Claude,
            profile: "claude",
            name: "dev-72",
            agent_type: None,
            parent: None,
            pid: 6001,
            liveness: Confirmed,
            activity: Waiting,
            activity_source: claude,
            since: Some(28 * MIN),
            project: "~/Dev",
            surface: Some("cli"),
            model: "claude-opus-5-5",
            effort: Some("high"),
            last: None,
            up: Some(30 * MIN),
            context: None,
            out: None,
        },
        Row {
            id: "codex-personal-garden",
            provider: Codex,
            profile: "codex-personal",
            name: "Garden planner",
            agent_type: None,
            parent: None,
            pid: 9001,
            liveness: Confirmed,
            activity: Failed,
            activity_source: crate::providers::codex::TURN_STATUS,
            since: Some(50 * MIN),
            project: "~/Projects/garden",
            surface: Some("cli"),
            model: "gpt-6.1",
            effort: Some("medium"),
            last: Some((50 * MIN, Some("apply_patch"))),
            up: Some(HOUR + 20 * MIN),
            context: Some((80_000, None, codex_ctx)),
            out: None,
        },
        Row {
            id: "codex-work-api",
            provider: Codex,
            profile: "codex-work",
            name: "API documentation",
            agent_type: None,
            parent: None,
            pid: 7801,
            liveness: Confirmed,
            activity: Working,
            activity_source: rollout,
            since: Some(9 * MIN),
            project: "~/Dev/api",
            surface: Some("t3-code"),
            model: "gpt-6.1-sol",
            effort: Some("high"),
            last: Some((2 * S, Some("fileChange"))),
            up: Some(HOUR + 30 * MIN),
            context: Some((121_000, Some((400_000, codex_window)), codex_ctx)),
            out: Some(8_700),
        },
        Row {
            id: "codex-work-api-explorer",
            provider: Codex,
            profile: "codex-work",
            name: "Map endpoints",
            agent_type: Some("explorer"),
            parent: Some("codex-work-api"),
            pid: 7801,
            liveness: Confirmed,
            activity: Working,
            activity_source: rollout,
            since: Some(5 * MIN),
            project: "~/Dev/api",
            surface: Some("t3-code"),
            model: "gpt-6.1-sol",
            effort: Some("medium"),
            last: Some((4 * S, Some("commandExecution"))),
            up: Some(5 * MIN),
            context: Some((33_000, Some((400_000, codex_window)), codex_ctx)),
            out: None,
        },
        Row {
            id: "codex-work-bluetooth",
            provider: Codex,
            profile: "codex-work",
            name: "Debug Bluetooth pairing",
            agent_type: None,
            parent: None,
            pid: 7700,
            liveness: Confirmed,
            activity: Idle,
            activity_source: rollout,
            since: Some(3 * HOUR + 57 * MIN),
            project: "~/Dev/firmware",
            surface: Some("cli"),
            model: "gpt-6.1-sol",
            effort: Some("xhigh"),
            last: Some((3 * HOUR + 57 * MIN, Some("commandExecution"))),
            up: Some(4 * HOUR + 10 * MIN),
            context: Some((50_000, Some((400_000, codex_window)), codex_ctx)),
            out: Some(5_100),
        },
        Row {
            id: "codex-work-release",
            provider: Codex,
            profile: "codex-work",
            name: "Release checklist",
            agent_type: None,
            parent: None,
            pid: 7700,
            liveness: Confirmed,
            activity: Shell,
            activity_source: "rollout user shell command",
            since: Some(3 * MIN),
            project: "~/Dev/release",
            surface: Some("exec"),
            model: "gpt-6.1-sol",
            effort: Some("medium"),
            last: Some((S, Some("commandExecution"))),
            up: Some(7 * MIN),
            context: Some((372_000, Some((400_000, codex_window)), codex_ctx)),
            out: None,
        },
        Row {
            id: "codex-work-migration",
            provider: Codex,
            profile: "codex-work",
            name: "Old migration plan",
            agent_type: None,
            parent: None,
            pid: 7700,
            liveness: Confirmed,
            activity: Unknown,
            activity_source: "exact live owner; turn state unavailable",
            since: None,
            project: "~/Dev/api",
            surface: Some("app-server"),
            model: "gpt-6.1-sol",
            effort: Some("high"),
            last: Some((DAY, None)),
            up: Some(DAY + HOUR),
            context: None,
            out: None,
        },
        // The Antigravity reader gives no effort, version or context window.
        // A CLI's row is up as long as its process and a subagent since its
        // transcript's first record. Nothing dates when the ACP server took
        // up a session it serves.
        Row {
            id: "agy-uploader",
            provider: Antigravity,
            profile: "antigravity-cli",
            name: "Fix the flaky upload test",
            agent_type: None,
            parent: None,
            pid: 8420,
            liveness: Confirmed,
            activity: Idle,
            activity_source: "agy summary status \"CASCADE_RUN_STATUS_IDLE\", not_fully_idle 0, \
                 killed 0; newest step done",
            since: Some(6 * MIN),
            project: "~/Dev/uploader",
            surface: Some("cli"),
            model: "gemini-4-pro",
            effort: None,
            last: Some((6 * MIN, Some("run_command"))),
            up: Some(2 * HOUR + 40 * MIN),
            context: Some((58_000, None, agy_ctx)),
            out: Some(2_600),
        },
        Row {
            id: "agy-atlas",
            provider: Antigravity,
            profile: "antigravity-cli",
            name: "Port the tile cache to Rust",
            agent_type: None,
            parent: None,
            pid: 8810,
            liveness: Confirmed,
            activity: Working,
            activity_source: "agy's newest step is running",
            since: Some(4 * MIN),
            project: "~/Projects/atlas",
            surface: Some("t3-code"),
            model: "gemini-4-pro",
            effort: None,
            last: Some((12 * S, Some("run_command"))),
            up: None,
            context: Some((96_400, None, agy_ctx)),
            out: Some(4_300),
        },
        Row {
            id: "agy-atlas-reviewer",
            provider: Antigravity,
            profile: "antigravity-cli",
            name: "Review the cache eviction",
            agent_type: Some("Reviewer"),
            parent: Some("agy-atlas"),
            pid: 8810,
            liveness: Confirmed,
            activity: Working,
            activity_source: "agy's newest step, a run_command call, is running",
            since: Some(3 * MIN),
            project: "~/Projects/atlas",
            surface: Some("t3-code"),
            model: "gemini-4-flash",
            effort: None,
            last: Some((2 * S, Some("run_command"))),
            up: Some(3 * MIN),
            context: Some((31_800, None, agy_ctx)),
            out: Some(1_200),
        },
    ]
}

/// The branch that the demo's repository around `path` has checked out.
fn demo_branch(path: &str) -> Option<String> {
    let repositories = [
        (WORKTREE, "feature/wide-layout"),
        ("~/Projects/garden", "main"),
        ("~/Projects/atlas", "rust-tile-cache"),
        ("~/Dev/Bookstore", "main"),
        ("~/Dev/api", "docs/openapi"),
        ("~/Dev/firmware", "fix/pairing-timeout"),
        ("~/Dev/release", "release/1.4"),
        ("~/Dev/uploader", "fix/flaky-upload"),
        ("~/Dev/billing", "main"),
        ("~/Dev/atlas", "release/1.4"),
    ];
    let mut of = repositories.iter().filter(|(top, _)| path.starts_with(top));
    of.next().map(|&(_, branch)| branch.into())
}

/// The folder of a session that T3 Code runs in a worktree of its own.
const WORKTREE: &str = "~/.t3/worktrees/ttam/t3-5e1f0c2d";

/// The evidence a provider records for a demo row's surface, worded as the
/// providers do.
fn demo_surface_source(provider: Provider, surface: &str) -> String {
    match (provider, surface) {
        (Provider::Claude, _) => format!("Claude session registration entrypoint {surface:?}"),
        (Provider::Codex, "app-server") => "Codex thread row source \"vscode\", which the \
             app-server writes for every client; no originator"
            .into(),
        (Provider::Codex, "t3-code") => "Codex thread row originator \"T3 Code\"".into(),
        (Provider::Codex, "exec") => "Codex thread row originator \"codex_exec\"".into(),
        (Provider::Codex, _) => "Codex thread row originator \"codex-tui\"".into(),
        (Provider::Antigravity, "cli") => "agy process without a subcommand".into(),
        (Provider::Antigravity, _) => format!("agy acp server started by {surface:?}"),
        // The demo has no Cursor or Grok row: `with_providers_at` writes its
        // own.
        (Provider::Cursor | Provider::Grok, _) => String::new(),
    }
}

/// How a demo row's process was tied to it.
fn demo_evidence(row: &Row) -> &'static str {
    match (row.provider, row.liveness, row.activity) {
        (_, Liveness::Reported, _) => {
            "provider subagent metadata under a verified parent (synthetic)"
        }
        // agy lets an idle conversation's database go; the CLI keeps its
        // presence lock.
        (Provider::Antigravity, _, Activity::Idle) => {
            "open presence lock and exact process start identity (synthetic)"
        }
        (Provider::Antigravity, _, _) => {
            "open conversation database and exact process start identity (synthetic)"
        }
        _ => "exact process start identity and session registration (synthetic)",
    }
}

/// The terminal demo's pass after `last`, at `now`: the fixture made again
/// at `now`, so that each pass begins with the ages that the demo intends, as
/// each pass of `ttam web --demo` does.
pub fn next_at(last: &Snapshot, now: u64) -> Snapshot {
    let mut snapshot = snapshot_at(now);
    snapshot.generation = last.generation + 1;
    snapshot
}

/// The demo fixture with every timestamp relative to `now`.
pub fn snapshot_at(now: u64) -> Snapshot {
    let mut s = Snapshot::empty();
    s.captured_at_ms = now;
    s.generation = 1834;
    s.collection_ms = 38;
    s.host = "demo-host".into();
    s.load_average = Some([1.34, 2.31, 6.54]);
    s.homes = HOMES
        .iter()
        .map(|&(provider, label, path)| HomeInfo {
            id: crate::wire::home_id_in_style(provider, path, false),
            provider,
            label: label.into(),
            path: path.into(),
            present: Some(true),
        })
        .collect();
    let ago = |ms: u64| now.saturating_sub(ms);
    let rows = rows();
    for row in &rows {
        let mut usage = Usage::default();
        if let Some((tokens, capacity, source)) = row.context {
            usage.context_tokens = Some(tokens);
            usage.context_capacity = capacity.map(|(window, _)| window);
            usage.context_capacity_source = capacity.map(|(_, from)| from.into());
            usage.context_source = Some(source.into());
            usage.context_observed_at_ms = row.last.map(|(age, _)| ago(age));
        }
        usage.output_since_start = row.out;
        match row.provider {
            Provider::Codex => {
                usage.stored_total_tokens = row.context.map(|(tokens, _, _)| tokens * 9);
                usage.source = Some("Codex threads.tokens_used stored cumulative total".into());
            }
            Provider::Claude if row.context.is_some() => {
                usage.source = Some("transcript per-message deduplicated request totals".into());
            }
            Provider::Claude | Provider::Antigravity | Provider::Cursor | Provider::Grok => {}
        }
        let mut notes = Vec::new();
        match row.id {
            "claude-dev-72-reader" => notes
                .push("Conversation transcript accounted to likely writer PID 3812.".to_owned()),
            "claude-dev-72" => notes.push(
                "Registration status is older than 5 minutes; it is not generation telemetry."
                    .to_owned(),
            ),
            "codex-work-migration" => notes
                .push("No persisted turn state for this thread; activity is unknown.".to_owned()),
            "claude-ttam-ui-general" => notes.push(
                "Native completion flag absent; the provider still lists this run.".to_owned(),
            ),
            "agy-atlas" => notes.push(
                "When its process took up this session is recorded nowhere TTAM reads, so its uptime is unknown."
                    .to_owned(),
            ),
            _ => {}
        }
        notes.push("Synthetic demo row.".to_owned());
        let owner = conversation_owner(&rows, row);
        let conversation = Conversation::new(
            row.provider,
            home_id(row.provider, row.profile),
            format!(
                "{:08x}-demo-4c1e-9a7b-{:012x}",
                fnv(owner.id),
                fnv(owner.name)
            ),
        );
        let child = row.provider == Provider::Claude && row.parent.is_some();
        s.agents.push(Agent {
            liveness: row.liveness,
            actions: &[],
            id: row.id.into(),
            kind: if child {
                RowKind::Subagent
            } else {
                RowKind::Session
            },
            home_id: conversation.home_id.clone(),
            conversation,
            child_id: child.then(|| format!("a{:016x}", fnv(row.id))),
            provider: row.provider,
            profile: row.profile.into(),
            name: row.name.into(),
            parent_id: row.parent.map(str::to_owned),
            owner: key(row.pid),
            activity: row.activity,
            activity_source: row.activity_source.into(),
            failure: (row.activity == Activity::Failed).then_some(TurnFailure::UsageLimit),
            error_id: None,
            waiting_for: (row.activity == Activity::Waiting).then_some(match row.last {
                Some(_) => WaitingFor::Approval,
                None => WaitingFor::Question,
            }),
            activity_since_ms: row.since.map(ago),
            timeline: Vec::new(),
            evidence: demo_evidence(row).into(),
            project: Some(row.project.into()),
            branch: demo_branch(row.project),
            worktree_of: (row.project == WORKTREE).then(|| "~/Projects/ttam".into()),
            surface: row.surface.map(str::to_owned),
            surface_source: row
                .surface
                .map(|surface| demo_surface_source(row.provider, surface)),
            model: Some(row.model.into()),
            effort: row.effort.map(str::to_owned),
            version: match row.provider {
                Provider::Claude => Some("2.1.311".into()),
                Provider::Codex => Some("0.167.0".into()),
                Provider::Antigravity | Provider::Cursor | Provider::Grok => None,
            },
            agent_type: row.agent_type.map(str::to_owned),
            shared_with: (row.id == "claude-dev-72-reader").then(|| key(3812)),
            last_activity_ms: row.last.map(|(age, _)| ago(age)),
            last_tool: row.last.and_then(|(_, tool)| tool.map(str::to_owned)),
            started_at_ms: row.up.map(ago),
            usage,
            notes,
            prompt: crate::model::Prompt::Seen,
        });
    }
    for (pid, cpu, rss, history) in [
        (
            41230,
            23.4,
            412,
            &[
                3.0, 8.0, 12.0, 30.0, 22.0, 18.0, 26.0, 40.0, 31.0, 24.0, 19.0, 23.4,
            ][..],
        ),
        (3812, 0.0, 380, &[0.0; 12][..]),
        (5520, 2.1, 290, &[1.0, 4.0, 2.0, 2.0, 3.0, 1.0, 2.1][..]),
        (5120, 0.0, 150, &[0.4, 0.0, 0.0][..]),
        (6001, 0.1, 210, &[0.0, 0.1][..]),
        (9001, 0.4, 170, &[0.0, 1.0, 0.4][..]),
        (7801, 6.8, 220, &[2.0, 5.0, 9.0, 4.0, 7.0, 8.0, 6.8][..]),
        (7700, 1.2, 340, &[0.8, 1.5, 3.9, 1.1, 1.2][..]),
        (8420, 0.0, 160, &[0.3, 0.0, 0.0, 0.0][..]),
        (8810, 4.6, 270, &[1.2, 3.4, 5.8, 4.1, 6.2, 4.6][..]),
    ] {
        s.resources.push(ResourceUsage {
            owner: key(pid),
            cpu_percent: Some(cpu),
            rss_bytes: rss * MB,
            cpu_history: history.to_vec(),
        });
    }
    // App servers host the VS Code thread and the three threads of 7700,
    // and an `agy acp` server the session T3 Code started and its subagent.
    for agent in &s.agents {
        let owner = match agent.owner.pid {
            7700 | 7801 => crate::model::OwnerProcess::host("Codex app server"),
            8810 => crate::model::OwnerProcess::host("Antigravity ACP server"),
            _ => crate::model::OwnerProcess::cli(agent.provider),
        };
        s.owners.insert(agent.owner, owner);
    }
    for (pid, label, detail, provider, rss) in [
        (
            7802,
            "Codex app server",
            Some("VS Code · no loaded threads"),
            Provider::Codex,
            260,
        ),
        (7690, "Codex daemon supervisor", None, Provider::Codex, 24),
        (7740, "Codex node launcher", None, Provider::Codex, 52),
        (
            4410,
            "Claude CLI",
            Some("no session registration"),
            Provider::Claude,
            96,
        ),
        (
            4420,
            "Claude CLI",
            Some("no prompt seen, sdk-cli session"),
            Provider::Claude,
            188,
        ),
    ] {
        s.helpers.push(Helper {
            owner: key(pid),
            label: label.into(),
            detail: detail.map(str::to_owned),
            provider: Some(provider),
            cpu_percent: Some(0.0),
            rss_bytes: rss * MB,
        });
    }
    s.diagnostics = vec![
        Diagnostic::info(
            "demo",
            "Synthetic data. No agent files or processes were read.",
        ),
        Diagnostic::warning(
            "claude",
            "1 workflow member has an unverified transcript identity; it is omitted.",
        ),
        Diagnostic::warning(
            "codex:codex-work",
            "1 loaded thread has no persisted turn state; its activity is unknown.",
        ),
        Diagnostic::info(
            "account_usage",
            "Live usage is off here; this reading comes from cached usage.",
        ),
        Diagnostic::info(
            "antigravity:antigravity-cli",
            "Idle sessions of 1 agy acp process are not shown: agy lets an idle \
             conversation go after about 30 seconds, and an ACP session leaves nothing else \
             that ties it to its process.",
        ),
    ];
    s.account_usage = vec![
        AccountUsage {
            provider: Provider::Claude,
            home_id: home_id(Provider::Claude, "claude"),
            profile: "claude".into(),
            same_account: None,
            plan: Some("Max 20x".into()),
            windows: vec![
                window(None, 6.0, 300, Some(now + 2 * HOUR + 26 * MIN), ago(2 * S)),
                window(
                    None,
                    36.0,
                    10_080,
                    Some(now + 2 * DAY + 18 * HOUR),
                    ago(2 * S),
                ),
                window(
                    Some("Fable"),
                    58.0,
                    10_080,
                    Some(now + 2 * DAY + 18 * HOUR),
                    ago(2 * S),
                ),
            ],
            observed_at_ms: Some(ago(2 * S)),
            source: crate::claude_usage::SOURCE.into(),
            note: None,
            status: AccountStatus {
                live: true,
                extra_usage: Some("extra usage 12%".into()),
                ..AccountStatus::default()
            },
            reset_credits: Some(ResetCredits {
                reading: Some(Resets {
                    available: 2,
                    next_expires_at_ms: Some(now + 4 * DAY + 6 * HOUR),
                    observed_at_ms: ago(40 * S),
                }),
                ..ResetCredits::default()
            }),
            output: None,
            sign_in: None,
        },
        AccountUsage {
            provider: Provider::Codex,
            home_id: home_id(Provider::Codex, "codex-work"),
            profile: "codex-work".into(),
            same_account: None,
            plan: Some("business".into()),
            windows: vec![
                // The window restarted after this cached reading.
                window(None, 88.0, 300, Some(ago(20 * MIN)), ago(3 * HOUR)),
                window(None, 71.0, 10_080, Some(now + 4 * DAY), ago(3 * HOUR)),
            ],
            observed_at_ms: Some(ago(3 * HOUR)),
            source: "cached Codex rollout rate_limits".into(),
            note: Some("Cached observation; current limits may differ.".into()),
            status: AccountStatus::default(),
            reset_credits: None,
            output: None,
            sign_in: None,
        },
        AccountUsage {
            provider: Provider::Codex,
            home_id: home_id(Provider::Codex, "codex-personal"),
            profile: "codex-personal".into(),
            same_account: None,
            plan: Some("plus".into()),
            windows: vec![UsageWindow {
                limited: Some("weekly".into()),
                ..window(
                    None,
                    100.0,
                    10_080,
                    Some(now + 5 * DAY + 15 * HOUR),
                    ago(MIN),
                )
            }],
            observed_at_ms: Some(ago(MIN)),
            source: crate::live_usage::CODEX_LIVE_SOURCE.into(),
            note: None,
            status: AccountStatus {
                live: true,
                limited: Some("weekly".into()),
                limit_from_window: true,
                credits: Some(Credits {
                    has_credits: true,
                    unlimited: false,
                    balance: Some("1,200".into()),
                }),
                ..AccountStatus::default()
            },
            reset_credits: None,
            output: None,
            sign_in: None,
        },
        AccountUsage {
            provider: Provider::Antigravity,
            home_id: home_id(Provider::Antigravity, "antigravity-cli"),
            profile: "antigravity-cli".into(),
            same_account: None,
            plan: None,
            windows: vec![
                // Used faster over the last hour than before it.
                UsageWindow {
                    earlier: Some(EarlierShare {
                        used_percent: 14.0,
                        observed_at_ms: ago(54 * MIN + 20 * S),
                    }),
                    ..window(
                        Some("Gemini Models"),
                        40.0,
                        300,
                        Some(now + 3 * HOUR + 10 * MIN),
                        ago(20 * S),
                    )
                },
                window(
                    Some("Gemini Models"),
                    30.0,
                    10_080,
                    Some(now + 6 * DAY),
                    ago(20 * S),
                ),
                // Untouched: no reset.
                window(Some("Claude and GPT models"), 0.0, 300, None, ago(20 * S)),
                window(
                    Some("Claude and GPT models"),
                    0.0,
                    10_080,
                    None,
                    ago(20 * S),
                ),
                window(Some("Gemini 4 Argon"), 0.0, 10_080, None, ago(20 * S)),
            ],
            observed_at_ms: Some(ago(20 * S)),
            source: "live Antigravity quota summary".into(),
            note: None,
            status: AccountStatus {
                live: true,
                ..AccountStatus::default()
            },
            reset_credits: None,
            output: None,
            sign_in: None,
        },
    ];
    finish(&mut s, now);
    s
}

fn finish(s: &mut Snapshot, now: u64) {
    crate::kill::list_actions(s, &[]);
    set_history(s, now);
}

/// What a TTAM that has run for five hours knows of the past: the last hour of
/// each row, and as events each row that began since, each wait and stop in
/// those hours, and three sessions that ended.
fn set_history(s: &mut Snapshot, now: u64) {
    let opened = now.saturating_sub(5 * HOUR);
    s.events.clear();
    for agent in &mut s.agents {
        agent.timeline = last_hour(agent, now);
        agent.usage.output_last_hour = None;
        agent.usage.output_counted_since_ms = agent
            .usage
            .output_since_start
            .map(|_| opened.max(agent.started_at_ms.unwrap_or(0)));
        let mut push = |at_ms, kind, message| {
            s.events.push(Event {
                at_ms,
                message,
                kind,
                provider: Some(agent.provider),
                label: agent.name.clone(),
                row_id: Some(agent.id.clone()),
                model: agent.model.clone(),
                effort: agent.effort.clone(),
            });
        };
        let name = &agent.name;
        if let Some(at) = agent.started_at_ms.filter(|&at| at >= opened) {
            push(at, EventKind::Started, format!("Observed {name}"));
        }
        for Stretch {
            activity, since_ms, ..
        } in &agent.timeline
        {
            if activity.is_event() {
                let state = activity.label();
                push(*since_ms, EventKind::State, format!("{name}: {state}"));
            }
        }
    }
    use Activity::{Idle, Working};
    // Of those that ended in the last hour: the folder, the states since so
    // many minutes ago, and the output.
    type Hour = (&'static str, &'static [(Activity, u64)], u64);
    let ended: [(_, _, _, _, _, Option<Hour>); 3] = [
        // An idle ACP session that agy let go. It never reported a model.
        (
            9 * MIN,
            Provider::Antigravity,
            "Draft the tile format notes",
            None,
            None,
            Some((
                "~/Projects/atlas",
                &[(Working, 52), (Idle, 44), (Working, 31), (Idle, 24)],
                3_100,
            )),
        ),
        (
            15 * MIN,
            Provider::Claude,
            "Lint the workspace",
            Some("claude-sonnet-5-5"),
            Some("medium"),
            Some(("~/Dev/tools", &[(Working, 26), (Idle, 17)], 2_400)),
        ),
        (
            2 * HOUR + 18 * MIN,
            Provider::Codex,
            "Nightly import",
            Some("gpt-6.1-sol"),
            Some("high"),
            None,
        ),
    ];
    s.ended_sessions.clear();
    for (age, provider, name, model, effort, hour) in ended {
        if let Some((project, states, wrote)) = hour
            && let Some(home) = s.agents.iter().find(|agent| agent.provider == provider)
        {
            let begun = now.saturating_sub(states[0].1 * MIN);
            s.ended_sessions.push(EndedSession {
                row_id: name.to_lowercase().replace(' ', "-"),
                provider,
                home_id: home.home_id.clone(),
                name: name.into(),
                project: Some(project.into()),
                worktree_of: None,
                last_seen_ms: now.saturating_sub(age),
                timeline: states
                    .iter()
                    .map(|&(activity, ago)| Stretch::new(activity, now.saturating_sub(ago * MIN)))
                    .collect(),
                output_last_hour: Some(wrote),
                output_counted_since_ms: Some(begun),
            });
        }
        s.events.push(Event {
            at_ms: now.saturating_sub(age),
            message: format!("No longer observed: {name}"),
            kind: EventKind::Ended,
            provider: Some(provider),
            label: name.into(),
            row_id: None,
            model: model.map(Into::into),
            effort: effort.map(Into::into),
        });
    }
    // Newest first, as the collector stores them.
    s.events.sort_by_key(|event| std::cmp::Reverse(event.at_ms));
    // A row that worked in the hour wrote its output there. A child row comes
    // after its parent.
    for index in (0..s.agents.len()).rev() {
        let agent = &mut s.agents[index];
        let Some(out) = agent.usage.output_since_start else {
            continue;
        };
        let worked = agent
            .timeline
            .iter()
            .any(|s| s.activity == Activity::Working);
        let below = agent.usage.output_last_hour.unwrap_or(0);
        let wrote = below + if worked { out } else { 0 };
        agent.usage.output_last_hour = Some(wrote);
        let parent = agent.parent_id.clone();
        if let Some(parent) = s.agents.iter_mut().find(|a| Some(&a.id) == parent.as_ref()) {
            *parent.usage.output_last_hour.get_or_insert(0) += wrote;
        }
    }
    for account in &mut s.account_usage {
        let home = &account.home_id;
        let open = s.agents.iter().filter(|a| a.parent_id.is_none());
        let open = open.map(|a| (&a.home_id, &a.id, a.usage.output_last_hour));
        let ended = s.ended_sessions.iter();
        let ended = ended.map(|e| (&e.home_id, &e.row_id, e.output_last_hour));
        let wrote: Vec<_> = open
            .chain(ended)
            .filter(|(at, ..)| *at == home)
            .filter_map(|(_, id, wrote)| Some((id.as_str(), wrote?)))
            .collect();
        account.output = (!wrote.is_empty()).then(|| AccountOutput::new(wrote, opened));
    }
}

/// The demo with three more Antigravity accounts, a Cursor and a Grok account
/// beside its own: one Antigravity account whose saved sign-in has expired
/// since its last reading, one whose sign-in expired before any reading, and
/// one whose sign-in names no account; the Cursor account read live, with its
/// plan's monthly share and its two parts, and a Cursor CLI session with its
/// worker server, beside a CLI before its first prompt; the Grok account read
/// live, with the one weekly window of a free account, and a Grok TUI session
/// in a turn. `--demo` itself shows none of them.
pub fn with_providers_at(now: u64) -> Snapshot {
    let mut s = snapshot_at(now);
    let ago = |ms: u64| now.saturating_sub(ms);
    let home = |label: &str, path: &str| HomeInfo {
        id: crate::wire::home_id_in_style(Provider::Antigravity, path, false),
        provider: Provider::Antigravity,
        label: label.into(),
        path: path.into(),
        present: Some(true),
    };
    let work = home("work", "/home/demo/profiles/work/antigravity-acp");
    let new = home("new", "/home/demo/profiles/new/antigravity-acp");
    let team = home("team", "/home/demo/profiles/team/antigravity-acp");
    let account = |home: &HomeInfo, windows: Vec<UsageWindow>, at_ms: u64| AccountUsage {
        provider: Provider::Antigravity,
        home_id: home.id.clone(),
        profile: home.label.clone(),
        same_account: None,
        plan: None,
        windows,
        observed_at_ms: Some(at_ms),
        source: "live Antigravity quota summary".into(),
        note: None,
        status: AccountStatus {
            live: true,
            ..AccountStatus::default()
        },
        reset_credits: None,
        output: None,
        sign_in: None,
    };
    let mut expired = account(
        &work,
        vec![
            window(
                Some("Gemini Models"),
                62.0,
                300,
                Some(now + 2 * HOUR),
                ago(40 * MIN),
            ),
            window(
                Some("Gemini Models"),
                48.0,
                10_080,
                Some(now + 3 * DAY),
                ago(40 * MIN),
            ),
        ],
        ago(40 * MIN),
    );
    expired.source = "cached Antigravity quota summary".into();
    expired.note = Some(crate::antigravity_usage::WORDS.expired.into());
    expired.status = AccountStatus {
        unusable: Some(crate::model::Unusable::Expired),
        ..AccountStatus::default()
    };
    let mut unread = account(&new, Vec::new(), 0);
    unread.observed_at_ms = None;
    unread.source = "Antigravity quota summary".into();
    unread.status = AccountStatus {
        unavailable: expired.note.clone(),
        unusable: Some(crate::model::Unusable::Expired),
        ..AccountStatus::default()
    };
    let mut unnamed = account(&team, Vec::new(), 0);
    unnamed.observed_at_ms = None;
    unnamed.source = "Antigravity quota summary".into();
    unnamed.status = AccountStatus {
        unavailable: Some(crate::antigravity_usage::WORDS.unnamed.into()),
        unusable: Some(crate::model::Unusable::Unnamed),
        ..AccountStatus::default()
    };
    s.account_usage.extend([expired, unread, unnamed]);
    s.homes.extend([work, new, team]);
    let cursor = HomeInfo {
        id: crate::wire::home_id_in_style(Provider::Cursor, "/home/demo/.cursor", false),
        provider: Provider::Cursor,
        label: "cursor".into(),
        path: "/home/demo/.cursor".into(),
        present: Some(true),
    };
    let read = ago(20 * S);
    let cycle = 30 * DAY / MIN;
    let month =
        |scope: Option<&str>, used: f64| window(scope, used, cycle, Some(now + 19 * DAY), read);
    s.account_usage.push(AccountUsage {
        provider: Provider::Cursor,
        home_id: cursor.id.clone(),
        profile: cursor.label.clone(),
        same_account: None,
        plan: None,
        windows: vec![
            month(None, 34.0),
            month(Some("Auto and Composer"), 52.0),
            month(Some("Other models"), 9.0),
        ],
        observed_at_ms: Some(read),
        source: "live Cursor period usage".into(),
        note: crate::cursor_usage::WORDS.shares.map(Into::into),
        status: AccountStatus {
            live: true,
            ..AccountStatus::default()
        },
        reset_credits: None,
        output: None,
        sign_in: None,
    });
    // The Cursor reader gives no effort, version, last activity or output:
    // nothing the CLI writes counts output, and only a prompt is dated.
    let conversation = Conversation::new(
        Provider::Cursor,
        cursor.id.clone(),
        "5c0ffee0-demo-4c1e-9a7b-000000009310",
    );
    let cli = key(9310);
    s.agents.push(Agent {
        id: "cursor-billing".into(),
        parent_id: None,
        kind: RowKind::Session,
        provider: Provider::Cursor,
        home_id: cursor.id.clone(),
        profile: cursor.label.clone(),
        conversation,
        child_id: None,
        liveness: Liveness::Confirmed,
        actions: &[],
        name: "Tidy the billing exports".into(),
        owner: cli,
        shared_with: None,
        activity: Activity::Unknown,
        activity_source: crate::providers::cursor::TURN_OPEN.into(),
        failure: None,
        error_id: None,
        waiting_for: None,
        activity_since_ms: None,
        timeline: Vec::new(),
        evidence: "open chat store and exact process start identity (synthetic)".into(),
        project: Some("~/Dev/billing".into()),
        branch: demo_branch("~/Dev/billing"),
        worktree_of: None,
        surface: Some("cli".into()),
        surface_source: Some(
            "Cursor CLI process with a chat: no subcommand, or agent, ls or resume".into(),
        ),
        model: Some("cursor-composer-2".into()),
        effort: None,
        version: None,
        agent_type: None,
        last_activity_ms: None,
        last_tool: None,
        started_at_ms: Some(ago(25 * MIN)),
        usage: Usage {
            context_tokens: Some(41_200),
            context_capacity: Some(256_000),
            context_source: Some("Cursor chat store: the context tokens its root records".into()),
            context_capacity_source: Some(
                "Cursor chat store: the context window its root records".into(),
            ),
            ..Usage::default()
        },
        notes: vec!["Synthetic demo row.".into()],
        prompt: crate::model::Prompt::Seen,
    });
    s.resources.push(ResourceUsage {
        owner: cli,
        cpu_percent: Some(3.1),
        rss_bytes: 310 * MB,
        cpu_history: vec![0.6, 2.2, 3.8, 2.9, 3.1],
    });
    s.owners
        .insert(cli, crate::model::OwnerProcess::cli(Provider::Cursor));
    // Beside the CLI, holding no chat, and a CLI before its first prompt,
    // which the coverage note counts.
    for (pid, label, rss) in [
        (9311, "Cursor worker server", 118),
        (9330, "Cursor CLI", 140),
    ] {
        s.helpers.push(Helper {
            owner: key(pid),
            label: label.into(),
            detail: None,
            provider: Some(Provider::Cursor),
            cpu_percent: Some(0.0),
            rss_bytes: rss * MB,
        });
    }
    s.diagnostics.push(Diagnostic::info(
        "cursor:cursor",
        "1 Cursor CLI process shows no chat. A CLI holds no chat store before a new chat's first prompt, and a chat it resumed is looked for among the older chat stores and may not be found yet.",
    ));
    s.homes.push(cursor);
    let grok = HomeInfo {
        id: crate::wire::home_id_in_style(Provider::Grok, "/home/demo/.grok", false),
        provider: Provider::Grok,
        label: "grok".into(),
        path: "/home/demo/.grok".into(),
        present: Some(true),
    };
    s.account_usage.push(AccountUsage {
        provider: Provider::Grok,
        home_id: grok.id.clone(),
        profile: grok.label.clone(),
        same_account: None,
        plan: None,
        windows: vec![window(None, 22.0, 10_080, Some(now + 5 * DAY), read)],
        observed_at_ms: Some(read),
        source: "live Grok billing".into(),
        note: None,
        status: AccountStatus {
            live: true,
            ..AccountStatus::default()
        },
        reset_credits: None,
        output: None,
        sign_in: None,
    });
    let tui = key(9410);
    s.agents.push(Agent {
        id: "grok-release-notes".into(),
        parent_id: None,
        kind: RowKind::Session,
        provider: Provider::Grok,
        home_id: grok.id.clone(),
        profile: grok.label.clone(),
        conversation: Conversation::new(
            Provider::Grok,
            grok.id.clone(),
            "01a20000-demo-7c1e-9a7b-000000009410",
        ),
        child_id: None,
        liveness: Liveness::Confirmed,
        actions: &[],
        name: "Draft the release notes".into(),
        owner: tui,
        shared_with: None,
        activity: Activity::Working,
        activity_source: "events.jsonl: a turn is under way".into(),
        failure: None,
        error_id: None,
        waiting_for: None,
        activity_since_ms: Some(ago(2 * MIN)),
        timeline: Vec::new(),
        evidence: "open session events file and exact process start identity (synthetic)".into(),
        project: Some("~/Dev/atlas".into()),
        branch: demo_branch("~/Dev/atlas"),
        worktree_of: None,
        surface: Some("cli".into()),
        surface_source: Some("grok process without a subcommand".into()),
        model: Some("grok-build".into()),
        effort: Some("high".into()),
        version: None,
        agent_type: None,
        last_activity_ms: Some(ago(1_000)),
        last_tool: None,
        started_at_ms: Some(ago(12 * MIN)),
        usage: Usage {
            context_tokens: Some(23_900),
            context_capacity: Some(256_000),
            context_source: Some("Grok signals.json: the context at the newest turn's end".into()),
            context_capacity_source: Some(
                "Grok signals.json: the context window at the newest turn's end".into(),
            ),
            ..Usage::default()
        },
        notes: vec!["Synthetic demo row.".into()],
        prompt: crate::model::Prompt::Seen,
    });
    s.resources.push(ResourceUsage {
        owner: tui,
        cpu_percent: Some(5.4),
        rss_bytes: 260 * MB,
        cpu_history: vec![1.1, 4.0, 6.3, 5.0, 5.4],
    });
    s.owners
        .insert(tui, crate::model::OwnerProcess::cli(Provider::Grok));
    s.homes.push(grok);
    finish(&mut s, now);
    s
}

/// A variant for PLAN: each state of an account's reading, two homes of one
/// account, a line read before its account's reading, a reached limit and
/// an account's own reached limit.
pub fn plan_states_at(now: u64) -> Snapshot {
    let mut s = snapshot_at(now);
    let ago = |ms: u64| now.saturating_sub(ms);
    // Codex's homes are one account; the personal home was read last.
    let work = s.account_usage[1].home_id.clone();
    s.account_usage[1].same_account = Some(work.clone());
    s.account_usage[2].same_account = Some(work);
    s.account_usage[0].windows[2].observed_at_ms = ago(3 * HOUR);
    let base = s.account_usage[1].clone();
    let codex = |label: &str, read: Option<u64>, status: AccountStatus| AccountUsage {
        home_id: crate::wire::home_id_in_style(
            Provider::Codex,
            &format!("/home/demo/profiles/{label}/.codex"),
            false,
        ),
        profile: label.into(),
        same_account: None,
        plan: None,
        windows: match read {
            Some(at) => vec![
                window(None, 22.0, 300, Some(now + 3 * HOUR), at),
                window(None, 64.0, 10_080, Some(now + 2 * DAY), at),
            ],
            None => Vec::new(),
        },
        observed_at_ms: read,
        note: None,
        status,
        ..base.clone()
    };
    let error = |text: &str| Some(text.to_owned());
    let mut capped = codex(
        "codex-team",
        Some(ago(9 * MIN)),
        AccountStatus {
            error: error("The usage service answered 503."),
            limited: Some("spend_cap".into()),
            ..AccountStatus::default()
        },
    );
    capped.plan = Some("team".into());
    let mut unread = codex("codex-new", None, AccountStatus::default());
    unread.note = Some(crate::account_usage::NO_READING.into());
    let unseen = codex(
        "codex-share",
        Some(ago(2 * HOUR)),
        AccountStatus {
            error: Some(crate::account_usage::UNKNOWN_HOME.into()),
            ..AccountStatus::default()
        },
    );
    s.homes.push(HomeInfo {
        id: unseen.home_id.clone(),
        provider: Provider::Codex,
        label: unseen.profile.clone(),
        path: "/home/demo/share/.codex".into(),
        present: None,
    });
    // Antigravity's sign-in in a store TTAM does not read. The note names
    // one store, so the frames are the same on every system.
    let agy = "/home/demo/.gemini/antigravity-cli";
    let elsewhere = AccountUsage {
        provider: Provider::Antigravity,
        home_id: crate::wire::home_id_in_style(Provider::Antigravity, agy, false),
        source: "Antigravity quota summary".into(),
        ..codex(
            "antigravity",
            None,
            AccountStatus {
                unavailable: error(
                    "No token file here: Antigravity keeps its sign-in in the system keyring, which TTAM does not read.",
                ),
                unusable: Some(Unusable::NotReadHere),
                ..AccountStatus::default()
            },
        )
    };
    s.homes.push(HomeInfo {
        id: elsewhere.home_id.clone(),
        provider: Provider::Antigravity,
        label: elsewhere.profile.clone(),
        path: agy.into(),
        present: Some(true),
    });
    let hub = "/home/demo/.claude-hub";
    let overridden = AccountUsage {
        provider: Provider::Claude,
        home_id: crate::wire::home_id_in_style(Provider::Claude, hub, false),
        source: "cached Claude usage".into(),
        ..codex(
            "claude-hub",
            None,
            AccountStatus {
                unavailable: Some(crate::claude_settings::why("ANTHROPIC_AUTH_TOKEN")),
                unusable: Some(Unusable::Overridden),
                ..AccountStatus::default()
            },
        )
    };
    s.homes.push(HomeInfo {
        id: overridden.home_id.clone(),
        provider: Provider::Claude,
        label: overridden.profile.clone(),
        path: hub.into(),
        present: Some(true),
    });
    s.account_usage.extend([
        capped,
        codex(
            "codex-held",
            None,
            AccountStatus {
                error: error("The usage service turned the request away."),
                retry_at_ms: Some(now + 9 * MIN),
                ..AccountStatus::default()
            },
        ),
        codex(
            "codex-old",
            Some(ago(3 * HOUR)),
            AccountStatus {
                unusable: Some(Unusable::Expired),
                ..AccountStatus::default()
            },
        ),
        codex(
            "codex-shared",
            None,
            AccountStatus {
                unusable: Some(Unusable::Unnamed),
                ..AccountStatus::default()
            },
        ),
        codex(
            "codex-key",
            None,
            AccountStatus {
                unavailable: error("An API key sign-in has no plan usage."),
                ..AccountStatus::default()
            },
        ),
        codex(
            "codex-asking",
            None,
            AccountStatus {
                refreshing: true,
                ..AccountStatus::default()
            },
        ),
        unread,
        unseen,
        elsewhere,
        overridden,
    ]);
    s
}

/// A variant for wide frames: a long project path and long session names,
/// a second Codex host with two threads, and a fractional credit balance.
pub fn wide_at(now: u64) -> Snapshot {
    let mut s = snapshot_at(now);
    let mut agents = s.agents.iter_mut();
    let garden = agents.find(|agent| agent.id == "codex-personal-garden");
    let garden = garden.expect("demo row");
    garden.name = "Garden planner: compare the spring and autumn sowing schedules".into();
    garden.project = Some("~/Projects/garden/plans/2027/raised-beds/north-side".into());
    let template = s
        .agents
        .iter()
        .find(|agent| agent.id == "codex-work-release")
        .expect("demo row")
        .clone();
    for (id, name, project, minutes) in [
        (
            "codex-work-notes",
            "Draft release notes",
            "~/Dev/release/notes",
            20,
        ),
        (
            "codex-work-triage",
            "Triage open issues",
            "~/Dev/api/issues",
            35,
        ),
    ] {
        let mut agent = template.clone();
        agent.timeline.clear();
        agent.id = id.into();
        agent.name = name.into();
        agent.project = Some(project.into());
        agent.branch = demo_branch(project);
        agent.owner = key(7900);
        agent.surface = Some("app-server".into());
        agent.surface_source = Some(demo_surface_source(Provider::Codex, "app-server"));
        agent.activity = Activity::Idle;
        agent.activity_since_ms = Some(now.saturating_sub(minutes * MIN / 2));
        agent.conversation.session_id =
            format!("{:08x}-demo-4c1e-9a7b-{:012x}", fnv(id), fnv(name));
        agent.started_at_ms = Some(now.saturating_sub(minutes * MIN));
        agent.last_activity_ms = Some(now.saturating_sub(minutes * MIN / 2));
        s.owners.insert(
            agent.owner,
            crate::model::OwnerProcess::host("Codex app server"),
        );
        s.agents.push(agent);
    }
    s.resources.push(ResourceUsage {
        owner: key(7900),
        cpu_percent: Some(0.6),
        rss_bytes: 280 * MB,
        cpu_history: vec![0.2, 0.4, 0.6, 0.4, 0.6],
    });
    if let Some(credits) = s
        .account_usage
        .iter_mut()
        .find_map(|account| account.status.credits.as_mut())
    {
        credits.balance = Some("53137.25257".into());
    }
    finish(&mut s, now);
    s
}

/// More accounts than any PLAN pane has lines: 16 Claude, 16 Codex and one
/// Antigravity account.
pub fn many_accounts() -> PerProvider<usize> {
    PerProvider::from_fn(|provider| match provider {
        Provider::Claude | Provider::Codex => 16,
        Provider::Antigravity => 1,
        _ => 0,
    })
}

/// The demo with `counts` accounts of each provider, each with figures of
/// its own: a PLAN pane with more accounts than lines.
pub fn accounts_at(now: u64, counts: PerProvider<usize>) -> Snapshot {
    let mut s = snapshot_at(now);
    let ago = |ms: u64| now.saturating_sub(ms);
    let base = s.account_usage.clone();
    let template = |provider: Provider| {
        base.iter()
            .find(|a| a.provider == provider && a.status.live)
            .expect("demo account")
            .clone()
    };
    s.account_usage.clear();
    s.homes.clear();
    for (provider, count) in counts {
        let default = provider.spec().default_home.shown();
        let dir = default.trim_start_matches("~/");
        for n in 0..count {
            const NAMES: [&str; 16] = [
                "work", "personal", "team", "lab", "ops", "docs", "build", "qa", "infra", "web",
                "data", "ml", "mobile", "edge", "core", "beta",
            ];
            let label = match n {
                0 => provider.id().to_owned(),
                n => format!("{}-{}", provider.id(), NAMES[(n - 1) % NAMES.len()]),
            };
            let path = if n == 0 {
                format!("/home/demo/{dir}")
            } else {
                format!("/home/demo/profiles/{label}")
            };
            let mut account = template(provider);
            account.home_id = crate::wire::home_id_in_style(provider, &path, false);
            account.profile = label.clone();
            account.output = account.output.filter(|_| n == 0);
            account.observed_at_ms = Some(ago((n as u64 + 1) * 7 * S));
            for (index, window) in account.windows.iter_mut().enumerate() {
                window.used_percent = ((n * 13 + index * 29) % 97) as f64;
                window.observed_at_ms = ago((n as u64 + 1) * 7 * S);
            }
            s.account_usage.push(account);
            s.homes.push(HomeInfo {
                id: crate::wire::home_id_in_style(provider, &path, false),
                provider,
                label,
                path,
                present: Some(true),
            });
        }
    }
    s
}

/// A variant with `count` idle sessions in one group, for overflow tests.
pub fn overflow_at(now: u64, count: usize) -> Snapshot {
    let mut s = snapshot_at(now);
    let template = s.agents[4].clone();
    s.agents = (0..count)
        .map(|n| {
            let mut agent = template.clone();
            agent.id = format!("claude-overflow-{n:02}");
            agent.conversation.session_id = format!("{n:08x}-demo-4c1e-9a7b-000000000000");
            agent.name = format!("session-{n:02}");
            agent.owner = key(20_000 + n as u32);
            agent.shared_with = None;
            let age = (count - n) as u64 * MIN;
            agent.started_at_ms = Some(now.saturating_sub(age));
            agent.activity_since_ms = Some(now.saturating_sub(age / 2));
            agent.last_activity_ms = agent.activity_since_ms;
            agent
        })
        .collect();
    s.resources = s
        .agents
        .iter()
        .map(|agent| ResourceUsage {
            owner: agent.owner,
            cpu_percent: Some(0.2),
            rss_bytes: 120 * MB,
            cpu_history: vec![0.1, 0.2],
        })
        .collect();
    finish(&mut s, now);
    s
}

/// What a row did before its present state: turns, with an idle time between
/// them or, where the provider records it, a wait for an answer. The demo's
/// TTAM has run for hours, so it goes back an hour or to the row's start.
fn last_hour(agent: &Agent, now: u64) -> Vec<Stretch> {
    use Activity::{Idle, Waiting, Working};
    let first = agent
        .started_at_ms
        .unwrap_or(0)
        .max(now.saturating_sub(HOUR));
    let mut since_ms = agent.activity_since_ms.unwrap_or(first);
    let mut activity = agent.activity;
    let mut stretches = vec![Stretch {
        activity,
        since_ms,
        waiting_for: agent.waiting_for,
    }];
    let mut requests = [WaitingFor::Approval, WaitingFor::Question].into_iter();
    let waits = matches!(agent.provider, Provider::Claude | Provider::Grok);
    let mut dice = fnv(&agent.id);
    while since_ms > first {
        dice = fnv(&dice.to_string());
        let (before, minutes) = match activity {
            Working if waits && dice.is_multiple_of(3) => (Waiting, 1 + dice / 3 % 5),
            Working => (Idle, 1 + dice / 3 % 7),
            _ => (Working, 3 + dice / 3 % 11),
        };
        activity = before;
        since_ms = since_ms.saturating_sub(minutes * MIN).max(first);
        stretches.push(Stretch {
            activity,
            since_ms,
            waiting_for: if activity == Waiting {
                requests.next()
            } else {
                None
            },
        });
    }
    stretches.reverse();
    stretches
}

fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    }) & 0xffff_ffff_ffff
}

#[cfg(test)]
mod tests {
    use super::*;

    /// However long the terminal demo runs, each pass shows its accounts as
    /// the demo intends: a row of any provider it shows live is under five
    /// minutes old at the pass, says no error and names a live source, as
    /// live means.
    #[test]
    fn a_later_demo_pass_keeps_its_live_readings_live_and_fresh() {
        let first = snapshot_at(FROZEN_NOW_MS);
        let later = next_at(&first, FROZEN_NOW_MS + 60 * MIN);
        assert_eq!(later.generation, first.generation + 1);
        let live = |s: &Snapshot| -> Vec<u64> {
            s.account_usage
                .iter()
                .filter(|row| row.status.live)
                .inspect(|row| {
                    assert!(row.status.error.is_none(), "{row:?}");
                    assert!(row.source.starts_with("live "), "{row:?}");
                })
                .map(|row| s.captured_at_ms - row.observed_at_ms.unwrap())
                .collect()
        };
        let ages = live(&first);
        assert!(!ages.is_empty());
        assert_eq!(live(&later), ages);
        assert!(ages.iter().all(|&age| age < 5 * MIN), "{ages:?}");
    }

    /// A demo made from another says the same of the rows they share.
    #[test]
    fn every_demo_has_the_same_output() {
        let now = FROZEN_NOW_MS;
        let first = snapshot_at(now);
        for s in [with_providers_at(now), wide_at(now), overflow_at(now, 30)] {
            for was in &first.agents {
                let is = s.agents.iter().find(|agent| agent.id == was.id);
                let hour = |agent: &Agent| agent.usage.output_last_hour;
                assert!(is.is_none_or(|is| hour(is) == hour(was)), "{}", was.name);
            }
        }
    }

    /// The demo shows nothing that TTAM could not know: no state began before
    /// TTAM first saw its row, and a wait only where the provider records one.
    #[test]
    fn a_demo_state_is_one_that_ttam_can_know() {
        let now = FROZEN_NOW_MS;
        for s in [
            snapshot_at(now),
            with_providers_at(now),
            wide_at(now),
            overflow_at(now, 30),
        ] {
            assert!(s.events.is_sorted_by(|a, b| a.at_ms >= b.at_ms));
            for agent in &s.agents {
                let name = &agent.name;
                let seen = s.events.iter().find(|event| {
                    event.kind == EventKind::Started && event.row_id.as_ref() == Some(&agent.id)
                });
                let start = agent.started_at_ms.max(seen.map(|event| event.at_ms));
                let states = agent.timeline.iter().map(|stretch| stretch.since_ms);
                for at in states
                    .chain(agent.activity_since_ms)
                    .chain(agent.last_activity_ms)
                {
                    assert!(start.is_none_or(|start| start <= at) && at <= now, "{name}");
                }
                let waits = matches!(agent.provider, Provider::Claude | Provider::Grok);
                assert!(waits || agent.activity != Activity::Waiting, "{name}");
            }
        }
    }
}
