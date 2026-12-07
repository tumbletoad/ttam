//! Process identity, arguments, environment and open files on macOS, read
//! through libproc and `sysctl`. They answer for the user's own processes
//! only: macOS 27 refuses each of them for another user's process.

use super::open_files::OpenFile;
use super::{CpuReading, creation_token};
use crate::model::{Home, OwnershipResult, ProcessInfo};
use std::ffi::{OsString, c_int, c_void};
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

/// The process's start in microseconds since the Unix epoch, from one
/// answer of the kernel's BSD process record. `None` when no running
/// process holds the PID.
pub(super) fn start(pid: u32) -> io::Result<Option<u64>> {
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    match pid_info(pid, libc::PROC_PIDTBSDINFO, &mut info)? {
        // SAFETY: the kernel filled the whole record.
        Some(()) => Ok(running_start(unsafe { info.assume_init_ref() })),
        None => Ok(None),
    }
}

/// The process's start, as [`start`] gives it, and its CPU time, from one
/// answer.
pub(super) fn identity(pid: u32) -> io::Result<Option<(u64, Option<CpuReading>)>> {
    let mut info = MaybeUninit::<libc::proc_taskallinfo>::zeroed();
    if pid_info(pid, libc::PROC_PIDTASKALLINFO, &mut info)?.is_none() {
        return Ok(None);
    }
    let at = std::time::Instant::now();
    // SAFETY: the kernel filled the whole record.
    let info = unsafe { info.assume_init_ref() };
    Ok(running_start(&info.pbsd).map(|started| {
        let task = &info.ptinfo;
        let cpu_ms = mach_ms(task.pti_total_user.saturating_add(task.pti_total_system));
        (started, cpu_ms.map(|cpu_ms| CpuReading { cpu_ms, at }))
    }))
}

fn running_start(info: &libc::proc_bsdinfo) -> Option<u64> {
    if info.pbi_status == libc::SZOMB {
        return None;
    }
    info.pbi_start_tvsec
        .checked_mul(1_000_000)?
        .checked_add(info.pbi_start_tvusec)
        .filter(|started| *started != 0)
}

/// One `proc_pidinfo` record of `flavor` for `pid`: `None` when no process
/// holds the PID. An answer shorter than the record is an error.
fn pid_info<T>(pid: u32, flavor: c_int, record: &mut MaybeUninit<T>) -> io::Result<Option<()>> {
    let size = size_of::<T>() as c_int;
    // SAFETY: the buffer is a record of `size` bytes that outlives the call.
    let answered =
        unsafe { libc::proc_pidinfo(pid as c_int, flavor, 0, record.as_mut_ptr().cast(), size) };
    if answered <= 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ESRCH) => Ok(None),
            _ => Err(error),
        };
    }
    if answered < size {
        return Err(io::Error::other("process record is shorter than expected"));
    }
    Ok(Some(()))
}

/// `struct mach_timebase_info` of `<mach/mach_time.h>`, which `libc` leaves
/// to another crate.
#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn mach_timebase_info(info: *mut Timebase) -> c_int;
}

/// Nanoseconds per Mach absolute time unit, as a fraction.
fn timebase() -> Option<(u32, u32)> {
    static TIMEBASE: std::sync::OnceLock<Option<(u32, u32)>> = std::sync::OnceLock::new();
    *TIMEBASE.get_or_init(|| {
        let mut info = Timebase { numer: 0, denom: 0 };
        // SAFETY: one record that outlives the call.
        let status = unsafe { mach_timebase_info(&mut info) };
        (status == 0 && info.numer > 0 && info.denom > 0).then_some((info.numer, info.denom))
    })
}

/// Mach absolute time units in milliseconds. Apple silicon counts 125/3 ns
/// per unit, unlike Intel's one.
fn mach_ms(units: u64) -> Option<u64> {
    let (numer, denom) = timebase()?;
    let ns = u128::from(units) * u128::from(numer) / u128::from(denom);
    u64::try_from(ns / 1_000_000).ok()
}

/// The largest argument and environment area read. macOS bounds it too, by
/// `kern.argmax`, 1 MiB.
const PROCARGS_MAX: usize = 1024 * 1024;

/// A process's arguments and environment, as `KERN_PROCARGS2` gives them:
/// the argument count, the path it was started by, padding, the arguments
/// and then the environment as it was at exec. Refused for another user's
/// process.
struct ProcArgs {
    args: Vec<OsString>,
    /// `None` when the kernel left the environment out, as it does for a
    /// system program: unknown, which is not empty.
    environment: Option<Vec<Vec<u8>>>,
}

fn procargs(pid: u32) -> io::Result<ProcArgs> {
    let read = || -> io::Result<Vec<u8>> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as c_int];
        let mut size = 0;
        // SAFETY: a size query, without a buffer.
        let sized = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if sized != 0 {
            return Err(io::Error::last_os_error());
        }
        if size > PROCARGS_MAX {
            return Err(io::Error::other("process arguments exceed the read limit"));
        }
        let mut bytes = vec![0u8; size];
        // SAFETY: a buffer of `size` bytes, and the kernel writes at most that.
        let read = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                bytes.as_mut_ptr().cast::<c_void>(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if read != 0 {
            return Err(io::Error::last_os_error());
        }
        bytes.truncate(size);
        Ok(bytes)
    };
    // Inside exec a read can mix the old and the new image's area, so the
    // area counts only when a second read gives it again.
    let bytes = read()?;
    if read()? != bytes {
        return Err(io::Error::other("process arguments are changing"));
    }
    parse_procargs(&bytes).ok_or_else(|| io::Error::other("process arguments are not set up"))
}

fn parse_procargs(bytes: &[u8]) -> Option<ProcArgs> {
    let (count, rest) = bytes.split_first_chunk::<{ size_of::<c_int>() }>()?;
    let count = usize::try_from(c_int::from_ne_bytes(*count)).ok()?;
    // The path the process was started by, then padding.
    let path_end = rest.iter().position(|byte| *byte == 0)?;
    let mut rest = &rest[path_end..];
    // An empty first argument is taken for padding: a known limit.
    while let [0, tail @ ..] = rest {
        rest = tail;
    }
    let mut args = Vec::with_capacity(count.min(super::MAX_ARGUMENTS));
    for _ in 0..count {
        let end = rest.iter().position(|byte| *byte == 0)?;
        args.push(OsString::from_vec(rest[..end].to_vec()));
        rest = &rest[end + 1..];
    }
    // A system program's area ends with its arguments. Otherwise the
    // environment follows and ends with an empty entry.
    let environment = (!rest.is_empty()).then(|| {
        rest.split(|byte| *byte == 0)
            .take_while(|entry| !entry.is_empty())
            .map(<[u8]>::to_vec)
            .collect()
    });
    Some(ProcArgs { args, environment })
}

/// A process's arguments, every one, an empty one too.
pub(super) fn arguments(pid: u32) -> io::Result<Vec<OsString>> {
    Ok(procargs(pid)?.args)
}

/// The named variables of a process's environment as it was at exec, in
/// the order of `names`. Only those values leave this function. An
/// environment the kernel left out is an error, not an empty one.
pub(super) fn environment_variables(pid: u32, names: &[&str]) -> io::Result<Vec<Option<OsString>>> {
    let entries = procargs(pid)?
        .environment
        .ok_or_else(|| io::Error::other("process environment is not readable"))?;
    Ok(names
        .iter()
        .map(|name| {
            // The first entry wins, as for `getenv`.
            entries.iter().find_map(|entry| {
                let value = entry.strip_prefix(name.as_bytes())?.strip_prefix(b"=")?;
                Some(OsString::from_vec(value.to_vec()))
            })
        })
        .collect())
}

/// `PROC_PIDFDVNODEPATHINFO`, which `libc` does not name.
const PROC_PIDFDVNODEPATHINFO: c_int = 2;

/// `struct proc_fileinfo` of `<sys/proc_info.h>`.
#[repr(C)]
struct ProcFileInfo {
    open_flags: u32,
    status: u32,
    offset: libc::off_t,
    kind: i32,
    guard_flags: u32,
}

/// `struct vnode_fdinfowithpath` of `<sys/proc_info.h>`.
#[repr(C)]
struct VnodeFdInfoWithPath {
    file: ProcFileInfo,
    vnode: libc::vnode_info_path,
}

/// A file a process holds open: the path the kernel names it by and its
/// device and inode, from one answer.
struct Vnode {
    path: PathBuf,
    identity: (u64, u64),
}

impl OpenFile for Vnode {
    fn path(&self) -> io::Result<PathBuf> {
        Ok(self.path.clone())
    }
    fn identity(&self) -> io::Result<(u64, u64)> {
        Ok(self.identity)
    }
}

/// The files `pid` holds open, at most one more than the walk reads. The
/// kernel looks at each file while it answers, so a file on a stalled
/// mount can stall the answer, as on Linux.
fn open_files(pid: u32) -> io::Result<impl Iterator<Item = io::Result<Vnode>>> {
    let capacity = super::open_files::MAX_FDS_PER_PROCESS + 1;
    let mut fds = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0
        };
        capacity
    ];
    let size = (capacity * size_of::<libc::proc_fdinfo>()) as c_int;
    // SAFETY: a buffer of `size` bytes, and the kernel writes at most that.
    let answered = unsafe {
        *libc::__error() = 0;
        libc::proc_pidinfo(
            pid as c_int,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            size,
        )
    };
    // libproc answers 0 for an error, and for a process without files.
    let error = io::Error::last_os_error();
    let listed = match (answered, error.raw_os_error()) {
        (1.., _) | (0, Some(0)) => answered as usize / size_of::<libc::proc_fdinfo>(),
        (_, Some(libc::ESRCH)) => return Err(io::Error::from(io::ErrorKind::NotFound)),
        _ => return Err(error),
    };
    fds.truncate(listed);
    // Sockets, pipes and the like are no session's file. They still count
    // against the walk's limits, as every descriptor does on Linux, so a
    // list the kernel cut short is seen as one.
    Ok(fds.into_iter().map(move |fd| {
        if fd.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32 {
            vnode(pid, fd.proc_fd)
        } else {
            Err(io::Error::from(io::ErrorKind::NotFound))
        }
    }))
}

fn vnode(pid: u32, fd: c_int) -> io::Result<Vnode> {
    let mut info = MaybeUninit::<VnodeFdInfoWithPath>::zeroed();
    let size = size_of::<VnodeFdInfoWithPath>() as c_int;
    // SAFETY: a record of `size` bytes that outlives the call.
    let answered = unsafe {
        libc::proc_pidfdinfo(
            pid as c_int,
            fd,
            PROC_PIDFDVNODEPATHINFO,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if answered <= 0 {
        let error = io::Error::last_os_error();
        return Err(match error.raw_os_error() {
            // Closed, or no longer a file, since the list.
            Some(libc::EBADF | libc::ESRCH) => io::Error::from(io::ErrorKind::NotFound),
            _ => error,
        });
    }
    if answered < size {
        return Err(io::Error::other(
            "descriptor record is shorter than expected",
        ));
    }
    // SAFETY: the kernel filled the whole record.
    let info = unsafe { info.assume_init_ref() };
    let raw = info.vnode.vip_path.as_flattened();
    // SAFETY: c_char and u8 have the same size and alignment.
    let raw: &[u8] = unsafe { std::slice::from_raw_parts(raw.as_ptr().cast(), raw.len()) };
    let path = &raw[..raw.iter().position(|byte| *byte == 0).unwrap_or(raw.len())];
    let stat = &info.vnode.vip_vi.vi_stat;
    Ok(Vnode {
        path: PathBuf::from(std::ffi::OsStr::from_bytes(path)),
        // As the standard library widens a `stat`'s signed device.
        identity: (stat.vst_dev as i32 as u64, stat.vst_ino),
    })
}

pub(super) fn codex_owners(home: &Home, processes: &[ProcessInfo]) -> OwnershipResult {
    super::open_files::codex_owners(
        home,
        processes,
        (
            super::CODEX_WRITER_OWNER_MACOS,
            super::CODEX_LEGACY_OWNER_MACOS,
        ),
        creation_token,
        open_files,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[OsString]) -> Vec<&str> {
        args.iter().map(|arg| arg.to_str().unwrap()).collect()
    }

    #[test]
    fn the_argument_area_keeps_an_empty_argument_and_tells_a_left_out_environment() {
        let area = |count: i32, rest: &[u8]| [&count.to_ne_bytes()[..], rest].concat();
        // As read of a process started with an environment (macOS 27).
        let parsed = parse_procargs(&area(
            4,
            b"/tools/agy\0\0\0\0\0\0agy\0--log-file\0\0acp\0HOME=/home/u\0CODEX_HOME=/c\0\0\0\0executable_path=/tools/agy\0\0",
        ))
        .unwrap();
        assert_eq!(strings(&parsed.args), ["agy", "--log-file", "", "acp"]);
        let environment = parsed.environment.unwrap();
        assert_eq!(environment, [&b"HOME=/home/u"[..], b"CODEX_HOME=/c"]);
        // Started with none: the area goes on after the arguments.
        let parsed =
            parse_procargs(&area(1, b"/tools/x\0\0x\0\0\0executable_path=/tools/x\0")).unwrap();
        assert_eq!(parsed.environment, Some(vec![]));
        // A system program: the area ends with the arguments.
        let parsed = parse_procargs(&area(2, b"/bin/sleep\0\0\0\0\0\0/bin/sleep\x0020\0")).unwrap();
        assert_eq!(strings(&parsed.args), ["/bin/sleep", "20"]);
        assert_eq!(parsed.environment, None);
        // Fewer arguments than counted is no area.
        assert!(parse_procargs(&area(3, b"/bin/sleep\0\0sleep\0")).is_none());
        assert!(parse_procargs(b"").is_none());
    }

    #[test]
    fn a_running_process_s_arguments_are_read_whole() {
        let mut child = crate::platform::tests::answering(std::process::Command::new("sh").args([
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
        let args = args.unwrap();
        assert_eq!(
            strings(&args[args.len() - 4..]),
            ["agy", "--log-file", "", "acp"]
        );
    }

    /// macOS 27 withholds the environment of a system program such as
    /// `/bin/sh`; macOS 15 gives it. Either way a variable that was set is
    /// never read as unset.
    #[test]
    fn a_withheld_environment_is_unknown_not_empty() {
        let mut child = crate::platform::tests::answering(
            std::process::Command::new("/bin/sh")
                .args(["-c", "echo ready; sleep 30; :"])
                .env("CODEX_HOME", "/synthetic"),
        );
        let read = environment_variables(child.id(), &["CODEX_HOME"]);
        let _ = child.kill();
        let _ = child.wait();
        if let Ok(values) = read {
            assert_eq!(values, [Some(OsString::from("/synthetic"))]);
        }
    }

    /// A Codex session is held by the process that holds its writer lock or
    /// its rollout open, by the open file's device and inode, and only
    /// while the process that held it is the one that runs.
    #[test]
    fn a_process_holding_a_session_s_files_owns_it_while_it_runs() {
        use crate::model::{Origin, ProcessKey};
        // Under the temporary folder, which macOS reaches through a link.
        let tmp = tempfile::tempdir().unwrap();
        let home = Home {
            label: "synthetic".into(),
            path: tmp.path().join("codex"),
            origin: Origin::Named,
        };
        let id = "019a72ab-1234-7abc-9def-0123456789ab";
        let lock = home.path.join(format!("thread-writer-locks/{id}.lock"));
        let rollout = home.path.join(format!(
            "sessions/2026/12/07/rollout-2026-12-07T01-15-48-{id}.jsonl"
        ));
        for file in [&lock, &rollout] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, []).unwrap();
        }
        let unheld = home
            .path
            .join("thread-writer-locks/019a72ab-1234-7abc-9def-0123456789ac.lock");
        std::fs::write(&unheld, []).unwrap();
        let mut child = crate::platform::tests::answering(
            std::process::Command::new("/bin/sh")
                .args(["-c", "exec 3<\"$0\" 4<\"$1\"; echo ready; sleep 30; :"])
                .args([&lock, &rollout]),
        );
        let pid = child.id();
        let key = ProcessKey {
            pid,
            started: creation_token(pid).unwrap().unwrap(),
        };
        let codex = |key| ProcessInfo {
            key,
            parent_pid: None,
            launcher: None,
            executable: "/tools/codex".into(),
            args: vec!["codex".into()],
            cwd: None,
            started_at_ms: 0,
            start_uncertainty_ms: 0,
            cpu_percent: None,
            rss_bytes: 0,
            suspended: false,
            provider_home: None,
        };
        let result = codex_owners(&home, &[codex(key)]);
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert_eq!(result.owners.len(), 1, "{:?}", result.owners);
        assert_eq!(result.owners[0].session_id, id);
        assert_eq!(result.owners[0].owner, key);
        assert_eq!(
            result.owners[0].rollout_path,
            Some(std::fs::canonicalize(&rollout).unwrap())
        );
        assert_eq!(
            result.owners[0].evidence,
            super::super::CODEX_LEGACY_OWNER_MACOS
        );
        // Another file at the rollout's path is not the one held: the lock
        // still is.
        std::fs::remove_file(&rollout).unwrap();
        std::fs::write(&rollout, []).unwrap();
        let result = codex_owners(&home, &[codex(key)]);
        assert_eq!(result.owners.len(), 1);
        assert_eq!(result.owners[0].rollout_path, None);
        assert_eq!(
            result.owners[0].evidence,
            super::super::CODEX_WRITER_OWNER_MACOS
        );
        // Another process given the PID holds nothing.
        let other = ProcessKey {
            started: key.started + 1,
            ..key
        };
        assert!(codex_owners(&home, &[codex(other)]).owners.is_empty());
        // Our own child only, through its std handle.
        let _ = child.kill();
        let _ = child.wait();
        let result = codex_owners(&home, &[codex(key)]);
        assert!(result.owners.is_empty());
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    }

    #[test]
    fn mach_time_is_converted_to_milliseconds() {
        // One second of this machine's Mach time, whatever its timebase.
        let (numer, denom) = timebase().unwrap();
        let second = 1_000_000_000 * u64::from(denom) / u64::from(numer);
        assert_eq!(mach_ms(second), Some(1_000));
    }

    #[test]
    fn another_user_s_process_is_not_read() {
        // launchd, PID 1, belongs to root.
        let denied = |error: io::Error| error.kind() == io::ErrorKind::PermissionDenied;
        assert!(identity(1).is_err_and(denied));
        assert!(start(1).is_err_and(denied));
        assert!(arguments(1).is_err());
        assert!(environment_variables(1, &["HOME"]).is_err());
        assert!(open_files(1).is_err());
    }
}
