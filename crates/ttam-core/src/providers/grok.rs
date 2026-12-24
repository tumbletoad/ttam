//! Grok CLI sessions. A session is live only while a Grok process holds its
//! `sessions/<folder>/<id>/events.jsonl` open (docs/design.md). The other
//! files of the session folder only describe a session whose owner was
//! found that way; none of them proves one, and neither does
//! `active_sessions.json`. A Grok process that holds no `events.jsonl` is a
//! short command or a TUI at its trust prompt.

use super::held::{Held, Layout, Ownership, Sessions};
use crate::model::{
    Activity, Agent, Conversation, Diagnostic, Home, Liveness, Missed, ProcessInfo, ProcessKey,
    Prompt, Provider, ProviderResult, RowKind, Usage, Verdict, VerdictStatus,
};
use crate::token_usage::lenient;
use serde::Deserialize;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_SESSIONS: usize = 64;
/// The most of `summary.json` and of `signals.json` that is read.
const MAX_META: u64 = 64 * 1024;
/// The end of `events.jsonl` that is read: Grok writes a `phase_changed`
/// line for every streamed chunk, so the turn's state is at its end.
const TAIL: u64 = 64 * 1024;
const MAX_TEXT: usize = 128;
/// What a Grok process without a row may still hold.
const NOT_FOUND: &str = "no session events file of this process was found; a short command and a TUI at its trust prompt hold none, and a session it resumed is looked for among the older sessions and may not be found yet";
const RESUMED: &str = "limit: a session that a Grok process resumed may not have been found yet";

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

/// The CLI's options that take a value, as its README (1.0.92) documents
/// them for the TUI, headless mode and `agent`.
const VALUE_OPTIONS: &[&str] = &[
    "m",
    "model",
    "s",
    "session-id",
    "r",
    "resume",
    "cwd",
    "prompt",
    "rules",
    "sandbox",
    "agent-profile",
    "allow",
    "deny",
    "tools",
    "disallowed-tools",
    "reasoning-effort",
    "effort",
    "permission-mode",
    "max-turns",
    "output-format",
    "plugin-dir",
    "debug-file",
    "web-search-model",
    "grok-ws-url",
];

pub fn mode(args: &[String]) -> Mode {
    if !crate::platform::arguments_known(args) {
        return Mode::Unknown;
    }
    let mut words = Vec::new();
    let mut args = args[1..].iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        match arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) {
            // A headless prompt: the words around `-p` are joined to it.
            Some("p" | "single") => return Mode::Cli,
            Some(name) if !name.is_empty() => {
                if !name.contains('=') && VALUE_OPTIONS.contains(&name) && args.next().is_none() {
                    return Mode::Unclear;
                }
            }
            _ => words.push(arg.as_str()),
        }
        if words.len() == 2 {
            break;
        }
    }
    match words[..] {
        [] => Mode::Cli,
        ["agent", "stdio"] => Mode::Acp,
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

fn text(value: &str) -> Option<String> {
    let value: String = crate::model::clean_text(value.trim())
        .chars()
        .take(MAX_TEXT)
        .collect();
    (!value.is_empty()).then_some(value)
}

fn timestamp(value: &str) -> Option<u64> {
    time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .ok()
        .and_then(|t| u64::try_from(t.unix_timestamp_nanos() / 1_000_000).ok())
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

/// `None` when it is missing, larger than [`MAX_META`] or not understood.
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    crate::watch::progress();
    let file = File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_META {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_META).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// A line of `events.jsonl`, as far as it is read.
#[derive(Deserialize)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default, deserialize_with = "lenient")]
    ts: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    phase: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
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
    let at = |event: &Event| event.ts.as_deref().and_then(timestamp);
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
            .find_map(|e| e.ts.as_deref().and_then(timestamp)),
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

#[derive(Default)]
pub struct GrokCollector {
    homes: HashMap<PathBuf, Sessions>,
}

/// A session lives in `sessions/<folder>/<id>/`. The folder is the
/// URL-encoded working directory, or a slug and a hash when that name would
/// be too long, so any folder may hold sessions.
const LAYOUT: Layout = Layout {
    provider: "Grok",
    dir: "sessions",
    folder: |_| true,
    held: "events.jsonl",
    sign: "events.jsonl",
    session: "session",
    file: "session event file",
    evidence: crate::platform::GROK_OWNER,
};

impl GrokCollector {
    pub fn new() -> Self {
        Self::default()
    }

    /// The rows of the homes the pass reads, with `ask` telling which
    /// candidates hold the files.
    fn collect_homes(
        &mut self,
        homes: &crate::homes::PassHomes,
        processes: &[ProcessInfo],
        stop: &AtomicBool,
        mut ask: impl FnMut(&[PathBuf], &[ProcessKey]) -> crate::platform::FileOwners,
    ) -> Vec<(String, ProviderResult)> {
        self.homes.retain(|path, _| {
            homes
                .read
                .iter()
                .chain(&homes.unknown)
                .any(|home| &home.path == path)
        });
        for state in self.homes.values_mut() {
            state.holders.clear();
        }
        let mut results = Vec::with_capacity(homes.read.len());
        for home in &homes.read {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let subject = crate::watch::Subject::Home(Provider::Grok, &home.label);
            let Some(result) = crate::watch::reading(subject, || {
                let ownership = self.owners_with(home, processes, &mut ask);
                if stop.load(Ordering::Relaxed) {
                    return None;
                }
                let mut result = self.collect(home, processes, &ownership.sessions);
                result.diagnostics.splice(0..0, ownership.diagnostics);
                Some(result)
            }) else {
                break;
            };
            results.push((home.id(Provider::Grok), result));
        }
        results
    }

    /// The processes that run the home's sessions, by the `events.jsonl`
    /// each holds open.
    pub(crate) fn owners_with(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        ask: impl FnOnce(&[PathBuf], &[ProcessKey]) -> crate::platform::FileOwners,
    ) -> Ownership {
        let ours = |p: &&ProcessInfo| {
            p.home()
                .is_some_and(|path| crate::homes::listed(std::slice::from_ref(home), path))
        };
        let grok: Vec<&ProcessInfo> = processes
            .iter()
            .filter(|p| crate::platform::provider_for_process(p) == Some(Provider::Grok))
            .filter(|p| p.provider_home.is_none() || ours(p))
            .collect();
        if grok.is_empty() {
            return Ownership::default();
        }
        self.homes.entry(home.path.clone()).or_default().find(
            &LAYOUT,
            &home.path.join(LAYOUT.dir),
            &format!("grok:{}", home.label),
            &grok,
            |_| true,
            ask,
        )
    }

    /// The rows of the home's live sessions, each shown through the first
    /// live process that holds its `events.jsonl`.
    pub(crate) fn collect(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        held: &[Held],
    ) -> ProviderResult {
        let mut out = ProviderResult::default();
        let source = format!("grok:{}", home.label);
        let live: HashMap<ProcessKey, &ProcessInfo> =
            processes.iter().map(|p| (p.key, p)).collect();
        let limit = format!("live session limit ({MAX_SESSIONS}) reached; not collected");
        let mut selected: Vec<(&Held, ProcessKey)> = Vec::new();
        let mut left_out = false;
        for session in held {
            let first = session
                .holders
                .iter()
                .copied()
                .find(|k| live.contains_key(k));
            let limited = first.is_some() && selected.len() == MAX_SESSIONS;
            left_out |= limited;
            for &holder in &session.holders {
                let (status, reason) = if !live.contains_key(&holder) {
                    (
                        VerdictStatus::Rejected,
                        "owner no longer matches a live process creation identity",
                    )
                } else if limited {
                    (VerdictStatus::Unknown, limit.as_str())
                } else if Some(holder) != first {
                    (
                        VerdictStatus::Rejected,
                        "another process holds the same session events file",
                    )
                } else {
                    selected.push((session, holder));
                    continue;
                };
                out.verdict(
                    Verdict::new(Provider::Grok, "session owner", status, reason)
                        .process(holder)
                        .session(session.id.clone())
                        .detail(session.evidence),
                );
            }
        }
        if left_out {
            out.diagnostics.push(Diagnostic::warning(
                &source,
                format!("More than {MAX_SESSIONS} live Grok sessions; the others are not shown."),
            ));
        }
        let state = self.homes.entry(home.path.clone()).or_default();
        state.holders = held
            .iter()
            .flat_map(|session| session.holders.iter().copied())
            .filter(|key| live.contains_key(key))
            .collect();
        let home_id = home.id(Provider::Grok);
        let mut rows: Vec<_> = selected
            .into_iter()
            .map(|(session, holder)| {
                let (agent, marked) = session_agent(home, &home_id, session, holder, live[&holder]);
                (session, agent, marked)
            })
            .collect();
        // Grok records every subagent, also one of a subagent, in the folder of
        // a session that is none itself.
        let records: Vec<Option<(Subagent, usize)>> = rows
            .iter()
            .map(|(session, agent, _)| {
                let mut found = rows
                    .iter()
                    .enumerate()
                    .filter(|(_, (parent, row, marked))| {
                        !marked && row.owner == agent.owner && parent.id != session.id
                    })
                    .filter_map(|(at, (parent, ..))| {
                        let folder = parent.dir.join("subagents").join(&session.id);
                        let told: Subagent = read_json(&folder.join("meta.json"))?;
                        let names_both = told.parent_session_id == parent.id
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
            let parent_id = record.map(|(_, parent)| rows[*parent].1.id.clone());
            let (_, agent, marked) = &mut rows[at];
            if let Some((told, _)) = record {
                agent.parent_id = parent_id;
                agent.agent_type = told.subagent_type.as_deref().and_then(text);
                if let Some(task) = told.description.as_deref().and_then(text) {
                    agent.name = task;
                }
            } else if *marked {
                agent.notes.push(
                    "Grok marks this session as a subagent's, but TTAM could not tell from Grok's records which session of this process it belongs to, so it is shown as a root."
                        .into(),
                );
                out.unobserved_parents.push(agent.id.clone());
            }
        }
        for (session, agent, _) in rows {
            let verdict = Verdict::new(
                Provider::Grok,
                "session owner",
                VerdictStatus::Shown,
                "exact live process ownership",
            )
            .process(agent.owner)
            .session(session.id.clone())
            .detail(session.evidence)
            .detail(format!("activity: {}", agent.activity_source))
            .detail(RESUMED)
            .row(agent.id.clone());
            out.verdict(crate::explain::row_details(verdict, &agent));
            out.agents.push(agent);
        }
        out
    }
}

/// The row of a live session, from what its folder says, and whether Grok
/// marks the session as a subagent's.
fn session_agent(
    home: &Home,
    home_id: &str,
    session: &Held,
    holder: ProcessKey,
    process: &ProcessInfo,
) -> (Agent, bool) {
    let id = session.id.as_str();
    let dir = &session.dir;
    let conversation = Conversation::new(Provider::Grok, home_id, id);
    let mut agent = Agent {
        id: crate::wire::row_id(&conversation, holder, None),
        parent_id: None,
        kind: RowKind::Session,
        provider: Provider::Grok,
        home_id: home_id.to_owned(),
        profile: home.label.clone(),
        conversation,
        child_id: None,
        liveness: Liveness::Confirmed,
        name: String::new(),
        owner: holder,
        shared_with: None,
        activity: Activity::Unknown,
        activity_source: String::new(),
        activity_since_ms: None,
        timeline: Vec::new(),
        evidence: session.evidence.into(),
        project: None,
        branch: None,
        worktree_of: None,
        surface: None,
        surface_source: None,
        model: None,
        effort: None,
        version: None,
        agent_type: None,
        last_activity_ms: None,
        last_tool: None,
        started_at_ms: None,
        usage: Usage::default(),
        notes: Vec::new(),
        prompt: Prompt::Seen,
    };
    match surface(process) {
        Ok((surface, source)) => {
            agent.surface = Some(surface);
            agent.surface_source = Some(source);
        }
        Err(note) => agent.notes.push(note.into()),
    }
    let summary: Option<Summary> = read_json(&dir.join("summary.json"));
    if summary.is_none() {
        agent.notes.push(
            "The session's summary.json could not be read, so its folder, title and effort are unknown."
                .into(),
        );
    }
    let summary = summary.unwrap_or_default();
    agent.project = summary
        .info
        .cwd
        .as_deref()
        .map(|p| crate::model::clean_text(p.trim()))
        .filter(|p| !p.is_empty())
        .map(|p| crate::wire::strip_verbatim(&p));
    agent.effort = summary.reasoning_effort.as_deref().and_then(text);
    // A session that the process resumed began before it, and one it
    // opened with `/new` after its start.
    let created = summary.created_at.as_deref().and_then(timestamp);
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
    if !turned {
        agent.prompt = Prompt::NotSeen(vec![agent.activity_source.clone()]);
    }
    if process.suspended {
        agent.activity = Activity::Suspended;
        agent.activity_source = "its process is suspended".into();
        agent.activity_since_ms = None;
    }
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
    agent.name = summary
        .generated_title
        .as_deref()
        .and_then(text)
        .or_else(|| {
            agent
                .project
                .as_deref()
                .and_then(|p| p.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next())
                .and_then(text)
        })
        .unwrap_or_else(|| id.to_owned());
    (agent, summary.session_kind.as_deref() == Some("subagent"))
}

/// The decision on a Grok process that owns no row and holds no session
/// TTAM found. `not_read` is where it keeps its sessions when the pass did
/// not read that home (see [`crate::providers::home_not_read`]).
fn unowned(process: &ProcessInfo, present: &[Home], not_read: Option<String>) -> Verdict {
    let label = label(process);
    let elsewhere = process
        .home()
        .filter(|path| !crate::homes::listed(present, path));
    let reason = match (elsewhere, not_read) {
        (Some(_), Some(home)) => format!("{label} that keeps its sessions {home}"),
        (Some(path), None) => format!(
            "{label} that keeps its sessions in {}, which is not collected",
            crate::wire::display_path(path)
        ),
        (None, _) => format!("{label}: {NOT_FOUND}"),
    };
    Verdict::new(Provider::Grok, "process", VerdictStatus::Unknown, reason).process(process.key)
}

impl super::Sessions for GrokCollector {
    fn collect(
        &mut self,
        homes: &crate::homes::PassHomes,
        processes: &mut [ProcessInfo],
        missed: &Missed,
        stop: &AtomicBool,
    ) -> Vec<(String, ProviderResult)> {
        self.collect_homes(homes, processes, stop, |files, candidates| {
            crate::platform::file_owners(files, candidates, missed, stop)
        })
    }

    fn unowned(
        &self,
        process: &ProcessInfo,
        listed: &[Home],
        present: &[Home],
        looks: &mut crate::homes::Looks,
    ) -> Option<Verdict> {
        // A holder without a row has a decision on the session it holds.
        if self
            .homes
            .values()
            .any(|s| s.holders.contains(&process.key))
        {
            return None;
        }
        let not_read = crate::providers::home_not_read(process, listed, looks);
        Some(unowned(process, present, not_read))
    }

    fn forget(&mut self, home: &Path) {
        self.homes.remove(home);
    }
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
    use super::super::held::REDISCOVER_AFTER;
    use super::fixture::{TS, events, session_kind, set, signals, start, subagent, summary, turn};
    use super::*;
    use crate::platform::{FileOwners, Holders};
    use serde_json::json;
    use std::cell::RefCell;
    use std::fs;

    const SESSION: &str = "01a20000-0000-7000-8000-000000000001";
    const OTHER: &str = "01a20000-0000-7000-8000-000000000002";
    const CWD: &str = "/work/synthetic project";
    const MODEL: &str = "grok-synthetic";

    fn process(pid: u32, args: &[&str]) -> ProcessInfo {
        ProcessInfo {
            key: ProcessKey {
                pid,
                started: u64::from(pid) * 10,
            },
            parent_pid: None,
            launcher: None,
            executable: "/home/someone/.grok/bin/grok".into(),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            cwd: Some("/work/from-cwd".into()),
            started_at_ms: 1_000,
            start_uncertainty_ms: 0,
            cpu_percent: None,
            rss_bytes: 0,
            suspended: false,
            provider_home: None,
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
            let asked = RefCell::new(Vec::new());
            let mut results = collector.collect_homes(
                &crate::homes::PassHomes {
                    read: vec![self.home.clone()],
                    unknown: Vec::new(),
                },
                processes,
                &AtomicBool::new(false),
                |files, candidates| {
                    asked.borrow_mut().extend_from_slice(files);
                    FileOwners {
                        answers: files
                            .iter()
                            .map(|file| Holders {
                                owners: holds
                                    .iter()
                                    .filter(|(id, key)| {
                                        candidates.contains(key)
                                            && file.parent().unwrap().ends_with(id)
                                    })
                                    .map(|(_, key)| *key)
                                    .collect(),
                                complete: true,
                            })
                            .collect(),
                        ..FileOwners::default()
                    }
                },
            );
            let (_, result) = results.pop().expect("the home's result");
            (result, asked.into_inner())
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
                &["grok", "--sandbox", "workspace", "--prompt", "fix it"],
                Mode::Cli,
            ),
            (&["grok", "-p", "say", "hi"], Mode::Cli),
            (&["grok", "say", "-p", "hi"], Mode::Cli),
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
            Some((Activity::Idle, timestamp(TS)))
        );
        assert_eq!(
            state(turn(MODEL, Some("streaming_reasoning"), TS)),
            Some((Activity::Working, timestamp(TS)))
        );
        let mut approval = turn(MODEL, Some("streaming_text"), TS);
        approval.extend([
            json!({"ts": ASKED, "type": "tool_started"}),
            json!({"ts": ASKED, "type": "phase_changed", "phase": "permission_prompt"}),
            json!({"ts": ASKED, "type": "permission_requested"}),
        ]);
        assert_eq!(
            state(approval.clone()),
            Some((Activity::Waiting, timestamp(ASKED)))
        );
        approval.extend([
            json!({"ts": ANSWERED, "type": "permission_resolved", "decision": "allow", "wait_ms": 0}),
            json!({"ts": ANSWERED, "type": "phase_changed", "phase": "tool_execution"}),
            json!({"ts": ANSWERED, "type": "mcp_server_connected"}),
        ]);
        assert_eq!(
            state(approval.clone()),
            Some((Activity::Working, timestamp(ANSWERED)))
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
            Some((Activity::Working, timestamp(TS)))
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
        assert_eq!(tail.last_ms, timestamp("2026-11-24T09:00:00.000Z"));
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
            (json!(" "), None),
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
                (row.activity, row.last_tool.clone())
            };
            let tool = tool.map(String::from);
            assert_eq!(shown(&all), (Activity::Waiting, tool.clone()), "{name}");
            all.push(json!({"ts": TS, "type": "permission_resolved", "tool_name": name}));
            assert_eq!(shown(&all), (Activity::Working, tool), "{name}");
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
        assert_eq!(row.last_activity_ms, timestamp("2026-11-24T08:01:00.000Z"));
        // The session was made after its process started, as `/new` makes one.
        assert_eq!(row.started_at_ms, timestamp(TS));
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
        summary(&dir, SESSION, CWD, MODEL, None, TS);
        events(&dir, &start());
        let cli = f.cli();
        let (result, _) = f.pass(
            &mut GrokCollector::new(),
            std::slice::from_ref(&cli),
            &[(SESSION, cli.key)],
        );
        let row = &result.agents[0];
        assert!(matches!(row.prompt, Prompt::NotSeen(_)));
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
            json!({"ts": resumed_at, "type": "mcp_config_resolved", "servers": [], "disabled": []}),
            json!({"ts": resumed_at, "type": "mcp_init_completed", "total_servers": 0}),
        ]);
        events(&dir, &all);
        let row = |started: &str| {
            let holder = ProcessInfo {
                started_at_ms: timestamp(started).unwrap(),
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
        assert_eq!(resumed.last_activity_ms, timestamp(resumed_at));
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
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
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
