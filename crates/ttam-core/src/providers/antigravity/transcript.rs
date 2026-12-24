//! What the transcripts of a home's rows say, as far as they were read.

use super::{MAX_RECORD, text};
use crate::model::{Agent, ProcessKey};
use crate::output::Written;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

/// Rows per home whose transcript reading is kept while they are not shown,
/// as an idle ACP session's is once agy lets its database go.
pub(super) const MAX_ABSENT: usize = 256;
/// How long such a row's reading is kept.
const ABSENT_FOR: Duration = Duration::from_secs(12 * 3600);
/// A transcript's first read, from its end.
const FIRST_TAIL: u64 = 64 * 1024;
/// The most of a transcript read in one pass.
pub(super) const MAX_APPEND: u64 = 256 * 1024;

/// One record of a transcript, as far as it is read: never its content.
#[derive(Deserialize)]
struct Record {
    #[serde(rename = "type")]
    kind: Option<String>,
    created_at: Option<String>,
    model: Option<String>,
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    output_tokens: Option<u64>,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
}

impl Record {
    /// Whether only a turn writes it.
    fn turn(&self) -> bool {
        matches!(
            self.kind.as_deref(),
            Some("USER_INPUT" | "PLANNER_RESPONSE")
        )
    }
}

#[derive(Deserialize)]
struct ToolCall {
    name: Option<String>,
}

/// What a transcript said up to where it was read.
#[derive(Debug, Default, Clone)]
struct Reading {
    model: Option<String>,
    /// Tokens of the newest model call's request, and when it was made.
    context: Option<(u64, Option<u64>)>,
    tool: Option<String>,
    /// The newest record's time.
    last_at: Option<u64>,
}

/// A row's transcript as far as it was read.
#[derive(Debug, Default)]
pub(super) struct Transcript {
    /// Where the next read starts: the end of the last whole record. `None`
    /// before the first read, which starts near the end and counts nothing.
    offset: Option<u64>,
    /// Only from records read after the last stretch a read skipped, which
    /// may hold newer records than those read before it.
    reading: Reading,
    /// A read skipped a stretch, so a field of `reading` that no record
    /// read since has given is unknown rather than absent.
    gap: bool,
    /// Output tokens of the model calls recorded since the first read.
    pub(super) output: u64,
    /// Those that no pass told yet.
    pub(super) written: Written,
    /// The last read ended with a whole record.
    pub(super) whole: bool,
    /// A read skipped records, so `output` misses some.
    pub(super) skipped: bool,
    /// The row's earlier reading was let go while the row was not shown,
    /// so `output` misses what came before.
    pub(super) lost: bool,
    /// When the first record was written: the conversation's start.
    pub(super) started_at: Option<u64>,
    /// A read found the transcript, so one that does not find it any more
    /// has lost what it held.
    pub(super) existed: bool,
    /// A record read is a user input or a planner response: the
    /// conversation had a prompt.
    pub(super) turn: bool,
}

impl Transcript {
    /// The fields a skipped stretch leaves unknown, as words. `tool` is
    /// whether the row has its tool from elsewhere.
    fn unsettled(&self, tool: bool) -> Vec<&'static str> {
        if !self.gap {
            return Vec::new();
        }
        let reading = &self.reading;
        [
            (reading.model.is_none(), "model"),
            (reading.context.is_none(), "context"),
            (reading.tool.is_none() && !tool, "tool"),
            (reading.last_at.is_none(), "last activity"),
        ]
        .into_iter()
        .filter_map(|(unknown, name)| unknown.then_some(name))
        .collect()
    }

    /// Read what was appended since the last read, at most `budget` bytes.
    /// `false` when the budget did not allow it.
    pub(super) fn update(&mut self, path: &Path, budget: &mut u64) -> Result<bool, std::io::Error> {
        // The reads of the file before this one answered.
        crate::watch::progress();
        self.whole = false;
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) => {
                // Before the first prompt there is none: all it will hold is
                // new.
                if error.kind() == std::io::ErrorKind::NotFound {
                    self.offset.get_or_insert(0);
                    self.whole = true;
                }
                return Err(error);
            }
        };
        let len = file.metadata()?.len();
        if self.offset.is_some_and(|offset| len < offset) {
            // Rewritten: what it held before is gone, and the output already
            // counted stays counted.
            *self = Self {
                output: self.output,
                written: std::mem::take(&mut self.written),
                skipped: true,
                lost: self.lost,
                turn: self.turn,
                ..Self::default()
            };
        }
        self.existed = true;
        let first = self.offset.is_none();
        let mut start = self
            .offset
            .unwrap_or_else(|| len.saturating_sub(FIRST_TAIL));
        let skips_output = len - start > MAX_APPEND;
        if skips_output {
            start = len - MAX_APPEND;
        }
        let want = len - start;
        if want == 0 {
            self.offset = Some(start);
            self.whole = true;
            return Ok(true);
        }
        // A first read that starts past the first record reads that record
        // too, for its time.
        let head = if first && start > 0 {
            len.min(MAX_RECORD)
        } else {
            0
        };
        if want + head > *budget {
            return Ok(false);
        }
        *budget -= want + head;
        if head > 0 {
            let mut bytes = Vec::with_capacity(head as usize);
            (&mut file).take(head).read_to_end(&mut bytes)?;
            let first = bytes
                .iter()
                .position(|b| *b == b'\n')
                .and_then(|end| serde_json::from_slice::<Record>(&bytes[..end]).ok());
            if let Some(first) = first {
                self.turn |= first.turn();
                self.started_at = first.created_at.as_deref().and_then(timestamp);
            }
        }
        let skips = start > 0 && Some(start) != self.offset;
        if skips {
            self.reading = Reading::default();
            self.gap = true;
            self.skipped |= skips_output;
        }
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::with_capacity(want as usize);
        file.take(want).read_to_end(&mut bytes)?;
        // A read that does not start at a record's start begins mid-record.
        let begin = if skips {
            match bytes.iter().position(|b| *b == b'\n') {
                Some(n) => n + 1,
                None => return Ok(true),
            }
        } else {
            0
        };
        let Some(end) = bytes.iter().rposition(|b| *b == b'\n') else {
            // A first record still being written.
            if begin == 0 {
                self.offset = Some(start);
            }
            return Ok(true);
        };
        if begin <= end {
            for (index, line) in bytes[begin..end].split(|b| *b == b'\n').enumerate() {
                let Ok(record) = serde_json::from_slice::<Record>(line) else {
                    continue;
                };
                if start == 0 && index == 0 {
                    self.started_at = record.created_at.as_deref().and_then(timestamp);
                }
                self.observe(record, !first);
            }
        }
        self.offset = Some(start + end as u64 + 1);
        self.whole = end + 1 == bytes.len();
        Ok(true)
    }

    /// Puts the reading on `agent`, whose tool from the steps is `tool`.
    pub(super) fn show(&self, agent: &mut Agent, tool: Option<String>) {
        let unsettled = self.unsettled(tool.is_some());
        if let Some((last, rest)) = unsettled.split_last() {
            let fields = match rest {
                [] => (*last).to_owned(),
                _ => format!("{} and {last}", rest.join(", ")),
            };
            agent.notes.push(format!(
                "Part of the transcript was skipped and may hold the newest {fields}, so they stay unknown until a record read later gives them."
            ));
        }
        let reading = &self.reading;
        agent.model = reading.model.clone();
        agent.last_activity_ms = reading.last_at;
        agent.last_tool = tool.or_else(|| reading.tool.clone());
        if let Some((tokens, at)) = reading.context {
            agent.usage.context_tokens = Some(tokens);
            agent.usage.context_observed_at_ms = at;
            agent.usage.context_source =
                Some("agy transcript: input and cache-read tokens of the newest model call".into());
        }
    }

    fn observe(&mut self, record: Record, counted: bool) {
        self.turn |= record.turn();
        let at = record.created_at.as_deref().and_then(timestamp);
        if at.is_some() {
            self.reading.last_at = at;
        }
        if record.kind.as_deref() != Some("PLANNER_RESPONSE") {
            return;
        }
        if let Some(model) = record.model.as_deref().and_then(text) {
            self.reading.model = Some(model);
        }
        if let Some(input) = record.input_tokens {
            let tokens = input.saturating_add(record.cache_read_tokens.unwrap_or(0));
            self.reading.context = Some((tokens, at));
        }
        if let Some(tool) = record
            .tool_calls
            .iter()
            .rev()
            .find_map(|call| call.name.as_deref().and_then(text))
        {
            self.reading.tool = Some(tool);
        }
        if counted {
            let tokens = record.output_tokens.unwrap_or(0);
            self.output = self.output.saturating_add(tokens);
            self.written.add(at, tokens);
        }
    }
}

/// A row, by its conversation and the process that runs it.
pub(super) type RowKey = (String, ProcessKey);

/// The transcripts of a home's rows, kept also while a row is not shown:
/// agy lets an idle conversation's database go, and its row returns when
/// the conversation is active again.
#[derive(Default)]
pub(super) struct Rows {
    kept: HashMap<RowKey, Kept>,
    /// Processes that run on after a row of theirs was let go: the count
    /// since start of a row of theirs that TTAM does not hold is unknown,
    /// as it may be one that returns.
    forgetful: HashSet<ProcessKey>,
    pass: u64,
}

struct Kept {
    transcript: Transcript,
    /// The pass and the moment from which the row was not shown.
    absent: Option<(u64, Instant)>,
}

impl Rows {
    /// The transcript of a row shown this pass.
    pub(super) fn shown(&mut self, key: RowKey) -> &mut Transcript {
        let lost = !self.kept.contains_key(&key) && self.forgetful.contains(&key.1);
        let kept = self.kept.entry(key).or_insert_with(|| Kept {
            transcript: Transcript {
                lost,
                ..Transcript::default()
            },
            absent: None,
        });
        kept.absent = None;
        &mut kept.transcript
    }

    /// After a pass that showed `shown`: a row of a process that `live`
    /// says exited never returns, since its row names the process, and of
    /// the others at most [`MAX_ABSENT`] are kept, each for at most
    /// [`ABSENT_FOR`]. A process the scan missed may not have exited.
    pub(super) fn settle(&mut self, shown: &HashSet<RowKey>, live: impl Fn(&ProcessKey) -> bool) {
        let now = Instant::now();
        let pass = self.pass;
        self.pass += 1;
        self.kept.retain(|key, _| live(&key.1));
        self.forgetful.retain(|key| live(key));
        let mut absent: Vec<(u64, RowKey)> = Vec::new();
        let mut expired = Vec::new();
        for (key, kept) in &mut self.kept {
            if shown.contains(key) {
                continue;
            }
            let (from, since) = *kept.absent.get_or_insert((pass, now));
            if now.duration_since(since) > ABSENT_FOR {
                expired.push(key.clone());
            } else {
                absent.push((from, key.clone()));
            }
        }
        absent.sort_unstable();
        let over = absent.len().saturating_sub(MAX_ABSENT);
        expired.extend(absent.into_iter().take(over).map(|(_, key)| key));
        for key in expired {
            self.kept.remove(&key);
            self.forgetful.insert(key.1);
        }
    }
}

pub(super) fn timestamp(value: &str) -> Option<u64> {
    let at =
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).ok()?;
    u64::try_from(at.unix_timestamp_nanos() / 1_000_000).ok()
}
