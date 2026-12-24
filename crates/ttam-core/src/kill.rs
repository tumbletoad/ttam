//! Ending a session: resolve one agent row to the process that it alone
//! owns, check it, and end it. A view asks the person to confirm before it
//! acts.
//!
//! Resolution refuses anything that is not one verified provider CLI
//! process owned by one session. The platform layer checks the PID and
//! native creation token again immediately before it acts.

use crate::model::{
    Activity, Agent, Liveness, PerProvider, ProcessKey, ProcessRole, Provider, RowAction, RowKind,
    Snapshot, clean_text,
};
use crate::platform::{self, Stop, TerminateReport, Termination};
use std::collections::HashMap;
use std::fmt;
use std::ops::RangeInclusive;
use std::time::Duration;

/// How long an action waits for the process to end before it reports that
/// the stop was sent.
pub const WAIT: Duration = Duration::from_secs(3);

/// Why a confirmation no longer stands (see [`still_stands`]).
pub const CHANGED: &str = "the row has changed since it was shown";

/// Why a row that is not in a snapshot cannot be ended, which says nothing
/// of whether the agent ended.
pub const UNOBSERVED: &str = "the row is no longer observed";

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
/// that two targets compare by every character: a view writes it with
/// [`shown`].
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

/// Index one pass, so listing an action on every row doesn't scan all the
/// other rows for each one. A process can own sessions in different homes.
struct Sessions<'a> {
    by_id: HashMap<&'a str, &'a Agent>,
    count: HashMap<ProcessKey, usize>,
    unreadable: PerProvider<bool>,
}

impl<'a> Sessions<'a> {
    fn of(snapshot: &'a Snapshot) -> Self {
        let mut sessions = Self {
            by_id: snapshot.agents.iter().map(|a| (a.id.as_str(), a)).collect(),
            count: HashMap::new(),
            unreadable: PerProvider::default(),
        };
        // A session that has not seen a prompt ends with the process too.
        for agent in snapshot.agents.iter().chain(&snapshot.promptless) {
            if !sessions.in_parent(agent) {
                *sessions.count.entry(agent.owner).or_default() += 1;
            }
        }
        for home in &snapshot.homes {
            if home.present.is_none() {
                sessions.unreadable[home.provider] = true;
            }
        }
        sessions
    }

    fn parent(&self, agent: &Agent) -> Option<&Agent> {
        let parent = agent.parent_id.as_deref()?;
        self.by_id.get(parent).copied().filter(|a| a.id != agent.id)
    }

    fn in_parent(&self, agent: &Agent) -> bool {
        self.parent(agent)
            .is_some_and(|parent| parent.owner == agent.owner)
    }
}

/// For display only. Recheck the facts before offering an action, even when
/// the row already lists it, and build the confirmation only on request.
pub fn list_actions(snapshot: &mut Snapshot, lineage: &[u32]) {
    let sessions = Sessions::of(snapshot);
    let allowed: Vec<_> = snapshot
        .agents
        .iter()
        .map(|agent| {
            agent.kind == RowKind::Session && eligible(snapshot, agent, &sessions, lineage).is_ok()
        })
        .collect();
    for (agent, end) in snapshot.agents.iter_mut().zip(allowed) {
        agent.actions = if end { &[RowAction::End] } else { &[] };
    }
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
        let sessions = Sessions::of(snapshot);
        let row = rows
            .iter()
            .find(|a| !sessions.in_parent(a))
            .or(rows.first());
        return match row {
            Some(row) => target(snapshot, row, &sessions, lineage),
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

fn eligible(
    snapshot: &Snapshot,
    agent: &Agent,
    rows: &Sessions<'_>,
    lineage: &[u32],
) -> Result<(), Refusal> {
    match agent.provider {
        Provider::Cursor => return Err(CURSOR),
        Provider::Grok => return Err(GROK),
        Provider::Claude | Provider::Codex | Provider::Antigravity => {}
    }
    let parent_name = || rows.parent(agent).map(|a| shown(&a.name));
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
        RowKind::Session if rows.in_parent(agent) => {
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
    if let Some(why) = platform::reserved_pid(key.pid) {
        return Err(Refusal::Unverified(why, "reserved PID"));
    }
    if lineage.contains(&key.pid) {
        return Err(Refusal::Monitor(key.pid));
    }
    // The rows of a home that could not be looked at are not shown, so the
    // count below and the dependants after it could miss some of this
    // process: nothing in a snapshot ties a process to one home.
    if rows.unreadable[agent.provider] {
        return Err(Refusal::Unverified(
            "as a precaution: while a home of this provider could not be looked at, TTAM cannot tell which sessions would end with this process",
            "a home of this provider could not be looked at",
        ));
    }
    let sessions = rows.count[&key];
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
                "this row's process mode is not known. Its arguments do not establish whether it is the agent's own CLI or a server that hosts other sessions",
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
    if snapshot.unchecked_owners.contains(&key) {
        return Err(Refusal::Unverified(
            "the ownership scan was incomplete for this process, so another session could end with it",
            "incomplete ownership scan",
        ));
    }
    Ok(())
}

/// Check one row by its exact row ID.
pub fn check_row(snapshot: &Snapshot, row_id: &str, lineage: &[u32]) -> Result<Target, Refusal> {
    let sessions = Sessions::of(snapshot);
    let agent = sessions
        .by_id
        .get(row_id)
        .ok_or_else(|| Refusal::NoMatch(shown(row_id)))?;
    target(snapshot, agent, &sessions, lineage)
}

fn target(
    snapshot: &Snapshot,
    agent: &Agent,
    sessions: &Sessions<'_>,
    lineage: &[u32],
) -> Result<Target, Refusal> {
    if !platform::ending_supported() {
        return Err(UNSUPPORTED);
    }
    eligible(snapshot, agent, sessions, lineage)?;
    let key = agent.owner;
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

/// Whether `offered` still stands in `snapshot`, a pass taken after the
/// confirmation: its row resolves to the same process, with the same
/// sessions ending with it. A `/clear` while the question was open leaves another
/// session on the same process, and the identity check before the action
/// cannot tell.
pub fn still_stands(offered: &Target, snapshot: &Snapshot, lineage: &[u32]) -> Result<(), String> {
    match check_row(snapshot, &offered.row_id, lineage) {
        Ok(now) if now.process == offered.process && now.ends_with == offered.ends_with => Ok(()),
        Ok(_) => Err(CHANGED.into()),
        Err(refusal) => Err(format!("{CHANGED}: {refusal}")),
    }
}

/// The synthetic snapshot the core's tests and the app's resolve kills
/// against.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::*;
    use crate::model::{Conversation, Helper, OwnerProcess, Usage};

    pub const NOW: u64 = 1_794_385_800_000;

    pub(crate) fn key(pid: u32) -> ProcessKey {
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
            actions: &[],
            name: format!("name {id}"),
            owner: key(pid),
            shared_with: None,
            activity: crate::model::Activity::Idle,
            activity_source: "synthetic".into(),
            failure: None,
            error_id: None,
            waiting_for: None,
            activity_since_ms: None,
            timeline: Vec::new(),
            evidence: "synthetic".into(),
            project: Some("/synthetic/project".into()),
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
            started_at_ms: Some(NOW - 2 * 3_600_000 - 13 * 60_000),
            usage: Usage::default(),
            notes: vec![],
            prompt: crate::model::Prompt::Seen,
        }
    }

    /// A synthetic snapshot with one row for every refusal.
    pub fn snapshot() -> Snapshot {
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

    pub const LINEAGE: &[u32] = &[600, 4242];

    /// Whether every check before the act passes on `target`, without the
    /// handle the act would go through.
    pub fn passes_checks(target: &Target) -> Result<(), TerminateReport> {
        checked(target).map(drop)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::test_support::*;
    use super::*;
    use crate::model::OwnerProcess;

    /// A session with no prompt seen.
    fn waiting(id: &str, session: &str, pid: u32) -> Agent {
        Agent {
            prompt: crate::model::Prompt::NotSeen(vec!["synthetic".into()]),
            ..row(id, session, pid, None, RowKind::Session)
        }
    }

    #[test]
    fn reserved_process_ids_never_offer_an_action() {
        for pid in [0, 1, i32::MAX as u32 + 1] {
            let mut s = Snapshot::empty();
            s.agents
                .push(row("test", "test", pid, None, RowKind::Session));
            s.owners
                .insert(key(pid), OwnerProcess::cli(Provider::Claude));
            list_actions(&mut s, LINEAGE);
            assert!(s.agents[0].actions.is_empty());
            assert!(check_row(&s, "test", LINEAGE).is_err());
        }
    }

    #[test]
    fn an_unreadable_home_rules_out_its_provider_but_not_others() {
        let mut s = snapshot();
        s.homes.push(crate::model::HomeInfo {
            id: "another".into(),
            provider: Provider::Claude,
            label: "test".into(),
            path: "/another".into(),
            present: None,
        });
        list_actions(&mut s, LINEAGE);
        let actions = |id| s.agents.iter().find(|row| row.id == id).unwrap().actions;
        assert!(actions("solo").is_empty());
        assert_eq!(actions("codex"), [RowAction::End]);
    }

    #[test]
    fn only_a_session_that_can_be_offered_has_an_end_action() {
        let mut s = snapshot();
        list_actions(&mut s, LINEAGE);
        let listed = |s: &Snapshot| {
            s.agents
                .iter()
                .filter(|a| a.actions.contains(&RowAction::End))
                .map(|a| a.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(listed(&s), ["solo", "twin-1", "twin-2", "codex"]);
        for a in &s.agents {
            assert_eq!(
                check_row(&s, &a.id, LINEAGE).is_ok(),
                !a.actions.is_empty() && platform::ending_supported(),
                "{}",
                a.id
            );
        }

        // A hidden session and an incomplete ownership scan both make old
        // suggestions unsafe. Neither a request nor a refresh trusts them.
        s.promptless.push(waiting("other", "other", 100));
        s.unchecked_owners.insert(key(700));
        s.unchecked_parents.insert("twin-2".into());
        s.unobserved_parents.insert("codex".into());
        for id in listed(&s) {
            assert!(check_row(&s, &id, LINEAGE).is_err(), "{id}");
        }
        list_actions(&mut s, LINEAGE);
        assert!(listed(&s).is_empty());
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

    /// A confirmation stands only if a pass after the answer resolves the row
    /// to the same process with the same rows ending with it.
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
            let why = still_stands(&offered, &changed, LINEAGE).unwrap_err();
            assert!(
                why.starts_with("the row has changed since it was shown"),
                "{why}"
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
    fn hostile_metadata_never_reaches_a_refusal() {
        let hostile = "\u{1b}]0;title\u{7}\r\n\tx\u{1b}[2J";
        let mut s = snapshot();
        for agent in &mut s.agents {
            agent.name = format!("{hostile}{}", agent.id);
            agent.project = Some(hostile.into());
        }
        let target = resolve(&s, "solo", LINEAGE).unwrap();
        assert_eq!(target.row_id, "solo");
        for refused in ["solo-sub", "bbbbbbb", "ide"] {
            let refusal = resolve(&s, refused, LINEAGE).unwrap_err();
            let brief = refusal.brief();
            assert!(
                !brief.contains(['\u{1b}', '\u{7}', '\r', '\t'])
                    && !brief.trim_end().contains('\n'),
                "{refusal:?}"
            );
            let text = refusal.to_string();
            assert!(!text.contains(['\u{1b}', '\u{7}', '\r', '\t']), "{text:?}");
        }
    }

    /// A name or path with a character that draws nothing or reorders its
    /// neighbours could show as another text than it is: [`shown`] and
    /// every refusal write each one out, and the row is still found by its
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
        for refused in ["solo-sub", "ide"] {
            let refusal = resolve(&s, refused, LINEAGE).unwrap_err();
            assert!(visible(&refusal.brief()), "{refusal:?}");
            assert!(visible(&refusal.to_string()), "{refusal:?}");
        }
    }

    #[test]
    fn a_suspended_process_is_a_suspended_target() {
        let mut s = snapshot();
        assert!(!resolve(&s, "solo", LINEAGE).unwrap().suspended);
        s.agents[0].activity = Activity::Suspended;
        assert!(resolve(&s, "solo", LINEAGE).unwrap().suspended);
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
            let shown = shown(target.project.as_deref().unwrap());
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
}
