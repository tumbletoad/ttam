//! Provider homes and what each reader found or ruled out.

use super::{Agent, Diagnostic, ProcessKey, Provider};
use serde::Serialize;
use std::path::PathBuf;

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

    /// The source of a note on this home, such as `codex:spare`: two providers
    /// may list homes of one label.
    pub(crate) fn source(&self, provider: Provider) -> String {
        format!("{}:{}", provider.id(), self.label)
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
