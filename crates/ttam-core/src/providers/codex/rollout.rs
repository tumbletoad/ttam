//! The rollout, the file Codex writes of a thread as it runs, and how much of
//! it TTAM reads.

use super::valid_session_id;
use crate::diagnostics::Diagnostics;
use crate::model::{ProcessKey, Usage, unix_ms};
use crate::output::Written;
use serde::Deserialize;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Instant;

const MAX_ROLLOUT_HEADER: usize = 64 * 1024;
const MAX_ROLLOUT_TAIL: usize = 256 * 1024;
const MAX_ROLLOUT_LINE: usize = 64 * 1024;
/// The first read of 25 sessions, or what a cycle finds new.
pub(super) const ROLLOUT_BYTE_BUDGET: usize = 8 * 1024 * 1024;
const BUDGET_SPENT: &str =
    "Some sessions can lack a context: this scan reached its limit for reading Codex rollouts.";

/// When a cumulative output count was recorded, and the count.
type Total = (u64, u64);

/// Adds up what a thread writes from the counts in its rollout, each as it is
/// read.
#[derive(Default)]
pub(super) struct OutputCounter {
    /// The newest count.
    last: Option<Total>,
    /// Counts between `last` and the next one were not read.
    gap: bool,
    /// What no pass told yet, and when it was written.
    tokens: u64,
    written: Written,
    /// The process whose row it counts for, and what that row wrote.
    row: Option<(ProcessKey, u64)>,
}

impl OutputCounter {
    fn read(&mut self, (at_ms, total): Total) {
        let (last_ms, last) = self.last.unwrap_or((at_ms, total));
        // An older record is a copy of what was counted before, and so is a
        // lower count of the same moment. The newest never goes back.
        if (at_ms, total) < (last_ms, last) {
            return;
        }
        self.last = Some((at_ms, total));
        let gap = std::mem::take(&mut self.gap);
        // One that decreased began again (compaction/fork/reset).
        let new = total.saturating_sub(last);
        self.tokens = self.tokens.saturating_add(new);
        self.written
            .add_between(if gap { last_ms } else { at_ms }, at_ms, new);
    }

    /// Count what is new for the row of `owner`. The first time that is
    /// nothing. When it was written is told once the rollout is `whole`.
    fn tell(&mut self, owner: ProcessKey, whole: bool) -> Option<Written> {
        let new = std::mem::take(&mut self.tokens);
        let before = self.since_start(owner);
        if before.is_none() {
            self.written = Written::default();
        }
        self.row = Some((owner, before.map_or(0, |told| told.saturating_add(new))));
        whole.then(|| std::mem::take(&mut self.written))
    }

    /// What the row of `owner` wrote since it was first counted. The row of
    /// another process ends here, also while this one has no count.
    pub(super) fn since_start(&mut self, owner: ProcessKey) -> Option<u64> {
        self.row.take_if(|row| row.0 != owner);
        self.row.map(|row| row.1)
    }
}

// Selective serde types intentionally have no prompt, message, tool argument,
// preview or response fields. Unknown record types/payload fields are discarded.
#[derive(Deserialize)]
struct RolloutRecord {
    timestamp: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    payload: RolloutPayload,
}

/// Rollout identity only, parsed apart from the rest of the record so drift
/// in an unrelated field cannot drop it. `id` names the thread. Since Codex
/// 0.150 the payload also carries `session_id`, the root session, which for a
/// subagent thread is its parent; it identifies the thread only when `id` is
/// absent. These stay separate fields: a serde alias rejects a payload
/// carrying both as a duplicate field, which hid every 0.150+ rollout
/// (observed 2026-11-14).
#[derive(Deserialize)]
struct IdentityRecord {
    #[serde(rename = "type")]
    kind: String,
    payload: IdentityPayload,
}

#[derive(Deserialize)]
struct IdentityPayload {
    id: Option<String>,
    session_id: Option<String>,
}

impl IdentityPayload {
    fn thread(self) -> Option<String> {
        self.id.or(self.session_id)
    }
}

// No flatten/untagged payload or serde_json::Value: unknown content is skipped
// directly by serde rather than buffered as a generic JSON object.
#[derive(Deserialize)]
struct RolloutPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    info: Option<TokenInfo>,
}

#[derive(Deserialize)]
struct TokenInfo {
    total_token_usage: Option<Tokens>,
    last_token_usage: Option<Tokens>,
    model_context_window: Option<u64>,
}
#[derive(Deserialize)]
struct Tokens {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    cache_write_input_tokens: Option<u64>,
    total_tokens: Option<u64>,
}

impl Tokens {
    fn valid(&self) -> bool {
        if let Some(input) = self.input_tokens {
            let cached = self.cached_input_tokens.unwrap_or(0);
            let written = self.cache_write_input_tokens.unwrap_or(0);
            if cached
                .checked_add(written)
                .is_none_or(|cache| cache > input)
            {
                return false;
            }
            if let (Some(output), Some(total)) = (self.output_tokens, self.total_tokens)
                && input.checked_add(output).is_none_or(|sum| sum > total)
            {
                return false;
            }
        }
        true
    }
}

/// What was read of a rollout shows: its newest timestamped token reading and
/// whether a turn started or ended there. Lifecycle, model and tool state come
/// from the indexed databases, never the rollout.
#[derive(Default, Clone)]
pub(super) struct RolloutReading {
    pub(super) usage: Usage,
    /// A turn started or ended in what was read: the thread had a prompt.
    pub(super) turn: bool,
}

impl RolloutReading {
    /// Take a token reading, and give its output count if that has a date.
    fn observe_tokens(&mut self, info: Option<TokenInfo>, at: Option<u64>) -> Option<Total> {
        // A capacity belongs to this exact latest-call measurement. Never reuse
        // capacity or context from a different token_count, including null info.
        self.usage.context_tokens = None;
        self.usage.context_capacity = None;
        self.usage.context_capacity_source = None;
        self.usage.context_source = None;
        self.usage.context_observed_at_ms = None;
        let info = info?;
        if let Some(last) = info.last_token_usage.filter(Tokens::valid)
            && at.is_some()
            && last.total_tokens.is_some()
        {
            self.usage.context_tokens = last.total_tokens;
            self.usage.context_capacity = info.model_context_window.filter(|v| *v > 0);
            self.usage.context_capacity_source = self
                .usage
                .context_capacity
                .map(|_| "Codex token_count.info.model_context_window (same reading)".into());
            self.usage.context_source =
                Some("Codex token_count.info.last_token_usage.total_tokens (latest call)".into());
            self.usage.context_observed_at_ms = at;
        }
        let tokens = info.total_token_usage.filter(Tokens::valid)?;
        self.usage.input_tokens = tokens.input_tokens;
        self.usage.output_tokens = tokens.output_tokens;
        self.usage.cache_read_tokens = tokens.cached_input_tokens;
        self.usage.cache_write_tokens = tokens.cache_write_input_tokens;
        self.usage.stored_total_tokens = tokens.total_tokens;
        self.usage.observed_at_ms = at;
        self.usage.source =
            Some("Codex token_count cumulative snapshot (historical; best effort)".into());
        at.zip(tokens.output_tokens)
    }
}

/// What TTAM knows of the rollout of one live session.
#[derive(Default)]
pub(super) struct Rollout {
    cache: Option<RolloutCache>,
    pub(super) output: OutputCounter,
}

impl Rollout {
    /// See [`OutputCounter::tell`].
    pub(super) fn tell(&mut self, owner: ProcessKey) -> Option<Written> {
        let whole = self.cache.as_ref().is_some_and(RolloutCache::whole);
        self.output.tell(owner, whole)
    }
}

/// A verified rollout and what was read of it. The first read takes the
/// identity header and a bounded tail, every later one only the records written
/// since, so that the shared byte budget reaches every busy session. A changed
/// path or file, or a file that got shorter, starts over.
struct RolloutCache {
    path: PathBuf,
    file: Option<u128>,
    /// The file's length when a pass last looked at it.
    length: u64,
    /// Its length when a pass last read it to the end.
    read: u64,
    /// Where the next read begins: after the last record that was whole.
    next: u64,
    /// The record at `next` began before it.
    part: bool,
    reading: RolloutReading,
}

/// A token that changes when the rollout path names a different file.
fn file_identity(metadata: &fs::Metadata) -> Option<u128> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((u128::from(metadata.dev()) << 64) | u128::from(metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        metadata
            .created()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_nanos())
    }
}

/// Reads (or reuses) the bounded rollout reading for one session. The error
/// is a short reason for notes; coverage diagnostics are recorded here.
pub(super) fn read_rollout(
    rollout: &mut Rollout,
    path: &Path,
    id: &str,
    budget: &mut usize,
    deadline: Instant,
    diagnostics: &mut Diagnostics,
) -> Result<RolloutReading, &'static str> {
    // The reads of the rollout before this one answered.
    crate::watch::progress();
    let Rollout { cache, output } = rollout;
    let result = (|| -> std::io::Result<Result<RolloutReading, &'static str>> {
        // Reject devices, pipes and directories before opening a path supplied
        // by ownership discovery. Only regular metadata files are eligible.
        if !fs::metadata(path)?.is_file() {
            return Ok(Err("TTAM found no file to read at the path of its rollout"));
        }
        let mut file = File::open(path)?;
        // Handle metadata: a path query can report a stale size on Windows
        // while the writer keeps the file open.
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Ok(Err("TTAM found no file to read at the path of its rollout"));
        }
        let length = metadata.len();
        let identity = file_identity(&metadata);
        // One that grew by more than a cycle may read starts over at its tail.
        cache.take_if(|known| {
            let grown = known.length..=known.next + ROLLOUT_BYTE_BUDGET as u64;
            known.path != path || known.file != identity || !grown.contains(&length)
        });
        let tail = length.saturating_sub(MAX_ROLLOUT_TAIL as u64);
        if let Some(known) = cache {
            known.length = length;
        }
        let new = match cache {
            Some(known) if known.read == length => 0,
            Some(known) => length - known.next,
            None => length.min(MAX_ROLLOUT_HEADER as u64) + length - tail,
        };
        if new > *budget as u64 || (new > 0 && Instant::now() >= deadline) {
            diagnostics.warn("rollout-budget", BUDGET_SPENT);
            return Ok(Err(
                "this scan reached its limit for reading Codex rollouts",
            ));
        }
        let known = match cache {
            Some(known) => known,
            None => {
                if let Err(reason) = read_header(&mut file, id, budget, diagnostics)? {
                    return Ok(Err(reason));
                }
                output.gap = true;
                cache.insert(RolloutCache {
                    path: path.to_owned(),
                    file: identity,
                    length,
                    read: 0,
                    next: tail,
                    part: tail > 0,
                    reading: RolloutReading::default(),
                })
            }
        };
        if new > 0 && !known.read_on(&mut file, output, budget, deadline, diagnostics)? {
            // What was not read yet can hold the newest reading.
            return Ok(Err("the time ran out while its rollout was read"));
        }
        Ok(Ok(known.reading.clone()))
    })();
    match result {
        Ok(read) => read,
        Err(_) => {
            *cache = None;
            diagnostics.warn(
                "rollout-read",
                "The rollout of a Codex session could not be read.",
            );
            Err("the rollout could not be read")
        }
    }
}

/// Verifies the rollout's session identity from its bounded header.
fn read_header(
    file: &mut File,
    id: &str,
    budget: &mut usize,
    diagnostics: &mut Diagnostics,
) -> std::io::Result<Result<(), &'static str>> {
    let mut header = Vec::new();
    file.by_ref()
        .take(MAX_ROLLOUT_HEADER as u64)
        .read_to_end(&mut header)?;
    *budget = budget.saturating_sub(header.len());
    let identity = header
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty() && line.len() <= MAX_ROLLOUT_LINE)
        .find_map(|line| {
            serde_json::from_slice::<IdentityRecord>(line)
                .ok()
                .filter(|record| record.kind == "session_meta")
                .map(|record| record.payload)
        });
    let session = identity
        .and_then(IdentityPayload::thread)
        .filter(|session| valid_session_id(session));
    let Some(session) = session else {
        diagnostics.warn(
            "rollout-identity",
            "TTAM did not use a Codex rollout: it could not read from its start which session it is of.",
        );
        return Ok(Err(
            "TTAM could not read from the start of its rollout which session that is of",
        ));
    };
    if session != id {
        diagnostics.warn(
            "rollout-mismatch",
            "TTAM did not use a Codex rollout: it names another session than the one it was recorded for.",
        );
        return Ok(Err("the rollout recorded for it names another session"));
    }
    Ok(Ok(()))
}

impl RolloutCache {
    /// It ended with a whole record.
    fn whole(&self) -> bool {
        self.next == self.length && !self.part
    }

    /// Folds the token readings and turn events up to the file's length into
    /// the reading, and counts the output. Cumulative counters replace prior
    /// snapshots, including duplicate/forked historical records. False where
    /// the time ended before the newest record: the next cycle goes on from
    /// there.
    fn read_on(
        &mut self,
        file: &mut File,
        output: &mut OutputCounter,
        budget: &mut usize,
        deadline: Instant,
        diagnostics: &mut Diagnostics,
    ) -> std::io::Result<bool> {
        file.seek(SeekFrom::Start(self.next))?;
        let mut new = Vec::new();
        // Stop at the measured length; later appends belong to the next cycle.
        file.take(self.length - self.next).read_to_end(&mut new)?;
        *budget = budget.saturating_sub(new.len());
        let reading = &mut self.reading;
        for line in new.split_inclusive(|byte| *byte == b'\n') {
            if Instant::now() >= deadline {
                diagnostics.warn("rollout-budget", BUDGET_SPENT);
                return Ok(false);
            }
            // The last record can still be written. Of one that is too long
            // already, only the end matters.
            let Some(record) = line.strip_suffix(b"\n") else {
                if line.len() > MAX_ROLLOUT_LINE {
                    self.next += line.len() as u64;
                    self.part = true;
                }
                break;
            };
            self.next += line.len() as u64;
            // Rollouts interleave large content records; only token readings and
            // turn events are needed, so others are not parsed at all.
            if std::mem::take(&mut self.part)
                || record.len() > MAX_ROLLOUT_LINE
                || (!mentions_token_count(record) && !mentions_turn(record))
            {
                continue;
            }
            let Ok(record) = serde_json::from_slice::<RolloutRecord>(record) else {
                diagnostics.info(
                    "rollout-malformed",
                    "TTAM skipped records of a Codex rollout that it could not read.",
                );
                continue;
            };
            if record.kind != "event_msg" {
                continue;
            }
            let kind = record.payload.kind.as_deref();
            if kind.is_some_and(turn_event) {
                reading.turn = true;
            }
            // The turn-start guard is applied when the reading is used, so a
            // cached reading is checked against the current turn.
            let at = record.timestamp.as_deref().and_then(unix_ms);
            if kind == Some("token_count")
                && at.is_some()
                && let Some(total) = reading.observe_tokens(record.payload.info, at)
            {
                output.read(total);
            }
        }
        self.read = self.length;
        Ok(true)
    }
}

fn mentions_token_count(line: &[u8]) -> bool {
    const NEEDLE: &[u8] = b"\"token_count\"";
    line.windows(NEEDLE.len()).any(|window| window == NEEDLE)
}

/// The `event_msg` kinds that a turn of the thread writes as it starts or
/// ends.
const TURN_EVENTS: [&str; 5] = [
    "task_started",
    "turn_started",
    "task_complete",
    "turn_complete",
    "turn_aborted",
];

fn turn_event(kind: &str) -> bool {
    TURN_EVENTS.contains(&kind)
}

fn mentions_turn(line: &[u8]) -> bool {
    TURN_EVENTS.iter().any(|kind| {
        line.windows(kind.len() + 2).any(|window| {
            window[0] == b'"'
                && window[window.len() - 1] == b'"'
                && &window[1..window.len() - 1] == kind.as_bytes()
        })
    })
}

#[cfg(test)]
mod tests;
