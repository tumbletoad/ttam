//! What a read saw of the provider's files, so that its check can look at
//! the same again.

use super::files::{Identity, identity, open_attributes, open_existing, read_at};
use crate::files::{Stamp, handle_stamp};
use std::collections::HashMap;
use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// The most an attempt reads from the provider's files, its check included.
/// SQLite reads the log up to its last valid frame before the query's first
/// step, and the check reads it again.
pub(super) const MAX_BYTES: u64 = 64 << 20;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(super) enum Part {
    Database,
    Log,
    Journal,
}

impl Part {
    pub(super) fn suffix(self) -> &'static str {
        match self {
            Self::Database => "",
            Self::Log => "-wal",
            Self::Journal => "-journal",
        }
    }
}

/// What one attempt read, to be read again.
pub(super) struct Seen {
    pub(super) database: PathBuf,
    pub(super) deadline: Instant,
    pub(super) record: Mutex<Record>,
}

#[derive(Default)]
pub(super) struct Record {
    /// Which file each part was when it was opened, `None` when it was not
    /// there. A log that is not there reads as one without frames.
    pub(super) files: HashMap<Part, Option<Identity>>,
    /// A digest of what each range returned, by part, offset and length.
    pub(super) reads: HashMap<(Part, u64, usize), u64>,
    /// Each length SQLite was told.
    pub(super) lengths: HashMap<Part, u64>,
    /// A part, a range or a length that gave two answers, or a part the
    /// provider was deleting.
    pub(super) torn: bool,
    /// The database is not in WAL mode, or a rollback journal was beside it.
    pub(super) not_wal: bool,
    bytes: u64,
}

impl Seen {
    pub(super) fn path(&self, part: Part) -> PathBuf {
        let mut name = self.database.as_os_str().to_owned();
        name.push(part.suffix());
        PathBuf::from(name)
    }

    pub(super) fn record(&self) -> MutexGuard<'_, Record> {
        self.record.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads `buf.len()` bytes at `offset` of `file`, `None` for a part that
    /// does not exist, and records what came back. Past the end the buffer
    /// is zero and the count short.
    pub(super) fn read(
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
    pub(super) fn take(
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
        super::tests::before_read(part, offset, buf.len());
        #[cfg(not(test))]
        let _ = part;
        let count = match file {
            Some(file) => read_at(file, buf, offset)?,
            None => 0,
        };
        buf[count..].fill(0);
        Ok(count)
    }

    pub(super) fn length(&self, part: Part, length: u64) {
        let mut record = self.record();
        if *record.lengths.entry(part).or_insert(length) != length {
            record.torn = true;
        }
    }

    /// The part opened for reading, with the file it is, `None` when it does
    /// not exist.
    pub(super) fn locate(&self, part: Part) -> io::Result<Option<(File, Identity)>> {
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
    pub(super) fn open(&self, part: Part) -> io::Result<Option<File>> {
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
    pub(super) fn in_wal_mode(&self, header: &[u8]) -> io::Result<bool> {
        let wal = header[18] == 2 && header[19] == 2 && !self.journal_beside()?;
        if !wal {
            self.record().not_wal = true;
        }
        Ok(wal)
    }

    /// The stamp of the database and of the log, read through a handle
    /// opened as the read opens each, so that a link gives the file behind
    /// it; `None` for a part that is not there.
    pub(super) fn stamps(&self) -> io::Result<HashMap<Part, Option<Stamp>>> {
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

    pub(super) fn journal_beside(&self) -> io::Result<bool> {
        match std::fs::symlink_metadata(self.path(Part::Journal)) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

pub(super) fn digest(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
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
