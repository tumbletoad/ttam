use super::{
    CpuReading, FileOwners, Holders, Inventory, Listed, Rotation, Stop, TerminateReport,
    Termination, codex_candidates, creation_token, writer_session,
};
use crate::model::{
    Diagnostic, Home, Missed, OwnershipResult, ProcessInfo, ProcessKey, SessionOwner,
};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME, HANDLE,
    STATUS_INFO_LENGTH_MISMATCH, UNICODE_STRING, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::System::WindowsProgramming::{
    SYSTEM_PROCESS_INFORMATION, SYSTEM_THREAD_INFORMATION,
};

const MAX_DIRECTORY_ENTRIES: usize = 4_096;
const MAX_FILE_HOLDERS: usize = 128;

/// The largest environment block read, in bytes, as on Linux.
const ENVIRONMENT_MAX: usize = 1024 * 1024;
/// Reads stay within one page, so a block that ends just before an unmapped
/// page is never read past.
const PAGE: usize = 4096;

/// The named variables of a process's current environment, in the order of
/// `names`. The block is copied out of the process's memory page by page, up
/// to its terminator and at most [`ENVIRONMENT_MAX`] bytes; a larger or
/// unreadable block is an error. Only the named values leave this function.
/// A 32-bit process under WOW64 keeps a 32-bit layout and is not read, and a
/// 32-bit build of TTAM reads none.
pub(super) fn environment_variables(
    pid: u32,
    names: &[&str],
) -> io::Result<Vec<Option<std::ffi::OsString>>> {
    use std::os::windows::ffi::OsStringExt;
    let block = environment_block(pid)?;
    Ok(names
        .iter()
        .map(|name| {
            let name: Vec<u16> = name.encode_utf16().collect();
            block
                .split(|unit| *unit == 0)
                .find_map(|entry| environment_value(entry, &name))
                .map(std::ffi::OsString::from_wide)
        })
        .collect())
}

#[cfg(not(target_pointer_width = "64"))]
fn environment_block(_pid: u32) -> io::Result<Vec<u16>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "process environments are read by 64-bit builds only",
    ))
}

/// The environment block of a 64-bit process, without its terminator.
#[cfg(target_pointer_width = "64")]
fn environment_block(pid: u32) -> io::Result<Vec<u16>> {
    let (handle, peb) = open_peb(pid)?;
    stable_block(&ProcessMemory(&handle), peb)
}

#[cfg(not(target_pointer_width = "64"))]
pub(super) fn working_directory(_pid: u32) -> io::Result<(u64, PathBuf)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "process working directories are read by 64-bit builds only",
    ))
}

/// A 64-bit process's working directory, with the creation time of the
/// process it was read from, both through one handle, which keeps that
/// process and so its PID from going.
#[cfg(target_pointer_width = "64")]
pub(super) fn working_directory(pid: u32) -> io::Result<(u64, PathBuf)> {
    use std::os::windows::ffi::OsStringExt;
    let (handle, peb) = open_peb(pid)?;
    let created = process_times(&handle)?.created;
    let directory = stable_directory(&ProcessMemory(&handle), peb)?;
    Ok((
        created,
        PathBuf::from(std::ffi::OsString::from_wide(&directory)),
    ))
}

/// A handle that reads `pid`'s memory, and the address of its PEB. A
/// 32-bit process under WOW64 keeps a 32-bit layout and is refused.
#[cfg(target_pointer_width = "64")]
fn open_peb(pid: u32) -> io::Result<(ProcessHandle, usize)> {
    use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
    use windows_sys::Win32::System::Threading::{
        IsWow64Process, PROCESS_BASIC_INFORMATION, PROCESS_VM_READ,
    };
    // SAFETY: OpenProcess takes a value PID and no borrowed pointers.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let handle = ProcessHandle(raw);
    let mut wow64 = 0;
    // SAFETY: the handle is live and `wow64` is a writable BOOL.
    if unsafe { IsWow64Process(handle.0, &mut wow64) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if wow64 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a 32-bit process keeps a 32-bit layout",
        ));
    }
    let mut info = PROCESS_BASIC_INFORMATION {
        ExitStatus: 0,
        PebBaseAddress: ptr::null_mut(),
        AffinityMask: 0,
        BasePriority: 0,
        UniqueProcessId: 0,
        InheritedFromUniqueProcessId: 0,
    };
    let mut length = 0;
    // SAFETY: `info` is a writable PROCESS_BASIC_INFORMATION of the given size.
    let status = unsafe {
        NtQueryInformationProcess(
            handle.0,
            ProcessBasicInformation,
            (&mut info as *mut PROCESS_BASIC_INFORMATION).cast(),
            std::mem::size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            &mut length,
        )
    };
    if status < 0 {
        return Err(io::Error::other("process information is not readable"));
    }
    Ok((handle, info.PebBaseAddress as usize))
}

/// Offsets in the 64-bit layouts: `PEB.ProcessParameters`,
/// `RTL_USER_PROCESS_PARAMETERS.Environment`, and the byte length and the
/// buffer of `RTL_USER_PROCESS_PARAMETERS.CurrentDirectory.DosPath`, a
/// UNICODE_STRING.
const PROCESS_PARAMETERS: usize = 0x20;
const ENVIRONMENT: usize = 0x80;
const DIRECTORY_LENGTH: usize = 0x38;
const DIRECTORY_BUFFER: usize = 0x40;
/// Copies tried before an environment that keeps changing is left unknown.
const STABLE_ATTEMPTS: usize = 3;

/// Another process's memory, read by copying.
trait Memory {
    /// Copy exactly `buffer.len()` bytes at `address`.
    fn read(&self, address: usize, buffer: &mut [u8]) -> io::Result<()>;
}

#[cfg(target_pointer_width = "64")]
struct ProcessMemory<'a>(&'a ProcessHandle);

#[cfg(target_pointer_width = "64")]
impl Memory for ProcessMemory<'_> {
    fn read(&self, address: usize, buffer: &mut [u8]) -> io::Result<()> {
        use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
        let mut copied = 0;
        // SAFETY: the handle is live and the destination is our own writable
        // buffer of the given length. The source is read by the kernel, which
        // fails the call for memory the process has not mapped.
        let ok = unsafe {
            ReadProcessMemory(
                self.0.0,
                address as *const std::ffi::c_void,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut copied,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if copied != buffer.len() {
            return Err(io::Error::other("process memory read was short"));
        }
        Ok(())
    }
}

/// The environment block, copied while the process may change it. A copy
/// counts only when two copies agree and the parameter and environment
/// pointers are the same before and after them, so a block that was replaced
/// or edited in place during the copy is never taken. After
/// [`STABLE_ATTEMPTS`] changing copies it is an error: unknown for now, and
/// read again at the next scan.
fn stable_block(memory: &impl Memory, peb: usize) -> io::Result<Vec<u16>> {
    for _ in 0..STABLE_ATTEMPTS {
        let pointers = |memory: &dyn Memory| -> io::Result<(usize, usize)> {
            let parameters = read_pointer(memory, peb, PROCESS_PARAMETERS)?;
            Ok((parameters, read_pointer(memory, parameters, ENVIRONMENT)?))
        };
        let before = pointers(memory)?;
        let first = copy_block(memory, before.1);
        let second = copy_block(memory, before.1);
        if pointers(memory)? != before {
            continue;
        }
        match (first, second) {
            (Ok(first), Ok(second)) if first == second => return Ok(first),
            (Ok(_), Ok(_)) => continue,
            // The same block, unreadable or too large both times.
            (Err(error), Err(_)) => return Err(error),
            _ => continue,
        }
    }
    Err(io::Error::other(
        "environment block kept changing while it was read",
    ))
}

/// The block at `start` up to its terminator, at most [`ENVIRONMENT_MAX`]
/// bytes, one page at a time.
fn copy_block(memory: &(impl Memory + ?Sized), start: usize) -> io::Result<Vec<u16>> {
    if !start.is_multiple_of(2) {
        return Err(io::Error::other("environment block is misaligned"));
    }
    let mut units: Vec<u16> = Vec::new();
    let mut at = start;
    let mut buffer = [0u8; PAGE];
    loop {
        let read = (PAGE - at % PAGE).min(ENVIRONMENT_MAX - units.len() * 2);
        if read == 0 {
            return Err(io::Error::other("environment block exceeds the read limit"));
        }
        memory.read(at, &mut buffer[..read])?;
        for pair in buffer[..read].as_chunks::<2>().0 {
            let unit = u16::from_ne_bytes(*pair);
            // Each entry ends in a NUL and the block in a second one. An
            // empty block is a lone pair of NULs.
            if unit == 0 && units.last().is_none_or(|last| *last == 0) {
                units.pop();
                return Ok(units);
            }
            units.push(unit);
        }
        at = at
            .checked_add(read)
            .ok_or_else(|| io::Error::other("environment block runs past the address space"))?;
    }
}

/// A pointer-sized value at `base + offset` in the process's memory.
fn read_pointer(memory: &(impl Memory + ?Sized), base: usize, offset: usize) -> io::Result<usize> {
    if base == 0 {
        return Err(io::Error::other("null process structure"));
    }
    let address = base
        .checked_add(offset)
        .ok_or_else(|| io::Error::other("process structure out of range"))?;
    let mut bytes = [0u8; std::mem::size_of::<usize>()];
    memory.read(address, &mut bytes)?;
    Ok(usize::from_ne_bytes(bytes))
}

/// The working directory, copied while the process may change it, as
/// [`stable_block`] copies the environment: a copy counts only when two
/// copies agree and the parameter pointer and the path's length and buffer
/// are the same before and after them.
fn stable_directory(memory: &impl Memory, peb: usize) -> io::Result<Vec<u16>> {
    let header = |memory: &dyn Memory| -> io::Result<(usize, u16, usize)> {
        let parameters = read_pointer(memory, peb, PROCESS_PARAMETERS)?;
        let mut length = [0u8; 2];
        let at = parameters
            .checked_add(DIRECTORY_LENGTH)
            .ok_or_else(|| io::Error::other("process structure out of range"))?;
        memory.read(at, &mut length)?;
        let buffer = read_pointer(memory, parameters, DIRECTORY_BUFFER)?;
        Ok((parameters, u16::from_ne_bytes(length), buffer))
    };
    for _ in 0..STABLE_ATTEMPTS {
        let before = header(memory)?;
        let first = copy_path(memory, before.1, before.2);
        let second = copy_path(memory, before.1, before.2);
        if header(memory)? != before {
            continue;
        }
        match (first, second) {
            (Ok(first), Ok(second)) if first == second => return Ok(first),
            (Ok(_), Ok(_)) => continue,
            (Err(error), Err(_)) => return Err(error),
            _ => continue,
        }
    }
    Err(io::Error::other(
        "working directory kept changing while it was read",
    ))
}

/// The `length` bytes of a counted path at `at`. A path that is empty, of
/// an odd number of bytes or with a NUL inside is not a whole path.
fn copy_path(memory: &(impl Memory + ?Sized), length: u16, at: usize) -> io::Result<Vec<u16>> {
    if length == 0 || !length.is_multiple_of(2) || at == 0 || !at.is_multiple_of(2) {
        return Err(io::Error::other("working directory is not whole"));
    }
    let mut bytes = vec![0u8; usize::from(length)];
    memory.read(at, &mut bytes)?;
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_ne_bytes(*pair))
        .collect();
    if units.contains(&0) {
        return Err(io::Error::other("working directory holds a NUL"));
    }
    Ok(units)
}

/// The most the process list may take. It holds every thread too: about
/// 1.3 MiB with 470 processes.
const PROCESS_LIST_MAX: usize = 64 * 1024 * 1024;

/// The room to ask for after a list that takes `length` bytes, so that the
/// next one seldom asks twice.
fn room_for(length: usize) -> usize {
    length.saturating_add(length / 4).min(PROCESS_LIST_MAX)
}

/// Every process, from one list. Toolhelp's snapshot asks the kernel for the
/// same list and copies it again for each process.
pub(super) fn processes() -> io::Result<Inventory> {
    use windows_sys::Wdk::System::SystemInformation::{
        NtQuerySystemInformation, SystemProcessInformation,
    };
    static ROOM: AtomicUsize = AtomicUsize::new(2 * 1024 * 1024);
    loop {
        // Whole u64s keep every entry aligned.
        let mut buffer = vec![0u64; ROOM.load(Ordering::Relaxed).div_ceil(8)];
        let size = std::mem::size_of_val(buffer.as_slice());
        let mut length = 0;
        // SAFETY: `buffer` is writable for `size` bytes.
        let status = unsafe {
            NtQuerySystemInformation(
                SystemProcessInformation,
                buffer.as_mut_ptr().cast(),
                size as u32,
                &mut length,
            )
        };
        let length = length as usize;
        if status == STATUS_INFO_LENGTH_MISMATCH && size < PROCESS_LIST_MAX {
            ROOM.store(room_for(length.max(size)), Ordering::Relaxed);
            continue;
        }
        if status < 0 {
            return Err(io::Error::other("the process list is not readable"));
        }
        let inventory = list_entries(&buffer, length)?;
        ROOM.store(room_for(length), Ordering::Relaxed);
        return Ok(inventory);
    }
}

/// The entries of the process list, `length` bytes that the kernel wrote into
/// `buffer`. A list that leaves those bytes or contradicts itself is not read
/// at all, since a part of it would pass for every process.
fn list_entries(buffer: &[u64], length: usize) -> io::Result<Inventory> {
    // SAFETY: a u64 is eight bytes, and any address does for a byte.
    let bytes = unsafe {
        std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), std::mem::size_of_val(buffer))
    };
    let read = || {
        let mut inventory = Inventory::new();
        let mut rest = bytes.get(..length)?;
        loop {
            // An entry begins with the offset of the next one, and the last
            // with none.
            let next = u32::from_ne_bytes(*rest.first_chunk()?) as usize;
            let end = if next == 0 { rest.len() } else { next };
            let (entry, after) = rest.split_at_checked(end)?;
            let (pid, listed) = list_entry(entry)?;
            if inventory.insert(pid, listed).is_some() {
                return None;
            }
            if next == 0 {
                return Some(inventory);
            }
            rest = after;
        }
    };
    read().ok_or_else(|| io::Error::other("the process list contradicts itself"))
}

/// The process of one entry: a header, a record of each thread, and after them
/// the name that the header points to. None when the entry does not hold them.
/// The Windows headers call two of the fields read here reserved: the creation
/// FILETIME, 24 bytes into `Reserved1`, and the parent PID, `Reserved2`.
fn list_entry(entry: &[u8]) -> Option<(u32, Listed)> {
    const HEADER: usize = std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>();
    const THREAD: usize = std::mem::size_of::<SYSTEM_THREAD_INFORMATION>();
    let (header, rest) = entry.split_at_checked(HEADER)?;
    // SAFETY: `header` has the bytes of one, and any bytes make one.
    let header =
        unsafe { ptr::read_unaligned(header.as_ptr().cast::<SYSTEM_PROCESS_INFORMATION>()) };
    let rest = rest.get((header.NumberOfThreads as usize).checked_mul(THREAD)?..)?;
    let UNICODE_STRING {
        Length: length,
        MaximumLength: room,
        Buffer: start,
    } = header.ImageName;
    // The idle process has no name.
    let name = if length == 0 {
        &[]
    } else {
        let at = start.addr().wrapping_sub(rest.as_ptr().addr());
        rest.get(at..)?.get(..usize::from(length))?
    };
    let (units, half) = name.as_chunks::<2>();
    if length > room || !half.is_empty() || !start.addr().is_multiple_of(2) {
        return None;
    }
    let units = units.iter().map(|unit| u16::from_ne_bytes(*unit));
    let created = header.Reserved1.last_chunk::<24>()?.first_chunk()?;
    let listed = Listed {
        name: char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect(),
        parent: Some(header.Reserved2 as u32).filter(|pid| *pid != 0),
        created: u64::from_ne_bytes(*created),
        rss_bytes: header.WorkingSetSize as u64,
    };
    Some((header.UniqueProcessId as u32, listed))
}

/// The name of this machine, as its DNS name begins.
pub(super) fn host_name() -> Option<String> {
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNamePhysicalDnsHostname, GetComputerNameExW,
    };
    // A DNS label has at most 63 characters.
    let mut name = [0u16; 256];
    let mut length = name.len() as u32;
    // SAFETY: `name` is writable for `length` units.
    let ok = unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            name.as_mut_ptr(),
            &mut length,
        )
    };
    let name = name.get(..length as usize)?;
    (ok != 0).then(|| String::from_utf16_lossy(name))
}

/// The longest command line Windows gives a process, in UTF-16 units.
const COMMAND_LINE_MAX: usize = 32_767;

/// A process's arguments, with the creation time of the process they were
/// read from. Both come through one handle, which keeps that process and so
/// its PID from going: the arguments are that process's.
pub(super) fn arguments(pid: u32) -> io::Result<(u64, Vec<std::ffi::OsString>)> {
    let handle = open_limited(pid)?;
    let created = process_times(&handle)?.created;
    Ok((created, command_line(&handle)?))
}

/// A process's executable, with its creation time as in [`arguments`].
pub(super) fn executable(pid: u32) -> io::Result<(u64, PathBuf)> {
    let handle = open_limited(pid)?;
    let created = process_times(&handle)?.created;
    Ok((created, image(&handle)?))
}

/// A running process's creation time, executable and arguments, all
/// through one handle, as [`arguments`] reads them.
pub(super) fn program(pid: u32) -> io::Result<(u64, PathBuf, Vec<std::ffi::OsString>)> {
    let handle = open_limited(pid)?;
    let times = process_times(&handle)?;
    if times.exited != 0 {
        return Err(io::Error::other("process has exited"));
    }
    Ok((times.created, image(&handle)?, command_line(&handle)?))
}

fn open_limited(pid: u32) -> io::Result<ProcessHandle> {
    // SAFETY: OpenProcess takes a value PID and no borrowed pointers.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(ProcessHandle(raw))
}

/// The path of the process's executable.
fn image(handle: &ProcessHandle) -> io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Threading::{PROCESS_NAME_WIN32, QueryFullProcessImageNameW};
    let mut buffer = vec![0u16; COMMAND_LINE_MAX + 1];
    let mut length = buffer.len() as u32;
    // SAFETY: the handle is live, `buffer` is writable for `length` units
    // and `length` is a writable u32.
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle.0,
            PROCESS_NAME_WIN32,
            buffer.as_mut_ptr(),
            &mut length,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let length = (length as usize).min(buffer.len());
    Ok(PathBuf::from(std::ffi::OsString::from_wide(
        &buffer[..length],
    )))
}

/// The kernel gives the command line (`ProcessCommandLineInformation`), and
/// `CommandLineToArgvW` splits it as a C runtime does, an empty quoted
/// argument kept. A counted string of an odd number of bytes is not a
/// whole command line, and an empty one is an error, since
/// `CommandLineToArgvW` would give this process's own path for it.
fn command_line(handle: &ProcessHandle) -> io::Result<Vec<std::ffi::OsString>> {
    use windows_sys::Wdk::System::Threading::{
        NtQueryInformationProcess, ProcessCommandLineInformation,
    };
    let header = std::mem::size_of::<UNICODE_STRING>();
    // Whole u64s keep the UNICODE_STRING at the start aligned.
    let mut buffer = vec![0u64; (header + 2 * COMMAND_LINE_MAX).div_ceil(8) + 1];
    let size = std::mem::size_of_val(buffer.as_slice());
    let mut length = 0;
    // SAFETY: the handle is live and `buffer` is writable for `size` bytes.
    let status = unsafe {
        NtQueryInformationProcess(
            handle.0,
            ProcessCommandLineInformation,
            buffer.as_mut_ptr().cast(),
            size as u32,
            &mut length,
        )
    };
    if status < 0 {
        return Err(io::Error::other("process command line is not readable"));
    }
    // SAFETY: the call succeeded, so the buffer starts with a UNICODE_STRING.
    let line = unsafe { ptr::read(buffer.as_ptr().cast::<UNICODE_STRING>()) };
    let start = (line.Buffer as usize).wrapping_sub(buffer.as_ptr() as usize);
    if !line.Length.is_multiple_of(2) {
        return Err(io::Error::other("process command line is not whole"));
    }
    let units = usize::from(line.Length) / 2;
    if line.Buffer.is_null()
        || !start.is_multiple_of(2)
        || start.checked_add(2 * units).is_none_or(|end| end > size)
    {
        return Err(io::Error::other("process command line is out of range"));
    }
    // SAFETY: the range was checked to lie within `buffer`, aligned for u16.
    let line = unsafe { std::slice::from_raw_parts(line.Buffer.cast_const(), units) };
    split_command_line(line)
}

/// The arguments of the command line `line`, as `CommandLineToArgvW` splits
/// it. A process can write its own command line, a NUL inside it included,
/// and `CommandLineToArgvW` stops at a NUL: a line that holds one is not
/// read, since its arguments up to there may be a server's taken for a
/// CLI's.
pub(super) fn split_command_line(line: &[u16]) -> io::Result<Vec<std::ffi::OsString>> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::UI::Shell::CommandLineToArgvW;
    if line.is_empty() {
        return Err(io::Error::other("process command line is empty"));
    }
    if line.contains(&0) {
        return Err(io::Error::other("process command line holds a NUL"));
    }
    let mut line = line.to_vec();
    line.push(0);
    let mut count = 0;
    // SAFETY: `line` ends in a NUL and `count` is a writable i32.
    let argv = unsafe { CommandLineToArgvW(line.as_ptr(), &mut count) };
    if argv.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `argv` holds `count` NUL-terminated strings until it is freed.
    let args = unsafe { std::slice::from_raw_parts(argv, usize::try_from(count).unwrap_or(0)) }
        .iter()
        .map(|&arg| {
            // SAFETY: each argument is NUL-terminated within the allocation.
            let length = (0..).take_while(|&at| unsafe { *arg.add(at) } != 0).count();
            // SAFETY: `length` units precede the NUL.
            std::ffi::OsString::from_wide(unsafe { std::slice::from_raw_parts(arg, length) })
        })
        .collect();
    // SAFETY: `argv` came from CommandLineToArgvW and is freed once.
    unsafe { LocalFree(argv.cast()) };
    Ok(args)
}

/// The profile directory of the user a process runs as: the home directory
/// a Rust program finds through the known Profile folder, whatever its
/// environment says.
pub(super) fn profile_directory(pid: u32) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Security::TOKEN_QUERY;
    use windows_sys::Win32::System::Threading::OpenProcessToken;
    use windows_sys::Win32::UI::Shell::GetUserProfileDirectoryW;
    // SAFETY: OpenProcess takes a value PID and no borrowed pointers.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return None;
    }
    let process = ProcessHandle(raw);
    let mut token = ptr::null_mut();
    // SAFETY: the process handle is live and `token` is a writable HANDLE.
    if unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let token = ProcessHandle(token);
    let mut buffer = vec![0u16; 32_768];
    let mut size = buffer.len() as u32;
    // SAFETY: the token is live and the buffer holds `size` UTF-16 units.
    if unsafe { GetUserProfileDirectoryW(token.0, buffer.as_mut_ptr(), &mut size) } == 0 {
        return None;
    }
    let length = buffer.iter().position(|unit| *unit == 0)?;
    Some(PathBuf::from(std::ffi::OsString::from_wide(
        &buffer[..length],
    )))
}

/// Whether this process's token is elevated.
pub(super) fn elevated() -> Option<bool> {
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token = ptr::null_mut();
    // SAFETY: GetCurrentProcess has no preconditions and its pseudo handle
    // needs no closing; `token` is a writable HANDLE.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let token = ProcessHandle(token);
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let size = std::mem::size_of::<TOKEN_ELEVATION>() as u32;
    let mut written = 0;
    // SAFETY: the token is live and `elevation` holds `size` bytes.
    let read = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            (&raw mut elevation).cast(),
            size,
            &mut written,
        )
    };
    (read != 0 && written == size).then_some(elevation.TokenIsElevated != 0)
}

/// The value of an environment entry `NAME=value` when its name is `name`.
/// Windows compares names without regard to ASCII case.
fn environment_value<'a>(entry: &'a [u16], name: &[u16]) -> Option<&'a [u16]> {
    let (key, rest) = entry.split_at_checked(name.len())?;
    let same = key.iter().zip(name).all(|(a, b)| fold(*a) == fold(*b));
    (same && rest.first() == Some(&u16::from(b'='))).then(|| &rest[1..])
}

fn fold(unit: u16) -> u16 {
    if (u16::from(b'a')..=u16::from(b'z')).contains(&unit) {
        unit - 32
    } else {
        unit
    }
}

struct ProcessHandle(HANDLE);

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        // SAFETY: this handle was returned by OpenProcess and is closed once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// A process handle checked to hold the process a key names, opened with
/// the right to terminate it: see [`super::arm`].
pub struct Armed(ProcessHandle);

/// Open one process's handle and compare the creation time read from that
/// handle, which [`Armed::end`] then terminates. A handle keeps the process
/// object and its PID alive, so PID reuse cannot redirect it. See
/// [`super::arm`].
pub(super) fn arm(key: ProcessKey) -> Result<Armed, TerminateReport> {
    let report = |outcome| TerminateReport {
        outcome,
        method: "process handle",
    };
    // SAFETY: OpenProcess accepts a value PID and no borrowed pointers.
    let raw = unsafe {
        OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            key.pid,
        )
    };
    if raw.is_null() {
        let error = io::Error::last_os_error();
        return Err(report(match error.raw_os_error() {
            Some(code) if code == ERROR_INVALID_PARAMETER as i32 => Termination::AlreadyGone,
            Some(code) if code == ERROR_ACCESS_DENIED as i32 => Termination::AccessDenied,
            _ => Termination::Failed(os_error_text(&error)),
        }));
    }
    let handle = ProcessHandle(raw);
    match process_times(&handle) {
        Ok(times) if times.exited != 0 => Err(report(Termination::AlreadyGone)),
        Ok(times) if times.created != key.started => Err(report(Termination::IdentityChanged)),
        Ok(_) => Ok(Armed(handle)),
        Err(error) => Err(report(Termination::Failed(os_error_text(&error)))),
    }
}

impl Armed {
    /// Terminate through the handle, and wait up to `wait` for the process
    /// to end. Windows has only forced termination, whatever `stop` says.
    pub fn end(self, _: Stop, wait: Duration) -> TerminateReport {
        let report = |outcome| TerminateReport {
            outcome,
            method: "process handle",
        };
        let handle = self.0;
        // SAFETY: the handle is live and was opened with PROCESS_TERMINATE.
        if unsafe { TerminateProcess(handle.0, 1) } == 0 {
            let error = io::Error::last_os_error();
            // TerminateProcess also reports access denied for a process that
            // is already exiting.
            if matches!(process_times(&handle), Ok(times) if times.exited != 0) {
                return report(Termination::AlreadyGone);
            }
            return report(match error.raw_os_error() {
                Some(code) if code == ERROR_ACCESS_DENIED as i32 => Termination::AccessDenied,
                _ => Termination::Failed(os_error_text(&error)),
            });
        }
        let timeout = wait.as_millis().min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: the handle is live and was opened with SYNCHRONIZE.
        let waited = unsafe { WaitForSingleObject(handle.0, timeout) };
        report(if waited == WAIT_OBJECT_0 {
            Termination::Ended
        } else {
            Termination::Sent
        })
    }
}

/// An OS error without paths or arguments.
fn os_error_text(error: &io::Error) -> String {
    error
        .raw_os_error()
        .map(|code| format!("OS error {code}"))
        .unwrap_or_else(|| format!("{:?}", error.kind()))
}

/// A running process's creation time and its CPU time, from one call.
pub(super) fn identity(pid: u32) -> io::Result<Option<(u64, Option<CpuReading>)>> {
    // Query rights only. Only `arm` opens a handle that can act.
    // SAFETY: OpenProcess accepts a value PID and no borrowed pointers.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(None);
        }
        return Err(error);
    }
    let times = process_times(&ProcessHandle(raw))?;
    Ok((times.exited == 0).then_some((times.created, Some(times.cpu))))
}

struct ProcessTimes {
    created: u64,
    /// 0 while the process runs.
    exited: u64,
    /// Kernel plus user time of all of the process's threads, also those
    /// that ended, and none of its children's.
    cpu: CpuReading,
}

fn process_times(handle: &ProcessHandle) -> io::Result<ProcessTimes> {
    /// FILETIME counts 100 ns.
    const PER_MS: u64 = 10_000;
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: handle is live and all output FILETIMEs are initialized and writable.
    let ok =
        unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) };
    let at = std::time::Instant::now();
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ProcessTimes {
        created: filetime(created),
        exited: filetime(exited),
        cpu: CpuReading {
            cpu_ms: filetime(kernel).saturating_add(filetime(user)) / PER_MS,
            at,
        },
    })
}

fn filetime(value: FILETIME) -> u64 {
    (u64::from(value.dwHighDateTime) << 32) | u64::from(value.dwLowDateTime)
}

/// The process IDs the kernel lists as holding `path` open, other than the
/// handle this query opens. A missing file has no holders.
fn holding_pids(path: &Path) -> io::Result<Vec<u32>> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Wdk::Storage::FileSystem::{
        FileProcessIdsUsingFileInformation, NtQueryInformationFile,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    // Attribute access with full sharing never makes the agent's own open
    // fail with a sharing violation. A classic delete of the file stays
    // pending until this handle closes (see docs/design.md).
    let file = match fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    /// `FILE_PROCESS_IDS_USING_FILE_INFORMATION` with room for
    /// [`MAX_FILE_HOLDERS`] entries.
    #[repr(C)]
    struct ProcessIds {
        count: u32,
        pids: [usize; MAX_FILE_HOLDERS],
    }
    let mut ids = ProcessIds {
        count: 0,
        pids: [0; MAX_FILE_HOLDERS],
    };
    // SAFETY: an all-zero IO_STATUS_BLOCK is a valid output value.
    let mut status_block: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is live for the call, and `ids` is a writable buffer
    // of the given size in the layout this information class fills.
    let status = unsafe {
        NtQueryInformationFile(
            file.as_raw_handle(),
            &mut status_block,
            (&mut ids as *mut ProcessIds).cast(),
            std::mem::size_of::<ProcessIds>() as u32,
            FileProcessIdsUsingFileInformation,
        )
    };
    if status == STATUS_INFO_LENGTH_MISMATCH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file holder count exceeded safety limit",
        ));
    }
    if status < 0 {
        return Err(io::Error::other(format!("NTSTATUS {status:#010x}")));
    }
    let count = ids.count as usize;
    if count > MAX_FILE_HOLDERS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file holder count exceeded the buffer",
        ));
    }
    // A process ID is a DWORD, listed pointer-sized.
    let mut pids: Vec<u32> = ids.pids[..count]
        .iter()
        .filter_map(|pid| u32::try_from(*pid).ok())
        .collect();
    pids.sort_unstable();
    pids.dedup();
    Ok(pids)
}

/// What one file query found among the candidate processes.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Verified {
    /// Candidates that hold the file open, each with its creation time read
    /// again after the query.
    pub owners: Vec<ProcessKey>,
    /// Candidates the kernel named whose identity could not be read again.
    pub unchecked: Vec<ProcessKey>,
    /// Processes the kernel named that the scan missed, which may be candidates.
    pub missed: usize,
}

/// The processes among `candidates` that hold each of `files` open, in the
/// order of `files`. Every file is asked afresh, and an owner counts only
/// when its creation time, read after the query, still matches: the
/// candidate was alive before and after the query under the same identity,
/// so it was the process with that PID when the kernel named it. Once
/// `stop` is set no further file is asked, so the answer can be shorter
/// than `files`.
pub(super) fn file_holders(
    files: &[PathBuf],
    candidates: &[ProcessKey],
    missed: &Missed,
    stop: &AtomicBool,
) -> Vec<io::Result<Verified>> {
    let candidates: HashMap<u32, u64> = candidates
        .iter()
        .map(|key| (key.pid, key.started))
        .collect();
    files
        .iter()
        .map_while(|path| {
            (!stop.load(Ordering::Relaxed)).then(|| {
                let holders = holding_pids(path)
                    .map(|pids| verified_holders(&pids, &candidates, missed, creation_token));
                // One question can take seconds on a loaded machine.
                crate::watch::progress();
                holders
            })
        })
        .collect()
}

/// See [`super::file_owners`].
pub(super) fn file_owners(
    files: &[PathBuf],
    candidates: &[ProcessKey],
    missed: &Missed,
    stop: &AtomicBool,
) -> FileOwners {
    summarize(file_holders(files, candidates, missed, stop))
}

fn summarize(answers: Vec<io::Result<Verified>>) -> FileOwners {
    let mut found = FileOwners::default();
    for answer in answers {
        found.answers.push(match answer {
            Ok(verified) => {
                let unverified = verified.missed + verified.unchecked.len();
                found.unverified += unverified;
                Holders {
                    owners: verified.owners,
                    complete: unverified == 0,
                }
            }
            Err(error) => {
                found.failed += 1;
                found.failure = Some(os_code(&error));
                Holders::default()
            }
        });
    }
    found
}

fn verified_holders(
    pids: &[u32],
    candidates: &HashMap<u32, u64>,
    missed: &Missed,
    mut identity: impl FnMut(u32) -> io::Result<Option<u64>>,
) -> Verified {
    let mut holders = Verified::default();
    for pid in pids {
        let Some(started) = candidates.get(pid) else {
            if missed.may_hide(*pid) {
                holders.missed += 1;
            }
            continue;
        };
        match identity(*pid) {
            Ok(Some(token)) if token == *started => holders.owners.push(ProcessKey {
                pid: *pid,
                started: *started,
            }),
            Err(_) => holders.unchecked.push(ProcessKey {
                pid: *pid,
                started: *started,
            }),
            _ => {}
        }
    }
    holders
}

pub(super) fn codex_owners(
    home: &Home,
    processes: &[ProcessInfo],
    missed: &Missed,
    rotation: &mut Rotation,
    stop: &AtomicBool,
    limit: usize,
) -> OwnershipResult {
    let mut result = OwnershipResult::default();
    let candidates: Vec<_> = codex_candidates(processes).collect();
    if candidates.is_empty() {
        return result;
    }
    let directory = match std::path::absolute(home.path.join("thread-writer-locks")) {
        Ok(path) => path,
        Err(error) => {
            result.unchecked_owners.extend(candidates);
            result.diagnostics.push(query_error(
                "Writer resource directory could not be resolved",
                &error,
            ));
            return result;
        }
    };
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            result.diagnostics.push(Diagnostic::info("codex ownership", "No per-thread writer resource directory is present; Windows legacy rollout ownership is not available."));
            return result;
        }
        Err(error) => {
            result.unchecked_owners.extend(candidates);
            result.diagnostics.push(query_error(
                "Writer resource directory could not be read",
                &error,
            ));
            return result;
        }
    };
    let mut resources = Vec::<(String, PathBuf)>::new();
    let mut limited = false;
    let mut directory_errors = 0;
    for (index, entry) in entries.take(MAX_DIRECTORY_ENTRIES + 1).enumerate() {
        crate::watch::progress();
        if index == MAX_DIRECTORY_ENTRIES {
            limited = true;
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                directory_errors += 1;
                continue;
            }
        };
        let Some(session_id) = writer_session(&entry.path()) else {
            continue;
        };
        match entry.file_type() {
            Ok(kind) if kind.is_file() => resources.push((session_id, entry.path())),
            Ok(_) => {}
            Err(_) => directory_errors += 1,
        }
    }
    resources.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let (sessions, paths): (Vec<String>, Vec<PathBuf>) = resources.into_iter().unzip();
    let (chosen, all) = rotation.choose(&sessions, limit);
    let asked: Vec<PathBuf> = chosen.iter().map(|&n| paths[n].clone()).collect();
    let answers = file_holders(&asked, &candidates, missed, stop);
    // An unasked or unreadable file could belong to any candidate. A PID
    // named by the kernel but not reverified affects only that candidate.
    if limited
        || !all
        || directory_errors > 0
        || answers.len() < asked.len()
        || answers.iter().any(Result::is_err)
    {
        result.unchecked_owners.extend(candidates);
    } else {
        for answer in answers.iter().flatten() {
            result.unchecked_owners.extend(&answer.unchecked);
        }
    }
    let found = summarize(answers);
    rotation.found(
        chosen
            .iter()
            .zip(&found.answers)
            .map(|(&n, holders)| (sessions[n].as_str(), holders.held())),
    );
    for (&n, holders) in chosen.iter().zip(&found.answers) {
        for owner in &holders.owners {
            result.owners.push(SessionOwner {
                session_id: sessions[n].clone(),
                owner: *owner,
                evidence: super::CODEX_WRITER_OWNER_WINDOWS.into(),
                rollout_path: None,
            });
        }
    }
    if let Some(failure) = &found.failure {
        result.diagnostics.push(Diagnostic::warning(
            "codex ownership",
            format!(
                "{} native writer resource queries failed; ownership coverage is incomplete ({failure}).",
                found.failed
            ),
        ));
    }
    if directory_errors > 0 || found.unverified > 0 {
        result.diagnostics.push(Diagnostic::warning("codex ownership", format!("{directory_errors} resource entries and {} process identity reads were inaccessible; ownership coverage is incomplete.", found.unverified)));
    }
    if limited {
        result.diagnostics.push(Diagnostic::warning("codex ownership", format!("Writer resource discovery reached its limit of {MAX_DIRECTORY_ENTRIES} directory entries; coverage is incomplete.")));
    }
    if !all {
        result.diagnostics.push(Diagnostic::warning(
            "codex ownership",
            format!(
                "{} writer locks exceed the limit of {limit} per pass. Checks rotate. TTAM cannot end any Codex process until one pass can check them all.",
                sessions.len()
            ),
        ));
    }
    result
}

fn query_error(message: &str, error: &io::Error) -> Diagnostic {
    Diagnostic::warning(
        "codex ownership",
        format!("{message} ({}).", os_code(error)),
    )
}

/// An OS error's code or kind. Paths and command lines stay out of
/// diagnostics.
fn os_code(error: &io::Error) -> String {
    error
        .raw_os_error()
        .map(|code| format!("OS code {code}"))
        .unwrap_or_else(|| format!("{:?}", error.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::AtomicUsize;

    const ENTRY: usize = 512;
    const THREADS_AT: usize = std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>();
    const THREADS_END: usize = THREADS_AT + std::mem::size_of::<SYSTEM_THREAD_INFORMATION>();
    const NAME_AT: usize = 384;
    const NAME: &str = "claude.exe";

    /// What `list_entries` reads from the first `length` bytes of a list of
    /// the PIDs 0 and 8 with a thread each, once `change` changed its entries.
    /// Room for a third follows the list, zeroed as the scan's is.
    fn listed(
        length: usize,
        change: impl Fn(&mut [SYSTEM_PROCESS_INFORMATION; 2]),
    ) -> io::Result<Inventory> {
        let mut buffer = vec![0u64; 3 * ENTRY / 8];
        let start = buffer.as_mut_ptr();
        let name: Vec<u16> = NAME.encode_utf16().collect();
        let mut entries = [0, 1].map(|n| {
            // SAFETY: zeroes make an entry.
            let mut entry: SYSTEM_PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
            entry.NextEntryOffset = if n == 0 { ENTRY as u32 } else { 0 };
            entry.NumberOfThreads = 1;
            entry.UniqueProcessId = ptr::without_provenance_mut(8 * n);
            entry.ImageName = UNICODE_STRING {
                Length: 2 * name.len() as u16,
                MaximumLength: 2 * name.len() as u16,
                Buffer: start.wrapping_byte_add(n * ENTRY + NAME_AT).cast(),
            };
            entry
        });
        change(&mut entries);
        for (n, entry) in entries.into_iter().enumerate() {
            // SAFETY: both lie within `buffer`, which has room for three.
            unsafe {
                let at = start.byte_add(n * ENTRY);
                at.cast::<SYSTEM_PROCESS_INFORMATION>()
                    .write_unaligned(entry);
                let at = at.byte_add(NAME_AT).cast::<u16>();
                ptr::copy_nonoverlapping(name.as_ptr(), at, name.len());
            }
        }
        list_entries(&buffer, length)
    }

    #[test]
    fn a_process_list_is_read_whole_or_not_at_all() {
        // Its last byte is the end of the last name.
        const WHOLE: usize = ENTRY + NAME_AT + 2 * NAME.len();
        let inventory = listed(WHOLE, |_| {}).unwrap();
        let mut names: Vec<_> = inventory.iter().map(|(pid, l)| (*pid, &*l.name)).collect();
        names.sort_unstable();
        assert_eq!(names, [(0, NAME), (8, NAME)]);

        type Change = fn(&mut [SYSTEM_PROCESS_INFORMATION; 2]);
        let broken: [(&str, usize, Change); 18] = [
            ("nothing", 0, |_| {}),
            ("more than the buffer holds", 3 * ENTRY + 1, |_| {}),
            ("a cut name", WHOLE - 1, |_| {}),
            ("a cut entry", ENTRY + 8, |_| {}),
            ("no second entry", ENTRY, |_| {}),
            ("a next entry after the end", 2 * ENTRY, |e| {
                e[1].NextEntryOffset = ENTRY as u32;
            }),
            ("a next entry far away", 2 * ENTRY, |e| {
                e[1].NextEntryOffset = 0u32.wrapping_sub(ENTRY as u32);
            }),
            ("a next entry within this header", WHOLE, |e| {
                e[0].NextEntryOffset = 8;
            }),
            ("a next entry within the threads", WHOLE, |e| {
                e[0].NextEntryOffset = THREADS_END as u32 - 8;
            }),
            ("a next entry before the name", WHOLE, |e| {
                e[0].NextEntryOffset = THREADS_END as u32;
            }),
            ("more threads than fit", WHOLE, |e| {
                e[0].NumberOfThreads = u32::MAX;
            }),
            ("a name within the threads", WHOLE, |e| {
                let name = &mut e[0].ImageName.Buffer;
                *name = name.wrapping_byte_sub(NAME_AT - THREADS_AT);
            }),
            ("a PID twice", WHOLE, |e| {
                e[1].UniqueProcessId = e[0].UniqueProcessId;
            }),
            ("half a character", WHOLE, |e| e[0].ImageName.Length -= 1),
            ("a name between two characters", WHOLE, |e| {
                let name = &mut e[0].ImageName.Buffer;
                *name = name.wrapping_byte_add(1);
            }),
            ("a name longer than its room", WHOLE, |e| {
                e[0].ImageName.MaximumLength -= 2;
            }),
            ("a name nowhere", WHOLE, |e| {
                e[0].ImageName.Buffer = ptr::null_mut();
            }),
            ("a name after the end", 2 * ENTRY, |e| {
                let name = &mut e[0].ImageName.Buffer;
                *name = name.wrapping_byte_add(2 * ENTRY - NAME_AT);
            }),
        ];
        for (what, length, change) in broken {
            assert!(listed(length, change).is_err(), "{what}");
        }
    }

    #[test]
    fn the_room_for_a_process_list_grows_up_to_its_limit() {
        assert_eq!(room_for(1 << 20), 5 << 18);
        assert_eq!(room_for(PROCESS_LIST_MAX - 1), PROCESS_LIST_MAX);
        assert_eq!(room_for(usize::MAX), PROCESS_LIST_MAX);
    }

    /// A process's memory as a test arranges it: a PEB at 0x1000, process
    /// parameters at 0x2000, and environment blocks. `on_read` runs before
    /// every read, so a test can change the memory while it is copied.
    struct FakeMemory {
        bytes: RefCell<std::collections::BTreeMap<usize, u8>>,
        reads: Cell<usize>,
        on_read: Box<OnRead>,
    }

    type OnRead = dyn Fn(&FakeMemory, usize);
    const PEB: usize = 0x1000;
    const PARAMETERS: usize = 0x2000;

    impl FakeMemory {
        fn new(on_read: impl Fn(&FakeMemory, usize) + 'static) -> Self {
            let memory = Self {
                bytes: RefCell::default(),
                reads: Cell::new(0),
                on_read: Box::new(on_read),
            };
            memory.put(PEB + PROCESS_PARAMETERS, &PARAMETERS.to_ne_bytes());
            memory
        }
        fn put(&self, at: usize, bytes: &[u8]) {
            let mut map = self.bytes.borrow_mut();
            for (n, byte) in bytes.iter().enumerate() {
                map.insert(at + n, *byte);
            }
        }
        /// Write a block of `NAME=value` entries at `at` and point to it.
        fn environment(&self, at: usize, entries: &[&str]) {
            let mut units: Vec<u16> = Vec::new();
            for entry in entries {
                units.extend(entry.encode_utf16());
                units.push(0);
            }
            units.push(0);
            let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_ne_bytes()).collect();
            self.put(at, &bytes);
            self.put(PARAMETERS + ENVIRONMENT, &at.to_ne_bytes());
        }
    }

    impl Memory for FakeMemory {
        fn read(&self, address: usize, buffer: &mut [u8]) -> io::Result<()> {
            self.reads.set(self.reads.get() + 1);
            (self.on_read)(self, self.reads.get());
            let map = self.bytes.borrow();
            // Like a zero-filled page where nothing was put.
            for (n, byte) in buffer.iter_mut().enumerate() {
                *byte = map.get(&(address + n)).copied().unwrap_or(0);
            }
            Ok(())
        }
    }

    fn text(units: &[u16]) -> String {
        String::from_utf16_lossy(units)
    }

    #[test]
    fn a_steady_environment_block_is_read_up_to_its_terminator() {
        let memory = FakeMemory::new(|_, _| {});
        memory.environment(0x8000, &["A=1", "CODEX_HOME=/x"]);
        let block = stable_block(&memory, PEB).unwrap();
        assert_eq!(text(&block), "A=1\0CODEX_HOME=/x");
    }

    #[test]
    fn a_block_replaced_or_edited_during_the_copy_is_read_again() {
        // Replaced once, after the first pointer reads: the next attempt
        // reads the new block.
        let memory = FakeMemory::new(|memory, read| {
            if read == 3 {
                memory.environment(0x9000, &["CODEX_HOME=/new"]);
            }
        });
        memory.environment(0x8000, &["CODEX_HOME=/old"]);
        assert_eq!(
            text(&stable_block(&memory, PEB).unwrap()),
            "CODEX_HOME=/new"
        );

        // Edited in place between the two copies: the pointers stay, the
        // copies differ, and it is read again.
        let memory = FakeMemory::new(|memory, read| {
            if read == 4 {
                memory.environment(0x8000, &["CODEX_HOME=/b"]);
            }
        });
        memory.environment(0x8000, &["CODEX_HOME=/a"]);
        assert_eq!(text(&stable_block(&memory, PEB).unwrap()), "CODEX_HOME=/b");
    }

    #[test]
    fn a_block_that_keeps_changing_is_left_unknown() {
        let memory = FakeMemory::new(|memory, read| {
            // A new block before every pointer read of the second pair.
            memory.environment(0x8000 + (read % 7) * 0x100, &["CODEX_HOME=/moving"]);
        });
        memory.environment(0x8000, &["CODEX_HOME=/moving"]);
        let error = stable_block(&memory, PEB).unwrap_err();
        assert!(error.to_string().contains("kept changing"), "{error}");
    }

    /// Point the working directory at `units` written at `at`, with
    /// `length` as its byte length.
    fn directory(memory: &FakeMemory, at: usize, units: &[u16], length: u16) {
        let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_ne_bytes()).collect();
        memory.put(at, &bytes);
        memory.put(PARAMETERS + DIRECTORY_LENGTH, &length.to_ne_bytes());
        memory.put(PARAMETERS + DIRECTORY_BUFFER, &at.to_ne_bytes());
    }

    fn units(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    #[test]
    fn a_working_directory_is_read_whole_and_steady() {
        let path = units(r"C:\synthetic\project\");
        let memory = FakeMemory::new(|_, _| {});
        directory(&memory, 0x8000, &path, 2 * path.len() as u16);
        assert_eq!(stable_directory(&memory, PEB).unwrap(), path);

        // Changed between the two copies: read again.
        let memory = FakeMemory::new(|memory, read| {
            if read == 5 {
                directory(memory, 0x9000, &units(r"C:\b\"), 10);
            }
        });
        directory(&memory, 0x8000, &units(r"C:\a\"), 10);
        assert_eq!(stable_directory(&memory, PEB).unwrap(), units(r"C:\b\"));

        // Not whole: a NUL inside, an odd length or none.
        for (path, length) in [
            (units("C:\\x\0y"), 12),
            (path.clone(), 2 * path.len() as u16 - 1),
            (path.clone(), 0),
        ] {
            let memory = FakeMemory::new(|_, _| {});
            directory(&memory, 0x8000, &path, length);
            let error = stable_directory(&memory, PEB).unwrap_err();
            assert!(error.to_string().contains("working directory"), "{error}");
        }
    }

    #[test]
    fn filetime_conversion_preserves_both_halves() {
        assert_eq!(
            filetime(FILETIME {
                dwLowDateTime: 0x89ab_cdef,
                dwHighDateTime: 0x0123_4567
            }),
            0x0123_4567_89ab_cdef
        );
    }

    #[test]
    fn diagnostics_do_not_format_path_bearing_os_errors() {
        let error = io::Error::new(io::ErrorKind::PermissionDenied, "secret/path and argument");
        let diagnostic = query_error("Resource query failed", &error);
        assert!(!diagnostic.message.contains("secret"));
        assert!(diagnostic.message.contains("PermissionDenied"));
    }

    #[test]
    fn a_holder_counts_only_as_a_candidate_with_its_creation_time_unchanged() {
        let candidates = HashMap::from([(42, 99), (44, 7), (46, 5)]);
        let none = Missed::default();
        let holders = verified_holders(&[42, 43, 44, 46], &candidates, &none, |pid| match pid {
            42 => Ok(Some(99)),
            // Exited, or its PID reused, between the query and the lookup.
            44 => Ok(None),
            46 => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            other => panic!("PID {other} is no candidate and is never looked up"),
        });
        assert_eq!(
            holders,
            Verified {
                owners: vec![ProcessKey {
                    pid: 42,
                    started: 99
                }],
                unchecked: vec![ProcessKey {
                    pid: 46,
                    started: 5
                }],
                missed: 0,
            }
        );
        let reused = verified_holders(&[42], &candidates, &none, |_| Ok(Some(100)));
        assert_eq!(reused, Verified::default());
    }

    #[test]
    fn a_holder_the_scan_missed_leaves_the_answer_unverified() {
        let candidates = HashMap::from([(42, 99)]);
        let missed = Missed::Pids([43].into());
        let holders = verified_holders(&[43, 45], &candidates, &missed, |pid| {
            panic!("PID {pid} is no candidate and is never looked up")
        });
        assert_eq!(
            holders,
            Verified {
                owners: vec![],
                unchecked: vec![],
                missed: 1,
            }
        );
    }

    /// A child this test spawns itself: the test binary re-run to hold one
    /// file open until its standard input closes.
    struct Holder(std::process::Child);

    impl Holder {
        fn start(file: &Path) -> Self {
            let ready =
                file.with_extension(format!("ready-{}", HOLDERS.fetch_add(1, Ordering::Relaxed)));
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "platform::windows::tests::holder_child",
                    "--ignored",
                    "--test-threads=1",
                ])
                .env("TTAM_TEST_HOLD", file)
                .env("TTAM_TEST_HOLD_READY", &ready)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let mut holder = Self(child);
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !ready.exists() {
                assert!(
                    holder.0.try_wait().unwrap().is_none(),
                    "holder exited early"
                );
                assert!(
                    std::time::Instant::now() < deadline,
                    "holder never got ready"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            holder
        }

        fn key(&self) -> ProcessKey {
            let pid = self.0.id();
            ProcessKey {
                pid,
                started: creation_token(pid).unwrap().expect("holder is running"),
            }
        }

        /// Close its input, so it closes the file and exits by itself.
        fn exit(mut self) {
            drop(self.0.stdin.take());
            assert!(self.0.wait().unwrap().success());
        }
    }

    impl Drop for Holder {
        fn drop(&mut self) {
            // Our own child only, through its std handle.
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    static HOLDERS: AtomicUsize = AtomicUsize::new(0);

    // Re-executed only by `Holder::start`. Not a real test.
    #[test]
    #[ignore = "synthetic child process for the file holder tests"]
    fn holder_child() {
        let (Some(file), Some(ready)) = (
            std::env::var_os("TTAM_TEST_HOLD"),
            std::env::var_os("TTAM_TEST_HOLD_READY"),
        ) else {
            return;
        };
        let _held = fs::File::open(file).unwrap();
        fs::write(ready, b"").unwrap();
        let _ = io::stdin().read_line(&mut String::new());
    }

    /// Each file's owners among `candidates`, sorted.
    fn owners(files: &[PathBuf], candidates: &[ProcessKey]) -> Vec<Vec<ProcessKey>> {
        file_holders(
            files,
            candidates,
            &Missed::default(),
            &AtomicBool::new(false),
        )
        .into_iter()
        .map(|holders| {
            let mut owners = holders.unwrap().owners;
            owners.sort();
            owners
        })
        .collect()
    }

    #[test]
    fn file_holders_name_each_candidate_that_holds_the_file_open() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("held.lock");
        let missing = dir.path().join("missing.lock");
        fs::write(&file, b"").unwrap();
        let files = [file.clone(), missing];
        assert_eq!(owners(&files, &[]), [vec![], vec![]]);

        let first = Holder::start(&file);
        let one = first.key();
        assert_eq!(owners(&files, &[one]), [vec![one], vec![]]);

        let second = Holder::start(&file);
        let two = second.key();
        let mut both = vec![one, two];
        both.sort();
        assert_eq!(owners(&files, &[one, two]), [both, vec![]]);
        // A holder that is not a candidate, and a candidate whose creation
        // time is not the one the snapshot read, own nothing.
        let stale = ProcessKey {
            started: one.started + 1,
            ..one
        };
        assert_eq!(owners(&files, &[stale]), [vec![], vec![]]);

        second.exit();
        assert_eq!(owners(&files, &[one, two]), [vec![one], vec![]]);
        first.exit();
        assert_eq!(owners(&files, &[one, two]), [vec![], vec![]]);
    }

    #[test]
    fn a_stopped_query_asks_no_further_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("held.lock");
        fs::write(&file, b"").unwrap();
        let holder = Holder::start(&file);
        let stopped = AtomicBool::new(true);
        assert!(file_holders(&[file], &[holder.key()], &Missed::default(), &stopped).is_empty());
    }
}
