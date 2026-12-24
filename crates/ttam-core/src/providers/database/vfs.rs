//! `ttam-read`, the VFS through which SQLite opens a provider's database:
//! every read goes through a [`Seen`], and nothing is written or locked.

use super::note;
use super::seen::{Part, Seen};
use rusqlite::ffi;
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::fs::File;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

const VFS: &CStr = c"ttam-read";
/// What SQLite is given as the database's name: the real path stays here,
/// so it is never converted to text.
pub(super) const PREFIX: &str = "ttam-read-";

/// The database file's header, whose bytes 18 and 19 are 2 in WAL mode.
const DATABASE_HEADER: usize = 100;

pub(super) fn readings() -> MutexGuard<'static, HashMap<u64, Arc<Seen>>> {
    static READINGS: OnceLock<Mutex<HashMap<u64, Arc<Seen>>>> = OnceLock::new();
    READINGS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The VFS's name, registered with SQLite on first use.
pub(super) fn registered() -> rusqlite::Result<&'static CStr> {
    static REGISTERED: OnceLock<c_int> = OnceLock::new();
    let code = *REGISTERED.get_or_init(|| {
        // SAFETY: the VFS is leaked, so it outlives every connection; its
        // functions only read through the pointers SQLite passes them.
        unsafe {
            let base = ffi::sqlite3_vfs_find(std::ptr::null());
            if base.is_null() {
                return ffi::SQLITE_ERROR;
            }
            let vfs = Box::leak(Box::new(ffi::sqlite3_vfs {
                iVersion: 2,
                szOsFile: std::mem::size_of::<VfsFile>() as c_int,
                mxPathname: 64,
                pNext: std::ptr::null_mut(),
                zName: VFS.as_ptr(),
                pAppData: base.cast(),
                xOpen: Some(vfs_open),
                xDelete: Some(vfs_delete),
                xAccess: Some(vfs_access),
                xFullPathname: Some(vfs_full_pathname),
                xDlOpen: Some(vfs_dl_open),
                xDlError: Some(vfs_dl_error),
                xDlSym: Some(vfs_dl_sym),
                xDlClose: Some(vfs_dl_close),
                xRandomness: Some(vfs_randomness),
                xSleep: Some(vfs_sleep),
                xCurrentTime: Some(vfs_current_time),
                xGetLastError: Some(vfs_get_last_error),
                xCurrentTimeInt64: Some(vfs_current_time_int64),
                xSetSystemCall: None,
                xGetSystemCall: None,
                xNextSystemCall: None,
            }));
            ffi::sqlite3_vfs_register(vfs, 0)
        }
    });
    if code == ffi::SQLITE_OK {
        Ok(VFS)
    } else {
        Err(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None))
    }
}

/// The reading and the part a name SQLite passes stands for.
///
/// # Safety
/// `name` is null or a NUL-terminated string.
unsafe fn lookup(name: *const c_char) -> Option<(Arc<Seen>, Part)> {
    if name.is_null() {
        return None;
    }
    // SAFETY: SQLite passes a NUL-terminated name.
    let name = unsafe { CStr::from_ptr(name) }.to_str().ok()?;
    let rest = name.strip_prefix(PREFIX)?;
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let id: u64 = rest[..digits].parse().ok()?;
    let part = [Part::Database, Part::Log, Part::Journal]
        .into_iter()
        .find(|part| part.suffix() == &rest[digits..])?;
    let seen = readings().get(&id).cloned()?;
    Some((seen, part))
}

#[repr(C)]
struct VfsFile {
    base: ffi::sqlite3_file,
    open: *mut Open,
}

struct Open {
    part: Part,
    /// `None` for a log that does not exist, which reads as empty.
    file: Option<File>,
    seen: Arc<Seen>,
}

/// Version 1: no shared memory. SQLite in exclusive locking mode does not
/// ask for it.
static METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 1,
    xClose: Some(file_close),
    xRead: Some(file_read),
    xWrite: Some(file_write),
    xTruncate: Some(file_truncate),
    xSync: Some(file_sync),
    xFileSize: Some(file_size),
    xLock: Some(file_lock),
    xUnlock: Some(file_lock),
    xCheckReservedLock: Some(file_check_reserved_lock),
    xFileControl: Some(file_control),
    xSectorSize: Some(file_sector_size),
    xDeviceCharacteristics: Some(file_device_characteristics),
    xShmMap: None,
    xShmLock: None,
    xShmBarrier: None,
    xShmUnmap: None,
    xFetch: None,
    xUnfetch: None,
};

/// # Safety
/// `file` is a [`VfsFile`] that `vfs_open` filled.
unsafe fn opened<'a>(file: *mut ffi::sqlite3_file) -> Option<&'a mut Open> {
    // SAFETY: SQLite calls file methods only on a file `vfs_open` opened,
    // from one thread at a time.
    unsafe { (*file.cast::<VfsFile>()).open.as_mut() }
}

unsafe extern "C" fn vfs_open(
    _vfs: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    // SAFETY: SQLite passes room for a `VfsFile` and a name or null. A null
    // method table tells it that nothing was opened.
    unsafe {
        (*file).pMethods = std::ptr::null();
        let Some((seen, part)) = lookup(name) else {
            return ffi::SQLITE_CANTOPEN;
        };
        let expected = if flags & ffi::SQLITE_OPEN_MAIN_DB != 0 {
            Part::Database
        } else if flags & ffi::SQLITE_OPEN_WAL != 0 {
            Part::Log
        } else if flags & ffi::SQLITE_OPEN_MAIN_JOURNAL != 0 {
            Part::Journal
        } else {
            return ffi::SQLITE_CANTOPEN;
        };
        if part != expected {
            return ffi::SQLITE_CANTOPEN;
        }
        if part == Part::Journal {
            seen.record().not_wal = true;
            return ffi::SQLITE_CANTOPEN;
        }
        // A log that does not exist is one without frames, and is not
        // created.
        let handle = match seen.open(part) {
            Ok(Some(handle)) => Some(handle),
            Ok(None) if part == Part::Log => None,
            Ok(None) => return ffi::SQLITE_CANTOPEN,
            Err(error) => {
                note(error);
                return ffi::SQLITE_CANTOPEN;
            }
        };
        // Through the handle the query reads, and recorded, so that a mode
        // that changes during the read changes a range read again.
        if part == Part::Database {
            let mut header = [0; DATABASE_HEADER];
            let in_wal = match seen.read(part, handle.as_ref(), &mut header, 0) {
                Ok(DATABASE_HEADER) => seen.in_wal_mode(&header),
                _ => Ok(false),
            };
            if !matches!(in_wal, Ok(true)) {
                return ffi::SQLITE_CANTOPEN;
            }
        }
        let open = Box::new(Open {
            part,
            file: handle,
            seen,
        });
        std::ptr::write(
            file.cast::<VfsFile>(),
            VfsFile {
                base: ffi::sqlite3_file { pMethods: &METHODS },
                open: Box::into_raw(open),
            },
        );
        if !out_flags.is_null() {
            *out_flags = (flags & !(ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE))
                | ffi::SQLITE_OPEN_READONLY;
        }
        ffi::SQLITE_OK
    }
}

unsafe extern "C" fn vfs_delete(_: *mut ffi::sqlite3_vfs, _: *const c_char, _: c_int) -> c_int {
    ffi::SQLITE_IOERR_DELETE
}

unsafe extern "C" fn vfs_access(
    _vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    flags: c_int,
    out: *mut c_int,
) -> c_int {
    // SAFETY: SQLite passes a name and room for the answer.
    unsafe {
        *out = match lookup(name) {
            Some((seen, part)) if flags != ffi::SQLITE_ACCESS_READWRITE => {
                let exists = seen.path(part).exists();
                if exists && part == Part::Journal {
                    seen.record().not_wal = true;
                }
                c_int::from(exists)
            }
            _ => 0,
        };
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_full_pathname(
    _vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    room: c_int,
    out: *mut c_char,
) -> c_int {
    // SAFETY: SQLite passes a NUL-terminated name and `room` bytes at `out`.
    unsafe {
        let name = CStr::from_ptr(name).to_bytes_with_nul();
        if name.len() > room as usize {
            return ffi::SQLITE_CANTOPEN;
        }
        std::ptr::copy_nonoverlapping(name.as_ptr().cast(), out, name.len());
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_dl_open(_: *mut ffi::sqlite3_vfs, _: *const c_char) -> *mut c_void {
    std::ptr::null_mut()
}

unsafe extern "C" fn vfs_dl_error(_: *mut ffi::sqlite3_vfs, room: c_int, out: *mut c_char) {
    if room > 0 {
        // SAFETY: SQLite passes `room` bytes at `out`.
        unsafe { *out = 0 };
    }
}

type Symbol = unsafe extern "C" fn(*mut ffi::sqlite3_vfs, *mut c_void, *const c_char);

unsafe extern "C" fn vfs_dl_sym(
    _: *mut ffi::sqlite3_vfs,
    _: *mut c_void,
    _: *const c_char,
) -> Option<Symbol> {
    None
}

unsafe extern "C" fn vfs_dl_close(_: *mut ffi::sqlite3_vfs, _: *mut c_void) {}

/// The default VFS, whose clock and randomness this one uses.
///
/// # Safety
/// `vfs` is the VFS `registered` made.
unsafe fn base(vfs: *mut ffi::sqlite3_vfs) -> *mut ffi::sqlite3_vfs {
    // SAFETY: `registered` stored the default VFS in `pAppData`.
    unsafe { (*vfs).pAppData.cast() }
}

unsafe extern "C" fn vfs_randomness(
    vfs: *mut ffi::sqlite3_vfs,
    n: c_int,
    out: *mut c_char,
) -> c_int {
    // SAFETY: the default VFS has every version 1 method.
    unsafe {
        let base = base(vfs);
        match (*base).xRandomness {
            Some(randomness) => randomness(base, n, out),
            None => 0,
        }
    }
}

unsafe extern "C" fn vfs_sleep(vfs: *mut ffi::sqlite3_vfs, micros: c_int) -> c_int {
    // SAFETY: as above.
    unsafe {
        let base = base(vfs);
        match (*base).xSleep {
            Some(sleep) => sleep(base, micros),
            None => 0,
        }
    }
}

unsafe extern "C" fn vfs_current_time(vfs: *mut ffi::sqlite3_vfs, out: *mut f64) -> c_int {
    // SAFETY: as above.
    unsafe {
        let base = base(vfs);
        match (*base).xCurrentTime {
            Some(now) => now(base, out),
            None => ffi::SQLITE_ERROR,
        }
    }
}

unsafe extern "C" fn vfs_current_time_int64(
    vfs: *mut ffi::sqlite3_vfs,
    out: *mut ffi::sqlite3_int64,
) -> c_int {
    // SAFETY: the version is checked before the version 2 method is used.
    unsafe {
        let base = base(vfs);
        match (*base).xCurrentTimeInt64 {
            Some(now) if (*base).iVersion >= 2 => now(base, out),
            _ => ffi::SQLITE_ERROR,
        }
    }
}

unsafe extern "C" fn vfs_get_last_error(
    _: *mut ffi::sqlite3_vfs,
    _: c_int,
    _: *mut c_char,
) -> c_int {
    0
}

unsafe extern "C" fn file_close(file: *mut ffi::sqlite3_file) -> c_int {
    // SAFETY: `open` came from `Box::into_raw` and is freed once.
    unsafe {
        let vfs_file = file.cast::<VfsFile>();
        if !(*vfs_file).open.is_null() {
            drop(Box::from_raw((*vfs_file).open));
            (*vfs_file).open = std::ptr::null_mut();
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn file_read(
    file: *mut ffi::sqlite3_file,
    buf: *mut c_void,
    amount: c_int,
    offset: ffi::sqlite3_int64,
) -> c_int {
    // SAFETY: SQLite passes `amount` bytes at `buf`.
    let (Some(open), Ok(len), Ok(offset)) = (
        unsafe { opened(file) },
        usize::try_from(amount),
        u64::try_from(offset),
    ) else {
        return ffi::SQLITE_IOERR_READ;
    };
    let buf = unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), len) };
    match open.seen.read(open.part, open.file.as_ref(), buf, offset) {
        Ok(count) if count == len => ffi::SQLITE_OK,
        Ok(_) => ffi::SQLITE_IOERR_SHORT_READ,
        Err(error) => {
            note(error);
            ffi::SQLITE_IOERR_READ
        }
    }
}

unsafe extern "C" fn file_write(
    _: *mut ffi::sqlite3_file,
    _: *const c_void,
    _: c_int,
    _: ffi::sqlite3_int64,
) -> c_int {
    ffi::SQLITE_READONLY
}

unsafe extern "C" fn file_truncate(_: *mut ffi::sqlite3_file, _: ffi::sqlite3_int64) -> c_int {
    ffi::SQLITE_READONLY
}

unsafe extern "C" fn file_sync(_: *mut ffi::sqlite3_file, _: c_int) -> c_int {
    ffi::SQLITE_READONLY
}

unsafe extern "C" fn file_size(
    file: *mut ffi::sqlite3_file,
    out: *mut ffi::sqlite3_int64,
) -> c_int {
    // SAFETY: SQLite passes room for the size.
    let Some(open) = (unsafe { opened(file) }) else {
        return ffi::SQLITE_IOERR_FSTAT;
    };
    let length = match &open.file {
        Some(handle) => match handle.metadata() {
            Ok(metadata) => metadata.len(),
            Err(error) => {
                note(error);
                return ffi::SQLITE_IOERR_FSTAT;
            }
        },
        None => 0,
    };
    open.seen.length(open.part, length);
    let Ok(length) = ffi::sqlite3_int64::try_from(length) else {
        return ffi::SQLITE_IOERR_FSTAT;
    };
    unsafe { *out = length };
    ffi::SQLITE_OK
}

/// No lock is taken: a lock could make the provider wait.
unsafe extern "C" fn file_lock(_: *mut ffi::sqlite3_file, _: c_int) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn file_check_reserved_lock(_: *mut ffi::sqlite3_file, out: *mut c_int) -> c_int {
    // SAFETY: SQLite passes room for the answer.
    unsafe { *out = 0 };
    ffi::SQLITE_OK
}

unsafe extern "C" fn file_control(_: *mut ffi::sqlite3_file, _: c_int, _: *mut c_void) -> c_int {
    ffi::SQLITE_NOTFOUND
}

unsafe extern "C" fn file_sector_size(_: *mut ffi::sqlite3_file) -> c_int {
    4096
}

unsafe extern "C" fn file_device_characteristics(_: *mut ffi::sqlite3_file) -> c_int {
    0
}
