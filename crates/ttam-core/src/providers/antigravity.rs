//! Antigravity sessions: Google's `agy` CLI and its ACP server. A
//! conversation is live only while a process holds its database
//! `conversations/<id>.db` or, for the CLI, its `presence/<id>.lock` open
//! (docs/design.md). Its summary row, its steps and its transcript only
//! describe a conversation whose owner was found that way; none of them
//! proves one.

mod databases;
mod files;
mod process;
mod transcript;

use super::database::Unread;
use super::is_uuid as conversation_id;
use crate::model::{
    Activity, Agent, Conversation, Diagnostic, Home, Liveness, Missed, OwnershipResult,
    ProcessInfo, ProcessKey, Prompt, Provider, ProviderResult, RowKind, SessionOwner, Usage,
    Verdict, VerdictStatus,
};
use databases::{Step, Summary, activity, newest_step, summaries};
use files::Files;
use process::surface;
pub(crate) use process::{Mode, host_name, label, mode, process_home};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use transcript::{RowKey, Rows, Transcript};

const MAX_SESSIONS: usize = 64;
#[cfg(not(test))]
const COLLECTION_BUDGET: Duration = Duration::from_millis(200);
/// Under a fully parallel test run a wall-clock budget would defer reads at
/// random.
#[cfg(test)]
const COLLECTION_BUDGET: Duration = Duration::from_secs(30);
/// Transcript bytes read per home and pass.
const BYTE_BUDGET: u64 = 2 * 1024 * 1024;
const MAX_RECORD: u64 = 64 * 1024;
const MAX_TEXT: usize = 128;

/// What TTAM keeps of a home from pass to pass.
#[derive(Default)]
struct Known {
    files: Files,
    rows: Rows,
}

#[derive(Default)]
pub struct AntigravityCollector {
    homes: HashMap<PathBuf, Known>,
}

impl AntigravityCollector {
    pub fn new() -> Self {
        Self::default()
    }

    /// The processes that run the home's conversations, by the files they
    /// hold open.
    pub fn owners(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        missed: &Missed,
        stop: &AtomicBool,
    ) -> OwnershipResult {
        self.owners_with(home, processes, |files, candidates| {
            crate::platform::file_owners(files, candidates, missed, stop)
        })
    }

    /// [`Self::owners`], with `ask` telling which candidates hold the files.
    fn owners_with(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        ask: impl FnOnce(&[PathBuf], &[ProcessKey]) -> crate::platform::FileOwners,
    ) -> OwnershipResult {
        let known = self.homes.entry(home.path.clone()).or_default();
        known.files.owners(home, processes, ask)
    }

    /// The rows of the home's live conversations, each owned by its process
    /// in `owners`. `missed` are the processes the scan may have left out of
    /// `processes`, whose rows may return.
    pub fn collect(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        missed: &Missed,
        owners: &[SessionOwner],
    ) -> ProviderResult {
        let mut diagnostics = Diagnostics::new(home);
        let mut out = ProviderResult::default();
        let live: HashMap<ProcessKey, &ProcessInfo> =
            processes.iter().map(|p| (p.key, p)).collect();
        let selected = select(owners, &live, &mut diagnostics, &mut out);
        let deadline = Instant::now() + COLLECTION_BUDGET;
        let ids: Vec<&str> = selected
            .iter()
            .map(|(owner, _)| owner.session_id.as_str())
            .collect();
        let summaries = summaries(&home.path, &ids, deadline, &mut diagnostics);
        let rows = &mut self.homes.entry(home.path.clone()).or_default().rows;
        let mut pass = Pass {
            home,
            processes,
            summaries: summaries.as_ref(),
            deadline,
            budget: BYTE_BUDGET,
            diagnostics,
            out,
        };
        let mut agents: Vec<Agent> = selected
            .iter()
            .map(|&(owner, process)| pass.row(owner, process, rows))
            .collect();
        let shown: HashSet<RowKey> = selected
            .iter()
            .map(|(owner, _)| (owner.session_id.clone(), owner.owner))
            .collect();
        rows.settle(&shown, |key| {
            live.contains_key(key) || missed.may_hide(key.pid)
        });
        pass.link_parents(&mut agents);
        let Pass {
            diagnostics,
            mut out,
            ..
        } = pass;
        for (agent, (owner, _)) in agents.iter().zip(&selected) {
            out.verdict(crate::explain::row_details(
                Verdict::new(
                    Provider::Antigravity,
                    "session owner",
                    VerdictStatus::Shown,
                    "exact live process ownership",
                )
                .process(owner.owner)
                .session(owner.session_id.clone())
                .detail(owner.evidence.clone())
                .detail(format!("activity: {}", agent.activity_source))
                .row(agent.id.clone()),
                agent,
            ));
        }
        out.agents = agents;
        out.diagnostics = diagnostics.items;
        out
    }
}

/// The owners whose conversations get a row, each with its process, and the
/// decision on every other.
fn select<'a>(
    owners: &'a [SessionOwner],
    live: &HashMap<ProcessKey, &'a ProcessInfo>,
    diagnostics: &mut Diagnostics,
    out: &mut ProviderResult,
) -> Vec<(&'a SessionOwner, &'a ProcessInfo)> {
    let mut selected = Vec::new();
    let mut ids = HashSet::new();
    let too_many = format!("live conversation limit ({MAX_SESSIONS}) reached; not collected");
    for owner in owners {
        let id = owner.session_id.as_str();
        let named = conversation_id(id);
        let (status, reason) = match live.get(&owner.owner) {
            _ if !named => (VerdictStatus::Rejected, "invalid conversation identity"),
            None => (
                VerdictStatus::Rejected,
                "owner no longer matches a live process creation identity",
            ),
            Some(_) if !ids.insert(id) => (
                VerdictStatus::Rejected,
                "another process holds the same conversation database; the conversation is shown through its first owner",
            ),
            Some(_) if selected.len() == MAX_SESSIONS => {
                diagnostics.warn(
                    "session-cap",
                    format!("More than {MAX_SESSIONS} live Antigravity conversations; coverage is incomplete."),
                );
                (VerdictStatus::Unknown, too_many.as_str())
            }
            Some(process) => {
                selected.push((owner, *process));
                continue;
            }
        };
        let mut verdict = Verdict::new(Provider::Antigravity, "session owner", status, reason)
            .process(owner.owner)
            .detail(owner.evidence.clone());
        if named {
            verdict = verdict.session(id);
        }
        out.verdict(verdict);
    }
    selected
}

/// One pass over a home's live conversations.
struct Pass<'a> {
    home: &'a Home,
    processes: &'a [ProcessInfo],
    /// `None` when they could not be read.
    summaries: Option<&'a HashMap<String, Summary>>,
    deadline: Instant,
    /// The transcript bytes left to read.
    budget: u64,
    diagnostics: Diagnostics,
    out: ProviderResult,
}

impl Pass<'_> {
    /// The row of the conversation of `owner`, which `process` runs.
    fn row(&mut self, owner: &SessionOwner, process: &ProcessInfo, rows: &mut Rows) -> Agent {
        let id = owner.session_id.as_str();
        let home_id = self.home.id(Provider::Antigravity);
        let conversation = Conversation::new(Provider::Antigravity, home_id.clone(), id);
        let summary = self.summaries.and_then(|rows| rows.get(id));
        let (surface, surface_source) = surface(process, self.processes);
        let mut agent = Agent {
            id: crate::wire::row_id(&conversation, owner.owner, None),
            parent_id: None,
            kind: RowKind::Session,
            provider: Provider::Antigravity,
            home_id,
            profile: self.home.label.clone(),
            conversation,
            child_id: None,
            liveness: Liveness::Confirmed,
            actions: &[],
            name: String::new(),
            owner: owner.owner,
            shared_with: None,
            activity: Activity::Unknown,
            activity_source: String::new(),
            failure: None,
            waiting_for: None,
            error_id: None,
            activity_since_ms: None,
            timeline: Vec::new(),
            evidence: owner.evidence.clone(),
            // An ACP server's folder is its host's, not its sessions'.
            project: summary
                .and_then(|s| s.workspace.clone())
                .or_else(|| {
                    (mode(&process.args) == Mode::Cli)
                        .then_some(process.cwd.as_deref())
                        .flatten()
                        .map(crate::wire::display_path)
                })
                .map(|p| crate::wire::strip_verbatim(&p)),
            branch: None,
            worktree_of: None,
            surface,
            surface_source,
            model: None,
            effort: None,
            version: None,
            agent_type: summary.and_then(|s| s.agent.as_deref().and_then(text)),
            last_activity_ms: None,
            last_tool: None,
            started_at_ms: None,
            usage: Usage::default(),
            notes: Vec::new(),
            prompt: Prompt::Seen,
        };
        if self.summaries.is_some() && summary.is_none() {
            agent
                .notes
                .push("The conversation has no summary row yet.".into());
        }
        let mut steps_show = Err("steps: not looked at");
        let mut transcript_shows = Err("transcript: not looked at");
        let mut first_record = None;
        if Instant::now() >= self.deadline {
            self.diagnostics.warn(
                "deadline",
                "Antigravity metadata collection reached its time budget; remaining sessions have unknown metadata.",
            );
            agent.activity_source = "metadata time budget reached".into();
            self.out.incomplete = true;
        } else {
            let step = newest_step(&self.home.path, id, self.deadline);
            steps_show = prompt_in_steps(&step);
            let (activity, source, tool) = activity(step, summary);
            agent.activity = activity;
            agent.activity_source = source;
            let transcript = rows.shown((id.to_owned(), owner.owner));
            transcript_shows = self.read_transcript(transcript, &mut agent, tool);
            first_record = transcript.started_at;
        }
        let summary_shows = match (summary, self.summaries) {
            // A subagent exists because of a prompt.
            (Some(summary), _) if summary.parent.is_some() => Ok(()),
            (Some(_), _) => Err("summary: names no parent"),
            (None, Some(_)) => Err("summary: none found"),
            (None, None) => Err("summary: not read (the summaries could not be read)"),
        };
        if let (Err(steps), Err(transcript), Err(summary)) =
            (steps_show, transcript_shows, summary_shows)
        {
            agent.prompt = Prompt::NotSeen([steps, transcript, summary].map(String::from).into());
        }
        agent.started_at_ms = row_start(process, summary, first_record);
        if agent.started_at_ms.is_none() {
            agent.notes.push(
                "When its process took up this session is recorded nowhere TTAM reads, so its uptime is unknown.".into(),
            );
        }
        if process.suspended {
            agent.activity = Activity::Suspended;
            agent.activity_source = "native process suspension state".into();
        }
        agent.name = summary
            .and_then(|s| s.title.as_deref().and_then(text))
            .or_else(|| {
                agent
                    .project
                    .as_deref()
                    .and_then(|p| p.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next())
                    .and_then(text)
            })
            .unwrap_or_else(|| format!("Antigravity {}", &id[..8]));
        agent
    }

    /// Reads on in the transcript of `agent`, whose tool from the steps is
    /// `tool`, and puts on the row what it says. Whether it shows a prompt,
    /// or why not.
    fn read_transcript(
        &mut self,
        transcript: &mut Transcript,
        agent: &mut Agent,
        tool: Option<String>,
    ) -> Result<(), &'static str> {
        let path = brain(&self.home.path, &agent.conversation.session_id)
            .join("logs")
            .join("transcript.jsonl");
        // A reading the pass did not bring up to date is not the newest:
        // what was not read may hold newer records.
        let (shows, unread) = match transcript.update(&path, &mut self.budget) {
            Ok(true) => (
                "transcript: shows no user input or model reply in what was read",
                None,
            ),
            Ok(false) => {
                self.diagnostics.warn(
                    "byte-budget",
                    "Antigravity transcript reads reached their byte budget; the sessions left for a later pass have unknown model, context, tool and last activity until then.",
                );
                self.out.incomplete = true;
                (
                    "transcript: not read to its end yet (the rest is left for a later pass)",
                    Some(
                        "The newest part of this conversation's transcript is left for a later pass, so its model, context, tool and last activity are unknown until then.",
                    ),
                )
            }
            Err(error) if error.kind() == ErrorKind::NotFound => (
                "transcript: none found",
                transcript.existed.then_some(
                    "This conversation's transcript is missing this pass, so its model, context, tool and last activity are unknown.",
                ),
            ),
            Err(_) => {
                self.diagnostics.info(
                    "transcript",
                    "A live Antigravity conversation's transcript could not be read; its model, context, tool and last activity are unknown.",
                );
                (
                    "transcript: not read (it could not be read)",
                    Some(
                        "This conversation's transcript could not be read this pass, so its model, context, tool and last activity are unknown.",
                    ),
                )
            }
        };
        match unread {
            Some(note) => {
                agent.notes.push(note.into());
                agent.last_tool = tool;
            }
            None => {
                transcript.show(agent, tool);
                if transcript.whole && !transcript.lost {
                    let written = std::mem::take(&mut transcript.written);
                    self.out.output_written.insert(agent.id.clone(), written);
                }
            }
        }
        agent.usage.output_since_start = (!transcript.lost).then_some(transcript.output);
        if transcript.lost {
            agent.notes.push(
                "Output since start is unknown: TTAM let go of an earlier reading on this process while a conversation was not shown, and cannot tell whether it was this one."
                    .into(),
            );
        } else if transcript.skipped {
            agent.notes.push(
                "Part of the transcript was skipped, so output since start misses some calls."
                    .into(),
            );
        }
        if transcript.turn { Ok(()) } else { Err(shows) }
    }

    /// Puts each subagent beneath the row of its parent.
    fn link_parents(&mut self, agents: &mut [Agent]) {
        let rows: HashMap<String, String> = agents
            .iter()
            .map(|a| (a.conversation.session_id.clone(), a.id.clone()))
            .collect();
        for agent in agents {
            let id = agent.conversation.session_id.as_str();
            let Some(summary) = self.summaries.and_then(|rows| rows.get(id)) else {
                agent
                    .notes
                    .push("Parent conversation could not be checked this cycle.".into());
                self.out.unchecked_parents.push(agent.id.clone());
                continue;
            };
            let Some(parent) = summary.parent.as_deref() else {
                continue;
            };
            if parent == id || !conversation_id(parent) {
                agent.notes.push("Invalid parent metadata ignored.".into());
                self.out.unobserved_parents.push(agent.id.clone());
                continue;
            }
            if let Some(role) = subagent_role(&self.home.path, parent, id) {
                agent.agent_type = Some(role);
            }
            agent.parent_id = rows.get(parent).cloned();
            if agent.parent_id.is_none() {
                agent.notes.push(
                    "Parent conversation is not among the live sessions in this home; shown as a root."
                        .into(),
                );
                self.out.unobserved_parents.push(agent.id.clone());
            }
        }
    }
}

/// Whether the newest step shows a prompt, or why not: every step list
/// observed begins with the user's input.
fn prompt_in_steps(newest: &Result<Option<Step>, Unread>) -> Result<(), &'static str> {
    match newest {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err("steps: shows none"),
        Err(_) => Err("steps: not read (the steps database could not be read)"),
    }
}

impl super::Sessions for AntigravityCollector {
    fn collect(
        &mut self,
        homes: &crate::homes::PassHomes,
        processes: &mut [ProcessInfo],
        missed: &Missed,
        stop: &AtomicBool,
    ) -> Vec<(String, ProviderResult)> {
        let homes = &homes.read;
        let mut results = Vec::with_capacity(homes.len());
        for home in homes {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let subject = crate::watch::Subject::Home(Provider::Antigravity, &home.label);
            let Some(result) = crate::watch::reading(subject, || {
                let ownership = self.owners(home, processes, missed, stop);
                if stop.load(Ordering::Relaxed) {
                    return None;
                }
                let mut result = self.collect(home, processes, missed, &ownership.owners);
                result.diagnostics.splice(0..0, ownership.diagnostics);
                Some(result)
            }) else {
                break;
            };
            results.push((home.id(Provider::Antigravity), result));
        }
        results
    }

    fn unowned(
        &self,
        process: &ProcessInfo,
        listed: &[Home],
        present: &[Home],
        looks: &mut crate::homes::Looks,
    ) -> Option<Verdict> {
        let holds = match crate::providers::home_not_read(process, listed, looks) {
            Some(home) => home,
            None if present
                .iter()
                .filter_map(|home| self.homes.get(&home.path))
                .any(|known| known.files.unverified) =>
            {
                "whose open conversation files could not be verified this pass".into()
            }
            None => "without an open conversation file in a collected home".into(),
        };
        Some(unowned(process, &holds))
    }

    fn forget(&mut self, home: &Path) {
        self.homes.remove(home);
    }
}

/// The decision on an `agy` process that owns no row. `holds` says what the
/// process was found to hold, or where it runs when that was not read.
fn unowned(process: &ProcessInfo, holds: &str) -> Verdict {
    let label = label(process);
    let (status, reason) = match mode(&process.args) {
        Mode::Cli | Mode::AcpWorker | Mode::AcpServer { per_session: false } => {
            (VerdictStatus::Unknown, format!("{label} {holds}"))
        }
        Mode::AcpServer { per_session: true } => (
            VerdictStatus::Rejected,
            format!("{label} whose sessions run in its worker processes"),
        ),
        Mode::Command => (
            VerdictStatus::Rejected,
            format!("{label}: not a session owner"),
        ),
        Mode::Unknown => (
            VerdictStatus::Unknown,
            format!("{label} whose arguments could not be read, {holds}"),
        ),
    };
    Verdict::new(Provider::Antigravity, "process", status, reason).process(process.key)
}

/// When a row began, where something dates it. A CLI runs its own root
/// conversation from its start, and a worker its session. A subagent begins
/// in the process that runs it, so its first record dates it when that is
/// not older than the process's latest possible start; an older one belongs
/// to a conversation the process resumed. An ACP server takes up a
/// conversation it serves at a moment nothing records, and another process
/// may have begun it after the server started.
fn row_start(
    process: &ProcessInfo,
    summary: Option<&Summary>,
    first_record: Option<u64>,
) -> Option<u64> {
    let started = Some(process.started_at_ms).filter(|&at| at > 0);
    match (mode(&process.args), summary.map(|s| s.parent.is_some())) {
        (_, Some(true)) => {
            let latest = started?.checked_add(process.start_uncertainty_ms)?;
            first_record.filter(|&at| at >= latest)
        }
        (Mode::Cli | Mode::AcpWorker, Some(false)) => started,
        _ => None,
    }
}

fn text(value: &str) -> Option<String> {
    let value: String = crate::model::clean_text(value.trim())
        .chars()
        .take(MAX_TEXT)
        .collect();
    (!value.is_empty()).then_some(value)
}

/// A subagent's record in its parent's `subagents/`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubagentRecord {
    conversation_id: Option<String>,
    subagent_descriptor: Option<Descriptor>,
}

#[derive(Deserialize)]
struct Descriptor {
    role: Option<String>,
}

/// The role a parent's record gives its subagent `child`.
fn subagent_role(home: &Path, parent: &str, child: &str) -> Option<String> {
    let path = brain(home, parent)
        .join("subagents")
        .join(format!("{child}.json"));
    crate::watch::progress();
    let file = File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_RECORD {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD).read_to_end(&mut bytes).ok()?;
    let record: SubagentRecord = serde_json::from_slice(&bytes).ok()?;
    if record
        .conversation_id
        .as_deref()
        .is_some_and(|id| id != child)
    {
        return None;
    }
    record.subagent_descriptor?.role.as_deref().and_then(text)
}

fn brain(home: &Path, id: &str) -> PathBuf {
    home.join("brain").join(id).join(".system_generated")
}

/// What names a home in a diagnostic.
fn source(home: &Home) -> String {
    format!("antigravity:{}", home.label)
}

struct Diagnostics {
    source: String,
    seen: HashSet<&'static str>,
    items: Vec<Diagnostic>,
}

impl Diagnostics {
    fn new(home: &Home) -> Self {
        Self {
            source: source(home),
            seen: HashSet::new(),
            items: Vec::new(),
        }
    }
    fn warn(&mut self, key: &'static str, message: impl Into<String>) {
        if self.seen.insert(key) {
            self.items
                .push(Diagnostic::warning(&self.source, message.into()));
        }
    }
    fn info(&mut self, key: &'static str, message: impl Into<String>) {
        if self.seen.insert(key) {
            self.items
                .push(Diagnostic::info(&self.source, message.into()));
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "the tests write the provider's databases"
)]
mod tests;
