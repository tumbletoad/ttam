//! The snapshot TTAM builds on each pass and the types shared by readers and views.

use serde::Serialize;

mod account;
mod discovery;
mod process;
mod session;
#[cfg(test)]
mod tests;
mod window;

pub use crate::providers::{PerProvider, Provider};
pub(crate) use account::LIVE_FOR;
pub use account::{
    AccountOutput, AccountReading, AccountStatus, AccountUsage, Credits, Live, Record,
    ResetCredits, Resets, Saved, SessionOutput, Unusable, UsageMode,
};
pub use discovery::{
    Home, HomeInfo, MAX_VERDICTS, NO_PROMPT_SEEN, Origin, ProviderResult, Verdict, VerdictStatus,
};
pub use process::{
    Helper, Missed, OwnerProcess, OwnershipResult, ProcessHome, ProcessInfo, ProcessKey,
    ProcessRole, ProcessSnapshot, ResourceUsage, SessionOwner,
};
pub use session::{
    Activity, Agent, Conversation, Liveness, Prompt, RowAction, RowKind, Stretch, TurnFailure,
    Usage, WaitingFor,
};
pub use window::{EarlierShare, Period, SHARE_ERROR, UsageWindow, WindowKind, same_scope};
pub(crate) use window::{WINDOWS_MAX, limit_window};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Serialize)]
pub struct Diagnostic {
    pub severity: Severity,
    pub source: String,
    pub message: String,
}

impl Diagnostic {
    pub fn warning(source: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Warning,
            source: source.into(),
            message: message.into(),
        }
    }
    pub fn info(source: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Info,
            source: source.into(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Started,
    Ended,
    Waiting,
    Failed,
    Suspended,
}

pub(crate) const JSON_EVENTS: usize = 30;

// Terminal history can be longer than the public snapshot.
fn recent_events<S: serde::Serializer>(events: &[Event], serializer: S) -> Result<S::Ok, S::Error> {
    events[..events.len().min(JSON_EVENTS)].serialize(serializer)
}

impl EventKind {
    pub(crate) fn for_activity(activity: Activity) -> Option<Self> {
        match activity {
            Activity::Waiting => Some(Self::Waiting),
            Activity::Failed => Some(Self::Failed),
            Activity::Suspended => Some(Self::Suspended),
            Activity::Working | Activity::Idle | Activity::Shell | Activity::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    #[serde(with = "crate::wire::safe")]
    pub at_ms: u64,
    pub kind: EventKind,
    pub provider: Provider,
    pub home_id: String,
    /// The row may no longer be in the snapshot.
    pub row_id: String,
    pub name: String,
    pub waiting_for: Option<WaitingFor>,
    pub failure: Option<TurnFailure>,
    /// The row's model and effort at the time, or the first the row reports
    /// after it when it had none yet.
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// A row that ended with no row above it, and that a pass last read within the
/// hour. Any other row that ends leaves what it wrote to a row above it, so
/// these and the root rows count no token twice. What no pass can tell of for
/// now is in neither, such as a session whose home cannot be read.
#[derive(Debug, Clone, Serialize)]
pub struct EndedSession {
    /// The row it had. A session that comes back in the same process has it
    /// again, and is here no more.
    pub row_id: String,
    pub provider: Provider,
    pub home_id: String,
    pub name: String,
    pub project: Option<String>,
    pub worktree_of: Option<String>,
    /// The last pass that saw it, where its `timeline` ends.
    #[serde(with = "crate::wire::safe")]
    pub last_seen_ms: u64,
    pub timeline: Vec<Stretch>,
    #[serde(with = "crate::wire::safe_opt")]
    pub output_last_hour: Option<u64>,
    #[serde(with = "crate::wire::safe_opt")]
    pub output_counted_since_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub schema_version: u32,
    #[serde(with = "crate::wire::safe")]
    pub captured_at_ms: u64,
    #[serde(with = "crate::wire::safe")]
    pub generation: u64,
    #[serde(with = "crate::wire::safe")]
    pub collection_ms: u64,
    pub host: String,
    pub load_average: Option<[f64; 3]>,
    /// Every provider home, also configured homes that are not present.
    pub homes: Vec<HomeInfo>,
    pub agents: Vec<Agent>,
    /// The one read last first, at most 100.
    pub ended_sessions: Vec<EndedSession>,
    pub helpers: Vec<Helper>,
    /// Exactly one entry per hosting process, never repeated per session.
    pub resources: Vec<ResourceUsage>,
    pub diagnostics: Vec<Diagnostic>,
    #[serde(serialize_with = "recent_events")]
    pub events: Vec<Event>,
    pub account_usage: Vec<AccountUsage>,
    /// When `account_usage` was chosen from its readings, which is after
    /// the capture began: a window can have ended in between. Internal:
    /// never part of the JSON output.
    #[serde(skip)]
    pub usage_at_ms: Option<u64>,
    /// How many times a pass after the first saw a row begin to wait for you
    /// or an error end its turn. Internal: never part of the JSON output.
    #[serde(skip)]
    pub calls: u64,
    /// What kill knows of each row owner. Kill refuses a process that hosts
    /// more than one session's work. Internal: never part of the JSON output.
    #[serde(skip)]
    pub owners: std::collections::HashMap<ProcessKey, OwnerProcess>,
    /// Row IDs whose parent row was not observed: the provider could not
    /// resolve it, or the collector cleared their `parent_id`. Such a row may
    /// still run inside its parent's process, so kill refuses it. Internal:
    /// never part of the JSON output.
    #[serde(skip)]
    pub unobserved_parents: std::collections::HashSet<String>,
    /// Row IDs whose parent status the provider could not read this cycle,
    /// so the row may be a child thread in its parent's process. Kill refuses
    /// it. Internal: never part of the JSON output.
    #[serde(skip)]
    pub unchecked_parents: std::collections::HashSet<String>,
    /// A process with a missing ownership check in any home might host
    /// another session. Kill refuses it. Never part of the JSON output.
    #[serde(skip)]
    pub unchecked_owners: std::collections::HashSet<ProcessKey>,
    /// The sessions with no prompt seen, as the rows they would be. They are
    /// in no row, count or event, and their processes are helpers, but kill
    /// counts them: ending such a process ends them too. Internal: never
    /// part of the JSON output.
    #[serde(skip)]
    pub promptless: Vec<Agent>,
}

/// Text from agent metadata with every control character, line separator
/// and paragraph separator replaced by a space, so it cannot steer a
/// terminal.
pub fn clean_text(value: &str) -> String {
    clean_chars(value).collect()
}

fn clean_chars(value: &str) -> impl Iterator<Item = char> {
    value.chars().map(|c| {
        if c.is_control() || c == '\u{2028}' || c == '\u{2029}' {
            ' '
        } else {
            c
        }
    })
}

/// [`clean_text`] as a line shows it: also without the characters that only
/// direct the text around them (Unicode's `Bidi_Control`), which can move
/// what follows it on the line. A row keeps them for the question before a
/// kill, which writes them out.
pub fn line_text(value: &str) -> String {
    if value.bytes().all(|b| (b' '..=b'~').contains(&b)) {
        return value.to_owned();
    }
    let directs = |c: &char| {
        matches!(c, '\u{61C}' | '\u{200E}' | '\u{200F}')
            || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
    };
    let mut line = String::with_capacity(value.len());
    line.extend(clean_chars(value).filter(|c| !directs(c)));
    line
}

impl Snapshot {
    pub fn empty() -> Self {
        Self {
            schema_version: crate::wire::SCHEMA_VERSION,
            captured_at_ms: now_ms(),
            generation: 0,
            collection_ms: 0,
            host: String::new(),
            load_average: None,
            homes: vec![],
            agents: vec![],
            ended_sessions: vec![],
            helpers: vec![],
            resources: vec![],
            diagnostics: vec![],
            events: vec![],
            account_usage: vec![],
            usage_at_ms: None,
            calls: 0,
            owners: Default::default(),
            unobserved_parents: Default::default(),
            unchecked_parents: Default::default(),
            unchecked_owners: Default::default(),
            promptless: vec![],
        }
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// An RFC 3339 time, as the providers write it, in Unix milliseconds.
pub(crate) fn unix_ms(text: &str) -> Option<u64> {
    let at =
        time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()?;
    u64::try_from(at.unix_timestamp_nanos() / 1_000_000).ok()
}

/// One moment on both clocks. The wall clock dates records; the steady
/// clock times waits, so a change of the wall clock neither stalls nor
/// floods them.
#[derive(Clone, Copy, Debug)]
pub struct Moment {
    pub at_ms: u64,
    pub at: std::time::Instant,
}

impl Moment {
    pub fn now() -> Self {
        Self {
            at_ms: now_ms(),
            at: std::time::Instant::now(),
        }
    }
}
