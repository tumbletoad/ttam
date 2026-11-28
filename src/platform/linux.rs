use super::{
    CpuReading, FileOwners, Holders, Stop, TerminateReport, Termination, creation_token,
    parse_linux_stat, provider_for_process, rollout_session, writer_session,
};
use crate::model::{
    Diagnostic, Home, Missed, OwnershipResult, ProcessInfo, ProcessKey, Provider, SessionOwner,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_CANDIDATES: usize = 512;
#[cfg(not(test))]
const MAX_FDS_PER_PROCESS: usize = 8_192;
#[cfg(not(test))]
const MAX_TOTAL_FDS: usize = 32_768;
/// Small enough that a test reaches them, and room for what a test holds.
#[cfg(test)]
const MAX_FDS_PER_PROCESS: usize = 128;
#[cfg(test)]
const MAX_TOTAL_FDS: usize = 256;
const MAX_OWNERS: usize = 4_096;

/// The largest process environment read. Linux bounds it too, by the
/// argument and environment limit at exec.
const ENVIRON_MAX: usize = 1024 * 1024;

/// The named variables of a process's environment as it was at exec, from
/// `/proc/<pid>/environ`, in the order of `names`. Only those values leave
/// this function. An environment larger than [`ENVIRON_MAX`] is an error
/// rather than a guess.
pub(super) fn environment_variables(
    pid: u32,
    names: &[&str],
) -> io::Result<Vec<Option<std::ffi::OsString>>> {
    use std::os::unix::ffi::OsStringExt;
    let mut bytes = Vec::new();
    fs::File::open(format!("/proc/{pid}/environ"))?
        .take(ENVIRON_MAX as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > ENVIRON_MAX {
        return Err(io::Error::other(
            "process environment exceeds the read limit",
        ));
    }
    // Empty while the process is still inside exec: the new image's
    // environment is set up after its name and memory are in place.
    if bytes.is_empty() {
        return Err(io::Error::other("process environment is not set up yet"));
    }
    Ok(names
        .iter()
        .map(|name| {
            environment_value(&bytes, name)
                .map(|value| std::ffi::OsString::from_vec(value.to_vec()))
        })
        .collect())
}

/// The largest argument list read, as large as an environment.
const ARGUMENTS_MAX: usize = ENVIRON_MAX;

/// A process's arguments from `/proc/<pid>/cmdline`, every one, an empty one
/// too. Inside exec a read gives none or a mix of the old and the new list,
/// so the list counts only when a second read gives it again. A list larger
/// than [`ARGUMENTS_MAX`], none, and two that differ are an error rather
/// than a guess.
pub(super) fn arguments(pid: u32) -> io::Result<Vec<std::ffi::OsString>> {
    let read = || -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        fs::File::open(format!("/proc/{pid}/cmdline"))?
            .take(ARGUMENTS_MAX as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > ARGUMENTS_MAX {
            return Err(io::Error::other("process arguments exceed the read limit"));
        }
        Ok(bytes)
    };
    let bytes = read()?;
    if read()? != bytes {
        return Err(io::Error::other("process arguments are changing"));
    }
    split_arguments(&bytes).ok_or_else(|| io::Error::other("process arguments are not set up"))
}

/// Arguments that end in NUL. A process may write over its own, so the last
/// one need not end in one.
fn split_arguments(bytes: &[u8]) -> Option<Vec<std::ffi::OsString>> {
    use std::os::unix::ffi::OsStringExt;
    if bytes.is_empty() {
        return None;
    }
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    Some(
        bytes
            .split(|byte| *byte == 0)
            .map(|argument| std::ffi::OsString::from_vec(argument.to_vec()))
            .collect(),
    )
}

/// `command` started with its input and output piped, once it answered a
/// line: `spawn` can return before the new program's arguments are set up.
#[cfg(test)]
pub(super) fn answering(command: &mut std::process::Command) -> std::process::Child {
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
                if error.kind() == io::ErrorKind::ExecutableFileBusy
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

/// The executable `/proc/<pid>/exe` names, without the mark Linux adds once
/// the file was replaced or removed.
pub(super) fn executable(pid: u32) -> io::Result<PathBuf> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let target = fs::read_link(format!("/proc/{pid}/exe"))?;
    let bytes = target.as_os_str().as_bytes();
    Ok(match bytes.strip_suffix(b" (deleted)") {
        Some(kept) => PathBuf::from(std::ffi::OsString::from_vec(kept.to_vec())),
        None => target,
    })
}

/// The value of `name` in NUL-separated `NAME=value` entries. The first
/// entry wins, as for `getenv`.
fn environment_value<'a>(entries: &'a [u8], name: &str) -> Option<&'a [u8]> {
    entries
        .split(|byte| *byte == 0)
        .find_map(|entry| entry.strip_prefix(name.as_bytes())?.strip_prefix(b"="))
}

/// The process's start ticks and its CPU time, from one read of its `stat`.
pub(super) fn identity(pid: u32) -> io::Result<Option<(u64, Option<CpuReading>)>> {
    let stat = match fs::File::open(format!("/proc/{pid}/stat")) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut value = String::new();
    stat.take(16_385).read_to_string(&mut value)?;
    let at = std::time::Instant::now();
    if value.len() > 16_384 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "process stat exceeded limit",
        ));
    }
    Ok(parse_linux_stat(&value).map(|(started, ticks)| {
        let cpu = ticks.zip(clock_tick()).map(|(ticks, hz)| CpuReading {
            cpu_ms: u64::try_from(u128::from(ticks) * 1_000 / u128::from(hz)).unwrap_or(u64::MAX),
            at,
        });
        (started, cpu)
    }))
}

/// A pidfd checked to hold the process a key names: see [`super::arm`].
pub struct Armed(OwnedFd);

/// Open a pidfd and check its start ticks. See [`super::arm`]. `use_pidfd`
/// false acts as if the kernel had no pidfd, for tests.
pub(super) fn arm(key: ProcessKey, use_pidfd: bool) -> Result<Armed, TerminateReport> {
    let report = |outcome| TerminateReport {
        outcome,
        method: "pidfd",
    };
    // The start ticks come from /proc and pidfd_open takes a PID in this
    // process's namespace. They must name the same process.
    if !proc_is_own_namespace() {
        return Err(report(Termination::Failed(
            "/proc belongs to another PID namespace than this monitor, so its PIDs cannot be matched. Nothing was sent".into(),
        )));
    }
    let raw = if use_pidfd {
        // SAFETY: pidfd_open takes a PID and flags and no pointers.
        unsafe { libc::syscall(libc::SYS_pidfd_open, key.pid as libc::pid_t, 0) }
    } else {
        -1
    };
    if raw < 0 {
        let error = if use_pidfd {
            io::Error::last_os_error()
        } else {
            io::Error::from_raw_os_error(libc::ENOSYS)
        };
        // Without a pidfd, a check followed by kill(2) could reach a process
        // that took over the PID in between. Refuse instead.
        return Err(report(match error.raw_os_error() {
            Some(libc::ESRCH) => Termination::AlreadyGone,
            Some(libc::ENOSYS) => Termination::Failed(
                "pidfd is unavailable (an old kernel or a sandbox), and a bare PID could be reused before the signal arrives. Nothing was sent".into(),
            ),
            _ => Termination::Failed(os_error_text(&error)),
        }));
    }
    // SAFETY: the kernel returned a new descriptor that we now own.
    let pidfd = unsafe { OwnedFd::from_raw_fd(raw as RawFd) };
    // The pidfd refers to whichever process held the PID when it was opened.
    // That process still holds the PID now, so start ticks that match here
    // prove the pidfd is the expected process.
    match identity_mismatch(key) {
        Some(outcome) => Err(report(outcome)),
        None => Ok(Armed(pidfd)),
    }
}

impl Armed {
    /// Signal through the pidfd, and wait up to `wait` for the process to
    /// end.
    pub fn end(self, stop: Stop, wait: Duration) -> TerminateReport {
        let signal = match stop {
            Stop::Graceful => libc::SIGTERM,
            Stop::Forced => libc::SIGKILL,
        };
        let report = |outcome| TerminateReport {
            outcome,
            method: "pidfd",
        };
        // SAFETY: a live pidfd, a valid signal and a null siginfo.
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if sent != 0 {
            return report(signal_error(io::Error::last_os_error()));
        }
        let mut poll = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout = wait.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: one initialized pollfd that outlives the call.
        let ready = unsafe { libc::poll(&mut poll, 1, timeout) };
        report(if ready > 0 {
            Termination::Ended
        } else {
            Termination::Sent
        })
    }
}

/// Whether `/proc` shows this monitor under its own PID. In a PID namespace
/// without its own `/proc` mount, `/proc` PIDs differ from the PIDs that
/// system calls take, and a checked PID could name another process.
pub(super) fn proc_is_own_namespace() -> bool {
    fs::read_link("/proc/self")
        .ok()
        .and_then(|link| link.to_str()?.parse::<u32>().ok())
        == Some(std::process::id())
}

/// `Some` when the PID no longer holds the expected process.
fn identity_mismatch(key: ProcessKey) -> Option<Termination> {
    match creation_token(key.pid) {
        Ok(Some(token)) if token == key.started => None,
        Ok(Some(_)) => Some(Termination::IdentityChanged),
        // Gone, or a zombie that has already exited.
        Ok(None) => Some(Termination::AlreadyGone),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            Some(Termination::AccessDenied)
        }
        Err(error) => Some(Termination::Failed(os_error_text(&error))),
    }
}

fn signal_error(error: io::Error) -> Termination {
    match error.raw_os_error() {
        Some(libc::ESRCH) => Termination::AlreadyGone,
        Some(libc::EPERM) => Termination::AccessDenied,
        _ => Termination::Failed(os_error_text(&error)),
    }
}

/// An OS error without paths or arguments.
fn os_error_text(error: &io::Error) -> String {
    error
        .raw_os_error()
        .map(|code| format!("OS error {code}"))
        .unwrap_or_else(|| format!("{:?}", error.kind()))
}

/// `/proc/stat` `btime` (boot instant, whole seconds) and the clock tick rate
/// that start ticks count in. `None` when either is unavailable.
pub(super) fn boot_clock() -> Option<(u64, u64)> {
    let mut value = String::new();
    fs::File::open("/proc/stat")
        .ok()?
        .take(1 << 20)
        .read_to_string(&mut value)
        .ok()?;
    let boot = value
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    Some((boot, clock_tick()?))
}

/// The clock ticks per second that `stat` counts start and CPU times in.
fn clock_tick() -> Option<u64> {
    // SAFETY: sysconf has no pointer arguments.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    u64::try_from(hz).ok().filter(|hz| *hz > 0)
}

pub(super) fn codex_owners(home: &Home, processes: &[ProcessInfo]) -> OwnershipResult {
    codex_owners_with(home, processes, Path::new("/proc"), creation_token)
}

/// What [`open_targets`] found: each matching descriptor's match and the
/// process that holds it, once per pair.
struct Targets<T> {
    found: Vec<(T, ProcessKey)>,
    inaccessible: usize,
    limited: bool,
}

/// The open descriptors of `candidates` that `matches` takes, given each
/// descriptor's entry in `proc_root`. A candidate counts only when its
/// identity is the same before and after its descriptors are read, so a
/// process that exited or whose PID was reused meanwhile contributes
/// nothing.
fn open_targets<T: Clone + Eq + std::hash::Hash>(
    candidates: &[ProcessKey],
    proc_root: &Path,
    mut identity: impl FnMut(u32) -> io::Result<Option<u64>>,
    mut matches: impl FnMut(&Path) -> io::Result<Option<T>>,
) -> Targets<T> {
    let mut targets = Targets {
        found: Vec::new(),
        inaccessible: 0,
        limited: candidates.len() > MAX_CANDIDATES,
    };
    let mut total_fds = 0;
    let mut seen = HashSet::new();
    let walked = &candidates[..candidates.len().min(MAX_CANDIDATES)];
    for (index, key) in walked.iter().enumerate() {
        // One mark spans every process: each read that answered moves it.
        crate::watch::progress();
        match identity(key.pid) {
            Ok(Some(token)) if token == key.started => {}
            Err(_) => {
                targets.inaccessible += 1;
                continue;
            }
            _ => continue,
        }
        let entries = match fs::read_dir(proc_root.join(key.pid.to_string()).join("fd")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                targets.inaccessible += 1;
                continue;
            }
        };
        let mut found = Vec::new();
        for (index, entry) in entries.take(MAX_FDS_PER_PROCESS + 1).enumerate() {
            if index == MAX_FDS_PER_PROCESS
                || total_fds >= MAX_TOTAL_FDS
                || seen.len() + found.len() >= MAX_OWNERS
            {
                targets.limited = true;
                break;
            }
            total_fds += 1;
            crate::watch::progress();
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    targets.inaccessible += 1;
                    continue;
                }
            };
            match matches(&entry.path()) {
                Ok(item) => found.extend(item),
                // Closed meanwhile.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => targets.inaccessible += 1,
            }
        }
        match identity(key.pid) {
            Ok(Some(token)) if token == key.started => {
                for item in found {
                    if seen.insert((item.clone(), *key)) {
                        targets.found.push((item, *key));
                    }
                }
            }
            Err(_) => targets.inaccessible += 1,
            _ => {}
        }
        if total_fds >= MAX_TOTAL_FDS || seen.len() >= MAX_OWNERS {
            // The candidates after this one were not read.
            targets.limited |= index + 1 < walked.len();
            break;
        }
    }
    targets
}

/// The device and inode of the file `path` names. For a descriptor's entry
/// in `/proc`, that of the open file, wherever the process sees it: a
/// process in another mount namespace, such as a container, can hold its
/// own file at the same path text.
fn file_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

/// See [`super::file_owners`]. A file is held by the descriptors whose open
/// file is that file, by device and inode. Only a descriptor whose path ends
/// in the name of a file asked about is looked up: the lookup reaches the
/// open file's file system, which can hang, as a hard-mounted NFS share or
/// a stuck FUSE daemon does, while reading the path does not.
pub(super) fn file_owners(
    files: &[PathBuf],
    candidates: &[ProcessKey],
    missed: &Missed,
) -> FileOwners {
    file_owners_with(
        files,
        candidates,
        missed,
        Path::new("/proc"),
        file_identity,
        creation_token,
    )
}

fn file_owners_with(
    files: &[PathBuf],
    candidates: &[ProcessKey],
    missed: &Missed,
    proc_root: &Path,
    mut stat: impl FnMut(&Path) -> io::Result<(u64, u64)>,
    identity: impl FnMut(u32) -> io::Result<Option<u64>>,
) -> FileOwners {
    let mut index: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
    let mut unread = vec![false; files.len()];
    for (n, file) in files.iter().enumerate() {
        // Each file asked about is a look that answered, on a share that
        // may take its time with each.
        crate::watch::progress();
        match stat(file) {
            Ok(id) => index.entry(id).or_default().push(n),
            // A file that does not exist is held by none.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => unread[n] = true,
        }
    }
    let names: HashSet<&std::ffi::OsStr> = files.iter().filter_map(|f| f.file_name()).collect();
    let targets = open_targets(candidates, proc_root, identity, |descriptor| {
        let target = fs::read_link(descriptor)?;
        if !target.file_name().is_some_and(|name| names.contains(name)) {
            return Ok(None);
        }
        Ok(index.get(&file_identity(descriptor)?).cloned())
    });
    let mut owners = vec![Vec::new(); files.len()];
    for (held, key) in targets.found {
        for file in held {
            owners[file].push(key);
        }
    }
    for list in &mut owners {
        list.sort_unstable();
    }
    // One walk answers every file, so an unreadable process, or one the
    // scan missed, leaves each answer possibly short rather than any one of
    // them failed.
    let complete = targets.inaccessible == 0 && !targets.limited && !missed.any();
    let failed = targets.inaccessible + unread.iter().filter(|unread| **unread).count();
    FileOwners {
        answers: owners
            .into_iter()
            .zip(unread)
            .map(|(owners, unread)| Holders {
                owners,
                complete: complete && !unread,
            })
            .collect(),
        failed,
        failure: (failed > 0).then(|| "a /proc or file status read was inaccessible".into()),
        unverified: 0,
        limited: targets.limited,
    }
}

fn codex_owners_with(
    home: &Home,
    processes: &[ProcessInfo],
    proc_root: &Path,
    identity: impl FnMut(u32) -> io::Result<Option<u64>>,
) -> OwnershipResult {
    let mut result = OwnershipResult::default();
    let home_path = match fs::canonicalize(&home.path) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return result,
        Err(_) => {
            result.diagnostics.push(Diagnostic::warning(
                "codex ownership",
                "Configured Codex home could not be resolved for /proc ownership matching.",
            ));
            return result;
        }
    };
    let candidates: Vec<ProcessKey> = processes
        .iter()
        .filter(|process| provider_for_process(process) == Some(Provider::Codex))
        .map(|process| process.key)
        .collect();
    let targets = open_targets(&candidates, proc_root, identity, |descriptor| {
        let target = fs::read_link(descriptor)?;
        let Some(resource) = session_resource(&home_path, &target) else {
            return Ok(None);
        };
        // The path text is the one the process sees: in another mount
        // namespace it can name another file than here.
        Ok((file_identity(descriptor)? == file_identity(&target)?).then_some(resource))
    });
    // A process holds its writer lock and its rollout alike: one owner, with
    // the rollout path in whichever order the descriptors came.
    let mut held: HashMap<(String, ProcessKey), Option<PathBuf>> = HashMap::new();
    for ((session_id, rollout_path), owner) in targets.found {
        let path = held.entry((session_id, owner)).or_default();
        if path.is_none() {
            *path = rollout_path;
        }
    }
    for ((session_id, owner), rollout_path) in held {
        result.owners.push(SessionOwner {
            session_id,
            owner,
            evidence: if rollout_path.is_some() {
                super::CODEX_LEGACY_OWNER_LINUX
            } else {
                super::CODEX_WRITER_OWNER_LINUX
            }
            .into(),
            rollout_path,
        });
    }
    if targets.inaccessible > 0 {
        result.diagnostics.push(Diagnostic::warning(
            "codex ownership",
            format!(
                "{} /proc ownership reads were inaccessible; coverage is incomplete.",
                targets.inaccessible
            ),
        ));
    }
    if targets.limited {
        result.diagnostics.push(Diagnostic::warning("codex ownership", "The bounded /proc descriptor scan reached a safety limit; ownership coverage is incomplete."));
    }
    result
        .owners
        .sort_by(|a, b| (&a.session_id, a.owner).cmp(&(&b.session_id, b.owner)));
    result
}

fn session_resource(home: &Path, target: &Path) -> Option<(String, Option<PathBuf>)> {
    // /proc reports sockets/pipes and deleted descriptors too. Only an exact,
    // absolute resource under this configured home can identify a session.
    let relative = target.strip_prefix(home).ok()?;
    if relative
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return None;
    }
    if let Some(session) = writer_session(target)
        && relative.parent()? == Path::new("thread-writer-locks")
    {
        return Some((session, None));
    }
    if relative.starts_with("sessions") || relative.starts_with("archived_sessions") {
        return rollout_session(target).map(|session| (session, Some(target.to_path_buf())));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ProcessKey;
    use std::os::unix::fs::symlink;

    #[test]
    fn arguments_keep_an_empty_one_and_none_is_not_a_list() {
        let split = |bytes: &[u8]| {
            split_arguments(bytes).map(|args| {
                args.into_iter()
                    .map(|arg| arg.into_string().unwrap())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            split(b"agy\0--log-file\0\0acp\0").unwrap(),
            ["agy", "--log-file", "", "acp"]
        );
        assert_eq!(split(b"\0").unwrap(), [""]);
        // Written over by the process itself.
        assert_eq!(split(b"agy: worker").unwrap(), ["agy: worker"]);
        assert_eq!(split(b""), None);
    }

    #[test]
    fn a_running_process_s_arguments_are_read_whole() {
        // Its own arguments after the script: an option with an empty value.
        let mut child = answering(std::process::Command::new("sh").args([
            "-c",
            "echo ready; sleep 30; :",
            "agy",
            "--log-file",
            "",
            "acp",
        ]));
        let args = arguments(child.id());
        // Our own child only, through its std handle.
        let _ = child.kill();
        let _ = child.wait();
        let args: Vec<String> = args
            .unwrap()
            .into_iter()
            .map(|arg| arg.into_string().unwrap())
            .collect();
        assert_eq!(args[args.len() - 4..], ["agy", "--log-file", "", "acp"]);
    }

    #[test]
    fn only_the_named_variable_is_taken_from_an_environment() {
        let entries =
            b"CODEX_HOME_OLD=/a\0SECRET=x\0CODEX_HOME=/home/u/.codex-work\0CODEX_HOME=/b\0";
        assert_eq!(
            environment_value(entries, "CODEX_HOME"),
            Some(&b"/home/u/.codex-work"[..])
        );
        assert_eq!(environment_value(entries, "CLAUDE_CONFIG_DIR"), None);
        assert_eq!(
            environment_value(b"CODEX_HOME=\0", "CODEX_HOME"),
            Some(&b""[..])
        );
        assert_eq!(environment_value(b"", "CODEX_HOME"), None);
    }

    fn fixture() -> (tempfile::TempDir, Home, Vec<ProcessInfo>, PathBuf) {
        let temporary = tempfile::tempdir().unwrap();
        let home = Home {
            label: "synthetic".into(),
            path: temporary.path().join("home"),
            origin: crate::model::Origin::Named,
        };
        fs::create_dir_all(home.path.join("thread-writer-locks")).unwrap();
        let proc_root = temporary.path().join("proc");
        fs::create_dir_all(proc_root.join("42/fd")).unwrap();
        let process = ProcessInfo {
            key: ProcessKey {
                pid: 42,
                started: 99,
            },
            parent_pid: None,
            launcher: None,
            executable: PathBuf::from("/tools/codex"),
            args: vec!["codex".into(), "app-server".into()],
            cwd: None,
            started_at_ms: 0,
            start_uncertainty_ms: 0,
            cpu_percent: None,
            rss_bytes: 0,
            suspended: false,
            provider_home: None,
        };
        (temporary, home, vec![process], proc_root)
    }

    #[test]
    fn synthetic_open_resource_proves_loaded_even_without_activity_metadata() {
        let (_temporary, home, processes, proc_root) = fixture();
        let id = "019a72ab-1234-7abc-9def-0123456789ab";
        let resource = home
            .path
            .join("thread-writer-locks")
            .join(format!("{id}.lock"));
        fs::write(&resource, []).unwrap();
        symlink(&resource, proc_root.join("42/fd/5")).unwrap();
        symlink(&resource, proc_root.join("42/fd/6")).unwrap();
        let result = codex_owners_with(&home, &processes, &proc_root, |_| Ok(Some(99)));
        assert_eq!(result.owners.len(), 1);
        assert_eq!(result.owners[0].session_id, id);
        assert_eq!(result.owners[0].owner, processes[0].key);
        assert!(result.diagnostics.is_empty());
    }

    /// A process that holds a thread's writer lock and its rollout is one
    /// owner with the rollout path, whichever descriptor is visited first.
    #[test]
    fn a_writer_lock_beside_the_rollout_keeps_the_rollout_path() {
        let id = "019a72ab-1234-7abc-9def-0123456789ab";
        for (lock_fd, rollout_fd) in [("5", "6"), ("6", "5")] {
            let (_temporary, home, processes, proc_root) = fixture();
            let lock = home
                .path
                .join("thread-writer-locks")
                .join(format!("{id}.lock"));
            fs::write(&lock, []).unwrap();
            let sessions = home.path.join("sessions");
            fs::create_dir_all(&sessions).unwrap();
            let rollout = sessions.join(format!("rollout-2026-01-01T00-00-00-{id}.jsonl"));
            fs::write(&rollout, []).unwrap();
            symlink(&lock, proc_root.join("42/fd").join(lock_fd)).unwrap();
            symlink(&rollout, proc_root.join("42/fd").join(rollout_fd)).unwrap();
            let result = codex_owners_with(&home, &processes, &proc_root, |_| Ok(Some(99)));
            assert_eq!(result.owners.len(), 1);
            assert_eq!(
                result.owners[0].rollout_path.as_deref(),
                Some(rollout.as_path())
            );
        }
    }

    #[test]
    fn resources_and_coordination_files_alone_never_prove_liveness() {
        let (_temporary, home, processes, proc_root) = fixture();
        let resource = home
            .path
            .join("thread-writer-locks/019a72ab-1234-7abc-9def-0123456789ab.lock");
        fs::write(resource, []).unwrap();
        let coordination = home.path.join("thread-writer-locks/.coordination.lock");
        fs::write(&coordination, []).unwrap();
        symlink(coordination, proc_root.join("42/fd/5")).unwrap();
        assert!(
            codex_owners_with(&home, &processes, &proc_root, |_| Ok(Some(99)))
                .owners
                .is_empty()
        );
    }

    #[test]
    fn exited_or_reused_pid_cannot_survive_descriptor_walk() {
        let (_temporary, home, processes, proc_root) = fixture();
        let resource = home
            .path
            .join("thread-writer-locks/019a72ab-1234-7abc-9def-0123456789ab.lock");
        fs::write(&resource, []).unwrap();
        symlink(resource, proc_root.join("42/fd/5")).unwrap();
        for after in [None, Some(100)] {
            let mut calls = 0;
            let result = codex_owners_with(&home, &processes, &proc_root, |_| {
                calls += 1;
                Ok(if calls == 1 { Some(99) } else { after })
            });
            assert!(result.owners.is_empty());
        }
        assert!(
            codex_owners_with(&home, &processes, &proc_root, |_| Ok(Some(100)))
                .owners
                .is_empty()
        );
    }

    #[test]
    fn inaccessible_identity_is_a_coverage_diagnostic() {
        let (_temporary, home, processes, proc_root) = fixture();
        let result = codex_owners_with(&home, &processes, &proc_root, |_| {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        });
        assert!(result.owners.is_empty());
        assert_eq!(result.diagnostics.len(), 1);
        assert!(
            result.diagnostics[0]
                .message
                .contains("coverage is incomplete")
        );
    }

    /// The ownership scan is one read for the watch: descriptors that each
    /// answer well inside the limit, though all of them take longer than a
    /// one-shot command waits, never make it stand still.
    #[test]
    fn an_ownership_scan_whose_reads_answer_never_stands_still() {
        use crate::watch::{GIVE_UP, STILL, Subject, Watch, reading};
        use std::time::Duration;
        let (temporary, _home, processes, proc_root) = fixture();
        let held = temporary.path().join("held");
        fs::write(&held, []).unwrap();
        for fd in 0..64 {
            symlink(&held, proc_root.join(format!("42/fd/{fd}"))).unwrap();
        }
        let watch = Watch::new();
        let _watched = watch.install();
        let (mut took, mut stood) = (Duration::ZERO, false);
        // Each descriptor takes a second.
        let each = Duration::from_secs(1);
        reading(Subject::Processes, || {
            open_targets(
                &[processes[0].key],
                &proc_root,
                |_| Ok(Some(99)),
                |_| {
                    watch.expire(each);
                    took += each;
                    stood |= watch.still(STILL).is_some();
                    Ok(None::<()>)
                },
            )
        });
        assert!(took > GIVE_UP, "{took:?}");
        assert!(!stood, "a scan whose reads answer stood still");
    }

    /// The files asked about are looked at before the descriptors: a look
    /// at each that answers well inside the limit, though all of them take
    /// longer than a one-shot command waits, never makes the question
    /// stand still.
    #[test]
    fn files_whose_looks_answer_never_make_an_ownership_question_stand_still() {
        use crate::watch::{GIVE_UP, STILL, Subject, Watch, reading};
        use std::cell::Cell;
        use std::time::Duration;
        let (temporary, _home, processes, proc_root) = fixture();
        let files: Vec<PathBuf> = (0..64)
            .map(|n| temporary.path().join(format!("store-{n}.db")))
            .collect();
        let watch = Watch::new();
        let _watched = watch.install();
        let (took, stood) = (Cell::new(Duration::ZERO), Cell::new(false));
        // Each look takes a second.
        let look = || {
            watch.expire(Duration::from_secs(1));
            took.set(took.get() + Duration::from_secs(1));
            stood.set(stood.get() || watch.still(STILL).is_some());
        };
        reading(Subject::Processes, || {
            file_owners_with(
                &files,
                &[processes[0].key],
                &Missed::default(),
                &proc_root,
                |file| {
                    look();
                    file_identity(file)
                },
                |_| Ok(Some(99)),
            )
        });
        assert!(took.get() > GIVE_UP * 2, "{:?}", took.get());
        assert!(!stood.get(), "a question whose looks answer stood still");
    }

    #[test]
    fn a_file_is_owned_by_each_candidate_that_holds_it_with_its_identity_unchanged() {
        let (temporary, _home, processes, proc_root) = fixture();
        let other = ProcessKey {
            pid: 43,
            started: 7,
        };
        fs::create_dir_all(proc_root.join("43/fd")).unwrap();
        let held = temporary.path().join("held.db");
        let free = temporary.path().join("free.db");
        fs::write(&held, []).unwrap();
        fs::write(&free, []).unwrap();
        symlink(&held, proc_root.join("42/fd/3")).unwrap();
        symlink(&held, proc_root.join("43/fd/3")).unwrap();
        let files = [free.clone(), held.clone()];
        let candidates = [processes[0].key, other];
        let found = file_owners_with(
            &files,
            &candidates,
            &Missed::default(),
            &proc_root,
            file_identity,
            |pid| Ok(Some(if pid == 42 { 99 } else { 7 })),
        );
        let mut both = vec![processes[0].key, other];
        both.sort();
        assert_eq!(
            found.answers,
            [
                Holders::none(),
                Holders {
                    owners: both,
                    complete: true
                }
            ]
        );
        // A candidate whose creation identity changed holds nothing.
        let found = file_owners_with(
            &files,
            &candidates,
            &Missed::default(),
            &proc_root,
            file_identity,
            |pid| Ok(Some(if pid == 42 { 100 } else { 7 })),
        );
        assert_eq!(
            found.answers,
            [
                Holders::none(),
                Holders {
                    owners: vec![other],
                    complete: true
                }
            ]
        );
        // A candidate whose descriptors could not be read may hold either.
        let found = file_owners_with(
            &files,
            &candidates,
            &Missed::default(),
            &proc_root,
            file_identity,
            |pid| {
                if pid == 42 {
                    Err(io::Error::from(io::ErrorKind::PermissionDenied))
                } else {
                    Ok(Some(7))
                }
            },
        );
        assert_eq!(found.answers[0].held(), None);
        assert_eq!(found.answers[1].owners, [other]);
    }

    #[test]
    fn a_held_file_is_matched_by_its_identity_not_its_path() {
        let (temporary, _home, processes, proc_root) = fixture();
        let asked = temporary.path().join("asked.db");
        let alias = temporary.path().join("elsewhere").join("asked.db");
        let other = temporary.path().join("other.db");
        fs::write(&asked, []).unwrap();
        fs::create_dir(alias.parent().unwrap()).unwrap();
        fs::hard_link(&asked, &alias).unwrap();
        fs::write(&other, []).unwrap();
        // The descriptor names the asked file by another path, as one of a
        // process that sees the home elsewhere does.
        symlink(&alias, proc_root.join("42/fd/3")).unwrap();
        let found = file_owners_with(
            &[asked, other],
            &[processes[0].key],
            &Missed::default(),
            &proc_root,
            file_identity,
            |_| Ok(Some(99)),
        );
        assert_eq!(found.answers[0].owners, [processes[0].key]);
        assert_eq!(found.answers[1], Holders::none());
    }

    #[test]
    fn a_walk_that_stops_at_its_limit_before_a_candidate_may_miss_its_files() {
        let (temporary, _home, processes, proc_root) = fixture();
        let asked = temporary.path().join("asked.db");
        fs::write(&asked, []).unwrap();
        // Two candidates whose descriptors fill the walk, and a third that
        // holds the file.
        let mut candidates = vec![processes[0].key];
        for pid in [43, 44] {
            fs::create_dir_all(proc_root.join(format!("{pid}/fd"))).unwrap();
            candidates.push(ProcessKey { pid, started: 99 });
        }
        for pid in [42, 43] {
            for fd in 0..MAX_FDS_PER_PROCESS {
                let other = temporary.path().join(format!("other-{pid}-{fd}"));
                fs::write(&other, []).unwrap();
                symlink(&other, proc_root.join(format!("{pid}/fd/{fd}"))).unwrap();
            }
        }
        assert_eq!(2 * MAX_FDS_PER_PROCESS, MAX_TOTAL_FDS);
        symlink(&asked, proc_root.join("44/fd/3")).unwrap();
        let found = file_owners_with(
            &[asked],
            &candidates,
            &Missed::default(),
            &proc_root,
            file_identity,
            |_| Ok(Some(99)),
        );
        assert!(found.limited);
        assert_eq!(found.answers[0].held(), None);
    }

    #[test]
    fn a_process_the_scan_missed_may_hold_any_file() {
        let (temporary, _home, processes, proc_root) = fixture();
        let asked = temporary.path().join("asked.db");
        fs::write(&asked, []).unwrap();
        let missed = Missed::Pids([77].into());
        let found = file_owners_with(
            &[asked],
            &[processes[0].key],
            &missed,
            &proc_root,
            file_identity,
            |_| Ok(Some(99)),
        );
        assert_eq!(found.answers[0].held(), None);
    }

    #[test]
    fn a_descriptor_of_another_file_is_not_looked_up() {
        let (temporary, _home, processes, proc_root) = fixture();
        let asked = temporary.path().join("asked.db");
        fs::write(&asked, []).unwrap();
        // A file whose status cannot be read, as one on a hung mount.
        let hung = temporary.path().join("hung");
        symlink(&hung, &hung).unwrap();
        symlink(&hung, proc_root.join("42/fd/3")).unwrap();
        let found = file_owners_with(
            &[asked],
            &[processes[0].key],
            &Missed::default(),
            &proc_root,
            file_identity,
            |_| Ok(Some(99)),
        );
        assert_eq!(found.answers, [Holders::none()]);
        assert_eq!(found.failed, 0);
    }

    #[test]
    fn a_process_holding_its_writer_lock_and_rollout_is_one_owner() {
        let (_temporary, home, processes, proc_root) = fixture();
        let id = "019a72ab-1234-7abc-9def-0123456789ab";
        let lock = home
            .path
            .join("thread-writer-locks")
            .join(format!("{id}.lock"));
        fs::write(&lock, []).unwrap();
        let day = home.path.join("sessions/2026/11/11");
        fs::create_dir_all(&day).unwrap();
        let rollout = day.join(format!("rollout-2026-11-11T12-00-00-{id}.jsonl"));
        fs::write(&rollout, []).unwrap();
        let home_path = fs::canonicalize(&home.path).unwrap();
        symlink(
            home_path
                .join("thread-writer-locks")
                .join(format!("{id}.lock")),
            proc_root.join("42/fd/5"),
        )
        .unwrap();
        symlink(
            fs::canonicalize(&rollout).unwrap(),
            proc_root.join("42/fd/6"),
        )
        .unwrap();
        let result = codex_owners_with(&home, &processes, &proc_root, |_| Ok(Some(99)));
        assert_eq!(result.owners.len(), 1, "{:?}", result.owners);
        assert_eq!(result.owners[0].session_id, id);
        assert!(result.diagnostics.is_empty());
    }

    #[test]
    fn resource_matching_is_scoped_to_the_configured_home() {
        let id = "019a72ab-1234-7abc-9def-0123456789ab";
        let home = Path::new("/home/test/.codex");
        let writer = PathBuf::from(format!("/home/test/.codex/thread-writer-locks/{id}.lock"));
        assert_eq!(session_resource(home, &writer), Some((id.into(), None)));
        let rollout = PathBuf::from(format!(
            "/home/test/.codex/sessions/2026/11/11/rollout-2026-11-11T12-00-00-{id}.jsonl"
        ));
        assert_eq!(
            session_resource(home, &rollout),
            Some((id.into(), Some(rollout.clone())))
        );
        for wrong in [
            format!("/home/test/.codex-other/thread-writer-locks/{id}.lock"),
            format!("/home/test/.codex/other/rollout-2026-{id}.jsonl"),
            format!("/home/test/.codex/thread-writer-locks/{id}.lock (deleted)"),
            "/home/test/.codex/thread-writer-locks/.coordination.lock".into(),
            format!("/home/test/.codex/../thread-writer-locks/{id}.lock"),
        ] {
            assert_eq!(session_resource(home, Path::new(&wrong)), None);
        }
    }
}
