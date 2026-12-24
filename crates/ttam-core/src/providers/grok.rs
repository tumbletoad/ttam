//! Grok CLI sessions. A session is live only while a Grok process holds its
//! `sessions/<folder>/<id>/events.jsonl` open (docs/design.md). The other
//! files of the session folder only describe a session whose owner was
//! found that way; none of them proves one, and neither does
//! `active_sessions.json`. A Grok process that holds no `events.jsonl` is a
//! short command or a TUI at its trust prompt.

mod arguments;
mod events;
#[cfg(test)]
pub(crate) mod fixture;
#[cfg(test)]
mod tests;

pub use arguments::{Mode, is_executable, label, mode};

use super::held::{
    HeldCollector, HeldProvider, Layout, Ownership, Row, Sessions, name, read_json, runs_in, text,
};
use crate::model::{
    Activity, Home, ProcessInfo, ProcessKey, Prompt, Provider, ProviderResult, VerdictStatus,
    WaitingFor, unix_ms,
};
use crate::platform::FileOwners;
use arguments::surface;
use events::read_tail;
use serde::Deserialize;
use std::path::PathBuf;

/// What a Grok process without a row may still hold.
const NOT_FOUND: &str = "no session events file of this process was found; a short command and a TUI at its trust prompt hold none, and a session it resumed is looked for among the older sessions and may not be found yet";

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
