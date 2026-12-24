//! Grok CLI sessions. A session is live only while a Grok process holds its
//! `sessions/<folder>/<id>/events.jsonl` open (docs/design.md). The other
//! files of the session folder only describe a session whose owner was
//! found that way; none of them proves one, and neither does
//! `active_sessions.json`. A Grok process that holds no `events.jsonl` is a
//! short command or a TUI at its trust prompt.

use super::held::{
    HeldCollector, HeldProvider, Layout, Ownership, Row, Sessions, name, read_json, runs_in, text,
};
use super::option;
use crate::model::{
    Activity, Home, ProcessInfo, ProcessKey, Prompt, Provider, ProviderResult, VerdictStatus,
    WaitingFor, unix_ms,
};
use crate::platform::FileOwners;
use crate::token_usage::lenient;
use serde::Deserialize;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// The end of `events.jsonl` that is read: Grok writes a `phase_changed`
/// line for every streamed chunk, so the turn's state is at its end.
const TAIL: u64 = 64 * 1024;
/// What a Grok process without a row may still hold.
const NOT_FOUND: &str = "no session events file of this process was found; a short command and a TUI at its trust prompt hold none, and a session it resumed is looked for among the older sessions and may not be found yet";

/// How a Grok process runs, by its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// No subcommand: the TUI, or a headless prompt with `-p`.
    Cli,
    /// `agent stdio`, the Agent Client Protocol server.
    Acp,
    /// A word that may be a subcommand or a prompt.
    Unclear,
    /// The arguments could not be read whole.
    Unknown,
}

/// The options that take a value, the CLI's and those of `agent` (Grok CLI
/// 1.0.116, 2026-12-24).
const VALUE_OPTIONS: &[&str] = &[
    "add-dir",
    "agent",
    "agent-profile",
    "agents",
    "allow",
    "allowed-tools",
    "allowedTools",
    "api-key",
    "append-system-prompt",
    "auth-token",
    "background-shell-timeout",
    "background-wait-timeout",
    "cli-chat-proxy-base-url",
    "client-identifier",
    "compaction-detail",
    "compaction-mode",
    "conversation-history-file",
    "cwd",
    "debug-file",
    "deny",
    "disallowed-tools",
    "disallowedTools",
    "effort",
    "exclude-tools",
    "grok-ws-origin",
    "grok-ws-url",
    "harness",
    "header",
    "hunk-tracker-mode",
    "image",
    "installer",
    "json-schema",
    "leader-socket",
    "load",
    "m",
    "max-turns",
    "min-version",
    "mode",
    "model",
    "output-format",
    "permission-mode",
    "plugin-dir",
    "prompt-file",
    "prompt-json",
    "reasoning-effort",
    "ref",
    "rules",
    "s",
    "sandbox",
    "session-id",
    "statsig-overrides",
    "storage-mode",
    "system-prompt",
    "system-prompt-file",
    "system-prompt-override",
    "tools",
    "workspace",
    "worktree-base",
    "worktree-ref",
    "xai-api-base-url",
];
/// Its options whose value is optional: they take the next argument unless
/// that begins with `-`.
const OPTIONAL_VALUE: &[&str] = &["fork", "r", "resume", "w", "worktree"];

pub fn mode(args: &[String]) -> Mode {
    if !crate::platform::arguments_known(args) {
        return Mode::Unknown;
    }
    let mut words = Vec::new();
    // Whether the last argument was an option in neither list, which may take
    // a value all the same, and whether a prompt may have begun in one's place.
    let (mut unlisted, mut prompt) = (false, false);
    let mut args = args[1..].iter().peekable();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let may_be_value = std::mem::take(&mut unlisted);
        match option(arg) {
            // A headless prompt: the words around `-p` are joined to it.
            Some(("p" | "print" | "single", None)) => return Mode::Cli,
            Some((name, None)) if VALUE_OPTIONS.contains(&name) => {
                if args.next().is_none() {
                    return Mode::Unclear;
                }
            }
            Some((name, None)) if OPTIONAL_VALUE.contains(&name) => {
                args.next_if(|next| !next.starts_with('-'));
            }
            Some((_, value)) => unlisted = value.is_none(),
            // The first words of a prompt.
            None if words.is_empty() && !crate::platform::may_be_command(arg) => {
                if !may_be_value {
                    return Mode::Cli;
                }
                prompt = true;
            }
            None => words.push(arg.as_str()),
        }
        if words.len() == 2 {
            break;
        }
    }
    match words[..] {
        [] => Mode::Cli,
        ["agent", "stdio"] if !prompt => Mode::Acp,
        _ => Mode::Unclear,
    }
}

/// Whether an executable is the Grok CLI's: `grok` by its name, and the
/// `agent` the CLI installs beside it only in its own `.grok/bin`, as the
/// Cursor CLI installs an `agent` too. Both separators count, so a Windows
/// path reads the same on every host.
pub fn is_executable(path: &Path) -> bool {
    let path = path.to_string_lossy().to_ascii_lowercase();
    let mut parts = path.rsplit(['/', '\\']);
    match parts.next() {
        Some("grok" | "grok.exe") => true,
        Some("agent" | "agent.exe") => parts.next() == Some("bin") && parts.next() == Some(".grok"),
        _ => false,
    }
}

/// A process label as the helpers list and kill show it.
pub fn label(process: &ProcessInfo) -> &'static str {
    match mode(&process.args) {
        Mode::Cli => "Grok CLI",
        Mode::Acp => "Grok ACP server",
        Mode::Unclear => "Grok CLI or command",
        Mode::Unknown => "Grok process",
    }
}

/// Where a session runs, and the evidence that named it, or why it is not
/// known.
fn surface(process: &ProcessInfo) -> Result<(String, String), &'static str> {
    match mode(&process.args) {
        Mode::Cli => Ok(("cli".into(), "grok process without a subcommand".into())),
        Mode::Acp => Ok(
            match process
                .launcher
                .as_deref()
                .and_then(super::antigravity::host_name)
            {
                Some((surface, name)) => (surface, format!("grok agent stdio started by {name:?}")),
                None => (
                    "acp".into(),
                    "grok agent stdio; the program that started it is not known".into(),
                ),
            },
        ),
        Mode::Unclear => Err(
            "Its process's first word may be a subcommand or a prompt, so its surface is not known.",
        ),
        Mode::Unknown => {
            Err("Its process's arguments could not be read, so its surface is not known.")
        }
    }
}

/// A session's `summary.json`, as far as it is read.
#[derive(Debug, Default, Deserialize)]
struct Summary {
    #[serde(default)]
    info: Info,
    current_model_id: Option<String>,
    reasoning_effort: Option<String>,
    generated_title: Option<String>,
    created_at: Option<String>,
    session_kind: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Info {
    cwd: Option<String>,
}

/// A session's `signals.json`, written at the end of each turn.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Signals {
    turn_count: Option<u64>,
    context_tokens_used: Option<u64>,
    context_window_tokens: Option<u64>,
}

/// Grok's record of a subagent: `subagents/<id>/meta.json` in the folder of
/// its parent, with `<id>` the subagent's own session.
#[derive(Debug, Deserialize)]
struct Subagent {
    parent_session_id: String,
    child_session_id: String,
    subagent_type: Option<String>,
    description: Option<String>,
}

/// A line of `events.jsonl`, as far as it is read.
#[derive(Deserialize)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
    ts: Option<String>,
    phase: Option<String>,
    model_id: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    tool_name: Option<String>,
}

/// A turn's state, with what showed it.
#[derive(Debug, PartialEq, Eq)]
struct State {
    activity: Activity,
    source: &'static str,
    /// When it began, where the tail reaches back that far.
    since_ms: Option<u64>,
}

/// What the end of `events.jsonl` says.
#[derive(Debug, Default, PartialEq, Eq)]
struct Tail {
    /// The state of the newest turn, with what showed it; `None` when no
    /// turn event is in the tail.
    state: Option<State>,
    /// A turn event is in the tail, of this process or of one before it.
    turned: bool,
    /// When the newest line was written.
    last_ms: Option<u64>,
    /// The model the newest `turn_started` names.
    model: Option<String>,
    /// The tool of the newest `tool_started`, if that one names it.
    tool: Option<String>,
}

/// The state a turn-level event shows. An approval asked for and not yet
/// answered waits; Grok writes the question and its answer in the same
/// millisecond for a call that needs none.
fn turn_event(event: &Event) -> Option<(Activity, &'static str)> {
    Some(match (event.kind.as_str(), event.phase.as_deref()) {
        ("turn_ended", _) => (Activity::Idle, "events.jsonl: the newest turn ended"),
        ("permission_requested", _) => (
            Activity::Waiting,
            "events.jsonl: a tool call waits for approval",
        ),
        ("tool_started", _) | ("phase_changed", Some("tool_execution")) => {
            (Activity::Working, "events.jsonl: a tool runs")
        }
        ("turn_started" | "loop_started" | "first_token" | "permission_resolved", _)
        | ("phase_changed", _) => (Activity::Working, "events.jsonl: a turn is under way"),
        _ => return None,
    })
}

/// The state the newest turn-level event written since `since` shows.
/// Grok writes no end event when its process stops mid-turn, so an older
/// event is the state of a process before this one: a session with a turn
/// only before its process started is idle.
fn turn_state(events: &[Event], since: Option<u64>) -> Option<State> {
    let at = |event: &Event| event.ts.as_deref().and_then(unix_ms);
    let ours = |event: &&Event| match (since, at(event)) {
        (Some(since), Some(at)) => at >= since,
        _ => true,
    };
    let mut newest_first = events.iter().rev().filter(ours).filter_map(|event| {
        let (activity, source) = turn_event(event)?;
        Some((activity, source, event))
    });
    if let Some((activity, source, event)) = newest_first.next() {
        let mut since_ms = at(event);
        if activity == Activity::Working && event.kind != "turn_started" {
            // Work goes back to its turn's start or to your last answer. A
            // question answered in its own millisecond was not put to you.
            let began = newest_first.find_map(|(activity, _, event)| {
                let earlier = at(event);
                if activity != Activity::Working && earlier != since_ms {
                    return Some(since_ms);
                }
                since_ms = earlier;
                (event.kind == "turn_started").then_some(since_ms)
            });
            since_ms = began.flatten();
        }
        return Some(State {
            activity,
            source,
            since_ms,
        });
    }
    events
        .iter()
        .any(|e| turn_event(e).is_some())
        .then_some(State {
            activity: Activity::Idle,
            source: "events.jsonl: no turn began since its process started",
            since_ms: None,
        })
}

/// The tail of `events.jsonl`, its state as of a process that started at
/// `since`; `None` when it could not be read.
fn read_tail(path: &Path, since: Option<u64>) -> Option<Tail> {
    crate::watch::progress();
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes).ok()?;
    let mut lines = bytes.split(|&b| b == b'\n');
    // A tail that starts within a line begins with the rest of it.
    if start > 0 {
        lines.next();
    }
    let events: Vec<Event> = lines
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect();
    Some(Tail {
        state: turn_state(&events, since),
        turned: events.iter().any(|e| turn_event(e).is_some()),
        last_ms: events
            .iter()
            .rev()
            .find_map(|e| e.ts.as_deref().and_then(unix_ms)),
        model: events
            .iter()
            .rev()
            .filter(|e| e.kind == "turn_started")
            .find_map(|e| e.model_id.as_deref().and_then(text)),
        tool: events
            .iter()
            .rev()
            .find(|e| e.kind == "tool_started")
            .and_then(|e| e.tool_name.as_deref().and_then(text)),
    })
}

/// The sessions of the Grok CLI.
#[derive(Default)]
pub struct Grok;

pub type GrokCollector = HeldCollector<Grok>;

impl HeldProvider for Grok {
    /// A session lives in `sessions/<folder>/<id>/`. The folder is the
    /// URL-encoded working directory, or a slug and a hash when that name
    /// would be too long, so any folder may hold sessions.
    const LAYOUT: Layout = Layout {
        provider: Provider::Grok,
        dir: "sessions",
        folder: |_| true,
        held: "events.jsonl",
        sign: "events.jsonl",
        session: "session",
        file: "session events file",
        evidence: crate::platform::GROK_OWNER,
        limit: "limit: a session that a Grok process resumed may not have been found yet",
    };

    fn find(
        sessions: &mut Sessions,
        home: &Home,
        source: &str,
        processes: &[&ProcessInfo],
        ask: impl FnOnce(&[PathBuf], &[ProcessKey]) -> FileOwners,
    ) -> Ownership {
        let grok: Vec<&ProcessInfo> = processes
            .iter()
            .copied()
            .filter(|p| p.provider_home.is_none() || runs_in(p, home))
            .collect();
        if grok.is_empty() {
            return Ownership::default();
        }
        sessions.find(&Self::LAYOUT, &home.path, source, &grok, |_| true, ask)
    }

    fn read(rows: &mut [Row<'_>], _source: &str, out: &mut ProviderResult) {
        let marked: Vec<bool> = rows.iter_mut().map(fill).collect();
        // Grok records every subagent, also one of a subagent, in the folder of
        // a session that is none itself.
        let records: Vec<Option<(Subagent, usize)>> = rows
            .iter()
            .map(|Row { session, agent, .. }| {
                let mut found = rows
                    .iter()
                    .enumerate()
                    .filter(|&(at, parent)| {
                        !marked[at]
                            && parent.agent.owner == agent.owner
                            && parent.session.id != session.id
                    })
                    .filter_map(|(at, parent)| {
                        let folder = parent.session.dir.join("subagents").join(&session.id);
                        let told: Subagent = read_json(&folder.join("meta.json"))?;
                        let names_both = told.parent_session_id == parent.session.id
                            && told.child_session_id == session.id;
                        names_both.then_some((told, at))
                    });
                found.next().filter(|_| found.next().is_none())
            })
            .collect();
        for (at, record) in records.iter().enumerate() {
            let record = record
                .as_ref()
                .filter(|(_, parent)| records[*parent].is_none());
            let parent_id = record.map(|(_, parent)| rows[*parent].agent.id.clone());
            let agent = &mut rows[at].agent;
            if let Some((told, _)) = record {
                agent.parent_id = parent_id;
                agent.agent_type = told.subagent_type.as_deref().and_then(name);
                if let Some(task) = told.description.as_deref().and_then(name) {
                    agent.name = task;
                }
            } else if marked[at] {
                agent.notes.push(
                    "Grok marks this session as a subagent's, but TTAM could not tell from Grok's records which session of this process it belongs to, so it is shown as a root."
                        .into(),
                );
                out.unobserved_parents.push(agent.id.clone());
            }
        }
    }

    fn unowned(process: &ProcessInfo, elsewhere: Option<&str>) -> (VerdictStatus, String) {
        let label = label(process);
        let reason = match elsewhere {
            Some(elsewhere) => format!("{label} {elsewhere}"),
            None => format!("{label}: {NOT_FOUND}"),
        };
        (VerdictStatus::Unknown, reason)
    }
}

/// Fill in the row of a live session from what its folder says, and tell
/// whether Grok marks the session as a subagent's.
fn fill(row: &mut Row<'_>) -> bool {
    let (process, dir) = (row.process, &row.session.dir);
    let summary: Option<Summary> = read_json(&dir.join("summary.json"));
    let unread = summary.is_none();
    let summary = summary.unwrap_or_default();
    row.named(
        summary.info.cwd.as_deref(),
        summary.generated_title.as_deref(),
    );
    let agent = &mut row.agent;
    match surface(process) {
        Ok((surface, source)) => {
            agent.surface = Some(surface);
            agent.surface_source = Some(source);
        }
        Err(note) => agent.notes.push(note.into()),
    }
    if unread {
        agent.notes.push(
            "The session's summary.json could not be read, so its folder, title and effort are unknown."
                .into(),
        );
    }
    agent.effort = summary.reasoning_effort.as_deref().and_then(text);
    // A session that the process resumed began before it, and one it
    // opened with `/new` after its start.
    let created = summary.created_at.as_deref().and_then(unix_ms);
    agent.started_at_ms = Some(process.started_at_ms)
        .filter(|&at| at > 0)
        .max(created);
    // `started_at_ms` is the earliest the process can have started, so an
    // event written before it is of a process before this one.
    let since = Some(process.started_at_ms).filter(|&at| at > 0);
    let tail = read_tail(&dir.join("events.jsonl"), since);
    let signals: Option<Signals> = read_json(&dir.join("signals.json"));
    match &tail {
        Some(tail) => {
            (agent.activity, agent.activity_source) = match &tail.state {
                Some(state) => (state.activity, state.source.into()),
                None => (Activity::Unknown, "events.jsonl shows no turn yet".into()),
            };
            agent.activity_since_ms = tail.state.as_ref().and_then(|state| state.since_ms);
            agent.last_activity_ms = tail.last_ms;
            agent.last_tool = tail.tool.clone();
        }
        None => {
            agent.activity_source = "events.jsonl could not be read this pass".into();
        }
    }
    let turned = tail.as_ref().is_some_and(|t| t.turned)
        || signals.as_ref().and_then(|s| s.turn_count).unwrap_or(0) > 0;
    agent.prompt = if turned {
        Prompt::Seen
    } else {
        Prompt::NotSeen(vec![agent.activity_source.clone()])
    };
    if process.suspended {
        agent.activity = Activity::Suspended;
        agent.activity_source = "its process is suspended".into();
        agent.activity_since_ms = None;
    }
    // Grok records no other wait than for an approval.
    agent.waiting_for = (agent.activity == Activity::Waiting).then_some(WaitingFor::Approval);
    agent.model = summary
        .current_model_id
        .as_deref()
        .and_then(text)
        .or_else(|| tail.and_then(|t| t.model));
    // Grok writes the context and its window at the end of each turn, so
    // both stay unknown before the first one ends.
    if let Some(signals) = signals {
        if let Some(used) = signals.context_tokens_used.filter(|&n| n > 0) {
            agent.usage.context_tokens = Some(used);
            agent.usage.context_source =
                Some("Grok signals.json: the context at the newest turn's end".into());
        }
        if let Some(window) = signals.context_window_tokens.filter(|&n| n > 0) {
            agent.usage.context_capacity = Some(window);
            agent.usage.context_capacity_source =
                Some("Grok signals.json: the context window at the newest turn's end".into());
        }
    }
    summary.session_kind.as_deref() == Some("subagent")
}

/// A session folder written as Grok CLI 1.0.92 writes one, from invented
/// values, for the tests and the JSON samples.
#[cfg(test)]
pub(crate) mod fixture {
    use super::*;
    use serde_json::json;
    use std::fs;

    pub(crate) const TS: &str = "2026-11-24T08:00:00.000Z";

    /// `<sessions>/<folder of cwd>/<id>`, made.
    pub(crate) fn dir(home: &Path, cwd: &str, id: &str) -> PathBuf {
        let folder: String = cwd
            .bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    char::from(b).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect();
        let dir = home.join("sessions").join(folder).join(id);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The events of a session's start, before any prompt.
    pub(crate) fn start() -> Vec<serde_json::Value> {
        vec![
            json!({"ts": TS, "type": "mcp_config_resolved", "servers": [], "disabled": []}),
            json!({"ts": TS, "type": "mcp_init_completed", "total_servers": 0}),
        ]
    }

    /// The events of a turn on `model` up to `phase`, and its end when
    /// `phase` is `None`.
    pub(crate) fn turn(model: &str, phase: Option<&str>, at: &str) -> Vec<serde_json::Value> {
        let mut events = vec![
            json!({"ts": at, "type": "turn_started", "turn_number": 0, "model_id": model,
                "session_relationship": "primary"}),
            json!({"ts": at, "type": "loop_started", "loop_index": 0}),
            json!({"ts": at, "type": "phase_changed", "phase": "waiting_for_model"}),
            json!({"ts": at, "type": "first_token"}),
        ];
        events.extend(
            (0..40).map(|_| json!({"ts": at, "type": "phase_changed", "phase": "streaming_text"})),
        );
        match phase {
            None => events.push(json!({"ts": at, "type": "turn_ended", "outcome": "completed"})),
            Some(phase) => events.push(json!({"ts": at, "type": "phase_changed", "phase": phase})),
        }
        events
    }

    pub(crate) fn events(dir: &Path, events: &[serde_json::Value]) {
        let text: String = events.iter().map(|e| format!("{e}\n")).collect();
        fs::write(dir.join("events.jsonl"), text).unwrap();
    }

    pub(crate) fn summary(
        dir: &Path,
        id: &str,
        cwd: &str,
        model: &str,
        title: Option<&str>,
        created: &str,
    ) {
        let mut summary = json!({"info": {"id": id, "cwd": cwd}, "agent_id": id,
            "created_at": created, "updated_at": created, "num_messages": 2,
            "current_model_id": model, "agent_name": "grok-build-plan",
            "sandbox_profile": "off", "reasoning_effort": "high"});
        if let Some(title) = title {
            summary["generated_title"] = json!(title);
        }
        fs::write(dir.join("summary.json"), summary.to_string()).unwrap();
    }

    /// Another value for one field of a JSON file.
    pub(crate) fn set(path: &Path, field: &str, value: &str) {
        let mut file: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        file[field] = json!(value);
        fs::write(path, file.to_string()).unwrap();
    }

    /// A session's kind as Grok CLI 1.0.116 writes it: `subagent`, `headless`
    /// for one of `grok -p`, and none for one of the TUI.
    pub(crate) fn session_kind(dir: &Path, kind: &str) {
        set(&dir.join("summary.json"), "session_kind", kind);
    }

    /// What Grok CLI 1.0.116 writes of a subagent: its session's kind, and in
    /// the folder of the session that started it what it was started for.
    pub(crate) fn subagent(root: &Path, dir: &Path, kind: &str, task: &str) {
        let id = dir.file_name().unwrap().to_str().unwrap();
        session_kind(dir, "subagent");
        let meta = root.join("subagents").join(id);
        fs::create_dir_all(&meta).unwrap();
        let meta = meta.join("meta.json");
        let told = json!({"subagent_id": id, "child_session_id": id, "subagent_type": kind,
            "parent_session_id": root.file_name().unwrap().to_str().unwrap(),
            "description": task, "prompt": "synthetic", "status": "running", "started_at": TS});
        fs::write(meta, told.to_string()).unwrap();
    }

    pub(crate) fn signals(dir: &Path, turns: u64, used: u64, window: u64) {
        let signals = json!({"turnCount": turns, "contextTokensUsed": used,
            "contextWindowTokens": window, "contextWindowUsage": used * 100 / window,
            "primaryModelId": "synthetic"});
        fs::write(dir.join("signals.json"), signals.to_string()).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::super::held::{self, REDISCOVER_AFTER};
    use super::fixture::{TS, events, session_kind, set, signals, start, subagent, summary, turn};
    use super::*;
    use crate::model::{Liveness, Missed};
    use serde_json::json;
    use std::fs;
    use std::sync::atomic::AtomicBool;

    const SESSION: &str = "01a20000-0000-7000-8000-000000000001";
    const OTHER: &str = "01a20000-0000-7000-8000-000000000002";
    const CWD: &str = "/work/synthetic project";
    const MODEL: &str = "grok-synthetic";

    fn process(pid: u32, args: &[&str]) -> ProcessInfo {
        ProcessInfo {
            cwd: Some("/work/from-cwd".into()),
            started_at_ms: 1_000,
            ..ProcessInfo::new(
                ProcessKey {
                    pid,
                    started: u64::from(pid) * 10,
                },
                "/home/someone/.grok/bin/grok",
                args.iter().map(|a| (*a).to_owned()).collect(),
            )
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        home: Home,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = fs::canonicalize(dir.path()).unwrap().join(".grok");
            fs::create_dir_all(path.join("sessions")).unwrap();
            // Files beside the folders, as Grok keeps them.
            fs::write(path.join("sessions").join("session_search.sqlite"), b"").unwrap();
            Self {
                _dir: dir,
                home: Home {
                    label: "grok".into(),
                    path,
                    origin: crate::model::Origin::Named,
                },
            }
        }

        fn dir(&self, id: &str) -> PathBuf {
            fixture::dir(&self.home.path, CWD, id)
        }

        /// A session after `turns` ended turns, and a newest one in `phase`.
        fn session(&self, id: &str, title: Option<&str>, phase: Option<&str>) -> PathBuf {
            let dir = self.dir(id);
            summary(&dir, id, CWD, MODEL, title, TS);
            let mut all = start();
            all.extend(turn(MODEL, phase, "2026-11-24T08:01:00.000Z"));
            events(&dir, &all);
            signals(&dir, 1, 12_800, 256_000);
            dir
        }

        fn cli(&self) -> ProcessInfo {
            ProcessInfo {
                provider_home: Some(crate::model::ProcessHome::Resolved(self.home.path.clone())),
                ..process(4100, &["grok"])
            }
        }

        /// A pass in which each session of `holds` is held by its process.
        fn pass(
            &self,
            collector: &mut GrokCollector,
            processes: &[ProcessInfo],
            holds: &[(&str, ProcessKey)],
        ) -> (ProviderResult, Vec<PathBuf>) {
            held::fixture::pass(collector, &self.home, processes, holds, true)
        }
    }

    #[test]
    fn the_arguments_tell_the_cli_from_the_acp_server_and_commands() {
        for (args, expected) in [
            (&["grok"][..], Mode::Cli),
            (&["grok", "-m", "grok-build"], Mode::Cli),
            (
                &["grok", "-p", "say hi", "--output-format", "json"],
                Mode::Cli,
            ),
            (&["grok", "--resume", SESSION], Mode::Cli),
            // The most recent session, one by its title, and options after either.
            (&["grok", "--resume"], Mode::Cli),
            (&["grok", "-r", "-m", "grok-build"], Mode::Cli),
            (&["grok", "-r", "tidy"], Mode::Cli),
            (&["grok", "-w", "feature", "fix the test"], Mode::Cli),
            (&["grok", "fix the test"], Mode::Cli),
            (&["grok", "Why", "does", "it", "fail"], Mode::Cli),
            (&["grok", "--agent", "reviewer"], Mode::Cli),
            (&["grok", "--mode", "plan"], Mode::Cli),
            (&["grok", "-w", "--", "tidy"], Mode::Cli),
            (
                &["grok", "--leader-socket", "/work/x", "agent", "stdio"],
                Mode::Acp,
            ),
            (
                &["grok", "--header", "Name: value", "agent", "stdio"],
                Mode::Acp,
            ),
            (
                &[
                    "grok",
                    "--append-system-prompt",
                    "Be brief.",
                    "agent",
                    "stdio",
                ],
                Mode::Acp,
            ),
            // An option in neither list: text after it is a prompt or its value.
            (&["grok", "--always-approve", "fix the test"], Mode::Cli),
            (&["grok", "--always-approve", "agent", "stdio"], Mode::Acp),
            (
                &["grok", "--later", "Some value", "agent", "stdio"],
                Mode::Unclear,
            ),
            (&["grok", "--model=agent"], Mode::Cli),
            (&["grok", "agent", "stdio"], Mode::Acp),
            (
                &["grok.exe", "agent", "stdio", "--always-approve"],
                Mode::Acp,
            ),
            (&["grok", "--model", "x", "agent", "stdio"], Mode::Acp),
            // As T3 Code starts it.
            (
                &["grok.EXE", "agent", "--always-approve", "stdio"],
                Mode::Acp,
            ),
            (&["grok", "--cwd", "/work/project"], Mode::Cli),
            (
                &["grok", "--sandbox", "workspace", "--prompt-file", "fix"],
                Mode::Cli,
            ),
            (&["grok", "-p", "say", "hi"], Mode::Cli),
            (&["grok", "say", "-p", "hi"], Mode::Cli),
            (&["grok", "say", "--print", "hi"], Mode::Cli),
            (&["grok", "--cwd"], Mode::Unclear),
            (&["grok", "agent", "headless"], Mode::Unclear),
            (&["grok", "models"], Mode::Unclear),
            (&["grok", "-m"], Mode::Unclear),
        ] {
            assert_eq!(
                mode(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>()),
                expected,
                "{args:?}"
            );
        }
        assert_eq!(mode(&[]), Mode::Unknown);
    }

    #[test]
    fn an_agent_executable_is_grok_s_only_in_its_own_bin_folder() {
        for (path, grok) in [
            ("/home/someone/.grok/bin/grok", true),
            ("/usr/local/bin/grok", true),
            (r"C:\Users\someone\.grok\bin\grok.exe", true),
            (r"C:\Users\someone\.grok\bin\agent.exe", true),
            ("/home/someone/.grok/bin/agent", true),
            // The Cursor CLI installs an `agent` too.
            ("/home/someone/.local/bin/agent", false),
            (
                r"C:\Users\someone\AppData\Local\cursor-agent\agent.exe",
                false,
            ),
            ("/home/someone/.grok/agent", false),
        ] {
            let path = PathBuf::from(path);
            assert_eq!(is_executable(&path), grok, "{path:?}");
            let process = ProcessInfo {
                executable: path.clone(),
                ..process(1, &["agent", "stdio"])
            };
            assert_eq!(
                crate::platform::provider_for_process(&process) == Some(Provider::Grok),
                grok,
                "{path:?}"
            );
        }
    }

    #[test]
    fn the_tail_of_the_events_tells_the_turn_s_state() {
        const ASKED: &str = "2026-11-24T08:02:00.000Z";
        const ANSWERED: &str = "2026-11-24T08:05:00.000Z";
        let state = |lines: Vec<serde_json::Value>| {
            let events: Vec<Event> = lines
                .into_iter()
                .map(|l| serde_json::from_value(l).unwrap())
                .collect();
            turn_state(&events, None).map(|state| (state.activity, state.since_ms))
        };
        assert_eq!(state(start()), None);
        assert_eq!(
            state(turn(MODEL, None, TS)),
            Some((Activity::Idle, unix_ms(TS)))
        );
        assert_eq!(
            state(turn(MODEL, Some("streaming_reasoning"), TS)),
            Some((Activity::Working, unix_ms(TS)))
        );
        let mut approval = turn(MODEL, Some("streaming_text"), TS);
        approval.extend([
            json!({"ts": ASKED, "type": "tool_started"}),
            json!({"ts": ASKED, "type": "phase_changed", "phase": "permission_prompt"}),
            json!({"ts": ASKED, "type": "permission_requested"}),
        ]);
        assert_eq!(
            state(approval.clone()),
            Some((Activity::Waiting, unix_ms(ASKED)))
        );
        approval.extend([
            json!({"ts": ANSWERED, "type": "permission_resolved", "decision": "allow", "wait_ms": 0}),
            json!({"ts": ANSWERED, "type": "phase_changed", "phase": "tool_execution"}),
            json!({"ts": ANSWERED, "type": "mcp_server_connected"}),
        ]);
        assert_eq!(
            state(approval.clone()),
            Some((Activity::Working, unix_ms(ANSWERED)))
        );
        // Grok asks and answers at once for a call that needs no approval.
        let mut allowed = turn(MODEL, Some("streaming_text"), TS);
        allowed.extend([
            json!({"ts": ASKED, "type": "permission_requested"}),
            json!({"ts": ASKED, "type": "permission_resolved", "decision": "allow", "wait_ms": 0}),
            json!({"ts": ANSWERED, "type": "phase_changed", "phase": "tool_execution"}),
        ]);
        assert_eq!(
            state(allowed.clone()),
            Some((Activity::Working, unix_ms(TS)))
        );
        // A tail that begins within the turn does not say when it began.
        assert_eq!(
            state(allowed.split_off(10)),
            Some((Activity::Working, None))
        );
    }

    #[test]
    fn a_long_event_log_is_read_from_its_end() {
        let f = Fixture::new();
        let dir = f.dir(SESSION);
        let mut all = start();
        for _ in 0..30 {
            all.extend(turn(MODEL, None, TS));
        }
        all.extend(turn(
            "grok-newer",
            Some("streaming_text"),
            "2026-11-24T09:00:00.000Z",
        ));
        events(&dir, &all);
        assert!(fs::metadata(dir.join("events.jsonl")).unwrap().len() > TAIL);
        let tail = read_tail(&dir.join("events.jsonl"), None).unwrap();
        assert_eq!(
            tail.state.map(|state| state.activity),
            Some(Activity::Working)
        );
        assert_eq!(tail.model.as_deref(), Some("grok-newer"));
        assert_eq!(tail.last_ms, unix_ms("2026-11-24T09:00:00.000Z"));
    }

    /// Its state is what its events say, also where one of them holds
    /// something else than a name, and the tool before is never named.
    #[test]
    fn a_session_that_waits_for_approval_names_the_tool_it_asks_for() {
        let f = Fixture::new();
        let dir = f.session(SESSION, None, Some("streaming_text"));
        let cli = f.cli();
        let held = [(SESSION, cli.key)];
        let mut collector = GrokCollector::new();
        for (name, tool) in [
            (json!("run_terminal_command"), Some("run_terminal_command")),
            (json!(null), None),
            (json!(" \u{0}"), None),
            (json!({ "unexpected": 1 }), None),
        ] {
            let mut all = turn(MODEL, Some("streaming_text"), TS);
            all.extend([
                json!({"ts": TS, "type": "tool_started", "tool_name": "read_file"}),
                json!({"ts": TS, "type": "tool_completed", "tool_name": "read_file"}),
                json!({"ts": TS, "type": "tool_started", "tool_name": name}),
                json!({"ts": TS, "type": "phase_changed", "phase": "permission_prompt"}),
                json!({"ts": TS, "type": "permission_requested", "tool_name": name}),
            ]);
            let mut shown = |all: &[serde_json::Value]| {
                events(&dir, all);
                let (result, _) = f.pass(&mut collector, std::slice::from_ref(&cli), &held);
                let row = &result.agents[0];
                (row.activity, row.waiting_for, row.last_tool.clone())
            };
            let tool = tool.map(String::from);
            let approval = Some(WaitingFor::Approval);
            assert_eq!(
                shown(&all),
                (Activity::Waiting, approval, tool.clone()),
                "{name}"
            );
            all.push(json!({"ts": TS, "type": "permission_resolved", "tool_name": name}));
            assert_eq!(shown(&all), (Activity::Working, None, tool), "{name}");
        }
    }

    #[test]
    fn a_held_session_shows_what_its_folder_says() {
        let f = Fixture::new();
        f.session(SESSION, Some("Synthetic task"), None);
        let cli = f.cli();
        let (result, asked) = f.pass(
            &mut GrokCollector::new(),
            std::slice::from_ref(&cli),
            &[(SESSION, cli.key)],
        );
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let row = &result.agents[0];
        assert_eq!(row.provider, Provider::Grok);
        assert_eq!(row.conversation.session_id, SESSION);
        assert_eq!(row.liveness, Liveness::Confirmed);
        assert_eq!(row.evidence, crate::platform::GROK_OWNER);
        assert_eq!(row.name, "Synthetic task");
        assert_eq!(row.project.as_deref(), Some(CWD));
        assert_eq!(
            (
                row.surface.as_deref(),
                row.model.as_deref(),
                row.effort.as_deref()
            ),
            (Some("cli"), Some(MODEL), Some("high"))
        );
        assert_eq!(row.activity, Activity::Idle);
        assert_eq!(
            (row.usage.context_tokens, row.usage.context_capacity),
            (Some(12_800), Some(256_000))
        );
        assert_eq!(row.last_activity_ms, unix_ms("2026-11-24T08:01:00.000Z"));
        // The session was made after its process started, as `/new` makes one.
        assert_eq!(row.started_at_ms, unix_ms(TS));
        assert_eq!(row.prompt, Prompt::Seen);
        assert!(row.notes.is_empty(), "{:?}", row.notes);
        assert!(
            result
                .verdicts
                .iter()
                .any(|v| v.status == VerdictStatus::Shown)
        );
    }

    #[test]
    fn a_session_before_its_first_prompt_has_no_context_and_shows_no_prompt() {
        let f = Fixture::new();
        let dir = f.dir(SESSION);
        let verbatim = r"\\?\C:\work\synthetic project";
        summary(&dir, SESSION, verbatim, MODEL, None, TS);
        events(&dir, &start());
        let cli = f.cli();
        let (result, _) = f.pass(
            &mut GrokCollector::new(),
            std::slice::from_ref(&cli),
            &[(SESSION, cli.key)],
        );
        let row = &result.agents[0];
        assert!(matches!(row.prompt, Prompt::NotSeen(_)));
        assert_eq!(row.project.as_deref(), Some(r"C:\work\synthetic project"));
        assert_eq!(row.activity, Activity::Unknown);
        assert_eq!(
            (row.usage.context_tokens, row.usage.context_capacity),
            (None, None)
        );
        assert_eq!(row.name, "synthetic project");
    }

    #[test]
    fn a_session_resumed_after_a_stop_mid_tool_is_idle_until_its_new_process_starts_a_turn() {
        let f = Fixture::new();
        let dir = f.dir(SESSION);
        summary(&dir, SESSION, CWD, MODEL, Some("Resumed"), TS);
        // The process stopped mid-tool, which writes no end event; an hour
        // later a new one resumed the session and started its MCP servers.
        let resumed_at = "2026-11-24T09:00:00.000Z";
        let mut all = start();
        all.extend(turn(
            MODEL,
            Some("tool_execution"),
            "2026-11-24T08:01:00.000Z",
        ));
        all.extend([
            // Nothing says which process this is of.
            json!({"ts": 1_795_507_260_000_u64, "type": "permission_requested"}),
            json!({"ts": resumed_at, "type": "mcp_config_resolved", "servers": [], "disabled": []}),
            json!({"ts": resumed_at, "type": "mcp_init_completed", "total_servers": 0}),
        ]);
        events(&dir, &all);
        let row = |started: &str| {
            let holder = ProcessInfo {
                started_at_ms: unix_ms(started).unwrap(),
                ..f.cli()
            };
            let (result, _) = f.pass(
                &mut GrokCollector::new(),
                std::slice::from_ref(&holder),
                &[(SESSION, holder.key)],
            );
            result.agents.into_iter().next().expect("a row")
        };
        let resumed = row("2026-11-24T08:59:59.500Z");
        assert_eq!(
            resumed.activity,
            Activity::Idle,
            "{}",
            resumed.activity_source
        );
        // The turn before is still evidence of a prompt.
        assert_eq!(resumed.prompt, Prompt::Seen);
        assert_eq!(resumed.last_activity_ms, unix_ms(resumed_at));
        // The process that wrote the turn shows it as it was left.
        assert_eq!(row(TS).activity, Activity::Working);
    }

    #[test]
    fn a_session_whose_process_exited_or_that_nobody_holds_has_no_row() {
        let f = Fixture::new();
        f.session(SESSION, None, Some("tool_execution"));
        let cli = f.cli();
        // The events end mid-turn, and no process holds them.
        let (result, _) = f.pass(&mut GrokCollector::new(), std::slice::from_ref(&cli), &[]);
        assert!(result.agents.is_empty());
        // A process that exited after the question proves nothing either.
        let (result, _) = f.pass(&mut GrokCollector::new(), &[], &[(SESSION, cli.key)]);
        assert!(result.agents.is_empty());
    }

    #[test]
    fn a_process_of_another_app_is_not_asked_about() {
        let f = Fixture::new();
        f.session(SESSION, None, None);
        let other = ProcessInfo {
            executable: "/tools/claude".into(),
            args: vec!["claude".into()],
            provider_home: None,
            ..f.cli()
        };
        let (result, asked) = f.pass(
            &mut GrokCollector::new(),
            std::slice::from_ref(&other),
            &[(SESSION, other.key)],
        );
        assert!(result.agents.is_empty() && asked.is_empty(), "{asked:?}");
    }

    /// Which session a process holds is known only while its home is read.
    #[test]
    fn a_process_gets_a_decision_again_once_its_home_is_not_read() {
        let f = Fixture::new();
        f.session(SESSION, None, None);
        let cli = f.cli();
        let processes = std::slice::from_ref(&cli);
        let mut collector = GrokCollector::new();
        let decided = |collector: &GrokCollector| {
            let looks = &mut crate::homes::Looks::default();
            super::super::Sessions::unowned(collector, &cli, &[], &[], looks).is_some()
        };
        let _ = f.pass(&mut collector, processes, &[(SESSION, cli.key)]);
        assert!(!decided(&collector));
        let homes = crate::homes::PassHomes {
            read: Vec::new(),
            unknown: vec![f.home.clone()],
        };
        let stop = AtomicBool::new(false);
        collector.collect_homes(&homes, processes, &stop, |_, _| unreachable!());
        assert!(decided(&collector));
    }

    #[test]
    fn one_process_with_two_sessions_shows_both_through_it() {
        let f = Fixture::new();
        f.session(SESSION, Some("First"), None);
        f.session(OTHER, Some("Second"), Some("streaming_text"));
        let cli = f.cli();
        let (result, _) = f.pass(
            &mut GrokCollector::new(),
            std::slice::from_ref(&cli),
            &[(SESSION, cli.key), (OTHER, cli.key)],
        );
        assert_eq!(result.agents.len(), 2);
        assert!(result.agents.iter().all(|a| a.owner == cli.key));
        let mut snapshot = crate::model::Snapshot::empty();
        crate::collector::absorb(&mut snapshot, &mut Vec::new(), "grok-home".into(), result);
        snapshot
            .owners
            .insert(cli.key, crate::platform::owner_process(&cli));
        let row = snapshot.agents[0].id.clone();
        assert_eq!(
            crate::kill::check_row(&snapshot, &row, &[]).unwrap_err(),
            crate::kill::GROK
        );
    }

    /// Grok records a subagent, also one of a subagent, in the folder of the
    /// session that its process runs.
    #[test]
    fn a_subagent_is_below_the_session_whose_folder_records_it() {
        const CHILD: &str = "01a20000-0000-7000-8000-000000000003";
        const LOST: &str = "01a20000-0000-7000-8000-000000000004";
        let f = Fixture::new();
        let elsewhere = f.session(SESSION, Some("Elsewhere"), None);
        let root = f.session(OTHER, Some("Root"), None);
        let child = f.session(CHILD, Some("A title"), Some("permission_prompt"));
        let lost = f.session(LOST, Some("Lost"), None);
        subagent(&root, &child, "explore", "Read the synthetic files");
        session_kind(&root, "headless");
        // Of a session that another process runs.
        subagent(&elsewhere, &lost, "explore", "Not looked at");
        let (cli, other) = (
            f.cli(),
            ProcessInfo {
                key: process(4200, &["grok"]).key,
                ..f.cli()
            },
        );
        let held = [
            (SESSION, other.key),
            (OTHER, cli.key),
            (CHILD, cli.key),
            (LOST, cli.key),
        ];
        let processes = [cli, other];
        let (result, _) = f.pass(&mut GrokCollector::new(), &processes, &held);
        let row = |id: &str| {
            let row = result
                .agents
                .iter()
                .find(|a| a.conversation.session_id == id);
            row.expect(id)
        };
        for root in [SESSION, OTHER].map(row) {
            assert_eq!(root.parent_id, None);
            assert!(root.notes.is_empty(), "{:?}", root.notes);
        }
        let child = row(CHILD);
        assert_eq!(child.parent_id.as_ref(), Some(&row(OTHER).id));
        assert_eq!(child.agent_type.as_deref(), Some("explore"));
        assert_eq!(child.name, "Read the synthetic files");
        assert!(child.notes.is_empty(), "{:?}", child.notes);
        let lost = row(LOST);
        assert_eq!(
            (lost.parent_id.as_ref(), lost.name.as_str()),
            (None, "Lost")
        );
        assert!(
            lost.notes[0].contains("shown as a root"),
            "{:?}",
            lost.notes
        );
        assert_eq!(result.unobserved_parents, std::slice::from_ref(&lost.id));
    }

    #[test]
    fn a_subagent_s_parent_is_the_one_session_that_its_record_names() {
        const CHILD: &str = "01a20000-0000-7000-8000-000000000003";
        type Change = fn(&Path, &Path, &Path);
        let record = |root: &Path| root.join("subagents").join(CHILD).join("meta.json");
        let cases: [(&str, bool, Change); 8] = [
            ("as Grok writes it", true, |_, _, _| ()),
            ("no summary to mark it", true, |_, _, child| {
                fs::write(child.join("summary.json"), "{").unwrap();
            }),
            ("no record", false, |record, _, _| {
                fs::remove_file(record).unwrap()
            }),
            ("another parent", false, |record, _, _| {
                set(record, "parent_session_id", OTHER);
            }),
            ("another child", false, |record, _, _| {
                set(record, "child_session_id", OTHER);
            }),
            ("two parents", false, |_, other, child| {
                subagent(other, child, "explore", "Another task");
            }),
            ("a parent that Grok marks", false, |record, _, _| {
                let root = record.ancestors().nth(3).unwrap();
                set(&root.join("summary.json"), "session_kind", "subagent");
            }),
            (
                "a parent that is recorded itself",
                false,
                |record, other, _| {
                    let root = record.ancestors().nth(3).unwrap();
                    subagent(other, root, "explore", "Another task");
                    fs::write(root.join("summary.json"), "{").unwrap();
                },
            ),
        ];
        for (case, below, change) in cases {
            let f = Fixture::new();
            let root = f.session(SESSION, Some("Root"), None);
            let other = f.session(OTHER, Some("Other"), None);
            let child = f.session(CHILD, Some("A title"), None);
            subagent(&root, &child, "explore", "The task");
            change(&record(&root), &other, &child);
            let cli = f.cli();
            let held = [SESSION, OTHER, CHILD].map(|id| (id, cli.key));
            let (result, _) = f.pass(&mut GrokCollector::new(), &[cli], &held);
            let row = |id: &str| {
                let mut rows = result.agents.iter();
                rows.find(|a| a.conversation.session_id == id).unwrap()
            };
            let child = row(CHILD);
            let told = (
                child.parent_id.as_ref(),
                child.agent_type.as_deref(),
                child.name.as_str(),
            );
            if below {
                assert_eq!(
                    told,
                    (Some(&row(SESSION).id), Some("explore"), "The task"),
                    "{case}"
                );
                assert!(result.unobserved_parents.is_empty(), "{case}");
            } else {
                assert_eq!(told, (None, None, "A title"), "{case}");
                assert!(
                    child.notes[0].contains("shown as a root"),
                    "{case}: {:?}",
                    child.notes
                );
            }
        }
    }

    #[test]
    fn an_acp_session_is_named_after_the_program_that_started_its_server() {
        let f = Fixture::new();
        f.session(SESSION, None, None);
        let server = ProcessInfo {
            launcher: Some("T3 Code (Beta).exe".into()),
            ..process(4200, &["grok", "agent", "stdio"])
        };
        let (result, _) = f.pass(
            &mut GrokCollector::new(),
            std::slice::from_ref(&server),
            &[(SESSION, server.key)],
        );
        let row = &result.agents[0];
        assert_eq!(row.surface.as_deref(), Some("t3-code"));
        let unknown = process(4300, &["grok", "agent", "stdio"]);
        let (result, _) = f.pass(
            &mut GrokCollector::new(),
            std::slice::from_ref(&unknown),
            &[(SESSION, unknown.key)],
        );
        assert_eq!(result.agents[0].surface.as_deref(), Some("acp"));
    }

    #[test]
    fn an_older_session_is_asked_about_only_while_a_process_shows_none() {
        let f = Fixture::new();
        f.session(SESSION, None, None);
        let late = ProcessInfo {
            started_at_ms: crate::model::now_ms() + 60_000,
            ..f.cli()
        };
        let mut collector = GrokCollector::new();
        let (result, asked) = f.pass(&mut collector, std::slice::from_ref(&late), &[]);
        assert_eq!(asked.len(), 1);
        assert!(result.agents.is_empty());
        let verdict = super::super::Sessions::unowned(
            &collector,
            &late,
            std::slice::from_ref(&f.home),
            std::slice::from_ref(&f.home),
            &mut crate::homes::Looks::default(),
        )
        .unwrap();
        assert_eq!(verdict.reason, format!("Grok CLI: {NOT_FOUND}"));
        // It resumes the session, found when the older ones are looked at
        // again.
        let found = (0..=REDISCOVER_AFTER).any(|_| {
            let (result, _) = f.pass(
                &mut collector,
                std::slice::from_ref(&late),
                &[(SESSION, late.key)],
            );
            result.agents.len() == 1
        });
        assert!(found);
        // Once every process shows one, an older session it does not hold
        // waits.
        f.session(OTHER, None, None);
        let mut fresh = GrokCollector::new();
        let _ = f.pass(
            &mut fresh,
            std::slice::from_ref(&late),
            &[(SESSION, late.key)],
        );
        let (_, asked) = f.pass(
            &mut fresh,
            std::slice::from_ref(&late),
            &[(SESSION, late.key)],
        );
        assert_eq!(asked, [f.dir(SESSION).join("events.jsonl")]);
    }

    #[test]
    fn an_idle_home_asks_about_new_sessions_and_looks_at_the_older_ones_again_now_and_then() {
        let f = Fixture::new();
        let older = [SESSION, OTHER];
        for id in older {
            f.session(id, None, None);
        }
        // A TUI at its trust prompt holds no session.
        let tui = f.cli();
        let mut collector = GrokCollector::new();
        let pass = |collector: &mut GrokCollector, processes: &[ProcessInfo]| {
            let (_, asked) = f.pass(collector, processes, &[]);
            let mut asked: Vec<String> = asked
                .iter()
                .map(|file| {
                    file.parent()
                        .unwrap()
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            asked.sort();
            asked
        };
        let one = std::slice::from_ref(&tui);
        assert_eq!(pass(&mut collector, one), older);
        // A new session is asked about in the pass that sees its folder
        // change, and one from before that folder's last change is not
        // asked about again. (The last one before may be, as a listing on
        // Windows tells a folder's time at its creation or a later write.)
        const NEW: &str = "01a20000-0000-7000-8000-000000000003";
        // NTFS dates a folder by a clock that moves in ticks of up to 16 ms,
        // and a change within the tick of the one before leaves no trace.
        std::thread::sleep(std::time::Duration::from_millis(50));
        f.session(NEW, None, None);
        let asked = pass(&mut collector, one);
        assert!(
            asked.contains(&NEW.to_owned()) && !asked.contains(&SESSION.to_owned()),
            "{asked:?}"
        );
        assert_eq!(pass(&mut collector, one), Vec::<String>::new());
        // They are looked at again within a bounded number of passes.
        let again = (0..REDISCOVER_AFTER)
            .map(|_| pass(&mut collector, one))
            .find(|asked| !asked.is_empty());
        assert_eq!(again, Some(vec![SESSION.into(), OTHER.into(), NEW.into()]));
        // And at once when another Grok process starts.
        pass(&mut collector, one);
        let both = [tui.clone(), process(4200, &["grok"])];
        assert_eq!(pass(&mut collector, &both).len(), 3);
    }

    #[test]
    fn a_session_in_the_folder_of_a_long_working_directory_is_found() {
        let f = Fixture::new();
        // Grok names the folder of a working directory whose encoded name
        // would pass 255 bytes by a slug and a hash, with a `.cwd` file.
        let dir = f
            .home
            .path
            .join("sessions")
            .join("synthetic-long-project-0a1b2c3d")
            .join(SESSION);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.parent().unwrap().join(".cwd"), CWD).unwrap();
        summary(&dir, SESSION, CWD, MODEL, Some("Long"), TS);
        events(&dir, &start());
        let cli = f.cli();
        let (result, _) = f.pass(
            &mut GrokCollector::new(),
            std::slice::from_ref(&cli),
            &[(SESSION, cli.key)],
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert_eq!(result.agents.len(), 1);
        assert_eq!(result.agents[0].name, "Long");
    }

    /// A session is shown while a running process holds its events file, as
    /// the system answers it, and not once that process has ended.
    #[test]
    fn a_session_is_shown_while_a_running_process_holds_its_events_file() {
        let f = Fixture::new();
        let dir = f.session(SESSION, Some("Synthetic task"), None);
        f.session(OTHER, None, None);
        let holder = crate::platform::tests::Holder::start(&[&dir.join("events.jsonl")]);
        let cli = ProcessInfo {
            key: holder.key(),
            ..f.cli()
        };
        let mut collector = GrokCollector::new();
        let stop = AtomicBool::new(false);
        let mut pass = || {
            let homes = crate::homes::PassHomes {
                read: vec![f.home.clone()],
                unknown: Vec::new(),
            };
            let mut results = collector.collect_homes(
                &homes,
                std::slice::from_ref(&cli),
                &stop,
                |files, candidates| {
                    crate::platform::file_owners(files, candidates, &Missed::default(), &stop)
                },
            );
            results.pop().expect("the home's result").1
        };
        let result = pass();
        assert_eq!(result.agents.len(), 1, "{:?}", result.diagnostics);
        let row = &result.agents[0];
        assert_eq!(row.conversation.session_id, SESSION);
        assert_eq!(row.liveness, Liveness::Confirmed);
        assert_eq!(row.evidence, crate::platform::GROK_OWNER);
        drop(holder);
        assert!(pass().agents.is_empty());
    }
}
