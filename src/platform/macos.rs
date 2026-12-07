//! Process identity, arguments, environment and open files on macOS, read
//! through libproc and `sysctl`, and ending a process by its audit token.
//! They answer for the user's own processes only: macOS 27 refuses each of
//! them for another user's process.

use super::open_files::OpenFile;
use super::{
    CpuReading, FileOwners, Stop, TerminateReport, Termination, creation_token, identity_mismatch,
    os_error_text,
};
use crate::model::{Home, Missed, OwnershipResult, ProcessInfo, ProcessKey};
use std::ffi::{OsString, c_int, c_void};
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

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
    /// libproc gave it with the path, in the same answer.
    const IDENTITY_MAY_HANG: bool = false;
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

/// `PROC_PIDFDSOCKETINFO`, which `libc` does not name, and where its answer,
/// a `struct socket_fdinfo` of `<sys/proc_info.h>`, keeps what tells a TCP
/// connection's ends apart. Ports are in network order in an `int`; an
/// IPv4 address is the last 4 of its 16 bytes.
const PROC_PIDFDSOCKETINFO: c_int = 3;
const SOCKET_INFO: usize = 792;
const SOI_KIND: usize = 256;
const SOCKINFO_TCP: i32 = 2;
const INSI_FPORT: usize = 264;
const INSI_LPORT: usize = 268;
const INSI_VFLAG: usize = 288;
const INI_IPV4: u8 = 1;
const INSI_FADDR: usize = 296;
const INSI_LADDR: usize = 312;
const TCPSI_STATE: usize = 344;
const TSI_S_ESTABLISHED: i32 = 4;
/// The most descriptors of one process a lookup reads.
const MAX_SOCKET_FDS: usize = 8_192;

/// Whether the process `pid` names runs as this process's effective user
/// and holds the client end of the established TCP connection from `client`
/// to `server`. Only a descriptor that was read and matched counts, so a list
/// the kernel cut short, or a descriptor closed while it is read, proves
/// nothing. As root libproc reads every user's process, so the process is
/// read before and after its descriptors, and both reads must be the same
/// process of this user: its PID may go to another process in between.
pub(crate) fn holds_client_end(pid: u32, client: SocketAddrV4, server: SocketAddrV4) -> bool {
    // SAFETY: geteuid has no preconditions and always succeeds.
    let euid = unsafe { libc::geteuid() };
    let Some(before) = holder(pid).filter(|before| before.uid == euid) else {
        return false;
    };
    let mut fds = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0
        };
        MAX_SOCKET_FDS
    ];
    let size = (MAX_SOCKET_FDS * size_of::<libc::proc_fdinfo>()) as c_int;
    // SAFETY: a buffer of `size` bytes, and the kernel writes at most that.
    let answered = unsafe {
        libc::proc_pidinfo(
            pid as c_int,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            size,
        )
    };
    let Ok(answered) = usize::try_from(answered) else {
        return false;
    };
    fds.truncate(answered / size_of::<libc::proc_fdinfo>());
    let held = fds
        .iter()
        .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32)
        .any(|fd| {
            socket_info(pid, fd.proc_fd).is_some_and(|info| is_client_end(&info, client, server))
        });
    held && same_holder(euid, before, holder(pid))
}

/// A process as its BSD record names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Holder {
    /// Its start, as [`start`] gives it.
    started: u64,
    /// Its effective user.
    uid: u32,
}

/// Whether the process read after the descriptors is the one read before
/// them, and runs as `euid`.
fn same_holder(euid: u32, before: Holder, after: Option<Holder>) -> bool {
    before.uid == euid && after == Some(before)
}

/// The `struct socket_fdinfo` of descriptor `fd` of `pid`, whole.
fn socket_info(pid: u32, fd: c_int) -> Option<[u8; SOCKET_INFO]> {
    let mut info = [0u8; SOCKET_INFO];
    // SAFETY: a record of SOCKET_INFO bytes that outlives the call.
    let answered = unsafe {
        libc::proc_pidfdinfo(
            pid as c_int,
            fd,
            PROC_PIDFDSOCKETINFO,
            info.as_mut_ptr().cast(),
            SOCKET_INFO as c_int,
        )
    };
    (usize::try_from(answered) == Ok(SOCKET_INFO)).then_some(info)
}

/// Whether the socket `info` describes is the client end of the established
/// TCP connection from `client` to `server`: its local end is the client's.
/// The server's end has the same addresses the other way round.
fn is_client_end(info: &[u8; SOCKET_INFO], client: SocketAddrV4, server: SocketAddrV4) -> bool {
    let int = |at: usize| {
        let bytes: [u8; 4] = info[at..at + 4].try_into().expect("4 bytes");
        i32::from_ne_bytes(bytes)
    };
    let end = |addr: usize, port: usize| {
        let ip: [u8; 4] = info[addr + 12..addr + 16].try_into().expect("4 bytes");
        SocketAddrV4::new(Ipv4Addr::from(ip), u16::from_be(int(port) as u16))
    };
    int(SOI_KIND) == SOCKINFO_TCP
        && info[INSI_VFLAG] & INI_IPV4 != 0
        && int(TCPSI_STATE) == TSI_S_ESTABLISHED
        && end(INSI_LADDR, INSI_LPORT) == client
        && end(INSI_FADDR, INSI_FPORT) == server
}

/// The running process that holds `pid`, from one answer.
fn holder(pid: u32) -> Option<Holder> {
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    pid_info(pid, libc::PROC_PIDTBSDINFO, &mut info).ok()??;
    // SAFETY: the kernel filled the whole record.
    let info = unsafe { info.assume_init_ref() };
    Some(Holder {
        started: running_start(info)?,
        uid: info.pbi_uid,
    })
}

/// The path of the program the process runs now.
pub(super) fn executable(pid: u32) -> io::Result<PathBuf> {
    let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer holds as many bytes as the call is told.
    let length =
        unsafe { libc::proc_pidpath(pid as c_int, path.as_mut_ptr().cast(), path.len() as u32) };
    if length <= 0 {
        return Err(io::Error::last_os_error());
    }
    path.truncate(length as usize);
    Ok(PathBuf::from(OsString::from_vec(path)))
}

/// `audit_token_t` of `<bsm/audit.h>`. The kernel reads the PID from the
/// sixth word and the PID version from the eighth. The version changes
/// with every new process and every exec.
#[repr(C)]
#[derive(Clone, Copy)]
struct AuditToken([u32; 8]);

/// `TASK_AUDIT_TOKEN` of `<mach/task_info.h>`.
const TASK_AUDIT_TOKEN: libc::task_flavor_t = 15;

unsafe extern "C" {
    /// This task's own port, which `mach_task_self()` of `<mach/mach_init.h>`
    /// reads. `libc` defers it to another crate.
    static mach_task_self_: libc::mach_port_t;
    fn task_name_for_pid(
        target: libc::mach_port_t,
        pid: c_int,
        name: *mut libc::mach_port_t,
    ) -> libc::kern_return_t;
    fn mach_port_deallocate(
        task: libc::mach_port_t,
        name: libc::mach_port_t,
    ) -> libc::kern_return_t;
}

/// `proc_signal_with_audittoken` of libproc. It answers an errno, not -1.
type SignalByToken = unsafe extern "C" fn(*mut AuditToken, c_int) -> c_int;

/// The kernel's signal by audit token, looked up when first needed: Apple's
/// header counts it as private and older releases do not export it, and a
/// linked import would keep TTAM from starting there at all.
fn signal_by_token() -> Option<SignalByToken> {
    static FOUND: OnceLock<Option<SignalByToken>> = OnceLock::new();
    *FOUND.get_or_init(|| {
        // SAFETY: a NUL-terminated name, looked up in every loaded image.
        let symbol =
            unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"proc_signal_with_audittoken".as_ptr()) };
        // SAFETY: the symbol libproc exports under this name has this
        // signature.
        (!symbol.is_null())
            .then(|| unsafe { std::mem::transmute::<*mut c_void, SignalByToken>(symbol) })
    })
}

pub(super) fn ending_supported() -> bool {
    signal_by_token().is_some()
}

/// The audit token of the process that holds `pid` now. `None` when the
/// kernel gives none, which it answers alike for a process that is gone and
/// for a refusal.
fn audit_token(pid: u32) -> Option<AuditToken> {
    // SAFETY: the runtime sets this task's port before `main`.
    let own = unsafe { mach_task_self_ };
    let mut name: libc::mach_port_t = 0;
    // SAFETY: this task's own port, a PID and a place for the answer.
    let found = unsafe { task_name_for_pid(own, pid as c_int, &mut name) };
    if found != libc::KERN_SUCCESS {
        return None;
    }
    let mut token = AuditToken([0; 8]);
    let mut count = (size_of::<AuditToken>() / size_of::<libc::natural_t>()) as u32;
    // SAFETY: a name port this call owns and a record of `count` words.
    let read = unsafe {
        libc::task_info(
            name,
            TASK_AUDIT_TOKEN,
            token.0.as_mut_ptr().cast(),
            &mut count,
        )
    };
    // SAFETY: the name port is this call's own and used no more.
    unsafe { mach_port_deallocate(own, name) };
    (read == libc::KERN_SUCCESS).then_some(token)
}

/// A kqueue that reports when `pid` exits. Registered on a zombie or a
/// free PID, it fails with ESRCH.
fn watch_exit(pid: u32) -> io::Result<OwnedFd> {
    // SAFETY: no arguments.
    let raw = unsafe { libc::kqueue() };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel returned a new descriptor that we now own.
    let queue = unsafe { OwnedFd::from_raw_fd(raw) };
    let change = libc::kevent {
        ident: pid as libc::uintptr_t,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: one change that outlives the call, and no events out.
    let added = unsafe {
        libc::kevent(
            queue.as_raw_fd(),
            &change,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
    if added < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(queue)
}

/// Whether the watched process exits within `wait`.
fn exits_within(queue: &OwnedFd, wait: Duration) -> bool {
    let timeout = libc::timespec {
        tv_sec: wait.as_secs().min(i32::MAX as u64) as libc::time_t,
        tv_nsec: wait.subsec_nanos() as libc::c_long,
    };
    let mut event = MaybeUninit::<libc::kevent>::zeroed();
    // SAFETY: room for one event and a timeout, both outliving the call.
    let seen = unsafe {
        libc::kevent(
            queue.as_raw_fd(),
            std::ptr::null(),
            0,
            event.as_mut_ptr(),
            1,
            &timeout,
        )
    };
    // SAFETY: the kernel filled the one event it reports.
    seen > 0 && unsafe { event.assume_init_ref() }.fflags & libc::NOTE_EXIT != 0
}

/// A process checked to be the one a key names: its audit token and a watch
/// for its exit. See [`super::arm`].
pub struct Armed {
    token: AuditToken,
    signal: SignalByToken,
    exit: OwnedFd,
}

const METHOD: &str = "audit token";

/// Watch for the exit, read the audit token, then check the creation time.
/// See [`super::arm`].
pub(super) fn arm(key: ProcessKey) -> Result<Armed, TerminateReport> {
    let report = |outcome| TerminateReport {
        outcome,
        method: METHOD,
    };
    let Some(signal) = signal_by_token() else {
        return Err(report(Termination::Unsupported));
    };
    // The watch and the token are taken before the creation time is
    // checked. A process that holds the PID then with the expected creation
    // time started before both, so both are its own.
    let exit = watch_exit(key.pid).map_err(|error| {
        report(match error.raw_os_error() {
            Some(libc::ESRCH) => Termination::AlreadyGone,
            Some(libc::EPERM | libc::EACCES) => Termination::AccessDenied,
            _ => Termination::Failed(os_error_text(&error)),
        })
    })?;
    let Some(token) = audit_token(key.pid) else {
        return Err(report(if exits_within(&exit, Duration::ZERO) {
            Termination::AlreadyGone
        } else {
            Termination::Failed(
                "its audit token could not be obtained, which TTAM needs to signal exactly this process. Nothing was sent".into(),
            )
        }));
    };
    match identity_mismatch(key) {
        Some(outcome) => Err(report(outcome)),
        None => Ok(Armed {
            token,
            signal,
            exit,
        }),
    }
}

impl Armed {
    /// Signal by the audit token, and wait up to `wait` for the process to
    /// end.
    pub fn end(mut self, stop: Stop, wait: Duration) -> TerminateReport {
        let signal = match stop {
            Stop::Graceful => libc::SIGTERM,
            Stop::Forced => libc::SIGKILL,
        };
        // SAFETY: a token of eight words that outlives the call.
        let error = unsafe { (self.signal)(&mut self.token, signal) };
        let outcome = match error {
            0 if exits_within(&self.exit, wait) => Termination::Ended,
            0 => Termination::Sent,
            libc::ESRCH if exits_within(&self.exit, Duration::ZERO) => Termination::AlreadyGone,
            // The process is there, and its PID version changed: it ran
            // another program since its token was read.
            libc::ESRCH => Termination::Failed(
                "it started another program after it was checked. Nothing was sent".into(),
            ),
            libc::EPERM => Termination::AccessDenied,
            error => Termination::Failed(os_error_text(&io::Error::from_raw_os_error(error))),
        };
        TerminateReport {
            outcome,
            method: METHOD,
        }
    }
}

/// See [`super::file_owners`].
pub(super) fn file_owners(
    files: &[PathBuf],
    candidates: &[ProcessKey],
    missed: &Missed,
) -> FileOwners {
    super::open_files::file_owners(
        files,
        candidates,
        missed,
        super::open_files::file_identity,
        creation_token,
        open_files,
    )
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
    use super::super::Holders;
    use super::*;

    /// A `struct socket_fdinfo` of a TCP socket from `local` to `remote`, in
    /// `state`.
    fn socket_record(local: SocketAddrV4, remote: SocketAddrV4, state: i32) -> [u8; SOCKET_INFO] {
        let mut info = [0u8; SOCKET_INFO];
        let mut put = |at: usize, bytes: &[u8]| info[at..at + bytes.len()].copy_from_slice(bytes);
        put(SOI_KIND, &SOCKINFO_TCP.to_ne_bytes());
        put(INSI_VFLAG, &[INI_IPV4]);
        put(TCPSI_STATE, &state.to_ne_bytes());
        put(INSI_LPORT, &i32::from(local.port().to_be()).to_ne_bytes());
        put(INSI_FPORT, &i32::from(remote.port().to_be()).to_ne_bytes());
        put(INSI_LADDR + 12, &local.ip().octets());
        put(INSI_FADDR + 12, &remote.ip().octets());
        info
    }

    const CLIENT: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 50_000);
    const SERVER: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8_123);

    #[test]
    fn a_socket_record_is_the_client_end_only_one_way_round() {
        let client = socket_record(CLIENT, SERVER, TSI_S_ESTABLISHED);
        assert!(is_client_end(&client, CLIENT, SERVER));
        assert!(!is_client_end(&client, SERVER, CLIENT));
        let other = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 50_001);
        assert!(!is_client_end(&client, other, SERVER));
    }

    #[test]
    fn only_an_established_tcp_socket_is_a_client_end() {
        // TSI_S_SYN_SENT and TSI_S_FIN_WAIT_1 of <sys/proc_info.h>.
        for state in [2, 6] {
            let record = socket_record(CLIENT, SERVER, state);
            assert!(!is_client_end(&record, CLIENT, SERVER), "state {state}");
        }
        let mut udp = socket_record(CLIENT, SERVER, TSI_S_ESTABLISHED);
        udp[SOI_KIND..SOI_KIND + 4].copy_from_slice(&1i32.to_ne_bytes());
        assert!(!is_client_end(&udp, CLIENT, SERVER));
        let mut ipv6 = socket_record(CLIENT, SERVER, TSI_S_ESTABLISHED);
        ipv6[INSI_VFLAG] = 2;
        assert!(!is_client_end(&ipv6, CLIENT, SERVER));
    }

    #[test]
    fn the_proof_holds_only_for_one_process_of_this_user_before_and_after() {
        let euid = 501;
        let mine = Holder {
            started: 1_700_000_000_000_000,
            uid: euid,
        };
        assert!(same_holder(euid, mine, Some(mine)));
        let pid_given_to_root = Holder {
            started: mine.started + 1,
            uid: 0,
        };
        assert!(!same_holder(euid, mine, Some(pid_given_to_root)));
        let pid_given_to_another_of_mine = Holder {
            started: mine.started + 1,
            ..mine
        };
        assert!(!same_holder(euid, mine, Some(pid_given_to_another_of_mine)));
        let became_root = Holder { uid: 0, ..mine };
        assert!(!same_holder(euid, mine, Some(became_root)));
        assert!(!same_holder(euid, mine, None), "the process ended");
        let someone_else = Holder { uid: 502, ..mine };
        assert!(!same_holder(euid, someone_else, Some(someone_else)));
    }

    #[test]
    fn this_process_holds_its_own_clients_end() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let std::net::SocketAddr::V4(server) = listener.local_addr().unwrap() else {
            unreachable!("bound to IPv4");
        };
        let _client = std::net::TcpStream::connect(server).unwrap();
        let (_accepted, std::net::SocketAddr::V4(client)) = listener.accept().unwrap() else {
            unreachable!("accepted on IPv4");
        };
        assert!(holds_client_end(std::process::id(), client, server));
    }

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

    /// A file is held by the running process that holds it open, by the
    /// open file's device and inode, also through a link of another name,
    /// and only while the process that held it is the one that runs.
    #[test]
    fn a_file_is_held_by_the_running_process_that_holds_it_open() {
        // Under the temporary folder, which macOS reaches through a link.
        let tmp = tempfile::tempdir().unwrap();
        let held = tmp.path().join("store.db");
        let other = tmp.path().join("other.db");
        for file in [&held, &other] {
            std::fs::write(file, []).unwrap();
        }
        let link = tmp.path().join("link");
        std::fs::hard_link(&held, &link).unwrap();
        let holder = crate::platform::tests::Holder::start(&[&link]);
        let key = holder.key();
        let none = Missed::default();
        let files = [held.clone(), other];
        let found = file_owners(&files, &[key], &none);
        assert_eq!(
            found.answers,
            [
                Holders {
                    owners: vec![key],
                    complete: true
                },
                Holders::none()
            ]
        );
        assert_eq!(found.failed, 0);
        // Another process given the PID holds nothing.
        let after = ProcessKey {
            started: key.started + 1,
            ..key
        };
        assert_eq!(
            file_owners(&files, &[after], &none).answers[0],
            Holders::none()
        );
        // Another file at the held one's path is not the one held.
        std::fs::remove_file(&held).unwrap();
        std::fs::write(&held, []).unwrap();
        assert_eq!(
            file_owners(&files, &[key], &none).answers[0],
            Holders::none()
        );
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
