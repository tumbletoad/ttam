//! A session, what it has done and what it needs now.

use super::{ProcessKey, Provider};
use serde::Serialize;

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
