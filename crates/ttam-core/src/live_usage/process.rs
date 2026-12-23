//! The process tree of a query, which ends with it and with TTAM.

use std::process::{Child, Command};

/// Exit the process now, with every account query process it started and
/// their descendants, whatever the queries are doing. On Windows they are
/// born in the job this process joins before its first query, which the
/// system ends as the process exits. On Unix their process groups are ended
/// first, as [`groups`] says.
pub fn exit(code: i32) -> ! {
    #[cfg(unix)]
    groups::end_all();
    std::process::exit(code)
}

/// A private process group on Unix and a kill-on-close job on Windows, so
/// cleanup ends the query process with its descendants and never enumerates
/// or kills unrelated host processes. The Windows process starts suspended,
/// is put in its job before it runs any code, then resumes.
pub(super) struct ProcessTree {
    pub(super) child: Child,
    cleaned: bool,
    #[cfg(windows)]
    job: std::os::windows::io::OwnedHandle,
}

impl ProcessTree {
    pub(super) fn spawn(command: &mut Command) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
            #[cfg(target_os = "linux")]
            {
                let parent = std::process::id() as libc::pid_t;
                // SAFETY: the closure calls only prctl and getppid, which
                // are async-signal-safe, between fork and exec.
                unsafe {
                    command.pre_exec(move || {
                        // The parent is the thread that spawns, the query's
                        // worker, which outlives the query process.
                        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                        if libc::getppid() != parent {
                            return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                        }
                        Ok(())
                    });
                }
            }
            Ok(Self {
                child: groups::spawn(command)?,
                cleaned: false,
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::Foundation::HANDLE;
            use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
            #[link(name = "ntdll")]
            unsafe extern "system" {
                fn NtResumeProcess(handle: HANDLE) -> i32;
            }
            process_job()?;
            let job = kill_on_close_job()?;
            command.creation_flags(0x08000000 | 0x00000004); // CREATE_NO_WINDOW | CREATE_SUSPENDED
            let mut child = command.spawn()?;
            // SAFETY: both handles are live and owned here.
            unsafe {
                if AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) == 0
                    || NtResumeProcess(child.as_raw_handle()) < 0
                {
                    let error = std::io::Error::last_os_error();
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error);
                }
            }
            Ok(Self {
                child,
                job,
                cleaned: false,
            })
        }
    }

    /// Whether the child has exited, without reaping it on Unix: its PID and
    /// process group must stay reserved until `cleanup` signals the group.
    pub(super) fn exited(&mut self) -> bool {
        #[cfg(unix)]
        {
            let pid: libc::id_t = self.child.id();
            // SAFETY: a zeroed siginfo_t is valid, and waitid only writes it.
            // WNOWAIT leaves the child waitable for `cleanup`.
            unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                libc::waitid(
                    libc::P_PID,
                    pid,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                ) != 0
                    || info.si_pid() != 0
            }
        }
        #[cfg(windows)]
        {
            !matches!(self.child.try_wait(), Ok(None))
        }
    }

    pub(super) fn cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        #[cfg(unix)]
        {
            // The child is not reaped before this call, so its PID/group cannot
            // be recycled into an unrelated process group during this query.
            if let Ok(pid) = i32::try_from(self.child.id()) {
                // SAFETY: this group was created exclusively for our child.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
            groups::forget(self.child.id());
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            // SAFETY: this private job is owned and its handle remains open.
            unsafe {
                windows_sys::Win32::System::JobObjects::TerminateJobObject(
                    self.job.as_raw_handle(),
                    1,
                );
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// A job that ends every process in it when its last handle closes.
#[cfg(windows)]
fn kill_on_close_job() -> std::io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    // SAFETY: the job handle is owned at once. The struct pointer and size
    // match the Windows ABI.
    unsafe {
        let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if raw.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const _,
            std::mem::size_of_val(&limits) as u32,
        ) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(job)
    }
}

/// Put this process in a kill-on-close job before it starts its first query
/// process. A process is born in its creator's job, so no query process or
/// descendant of one exists outside it at any moment, and the job's only
/// handle closes as this process ends, for whatever reason: the system then
/// ends every process still in it. A query process's own job nests inside.
#[cfg(windows)]
fn process_job() -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    static JOB: std::sync::OnceLock<Result<std::os::windows::io::OwnedHandle, i32>> =
        std::sync::OnceLock::new();
    let joined = JOB.get_or_init(|| {
        let job = kill_on_close_job().map_err(|error| error.raw_os_error().unwrap_or(0))?;
        // SAFETY: the job handle is live, and the pseudo handle of this
        // process needs no closing.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == 0 {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
        }
        Ok(job)
    });
    match joined {
        Ok(_) => Ok(()),
        Err(code) => Err(std::io::Error::from_raw_os_error(*code)),
    }
}

/// The process groups of the query processes this process has started and
/// not reaped. A Unix process group outlives the process that made it, so an
/// exit that does not wait for the queries ends these first.
///
/// The lock is held only to change or read the list, never across the
/// creation of a process, so the exit never waits for one. The exit sets
/// `ENDING` before it reads the list, and a creation reads the flag after it
/// registered its group. A group registered after the exit read the list is
/// missed: its creation ends it on seeing the flag, unless the process has
/// exited first, which nothing prevents.
#[cfg(unix)]
mod groups {
    use std::process::{Child, Command};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, MutexGuard, PoisonError};

    static GROUPS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    static ENDING: AtomicBool = AtomicBool::new(false);

    fn lock() -> MutexGuard<'static, Vec<u32>> {
        GROUPS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// End the group that `pid` leads.
    fn end(pid: u32) {
        if let Ok(pid) = i32::try_from(pid) {
            // SAFETY: each group was made for one of our query processes,
            // which is not reaped while it is registered.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }

    /// Start `command`, which leads a group of its own, and register the
    /// group, unless the exit has begun. A group the exit has not read may
    /// outlive it: the kernel's parent-death signal ends the query process,
    /// but not a process it started in that moment.
    pub(super) fn spawn(command: &mut Command) -> std::io::Result<Child> {
        if ENDING.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("ttam is exiting"));
        }
        let child = command.spawn()?;
        lock().push(child.id());
        if ENDING.load(Ordering::SeqCst) {
            end(child.id());
        }
        Ok(child)
    }

    /// Forget a group before its leader is reaped, so an exit never signals
    /// a group whose ID was given to another process.
    pub(super) fn forget(pid: u32) {
        lock().retain(|group| *group != pid);
    }

    /// End every registered group, and every group registered from now on.
    pub(super) fn end_all() {
        ENDING.store(true, Ordering::SeqCst);
        for &pid in lock().iter() {
            end(pid);
        }
    }
}
