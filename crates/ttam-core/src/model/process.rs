//! The processes the system found, their readings and which sessions they own.

use super::{Diagnostic, Provider};
use serde::Serialize;
use std::path::PathBuf;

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
    /// Known rates since the latest gap, oldest first.
    pub cpu_history: Vec<f32>,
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
