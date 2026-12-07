//! `ttam kill` and the live view's `x`: resolve one agent row to the process
//! that it alone owns, describe what ending that process does, and end it
//! after an explicit confirmation.
//!
//! Resolution refuses anything that is not one verified provider CLI
//! process owned by one session. The platform layer checks the PID and
//! native creation token again immediately before it acts.

use crate::model::{
    Activity, Agent, Liveness, ProcessKey, ProcessRole, Provider, RowKind, Snapshot, clean_text,
};
use crate::platform::{self, Stop, TerminateReport, Termination};
use std::fmt;
use std::io::{self, BufRead, Write};
use std::ops::RangeInclusive;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// How long an action waits for the process to end before it reports that
/// the stop was sent.
pub const WAIT: Duration = Duration::from_secs(3);

/// How long a confirmation must be on screen before it can confirm. A
/// confirmation that comes sooner, for example from a paste or keys typed
/// ahead, cancels.
pub const DWELL: Duration = Duration::from_millis(300);

/// The confirmation's heading, the same in every view.
pub const HEADING: &str = "End this agent's process?";
/// The confirmation's note when the data is the demo's.
pub const DEMO_NOTE: &str = "Demo data: confirming does nothing.";
/// What a confirmation does in the demo.
pub const DEMO_OUTCOME: &str = "demo data: nothing was killed";
/// What a view says when a confirmation comes while another action runs.
pub const BUSY: &str = "another kill is still running";
/// What the live view says when the system gives no thread to run a
/// confirmed kill on.
pub const NOT_STARTED: &str = "could not start the kill, nothing was ended";
/// What the live view says when a kill's thread failed before it reported.
pub const OUTCOME_UNKNOWN: &str =
    "the kill failed inside TTAM, whether the process ended is not known";

/// What a view says when it opens no confirmation, with the refusal's brief.
pub fn cannot(brief: &str) -> String {
    format!("cannot kill: {brief}")
}

/// What a view says when a confirmation closes without acting: why, when
/// the person did not choose it.
pub fn cancelled(why: Option<&str>) -> String {
    match why {
        None => "kill cancelled".into(),
        Some(why) => format!("kill cancelled: {why}"),
    }
}

/// Why a confirmation closes when its row is no longer in a snapshot, which
/// says nothing of whether the agent ended.
pub const UNOBSERVED: &str = "the row is no longer observed";

/// [`UNOBSERVED`] for a row whose home, labelled `label`, the pass could not
/// look at.
pub fn unobserved_in(label: &str) -> String {
    format!("{UNOBSERVED}: home {label:?} could not be looked at")
}

/// Why a confirmation of `target` closes when its row is not in `snapshot`.
pub fn unobserved(snapshot: &Snapshot, target: &Target) -> String {
    match snapshot
        .homes
        .iter()
        .find(|home| home.id == target.home_id && home.present.is_none())
    {
        Some(home) => unobserved_in(&home.label),
        None => UNOBSERVED.into(),
    }
}

/// What a view says while it ends `pid`.
pub fn ending(pid: u32) -> String {
    format!("ending pid {pid}…")
}

/// Why the browser view's server refused a request to end a session, by the
/// refusal's reason, for those that can meet the page's own requests.
pub const PAGE_REFUSALS: [(&str, &str); 5] = [
    ("busy", BUSY),
    ("changed", "the row has changed since it was shown"),
    ("ticket", "the confirmation is no longer valid"),
    ("starting", "ttam web has no fresh snapshot yet"),
    ("shutting_down", "ttam web is stopping"),
];
/// Why the browser view opens no confirmation when no answer of its run
/// came.
pub const PAGE_NO_ANSWER: &str = "no answer from this run";
/// What the browser view says when no answer of its run came to a confirm:
/// the request may or may not have acted.
pub const PAGE_UNKNOWN: &str = "No answer from this run: the outcome is not known.";

/// The characters that [`shown`] writes out. One belongs here when it draws
/// nothing of its own or changes how its neighbours are drawn, so that a
/// name or path that holds it would show as another text than it is, or two
/// different ones as the same.
const HIDDEN: [RangeInclusive<char>; 8] = [
    // The soft hyphen.
    '\u{00AD}'..='\u{00AD}',
    // The Arabic letter mark.
    '\u{061C}'..='\u{061C}',
    // The zero-width space, non-joiner and joiner, and the left-to-right and
    // right-to-left marks.
    '\u{200B}'..='\u{200F}',
    // The bidirectional embeddings and overrides.
    '\u{202A}'..='\u{202E}',
    // The word joiner and the invisible operators.
    '\u{2060}'..='\u{2064}',
    // The bidirectional isolates.
    '\u{2066}'..='\u{2069}',
    // The byte order mark, also the zero-width no-break space.
    '\u{FEFF}'..='\u{FEFF}',
    // The tag characters.
    '\u{E0000}'..='\u{E007F}',
];

/// `text` as a confirmation, a refusal or an outcome shows it: a control
/// character or line end is a space, and a [`HIDDEN`] character is written
/// out as its code point, in a terminal and on the page alike.
pub fn shown(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for c in clean_text(text).chars() {
        if HIDDEN.iter().any(|hidden| hidden.contains(&c)) {
            shown.push_str(&format!("<U+{:04X}>", u32::from(c)));
        } else {
            shown.push(c);
        }
    }
    shown
}

/// A view that has not read this monitor's ancestors cannot tell whether a
/// row's process is one of them.
pub const NO_LINEAGE: Refusal = Refusal::Unverified(
    "this monitor's own process tree is not read, so whether the process is this monitor or one of its ancestors is not known",
    "this monitor's own process tree is not read",
);

/// Starts `work` on a thread of its own named `name`, or says why it could
/// not. Tests stand in one that cannot start.
pub(crate) type Spawn = fn(&str, Box<dyn FnOnce() + Send>) -> io::Result<()>;

/// [`Spawn`] on a new thread.
pub(crate) fn spawn(name: &str, work: Box<dyn FnOnce() + Send>) -> io::Result<()> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(work)
        .map(drop)
}

/// This monitor's ancestors, read once off the calling thread: `read` reads
/// the whole process table. The platform reads them again before it acts.
/// The read is best effort: a thread that cannot start, or a read that
/// fails or panics, leaves them unset, and every offer is refused with
/// [`NO_LINEAGE`].
pub(crate) fn read_lineage(
    spawn: Spawn,
    read: impl FnOnce() -> Option<Vec<u32>> + Send + 'static,
) -> Arc<OnceLock<Vec<u32>>> {
    let lineage = Arc::new(OnceLock::new());
    let set = Arc::clone(&lineage);
    let _ = spawn(
        "ttam-lineage",
        Box::new(move || {
            if let Some(read) = read() {
                let _ = set.set(read);
            }
        }),
    );
    lineage
}

/// A Cursor CLI process may hold a chat besides the one shown, and TTAM
/// learns which chat stores a process holds one file at a time, never at
/// the moment it acts.
pub const CURSOR: Refusal = Refusal::Unverified(
    "TTAM cannot establish, at the moment it acts, that a Cursor CLI process holds only the chat shown; exit the chat in the CLI instead",
    "a Cursor CLI may hold other chats",
);

/// This system offers no way to signal exactly the process TTAM checked.
pub const UNSUPPORTED: Refusal = Refusal::Unverified(
    "this system offers no way to signal exactly the process TTAM checked, so TTAM does not end processes here",
    "unsupported on this system",
);

/// A Grok process may hold a session besides the one shown, as after
/// `/new`, and TTAM learns which sessions a process holds one file at a
/// time, never at the moment it acts.
pub const GROK: Refusal = Refusal::Unverified(
    "TTAM cannot establish, at the moment it acts, that a Grok process holds only the session shown; quit the session in Grok instead",
    "a Grok process may hold other sessions",
);

/// One agent row whose process can be ended. Its text is the row's own, so
/// that two targets compare by every character: [`facts`] and the outcomes
/// write it for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub row_id: String,
    pub home_id: String,
    pub name: String,
    pub provider: Provider,
    pub project: Option<String>,
    pub process: ProcessKey,
    pub started_at_ms: Option<u64>,
    /// The other sessions that run in the same process and end with it.
    pub ends_with: Ends,
    /// The process is stopped (SIGSTOP), so a graceful stop waits until it
    /// resumes.
    pub suspended: bool,
}

/// The row IDs of the sessions that end with a target's process, by kind,
/// each sorted: rows, and sessions with no prompt seen. A confirmation
/// stands only for the same sessions, not for as many others.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ends {
    pub subagents: Vec<String>,
    pub workflow_members: Vec<String>,
    pub child_threads: Vec<String>,
}

impl Ends {
    pub fn total(&self) -> usize {
        self.subagents.len() + self.workflow_members.len() + self.child_threads.len()
    }
}

/// Why an ID cannot be killed. Text fields hold no control characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    NoMatch(String),
    /// The ID matches several sessions. Each candidate is one line.
    Ambiguous(String, Vec<String>),
    /// A subagent, workflow member or child thread runs inside another
    /// row's process.
    NoOwnProcess {
        what: &'static str,
        parent: Option<String>,
    },
    /// The process hosts threads for something else, such as an app server
    /// for an IDE.
    HostedProcess {
        pid: u32,
        label: String,
    },
    /// One process hosts several sessions.
    SharedProcess {
        pid: u32,
        sessions: usize,
    },
    /// Something the action rests on is not verified, such as liveness,
    /// process identity or what else the process runs: the reason and a
    /// short form of it.
    Unverified(&'static str, &'static str),
    /// This monitor or one of its ancestors.
    Monitor(u32),
    /// The PID is not a detected agent. The helper it is, when it is one:
    /// its label and its detail.
    NotAnAgent {
        pid: u32,
        helper: Option<String>,
    },
    /// The session named has no prompt seen. `host` says what its process
    /// is: the helper or the agent session it also runs.
    NoPromptSeen {
        session: String,
        pid: u32,
        host: Option<String>,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoMatch(id) => write!(
                f,
                "no agent matches {id:?} (use a row ID, a session ID or prefix, or a PID)"
            ),
            Self::Ambiguous(id, candidates) => {
                write!(f, "{id:?} matches {} sessions:", candidates.len())?;
                for candidate in candidates {
                    write!(f, "\n  {candidate}")?;
                }
                write!(f, "\nUse a longer prefix, the row ID or the PID")
            }
            Self::NoOwnProcess { what, parent } => {
                write!(f, "this {what} runs inside its parent's process")?;
                match parent {
                    Some(parent) => write!(f, "; end the parent session ({parent}) instead"),
                    None => Ok(()),
                }
            }
            Self::HostedProcess { pid, label } => write!(
                f,
                "pid {pid} is a {label} that hosts this session, not the session's own process"
            ),
            Self::SharedProcess { pid, sessions } => write!(
                f,
                "pid {pid} hosts {sessions} sessions; ending it would end all of them"
            ),
            Self::Unverified(why, _) => write!(f, "{why}"),
            Self::Monitor(pid) => write!(f, "pid {pid} is this monitor or one of its ancestors"),
            Self::NoPromptSeen { session, pid, host } => {
                write!(
                    f,
                    "session {session} has no prompt seen, so it is no agent; its process is pid {pid}"
                )?;
                match host {
                    Some(host) => write!(f, ", {host}"),
                    None => Ok(()),
                }
            }
            Self::NotAnAgent { pid, helper } => match helper {
                Some(helper) => write!(
                    f,
                    "pid {pid} is a {helper} helper, not a detected agent session"
                ),
                None => write!(
                    f,
                    "pid {pid} is not a detected {} agent session",
                    crate::providers::joined(|spec| spec.product, "or")
                ),
            },
        }
    }
}

impl Refusal {
    /// The reason in a few words, for the live view's footer.
    pub fn brief(&self) -> String {
        match self {
            Self::NoMatch(_) => UNOBSERVED.into(),
            Self::Ambiguous(_, candidates) => format!("matches {} sessions", candidates.len()),
            Self::NoOwnProcess {
                what,
                parent: Some(parent),
            } => format!("{what} of {parent}, end that instead"),
            Self::NoOwnProcess { what, parent: None } => {
                format!("{what} in its parent's process")
            }
            Self::HostedProcess { pid, label } => format!("{label} {pid} hosts it"),
            Self::SharedProcess { pid, sessions } => format!("pid {pid} hosts {sessions} sessions"),
            Self::Unverified(_, brief) => (*brief).into(),
            Self::Monitor(pid) => format!("pid {pid} is this monitor or its ancestor"),
            Self::NotAnAgent { pid, .. } => format!("pid {pid} is not an agent"),
            Self::NoPromptSeen { pid, .. } => format!("no prompt seen, in pid {pid}"),
        }
    }
}

/// The parent row's owner, when the parent is in the snapshot.
fn parent_owner(snapshot: &Snapshot, agent: &Agent) -> Option<ProcessKey> {
    let parent = agent.parent_id.as_deref()?;
    snapshot
        .agents
        .iter()
        .find(|a| a.id == parent && a.id != agent.id)
        .map(|a| a.owner)
}

/// Whether a row runs inside its parent's process.
fn in_parent(snapshot: &Snapshot, agent: &Agent) -> bool {
    parent_owner(snapshot, agent) == Some(agent.owner)
}

/// The refusal for `pid`, which owns no row: the helper it is, if it is one.
fn not_an_agent(snapshot: &Snapshot, pid: u32) -> Refusal {
    Refusal::NotAnAgent {
        pid,
        helper: snapshot
            .helpers
            .iter()
            .find(|h| h.owner.pid == pid)
            .map(|h| match &h.detail {
                Some(detail) => shown(&format!("{} ({detail})", h.label)),
                None => shown(&h.label),
            }),
    }
}

/// The refusal for `session`, which has no prompt seen: what its process
/// is, the agent session it also runs or the helper it is.
fn no_prompt_seen(snapshot: &Snapshot, session: &Agent) -> Refusal {
    let pid = session.owner.pid;
    let rows = || snapshot.agents.iter().filter(|a| a.owner == session.owner);
    let row = rows()
        .find(|a| a.kind == RowKind::Session)
        .or_else(|| rows().next());
    let host = match row {
        Some(agent) => Some(format!(
            "which runs the {} session {} (row {})",
            agent.provider.label(),
            agent.conversation.session_id,
            agent.id
        )),
        None => snapshot
            .helpers
            .iter()
            .find(|h| h.owner == session.owner)
            .map(|h| match &h.detail {
                Some(detail) => format!("a {} ({detail}) helper", h.label),
                None => format!("a {} helper", h.label),
            }),
    };
    Refusal::NoPromptSeen {
        session: shown(&session.conversation.session_id),
        pid,
        host: host.map(|host| shown(&host)),
    }
}

/// Resolve an ID the way `ttam explain` does: a row ID, a session ID or a
/// unique prefix of one, or a PID. A number is only ever a PID, never a
/// session prefix, so `ttam kill <PID>` cannot end a different process whose
/// session ID starts with the same digits. `lineage` holds this monitor's
/// PID and its ancestors. A session with no prompt seen is matched too, and
/// refused with what its process is, so that a prefix that names it besides
/// a row is ambiguous.
pub fn resolve(snapshot: &Snapshot, id: &str, lineage: &[u32]) -> Result<Target, Refusal> {
    let id = id.trim();
    if id.is_empty() {
        return Err(Refusal::NoMatch(id.into()));
    }
    if snapshot.agents.iter().any(|a| a.id == id) {
        return check_row(snapshot, id, lineage);
    }
    if let Some(session) = snapshot.promptless.iter().find(|a| a.id == id) {
        return Err(no_prompt_seen(snapshot, session));
    }
    if let Ok(pid) = id.parse::<u32>() {
        let rows: Vec<&Agent> = snapshot
            .agents
            .iter()
            .filter(|a| a.owner.pid == pid)
            .collect();
        // Every row of one process leads to the same check.
        let row = rows
            .iter()
            .find(|a| !in_parent(snapshot, a))
            .or(rows.first());
        return match row {
            Some(row) => check_row(snapshot, &row.id, lineage),
            None if lineage.contains(&pid) => Err(Refusal::Monitor(pid)),
            None => Err(not_an_agent(snapshot, pid)),
        };
    }
    let prefix = id.to_ascii_lowercase();
    // Each session the prefix names, and whether it is a row.
    let candidates: Vec<(&Agent, bool)> = snapshot
        .agents
        .iter()
        .map(|a| (a, true))
        .chain(snapshot.promptless.iter().map(|a| (a, false)))
        .filter(|(a, _)| {
            a.kind == RowKind::Session
                && a.conversation
                    .session_id
                    .to_ascii_lowercase()
                    .starts_with(&prefix)
        })
        .collect();
    // A prefix must name one session, also when several share a process.
    match candidates.as_slice() {
        [] => Err(Refusal::NoMatch(shown(id))),
        [(one, true)] => check_row(snapshot, &one.id, lineage),
        [(one, false)] => Err(no_prompt_seen(snapshot, one)),
        _ => Err(Refusal::Ambiguous(
            shown(id),
            candidates
                .iter()
                .map(|(a, _)| {
                    shown(&format!(
                        "{} · {} · session {} · pid {} · row {}",
                        a.provider.label(),
                        a.name,
                        a.conversation.session_id,
                        a.owner.pid,
                        a.id
                    ))
                })
                .collect(),
        )),
    }
}

/// Check one row by its exact row ID.
pub fn check_row(snapshot: &Snapshot, row_id: &str, lineage: &[u32]) -> Result<Target, Refusal> {
    let Some(agent) = snapshot.agents.iter().find(|a| a.id == row_id) else {
        return Err(Refusal::NoMatch(shown(row_id)));
    };
    if !platform::ending_supported() {
        return Err(UNSUPPORTED);
    }
    match agent.provider {
        Provider::Cursor => return Err(CURSOR),
        Provider::Grok => return Err(GROK),
        Provider::Claude | Provider::Codex | Provider::Antigravity => {}
    }
    let parent_name = || {
        agent
            .parent_id
            .as_deref()
            .and_then(|id| snapshot.agents.iter().find(|a| a.id == id))
            .map(|a| shown(&a.name))
    };
    match agent.kind {
        RowKind::Subagent => {
            return Err(Refusal::NoOwnProcess {
                what: "subagent",
                parent: parent_name(),
            });
        }
        RowKind::WorkflowAgent => {
            return Err(Refusal::NoOwnProcess {
                what: "workflow member",
                parent: parent_name(),
            });
        }
        RowKind::Session if in_parent(snapshot, agent) => {
            return Err(Refusal::NoOwnProcess {
                what: "child thread",
                parent: parent_name(),
            });
        }
        // A child thread whose parent row is missing may still run inside
        // the parent's process.
        RowKind::Session if snapshot.unobserved_parents.contains(&agent.id) => {
            return Err(Refusal::Unverified(
                "this row's parent session is not observed, so the row may run inside the parent's process",
                "parent session not observed",
            ));
        }
        // A row whose parent status is unknown may be such a child thread too.
        RowKind::Session if snapshot.unchecked_parents.contains(&agent.id) => {
            return Err(Refusal::Unverified(
                "this row's parent thread could not be checked this cycle, so the row may run inside the parent's process",
                "parent thread not checked",
            ));
        }
        RowKind::Session => {}
    }
    if agent.liveness != Liveness::Confirmed {
        return Err(Refusal::Unverified(
            "this row's liveness is only reported, not verified against a live process",
            "liveness only reported",
        ));
    }
    let key = agent.owner;
    if key.pid == 0 || key.started == 0 {
        return Err(Refusal::Unverified(
            "this row's process identity is unknown",
            "process identity unknown",
        ));
    }
    if lineage.contains(&key.pid) {
        return Err(Refusal::Monitor(key.pid));
    }
    // The rows of a home that could not be looked at are not shown, so the
    // count below and the dependants after it could miss some of this
    // process: nothing in a snapshot ties a process to one home.
    if snapshot
        .homes
        .iter()
        .any(|home| home.provider == agent.provider && home.present.is_none())
    {
        return Err(Refusal::Unverified(
            "as a precaution: while a home of this provider could not be looked at, TTAM cannot tell which sessions would end with this process",
            "a home of this provider could not be looked at",
        ));
    }
    // A session that is not an agent yet ends with the process too.
    let sessions = snapshot
        .agents
        .iter()
        .chain(&snapshot.promptless)
        .filter(|a| a.owner == key && !in_parent(snapshot, a))
        .count();
    if sessions > 1 {
        return Err(Refusal::SharedProcess {
            pid: key.pid,
            sessions,
        });
    }
    match snapshot.owners.get(&key).map(|owner| (owner, owner.role)) {
        Some((_, ProcessRole::Cli(provider))) if provider == agent.provider => {}
        Some((_, ProcessRole::Unknown)) => {
            return Err(Refusal::Unverified(
                "this row's process arguments could not be read, so whether it is the agent's own CLI or a server that hosts other sessions is not known",
                "process mode not known",
            ));
        }
        Some((owner, _)) => {
            return Err(Refusal::HostedProcess {
                pid: key.pid,
                label: shown(&owner.label),
            });
        }
        None => {
            return Err(Refusal::Unverified(
                "this row's process type is unknown, so it may host other work",
                "process type unknown",
            ));
        }
    }
    let mut ends_with = Ends::default();
    for other in snapshot
        .agents
        .iter()
        .chain(&snapshot.promptless)
        .filter(|a| a.owner == key && a.id != agent.id)
    {
        match other.kind {
            RowKind::Subagent => &mut ends_with.subagents,
            RowKind::WorkflowAgent => &mut ends_with.workflow_members,
            // Another session here runs inside this one: a child thread.
            RowKind::Session => &mut ends_with.child_threads,
        }
        .push(other.id.clone());
    }
    for ids in [
        &mut ends_with.subagents,
        &mut ends_with.workflow_members,
        &mut ends_with.child_threads,
    ] {
        ids.sort();
    }
    Ok(Target {
        row_id: agent.id.clone(),
        home_id: agent.home_id.clone(),
        name: agent.name.clone(),
        provider: agent.provider,
        project: agent.project.clone(),
        process: key,
        started_at_ms: agent.started_at_ms,
        ends_with,
        suspended: agent.activity == Activity::Suspended,
    })
}

/// The stop a confirmation offers when `asked` is wanted: forced where the
/// platform cannot stop a process gracefully.
pub fn stop(asked: Stop, graceful: bool) -> Stop {
    if graceful { asked } else { Stop::Forced }
}

/// How a stop is delivered, in words. `graceful` is whether the platform
/// can stop a process gracefully at all.
pub fn stop_text(stop: Stop, graceful: bool) -> &'static str {
    match (graceful, stop) {
        (false, _) => "forced (Windows has only forced termination)",
        (true, Stop::Graceful) => "SIGTERM (graceful)",
        (true, Stop::Forced) => "SIGKILL (forced)",
    }
}

/// What else ends with the process: rows that run inside it, by kind.
pub fn ends_text(ends: &Ends) -> String {
    let parts: Vec<String> = [
        (ends.subagents.len(), "subagent", "subagents"),
        (
            ends.workflow_members.len(),
            "workflow member",
            "workflow members",
        ),
        (ends.child_threads.len(), "child thread", "child threads"),
    ]
    .into_iter()
    .filter(|(n, _, _)| *n > 0)
    .map(|(n, one, many)| format!("{n} {}", if n == 1 { one } else { many }))
    .collect();
    if parts.is_empty() {
        "nothing else".into()
    } else {
        parts.join(", ")
    }
}

/// The facts a confirmation shows, as label and value. A suspended process
/// adds a note before Stop when the stop is graceful.
pub fn facts(
    target: &Target,
    stop: Stop,
    graceful: bool,
    now_ms: u64,
) -> Vec<(&'static str, String)> {
    let mut pid = target.process.pid.to_string();
    if let Some(started) = target.started_at_ms {
        // The UP column's format.
        pid.push_str(&format!(
            ", up {}",
            crate::ui::age(now_ms.saturating_sub(started))
        ));
    }
    let mut facts = vec![
        ("Agent", shown(&target.name)),
        ("Provider", target.provider.label().into()),
        (
            "Project",
            target
                .project
                .as_deref()
                .map_or_else(|| "unknown".into(), shown),
        ),
        ("PID", pid),
        ("Also ends", ends_text(&target.ends_with)),
    ];
    if target.suspended && graceful && stop == Stop::Graceful {
        facts.push((
            "Note",
            "suspended, so SIGTERM waits until it resumes. A forced stop does not wait.".into(),
        ));
    }
    facts.push(("Stop", stop_text(stop, graceful).into()));
    facts
}

/// End the target's process, once [`checked`] allows it.
pub fn execute(target: &Target, stop: Stop) -> TerminateReport {
    checked(target).map_or_else(|refused| refused, |armed| armed.end(stop, WAIT))
}

/// Every check before the target's process is ended, as collection: the
/// platform checks its identity and takes the handle the action goes
/// through, and then, where TTAM reads a process's executable and
/// arguments itself, whether it is the agent's own CLI is read again (see
/// [`platform::refusal_by_arguments_now`] for why in this order). A command
/// that gives up in them has sent nothing.
pub(crate) fn checked(target: &Target) -> Result<platform::Armed, TerminateReport> {
    crate::watch::collecting(|| {
        let armed = platform::arm(target.process)?;
        match platform::refusal_by_arguments_now(target.process, target.provider) {
            Some(reason) => Err(TerminateReport {
                outcome: Termination::Refused(reason),
                method: "none",
            }),
            None => Ok(armed),
        }
    })
}

/// What was sent, by name.
fn sent_text(stop: Stop) -> &'static str {
    match (platform::GRACEFUL_STOP, stop) {
        (false, _) => "Forced termination",
        (true, Stop::Graceful) => "SIGTERM",
        (true, Stop::Forced) => "SIGKILL",
    }
}

/// The result in a few words, for the live view's footer.
pub fn outcome_brief(target: &Target, stop: Stop, report: &TerminateReport) -> String {
    let pid = target.process.pid;
    match &report.outcome {
        Termination::Ended => format!("ended pid {pid} ({})", shown(&target.name)),
        Termination::Sent => format!("{} sent to pid {pid}, not exited yet", sent_text(stop)),
        Termination::IdentityChanged => {
            format!("pid {pid} is another process now, nothing sent")
        }
        Termination::AlreadyGone => format!("pid {pid} had already ended"),
        Termination::AccessDenied => format!("access denied for pid {pid}, nothing sent"),
        Termination::Refused(reason) => format!("refused: pid {pid} is {reason}"),
        Termination::Unsupported => "unsupported on this system, nothing sent".into(),
        Termination::Failed(error) => format!("could not end pid {pid}: {}", shown(error)),
    }
}

/// The result in one sentence, and whether the process was stopped.
pub fn outcome_text(target: &Target, stop: Stop, report: &TerminateReport) -> (String, bool) {
    let pid = target.process.pid;
    let who = format!("{} · {}", target.provider.label(), shown(&target.name));
    let sent = sent_text(stop);
    let (text, ok) = match &report.outcome {
        Termination::Ended => (format!("Ended pid {pid} ({who})."), true),
        Termination::Sent => (
            format!("Sent {sent} to pid {pid} ({who}); it has not exited yet."),
            true,
        ),
        Termination::IdentityChanged => (
            format!(
                "Refused: pid {pid} is no longer the same process (its creation time changed). Nothing was sent."
            ),
            false,
        ),
        Termination::AlreadyGone => (
            format!("pid {pid} ({who}) had already ended. Nothing was sent."),
            false,
        ),
        Termination::AccessDenied => (
            format!("Access denied for pid {pid} ({who}). Nothing was sent."),
            false,
        ),
        Termination::Refused(reason) => (
            format!("Refused: pid {pid} is {reason}. Nothing was sent."),
            false,
        ),
        Termination::Unsupported => (
            "Ending a process is unsupported on this operating system. Nothing was sent.".into(),
            false,
        ),
        Termination::Failed(error) => {
            (format!("Could not end pid {pid}: {}.", shown(error)), false)
        }
    };
    (text, ok)
}

/// Whether `offered` still stands in `snapshot`, a pass taken after the
/// confirmation: its row resolves to the same process, with the same
/// sessions ending with it. A `/clear` while the question was open leaves another
/// session on the same process, and the identity check before the action
/// cannot tell.
pub fn still_stands(offered: &Target, snapshot: &Snapshot, lineage: &[u32]) -> Result<(), String> {
    match check_row(snapshot, &offered.row_id, lineage) {
        Ok(now) if now.process == offered.process && now.ends_with == offered.ends_with => Ok(()),
        Ok(_) => Err("the row has changed since it was shown".into()),
        Err(refusal) => Err(format!("the row has changed since it was shown: {refusal}")),
    }
}

/// The command line's confirmation: print the facts on `prompt` and,
/// without `--yes`, ask there. Only `y` or `yes` confirms. Returns whether
/// to act; when it does not, `out` says so. Without a terminal for input and
/// the question, and without `--yes`, it refuses.
#[allow(clippy::too_many_arguments)]
pub fn confirm(
    target: &Target,
    stop: Stop,
    yes: bool,
    interactive: bool,
    input: &mut dyn BufRead,
    prompt: &mut dyn Write,
    out: &mut dyn Write,
    now_ms: u64,
) -> io::Result<bool> {
    writeln!(prompt, "This ends the agent's process:")?;
    for (label, value) in facts(target, stop, platform::GRACEFUL_STOP, now_ms) {
        writeln!(prompt, "  {label:<10} {value}")?;
    }
    if yes {
        return Ok(true);
    }
    if !interactive {
        writeln!(
            out,
            "Not confirmed: input or standard error is not a terminal. Pass --yes to confirm. Nothing was killed."
        )?;
        return Ok(false);
    }
    write!(prompt, "Kill? [y/N] ")?;
    prompt.flush()?;
    let mut answer = String::new();
    io::Read::take(&mut *input, 64).read_line(&mut answer)?;
    // Only a complete line counts. An answer cut at the limit, or ended
    // without a newline, may hold more than was read.
    let confirmed = answer.ends_with('\n')
        && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes");
    if !confirmed {
        writeln!(out, "Cancelled. Nothing was killed.")?;
    }
    Ok(confirmed)
}

/// Confirm, check through `recheck` that the target still stands (see
/// [`still_stands`]), then act through `act` and print the result on `out`.
/// Returns whether the process was stopped. `act` is [`execute`] outside
/// tests. The facts and the question go to `prompt`, the terminal's
/// standard error, so that `out` carries only the result: a command that
/// gives up in a check has written nothing there. With `yes` the facts are
/// the record of what is ended, on `out` after the act.
#[allow(clippy::too_many_arguments)]
pub fn run(
    target: &Target,
    stop: Stop,
    yes: bool,
    interactive: bool,
    input: &mut dyn BufRead,
    prompt: &mut dyn Write,
    out: &mut dyn Write,
    now_ms: u64,
    recheck: impl FnOnce(&Target) -> Result<(), String>,
    act: impl FnOnce(&Target, Stop) -> TerminateReport,
) -> io::Result<bool> {
    let mut held = Vec::new();
    let facts: &mut dyn Write = if yes { &mut held } else { &mut *prompt };
    if !confirm(target, stop, yes, interactive, input, facts, out, now_ms)? {
        return Ok(false);
    }
    if let Err(why) = recheck(target) {
        out.write_all(&held)?;
        writeln!(out, "Cancelled: {}. Nothing was killed.", shown(&why))?;
        return Ok(false);
    }
    let report = act(target, stop);
    let (text, ok) = outcome_text(target, stop, &report);
    // The act is done: an error now still says what it did.
    out.write_all(&held)
        .and_then(|()| writeln!(out, "{text}"))
        .map_err(|error| io::Error::new(error.kind(), format!("{error}; {text}")))?;
    Ok(ok)
}

/// [`run`] on the terminal: the facts and the question on standard error,
/// the result on standard output. Neither stays locked across a check, so
/// that a command that gives up in one can say so.
pub fn on_terminal(
    target: &Target,
    stop: Stop,
    yes: bool,
    interactive: bool,
    recheck: impl FnOnce(&Target) -> Result<(), String>,
    act: impl FnOnce(&Target, Stop) -> TerminateReport,
) -> io::Result<bool> {
    let mut out = io::stdout();
    let stopped = run(
        target,
        stop,
        yes,
        interactive,
        &mut io::stdin().lock(),
        &mut io::stderr(),
        &mut out,
        crate::model::now_ms(),
        recheck,
        act,
    )?;
    out.flush()?;
    Ok(stopped)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::{Conversation, Helper, OwnerProcess, Usage};
    use std::cell::Cell;

    const NOW: u64 = 1_794_385_800_000;

    /// A [`Spawn`] that can start no thread, as when the system has none to
    /// give.
    pub(crate) fn cannot_start(_: &str, _: Box<dyn FnOnce() + Send>) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::OutOfMemory))
    }

    #[test]
    fn a_lineage_read_that_panics_leaves_it_unset() {
        let (done, finished) = std::sync::mpsc::channel::<()>();
        let lineage = read_lineage(spawn, move || {
            let _done = done;
            panic!("synthetic failure reading the lineage")
        });
        assert!(matches!(
            finished.recv_timeout(Duration::from_secs(10)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ));
        assert!(lineage.get().is_none());
    }

    #[test]
    fn a_lineage_read_whose_thread_cannot_start_leaves_it_unset() {
        let lineage = read_lineage(cannot_start, || Some(vec![1]));
        assert!(lineage.get().is_none());
    }

    fn key(pid: u32) -> ProcessKey {
        ProcessKey {
            pid,
            started: 1_000 + u64::from(pid),
        }
    }

    pub(crate) fn row(
        id: &str,
        session: &str,
        pid: u32,
        parent: Option<&str>,
        kind: RowKind,
    ) -> Agent {
        Agent {
            id: id.into(),
            parent_id: parent.map(str::to_owned),
            kind,
            provider: Provider::Claude,
            home_id: "claude-home".into(),
            profile: "claude".into(),
            conversation: Conversation::new(Provider::Claude, "claude-home", session),
            child_id: None,
            liveness: Liveness::Confirmed,
            name: format!("name {id}"),
            owner: key(pid),
            shared_with: None,
            activity: crate::model::Activity::Idle,
            activity_source: "synthetic".into(),
            evidence: "synthetic".into(),
            project: Some("/synthetic/project".into()),
            surface: None,
            surface_source: None,
            model: None,
            effort: None,
            version: None,
            agent_type: None,
            last_activity_ms: None,
            last_tool: None,
            started_at_ms: Some(NOW - 2 * 3_600_000 - 13 * 60_000),
            usage: Usage::default(),
            notes: vec![],
            prompt: crate::model::Prompt::Seen,
        }
    }

    /// A synthetic snapshot with one row for every refusal.
    fn snapshot() -> Snapshot {
        let mut s = Snapshot::empty();
        let a = "aaaaaaaa-0000-4000-8000-000000000001";
        let b = "bbbbbbbb-0000-4000-8000-000000000002";
        let mut agents = vec![
            row("solo", a, 100, None, RowKind::Session),
            row("solo-sub", a, 100, Some("solo"), RowKind::Subagent),
            row("solo-wf", a, 100, Some("solo"), RowKind::WorkflowAgent),
            row(
                "host-1",
                "cccccccc-0000-4000-8000-000000000003",
                200,
                None,
                RowKind::Session,
            ),
            row(
                "host-2",
                "cccccccd-0000-4000-8000-000000000004",
                200,
                None,
                RowKind::Session,
            ),
            row(
                "ide",
                "dddddddd-0000-4000-8000-000000000005",
                300,
                None,
                RowKind::Session,
            ),
            row(
                "reported",
                "eeeeeeee-0000-4000-8000-000000000006",
                400,
                None,
                RowKind::Session,
            ),
            row(
                "nokey",
                "ffffffff-0000-4000-8000-000000000007",
                500,
                None,
                RowKind::Session,
            ),
            row(
                "self",
                "99999999-0000-4000-8000-000000000008",
                600,
                None,
                RowKind::Session,
            ),
            row("twin-1", b, 700, None, RowKind::Session),
            row(
                "twin-2",
                "bbbbbbbc-0000-4000-8000-000000000009",
                800,
                None,
                RowKind::Session,
            ),
            row(
                "unlabelled",
                "12345678-0000-4000-8000-00000000000a",
                900,
                None,
                RowKind::Session,
            ),
        ];
        // A Codex child thread inside its parent's process.
        let mut parent = row(
            "codex",
            "abcdef00-0000-4000-8000-00000000000b",
            1000,
            None,
            RowKind::Session,
        );
        parent.provider = Provider::Codex;
        let mut child = row(
            "codex-child",
            "abcdef01-0000-4000-8000-00000000000c",
            1000,
            Some("codex"),
            RowKind::Session,
        );
        child.provider = Provider::Codex;
        agents.push(parent);
        agents.push(child);
        agents[6].liveness = Liveness::Reported;
        agents[7].owner.started = 0;
        s.agents = agents;
        for agent in &s.agents {
            let owner = match agent.owner.pid {
                300 => OwnerProcess::host("Codex app server"),
                900 => continue,
                _ => OwnerProcess::cli(agent.provider),
            };
            s.owners.insert(agent.owner, owner);
        }
        s.helpers.push(Helper {
            owner: key(4410),
            label: "Codex app server".into(),
            detail: None,
            provider: Some(Provider::Codex),
            cpu_percent: Some(0.0),
            rss_bytes: 0,
        });
        s.helpers.push(Helper {
            owner: key(4411),
            label: "Claude CLI".into(),
            detail: Some("no prompt seen, sdk-cli session".into()),
            provider: Some(Provider::Claude),
            cpu_percent: Some(0.0),
            rss_bytes: 0,
        });
        s
    }

    const LINEAGE: &[u32] = &[600, 4242];

    /// A session with no prompt seen.
    fn waiting(id: &str, session: &str, pid: u32) -> Agent {
        Agent {
            prompt: crate::model::Prompt::NotSeen(vec!["synthetic".into()]),
            ..row(id, session, pid, None, RowKind::Session)
        }
    }

    /// A session with no prompt seen ends with its process, so kill counts
    /// it, and an ID that names it besides a row is ambiguous: no kill is
    /// easier than it would be with that session a row.
    #[test]
    fn a_session_with_no_prompt_seen_counts_and_is_refused() {
        const ALONE: &str = "c0ffee00-0000-4000-8000-0000000000bb";
        let mut s = snapshot();
        s.promptless = vec![
            waiting("waiting", "aaaaaaab-0000-4000-8000-0000000000aa", 100),
            waiting("alone", ALONE, 4411),
        ];
        for id in ["solo", "100", "aaaaaaaa"] {
            assert_eq!(
                resolve(&s, id, LINEAGE),
                Err(Refusal::SharedProcess {
                    pid: 100,
                    sessions: 2
                }),
                "{id}"
            );
        }
        let Err(Refusal::Ambiguous(_, candidates)) = resolve(&s, "aaaaaaa", LINEAGE) else {
            panic!("a prefix of a row and a waiting session is ambiguous");
        };
        assert_eq!(candidates.len(), 2);
        // Its row ID, session ID and a prefix name the session and its
        // process, and its PID names the process.
        for id in ["alone", ALONE, "C0FFEE"] {
            assert_eq!(
                resolve(&s, id, LINEAGE).unwrap_err().to_string(),
                "session c0ffee00-0000-4000-8000-0000000000bb has no prompt seen, so it is no agent; its process is pid 4411, a Claude CLI (no prompt seen, sdk-cli session) helper",
                "{id}"
            );
        }
        assert_eq!(
            resolve(&s, "4411", LINEAGE).unwrap_err().to_string(),
            "pid 4411 is a Claude CLI (no prompt seen, sdk-cli session) helper, not a detected agent session",
        );
        // A session that shares its process with an agent names that agent.
        for id in ["waiting", "aaaaaaab"] {
            assert_eq!(
                resolve(&s, id, LINEAGE).unwrap_err().to_string(),
                "session aaaaaaab-0000-4000-8000-0000000000aa has no prompt seen, so it is no agent; its process is pid 100, which runs the Claude session aaaaaaaa-0000-4000-8000-000000000001 (row solo)",
                "{id}"
            );
        }
    }

    /// The command line resolves its target before the question and acts
    /// only if a pass after the answer resolves the row to the same process
    /// with the same rows ending with it.
    #[test]
    fn a_confirmed_kill_stands_only_while_its_row_is_unchanged() {
        let offered = resolve(&snapshot(), "solo", LINEAGE).unwrap();
        assert_eq!(still_stands(&offered, &snapshot(), LINEAGE), Ok(()));
        // A `/clear` left another session on the process.
        let mut cleared = snapshot();
        cleared.agents.retain(|a| a.id != "solo");
        cleared.promptless = vec![waiting(
            "cleared",
            "aaaaaaab-0000-4000-8000-0000000000aa",
            100,
        )];
        // A subagent started in the process.
        let mut grown = snapshot();
        let mut subagent = row(
            "solo-child",
            "aaaaaaaa-0000-4000-8000-000000000001",
            100,
            Some("solo"),
            RowKind::Subagent,
        );
        subagent.liveness = Liveness::Reported;
        grown.agents.push(subagent);
        // Its subagent ended and another started: as many, but not the same.
        let mut swapped = snapshot();
        let child = swapped
            .agents
            .iter_mut()
            .find(|a| a.owner == key(100) && a.kind == RowKind::Subagent)
            .unwrap();
        child.id = "solo-other-child".into();
        assert_eq!(
            check_row(&swapped, "solo", LINEAGE)
                .unwrap()
                .ends_with
                .total(),
            offered.ends_with.total()
        );
        for changed in [cleared, grown, swapped] {
            assert!(still_stands(&offered, &changed, LINEAGE).is_err());
            let acted = Cell::new(false);
            let mut out = Vec::new();
            let ok = run(
                &offered,
                Stop::Forced,
                true,
                false,
                &mut "".as_bytes(),
                &mut Vec::new(),
                &mut out,
                NOW,
                |offered| still_stands(offered, &changed, LINEAGE),
                |_, _| {
                    acted.set(true);
                    TerminateReport {
                        outcome: Termination::Ended,
                        method: "synthetic",
                    }
                },
            )
            .unwrap();
            assert!(!ok && !acted.get());
            let text = String::from_utf8(out).unwrap();
            assert!(
                text.contains("Cancelled: the row has changed since it was shown"),
                "{text}"
            );
        }
    }

    #[test]
    fn a_session_with_its_own_process_resolves_by_row_session_prefix_or_pid() {
        let s = snapshot();
        for id in ["solo", "aaaaaaaa", "AAAAAAAA-0000", "100"] {
            let target = resolve(&s, id, LINEAGE).unwrap();
            assert_eq!(target.row_id, "solo", "{id}");
            assert_eq!(target.process, key(100));
            assert_eq!(
                (
                    target.ends_with.subagents.len(),
                    target.ends_with.workflow_members.len(),
                    target.ends_with.child_threads.len()
                ),
                (1, 1, 0)
            );
        }
        let codex = resolve(&s, "codex", LINEAGE).unwrap();
        assert_eq!(codex.ends_with.child_threads.len(), 1);
        assert_eq!(ends_text(&codex.ends_with), "1 child thread");
        assert_eq!(ends_text(&Ends::default()), "nothing else");
    }

    #[test]
    fn only_the_rows_own_providers_cli_is_ended() {
        let mut s = snapshot();
        s.owners
            .insert(key(100), OwnerProcess::cli(Provider::Codex));
        assert!(matches!(
            check_row(&s, "solo", LINEAGE),
            Err(Refusal::HostedProcess { pid: 100, .. })
        ));
    }

    /// The rows of a home that could not be looked at are not shown, so they
    /// could be more sessions or dependants of the process.
    #[test]
    fn a_row_is_not_ended_while_a_home_of_its_provider_could_not_be_looked_at() {
        let home = |provider: Provider, n: u8, present| crate::model::HomeInfo {
            id: format!("{}-000000000000000{n}", provider.id()),
            provider,
            label: format!("home-{n}"),
            path: format!("/synthetic/{n}"),
            present,
        };
        let mut s = snapshot();
        s.homes = vec![
            home(Provider::Claude, 1, Some(true)),
            home(Provider::Claude, 2, Some(false)),
            home(Provider::Codex, 3, None),
        ];
        assert!(check_row(&s, "solo", LINEAGE).is_ok());
        s.homes.push(home(Provider::Claude, 4, None));
        let refusal = check_row(&s, "solo", LINEAGE).unwrap_err();
        assert!(
            matches!(refusal, Refusal::Unverified(why, _) if why.contains("could not be looked at")),
            "{refusal}"
        );
    }

    /// The `ide` row, an Antigravity session whose process runs `args`.
    fn antigravity_row(args: &[&str]) -> Snapshot {
        let mut s = snapshot();
        let row = s.agents.iter_mut().find(|a| a.id == "ide").unwrap();
        row.provider = Provider::Antigravity;
        let process = crate::model::ProcessInfo {
            key: row.owner,
            parent_pid: None,
            launcher: None,
            executable: "C:\\tools\\agy.exe".into(),
            args: args.iter().map(|arg| (*arg).into()).collect(),
            cwd: None,
            started_at_ms: 0,
            start_uncertainty_ms: 0,
            cpu_percent: None,
            rss_bytes: 0,
            suspended: false,
            provider_home: None,
        };
        s.owners
            .insert(row.owner, crate::platform::owner_process(&process));
        s
    }

    #[test]
    fn an_antigravity_cli_is_ended_and_an_acp_process_is_refused_with_one_row() {
        let cli = antigravity_row(&["agy", "--model", "synthetic-model"]);
        assert_eq!(check_row(&cli, "ide", LINEAGE).unwrap().process, key(300));
        // The process serves sessions for the client that started it, which
        // may hold more than the rows seen.
        for args in [
            &["agy", "acp"][..],
            &["agy", "acp", "--process-per-session"],
            &["agy.exe", "acp", "--worker", "--gemini_dir=.gemini"],
            &["agy", "models"],
        ] {
            let s = antigravity_row(args);
            assert!(
                matches!(
                    check_row(&s, "ide", LINEAGE),
                    Err(Refusal::HostedProcess { pid: 300, .. })
                ),
                "{args:?}"
            );
        }
    }

    #[test]
    fn a_process_whose_arguments_could_not_be_read_is_refused_as_of_unknown_mode() {
        // Windows gives an empty list for a process whose command line it
        // cannot read: such an agy may be an ACP server, a codex an app
        // server.
        for provider in [Provider::Antigravity, Provider::Codex] {
            let mut s = antigravity_row(&[]);
            let row = s.agents.iter_mut().find(|a| a.id == "ide").unwrap();
            row.provider = provider;
            let owner = row.owner;
            let process = crate::model::ProcessInfo {
                executable: if provider == Provider::Codex {
                    "C:\\tools\\codex.exe".into()
                } else {
                    "C:\\tools\\agy.exe".into()
                },
                args: Vec::new(),
                key: owner,
                parent_pid: None,
                launcher: None,
                cwd: None,
                started_at_ms: 0,
                start_uncertainty_ms: 0,
                cpu_percent: None,
                rss_bytes: 0,
                suspended: false,
                provider_home: None,
            };
            s.owners
                .insert(owner, crate::platform::owner_process(&process));
            assert!(
                matches!(
                    check_row(&s, "ide", LINEAGE),
                    Err(Refusal::Unverified(why, _)) if why.contains("not known")
                ),
                "{provider:?}: {:?}",
                check_row(&s, "ide", LINEAGE)
            );
        }
    }

    #[test]
    fn a_number_is_only_a_pid_never_a_session_prefix() {
        let mut s = snapshot();
        // Label the row whose session starts with digits, so it could be
        // ended if "1234" were read as a session prefix.
        let owner = s
            .agents
            .iter()
            .find(|a| a.id == "unlabelled")
            .unwrap()
            .owner;
        s.owners.insert(owner, OwnerProcess::cli(Provider::Claude));
        assert_eq!(resolve(&s, "12345678-", LINEAGE).unwrap().process.pid, 900);
        for id in ["1234", "12345678", "1"] {
            let pid: u32 = id.parse().unwrap();
            assert_eq!(
                resolve(&s, id, LINEAGE).unwrap_err(),
                Refusal::NotAnAgent { pid, helper: None },
                "{id}"
            );
        }
    }

    #[test]
    fn a_child_thread_whose_parent_is_not_observed_is_refused() {
        let mut s = snapshot();
        // What the collector leaves when the parent row is missing.
        s.agents.retain(|a| a.id != "codex");
        s.agents
            .iter_mut()
            .find(|a| a.id == "codex-child")
            .unwrap()
            .parent_id = None;
        s.unobserved_parents.insert("codex-child".into());
        assert!(matches!(
            resolve(&s, "codex-child", LINEAGE),
            Err(Refusal::Unverified(why, _)) if why.contains("parent")
        ));
        assert!(resolve(&s, "1000", LINEAGE).is_err());
    }

    #[test]
    fn hostile_metadata_never_reaches_the_terminal() {
        let hostile = "\u{1b}]0;title\u{7}\r\n\tx\u{1b}[2J";
        let mut s = snapshot();
        for agent in &mut s.agents {
            agent.name = format!("{hostile}{}", agent.id);
            agent.project = Some(hostile.into());
        }
        let clean = |text: &str| {
            !text.contains(['\u{1b}', '\u{7}', '\r', '\t']) && !text.trim_end().contains('\n')
        };
        let target = resolve(&s, "solo", LINEAGE).unwrap();
        let mut out = Vec::new();
        confirm(
            &target,
            Stop::Graceful,
            true,
            false,
            &mut "".as_bytes(),
            &mut out,
            &mut Vec::new(),
            NOW,
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains(['\u{1b}', '\u{7}', '\r', '\t']), "{out:?}");
        assert_eq!(out.lines().count(), 7, "{out:?}");
        for refused in ["solo-sub", "bbbbbbb", "ide"] {
            let refusal = resolve(&s, refused, LINEAGE).unwrap_err();
            assert!(clean(&refusal.brief()), "{refusal:?}");
            let text = refusal.to_string();
            assert!(!text.contains(['\u{1b}', '\u{7}', '\r', '\t']), "{text:?}");
        }
        for outcome in [Termination::Ended, Termination::AccessDenied] {
            let report = TerminateReport {
                outcome,
                method: "synthetic",
            };
            assert!(clean(&outcome_text(&target, Stop::Graceful, &report).0));
            assert!(clean(&outcome_brief(&target, Stop::Graceful, &report)));
        }
    }

    /// A name or path with a character that draws nothing or reorders its
    /// neighbours could show as another text than it is: every confirmation
    /// and outcome writes each one out, and the row is still found by its
    /// own ID.
    #[test]
    fn invisible_and_bidirectional_characters_are_shown_not_obeyed() {
        let hidden = "\u{00AD}\u{061C}\u{200B}\u{200C}\u{200D}\u{200E}\u{200F}\
             \u{202A}\u{202B}\u{202C}\u{202D}\u{202E}\u{2060}\u{2061}\
             \u{2062}\u{2063}\u{2064}\u{2066}\u{2067}\u{2068}\u{2069}\
             \u{FEFF}\u{E0001}\u{E0041}\u{E007F}";
        let controls: Vec<char> = hidden.chars().collect();
        let mut s = snapshot();
        for agent in &mut s.agents {
            agent.name = format!("{}{hidden}gpj.exe", agent.id);
            agent.project = Some(format!("/home/a/{hidden}evil"));
        }
        let visible = |text: &str| !text.contains(controls.as_slice());
        let target = resolve(&s, "solo", LINEAGE).unwrap();
        assert_eq!(target.row_id, "solo");
        assert_eq!(
            shown(hidden),
            "<U+00AD><U+061C><U+200B><U+200C><U+200D><U+200E><U+200F>\
             <U+202A><U+202B><U+202C><U+202D><U+202E><U+2060><U+2061>\
             <U+2062><U+2063><U+2064><U+2066><U+2067><U+2068><U+2069>\
             <U+FEFF><U+E0001><U+E0041><U+E007F>"
        );
        assert_eq!(
            shown("café — naïve ✓"),
            "café — naïve ✓",
            "a visible character stays"
        );
        let facts = facts(&target, Stop::Graceful, true, NOW);
        assert_eq!(facts[0].1, format!("solo{}gpj.exe", shown(hidden)));
        assert_eq!(facts[2].1, format!("/home/a/{}evil", shown(hidden)));
        for (_, value) in &facts {
            assert!(visible(value), "{value:?}");
        }
        for refused in ["solo-sub", "ide"] {
            let refusal = resolve(&s, refused, LINEAGE).unwrap_err();
            assert!(visible(&refusal.brief()), "{refusal:?}");
            assert!(visible(&refusal.to_string()), "{refusal:?}");
        }
        for outcome in [
            Termination::Ended,
            Termination::AccessDenied,
            Termination::Failed(format!("no such file: /home/a/{hidden}x")),
        ] {
            let report = TerminateReport {
                outcome,
                method: "synthetic",
            };
            let (text, _) = outcome_text(&target, Stop::Graceful, &report);
            assert!(visible(&text), "{text:?}");
            let brief = outcome_brief(&target, Stop::Graceful, &report);
            assert!(visible(&brief), "{brief:?}");
        }
    }

    /// Two paths that differ only by a zero-width character look the same
    /// unless it is written out; the targets keep the text they came from,
    /// so a literal `<U+202E>` is not the character it names.
    #[test]
    fn texts_that_differ_by_an_invisible_character_show_and_compare_apart() {
        let project = |path: &str| {
            let mut s = snapshot();
            s.agents[0].project = Some(path.into());
            let target = resolve(&s, "solo", LINEAGE).unwrap();
            let shown = facts(&target, Stop::Graceful, true, NOW)[2].1.clone();
            (target, shown)
        };
        let (plain, plain_shown) = project("/home/a/evil");
        let (spaced, spaced_shown) = project("/home/a/e\u{200B}vil");
        assert_eq!(plain_shown, "/home/a/evil");
        assert_eq!(spaced_shown, "/home/a/e<U+200B>vil");
        assert_ne!(plain, spaced);

        let named = |name: &str| {
            let mut s = snapshot();
            s.agents[0].name = name.into();
            resolve(&s, "solo", LINEAGE).unwrap()
        };
        let (literal, control) = (named("a<U+202E>b"), named("a\u{202E}b"));
        assert_ne!(literal, control);
        assert_eq!(literal.name, "a<U+202E>b");
        assert_eq!(control.name, "a\u{202E}b");
    }

    #[test]
    fn a_suspended_process_notes_that_sigterm_waits() {
        let mut s = snapshot();
        s.agents[0].activity = Activity::Suspended;
        let target = resolve(&s, "solo", LINEAGE).unwrap();
        assert!(target.suspended);
        let labels = |stop, graceful| -> Vec<&str> {
            facts(&target, stop, graceful, NOW)
                .into_iter()
                .map(|(label, _)| label)
                .collect()
        };
        assert!(labels(Stop::Graceful, true).contains(&"Note"));
        assert!(!labels(Stop::Forced, true).contains(&"Note"));
        assert!(!labels(Stop::Forced, false).contains(&"Note"));
        assert_eq!(labels(Stop::Graceful, true).last(), Some(&"Stop"));
    }

    #[test]
    fn every_refusal_has_its_reason() {
        let s = snapshot();
        let refuse = |id: &str| resolve(&s, id, LINEAGE).unwrap_err();
        assert_eq!(refuse("zzzz"), Refusal::NoMatch("zzzz".into()));
        assert_eq!(refuse(""), Refusal::NoMatch(String::new()));
        // "bbbbbbb" is a prefix of two sessions in different processes.
        let Refusal::Ambiguous(_, candidates) = refuse("bbbbbbb") else {
            panic!("expected ambiguous");
        };
        assert_eq!(candidates.len(), 2);
        assert!(candidates[0].contains("row twin-1") && candidates[1].contains("row twin-2"));
        assert!(matches!(
            refuse("solo-sub"),
            Refusal::NoOwnProcess {
                what: "subagent",
                parent: Some(_)
            }
        ));
        assert!(matches!(
            refuse("solo-wf"),
            Refusal::NoOwnProcess {
                what: "workflow member",
                ..
            }
        ));
        assert!(matches!(
            refuse("codex-child"),
            Refusal::NoOwnProcess {
                what: "child thread",
                ..
            }
        ));
        assert_eq!(
            refuse("host-1"),
            Refusal::SharedProcess {
                pid: 200,
                sessions: 2
            }
        );
        assert_eq!(
            refuse("200"),
            Refusal::SharedProcess {
                pid: 200,
                sessions: 2
            }
        );
        // A prefix of one session in a process that hosts two.
        assert_eq!(
            refuse("cccccccc"),
            Refusal::SharedProcess {
                pid: 200,
                sessions: 2
            }
        );
        // A prefix of two sessions in one process: the parent and its child
        // thread. It must not pick either by row order.
        let Refusal::Ambiguous(_, candidates) = refuse("abcdef0") else {
            panic!("expected ambiguous");
        };
        assert_eq!(candidates.len(), 2);
        assert!(matches!(refuse("ccccccc"), Refusal::Ambiguous(_, c) if c.len() == 2));
        assert_eq!(
            refuse("ide"),
            Refusal::HostedProcess {
                pid: 300,
                label: "Codex app server".into()
            }
        );
        assert!(
            matches!(refuse("reported"), Refusal::Unverified(why, _) if why.contains("reported"))
        );
        assert!(matches!(refuse("nokey"), Refusal::Unverified(why, _) if why.contains("identity")));
        assert!(
            matches!(refuse("unlabelled"), Refusal::Unverified(why, _) if why.contains("type"))
        );
        assert_eq!(refuse("self"), Refusal::Monitor(600));
        assert_eq!(refuse("4242"), Refusal::Monitor(4242));
        assert_eq!(
            refuse("4410"),
            Refusal::NotAnAgent {
                pid: 4410,
                helper: Some("Codex app server".into())
            }
        );
        // A session with no prompt seen is a helper, which no action
        // reaches.
        assert_eq!(
            refuse("4411").to_string(),
            "pid 4411 is a Claude CLI (no prompt seen, sdk-cli session) helper, not a detected agent session"
        );
        assert_eq!(
            refuse("31337"),
            Refusal::NotAnAgent {
                pid: 31337,
                helper: None
            }
        );
        // Every reason reads as a sentence and has a short form.
        for id in [
            "zzzz", "bbbbbbb", "solo-sub", "host-1", "ide", "reported", "self", "4410",
        ] {
            assert!(!refuse(id).to_string().is_empty());
            let brief = refuse(id).brief();
            assert!(!brief.is_empty() && brief.len() <= 48, "{brief}");
        }
        assert!(refuse("solo-sub").to_string().contains("name solo"));
        assert_eq!(
            refuse("solo-sub").brief(),
            "subagent of name solo, end that instead"
        );
        assert_eq!(refuse("ide").brief(), "Codex app server 300 hosts it");
    }

    #[test]
    fn the_confirmation_names_every_fact() {
        let target = resolve(&snapshot(), "solo", LINEAGE).unwrap();
        let facts = facts(&target, Stop::Graceful, true, NOW);
        let text: Vec<String> = facts.iter().map(|(l, v)| format!("{l} {v}")).collect();
        assert_eq!(
            text,
            [
                "Agent name solo",
                "Provider Claude",
                "Project /synthetic/project",
                "PID 100, up 2h13",
                "Also ends 1 subagent, 1 workflow member",
                "Stop SIGTERM (graceful)",
            ]
        );
        assert!(stop_text(Stop::Forced, true).starts_with("SIGKILL"));
        assert!(stop_text(Stop::Graceful, false).contains("Windows has only forced"));
    }

    #[test]
    fn only_y_or_yes_confirms_and_nothing_is_asked_without_a_terminal() {
        let target = resolve(&snapshot(), "solo", LINEAGE).unwrap();
        let ask = |answer: &str, yes: bool, interactive: bool| {
            let (mut prompt, mut out) = (Vec::new(), Vec::new());
            let confirmed = confirm(
                &target,
                Stop::Graceful,
                yes,
                interactive,
                &mut answer.as_bytes(),
                &mut prompt,
                &mut out,
                NOW,
            )
            .unwrap();
            let text = |bytes| String::from_utf8(bytes).unwrap();
            (confirmed, text(prompt), text(out))
        };
        for answer in ["y\n", "yes\n", "Y\n", " YES \r\n"] {
            let (confirmed, _, out) = ask(answer, false, true);
            assert!(confirmed, "{answer:?}");
            assert_eq!(out, "", "the facts and the question are the prompt's");
        }
        for answer in ["n\n", "\n", "", "no\n", "yy\n", "kill\n", "x\n"] {
            let (confirmed, prompt, out) = ask(answer, false, true);
            assert!(!confirmed, "{answer:?}");
            assert!(prompt.contains("name solo") && prompt.contains("Kill? [y/N]"));
            assert_eq!(out, "Cancelled. Nothing was killed.\n");
        }
        let (confirmed, prompt, out) = ask("y\n", false, false);
        assert!(!confirmed);
        assert!(out.contains("--yes") && !prompt.contains("Kill?"));
        let (confirmed, prompt, _) = ask("", true, false);
        assert!(confirmed && !prompt.contains("Kill?"));
        assert!(prompt.contains("name solo") && prompt.contains("PID"));
    }

    #[test]
    fn only_a_confirmed_run_acts_and_it_reports_the_result() {
        let target = resolve(&snapshot(), "solo", LINEAGE).unwrap();
        let attempt = |answer: &str, yes: bool, interactive: bool| {
            let acted = Cell::new(None);
            let mut out = Vec::new();
            let ok = run(
                &target,
                Stop::Forced,
                yes,
                interactive,
                &mut answer.as_bytes(),
                &mut Vec::new(),
                &mut out,
                NOW,
                |_| Ok(()),
                |t, stop| {
                    acted.set(Some((t.process, stop)));
                    TerminateReport {
                        outcome: Termination::IdentityChanged,
                        method: "synthetic",
                    }
                },
            )
            .unwrap();
            (ok, acted.get(), String::from_utf8(out).unwrap())
        };
        for (answer, yes, interactive) in [("n\n", false, true), ("y\n", false, false)] {
            let (ok, acted, _) = attempt(answer, yes, interactive);
            assert!(!ok && acted.is_none(), "{answer:?}");
        }
        let (ok, acted, text) = attempt("y\n", false, true);
        assert_eq!(acted, Some((key(100), Stop::Forced)));
        // The synthetic action refused, so the run reports a failure.
        assert!(!ok && text.contains("no longer the same process"));
        assert!(
            !text.contains("Kill?") && !text.contains("name solo"),
            "{text}"
        );
        let (_, acted, text) = attempt("", true, false);
        assert!(acted.is_some());
        assert!(text.contains("name solo"), "the record of what --yes ends");
    }

    /// When the result cannot be written after the act, the error still
    /// says what the act did, and to which PID.
    #[test]
    fn a_result_that_cannot_be_written_still_says_what_was_done() {
        struct Gone;
        impl Write for Gone {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let target = resolve(&snapshot(), "solo", LINEAGE).unwrap();
        for (outcome, said) in [
            (Termination::Ended, "Ended pid 100"),
            (
                Termination::Sent,
                "to pid 100 (Claude · name solo); it has not",
            ),
        ] {
            let error = run(
                &target,
                Stop::Graceful,
                true,
                false,
                &mut "".as_bytes(),
                &mut Vec::new(),
                &mut Gone,
                NOW,
                |_| Ok(()),
                |_, _| TerminateReport {
                    outcome: outcome.clone(),
                    method: "synthetic",
                },
            )
            .unwrap_err();
            assert!(error.to_string().contains(said), "{error}");
        }
    }

    #[test]
    fn a_truncated_or_unfinished_answer_never_acts() {
        let target = resolve(&snapshot(), "solo", LINEAGE).unwrap();
        let padded = |end: &str| format!("y{}{end}", " ".repeat(63));
        for answer in [padded("n\n"), padded("\n"), "y".into(), "yes".into()] {
            let acted = Cell::new(false);
            let mut out = Vec::new();
            let ok = run(
                &target,
                Stop::Forced,
                false,
                true,
                &mut answer.as_bytes(),
                &mut Vec::new(),
                &mut out,
                NOW,
                |_| Ok(()),
                |_, _| {
                    acted.set(true);
                    TerminateReport {
                        outcome: Termination::Ended,
                        method: "synthetic",
                    }
                },
            )
            .unwrap();
            assert!(!ok && !acted.get(), "{answer:?}");
            assert!(String::from_utf8(out).unwrap().contains("Cancelled"));
        }
    }

    #[test]
    fn outcomes_read_as_sentences_and_name_the_fallback() {
        let target = resolve(&snapshot(), "solo", LINEAGE).unwrap();
        let text = |outcome, method| {
            outcome_text(
                &target,
                Stop::Graceful,
                &TerminateReport { outcome, method },
            )
        };
        assert_eq!(
            text(Termination::Ended, "pidfd"),
            ("Ended pid 100 (Claude · name solo).".into(), true)
        );
        assert!(text(Termination::Sent, "pidfd").1);
        for outcome in [
            Termination::IdentityChanged,
            Termination::AlreadyGone,
            Termination::AccessDenied,
            Termination::Refused("an ancestor of this monitor"),
            Termination::Unsupported,
            Termination::Failed("OS error 5".into()),
        ] {
            let (line, ok) = text(outcome, "process handle");
            assert!(!ok && line.ends_with('.'), "{line}");
        }
        let brief = |outcome| {
            outcome_brief(
                &target,
                Stop::Graceful,
                &TerminateReport {
                    outcome,
                    method: "pidfd",
                },
            )
        };
        assert_eq!(brief(Termination::Ended), "ended pid 100 (name solo)");
        assert!(brief(Termination::Sent).contains("not exited yet"));
        assert!(brief(Termination::IdentityChanged).contains("nothing sent"));
    }

    /// A kill that stands still past the one-shot limit in any check
    /// before it acts, the collection that checks the target still stands,
    /// the process list or the target's identity, gives up and says so:
    /// nothing is ended, and nothing is written on its output, whether it
    /// asked on the terminal or was confirmed with `--yes`.
    #[test]
    fn a_kill_that_gives_up_in_a_check_ends_nothing_and_says_so() {
        use crate::watch::tests::{after_begin, child_fed};
        for mode in ["interactive", "yes"] {
            for (position, waited) in [
                ("recheck", "codex:spare"),
                ("inventory", "the process list"),
                ("identity", "the process 100"),
            ] {
                let case = format!("{mode} {position}");
                let out = child_fed("kill::tests::kill_child", &case, b"y\n");
                let (stdout, stderr) = (
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr),
                );
                assert_eq!(
                    out.status.code(),
                    Some(crate::watch::EXIT_GAVE_UP),
                    "{case}: {stderr}"
                );
                assert!(
                    stderr.contains(&format!("ttam: gave up after 30 s waiting for {waited}\n")),
                    "{case}: {stderr}"
                );
                assert_eq!(after_begin(&stdout), "", "{case}");
                assert_eq!(stderr.contains("Kill? [y/N]"), mode == "interactive");
            }
        }
    }

    #[test]
    #[ignore = "a child of a_kill_that_gives_up_in_a_check_ends_nothing_and_says_so"]
    fn kill_child() {
        use crate::watch::{GIVE_UP, Subject, Watch, collecting, reading};
        let Some(case) = crate::watch::tests::child_case() else {
            return;
        };
        let (mode, position) = case.split_once(' ').unwrap();
        let yes = mode == "yes";
        let s = snapshot();
        let offered = check_row(&s, "solo", LINEAGE).unwrap();
        let held = match position {
            "recheck" => "codex:spare".to_owned(),
            "inventory" => "the process list".to_owned(),
            _ => Subject::Process(offered.process.pid).to_string(),
        };
        let watch = Watch::new();
        crate::watch::tests::stand_still(&watch, &held, GIVE_UP, false);
        crate::watch::tests::begin();
        crate::watch::one_shot(&watch, GIVE_UP, || {
            on_terminal(
                &offered,
                Stop::Forced,
                yes,
                !yes,
                |offered| {
                    collecting(|| {
                        if position == "recheck" {
                            reading(Subject::Home(Provider::Codex, "spare"), || {});
                        }
                        still_stands(offered, &s, LINEAGE)
                    })
                },
                // The checks before the act, and a synthetic act.
                |target, _| {
                    checked(target)
                        .map(|_| {
                            println!("ACTED");
                            TerminateReport {
                                outcome: Termination::Ended,
                                method: "synthetic",
                            }
                        })
                        .unwrap_or_else(|refused| refused)
                },
            )
            .unwrap();
        });
    }
}
