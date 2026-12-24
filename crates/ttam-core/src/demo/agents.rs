//! The sessions in the standard demo and the evidence behind each row.

use super::{DAY, HOUR, MIN, S, WORKTREE, demo_branch, demo_surface_source, fnv, home_id, key};
use crate::model::*;

/// A context window and where its size came from.
type Window = (u64, &'static str);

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

pub(super) fn at(now: u64) -> Vec<Agent> {
    let ago = |ms: u64| now.saturating_sub(ms);
    let rows = rows();
    let mut agents = Vec::with_capacity(rows.len());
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
        agents.push(Agent {
            liveness: row.liveness,
            id: row.id.into(),
            kind: if child {
                RowKind::Subagent
            } else {
                RowKind::Session
            },
            child_id: child.then(|| format!("a{:016x}", fnv(row.id))),
            profile: row.profile.into(),
            name: row.name.into(),
            parent_id: row.parent.map(str::to_owned),
            activity: row.activity,
            activity_source: row.activity_source.into(),
            failure: (row.activity == Activity::Failed).then_some(TurnFailure::UsageLimit),
            waiting_for: (row.activity == Activity::Waiting).then_some(match row.last {
                Some(_) => WaitingFor::Approval,
                None => WaitingFor::Question,
            }),
            activity_since_ms: row.since.map(ago),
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
            prompt: Prompt::Seen,
            ..Agent::session(conversation, key(row.pid))
        });
    }
    agents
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
