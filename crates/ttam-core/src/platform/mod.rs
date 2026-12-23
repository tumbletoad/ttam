//! Passive process inventory and exact native session ownership.
//!
//! Process names classify candidates only. A provider session still needs native
//! ownership evidence. Command lines remain internal and never enter diagnostics.

use crate::model::{
    Diagnostic, Home, Missed, OwnerProcess, OwnershipResult, ProcessInfo, ProcessKey, ProcessRole,
    ProcessSnapshot, Provider,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
#[cfg(not(windows))]
use sysinfo::{ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};

mod held;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod open_files;
pub use held::{FileOwners, Holders, Rotation};
#[cfg(windows)]
mod windows;
/// The backend whose reads take the same form on Linux and macOS.
#[cfg(target_os = "linux")]
use linux as unix_backend;
#[cfg(target_os = "macos")]
use macos as unix_backend;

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
fn identity_mismatch(key: ProcessKey) -> Option<Termination> {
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
fn os_error_text(error: &std::io::Error) -> String {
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
#[cfg(target_os = "macos")]
pub use macos::holds_client_end;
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

/// Cheap discovery filter only. A matching name permits inspecting the native
/// executable and command line; it cannot establish a provider or a live row.
fn plausible_provider_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "codex"
            | "codex.exe"
            | "claude"
            | "claude.exe"
            | "agy"
            | "agy.exe"
            | "grok"
            | "grok.exe"
            | "agent"
            | "agent.exe"
            | "node"
            | "node.exe"
            | "nodejs"
            | "nodejs.exe"
            | "bun"
            | "bun.exe"
            | "codex-app-server"
            | "codex-app-server.exe"
            | "codex-exec-server"
            | "codex-exec-server.exe"
            | "code-mode-host"
            | "code-mode-host.exe"
            // Linux comm is limited to 15 bytes, even when /proc/exe has the
            // complete infrastructure executable name.
            | "codex-app-serve"
            | "codex-exec-serv"
    ) || numeric_version(name.strip_suffix(".exe").unwrap_or(&name))
        || renamed_claude_image(&name)
}

/// Whether a process name is T3 Code's: `T3 Code (Beta).exe` on Windows
/// (observed), also without the channel in parentheses, without `.exe` or
/// written `t3code` or `t3-code`. Its processes are read, never classified
/// as a provider's: the one that runs a thread's provider process hosts the
/// thread while it waits for its delegates.
fn t3_code_name(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    let stem = match stem.trim_end().strip_suffix(')') {
        Some(rest) => rest.rsplit_once('(').map_or(stem, |(head, _)| head),
        None => stem,
    };
    stem.chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_'))
        .eq("t3code".chars())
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

/// Whether `process` is one of T3 Code's, by its executable's name.
pub fn is_t3_code(process: &ProcessInfo) -> bool {
    t3_code_name(&file_name(&process.executable))
}

/// Claude Code's Windows self-update renames the running `claude.exe` to
/// `claude.exe.old.<unix-ms>.<pid>`. The kernel image name that the process list gives
/// follows the rename, while the loader path still ends in `claude.exe`
/// (observed 2026-11-13, Claude Code 2.1.322). The process is still a live CLI.
fn renamed_claude_image(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("claude.exe.old.") else {
        return false;
    };
    let mut parts = rest.split('.');
    let valid = |part: Option<&str>| {
        part.is_some_and(|p| {
            !p.is_empty() && p.len() <= 20 && p.bytes().all(|b| b.is_ascii_digit())
        })
    };
    valid(parts.next()) && valid(parts.next()) && parts.next().is_none()
}

fn numeric_version(version: &str) -> bool {
    version.len() <= 64
        && version.split('.').count() >= 3
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Candidate classification, including provider infrastructure. This is never
/// sufficient evidence to create a live agent/session row.
pub fn provider_for_process(process: &ProcessInfo) -> Option<Provider> {
    let mut executable = file_name(&process.executable);
    if renamed_claude_image(&executable) {
        executable = "claude.exe".into();
    }
    if is_native_claude_version(&process.executable) && !is_claude_desktop(process) {
        return Some(Provider::Claude);
    }
    match executable.as_str() {
        "codex"
        | "codex.exe"
        | "codex-app-server"
        | "codex-app-server.exe"
        | "codex-exec-server"
        | "codex-exec-server.exe"
        | "code-mode-host"
        | "code-mode-host.exe" => Some(Provider::Codex),
        "claude" | "claude.exe" if !is_claude_desktop(process) => Some(Provider::Claude),
        "agy" | "agy.exe" => Some(Provider::Antigravity),
        _ if crate::providers::grok::is_executable(&process.executable) => Some(Provider::Grok),
        "node" | "node.exe" | "nodejs" | "nodejs.exe" | "bun" | "bun.exe" => {
            // An arbitrary later argument mentioning a provider is not a script
            // identity. Only the runtime's first non-option script is inspected.
            let script = runtime_script(&process.args)?;
            let script = script.replace('\\', "/").to_ascii_lowercase();
            if script.ends_with("/@openai/codex/bin/codex.js") {
                Some(Provider::Codex)
            } else if script.ends_with("/@anthropic-ai/claude-code/cli.js") {
                Some(Provider::Claude)
            } else if crate::providers::cursor::is_cli_script(&script) {
                Some(Provider::Cursor)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Whether [`provider_for_process`] tells `process`'s provider, or that it
/// has none, from what the scan read. Not when its executable could not be
/// read, nor for a script runtime whose arguments do not name its script: a
/// failed read gives no arguments, and a list cut at [`MAX_ARGUMENTS`] may
/// end before it.
pub fn classified(process: &ProcessInfo) -> bool {
    if process.executable.as_os_str().is_empty() {
        return false;
    }
    !runtime(&process.executable)
        || arguments_known(&process.args)
        || runtime_script(&process.args).is_some()
}

fn is_native_claude_version(executable: &Path) -> bool {
    let normalized = executable.to_string_lossy().replace('\\', "/");
    let Some((parent, version)) = normalized.rsplit_once('/') else {
        return false;
    };
    parent.ends_with("/.local/share/claude/versions") && numeric_version(version)
}

/// A short public-safe label. Never formats command lines or arbitrary arguments.
pub fn process_label(process: &ProcessInfo) -> String {
    match provider_for_process(process) {
        None => "Other process",
        Some(Provider::Codex) => codex_mode(process).label(),
        Some(Provider::Antigravity) => crate::providers::antigravity::label(process),
        Some(Provider::Cursor) => crate::providers::cursor::label(process),
        Some(Provider::Grok) => crate::providers::grok::label(process),
        Some(Provider::Claude) => "Claude CLI",
    }
    .into()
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

/// Whether the executable is a script runtime, whose provider its first
/// script names.
fn runtime(executable: &Path) -> bool {
    matches!(
        file_name(executable).as_str(),
        "node" | "node.exe" | "nodejs" | "nodejs.exe" | "bun" | "bun.exe"
    )
}

/// Whether `process`'s CLI is told from a server by its arguments, which
/// TTAM then reads itself: an agy, a native codex or the Cursor CLI's
/// runtime. Any other runtime's provider rests on its arguments, and kill
/// never takes one for a CLI.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn mode_from_arguments(process: &ProcessInfo) -> bool {
    match provider_for_process(process) {
        Some(Provider::Antigravity | Provider::Codex) => !runtime(&process.executable),
        Some(Provider::Cursor | Provider::Grok) => true,
        _ => false,
    }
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

/// What kill knows of a process that owns rows. A Codex process counts as
/// its CLI only without a subcommand or with `exec`, `e`, `resume` or
/// `fork` ([`codex_mode`]). Any other subcommand, for example
/// `mcp-server`, may host threads for another client, so kill refuses it.
/// This can also refuse a one-word lowercase prompt or option value
/// that reads like a server command. An `agy` process counts
/// as its CLI only without any subcommand: `agy acp` and its workers serve
/// a client's sessions. Without its whole argument list neither can be told
/// from a server.
pub fn owner_process(process: &ProcessInfo) -> OwnerProcess {
    let role = match provider_for_process(process) {
        None => ProcessRole::Host,
        Some(Provider::Claude) => ProcessRole::Cli(Provider::Claude),
        Some(Provider::Codex) => {
            let mode = codex_mode(process);
            return match mode {
                CodexMode::Cli => OwnerProcess::cli(Provider::Codex),
                CodexMode::Unknown => OwnerProcess {
                    label: mode.label().into(),
                    role: ProcessRole::Unknown,
                },
                CodexMode::Other => OwnerProcess::host("Codex process in a server or tool mode"),
                CodexMode::AppServer | CodexMode::Helper(_) => OwnerProcess::host(mode.label()),
            };
        }
        Some(Provider::Antigravity) => match crate::providers::antigravity::mode(&process.args) {
            crate::providers::antigravity::Mode::Cli => ProcessRole::Cli(Provider::Antigravity),
            crate::providers::antigravity::Mode::Unknown => ProcessRole::Unknown,
            _ => ProcessRole::Host,
        },
        Some(Provider::Cursor) => match crate::providers::cursor::mode(&process.args) {
            crate::providers::cursor::Mode::Cli => ProcessRole::Cli(Provider::Cursor),
            crate::providers::cursor::Mode::Unclear | crate::providers::cursor::Mode::Unknown => {
                ProcessRole::Unknown
            }
            _ => ProcessRole::Host,
        },
        Some(Provider::Grok) => match crate::providers::grok::mode(&process.args) {
            crate::providers::grok::Mode::Cli => ProcessRole::Cli(Provider::Grok),
            crate::providers::grok::Mode::Acp => ProcessRole::Host,
            _ => ProcessRole::Unknown,
        },
    };
    OwnerProcess {
        label: process_label(process),
        role,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CodexMode {
    Cli,
    AppServer,
    /// A word that could name another server or tool.
    Other,
    /// Infrastructure that owns no sessions.
    Helper(&'static str),
    Unknown,
}

impl CodexMode {
    fn command(word: &str) -> Self {
        match word {
            "app-server" => Self::AppServer,
            "exec-server" => Self::Helper("Codex exec server"),
            "code-mode-host" => Self::Helper("Codex code mode host"),
            "daemon" => Self::Helper("Codex daemon supervisor"),
            _ => Self::Other,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Cli => "Codex CLI",
            Self::AppServer => "Codex app server",
            Self::Helper(label) => label,
            Self::Unknown | Self::Other => "Codex process",
        }
    }
}

/// Root options only. An option specific to a subcommand cannot safely
/// consume a word while we are still looking for that subcommand.
fn codex_takes_value(option: &str) -> bool {
    matches!(
        option,
        "-c" | "--config"
            | "-C"
            | "--cd"
            | "--add-dir"
            | "-p"
            | "--profile"
            | "-m"
            | "--model"
            | "-s"
            | "--sandbox"
            | "-a"
            | "--ask-for-approval"
            | "--enable"
            | "--disable"
            | "--remote"
            | "--remote-auth-token-env"
            | "-i"
            | "--image"
            | "--local-provider"
    )
}

/// An argument such as `exec` can be a command or an option value. Keep
/// looking in that case. If the rest could run a server, neither the CLI
/// nor that server is established: the server word could be a prompt.
pub(crate) fn codex_mode(process: &ProcessInfo) -> CodexMode {
    if runtime(&process.executable) {
        return CodexMode::Helper("Codex node launcher");
    }
    let executable = file_name(&process.executable);
    let name = executable.strip_suffix(".exe").unwrap_or(&executable);
    if name != "codex" {
        return CodexMode::command(name.strip_prefix("codex-").unwrap_or(name));
    }
    if !arguments_known(&process.args) {
        return CodexMode::Unknown;
    }
    let mut args = process.args.iter().skip(1);
    // An unfamiliar option or an image list may consume more words up to the next option.
    let mut possible_value = false;
    // An earlier word could already have started a CLI command.
    let mut possible_cli = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => break,
            "--yolo"
            | "--dangerously-bypass-approvals-and-sandbox"
            | "--approve-for-me"
            | "--not-so-yolo"
            | "--dangerously-bypass-hook-trust"
            | "--oss"
            | "--worktree"
            | "--strict-config"
            | "--search"
            | "--no-alt-screen"
            | "--no-daemon" => {
                possible_value = false;
            }
            option if codex_takes_value(option) => {
                if args.next().is_none() {
                    return CodexMode::Unknown;
                }
                possible_value = matches!(option, "-i" | "--image");
            }
            _ if arg.starts_with('-') => {
                // Both --option=value and -mVALUE carry the value in this argument.
                let attached = arg.get(..2).is_some_and(codex_takes_value);
                possible_value = !attached && !arg.contains('=');
            }
            "exec" | "e" | "resume" | "fork" => {
                if !possible_value {
                    break;
                }
                possible_cli = true;
            }
            _ if arg.starts_with(|c: char| c.is_ascii_lowercase())
                && arg
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') =>
            {
                return if possible_cli || possible_value {
                    CodexMode::Unknown
                } else {
                    CodexMode::command(arg)
                };
            }
            _ => {}
        }
    }
    CodexMode::Cli
}

/// The script a script runtime runs: its first argument that is not one of
/// its own options.
pub(crate) fn runtime_script(args: &[String]) -> Option<&str> {
    let mut args = args.iter().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            // These execute expressions or load arbitrary modules, not a known
            // provider script. Refuse rather than guess from another argument.
            "-e" | "--eval" | "-p" | "--print" | "--" => return None,
            "-r" | "--require" | "--import" | "--loader" | "--experimental-loader" => {
                args.next()?;
            }
            _ if arg.starts_with('-') => {}
            _ => return Some(arg),
        }
    }
    None
}

/// Why a process that passed the cheap name filter is still not a provider
/// candidate, when that is worth explaining. Unrelated runtimes return None.
pub fn rejected_candidate(process: &ProcessInfo) -> Option<(Provider, &'static str)> {
    if provider_for_process(process).is_some() {
        return None;
    }
    let executable = file_name(&process.executable);
    if is_claude_desktop(process) && executable.starts_with("claude") {
        return Some((
            Provider::Claude,
            "Claude desktop app process (Electron); not a Claude Code CLI session",
        ));
    }
    None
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

fn is_claude_desktop(process: &ProcessInfo) -> bool {
    let path = process
        .executable
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    path.split('/').any(|part| {
        matches!(
            part,
            "anthropicclaude" | "claude-desktop" | "claude.app" | "windowsapps"
        )
    }) || path.contains("/appdata/local/claude/")
        || path.contains("/programs/claude/")
        || path.contains("/program files/claude/")
        || process.args.iter().skip(1).any(|arg| {
            arg.starts_with("--type=")
                || arg.starts_with("--app-user-model-id=")
                || arg == "--electron"
        })
}

fn file_name(path: &Path) -> String {
    // Also handles synthetic Windows paths in Linux tests and vice versa.
    path.to_string_lossy()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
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
pub mod test_support {
    use super::*;
    use std::path::PathBuf;

    thread_local! {
        /// A scan on this thread sees no process, so that a whole command
        /// in a test reads none of the machine's agents.
        pub static NO_PROCESSES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// What the ignored test a sleeper runs does: a test binary that starts
    /// sleepers has one that calls this.
    pub fn sleep_as_child() {
        if std::env::var_os("TTAM_TEST_SLEEPER").is_some() {
            println!("sleeping");
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }

    /// A child this test spawns itself: the test binary re-run as a sleeper,
    /// and the folder of the link it runs through, if any. Tests only ever
    /// end processes made this way.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub struct Sleeper(
        pub(crate) std::process::Child,
        pub(crate) Option<tempfile::TempDir>,
    );

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    impl Sleeper {
        /// The core's own sleeper.
        #[cfg(test)]
        pub(crate) const CHILD: &str = "platform::tests::sleeper_child";

        #[cfg(test)]
        pub(crate) fn start() -> Self {
            Self::run(std::env::current_exe().unwrap(), None, Self::CHILD)
        }

        /// A sleeper that reads as a Claude CLI: the test binary run as
        /// `claude`. macOS names a program by whichever of its hard links
        /// any process looked up last, so there it is a copy. Elsewhere it
        /// is a hard link: Linux cannot run a copy that a test forking
        /// meanwhile holds open for writing. `child` is the ignored test of
        /// this binary that calls [`sleep_as_child`].
        pub fn claude(child: &str) -> Self {
            let near = std::env::current_exe().unwrap();
            let dir = tempfile::tempdir_in(near.parent().unwrap()).unwrap();
            let claude = dir.path().join(if cfg!(windows) {
                "claude.exe"
            } else {
                "claude"
            });
            if cfg!(target_os = "macos") {
                std::fs::copy(&near, &claude).unwrap();
            } else {
                std::fs::hard_link(&near, &claude).unwrap();
            }
            Self::run(claude, Some(dir), child)
        }

        /// `program` run as the sleeper, once it said it sleeps: on Linux
        /// `spawn` can return before the new program's arguments are set up.
        fn run(program: PathBuf, dir: Option<tempfile::TempDir>, child: &str) -> Self {
            use std::io::BufRead;
            let child = std::process::Command::new(program)
                .args([
                    "--exact",
                    child,
                    "--ignored",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env("TTAM_TEST_SLEEPER", "1")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            // Dropped, also when the child never answers, it ends the child.
            let mut sleeper = Self(child, dir);
            let stdout = std::io::BufReader::new(sleeper.0.stdout.take().unwrap());
            let mut lines = stdout.lines();
            // libtest writes the test's name on the same line first.
            while !lines.next().unwrap().unwrap().ends_with("sleeping") {}
            sleeper
        }

        /// A child that keeps one core busy, once it has begun.
        #[cfg(test)]
        pub(crate) fn spinning() -> Self {
            use std::io::BufRead;
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "platform::tests::spinner_child",
                    "--ignored",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env("TTAM_TEST_SPINNER", "1")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let mut spinner = Self(child, None);
            let stdout = std::io::BufReader::new(spinner.0.stdout.take().unwrap());
            let mut lines = stdout.lines();
            // libtest writes the test's name on the same line first.
            while !lines.next().unwrap().unwrap().ends_with("spinning") {}
            spinner
        }

        /// The child's PID and native creation token.
        pub fn key(&self) -> ProcessKey {
            let pid = self.0.id();
            ProcessKey {
                pid,
                started: creation_token(pid).unwrap().expect("sleeper is running"),
            }
        }

        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        pub fn running(&mut self) -> bool {
            self.0.try_wait().unwrap().is_none()
        }

        /// Wait for the exit and check that it came from outside: the
        /// sleeper never exits on its own within the test.
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        pub fn assert_ended_by_us(&mut self) {
            let status = self.0.wait().unwrap();
            #[cfg(windows)]
            assert_eq!(status.code(), Some(1), "{status:?}");
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    impl Drop for Sleeper {
        fn drop(&mut self) {
            // Our own child only, through its std handle.
            let _ = self.0.kill();
            let _ = self.0.wait();
            // The link's folder goes once no process runs from it, which
            // Windows requires.
            drop(self.1.take());
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::test_support::*;
    use super::*;
    use std::path::PathBuf;

    fn process(executable: &str, args: &[&str]) -> ProcessInfo {
        ProcessInfo {
            key: ProcessKey {
                pid: 100,
                started: 123,
            },
            parent_pid: None,
            launcher: None,
            executable: PathBuf::from(executable),
            args: args.iter().map(|s| s.to_string()).collect(),
            cwd: None,
            started_at_ms: 0,
            start_uncertainty_ms: 0,
            cpu_percent: None,
            rss_bytes: 0,
            suspended: false,
            provider_home: None,
        }
    }

    /// The live window for this test process ends at or before now and
    /// began no more than an hour ago.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn live_creation_window_holds_this_process_start() {
        let token = creation_token(std::process::id()).unwrap().unwrap();
        #[cfg(target_os = "linux")]
        let boot = linux::boot_clock();
        #[cfg(not(target_os = "linux"))]
        let boot = None;
        let (earliest, uncertainty) = creation_window(token, boot, 0);
        let now = crate::model::now_ms();
        assert!(earliest > 0 && earliest <= now, "{earliest} {now}");
        assert!(now - earliest < 3_600_000);
        assert!(uncertainty <= 1_100, "{uncertainty}");
    }

    #[test]
    fn creation_windows_are_exact_on_windows_and_bounded_on_linux() {
        // Created 900.5 ms into a second: sysinfo exposes only the second.
        let second_ms = 1_794_000_000_000;
        let filetime = FILETIME_UNIX_EPOCH + (second_ms + 900) * 10_000 + 5_000;
        assert_eq!(
            filetime_window_ms(filetime),
            Some((second_ms + 900, second_ms + 901))
        );
        assert_eq!(
            filetime_window_ms(FILETIME_UNIX_EPOCH + second_ms * 10_000),
            Some((second_ms, second_ms))
        );
        assert_eq!(filetime_window_ms(1), None);
        // Linux: boot in whole seconds, 100 ticks per second.
        let boot_s = 1_793_990_000;
        let ticks = 10_000 * 100 + 90; // 10,000.9 s after the boot second
        assert_eq!(
            start_ticks_window_ms(ticks, boot_s, 100),
            Some((second_ms + 900, second_ms + 900 + 1_000 + 10))
        );
        assert_eq!(start_ticks_window_ms(ticks, boot_s, 0), None);
        // macOS: microseconds since the epoch.
        let microseconds = (second_ms + 900) * 1_000 + 500;
        assert_eq!(
            microseconds_window_ms(microseconds),
            (second_ms + 900, second_ms + 901)
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            creation_window(microseconds, None, 1_794_000_000),
            (second_ms + 900, 1)
        );
        // Without native evidence the whole-second value gets a wide window,
        // and an unknown start stays unknown.
        #[cfg(target_os = "linux")]
        {
            assert_eq!(
                creation_window(ticks, None, 1_794_000_000),
                (second_ms, 3_000)
            );
            assert_eq!(
                creation_window(ticks, Some((boot_s, 100)), 1_794_000_000),
                (second_ms + 900, 1_010)
            );
        }
        #[cfg(windows)]
        assert_eq!(
            creation_window(filetime, None, 1_794_000_000),
            (second_ms + 900, 1)
        );
        assert_eq!(creation_window(1, None, 0), (0, 0));
    }

    #[cfg(windows)]
    #[test]
    fn a_process_that_took_over_an_exited_parents_pid_did_not_start_its_child() {
        let child = FILETIME_UNIX_EPOCH + 1_794_000_000_000 * 10_000 + 9_000_000;
        assert!(launched_by(child, Ok(Some(child - 1))));
        // Created half a millisecond after the child, in the same second.
        assert!(!launched_by(child, Ok(Some(child + 5_000))));
        assert!(!launched_by(child, Ok(None)));
        assert!(!launched_by(
            child,
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        ));
    }

    #[test]
    fn kill_counts_only_plain_codex_cli_modes_as_the_cli() {
        for args in [
            &["codex"][..],
            &["codex", "exec", "fix the tests"],
            &["codex", "-m", "synthetic-model", "resume", "--last"],
            &["codex", "e", "task"],
            &["codex", "fork"],
            &["codex", "Fix the failing test"],
            &["codex", "./notes.md"],
            &["codex", "--enable", "some-feature", "Fix the failing test"],
            &["codex", "--remote", "ws://127.0.0.1:1", "resume", "--last"],
        ] {
            assert_eq!(
                owner_process(&process("codex", args)),
                OwnerProcess::cli(Provider::Codex),
                "{args:?}"
            );
        }
        for args in [
            &["codex", "mcp-server"][..],
            &["codex", "proto"],
            &["codex", "-c", "x=1", "some-future-host"],
            &["codex", "--enable", "shell_snapshot", "mcp-server"],
        ] {
            assert_eq!(
                owner_process(&process("codex", args)),
                OwnerProcess::host("Codex process in a server or tool mode"),
                "{args:?}"
            );
        }
        for args in [
            &["codex", "app-server"][..],
            &["codex", "--yolo", "app-server"],
            &["codex", "--enable", "shell_snapshot", "app-server"],
        ] {
            assert_eq!(
                owner_process(&process("codex", args)),
                OwnerProcess::host("Codex app server"),
                "{args:?}"
            );
        }
        let claude = process("claude", &["claude"]);
        assert_eq!(owner_process(&claude), OwnerProcess::cli(Provider::Claude));
    }

    #[test]
    fn recognizes_native_clis_and_infrastructure_only_as_candidates() {
        let cli = process("/usr/bin/codex", &["codex", "app-server"]);
        assert_eq!(provider_for_process(&cli), Some(Provider::Codex));
        assert_eq!(process_label(&cli), "Codex app server");
        assert_eq!(
            process_label(&process("codex", &["codex", "exec", "app-server"])),
            "Codex CLI"
        );
        assert_eq!(
            process_label(&process(
                "codex",
                &["codex", "-C", "/project", "exec-server"]
            )),
            "Codex exec server"
        );
        let helper = process("C:\\tools\\code-mode-host.exe", &["code-mode-host.exe"]);
        assert_eq!(provider_for_process(&helper), Some(Provider::Codex));
        assert_eq!(process_label(&helper), "Codex code mode host");
        assert_eq!(
            provider_for_process(&process("/home/test/.local/bin/claude", &["claude"])),
            Some(Provider::Claude)
        );
        assert_eq!(
            provider_for_process(&process(
                "/home/test/.local/share/claude/versions/2.1.322",
                &["claude"]
            )),
            Some(Provider::Claude)
        );
        assert_eq!(
            provider_for_process(&process(
                "/home/test/.local/share/claude/versions/unrelated",
                &["claude"]
            )),
            None
        );
        assert_eq!(
            provider_for_process(&process("/usr/bin/my-codex-wrapper", &["codex"])),
            None
        );
    }

    #[test]
    fn prefilter_keeps_supported_runtimes_and_truncated_infrastructure_names() {
        for name in [
            "codex",
            "CODEX.EXE",
            "claude",
            "Claude.exe",
            "node",
            "node.exe",
            "nodejs",
            "bun.exe",
            "codex-app-server",
            "codex-app-serve",
            "codex-exec-server.exe",
            "codex-exec-serv",
            "code-mode-host",
            "code-mode-host.exe",
            "2.1.322",
            "2.1.322.exe",
        ] {
            assert!(
                plausible_provider_name(name),
                "missed supported candidate {name}"
            );
        }
    }

    #[test]
    fn prefilter_excludes_unrelated_protected_processes_and_substring_matches() {
        for name in [
            "System",
            "Registry",
            "smss.exe",
            "csrss.exe",
            "svchost.exe",
            "lsass.exe",
            "MsMpEng.exe",
            "chrome.exe",
            "python",
            "powershell.exe",
            "my-codex-wrapper",
            "claude-backup",
            "node-helper.exe",
            "release-2.1.322",
            "2..322",
            "2.1.beta",
            "2.1",
        ] {
            assert!(
                !plausible_provider_name(name),
                "unexpected candidate {name}"
            );
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn the_shell_between_t3_code_and_a_candidate_is_read_and_no_other() {
        // T3 Code > cmd > node > codex; T3 Code > CMD > the shell's own
        // child that is no candidate; explorer > cmd > node; T3 Code > cmd
        // with no child.
        let inventory = Inventory::from(
            [
                (1, None, "T3 Code (Beta).exe"),
                (2, Some(1), "cmd.exe"),
                (3, Some(2), "node.exe"),
                (4, Some(3), "codex.exe"),
                (5, Some(1), "CMD.EXE"),
                (6, Some(5), "explorer.exe"),
                (7, Some(6), "cmd.exe"),
                (8, Some(7), "node.exe"),
                (9, Some(1), "cmd.exe"),
            ]
            .map(|(pid, parent, name)| (pid, listed(name, parent, 0))),
        );
        let shells = t3_code_shells(&inventory);
        assert_eq!(shells, std::collections::HashSet::from([2]));
    }

    #[test]
    fn t3_code_processes_are_read_and_never_a_provider() {
        for name in [
            "T3 Code (Beta).exe",
            "T3 Code.exe",
            "t3code",
            "t3-code",
            "T3 Code",
        ] {
            assert!(t3_code_name(name), "{name}");
        }
        for name in ["t3", "T3 Codex.exe", "my-t3code-helper", "code.exe"] {
            assert!(!t3_code_name(name), "{name}");
        }
        let server = process(
            "C:/Programs/T3 Code/T3 Code (Beta).exe",
            &["T3 Code (Beta).exe"],
        );
        assert!(is_t3_code(&server));
        assert_eq!(provider_for_process(&server), None);
    }

    #[test]
    fn prefilter_never_establishes_provider_or_session_identity() {
        // Version-named and runtime processes require a second, stricter
        // executable/script classification before any ownership discovery.
        for (name, executable, args) in [
            ("2.1.322", "/unrelated/versions/2.1.322", vec!["2.1.322"]),
            ("node", "/usr/bin/node", vec!["node", "unrelated.js"]),
            (
                "Claude.exe",
                "C:/Users/test/AppData/Local/AnthropicClaude/claude.exe",
                vec!["claude"],
            ),
        ] {
            assert!(plausible_provider_name(name));
            assert_eq!(provider_for_process(&process(executable, &args)), None);
        }
    }

    #[test]
    fn excludes_electron_desktop_and_arbitrary_provider_arguments() {
        for executable in [
            "C:\\Users\\test\\AppData\\Local\\AnthropicClaude\\claude.exe",
            "C:\\Users\\test\\AppData\\Local\\Programs\\Claude\\claude.exe",
            "/Applications/Claude.app/Contents/MacOS/Claude",
        ] {
            assert_eq!(
                provider_for_process(&process(executable, &["claude"])),
                None
            );
        }
        assert_eq!(
            provider_for_process(&process("claude.exe", &["claude", "--type=renderer"])),
            None
        );
        assert_eq!(
            provider_for_process(&process("python", &["python", "codex", "app-server"])),
            None
        );
        assert_eq!(
            provider_for_process(&process(
                "node",
                &["node", "unrelated.js", "/x/@openai/codex/bin/codex.js"]
            )),
            None
        );
        assert_eq!(
            provider_for_process(&process(
                "node",
                &["node", "-e", "/x/@openai/codex/bin/codex.js"]
            )),
            None
        );
    }

    #[test]
    fn recognizes_only_known_node_provider_entrypoints() {
        assert_eq!(
            provider_for_process(&process(
                "node",
                &["node", "/x/@openai/codex/bin/codex.js", "app-server"]
            )),
            Some(Provider::Codex)
        );
        assert_eq!(
            provider_for_process(&process(
                "node.exe",
                &[
                    "node",
                    "--require",
                    "loader.js",
                    "C:\\x\\@anthropic-ai\\claude-code\\cli.js"
                ]
            )),
            Some(Provider::Claude)
        );
        assert_eq!(
            provider_for_process(&process(
                "electron",
                &["electron", "/x/@anthropic-ai/claude-code/cli.js"]
            )),
            None
        );
    }

    #[test]
    fn writer_resources_require_exact_directory_and_uuid() {
        let id = "019a72ab-1234-7abc-9def-0123456789AB";
        assert_eq!(
            writer_session(Path::new(&format!("/home/thread-writer-locks/{id}.lock"))),
            Some(id.to_ascii_lowercase())
        );
        assert_eq!(
            writer_session(Path::new("/home/thread-writer-locks/.coordination.lock")),
            None
        );
        assert_eq!(
            writer_session(Path::new(&format!("/home/other/{id}.lock"))),
            None
        );
        assert_eq!(
            writer_session(Path::new(
                "/home/thread-writer-locks/019a72ab-1234-7abc-9def-0123456789xx.lock"
            )),
            None
        );
    }

    #[test]
    fn rollout_names_have_only_a_final_complete_uuid() {
        let id = "019a72ab-1234-7abc-9def-0123456789ab";
        assert_eq!(
            rollout_session(Path::new(&format!(
                "rollout-2026-01-02T03-04-05-{id}.jsonl"
            ))),
            Some(id.into())
        );
        assert_eq!(
            rollout_session(Path::new(&format!("rollout-{id}.jsonl"))),
            None
        );
        assert_eq!(
            rollout_session(Path::new(&format!("unrelated-{id}.jsonl"))),
            None
        );
        assert_eq!(
            rollout_session(Path::new(&format!("rollout-2026-{id}-extra.jsonl"))),
            None
        );
        assert_eq!(
            rollout_session(Path::new("rollout-éééééééééééééééééééé.jsonl")),
            None
        );
    }

    #[test]
    fn linux_identity_reads_start_and_cpu_ticks_after_parenthesized_comm() {
        // Fields 4 to 13, utime and stime, then fields 16 to 21.
        let stat = |times: &str| {
            format!(
                "42 (a tricky ) command) S {} {times} {} 987654 0 0",
                ["1"; 10].join(" "),
                ["1"; 6].join(" ")
            )
        };
        let fields = stat("25 7");
        assert_eq!(parse_linux_stat(&fields), Some((987654, Some(32))));
        assert_eq!(parse_linux_stat(&stat("x 7")), Some((987654, None)));
        assert_eq!(parse_linux_stat(&fields.replacen(") S ", ") Z ", 1)), None);
        assert_eq!(parse_linux_stat("42 (short) S 1 2"), None);
        assert_eq!(parse_linux_stat("42 (short) S bad"), None);
    }

    #[test]
    fn renamed_self_updated_windows_cli_stays_a_claude_candidate() {
        // Kernel image name after Claude Code's self-update rename (synthetic
        // values in the observed shape); the loader path keeps claude.exe.
        assert!(plausible_provider_name("claude.exe.old.1794000000000.4242"));
        assert!(plausible_provider_name("CLAUDE.EXE.OLD.1794000000000.4242"));
        for name in [
            "claude.exe.old",
            "claude.exe.old.1794000000000",
            "claude.exe.old.17940x.4242",
            "claude.exe.old.1.2.3",
            "claude.exe.bak.1794000000000.4242",
        ] {
            assert!(!plausible_provider_name(name), "{name}");
        }
        let loader = process("C:\\Users\\test\\.local\\bin\\claude.EXE", &["claude"]);
        assert_eq!(provider_for_process(&loader), Some(Provider::Claude));
        let renamed = process(
            "C:\\Users\\test\\.local\\bin\\claude.exe.old.1794000000000.4242",
            &["claude"],
        );
        assert_eq!(provider_for_process(&renamed), Some(Provider::Claude));
        let desktop = process(
            "C:\\Users\\test\\AppData\\Local\\AnthropicClaude\\claude.exe.old.1.2",
            &["claude"],
        );
        assert_eq!(provider_for_process(&desktop), None);
        assert!(rejected_candidate(&desktop).is_some());
        assert!(rejected_candidate(&renamed).is_none());
    }

    #[test]
    fn pid_domain_requires_matching_platform_host_and_namespace() {
        let linux = PidDomain {
            platform: "linux",
            host: Some("aaaa".into()),
            namespace: Some("pid:[4026531836]".into()),
        };
        assert!(linux.check(None).is_ok());
        assert!(linux.check(Some("linux:aaaa:pid:[4026531836]")).is_ok());
        assert!(linux.check(Some("linux:aaaa")).is_ok());
        assert_eq!(
            linux.check(Some("linux:bbbb:pid:[4026531836]")),
            Err("another machine ID")
        );
        assert_eq!(
            linux.check(Some("linux:aaaa:pid:[4026532000]")),
            Err("another PID namespace")
        );
        assert_eq!(
            linux.check(Some("win32:host")),
            Err("another operating system")
        );
        let unknown_host = PidDomain {
            host: None,
            namespace: None,
            ..linux.clone()
        };
        assert!(unknown_host.check(Some("linux:bbbb:pid:[1]")).is_ok());
        let windows = PidDomain {
            platform: "win32",
            host: Some("desktop-one".into()),
            namespace: None,
        };
        assert!(windows.check(Some("win32:DESKTOP-ONE")).is_ok());
        assert!(windows.check(Some("win32:desktop-one.example")).is_ok());
        assert_eq!(windows.check(Some("win32:laptop")), Err("another host"));
        assert!(PidDomain::default().check(Some("linux:aaaa")).is_err());
    }

    /// `command` started with its input and output piped, once it answered a
    /// line: `spawn` can return before the new program's arguments are set up.
    #[cfg(unix)]
    pub(crate) fn answering(command: &mut std::process::Command) -> std::process::Child {
        use std::io::{BufRead, Write};
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut child = loop {
            let spawned = command
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn();
            match spawned {
                // A test that forks while another writes a program it runs gives
                // its child that file open for writing until the child execs.
                Err(error)
                    if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                spawned => break spawned.unwrap(),
            }
        };
        writeln!(child.stdin.as_mut().unwrap(), "ready").unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "ready\n");
        child
    }

    /// A child of this test binary that holds `files` open until it is
    /// dropped, as an agent's process holds its session's files.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) struct Holder(std::process::Child);

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    impl Holder {
        pub(crate) fn start(files: &[&Path]) -> Self {
            use std::io::BufRead;
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "platform::tests::holder_child",
                    "--ignored",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env("TTAM_TEST_HOLD", std::env::join_paths(files).unwrap())
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            // Dropped, also when the child never answers, it ends the child.
            let mut holder = Self(child);
            let stdout = std::io::BufReader::new(holder.0.stdout.take().unwrap());
            let mut lines = stdout.lines();
            // libtest writes the test's name on the same line first.
            while !lines.next().unwrap().unwrap().ends_with("holding") {}
            holder
        }

        /// The child's PID and native creation token.
        pub(crate) fn key(&self) -> ProcessKey {
            let pid = self.0.id();
            ProcessKey {
                pid,
                started: creation_token(pid).unwrap().expect("holder is running"),
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    impl Drop for Holder {
        fn drop(&mut self) {
            // Our own child only, through its std handle.
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    // Re-executed only by `Holder::start`. Not a real test.
    #[test]
    #[ignore = "synthetic child process for the ownership tests"]
    fn holder_child() {
        let Some(files) = std::env::var_os("TTAM_TEST_HOLD") else {
            return;
        };
        let _held: Vec<std::fs::File> = std::env::split_paths(&files)
            .map(|file| std::fs::File::open(file).unwrap())
            .collect();
        println!("holding");
        let _ = std::io::stdin().read_line(&mut String::new());
    }

    #[cfg(windows)]
    #[test]
    fn a_partial_writer_scan_cannot_certify_a_process_as_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home {
            path: dir.path().into(),
            label: "synthetic".into(),
            origin: crate::model::Origin::Named,
        };
        let locks = dir.path().join("thread-writer-locks");
        std::fs::create_dir(&locks).unwrap();
        let paths = [1, 2].map(|n| {
            let path = locks.join(format!("019a0000-0000-7000-8000-00000000000{n}.lock"));
            std::fs::write(&path, "").unwrap();
            path
        });
        let holder = Holder::start(&[&paths[0], &paths[1]]);
        let mut cli = process("codex.exe", &[]);
        cli.key = holder.key();
        let mut rotation = Rotation::default();
        let mut scan = |limit| {
            windows::codex_owners(
                &home,
                std::slice::from_ref(&cli),
                &Missed::default(),
                &mut rotation,
                &AtomicBool::new(false),
                limit,
            )
        };
        for _ in 0..2 {
            let partial = scan(1);
            assert_eq!(partial.owners.len(), 1);
            assert_eq!(partial.unchecked_owners, [cli.key].into());
        }
        let full = scan(2);
        assert_eq!(full.owners.len(), 2);
        assert!(full.unchecked_owners.is_empty());
    }

    /// `program` copied to `dir` as `agy`, started with `args`, once it
    /// answered a line.
    #[cfg(target_os = "linux")]
    fn agy_like(dir: &Path, program: &str, args: &[&str]) -> std::process::Child {
        let agy = dir.join("agy");
        if !agy.exists() {
            std::fs::copy(program, &agy).unwrap();
        }
        answering(std::process::Command::new(&agy).args(args))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_scan_keeps_an_agy_process_s_empty_argument() {
        let near = std::env::current_exe().unwrap();
        let dir = tempfile::tempdir_in(near.parent().unwrap()).unwrap();
        let line = [
            "-c",
            "read x; echo \"$x\"; read y",
            "x",
            "--log-file",
            "",
            "acp",
        ];
        let mut child = agy_like(dir.path(), "/bin/sh", &line);
        let snapshot = Platform::new().scan();
        // Our own child only, through its std handle.
        let _ = child.kill();
        let _ = child.wait();
        let process = snapshot
            .processes
            .iter()
            .find(|p| p.key.pid == child.id())
            .expect("the scan lists the process");
        assert_eq!(process.args[1..], line);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kill_reads_an_agy_process_s_arguments_again_before_it_acts() {
        let near = std::env::current_exe().unwrap();
        let dir = tempfile::tempdir_in(near.parent().unwrap()).unwrap();
        let mut cli = agy_like(dir.path(), "/bin/cat", &[]);
        let mut other = agy_like(dir.path(), "/bin/cat", &["-"]);
        let key = |child: &std::process::Child| ProcessKey {
            pid: child.id(),
            started: creation_token(child.id()).unwrap().unwrap(),
        };
        let (cli_key, other_key) = (key(&cli), key(&other));
        assert_eq!(
            refusal_by_arguments_now(cli_key, Provider::Antigravity),
            None
        );
        // A collection took it for the CLI; what it runs now says otherwise.
        let target = crate::kill::Target {
            row_id: "row".into(),
            home_id: "synthetic-home".into(),
            name: "synthetic".into(),
            provider: Provider::Antigravity,
            project: None,
            process: other_key,
            started_at_ms: None,
            ends_with: crate::kill::Ends::default(),
            suspended: false,
        };
        let report = crate::kill::execute(&target, Stop::Graceful);
        assert!(
            matches!(report.outcome, Termination::Refused(why) if why.contains("not the agent's own CLI")),
            "{report:?}"
        );
        assert!(other.try_wait().unwrap().is_none(), "nothing was sent");
        // A test binary is no agy at all.
        let mut sleeper = Sleeper::start();
        assert!(refusal_by_arguments_now(sleeper.key(), Provider::Antigravity).is_some());
        assert!(sleeper.running());
        for child in [&mut cli, &mut other] {
            // Our own children only, through their std handles.
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn an_inventory_that_lists_not_even_this_process_may_have_missed_any() {
        let mut platform = Platform::new();
        let failed = platform.scan_listed(&Inventory::new());
        assert_eq!(failed.missed, Missed::All);
        assert!(failed.processes.is_empty());
        assert!(
            failed
                .diagnostics
                .iter()
                .any(|d| d.message.contains("could not be read")),
            "{:?}",
            failed.diagnostics
        );
        // One that lists this process, and no candidate, misses none.
        let taken = platform.scan_listed(&listing([]));
        assert_eq!(taken.missed, Missed::Pids(Default::default()));
    }

    /// A listed process. Only Windows' list gives its creation time.
    fn listed(name: &str, parent: Option<u32>, _created: u64) -> Listed {
        Listed {
            name: name.into(),
            parent,
            #[cfg(windows)]
            created: _created,
            #[cfg(windows)]
            rss_bytes: 0,
        }
    }

    /// An inventory of this process and of `keys`, each named as a CLI.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn listing<const N: usize>(keys: [ProcessKey; N]) -> Inventory {
        let own = (std::process::id(), listed("test-binary", None, 0));
        let listed = keys.map(|key| (key.pid, listed("claude", None, key.started)));
        listed.into_iter().chain([own]).collect()
    }

    /// The list gives a name and a parent for a PID, and another process may
    /// hold the PID by the time the scan reads it.
    #[cfg(windows)]
    #[test]
    fn a_process_that_took_a_listed_pid_over_is_missed_and_not_shown() {
        let sleepers = [Sleeper::start(), Sleeper::start()];
        let [stays, earlier] = sleepers.each_ref().map(Sleeper::key);
        let mut inventory = listing([stays, earlier]);
        inventory.get_mut(&earlier.pid).unwrap().created -= 1;
        let snapshot = Platform::new().scan_listed(&inventory);
        let shown: Vec<_> = snapshot.processes.iter().map(|p| p.key).collect();
        assert_eq!(shown, [stays]);
        assert_eq!(snapshot.missed, Missed::Pids([earlier.pid].into()));
    }

    /// The parent and the creation time are read from fields that the headers
    /// call reserved, so they are held to what the documented calls say of the
    /// same process.
    #[cfg(windows)]
    #[test]
    fn the_process_list_says_what_the_documented_calls_say() {
        let sleeper = Sleeper::start();
        let inventory = inventory();
        let listed = &inventory[&sleeper.key().pid];
        let exe = std::env::current_exe().unwrap();
        assert_eq!(Some(listed.name.as_ref()), exe.file_name());
        assert_eq!(listed.parent, Some(std::process::id()));
        assert_eq!(listed.created, sleeper.key().started);
        // The header names this field, so a size in the right unit will do.
        let mib = listed.rss_bytes / (1024 * 1024);
        assert!((1..1024).contains(&mib), "{mib} MiB");
    }

    /// A scan of every process, of which it looks at twelve: this test's own.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    #[ignore = "measures the scan of this machine's processes: run it on the release build"]
    fn cost_of_a_scan() {
        const RUNS: usize = 200;
        let sleepers: [Sleeper; 12] = std::array::from_fn(|_| Sleeper::start());
        let own = sleepers.each_ref().map(|sleeper| sleeper.key().pid);
        let mut platform = Platform::new();
        let mut scan = || {
            let mut inventory = inventory();
            let all = inventory.len();
            inventory.retain(|pid, _| own.contains(pid) || *pid == std::process::id());
            for pid in own {
                inventory.get_mut(&pid).unwrap().name = "claude".into();
            }
            let seen = platform.scan_listed(&inventory);
            assert_eq!(seen.processes.len(), own.len());
            all
        };
        let cpu_ms = || {
            let (_, reading) = identity(std::process::id()).unwrap().unwrap();
            reading.unwrap().cpu_ms
        };
        let all = scan();
        let before = cpu_ms();
        let mut times = [(); RUNS].map(|()| {
            let start = Instant::now();
            scan();
            start.elapsed().as_secs_f64() * 1_000.0
        });
        let used = cpu_ms() - before;
        times.sort_unstable_by(f64::total_cmp);
        println!(
            "{all} processes, {RUNS} scans: median {:.1} ms, 90th percentile {:.1} ms, CPU {:.1} ms a scan",
            times[RUNS / 2],
            times[RUNS * 9 / 10],
            used as f64 / RUNS as f64,
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_busy_process_shows_about_one_core_and_an_idle_one_about_none() {
        let idle = Sleeper::start();
        let busy = Sleeper::spinning();
        let keys = [busy.key(), idle.key()];
        let inventory = listing(keys);
        let mut platform = Platform::new();
        let mut rates = || {
            let snapshot = platform.scan_listed(&inventory);
            keys.map(|key| {
                let process = snapshot.processes.iter().find(|p| p.key == key);
                process.expect("the scan lists both children").cpu_percent
            })
        };
        assert_eq!(rates(), [None, None]);
        // One spinning thread uses at most one core, and most of one
        // whenever the machine has one to give. On a loaded machine it gets
        // less for a while, so the test waits for such a second; a rate in
        // another unit, or over all cores, never falls inside.
        let mut seen = Vec::new();
        let found = (0..20).any(|_| {
            std::thread::sleep(Duration::from_secs(1));
            let [busy, idle] = rates().map(|rate| rate.expect("a later scan has a rate"));
            seen.push((busy, idle));
            (50.0..=110.0).contains(&busy) && idle < 5.0
        });
        assert!(found, "busy and idle child, per second: {seen:?}");
        assert!(seen.iter().all(|(busy, _)| *busy <= 110.0), "{seen:?}");
    }

    /// The arguments a scan keeps for a codex process from `read`, and what
    /// kill says of its row.
    fn codex_kill_check(
        key: ProcessKey,
        read: std::io::Result<(u64, Vec<std::ffi::OsString>)>,
    ) -> (
        Vec<String>,
        Result<crate::kill::Target, crate::kill::Refusal>,
    ) {
        let process = ProcessInfo {
            key,
            args: arguments_of(key, read),
            ..process("/synthetic/bin/codex", &[])
        };
        let mut row = crate::kill::test_support::row(
            "codex",
            "abcdef00-0000-4000-8000-00000000000b",
            key.pid,
            None,
            crate::model::RowKind::Session,
        );
        row.provider = Provider::Codex;
        row.owner = key;
        let mut snapshot = crate::model::Snapshot::empty();
        snapshot.agents.push(row);
        snapshot.owners.insert(key, owner_process(&process));
        (
            process.args,
            crate::kill::check_row(&snapshot, "codex", &[]),
        )
    }

    const CODEX_KEY: ProcessKey = ProcessKey {
        pid: 4242,
        started: 133_000_000_000_000_000,
    };

    fn check_codex_args(args: &[&str]) -> Result<crate::kill::Target, crate::kill::Refusal> {
        let words = args.iter().map(std::ffi::OsString::from).collect();
        codex_kill_check(CODEX_KEY, Ok((CODEX_KEY.started, words))).1
    }

    #[test]
    fn a_codex_flag_cannot_consume_the_command_that_follows_it() {
        for flag in [
            "--yolo",
            "--dangerously-bypass-approvals-and-sandbox",
            "--no-alt-screen",
            "--search",
            "--oss",
            "--worktree",
            "--not-so-yolo",
        ] {
            let args = ["codex", flag, "exec", "--color", "never", "fix the tests"];
            assert!(check_codex_args(&args).is_ok(), "{args:?}");
        }
        for args in [
            &["codex", "--yolo", "exec", "fix"][..],
            &[
                "codex",
                "--yolo",
                "exec",
                "--color",
                "auto",
                "--json",
                "fix the tests",
            ],
            &["codex", "--yolo", "exec", "-o", "out", "fix the tests"],
            &["codex", "--yolo", "resume", "--last", "continue"],
            &["codex", "--yolo", "fork", "--last", "continue"],
            &["codex", "-mexample", "exec", "app-server"],
        ] {
            assert!(check_codex_args(args).is_ok(), "{args:?}");
        }
    }

    #[test]
    fn image_arguments_can_include_the_name_of_a_codex_command() {
        for option in ["--image", "-i", "--new-option"] {
            let args = ["codex", option, "one.png", "exec", "--yolo", "app-server"];
            assert!(check_codex_args(&args).is_err(), "{args:?}");
            let args = [
                "codex",
                option,
                "a.png",
                "b.png",
                "e",
                "-m",
                "m",
                "app-server",
            ];
            assert!(check_codex_args(&args).is_err(), "{args:?}");
            // An intervening flag ends the list. This time app-server is the prompt.
            let args = [
                "codex",
                option,
                "a.png",
                "b.png",
                "--search",
                "exec",
                "app-server",
            ];
            assert!(check_codex_args(&args).is_ok(), "{args:?}");
        }
    }

    #[test]
    fn a_possible_codex_option_value_cannot_certify_a_cli_process() {
        for word in ["exec", "e", "resume", "fork"] {
            for server in ["app-server", "mcp-server", "some-future-host"] {
                let result = check_codex_args(&["codex", "--new-option", word, server]);
                assert!(
                    matches!(result, Err(crate::kill::Refusal::Unverified(..))),
                    "{word} before {server}: {result:?}"
                );
            }
        }
        assert!(
            check_codex_args(&["codex", "-z", "exec", "--profile", "work", "app-server"]).is_err()
        );
        assert!(check_codex_args(&["codex", "--opt", "e", "--another", "fork", "daemon"]).is_err());
        assert!(check_codex_args(&["codex", "--opt", "exec", "--yolo", "app-server"]).is_err());
        // A prompt can itself be the name of a server.
        for args in [
            &["codex", "exec", "app-server"][..],
            &["codex", "--profile", "exec", "resume", "app-server"],
            &["codex", "--new-option=value", "exec", "app-server"],
            &["codex", "--image=one.png", "exec", "app-server"],
            &["codex", "--new-flag", "exec", "fix the tests"],
            &["codex", "--new-flag", "exec", "--", "app-server"],
        ] {
            assert!(check_codex_args(args).is_ok(), "{args:?}");
        }
    }

    #[test]
    fn an_ambiguous_codex_process_is_neither_a_known_cli_nor_a_known_helper() {
        use crate::model::VerdictStatus;
        use crate::providers::codex::unowned;

        for args in [
            &["codex", "--new-option", "exec", "daemon"][..],
            &["codex", "--new-option", "daemon", "app-server"],
            // These server words might still be inside a list of values.
            &["codex", "--some-future-option", "Some_Value", "mcp-server"],
            &["codex", "-i", "one.png", "two.png", "mcp-server"],
        ] {
            let candidate = process("codex", args);
            assert_eq!(owner_process(&candidate).role, ProcessRole::Unknown);
            assert!(check_codex_args(args).is_err(), "{args:?}");
            assert_eq!(process_label(&candidate), "Codex process");
            let verdict = unowned(&candidate, None);
            assert_eq!(verdict.status, VerdictStatus::Unknown);
            assert!(!verdict.reason.contains("daemon"));
        }
        let helper = process("codex", &["codex", "daemon"]);
        assert_eq!(unowned(&helper, None).status, VerdictStatus::Rejected);
    }

    #[test]
    fn arguments_read_from_another_process_on_the_pid_are_not_known_and_kill_refuses() {
        let key = CODEX_KEY;
        // The arguments a CLI shows, read from a process that held the PID
        // before this one, a server perhaps.
        let cli = || vec![std::ffi::OsString::from("codex")];
        let earlier = key.started - 10_000;
        let (args, own) = codex_kill_check(key, Ok((key.started, cli())));
        assert_eq!(args, ["codex"]);
        assert!(own.is_ok(), "{own:?}");
        for read in [
            Ok((earlier, cli())),
            Err(std::io::Error::other("synthetic: not readable")),
        ] {
            let (args, refused) = codex_kill_check(key, read);
            assert!(args.is_empty(), "{args:?}");
            assert_eq!(refused.unwrap_err().brief(), "process mode not known");
        }
    }

    /// The working directory decides a relative provider home and the
    /// project a row shows.
    #[test]
    fn a_working_directory_read_from_another_process_on_the_pid_is_not_known() {
        let key = CODEX_KEY;
        let read = |created| Ok((created, PathBuf::from("/synthetic/project")));
        assert_eq!(
            of_process(key, read(key.started)),
            Some(PathBuf::from("/synthetic/project"))
        );
        assert_eq!(of_process(key, read(key.started - 1)), None);
        assert_eq!(
            of_process::<PathBuf>(key, Err(std::io::Error::other("synthetic"))),
            None
        );
    }

    /// A process can rewrite its command line so that the counted string
    /// holds a NUL: a split up to it would take a server for a CLI.
    #[cfg(windows)]
    #[test]
    fn a_command_line_with_a_nul_inside_is_not_known_and_kill_refuses() {
        let key = CODEX_KEY;
        let line: Vec<u16> = "codex\0 app-server".encode_utf16().collect();
        let (args, refused) = codex_kill_check(
            key,
            windows::split_command_line(&line).map(|args| (key.started, args)),
        );
        assert!(args.is_empty(), "{args:?}");
        assert_eq!(refused.unwrap_err().brief(), "process mode not known");
        let whole: Vec<u16> = "codex app-server".encode_utf16().collect();
        let (args, _) = codex_kill_check(
            key,
            windows::split_command_line(&whole).map(|args| (key.started, args)),
        );
        assert_eq!(args, ["codex", "app-server"]);
    }

    /// The read gives a C runtime's split, an empty argument included.
    #[cfg(windows)]
    #[test]
    fn a_process_s_arguments_and_working_directory_are_read_with_its_creation_time() {
        let extra = ["", "two words", r#"a "quoted" one"#];
        let near = std::env::current_exe().unwrap();
        let dir = tempfile::tempdir_in(near.parent().unwrap()).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "platform::tests::sleeper_child",
                "--ignored",
                "--test-threads=1",
            ])
            .args(extra)
            .current_dir(dir.path())
            .env("TTAM_TEST_SLEEPER", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let started = creation_token(pid).unwrap().expect("sleeper is running");
        let read = windows::arguments(pid);
        let directory = windows::working_directory(pid);
        // Our own child only, through its std handle.
        let _ = child.kill();
        let _ = child.wait();
        let (created, args) = read.unwrap();
        assert_eq!(created, started);
        let args: Vec<_> = args.iter().map(|arg| arg.to_str().unwrap()).collect();
        assert_eq!(
            args[1..],
            [
                "--exact",
                "platform::tests::sleeper_child",
                "--ignored",
                "--test-threads=1",
                "",
                "two words",
                r#"a "quoted" one"#
            ]
        );
        let (created, directory) = directory.unwrap();
        assert_eq!(created, started);
        assert_eq!(
            std::fs::canonicalize(directory).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
        // The PID may hold another process by now, never this one.
        assert!(!matches!(windows::arguments(pid), Ok((created, _)) if created == started));
        assert!(!matches!(windows::working_directory(pid), Ok((created, _)) if created == started));
    }

    /// A process can rewrite its command line, so one the scan took for the
    /// CLI may show a server's arguments by the time kill acts. The test
    /// binary, linked as `codex.exe`, runs the sleeper as a Codex CLI (its
    /// first word, the test's name, is no subcommand) and, with
    /// `app-server` first, as a Codex server.
    #[cfg(windows)]
    #[test]
    fn kill_reads_a_codex_process_s_arguments_again_before_it_acts() {
        let near = std::env::current_exe().unwrap();
        let dir = tempfile::tempdir_in(near.parent().unwrap()).unwrap();
        let codex = dir.path().join("codex.exe");
        std::fs::hard_link(&near, &codex).unwrap();
        let start = |first: &[&str]| {
            std::process::Command::new(&codex)
                .args(first)
                .args([
                    "platform::tests::sleeper_child",
                    "--exact",
                    "--ignored",
                    "--test-threads=1",
                ])
                .env("TTAM_TEST_SLEEPER", "1")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        };
        let mut cli = start(&[]);
        let mut server = start(&["app-server"]);
        let key = |child: &std::process::Child| ProcessKey {
            pid: child.id(),
            started: creation_token(child.id()).unwrap().unwrap(),
        };
        let (cli_key, server_key) = (key(&cli), key(&server));
        assert_eq!(refusal_by_arguments_now(cli_key, Provider::Codex), None);
        // A collection took it for the CLI; what it shows now says otherwise.
        let target = crate::kill::Target {
            row_id: "row".into(),
            home_id: "synthetic-home".into(),
            name: "synthetic".into(),
            provider: Provider::Codex,
            project: None,
            process: server_key,
            started_at_ms: None,
            ends_with: crate::kill::Ends::default(),
            suspended: false,
        };
        let report = crate::kill::execute(&target, Stop::Forced);
        assert!(
            matches!(report.outcome, Termination::Refused(why) if why.contains("not the agent's own CLI")),
            "{report:?}"
        );
        assert!(server.try_wait().unwrap().is_none(), "nothing was sent");
        // A test binary under its own name is no codex at all.
        let mut sleeper = Sleeper::start();
        assert!(refusal_by_arguments_now(sleeper.key(), Provider::Codex).is_some());
        assert!(sleeper.running());
        for child in [&mut cli, &mut server] {
            // Our own children only, through their std handles.
            let _ = child.kill();
            let _ = child.wait();
        }
        // The test runner takes exec as the value of --skip. TTAM cannot
        // know whether it names a command or belongs to the option.
        let mut ambiguous = start(&["--skip", "exec", "app-server"]);
        let refusal = refusal_by_arguments_now(key(&ambiguous), Provider::Codex);
        let alive = ambiguous.try_wait().unwrap().is_none();
        let _ = ambiguous.kill();
        let _ = ambiguous.wait();
        assert!(alive && refusal.is_some(), "{refusal:?}");
    }

    // Re-executed only by `Sleeper::spinning`. Not a real test.
    #[test]
    #[ignore = "synthetic busy child process for the CPU rate test"]
    fn spinner_child() {
        if std::env::var_os("TTAM_TEST_SPINNER").is_some() {
            println!("spinning");
            let until = Instant::now() + Duration::from_secs(60);
            while Instant::now() < until {
                std::hint::spin_loop();
            }
        }
    }

    // Re-executed only by a sleeper. Not a real test.
    #[test]
    #[ignore = "synthetic child process for the termination tests"]
    fn sleeper_child() {
        sleep_as_child();
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    type EnvironmentRead = std::io::Result<Vec<Option<std::ffi::OsString>>>;

    /// A sleeper with the given environment changes, and a reader of its
    /// environment.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn sleeper_with(
        env: &[(String, std::ffi::OsString)],
    ) -> (std::process::Child, impl Fn(&[&str]) -> EnvironmentRead) {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "platform::tests::sleeper_child",
                "--ignored",
                "--test-threads=1",
            ])
            .env("TTAM_TEST_SLEEPER", "1")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let read = move |names: &[&str]| {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                unix_backend::environment_variables(pid, names)
            }
            #[cfg(windows)]
            {
                windows::environment_variables(pid, names)
            }
        };
        (child, read)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_running_process_environment_gives_exactly_the_named_variables() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("synthetic-codex-home");
        let user = tmp.path().join("synthetic-user");
        // Variables that sort before the wanted ones, so the read crosses
        // several pages first.
        let mut env: Vec<(String, std::ffi::OsString)> = (0..8)
            .map(|n| (format!("AAA_TTAM_FILL_{n}"), "x".repeat(20_000).into()))
            .collect();
        env.push(("codex_home".into(), home.clone().into_os_string()));
        env.push(("HOME".into(), user.clone().into_os_string()));
        env.push(("USERPROFILE".into(), user.clone().into_os_string()));
        let (mut child, read) = sleeper_with(&env);
        // A process still inside exec is not readable yet: wait for it.
        let began = std::time::Instant::now();
        while read(&["TTAM_TEST_SLEEPER"]).is_err()
            && began.elapsed() < std::time::Duration::from_secs(5)
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Linux names are case-sensitive, Windows names are not.
        let codex = if cfg!(windows) {
            "CODEX_HOME"
        } else {
            "codex_home"
        };
        let values = read(&[codex, "CLAUDE_CONFIG_DIR", "HOME"]).ok();
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(
            values,
            Some(vec![
                Some(home.into_os_string()),
                None,
                Some(user.into_os_string())
            ])
        );
        // A process that is gone has no readable environment.
        assert!(read(&["CODEX_HOME"]).is_err());
    }

    /// macOS refuses to start a process with an environment this large.
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn an_environment_beyond_the_read_limit_is_not_read() {
        // About 1.2 MB on Linux and 2.4 MB of UTF-16 on Windows.
        let env: Vec<(String, std::ffi::OsString)> = (0..40)
            .map(|n| (format!("TTAM_FILL_{n:02}"), "y".repeat(30_000).into()))
            .collect();
        let (mut child, read) = sleeper_with(&env);
        // Once the process has its environment, it is refused for its size.
        let began = std::time::Instant::now();
        let mut refused = false;
        while !refused && began.elapsed() < std::time::Duration::from_secs(5) {
            match read(&["TTAM_TEST_SLEEPER"]) {
                Err(error) => refused = error.to_string().contains("read limit"),
                Ok(values) => panic!("read beyond the limit: {}", values.len()),
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
        assert!(refused);
    }

    #[test]
    fn a_provider_finds_its_default_home_in_its_own_home_directory() {
        let user = |path: &str| Some(std::ffi::OsString::from(path));
        let profile = || Some(PathBuf::from("C:\\Users\\token-user"));
        let absolute = if cfg!(windows) {
            "C:\\Users\\other"
        } else {
            "/home/other"
        };
        for provider in [Provider::Claude, Provider::Codex] {
            // Linux: HOME, else unknown (the password database is not read).
            assert_eq!(
                default_base(provider, false, user(absolute), || None),
                Some(PathBuf::from(absolute))
            );
            assert_eq!(default_base(provider, false, None, profile), None);
            assert_eq!(
                default_base(provider, false, user("relative"), profile),
                None
            );
        }
        // Windows: Claude Code follows USERPROFILE, else the profile folder.
        assert_eq!(
            default_base(Provider::Claude, true, user(absolute), profile),
            Some(PathBuf::from(absolute))
        );
        assert_eq!(
            default_base(Provider::Claude, true, None, profile),
            profile()
        );
        // Codex takes the profile folder whatever USERPROFILE says.
        assert_eq!(
            default_base(Provider::Codex, true, user(absolute), profile),
            profile()
        );
        assert_eq!(default_base(Provider::Codex, true, None, || None), None);
        // The default home is then in that directory, not in ttam's.
        let base = PathBuf::from(absolute);
        assert_eq!(
            crate::homes::process_home(Provider::Claude, None, None, Some(&base)),
            Some(base.join(".claude"))
        );
        assert_eq!(
            crate::homes::process_home(Provider::Claude, None, None, None),
            None
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_process_home_that_does_not_exist_yet_is_read_again_until_it_does() {
        let tmp = tempfile::tempdir().unwrap();
        // A copy of this test binary under a Codex name, so the scan takes
        // it for Codex, with a home that does not exist yet.
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let home = tmp.path().join("later").join("codex-home");
        let spawn = || {
            std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "platform::tests::sleeper_child",
                    "--ignored",
                    "--test-threads=1",
                ])
                .env("TTAM_TEST_SLEEPER", "1")
                .env("CODEX_HOME", &home)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
        };
        // A process another test forks while the copy is written holds the
        // copy open for writing until its own exec, and Linux refuses to
        // run a file open for writing.
        let began = std::time::Instant::now();
        let mut child = loop {
            match spawn() {
                Err(error)
                    if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && began.elapsed() < std::time::Duration::from_secs(10) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                spawned => break spawned.unwrap(),
            }
        };
        let pid = child.id();
        let mut platform = Platform::new();
        let home_of = |platform: &mut Platform| {
            let began = std::time::Instant::now();
            loop {
                let found = platform
                    .scan()
                    .processes
                    .into_iter()
                    .find(|p| p.key.pid == pid)
                    .and_then(|p| p.provider_home);
                if found.is_some() || began.elapsed() > std::time::Duration::from_secs(5) {
                    return found;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        let before = home_of(&mut platform);
        // It appears, as a link to a directory elsewhere.
        let real = tmp.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(home.parent().unwrap()).unwrap();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real, &home).is_ok();
        #[cfg(windows)]
        let linked = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&home)
            .arg(&real)
            .stdout(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        let after = home_of(&mut platform);
        let _ = child.kill();
        let _ = child.wait();
        use crate::model::ProcessHome::{Resolved, Spelled};
        assert_eq!(before, Some(Spelled(home)));
        assert!(linked);
        assert_eq!(after, Some(Resolved(std::fs::canonicalize(&real).unwrap())));
    }

    /// TTAM's own usage query is told by the marker in its environment,
    /// never by its name or command line, in whichever TTAM scans it: a
    /// Claude Code with the same name and arguments and another value of
    /// the variable is an
    /// agent candidate.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_process_with_the_usage_query_marker_is_never_an_agent_candidate() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join(if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        });
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let spawn = |marked: bool| {
            let mut command = std::process::Command::new(&exe);
            command
                .args([
                    "--exact",
                    "platform::tests::sleeper_child",
                    "--ignored",
                    "--test-threads=1",
                ])
                .env("TTAM_TEST_SLEEPER", "1")
                // Another value of the variable is not TTAM's mark.
                .env(
                    USAGE_QUERY_VARIABLE,
                    if marked { USAGE_QUERY_MARK } else { "0" },
                )
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            // As above: Linux refuses to run a copy that a concurrently
            // forked process still holds open for writing.
            let began = std::time::Instant::now();
            loop {
                match command.spawn() {
                    Err(error)
                        if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                            && began.elapsed() < std::time::Duration::from_secs(10) =>
                    {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    spawned => break spawned.unwrap(),
                }
            }
        };
        let mut query = spawn(true);
        let mut session = spawn(false);
        let (query_pid, session_pid) = (query.id(), session.id());
        let mut platform = Platform::new();
        let began = std::time::Instant::now();
        let scan = loop {
            let scan = platform.scan();
            let seen = |pid| {
                scan.processes
                    .iter()
                    .chain(&scan.usage_queries)
                    .any(|p| p.key.pid == pid)
            };
            // A process whose environment is not readable yet is a
            // candidate until it is.
            let settled =
                seen(session_pid) && scan.usage_queries.iter().any(|p| p.key.pid == query_pid);
            if settled || began.elapsed() > std::time::Duration::from_secs(5) {
                break scan;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        // A later scan keeps what it read.
        let again = platform.scan();
        for child in [&mut query, &mut session] {
            let _ = child.kill();
            let _ = child.wait();
        }
        for scan in [scan, again] {
            let pids = |list: &[ProcessInfo]| -> Vec<u32> {
                list.iter()
                    .map(|p| p.key.pid)
                    .filter(|pid| [query_pid, session_pid].contains(pid))
                    .collect()
            };
            assert_eq!(pids(&scan.usage_queries), [query_pid]);
            assert_eq!(pids(&scan.processes), [session_pid]);
        }
    }

    /// Check, then end, as `kill` does.
    fn terminate(key: ProcessKey, stop: Stop, wait: std::time::Duration) -> TerminateReport {
        arm(key).map_or_else(|refused| refused, |armed| armed.end(stop, wait))
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn terminate_ends_exactly_the_spawned_child() {
        let mut sleeper = Sleeper::start();
        let key = sleeper.key();
        let report = terminate(key, Stop::Graceful, std::time::Duration::from_secs(10));
        assert_eq!(report.outcome, Termination::Ended, "{report:?}");
        #[cfg(windows)]
        assert_eq!(report.method, "process handle");
        #[cfg(target_os = "linux")]
        assert_eq!(report.method, "pidfd");
        #[cfg(target_os = "macos")]
        assert_eq!(report.method, "audit token");
        sleeper.assert_ended_by_us();
    }

    /// `script` run by `/bin/sh`, once it echoed the line [`answering`]
    /// writes. Its input stays open, so a `read` in it waits until the test
    /// writes.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn shell(script: &str) -> (std::process::Child, ProcessKey) {
        let child = answering(std::process::Command::new("/bin/sh").args(["-c", script]));
        let key = ProcessKey {
            pid: child.id(),
            started: creation_token(child.id()).unwrap().unwrap(),
        };
        (child, key)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_graceful_stop_the_process_ignores_is_sent_and_a_forced_one_ends_it() {
        use std::os::unix::process::ExitStatusExt;
        let (mut child, key) = shell("trap '' TERM; read x; echo \"$x\"; read y");
        let report = terminate(key, Stop::Graceful, Duration::from_millis(300));
        assert_eq!(report.outcome, Termination::Sent, "{report:?}");
        assert!(child.try_wait().unwrap().is_none());
        let report = terminate(key, Stop::Forced, Duration::from_secs(10));
        assert_eq!(report.outcome, Termination::Ended, "{report:?}");
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_process_that_ends_between_the_check_and_the_action_is_already_gone() {
        let mut sleeper = Sleeper::start();
        let armed = arm(sleeper.key()).unwrap_or_else(|report| panic!("{report:?}"));
        // Our own child, through its std handle, which also reaps it.
        sleeper.0.kill().unwrap();
        sleeper.0.wait().unwrap();
        let report = armed.end(Stop::Forced, Duration::ZERO);
        assert_eq!(report.outcome, Termination::AlreadyGone, "{report:?}");
    }

    /// An exec keeps the PID and the creation time. On macOS it changes the
    /// audit token, so the program started after the check is not signalled.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_program_started_after_the_check_is_not_signalled() {
        use std::io::Write;
        let (mut child, key) = shell("read x; echo \"$x\"; read y; exec /bin/sleep 30");
        let armed = arm(key).unwrap_or_else(|report| panic!("{report:?}"));
        writeln!(child.stdin.as_mut().unwrap(), "go").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while macos::executable(key.pid).unwrap() != Path::new("/bin/sleep") {
            assert!(
                std::time::Instant::now() < deadline,
                "the shell did not exec"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(creation_token(key.pid).unwrap(), Some(key.started));
        let report = armed.end(Stop::Forced, Duration::ZERO);
        let Termination::Failed(why) = &report.outcome else {
            panic!("{report:?}");
        };
        assert!(
            why.contains("another program") && why.contains("Nothing was sent"),
            "{why}"
        );
        std::thread::sleep(Duration::from_millis(100));
        assert!(child.try_wait().unwrap().is_none(), "nothing was sent");
        // Our own child only, through its std handle.
        let _ = child.kill();
        let _ = child.wait();
    }

    /// A Claude process that runs another program now is no Claude CLI, on
    /// the systems where a process can exec.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn kill_reads_a_claude_process_s_executable_again_before_it_acts() {
        let cli = Sleeper::claude(Sleeper::CHILD);
        assert_eq!(refusal_by_arguments_now(cli.key(), Provider::Claude), None);
        // A test binary is no claude at all.
        let mut sleeper = Sleeper::start();
        let target = crate::kill::Target {
            row_id: "row".into(),
            home_id: "synthetic-home".into(),
            name: "synthetic".into(),
            provider: Provider::Claude,
            project: None,
            process: sleeper.key(),
            started_at_ms: None,
            ends_with: crate::kill::Ends::default(),
            suspended: false,
        };
        let report = crate::kill::execute(&target, Stop::Forced);
        assert!(
            matches!(report.outcome, Termination::Refused(why) if why.contains("not the agent's own CLI")),
            "{report:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
        assert!(sleeper.running(), "nothing was sent");
    }

    /// After the check, a read that finds the PID without the process it
    /// names refuses: the handle armed before it is not used.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_read_again_that_cannot_confirm_the_process_refuses() {
        let mut sleeper = Sleeper::start();
        let key = sleeper.key();
        for provider in [Provider::Codex, Provider::Antigravity] {
            let why = refusal_by_arguments_now(
                ProcessKey {
                    started: key.started + 1,
                    ..key
                },
                provider,
            );
            assert!(
                why.is_some_and(|why| why.contains("not confirmed")),
                "{why:?}"
            );
        }
        assert!(sleeper.running());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminate_without_pidfd_sends_nothing_and_says_why() {
        // The spawned sleeper's own key: even a wrong refusal path could only
        // reach this child.
        let mut sleeper = Sleeper::start();
        let key = sleeper.key();
        let Err(report) = linux::arm(key, false) else {
            panic!("armed without a pidfd");
        };
        let Termination::Failed(why) = &report.outcome else {
            panic!("{report:?}");
        };
        assert!(
            why.contains("pidfd") && why.contains("Nothing was sent"),
            "{why}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(sleeper.running());
        // A normal host or WSL mounts the /proc of this PID namespace.
        assert!(linux::proc_is_own_namespace());
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn terminate_refuses_a_wrong_creation_token_and_sends_nothing() {
        let mut sleeper = Sleeper::start();
        let key = sleeper.key();
        for started in [key.started + 1, key.started - 1] {
            let report = terminate(
                ProcessKey { started, ..key },
                Stop::Forced,
                std::time::Duration::ZERO,
            );
            assert_eq!(report.outcome, Termination::IdentityChanged);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(sleeper.running());
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn terminate_reports_a_process_that_already_ended() {
        let mut sleeper = Sleeper::start();
        let key = sleeper.key();
        sleeper.0.kill().unwrap();
        sleeper.0.wait().unwrap();
        // Windows: the std handle keeps the PID from being reused.
        let report = terminate(key, Stop::Forced, std::time::Duration::ZERO);
        assert_eq!(report.outcome, Termination::AlreadyGone, "{report:?}");
    }

    #[test]
    fn terminate_never_signals_reserved_pids_this_monitor_or_its_ancestors() {
        let lineage = monitor_lineage().expect("process tree is readable");
        assert_eq!(lineage[0], std::process::id());
        assert!(lineage.len() >= 2, "the test runner has a parent");
        // Wrong creation tokens throughout: if the guard failed, the
        // identity check would still refuse instead of acting.
        for pid in [0, 1, u32::MAX, i32::MAX as u32 + 1, lineage[0], lineage[1]]
            .into_iter()
            .chain(lineage.iter().copied())
        {
            let report = terminate(
                ProcessKey { pid, started: 1 },
                Stop::Graceful,
                std::time::Duration::ZERO,
            );
            assert!(
                matches!(report.outcome, Termination::Refused(_)),
                "pid {pid}: {report:?}"
            );
        }
        assert_eq!(
            protected(lineage[1], Some(&lineage)),
            Some("an ancestor of this monitor")
        );
        assert_eq!(
            protected(std::process::id(), Some(&lineage)),
            Some("this monitor's own process")
        );
        assert!(protected(lineage[1], None).is_some());
        assert_eq!(protected(4_000_000, Some(&[])), None);
    }

    /// A refresh that fails lists no process at all, so the inventory says
    /// nothing of this monitor's parents.
    #[test]
    fn an_inventory_without_this_monitor_gives_no_lineage_and_terminate_refuses() {
        let own = 4242;
        assert_eq!(lineage_in(own, |_| None), None);
        assert_eq!(
            protected(17, lineage_in(own, |_| None).as_deref()),
            Some("not checked: this monitor's ancestors could not be read")
        );
        // A parent that is not listed itself ends the lineage there.
        let listed = |pid| match pid {
            4242 => Some(Some(17)),
            17 => Some(Some(5)),
            _ => None,
        };
        assert_eq!(lineage_in(own, listed), Some(vec![4242, 17, 5]));
    }

    /// A reading of `cpu_ms` taken `after_ms` after `start`.
    fn cpu_reading(start: Instant, cpu_ms: u64, after_ms: u64) -> Option<CpuReading> {
        Some(CpuReading {
            cpu_ms,
            at: start + Duration::from_millis(after_ms),
        })
    }

    #[test]
    fn the_cpu_rate_is_the_cpu_time_used_over_the_wall_time_between_readings() {
        let start = Instant::now();
        let reading = |cpu_ms, after_ms| cpu_reading(start, cpu_ms, after_ms);
        let first = reading(10_000, 0);
        // 1.5 s of CPU time over 3 s is half a core; 6 s is two cores.
        assert_eq!(cpu_rate(first, reading(11_500, 3_000)).0, Some(50.0));
        assert_eq!(cpu_rate(first, reading(16_000, 3_000)).0, Some(200.0));
        assert_eq!(cpu_rate(first, reading(10_000, 3_000)).0, Some(0.0));
        let later = reading(11_500, 3_000);
        assert_eq!(cpu_rate(first, later).1, later);
    }

    #[test]
    fn a_cpu_rate_without_two_good_readings_is_unknown() {
        let start = Instant::now();
        let reading = |cpu_ms, after_ms| cpu_reading(start, cpu_ms, after_ms);
        let first = reading(10_000, 0);
        assert_eq!(cpu_rate(None, first), (None, first));
        assert_eq!(cpu_rate(None, None), (None, None));
        // No wall time, or too little, keeps the earlier reading, so the
        // next rate covers the whole time since.
        for after_ms in [0, 50] {
            assert_eq!(cpu_rate(first, reading(10_100, after_ms)), (None, first));
        }
        let later = reading(10_000, 3_000);
        assert_eq!(cpu_rate(later, first), (None, later));
    }

    #[test]
    fn a_bad_cpu_reading_is_neither_shown_nor_measured_from() {
        let start = Instant::now();
        let reading = |cpu_ms, after_ms| cpu_reading(start, cpu_ms, after_ms);
        // A lower counter: the good reading stays.
        for bad in [reading(0, 1_000), reading(59_999, 1_000)] {
            let (rate, kept) = cpu_rate(reading(60_000, 0), bad);
            assert_eq!(rate, None);
            // 100 ms of CPU time over the 2 s since the good reading.
            assert_eq!(cpu_rate(kept, reading(60_100, 2_000)).0, Some(5.0));
        }
        // A read that failed starts again: the next reading shows no rate,
        // however long the process went unread, and the one after it does.
        let (rate, kept) = cpu_rate(reading(60_000, 0), None);
        assert_eq!((rate, kept), (None, None));
        let (rate, kept) = cpu_rate(kept, reading(60_100, 3_600_000));
        assert_eq!(rate, None);
        assert_eq!(cpu_rate(kept, reading(60_200, 3_602_000)).0, Some(5.0));
    }
}
