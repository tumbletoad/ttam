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

mod files;
mod seen;
mod vfs;

use crate::files::Stamp;
use files::Identity;
use rusqlite::{Connection, OpenFlags};
use seen::{Part, Seen, digest};
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use vfs::{PREFIX, readings, registered};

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

/// The most the check reads in one call.
const SPAN: u64 = 1 << 20;

/// The log's header, which SQLite reads frames after.
const LOG_HEADER: u64 = 32;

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

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "the tests write the provider's databases"
)]
mod tests;
