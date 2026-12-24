//! Ending a process, with the last checks that it is the one meant and may be
//! ended.

#[cfg(target_os = "linux")]
use super::linux;
#[cfg(target_os = "macos")]
use super::macos;
#[cfg(windows)]
use super::windows;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::{classify::mode_from_arguments, unix_backend};
use super::{creation_token, inventory, kept_arguments, owner_process};
use crate::model::{ProcessInfo, ProcessKey, ProcessRole, Provider};
use std::path::PathBuf;

/// How to end a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// SIGTERM on Unix: the agent can save its state and exit.
    Graceful,
    /// SIGKILL on Unix. Windows has only this.
    Forced,
}

/// Whether this platform can ask a process to stop gracefully. Windows can
/// only force a process to end.
pub const GRACEFUL_STOP: bool = cfg!(unix);

/// What ending a process did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Termination {
    /// The process ended.
    Ended,
    /// The stop was delivered, and the process had not ended when the wait
    /// ran out.
    Sent,
    /// The PID belongs to a process with another creation token. Nothing was
    /// sent.
    IdentityChanged,
    /// The process had already ended. Nothing was sent.
    AlreadyGone,
    /// The operating system denied access. Nothing was sent.
    AccessDenied,
    /// A PID that is never signalled: 0, 1, out of range, this monitor or
    /// one of its ancestors. The text says which.
    Refused(&'static str),
    /// Not supported on this operating system.
    Unsupported,
    /// Another operating system error.
    Failed(String),
}

/// The outcome of ending a process and how it was addressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminateReport {
    pub outcome: Termination,
    /// How the identity check and the action were tied together: a process
    /// handle or a pidfd.
    pub method: &'static str,
}

/// This monitor's PID followed by its ancestors, nearest first. `None` when
/// the process tree cannot be read. Windows reports a parent PID even after
/// the parent exited, so a stale entry can name an unrelated process. That
/// only makes the refusal wider.
pub fn monitor_lineage() -> Option<Vec<u32>> {
    crate::watch::reading(crate::watch::Subject::Processes, lineage_now)
}

fn lineage_now() -> Option<Vec<u32>> {
    let inventory = inventory();
    lineage_in(std::process::id(), |pid| {
        inventory.get(&pid).map(|listed| listed.parent)
    })
}

/// The lineage of `own` in an inventory in which `listed` gives a listed
/// process's parent, if it names one, and `None` for a PID it does not
/// list. An inventory without `own` could not be read.
fn lineage_in(own: u32, listed: impl Fn(u32) -> Option<Option<u32>>) -> Option<Vec<u32>> {
    listed(own)?;
    let mut lineage = vec![own];
    let mut current = own;
    while lineage.len() < 64 {
        let Some(parent) = listed(current).flatten() else {
            break;
        };
        if lineage.contains(&parent) {
            break;
        }
        lineage.push(parent);
        current = parent;
    }
    Some(lineage)
}

/// Why a PID is never signalled, before any identity check.
fn protected(pid: u32, lineage: Option<&[u32]>) -> Option<&'static str> {
    match pid {
        0 => Some("PID 0, which is never a process to end"),
        1 => Some("PID 1, the system's first process"),
        _ if pid > i32::MAX as u32 => Some("outside the range of valid PIDs"),
        _ if pid == std::process::id() => Some("this monitor's own process"),
        _ => match lineage {
            None => Some("not checked: this monitor's ancestors could not be read"),
            Some(lineage) if lineage.contains(&pid) => Some("an ancestor of this monitor"),
            Some(_) => None,
        },
    }
}

/// `Some` when the PID no longer holds the expected process.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn identity_mismatch(key: ProcessKey) -> Option<Termination> {
    match creation_token(key.pid) {
        Ok(Some(token)) if token == key.started => None,
        Ok(Some(_)) => Some(Termination::IdentityChanged),
        // Gone, or a zombie that has already exited.
        Ok(None) => Some(Termination::AlreadyGone),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            Some(Termination::AccessDenied)
        }
        Err(error) => Some(Termination::Failed(os_error_text(&error))),
    }
}

/// An OS error without paths or arguments.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn os_error_text(error: &std::io::Error) -> String {
    error
        .raw_os_error()
        .map(|code| format!("OS error {code}"))
        .unwrap_or_else(|| format!("{:?}", error.kind()))
}

/// Whether this system can end a process at all. Where it cannot, ending
/// is refused before a confirmation is asked.
pub fn ending_supported() -> bool {
    #[cfg(any(target_os = "linux", windows))]
    {
        true
    }
    #[cfg(target_os = "macos")]
    {
        macos::ending_supported()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        false
    }
}

#[cfg(target_os = "linux")]
pub use linux::Armed;
#[cfg(target_os = "macos")]
pub use macos::Armed;

#[cfg(windows)]
pub use windows::Armed;

/// A process checked to be the one a [`ProcessKey`] names, ready to be
/// ended: none can be on this system.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub enum Armed {}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
impl Armed {
    pub fn end(self, _: Stop, _: std::time::Duration) -> TerminateReport {
        match self {}
    }
}

/// Every check before ending one process, identified by PID and native
/// creation token, which is read again here; [`Armed::end`] then acts.
///
/// On Windows the process handle is opened first and the creation time is
/// read from that handle, which is then terminated, so PID reuse cannot
/// redirect the action. On Linux a pidfd is opened first, the start time is
/// checked after it, and the signal goes through the pidfd. Without pidfd
/// support, or when `/proc` belongs to another PID namespace, nothing can be
/// sent. On macOS the process's audit token is read first and the signal
/// goes by that token, which the kernel refuses once the PID holds another
/// process or the process has run another program.
pub fn arm(key: ProcessKey) -> Result<Armed, TerminateReport> {
    if let Some(reason) = protected(key.pid, monitor_lineage().as_deref()) {
        return Err(TerminateReport {
            outcome: Termination::Refused(reason),
            method: "none",
        });
    }
    crate::watch::reading(crate::watch::Subject::Process(key.pid), || {
        #[cfg(target_os = "linux")]
        {
            linux::arm(key, true)
        }
        #[cfg(target_os = "macos")]
        {
            macos::arm(key)
        }
        #[cfg(windows)]
        {
            windows::arm(key)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            Err(TerminateReport {
                outcome: Termination::Unsupported,
                method: "none",
            })
        }
    })
}

/// Why kill must not end `key` as `provider`'s CLI after all, by its
/// executable and arguments read again now, after [`arm`]. On macOS a
/// program the process starts after this read makes its audit token stale,
/// so the signal reaches no program that was not read. A read that does not
/// find the process `key` names refuses too: on Linux a pidfd still
/// reaches a process that `/proc` no longer shows, as after an exec that
/// changed its credentials.
pub fn refusal_by_arguments_now(key: ProcessKey, provider: Provider) -> Option<&'static str> {
    let read_again = match provider {
        Provider::Antigravity | Provider::Codex => true,
        // An exec keeps the creation time, so a Claude process may run
        // another program now. Windows has no exec.
        Provider::Claude => cfg!(unix),
        Provider::Cursor | Provider::Grok => false,
    };
    if !read_again {
        return None;
    }
    match crate::watch::reading(crate::watch::Subject::Process(key.pid), || process_now(key)) {
        Ok(None) => Some(
            "not confirmed as the process that was checked when its executable and arguments were read again",
        ),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Ok(Some(process)) if provider != Provider::Claude && !mode_from_arguments(&process) => {
            Some("not the agent's own CLI, as its executable read again shows")
        }
        Ok(Some(process)) => match owner_process(&process).role {
            ProcessRole::Cli(cli) if cli == provider => None,
            ProcessRole::Unknown => Some(
                "a process whose arguments, read again, do not establish whether it is the agent's own CLI or a server",
            ),
            _ => Some("not the agent's own CLI, as its arguments read again show"),
        },
        Err(_) => Some(
            "a process whose arguments could not be read again, so whether it is the agent's own CLI or a server is not known",
        ),
    }
}

/// The process `key` with its executable and arguments as they are now,
/// `None` when the PID holds another process or none.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn process_now(key: ProcessKey) -> std::io::Result<Option<ProcessInfo>> {
    if creation_token(key.pid)? != Some(key.started) {
        return Ok(None);
    }
    let executable = unix_backend::executable(key.pid)?;
    let args = unix_backend::arguments(key.pid)?;
    if creation_token(key.pid)? != Some(key.started) {
        return Ok(None);
    }
    Ok(Some(read_again(key, executable, &args)))
}

/// The process `key` with its executable and arguments as they are now,
/// read through one handle with its creation time, `None` when the PID
/// holds another process or none.
#[cfg(windows)]
fn process_now(key: ProcessKey) -> std::io::Result<Option<ProcessInfo>> {
    match windows::program(key.pid) {
        Ok((created, _, _)) if created != key.started => Ok(None),
        Ok((_, executable, args)) => Ok(Some(read_again(key, executable, &args))),
        Err(error) if creation_token(key.pid)? == Some(key.started) => Err(error),
        Err(_) => Ok(None),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn process_now(_: ProcessKey) -> std::io::Result<Option<ProcessInfo>> {
    Ok(None)
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn read_again(key: ProcessKey, executable: PathBuf, args: &[std::ffi::OsString]) -> ProcessInfo {
    ProcessInfo {
        key,
        parent_pid: None,
        launcher: None,
        executable,
        args: kept_arguments(args.iter().map(|arg| arg.as_os_str())),
        cwd: None,
        started_at_ms: 0,
        start_uncertainty_ms: 0,
        cpu_percent: None,
        rss_bytes: 0,
        suspended: false,
        provider_home: None,
    }
}

#[cfg(test)]
mod tests;
