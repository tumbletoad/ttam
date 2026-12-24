//! Passive process inventory and exact native session ownership.
//!
//! Process names classify candidates only. A provider session still needs native
//! ownership evidence. Command lines remain internal and never enter diagnostics.

use crate::model::{
    Diagnostic, Home, Missed, OwnershipResult, ProcessInfo, ProcessKey, ProcessSnapshot, Provider,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
#[cfg(not(windows))]
use sysinfo::{ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};

mod classify;
mod ending;
mod held;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod open_files;
#[cfg(windows)]
mod windows;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use classify::mode_from_arguments;
pub(crate) use classify::{CodexMode, codex_mode, runtime_script};
pub use classify::{
    classified, is_t3_code, owner_process, process_label, provider_for_process, rejected_candidate,
};
use classify::{plausible_provider_name, t3_code_name};
pub use ending::{
    Armed, GRACEFUL_STOP, Stop, TerminateReport, Termination, arm, ending_supported,
    monitor_lineage, refusal_by_arguments_now,
};
pub use held::{FileOwners, Holders, Rotation};
/// The backend whose reads take the same form on Linux and macOS.
#[cfg(target_os = "linux")]
use linux as unix_backend;
#[cfg(target_os = "macos")]
use macos as unix_backend;
#[cfg(target_os = "macos")]
pub use macos::holds_client_end;

const MAX_PROCESSES: usize = 16_384;
pub const MAX_ARGUMENTS: usize = 128;
const MAX_ARGUMENT_CHARS: usize = 8_192;
const MAX_NAME_CHARS: usize = 128;
/// Windows FILETIME units (100 ns) between 1601-01-01 and the Unix epoch.
pub const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;
/// When the native creation instant cannot be derived, sysinfo's start time
/// is whole seconds of a boot time that is itself whole seconds on Linux.
const FALLBACK_START_UNCERTAINTY_MS: u64 = 3_000;
/// The variable a TTAM instance sets in the environment of the provider
/// process its usage query starts, which that process's own children
/// inherit. Claude Code registers even a `--print` process as a session, so
/// only this tells the query from an agent session, in every TTAM instance.
pub const USAGE_QUERY_VARIABLE: &str = "TTAM_USAGE_QUERY";
/// The value of [`USAGE_QUERY_VARIABLE`] that marks such a process.
pub const USAGE_QUERY_MARK: &str = "1";

/// The Unix-ms interval `(earliest, latest)` that contains a Windows process
/// creation FILETIME (100 ns resolution).
pub fn filetime_window_ms(filetime: u64) -> Option<(u64, u64)> {
    let since = filetime.checked_sub(FILETIME_UNIX_EPOCH)?;
    Some((since / 10_000, since.div_ceil(10_000)))
}

/// The Unix-ms interval `(earliest, latest)` that contains a Linux process
/// start: `/proc/stat` `btime` is the boot instant rounded down to a whole
/// second, and start ticks are rounded down to one clock tick.
pub fn start_ticks_window_ms(ticks: u64, boot_s: u64, hz: u64) -> Option<(u64, u64)> {
    if hz == 0 {
        return None;
    }
    let earliest = boot_s
        .checked_mul(1_000)?
        .checked_add(ticks.checked_mul(1_000)? / hz)?;
    let latest = boot_s
        .checked_add(1)?
        .checked_mul(1_000)?
        .checked_add(ticks.checked_add(1)?.checked_mul(1_000)?.div_ceil(hz))?;
    Some((earliest, latest))
}

/// The Unix-ms interval `(earliest, latest)` that contains a macOS process
/// start, which the kernel keeps in microseconds since the epoch.
pub fn microseconds_window_ms(microseconds: u64) -> (u64, u64) {
    (microseconds / 1_000, microseconds.div_ceil(1_000))
}

/// Earliest creation instant and its uncertainty from the native token, or
/// sysinfo's whole-second start time with a conservative uncertainty.
fn creation_window(token: u64, boot: Option<(u64, u64)>, sysinfo_s: u64) -> (u64, u64) {
    #[cfg(windows)]
    let window = {
        let _ = boot;
        filetime_window_ms(token)
    };
    #[cfg(target_os = "macos")]
    let window = {
        let _ = boot;
        Some(microseconds_window_ms(token)).filter(|(earliest, _)| *earliest > 0)
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let window = boot.and_then(|(boot_s, hz)| start_ticks_window_ms(token, boot_s, hz));
    match window {
        Some((earliest, latest)) => (earliest, latest - earliest),
        None if sysinfo_s == 0 => (0, 0),
        None => (
            sysinfo_s.saturating_mul(1_000),
            FALLBACK_START_UNCERTAINTY_MS,
        ),
    }
}

/// A process's user plus system CPU time, and when it was read.
#[derive(Debug, Clone, Copy, PartialEq)]
struct CpuReading {
    cpu_ms: u64,
    at: Instant,
}

/// The shortest wall time a CPU rate is measured over. The counters tick in
/// steps of 10 to 16 ms, too coarse for a shorter average.
const MIN_CPU_INTERVAL: Duration = Duration::from_millis(200);

/// The CPU use from the `kept` reading of a process to the one taken `now`,
/// in percent of one core, and the reading to keep for the next rate.
/// Unknown without both readings or over too short a wall time. A reading
/// that could not be taken starts the measurement again, so no rate covers
/// a time in which the process was not read. One process's CPU time never
/// goes back, so a lower counter is a bad read.
fn cpu_rate(
    kept: Option<CpuReading>,
    now: Option<CpuReading>,
) -> (Option<f32>, Option<CpuReading>) {
    let (Some(kept), Some(now)) = (kept, now) else {
        return (None, now);
    };
    let wall = now.at.saturating_duration_since(kept.at);
    let Some(used) = now.cpu_ms.checked_sub(kept.cpu_ms) else {
        return (None, Some(kept));
    };
    if wall < MIN_CPU_INTERVAL {
        return (None, Some(kept));
    }
    let rate = used as f64 / (wall.as_secs_f64() * 1_000.0) * 100.0;
    (Some(rate as f32), Some(now))
}

/// Every process a scan starts from, by PID.
type Inventory = HashMap<u32, Listed>;

/// A process as the system lists it, before anything about it is verified.
#[derive(Debug)]
struct Listed {
    name: String,
    /// The PID of its parent, if it names one.
    parent: Option<u32>,
    /// Windows gives these with the list itself.
    #[cfg(windows)]
    created: u64,
    #[cfg(windows)]
    rss_bytes: u64,
}

/// The processes the system lists now. This process is always among them, so
/// a list without it could not be read.
#[cfg(windows)]
fn inventory() -> Inventory {
    windows::processes().unwrap_or_default()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn inventory() -> Inventory {
    let Ok(mut system) = System::new() else {
        return Inventory::new();
    };
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().without_tasks(),
    );
    let listed = |(pid, process): (&sysinfo::Pid, &sysinfo::Process)| {
        let listed = Listed {
            name: process.name().to_string_lossy().into_owned(),
            parent: process.parent().map(|parent| parent.as_u32()),
        };
        (pid.as_u32(), listed)
    };
    system.processes().iter().map(listed).collect()
}

pub struct Platform {
    /// The metrics of the candidates, which Windows gives with the list.
    #[cfg(not(windows))]
    system: Option<System>,
    /// The home of each provider process, once it resolved to a directory.
    homes: std::collections::HashMap<ProcessKey, Option<crate::model::ProcessHome>>,
    /// The provider processes whose environment carries
    /// [`USAGE_QUERY_VARIABLE`].
    usage_queries: std::collections::HashSet<ProcessKey>,
    /// The reading each process's next CPU rate is measured from, taken by
    /// the read that confirmed its identity at the end of a scan.
    cpu: HashMap<ProcessKey, CpuReading>,
}

impl Default for Platform {
    fn default() -> Self {
        Self::new()
    }
}

impl Platform {
    pub fn new() -> Self {
        Self {
            #[cfg(not(windows))]
            system: System::new().ok(),
            homes: std::collections::HashMap::new(),
            usage_queries: std::collections::HashSet::new(),
            cpu: HashMap::new(),
        }
    }

    /// Fill in the home of each provider process from its own environment
    /// and, for Antigravity, its arguments, once per process whose home was
    /// found to exist, and note each usage query of a TTAM instance. Only
    /// the variables that decide these are read; nothing else is kept.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn read_provider_homes(&mut self, processes: &mut [ProcessInfo]) {
        for process in processes.iter_mut() {
            let Some(provider) = provider_for_process(process) else {
                continue;
            };
            // Each process's environment read is an answer of the scan.
            crate::watch::progress();
            if self.usage_queries.contains(&process.key) {
                continue;
            }
            if let Some(home) = self.homes.get(&process.key) {
                process.provider_home = home.clone();
                continue;
            }
            // A home is final once it resolved to a directory. An
            // environment that could not be read, or a home that does not
            // resolve yet, is tried again at the next scan.
            let Some((home, usage_query)) = read_provider_home(provider, process) else {
                continue;
            };
            if usage_query {
                self.usage_queries.insert(process.key);
                continue;
            }
            if let Some(crate::model::ProcessHome::Resolved(path)) = &home
                && path.is_dir()
            {
                self.homes.insert(process.key, home.clone());
            }
            process.provider_home = home;
        }
    }

    pub fn scan(&mut self) -> ProcessSnapshot {
        crate::watch::reading(crate::watch::Subject::Processes, || {
            #[cfg(any(test, feature = "test-support"))]
            if test_support::NO_PROCESSES.get() {
                return ProcessSnapshot::default();
            }
            self.scan_now()
        })
    }

    fn scan_now(&mut self) -> ProcessSnapshot {
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let mut result = ProcessSnapshot::default();
            result.diagnostics.push(Diagnostic::warning(
                "platform",
                "Exact native process identity is unsupported on this operating system.",
            ));
            result.missed = Missed::All;
            result
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        self.scan_listed(&inventory())
    }

    /// The metrics inventory with the processes of `keys` read again. It
    /// reads candidates only, and native reads bracket it for every emitted
    /// PID.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn refreshed(
        &mut self,
        keys: &[ProcessKey],
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Option<&System> {
        let Some(system) = self.system.as_mut() else {
            diagnostics.push(Diagnostic::warning(
                "processes",
                "The operating system process inventory could not be initialized.",
            ));
            return None;
        };
        let found = keys.iter().map(|key| sysinfo::Pid::from_u32(key.pid));
        // Include previously tracked PIDs so sysinfo removes dead entries.
        // Refreshing just the newly discovered subset would otherwise leave
        // a historical process cache growing for the lifetime of the TUI.
        let mut pids: Vec<_> = system.processes().keys().copied().collect();
        pids.extend(found.clone());
        pids.sort_unstable();
        pids.dedup();
        if pids.len() > MAX_PROCESSES {
            let Ok(fresh) = System::new() else {
                diagnostics.push(Diagnostic::warning(
                    "processes",
                    "Provider process inventory could not be reset.",
                ));
                return None;
            };
            *system = fresh;
            pids = found.collect();
            diagnostics.push(Diagnostic::info(
                "processes",
                "Provider process cache reached its safety limit and was reset.",
            ));
        }
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&pids),
            true,
            ProcessRefreshKind::nothing()
                .without_tasks()
                .with_memory()
                .with_exe(UpdateKind::Always)
                .with_cmd(UpdateKind::Always)
                .with_cwd(UpdateKind::Always),
        );
        Some(system)
    }

    /// The snapshot of the inventory a scan took.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn scan_listed(&mut self, inventory: &Inventory) -> ProcessSnapshot {
        let mut result = ProcessSnapshot::default();
        if !inventory.contains_key(&std::process::id()) {
            result.diagnostics.push(Diagnostic::warning(
                "processes",
                "The operating system process inventory could not be read, so any process may be missing from this pass.",
            ));
            result.missed = Missed::All;
            return result;
        }
        {
            let shells = t3_code_shells(inventory);
            let mut pids: Vec<_> = inventory
                .iter()
                .filter(|(pid, Listed { name, .. })| {
                    plausible_provider_name(name) || t3_code_name(name) || shells.contains(pid)
                })
                .map(|(pid, _)| *pid)
                .collect();
            pids.sort_unstable();
            let mut missed = std::collections::BTreeSet::new();
            if pids.len() > MAX_PROCESSES {
                result.diagnostics.push(Diagnostic::warning(
                    "processes",
                    format!("Provider candidate inventory reached the {MAX_PROCESSES}-process safety limit."),
                ));
                missed.extend(pids.drain(MAX_PROCESSES..));
            }

            let mut inaccessible = 0;
            let before: Vec<_> = pids
                .into_iter()
                .filter_map(|pid| match creation_token(pid) {
                    Ok(Some(started)) => Some(ProcessKey { pid, started }),
                    Ok(None) => None,
                    Err(_) => {
                        inaccessible += 1;
                        missed.insert(pid);
                        None
                    }
                })
                .collect();
            #[cfg(not(windows))]
            let Some(system) = self.refreshed(&before, &mut result.diagnostics) else {
                result.missed = Missed::All;
                return result;
            };
            let mut missing_executable = 0;
            #[cfg(target_os = "linux")]
            let boot = linux::boot_clock();
            #[cfg(target_os = "macos")]
            let boot = None;
            let mut candidates = Vec::with_capacity(before.len());
            for key in before {
                #[cfg(windows)]
                let read = inventory.get(&key.pid).and_then(|l| candidate(key, l));
                #[cfg(not(windows))]
                let read = system
                    .process(sysinfo::Pid::from_u32(key.pid))
                    .map(|process| candidate(key, process, boot));
                let Some(mut info) = read else {
                    // Missed unless it exited.
                    if !matches!(creation_token(key.pid), Ok(None)) {
                        missed.insert(key.pid);
                    }
                    continue;
                };
                // Only an ACP session's surface names its launcher.
                if matches!(
                    provider_for_process(&info),
                    Some(Provider::Antigravity | Provider::Grok)
                ) {
                    let parent_name = || {
                        let parent = inventory.get(&info.parent_pid?)?;
                        Some(parent.name.chars().take(MAX_NAME_CHARS).collect())
                    };
                    info.launcher = launcher(key, info.parent_pid, parent_name);
                }
                // Read inside the identity bracket, as below. sysinfo drops
                // empty arguments and keeps an earlier list when a read
                // gives none, and either can make a server look like a CLI.
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                if mode_from_arguments(&info) {
                    info.args = unix_backend::arguments(key.pid)
                        .map(|args| kept_arguments(args.iter().map(|arg| arg.as_os_str())))
                        .unwrap_or_default();
                }
                candidates.push(info);
            }
            // Read inside the identity bracket, so a home read from a reused
            // PID is dropped with its process below.
            self.read_provider_homes(&mut candidates);
            let mut cpu = HashMap::with_capacity(candidates.len());
            for mut info in candidates {
                match identity(info.key.pid) {
                    Ok(Some((after, reading))) if after == info.key.started => {
                        let (cpu_percent, kept) =
                            cpu_rate(self.cpu.get(&info.key).copied(), reading);
                        info.cpu_percent = cpu_percent;
                        cpu.extend(kept.map(|kept| (info.key, kept)));
                        if info.executable.as_os_str().is_empty() {
                            missing_executable += 1;
                        }
                        if self.usage_queries.contains(&info.key) {
                            result.usage_queries.push(info);
                        } else {
                            result.processes.push(info);
                        }
                    }
                    Err(_) => {
                        inaccessible += 1;
                        missed.insert(info.key.pid);
                    }
                    Ok(None) => {} // Exited during the refresh.
                    // Another process took the PID over during the refresh,
                    // and nothing of it was read.
                    Ok(Some(_)) => {
                        missed.insert(info.key.pid);
                    }
                }
            }
            self.cpu = cpu;
            result.missed = Missed::Pids(missed);
            let present: std::collections::HashSet<_> = result
                .processes
                .iter()
                .chain(&result.usage_queries)
                .map(|p| p.key)
                .collect();
            self.homes.retain(|key, _| present.contains(key));
            self.usage_queries.retain(|key| present.contains(key));
            if inaccessible > 0 {
                result.diagnostics.push(Diagnostic::warning(
                    "processes",
                    format!("Native creation identity was inaccessible for {inaccessible} provider candidate reads; those candidates were excluded."),
                ));
            }
            if missing_executable > 0 {
                result.diagnostics.push(Diagnostic::info(
                    "processes",
                    format!("{missing_executable} provider candidates had no readable executable path; provider discovery may be incomplete."),
                ));
            }
            result
        }
    }
}

/// What a scan reads of the process `key`. `None` when another process held
/// the PID while the system listed it: the name and the parent are not this
/// one's then.
#[cfg(windows)]
fn candidate(key: ProcessKey, listed: &Listed) -> Option<ProcessInfo> {
    if listed.created != key.started {
        return None;
    }
    let (started_at_ms, start_uncertainty_ms) = creation_window(key.started, None, 0);
    Some(ProcessInfo {
        key,
        parent_pid: listed.parent,
        launcher: None,
        executable: of_process(key, windows::executable(key.pid)).unwrap_or_default(),
        args: arguments_of(key, windows::arguments(key.pid)),
        cwd: of_process(key, windows::working_directory(key.pid)),
        started_at_ms,
        start_uncertainty_ms,
        cpu_percent: None,
        rss_bytes: listed.rss_bytes,
        suspended: false,
        provider_home: None,
    })
}

/// What a scan reads of the process `key`, whose metrics are `process`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn candidate(key: ProcessKey, process: &sysinfo::Process, boot: Option<(u64, u64)>) -> ProcessInfo {
    let (started_at_ms, start_uncertainty_ms) =
        creation_window(key.started, boot, process.start_time());
    ProcessInfo {
        key,
        parent_pid: process.parent().map(|parent| parent.as_u32()),
        launcher: None,
        executable: process.exe().unwrap_or_else(|| Path::new("")).to_path_buf(),
        args: kept_arguments(process.cmd().iter().map(|arg| arg.as_os_str())),
        cwd: process.cwd().map(Path::to_path_buf),
        started_at_ms,
        start_uncertainty_ms,
        cpu_percent: None,
        rss_bytes: process.memory(),
        suspended: matches!(
            process.status(),
            ProcessStatus::Stop | ProcessStatus::Tracing
        ),
        provider_home: None,
    }
}

/// The executable name of the process that started `child`, where that is
/// proven; `name` gives the name of the process that holds `child`'s parent
/// PID, as an earlier listing saw it. Windows keeps a parent PID after the
/// parent exits, and a process created later can take it over, also within
/// the same second: the holder started `child` only when its creation
/// FILETIME is earlier, and then it held the PID since before `child`
/// existed, so also when `name` was read. On Linux a process whose parent
/// exits is given another parent, a subreaper or PID 1, and nothing records
/// the first one, so no name is claimed there.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn launcher(
    child: ProcessKey,
    parent: Option<u32>,
    name: impl FnOnce() -> Option<String>,
) -> Option<String> {
    #[cfg(windows)]
    {
        launched_by(child.started, creation_token(parent?)).then(name)?
    }
    #[cfg(not(windows))]
    {
        let _ = (child, parent, name);
        None
    }
}

/// Whether the process that holds a parent PID, with the creation time
/// read for it, started the process created at `child`.
#[cfg(windows)]
fn launched_by(child: u64, parent: std::io::Result<Option<u64>>) -> bool {
    matches!(parent, Ok(Some(created)) if created < child)
}

pub(crate) fn codex_candidates(processes: &[ProcessInfo]) -> impl Iterator<Item = ProcessKey> {
    processes
        .iter()
        .filter(|process| provider_for_process(process) == Some(Provider::Codex))
        .map(|process| process.key)
}

/// The exact owners of the home's Codex sessions. Once `stop` is set the
/// answer may be incomplete: Windows asks the kernel once per writer lock,
/// at most a pass's share of them in the order `rotation` keeps, and checks
/// `stop` between them, while the bounded walk over descriptors on Linux and
/// macOS runs to its end.
pub fn codex_owners(
    home: &Home,
    processes: &[ProcessInfo],
    missed: &Missed,
    rotation: &mut Rotation,
    stop: &AtomicBool,
) -> OwnershipResult {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let _ = (missed, rotation, stop);
        unix_backend::codex_owners(home, processes)
    }
    #[cfg(windows)]
    {
        const MAX_WRITER_RESOURCES: usize = 256;
        windows::codex_owners(
            home,
            processes,
            missed,
            rotation,
            stop,
            MAX_WRITER_RESOURCES,
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (home, processes, missed, rotation, stop);
        OwnershipResult {
            diagnostics: vec![Diagnostic::warning(
                "codex ownership",
                "Native session ownership is unsupported on this operating system.",
            )],
            ..OwnershipResult::default()
        }
    }
}

/// Which of `candidates` hold each of `files` open, in the order of
/// `files`, each holder with its creation identity read again after it was
/// found. A process the scan `missed` may be a candidate, so an answer it
/// may hold is incomplete. Windows asks the kernel once per file and asks
/// no further file once `stop` is set; Linux and macOS read the candidates'
/// open files once, bounded, and compare them with `files`.
pub fn file_owners(
    files: &[PathBuf],
    candidates: &[ProcessKey],
    missed: &Missed,
    stop: &AtomicBool,
) -> FileOwners {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let _ = stop;
        unix_backend::file_owners(files, candidates, missed)
    }
    #[cfg(windows)]
    {
        windows::file_owners(files, candidates, missed, stop)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (candidates, missed, stop);
        FileOwners {
            answers: vec![Holders::default(); files.len()],
            failed: files.len(),
            failure: Some("native ownership is unsupported on this operating system".into()),
            ..FileOwners::default()
        }
    }
}

/// The home a provider process uses, from its own environment, and whether
/// that environment carries [`USAGE_QUERY_VARIABLE`]. `None` when the
/// environment could not be read; a `None` home when it was read but does
/// not settle the home.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn read_provider_home(
    provider: Provider,
    process: &ProcessInfo,
) -> Option<(Option<crate::model::ProcessHome>, bool)> {
    let pid = process.key.pid;
    // The Cursor CLI keeps its chats in `CURSOR_CONFIG_DIR`, else in
    // `cursor` beneath `XDG_CONFIG_HOME` (read in its bundle).
    let variables: &[&str] = match provider {
        Provider::Cursor => &["CURSOR_CONFIG_DIR", "XDG_CONFIG_HOME"],
        _ => provider.spec().home_variable.as_slice(),
    };
    #[cfg(not(windows))]
    let (user_variable, on_windows) = ("HOME", false);
    #[cfg(windows)]
    let (user_variable, on_windows) = ("USERPROFILE", true);
    let names: Vec<&str> = variables
        .iter()
        .copied()
        .chain([user_variable, USAGE_QUERY_VARIABLE])
        .collect();
    #[cfg(not(windows))]
    let mut values = unix_backend::environment_variables(pid, &names).ok()?;
    #[cfg(windows)]
    let mut values = windows::environment_variables(pid, &names).ok()?;
    // Only the value TTAM sets: another one is not its mark.
    let usage_query = values.pop()?.is_some_and(|value| value == USAGE_QUERY_MARK);
    let user_home = values.pop()?;
    let value = match provider {
        Provider::Cursor => {
            crate::providers::cursor::config_dir(values[0].as_deref(), values[1].as_deref())
        }
        _ => values.first().cloned().flatten(),
    };
    let profile = || {
        #[cfg(windows)]
        {
            windows::profile_directory(pid)
        }
        #[cfg(not(windows))]
        {
            None
        }
    };
    let base = default_base(provider, on_windows, user_home, profile);
    let home = match provider {
        // Its arguments name its home.
        Provider::Antigravity => {
            crate::providers::antigravity::process_home(&process.args, base.as_deref())
        }
        Provider::Claude | Provider::Codex | Provider::Cursor | Provider::Grok => {
            crate::homes::process_home(
                provider,
                value.as_deref(),
                process.cwd.as_deref(),
                base.as_deref(),
            )
        }
    };
    Some((home.map(crate::homes::resolve), usage_query))
}

/// The home directory a provider process derives its default home from:
/// `HOME` on Linux, and on Windows what [`crate::providers::Spec::windows_base`]
/// says. On Linux the providers fall back to the password database without
/// `HOME`, which is not read here, so the home stays unknown. `profile` gives
/// the Windows profile directory.
fn default_base(
    provider: Provider,
    on_windows: bool,
    user_home: Option<std::ffi::OsString>,
    profile: impl FnOnce() -> Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    use crate::providers::WindowsBase;
    let variable = user_home
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute());
    match (on_windows, provider.spec().windows_base) {
        (false, _) => variable,
        (true, WindowsBase::UserProfile) => variable.or_else(profile),
        (true, WindowsBase::Profile) => profile(),
    }
}

/// The evidence of a Codex thread's owner, as the ownership discovery of
/// each platform finds it. Here, not in each platform's module, so that
/// synthetic data of either platform carries it on every platform.
pub const CODEX_WRITER_OWNER_LINUX: &str =
    "open per-thread writer resource; native process start ticks verified";
pub const CODEX_LEGACY_OWNER_LINUX: &str =
    "open legacy rollout descriptor; native process start ticks verified";
pub const CODEX_WRITER_OWNER_WINDOWS: &str =
    "open per-thread writer resource; PID and creation FILETIME verified";
pub const CODEX_WRITER_OWNER_MACOS: &str =
    "open per-thread writer resource; PID and native start time verified";
pub const CODEX_LEGACY_OWNER_MACOS: &str =
    "open legacy rollout descriptor; PID and native start time verified";

/// The evidence of an owner that holds a session's file open, as Linux and
/// Windows word it, and as this platform does.
macro_rules! held_file_evidence {
    ($here:ident, $linux:ident, $windows:ident, $what:literal) => {
        pub const $linux: &str = concat!($what, "; native process start ticks verified");
        pub const $windows: &str = concat!($what, "; PID and creation FILETIME verified");
        pub const $here: &str = if cfg!(windows) {
            $windows
        } else if cfg!(target_os = "macos") {
            concat!($what, "; PID and native start time verified")
        } else {
            $linux
        };
    };
}
held_file_evidence!(
    ANTIGRAVITY_OWNER,
    ANTIGRAVITY_OWNER_LINUX,
    ANTIGRAVITY_OWNER_WINDOWS,
    "open conversation database"
);
held_file_evidence!(
    ANTIGRAVITY_LOCK_OWNER,
    ANTIGRAVITY_LOCK_OWNER_LINUX,
    ANTIGRAVITY_LOCK_OWNER_WINDOWS,
    "open presence lock"
);
held_file_evidence!(
    CURSOR_OWNER,
    CURSOR_OWNER_LINUX,
    CURSOR_OWNER_WINDOWS,
    "open chat store"
);
held_file_evidence!(
    GROK_OWNER,
    GROK_OWNER_LINUX,
    GROK_OWNER_WINDOWS,
    "open session events file"
);

/// The current boot's namespace for row IDs, on Linux only: creation tokens
/// there are start ticks since boot, so a PID and token can recur after a
/// reboot. Derived from `/proc/sys/kernel/random/boot_id` and read once per
/// TTAM process. `None` on Windows and macOS, whose creation tokens are
/// absolute, and when the boot ID cannot be read.
pub fn boot_namespace() -> Option<&'static str> {
    #[cfg(target_os = "linux")]
    {
        static BOOT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        BOOT.get_or_init(|| {
            std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .ok()
                .map(|id| id.trim().to_owned())
                .filter(|id| !id.is_empty() && id.len() <= 64)
                .map(|id| crate::wire::boot_namespace_of(&id))
        })
        .as_deref()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Revalidate a snapshot owner after provider metadata reads. Native creation
/// tokens, rather than PID existence or cached process metadata, decide whether
/// the same process is still alive.
pub fn verify_process(key: ProcessKey) -> std::io::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        creation_token(key.pid).map(|current| current == Some(key.started))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = key;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Native process identity is unsupported on this operating system",
        ))
    }
}

/// The `cmd.exe` processes that T3 Code started and that started a provider
/// candidate: T3 Code starts Codex through one (docs/design.md), and the scan
/// reads it so that Codex's chain of parents reaches T3 Code. The parent PIDs
/// are the inventory's, unverified: the chain is checked by creation times.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn t3_code_shells(inventory: &Inventory) -> std::collections::HashSet<u32> {
    let parent = |listed: &Listed| Some((listed.parent?, inventory.get(&listed.parent?)?));
    inventory
        .values()
        .filter(|listed| plausible_provider_name(&listed.name))
        .filter_map(parent)
        .filter(|(_, shell)| shell.name.eq_ignore_ascii_case("cmd.exe"))
        .filter(|(_, shell)| parent(shell).is_some_and(|(_, host)| t3_code_name(&host.name)))
        .map(|(pid, _)| pid)
        .collect()
}

/// Whether `args` is a process's whole argument list. A list that could not
/// be read is empty, and the scan keeps at most [`MAX_ARGUMENTS`], so a list
/// that long may be cut.
pub fn arguments_known(args: &[String]) -> bool {
    !args.is_empty() && args.len() < MAX_ARGUMENTS
}

/// The arguments a scan keeps, each bounded.
fn kept_arguments<'a>(args: impl IntoIterator<Item = &'a std::ffi::OsStr>) -> Vec<String> {
    args.into_iter()
        .take(MAX_ARGUMENTS)
        .map(|arg| {
            arg.to_string_lossy()
                .chars()
                .take(MAX_ARGUMENT_CHARS)
                .collect()
        })
        .collect()
}

/// The arguments a scan keeps for the process `key`, from a read that gives
/// the creation time of the process it read. A read of another process that
/// held the PID, or none, leaves them unknown: empty.
#[cfg(any(windows, test))]
fn arguments_of(
    key: ProcessKey,
    read: std::io::Result<(u64, Vec<std::ffi::OsString>)>,
) -> Vec<String> {
    of_process(key, read)
        .map(|args| kept_arguments(args.iter().map(|arg| arg.as_os_str())))
        .unwrap_or_default()
}

/// What a read gives of the process `key`, from a read that gives the
/// creation time of the process it read: nothing when it read another
/// process that held the PID, or failed.
#[cfg(any(windows, test))]
fn of_process<T>(key: ProcessKey, read: std::io::Result<(u64, T)>) -> Option<T> {
    match read {
        Ok((created, value)) if created == key.started => Some(value),
        _ => None,
    }
}

/// The process domain this machine writes into Claude registrations'
/// `pidDomain`: `linux:<machine-id>:pid:[<pid namespace>]` or
/// `win32:<host name>` (observed 2026-11-13, Claude Code 2.1.31x-2.1.32x),
/// or `darwin` (2026-12-07, Claude Code 2.1.337).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PidDomain {
    pub platform: &'static str,
    /// Linux machine ID or Windows host name, when readable.
    pub host: Option<String>,
    /// Linux PID namespace link text, for example `pid:[4026531836]`.
    pub namespace: Option<String>,
}

impl PidDomain {
    pub fn current() -> Self {
        #[cfg(target_os = "linux")]
        {
            let host = ["/etc/machine-id", "/var/lib/dbus/machine-id"]
                .iter()
                .find_map(|path| {
                    let path = std::path::Path::new(path);
                    let subject = crate::watch::Subject::File(path);
                    crate::watch::reading(subject, || std::fs::read_to_string(path))
                        .ok()
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty() && s.len() <= 64)
                });
            let namespace = std::fs::read_link("/proc/self/ns/pid")
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
            Self {
                platform: "linux",
                host,
                namespace,
            }
        }
        #[cfg(target_os = "macos")]
        {
            Self {
                platform: "darwin",
                host: None,
                namespace: None,
            }
        }
        #[cfg(windows)]
        {
            Self {
                platform: "win32",
                host: host_name()
                    .map(|h| h.to_ascii_lowercase())
                    .filter(|h| !h.is_empty()),
                namespace: None,
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            Self::default()
        }
    }

    /// Ok when the registration's domain is absent or matches every known
    /// component; Err names the mismatching component.
    pub fn check(&self, domain: Option<&str>) -> Result<(), &'static str> {
        let Some(domain) = domain else {
            return Ok(());
        };
        let (platform, rest) = domain.split_once(':').unwrap_or((domain, ""));
        if self.platform.is_empty() || platform != self.platform {
            return Err("another operating system");
        }
        if platform == "linux" {
            let (host, namespace) = rest.split_once(":pid:").unwrap_or((rest, ""));
            if self.host.as_deref().is_some_and(|h| h != host) {
                return Err("another machine ID");
            }
            if let Some(expected) = &self.namespace
                && !namespace.is_empty()
                && expected.strip_prefix("pid:") != Some(namespace)
            {
                return Err("another PID namespace");
            }
            return Ok(());
        }
        let label = |h: &str| h.split('.').next().unwrap_or_default().to_ascii_lowercase();
        if self
            .host
            .as_deref()
            .is_some_and(|h| label(h) != label(rest))
        {
            return Err("another host");
        }
        Ok(())
    }
}

/// The creation token of the process that holds `pid`, and that process's
/// CPU time, read with it. `None` when no running process holds the PID.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn identity(pid: u32) -> std::io::Result<Option<(u64, Option<CpuReading>)>> {
    unix_backend::identity(pid)
}

#[cfg(windows)]
fn identity(pid: u32) -> std::io::Result<Option<(u64, Option<CpuReading>)>> {
    windows::identity(pid)
}

#[cfg(any(target_os = "linux", windows))]
pub(crate) fn creation_token(pid: u32) -> std::io::Result<Option<u64>> {
    Ok(identity(pid)?.map(|(started, _)| started))
}

/// The cheaper read of the kernel's process record, without the CPU time.
#[cfg(target_os = "macos")]
pub(crate) fn creation_token(pid: u32) -> std::io::Result<Option<u64>> {
    macos::start(pid)
}

/// The name of this machine.
pub fn host_name() -> Option<String> {
    #[cfg(windows)]
    {
        windows::host_name()
    }
    #[cfg(not(windows))]
    {
        System::host_name().ok()
    }
}

/// Whether this process runs elevated, or `None` when its token cannot say.
#[cfg(windows)]
pub fn elevated() -> Option<bool> {
    windows::elevated()
}

/// Strict UUID syntax, without depending on provider DB/schema parsing.
fn uuid(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return None;
    }
    for (index, byte) in bytes.iter().enumerate() {
        if [8, 13, 18, 23].contains(&index) {
            if *byte != b'-' {
                return None;
            }
        } else if !byte.is_ascii_hexdigit() {
            return None;
        }
    }
    Some(value.to_ascii_lowercase())
}

fn writer_session(path: &Path) -> Option<String> {
    if path.parent()?.file_name()? != "thread-writer-locks" {
        return None;
    }
    uuid(path.file_name()?.to_str()?.strip_suffix(".lock")?)
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn rollout_session(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    // Observed legacy filenames include a date/time prefix and a final UUID.
    let offset = stem.len().checked_sub(36)?;
    if offset == 0 || !stem.get(..offset)?.ends_with('-') {
        return None;
    }
    uuid(stem.get(offset..)?)
}

/// A running process's start ticks and its user plus system ticks, which
/// count all of its threads and none of its children.
#[cfg(any(target_os = "linux", test))]
fn parse_linux_stat(stat: &str) -> Option<(u64, Option<u64>)> {
    // comm is parenthesized but can itself contain spaces and parentheses.
    let (_, fields) = stat.rsplit_once(')')?;
    let mut fields = fields.split_whitespace();
    if matches!(fields.next()?, "Z" | "X" | "x") {
        return None;
    }
    // From the parent PID, field 4 in proc(5): utime is 14, stime 15 and
    // starttime 22.
    let fields: Vec<&str> = fields.take(19).collect();
    let token = fields.get(18)?.parse().ok().filter(|token| *token != 0)?;
    let ticks = |field: usize| fields[field].parse::<u64>().ok();
    let cpu = ticks(10)
        .zip(ticks(11))
        .and_then(|(user, system)| user.checked_add(system));
    Some((token, cpu))
}

/// What the core's tests and the app's share: a scan that sees no process,
/// and a process to end.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(test)]
pub(crate) mod tests;
