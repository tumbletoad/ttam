#[cfg(test)]
mod tests;

use super::read::{
    Allowance, Budget, FileIdentity, MAX_FILES, MAX_PARSED, MAX_RECORD, RECENT_BYTES,
    STARTUP_BYTES, STREAM_READ_BYTES, StartupBudget, TimedRead, file_identity,
};
use super::{CONTEXT_ASSISTANT, ClaudeCollector, RowOutput, Scalar, warn};
use crate::files::open_regular;
use crate::model::{Agent, Home, ProviderResult, TurnFailure, Usage};
use crate::output::Written;
use serde::Deserialize;
use serde::de::{IgnoredAny, SeqAccess, Visitor};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Instant;

const MAX_MESSAGES: usize = 4096;
const MAX_JOURNAL_KEYS: usize = 1024;

/// The longest line that a stream keeps to decode. A call that writes a file
/// carries all of it. Workflow journal `result` lines carry each member's
/// structured result (observed up to 88 KiB on 2026-11-14), and a journal
/// supports a claim only when every line was decoded.
pub(super) const MAX_LINE: usize = 1024 * 1024;
/// A journal must be read to its end before it supports any claim, so it may
/// read more per cycle than a transcript's recent sample.
const JOURNAL_READ_BYTES: usize = 256 * 1024;

const HEADER_RECORDS: usize = 64;
// Bounded backwards search for what a recent sample does not tell, on startup
// or after a burst.
const BOOTSTRAP_SEARCH_BYTES: u64 = 4 * 1024 * 1024;
const BOOTSTRAP_CHUNK: usize = 64 * 1024;

/// A child transcript's original-header result. A new stream checks these
/// observations against the open file just as a retained stream would.
pub(super) struct HeaderMemo {
    file: FileIdentity,
    len: u64,
    modified: Option<std::time::SystemTime>,
    outcome: HeaderOutcome,
    pub(super) seen: u64,
}

enum HeaderOutcome {
    Found {
        at: u64,
        session: Option<String>,
        agent: Option<String>,
        parent: Option<String>,
        tail: ConsumedTail,
    },
    /// Can never yield identity until the file is replaced.
    Never,
    /// Short or partly written at this length: probed again once it grows.
    ShortAt(u64),
}

pub(super) struct Observation {
    parent: Option<String>,
    output: Option<RowOutput>,
}

/// During a read gap the stream alone can vouch for the output baseline.
/// A rewrite, replacement or eviction discards it.
struct ChildOutput {
    id: String,
    saved: Option<RowOutput>,
}

impl ClaudeCollector {
    /// Reads `path` within `budget` with its kept stream. When all 128 kept
    /// streams were used this cycle, the file is read with a stream that is
    /// not kept: from its recent end, like a stream read the first time.
    pub(super) fn scan(
        &mut self,
        path: &Path,
        kind: StreamKind,
        generation: u64,
        budget: &mut Budget,
        out: &mut ProviderResult,
    ) -> StreamData {
        if !self.streams.contains_key(path) && self.streams.len() >= MAX_FILES {
            // Make room from a stream this cycle has not used yet, so streams
            // that earlier cycles keep alive cannot lock new paths out.
            // A root transcript may also take a child's slot that was used
            // this cycle (its data is already returned): at most 32 roots
            // share the 128 slots, so a root row always keeps its stream.
            let root_log = matches!(kind, StreamKind::RootTranscript);
            // Only a journal evicts a journal: a journal supports a claim
            // only once read to its end, while a transcript is sampled again.
            let journal = matches!(kind, StreamKind::Journal);
            let victim = self
                .streams
                .iter()
                .filter(|(_, s)| match s.kind {
                    // No stream evicts a root transcript: at most 32 roots,
                    // so at least 96 slots always hold other streams.
                    StreamKind::RootTranscript => false,
                    StreamKind::Journal if !journal && !root_log => false,
                    _ => root_log || s.generation != generation,
                })
                .min_by(|a, b| {
                    (a.1.generation == generation, a.1.generation, a.0).cmp(&(
                        b.1.generation == generation,
                        b.1.generation,
                        b.0,
                    ))
                })
                .map(|(p, _)| p.clone());
            match victim {
                Some(victim) => {
                    self.streams.remove(&victim);
                }
                None => warn(
                    out,
                    "stream limit reached this cycle; further transcripts are read from their recent end",
                ),
            }
        }
        let mut unkept = None;
        let stream = if self.streams.len() < MAX_FILES || self.streams.contains_key(path) {
            self.streams
                .entry(path.to_owned())
                .or_insert_with(|| Stream::new(kind))
        } else {
            unkept.insert(Stream::new(kind))
        };
        stream.generation = generation;
        if stream.told.is_some_and(|told| told != generation) {
            stream.told = None;
            stream.output_written = Written::default();
        }
        // A retained stream owns its result. Take the backup out before
        // every scan so a reset or failed recheck cannot resurrect it.
        if matches!(kind, StreamKind::Transcript)
            && let Some(memo) = self.headers.remove(path)
            && stream.identity.is_none()
        {
            stream.restore_header(memo);
        }
        let allowance = budget.remaining.min(kind.limit());
        let mut stream_budget = budget.part(allowance);
        stream.update_scoped(path, &mut stream_budget, &mut self.startup, out);
        budget.remaining -= allowance - stream_budget.remaining;
        if matches!(kind, StreamKind::Transcript)
            && self.headers.len() < MAX_PARSED
            && let Some(memo) = stream.header(generation)
        {
            self.headers.insert(path.to_owned(), memo);
        }
        let mut data = stream.data();
        if data.output_written.is_some() {
            stream.told = Some(generation);
        }
        // A stream that is not kept begins anew each time, so it tells nothing.
        if unkept.is_some() {
            data.output_written = None;
        }
        data
    }

    /// Carry counts between consecutive appearances of a row. Across a
    /// gap, only the matching stream has a baseline. Save it when the
    /// row is admitted, before an interruption can replace the stream.
    pub(super) fn observe_rows(
        &mut self,
        home: &Home,
        unresolved: Vec<String>,
        out: &mut ProviderResult,
    ) {
        let mut previous = self.rows.remove(&home.path).unwrap_or_default();
        hold_interrupted_children(&previous, unresolved, out);
        for stream in self.streams.values() {
            if stream.generation == self.generation
                && let Some(child) = &stream.child_output
                && let Some(row) = previous.get_mut(&child.id)
                && row.output.is_none()
            {
                row.output = child.saved;
            }
        }
        let mut rows = HashMap::new();
        for agent in &mut out.agents {
            let before = previous.get(&agent.id).and_then(|row| row.output);
            let output = match agent.usage.output_since_start {
                Some(total) => {
                    let (row, since) = RowOutput::observe(before, total);
                    agent.usage.output_since_start = Some(since);
                    Some(row)
                }
                None => before,
            };
            if output.is_some() {
                rows.insert(
                    agent.id.clone(),
                    Observation {
                        output,
                        parent: agent.parent_id.clone(),
                    },
                );
            }
        }
        for stream in self.streams.values_mut() {
            if stream.generation == self.generation
                && let Some(child) = &mut stream.child_output
                && !out.unread_rows.contains(&child.id)
            {
                child.saved = rows.get(&child.id).and_then(|row| row.output);
            }
        }
        for id in &out.unread_rows {
            if let Some((id, mut row)) = previous.remove_entry(id) {
                row.output = None;
                rows.insert(id, row);
            }
        }
        self.rows.insert(home.path.clone(), rows);
    }

    pub(super) fn bind_child_output(&mut self, path: &Path, agent: &Agent) {
        if let Some(stream) = self.streams.get_mut(path)
            && stream
                .child_output
                .as_ref()
                .is_none_or(|row| row.id != agent.id)
        {
            stream.child_output = Some(ChildOutput {
                id: agent.id.clone(),
                saved: None,
            });
        }
    }

    /// For scheduling only. The reader checks the file and cursor again.
    /// On later passes a cached cursor can tell us what it didn't finish
    /// without another metadata lookup on every file.
    pub(super) fn backlog(&self, path: &Path) -> u64 {
        // A journal can first open a transcript on any pass. Without a
        // cursor, don't mistake a file we haven't read for an empty one.
        let Some(stream) = self.streams.get(path) else {
            return fs::symlink_metadata(path).map_or(0, |m| m.len());
        };
        stream
            .previous_len
            .saturating_sub(stream.offset)
            .saturating_add(stream.tail.bytes.len() as u64)
    }
}

/// Follow only links admitted before the read gap. A child must still
/// have an open lifecycle this pass. Its own read or a parent's read
/// must be pending, with a chain leading back to the same live writer.
fn hold_interrupted_children(
    previous: &HashMap<String, Observation>,
    unresolved: Vec<String>,
    out: &mut ProviderResult,
) {
    if out.unread_rows.is_empty() {
        return;
    }
    let live: HashSet<_> = out
        .agents
        .iter()
        .filter(|a| a.shared_with.is_none())
        .map(|a| a.id.as_str())
        .collect();
    let mut pending = Vec::new();
    let mut children: HashMap<&str, Vec<String>> = HashMap::new();
    let interrupted = std::mem::take(&mut out.unread_rows);
    for id in interrupted.iter().chain(&unresolved) {
        let Some(parent) = previous.get(id).and_then(|row| row.parent.as_deref()) else {
            continue;
        };
        if live.contains(parent) {
            if interrupted.contains(id) {
                pending.push(id.clone());
            }
        } else {
            children.entry(parent).or_default().push(id.clone());
        }
    }
    while let Some(id) = pending.pop() {
        if let Some(descendants) = children.remove(id.as_str()) {
            pending.extend(descendants);
        }
        out.unread_rows.insert(id);
    }
}

struct HeaderReader<'a> {
    file: &'a mut File,
    budget: &'a mut TimedRead,
    bytes: usize,
    deferred: bool,
}
impl Read for HeaderReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.budget.exhausted() {
            self.deferred = true;
            return Err(std::io::Error::other(
                "bounded Claude identity probe deferred",
            ));
        }
        let take = buffer.len().min(self.budget.remaining);
        let bytes = self.file.read(&mut buffer[..take])?;
        self.budget.remaining -= bytes;
        self.bytes += bytes;
        Ok(bytes)
    }
}

#[derive(Clone, Copy)]
pub(super) enum StreamKind {
    RootTranscript,
    Transcript,
    Journal,
}

impl StreamKind {
    pub(super) fn limit(self) -> usize {
        match self {
            Self::Journal => JOURNAL_READ_BYTES,
            _ => STREAM_READ_BYTES,
        }
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum ReadPlan {
    Forward(usize),
    Recent(usize),
}

impl ReadPlan {
    /// Scheduling and the actual read must choose the same window. A
    /// transcript longer than one record can cost *less* than a short one.
    /// Keep a record and its newline in order even when only part of it
    /// fits this pass. Journals never enter this choice.
    pub(super) fn transcript(backlog: u64, available: usize) -> Self {
        if backlog <= available.max(MAX_RECORD + 1) as u64 {
            Self::Forward(backlog.min(available as u64) as usize)
        } else {
            Self::Recent(available.min(RECENT_BYTES))
        }
    }

    pub(super) fn bytes(self) -> usize {
        match self {
            Self::Forward(n) | Self::Recent(n) => n,
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct StreamData {
    /// A later pass may be able to check the original identity.
    pub(super) interrupted: bool,
    pub(super) usage: Usage,
    /// What is new in `usage.output_since_start`, if the stream was read to
    /// its end.
    pub(super) output_written: Option<Written>,
    pub(super) model: Option<String>,
    /// A reply of the model to this session was read, or the error that came
    /// instead of one: the session had a turn, also where its model is no
    /// longer current.
    pub(super) replied: bool,
    pub(super) effort: Option<String>,
    pub(super) last_tool: Option<String>,
    /// The newest message of the session itself that was read is this error,
    /// which ended its turn.
    pub(super) failure: Option<Failure>,
    model_at: Option<u64>,
    pub(super) first_at: Option<u64>,
    pub(super) last_at: Option<u64>,
    pub(super) session: Option<String>,
    pub(super) agent_id: Option<String>,
    pub(super) parent_agent_id: Option<String>,
    pub(super) open: HashMap<(String, String), StartEvent>,
    /// Read to its end, where a whole record ends.
    pub(super) complete: bool,
    /// The latest read did not reach its end.
    pub(super) behind: bool,
    pub(super) invalid: bool,
    pub(super) history_omitted: bool,
}
#[derive(Clone)]
pub(super) struct StartEvent {
    pub(super) label: Option<String>,
    pub(super) at: Option<u64>,
}

/// Eviction loses the parser's position but must not lose the check for
/// an in-place rewrite. Keep the end of the checked bytes with the bytes.
#[derive(Clone, Default)]
pub(super) struct ConsumedTail {
    end: u64,
    bytes: Vec<u8>,
}

impl ConsumedTail {
    pub(super) const KEEP: usize = 128;

    fn can_check(&self, len: u64, remaining: usize) -> bool {
        self.bytes.len() == len.min(Self::KEEP as u64) as usize && self.bytes.len() <= remaining
    }

    fn matches(&self, file: &mut File) -> std::io::Result<bool> {
        let mut check = [0; Self::KEEP];
        let sample = &mut check[..self.bytes.len()];
        file.seek(SeekFrom::Start(self.end - sample.len() as u64))?;
        file.read_exact(sample)?;
        Ok(sample == self.bytes)
    }

    fn extend(&mut self, start: u64, chunk: &[u8]) {
        if self.end != start || chunk.len() >= Self::KEEP {
            self.bytes.clear();
        }
        self.end = start + chunk.len() as u64;
        self.bytes
            .extend_from_slice(&chunk[chunk.len().saturating_sub(Self::KEEP)..]);
        if self.bytes.len() > Self::KEEP {
            self.bytes.drain(..self.bytes.len() - Self::KEEP);
        }
    }
}

pub(super) struct Stream {
    kind: StreamKind,
    pub(super) generation: u64,
    identity: Option<FileIdentity>,
    offset: u64,
    modified: Option<std::time::SystemTime>,
    previous_len: u64,
    partial: Vec<u8>,
    skipping: bool,
    tail: ConsumedTail,
    state: StreamData,
    /// The newest calls by ID, and the sum of those before them.
    messages: HashMap<String, MessageUsage>,
    forgotten: Counts,
    /// When the newest call or compaction so far was, or the newest record of
    /// the first reading. A call with a new ID that is no newer is a copy: a
    /// compaction writes calls again after its boundary, with their old times
    /// and perhaps other IDs.
    newest_at: Option<u64>,
    baseline_end: Option<u64>,
    output_since_start: u64,
    /// What of it was counted since the pass that last told it.
    output_written: Written,
    /// The pass that told `output_written`, to every row that shows this
    /// stream.
    told: Option<u64>,
    /// Withhold identity and activity until the original header and
    /// consumed bytes both agree with this stream's last observation.
    recheck: bool,
    child_output: Option<ChildOutput>,
    message_order: u64,
    identity_unknown_len: Option<u64>,
    /// The original header can never yield identity: 64 complete records
    /// without it, or more than the whole header allowance. Appends do not
    /// change that, so the file is not probed again until it is replaced.
    identity_unknown: bool,
    tool: LatestTool,
    /// `tool` before the pending skip: still the latest if its search has
    /// examined everything the skip passed over, and found no call.
    tool_before_skip: LatestTool,
    /// When the newest compaction or tool call so far was. A compaction writes
    /// older calls again, so an older one than this is no new call.
    tool_floor: Option<u64>,
    /// A message of a turn, or a record that can be one, came since the latest
    /// skip.
    sampled_turn: bool,
    /// Newest compaction boundary in the observed range.
    compaction: Option<Reading>,
    /// Newest usage or boundary found before a skipped history range.
    bootstrap: Option<Reading>,
    /// Pending bootstrap search: the offset where history was skipped.
    bootstrap_from: Option<u64>,
    /// First unverified line. Another burst before the retry must not
    /// strand the first skipped interval outside the search.
    skip_covers: u64,
    /// The order of readings the pending search finds: after every reading
    /// taken before the skip, before every reading in the recent sample.
    search_order: u64,
    /// File order of the record that supplied the current model.
    model_order: u64,
    /// The newest readings taken before a skip whose skipped history may
    /// hold newer ones. While a marked reading is still the newest, that
    /// value is unknown.
    marks: Marks,
    /// `marks` before the pending skip: restored once its search has
    /// examined everything the skip passed over.
    marks_before_skip: Marks,
    /// Skipping the record cut by the last history skip: its start, or a
    /// later offset in it until the search has found that.
    cut: Option<u64>,
}

/// Where a reading stands: its timestamp, then its file order. The newest
/// reading, the largest key, is the current one.
type Key = (u64, u64);

fn reading_key(at: Option<u64>, order: u64) -> Key {
    (at.unwrap_or(0), order)
}

/// The newest context and model readings taken before a skip.
#[derive(Clone, Copy, Default)]
struct Marks {
    context: Option<Key>,
    model: Option<Key>,
}

/// The latest tool, as far as the calls that were read tell it.
#[derive(Clone, Default)]
enum LatestTool {
    /// No call was read.
    #[default]
    None,
    /// A later call than any that is known can have been missed.
    Missed,
    Called(String, u64),
}

impl LatestTool {
    /// Of the call of `name`, if that is not a copy of one from before
    /// `floor`. Without a name or a time it only tells that there was one.
    fn called(name: String, at: Option<u64>, floor: Option<u64>) -> Option<Self> {
        match at {
            Some(_) if at < floor => None,
            Some(at) if !name.is_empty() => Some(Self::Called(name, at)),
            _ => Some(Self::Missed),
        }
    }
}

/// The newest readings that a bootstrap search has found so far: of two with
/// the same time the first, since it reads backwards. Nothing of it counts
/// until the search completes.
#[derive(Default)]
struct Staged {
    last_at: Option<u64>,
    context: Option<Reading>,
    model: Option<StagedModel>,
    /// First that of the sample.
    tool: LatestTool,
    /// When the newest compaction or tool call that it found was.
    tool_floor: Option<u64>,
    /// Of the newest message of a turn, where that is an error.
    failure: Option<Failure>,
    /// Why a record that can be such a message, or the latest call, was not
    /// read.
    lost: Option<&'static str>,
}

/// What a bootstrap search still looks for.
struct Need {
    context: bool,
    model: bool,
    turn: bool,
    /// Does not keep the search going.
    tool: bool,
}

impl Need {
    fn any(&self) -> bool {
        self.context || self.model || self.turn
    }
}

struct StagedModel {
    model: String,
    effort: Option<String>,
    at: Option<u64>,
}

/// One context-occupancy observation. Ordered by timestamp, then file order.
#[derive(Clone)]
struct Reading {
    tokens: u64,
    at: Option<u64>,
    order: u64,
    source: &'static str,
}

const RECORD_OVERSIZED: &str = "oversized stream record skipped; coverage is partial";
const RECORD_INVALID: &str = "transcript record schema/JSON is invalid";
const TOOL_MISSING: &str = "The latest tool of a session can be missing.";

const CONTEXT_COMPACTION: &str =
    "compact boundary postTokens (Claude Code's post-compaction count)";
const CONTEXT_BOOTSTRAP_ASSISTANT: &str = "newest assistant call before the recent sample (bounded bootstrap search): input + cache read + cache creation + output";
const CONTEXT_BOOTSTRAP_COMPACTION: &str =
    "compact boundary postTokens before the recent sample (bounded bootstrap search)";

impl Stream {
    fn new(kind: StreamKind) -> Self {
        Self {
            kind,
            generation: 0,
            identity: None,
            offset: 0,
            modified: None,
            previous_len: 0,
            partial: vec![],
            skipping: false,
            tail: ConsumedTail::default(),
            state: StreamData::default(),
            messages: HashMap::new(),
            forgotten: Counts::default(),
            newest_at: None,
            baseline_end: None,
            output_since_start: 0,
            output_written: Written::default(),
            told: None,
            recheck: false,
            child_output: None,
            message_order: 0,
            identity_unknown_len: None,
            identity_unknown: false,
            tool: LatestTool::None,
            tool_before_skip: LatestTool::None,
            tool_floor: None,
            sampled_turn: false,
            compaction: None,
            bootstrap: None,
            bootstrap_from: None,
            skip_covers: 0,
            search_order: 0,
            model_order: 0,
            marks: Marks::default(),
            marks_before_skip: Marks::default(),
            cut: None,
        }
    }
    /// This child transcript's header result; a deferred probe has none.
    fn header(&self, generation: u64) -> Option<HeaderMemo> {
        if self.recheck {
            return None;
        }
        let outcome = if let Some(at) = self.state.first_at {
            HeaderOutcome::Found {
                at,
                session: self.state.session.clone(),
                agent: self.state.agent_id.clone(),
                parent: self.state.parent_agent_id.clone(),
                tail: self.tail.clone(),
            }
        } else if self.identity_unknown {
            HeaderOutcome::Never
        } else {
            HeaderOutcome::ShortAt(self.identity_unknown_len?)
        };
        Some(HeaderMemo {
            file: self.identity?,
            len: self.previous_len,
            modified: self.modified,
            outcome,
            seen: generation,
        })
    }
    fn restore_header(&mut self, memo: HeaderMemo) {
        self.identity = Some(memo.file);
        self.previous_len = memo.len;
        self.modified = memo.modified;
        match memo.outcome {
            HeaderOutcome::Found {
                at,
                session,
                agent,
                parent,
                tail,
            } => {
                self.tail = tail;
                self.state.first_at = Some(at);
                self.state.session = session;
                self.state.agent_id = agent;
                self.state.parent_agent_id = parent;
            }
            HeaderOutcome::Never => self.identity_unknown = true,
            HeaderOutcome::ShortAt(len) => self.identity_unknown_len = Some(len),
        }
    }

    fn read_failed(&mut self) {
        // An interrupted rewrite can leave the file identity unchanged
        // and the new length larger. Recheck before admitting a child.
        if self.state.first_at.is_some() {
            self.recheck = true;
            return;
        }
        if matches!(self.kind, StreamKind::Transcript) && !self.identity_unknown {
            self.reset();
        }
        self.state.invalid = true;
    }

    fn reset(&mut self) {
        self.recheck = false;
        self.child_output = None;
        self.offset = 0;
        self.partial.clear();
        self.skipping = false;
        self.tail = ConsumedTail::default();
        self.state = StreamData::default();
        self.messages.clear();
        self.forgotten = Counts::default();
        self.newest_at = None;
        self.baseline_end = None;
        self.message_order = 0;
        self.identity_unknown_len = None;
        self.identity_unknown = false;
        self.tool = LatestTool::None;
        self.tool_before_skip = LatestTool::None;
        self.tool_floor = None;
        self.sampled_turn = false;
        self.compaction = None;
        self.bootstrap = None;
        self.bootstrap_from = None;
        self.skip_covers = 0;
        self.search_order = 0;
        self.model_order = 0;
        self.marks = Marks::default();
        self.marks_before_skip = Marks::default();
        self.cut = None;
    }
    /// History from `covers` (a line start: records before it were complete)
    /// to `start` was skipped. The newest context and model readings so far
    /// are marked, root and child alike: a newer one may hide in the
    /// skipped history. While a marked
    /// reading is still the newest, that value is unknown. A newer reading
    /// from the recent sample or from the completed search behind the skip
    /// counts as usual; the marks are lifted once that search has examined
    /// every record from `covers`. Marks of an earlier skip whose search has
    /// not done so stay.
    fn skip_history(&mut self, covers: u64, start: u64) {
        if self.bootstrap_from.is_none() {
            self.marks_before_skip = self.marks;
            self.tool_before_skip = std::mem::take(&mut self.tool);
            self.skip_covers = covers;
        }
        let context = self.newest_context().map(|r| reading_key(r.at, r.order));
        self.marks.context = self.marks.context.max(context);
        self.marks.model = self.marks.model.max(self.model_key());
        // Readings the search finds lie between those taken before the skip
        // and those in the recent sample.
        self.message_order = self.message_order.saturating_add(1);
        self.search_order = self.message_order;
        self.bootstrap_from = Some(start);
        self.tool = LatestTool::None;
        self.sampled_turn = false;
        self.state.failure = None;
    }

    /// A record that is not read can be the session's next message, and its
    /// latest call if it `can_call`.
    fn record_lost(&mut self, can_call: bool, why: &str, out: &mut ProviderResult) {
        self.state.invalid = true;
        if can_call {
            self.tool = LatestTool::Missed;
        }
        self.state.failure = None;
        self.sampled_turn = true;
        warn(out, why);
    }

    /// A replay can fill the entire sample with older calls. Only a
    /// boundary in the sample itself makes an earlier boundary irrelevant.
    fn sampled_boundary(&self) -> bool {
        self.compaction
            .as_ref()
            .is_some_and(|reading| reading.order > self.search_order)
    }

    fn model_key(&self) -> Option<Key> {
        self.state
            .model
            .as_ref()
            .map(|_| reading_key(self.state.model_at, self.model_order))
    }

    /// The model is known and newer than every marked model reading.
    fn model_current(&self) -> bool {
        self.model_key()
            .is_some_and(|key| self.marks.model.is_none_or(|mark| key > mark))
    }

    /// Takes a model reading if it is newer than the current one. The effort
    /// comes from the same record as its model, never from an older one.
    fn offer_model(&mut self, model: String, effort: Option<String>, at: Option<u64>, order: u64) {
        self.state.replied = true;
        if self
            .model_key()
            .is_some_and(|current| reading_key(at, order) <= current)
        {
            return;
        }
        self.state.model = Some(model);
        self.state.effort = effort;
        self.state.model_at = at;
        self.model_order = order;
    }

    /// Keeps the newer of the held reading and one found behind the sample.
    fn offer_context(&mut self, reading: Reading) {
        self.newest_at = self.newest_at.max(reading.at);
        let newer = self.bootstrap.as_ref().is_none_or(|held| {
            reading_key(reading.at, reading.order) > reading_key(held.at, held.order)
        });
        if newer {
            self.bootstrap = Some(reading);
        }
    }

    /// The newest context reading: the latest deduplicated call, a
    /// compaction boundary, or a reading found behind the sample.
    fn newest_context(&self) -> Option<Reading> {
        let latest = self
            .messages
            .values()
            .max_by_key(|m| reading_key(m.at, m.order))
            .and_then(|m| {
                m.counts.total().map(|tokens| Reading {
                    tokens,
                    at: m.at,
                    order: m.order,
                    source: CONTEXT_ASSISTANT,
                })
            });
        [latest, self.compaction.clone(), self.bootstrap.clone()]
            .into_iter()
            .flatten()
            .max_by_key(|r| reading_key(r.at, r.order))
    }

    /// The newest context reading, unless it is no newer than a marked one:
    /// then context is unknown.
    fn current_context(&self) -> Option<Reading> {
        self.newest_context().filter(|r| {
            self.marks
                .context
                .is_none_or(|mark| reading_key(r.at, r.order) > mark)
        })
    }
    /// A short activity share need not cost the child its identity. Charge
    /// the cursor check to the header allowance in that case, and let the
    /// activity reader continue from this position on a later pass.
    fn check_cursor(
        &mut self,
        file: &mut File,
        budget: &mut Budget,
        headers: &mut Allowance,
        out: &mut ProviderResult,
    ) -> bool {
        let needed = self.tail.bytes.len();
        if needed == 0 {
            return true;
        }
        let checked = if budget.remaining >= needed {
            budget.remaining -= needed;
            self.tail.matches(file)
        } else if self.recheck {
            let Some(result) = headers.spend(|read| {
                if read.exhausted() || read.remaining < needed {
                    return None;
                }
                read.remaining -= needed;
                Some(self.tail.matches(file))
            }) else {
                warn(
                    out,
                    "child transcript check deferred by the identity budget",
                );
                return false;
            };
            result
        } else {
            return false;
        };
        match checked {
            Ok(true) => {}
            Err(_) if matches!(self.kind, StreamKind::Transcript) => {
                self.read_failed();
                warn(out, "child transcript check failed; coverage is partial");
                return false;
            }
            _ => {
                self.reset();
                warn(out, "stream consumed bytes changed; parser restarted");
            }
        }
        true
    }

    #[cfg(test)]
    fn update(&mut self, path: &Path, budget: &mut Budget, out: &mut ProviderResult) {
        self.update_scoped(path, budget, &mut StartupBudget::default(), out);
    }
    fn update_scoped(
        &mut self,
        path: &Path,
        budget: &mut Budget,
        startup: &mut StartupBudget,
        out: &mut ProviderResult,
    ) {
        self.state.complete = false;
        self.state.behind = true;
        let Ok(Some(mut file)) = open_regular(path) else {
            self.read_failed();
            warn(out, "stream unreadable; coverage is partial");
            return;
        };
        let Ok(meta) = file.metadata() else {
            self.read_failed();
            return;
        };
        let identity = file_identity(&meta);
        let modified = meta.modified().ok();
        let replaced = self.identity.as_ref().is_some_and(|i| *i != identity)
            || meta.len() < self.offset
            || (matches!(self.kind, StreamKind::Transcript) && meta.len() < self.previous_len)
            || (meta.len() == self.previous_len
                && self.modified.is_some()
                && self.modified != modified);
        if replaced {
            self.reset();
            warn(out, "stream shrank or was replaced; parser restarted");
        } else if self.state.first_at.is_some()
            && !self.tail.can_check(self.previous_len, budget.remaining)
        {
            // A tiny share may have sampled just the opening brace. Verify
            // the original record without advancing the activity baseline.
            self.recheck = true;
        }
        self.identity = Some(identity);
        self.modified = modified;
        let unfinished_child = matches!(self.kind, StreamKind::Transcript)
            && (self.offset < self.previous_len || !self.partial.is_empty());
        self.previous_len = meta.len();
        let defer_activity = self.tail.bytes.len() > budget.remaining;
        if !self.check_cursor(&mut file, budget, &mut startup.headers, out) {
            return;
        }
        if matches!(self.kind, StreamKind::Transcript)
            && (self.state.first_at.is_none() || self.recheck)
        {
            startup
                .headers
                .spend(|budget| self.probe_identity(&mut file, meta.len(), budget, out));
            if self.recheck {
                return;
            }
        }
        // The entire first observed file is baseline, even when a partial
        // record or bounded read postpones decoding it until another poll.
        let baseline_end = *self.baseline_end.get_or_insert_with(|| {
            // The calls it holds count nothing. Where a reader had this file
            // before, some of them can be new.
            self.output_written.skip();
            meta.len()
        });
        // Until it is known whose transcript this is, none of its records can
        // be told from one of another.
        if matches!(self.kind, StreamKind::Transcript) && self.state.first_at.is_none() {
            return;
        }
        if defer_activity {
            if self.offset < meta.len() {
                warn(out, "child transcript activity deferred by the read budget");
            }
            return;
        }
        let len = meta.len();
        if !matches!(self.kind, StreamKind::Journal) {
            let share = budget.remaining;
            let opening = matches!(self.kind, StreamKind::Transcript) && self.offset < baseline_end;
            // Keep the first sample tied to the original length. Even the
            // first nonzero share can arrive after another write.
            if opening && share > 0 {
                self.jump_recent(&mut file, baseline_end, share.max(RECENT_BYTES), out);
            }
            let burst = matches!(
                ReadPlan::transcript(len.saturating_sub(self.offset), share),
                ReadPlan::Recent(_)
            );
            // Resume in order before skipping. A new tool can immediately
            // precede a large result. With no burst, only the part of the
            // opening sample beyond the child's share needs extra bytes.
            let through = if burst
                && (self.offset >= baseline_end || (opening && len > baseline_end && share > 0))
            {
                len
            } else if opening && share > 0 && self.state.history_omitted {
                baseline_end.saturating_sub(share as u64)
            } else {
                self.offset
            };
            if self.offset < through {
                startup.history.spend(|read| {
                    let until = Some(read.deadline);
                    self.read_lines(&mut file, through, &mut read.remaining, until, out);
                });
            }
            // Do not skip over a call while resuming a short read, even
            // if a large result followed it. If the backlog exceeds
            // even the largest line, prefer recent activity.
            if !unfinished_child || len.saturating_sub(self.offset) > MAX_LINE as u64 {
                self.jump_recent(&mut file, len, share, out);
            }
        }
        self.read_lines(&mut file, len, &mut budget.remaining, None, out);
        // The first reading reads only the end of a long file, so a copy can
        // be of a call that it did not read. All its records are older.
        if self.offset <= baseline_end {
            self.newest_at = self.newest_at.max(self.state.last_at);
        }
        self.state.behind = self.offset < meta.len();
        self.state.complete = !self.state.behind && self.partial.is_empty() && !self.skipping;
        if self.state.behind {
            warn(
                out,
                "Sessions can lack what they did last: this scan did not read all that they wrote.",
            );
        }
        if self.offset == meta.len()
            && let Some(from) = self.bootstrap_from
            && startup
                .history
                .spend(|budget| self.bootstrap_search(&mut file, from, budget, out))
        {
            self.bootstrap_from = None;
        }
    }

    /// Takes in what follows the last byte read, up to `len`, as far as
    /// `remaining` bytes and the time go.
    fn read_lines(
        &mut self,
        file: &mut File,
        len: u64,
        remaining: &mut usize,
        until: Option<Instant>,
        out: &mut ProviderResult,
    ) {
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            self.read_failed();
            return;
        }
        let mut buffer = [0_u8; 8192];
        let spent =
            |remaining| remaining == 0 || until.is_some_and(|until| Instant::now() >= until);
        while !spent(*remaining) && self.offset < len {
            let take = buffer
                .len()
                .min(*remaining)
                .min((len - self.offset) as usize);
            let n = match file.read(&mut buffer[..take]) {
                Ok(0) | Err(_) => {
                    self.read_failed();
                    warn(out, "stream read failed");
                    break;
                }
                Ok(n) => n,
            };
            *remaining -= n;
            let chunk_start = self.offset;
            self.offset += n as u64;
            for (index, &byte) in buffer[..n].iter().enumerate() {
                if byte == b'\n' {
                    let newline = chunk_start + index as u64;
                    let record_start = newline - self.partial.len() as u64;
                    if let Some(cut) = self.cut.take() {
                        // The cut fell inside this record. Let the backwards
                        // search read it whole instead of losing it. One that
                        // was done before the record had an end is due again.
                        self.skip_history(cut, newline + 1);
                    } else if !self.skipping && !self.partial.is_empty() {
                        let line = std::mem::take(&mut self.partial);
                        let is_new = self.baseline_end.is_some_and(|end| record_start >= end);
                        self.record(&line, is_new, out);
                    }
                    // A single buffer can finish the initial sample and
                    // then contain a copy of an earlier call. Carry the
                    // latest date across before reading the next record.
                    if self
                        .baseline_end
                        .is_some_and(|end| record_start < end && newline + 1 >= end)
                    {
                        self.newest_at = self.newest_at.max(self.state.last_at);
                    }
                    self.partial.clear();
                    self.skipping = false;
                } else if !self.skipping {
                    if self.partial.len() < MAX_LINE {
                        self.partial.push(byte);
                    } else {
                        self.skipping = true;
                        let line = std::mem::take(&mut self.partial);
                        self.record_lost(calls_tool(&line), RECORD_OVERSIZED, out);
                    }
                }
            }
            self.tail.extend(chunk_start, &buffer[..n]);
        }
    }

    /// Whether a record in a child's transcript does not name the child's
    /// session and the child itself. Such a one says nothing about it.
    fn of_another(&self, record: &TranscriptRecord) -> bool {
        matches!(self.kind, StreamKind::Transcript)
            && (record.session_id != self.state.session || record.agent_id != self.state.agent_id)
    }

    /// Bounded backwards search from `before` for what the sample does not
    /// tell. The error that ended the latest turn is of the last message. The
    /// current context and the model are each the newest reading by timestamp,
    /// then file order: preserved history re-appended after a compaction keeps
    /// its old timestamps, so the physically last call is not necessarily
    /// current. The search for context ends at the first compaction boundary,
    /// because everything before a boundary is older than it; the search for a
    /// model ends at one newer than the marked model. In a child's transcript
    /// it also finds when the child was last at work: the newest time of the
    /// first dated record it meets and of the calls and compactions behind
    /// that. It reads no further for the latest tool, which stays unknown where
    /// none of what it read is known to have it. What it finds counts only once
    /// it completes. An interrupted or deferred search retries from the start
    /// on the next cycle.
    fn bootstrap_search(
        &mut self,
        file: &mut (impl Read + Seek),
        before: u64,
        budget: &mut TimedRead,
        out: &mut ProviderResult,
    ) -> bool {
        let has_context = self.current_context().is_some();
        let mut need = Need {
            context: !(has_context && self.sampled_boundary()),
            model: !self.model_current(),
            turn: !self.sampled_turn && matches!(self.kind, StreamKind::RootTranscript),
            tool: false,
        };
        let mut floor = before.saturating_sub(BOOTSTRAP_SEARCH_BYTES);
        // A sample with the context and the model only needs a check for a
        // boundary behind it. A tool that it lacks is taken along on the way.
        // Share the history deadline, but reserve the decoder's byte budget
        // for samples missing a reading. Otherwise four ordinary long logs
        // can leave every later session without context in a one-shot.
        let boundary_only = !need.model && has_context;
        let mut check;
        let budget = if boundary_only {
            // Include the newline before the first skipped record.
            floor = floor.max(self.skip_covers.saturating_sub(1));
            check = TimedRead {
                remaining: BOOTSTRAP_SEARCH_BYTES as usize,
                deadline: budget.deadline,
            };
            &mut check
        } else {
            budget
        };
        // A child's newest record can stand in what the sample left out. A
        // complete sample has it.
        let dates = !boundary_only && matches!(self.kind, StreamKind::Transcript);
        let mut staged = Staged {
            tool: self.tool.clone(),
            ..Staged::default()
        };
        // The start of the oldest line examined: every record from here to
        // `before` has been examined, but for one with no end yet.
        let mut examined = before;
        let mut unfinished = self.cut.is_some();
        // The file from `floor` to `before`, filled from its end: `read` on
        // is read, and the line before the last one examined ends at `end`.
        let mut window = vec![0_u8; (before - floor) as usize];
        let (mut read, mut end) = (window.len(), window.len());
        while read > 0 && need.any() {
            if budget.exhausted() {
                warn(
                    out,
                    "bootstrap context search deferred by the history budget. Context, model, latest tool or a failed turn may remain unknown",
                );
                // What it found is dropped: an unfinished search exports
                // nothing.
                return false;
            }
            let take = read.min(BOOTSTRAP_CHUNK).min(budget.remaining);
            let start = read - take;
            // A short read can consume most of a chunk before read_exact
            // reports an error without saying how many bytes it read.
            budget.remaining -= take;
            if file.seek(SeekFrom::Start(floor + start as u64)).is_err()
                || file.read_exact(&mut window[start..read]).is_err()
            {
                warn(out, "bootstrap context search interrupted by a read error");
                return false;
            }
            let mut unsearched = start..read;
            read = start;
            while need.any() {
                let newline = window[unsearched.clone()].iter().rposition(|b| *b == b'\n');
                let line = match newline {
                    Some(n) => {
                        unsearched.end = start + n;
                        start + n + 1..end
                    }
                    // The first line of the file has none before it.
                    None if floor == 0 && start == 0 && end > 0 => 0..end,
                    None => break,
                };
                end = line.start.saturating_sub(1);
                examined = floor + line.start as u64;
                if std::mem::take(&mut unfinished) {
                    self.cut = Some(examined);
                    continue;
                }
                if line.is_empty() {
                    continue;
                }
                let line = &window[line];
                let text = String::from_utf8_lossy(line);
                // `tool_before_skip` has it of the records before the skip.
                need.tool = matches!(staged.tool, LatestTool::None) && examined >= self.skip_covers;
                let tool = need.tool && can_call_tool(line);
                let call = !boundary_only && (tool || text.contains("\"assistant\""));
                let date = dates && staged.last_at.is_none();
                if !(need.turn || call || tool || date || text.contains("compact_boundary")) {
                    continue;
                }
                let why = if line.len() > MAX_LINE {
                    RECORD_OVERSIZED
                } else if let Ok(record) = serde_json::from_slice(line) {
                    if !self.of_another(&record) {
                        self.bootstrap_record(record, &mut staged, &mut need);
                    }
                    continue;
                } else {
                    RECORD_INVALID
                };
                if tool {
                    staged.tool = LatestTool::Missed;
                }
                // It can be the last message, or the latest call.
                if std::mem::take(&mut need.turn) || call && staged.model.is_none() {
                    staged.lost = Some(why);
                }
            }
        }
        self.state.last_at = self.state.last_at.max(staged.last_at);
        if let Some(reading) = staged.context {
            self.offer_context(reading);
        }
        if let Some(found) = staged.model {
            self.offer_model(found.model, found.effort, found.at, self.search_order);
        }
        self.tool = match staged.tool {
            LatestTool::None if examined > self.skip_covers => LatestTool::Missed,
            LatestTool::None => std::mem::take(&mut self.tool_before_skip),
            found => found,
        };
        self.tool_floor = self.tool_floor.max(staged.tool_floor);
        if matches!(self.tool, LatestTool::Missed) {
            warn(out, TOOL_MISSING);
        }
        if !self.sampled_turn {
            self.state.replied |= staged.failure.is_some();
            self.state.failure = staged.failure;
        }
        if let Some(why) = staged.lost {
            self.state.invalid = true;
            warn(out, why);
        }
        // Nothing newer can hide in skipped history once every record of it
        // has been examined: the marks set at the skip are lifted. Otherwise
        // they stay, and a marked reading that is still the newest stays
        // unknown.
        if examined <= self.skip_covers {
            self.marks = self.marks_before_skip;
        }
        if !has_context && self.current_context().is_none() {
            warn(
                out,
                "no current reading within the bounded 4 MiB bootstrap search. Context unknown until the next call",
            );
        }
        true
    }

    /// Only a compaction boundary ends the need for context: the search goes
    /// on past calls, which may be re-appended history. A model newer than
    /// the marked one ends that for the model.
    fn bootstrap_record(&self, record: TranscriptRecord, staged: &mut Staged, need: &mut Need) {
        let offer = |best: &mut Option<Reading>, reading: Reading| {
            if best.as_ref().is_none_or(|old| reading.at > old.at) {
                *best = Some(reading);
            }
        };
        let at = record.timestamp.as_ref().and_then(Scalar::timestamp);
        if matches!(self.kind, StreamKind::Transcript) {
            staged.last_at = staged.last_at.max(at);
        }
        if need.turn && record.of_a_turn() {
            need.turn = false;
            staged.last_at = staged.last_at.max(at);
            staged.failure = record.failure().map(|kind| Failure { kind, at });
        }
        if record.unrelated(self.kind) {
            return;
        }
        if let Some(post) = record.compaction_tokens() {
            if need.context {
                offer(
                    &mut staged.context,
                    Reading {
                        tokens: post,
                        at,
                        order: self.search_order,
                        source: CONTEXT_BOOTSTRAP_COMPACTION,
                    },
                );
                need.context = false;
                staged.tool_floor = staged.tool_floor.max(at);
                if matches!(staged.tool, LatestTool::Called(_, called) if Some(called) < at) {
                    staged.tool = LatestTool::Missed;
                }
            }
            return;
        }
        if record.kind != "assistant" {
            return;
        }
        let Some(message) = record.message else {
            return;
        };
        if need.tool
            && let Some(tool) = message.content.last_tool
        {
            // One from before the last compaction can be an older one's copy.
            if !need.context {
                staged.tool = LatestTool::Missed;
            } else if let Some(tool) = LatestTool::called(tool, at, self.tool_floor) {
                staged.tool = tool;
                staged.tool_floor = staged.tool_floor.max(at);
            }
        }
        if let Some(model) = message.model {
            if staged.model.as_ref().is_none_or(|old| at > old.at) {
                staged.model = Some(StagedModel {
                    model,
                    effort: message.effort.or(record.effort),
                    at,
                });
            }
            if self
                .marks
                .model
                .is_none_or(|mark| reading_key(at, self.search_order) > mark)
            {
                need.model = false;
            }
        }
        if need.context
            && let Some(tokens) = message.usage.as_ref().and_then(Counts::total)
        {
            offer(
                &mut staged.context,
                Reading {
                    tokens,
                    at,
                    order: self.search_order,
                    source: CONTEXT_BOOTSTRAP_ASSISTANT,
                },
            );
        }
    }
    fn probe_identity(
        &mut self,
        file: &mut File,
        len: u64,
        budget: &mut TimedRead,
        out: &mut ProviderResult,
    ) {
        const DEFERRED: &str = "child original-header probe deferred by the 16 MiB/100 ms identity budget. Identity remains unknown";
        const UNREAD: &str = "child original-header read failed. Identity remains unknown";
        if self.identity_unknown || self.identity_unknown_len == Some(len) {
            return;
        }
        if budget.exhausted() {
            warn(out, DEFERRED);
            return;
        }
        if file.seek(SeekFrom::Start(0)).is_err() {
            warn(out, UNREAD);
            return;
        }
        let mut reader = BufReader::with_capacity(
            8192,
            HeaderReader {
                file,
                budget,
                bytes: 0,
                deferred: false,
            },
        );
        let mut found = None;
        let mut failure = None;
        let mut complete_records = 0;
        {
            // Deserialize only typed metadata. Serde's IgnoredAny skips content
            // strings/arrays directly from the reader, with no payload Vec or
            // String. Fields after a multi-MiB content value are supported.
            let mut records =
                serde_json::Deserializer::from_reader(&mut reader).into_iter::<IdentityRecord>();
            for _ in 0..HEADER_RECORDS {
                match records.next() {
                    Some(Ok(record)) => {
                        complete_records += 1;
                        if let Some(at) = record.timestamp.as_ref().and_then(Scalar::timestamp)
                            && record.session_id.is_some()
                            && record.agent_id.is_some()
                        {
                            found = Some((
                                at,
                                record.session_id,
                                record.agent_id,
                                record.parent_agent_id,
                            ));
                            break;
                        }
                    }
                    Some(Err(error)) => {
                        failure = Some(error.classify());
                        break;
                    }
                    None => break,
                }
            }
        }
        let read = reader.get_ref().bytes;
        let deferred = reader.get_ref().deferred;
        drop(reader);
        if let Some((at, session, agent, parent)) = found {
            if self.recheck
                && (self.state.first_at != Some(at)
                    || self.state.session != session
                    || self.state.agent_id != agent
                    || self.state.parent_agent_id != parent)
            {
                self.reset();
                warn(out, "child transcript identity changed; parser restarted");
            }
            self.recheck = false;
            self.state.first_at = Some(at);
            self.state.session = session;
            self.state.agent_id = agent;
            self.state.parent_agent_id = parent;
        } else if deferred {
            // A single >16 MiB original header cannot become a permanent I/O
            // tax, also not while the file grows. Smaller deferred probes
            // retry on a later cycle.
            if read >= STARTUP_BYTES {
                if self.recheck {
                    self.reset();
                }
                self.identity_unknown = true;
            }
            warn(out, DEFERRED);
        } else if failure == Some(serde_json::error::Category::Io) {
            // A lock can clear without changing a single byte. This
            // failure says nothing about the header at this length.
            warn(out, UNREAD);
        } else {
            // 64 complete records without identity stay so; a short or
            // partly written header is probed again once the file grows.
            if self.recheck {
                self.reset();
            }
            if complete_records >= HEADER_RECORDS {
                self.identity_unknown = true;
            } else {
                self.identity_unknown_len = Some(len);
            }
            warn(
                out,
                if failure.is_some() {
                    "child original-header JSON/schema is invalid; identity remains unknown"
                } else {
                    "child original header has no identity within 64 records; identity remains unknown"
                },
            );
        }
    }
    /// Marks the gap from the start of the first incomplete record.
    fn jump_recent(
        &mut self,
        file: &mut File,
        len: u64,
        available: usize,
        out: &mut ProviderResult,
    ) {
        let ReadPlan::Recent(span) =
            ReadPlan::transcript(len.saturating_sub(self.offset), available)
        else {
            return;
        };
        if span == 0 {
            return;
        }
        let start = len.saturating_sub(span as u64);
        if start <= self.offset {
            return;
        }
        let covers = match self.cut {
            Some(cut) => cut,
            None if self.skipping => self.offset,
            None => self.offset.saturating_sub(self.partial.len() as u64),
        };
        self.output_written.skip();
        self.skip_history(covers, start);
        self.offset = start;
        self.partial.clear();
        // This may be the middle of a content string. Discard through the
        // next newline without decoding or retaining the skipped bytes.
        self.skipping = true;
        self.cut = Some(start);
        self.tail = ConsumedTail::default();
        self.state.history_omitted = true;
        if file.seek(SeekFrom::Start(start)).is_err() {
            self.state.invalid = true;
        }
        // Of what the file held at its first read no output counts, and the
        // search behind the sample looks for the rest.
        if self.baseline_end.is_some_and(|end| end < start) {
            warn(
                out,
                "The output of a session can be too low: it wrote more since the last scan than TTAM reads in one.",
            );
        }
    }
    /// Keeps only the sum of the oldest call. Records repeat a call at once,
    /// or after a compaction, which makes it a copy.
    fn forget_oldest(&mut self) {
        let oldest = self.messages.iter().min_by_key(|(_, call)| call.order);
        let oldest = oldest.map(|(id, _)| id.clone());
        if let Some(call) = oldest.and_then(|id| self.messages.remove(&id)) {
            self.forgotten.add(&call.counts);
        }
    }

    fn record(&mut self, line: &[u8], after_baseline: bool, out: &mut ProviderResult) {
        match self.kind {
            StreamKind::RootTranscript | StreamKind::Transcript => {
                let record = match serde_json::from_slice::<TranscriptRecord>(line) {
                    Ok(record) => record,
                    Err(_) => {
                        self.record_lost(can_call_tool(line), RECORD_INVALID, out);
                        return;
                    }
                };
                if self.of_another(&record) {
                    return;
                }
                let at = record.timestamp.as_ref().and_then(Scalar::timestamp);
                self.state.last_at = self.state.last_at.max(at);
                if record.of_a_turn() {
                    self.sampled_turn = true;
                    self.state.failure = record.failure().map(|kind| Failure { kind, at });
                    self.state.replied |= self.state.failure.is_some();
                }
                if record.unrelated(self.kind) {
                    return;
                }
                // A compaction replaces the conversation: the newest assistant
                // call before it no longer describes the current context.
                if let Some(post) = record.compaction_tokens() {
                    self.newest_at = self.newest_at.max(at);
                    self.tool_floor = self.tool_floor.max(at);
                    self.message_order = self.message_order.saturating_add(1);
                    self.compaction = Some(Reading {
                        tokens: post,
                        at,
                        order: self.message_order,
                        source: CONTEXT_COMPACTION,
                    });
                    return;
                }
                if record.kind != "assistant" {
                    return;
                }
                let Some(message) = record.message else {
                    return;
                };
                // Each call takes its place in file order. Its model counts only
                // if newer than the current one, as for every other source.
                self.message_order = self.message_order.saturating_add(1);
                let order = self.message_order;
                if let Some(model) = message.model {
                    self.offer_model(model, message.effort.or(record.effort), at, order);
                }
                if let Some(tool) = message.content.last_tool
                    && let Some(tool) = LatestTool::called(tool, at, self.tool_floor)
                {
                    if matches!(tool, LatestTool::Missed) {
                        warn(out, RECORD_INVALID);
                    }
                    self.tool = tool;
                    self.tool_floor = self.tool_floor.max(at);
                }
                let (Some(id), Some(counts)) = (message.id, message.usage) else {
                    return;
                };
                let copy = at.is_some() && at <= self.newest_at;
                if self.messages.len() >= MAX_MESSAGES && !self.messages.contains_key(&id) {
                    // The sum of the forgotten calls can have it already.
                    if copy {
                        return;
                    }
                    self.forget_oldest();
                }
                // Streaming may repeat one message ID (including all 16 content
                // blocks). Each counter contributes its per-ID maximum once.
                let old = self.messages.entry(id).or_insert_with(|| MessageUsage {
                    counts: Counts::default(),
                    at,
                    order,
                    copy,
                });
                self.newest_at = self.newest_at.max(at);
                let before = old.counts.output.unwrap_or(0);
                old.counts.merge(counts);
                old.at = old.at.max(at);
                if after_baseline && !old.copy {
                    let new = old.counts.output.unwrap_or(0).saturating_sub(before);
                    self.output_since_start = self.output_since_start.saturating_add(new);
                    self.output_written.add(at, new);
                }
                self.state.usage.observed_at_ms = self.state.usage.observed_at_ms.max(at);
            }
            StreamKind::Journal => {
                let record = match serde_json::from_slice::<JournalRecord>(line) {
                    Ok(record) => record,
                    Err(_) => {
                        self.state.invalid = true;
                        warn(out, "workflow journal JSON/schema is invalid");
                        return;
                    }
                };
                if matches!(record.kind.as_str(), "started" | "result") {
                    let (Some(key), Some(id)) = (record.key, record.agent_id) else {
                        self.state.invalid = true;
                        warn(out, "workflow journal event lacks exact key and agentId");
                        return;
                    };
                    if record.kind == "result" {
                        self.state.open.remove(&(key, id));
                    } else if self.state.open.len() < MAX_JOURNAL_KEYS
                        || self.state.open.contains_key(&(key.clone(), id.clone()))
                    {
                        self.state.open.insert(
                            (key, id),
                            StartEvent {
                                label: record.label,
                                at: record.timestamp.as_ref().and_then(Scalar::timestamp),
                            },
                        );
                    } else {
                        self.state.invalid = true;
                        warn(out, "workflow journal open-event limit exceeded");
                    }
                } else if record.kind != "launched" {
                    self.state.invalid = true;
                    warn(out, "workflow journal event type is unknown");
                }
            }
        }
    }
    fn data(&self) -> StreamData {
        if self.recheck {
            return StreamData {
                interrupted: true,
                ..StreamData::default()
            };
        }
        let mut data = self.state.clone();
        data.interrupted = matches!(self.kind, StreamKind::Transcript)
            && self.state.first_at.is_none()
            && !self.identity_unknown
            && self.identity_unknown_len != Some(self.previous_len);
        if !self.messages.is_empty() {
            let mut sum = self.forgotten.clone();
            for value in self.messages.values() {
                sum.add(&value.counts);
            }
            data.usage.input_tokens = sum.input.map(|n| {
                n.saturating_add(sum.read.unwrap_or(0))
                    .saturating_add(sum.write.unwrap_or(0))
            });
            data.usage.output_tokens = sum.output;
            data.usage.cache_read_tokens = sum.read;
            data.usage.cache_write_tokens = sum.write;
            data.usage.source = Some(
                if data.history_omitted {
                    "recent transcript observed-message request totals; older history omitted"
                } else {
                    "transcript per-message deduplicated request totals"
                }
                .into(),
            );
        }
        // What the sample has can be from before a compaction that the search
        // has yet to find.
        if self.bootstrap_from.is_none() || self.sampled_boundary() {
            if let Some(reading) = self.current_context() {
                data.usage.context_tokens = Some(reading.tokens);
                data.usage.context_observed_at_ms = reading.at;
                data.usage.context_source = Some(reading.source.into());
            }
            if let LatestTool::Called(tool, _) = &self.tool {
                data.last_tool = Some(tool.clone());
            }
        }
        if !self.model_current() {
            data.model = None;
            data.effort = None;
            data.model_at = None;
        }
        if !matches!(self.kind, StreamKind::Journal) {
            data.usage.output_since_start = Some(self.output_since_start);
            let told = self.state.complete && !data.interrupted;
            data.output_written = told.then(|| self.output_written.clone());
        }
        data
    }
}

// Original child headers may contain multi-MiB private payloads. In this path,
// even content-block inspection is unnecessary: serde skips the whole message
// with IgnoredAny rather than decoding strings into a scratch buffer.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdentityRecord {
    session_id: Option<String>,
    agent_id: Option<String>,
    parent_agent_id: Option<String>,
    timestamp: Option<Scalar>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TranscriptRecord {
    #[serde(rename = "type", default)]
    kind: String,
    subtype: Option<String>,
    session_id: Option<String>,
    agent_id: Option<String>,
    timestamp: Option<Scalar>,
    message: Option<Message>,
    effort: Option<String>,
    #[serde(rename = "isApiErrorMessage")]
    api_error: Option<bool>,
    error: Option<serde_json::Value>,
    api_error_params: Option<serde_json::Value>,
    #[serde(rename = "isSidechain")]
    sidechain: Option<bool>,
    #[serde(rename = "isMeta")]
    meta: Option<bool>,
    compact_metadata: Option<CompactMetadata>,
}
// Only the post-compaction count is decoded; summaries and lists are skipped.
#[derive(Deserialize)]
struct CompactMetadata {
    #[serde(rename = "postTokens")]
    post_tokens: Option<serde_json::Value>,
}

/// Whether the record of `line`, or of its start, says that it calls a tool.
fn calls_tool(line: &[u8]) -> bool {
    String::from_utf8_lossy(line).contains("\"tool_use\"")
}

/// Whether the record of `line` can call a tool. One that is cut off can have
/// lost the part that says so, also where the next record is on its line.
fn can_call_tool(line: &[u8]) -> bool {
    calls_tool(line) || serde_json::from_slice::<IgnoredAny>(line).is_err()
}

impl TranscriptRecord {
    fn unrelated(&self, stream: StreamKind) -> bool {
        self.synthetic()
            || (matches!(stream, StreamKind::RootTranscript) && self.sidechain == Some(true))
    }

    fn compaction_tokens(&self) -> Option<u64> {
        if self.kind != "system" || self.subtype.as_deref() != Some("compact_boundary") {
            return None;
        }
        self.compact_metadata
            .as_ref()?
            .post_tokens
            .as_ref()?
            .as_u64()
    }
    /// Whether it is a message of the session's own turns. Claude Code also
    /// writes `user` records for commands it runs itself, one of them on its
    /// own after a limit of the plan, and `assistant` ones that answer no
    /// request.
    fn of_a_turn(&self) -> bool {
        let command = || self.message.as_ref().is_some_and(|m| m.content.command);
        self.sidechain != Some(true)
            && match self.kind.as_str() {
                "user" => self.meta != Some(true) && !command(),
                "assistant" => self.api_error == Some(true) || !self.synthetic(),
                _ => false,
            }
    }

    /// The error that this record says ended a turn.
    fn failure(&self) -> Option<TurnFailure> {
        if self.api_error != Some(true) {
            return None;
        }
        let of_plan = |params: &serde_json::Value| params["rate_limit_info"].is_object();
        Some(match self.error.as_ref().and_then(|error| error.as_str()) {
            Some("rate_limit") if self.api_error_params.as_ref().is_some_and(of_plan) => {
                TurnFailure::UsageLimit
            }
            Some("billing_error") => TurnFailure::UsageLimit,
            Some("rate_limit") => TurnFailure::RateLimit,
            Some("server_error") => TurnFailure::ServerError,
            Some("authentication_failed" | "oauth_org_not_allowed") => TurnFailure::SignIn,
            _ => TurnFailure::Other,
        })
    }

    /// Claude Code's API-error placeholder messages carry a `<synthetic>`
    /// model and all-zero usage (observed 2026-11-13).
    fn synthetic(&self) -> bool {
        self.api_error == Some(true)
            || self
                .message
                .as_ref()
                .and_then(|m| m.model.as_deref())
                .is_some_and(|m| m.starts_with('<'))
    }
}

#[derive(Deserialize)]
struct Message {
    id: Option<String>,
    model: Option<String>,
    usage: Option<Counts>,
    effort: Option<String>,
    #[serde(default)]
    content: ToolContent,
}

// Message content is a string or content-block array. Decode only tool names
// and whether a string is a command's; text, tool input and results are
// skipped by serde without retained values.
#[derive(Default)]
struct ToolContent {
    /// Empty if the call does not name it.
    last_tool: Option<String>,
    /// A command that Claude Code or its shell runs, or the output of one.
    command: bool,
}
impl<'de> Deserialize<'de> for ToolContent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Tools;
        impl<'de> Visitor<'de> for Tools {
            type Value = ToolContent;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("message content string or content block array")
            }
            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Self::Value, E> {
                Ok(ToolContent {
                    command: ["<command-name>", "<local-command-", "<bash-"]
                        .iter()
                        .any(|tag| text.starts_with(tag)),
                    ..ToolContent::default()
                })
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(ToolContent::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                #[derive(Deserialize)]
                struct Block {
                    #[serde(rename = "type", default)]
                    kind: String,
                    name: Option<String>,
                }
                let mut last_tool = None;
                while let Some(block) = seq.next_element::<Block>()? {
                    if block.kind == "tool_use" {
                        last_tool = Some(block.name.unwrap_or_default());
                    }
                }
                Ok(ToolContent {
                    last_tool,
                    ..ToolContent::default()
                })
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let _ = IgnoredAny::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(ToolContent::default())
            }
        }
        deserializer.deserialize_any(Tools)
    }
}

/// An error that ended a turn, and when it was recorded.
#[derive(Clone, Copy)]
pub(super) struct Failure {
    pub(super) kind: TurnFailure,
    pub(super) at: Option<u64>,
}

struct MessageUsage {
    counts: Counts,
    at: Option<u64>,
    order: u64,
    /// Its output was counted under another ID, or before the first read.
    copy: bool,
}
#[derive(Clone, Default, Deserialize)]
struct Counts {
    #[serde(default, rename = "input_tokens")]
    input: Option<u64>,
    #[serde(default, rename = "output_tokens")]
    output: Option<u64>,
    #[serde(default, rename = "cache_read_input_tokens")]
    read: Option<u64>,
    #[serde(default, rename = "cache_creation_input_tokens")]
    write: Option<u64>,
}
impl Counts {
    fn total(&self) -> Option<u64> {
        if self.input.is_none()
            && self.output.is_none()
            && self.read.is_none()
            && self.write.is_none()
        {
            return None;
        }
        Some(
            self.input
                .unwrap_or(0)
                .saturating_add(self.read.unwrap_or(0))
                .saturating_add(self.write.unwrap_or(0))
                .saturating_add(self.output.unwrap_or(0)),
        )
    }
    fn merge(&mut self, other: Self) {
        self.input = self.input.max(other.input);
        self.output = self.output.max(other.output);
        self.read = self.read.max(other.read);
        self.write = self.write.max(other.write);
    }
    fn add(&mut self, other: &Self) {
        fn add(a: Option<u64>, b: Option<u64>) -> Option<u64> {
            match (a, b) {
                (None, None) => None,
                (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
            }
        }
        self.input = add(self.input, other.input);
        self.output = add(self.output, other.output);
        self.read = add(self.read, other.read);
        self.write = add(self.write, other.write);
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JournalRecord {
    #[serde(rename = "type")]
    kind: String,
    key: Option<String>,
    agent_id: Option<String>,
    label: Option<String>,
    timestamp: Option<Scalar>,
}
