use super::warn;
use crate::files::open_regular;
use crate::model::ProviderResult;
use serde::Deserialize;
use std::fs::{self, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) const CYCLE_BYTES: usize = 512 * 1024;
pub(super) const MAX_RECORD: usize = 64 * 1024;
pub(super) const MAX_ENTRIES: usize = 512;
pub(super) const MAX_FILES: usize = 128;

// Transcript history is sampled, never replayed before current observations.
// A child's original header is separate from its recent activity sample.
pub(super) const RECENT_BYTES: usize = 48 * 1024;
pub(super) const STREAM_READ_BYTES: usize = 64 * 1024;

pub(super) const STARTUP_BYTES: usize = 16 * 1024 * 1024;
#[cfg(not(test))]
const STARTUP_TIME: Duration = Duration::from_millis(100);
/// Tests exercise the deadline with explicit budgets. A loaded test machine
/// must not turn the wall-clock limit into random deferrals elsewhere.
#[cfg(test)]
const STARTUP_TIME: Duration = Duration::from_secs(30);

/// Parsed metadata kept for reuse while a file's length and mtime are
/// unchanged.
pub(super) const MAX_PARSED: usize = 4096;

/// Clock and timestamp-resolution slack for the mtime exclusion rule.
const MTIME_SLACK_MS: u64 = 2_000;

pub(super) const NOT_READ_BUDGET: &str = "not read: collection read budget exhausted this cycle";
pub(super) const NOT_READ_FILES: &str =
    "not read: metadata file allowance spent (128 shared per cycle)";

pub(super) type Stamp = (u64, std::time::SystemTime);

pub(super) struct Budget {
    pub(super) remaining: usize,
    pub(super) entries: usize,
    pub(super) files_left: usize,
}

impl Budget {
    /// A part with `bytes` of the remaining bytes; the entry and metadata
    /// counters pass through.
    pub(super) fn part(&self, bytes: usize) -> Budget {
        Budget {
            remaining: bytes.min(self.remaining),
            entries: self.entries,
            files_left: self.files_left,
        }
    }
    /// Takes back a part that was given `given` bytes.
    pub(super) fn settle(&mut self, given: usize, part: Budget) {
        self.remaining -= given.min(self.remaining) - part.remaining.min(given);
        self.entries = part.entries;
        self.files_left = part.files_left;
    }
}

/// Recovering context from older transcript records must not prevent
/// verification of another session's children, and the older records of
/// children not that of a session, which is read after them. Each allowance
/// covers all streams in the home for this pass.
#[derive(Default)]
pub(super) struct StartupBudget {
    pub(super) headers: Allowance,
    pub(super) history: Allowance,
    /// The older records of the children's transcripts.
    pub(super) children: Allowance,
}

pub(super) struct Allowance {
    pub(super) remaining: usize,
    pub(super) time: Duration,
}

impl Default for Allowance {
    fn default() -> Self {
        Self {
            remaining: STARTUP_BYTES,
            time: STARTUP_TIME,
        }
    }
}

impl Allowance {
    /// Charge only the time spent on this kind of read, including decoding.
    /// Two deadlines set at the start of the pass would expire together.
    pub(super) fn spend<T>(&mut self, work: impl FnOnce(&mut TimedRead) -> T) -> T {
        let start = Instant::now();
        let mut read = TimedRead {
            remaining: self.remaining,
            deadline: start + self.time,
        };
        let result = work(&mut read);
        self.time = self.time.saturating_sub(start.elapsed());
        self.remaining = read.remaining;
        result
    }
}

pub(super) struct TimedRead {
    pub(super) remaining: usize,
    pub(super) deadline: Instant,
}

impl TimedRead {
    pub(super) fn exhausted(&self) -> bool {
        self.remaining == 0 || Instant::now() >= self.deadline
    }
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            remaining: CYCLE_BYTES,
            entries: 0,
            files_left: MAX_FILES,
        }
    }
}

/// A directory's entries in name order, and whether that is all of them: not
/// when the directory is unreadable, an entry is unreadable or the entry
/// limit cut the listing short. A missing directory is complete and empty.
pub(super) fn listing(
    path: &Path,
    budget: &mut Budget,
    out: &mut ProviderResult,
) -> (Vec<PathBuf>, bool) {
    let iter = match fs::read_dir(path) {
        Ok(iter) => iter,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (vec![], true),
        Err(_) => {
            warn(out, "metadata directory is unreadable; coverage is partial");
            return (vec![], false);
        }
    };
    let mut paths = Vec::new();
    let (items, limited) = bounded(iter, MAX_ENTRIES.saturating_sub(budget.entries));
    budget.entries += items.len();
    let mut complete = !limited;
    if limited {
        warn(
            out,
            "directory entry limit reached; coverage may be partial",
        );
    }
    for item in items {
        match item {
            Ok(item) => match followed(item.file_type().map(|t| t.is_symlink())) {
                Some(true) => paths.push(item.path()),
                Some(false) => {}
                None => {
                    complete = false;
                    warn(out, "directory entry unreadable; coverage is partial");
                }
            },
            Err(_) => {
                complete = false;
                warn(out, "directory entry unreadable; coverage is partial");
            }
        }
    }
    paths.sort();
    (paths, complete)
}

/// Whether a listed entry is read, from whether it is a symlink: links are
/// skipped, so no directory link is traversed into an unrelated tree. `None`
/// when its type is unknown: the entry may be anything, so the listing is
/// not complete.
pub(super) fn followed(symlink: std::io::Result<bool>) -> Option<bool> {
    symlink.ok().map(|symlink| !symlink)
}

/// At most `limit` items, never advancing `iter` past the limit, so every
/// fetched directory entry is charged. `true` when the limit stopped it
/// (more entries may remain).
pub(super) fn bounded<I: Iterator>(mut iter: I, limit: usize) -> (Vec<I::Item>, bool) {
    let mut items = Vec::new();
    while items.len() < limit {
        match iter.next() {
            Some(item) => {
                // Each entry is a read that answered.
                crate::watch::progress();
                items.push(item);
            }
            None => return (items, false),
        }
    }
    (items, true)
}

/// Bounded metadata read. Err is a short reason for explain; the matching
/// coverage diagnostic is recorded once per cycle.
pub(super) fn read_metadata<T: for<'de> Deserialize<'de>>(
    path: &Path,
    budget: &mut Budget,
    out: &mut ProviderResult,
) -> Result<T, &'static str> {
    let bytes = metadata_bytes(path, budget, out)?;
    serde_json::from_slice(&bytes).map_err(|_| malformed_metadata(out))
}

pub(super) fn malformed_metadata(out: &mut ProviderResult) -> &'static str {
    warn(out, "metadata is incomplete or has an unknown schema");
    "invalid JSON or an unknown schema"
}

pub(super) fn metadata_bytes(
    path: &Path,
    budget: &mut Budget,
    out: &mut ProviderResult,
) -> Result<Vec<u8>, &'static str> {
    let fail = |out: &mut ProviderResult, diagnostic: &str, reason: &'static str| {
        warn(out, diagnostic);
        Err(reason)
    };
    if budget.files_left == 0 {
        return fail(
            out,
            "metadata file limit reached; coverage is partial",
            NOT_READ_FILES,
        );
    }
    let Ok(Some(mut file)) = open_regular(path) else {
        return fail(
            out,
            "metadata file unreadable",
            "unreadable or not a regular file",
        );
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return fail(out, "metadata file unreadable", "unreadable metadata");
    };
    if len > MAX_RECORD as u64 {
        return fail(
            out,
            "metadata is oversized or collection budget exhausted; metadata omitted",
            "larger than the 64 KiB metadata limit",
        );
    }
    if len as usize > budget.remaining {
        return fail(
            out,
            "metadata is oversized or collection budget exhausted; metadata omitted",
            NOT_READ_BUDGET,
        );
    }
    // Only a read counts toward the per-cycle file limit: a file refused for
    // its size or the byte budget costs an open and a status call, nothing
    // more. Read exactly the length seen before reading (at most 64 KiB,
    // within the budget), then check the length again: a file that changed
    // meanwhile is reported, never read past its first length.
    budget.files_left -= 1;
    let mut bytes = Vec::with_capacity(len as usize);
    let result = file.by_ref().take(len).read_to_end(&mut bytes);
    budget.remaining = budget.remaining.saturating_sub(bytes.len());
    let changed = file.metadata().map_or(true, |m| m.len() != len);
    if result.is_err() || bytes.len() as u64 != len || changed {
        return fail(
            out,
            "metadata changed during read or is unreadable",
            "changed during read or unreadable",
        );
    }
    Ok(bytes)
}

/// Unchanged terminal history (finished child metadata, terminal workflow
/// summaries) is not re-read every cycle. A rewrite changes length or mtime
/// and is read again; the cache never creates or keeps a live row.
pub(super) fn file_stamp(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let meta = fs::symlink_metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// Exclusion only: a file last written before the live parent process started
/// cannot describe a run that this process started or is still running. An
/// mtime never admits a row; a missing or unreadable mtime is not "before".
pub(super) fn written_before(stamp: Option<(u64, std::time::SystemTime)>, started_ms: u64) -> bool {
    stamp
        .and_then(|(_, modified)| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|m| u64::try_from(m.as_millis()).ok())
        .is_some_and(|m| m.saturating_add(MTIME_SLACK_MS) < started_ms)
}

/// `Some(true)` when the file does not exist, `Some(false)` when it does, and
/// `None` when its presence cannot be checked.
pub(super) fn absent(path: &Path) -> Option<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Some(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(true),
        Err(_) => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct FileIdentity(u64, u64);
pub(super) fn file_identity(meta: &Metadata) -> FileIdentity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileIdentity(meta.dev(), meta.ino())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        FileIdentity(meta.creation_time(), 0)
    }
}
