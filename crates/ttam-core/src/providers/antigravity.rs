//! Antigravity sessions: Google's `agy` CLI and its ACP server. A
//! conversation is live only while a process holds its database
//! `conversations/<id>.db` or, for the CLI, its `presence/<id>.lock` open
//! (docs/design.md). Its summary row, its steps and its transcript only
//! describe a conversation whose owner was found that way; none of them
//! proves one.

use super::database::{self, Unread};
use super::is_uuid as conversation_id;
use super::listing::{Listing, MAX_ENTRIES};
use crate::model::{
    Activity, Agent, Conversation, Diagnostic, Home, Liveness, Missed, OwnershipResult,
    ProcessInfo, ProcessKey, Prompt, Provider, ProviderResult, RowKind, SessionOwner, Usage,
    Verdict, VerdictStatus,
};
use crate::output::Written;
use crate::platform::{Holders, Rotation};
use rusqlite::{Connection, OptionalExtension, types::ValueRef};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Conversation databases asked about per home and pass. Windows asks the
/// kernel once per file, at 15 to 20 ms each; Linux reads each candidate
/// process's descriptors once, whatever the number of files.
const ASKED_PER_PASS: usize = if cfg!(windows) { 16 } else { MAX_ENTRIES };
const MAX_SESSIONS: usize = 64;
/// Rows per home whose transcript reading is kept while they are not shown,
/// as an idle ACP session's is once agy lets its database go.
const MAX_ABSENT: usize = 256;
/// How long such a row's reading is kept.
const ABSENT_FOR: Duration = Duration::from_secs(12 * 3600);
/// How much earlier than its process's start a file it wrote may say it
/// was written: the coarsest file time resolution, two seconds, and more.
const WRITE_SLACK_MS: u64 = 5_000;
#[cfg(not(test))]
const COLLECTION_BUDGET: Duration = Duration::from_millis(200);
/// Under a fully parallel test run a wall-clock budget would defer reads at
/// random.
#[cfg(test)]
const COLLECTION_BUDGET: Duration = Duration::from_secs(30);
/// A transcript's first read, from its end.
const FIRST_TAIL: u64 = 64 * 1024;
/// The most of a transcript read in one pass.
const MAX_APPEND: u64 = 256 * 1024;
/// Transcript bytes read per home and pass.
const BYTE_BUDGET: u64 = 2 * 1024 * 1024;
const MAX_RECORD: u64 = 64 * 1024;
const MAX_TEXT: usize = 128;

/// The agy step type of a `run_command` tool call.
const STEP_RUN_COMMAND: i64 = 132;
/// The agy step type of a user's input.
const STEP_USER_INPUT: i64 = 14;
const STEP_RUNNING: i64 = 2;
const STEP_DONE: i64 = 3;

/// How an `agy` process runs, by its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The CLI, interactive or in print mode: it runs its own conversations.
    Cli,
    /// `agy acp`: an Agent Client Protocol server for the client that
    /// started it, which may serve several sessions.
    AcpServer {
        /// `--process-per-session`: each session runs in a worker.
        per_session: bool,
    },
    /// `agy acp --worker`: one session for an ACP server.
    AcpWorker,
    /// Another subcommand, such as `models`, or arguments not understood.
    Command,
    /// The arguments could not be read whole, so any of these.
    Unknown,
}

/// The options that take a value, the CLI's and those `acp` passes its
/// workers, which may also stand before the subcommand. One written as
/// `--name=value` takes none from the next argument.
const VALUE_OPTIONS: &[&str] = &[
    "add-dir",
    "agent",
    "app-data-dir",
    "app_data_dir",
    "gemini-dir",
    "gemini_dir",
    "conversation",
    "effort",
    "input-format",
    "json-schema",
    "log-file",
    "mode",
    "model",
    "output-format",
    "p",
    "print",
    "prompt",
    "print-timeout",
    "project",
    "i",
    "prompt-interactive",
    "settings",
];

/// An option's name, without its dashes and an `=value`.
fn option(arg: &str) -> Option<(&str, bool)> {
    let name = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'))?;
    if name.is_empty() {
        return None;
    }
    Some(match name.split_once('=') {
        Some((name, _)) => (name, true),
        None => (name, false),
    })
}

pub fn mode(args: &[String]) -> Mode {
    if !crate::platform::arguments_known(args) {
        return Mode::Unknown;
    }
    // A subcommand's options may also stand before it.
    let mut names = Vec::new();
    let mut args = args.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--" {
            return Mode::Command;
        }
        match option(arg) {
            Some((name, inline)) => {
                if !inline && VALUE_OPTIONS.contains(&name) && args.next().is_none() {
                    return Mode::Command;
                }
                names.push(name);
            }
            None if arg == "acp" => {
                names.extend(
                    args.take_while(|arg| *arg != "--")
                        .filter_map(|arg| option(arg))
                        .map(|o| o.0),
                );
                return if names.contains(&"worker") {
                    Mode::AcpWorker
                } else {
                    Mode::AcpServer {
                        per_session: names.contains(&"process-per-session"),
                    }
                };
            }
            None => return Mode::Command,
        }
    }
    Mode::Cli
}

/// The value of the ACP option `names` names, as `--name value` or
/// `--name=value`, before or after the subcommand.
fn acp_value<'a>(args: &'a [String], names: &[&str]) -> Option<&'a str> {
    let mut args = args.iter().skip(1).take_while(|arg| *arg != "--");
    let mut found = None;
    while let Some(arg) = args.next() {
        let Some(name) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) else {
            continue;
        };
        match name.split_once('=') {
            Some((name, value)) if names.contains(&name) => found = Some(value),
            None if names.contains(&name) => found = args.next().map(String::as_str),
            _ => {}
        }
    }
    found
}

/// The home an `agy` process uses, before it is resolved: `--app-data-dir`
/// (`antigravity-cli`) beneath `--gemini-dir` (`.gemini`), which a relative
/// value puts in its user home. The CLI takes neither, and the ACP server
/// passes both to its workers. The data directory goes beneath the Gemini
/// directory also when it is absolute.
pub fn process_home(args: &[String], user_home: Option<&Path>) -> Option<PathBuf> {
    let (gemini, app) = match mode(args) {
        Mode::AcpServer { .. } | Mode::AcpWorker => (
            acp_value(args, &["gemini-dir", "gemini_dir"]).unwrap_or(".gemini"),
            acp_value(args, &["app-data-dir", "app_data_dir"]).unwrap_or("antigravity-cli"),
        ),
        Mode::Cli | Mode::Command => (".gemini", "antigravity-cli"),
        Mode::Unknown => return None,
    };
    let gemini = Path::new(gemini);
    let mut home = if gemini.is_absolute() {
        gemini.to_path_buf()
    } else {
        user_home?.join(gemini)
    };
    let app: Vec<_> = Path::new(app)
        .components()
        .filter_map(|part| match part {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect();
    if app.is_empty() {
        return None;
    }
    home.extend(app);
    Some(home)
}

/// A process label as the helpers list and kill show it.
pub fn label(process: &ProcessInfo) -> &'static str {
    match mode(&process.args) {
        Mode::Cli => "Antigravity CLI",
        Mode::AcpServer { .. } => "Antigravity ACP server",
        Mode::AcpWorker => "Antigravity ACP worker",
        Mode::Command => "Antigravity command",
        Mode::Unknown => "Antigravity process",
    }
}

/// Where a session runs, and the evidence that named it or why it is
/// unknown: the CLI, or for an ACP session the program that started its
/// server.
fn surface(process: &ProcessInfo, processes: &[ProcessInfo]) -> (Option<String>, Option<String>) {
    let host = |server: &ProcessInfo, worker: bool| {
        let of = if worker {
            "worker of an agy acp server"
        } else {
            "agy acp server"
        };
        match server.launcher.as_deref().and_then(host_name) {
            Some((surface, name)) => (surface, format!("{of} started by {name:?}")),
            None => (
                "acp".to_owned(),
                format!("{of}; the program that started it is not known"),
            ),
        }
    };
    let (surface, source) = match mode(&process.args) {
        Mode::Cli => ("cli".into(), "agy process without a subcommand".into()),
        Mode::AcpServer { .. } => host(process, false),
        Mode::AcpWorker => {
            // A process that holds the worker's parent PID but was created
            // after the worker took it over from the worker's exited server.
            // A FILETIME orders the two exactly; Linux start ticks only to
            // the tick, within which a server can start its worker.
            let before = |server: &ProcessInfo| {
                if cfg!(windows) {
                    server.key.started < process.key.started
                } else {
                    server.key.started <= process.key.started
                }
            };
            let server = processes.iter().find(|server| {
                Some(server.key.pid) == process.parent_pid
                    && matches!(mode(&server.args), Mode::AcpServer { .. })
                    && crate::platform::provider_for_process(server) == Some(Provider::Antigravity)
                    && before(server)
            });
            match server {
                Some(server) => host(server, true),
                None => (
                    "acp".into(),
                    "worker of an agy acp server that is not known".into(),
                ),
            }
        }
        Mode::Command => return (None, None),
        Mode::Unknown => {
            return (
                None,
                Some("the agy process's arguments could not be read, so whether it is the CLI or an ACP server is not known".into()),
            );
        }
    };
    (Some(surface), Some(source))
}

/// A program's executable name as a surface: without its extension and a
/// trailing note in parentheses, lowercase, words joined by `-`
/// (`T3 Code (Beta).exe` gives `t3-code`). Also the cleaned name.
pub(crate) fn host_name(name: &str) -> Option<(String, String)> {
    let name: String = crate::model::clean_text(name.trim())
        .chars()
        .take(64)
        .collect();
    let stem = name
        .strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".EXE"))
        .unwrap_or(&name);
    let stem = match stem.trim_end().strip_suffix(')') {
        Some(rest) => rest.rsplit_once('(').map_or(stem, |(head, _)| head),
        None => stem,
    };
    let surface = stem
        .split(|c: char| c.is_whitespace() || c == '_')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase();
    (!surface.is_empty()).then(|| (surface, name.clone()))
}

/// The decision on an `agy` process that owns no row. `verified` tells
/// whether the pass could tell which conversation files every agy process
/// holds in each collected home.
/// `holds` says what the process was found to hold, or where it runs when
/// that was not read.
fn unowned(process: &ProcessInfo, holds: &str) -> Verdict {
    let label = label(process);
    let (status, reason) = match mode(&process.args) {
        Mode::Cli | Mode::AcpWorker | Mode::AcpServer { per_session: false } => {
            (VerdictStatus::Unknown, format!("{label} {holds}"))
        }
        Mode::AcpServer { per_session: true } => (
            VerdictStatus::Rejected,
            format!("{label} whose sessions run in its worker processes"),
        ),
        Mode::Command => (
            VerdictStatus::Rejected,
            format!("{label}: not a session owner"),
        ),
        Mode::Unknown => (
            VerdictStatus::Unknown,
            format!("{label} whose arguments could not be read, {holds}"),
        ),
    };
    Verdict::new(Provider::Antigravity, "process", status, reason).process(process.key)
}

/// A conversation's row in `conversation_summaries.db`.
#[derive(Debug, Default, Clone)]
struct Summary {
    status: Option<String>,
    not_fully_idle: Option<bool>,
    killed: Option<bool>,
    workspace: Option<String>,
    parent: Option<String>,
    title: Option<String>,
    agent: Option<String>,
}

/// The newest row of a conversation's `steps`: its type and status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Step {
    kind: Option<i64>,
    status: Option<i64>,
}

/// What a session is doing, from its newest step and its summary, and the
/// evidence.
fn activity(
    step: Result<Option<Step>, Unread>,
    summary: Option<&Summary>,
) -> (Activity, String, Option<String>) {
    let tool = |kind: Option<i64>| (kind == Some(STEP_RUN_COMMAND)).then(|| "run_command".into());
    let step = match step {
        Ok(step) => step,
        Err(unread) => {
            let why = match unread {
                Unread::Changing => {
                    "the conversation's steps changed during each read of this pass"
                }
                Unread::Failed => "the conversation's steps could not be read",
                Unread::NotWal => {
                    "the conversation's database is not in a mode TTAM reads, WAL without a rollback journal"
                }
            };
            return (Activity::Unknown, why.into(), None);
        }
    };
    match step {
        Some(Step {
            kind,
            status: Some(STEP_RUNNING),
        }) => {
            let what = if tool(kind).is_some() {
                "agy's newest step, a run_command call, is running"
            } else {
                "agy's newest step is running"
            };
            return (Activity::Working, what.into(), tool(kind));
        }
        Some(Step {
            status: Some(STEP_DONE),
            ..
        })
        | None => {}
        Some(Step { status, .. }) => {
            return (
                Activity::Unknown,
                format!(
                    "agy's newest step has status {}, whose meaning is not known",
                    status.map_or("unknown".into(), |s| s.to_string())
                ),
                None,
            );
        }
    }
    let Some(summary) = summary else {
        return (
            Activity::Unknown,
            "the conversation's summary row could not be read".into(),
            None,
        );
    };
    let status = summary.status.as_deref().unwrap_or("");
    let state = match (status, summary.not_fully_idle, summary.killed) {
        (_, _, Some(true)) => None,
        ("CASCADE_RUN_STATUS_RUNNING", _, _) => Some(Activity::Working),
        // Between two model calls of one turn.
        ("CASCADE_RUN_STATUS_IDLE", Some(true), _) => Some(Activity::Working),
        ("CASCADE_RUN_STATUS_IDLE", Some(false), _) => Some(Activity::Idle),
        _ => None,
    };
    let flags = format!(
        "agy summary status {status:?}, not_fully_idle {}, killed {}",
        flag(summary.not_fully_idle),
        flag(summary.killed)
    );
    let unanswered = step.is_some_and(|step| step.kind == Some(STEP_USER_INPUT));
    match state {
        // The summary says idle for up to a second after a prompt, and what
        // agy writes for a turn that ends without an answer was not seen.
        Some(Activity::Idle) if unanswered => (
            Activity::Unknown,
            format!(
                "{flags}; agy's newest step is a user input that no answer follows: a turn the summary has not caught up with, or one that ended without an answer"
            ),
            None,
        ),
        Some(activity) => {
            let newest = if step.is_some() {
                "newest step done"
            } else {
                "no steps yet"
            };
            (activity, format!("{flags}; {newest}"), None)
        }
        None => (
            Activity::Unknown,
            format!("{flags}, which does not settle the state"),
            None,
        ),
    }
}

/// When a row began, where something dates it. A CLI runs its own root
/// conversation from its start, and a worker its session. A subagent begins
/// in the process that runs it, so its first record dates it when that is
/// not older than the process's latest possible start; an older one belongs
/// to a conversation the process resumed. An ACP server takes up a
/// conversation it serves at a moment nothing records, and another process
/// may have begun it after the server started.
fn row_start(
    process: &ProcessInfo,
    summary: Option<&Summary>,
    first_record: Option<u64>,
) -> Option<u64> {
    let started = Some(process.started_at_ms).filter(|&at| at > 0);
    match (mode(&process.args), summary.map(|s| s.parent.is_some())) {
        (_, Some(true)) => {
            let latest = started?.checked_add(process.start_uncertainty_ms)?;
            first_record.filter(|&at| at >= latest)
        }
        (Mode::Cli | Mode::AcpWorker, Some(false)) => started,
        _ => None,
    }
}

fn flag(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "1",
        Some(false) => "0",
        None => "unknown",
    }
}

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
struct Transcript {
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
    output: u64,
    /// Those that no pass told yet.
    written: Written,
    /// The last read ended with a whole record.
    whole: bool,
    /// A read skipped records, so `output` misses some.
    skipped: bool,
    /// The row's earlier reading was let go while the row was not shown,
    /// so `output` misses what came before.
    lost: bool,
    /// When the first record was written: the conversation's start.
    started_at: Option<u64>,
    /// A read found the transcript, so one that does not find it any more
    /// has lost what it held.
    existed: bool,
    /// A record read is a user input or a planner response: the
    /// conversation had a prompt.
    turn: bool,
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
    fn update(&mut self, path: &Path, budget: &mut u64) -> Result<bool, std::io::Error> {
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
    fn show(&self, agent: &mut Agent, tool: Option<String>) {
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

fn text(value: &str) -> Option<String> {
    let value: String = crate::model::clean_text(value.trim())
        .chars()
        .take(MAX_TEXT)
        .collect();
    (!value.is_empty()).then_some(value)
}

fn timestamp(value: &str) -> Option<u64> {
    let at =
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).ok()?;
    u64::try_from(at.unix_timestamp_nanos() / 1_000_000).ok()
}

/// The local path of a `file:` URI, as agy records a workspace.
fn uri_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    if !rest.starts_with('/') {
        return None;
    }
    let mut bytes = Vec::with_capacity(rest.len());
    let mut input = rest.bytes();
    while let Some(b) = input.next() {
        if b == b'%' {
            let hex = [input.next()?, input.next()?];
            bytes.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
        } else {
            bytes.push(b);
        }
    }
    let path = String::from_utf8(bytes).ok()?;
    let drive = path.as_bytes();
    // `file:///C:/x` names a Windows drive path.
    if drive.len() >= 3 && drive[0] == b'/' && drive[1].is_ascii_alphabetic() && drive[2] == b':' {
        return Some(path[1..].replace('/', "\\"));
    }
    Some(path)
}

/// A subagent's record in its parent's `subagents/`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubagentRecord {
    conversation_id: Option<String>,
    subagent_descriptor: Option<Descriptor>,
}

#[derive(Deserialize)]
struct Descriptor {
    role: Option<String>,
}

/// The role a parent's record gives its subagent `child`.
fn subagent_role(home: &Path, parent: &str, child: &str) -> Option<String> {
    let path = brain(home, parent)
        .join("subagents")
        .join(format!("{child}.json"));
    crate::watch::progress();
    let file = File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_RECORD {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD).read_to_end(&mut bytes).ok()?;
    let record: SubagentRecord = serde_json::from_slice(&bytes).ok()?;
    if record
        .conversation_id
        .as_deref()
        .is_some_and(|id| id != child)
    {
        return None;
    }
    record.subagent_descriptor?.role.as_deref().and_then(text)
}

fn brain(home: &Path, id: &str) -> PathBuf {
    home.join("brain").join(id).join(".system_generated")
}

struct Diagnostics {
    source: String,
    seen: HashSet<&'static str>,
    items: Vec<Diagnostic>,
}

impl Diagnostics {
    fn new(home: &Home) -> Self {
        Self {
            source: format!("antigravity:{}", home.label),
            seen: HashSet::new(),
            items: Vec::new(),
        }
    }
    fn warn(&mut self, key: &'static str, message: impl Into<String>) {
        if self.seen.insert(key) {
            self.items
                .push(Diagnostic::warning(&self.source, message.into()));
        }
    }
    fn info(&mut self, key: &'static str, message: impl Into<String>) {
        if self.seen.insert(key) {
            self.items
                .push(Diagnostic::info(&self.source, message.into()));
        }
    }
}

/// The summary rows of `ids`, read from the home's summary database. `None`
/// when the database could not be read.
fn summaries(
    home: &Path,
    ids: &[&str],
    deadline: Instant,
    diagnostics: &mut Diagnostics,
) -> Option<HashMap<String, Summary>> {
    let read = |conn: &Connection| -> rusqlite::Result<HashMap<String, Summary>> {
        let mut statement = conn.prepare(
            "SELECT
                CASE WHEN typeof(status)='text' THEN substr(status,1,64) END,
                CASE WHEN typeof(not_fully_idle) IN ('integer','real') THEN not_fully_idle END,
                CASE WHEN typeof(killed) IN ('integer','real') THEN killed END,
                CASE WHEN typeof(workspace_uris)='text' THEN substr(workspace_uris,1,8192) END,
                CASE WHEN typeof(parent_conversation_id)='text' THEN substr(parent_conversation_id,1,64) END,
                CASE WHEN typeof(title)='text' THEN substr(title,1,512) END,
                CASE WHEN typeof(agent_name)='text' THEN substr(agent_name,1,256) END
             FROM conversation_summaries WHERE conversation_id = ?1",
        )?;
        let mut rows = HashMap::new();
        for id in ids {
            let row = statement
                .query_row([id], |row| {
                    let truth = |n: usize| -> rusqlite::Result<Option<bool>> {
                        Ok(match row.get_ref(n)? {
                            ValueRef::Integer(v) => Some(v != 0),
                            ValueRef::Real(v) => Some(v != 0.0),
                            _ => None,
                        })
                    };
                    let string = |n: usize| -> rusqlite::Result<Option<String>> {
                        Ok(row
                            .get::<_, Option<String>>(n)?
                            .filter(|s| !s.trim().is_empty()))
                    };
                    Ok(Summary {
                        status: string(0)?,
                        not_fully_idle: truth(1)?,
                        killed: truth(2)?,
                        workspace: string(3)?
                            .and_then(|uris| serde_json::from_str::<Vec<String>>(&uris).ok())
                            .and_then(|uris| uris.first().and_then(|uri| uri_path(uri))),
                        parent: string(4)?,
                        title: string(5)?,
                        agent: string(6)?,
                    })
                })
                .optional()?;
            if let Some(row) = row {
                rows.insert((*id).to_owned(), row);
            }
        }
        Ok(rows)
    };
    match database::read(&home.join("conversation_summaries.db"), deadline, read) {
        Ok(rows) => Some(rows),
        Err(unread) => {
            diagnostics.warn(
                "summaries",
                match unread {
                    Unread::Changing => "The Antigravity conversation summaries changed during each read of this pass; state, workspace and parents of its sessions are unknown until a later pass reads them.",
                    Unread::Failed => "The Antigravity conversation summaries could not be read; state, workspace and parents of its sessions are unknown.",
                    Unread::NotWal => "The Antigravity conversation summaries are not in a mode TTAM reads, WAL without a rollback journal; state, workspace and parents of its sessions are unknown.",
                },
            );
            None
        }
    }
}

/// The newest step of a conversation.
fn newest_step(home: &Path, id: &str, deadline: Instant) -> Result<Option<Step>, Unread> {
    let path = home.join("conversations").join(format!("{id}.db"));
    database::read(&path, deadline, |conn| {
        conn.query_row(
            "SELECT CASE WHEN typeof(step_type)='integer' THEN step_type END,
                    CASE WHEN typeof(status)='integer' THEN status END
             FROM steps ORDER BY idx DESC LIMIT 1",
            [],
            |row| {
                Ok(Step {
                    kind: row.get(0)?,
                    status: row.get(1)?,
                })
            },
        )
        .optional()
    })
}

#[derive(Default)]
pub struct AntigravityCollector {
    /// Per home: the order its conversation databases are asked about in.
    rotations: HashMap<PathBuf, Rotation>,
    /// Per home: the holders of each file the last answer for it showed
    /// held, and whether that answer was complete.
    holders: HashMap<PathBuf, HashMap<String, Holders>>,
    /// Per home: its rows' transcripts as far as they were read.
    transcripts: HashMap<PathBuf, Rows>,
    /// Per `conversations` and `presence` directory: its read so far.
    listings: HashMap<PathBuf, Listing>,
    /// Per home: the files its listings found that were not asked about
    /// yet, at most [`MAX_ENTRIES`].
    waiting: HashMap<PathBuf, BTreeSet<String>>,
    /// Homes whose last ownership pass could not tell which of their
    /// conversation files every agy process holds.
    unverified: HashSet<PathBuf>,
}

/// A row, by its conversation and the process that runs it.
type RowKey = (String, ProcessKey);

/// The transcripts of a home's rows, kept also while a row is not shown:
/// agy lets an idle conversation's database go, and its row returns when
/// the conversation is active again.
#[derive(Default)]
struct Rows {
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
    fn shown(&mut self, key: RowKey) -> &mut Transcript {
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
    fn settle(&mut self, shown: &HashSet<RowKey>, live: impl Fn(&ProcessKey) -> bool) {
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

impl AntigravityCollector {
    pub fn new() -> Self {
        Self::default()
    }

    /// The processes that run the home's conversations, by the files they
    /// hold open: a conversation's database while agy has it loaded, and
    /// the CLI's presence lock for as long as the CLI runs it. A database
    /// is asked about only with its `-wal` or `-shm` beside it, which a
    /// clean exit removes, so history does not fill the question.
    pub fn owners(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        missed: &Missed,
        stop: &AtomicBool,
    ) -> OwnershipResult {
        self.owners_with(home, processes, |files, candidates| {
            crate::platform::file_owners(files, candidates, missed, stop)
        })
    }

    /// [`Self::owners`], with `ask` telling which candidates hold the files.
    fn owners_with(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        ask: impl FnOnce(&[PathBuf], &[ProcessKey]) -> crate::platform::FileOwners,
    ) -> OwnershipResult {
        let mut result = OwnershipResult::default();
        let source = format!("antigravity:{}", home.label);
        let agy: Vec<&ProcessInfo> = processes
            .iter()
            .filter(|p| crate::platform::provider_for_process(p) == Some(Provider::Antigravity))
            .collect();
        if agy.is_empty() {
            return result;
        }
        let candidates: Vec<ProcessKey> = agy.iter().map(|p| p.key).collect();
        // A file last written before every running agy process started is
        // none of theirs, unless one of them reopened it: such a file is
        // asked about once its conversation was found by another.
        let since = agy
            .iter()
            .map(|p| p.started_at_ms)
            .filter(|&at| at > 0)
            .min()
            .map(|at| at.saturating_sub(WRITE_SLACK_MS));
        let fresh = |written: Option<u64>| match (since, written) {
            (Some(since), Some(written)) => written >= since,
            _ => true,
        };
        let conversations = home.path.join("conversations");
        let presence = home.path.join("presence");
        let waiting = self.waiting.entry(home.path.clone()).or_default();
        // A database is asked about by its -wal or -shm, a CLI's lock by
        // itself, and either also while the last answer for it was held.
        let databases = self
            .listings
            .entry(conversations.clone())
            .or_default()
            .read(
                &conversations,
                |entry| {
                    let id = entry
                        .name
                        .strip_suffix(".db-wal")
                        .or_else(|| entry.name.strip_suffix(".db-shm"))?;
                    (conversation_id(id) && fresh(entry.written)).then(|| format!("{id}.db"))
                },
                waiting,
                &mut MAX_ENTRIES.clone(),
            );
        let locks = self.listings.entry(presence.clone()).or_default().read(
            &presence,
            |entry| {
                let id = entry.name.strip_suffix(".lock")?;
                (conversation_id(id) && fresh(entry.written)).then(|| entry.name.to_owned())
            },
            waiting,
            &mut MAX_ENTRIES.clone(),
        );
        let rotation = self.rotations.entry(home.path.clone()).or_default();
        let mut names: BTreeSet<String> = waiting
            .iter()
            .cloned()
            .chain(rotation.first().map(str::to_owned))
            .collect();
        let holders = self.holders.entry(home.path.clone()).or_default();
        holders.retain(|name, _| names.contains(name));
        // A conversation whose lock a question showed held by the process
        // that held its database is asked about by its lock alone, so it
        // takes one place in a pass. A lock another process holds does not
        // tell whether the database is still held, nor do holders of either
        // that a question may have missed.
        names.retain(|name| {
            name.strip_suffix(".db").is_none_or(|id| {
                let (Some(lock), Some(database)) =
                    (holders.get(&format!("{id}.lock")), holders.get(name))
                else {
                    return true;
                };
                !(lock.complete && database.complete && lock.owners == database.owners)
            })
        });
        waiting.retain(|name| names.contains(name));
        let names: Vec<String> = names.into_iter().collect();
        let path = |name: &str| {
            if name.ends_with(".lock") {
                presence.join(name)
            } else {
                conversations.join(name)
            }
        };
        let (chosen, all) = rotation.choose(&names, ASKED_PER_PASS);
        let asked: Vec<PathBuf> = chosen.iter().map(|&n| path(&names[n])).collect();
        let found = ask(&asked, &candidates);
        rotation.found(
            chosen
                .iter()
                .zip(&found.answers)
                .map(|(&n, answer)| (names[n].as_str(), answer.held())),
        );
        for (&n, answer) in chosen.iter().zip(&found.answers) {
            match answer.held() {
                Some(true) => {
                    let mut answer = answer.clone();
                    answer.owners.sort_unstable();
                    holders.insert(names[n].clone(), answer);
                }
                Some(false) => {
                    holders.remove(&names[n]);
                }
                // What an earlier answer proved may no longer hold.
                None => {
                    if let Some(earlier) = holders.get_mut(&names[n]) {
                        earlier.complete = false;
                    }
                    continue;
                }
            }
            waiting.remove(&names[n]);
        }
        // A question that was stopped before it came to a file is no answer
        // either.
        for &n in chosen.iter().skip(found.answers.len()) {
            if let Some(earlier) = holders.get_mut(&names[n]) {
                earlier.complete = false;
            }
        }
        let id = |name: &str| {
            name.strip_suffix(".db")
                .or_else(|| name.strip_suffix(".lock"))
                .unwrap_or(name)
                .to_owned()
        };
        // Per conversation and process: whether it holds the database.
        let mut held: Vec<((String, ProcessKey), bool)> = Vec::new();
        for (&n, answer) in chosen.iter().zip(&found.answers) {
            let name = &names[n];
            for owner in &answer.owners {
                let database = name.ends_with(".db");
                let key = (id(name), *owner);
                match held.iter_mut().find(|(found, _)| *found == key) {
                    Some((_, by_database)) => *by_database |= database,
                    None => held.push((key, database)),
                }
            }
        }
        // A CLI's conversation found by its database is asked about by its
        // lock as well, which the CLI holds until it exits, so its row stays
        // while agy lets the database go. The lock stands in for the
        // database only once a question showed it held: a lock left by a
        // forced stop is held by none.
        let asked_now: HashSet<&str> = chosen.iter().map(|&n| names[n].as_str()).collect();
        for ((id, owner), _) in &held {
            let lock = format!("{id}.lock");
            let cli = agy
                .iter()
                .any(|p| p.key == *owner && mode(&p.args) == Mode::Cli);
            if cli && !asked_now.contains(lock.as_str()) {
                rotation.prefer(&lock);
            }
        }
        for ((id, owner), database) in &held {
            result.owners.push(SessionOwner {
                session_id: id.clone(),
                owner: *owner,
                evidence: if *database {
                    crate::platform::ANTIGRAVITY_OWNER
                } else {
                    crate::platform::ANTIGRAVITY_LOCK_OWNER
                }
                .into(),
                rollout_path: None,
            });
        }
        // A holder found shows its row, but an answer that may miss another
        // tells nothing of the others.
        let unverified = found
            .answers
            .iter()
            .filter(|answer| !answer.complete)
            .count();
        let answered = found.answers.len() == chosen.len() && unverified == 0;
        if unverified > 0 {
            result.diagnostics.push(Diagnostic::warning(
                &source,
                format!(
                    "Ownership of {unverified} conversation files could not be verified: {} questions failed{}, {} holder identities could not be read{}. A session they hold may be missing, so coverage is incomplete.",
                    found.failed,
                    found
                        .failure
                        .as_deref()
                        .map(|why| format!(" ({why})"))
                        .unwrap_or_default(),
                    found.unverified,
                    if found.limited {
                        " and a bounded read reached its limit"
                    } else {
                        ""
                    },
                ),
            ));
        }
        if databases.unreadable || locks.unreadable {
            result.diagnostics.push(Diagnostic::warning(
                &source,
                "The conversations or presence directory could not be read; coverage is incomplete.",
            ));
        }
        // How long a whole read takes depends on what the directories hold
        // by then, so only a file already waiting has a bound: it waits
        // behind at most the others in the turn, of which a pass asks about
        // at least a quarter of its questions.
        if !all || !databases.whole || !locks.whole {
            let each = (ASKED_PER_PASS / 4).max(1);
            let read = match databases.took.zip(locks.took) {
                Some((a, b)) => format!("the last whole read of them took {} passes", a.max(b)),
                None => "the first whole read of them is under way".into(),
            };
            let queue = if waiting.is_empty() {
                String::new()
            } else {
                format!(
                    " {} files wait, of which a pass asks about {each} or more, so each of them is asked about within {} passes.",
                    waiting.len(),
                    names.len().div_ceil(each)
                )
            };
            result.diagnostics.push(Diagnostic::warning(
                &source,
                format!(
                    "Not every conversation file was asked about this pass: the conversations and presence directories are read {MAX_ENTRIES} entries a pass, and {read}.{queue} A conversation opened meanwhile is asked about once a read of its directory reaches it, so coverage is incomplete."
                ),
            ));
        }
        // This home's session processes that may run a conversation not
        // shown, as of a pass that asked about all of them: a server that
        // runs its sessions itself may serve more than it holds open, while
        // a worker or a CLI runs one.
        let count = |counted: fn(Mode, bool) -> bool| {
            agy.iter()
                .filter(|p| {
                    p.home()
                        .is_some_and(|path| crate::homes::listed(std::slice::from_ref(home), path))
                        && counted(
                            mode(&p.args),
                            held.iter().any(|((_, owner), _)| *owner == p.key),
                        )
                })
                .count()
        };
        let plural = |n: usize| if n == 1 { ("", "s") } else { ("es", "") };
        let servers = count(|mode, holds| match mode {
            Mode::AcpServer { per_session: false } => true,
            Mode::AcpWorker => !holds,
            _ => false,
        });
        if servers > 0 && all {
            let (es, _) = plural(servers);
            result.diagnostics.push(Diagnostic::info(
                &source,
                format!(
                    "Idle sessions of {servers} agy acp process{es} are not shown: agy lets an idle conversation go after about 30 seconds, and an ACP session leaves nothing else that ties it to its process."
                ),
            ));
        }
        let verified = all
            && answered
            && [&databases, &locks]
                .iter()
                .all(|listed| listed.whole && !listed.unreadable);
        if verified {
            self.unverified.remove(&home.path);
        } else {
            self.unverified.insert(home.path.clone());
        }
        let clis = count(|mode, holds| mode == Mode::Cli && !holds);
        if clis > 0 && all && answered {
            let (es, s) = plural(clis);
            result.diagnostics.push(Diagnostic::info(
                &source,
                format!(
                    "{clis} agy CLI process{es} hold{s} none of the conversation files asked about. Such a CLI may have no conversation yet, or may run one it resumed before TTAM started and left idle since, which is found once agy opens it again."
                ),
            ));
        }
        result
    }

    /// The rows of the home's live conversations, each owned by its process
    /// in `owners`. `missed` are the processes the scan may have left out of
    /// `processes`, whose rows may return.
    pub fn collect(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        missed: &Missed,
        owners: &[SessionOwner],
    ) -> ProviderResult {
        let mut diagnostics = Diagnostics::new(home);
        let mut out = ProviderResult::default();
        let live: HashMap<ProcessKey, &ProcessInfo> =
            processes.iter().map(|p| (p.key, p)).collect();
        let mut selected: Vec<&SessionOwner> = Vec::new();
        let mut ids = HashSet::new();
        for owner in owners {
            let verdict = |status, reason: &str| {
                let verdict = Verdict::new(Provider::Antigravity, "session owner", status, reason)
                    .process(owner.owner)
                    .detail(owner.evidence.clone());
                if conversation_id(&owner.session_id) {
                    verdict.session(owner.session_id.clone())
                } else {
                    verdict
                }
            };
            if !conversation_id(&owner.session_id) {
                out.verdict(verdict(
                    VerdictStatus::Rejected,
                    "invalid conversation identity",
                ));
            } else if !live.contains_key(&owner.owner) {
                out.verdict(verdict(
                    VerdictStatus::Rejected,
                    "owner no longer matches a live process creation identity",
                ));
            } else if !ids.insert(owner.session_id.as_str()) {
                out.verdict(verdict(
                    VerdictStatus::Rejected,
                    "another process holds the same conversation database; the conversation is shown through its first owner",
                ));
            } else if selected.len() == MAX_SESSIONS {
                diagnostics.warn(
                    "session-cap",
                    format!("More than {MAX_SESSIONS} live Antigravity conversations; coverage is incomplete."),
                );
                out.verdict(verdict(
                    VerdictStatus::Unknown,
                    &format!("live conversation limit ({MAX_SESSIONS}) reached; not collected"),
                ));
            } else {
                selected.push(owner);
            }
        }
        let home_id = home.id(Provider::Antigravity);
        let transcripts = self.transcripts.entry(home.path.clone()).or_default();
        let shown: HashSet<RowKey> = selected
            .iter()
            .map(|o| (o.session_id.clone(), o.owner))
            .collect();
        if selected.is_empty() {
            transcripts.settle(&shown, |key| {
                live.contains_key(key) || missed.may_hide(key.pid)
            });
            out.diagnostics = diagnostics.items;
            return out;
        }
        let deadline = Instant::now() + COLLECTION_BUDGET;
        let id_list: Vec<&str> = selected.iter().map(|o| o.session_id.as_str()).collect();
        let summaries = summaries(&home.path, &id_list, deadline, &mut diagnostics);
        let mut budget = BYTE_BUDGET;
        let mut agents = Vec::with_capacity(selected.len());
        let mut parents: HashMap<String, String> = HashMap::new();
        let mut checked = HashSet::new();
        for owner in &selected {
            let process = live[&owner.owner];
            let id = owner.session_id.as_str();
            let conversation = Conversation::new(Provider::Antigravity, home_id.clone(), id);
            let summary = summaries.as_ref().and_then(|rows| rows.get(id));
            if let Some(summary) = summary {
                checked.insert(id.to_owned());
                if let Some(parent) = summary.parent.clone() {
                    parents.insert(id.to_owned(), parent);
                }
            }
            let (surface, surface_source) = surface(process, processes);
            let mut agent = Agent {
                id: crate::wire::row_id(&conversation, owner.owner, None),
                parent_id: None,
                kind: RowKind::Session,
                provider: Provider::Antigravity,
                home_id: home_id.clone(),
                profile: home.label.clone(),
                conversation,
                child_id: None,
                liveness: Liveness::Confirmed,
                name: String::new(),
                owner: owner.owner,
                shared_with: None,
                activity: Activity::Unknown,
                activity_source: String::new(),
                activity_since_ms: None,
                timeline: Vec::new(),
                evidence: owner.evidence.clone(),
                // An ACP server's folder is its host's, not its sessions'.
                project: summary
                    .and_then(|s| s.workspace.clone())
                    .or_else(|| {
                        (mode(&process.args) == Mode::Cli)
                            .then_some(process.cwd.as_deref())
                            .flatten()
                            .map(crate::wire::display_path)
                    })
                    .map(|p| crate::wire::strip_verbatim(&p)),
                branch: None,
                worktree_of: None,
                surface,
                surface_source,
                model: None,
                effort: None,
                version: None,
                agent_type: summary.and_then(|s| s.agent.as_deref().and_then(text)),
                last_activity_ms: None,
                last_tool: None,
                started_at_ms: None,
                usage: Usage::default(),
                notes: Vec::new(),
                prompt: Prompt::Seen,
            };
            // A subagent exists because of a prompt.
            let parent_named = summary.is_some_and(|s| s.parent.is_some());
            let summary_shows = match (summary, &summaries) {
                (Some(_), _) => "summary: names no parent",
                (None, Some(_)) => "summary: none found",
                (None, None) => "summary: not read (the summaries could not be read)",
            };
            // Empty once a source showed a prompt.
            let mut steps_show = "steps: not looked at";
            let mut transcript_shows = "transcript: not looked at";
            let mut first_record = None;
            if summaries.is_some() && summary.is_none() {
                agent
                    .notes
                    .push("The conversation has no summary row yet.".into());
            }
            if Instant::now() >= deadline {
                diagnostics.warn(
                    "deadline",
                    "Antigravity metadata collection reached its time budget; remaining sessions have unknown metadata.",
                );
                agent.activity_source = "metadata time budget reached".into();
                out.incomplete = true;
            } else {
                let step = newest_step(&home.path, id, deadline);
                // Every step list observed begins with the user's input.
                steps_show = match step {
                    Ok(Some(_)) => "",
                    Ok(None) => "steps: shows none",
                    Err(_) => "steps: not read (the steps database could not be read)",
                };
                let (activity, source, tool) = activity(step, summary);
                agent.activity = activity;
                agent.activity_source = source;
                let transcript = transcripts.shown((id.to_owned(), owner.owner));
                let path = brain(&home.path, id).join("logs").join("transcript.jsonl");
                // A reading the pass did not bring up to date is not the
                // newest: what was not read may hold newer records.
                let read = transcript.update(&path, &mut budget);
                transcript_shows = match &read {
                    _ if transcript.turn => "",
                    Ok(true) => "transcript: shows no user input or model reply in what was read",
                    Ok(false) => {
                        "transcript: not read to its end yet (the rest is left for a later pass)"
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => "transcript: none found",
                    Err(_) => "transcript: not read (it could not be read)",
                };
                let unread = match read {
                    Ok(true) => None,
                    Ok(false) => {
                        diagnostics.warn(
                            "byte-budget",
                            "Antigravity transcript reads reached their byte budget; the sessions left for a later pass have unknown model, context, tool and last activity until then.",
                        );
                        out.incomplete = true;
                        Some(
                            "The newest part of this conversation's transcript is left for a later pass, so its model, context, tool and last activity are unknown until then.",
                        )
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        transcript.existed.then_some(
                            "This conversation's transcript is missing this pass, so its model, context, tool and last activity are unknown.",
                        )
                    }
                    Err(_) => {
                        diagnostics.info(
                            "transcript",
                            "A live Antigravity conversation's transcript could not be read; its model, context, tool and last activity are unknown.",
                        );
                        Some(
                            "This conversation's transcript could not be read this pass, so its model, context, tool and last activity are unknown.",
                        )
                    }
                };
                first_record = transcript.started_at;
                match unread {
                    Some(note) => {
                        agent.notes.push(note.into());
                        agent.last_tool = tool;
                    }
                    None => {
                        transcript.show(&mut agent, tool);
                        if transcript.whole && !transcript.lost {
                            let written = std::mem::take(&mut transcript.written);
                            out.output_written.insert(agent.id.clone(), written);
                        }
                    }
                }
                agent.usage.output_since_start = (!transcript.lost).then_some(transcript.output);
                if transcript.lost {
                    agent.notes.push(
                        "Output since start is unknown: TTAM let go of an earlier reading on this process while a conversation was not shown, and cannot tell whether it was this one."
                            .into(),
                    );
                } else if transcript.skipped {
                    agent.notes.push(
                        "Part of the transcript was skipped, so output since start misses some calls."
                            .into(),
                    );
                }
            }
            if !(parent_named || steps_show.is_empty() || transcript_shows.is_empty()) {
                agent.prompt = Prompt::NotSeen(
                    [steps_show, transcript_shows, summary_shows]
                        .map(String::from)
                        .into(),
                );
            }
            agent.started_at_ms = row_start(process, summary, first_record);
            if agent.started_at_ms.is_none() {
                agent.notes.push(
                    "When its process took up this session is recorded nowhere TTAM reads, so its uptime is unknown.".into(),
                );
            }
            if process.suspended {
                agent.activity = Activity::Suspended;
                agent.activity_source = "native process suspension state".into();
            }
            agent.name = summary
                .and_then(|s| s.title.as_deref().and_then(text))
                .or_else(|| {
                    agent
                        .project
                        .as_deref()
                        .and_then(|p| p.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next())
                        .and_then(text)
                })
                .unwrap_or_else(|| format!("Antigravity {}", &id[..8]));
            agents.push(agent);
        }
        let rows: HashMap<String, String> = agents
            .iter()
            .map(|a| (a.conversation.session_id.clone(), a.id.clone()))
            .collect();
        transcripts.settle(&shown, |key| {
            live.contains_key(key) || missed.may_hide(key.pid)
        });
        for agent in &mut agents {
            let id = agent.conversation.session_id.clone();
            match parents.get(&id) {
                Some(parent) if parent == &id || !conversation_id(parent) => {
                    agent.notes.push("Invalid parent metadata ignored.".into());
                    out.unobserved_parents.push(agent.id.clone());
                }
                Some(parent) => {
                    if let Some(role) = subagent_role(&home.path, parent, &id) {
                        agent.agent_type = Some(role);
                    }
                    match rows.get(parent) {
                        Some(row) => agent.parent_id = Some(row.clone()),
                        None => {
                            agent.notes.push(
                                "Parent conversation is not among the live sessions in this home; shown as a root."
                                    .into(),
                            );
                            out.unobserved_parents.push(agent.id.clone());
                        }
                    }
                }
                None if checked.contains(&id) => {}
                None => {
                    agent
                        .notes
                        .push("Parent conversation could not be checked this cycle.".into());
                    out.unchecked_parents.push(agent.id.clone());
                }
            }
        }
        for agent in &agents {
            let owner = selected
                .iter()
                .find(|o| o.session_id == agent.conversation.session_id)
                .expect("each row has its owner");
            out.verdict(crate::explain::row_details(
                Verdict::new(
                    Provider::Antigravity,
                    "session owner",
                    VerdictStatus::Shown,
                    "exact live process ownership",
                )
                .process(owner.owner)
                .session(owner.session_id.clone())
                .detail(owner.evidence.clone())
                .detail(format!("activity: {}", agent.activity_source))
                .row(agent.id.clone()),
                agent,
            ));
        }
        out.agents = agents;
        out.diagnostics.extend(diagnostics.items);
        out
    }
}

impl super::Sessions for AntigravityCollector {
    fn collect(
        &mut self,
        homes: &crate::homes::PassHomes,
        processes: &mut [ProcessInfo],
        missed: &Missed,
        stop: &AtomicBool,
    ) -> Vec<(String, ProviderResult)> {
        let homes = &homes.read;
        let mut results = Vec::with_capacity(homes.len());
        for home in homes {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let subject = crate::watch::Subject::Home(Provider::Antigravity, &home.label);
            let Some(result) = crate::watch::reading(subject, || {
                let ownership = self.owners(home, processes, missed, stop);
                if stop.load(Ordering::Relaxed) {
                    return None;
                }
                let mut result = self.collect(home, processes, missed, &ownership.owners);
                result.diagnostics.splice(0..0, ownership.diagnostics);
                Some(result)
            }) else {
                break;
            };
            results.push((home.id(Provider::Antigravity), result));
        }
        results
    }

    fn unowned(
        &self,
        process: &ProcessInfo,
        listed: &[Home],
        present: &[Home],
        looks: &mut crate::homes::Looks,
    ) -> Option<Verdict> {
        let holds = match crate::providers::home_not_read(process, listed, looks) {
            Some(home) => home,
            None if present
                .iter()
                .any(|home| self.unverified.contains(&home.path)) =>
            {
                "whose open conversation files could not be verified this pass".into()
            }
            None => "without an open conversation file in a collected home".into(),
        };
        Some(unowned(process, &holds))
    }

    fn forget(&mut self, home: &Path) {
        self.rotations.remove(home);
        self.holders.remove(home);
        self.transcripts.remove(home);
        self.waiting.remove(home);
        self.unverified.remove(home);
        for directory in ["conversations", "presence"] {
            self.listings.remove(&home.join(directory));
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "the tests write the provider's databases"
)]
mod tests {
    use super::*;
    use rusqlite::params;
    use std::fs;

    const ROOT: &str = "1a2b3c4d-0000-4000-8000-000000000001";
    const CHILD: &str = "1a2b3c4d-0000-4000-8000-000000000002";
    const THIRD: &str = "1a2b3c4d-0000-4000-8000-0000000000f3";
    const QUIET: &str = "1a2b3c4d-0000-4000-8000-000000000003";

    fn args(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    fn process(pid: u32, line: &[&str], parent: Option<(u32, &str)>) -> ProcessInfo {
        ProcessInfo {
            key: ProcessKey {
                pid,
                started: u64::from(pid) * 10,
            },
            parent_pid: parent.map(|(pid, _)| pid),
            launcher: parent.map(|(_, name)| name.to_owned()),
            executable: "/opt/agy/bin/agy".into(),
            args: args(line),
            cwd: Some("/work/from-cwd".into()),
            started_at_ms: 1_000,
            start_uncertainty_ms: 0,
            cpu_percent: None,
            rss_bytes: 0,
            suspended: false,
            provider_home: None,
        }
    }

    #[test]
    fn the_arguments_tell_the_cli_from_the_acp_server_and_its_workers() {
        for (line, expected) in [
            (&["agy"][..], Mode::Cli),
            (&["agy", "--model", "acp"], Mode::Cli),
            (&["agy", "-p=", "--output-format", "stream-json"], Mode::Cli),
            (&["agy", "--dangerously-skip-permissions"], Mode::Cli),
            (&["agy", "acp"], Mode::AcpServer { per_session: false }),
            // An option whose value is empty, as the kernel keeps it.
            (
                &["agy", "--log-file", "", "acp"],
                Mode::AcpServer { per_session: false },
            ),
            (
                &["agy", "acp", "--process-per-session"],
                Mode::AcpServer { per_session: true },
            ),
            (
                &["agy.exe", "acp", "--worker", "--gemini_dir=.gemini"],
                Mode::AcpWorker,
            ),
            // Its options count on either side of the subcommand, and not
            // after `--`.
            (&["agy", "--worker", "acp"], Mode::AcpWorker),
            (
                &["agy", "--process-per-session", "acp"],
                Mode::AcpServer { per_session: true },
            ),
            (
                &["agy", "acp", "--", "--worker"],
                Mode::AcpServer { per_session: false },
            ),
            (&["agy", "models"], Mode::Command),
            (&["agy", "remote-control", "start"], Mode::Command),
            (&["agy", "--", "acp"], Mode::Command),
            // A value option without its value is not understood.
            (&["agy", "--model"], Mode::Command),
            // Windows gives no arguments for a process whose command line
            // it cannot read, and a list the scan cut may hide a subcommand.
            (&[], Mode::Unknown),
            (
                &vec!["--dangerously-skip-permissions"; crate::platform::MAX_ARGUMENTS][..],
                Mode::Unknown,
            ),
        ] {
            assert_eq!(mode(&args(line)), expected, "{line:?}");
        }
    }

    #[test]
    fn a_home_is_the_data_directory_beneath_the_gemini_directory() {
        let user = Path::new("/home/synthetic");
        let home = |line: &[&str]| process_home(&args(line), Some(user));
        let default = user.join(".gemini").join("antigravity-cli");
        assert_eq!(home(&["agy"]), Some(default.clone()));
        // The CLI takes neither option.
        assert_eq!(
            home(&["agy", "--gemini-dir", "/elsewhere"]),
            Some(default.clone())
        );
        assert_eq!(
            home(&[
                "agy",
                "acp",
                "--gemini-dir",
                "/srv/profile",
                "--app-data-dir",
                "antigravity-acp"
            ]),
            Some(PathBuf::from("/srv/profile").join("antigravity-acp"))
        );
        assert_eq!(
            home(&["agy", "--gemini-dir", "/srv/profile", "acp"]),
            Some(PathBuf::from("/srv/profile").join("antigravity-cli"))
        );
        assert_eq!(
            home(&[
                "agy",
                "acp",
                "--worker",
                "--gemini_dir=.gemini",
                "--app_data_dir=antigravity-cli"
            ]),
            Some(default)
        );
        // Beneath, also when absolute.
        assert_eq!(
            home(&[
                "agy",
                "acp",
                "--gemini-dir=/srv/p",
                "--app-data-dir=/data/x"
            ]),
            Some(PathBuf::from("/srv/p").join("data").join("x"))
        );
        assert_eq!(process_home(&args(&["agy"]), None), None);
    }

    #[test]
    fn an_acp_session_is_named_after_the_program_that_started_its_server() {
        let name = |process: &ProcessInfo, processes: &[ProcessInfo]| surface(process, processes).0;
        let cli = process(10, &["agy"], Some((5, "pwsh.exe")));
        assert_eq!(name(&cli, &[]).as_deref(), Some("cli"));
        let server = process(20, &["agy", "acp"], Some((7, "T3 Code (Beta).exe")));
        let (named, source) = surface(&server, &[]);
        assert_eq!(named.as_deref(), Some("t3-code"));
        let source = source.unwrap();
        assert!(source.contains("\"T3 Code (Beta).exe\""), "{source}");
        let front = process(
            30,
            &["agy", "acp", "--process-per-session"],
            Some((8, "zed")),
        );
        let worker = process(31, &["agy", "acp", "--worker"], Some((30, "agy.exe")));
        let processes = [front, worker.clone()];
        assert_eq!(name(&worker, &processes).as_deref(), Some("zed"));
        // A server whose parent is not known, and a worker without its server.
        let orphan = process(40, &["agy", "acp"], None);
        assert_eq!(name(&orphan, &[]).as_deref(), Some("acp"));
        assert_eq!(name(&worker, &[]).as_deref(), Some("acp"));
        // A server created after the worker, within the same millisecond,
        // took over the PID of the worker's exited server: it is not the
        // worker's.
        let stray = process(33, &["agy", "acp", "--worker"], Some((34, "agy.exe")));
        let later = process(
            34,
            &["agy", "acp", "--process-per-session"],
            Some((8, "zed")),
        );
        assert_eq!(later.started_at_ms, stray.started_at_ms);
        assert_eq!(
            name(&stray, &[later, stray.clone()]).as_deref(),
            Some("acp")
        );
        assert_eq!(
            surface(&process(50, &["agy", "models"], None), &[]),
            (None, None)
        );
        // Arguments that could not be read tell nothing.
        let (unknown, why) = surface(&process(60, &[], Some((5, "pwsh.exe"))), &[]);
        assert_eq!(unknown, None);
        assert!(why.unwrap().contains("not known"));
    }

    fn summary(status: &str, not_fully_idle: bool, killed: bool) -> Summary {
        Summary {
            status: Some(status.into()),
            not_fully_idle: Some(not_fully_idle),
            killed: Some(killed),
            ..Summary::default()
        }
    }

    #[test]
    fn the_state_follows_the_newest_step_and_then_the_summary() {
        let step = |kind, status| {
            Ok(Some(Step {
                kind: Some(kind),
                status: Some(status),
            }))
        };
        let idle = summary("CASCADE_RUN_STATUS_IDLE", false, false);
        let running = summary("CASCADE_RUN_STATUS_RUNNING", true, false);
        let (state, _, tool) = activity(step(STEP_RUN_COMMAND, STEP_RUNNING), Some(&idle));
        assert_eq!(
            (state, tool.as_deref()),
            (Activity::Working, Some("run_command"))
        );
        assert_eq!(
            activity(step(15, STEP_RUNNING), Some(&idle)).0,
            Activity::Working
        );
        // A prompt with no answer yet: the summary says working within
        // about a second. Until then, or when the turn ended without an
        // answer, it says idle, which does not settle it.
        assert_eq!(
            activity(step(STEP_USER_INPUT, STEP_DONE), Some(&running)).0,
            Activity::Working
        );
        assert_eq!(
            activity(step(STEP_USER_INPUT, STEP_DONE), Some(&idle)).0,
            Activity::Unknown
        );
        assert_eq!(activity(step(15, STEP_DONE), Some(&idle)).0, Activity::Idle);
        let (state, source, _) = activity(Ok(None), Some(&idle));
        assert_eq!(state, Activity::Idle);
        assert!(source.contains("no steps yet"), "{source}");
        assert_eq!(
            activity(step(15, STEP_DONE), Some(&running)).0,
            Activity::Working
        );
        // agy 1.5.14 reports this between two model calls of a turn.
        let between = summary("CASCADE_RUN_STATUS_IDLE", true, false);
        assert_eq!(
            activity(step(15, STEP_DONE), Some(&between)).0,
            Activity::Working
        );
        // What is not understood, or was never observed, stays unknown.
        let killed = summary("CASCADE_RUN_STATUS_RUNNING", true, true);
        let canceling = summary("CASCADE_RUN_STATUS_CANCELING", true, false);
        let busy = summary("CASCADE_RUN_STATUS_BUSY", true, false);
        for (step, summary) in [
            (step(15, 7), Some(&idle)),
            (Err(Unread::Failed), Some(&idle)),
            (step(15, STEP_DONE), None),
            (step(15, STEP_DONE), Some(&killed)),
            (step(15, STEP_DONE), Some(&canceling)),
            (step(15, STEP_DONE), Some(&busy)),
        ] {
            assert_eq!(activity(step, summary).0, Activity::Unknown);
        }
    }

    #[test]
    fn a_workspace_uri_is_a_local_path() {
        assert_eq!(
            uri_path("file:///C:/Users/synthetic/My%20Project").as_deref(),
            Some("C:\\Users\\synthetic\\My Project")
        );
        assert_eq!(
            uri_path("file:///home/synthetic/project").as_deref(),
            Some("/home/synthetic/project")
        );
        assert_eq!(uri_path("file://server/share"), None);
        assert_eq!(uri_path("https://example.invalid/x"), None);
        assert_eq!(uri_path("file:///bad%zz"), None);
    }

    /// A home as agy 1.5.14 lays it out, with only the tables and columns
    /// TTAM reads.
    struct Fixture {
        _dir: tempfile::TempDir,
        home: Home,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("antigravity-cli");
            fs::create_dir_all(path.join("conversations")).unwrap();
            database::fixture(path.join("conversation_summaries.db"))
                .execute_batch(
                    "CREATE TABLE conversation_summaries (
                        conversation_id text, title text NOT NULL DEFAULT '',
                        status text NOT NULL DEFAULT '', workspace_uris text NOT NULL,
                        agent_name text NOT NULL DEFAULT '',
                        parent_conversation_id text NOT NULL DEFAULT '',
                        not_fully_idle numeric NOT NULL DEFAULT false,
                        killed numeric NOT NULL DEFAULT false,
                        PRIMARY KEY (conversation_id));",
                )
                .unwrap();
            Self {
                _dir: dir,
                home: Home {
                    label: "antigravity-cli".into(),
                    path,
                    origin: crate::model::Origin::Named,
                },
            }
        }

        fn database(&self, id: &str) -> Connection {
            database::fixture(
                self.home
                    .path
                    .join("conversations")
                    .join(format!("{id}.db")),
            )
        }

        /// A conversation with its summary row: status, not fully idle,
        /// parent and title.
        fn conversation(&self, id: &str, summary: Option<(&str, bool, &str, &str)>) {
            self.database(id)
                .execute_batch(
                    "CREATE TABLE steps (idx integer, step_type integer NOT NULL DEFAULT 0,
                        status integer NOT NULL DEFAULT 0, PRIMARY KEY (idx));",
                )
                .unwrap();
            if let Some((status, busy, parent, title)) = summary {
                database::fixture(self.home.path.join("conversation_summaries.db"))
                    .execute(
                        "INSERT INTO conversation_summaries (conversation_id, title, status,
                            workspace_uris, parent_conversation_id, not_fully_idle)
                         VALUES (?1, ?2, ?3, '[\"file:///work/synthetic%20project\"]', ?4, ?5)",
                        params![id, title, status, parent, busy],
                    )
                    .unwrap();
            }
        }

        fn step(&self, id: &str, idx: i64, kind: i64, status: i64) {
            self.database(id)
                .execute(
                    "INSERT OR REPLACE INTO steps (idx, step_type, status) VALUES (?1, ?2, ?3)",
                    params![idx, kind, status],
                )
                .unwrap();
        }

        fn transcript(&self, id: &str, records: &[serde_json::Value]) {
            let logs = brain(&self.home.path, id).join("logs");
            fs::create_dir_all(&logs).unwrap();
            let mut text = String::new();
            for record in records {
                text.push_str(&record.to_string());
                text.push('\n');
            }
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(logs.join("transcript.jsonl"))
                .unwrap();
            std::io::Write::write_all(&mut file, text.as_bytes()).unwrap();
        }
    }

    fn planner(
        at: &str,
        input: u64,
        cached: u64,
        output: u64,
        tool: Option<&str>,
    ) -> serde_json::Value {
        let mut record = serde_json::json!({"step_index": 1, "source": "MODEL",
            "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": at,
            "model": "synthetic-flash", "input_tokens": input, "cache_read_tokens": cached,
            "output_tokens": output, "content": "Synthetic answer."});
        if let Some(tool) = tool {
            record["tool_calls"] =
                serde_json::json!([{"name": tool, "args": {"CommandLine": "x"}}]);
        }
        record
    }

    fn owner(id: &str, process: &ProcessInfo) -> SessionOwner {
        SessionOwner {
            session_id: id.into(),
            owner: process.key,
            evidence: crate::platform::ANTIGRAVITY_OWNER.into(),
            rollout_path: None,
        }
    }

    #[test]
    fn a_row_whose_steps_database_is_not_in_wal_mode_says_so() {
        let f = Fixture::new();
        f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_RUNNING", true, "", "")));
        // The same steps table in a database in rollback-journal mode.
        let path = f.home.path.join("conversations").join(format!("{ROOT}.db"));
        fs::remove_file(&path).unwrap();
        let _ = fs::remove_file(path.with_extension("db-wal"));
        let _ = fs::remove_file(path.with_extension("db-shm"));
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE steps (idx integer, step_type integer NOT NULL DEFAULT 0,
                    status integer NOT NULL DEFAULT 0, PRIMARY KEY (idx));
                 INSERT INTO steps VALUES (0, 15, 3);",
            )
            .unwrap();
        let cli = process(4100, &["agy"], Some((90, "pwsh.exe")));
        let result = AntigravityCollector::new().collect(
            &f.home,
            std::slice::from_ref(&cli),
            &Missed::default(),
            &[owner(ROOT, &cli)],
        );
        let row = &result.agents[0];
        assert_eq!(row.activity, Activity::Unknown);
        assert!(
            row.activity_source.contains("not in a mode TTAM reads"),
            "{}",
            row.activity_source
        );
    }

    /// agy 1.5.14 can create a CLI's conversation before any prompt, and
    /// writes its first step, the user's input, with the first prompt, and
    /// a transcript record per step. A subagent exists because of a prompt,
    /// so a summary row that names a parent shows one too.
    #[test]
    fn a_step_a_turn_in_the_transcript_or_a_named_parent_shows_a_prompt() {
        let f = Fixture::new();
        f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
        f.conversation(CHILD, Some(("CASCADE_RUN_STATUS_IDLE", false, ROOT, "")));
        f.conversation(THIRD, None);
        let cli = process(4100, &["agy"], Some((90, "pwsh.exe")));
        let mut collector = AntigravityCollector::new();
        let owners = [owner(ROOT, &cli), owner(CHILD, &cli), owner(THIRD, &cli)];
        let mut collect = || {
            let result = collector.collect(
                &f.home,
                std::slice::from_ref(&cli),
                &Missed::default(),
                &owners,
            );
            result
                .agents
                .into_iter()
                .map(|a| (a.conversation.session_id.clone(), a.prompt))
                .collect::<HashMap<_, _>>()
        };
        let seen = collect();
        assert_eq!(
            (&seen[ROOT], &seen[CHILD]),
            (
                &Prompt::NotSeen(vec![
                    "steps: shows none".into(),
                    "transcript: none found".into(),
                    "summary: names no parent".into(),
                ]),
                &Prompt::Seen
            )
        );
        f.step(ROOT, 0, STEP_USER_INPUT, STEP_DONE);
        assert_eq!(collect()[ROOT], Prompt::Seen);
        // Summaries that cannot be read name no parent.
        fs::write(
            f.home.path.join("conversation_summaries.db"),
            "not a database",
        )
        .unwrap();
        assert_ne!(collect()[CHILD], Prompt::Seen);
        // Neither can steps that cannot be read, but the transcript can.
        fs::write(
            f.home
                .path
                .join("conversations")
                .join(format!("{THIRD}.db")),
            "not a database",
        )
        .unwrap();
        f.transcript(
            THIRD,
            &[serde_json::json!({"type": "CONVERSATION_HISTORY", "status": "DONE"})],
        );
        assert_eq!(
            collect()[THIRD],
            Prompt::NotSeen(vec![
                "steps: not read (the steps database could not be read)".into(),
                "transcript: shows no user input or model reply in what was read".into(),
                "summary: not read (the summaries could not be read)".into(),
            ])
        );
        f.transcript(
            THIRD,
            &[serde_json::json!({"type": "PLANNER_RESPONSE", "status": "DONE"})],
        );
        assert_eq!(collect()[THIRD], Prompt::Seen);
    }

    #[test]
    fn a_live_conversation_and_its_subagent_show_with_state_model_and_context() {
        let f = Fixture::new();
        f.conversation(
            ROOT,
            Some(("CASCADE_RUN_STATUS_RUNNING", true, "", "Synthetic task")),
        );
        f.conversation(CHILD, Some(("CASCADE_RUN_STATUS_IDLE", false, ROOT, "")));
        f.step(ROOT, 0, STEP_USER_INPUT, STEP_DONE);
        f.step(ROOT, 1, 15, STEP_DONE);
        f.step(ROOT, 2, STEP_RUN_COMMAND, STEP_RUNNING);
        f.step(CHILD, 0, 15, STEP_DONE);
        f.transcript(
            ROOT,
            &[planner(
                "2026-11-22T05:41:38Z",
                2_000,
                9_000,
                40,
                Some("run_command"),
            )],
        );
        let subagents = brain(&f.home.path, ROOT).join("subagents");
        fs::create_dir_all(&subagents).unwrap();
        fs::write(
            subagents.join(format!("{CHILD}.json")),
            serde_json::json!({"conversationId": CHILD, "state": "SUBAGENT_STATE_RUNNING",
                "subagentDescriptor": {"role": "Reviewer"}})
            .to_string(),
        )
        .unwrap();
        let cli = process(4100, &["agy"], Some((90, "pwsh.exe")));
        let mut collector = AntigravityCollector::new();
        let owners = [owner(ROOT, &cli), owner(CHILD, &cli)];
        let result = collector.collect(
            &f.home,
            std::slice::from_ref(&cli),
            &Missed::default(),
            &owners,
        );
        assert_eq!(result.agents.len(), 2, "{:?}", result.diagnostics);
        let row = |id: &str| {
            result
                .agents
                .iter()
                .find(|a| a.conversation.session_id == id)
                .unwrap()
        };
        let (root, child) = (row(ROOT), row(CHILD));
        assert_eq!(root.activity, Activity::Working);
        assert_eq!(root.last_tool.as_deref(), Some("run_command"));
        assert_eq!(root.name, "Synthetic task");
        assert_eq!(root.project.as_deref(), Some("/work/synthetic project"));
        assert_eq!(root.surface.as_deref(), Some("cli"));
        assert_eq!(root.model.as_deref(), Some("synthetic-flash"));
        assert_eq!(root.usage.context_tokens, Some(11_000));
        // No source records a capacity.
        assert_eq!(root.usage.context_capacity, None);
        assert_eq!(root.usage.output_since_start, Some(0));
        assert_eq!(root.liveness, Liveness::Confirmed);
        assert_eq!(child.parent_id.as_deref(), Some(root.id.as_str()));
        assert_eq!(child.agent_type.as_deref(), Some("Reviewer"));
        assert_eq!(child.activity, Activity::Idle);
        assert_eq!(child.name, "synthetic project");
        assert!(result.unchecked_parents.is_empty() && result.unobserved_parents.is_empty());
        assert!(
            result
                .verdicts
                .iter()
                .all(|v| v.status == VerdictStatus::Shown)
        );

        // The tool ends and the model answers: idle, and the new output is
        // counted.
        f.step(ROOT, 3, 15, STEP_DONE);
        database::fixture(f.home.path.join("conversation_summaries.db"))
            .execute(
                "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE',
                    not_fully_idle = 0 WHERE conversation_id = ?1",
                [ROOT],
            )
            .unwrap();
        f.transcript(
            ROOT,
            &[planner("2026-11-22T05:41:52Z", 2_300, 9_100, 56, None)],
        );
        let result = collector.collect(
            &f.home,
            std::slice::from_ref(&cli),
            &Missed::default(),
            &owners[..1],
        );
        let root = &result.agents[0];
        assert_eq!(root.activity, Activity::Idle);
        assert_eq!(root.usage.context_tokens, Some(11_400));
        assert_eq!(root.usage.output_since_start, Some(56));
        assert_eq!(root.last_tool.as_deref(), Some("run_command"));
    }

    #[test]
    fn a_conversation_without_a_live_owner_has_no_row() {
        let f = Fixture::new();
        f.conversation(QUIET, Some(("CASCADE_RUN_STATUS_RUNNING", true, "", "")));
        let gone = process(4200, &["agy"], None);
        let mut collector = AntigravityCollector::new();
        // Its process exited: the RUNNING summary proves nothing.
        let result = collector.collect(&f.home, &[], &Missed::default(), &[owner(QUIET, &gone)]);
        assert!(result.agents.is_empty());
        assert_eq!(result.verdicts[0].status, VerdictStatus::Rejected);
    }

    #[test]
    fn a_parent_that_cannot_be_read_leaves_the_row_unchecked() {
        let f = Fixture::new();
        f.conversation(QUIET, None);
        let server = process(4300, &["agy", "acp"], Some((91, "T3 Code (Beta).exe")));
        let mut collector = AntigravityCollector::new();
        let result = collector.collect(
            &f.home,
            std::slice::from_ref(&server),
            &Missed::default(),
            &[owner(QUIET, &server)],
        );
        let row = &result.agents[0];
        assert_eq!(row.surface.as_deref(), Some("t3-code"));
        assert_eq!(row.activity, Activity::Unknown);
        assert_eq!(result.unchecked_parents, std::slice::from_ref(&row.id));
        // Before its first prompt the conversation has no transcript.
        assert_eq!(row.model, None);
        assert_eq!(row.usage.context_tokens, None);
        // The server's own folder is not its session's.
        assert_eq!(row.project, None);
        assert_eq!(row.name, "Antigravity 1a2b3c4d");
        // The CLI's is.
        let cli = process(4301, &["agy"], None);
        let result = collector.collect(
            &f.home,
            std::slice::from_ref(&cli),
            &Missed::default(),
            &[owner(QUIET, &cli)],
        );
        assert_eq!(result.agents[0].name, "from-cwd");
        // A process whose arguments could not be read keeps its proven row,
        // and its surface and its folder are not known.
        let unread = process(4302, &[], None);
        let result = collector.collect(
            &f.home,
            std::slice::from_ref(&unread),
            &Missed::default(),
            &[owner(QUIET, &unread)],
        );
        let row = &result.agents[0];
        assert_eq!(
            (row.surface.as_deref(), row.project.as_deref()),
            (None, None)
        );
        assert!(
            row.surface_source
                .as_deref()
                .is_some_and(|why| why.contains("not known"))
        );
    }

    #[test]
    fn a_session_served_by_an_acp_server_has_no_start_of_the_server() {
        let f = Fixture::new();
        f.conversation(QUIET, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
        let mut collector = AntigravityCollector::new();
        let row = |collector: &mut AntigravityCollector, process: &ProcessInfo| {
            let result = collector.collect(
                &f.home,
                std::slice::from_ref(process),
                &Missed::default(),
                &[owner(QUIET, process)],
            );
            result.agents.into_iter().next().unwrap()
        };
        // A server may have run for an hour before the client opened this
        // conversation in it, and another process may have begun it after
        // the server started: its first record dates neither.
        f.transcript(
            QUIET,
            &[planner("2026-11-22T05:41:38Z", 1_000, 0, 10, None)],
        );
        let served = row(&mut collector, &process(4600, &["agy", "acp"], None));
        assert_eq!(served.started_at_ms, None);
        assert!(
            served.notes.iter().any(|n| n.contains("uptime is unknown")),
            "{:?}",
            served.notes
        );
        // A worker runs this one session, and the CLI opens its
        // conversation as it starts.
        for line in [&["agy", "acp", "--worker"][..], &["agy"]] {
            let own = row(&mut collector, &process(4601, line, None));
            assert_eq!(own.started_at_ms, Some(1_000), "{line:?}");
        }
    }

    /// Records of a step that is no model call, together longer than one
    /// pass reads.
    fn filler(at: &str) -> Vec<serde_json::Value> {
        let content = "x".repeat(1024);
        (0..=MAX_APPEND / 1024)
            .map(|n| {
                serde_json::json!({"step_index": n + 2, "type": "GENERIC", "status": "DONE",
                    "created_at": at, "content": content})
            })
            .collect()
    }

    #[test]
    fn a_skipped_stretch_leaves_model_and_context_unknown_until_a_later_call() {
        let f = Fixture::new();
        f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
        f.transcript(
            ROOT,
            &[planner(
                "2026-11-22T05:41:38Z",
                1_000,
                0,
                10,
                Some("run_command"),
            )],
        );
        let cli = process(4700, &["agy"], None);
        let owners = [owner(ROOT, &cli)];
        let mut collector = AntigravityCollector::new();
        let mut collect = || {
            collector
                .collect(
                    &f.home,
                    std::slice::from_ref(&cli),
                    &Missed::default(),
                    &owners,
                )
                .agents
                .remove(0)
        };
        let first = collect();
        assert_eq!(first.usage.context_tokens, Some(1_000));
        // A newer call, then more than a pass reads: the newer call is in
        // the stretch skipped.
        let mut newer = planner("2026-11-22T05:42:00Z", 5_000, 0, 20, None);
        newer["model"] = "synthetic-pro".into();
        f.transcript(ROOT, &[newer]);
        f.transcript(ROOT, &filler("2026-11-22T05:42:10Z"));
        let skipped = collect();
        assert_eq!(
            (
                skipped.model,
                skipped.usage.context_tokens,
                skipped.last_tool
            ),
            (None, None, None)
        );
        assert!(
            skipped
                .notes
                .iter()
                .any(|n| n.contains("skipped") && n.contains("model")),
            "{:?}",
            skipped.notes
        );
        // A call read after the skip settles them again.
        f.transcript(ROOT, &[planner("2026-11-22T05:43:00Z", 7_000, 0, 30, None)]);
        let settled = collect();
        assert_eq!(settled.model.as_deref(), Some("synthetic-flash"));
        assert_eq!(settled.usage.context_tokens, Some(7_000));
        assert!(
            !settled.notes.iter().any(|n| n.contains("model")),
            "{:?}",
            settled.notes
        );
    }

    #[test]
    fn a_transcript_left_unread_this_pass_leaves_its_fields_unknown() {
        let f = Fixture::new();
        // More rows than one pass's byte budget reads a full stretch of.
        let ids: Vec<String> = (0..=BYTE_BUDGET / MAX_APPEND)
            .map(|n| format!("1a2b3c4d-0000-4000-8000-3{n:011}"))
            .collect();
        for id in &ids {
            f.conversation(id, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
            f.transcript(id, &[planner("2026-11-22T05:41:38Z", 1_000, 0, 10, None)]);
        }
        let cli = process(5300, &["agy"], None);
        let owners: Vec<SessionOwner> = ids.iter().map(|id| owner(id, &cli)).collect();
        let mut collector = AntigravityCollector::new();
        let mut collect = || {
            collector.collect(
                &f.home,
                std::slice::from_ref(&cli),
                &Missed::default(),
                &owners,
            )
        };
        let first = collect();
        assert!(
            first
                .agents
                .iter()
                .all(|a| a.usage.context_tokens == Some(1_000))
        );
        let newer = timestamp("2026-11-22T05:42:10Z");
        for id in &ids {
            f.transcript(id, &filler("2026-11-22T05:42:10Z"));
        }
        let unread = |agent: &Agent| agent.notes.iter().any(|n| n.contains("later pass"));
        let second = collect();
        let left: Vec<&Agent> = second.agents.iter().filter(|a| unread(a)).collect();
        assert!(!left.is_empty(), "{:?}", second.diagnostics);
        for agent in &left {
            assert_eq!(
                (
                    &agent.model,
                    agent.usage.context_tokens,
                    &agent.last_tool,
                    agent.last_activity_ms
                ),
                (&None, None, &None, None)
            );
        }
        // The next pass reads where the row's read stopped.
        let third = collect();
        assert!(third.agents.iter().all(|a| !unread(a)));
        assert!(third.agents.iter().all(|a| a.last_activity_ms == newer));
        // A read that fails.
        let logs = brain(&f.home.path, &ids[0]).join("logs");
        fs::remove_file(logs.join("transcript.jsonl")).unwrap();
        fs::create_dir(logs.join("transcript.jsonl")).unwrap();
        let failed = collect();
        let row = failed
            .agents
            .iter()
            .find(|a| a.conversation.session_id == ids[0])
            .unwrap();
        assert_eq!((row.model.as_deref(), row.last_activity_ms), (None, None));
        assert!(
            row.notes.iter().any(|n| n.contains("could not be read")),
            "{:?}",
            row.notes
        );
    }

    #[test]
    fn a_transcript_that_is_gone_leaves_its_fields_unknown() {
        let f = Fixture::new();
        f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
        let cli = process(5400, &["agy"], None);
        let mut collector = AntigravityCollector::new();
        let mut collect = || {
            collector
                .collect(
                    &f.home,
                    std::slice::from_ref(&cli),
                    &Missed::default(),
                    &[owner(ROOT, &cli)],
                )
                .agents
                .remove(0)
        };
        let missing = |agent: &Agent| agent.notes.iter().any(|n| n.contains("missing"));
        // Before its first prompt there is none, which is no loss.
        let before = collect();
        assert!(!missing(&before), "{:?}", before.notes);
        f.transcript(
            ROOT,
            &[planner(
                "2026-11-22T05:41:38Z",
                1_000,
                0,
                10,
                Some("run_command"),
            )],
        );
        let read = collect();
        assert_eq!(read.model.as_deref(), Some("synthetic-flash"));
        fs::remove_file(
            brain(&f.home.path, ROOT)
                .join("logs")
                .join("transcript.jsonl"),
        )
        .unwrap();
        let gone = collect();
        assert_eq!(
            (
                gone.model.as_deref(),
                gone.usage.context_tokens,
                gone.last_tool.as_deref(),
                gone.last_activity_ms
            ),
            (None, None, None, None)
        );
        assert!(missing(&gone), "{:?}", gone.notes);
    }

    #[test]
    fn output_since_start_survives_a_pass_without_the_row() {
        let f = Fixture::new();
        f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
        f.transcript(ROOT, &[planner("2026-11-22T05:41:38Z", 1_000, 0, 10, None)]);
        let server = process(4800, &["agy", "acp"], None);
        let processes = std::slice::from_ref(&server);
        let owners = [owner(ROOT, &server)];
        let mut collector = AntigravityCollector::new();
        let seen = collector.collect(&f.home, processes, &Missed::default(), &owners);
        assert_eq!(seen.agents[0].usage.output_since_start, Some(0));
        // agy lets the idle conversation's database go: no row this pass.
        assert!(
            collector
                .collect(&f.home, processes, &Missed::default(), &[])
                .agents
                .is_empty()
        );
        f.transcript(ROOT, &[planner("2026-11-22T05:45:00Z", 2_000, 0, 54, None)]);
        let back = collector.collect(&f.home, processes, &Missed::default(), &owners);
        assert_eq!(back.agents[0].usage.output_since_start, Some(54));
        // The record dates it.
        let written = &back.output_written[&back.agents[0].id];
        for (at, tokens) in [("06:45:59", 54), ("06:46:00", 0)] {
            let at_ms = timestamp(&format!("2026-11-22T{at}Z")).unwrap();
            assert_eq!(written.hour(at_ms), (tokens, None));
        }
        // One without a time was written at any time since the last reading.
        let mut undated = planner("", 2_000, 0, 7, None);
        undated.as_object_mut().unwrap().remove("created_at");
        f.transcript(ROOT, &[undated]);
        let later = collector.collect(&f.home, processes, &Missed::default(), &owners);
        assert_eq!(later.agents[0].usage.output_since_start, Some(61));
        let written = &later.output_written[&later.agents[0].id];
        let at_ms = timestamp("2026-11-22T05:46:00Z").unwrap();
        assert_eq!(written.hour(at_ms), (0, Some(0)));
        // Half a record is no reading, which waits for the rest.
        let path = brain(&f.home.path, ROOT).join("logs/transcript.jsonl");
        let line = planner("2026-11-22T05:47:00Z", 2_000, 0, 9, None).to_string() + "\n";
        for (part, tokens) in [(&line[..50], None), (&line[50..], Some(9))] {
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            std::io::Write::write_all(&mut file, part.as_bytes()).unwrap();
            let pass = collector.collect(&f.home, processes, &Missed::default(), &owners);
            let written = pass.output_written.get(&pass.agents[0].id);
            let at_ms = timestamp("2026-11-22T05:47:00Z").unwrap();
            assert_eq!(written.map(|written| written.hour(at_ms).0), tokens);
        }
    }

    #[test]
    fn output_since_start_survives_a_pass_that_missed_the_process() {
        let f = Fixture::new();
        f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
        f.transcript(ROOT, &[planner("2026-11-22T05:41:38Z", 1_000, 0, 10, None)]);
        let server = process(4810, &["agy", "acp"], None);
        let processes = std::slice::from_ref(&server);
        let owners = [owner(ROOT, &server)];
        let none = Missed::default();
        // A scan that could not read the process's creation identity, and
        // one that took no inventory at all.
        for (n, missed) in [Missed::Pids([server.key.pid].into()), Missed::All]
            .into_iter()
            .enumerate()
        {
            let at = |minute: usize| format!("2026-11-22T06:{:02}:00Z", 10 * n + minute);
            let mut collector = AntigravityCollector::new();
            collector.collect(&f.home, processes, &none, &owners);
            f.transcript(ROOT, &[planner(&at(1), 2_000, 0, 54, None)]);
            let seen = collector.collect(&f.home, processes, &none, &owners);
            assert_eq!(seen.agents[0].usage.output_since_start, Some(54));
            assert!(
                collector
                    .collect(&f.home, &[], &missed, &[])
                    .agents
                    .is_empty()
            );
            f.transcript(ROOT, &[planner(&at(2), 3_000, 0, 7, None)]);
            let back = collector.collect(&f.home, processes, &none, &owners);
            assert_eq!(
                back.agents[0].usage.output_since_start,
                Some(61),
                "{missed:?}"
            );
        }
    }

    #[test]
    fn output_since_start_is_unknown_for_a_row_whose_reading_was_let_go() {
        let f = Fixture::new();
        f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
        let server = process(4900, &["agy", "acp"], None);
        let processes = std::slice::from_ref(&server);
        let mut collector = AntigravityCollector::new();
        collector.collect(
            &f.home,
            processes,
            &Missed::default(),
            &[owner(ROOT, &server)],
        );
        // More conversations come and go than are remembered while absent.
        let others: Vec<SessionOwner> = (0..=MAX_ABSENT)
            .map(|n| owner(&format!("1a2b3c4d-0000-4000-8000-1{n:011}"), &server))
            .collect();
        for owners in others.chunks(MAX_SESSIONS) {
            collector.collect(&f.home, processes, &Missed::default(), owners);
        }
        collector.collect(&f.home, processes, &Missed::default(), &[]);
        let back = collector.collect(
            &f.home,
            processes,
            &Missed::default(),
            &[owner(ROOT, &server)],
        );
        let row = &back.agents[0];
        assert_eq!(row.usage.output_since_start, None);
        assert!(
            row.notes.iter().any(|n| n.contains("Output since start")),
            "{:?}",
            row.notes
        );
        // A conversation the process opens later cannot be told from one
        // that was let go, so its count is unknown too.
        let new = "1a2b3c4d-0000-4000-8000-200000000000";
        let fresh = collector.collect(
            &f.home,
            processes,
            &Missed::default(),
            &[owner(new, &server)],
        );
        assert_eq!(fresh.agents[0].usage.output_since_start, None);
        // Another process's conversations keep theirs.
        let other = process(4901, &["agy", "acp"], None);
        let elsewhere = collector.collect(
            &f.home,
            &[server.clone(), other.clone()],
            &Missed::default(),
            &[owner(new, &other)],
        );
        assert_eq!(elsewhere.agents[0].usage.output_since_start, Some(0));
    }

    #[test]
    fn output_since_start_counts_a_transcript_that_began_after_the_row_was_seen() {
        let f = Fixture::new();
        f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
        let cli = process(4500, &["agy"], None);
        let owners = [owner(ROOT, &cli)];
        let mut collector = AntigravityCollector::new();
        let seen = collector.collect(
            &f.home,
            std::slice::from_ref(&cli),
            &Missed::default(),
            &owners,
        );
        assert_eq!(seen.agents[0].usage.output_since_start, Some(0));
        f.transcript(
            ROOT,
            &[planner("2026-11-22T05:41:38Z", 10_996, 0, 54, None)],
        );
        let after = collector.collect(
            &f.home,
            std::slice::from_ref(&cli),
            &Missed::default(),
            &owners,
        );
        assert_eq!(after.agents[0].usage.output_since_start, Some(54));
    }

    #[test]
    fn up_counts_from_the_session_s_own_start_not_from_a_process_that_serves_more() {
        let f = Fixture::new();
        f.conversation(ROOT, Some(("CASCADE_RUN_STATUS_RUNNING", true, "", "")));
        f.conversation(CHILD, Some(("CASCADE_RUN_STATUS_RUNNING", true, ROOT, "")));
        f.conversation(QUIET, Some(("CASCADE_RUN_STATUS_IDLE", false, ROOT, "")));
        let prompt = |at: &str| {
            serde_json::json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT",
                "status": "DONE", "created_at": at, "content": "Synthetic prompt."})
        };
        f.transcript(ROOT, &[prompt("2026-11-22T05:00:00Z")]);
        // Longer than the first read's tail, which starts after its first
        // record.
        let calls: Vec<_> = (0..400)
            .map(|_| planner("2026-11-22T05:45:00Z", 2_000, 9_000, 40, None))
            .collect();
        f.transcript(CHILD, &[prompt("2026-11-22T05:40:00Z")]);
        f.transcript(CHILD, &calls);
        let at = |text: &str| timestamp(text).unwrap();
        let up = |process: &ProcessInfo| {
            let owners = [
                owner(ROOT, process),
                owner(CHILD, process),
                owner(QUIET, process),
            ];
            let result = AntigravityCollector::new().collect(
                &f.home,
                std::slice::from_ref(process),
                &Missed::default(),
                &owners,
            );
            [ROOT, CHILD, QUIET].map(|id| {
                result
                    .agents
                    .iter()
                    .find(|a| a.conversation.session_id == id)
                    .unwrap()
                    .started_at_ms
            })
        };
        let mut server = process(4600, &["agy", "acp"], Some((92, "T3 Code (Beta).exe")));
        server.started_at_ms = at("2026-11-22T04:00:00Z");
        // Nothing dates when the server took up a conversation it serves,
        // which another process may have begun. A subagent begins in the
        // process that runs it, and one with no transcript yet has no start
        // on record.
        assert_eq!(up(&server), [None, Some(at("2026-11-22T05:40:00Z")), None]);
        // A subagent whose first record may be older than its process,
        // whose start Linux knows to within a tick and a second.
        server.started_at_ms = at("2026-11-22T05:39:59Z");
        server.start_uncertainty_ms = 2_000;
        assert_eq!(up(&server)[1], None);
        // A CLI runs its own conversation from its start, before any prompt.
        let mut cli = process(4601, &["agy"], None);
        cli.started_at_ms = at("2026-11-22T04:00:00Z");
        assert_eq!(
            up(&cli),
            [
                Some(at("2026-11-22T04:00:00Z")),
                Some(at("2026-11-22T05:40:00Z")),
                None
            ]
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    use crate::platform::tests::Holder;

    /// A holder as the scan gives an `agy` CLI.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn agy(holder: &Holder) -> ProcessInfo {
        let key = holder.key();
        ProcessInfo {
            key,
            executable: "C:\\tools\\agy.exe".into(),
            ..process(key.pid, &["agy"], None)
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_cli_that_let_its_database_go_is_found_by_its_presence_lock() {
        let f = Fixture::new();
        let home = Home {
            label: f.home.label.clone(),
            path: fs::canonicalize(&f.home.path).unwrap(),
            origin: crate::model::Origin::Named,
        };
        // agy closed the idle conversation's database, which removed its
        // -wal and -shm, and keeps the lock open.
        f.conversation(QUIET, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
        f.step(QUIET, 0, 15, STEP_DONE);
        let presence = home.path.join("presence");
        fs::create_dir_all(&presence).unwrap();
        let lock = presence.join(format!("{QUIET}.lock"));
        fs::write(&lock, b"").unwrap();
        // A lock that no process holds any more, as a clean exit leaves it.
        fs::write(presence.join(format!("{ROOT}.lock")), b"").unwrap();
        let holder = Holder::start(&[&lock]);
        let cli = agy(&holder);
        let mut collector = AntigravityCollector::new();
        let owners = collector.owners(
            &home,
            std::slice::from_ref(&cli),
            &Missed::default(),
            &AtomicBool::new(false),
        );
        assert_eq!(owners.owners.len(), 1, "{:?}", owners.diagnostics);
        assert_eq!(owners.owners[0].session_id, QUIET);
        assert_eq!(
            owners.owners[0].evidence,
            crate::platform::ANTIGRAVITY_LOCK_OWNER
        );
        let result = collector.collect(
            &home,
            std::slice::from_ref(&cli),
            &Missed::default(),
            &owners.owners,
        );
        assert_eq!(result.agents.len(), 1);
        assert_eq!(result.agents[0].activity, Activity::Idle);
        // Reading the closed database created nothing beside it.
        let conversations = home.path.join("conversations");
        assert!(!conversations.join(format!("{QUIET}.db-wal")).exists());
        assert!(!conversations.join(format!("{QUIET}.db-shm")).exists());

        // A process that started after the lock was written reopened it,
        // as a resumed conversation does: found while it is remembered...
        let mut resumed = cli.clone();
        resumed.provider_home = Some(crate::model::ProcessHome::Resolved(home.path.clone()));
        resumed.started_at_ms = crate::model::now_ms() + 60_000;
        let stop = AtomicBool::new(false);
        let again = collector.owners(
            &home,
            std::slice::from_ref(&resumed),
            &Missed::default(),
            &stop,
        );
        assert_eq!(again.owners.len(), 1);
        // ...and not asked about by a monitor that never saw it, which says
        // so.
        let fresh =
            AntigravityCollector::new().owners(&home, &[resumed], &Missed::default(), &stop);
        assert!(fresh.owners.is_empty());
        assert!(
            fresh
                .diagnostics
                .iter()
                .any(|d| d.message.contains("1 agy CLI process holds none")),
            "{:?}",
            fresh.diagnostics
        );
    }

    /// An empty file at `path`, last written `ago` before now.
    fn written(path: &Path, ago: Duration) {
        let file = File::create(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - ago)
            .unwrap();
    }

    /// The kernel's answers when `holds` names the process that holds each
    /// held file, and every other file is held by none; each file asked is
    /// recorded in `asked`.
    fn kernel<'a>(
        holds: &'a [(&'a Path, ProcessKey)],
        asked: &'a std::cell::RefCell<Vec<PathBuf>>,
    ) -> impl FnOnce(&[PathBuf], &[ProcessKey]) -> crate::platform::FileOwners + 'a {
        move |files, _| {
            asked.borrow_mut().extend_from_slice(files);
            crate::platform::FileOwners {
                answers: files
                    .iter()
                    .map(|file| crate::platform::Holders {
                        owners: holds
                            .iter()
                            .filter(|(held, _)| held == file)
                            .map(|(_, key)| *key)
                            .collect(),
                        complete: true,
                    })
                    .collect(),
                ..Default::default()
            }
        }
    }

    #[test]
    fn a_leftover_lock_does_not_hide_the_database_that_is_held() {
        let f = Fixture::new();
        let conversations = f.home.path.join("conversations");
        let presence = f.home.path.join("presence");
        fs::create_dir_all(&presence).unwrap();
        let database = conversations.join(format!("{ROOT}.db"));
        fs::write(&database, b"").unwrap();
        fs::write(conversations.join(format!("{ROOT}.db-wal")), b"").unwrap();
        // A forced stop of a CLI left this conversation's lock.
        fs::write(presence.join(format!("{ROOT}.lock")), b"").unwrap();
        let cli = process(5000, &["agy"], None);
        let processes = std::slice::from_ref(&cli);
        let holds = [(database.as_path(), cli.key)];
        let mut collector = AntigravityCollector::new();
        let shown: Vec<usize> = (0..4)
            .map(|_| {
                let asked = Default::default();
                collector
                    .owners_with(&f.home, processes, kernel(&holds, &asked))
                    .owners
                    .len()
            })
            .collect();
        assert_eq!(shown, [1, 1, 1, 1]);
    }

    #[test]
    fn a_lock_held_by_another_process_does_not_stand_in_for_the_database() {
        let f = Fixture::new();
        let conversations = f.home.path.join("conversations");
        let presence = f.home.path.join("presence");
        fs::create_dir_all(&presence).unwrap();
        let database = conversations.join(format!("{ROOT}.db"));
        fs::write(&database, b"").unwrap();
        fs::write(conversations.join(format!("{ROOT}.db-wal")), b"").unwrap();
        let lock = presence.join(format!("{ROOT}.lock"));
        fs::write(&lock, b"").unwrap();
        let loads = process(5000, &["agy"], None);
        let locks = process(5001, &["agy"], None);
        let processes = [loads.clone(), locks.clone()];
        let holds = [(database.as_path(), loads.key), (lock.as_path(), locks.key)];
        let mut collector = AntigravityCollector::new();
        for pass in 0..4 {
            let asked = Default::default();
            let owners = collector
                .owners_with(&f.home, &processes, kernel(&holds, &asked))
                .owners;
            assert!(
                owners
                    .iter()
                    .any(|o| o.owner == loads.key
                        && o.evidence == crate::platform::ANTIGRAVITY_OWNER),
                "pass {pass}: {owners:?}"
            );
        }
    }

    #[test]
    fn a_lock_stands_in_for_its_database_only_while_its_last_answer_was_whole() {
        let f = Fixture::new();
        let conversations = f.home.path.join("conversations");
        let presence = f.home.path.join("presence");
        fs::create_dir_all(&presence).unwrap();
        let database = conversations.join(format!("{ROOT}.db"));
        fs::write(&database, b"").unwrap();
        fs::write(conversations.join(format!("{ROOT}.db-wal")), b"").unwrap();
        let lock = presence.join(format!("{ROOT}.lock"));
        fs::write(&lock, b"").unwrap();
        let cli = process(5200, &["agy"], None);
        let other = process(5201, &["agy"], None);
        let processes = [cli.clone(), other.clone()];
        let mut collector = AntigravityCollector::new();
        // The CLI holds both: from then on its lock stands in for its
        // database.
        let both = [(database.as_path(), cli.key), (lock.as_path(), cli.key)];
        let mut asked = Default::default();
        for _ in 0..3 {
            asked = Default::default();
            collector.owners_with(&f.home, &processes, kernel(&both, &asked));
        }
        assert!(!asked.borrow().contains(&database), "{:?}", asked.borrow());
        // A question about the lock that got no answer.
        collector.owners_with(&f.home, &processes, |files, _| {
            crate::platform::FileOwners {
                answers: vec![crate::platform::Holders::default(); files.len()],
                failed: files.len(),
                ..Default::default()
            }
        });
        // Another process holds the database now, which the earlier answer
        // about the lock cannot tell.
        let moved = [(database.as_path(), other.key), (lock.as_path(), cli.key)];
        let asked = Default::default();
        let owners = collector
            .owners_with(&f.home, &processes, kernel(&moved, &asked))
            .owners;
        assert!(asked.borrow().contains(&database), "{:?}", asked.borrow());
        assert!(owners.iter().any(|o| o.owner == other.key), "{owners:?}");
    }

    #[test]
    fn an_unanswered_question_is_not_taken_for_nobody_holding_the_file() {
        let f = Fixture::new();
        let conversations = f.home.path.join("conversations");
        let database = conversations.join(format!("{ROOT}.db"));
        fs::write(&database, b"").unwrap();
        fs::write(conversations.join(format!("{ROOT}.db-wal")), b"").unwrap();
        let mut cli = process(5100, &["agy"], None);
        cli.provider_home = Some(crate::model::ProcessHome::Resolved(f.home.path.clone()));
        let mut collector = AntigravityCollector::new();
        let asked = Default::default();
        let holds = [(database.as_path(), cli.key)];
        let first =
            collector.owners_with(&f.home, std::slice::from_ref(&cli), kernel(&holds, &asked));
        assert_eq!(first.owners.len(), 1);
        // The holder's identity could not be read again after the question.
        let unanswered = collector.owners_with(&f.home, std::slice::from_ref(&cli), |files, _| {
            crate::platform::FileOwners {
                answers: vec![crate::platform::Holders::default(); files.len()],
                unverified: 1,
                ..Default::default()
            }
        });
        assert!(unanswered.owners.is_empty());
        let notes: Vec<&str> = unanswered
            .diagnostics
            .iter()
            .map(|d| d.message.as_str())
            .collect();
        assert!(!notes.iter().any(|n| n.contains("holds none")), "{notes:?}");
        assert!(
            notes.iter().any(|n| n.contains("could not be verified")),
            "{notes:?}"
        );
        // Nor does explain say that the CLI holds none.
        let present = std::slice::from_ref(&f.home);
        let reason = super::super::Sessions::unowned(
            &collector,
            &cli,
            present,
            present,
            &mut crate::homes::Looks::default(),
        )
        .unwrap()
        .reason;
        assert!(!reason.contains("without an open"), "{reason}");
        assert!(reason.contains("could not be verified"), "{reason}");
        // Still asked as a held file, also once its -wal is older than
        // every agy process.
        cli.started_at_ms = crate::model::now_ms() + 60_000;
        let asked = Default::default();
        let again =
            collector.owners_with(&f.home, std::slice::from_ref(&cli), kernel(&holds, &asked));
        assert!(asked.borrow().contains(&database), "{:?}", asked.borrow());
        assert_eq!(again.owners.len(), 1);
        // A pass that answered for every file may say that a CLI holds none.
        let asked = Default::default();
        collector.owners_with(&f.home, std::slice::from_ref(&cli), kernel(&[], &asked));
        let reason = super::super::Sessions::unowned(
            &collector,
            &cli,
            present,
            present,
            &mut crate::homes::Looks::default(),
        )
        .unwrap()
        .reason;
        assert!(reason.contains("without an open"), "{reason}");
    }

    /// [`kernel`] whose every answer may miss a holder.
    fn partial_kernel<'a>(
        holds: &'a [(&'a Path, ProcessKey)],
        asked: &'a std::cell::RefCell<Vec<PathBuf>>,
    ) -> impl FnOnce(&[PathBuf], &[ProcessKey]) -> crate::platform::FileOwners + 'a {
        move |files, candidates| {
            let mut found = kernel(holds, asked)(files, candidates);
            for answer in &mut found.answers {
                answer.complete = false;
            }
            found.unverified = 1;
            found
        }
    }

    #[test]
    fn a_holder_set_that_may_miss_a_holder_is_not_taken_for_all_of_them() {
        let f = Fixture::new();
        let conversations = f.home.path.join("conversations");
        let presence = f.home.path.join("presence");
        fs::create_dir_all(&presence).unwrap();
        let database = conversations.join(format!("{ROOT}.db"));
        fs::write(&database, b"").unwrap();
        fs::write(conversations.join(format!("{ROOT}.db-wal")), b"").unwrap();
        let lock = presence.join(format!("{ROOT}.lock"));
        fs::write(&lock, b"").unwrap();
        let mut cli = process(5400, &["agy"], None);
        cli.provider_home = Some(crate::model::ProcessHome::Resolved(f.home.path.clone()));
        let mut other = process(5401, &["agy"], None);
        other.provider_home = Some(crate::model::ProcessHome::Resolved(f.home.path.clone()));
        let processes = [cli.clone(), other.clone()];
        let holds = [(database.as_path(), cli.key), (lock.as_path(), cli.key)];
        let mut collector = AntigravityCollector::new();
        // The holder found is shown, and the pass says that another may hide.
        for pass in 0..3 {
            let asked = Default::default();
            let found = collector.owners_with(&f.home, &processes, partial_kernel(&holds, &asked));
            assert!(
                asked.borrow().contains(&database),
                "pass {pass}: two lists that may miss a holder stand in for the database"
            );
            assert!(found.owners.iter().all(|o| o.owner == cli.key));
            assert!(!found.owners.is_empty());
            assert!(
                found
                    .diagnostics
                    .iter()
                    .any(|d| d.message.contains("could not be verified")),
                "pass {pass}: {:?}",
                found.diagnostics
            );
            let present = std::slice::from_ref(&f.home);
            let reason = super::super::Sessions::unowned(
                &collector,
                &other,
                present,
                present,
                &mut crate::homes::Looks::default(),
            )
            .unwrap()
            .reason;
            assert!(reason.contains("could not be verified"), "{reason}");
        }
    }

    #[test]
    fn a_live_conversation_listed_after_a_pass_of_entries_is_found() {
        let f = Fixture::new();
        let conversations = f.home.path.join("conversations");
        // Leftovers of forced stops long ago, more than a pass reads, sort
        // before the live conversation.
        let leftovers = MAX_ENTRIES * 2;
        for n in 0..leftovers {
            written(
                &conversations.join(format!("00000000-0000-4000-8000-{n:012}.db-wal")),
                Duration::from_secs(3_600),
            );
        }
        let live = "ffffffff-0000-4000-8000-000000000001";
        let database = conversations.join(format!("{live}.db"));
        fs::write(&database, b"").unwrap();
        fs::write(conversations.join(format!("{live}.db-wal")), b"").unwrap();
        let mut cli = process(5200, &["agy"], None);
        cli.started_at_ms = crate::model::now_ms() - 60_000;
        let holds = [(database.as_path(), cli.key)];
        let mut collector = AntigravityCollector::new();
        let bound = 2 * (leftovers + 2).div_ceil(MAX_ENTRIES);
        let found = (0..bound).any(|_| {
            let asked = Default::default();
            !collector
                .owners_with(&f.home, std::slice::from_ref(&cli), kernel(&holds, &asked))
                .owners
                .is_empty()
        });
        assert!(found, "not found within {bound} passes");
    }

    #[test]
    fn every_conversation_file_is_asked_about_when_more_qualify_than_a_pass_keeps() {
        let f = Fixture::new();
        let conversations = f.home.path.join("conversations");
        // Conversations begun since the agy process started, more than a
        // pass keeps, sorting before the live one.
        let others = 2 * MAX_ENTRIES;
        for n in 0..others {
            let name = format!("00000000-0000-4000-8000-{n:012}.db-wal");
            fs::write(conversations.join(name), b"").unwrap();
        }
        let live = "ffffffff-0000-4000-8000-000000000001";
        let database = conversations.join(format!("{live}.db"));
        fs::write(&database, b"").unwrap();
        fs::write(conversations.join(format!("{live}.db-wal")), b"").unwrap();
        let mut cli = process(5500, &["agy"], None);
        cli.started_at_ms = crate::model::now_ms() - 60_000;
        let holds = [(database.as_path(), cli.key)];
        let mut collector = AntigravityCollector::new();
        // The listing comes round to a file within the passes its entries
        // and the files waiting before it take, and a waiting file is asked
        // about within the passes those before it take.
        let entries = others + 2;
        let asked_per_pass = (ASKED_PER_PASS / 4).max(1);
        let bound = 2 * (entries.div_ceil(MAX_ENTRIES) + entries.div_ceil(asked_per_pass))
            + MAX_ENTRIES.div_ceil(asked_per_pass);
        let (mut found, mut noted) = (false, false);
        for _ in 0..bound {
            let asked = Default::default();
            let result =
                collector.owners_with(&f.home, std::slice::from_ref(&cli), kernel(&holds, &asked));
            noted |= result.diagnostics.iter().any(|d| {
                d.message
                    .contains("Not every conversation file was asked about")
            });
            found |= !result.owners.is_empty();
        }
        assert!(found, "not found within {bound} passes");
        assert!(noted, "no coverage note says that coverage is incomplete");
    }

    #[test]
    fn the_coverage_note_promises_only_what_holds_for_a_folder_that_grows() {
        let f = Fixture::new();
        let conversations = f.home.path.join("conversations");
        let add = |from: usize, to: usize| {
            for n in from..to {
                let name = format!("00000000-0000-4000-8000-{n:012}.db-wal");
                fs::write(conversations.join(name), b"").unwrap();
            }
        };
        let mut cli = process(5600, &["agy"], None);
        cli.started_at_ms = crate::model::now_ms() - 60_000;
        let mut collector = AntigravityCollector::new();
        // A folder a whole read of which takes two passes, which then grows
        // tenfold.
        add(0, MAX_ENTRIES + 1);
        let mut asked_in: Vec<HashSet<PathBuf>> = Vec::new();
        let mut promises: Vec<(usize, usize, Vec<String>)> = Vec::new();
        let mut observed = false;
        for pass in 0..400 {
            if pass == 6 {
                add(MAX_ENTRIES + 1, 10 * MAX_ENTRIES);
            }
            let asked = Default::default();
            let result =
                collector.owners_with(&f.home, std::slice::from_ref(&cli), kernel(&[], &asked));
            asked_in.push(asked.into_inner().into_iter().collect());
            for note in result.diagnostics.iter().map(|d| d.message.as_str()) {
                observed |= note.contains("the last whole read of them took");
                let Some(promise) = note.split("asked about within ").nth(1) else {
                    continue;
                };
                let bound: usize = promise.split(' ').next().unwrap().parse().unwrap();
                let waiting = collector.waiting[&f.home.path].iter().cloned().collect();
                promises.push((pass, bound, waiting));
            }
        }
        assert!(observed, "no note says what a whole read took");
        if ASKED_PER_PASS < MAX_ENTRIES {
            assert!(promises.len() > 10, "{} promises", promises.len());
        }
        for (pass, bound, waiting) in promises {
            for name in waiting {
                let file = conversations.join(&name);
                let kept = asked_in
                    .iter()
                    .skip(pass + 1)
                    .take(bound)
                    .any(|asked| asked.contains(&file));
                let unchecked = pass + bound >= asked_in.len();
                assert!(
                    kept || unchecked,
                    "{name}, waiting after pass {pass}, not asked within {bound} passes"
                );
            }
        }
    }

    #[test]
    fn an_acp_server_that_holds_no_conversation_is_a_coverage_note() {
        let f = Fixture::new();
        let mut server = process(4400, &["agy", "acp"], Some((92, "zed")));
        server.provider_home = Some(crate::model::ProcessHome::Resolved(f.home.path.clone()));
        let mut collector = AntigravityCollector::new();
        let owners = collector.owners(
            &f.home,
            &[server],
            &Missed::default(),
            &AtomicBool::new(false),
        );
        assert!(owners.owners.is_empty());
        assert!(
            owners
                .diagnostics
                .iter()
                .any(|d| d.message.contains("agy acp process are not shown")),
            "{:?}",
            owners.diagnostics
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn an_acp_server_that_holds_a_conversation_may_still_hide_idle_ones() {
        let f = Fixture::new();
        let home = Home {
            label: f.home.label.clone(),
            path: fs::canonicalize(&f.home.path).unwrap(),
            origin: crate::model::Origin::Named,
        };
        let conversations = home.path.join("conversations");
        let database = conversations.join(format!("{ROOT}.db"));
        fs::write(&database, b"").unwrap();
        fs::write(conversations.join(format!("{ROOT}.db-wal")), b"").unwrap();
        let holder = Holder::start(&[&database]);
        let server = ProcessInfo {
            args: args(&["agy", "acp"]),
            provider_home: Some(crate::model::ProcessHome::Resolved(home.path.clone())),
            ..agy(&holder)
        };
        let owners = AntigravityCollector::new().owners(
            &home,
            &[server],
            &Missed::default(),
            &AtomicBool::new(false),
        );
        assert_eq!(owners.owners.len(), 1, "{:?}", owners.diagnostics);
        assert!(
            owners.diagnostics.iter().any(|d| d
                .message
                .contains("Idle sessions of 1 agy acp process are not shown")),
            "{:?}",
            owners.diagnostics
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn every_loaded_cli_conversation_stays_shown_when_its_files_overfill_a_pass() {
        let f = Fixture::new();
        let home = Home {
            label: f.home.label.clone(),
            path: fs::canonicalize(&f.home.path).unwrap(),
            origin: crate::model::Origin::Named,
        };
        let conversations = home.path.join("conversations");
        let presence = home.path.join("presence");
        fs::create_dir_all(&presence).unwrap();
        let id = |n: usize| format!("00000000-0000-4000-8000-{n:012}");
        // A database with its -wal and a lock each: more files than a pass
        // asks about, but fewer conversations.
        let count = ASKED_PER_PASS.min(40) * 5 / 8;
        let mut files = Vec::new();
        for n in 0..count {
            let database = conversations.join(format!("{}.db", id(n)));
            fs::write(&database, b"").unwrap();
            fs::write(conversations.join(format!("{}.db-wal", id(n))), b"").unwrap();
            let lock = presence.join(format!("{}.lock", id(n)));
            fs::write(&lock, b"").unwrap();
            files.extend([database, lock]);
        }
        let files: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
        let holder = Holder::start(&files);
        let processes = [agy(&holder)];
        let mut collector = AntigravityCollector::new();
        let stop = AtomicBool::new(false);
        let shown: Vec<usize> = (0..4)
            .map(|_| {
                collector
                    .owners(&home, &processes, &Missed::default(), &stop)
                    .owners
                    .len()
            })
            .collect();
        assert!(shown[1..].iter().all(|&n| n == count), "{count}: {shown:?}");
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_held_database_beyond_the_first_batch_is_found_and_stays_found() {
        let f = Fixture::new();
        let home = Home {
            label: f.home.label.clone(),
            path: fs::canonicalize(&f.home.path).unwrap(),
            origin: crate::model::Origin::Named,
        };
        let conversations = home.path.join("conversations");
        let id = |n: usize| format!("00000000-0000-4000-8000-{n:012}");
        // Leftovers of forced stops sort before the live conversation, and
        // a database without its -wal is never asked about.
        let count = ASKED_PER_PASS.min(40) + 4;
        for n in 0..count {
            fs::write(conversations.join(format!("{}.db", id(n))), b"").unwrap();
            fs::write(conversations.join(format!("{}.db-wal", id(n))), b"").unwrap();
        }
        let live = conversations.join(format!("{}.db", id(count - 1)));
        let closed = conversations.join(format!("{}.db", id(count)));
        fs::write(&closed, b"").unwrap();
        let holder = Holder::start(&[&live]);
        let other = Holder::start(&[&closed]);
        let processes = [agy(&holder), agy(&other)];
        let mut collector = AntigravityCollector::new();
        let stop = AtomicBool::new(false);
        let found: Vec<bool> = (0..4)
            .map(|_| {
                let owners = collector.owners(&home, &processes, &Missed::default(), &stop);
                assert!(
                    owners
                        .owners
                        .iter()
                        .all(|o| o.session_id == id(count - 1) && o.owner == processes[0].key)
                );
                !owners.owners.is_empty()
            })
            .collect();
        let first = found.iter().position(|found| *found).expect("found at all");
        assert!(first < count.div_ceil(ASKED_PER_PASS), "{found:?}");
        assert!(found[first..].iter().all(|found| *found), "{found:?}");
    }
}
