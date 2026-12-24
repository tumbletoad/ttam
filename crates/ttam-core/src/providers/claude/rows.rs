use super::Scalar;
use super::registration::Registration;
use super::roots::Root;
use super::stream::StreamData;
use crate::model::{Activity, Agent, Home, Prompt, ProviderResult, RowKind, WaitingFor};

/// A running child whose transcript has no record this long is shown with
/// unknown activity: it may be paused or blocked on a long tool call.
const CHILD_QUIET_MS: u64 = 15 * 60 * 1000;

/// Capacity from the session's statusline measurement, else the documented
/// model table. Never above the observed context; source is always recorded.
pub(super) fn apply_capacity(agent: &mut Agent, measured: Option<u64>) {
    let candidate = measured
        .filter(|c| *c > 0)
        .map(|c| {
            (
                c,
                "statusline cache context_window_size for this session".to_owned(),
            )
        })
        .or_else(|| {
            agent
                .model
                .as_deref()
                .and_then(crate::claude_models::documented_window)
        });
    agent.usage.context_capacity = None;
    agent.usage.context_capacity_source = None;
    let Some((capacity, source)) = candidate else {
        return;
    };
    if agent.usage.context_tokens.is_some_and(|t| t > capacity) {
        agent.notes.push(format!(
            "observed context exceeds the window from {source}; capacity unknown"
        ));
        return;
    }
    agent.usage.context_capacity = Some(capacity);
    agent.usage.context_capacity_source = Some(source);
}

/// What a waiting session's registration says it is blocked on.
fn asked(waiting_for: &serde_json::Value) -> Option<WaitingFor> {
    Some(match waiting_for.as_str()? {
        "permission prompt" | "sandbox request" => WaitingFor::Approval,
        "input needed" => WaitingFor::Question,
        "dialog open" => WaitingFor::Dialog,
        _ => return None,
    })
}

pub(super) fn root_agent(home: &Home, root: &Root, now: u64) -> Agent {
    let mut agent = session_agent(home, root, root.process.started_at_ms, &root.evidence);
    if let Some(reg) = &root.registration {
        agent.name = reg
            .name
            .clone()
            .filter(|s| crate::providers::shows(s))
            .unwrap_or_else(|| project_name(agent.project.as_deref()));
        agent.version = reg.version.clone();
        agent.activity = match reg.status.as_deref() {
            Some("busy" | "working" | "running") => Activity::Working,
            Some("idle" | "ready") => Activity::Idle,
            Some("waiting" | "waiting_for_input" | "needs_input") => Activity::Waiting,
            Some("shell") => Activity::Shell,
            _ => Activity::Unknown,
        };
        if agent.activity == Activity::Waiting {
            agent.waiting_for = reg.waiting_for.as_ref().and_then(asked);
        }
        agent.activity_source = "persisted session registration status".into();
        (agent.surface, agent.surface_source) = claude_surface(reg).unzip();
        agent.last_activity_ms = reg.status_updated_at.as_ref().and_then(Scalar::timestamp);
        agent.activity_since_ms = agent
            .last_activity_ms
            .filter(|_| agent.activity != Activity::Unknown);
        if let Some(started) = reg.started_at.as_ref().and_then(Scalar::timestamp) {
            agent.started_at_ms = Some(started.max(root.process.started_at_ms));
        }
        if agent
            .last_activity_ms
            .is_none_or(|t| now.saturating_sub(t) > 300_000)
        {
            agent.notes.push("registration status is stale or has no understood timestamp; it is not generation telemetry".into());
        }
    }
    if root.registration.is_none() {
        agent.name = project_name(agent.project.as_deref());
    }
    if root.process.suspended {
        agent.activity = Activity::Suspended;
        agent.waiting_for = None;
        agent.activity_since_ms = None;
    }
    if root.resumed {
        agent.notes.push(
            "--resume links a shared conversation; concurrent owners may be ambiguous".into(),
        );
    }
    agent
}

/// A Claude session's surface and the evidence that named it: the
/// registration's `entrypoint`, which Claude Code takes from the program
/// that started it (T3 Code writes `t3-code`), else its `kind`.
fn claude_surface(reg: &Registration) -> Option<(String, String)> {
    [("entrypoint", &reg.entrypoint), ("kind", &reg.kind)]
        .into_iter()
        .find_map(|(field, value)| {
            let value: String = crate::model::clean_text(value.as_deref()?.trim())
                .chars()
                .take(64)
                .collect();
            let source = format!("Claude session registration {field} {value:?}");
            (!value.is_empty()).then_some((value, source))
        })
}

fn project_name(project: Option<&str>) -> String {
    project
        .and_then(|s| s.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next())
        .filter(|s| !s.is_empty())
        .unwrap_or("Claude Code")
        .to_owned()
}

/// The root's own row: its conversation hosted by its verified process.
fn session_agent(home: &Home, root: &Root, started: u64, evidence: &str) -> Agent {
    let conversation = root.conversation(home);
    Agent {
        profile: home.label.clone(),
        name: "Claude Code".into(),
        activity: if root.process.suspended {
            Activity::Suspended
        } else {
            Activity::Unknown
        },
        activity_source: "unknown".into(),
        evidence: evidence.into(),
        project: root
            .registration
            .as_ref()
            .and_then(|r| r.cwd.as_deref())
            .map(crate::wire::strip_verbatim)
            .or_else(|| root.process.cwd.as_deref().map(crate::wire::display_path)),
        started_at_ms: Some(started),
        ..Agent::session(conversation, root.process.key)
    }
}

/// A child agent inside the root's conversation, hosted by the root process.
/// `segment` keeps its row ID unique among the root's children: the agent ID,
/// or `run/agent` for a workflow member.
pub(super) fn child_agent(
    home: &Home,
    root: &Root,
    kind: RowKind,
    child_id: &str,
    segment: &str,
    started: u64,
    evidence: &str,
) -> Agent {
    let mut agent = session_agent(home, root, started, evidence);
    agent.id = crate::wire::row_id(&agent.conversation, root.process.key, Some(segment));
    agent.kind = kind;
    agent.child_id = Some(child_id.into());
    agent.liveness = crate::model::Liveness::Reported;
    // A child exists because of a prompt.
    agent.prompt = Prompt::Seen;
    agent.name = format!("Agent {child_id}");
    agent.notes.push("The parent process is verified alive. This child's lifecycle is provider-reported; individual liveness is not independently verified.".into());
    agent
}

/// The activity of a reported child that has not ended: working while its
/// transcript keeps getting records. A child has no idle state; it runs until
/// it ends.
pub(super) fn transcript_activity(
    agent: &mut Agent,
    last_at: Option<u64>,
    now: u64,
) -> (Activity, String) {
    match last_at {
        // No transcript record observed: missing data is not activity.
        None => (
            Activity::Unknown,
            "no child transcript record observed yet".into(),
        ),
        Some(t) if now.saturating_sub(t) > CHILD_QUIET_MS => {
            agent.notes.push("No transcript record for over 15 minutes: the child may be paused or blocked on a long tool call.".into());
            (
                Activity::Unknown,
                "child transcript has no record for over 15 minutes".into(),
            )
        }
        Some(_) => (
            Activity::Working,
            "unfinished child with a recent transcript record".into(),
        ),
    }
}

pub(super) fn apply_transcript(agent: &mut Agent, data: &StreamData, out: &mut ProviderResult) {
    agent.usage = data.usage.clone();
    let written = data.output_written.clone();
    out.output_written
        .extend(written.map(|written| (agent.id.clone(), written)));
    if data.model.is_some() {
        agent.model = data.model.clone();
    }
    if data.effort.is_some() {
        agent.effort = data.effort.clone();
    }
    agent.last_tool = data.last_tool.clone();
    if let Some(t) = data.last_at {
        agent.last_activity_ms = Some(agent.last_activity_ms.unwrap_or(0).max(t));
    }
    if data.history_omitted {
        agent.notes.push("recent transcript sample; older request usage was not replayed and totals cover observed messages only".into());
    }
    if !data.complete || data.invalid {
        agent.notes.push("transcript usage coverage is partial (bounded, oversized, incomplete or invalid records)".into());
    }
}
