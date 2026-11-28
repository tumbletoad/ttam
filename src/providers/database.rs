//! The one way TTAM reads a provider's SQLite database.
//!
//! SQLite opens the database through `ttam-read`, a VFS of TTAM's own that
//! only reads: it opens the database and its log (`-wal`) read-only and
//! shared for reading, writing and deleting, takes no lock, and refuses
//! every create, write, truncate and delete. The provider's WAL index
//! (`-shm`) is never opened. The connection runs in exclusive locking mode,
//! in which SQLite keeps the index in the connection's own memory, so each
//! read starts from an empty index and SQLite builds it from the log, as its
//! own recovery does after a crash. The provider's files keep every byte,
//! and no lock of the read makes the provider wait. On Windows an open file
//! still refuses a rename over it, and a provider that closes and reopens
//! during a read may wait for the read to let go of the log it deleted
//! (docs/design.md).
//!
//! Only a database in WAL mode is read: without locks, a writer with a
//! rollback journal changes the database file before it commits, which no
//! check after the read can tell from a commit. After the query the database
//! and the log are opened again and compared with what the read saw: whether
//! each is there, which file it is, its length and the bytes of every range
//! read, and then their stamps, which carry the write and change times and
//! are read through handles opened as the read opens the files. The length
//! SQLite was told decides the case: with a log longer than its header the
//! check proves that the answer is one commit; with none, only the times
//! tell a provider that changed the database and changed it back
//! (docs/design.md). A difference drops the answer and the
//! read starts once more; when that one also sees a change, the read is
//! [`Unread::Changing`]. One deadline and one byte budget cover an attempt,
//! its check included: a read that does not finish within them is
//! [`Unread::Failed`].

use crate::account_usage::{Stamp, handle_stamp};
use rusqlite::{Connection, OpenFlags, ffi};
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Instant;

/// Why a read of a provider database has no answer.
#[derive(Debug, PartialEq)]
pub(crate) enum Unread {
    /// The database could not be opened, queried or checked.
    Failed,
    /// The provider changed it during each attempt.
    Changing,
    /// It is not in WAL mode, or a rollback journal was beside it.
    NotWal,
}

/// The answer of `query` on the database at `path`, as the database was at
/// one moment. The read and its check stop at `deadline`. `query` may run
/// twice, so it should only read.
pub(crate) fn read<T>(
    path: &Path,
    deadline: Instant,
    mut query: impl FnMut(&Connection) -> rusqlite::Result<T>,
) -> Result<T, Unread> {
    for _ in 0..ATTEMPTS {
        // The reads of the databases before this one answered.
        crate::watch::progress();
        let reading = Reading::new(path, deadline);
        let answer = reading.connect().and_then(|conn| query(&conn));
        if reading.held_still()? {
            // A file call under way can outlast the deadline; its answer
            // comes after the caller's pass has moved on.
            if Instant::now() >= deadline {
                return Err(failed("past the deadline"));
            }
            return answer.map_err(failed);
        }
    }
    Err(Unread::Changing)
}

/// A provider database for a test to write, in WAL mode, as the providers
/// keep theirs and as [`read`] requires.
#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "a test writes a provider's database"
)]
pub(crate) fn fixture(path: impl AsRef<Path>) -> Connection {
    let conn = Connection::open(path).expect("a database for a test");
    conn.pragma_update(None, "journal_mode", "WAL")
        .expect("WAL mode");
    conn
}

/// Whether the open of `part` that just failed on this thread with `error`
/// found the provider deleting it. Windows keeps a deleted file's name while
/// another handle holds the file and refuses every open of it, with an error
/// code that also stands for a file whose access list refuses the open: the
/// status behind the code tells the two apart, with no second look at a path
/// where the provider may have put a new file since. SQLite deletes a -wal
/// only after it has checkpointed all of it, so the provider is closing the
/// database. The database file itself is never deleted.
fn being_deleted(part: Part, error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        const STATUS_DELETE_PENDING: i32 = 0xC000_0056_u32 as i32;
        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn RtlGetLastNtStatus() -> i32;
        }
        part != Part::Database
            && error.kind() == io::ErrorKind::PermissionDenied
            // SAFETY: reads a value of the calling thread, no argument.
            && unsafe { RtlGetLastNtStatus() } == STATUS_DELETE_PENDING
    }
    #[cfg(not(windows))]
    {
        let _ = (part, error);
        false
    }
}

/// No answer, for `why`.
fn failed(why: impl std::fmt::Debug) -> Unread {
    note(why);
    Unread::Failed
}

/// Keeps why a file call failed for a test's message, since SQLite passes
/// on only its own code.
fn note(why: impl std::fmt::Debug) {
    #[cfg(test)]
    tests::note(format!("{why:?}"));
    #[cfg(not(test))]
    let _ = why;
}

/// A provider writes in bursts, so a read that saw a change is tried once
/// more at once, which usually falls between two bursts.
const ATTEMPTS: usize = 2;

/// The most an attempt reads from the provider's files, its check included.
/// SQLite reads the log up to its last valid frame before the query's first
/// step, and the check reads it again.
const MAX_BYTES: u64 = 64 << 20;

/// The most the check reads in one call.
const SPAN: u64 = 1 << 20;

const VFS: &CStr = c"ttam-read";
/// What SQLite is given as the database's name: the real path stays here,
/// so it is never converted to text.
const PREFIX: &str = "ttam-read-";

/// The database file's header, whose bytes 18 and 19 are 2 in WAL mode.
const DATABASE_HEADER: usize = 100;

/// The log's header, which SQLite reads frames after.
const LOG_HEADER: u64 = 32;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
enum Part {
    Database,
    Log,
    Journal,
}

impl Part {
    fn suffix(self) -> &'static str {
        match self {
            Self::Database => "",
            Self::Log => "-wal",
            Self::Journal => "-journal",
        }
    }
}

/// Which file a handle reads. A part replaced between the read and its
/// check is a change, also where the bytes read again agree.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Identity(u64, u128);

fn identity(file: &File) -> io::Result<Identity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        Ok(Identity(metadata.dev(), u128::from(metadata.ino())))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
        };
        let mut id = FILE_ID_INFO::default();
        // SAFETY: the handle is open, and `id` is a valid out pointer of the
        // size given for its class.
        let found = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&raw mut id).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        } != 0;
        if !found {
            return Err(io::Error::last_os_error());
        }
        Ok(Identity(
            id.VolumeSerialNumber,
            u128::from_le_bytes(id.FileId.Identifier),
        ))
    }
}

/// What one attempt read, to be read again.
struct Seen {
    database: PathBuf,
    deadline: Instant,
    record: Mutex<Record>,
}

#[derive(Default)]
struct Record {
    /// Which file each part was when it was opened, `None` when it was not
    /// there. A log that is not there reads as one without frames.
    files: HashMap<Part, Option<Identity>>,
    /// A digest of what each range returned, by part, offset and length.
    reads: HashMap<(Part, u64, usize), u64>,
    /// Each length SQLite was told.
    lengths: HashMap<Part, u64>,
    /// A part, a range or a length that gave two answers, or a part the
    /// provider was deleting.
    torn: bool,
    /// The database is not in WAL mode, or a rollback journal was beside it.
    not_wal: bool,
    bytes: u64,
}

impl Seen {
    fn path(&self, part: Part) -> PathBuf {
        let mut name = self.database.as_os_str().to_owned();
        name.push(part.suffix());
        PathBuf::from(name)
    }

    fn record(&self) -> MutexGuard<'_, Record> {
        self.record.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads `buf.len()` bytes at `offset` of `file`, `None` for a part that
    /// does not exist, and records what came back. Past the end the buffer
    /// is zero and the count short.
    fn read(
        &self,
        part: Part,
        file: Option<&File>,
        buf: &mut [u8],
        offset: u64,
    ) -> io::Result<usize> {
        let count = self.take(part, file, buf, offset)?;
        let digest = digest(&buf[..count]);
        let mut record = self.record();
        let key = (part, offset, buf.len());
        if *record.reads.entry(key).or_insert(digest) != digest {
            record.torn = true;
        }
        Ok(count)
    }

    /// [`Self::read`] without recording what came back, within the
    /// attempt's deadline and byte budget.
    fn take(
        &self,
        part: Part,
        file: Option<&File>,
        buf: &mut [u8],
        offset: u64,
    ) -> io::Result<usize> {
        if Instant::now() >= self.deadline {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        {
            let mut record = self.record();
            record.bytes += buf.len() as u64;
            if record.bytes > MAX_BYTES {
                return Err(io::Error::other("read budget exhausted"));
            }
        }
        #[cfg(test)]
        tests::before_read(part, offset, buf.len());
        #[cfg(not(test))]
        let _ = part;
        let count = match file {
            Some(file) => read_at(file, buf, offset)?,
            None => 0,
        };
        buf[count..].fill(0);
        Ok(count)
    }

    fn length(&self, part: Part, length: u64) {
        let mut record = self.record();
        if *record.lengths.entry(part).or_insert(length) != length {
            record.torn = true;
        }
    }

    /// The part opened for reading, with the file it is, `None` when it does
    /// not exist.
    fn locate(&self, part: Part) -> io::Result<Option<(File, Identity)>> {
        self.find(part, open_existing)?
            .map(|file| identity(&file).map(|id| (file, id)))
            .transpose()
    }

    /// The part opened by `open`, `None` when it does not exist. An open
    /// that finds the provider deleting the part marks the attempt torn.
    fn find(
        &self,
        part: Part,
        open: fn(&Path) -> io::Result<Option<File>>,
    ) -> io::Result<Option<File>> {
        let path = self.path(part);
        open(&path).inspect_err(|error| {
            if being_deleted(part, error) {
                self.record().torn = true;
            }
        })
    }

    /// The part opened for the query, with which file it is recorded.
    fn open(&self, part: Part) -> io::Result<Option<File>> {
        let found = self.locate(part)?;
        let id = found.as_ref().map(|(_, id)| *id);
        let mut record = self.record();
        if *record.files.entry(part).or_insert(id) != id {
            record.torn = true;
        }
        Ok(found.map(|(file, _)| file))
    }

    /// Whether the database is in WAL mode, by the format bytes of `header`,
    /// with no rollback journal beside it. Records the answer.
    fn in_wal_mode(&self, header: &[u8]) -> io::Result<bool> {
        let wal = header[18] == 2 && header[19] == 2 && !self.journal_beside()?;
        if !wal {
            self.record().not_wal = true;
        }
        Ok(wal)
    }

    /// The stamp of the database and of the log, read through a handle
    /// opened as the read opens each, so that a link gives the file behind
    /// it; `None` for a part that is not there.
    fn stamps(&self) -> io::Result<HashMap<Part, Option<Stamp>>> {
        [Part::Database, Part::Log]
            .into_iter()
            .map(|part| {
                let stamp = self
                    .find(part, open_attributes)?
                    .map(|file| handle_stamp(&self.path(part), &file))
                    .transpose()?;
                Ok((part, stamp))
            })
            .collect()
    }

    fn journal_beside(&self) -> io::Result<bool> {
        match std::fs::symlink_metadata(self.path(Part::Journal)) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

fn digest(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// One attempt: its record, and the name under which SQLite finds it.
struct Reading {
    id: u64,
    seen: Arc<Seen>,
    /// The database's and the log's stamps before the first read. A log
    /// without frames gives the check no byte that counts commits: a
    /// provider that commits and empties its log, and later commits the
    /// same bytes back, leaves every range read as it was. Their write and
    /// change times move at each write.
    stamps: io::Result<HashMap<Part, Option<Stamp>>>,
}

fn readings() -> MutexGuard<'static, HashMap<u64, Arc<Seen>>> {
    static READINGS: OnceLock<Mutex<HashMap<u64, Arc<Seen>>>> = OnceLock::new();
    READINGS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

impl Reading {
    fn new(database: &Path, deadline: Instant) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let seen = Arc::new(Seen {
            database: database.to_path_buf(),
            deadline,
            record: Mutex::default(),
        });
        readings().insert(id, Arc::clone(&seen));
        let stamps = seen.stamps();
        Self { id, seen, stamps }
    }

    #[allow(clippy::disallowed_methods, reason = "this is the one open")]
    fn connect(&self) -> rusqlite::Result<Connection> {
        let deadline = self.seen.deadline;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut conn = Connection::open_with_flags_and_vfs(
            format!("{PREFIX}{}", self.id),
            flags,
            registered()?,
        )?;
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )?;
        // ATTACH would open a file through SQLite's own VFS, which a `file:`
        // URI can name.
        conn.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_ATTACHED, 0)?;
        conn.progress_handler(1000, Some(move || Instant::now() >= deadline))?;
        // Before the database is first read: only then does the exclusive
        // mode keep the index in the connection's own memory.
        conn.execute_batch(
            "PRAGMA locking_mode=EXCLUSIVE; PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA cache_size=-256; PRAGMA temp_store=MEMORY;",
        )?;
        Ok(conn)
    }

    /// Whether every part, length and range the attempt read is still as it
    /// was, in WAL mode with no rollback journal beside it.
    fn held_still(&self) -> Result<bool, Unread> {
        let (files, lengths, reads) = {
            let record = self.seen.record();
            if record.not_wal {
                return Err(Unread::NotWal);
            }
            if record.torn {
                return Ok(false);
            }
            (
                record.files.clone(),
                record.lengths.clone(),
                record.reads.clone(),
            )
        };
        let then = self.stamps.as_ref().map_err(failed)?;
        // SQLite's recovery reads frames only from a log longer than its
        // header, by the length it was told. With none read, only the stamps
        // tell a change, and only from what SQLite read: a length that is not
        // the stamp's was written after the stamp.
        let stamped = |part| {
            then.get(part)
                .map(|stamp: &Option<Stamp>| stamp.as_ref().map_or(0, |stamp| stamp.length))
        };
        if lengths.get(&Part::Log).is_none_or(|log| *log <= LOG_HEADER)
            && lengths
                .iter()
                .any(|(part, length)| stamped(part) != Some(*length))
        {
            return Ok(false);
        }
        match self.seen.journal_beside() {
            Ok(false) => {}
            Ok(true) => return Err(Unread::NotWal),
            Err(error) => return Err(failed(error)),
        }
        if !self.unchanged(files, lengths, reads).map_err(failed)? {
            return Ok(false);
        }
        match self.seen.stamps() {
            Ok(now) => Ok(now == *then),
            // The open found the provider deleting a part.
            Err(_) if self.seen.record().torn => Ok(false),
            Err(error) => Err(failed(error)),
        }
    }

    fn unchanged(
        &self,
        files: HashMap<Part, Option<Identity>>,
        lengths: HashMap<Part, u64>,
        reads: HashMap<(Part, u64, usize), u64>,
    ) -> io::Result<bool> {
        let mut handles = HashMap::new();
        for (part, then) in files {
            let found = match self.seen.locate(part) {
                Ok(found) => found,
                // The open found the provider deleting the part.
                Err(_) if self.seen.record().torn => return Ok(false),
                Err(error) => return Err(error),
            };
            if found.as_ref().map(|(_, id)| *id) != then {
                return Ok(false);
            }
            handles.insert(part, found.map(|(file, _)| file));
        }
        let handle = |part: Part| {
            handles
                .get(&part)
                .ok_or_else(|| io::Error::other("a part the read did not open"))
        };
        for (part, length) in lengths {
            let now = match handle(part)? {
                Some(file) => file.metadata()?.len(),
                None => 0,
            };
            if now != length {
                return Ok(false);
            }
        }
        // SQLite reads the log a frame at a time: ranges that touch are read
        // again together, which costs a fraction of the calls.
        let mut reads: Vec<_> = reads.into_iter().collect();
        reads.sort_unstable_by_key(|((part, offset, _), _)| (*part, *offset));
        let mut buf = Vec::new();
        let mut rest = reads.as_slice();
        while let Some((((part, start, _), _), _)) = rest.split_first() {
            let mut end = *start;
            let mut run = 0;
            for ((p, offset, len), _) in rest {
                if p != part || *offset > end || end - start > SPAN {
                    break;
                }
                end = end.max(offset + *len as u64);
                run += 1;
            }
            buf.resize((end - start) as usize, 0);
            let count = self
                .seen
                .take(*part, handle(*part)?.as_ref(), &mut buf, *start)?;
            for ((_, offset, len), then) in &rest[..run] {
                let from = (offset - start) as usize;
                let bytes = &buf[from.min(count)..(from + len).min(count)];
                if digest(bytes) != *then {
                    return Ok(false);
                }
            }
            rest = &rest[run..];
        }
        Ok(true)
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        readings().remove(&self.id);
    }
}

/// The file at `path` opened for reading, `None` when it does not exist.
fn open_existing(path: &Path) -> io::Result<Option<File>> {
    existing(File::open(path))
}

/// [`open_existing`] for the file's attributes alone, all a stamp reads. On
/// Windows an open for reading costs more: stamps through such opens made a
/// read against a writer that commits without pause a third slower.
fn open_attributes(path: &Path) -> io::Result<Option<File>> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_READ_ATTRIBUTES: u32 = 0x80;
        existing(
            std::fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .open(path),
        )
    }
    #[cfg(not(windows))]
    open_existing(path)
}

fn existing(opened: io::Result<File>) -> io::Result<Option<File>> {
    match opened {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Fills `buf` from `offset` as far as the file reaches; the count read.
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        let at = offset + done as u64;
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(file, &mut buf[done..], at);
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(file, &mut buf[done..], at);
        match read {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(done)
}

/// The VFS's name, registered with SQLite on first use.
fn registered() -> rusqlite::Result<&'static CStr> {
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

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "the tests write the provider's databases"
)]
mod tests {
    use super::*;
    use rusqlite::OptionalExtension;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::rc::Rc;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;
    use std::time::{Duration, SystemTime};

    /// Bytes of a -shm that Windows refuses to read while a provider holds
    /// its locks on them.
    const LOCKS: std::ops::Range<usize> = 120..136;
    const FRAME_HEADER: usize = 24;

    type Pause = Box<dyn FnMut(Part, u64, usize)>;

    thread_local! {
        static BEFORE_READ: RefCell<Option<Pause>> = const { RefCell::new(None) };
        static NOTES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn note(why: String) {
        NOTES.with(|notes| notes.borrow_mut().push(why));
    }

    /// Why file calls on this thread failed since the last call.
    fn notes() -> Vec<String> {
        NOTES.with(|notes| std::mem::take(&mut *notes.borrow_mut()))
    }

    /// Called by the reader before each read of a provider's file.
    pub(super) fn before_read(part: Part, offset: u64, len: usize) {
        let Some(mut pause) = BEFORE_READ.with(|hook| hook.borrow_mut().take()) else {
            return;
        };
        pause(part, offset, len);
        BEFORE_READ.with(|hook| *hook.borrow_mut() = Some(pause));
    }

    /// `body`, with `pause` run before each read of a provider's file that
    /// a read on this thread makes.
    fn pausing<T>(pause: impl FnMut(Part, u64, usize) + 'static, body: impl FnOnce() -> T) -> T {
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                BEFORE_READ.with(|hook| *hook.borrow_mut() = None);
            }
        }
        BEFORE_READ.with(|hook| *hook.borrow_mut() = Some(Box::new(pause)));
        let _clear = Clear;
        body()
    }

    /// How many reads of the provider's files a read of row 1 makes.
    fn reads_in(path: &Path) -> usize {
        let count = Rc::new(Cell::new(0));
        let counter = Rc::clone(&count);
        let answer = pausing(
            move |_, _, _| counter.set(counter.get() + 1),
            || read(path, deadline(), value),
        );
        assert!(answer.is_ok(), "{answer:?}");
        count.get()
    }

    /// A read of row 1 that runs `disturb` once, before its `at`-th read of
    /// the provider's files, counted from 0.
    fn read_disturbed(
        path: &Path,
        at: usize,
        disturb: impl FnOnce() + 'static,
    ) -> Result<i64, Unread> {
        let mut disturb = Some(disturb);
        let mut n = 0;
        pausing(
            move |_, _, _| {
                if n == at
                    && let Some(disturb) = disturb.take()
                {
                    disturb();
                }
                n += 1;
            },
            || read(path, deadline(), value),
        )
    }

    type Step = Box<dyn FnOnce(&mut Option<Connection>) -> rusqlite::Result<()> + Send>;

    /// A provider's writer on a thread of its own, which runs one step at a
    /// time and then waits, holding whatever it holds.
    struct Writer {
        steps: Option<mpsc::Sender<Step>>,
        done: mpsc::Receiver<rusqlite::Result<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Writer {
        fn new() -> Self {
            let (steps, inbox) = mpsc::channel::<Step>();
            let (outbox, done) = mpsc::channel();
            let thread = std::thread::spawn(move || {
                let mut conn = None;
                for step in inbox {
                    let _ = outbox.send(step(&mut conn));
                }
            });
            Self {
                steps: Some(steps),
                done,
                thread: Some(thread),
            }
        }

        fn run(
            &self,
            step: impl FnOnce(&mut Option<Connection>) -> rusqlite::Result<()> + Send + 'static,
        ) {
            self.steps.as_ref().unwrap().send(Box::new(step)).unwrap();
            self.done.recv().unwrap().unwrap();
        }

        fn sql(&self, sql: &str) {
            let sql = sql.to_owned();
            self.run(move |conn| conn.as_ref().unwrap().execute_batch(&sql));
        }

        /// A writer in WAL mode that keeps every frame in the log, of a
        /// table whose row 1 it set to 1 and then 2.
        fn at(path: &Path) -> Self {
            let writer = Self::new();
            writer.reopen(path);
            writer.sql(
                "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER, pad BLOB);
                 INSERT INTO t VALUES (1, 1, NULL);
                 UPDATE t SET v=2 WHERE id=1;",
            );
            writer
        }

        fn close(&self) {
            self.run(|conn| {
                *conn = None;
                Ok(())
            });
        }

        fn reopen(&self, path: &Path) {
            let path = path.to_path_buf();
            self.run(move |conn| {
                *conn = Some(Connection::open(&path)?);
                Ok(())
            });
        }
    }

    impl Drop for Writer {
        fn drop(&mut self) {
            self.steps = None;
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// Every file in a folder, with its length, bytes and times, and the
    /// folder's own modification time. The access time is left out: reading
    /// the bytes here sets it.
    #[derive(Debug, PartialEq)]
    struct Folder {
        modified: Option<SystemTime>,
        files: BTreeMap<OsString, (u64, Bytes, Option<SystemTime>, Option<SystemTime>)>,
    }

    #[derive(PartialEq)]
    struct Bytes(Vec<u8>);

    impl std::fmt::Debug for Bytes {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{} bytes {:016x}", self.0.len(), digest(&self.0))
        }
    }

    fn folder(dir: &Path) -> Folder {
        let mut files = BTreeMap::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            // Not the directory entry's metadata, which on Windows lags
            // behind a file another handle writes.
            let metadata = std::fs::metadata(&path).unwrap();
            let bytes = contents(&path, "");
            files.insert(
                path.file_name().unwrap().to_owned(),
                (
                    metadata.len(),
                    Bytes(bytes),
                    metadata.modified().ok(),
                    metadata.created().ok(),
                ),
            );
        }
        Folder {
            modified: std::fs::metadata(dir).unwrap().modified().ok(),
            files,
        }
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    fn value(conn: &Connection) -> rusqlite::Result<i64> {
        conn.query_row("SELECT v FROM t WHERE id=1", [], |row| row.get(0))
    }

    fn commits(from: i64, to: i64) -> String {
        (from..=to)
            .map(|v| format!("UPDATE t SET v={v} WHERE id=1;"))
            .collect()
    }

    /// Reads row 1 in `phase`, and notes in `wrong` a read that changed the
    /// folder or did not give `expected`.
    fn check(path: &Path, phase: &str, expected: i64, wrong: &mut Vec<String>) {
        let dir = path.parent().unwrap();
        let before = folder(dir);
        let read = read(path, deadline(), value);
        let after = folder(dir);
        if after != before {
            let created: Vec<_> = after
                .files
                .keys()
                .filter(|name| !before.files.contains_key(*name))
                .collect();
            let changed: Vec<_> = before
                .files
                .iter()
                .filter(|(name, file)| after.files.get(*name).is_some_and(|now| now != *file))
                .map(|(name, _)| name)
                .collect();
            wrong.push(format!("{phase}: created {created:?}, changed {changed:?}"));
        }
        if !matches!(read, Ok(v) if v == expected) {
            wrong.push(format!("{phase}: read {read:?}, not {expected}"));
        }
    }

    fn sidecar(path: &Path, suffix: &str) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    }

    /// The bytes of a part, of a -shm without the bytes Windows locks.
    fn contents(path: &Path, suffix: &str) -> Vec<u8> {
        let path = sidecar(path, suffix);
        let file = File::open(&path).unwrap();
        let mut bytes = vec![0; file.metadata().unwrap().len() as usize];
        if path.to_string_lossy().ends_with("-shm") && bytes.len() >= LOCKS.end {
            read_at(&file, &mut bytes[..LOCKS.start], 0).unwrap();
            read_at(&file, &mut bytes[LOCKS.end..], LOCKS.end as u64).unwrap();
        } else {
            read_at(&file, &mut bytes, 0).unwrap();
        }
        bytes
    }

    /// Row 1 as SQLite's own open reads it from a copy of the database and
    /// its log at `path`: with no index beside them, it builds one from the
    /// log.
    fn recovered(path: &Path) -> i64 {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("x.db");
        for suffix in ["", "-wal"] {
            if let Ok(bytes) = std::fs::read(sidecar(path, suffix)) {
                std::fs::write(sidecar(&copy, suffix), bytes).unwrap();
            }
        }
        value(&Connection::open(&copy).unwrap()).unwrap()
    }

    /// A file that no other open succeeds on while this lives: held without
    /// sharing on Windows, and without permissions elsewhere.
    struct Unopenable {
        #[cfg(windows)]
        _held: File,
        #[cfg(unix)]
        path: PathBuf,
    }

    impl Unopenable {
        fn new(path: &Path) -> Self {
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                let held = std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(path)
                    .unwrap();
                assert!(File::open(path).is_err());
                Self { _held: held }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
                Self {
                    path: path.to_path_buf(),
                }
            }
        }
    }

    impl Drop for Unopenable {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o644));
            }
        }
    }

    /// Numbers no SQLite chose, the same in every run from one seed.
    struct Random(u64);

    impl Random {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    fn noise(len: usize) -> Vec<u8> {
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        (0..len).map(|_| random.below(256) as u8).collect()
    }

    #[test]
    fn a_read_gives_the_last_commit_in_the_log_and_never_opens_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let writer = Writer::at(&path);
        let before_restart = contents(&path, "-shm");
        // The database file holds row 1 at 2 from here on, and the log
        // starts again with new salts.
        writer.sql("PRAGMA wal_checkpoint(RESTART); UPDATE t SET v=3 WHERE id=1;");
        let many_behind = contents(&path, "-shm");
        writer.sql(&commits(4, 39));
        let one_behind = contents(&path, "-shm");
        writer.sql(&commits(40, 40));
        let current = contents(&path, "-shm");
        let database = contents(&path, "");
        let log = contents(&path, "-wal");
        drop(writer);
        let page = u32::from_be_bytes(log[8..12].try_into().unwrap()) as usize;
        let torn = log[..log.len() - (FRAME_HEADER + page) / 2].to_vec();
        let indexes = [
            ("absent", None),
            ("empty", Some(Vec::new())),
            ("of 136 bytes", Some(current[..136].to_vec())),
            ("of 4,096 bytes", Some(current[..4096].to_vec())),
            ("current", Some(current.clone())),
            ("one commit behind", Some(one_behind)),
            ("many commits behind", Some(many_behind)),
            ("from before a restart of the log", Some(before_restart)),
            ("of random bytes", Some(noise(current.len()))),
        ];
        let mut wrong = Vec::new();
        for (log_name, log, last) in [("whole", &log, 40), ("last frame torn", &torn, 39)] {
            for (index_name, index) in &indexes {
                let name = format!("log {log_name}, index {index_name}");
                // A provider stopped with these files.
                let stopped = tempfile::tempdir().unwrap();
                let copy = stopped.path().join("x.db");
                std::fs::write(&copy, &database).unwrap();
                std::fs::write(sidecar(&copy, "-wal"), log).unwrap();
                assert_eq!(recovered(&copy), last, "{name}: SQLite's own recovery");
                if let Some(index) = index {
                    std::fs::write(sidecar(&copy, "-shm"), index).unwrap();
                }
                let before = folder(stopped.path());
                let answer = {
                    let _held = index
                        .is_some()
                        .then(|| Unopenable::new(&sidecar(&copy, "-shm")));
                    read(&copy, deadline(), value)
                };
                if answer != Ok(last) {
                    wrong.push(format!("{name}: read {answer:?}, not {last}"));
                }
                if folder(stopped.path()) != before {
                    wrong.push(format!("{name}: the folder changed"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn an_index_truncated_and_rebuilt_during_a_read_does_not_matter() {
        // A provider stopped with a commit that only its log holds, after a
        // connection had rebuilt its index; the next connection to open the
        // database truncates that index and rebuilds it to the same header.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let writer = Writer::at(&path);
        writer.sql("PRAGMA wal_checkpoint(PASSIVE); UPDATE t SET v=3 WHERE id=1;");
        let stopped = tempfile::tempdir().unwrap();
        let first = stopped.path().join("x.db");
        for suffix in ["", "-wal"] {
            std::fs::write(sidecar(&first, suffix), contents(&path, suffix)).unwrap();
        }
        drop(writer);
        let rebuilt = Writer::new();
        rebuilt.reopen(&first);
        rebuilt.sql("SELECT v FROM t");
        let files: Vec<_> = ["", "-wal", "-shm"]
            .into_iter()
            .map(|suffix| (suffix, contents(&first, suffix)))
            .collect();
        drop(rebuilt);
        let place = move |dir: &Path| {
            let copy = dir.join("x.db");
            for (suffix, bytes) in &files {
                std::fs::write(sidecar(&copy, suffix), bytes).unwrap();
            }
            copy
        };
        let probe = tempfile::tempdir().unwrap();
        let reads = reads_in(&place(probe.path()));
        let mut wrong = Vec::new();
        for at in 0..reads {
            let scene = tempfile::tempdir().unwrap();
            let copy = place(scene.path());
            assert_eq!(recovered(&copy), 3, "SQLite's own recovery");
            let opener = Rc::new(Writer::new());
            let (index, rebuilding, opened) =
                (sidecar(&copy, "-shm"), Rc::clone(&opener), copy.clone());
            let mut n = 0;
            let answer = pausing(
                move |_, _, _| {
                    if n == at {
                        File::options()
                            .write(true)
                            .open(&index)
                            .unwrap()
                            .set_len(0)
                            .unwrap();
                    }
                    if n == at + 1 {
                        rebuilding.reopen(&opened);
                        rebuilding.sql("SELECT v FROM t");
                    }
                    n += 1;
                },
                || read(&copy, deadline(), value),
            );
            drop(opener);
            if answer != Ok(3) {
                wrong.push(format!("truncated before read {at}: {answer:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn a_log_that_appears_goes_or_is_replaced_during_a_read_gives_a_commit_of_the_read() {
        type Disturb = fn(&Rc<Writer>, &Path);
        // How the provider's files start, what it does during the read, and
        // the last commit before and after.
        let scenes: [(&str, bool, Disturb, &[i64]); 3] = [
            (
                "appears: the provider opens its closed database and commits",
                false,
                |writer, path| {
                    writer.reopen(path);
                    writer.sql("UPDATE t SET v=3 WHERE id=1;");
                },
                &[2, 3],
            ),
            (
                "goes: the provider closes, which checkpoints the log and deletes it",
                true,
                |writer, _| writer.close(),
                &[3],
            ),
            (
                "replaced: the provider closes, reopens and commits to a new log",
                true,
                |writer, path| {
                    writer.close();
                    writer.reopen(path);
                    writer.sql("UPDATE t SET v=4 WHERE id=1;");
                },
                &[3, 4],
            ),
        ];
        let mut wrong = Vec::new();
        for (name, open, disturb, last) in scenes {
            let start = |dir: &Path| {
                let path = dir.join("x.db");
                let writer = Rc::new(Writer::at(&path));
                if open {
                    writer.sql("UPDATE t SET v=3 WHERE id=1;");
                } else {
                    writer.close();
                }
                (path, writer)
            };
            let probe = tempfile::tempdir().unwrap();
            let reads = reads_in(&start(probe.path()).0);
            for at in 0..reads {
                let dir = tempfile::tempdir().unwrap();
                let (path, writer) = start(dir.path());
                let (provider, at_path) = (Rc::clone(&writer), path.clone());
                let answer = read_disturbed(&path, at, move || disturb(&provider, &at_path));
                if !answer.as_ref().is_ok_and(|v| last.contains(v)) {
                    wrong.push(format!(
                        "{name}, before read {at}: {answer:?}, not one of {last:?}"
                    ));
                }
                drop(writer);
                // A clean close leaves the database alone: nothing the read
                // created stays behind.
                let left: Vec<_> = std::fs::read_dir(dir.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect();
                if left != [OsString::from("x.db")] {
                    wrong.push(format!("{name}, before read {at}: left {left:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn a_log_replaced_by_another_file_with_the_same_bytes_is_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let writer = Writer::at(&path);
        writer.sql("UPDATE t SET v=3 WHERE id=1;");
        let stopped = tempfile::tempdir().unwrap();
        let copy = stopped.path().join("x.db");
        for suffix in ["", "-wal"] {
            std::fs::write(sidecar(&copy, suffix), contents(&path, suffix)).unwrap();
        }
        drop(writer);
        let log = sidecar(&copy, "-wal");
        let aside = stopped.path().join("aside");
        let swaps = Rc::new(Cell::new(0));
        let swapped = Rc::clone(&swaps);
        // Each time the log's header is read, another file with the same
        // bytes takes the log's name.
        let answer = pausing(
            move |part, offset, _| {
                if part == Part::Log && offset == 0 {
                    let bytes = std::fs::read(&log).unwrap();
                    let _ = std::fs::remove_file(&aside);
                    std::fs::rename(&log, &aside).unwrap();
                    std::fs::write(&log, bytes).unwrap();
                    swapped.set(swapped.get() + 1);
                }
            },
            || read(&copy, deadline(), value),
        );
        assert!(swaps.get() >= ATTEMPTS, "{} swaps", swaps.get());
        assert_eq!(answer, Err(Unread::Changing));
        assert_eq!(read(&copy, deadline(), value), Ok(3));
    }

    #[test]
    fn a_database_being_created_gives_only_what_it_held_at_a_moment() {
        // The schema's size and row 1, as far as they exist.
        fn state(conn: &Connection) -> rusqlite::Result<(i64, Option<i64>)> {
            let tables =
                conn.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))?;
            let v = if tables > 0 {
                conn.query_row("SELECT v FROM t WHERE id=1", [], |row| row.get(0))
                    .optional()?
            } else {
                None
            };
            Ok((tables, v))
        }
        type State = Option<(i64, Option<i64>)>;
        // The steps of a provider that creates its database, and what a
        // read gives after each: none while the file is empty.
        const STEPS: [(&str, State); 4] = [
            ("", None),
            ("PRAGMA journal_mode=WAL;", Some((0, None))),
            (
                "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER, pad BLOB);",
                Some((1, None)),
            ),
            ("INSERT INTO t VALUES (1, 1, NULL);", Some((1, Some(1)))),
        ];
        fn advance(writer: &Writer, path: &Path, step: usize) {
            if step == 0 {
                writer.reopen(path);
            } else {
                writer.sql(STEPS[step].0);
            }
        }
        let mut wrong = Vec::new();
        for step in 1..STEPS.len() {
            let probe = tempfile::tempdir().unwrap();
            let path = probe.path().join("x.db");
            let writer = Writer::new();
            for done in 0..step {
                advance(&writer, &path, done);
            }
            let count = Rc::new(Cell::new(0));
            let counter = Rc::clone(&count);
            let _ = pausing(
                move |_, _, _| counter.set(counter.get() + 1),
                || read(&path, deadline(), state),
            );
            for at in 0..count.get().max(1) {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("x.db");
                let writer = Rc::new(Writer::new());
                for done in 0..step {
                    advance(&writer, &path, done);
                }
                let (provider, at_path) = (Rc::clone(&writer), path.clone());
                let mut disturb = Some(move || advance(&provider, &at_path, step));
                let mut n = 0;
                let answer = pausing(
                    move |_, _, _| {
                        if n == at
                            && let Some(disturb) = disturb.take()
                        {
                            disturb();
                        }
                        n += 1;
                    },
                    || read(&path, deadline(), state),
                );
                let before = STEPS[step - 1].1;
                let after = STEPS[step].1;
                let fine = match answer {
                    Ok(seen) => Some(seen) == before || Some(seen) == after,
                    Err(_) => before.is_none(),
                };
                if !fine {
                    wrong.push(format!("step {step}, before read {at}: {answer:?}"));
                }
                drop(writer);
                let left: Vec<_> = std::fs::read_dir(dir.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect();
                if left != [OsString::from("x.db")] {
                    wrong.push(format!("step {step}, before read {at}: left {left:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn an_attempt_reads_at_most_its_budget_its_check_included() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let writer = Writer::at(&path);
        // A log whose last commit lies past half the budget: SQLite reads it
        // up to there, and the check reads it once more.
        let rows = MAX_BYTES / 2 / 4096 + 64;
        writer.sql(&format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<{rows})
             INSERT INTO t (v, pad) SELECT i, zeroblob(4000) FROM n;"
        ));
        let log = std::fs::metadata(sidecar(&path, "-wal")).unwrap().len();
        assert!(
            log > MAX_BYTES / 2 && log < MAX_BYTES,
            "a log of {log} bytes"
        );
        let bytes = Rc::new(Cell::new(0_u64));
        let counted = Rc::clone(&bytes);
        let answer = pausing(
            move |_, _, len| counted.set(counted.get() + len as u64),
            || read(&path, deadline(), value),
        );
        assert_eq!(answer, Err(Unread::Failed));
        assert!(bytes.get() <= MAX_BYTES, "{} bytes read", bytes.get());
        drop(writer);
    }

    #[test]
    fn a_database_in_rollback_journal_mode_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let writer = Writer::new();
        writer.reopen(&path);
        writer.sql(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER, pad BLOB);
             INSERT INTO t VALUES (1, 1, NULL);",
        );
        // A transaction under way has written pages into the database file,
        // which a rollback restores from the journal.
        writer.sql("PRAGMA cache_size=2; BEGIN IMMEDIATE; UPDATE t SET v=9 WHERE id=1;");
        writer.sql(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<200)
             INSERT INTO t (v, pad) SELECT i, zeroblob(4000) FROM n;",
        );
        assert!(sidecar(&path, "-journal").exists());
        let before = folder(dir.path());
        assert_eq!(read(&path, deadline(), value), Err(Unread::NotWal));
        assert_eq!(folder(dir.path()), before);
        writer.sql("ROLLBACK");
        writer.close();
        assert!(!sidecar(&path, "-journal").exists());
        assert_eq!(read(&path, deadline(), value), Err(Unread::NotWal));
    }

    #[test]
    fn a_rollback_journal_beside_the_database_during_a_read_makes_it_unread() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        Writer::at(&path).close();
        let journal = sidecar(&path, "-journal");
        std::fs::write(&journal, [1; 512]).unwrap();
        assert_eq!(read(&path, deadline(), value), Err(Unread::NotWal));
        std::fs::remove_file(&journal).unwrap();
        assert_eq!(read(&path, deadline(), value), Ok(2));
        let appeared = read(&path, deadline(), |conn| {
            std::fs::write(&journal, [1; 512]).unwrap();
            value(conn)
        });
        assert_eq!(appeared, Err(Unread::NotWal), "a journal that appeared");
        std::fs::remove_file(&journal).unwrap();
        // The database left WAL mode while it was read.
        let left = read(&path, deadline(), |conn| {
            let v = value(conn);
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::FileExt::write_all_at(&file, &[1, 1], 18).unwrap();
            #[cfg(windows)]
            std::os::windows::fs::FileExt::seek_write(&file, &[1, 1], 18).unwrap();
            v
        });
        assert_eq!(left, Err(Unread::NotWal), "a mode that changed");
    }

    #[test]
    fn a_read_and_its_check_stop_at_one_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        Writer::at(&path).close();
        let soon = Instant::now() + Duration::from_millis(300);
        let late = read(&path, soon, |conn| {
            let v = value(conn);
            std::thread::sleep(Duration::from_millis(400));
            v
        });
        assert_eq!(late, Err(Unread::Failed));
    }

    #[test]
    fn an_answer_whose_check_ends_past_the_deadline_is_not_given() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        Writer::at(&path).close();
        let last = reads_in(&path) - 1;
        let soon = Instant::now() + Duration::from_secs(2);
        let mut n = 0;
        let late = pausing(
            move |_, _, _| {
                if n == last {
                    std::thread::sleep(soon.saturating_duration_since(Instant::now()));
                }
                n += 1;
            },
            || read(&path, soon, value),
        );
        assert_eq!(late, Err(Unread::Failed));
    }

    #[test]
    fn a_database_changed_and_changed_back_during_a_read_is_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        assert_eq!(
            changed_and_changed_back(&path, &path),
            Err(Unread::Changing)
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_database_and_log_reached_through_links_are_stamped_as_the_files_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let link = dir.path().join("link.db");
        for suffix in ["", "-wal"] {
            std::os::unix::fs::symlink(sidecar(&path, suffix), sidecar(&link, suffix)).unwrap();
        }
        assert_eq!(
            changed_and_changed_back(&path, &link),
            Err(Unread::Changing)
        );
    }

    /// A database a provider has closed, with a file of the test's own
    /// where its log was.
    #[cfg(windows)]
    fn closed_with_a_log(dir: &Path) -> (PathBuf, PathBuf) {
        let path = dir.join("x.db");
        drop(Writer::at(&path));
        let log = sidecar(&path, "-wal");
        std::fs::write(&log, b"").unwrap();
        (path, log)
    }

    #[test]
    #[cfg(windows)]
    fn a_log_deleted_while_another_handle_holds_it_is_a_change() {
        use std::os::windows::fs::OpenOptionsExt;
        const DELETE: u32 = 0x0001_0000;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        let dir = tempfile::tempdir().unwrap();
        let (path, log) = closed_with_a_log(dir.path());
        let options = || {
            let mut options = std::fs::OpenOptions::new();
            options.share_mode(7);
            options
        };
        let holder = options().read(true).open(&log).unwrap();
        drop(
            options()
                .access_mode(DELETE)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
                .open(&log)
                .unwrap(),
        );
        assert_eq!(
            File::open(&log).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied,
            "the name stays and refuses every open"
        );
        let answer = read(&path, deadline(), value);
        drop(holder);
        assert_eq!(answer, Err(Unread::Changing));
    }

    #[test]
    #[cfg(windows)]
    fn a_log_whose_access_list_refuses_every_open_gives_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        let (path, log) = closed_with_a_log(dir.path());
        // Everyone, by its well-known identifier.
        let icacls = |change: &[&str]| {
            let done = std::process::Command::new("icacls")
                .arg(&log)
                .args(change)
                .output()
                .unwrap();
            assert!(done.status.success(), "{done:?}");
        };
        icacls(&["/deny", "*S-1-1-0:F"]);
        let refused = File::open(&log).map(drop).map_err(|error| error.kind());
        let answer = read(&path, deadline(), value);
        icacls(&["/remove:d", "*S-1-1-0"]);
        assert_eq!(refused, Err(io::ErrorKind::PermissionDenied));
        assert_eq!(answer, Err(Unread::Failed));
    }

    #[test]
    fn a_present_file_that_cannot_be_stamped_gives_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let log = sidecar(&path, "-wal");
        // Hidden while they do not exist, the files have no stamp once they
        // do, as a link has none where links are refused.
        for file in [&path, &log] {
            crate::account_usage::tests::hide_changes(file);
        }
        let writer = Writer::at(&path);
        assert!(log.exists());
        let answer = read(&path, deadline(), value);
        drop(writer);
        for file in [&path, &log] {
            crate::account_usage::tests::show_changes(file);
        }
        assert_eq!(answer, Err(Unread::Failed));
    }

    /// Row a and row b as a read through `read_path` gives them, while a
    /// provider writing at `path` changes both before b is read, changes
    /// them back after the query, and changes them again before the check
    /// reads b's page. Both are on pages of their own, always written
    /// together, by a provider that keeps its connection and empties its log
    /// after each commit, so that the read finds no log to compare. Each
    /// step comes more than a step of the file clock after the one before.
    fn changed_and_changed_back(path: &Path, read_path: &Path) -> Result<(i64, i64), Unread> {
        let writer = Rc::new(Writer::new());
        writer.reopen(path);
        writer.sql(
            "PRAGMA page_size=4096; PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE a (v INTEGER); CREATE TABLE unread (v INTEGER); CREATE TABLE b (v INTEGER);
             INSERT INTO a VALUES (10); INSERT INTO b VALUES (10);
             PRAGMA wal_checkpoint(TRUNCATE);",
        );
        assert_eq!(std::fs::metadata(sidecar(path, "-wal")).unwrap().len(), 0);
        // b's root page, the fourth, apart from the pages read before it.
        const B: u64 = 3 * 4096;
        let toggle = {
            let writer = Rc::clone(&writer);
            let next = Cell::new(11);
            move || {
                std::thread::sleep(Duration::from_millis(50));
                let v = next.replace(21 - next.get());
                writer.sql(&format!(
                    "BEGIN; UPDATE a SET v={v}; UPDATE b SET v={v}; COMMIT;
                     PRAGMA wal_checkpoint(TRUNCATE);"
                ));
            }
        };
        let toggle = Rc::new(toggle);
        let (before_b, after_query) = (Rc::clone(&toggle), Rc::clone(&toggle));
        pausing(
            move |part, offset, _| {
                if part == Part::Database && offset == B {
                    before_b();
                }
            },
            || {
                read(read_path, deadline(), |conn| {
                    let pair =
                        conn.query_row("SELECT (SELECT v FROM a), (SELECT v FROM b)", [], |row| {
                            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                        });
                    after_query();
                    pair
                })
            },
        )
    }

    #[test]
    fn a_log_emptied_before_sqlite_reads_it_and_filled_to_its_length_again_is_a_change() {
        // The -wal holds one checkpointed frame as the read starts. The
        // provider empties it before SQLite looks at it, changes b before
        // the query reads it, changes it back after the query, changes it
        // again before the check reads b's page, and an unrelated commit
        // gives the -wal its old length again. Every step falls within one
        // step of the file clock, so no stamp moves.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let log = sidecar(&path, "-wal");
        let writer = Rc::new(Writer::new());
        writer.reopen(&path);
        writer.sql(
            "PRAGMA page_size=512; PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE a (v INTEGER); CREATE TABLE unread (v INTEGER); CREATE TABLE b (v INTEGER);
             INSERT INTO a VALUES (10); INSERT INTO b VALUES (10); INSERT INTO unread VALUES (0);
             PRAGMA wal_checkpoint(TRUNCATE);
             UPDATE unread SET v=1; PRAGMA wal_checkpoint(PASSIVE);",
        );
        let one_frame = 32 + 24 + 512;
        assert_eq!(std::fs::metadata(&log).unwrap().len(), one_frame);
        // b's root page, the fourth.
        const B: u64 = 3 * 512;
        let run = |sql: &'static str| {
            let writer = Rc::clone(&writer);
            move || writer.sql(sql)
        };
        let mut empty = Some(run("PRAGMA wal_checkpoint(TRUNCATE);"));
        let change = run(
            "BEGIN; UPDATE a SET v=11; UPDATE b SET v=11; COMMIT; PRAGMA wal_checkpoint(TRUNCATE);",
        );
        let back = run(
            "BEGIN; UPDATE a SET v=10; UPDATE b SET v=10; COMMIT; PRAGMA wal_checkpoint(TRUNCATE);",
        );
        let refill = run("UPDATE unread SET v=2;");
        let mut reads_of_b = 0;
        let queried = Rc::new(Cell::new(false));
        let after_query = Rc::clone(&queried);
        for file in [&path, &log] {
            crate::account_usage::tests::hide_changes(file);
        }
        let answer = pausing(
            move |part, offset, _| {
                if let Some(empty) = empty.take() {
                    empty();
                }
                if part == Part::Database && offset == B {
                    reads_of_b += 1;
                    if reads_of_b <= 2 {
                        change();
                    }
                    if reads_of_b == 2 {
                        refill();
                    }
                }
            },
            || {
                read(&path, deadline(), |conn| {
                    let pair =
                        conn.query_row("SELECT (SELECT v FROM a), (SELECT v FROM b)", [], |row| {
                            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                        });
                    if !after_query.replace(true) {
                        back();
                    }
                    pair
                })
            },
        );
        for file in [&path, &log] {
            crate::account_usage::tests::show_changes(file);
        }
        assert_eq!(std::fs::metadata(&log).unwrap().len(), one_frame);
        assert!(
            matches!(answer, Ok((a, b)) if a == b) || answer == Err(Unread::Changing),
            "{answer:?}"
        );
    }

    #[test]
    fn a_read_changes_no_byte_in_any_phase_of_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let mut wrong = Vec::new();

        // Writing: a transaction open, with frames it has not committed.
        let writer = Writer::at(&path);
        writer.sql("PRAGMA cache_size=2; BEGIN IMMEDIATE; UPDATE t SET v=3 WHERE id=1;");
        writer.sql(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<200)
             INSERT INTO t (v, pad) SELECT i, zeroblob(4000) FROM n;",
        );
        let log = std::fs::metadata(sidecar(&path, "-wal")).unwrap().len();
        assert!(log > 200 * 4000, "the transaction spilled into the log");
        check(&path, "writing", 2, &mut wrong);
        writer.sql("ROLLBACK");

        // Idle with its -wal and -shm.
        check(&path, "idle", 2, &mut wrong);

        // Checkpointed, the log kept and then emptied.
        writer.sql("PRAGMA wal_checkpoint(RESTART);");
        check(&path, "after RESTART", 2, &mut wrong);
        writer.sql("UPDATE t SET v=2 WHERE id=1; PRAGMA wal_checkpoint(TRUNCATE);");
        assert_eq!(std::fs::metadata(sidecar(&path, "-wal")).unwrap().len(), 0);
        check(&path, "after TRUNCATE", 2, &mut wrong);

        // Closed: the -wal and -shm are gone and stay gone.
        writer.close();
        assert!(!sidecar(&path, "-wal").exists() && !sidecar(&path, "-shm").exists());
        check(&path, "closed", 2, &mut wrong);
        // A resolved path, which on Windows is verbatim (`\\?\`).
        let resolved = std::fs::canonicalize(&path).unwrap();
        check(&resolved, "closed, by its resolved path", 2, &mut wrong);

        // Reopened, with a commit only its log holds. A -wal or -shm a read
        // left behind would be found by the check above; it goes, so that
        // this phase starts as the provider left it.
        let _ = std::fs::remove_file(sidecar(&path, "-wal"));
        let _ = std::fs::remove_file(sidecar(&path, "-shm"));
        writer.reopen(&path);
        writer.sql("UPDATE t SET v=3 WHERE id=1;");
        check(&path, "reopened", 3, &mut wrong);

        // Stopped: its files as a process left them that closed nothing.
        let stopped = tempfile::tempdir().unwrap();
        let copy = stopped.path().join("x.db");
        for suffix in ["", "-wal", "-shm"] {
            std::fs::write(sidecar(&copy, suffix), contents(&path, suffix)).unwrap();
        }
        drop(writer);
        check(&copy, "stopped", 3, &mut wrong);
        check(&path, "closed again", 3, &mut wrong);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn a_read_during_writes_is_whole_or_not_obtained() {
        const ROWS: i64 = 400;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let setup = Connection::open(&path).unwrap();
        setup
            .execute_batch(&format!(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER, pad BLOB);
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<{ROWS})
                 INSERT INTO t SELECT i, 0, zeroblob(200) FROM n;"
            ))
            .unwrap();
        drop(setup);
        // Every transaction sets every row, which spans many pages, and
        // the log is checkpointed, restarted, truncated, deleted and
        // created again while reads run.
        let stop = Arc::new(AtomicBool::new(false));
        let commits = Arc::new(AtomicU64::new(0));
        let writer = {
            let path = path.clone();
            let stop = Arc::clone(&stop);
            let commits = Arc::clone(&commits);
            std::thread::spawn(move || {
                let open = || {
                    let conn = Connection::open(&path).unwrap();
                    conn.execute_batch("PRAGMA wal_autocheckpoint=16;").unwrap();
                    conn
                };
                let mut conn = open();
                let started = Instant::now();
                let mut k: u64 = 0;
                while !stop.load(Ordering::Relaxed) && started.elapsed() < Duration::from_secs(20) {
                    k += 1;
                    conn.execute("UPDATE t SET v=?1", [k as i64]).unwrap();
                    commits.store(k, Ordering::Relaxed);
                    match k % 50 {
                        10 => conn
                            .execute_batch("PRAGMA wal_checkpoint(RESTART);")
                            .unwrap(),
                        30 => conn
                            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                            .unwrap(),
                        49 => {
                            drop(conn);
                            conn = open();
                        }
                        _ => {}
                    }
                    // A provider writes in bursts. Only a read that fits
                    // between two commits can be whole, so the longer
                    // pauses, one with frames in the log and one after it
                    // was emptied, are long enough for one on a busy
                    // machine too.
                    if matches!(k % 50, 20 | 30) {
                        std::thread::sleep(Duration::from_millis(100));
                    } else if k.is_multiple_of(5) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            })
        };
        let started = Instant::now();
        while commits.load(Ordering::Relaxed) == 0 && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let (mut whole, mut changing, mut failed, mut last) = (0, 0, Vec::new(), 0);
        while (whole < 50 || commits.load(Ordering::Relaxed) < 300)
            && started.elapsed() < Duration::from_secs(10)
        {
            notes();
            let read = read(&path, deadline(), |conn| {
                conn.query_row("SELECT count(*), min(v), max(v) FROM t", [], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
            });
            match read {
                Ok((rows, low, high)) => {
                    assert_eq!((rows, low), (ROWS, high), "a read mixed two commits");
                    assert!(low >= last, "a read went back from {last} to {low}");
                    last = low;
                    whole += 1;
                }
                Err(Unread::Changing) => changing += 1,
                Err(unread) => failed.push(format!("{unread:?}: {:?}", notes())),
            }
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        assert!(
            failed.is_empty(),
            "reads that failed beside {whole} whole and {changing} changing: {failed:#?}"
        );
        assert!(whole > 0, "{changing} reads saw a change, none was whole");
        assert!(last > 0, "no whole read saw a commit");
    }

    #[test]
    fn every_write_through_a_read_fails_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let writer = Writer::at(&path);
        for sql in [
            "INSERT INTO t (v) VALUES (9)",
            "CREATE TABLE u (x)",
            "PRAGMA journal_mode=DELETE",
            "PRAGMA locking_mode=NORMAL",
            "PRAGMA wal_checkpoint(TRUNCATE)",
            "VACUUM",
        ] {
            let before = folder(dir.path());
            let read = read(&path, deadline(), |conn| conn.execute_batch(sql));
            assert_eq!(folder(dir.path()), before, "{sql}");
            if !sql.starts_with("PRAGMA") {
                assert!(read.is_err(), "{sql}");
            }
        }
        writer.close();
        let before = folder(dir.path());
        let read = read(&path, deadline(), |conn| {
            conn.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA wal_checkpoint(TRUNCATE);")
        });
        assert_eq!(folder(dir.path()), before, "{read:?}");
    }

    /// A database of its own whose row 1 holds `v`, moved to `path`, which
    /// SQLite's own open may not be able to name.
    fn database_at(path: &Path, v: i64) {
        let dir = tempfile::tempdir().unwrap();
        let made = dir.path().join("made.db");
        let conn = Connection::open(&made).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA journal_mode=WAL; CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER, pad BLOB); INSERT INTO t VALUES (1, {v}, NULL);"
        ))
        .unwrap();
        drop(conn);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::rename(&made, path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_backslash_in_a_file_name_names_that_file() {
        let dir = tempfile::tempdir().unwrap();
        let named = dir.path().join("home\\one").join("x.db");
        let nested = dir.path().join("home").join("one").join("x.db");
        database_at(&named, 1);
        database_at(&nested, 2);
        assert_eq!(read(&named, deadline(), value).unwrap(), 1);
        assert_eq!(read(&nested, deadline(), value).unwrap(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn a_name_that_is_not_unicode_names_that_file() {
        use std::os::windows::ffi::OsStringExt;
        let dir = tempfile::tempdir().unwrap();
        // An unpaired surrogate, which a lossy conversion turns into U+FFFD.
        let odd = dir
            .path()
            .join(OsString::from_wide(&[0xd800, u16::from(b'x')]))
            .join("x.db");
        let replaced = dir.path().join("\u{fffd}x").join("x.db");
        database_at(&odd, 1);
        database_at(&replaced, 2);
        assert_eq!(read(&odd, deadline(), value).unwrap(), 1);
        assert_eq!(read(&replaced, deadline(), value).unwrap(), 2);
    }

    #[test]
    fn a_read_attaches_no_other_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let writer = Writer::at(&path);
        let vfs = if cfg!(windows) { "win32" } else { "unix" };
        let other = dir.path().join("other.db");
        database_at(&other, 1);
        let uri = format!(
            "file:{}?vfs={vfs}",
            other.to_string_lossy().replace('\\', "/")
        );
        for name in [other.to_string_lossy().into_owned(), uri] {
            let attach =
                format!("ATTACH '{name}' AS other; SELECT count(*) FROM other.sqlite_schema;");
            let before = folder(dir.path());
            let read = read(&path, deadline(), |conn| conn.execute_batch(&attach));
            assert!(read.is_err(), "{name}");
            assert_eq!(folder(dir.path()), before, "{name}");
        }
        drop(writer);
    }

    #[test]
    fn a_log_that_can_never_be_opened_is_no_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let writer = Writer::at(&path);
        writer.close();
        // A directory where the log goes, which no open as a file reaches.
        std::fs::create_dir(sidecar(&path, "-wal")).unwrap();
        assert_eq!(read(&path, deadline(), value), Err(Unread::Failed));
    }

    #[test]
    fn a_missing_database_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        assert_eq!(read(&path, deadline(), value), Err(Unread::Failed));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
    fn write_at(file: &File, bytes: &[u8], offset: u64) {
        #[cfg(unix)]
        std::os::unix::fs::FileExt::write_all_at(file, bytes, offset).unwrap();
        #[cfg(windows)]
        assert_eq!(
            std::os::windows::fs::FileExt::seek_write(file, bytes, offset).unwrap(),
            bytes.len()
        );
    }

    /// What a test and the processes it starts tell each other, one word
    /// each, through a file beside the provider's folder.
    #[derive(Clone, Copy)]
    enum Word {
        /// The writer's last transaction, set before it begins.
        Started,
        /// The writer's last commit, set after it returned.
        Committed,
        /// The test asks every process to stop where it is.
        Pause,
        WriterPaused,
        BystanderPaused,
        /// A transaction the writer holds open until it is stopped.
        Holding,
        Stop,
        Commits,
        Rollbacks,
        Checkpoints,
        Closes,
        Opens,
        Ready,
        CommitAsked,
        CommitDone,
    }

    struct Control(File);

    impl Control {
        fn at(dir: &Path) -> Self {
            let file = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join("control"))
                .unwrap();
            Self(file)
        }

        fn get(&self, word: Word) -> u64 {
            let mut bytes = [0; 8];
            read_at(&self.0, &mut bytes, word as u64 * 8).unwrap();
            u64::from_le_bytes(bytes)
        }

        fn set(&self, word: Word, value: u64) {
            write_at(&self.0, &value.to_le_bytes(), word as u64 * 8);
        }

        fn add(&self, word: Word) {
            self.set(word, self.get(word) + 1);
        }

        /// Ends the process when the test says stop, and waits while it
        /// says pause, saying so in `paused`.
        fn stop_or_pause(&self, paused: Word) {
            loop {
                if self.get(Word::Stop) == 1 {
                    std::process::exit(0);
                }
                if self.get(Word::Pause) == 0 {
                    self.set(paused, 0);
                    return;
                }
                self.set(paused, 1);
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        fn wait(&self, word: Word, value: u64, child: &mut std::process::Child) {
            let until = Instant::now() + Duration::from_secs(300);
            while self.get(word) != value {
                assert!(child.try_wait().unwrap().is_none(), "the child ended");
                assert!(Instant::now() < until, "the child never answered");
                std::thread::sleep(Duration::from_micros(200));
            }
        }
    }

    /// This test binary again, as the child test `name`, with `dir` shared.
    fn child(name: &str, dir: &Path, env: &[(&str, String)]) -> std::process::Child {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("providers::database::tests::{name}"),
                "--ignored",
                "--test-threads=1",
            ])
            .env("TTAM_TEST_DATABASE", dir)
            .envs(env.iter().map(|(key, value)| (key, value)))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    fn shared_dir() -> Option<PathBuf> {
        std::env::var_os("TTAM_TEST_DATABASE").map(PathBuf::from)
    }

    const SOAK_ROWS: i64 = 400;

    /// The writer's transactions that never commit: those it rolls back,
    /// and those it holds open until the test stops it.
    fn never_commits(k: u64) -> bool {
        k % 10 == 7 || holds_open(k)
    }

    fn holds_open(k: u64) -> bool {
        k % 40 == 3
    }

    // Re-executed only by the soak test. Not a real test.
    #[test]
    #[ignore = "synthetic child process for the soak test: the provider"]
    fn soak_writer() {
        let Some(dir) = shared_dir() else {
            return;
        };
        let control = Control::at(&dir);
        let path = dir.join("db").join("x.db");
        let mut random = Random(u64::from(std::process::id()) << 1 | 1);
        // Few pages in memory, so that a transaction spills frames into the
        // log before it ends, and frequent checkpoints, so that the log
        // starts again often.
        let open = || {
            let conn = Connection::open(&path).unwrap();
            conn.busy_timeout(Duration::from_secs(10)).unwrap();
            conn.execute_batch("PRAGMA wal_autocheckpoint=64; PRAGMA cache_size=8;")
                .unwrap();
            conn
        };
        let mut conn = open();
        let mut k = control.get(Word::Started);
        loop {
            control.stop_or_pause(Word::WriterPaused);
            match random.below(100) {
                0..60 => {
                    k += 1;
                    control.set(Word::Started, k);
                    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
                    conn.execute("UPDATE t SET v=?1", [k as i64]).unwrap();
                    if random.below(5) == 0 {
                        control.stop_or_pause(Word::WriterPaused);
                    }
                    if holds_open(k) {
                        control.set(Word::Holding, k);
                        loop {
                            control.stop_or_pause(Word::WriterPaused);
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    } else if never_commits(k) {
                        conn.execute_batch("ROLLBACK").unwrap();
                        control.add(Word::Rollbacks);
                    } else {
                        conn.execute_batch("COMMIT").unwrap();
                        control.set(Word::Committed, k);
                        control.add(Word::Commits);
                    }
                }
                60..76 => {
                    let mode = ["PASSIVE", "FULL", "RESTART", "TRUNCATE"][random.below(4) as usize];
                    let _ =
                        conn.query_row(&format!("PRAGMA wal_checkpoint({mode})"), [], |_| Ok(()));
                    control.add(Word::Checkpoints);
                }
                76..79 => {
                    drop(conn);
                    control.add(Word::Closes);
                    for _ in 0..random.below(50) {
                        control.stop_or_pause(Word::WriterPaused);
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    conn = open();
                }
                _ => std::thread::sleep(Duration::from_millis(random.below(3))),
            }
        }
    }

    // Re-executed only by the soak test. Not a real test.
    #[test]
    #[ignore = "synthetic child process for the soak test: another reader"]
    fn soak_bystander() {
        let Some(dir) = shared_dir() else {
            return;
        };
        let control = Control::at(&dir);
        let path = dir.join("db").join("x.db");
        let mut random = Random(u64::from(std::process::id()) << 1 | 1);
        loop {
            control.stop_or_pause(Word::BystanderPaused);
            // The first connection to open the database after the writer
            // stopped truncates the index and builds it again.
            if let Ok(conn) = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
                let _ = conn.query_row("SELECT max(v) FROM t", [], |_| Ok(()));
                control.add(Word::Opens);
                for _ in 0..random.below(10) {
                    control.stop_or_pause(Word::BystanderPaused);
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            std::thread::sleep(Duration::from_millis(random.below(30)));
        }
    }

    /// What the soak test saw.
    #[derive(Default, Debug)]
    struct Tally {
        reads: u64,
        whole: u64,
        /// Whole reads with a transaction begun and not committed by the
        /// time they began, or begun while they ran.
        whole_beside_a_transaction: u64,
        changing: u64,
        failed: u64,
        not_wal: u64,
        paused_reads: u64,
        comparisons: u64,
        pauses_missed: u64,
        stopped_in_transaction: u64,
        stopped_anywhere: u64,
        writer_ended: u64,
        wrong: Vec<String>,
    }

    type Rows = (i64, i64, i64);

    fn rows(conn: &Connection) -> rusqlite::Result<Rows> {
        conn.query_row("SELECT count(*), min(v), max(v) FROM t", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
    }

    /// Whether `answer` is one commit, the last one at some moment between
    /// the commit `before` the read began and the transaction begun `after`
    /// it ended.
    fn whole_commit(answer: Rows, before: u64, after: u64) -> bool {
        let (count, low, high) = answer;
        count == SOAK_ROWS
            && low == high
            && (before as i64..=after as i64).contains(&low)
            && !never_commits(low as u64)
    }

    #[test]
    #[ignore = "reads for TTAM_TEST_SOAK_SECONDS (20) against a writer in another process"]
    fn whole_reads_against_a_writer_in_another_process() {
        let seconds = std::env::var("TTAM_TEST_SOAK_SECONDS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(20);
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        std::fs::create_dir(&db).unwrap();
        let path = db.join("x.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(&format!(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER, pad BLOB);
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<{SOAK_ROWS})
                 INSERT INTO t SELECT i, 0, zeroblob(200) FROM n;"
            ))
            .unwrap();
        let control = Control::at(dir.path());
        let mut writer = Some(child("soak_writer", dir.path(), &[]));
        let mut bystander = child("soak_bystander", dir.path(), &[]);
        let mut random = Random(0x5eed_5eed);
        let mut tally = Tally::default();
        let started = Instant::now();
        let mut restart = Instant::now();
        let mut compare = Instant::now() + Duration::from_millis(500);
        let read_once = |tally: &mut Tally, paused: bool| {
            let before = control.get(Word::Committed);
            let answer = read(&path, Instant::now() + Duration::from_secs(1), rows);
            let after = control.get(Word::Started);
            tally.reads += 1;
            match answer {
                Ok(answer) if whole_commit(answer, before, after) => {
                    tally.whole += 1;
                    if after > before {
                        tally.whole_beside_a_transaction += 1;
                    }
                }
                Ok(answer) => tally
                    .wrong
                    .push(format!("{answer:?} is no commit of {before}..={after}")),
                Err(_) if paused => tally.wrong.push(format!("paused: {answer:?}")),
                Err(Unread::Changing) => tally.changing += 1,
                Err(Unread::Failed) => tally.failed += 1,
                Err(Unread::NotWal) => tally.not_wal += 1,
            }
        };
        while started.elapsed() < Duration::from_secs(seconds) {
            match &mut writer {
                Some(process) => {
                    let holding = control.get(Word::Holding);
                    let in_transaction = holding != 0 && holding == control.get(Word::Started);
                    if process.try_wait().unwrap().is_some() {
                        tally.writer_ended += 1;
                        writer = None;
                    } else if in_transaction || random.below(2000) == 0 {
                        // Our own child, stopped without a chance to close.
                        process.kill().unwrap();
                        process.wait().unwrap();
                        writer = None;
                        control.set(Word::Holding, 0);
                        if in_transaction {
                            tally.stopped_in_transaction += 1;
                        } else {
                            tally.stopped_anywhere += 1;
                        }
                        restart = Instant::now() + Duration::from_millis(random.below(100));
                    }
                }
                None if Instant::now() >= restart => {
                    writer = Some(child("soak_writer", dir.path(), &[]));
                }
                None => {}
            }
            if Instant::now() >= compare {
                control.set(Word::Pause, 1);
                let until = Instant::now() + Duration::from_secs(10);
                let paused = loop {
                    let writer_paused = writer.as_mut().is_none_or(|process| {
                        control.get(Word::WriterPaused) == 1
                            || process.try_wait().unwrap().is_some()
                    });
                    if writer_paused && control.get(Word::BystanderPaused) == 1 {
                        break true;
                    }
                    if Instant::now() >= until {
                        break false;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                };
                if paused {
                    let before = folder(&db);
                    for _ in 0..3 {
                        read_once(&mut tally, true);
                        tally.paused_reads += 1;
                    }
                    let after = folder(&db);
                    tally.comparisons += 1;
                    if after != before {
                        tally
                            .wrong
                            .push(format!("the folder changed: {before:?} to {after:?}"));
                    }
                } else {
                    tally.pauses_missed += 1;
                }
                control.set(Word::Pause, 0);
                compare = Instant::now() + Duration::from_millis(500 + random.below(1500));
            }
            read_once(&mut tally, false);
        }
        control.set(Word::Stop, 1);
        for process in writer.iter_mut().chain([&mut bystander]) {
            let until = Instant::now() + Duration::from_secs(5);
            while process.try_wait().unwrap().is_none() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = process.kill();
            let _ = process.wait();
        }
        println!(
            "{seconds} s: {} commits, {} rollbacks, {} checkpoints, {} closes, {} opens by another reader",
            control.get(Word::Commits),
            control.get(Word::Rollbacks),
            control.get(Word::Checkpoints),
            control.get(Word::Closes),
            control.get(Word::Opens),
        );
        println!("{tally:#?}");
        assert!(tally.wrong.is_empty(), "{:#?}", tally.wrong);
        assert!(tally.whole > 0 && tally.comparisons > 0, "{tally:?}");
    }

    // Re-executed only by the cost measurement. Not a real test.
    #[test]
    #[ignore = "synthetic child process for the cost measurement: the provider"]
    fn cost_writer() {
        let (Some(dir), Some(kib)) = (
            shared_dir(),
            std::env::var("TTAM_TEST_COST_KIB")
                .ok()
                .and_then(|s| s.parse::<u64>().ok()),
        ) else {
            return;
        };
        let control = Control::at(&dir);
        let path = dir.join("db").join("x.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; PRAGMA synchronous=OFF;
             CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER, pad BLOB);
             INSERT INTO t VALUES (1, 0, NULL);",
        )
        .unwrap();
        // Commits of about 48 KiB each, until the log holds `kib`.
        while std::fs::metadata(sidecar(&path, "-wal")).unwrap().len() < kib * 1024 {
            conn.execute_batch(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<16)
                 INSERT INTO t (v, pad) SELECT 0, randomblob(3000) FROM n;",
            )
            .unwrap();
        }
        conn.execute_batch("PRAGMA synchronous=NORMAL;").unwrap();
        control.set(Word::Ready, 1);
        loop {
            if control.get(Word::Stop) == 1 {
                return;
            }
            let asked = control.get(Word::CommitAsked);
            if asked > control.get(Word::CommitDone) {
                conn.execute("UPDATE t SET v=v+1 WHERE id=1", []).unwrap();
                control.set(Word::CommitDone, asked);
            }
            std::thread::sleep(Duration::from_micros(100));
        }
    }

    #[test]
    #[ignore = "measures reads against a writer in another process: run it on the release build"]
    fn cost_of_a_read() {
        const RUNS: u64 = 25;
        let summary = |times: &mut Vec<Duration>| {
            times.sort();
            let ms = |d: Duration| d.as_secs_f64() * 1000.0;
            format!(
                "median {:.2} ms, from {:.2} to {:.2} ms",
                ms(times[times.len() / 2]),
                ms(times[0]),
                ms(times[times.len() - 1])
            )
        };
        for kib in [100, 1024, 12 * 1024, 50 * 1024] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("db")).unwrap();
            let path = dir.path().join("db").join("x.db");
            let control = Control::at(dir.path());
            let mut writer = child(
                "cost_writer",
                dir.path(),
                &[("TTAM_TEST_COST_KIB", kib.to_string())],
            );
            control.wait(Word::Ready, 1, &mut writer);
            let log = std::fs::metadata(sidecar(&path, "-wal")).unwrap().len();
            let mut answers = Vec::new();
            let mut time = || {
                let start = Instant::now();
                let answer = read(&path, Instant::now() + Duration::from_secs(10), value);
                let took = start.elapsed();
                answers.push(answer.map(|_| ()));
                took
            };
            time();
            let mut unchanged: Vec<_> = (0..RUNS).map(|_| time()).collect();
            let mut committed = Vec::new();
            for asked in 1..=RUNS {
                control.set(Word::CommitAsked, asked);
                control.wait(Word::CommitDone, asked, &mut writer);
                committed.push(time());
            }
            let bytes = Rc::new(Cell::new(0_u64));
            let counted = Rc::clone(&bytes);
            let _ = pausing(
                move |_, _, len| counted.set(counted.get() + len as u64),
                || read(&path, Instant::now() + Duration::from_secs(10), value),
            );
            let failed: Vec<_> = answers.iter().filter(|answer| answer.is_err()).collect();
            println!(
                "log {:.1} MiB, {:.1} MiB read per read, {} of {} not obtained {:?}:\n  unchanged: {}\n  after one commit: {}",
                log as f64 / 1_048_576.0,
                bytes.get() as f64 / 1_048_576.0,
                failed.len(),
                answers.len(),
                failed.first(),
                summary(&mut unchanged),
                summary(&mut committed),
            );
            control.set(Word::Stop, 1);
            let _ = writer.wait();
        }
    }

    #[test]
    #[ignore = "measures the platform's file times: prints its numbers"]
    fn file_times_at_each_commit_and_checkpoint() {
        use crate::account_usage::native_stamp;
        const ROUNDS: usize = 20;
        let gap = Duration::from_millis(50);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let writer = Writer::at(&path);
        writer.sql("PRAGMA wal_checkpoint(TRUNCATE);");
        let files = [path.clone(), sidecar(&path, "-wal")];
        let times = || {
            files
                .each_ref()
                .map(|file| native_stamp(file).map(|s| s.times()))
        };
        let mut v = 10;
        let mut commit = || {
            v += 1;
            writer.sql(&format!("UPDATE t SET v={v} WHERE id=1;"));
        };
        for (step, checkpoint) in [
            ("commit", None),
            ("PASSIVE", Some("PASSIVE")),
            ("FULL", Some("FULL")),
            ("RESTART", Some("RESTART")),
            ("TRUNCATE", Some("TRUNCATE")),
        ] {
            // By file, how often the write time and the change time moved.
            let mut moved = [[0; 2]; 2];
            for _ in 0..ROUNDS {
                if checkpoint.is_some() {
                    commit();
                }
                std::thread::sleep(gap);
                let before = times();
                match checkpoint {
                    Some(mode) => writer.sql(&format!("PRAGMA wal_checkpoint({mode});")),
                    None => commit(),
                }
                let after = times();
                for file in 0..2 {
                    let (then, now) = (before[file].unwrap(), after[file].unwrap());
                    moved[file][0] += usize::from(then.0 != now.0);
                    moved[file][1] += usize::from(then.1 != now.1);
                }
            }
            println!(
                "{step:>8}, {} ms apart: database written {}/{ROUNDS} changed {}/{ROUNDS}, -wal written {}/{ROUNDS} changed {}/{ROUNDS}",
                gap.as_millis(),
                moved[0][0],
                moved[0][1],
                moved[1][0],
                moved[1][1],
            );
        }
        // The step: commits without pause, the -wal's times after each.
        let mut written = Vec::new();
        let mut changed = Vec::new();
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(500) {
            commit();
            let (w, c) = native_stamp(&files[1]).unwrap().times();
            written.push(w.unwrap());
            changed.push(c.unwrap());
        }
        let steps = |mut values: Vec<i128>| {
            values.dedup();
            let mut gaps: Vec<_> = values.windows(2).map(|w| w[1] - w[0]).collect();
            gaps.sort();
            (
                values.len(),
                gaps.first().copied(),
                gaps.get(gaps.len() / 2).copied(),
            )
        };
        let nanos =
            |t: &SystemTime| t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos() as i128;
        // The change time is in 100 ns units on Windows, seconds and
        // nanoseconds elsewhere.
        let change_nanos = |(s, n): &(i64, i64)| {
            if cfg!(windows) {
                i128::from(*s) * 100
            } else {
                i128::from(*s) * 1_000_000_000 + i128::from(*n)
            }
        };
        println!(
            "{} commits without pause in 500 ms: write time (distinct values, smallest step ns, median step ns) {:?}, change time {:?}",
            written.len(),
            steps(written.iter().map(nanos).collect()),
            steps(changed.iter().map(change_nanos).collect()),
        );
    }
}
