use serde::Serialize;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, PartialOrd, Ord)]
pub struct ProcessKey {
    pub pid: u32,
    /// Native creation identity: Linux start ticks, the Windows creation
    /// FILETIME or the macOS start in microseconds since the epoch.
    /// A decimal string in JSON, since a FILETIME exceeds 2^53.
    #[serde(with = "crate::wire::decimal")]
    pub started: u64,
}

#[derive(Debug, Clone)]
pub struct ProcessInfo {
    pub key: ProcessKey,
    pub parent_pid: Option<u32>,
    /// The executable name of the process that started this one, where the
    /// scan proved it: filled only for agy processes, and only on Windows
    /// (`platform::launcher`).
    pub launcher: Option<String>,
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// The earliest Unix ms at which this process can have been created, from
    /// its native creation identity. 0 when unknown.
    pub started_at_ms: u64,
    /// Width of the interval that contains the creation instant: under 1 ms
    /// from a Windows FILETIME, about one second on Linux, where the boot time
    /// is known only to the whole second.
    pub start_uncertainty_ms: u64,
    /// The CPU use since the reading kept for the process, as for
    /// [`ResourceUsage::cpu_percent`]. `None` without a kept reading, less
    /// than 200 ms after it, or when this scan could not read the CPU time.
    pub cpu_percent: Option<f32>,
    pub rss_bytes: u64,
    pub suspended: bool,
    /// The home a provider process uses: its home variable, or the provider
    /// default when that is not set. `None` for other processes and when the
    /// environment could not be read.
    pub provider_home: Option<ProcessHome>,
}

/// The home a provider process names, as far as TTAM could resolve it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessHome {
    /// Canonical: the directory the process's files are in.
    Resolved(PathBuf),
    /// As the process names it, which could not be resolved: a link that
    /// is gone, or a directory that does not exist yet or cannot be looked
    /// at. Its files may be in a directory listed by another path.
    Spelled(PathBuf),
}

impl ProcessHome {
    pub fn path(&self) -> &std::path::Path {
        match self {
            Self::Resolved(path) | Self::Spelled(path) => path,
        }
    }
}

impl ProcessInfo {
    /// The process `key` by its executable and arguments, of which nothing
    /// more is known.
    pub fn new(key: ProcessKey, executable: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            key,
            parent_pid: None,
            launcher: None,
            executable: executable.into(),
            args,
            cwd: None,
            started_at_ms: 0,
            start_uncertainty_ms: 0,
            cpu_percent: None,
            rss_bytes: 0,
            suspended: false,
            provider_home: None,
        }
    }

    /// The path of [`Self::provider_home`], resolved or not.
    pub fn home(&self) -> Option<&std::path::Path> {
        self.provider_home.as_ref().map(ProcessHome::path)
    }

    /// The latest Unix ms at which this process can have been created. A
    /// timestamp at or after it was written during this incarnation or later.
    pub fn started_by_ms(&self) -> u64 {
        self.started_at_ms.saturating_add(self.start_uncertainty_ms)
    }
}

pub use crate::providers::{PerProvider, Provider};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Working,
    Idle,
    Waiting,
    Shell,
    /// An error ended the row's last turn, and none has begun since.
    Failed,
    Suspended,
    Unknown,
}

impl Activity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Idle => "idle",
            Self::Waiting => "waiting",
            Self::Shell => "shell",
            Self::Failed => "failed",
            Self::Suspended => "suspended",
            Self::Unknown => "unknown",
        }
    }

    /// Whether EVENTS tells that a row came to this state: it stopped before
    /// its work was done.
    pub(crate) fn is_event(self) -> bool {
        matches!(self, Self::Waiting | Self::Failed | Self::Suspended)
    }

    /// Whether a row in this state may be spending its account's usage: it
    /// works, or nothing says it does not, as in a Cursor chat with an open turn.
    pub(crate) fn may_work(self) -> bool {
        matches!(self, Self::Working | Self::Unknown)
    }
}

/// The kind of error that ended the last turn of a [`Activity::Failed`] row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnFailure {
    /// A limit of the account's plan, credit or spending is reached.
    UsageLimit,
    /// The provider turned the request away for now.
    RateLimit,
    ServerError,
    /// The provider did not accept the sign-in.
    SignIn,
    /// Any other error, or one the provider does not name.
    Other,
}

impl TurnFailure {
    /// What the status of the provider's HTTP answer says.
    pub(crate) fn of_status(status: u16) -> Self {
        match status {
            401 => Self::SignIn,
            429 => Self::RateLimit,
            500..600 => Self::ServerError,
            _ => Self::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::UsageLimit => "usage limit",
            Self::RateLimit => "rate limit",
            Self::ServerError => "server error",
            Self::SignIn => "sign-in refused",
            Self::Other => "error",
        }
    }
}

/// What a [`Activity::Waiting`] row asks of you.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitingFor {
    /// Your consent to a tool call or to what it may reach.
    Approval,
    /// Your answer or other input.
    Question,
    /// That you close a dialog, which can be one that you opened.
    Dialog,
}

impl WaitingFor {
    /// What you do, which is shorter than what it is.
    pub fn label(self) -> &'static str {
        match self {
            Self::Approval => "approve",
            Self::Question => "answer",
            Self::Dialog => "dialog",
        }
    }
}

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

#[derive(Debug, Clone, Default, Serialize)]
pub struct Usage {
    #[serde(with = "crate::wire::safe_opt")]
    pub input_tokens: Option<u64>,
    #[serde(with = "crate::wire::safe_opt")]
    pub output_tokens: Option<u64>,
    #[serde(with = "crate::wire::safe_opt")]
    pub cache_read_tokens: Option<u64>,
    #[serde(with = "crate::wire::safe_opt")]
    pub cache_write_tokens: Option<u64>,
    /// Only populate with an explicitly understood provider measurement.
    #[serde(with = "crate::wire::safe_opt")]
    pub context_tokens: Option<u64>,
    #[serde(with = "crate::wire::safe_opt")]
    pub context_capacity: Option<u64>,
    #[serde(with = "crate::wire::safe_opt")]
    pub stored_total_tokens: Option<u64>,
    #[serde(with = "crate::wire::safe_opt")]
    pub observed_at_ms: Option<u64>,
    pub source: Option<String>,
    pub context_source: Option<String>,
    #[serde(with = "crate::wire::safe_opt")]
    pub context_observed_at_ms: Option<u64>,
    #[serde(with = "crate::wire::safe_opt")]
    pub output_since_start: Option<u64>,
    /// The output tokens of the last hour that TTAM saw the row and its
    /// subagents write, those that ended included.
    #[serde(with = "crate::wire::safe_opt")]
    pub output_last_hour: Option<u64>,
    /// Since when TTAM counts the first of them: before that hour, or later
    /// where it did not see the whole of it.
    #[serde(with = "crate::wire::safe_opt")]
    pub output_counted_since_ms: Option<u64>,
    /// Where `context_capacity` came from: a provider measurement (statusline
    /// cache, rollout) or the documented model table. None while unknown.
    pub context_capacity_source: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Liveness {
    Confirmed,
    Reported,
}

/// How a row relates to its conversation. An open set in JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RowKind {
    /// The conversation's own agent: a Claude session process, or a Codex
    /// thread (also a spawned child thread, which has its own thread ID).
    Session,
    /// A provider-reported child agent inside its parent's conversation.
    Subagent,
    /// A member of a running Claude workflow inside its parent's conversation.
    WorkflowAgent,
}

/// The identity consumers join on: provider, home and the
/// provider's session (Claude) or thread (Codex) ID. Child agents carry
/// their parent's conversation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct Conversation {
    pub provider: Provider,
    pub home_id: String,
    pub session_id: String,
}

impl Conversation {
    pub fn new(
        provider: Provider,
        home_id: impl Into<String>,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            home_id: home_id.into(),
            session_id: session_id.into(),
        }
    }
}

/// What a snapshot suggests the caller can offer for this row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RowAction {
    End,
}

/// One row of the agents list. See docs/json-schema.md for the identity and
/// stability rules.
#[derive(Debug, Clone, Serialize)]
pub struct Agent {
    /// Unique within a snapshot, stable across snapshots for the same row.
    #[serde(rename = "row_id")]
    pub id: String,
    /// The parent's row ID. Always a row in the same snapshot.
    #[serde(rename = "parent_row_id")]
    pub parent_id: Option<String>,
    pub kind: RowKind,
    pub provider: Provider,
    /// Always equal to `conversation.home_id`.
    pub home_id: String,
    /// Display label of the home. Not an identity.
    pub profile: String,
    pub conversation: Conversation,
    /// Provider-local ID of a child agent within its conversation; `None` for
    /// session rows.
    pub child_id: Option<String>,
    pub liveness: Liveness,
    /// Set from the complete set of rows, never by a provider.
    pub actions: &'static [RowAction],
    pub name: String,
    pub owner: ProcessKey,
    /// Another process owns transcript accounting for this conversation.
    pub shared_with: Option<ProcessKey>,
    pub activity: Activity,
    pub activity_source: String,
    /// Known exactly while `activity` is [`Activity::Failed`].
    pub failure: Option<TurnFailure>,
    /// None in a row that does not wait, and where the provider's record of
    /// the wait does not say it.
    pub waiting_for: Option<WaitingFor>,
    /// When the row's present state began: the provider's own record of it,
    /// else the pass that saw it begin, else unknown.
    #[serde(with = "crate::wire::safe_opt")]
    pub activity_since_ms: Option<u64>,
    /// What the row did in the last hour, oldest first. It starts where TTAM
    /// first saw the row, or where the state it then had began.
    pub timeline: Vec<Stretch>,
    pub evidence: String,
    pub project: Option<String>,
    /// The Git branch that `project` has checked out.
    pub branch: Option<String>,
    /// Where `project` is in a linked Git worktree: the same folder beside the
    /// `.git` of its repository.
    pub worktree_of: Option<String>,
    /// Where the session runs, for example `cli`, `t3-code` or `app-server`.
    pub surface: Option<String>,
    /// The evidence that named `surface`, and None whenever `surface` is
    /// None, as the wire promises. Why a surface is unknown goes into
    /// `notes`.
    pub surface_source: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub version: Option<String>,
    pub agent_type: Option<String>,
    #[serde(with = "crate::wire::safe_opt")]
    pub last_activity_ms: Option<u64>,
    pub last_tool: Option<String>,
    #[serde(with = "crate::wire::safe_opt")]
    pub started_at_ms: Option<u64>,
    pub usage: Usage,
    pub notes: Vec<String>,
    /// Whether the provider's files showed this pass that the session
    /// started a prompt. The collector alone turns it into a row or a
    /// helper. Internal: never part of the JSON output.
    #[serde(skip)]
    pub prompt: Prompt,
    /// The ID of the turn that an error ended, where the provider has one:
    /// two errors can have one date. Internal as well.
    #[serde(skip)]
    pub error_id: Option<String>,
}

impl Agent {
    /// The row of the session that the verified process `owner` runs, of which
    /// nothing more is known yet, so no prompt has been seen either.
    pub fn session(conversation: Conversation, owner: ProcessKey) -> Self {
        Self {
            id: crate::wire::row_id(&conversation, owner, None),
            parent_id: None,
            kind: RowKind::Session,
            provider: conversation.provider,
            home_id: conversation.home_id.clone(),
            profile: String::new(),
            conversation,
            child_id: None,
            liveness: Liveness::Confirmed,
            name: String::new(),
            owner,
            shared_with: None,
            activity: Activity::Unknown,
            activity_source: String::new(),
            failure: None,
            waiting_for: None,
            actions: &[],
            activity_since_ms: None,
            timeline: Vec::new(),
            evidence: String::new(),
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
            prompt: Prompt::NotSeen(Vec::new()),
            error_id: None,
        }
    }
}

/// A time that a row spent in one state, until the next one begins or now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Stretch {
    pub activity: Activity,
    #[serde(with = "crate::wire::safe")]
    pub since_ms: u64,
    /// What the last scan of this wait found. Absent for every other state.
    pub waiting_for: Option<WaitingFor>,
}

impl Stretch {
    pub fn new(activity: Activity, since_ms: u64) -> Self {
        Self {
            activity,
            since_ms,
            waiting_for: None,
        }
    }
}

/// What a live session's files showed of a first prompt. Other programs
/// start a provider's CLI only to ask it something, and the provider may
/// register such a process as a session, so a session is an agent only once
/// TTAM has seen evidence that it started a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prompt {
    Seen,
    /// No source showed one: a short line per source that says what it
    /// showed, why it was not read, or that it was not looked at.
    NotSeen(Vec<String>),
}

#[derive(Debug, Clone, Serialize)]
pub struct Helper {
    pub owner: ProcessKey,
    pub label: String,
    pub detail: Option<String>,
    pub provider: Option<Provider>,
    /// `None` while no rate is known: see [`ResourceUsage::cpu_percent`].
    pub cpu_percent: Option<f32>,
    #[serde(with = "crate::wire::safe")]
    pub rss_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResourceUsage {
    pub owner: ProcessKey,
    /// The CPU use in percent of one core since the reading kept for the
    /// process, at least 200 ms earlier. `None` while no rate is known: at
    /// the first pass that sees the process, less than 200 ms after the kept
    /// reading, which stays, when the CPU time could not be read and at the
    /// pass after that, and at the pass after a gap.
    pub cpu_percent: Option<f32>,
    #[serde(with = "crate::wire::safe")]
    pub rss_bytes: u64,
    /// Known rates since the latest gap, oldest first.
    pub cpu_history: Vec<f32>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Started,
    Ended,
    State,
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    #[serde(with = "crate::wire::safe")]
    pub at_ms: u64,
    pub message: String,
    pub kind: EventKind,
    pub provider: Option<Provider>,
    pub label: String,
    /// The row this event is about. It may no longer be in the snapshot.
    pub row_id: Option<String>,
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
    value
        .chars()
        .map(|c| {
            if c.is_control() || c == '\u{2028}' || c == '\u{2029}' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// [`clean_text`] as a line shows it: also without the characters that only
/// direct the text around them (Unicode's `Bidi_Control`), which can move
/// what follows it on the line. A row keeps them for the question before a
/// kill, which writes them out.
pub fn line_text(value: &str) -> String {
    let directs = |c: &char| {
        matches!(c, '\u{61C}' | '\u{200E}' | '\u{200F}')
            || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
    };
    clean_text(value).chars().filter(|c| !directs(c)).collect()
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

/// How long a usage window runs. An open set in JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowKind {
    /// A rolling window of less than a day, such as five hours.
    Session,
    Weekly,
    /// A month or a billing cycle of 28 to 32 days.
    Monthly,
    /// Any other length, or one the provider names without a known length.
    Other,
}

impl WindowKind {
    /// The kind a window of this length has.
    pub fn of_minutes(minutes: u64) -> Self {
        const DAY: u64 = 1440;
        match minutes {
            0 => Self::Other,
            m if m < DAY => Self::Session,
            m if (6 * DAY..=8 * DAY).contains(&m) => Self::Weekly,
            m if (28 * DAY..=32 * DAY).contains(&m) => Self::Monthly,
            _ => Self::Other,
        }
    }
}

/// One limit on an account's plan usage: on the whole account, or on the
/// part its `scope` names.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageWindow {
    /// What part of the account's usage the limit covers, for example a
    /// model family, compared without case. `None`: the whole account.
    pub scope: Option<String>,
    pub kind: WindowKind,
    /// The provider's name for a window of kind `Other`, when it gives one.
    pub label: Option<String>,
    pub used_percent: f64,
    /// `None` when the provider does not say how long the window is.
    #[serde(with = "crate::wire::safe_opt")]
    pub window_minutes: Option<u64>,
    #[serde(with = "crate::wire::safe_opt")]
    pub resets_at_ms: Option<u64>,
    /// Why this window blocks usage, when the provider says it does.
    pub limited: Option<String>,
    /// When this window was read. It can be older than the account's
    /// reading, for example when a newer source updated only some windows.
    #[serde(with = "crate::wire::safe")]
    pub observed_at_ms: u64,
    /// The oldest reading of the last hour that this TTAM took of the same
    /// window, 15 minutes or more before this one. `None` when it has none,
    /// for a window that names no reset, and in a reading that is not shown
    /// yet.
    pub earlier: Option<EarlierShare>,
}

/// What floating point can add to the difference of two shares, in percent:
/// a provider's 0.048 and 0.028 left are 95.19999999999999% and 97.2% used.
pub const SHARE_ERROR: f64 = 1e-6;

/// How much of a window was used when it was read before.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct EarlierShare {
    pub used_percent: f64,
    #[serde(with = "crate::wire::safe")]
    pub observed_at_ms: u64,
}

/// At most this many limits are kept and shown per account.
pub(crate) const WINDOWS_MAX: usize = 16;

/// What tells a window from the other windows of its scope: its kind, and
/// for kind other its label and its length. A session or weekly window of
/// another length is the same period.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Period {
    pub kind: WindowKind,
    pub label: Option<String>,
    pub minutes: Option<u64>,
}

impl Period {
    pub const SESSION: Self = Self::of_kind(WindowKind::Session);
    pub const WEEK: Self = Self::of_kind(WindowKind::Weekly);

    const fn of_kind(kind: WindowKind) -> Self {
        Self {
            kind,
            label: None,
            minutes: None,
        }
    }

    /// The period a provider's reason for a limit names, in the words
    /// providers use for it: `weekly_limit` names the week.
    pub fn named_by(reason: &str) -> Option<Self> {
        let words = reason.trim().to_ascii_lowercase();
        match words.strip_suffix("_limit").unwrap_or(&words) {
            "weekly" | "secondary" | "seven_day" | "week" => Some(Self::WEEK),
            "primary" | "five_hour" | "5h" | "session" => Some(Self::SESSION),
            _ => None,
        }
    }
}

/// Where a record says why the whole account is limited: a `reason` that
/// names the period of one of the record's own account-wide `windows` is
/// that window's, so it ends when that window does
/// ([`UsageWindow::current`]). The reason when it names none of them.
pub(crate) fn limit_window(windows: &mut [UsageWindow], reason: Option<String>) -> Option<String> {
    let named = Period::named_by(reason.as_deref()?);
    match windows
        .iter_mut()
        .find(|w| w.scope.is_none() && Some(w.period()) == named)
    {
        Some(window) => {
            window.limited = window.limited.take().or(reason);
            None
        }
        None => reason,
    }
}

/// Whether two scopes are the same, ignoring case. `None` is the whole
/// account.
pub fn same_scope(left: Option<&str>, right: Option<&str>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.trim().eq_ignore_ascii_case(right.trim()),
        (left, right) => left.is_none() && right.is_none(),
    }
}

impl UsageWindow {
    pub fn period(&self) -> Period {
        let other = self.kind == WindowKind::Other;
        Period {
            kind: self.kind,
            label: self.label.clone().filter(|_| other),
            minutes: self.window_minutes.filter(|_| other),
        }
    }

    /// Whether `other` reports the same limit: one scope and one period.
    /// Two windows that differ in either are two limits, also when their
    /// names read the same.
    pub fn same_limit(&self, other: &Self) -> bool {
        same_scope(self.scope.as_deref(), other.scope.as_deref()) && self.period() == other.period()
    }

    /// Whether the window has not ended by `at_ms`: its reset has not
    /// passed, or without one, its length since it was observed, since a
    /// window that shows usage had begun by then. Without either it has not.
    pub fn current(&self, at_ms: u64) -> bool {
        let end = self.resets_at_ms.or_else(|| {
            self.window_minutes.map(|minutes| {
                self.observed_at_ms
                    .saturating_add(minutes.saturating_mul(60_000))
            })
        });
        end.is_none_or(|end| end > at_ms)
    }
}

/// A process that owns rows, as kill sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerProcess {
    /// Such as "Claude CLI" or "Codex app server".
    pub label: String,
    pub role: ProcessRole,
}

/// What a process that owns rows does, as far as its arguments tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessRole {
    /// The provider's own CLI, in a mode that runs one client's work and
    /// hosts nothing else. Only such a process may be ended.
    Cli(Provider),
    /// It hosts work for something else.
    Host,
    /// Its arguments are unavailable or ambiguous, so it may be either.
    Unknown,
}

impl OwnerProcess {
    /// `provider`'s own CLI.
    pub fn cli(provider: Provider) -> Self {
        Self {
            label: format!("{} CLI", provider.label()),
            role: ProcessRole::Cli(provider),
        }
    }

    /// A process that hosts work for something else.
    pub fn host(label: &str) -> Self {
        Self {
            label: label.into(),
            role: ProcessRole::Host,
        }
    }
}

/// What a Claude row says of a record merged into a reading beside the
/// reading's own, when that record gives the row its time: its source and
/// note once it is not live, and while it is.
#[derive(Debug, PartialEq)]
pub struct Record {
    pub source: &'static str,
    pub note: Option<&'static str>,
    pub live_source: &'static str,
    pub live_note: Option<&'static str>,
}

/// An account as its readers know it: its row without windows, and the
/// newest report of each limit, from which the row is made when it is
/// shown, which can be later than it was read. A window can reset in
/// between.
#[derive(Debug, Clone)]
pub struct AccountReading {
    /// Everything shown but `windows`, which [`Self::resolve`] sets.
    /// `status.limited` is only a reason the provider gave for the whole
    /// account, and `observed_at_ms` when the reading was last taken.
    pub row: AccountUsage,
    /// The newest report of each limit, with what its record says of itself
    /// where that is not what the reading says: account-wide limits first,
    /// then scoped ones, each in the order first read. At most
    /// [`WINDOWS_MAX`].
    reports: Vec<(UsageWindow, Option<&'static Record>)>,
    /// The provider's own saved copy of the answer its live route gives,
    /// where the reading holds it. Not in the JSON.
    pub saved: Option<Saved>,
    /// A Claude profile that contradicts the paid tier. Older answers may
    /// belong to that tier even though the account did not change. Zero
    /// withholds the tier without discarding undatable usage history.
    pub(crate) unbilled_profile_ms: Option<u64>,
    /// What the row says while it is live, set by its producer where
    /// nothing stands against it: the reading is of the sign-in seen, which
    /// could be read, of a home that could be looked at, and, for a passive
    /// record, of an account TTAM could identify. `row` is the
    /// reading as it is once it is not live. Only [`Self::resolve`] decides
    /// which. Not in the JSON.
    pub live: Option<Live>,
}

/// How long a reading is live after it was taken, whoever took it, for
/// every provider. Claude's usage service allows less than one request a
/// minute per account, whoever asks (docs/design.md), so its readings are
/// asked no more often than this.
pub(crate) const LIVE_FOR: Duration = Duration::from_secs(5 * 60);

/// What a row says while its reading is live, where it says otherwise than
/// once it is not.
#[derive(Debug, Clone, PartialEq)]
pub struct Live {
    pub source: String,
    pub note: Option<String>,
}

impl Live {
    /// The live form of a row now shown with `source` and `note`.
    pub fn as_shown(row: &AccountUsage) -> Self {
        Self {
            source: row.source.clone(),
            note: row.note.clone(),
        }
    }
}

/// An answer a provider saved for its own reuse, as a passive reader found
/// it for the sign-in the reading is for: Claude Code's usage answer in its
/// account file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Saved {
    /// When the provider fetched the answer, on the wall clock.
    pub fetched_at_ms: u64,
}

impl AccountReading {
    pub fn new(row: AccountUsage) -> Self {
        Self {
            row,
            reports: Vec::new(),
            saved: None,
            unbilled_profile_ms: None,
            live: None,
        }
    }

    /// Take what one record read at `at_ms` reports. Of each limit the
    /// newest report is kept, and of two of one time the one taken last; a
    /// limit the record does not report keeps its earlier report. A record
    /// that reports one limit more than once reports its higher share, with
    /// the length, reset and reason either report gives, under the scope of
    /// the first.
    pub fn observe(&mut self, at_ms: u64, windows: impl IntoIterator<Item = UsageWindow>) {
        self.take(at_ms, windows, None);
    }

    /// [`Self::observe`] for a record that says `record` of itself.
    pub fn observe_record(
        &mut self,
        record: &'static Record,
        at_ms: u64,
        windows: impl IntoIterator<Item = UsageWindow>,
    ) {
        self.take(at_ms, windows, Some(record));
    }

    fn take(
        &mut self,
        at_ms: u64,
        windows: impl IntoIterator<Item = UsageWindow>,
        record: Option<&'static Record>,
    ) {
        let mut reports: Vec<UsageWindow> = Vec::new();
        for window in windows {
            let window = UsageWindow {
                observed_at_ms: at_ms,
                ..window
            };
            match reports.iter_mut().find(|known| known.same_limit(&window)) {
                // Fields or buckets of one record that report one limit: the
                // higher share binds.
                Some(known) => {
                    let scope = known.scope.clone();
                    let (high, low) = if window.used_percent > known.used_percent {
                        (window, known.clone())
                    } else {
                        (known.clone(), window)
                    };
                    *known = UsageWindow {
                        scope,
                        window_minutes: high.window_minutes.or(low.window_minutes),
                        resets_at_ms: high.resets_at_ms.or(low.resets_at_ms),
                        limited: high.limited.or(low.limited),
                        ..high
                    };
                }
                None => reports.push(window),
            }
        }
        for window in reports {
            match self
                .reports
                .iter_mut()
                .find(|(known, _)| known.same_limit(&window))
            {
                Some(known) if known.0.observed_at_ms <= at_ms => {
                    // A status line can give a newer share without saying
                    // whether the limit is reached or when it resets.
                    // A falling share starts a new window even before the
                    // previous one was due to end.
                    let earlier = &known.0;
                    let same_window =
                        window.used_percent >= earlier.used_percent && earlier.current(at_ms);
                    let window = if same_window {
                        UsageWindow {
                            limited: window.limited.or_else(|| earlier.limited.clone()),
                            resets_at_ms: window.resets_at_ms.or(earlier.resets_at_ms),
                            ..window
                        }
                    } else {
                        window
                    };
                    *known = (window, record);
                }
                Some(_) => {}
                None => {
                    let place = match window.scope {
                        None => self
                            .reports
                            .iter()
                            .filter(|(w, _)| w.scope.is_none())
                            .count(),
                        Some(_) => self.reports.len(),
                    };
                    self.reports.insert(place, (window, record));
                    self.reports.truncate(WINDOWS_MAX);
                }
            }
        }
    }

    /// The newest report of each limit, as [`Self::resolve`] lists them.
    pub fn windows(&self) -> impl Iterator<Item = &UsageWindow> {
        self.reports.iter().map(|(window, _)| window)
    }

    /// Whether any limit is reported.
    pub fn has_windows(&self) -> bool {
        !self.reports.is_empty()
    }

    /// The row shown at `at_ms`, with the windows kept. Without a reason of
    /// its own, the account is limited by an account-wide window that has
    /// not ended. The row's `observed_at_ms` is the oldest account-wide
    /// window's, when it has one, and that window's [`Record`], where it has
    /// one, says the row's source and note, but for the note of a row whose
    /// sign-in is unusable; without such a window the time, source and note
    /// are the reading's own.
    ///
    /// The row is live exactly when it has a [`Live`] form and the time it
    /// shows is under [`LIVE_FOR`] before `at_ms`, not after it: then it
    /// says what that form, or that record while it is live, says, and
    /// neither an error nor an unusable sign-in.
    pub fn resolve(&self, at_ms: u64) -> AccountUsage {
        let mut row = self.row.clone();
        let own = || self.reports.iter().filter(|(w, _)| w.scope.is_none());
        if row.status.limited.is_none() || row.status.limit_from_window {
            row.status.limited =
                own().find_map(|(w, _)| w.limited.clone().filter(|_| w.current(at_ms)));
            row.status.limit_from_window = row.status.limited.is_some();
        }
        let oldest = own().min_by_key(|(w, _)| w.observed_at_ms);
        let record = oldest.and_then(|(_, record)| *record);
        if let Some((window, _)) = oldest {
            row.observed_at_ms = Some(window.observed_at_ms);
        }
        if let Some(record) = record {
            row.source = record.source.into();
            // Why the home's sign-in is unusable says why the reading is not
            // refreshed.
            if row.status.unusable.is_none() {
                row.note = record.note.map(Into::into);
            }
        }
        row.windows = self.reports.iter().map(|(w, _)| w.clone()).collect();
        let fresh = |at: u64| {
            at_ms
                .checked_sub(at)
                .is_some_and(|age| u128::from(age) < LIVE_FOR.as_millis())
        };
        let live = self
            .live
            .as_ref()
            .filter(|_| row.observed_at_ms.is_some_and(fresh));
        row.status.live = live.is_some();
        if let Some(live) = live {
            match record {
                Some(record) => {
                    row.source = record.live_source.into();
                    row.note = record.live_note.map(Into::into);
                }
                None => {
                    row.source.clone_from(&live.source);
                    row.note.clone_from(&live.note);
                }
            }
            row.status.error = None;
            row.status.unusable = None;
        }
        row
    }
}

/// Whether a pass may start the live usage queries that are due. `Cached`
/// starts none; a query already running still delivers its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageMode {
    Cached,
    Live,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccountUsage {
    pub provider: Provider,
    /// The home this reading belongs to.
    pub home_id: String,
    /// Display label of the home. Not an identity.
    pub profile: String,
    /// The `home_id` of the first listed home of the same provider that is
    /// signed in to the same account, where another home is. `None` when
    /// the home is alone or its account is not known.
    pub same_account: Option<String>,
    pub plan: Option<String>,
    /// Account-wide windows first, then scoped ones in the order the
    /// provider lists them. Empty without a reading.
    pub windows: Vec<UsageWindow>,
    #[serde(with = "crate::wire::safe_opt")]
    pub observed_at_ms: Option<u64>,
    pub source: String,
    pub note: Option<String>,
    pub status: AccountStatus,
    /// The usage resets the account holds, a fact of its own with its own
    /// time. `None` where they are not asked: for every provider but Claude,
    /// and for Claude without live usage or with them switched off.
    pub reset_credits: Option<ResetCredits>,
    /// What the home's agents wrote in the last hour, since this account is
    /// signed in to it. `None` where that is not counted, or which account is
    /// signed in is not known.
    pub output: Option<AccountOutput>,
    /// The generation of the home's sign-in this was read for. `None` when
    /// it belongs to no known sign-in. Internal: never part of the JSON output.
    #[serde(skip)]
    pub sign_in: Option<crate::sign_in::Generation>,
}

/// What the agents of one home wrote on the account signed in to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccountOutput {
    #[serde(with = "crate::wire::safe")]
    pub output_last_hour: u64,
    /// Since when the first of it is counted, which can be before that hour.
    #[serde(with = "crate::wire::safe")]
    pub output_counted_since_ms: u64,
    /// The sessions that wrote it, the one that wrote the most first.
    pub sessions: Vec<SessionOutput>,
}

impl AccountOutput {
    /// Of what sessions `wrote`, by row, counted since `since_ms`.
    pub(crate) fn new<'a>(wrote: impl IntoIterator<Item = (&'a str, u64)>, since_ms: u64) -> Self {
        let mut rows = std::collections::HashMap::<&str, u64>::new();
        for (id, tokens) in wrote.into_iter().filter(|(_, tokens)| *tokens > 0) {
            let sum = rows.entry(id).or_default();
            *sum = sum.saturating_add(tokens);
        }
        let output_last_hour = rows
            .values()
            .fold(0, |sum: u64, one| sum.saturating_add(*one));
        let mut sessions: Vec<_> = rows
            .into_iter()
            .map(|(id, tokens)| SessionOutput {
                row_id: id.to_owned(),
                output_last_hour: tokens,
            })
            .collect();
        sessions.sort_by(|a, b| {
            let most = b.output_last_hour.cmp(&a.output_last_hour);
            most.then_with(|| a.row_id.cmp(&b.row_id))
        });
        Self {
            output_last_hour,
            output_counted_since_ms: since_ms,
            sessions,
        }
    }
}

/// What a session and its subagents wrote on an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionOutput {
    /// Its row, or that of an ended session.
    pub row_id: String,
    #[serde(with = "crate::wire::safe")]
    pub output_last_hour: u64,
}

/// What is known of the usage resets a Claude account holds, as TTAM asks
/// Claude's usage service for them beside the account's usage. Neither
/// reading makes the other look newer or older, and a failure of this one
/// hides nothing of the usage.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ResetCredits {
    /// The latest reading for the account signed in, kept with its own time
    /// after a read that failed or found the sign-in unusable. `None` before
    /// the first one, which is not zero resets.
    pub reading: Option<Resets>,
    /// Why the latest read failed.
    pub error: Option<String>,
    /// Why the latest read asked nothing, such as a sign-in that has expired
    /// or that names no account. Not an error.
    pub unavailable: Option<String>,
}

/// One reading of an account's usage resets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Resets {
    /// The resets that can be used.
    #[serde(with = "crate::wire::safe")]
    pub available: u64,
    /// When the first of them stops being usable. `None` when none is held
    /// or none of them ends.
    #[serde(with = "crate::wire::safe_opt")]
    pub next_expires_at_ms: Option<u64>,
    #[serde(with = "crate::wire::safe")]
    pub observed_at_ms: u64,
}

impl Resets {
    /// The resets still known to be usable at `at_ms`: once the next one has
    /// expired, the count read before can be too high.
    pub fn at(&self, at_ms: u64) -> Option<u64> {
        self.next_expires_at_ms
            .is_none_or(|end| end > at_ms)
            .then_some(self.available)
    }
}

#[cfg(test)]
impl AccountUsage {
    /// The account-wide window of a kind.
    pub(crate) fn own(&self, kind: WindowKind) -> Option<&UsageWindow> {
        self.windows
            .iter()
            .find(|w| w.scope.is_none() && w.kind == kind)
    }

    /// The windows that have a scope, in order.
    pub(crate) fn scoped(&self) -> Vec<&UsageWindow> {
        self.windows.iter().filter(|w| w.scope.is_some()).collect()
    }

    /// The shares a view shows at `at_ms`: none without a reading's time,
    /// else one per window still running, as scope, kind, length in minutes
    /// and share used, in order.
    pub(crate) fn shares(&self, at_ms: u64) -> Vec<(Option<&str>, WindowKind, Option<u64>, f64)> {
        if self.observed_at_ms.is_none() {
            return Vec::new();
        }
        self.windows
            .iter()
            .filter(|w| w.current(at_ms))
            .map(|w| (w.scope.as_deref(), w.kind, w.window_minutes, w.used_percent))
            .collect()
    }
}

/// The reading that shows `row`: its windows as one record per time they
/// were observed at. A Claude row has no live form.
#[cfg(test)]
impl From<AccountUsage> for AccountReading {
    fn from(mut row: AccountUsage) -> Self {
        let windows = std::mem::take(&mut row.windows);
        let mut times: Vec<u64> = windows.iter().map(|w| w.observed_at_ms).collect();
        times.sort_unstable();
        times.dedup();
        let mut reading = Self::new(row);
        for at in times {
            let observed = windows.iter().filter(|w| w.observed_at_ms == at).cloned();
            reading.observe(at, observed);
        }
        reading
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AccountStatus {
    pub live: bool,
    pub refreshing: bool,
    pub limited: Option<String>,
    /// Whether `limited` repeats a window's reason. The provider can give
    /// the same words for an independent restriction on the account.
    pub limit_from_window: bool,
    pub credits: Option<Credits>,
    pub error: Option<String>,
    /// While a refusal of the provider's service holds the home, the
    /// earliest moment TTAM may ask it again. Fixed when the refusal is
    /// taken.
    #[serde(with = "crate::wire::safe_opt")]
    pub retry_at_ms: Option<u64>,
    /// Why no plan usage is read for the account, as the latest live answer
    /// said, for example an API key sign-in or a saved sign-in that names no
    /// account, or as the home's own settings say. Not an error.
    pub unavailable: Option<String>,
    pub extra_usage: Option<String>,
    /// Why the home's saved sign-in is not used: the latest live query found
    /// it so and asked nothing, or the home's own settings say so, which
    /// needs no query. `note` says so in words with an earlier reading, and
    /// `unavailable` without one.
    #[serde(rename = "unusable_sign_in")]
    pub unusable: Option<Unusable>,
}

/// Why a home's saved sign-in is not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Unusable {
    /// Its token has expired. Any launch of the provider's own tool renews it.
    #[serde(rename = "expired")]
    Expired,
    /// It names no account, so whose usage its token would read is unknown.
    #[serde(rename = "names_no_account")]
    Unnamed,
    /// It may be kept where TTAM does not read it, such as the macOS
    /// keychain, or a setting or second login picks one TTAM does not read.
    /// Whether one is saved is unknown. Nothing failed.
    #[serde(rename = "not_read_here")]
    NotReadHere,
    /// The home's own settings may have its sessions sign in with something
    /// else, whatever is saved: nothing is shown or asked for it.
    #[serde(rename = "overridden_by_settings")]
    Overridden,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Credits {
    pub has_credits: bool,
    pub unlimited: bool,
    pub balance: Option<String>,
}

/// A provider home, configured or found: where one provider's sessions and
/// account are stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home {
    pub label: String,
    pub path: PathBuf,
    pub origin: Origin,
}

/// How a home came to be listed, which decides how long it stays listed.
/// In order of how long they stay: one home made of two keeps the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Origin {
    /// Configured, the default home, or the one TTAM's own environment
    /// selects: named by the user, so listed also while its directory is
    /// missing.
    Named,
    /// A sibling directory found at start in the user home: listed while
    /// its directory exists.
    Sibling,
    /// Found from the environment of a running provider process: listed
    /// until its directory is gone, or a complete scan finds no process
    /// using it (see [`crate::homes::in_use`]), also while its directory
    /// cannot be looked at.
    Process,
}

impl Home {
    /// The stable home ID. It depends on the provider and path, never on
    /// the label.
    pub fn id(&self, provider: Provider) -> String {
        crate::wire::home_id(provider, &self.path)
    }
}

/// A home as the JSON output lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HomeInfo {
    pub id: String,
    pub provider: Provider,
    /// Display label. Not an identity.
    pub label: String,
    /// Absolute local path, for mapping a home to the consumer's own
    /// configuration.
    pub path: String,
    /// What the pass saw of the home directory: `None` when it could not be
    /// looked at.
    pub present: Option<bool>,
}

impl HomeInfo {
    pub fn of(provider: Provider, home: &Home, presence: crate::homes::Presence) -> Self {
        Self {
            id: home.id(provider),
            provider,
            label: home.label.clone(),
            path: crate::wire::display_path(&home.path),
            present: presence.known(),
        }
    }
}

#[derive(Debug, Default)]
pub struct ProviderResult {
    pub agents: Vec<Agent>,
    pub diagnostics: Vec<Diagnostic>,
    /// Per-candidate decisions for `ttam explain`. Never part of a snapshot.
    pub verdicts: Vec<Verdict>,
    /// Row IDs that name a parent the provider could not resolve to a
    /// collected row. The collector adds them to
    /// `Snapshot::unobserved_parents`.
    pub unobserved_parents: Vec<String>,
    /// Row IDs whose parent status could not be read this cycle. The
    /// collector adds them to `Snapshot::unchecked_parents`.
    pub unchecked_parents: Vec<String>,
    /// Processes whose sessions could not all be accounted for in this home.
    pub unchecked_owners: std::collections::HashSet<ProcessKey>,
    /// Previously observed rows whose identity could not be rechecked.
    /// Keep their history without publishing a current observation.
    pub unread_rows: std::collections::HashSet<String>,
    /// What is new in each row's `Usage::output_since_start`, by row ID, of
    /// the rows whose records this pass read to their end.
    pub(crate) output_written: std::collections::HashMap<String, crate::output::Written>,
    /// A bounded read ran out of its budget, or a pass could not read all
    /// it needed, so another cycle may show more.
    pub incomplete: bool,
}

/// The reason `explain` gives for a session with no prompt seen. It speaks
/// of the session only: its process may host a row as well.
pub const NO_PROMPT_SEEN: &str = "live session with no prompt seen: not an agent until one is";

/// Bound on per-provider explain decisions, so explain stays bounded too.
pub const MAX_VERDICTS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictStatus {
    Shown,
    Rejected,
    Unknown,
}

impl VerdictStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Shown => "SHOWN",
            Self::Rejected => "REJECTED",
            Self::Unknown => "UNKNOWN",
        }
    }
}

/// Why one detection candidate (process, registration, child, owner) was
/// shown, rejected or left unknown. Holds identities and reasons only, never
/// command lines or content.
#[derive(Debug, Clone, Serialize)]
pub struct Verdict {
    pub provider: Provider,
    /// The home whose collection produced this decision, if any.
    pub home_id: Option<String>,
    pub subject: String,
    pub status: VerdictStatus,
    pub reason: String,
    pub process: Option<ProcessKey>,
    pub session_id: Option<String>,
    pub row_id: Option<String>,
    pub details: Vec<String>,
}

impl Verdict {
    pub fn new(
        provider: Provider,
        subject: impl Into<String>,
        status: VerdictStatus,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            home_id: None,
            subject: subject.into(),
            status,
            reason: reason.into(),
            process: None,
            session_id: None,
            row_id: None,
            details: Vec::new(),
        }
    }
    pub fn process(mut self, key: ProcessKey) -> Self {
        self.process = Some(key);
        self
    }
    pub fn session(mut self, id: impl Into<String>) -> Self {
        self.session_id = Some(id.into());
        self
    }
    pub fn row(mut self, id: impl Into<String>) -> Self {
        self.row_id = Some(id.into());
        self
    }
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.details.push(detail.into());
        self
    }
}

impl ProviderResult {
    pub fn verdict(&mut self, verdict: Verdict) {
        if self.verdicts.len() < MAX_VERDICTS {
            self.verdicts.push(verdict);
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionOwner {
    pub session_id: String,
    pub owner: ProcessKey,
    pub evidence: String,
    pub rollout_path: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub struct OwnershipResult {
    pub owners: Vec<SessionOwner>,
    pub diagnostics: Vec<Diagnostic>,
    /// Candidates for which the scan may have missed a held file.
    pub unchecked_owners: std::collections::HashSet<ProcessKey>,
}

#[derive(Debug, Default)]
pub struct ProcessSnapshot {
    /// This monitor and its ancestors in the inventory used for this pass.
    pub lineage: Option<Vec<u32>>,
    /// The agent candidates.
    pub processes: Vec<ProcessInfo>,
    /// Provider processes that a usage query of a TTAM instance started.
    /// They are never agent candidates.
    pub usage_queries: Vec<ProcessInfo>,
    pub missed: Missed,
    pub diagnostics: Vec<Diagnostic>,
}

/// Processes a scan may have left out of its candidates, so that a process
/// absent from the scan is not shown to have exited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Missed {
    /// Those with these PIDs: their creation identity could not be read,
    /// another process took the PID over during the scan, or the inventory
    /// reached its limit before them.
    Pids(std::collections::BTreeSet<u32>),
    /// Any: the inventory could not be taken.
    All,
}

impl Default for Missed {
    fn default() -> Self {
        Self::Pids(Default::default())
    }
}

impl Missed {
    /// Whether the process with `pid` may be running though the scan does
    /// not list it.
    pub fn may_hide(&self, pid: u32) -> bool {
        match self {
            Self::Pids(pids) => pids.contains(&pid),
            Self::All => true,
        }
    }

    /// Whether the scan may have left out any process.
    pub fn any(&self) -> bool {
        match self {
            Self::Pids(pids) => !pids.is_empty(),
            Self::All => true,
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

#[cfg(test)]
mod tests {
    use super::*;

    const AT: u64 = 1_000_000_000;
    const HOUR: u64 = 3_600_000;

    fn window(scope: Option<&str>, kind: WindowKind, used: f64) -> UsageWindow {
        UsageWindow {
            scope: scope.map(Into::into),
            kind,
            label: None,
            used_percent: used,
            window_minutes: None,
            resets_at_ms: None,
            limited: None,
            observed_at_ms: 0,
            earlier: None,
        }
    }

    fn reset(window: UsageWindow, at: u64) -> UsageWindow {
        UsageWindow {
            resets_at_ms: Some(at),
            ..window
        }
    }

    fn row() -> AccountUsage {
        AccountUsage {
            provider: Provider::Claude,
            home_id: "claude-0000000000000001".into(),
            profile: "synthetic".into(),
            same_account: None,
            plan: None,
            windows: Vec::new(),
            observed_at_ms: Some(AT - HOUR),
            source: "synthetic".into(),
            note: None,
            status: AccountStatus::default(),
            reset_credits: None,
            output: None,
            sign_in: None,
        }
    }

    /// What a reading of `records`, taken in this order, shows at `at_ms`.
    fn shown(records: &[(u64, Vec<UsageWindow>)], at_ms: u64) -> AccountUsage {
        let mut reading = AccountReading::new(row());
        for (at, windows) in records {
            reading.observe(*at, windows.clone());
        }
        reading.resolve(at_ms)
    }

    fn used(row: &AccountUsage) -> Vec<(Option<&str>, WindowKind, f64, u64)> {
        let windows = row.windows.iter();
        windows
            .map(|w| (w.scope.as_deref(), w.kind, w.used_percent, w.observed_at_ms))
            .collect()
    }

    #[test]
    fn each_limit_shows_its_newest_report_whatever_order_it_was_read_in() {
        use WindowKind::*;
        // A usage answer, an older status line file with a higher share and
        // a newer one with a lower share, which reports no weekly window.
        let answer = (
            AT - HOUR,
            vec![
                reset(window(None, Session, 60.0), AT + HOUR),
                reset(window(None, Weekly, 40.0), AT + 24 * HOUR),
                window(Some("Opus"), Weekly, 5.0),
            ],
        );
        let older = (AT - 2 * HOUR, vec![window(None, Session, 95.0)]);
        let newer = (AT - 60_000, vec![window(None, Session, 22.0)]);
        let expected = [
            (None, Session, 22.0, AT - 60_000),
            (None, Weekly, 40.0, AT - HOUR),
            (Some("Opus"), Weekly, 5.0, AT - HOUR),
        ];
        for records in [
            [answer.clone(), older.clone(), newer.clone()],
            [newer.clone(), older.clone(), answer.clone()],
            [older, newer, answer],
        ] {
            let row = shown(&records, AT);
            assert_eq!(used(&row), expected);
            // The row has the time of its oldest account-wide window.
            assert_eq!(row.observed_at_ms, Some(AT - HOUR));
        }
        // Of two reports of one time, the one read last.
        let tie = |used| (AT, vec![window(None, Session, used)]);
        assert_eq!(
            shown(&[tie(70.0), tie(30.0)], AT).windows[0].used_percent,
            30.0
        );
        assert_eq!(
            shown(&[tie(30.0), tie(70.0)], AT).windows[0].used_percent,
            70.0
        );
    }

    #[test]
    fn a_scope_spelled_another_way_is_the_same_limit_and_a_scoped_one_stays_scoped() {
        use WindowKind::*;
        let row = shown(
            &[
                (AT - HOUR, vec![window(Some("Synthetic"), Weekly, 40.0)]),
                (AT - 60_000, vec![window(Some("synthetic"), Weekly, 10.0)]),
                (AT - 30_000, vec![window(None, Weekly, 80.0)]),
            ],
            AT,
        );
        assert_eq!(
            used(&row),
            [
                (None, Weekly, 80.0, AT - 30_000),
                (Some("synthetic"), Weekly, 10.0, AT - 60_000),
            ]
        );
    }

    #[test]
    fn a_reached_limit_holds_while_its_window_runs() {
        let reached = UsageWindow {
            limited: Some("synthetic_lock".into()),
            ..reset(window(None, WindowKind::Session, 100.0), AT + HOUR)
        };
        let records = [(AT - 60_000, vec![reached])];
        let running = shown(&records, AT);
        assert_eq!(running.status.limited.as_deref(), Some("synthetic_lock"));
        assert!(running.status.limit_from_window);
        assert_eq!(
            running.windows[0].limited.as_deref(),
            Some("synthetic_lock")
        );
        let ended = shown(&records, AT + HOUR);
        assert_eq!(ended.status.limited, None);
        assert!(!ended.status.limit_from_window);
        assert_eq!(ended.windows[0].used_percent, 100.0);
        // A newer report without a reason keeps the mark while its share is
        // no lower, and a lower share is a new window: the mark goes.
        let newer = |used| {
            let records = [
                records[0].clone(),
                (AT - 30_000, vec![window(None, WindowKind::Session, used)]),
            ];
            shown(&records, AT).status.limited
        };
        assert_eq!(newer(100.0).as_deref(), Some("synthetic_lock"));
        assert_eq!(newer(3.0), None);
    }

    #[test]
    fn a_newer_report_of_the_same_window_keeps_its_reason_and_reset() {
        use WindowKind::Session;
        let noon = AT + HOUR;
        let earlier = (
            AT - HOUR,
            vec![UsageWindow {
                limited: Some("synthetic_lock".into()),
                window_minutes: Some(300),
                ..reset(window(None, Session, 100.0), noon)
            }],
        );
        let newer = |at, used| {
            let window = UsageWindow {
                window_minutes: Some(300),
                ..window(None, Session, used)
            };
            [earlier.clone(), (at, vec![window])]
        };
        // Reached with a reset at noon, then a report a minute before noon at
        // the same share that gives neither: reached until noon, not after.
        let same = newer(noon - 60_000, 100.0);
        assert_eq!(
            shown(&same, noon - 1).status.limited.as_deref(),
            Some("synthetic_lock")
        );
        assert_eq!(shown(&same, noon).status.limited, None);
        assert_eq!(shown(&same, noon).windows[0].resets_at_ms, Some(noon));
        // A lower share is a new window: the newer report replaces it whole.
        let lower = shown(&newer(noon - 60_000, 3.0), noon - 1);
        assert_eq!(lower.status.limited, None);
        assert_eq!(lower.windows[0].resets_at_ms, None);
        // A report read after the reset has passed is a new window, also at
        // a higher share.
        let earlier = (
            AT - HOUR,
            vec![UsageWindow {
                limited: Some("synthetic_lock".into()),
                ..reset(window(None, Session, 40.0), noon)
            }],
        );
        let after = [earlier, (noon + 60_000, vec![window(None, Session, 60.0)])];
        let row = shown(&after, noon + 120_000);
        assert_eq!(row.status.limited, None);
        assert_eq!(row.windows[0].limited, None);
        assert_eq!(row.windows[0].resets_at_ms, None);
        assert_eq!(row.windows[0].used_percent, 60.0);
    }

    #[test]
    fn a_newer_share_cannot_inherit_a_lock_after_the_full_window_length() {
        let five = |used| UsageWindow {
            window_minutes: Some(300),
            ..window(None, WindowKind::Session, used)
        };
        let mut locked = five(40.0);
        locked.limited = Some("synthetic_lock".into());
        let end = AT + 5 * HOUR;
        for at in [end - 1, end, end + HOUR] {
            let reports = [(AT, vec![locked.clone()]), (at, vec![five(60.0)])];
            let row = shown(&reports, at);
            assert_eq!(row.windows[0].used_percent, 60.0);
            assert_eq!(row.windows[0].limited.is_some(), at < end, "{at}");
            assert_eq!(row.status.limited.is_some(), at < end, "{at}");
            assert_eq!(row.status.limit_from_window, at < end, "{at}");
        }
    }

    #[test]
    fn a_record_that_repeats_a_limit_reports_one_window_with_the_higher_share() {
        let first = window(Some("Synthetic"), WindowKind::Weekly, 31.0);
        let repeat = UsageWindow {
            limited: Some("weekly_limit".into()),
            window_minutes: Some(10_080),
            ..reset(
                window(Some("synthetic"), WindowKind::Weekly, 30.0),
                AT + HOUR,
            )
        };
        let row = shown(&[(AT, vec![first, repeat])], AT);
        assert_eq!(row.windows.len(), 1);
        let window = &row.windows[0];
        assert_eq!(window.scope.as_deref(), Some("Synthetic"));
        assert_eq!(window.used_percent, 31.0);
        assert_eq!(window.resets_at_ms, Some(AT + HOUR));
        assert_eq!(window.window_minutes, Some(10_080));
        assert_eq!(window.limited.as_deref(), Some("weekly_limit"));
    }

    #[test]
    fn account_wide_limits_come_first_and_the_limits_are_capped() {
        let scoped = (0..WINDOWS_MAX).map(|n| {
            let scope = format!("model {n}");
            window(Some(&scope), WindowKind::Weekly, 1.0)
        });
        let row = shown(
            &[
                (AT - 1000, scoped.collect()),
                (AT, vec![window(None, WindowKind::Session, 3.0)]),
            ],
            AT,
        );
        assert_eq!(row.windows.len(), WINDOWS_MAX);
        assert_eq!(row.windows[0].scope, None);
        assert_eq!(row.windows[1].scope.as_deref(), Some("model 0"));
    }
}
