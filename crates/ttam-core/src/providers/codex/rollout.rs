//! The rollout, the file Codex writes of a thread as it runs. Its bounded tail
//! has the token counts and shows whether a turn ran.

use super::{Diagnostics, parse_timestamp};
use crate::model::Usage;
use crate::output::Written;
use serde::Deserialize;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

const MAX_ROLLOUT_HEADER: usize = 64 * 1024;
const MAX_ROLLOUT_TAIL: usize = 256 * 1024;
const MAX_ROLLOUT_LINE: usize = 64 * 1024;
pub(super) const ROLLOUT_BYTE_BUDGET: usize = 2 * 1024 * 1024;

/// When a cumulative output count was recorded, and the count.
type Total = (u64, u64);

#[derive(Default)]
pub(super) struct OutputCounter {
    /// The newest count.
    pub(super) last: Option<Total>,
    pub(super) observed: u64,
    /// What of `observed` no pass told yet.
    pub(super) written: Written,
}

impl OutputCounter {
    /// Count what is new in the `totals` of the rollout's tail. The first
    /// time that is nothing.
    pub(super) fn observe(&mut self, totals: &[Total]) {
        let counts = self.last.is_some();
        let known = totals.iter().position(|total| Some(*total) == self.last);
        // Where the tail begins after the last count, nobody read some of
        // those between the two.
        let mut unread = known.is_none();
        for &(at_ms, total) in &totals[known.map_or(0, |known| known + 1)..] {
            let (last_ms, last) = self.last.unwrap_or((at_ms, total));
            // An older record is a copy of what was counted before, and so is
            // a lower count of the same moment. The newest never goes back.
            if (at_ms, total) < (last_ms, last) {
                continue;
            }
            self.last = Some((at_ms, total));
            if counts {
                // One that decreased began again (compaction/fork/reset).
                let new = total.saturating_sub(last);
                self.observed = self.observed.saturating_add(new);
                let from_ms = if unread { last_ms } else { at_ms };
                self.written.add_between(from_ms, at_ms, new);
            }
            unread = false;
        }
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

/// What a rollout's bounded tail shows: its newest timestamped token reading
/// and whether a turn started or ended there. Lifecycle, model and tool state
/// come from the indexed databases, never the rollout.
#[derive(Default, Clone)]
pub(super) struct RolloutReading {
    pub(super) usage: Usage,
    /// Every output count of the tail that has a date, in its order.
    pub(super) totals: Vec<Total>,
    /// The tail ends with a whole record.
    pub(super) whole: bool,
    /// A turn started or ended in what was read: the thread had a prompt.
    pub(super) turn: bool,
}

impl RolloutReading {
    fn observe_tokens(&mut self, info: Option<TokenInfo>, at: Option<u64>) {
        // A capacity belongs to this exact latest-call measurement. Never reuse
        // capacity or context from a different token_count, including null info.
        self.usage.context_tokens = None;
        self.usage.context_capacity = None;
        self.usage.context_capacity_source = None;
        self.usage.context_source = None;
        self.usage.context_observed_at_ms = None;
        let Some(info) = info else {
            return;
        };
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
        if let Some(tokens) = info.total_token_usage.filter(Tokens::valid) {
            self.usage.input_tokens = tokens.input_tokens;
            self.usage.output_tokens = tokens.output_tokens;
            self.usage.cache_read_tokens = tokens.cached_input_tokens;
            self.usage.cache_write_tokens = tokens.cache_write_input_tokens;
            self.usage.stored_total_tokens = tokens.total_tokens;
            self.usage.observed_at_ms = at;
            self.totals.extend(at.zip(tokens.output_tokens));
            self.usage.source =
                Some("Codex token_count cumulative snapshot (historical; best effort)".into());
        }
    }
}

/// One live session's verified rollout and its last bounded read. The identity
/// header is read once per file. A later cycle re-reads the bounded tail only
/// when the file's length or modification time changed, so an idle session costs
/// no rollout bytes and the shared byte budget reaches more sessions. A changed
/// path or file, or a shrunken file, starts over with the header.
pub(super) struct RolloutCache {
    path: PathBuf,
    file: Option<u128>,
    length: u64,
    modified: Option<SystemTime>,
    /// The fold over the tail read at `length`.
    pub(super) reading: RolloutReading,
    /// False when the time budget ended the fold early or the byte budget
    /// shortened the tail: never reused.
    complete: bool,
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
    cache: &mut HashMap<String, RolloutCache>,
    path: &Path,
    id: &str,
    budget: &mut usize,
    deadline: Instant,
    diagnostics: &mut Diagnostics,
) -> Result<RolloutReading, &'static str> {
    // The reads of the rollout before this one answered.
    crate::watch::progress();
    let result = (|| -> std::io::Result<Result<RolloutReading, &'static str>> {
        // Reject devices, pipes and directories before opening a path supplied
        // by ownership discovery. Only regular metadata files are eligible.
        if !fs::metadata(path)?.is_file() {
            return Ok(Err("the rollout path is not a regular file"));
        }
        let mut file = File::open(path)?;
        // Handle metadata: a path query can report a stale size on Windows
        // while the writer keeps the file open.
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Ok(Err("the rollout path is not a regular file"));
        }
        let length = metadata.len();
        let modified = metadata.modified().ok();
        let identity = file_identity(&metadata);
        if cache
            .get(id)
            .is_some_and(|c| c.path != path || c.file != identity || length < c.length)
        {
            cache.remove(id);
        }
        if let Some(cached) = cache.get(id)
            && cached.complete
            && cached.length == length
            && cached.modified == modified
        {
            return Ok(Ok(cached.reading.clone()));
        }
        if *budget < MAX_ROLLOUT_HEADER || Instant::now() >= deadline {
            diagnostics.warn(
                "rollout-budget",
                "Codex rollout telemetry byte/time budget reached; coverage is incomplete.",
            );
            return Ok(Err(
                "the rollout byte/time budget for this cycle was reached",
            ));
        }
        if !cache.contains_key(id)
            && let Err(reason) = read_header(&mut file, id, budget, diagnostics)?
        {
            return Ok(Err(reason));
        }
        // A tail the byte budget shortened can miss a reading that a full tail
        // holds, so it is not reused once more budget is available.
        let full_window =
            MAX_ROLLOUT_TAIL.min(*budget) as u64 >= length.min(MAX_ROLLOUT_TAIL as u64);
        let (reading, reached_end) = read_tail(&mut file, length, budget, deadline, diagnostics)?;
        cache.insert(
            id.to_owned(),
            RolloutCache {
                path: path.to_owned(),
                file: identity,
                length,
                modified,
                reading: reading.clone(),
                complete: reached_end && full_window,
            },
        );
        if !reached_end {
            // A partial fold can miss the newest reading; it is never current.
            return Ok(Err("the time budget ended the rollout read early"));
        }
        Ok(Ok(reading))
    })();
    match result {
        Ok(read) => read,
        Err(_) => {
            cache.remove(id);
            diagnostics.warn(
                "rollout-read",
                "A Codex rollout could not be read; its telemetry remains unknown.",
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
    let Some(identity) = identity else {
        diagnostics.warn(
            "rollout-identity",
            "A Codex rollout has no readable bounded session identity; it was ignored.",
        );
        return Ok(Err(
            "the rollout has no readable session identity in its bounded header",
        ));
    };
    if identity.thread().as_deref() != Some(id) {
        diagnostics.warn(
            "rollout-mismatch",
            "A Codex rollout identity differs from its verified owner; it was ignored.",
        );
        return Ok(Err("the rollout identity differs from the verified owner"));
    }
    Ok(Ok(()))
}

/// Folds the token readings and turn events of the bounded tail ending at
/// `length`. Cumulative counters replace prior snapshots, including
/// duplicate/forked historical records.
fn read_tail(
    file: &mut File,
    length: u64,
    budget: &mut usize,
    deadline: Instant,
    diagnostics: &mut Diagnostics,
) -> std::io::Result<(RolloutReading, bool)> {
    let mut reading = RolloutReading::default();
    let tail_size = MAX_ROLLOUT_TAIL.min(*budget);
    let start = length.saturating_sub(tail_size as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    // Stop at the measured length; later appends belong to the next cycle.
    file.take(length - start).read_to_end(&mut tail)?;
    *budget = budget.saturating_sub(tail.len());
    reading.whole = tail.last().is_none_or(|byte| *byte == b'\n');
    let skip = usize::from(start > 0);
    let mut complete = true;
    for line in tail.split(|b| *b == b'\n').skip(skip) {
        if Instant::now() >= deadline {
            diagnostics.warn(
                "rollout-budget",
                "Codex rollout telemetry byte/time budget reached; coverage is incomplete.",
            );
            complete = false;
            break;
        }
        // Rollouts interleave large content records; only token readings and
        // turn events are needed, so others are not parsed at all.
        if line.is_empty() || (!mentions_token_count(line) && !mentions_turn(line)) {
            continue;
        }
        if line.len() > MAX_ROLLOUT_LINE {
            diagnostics.info(
                "rollout-line",
                "Oversized Codex rollout records were skipped.",
            );
            continue;
        }
        let Ok(record) = serde_json::from_slice::<RolloutRecord>(line) else {
            diagnostics.info(
                "rollout-malformed",
                "Unrecognized or incomplete Codex rollout records were skipped.",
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
        let at = record.timestamp.as_deref().and_then(parse_timestamp);
        if kind == Some("token_count") && at.is_some() {
            reading.observe_tokens(record.payload.info, at);
        }
    }
    if start > 0 {
        diagnostics.info(
            "rollout-tail",
            "Codex rollout telemetry uses a bounded historical tail; earlier telemetry can be unavailable.",
        );
    }
    Ok((reading, complete))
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
