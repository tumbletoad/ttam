//! Cursor CLI sessions. A chat is live only while a process of the CLI holds
//! its store, `chats/<bucket>/<id>/store.db`, open (docs/design.md). The
//! chat's `meta.json` and its store only describe a chat whose owner was
//! found that way; neither proves one. The store proves a chat idle and never
//! working (docs/design.md says why). The Cursor IDE keeps its composers in a
//! database that its main process holds for every window at once, so nothing
//! ties a composer to a process, and none is shown.

use super::database::{self, Unread};
use super::held::{Held, Layout, Ownership, Sessions};
use crate::model::{
    Activity, Agent, Conversation, Diagnostic, Home, Liveness, Missed, ProcessInfo, ProcessKey,
    Provider, ProviderResult, RowKind, Usage, Verdict, VerdictStatus, now_ms,
};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MAX_SESSIONS: usize = 64;
#[cfg(not(test))]
const COLLECTION_BUDGET: Duration = Duration::from_millis(200);
/// Under a fully parallel test run a wall-clock budget would defer reads at
/// random.
#[cfg(test)]
const COLLECTION_BUDGET: Duration = Duration::from_secs(30);
/// The most of `meta.json`, and of the store's metadata row, that is read.
const MAX_META: u64 = 64 * 1024;
/// The largest root read: each message of the chat adds 34 bytes to it.
const MAX_ROOT: i64 = 4 * 1024 * 1024;
const MAX_MESSAGE: i64 = 256 * 1024;
/// Messages read back from the newest to find the newest answer.
const NEWEST_MESSAGES: usize = 4;
const MAX_TEXT: usize = 128;
/// A turn that was stopped looks like one that runs (docs/design.md).
pub(crate) const TURN_OPEN: &str = "the chat's store records no end of its newest turn, which runs, waits for you or was stopped without a record";
/// What a Cursor process without a row may still hold.
const NOT_FOUND: &str = "no chat store of this process was found; a CLI holds none before a new chat's first prompt, and a chat it resumed is looked for among the older chat stores and may not be found yet";
const RESUMED: &str =
    "limit: a chat that a Cursor CLI process resumed in place may not have been found";

/// How a process of the Cursor CLI runs, by its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The CLI with a chat: without a subcommand, interactive or in print
    /// mode, or with `agent`, `ls` or `resume`.
    Cli,
    /// `worker-server`, which the CLI starts beside itself and which holds
    /// no chat.
    Worker,
    /// `acp`, the Agent Client Protocol server, whose sessions are kept
    /// apart from the CLI's chats.
    Acp,
    /// A word that is a subcommand, such as `status`, or a one-word prompt,
    /// which only the CLI's own list of subcommands tells apart, or
    /// arguments not understood: the CLI with a chat or a command.
    Unclear,
    /// The arguments could not be read whole, so any of these.
    Unknown,
}

impl Mode {
    /// Whether a process in this mode may run a chat of the CLI.
    pub fn may_chat(self) -> bool {
        matches!(self, Mode::Cli | Mode::Unclear | Mode::Unknown)
    }
}

/// The CLI's options that take a value (read in its bundle, 2026.11.22).
const VALUE_OPTIONS: &[&str] = &[
    "add-dir",
    "agent-endpoint",
    "allowed-tools",
    "api-key",
    "background-shell-timeout",
    "base-url",
    "computer-use-coords",
    "conversation-group-id",
    "conversation-history-file",
    "exclude-tools",
    "format",
    "H",
    "harness",
    "header",
    "http-version",
    "local-agent-api-key",
    "min-version",
    "mode",
    "model",
    "output-format",
    "plugin-dir",
    "repo-endpoint",
    "repo-http-version",
    "sandbox",
    "statsig-overrides",
    "system-prompt",
    "workspace",
    "worktree-base",
];
/// Its options whose value is optional: they take the next argument unless
/// it is an option.
const OPTIONAL_VALUE: &[&str] = &["resume", "w", "worktree"];

/// Whether a script runtime's script, lowercase with `/`, is the CLI's:
/// `cursor-agent/versions/<version>/index.js`, the version as the CLI's
/// launcher accepts it (`2026.11.22-e9042b2`, or with a build time
/// `2026.11.22-08-40-04-e9042b2`).
pub fn is_cli_script(script: &str) -> bool {
    let Some(rest) = script.strip_suffix("/index.js") else {
        return false;
    };
    let Some((parent, version)) = rest.rsplit_once('/') else {
        return false;
    };
    let digits = |part: &str, min: usize, max: usize| {
        (min..=max).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit())
    };
    let Some((date, rest)) = version.split_once('-') else {
        return false;
    };
    let date: Vec<&str> = date.split('.').collect();
    let mut rest: Vec<&str> = rest.split('-').collect();
    let commit = rest.pop().unwrap_or_default();
    parent.ends_with("/cursor-agent/versions")
        && matches!(date[..], [y, m, d] if digits(y, 4, 4) && digits(m, 1, 2) && digits(d, 1, 2))
        && (rest.is_empty()
            || matches!(rest[..], [h, m, s] if [h, m, s].iter().all(|p| digits(p, 2, 2))))
        && !commit.is_empty()
        && commit
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// An option's name, without its dashes and an `=value`, and whether the
/// value was inline.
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
    let Some(script) = crate::platform::runtime_script(args) else {
        return Mode::Unknown;
    };
    let start = args
        .iter()
        .position(|arg| arg == script)
        .map_or(0, |n| n + 1);
    let mut args = args[start..].iter().peekable();
    while let Some(arg) = args.next() {
        // Only prompt words follow.
        if arg == "--" {
            return Mode::Cli;
        }
        match option(arg) {
            Some((_, true)) => {}
            Some((name, false)) if VALUE_OPTIONS.contains(&name) => {
                if args.next().is_none() {
                    return Mode::Unclear;
                }
            }
            Some((name, false)) if OPTIONAL_VALUE.contains(&name) => {
                args.next_if(|next| option(next).is_none());
            }
            Some(_) => {}
            None => {
                return match arg.as_str() {
                    "agent" | "ls" | "resume" => Mode::Cli,
                    "worker-server" => Mode::Worker,
                    "acp" => Mode::Acp,
                    word if word.starts_with(|c: char| c.is_ascii_lowercase())
                        && word
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') =>
                    {
                        Mode::Unclear
                    }
                    // The first words of a prompt.
                    _ => Mode::Cli,
                };
            }
        }
    }
    Mode::Cli
}

/// A process label as the helpers list and kill show it.
pub fn label(process: &ProcessInfo) -> &'static str {
    match mode(&process.args) {
        Mode::Cli => "Cursor CLI",
        Mode::Worker => "Cursor worker server",
        Mode::Acp => "Cursor ACP server",
        Mode::Unclear => "Cursor CLI or command",
        Mode::Unknown => "Cursor process",
    }
}

/// The directory a CLI keeps its chats in, before it is resolved, from its
/// `CURSOR_CONFIG_DIR` and `XDG_CONFIG_HOME`: `None` for the default,
/// `~/.cursor`. An empty value is not set.
pub fn config_dir(config: Option<&OsStr>, xdg: Option<&OsStr>) -> Option<OsString> {
    fn set(value: Option<&OsStr>) -> Option<&OsStr> {
        value.filter(|value| !value.is_empty())
    }
    set(config)
        .map(OsStr::to_os_string)
        .or_else(|| set(xdg).map(|xdg| Path::new(xdg).join("cursor").into_os_string()))
}

/// The note on a row whose process's arguments do not tell whether it is
/// the CLI with a chat, which leaves its surface and start unknown.
fn mode_note(mode: Mode) -> Option<&'static str> {
    match mode {
        Mode::Cli | Mode::Worker | Mode::Acp => None,
        Mode::Unclear => Some(
            "Its process's first word may be a subcommand or a one-word prompt, so whether it is the Cursor CLI with a chat is not known, and with it the surface and when it took up this chat.",
        ),
        Mode::Unknown => Some(
            "Its process's arguments could not be read, so whether it is the Cursor CLI with a chat is not known, and with it the surface and when it took up this chat.",
        ),
    }
}

/// A folder of `chats/`: the MD5 of the working directory, in hex.
fn bucket(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn text(value: &str) -> Option<String> {
    let value: String = crate::model::clean_text(value.trim())
        .chars()
        .take(MAX_TEXT)
        .collect();
    (!value.is_empty()).then_some(value)
}

/// A chat's `meta.json`, as far as it is read.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    cwd: Option<String>,
    title: Option<String>,
    is_subagent: Option<bool>,
}

/// `None` when it is missing, larger than [`MAX_META`] or not understood.
fn read_meta(dir: &Path) -> Option<Meta> {
    // The reads of the chat before this one answered.
    crate::watch::progress();
    let file = File::open(dir.join("meta.json")).ok()?;
    if file.metadata().ok()?.len() > MAX_META {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_META).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The store's own metadata, row `0` of `meta`, hex-encoded JSON.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoreMeta {
    latest_root_blob_id: Option<String>,
}

/// A message of the chat, as far as it is read: never its text.
#[derive(Deserialize)]
struct Message {
    role: Option<String>,
    #[serde(default)]
    content: Content,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Content {
    Parts(Vec<Part>),
    Other(serde::de::IgnoredAny),
}

impl Default for Content {
    fn default() -> Self {
        Self::Parts(Vec::new())
    }
}

#[derive(Deserialize)]
struct Part {
    #[serde(rename = "providerOptions")]
    options: Option<Options>,
}

#[derive(Deserialize)]
struct Options {
    cursor: Option<CursorOptions>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CursorOptions {
    model_name: Option<String>,
}

impl Message {
    /// The model a part of the message names: Cursor names it on the
    /// reasoning part of an answer.
    fn model(&self) -> Option<String> {
        let Content::Parts(parts) = &self.content else {
            return None;
        };
        parts.iter().rev().find_map(|part| {
            let cursor = part.options.as_ref()?.cursor.as_ref()?;
            cursor.model_name.as_deref().and_then(text)
        })
    }
}

/// What a chat's store says of its newest turn.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Turn {
    /// Nothing that TTAM could read, or that holds together.
    #[default]
    Unread,
    /// The root has no record of a run.
    Unrecorded,
    Open,
    Ended {
        at_ms: u64,
    },
}

impl Turn {
    /// Of the root's record of its newest run. It proves an end only with a
    /// time at which that run can have ended.
    fn of(run: &[u8]) -> Self {
        let (mut status, mut start, mut end) = (0, 0, 0);
        for (number, value) in fields(run).unwrap_or_default() {
            match (number, value) {
                (2, Field::Varint(n)) => status = n,
                (3, Field::Varint(at)) => start = at,
                (4, Field::Varint(at)) => end = at,
                (2..=4, _) => return Self::Unread,
                _ => {}
            }
        }
        match status {
            1 => Self::Open,
            // Completed, failed or interrupted.
            2..=4 if start > 0 && (start..=now_ms()).contains(&end) => Self::Ended { at_ms: end },
            _ => Self::Unread,
        }
    }

    /// Why the row has the state it has.
    fn source(self) -> &'static str {
        match self {
            Self::Unread => {
                "TTAM could not tell from the chat's store whether its newest turn has ended"
            }
            Self::Unrecorded => {
                "the chat's store has no record of its turns: an older Cursor CLI writes none"
            }
            Self::Open => TURN_OPEN,
            Self::Ended { .. } => "the chat's store records the end of its newest turn",
        }
    }
}

/// What a chat's store said.
#[derive(Debug, Default)]
struct Store {
    /// The store names a root TTAM could read.
    root: bool,
    /// Tokens of the context, and the window, as the root records them.
    context: Option<(u64, u64)>,
    turn: Turn,
    /// The model the newest answer names.
    model: Option<String>,
    /// The reader stopped at a message it could not read, which may be a
    /// newer answer that names another model.
    unread_message: bool,
}

/// A protobuf field's value, as far as it is read.
enum Field<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed,
}

fn varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *bytes.get(*at)?;
        *at += 1;
        let bits = u64::from(byte & 0x7f);
        // Of the tenth byte only one bit fits.
        if bits << shift >> shift != bits {
            return None;
        }
        value |= bits << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

/// The fields of a protobuf message, by number; `None` when it is not one.
fn fields(bytes: &[u8]) -> Option<Vec<(u64, Field<'_>)>> {
    let mut at = 0;
    let mut out = Vec::new();
    while at < bytes.len() {
        let key = u32::try_from(varint(bytes, &mut at)?).ok()?;
        let number = u64::from(key >> 3);
        if number == 0 {
            return None;
        }
        let value = match key & 7 {
            0 => Field::Varint(varint(bytes, &mut at)?),
            1 | 5 => {
                at = at.checked_add(if key & 7 == 1 { 8 } else { 4 })?;
                Field::Fixed
            }
            2 => {
                let len = usize::try_from(varint(bytes, &mut at)?).ok()?;
                let end = at.checked_add(len)?;
                let value = bytes.get(at..end)?;
                at = end;
                Field::Bytes(value)
            }
            _ => return None,
        };
        out.push((number, value));
    }
    (at == bytes.len()).then_some(out)
}

/// The root of a chat as the store keeps it: field 1 lists its messages by
/// blob ID, field 4 holds the assistant message whose tool call is pending,
/// which can outlast the turn, and field 5 the context, with the tokens in
/// its field 1 and the window in its field 2 (observed with the CLI
/// 2026.11.22). Field 52 is the record of the newest run that moved the root,
/// with its status in its field 2, its start in its field 3 and its end in its
/// field 4 (observed with the CLI 2026.12.15).
struct Root<'a> {
    messages: Vec<&'a [u8]>,
    in_flight: Option<&'a [u8]>,
    context: Option<(u64, u64)>,
    turn: Turn,
}

fn root(bytes: &[u8]) -> Option<Root<'_>> {
    let mut root = Root {
        messages: Vec::new(),
        in_flight: None,
        context: None,
        turn: Turn::Unrecorded,
    };
    for (number, value) in fields(bytes)? {
        match (number, value) {
            (1, Field::Bytes(id)) if id.len() == 32 => root.messages.push(id),
            (4, Field::Bytes(message)) => root.in_flight = Some(message),
            (5, Field::Bytes(context)) => {
                let (mut used, mut window) = (None, None);
                for (number, value) in fields(context)? {
                    match (number, value) {
                        (1, Field::Varint(n)) => used = Some(n),
                        (2, Field::Varint(n)) => window = Some(n),
                        _ => {}
                    }
                }
                root.context = used.zip(window);
            }
            (52, Field::Bytes(run)) => root.turn = Turn::of(run),
            _ => {}
        }
    }
    Some(root)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|n| u8::from_str_radix(text.get(n..n + 2)?, 16).ok())
        .collect()
}

/// A blob's ID: the SHA-256 of its bytes, in hex.
fn blob_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn read_store(path: &Path, deadline: Instant) -> Result<Store, Unread> {
    database::read(path, deadline, |conn| {
        let mut store = Store::default();
        let meta: Option<String> = conn
            .query_row(
                "SELECT CASE WHEN typeof(value)='text' AND length(value) <= ?1 THEN value END
                 FROM meta WHERE key = '0'",
                [MAX_META as i64],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let Some(meta) = meta
            .as_deref()
            .and_then(unhex)
            .and_then(|bytes| serde_json::from_slice::<StoreMeta>(&bytes).ok())
        else {
            return Ok(store);
        };
        let blob = |id: &str, max: i64| -> rusqlite::Result<Option<Vec<u8>>> {
            conn.query_row(
                "SELECT CASE WHEN typeof(data)='blob' AND length(data) <= ?2 THEN data END
                 FROM blobs WHERE id = ?1",
                params![id, max],
                |row| row.get(0),
            )
            .optional()
            .map(Option::flatten)
        };
        let Some(id) = meta.latest_root_blob_id.filter(|id| blob_id(id)) else {
            return Ok(store);
        };
        let id = id.to_ascii_lowercase();
        let Some(bytes) = blob(&id, MAX_ROOT)? else {
            return Ok(store);
        };
        let Some(root) = root(&bytes) else {
            return Ok(store);
        };
        store.root = true;
        store.context = root.context;
        store.turn = root.turn;
        // The CLI stores a prompt before it moves the root, so what came after
        // the root is a newer turn.
        if matches!(root.turn, Turn::Ended { .. }) {
            let newer: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM blobs
                 WHERE rowid > (SELECT rowid FROM blobs WHERE id = ?1))",
                [&id],
                |row| row.get(0),
            )?;
            if newer {
                store.turn = Turn::Open;
            }
        }
        if let Some(raw) = root.in_flight {
            match serde_json::from_slice::<Message>(raw) {
                Ok(message) => store.model = message.model(),
                Err(_) => store.unread_message = true,
            }
            return Ok(store);
        }
        for id in root.messages.iter().rev().take(NEWEST_MESSAGES) {
            let role = blob(&hex(id), MAX_MESSAGE)?
                .and_then(|data| serde_json::from_slice::<Message>(&data).ok())
                .and_then(|message| Some((message.role.clone()?, message)));
            let Some((role, message)) = role else {
                store.unread_message = true;
                break;
            };
            if role == "assistant" {
                store.model = message.model();
                break;
            }
        }
        Ok(store)
    })
}

/// The decision on a Cursor process that owns no row and holds no chat
/// store TTAM found. `not_read` is where it keeps its chats when the pass
/// did not read that home (see [`crate::providers::home_not_read`]).
fn unowned(process: &ProcessInfo, present: &[Home], not_read: Option<String>) -> Verdict {
    let label = label(process);
    let elsewhere = process
        .home()
        .filter(|path| !crate::homes::listed(present, path));
    let (status, reason) = match (mode(&process.args), elsewhere) {
        (Mode::Cli, Some(path)) => (
            VerdictStatus::Unknown,
            match not_read {
                Some(home) => format!("{label} that keeps its chats {home}"),
                None => format!(
                    "{label} that keeps its chats in {}, which is not collected",
                    crate::wire::display_path(path)
                ),
            },
        ),
        (Mode::Cli, None) => (VerdictStatus::Unknown, format!("{label}: {NOT_FOUND}")),
        (Mode::Worker, _) => (VerdictStatus::Rejected, label.to_owned()),
        (Mode::Acp, _) => (
            VerdictStatus::Unknown,
            format!("{label}: the sessions of the CLI's ACP mode are not read"),
        ),
        (Mode::Unclear, _) => (
            VerdictStatus::Unknown,
            format!(
                "{label} whose first word may be a subcommand or a one-word prompt: {NOT_FOUND}"
            ),
        ),
        (Mode::Unknown, _) => (
            VerdictStatus::Unknown,
            format!("{label} whose arguments could not be read: {NOT_FOUND}"),
        ),
    };
    Verdict::new(Provider::Cursor, "process", status, reason).process(process.key)
}

#[derive(Default)]
pub struct CursorCollector {
    homes: HashMap<PathBuf, Sessions>,
}

/// A chat lives in `chats/<bucket>/<id>/`, and its store is asked about only
/// with its `-wal` beside it, which a clean exit removes.
const LAYOUT: Layout = Layout {
    provider: "Cursor",
    dir: "chats",
    folder: bucket,
    held: "store.db",
    sign: "store.db-wal",
    session: "chat",
    file: "chat store",
    evidence: crate::platform::CURSOR_OWNER,
};

impl CursorCollector {
    pub fn new() -> Self {
        Self::default()
    }

    /// The rows of the homes the pass reads, with `ask` telling which
    /// candidates hold the files. A home that could not be looked at keeps
    /// what was found in it, so a chat store found held is asked about first
    /// again once the home is read.
    fn collect_homes(
        &mut self,
        homes: &crate::homes::PassHomes,
        processes: &[ProcessInfo],
        stop: &AtomicBool,
        mut ask: impl FnMut(&[PathBuf], &[ProcessKey]) -> crate::platform::FileOwners,
    ) -> Vec<(String, ProviderResult)> {
        self.homes.retain(|path, _| {
            homes
                .read
                .iter()
                .chain(&homes.unknown)
                .any(|home| &home.path == path)
        });
        // What `unowned` reads is this pass's, also of a home the pass stops
        // before or does not read.
        for state in self.homes.values_mut() {
            state.holders.clear();
        }
        let mut results = Vec::with_capacity(homes.read.len());
        for home in &homes.read {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let subject = crate::watch::Subject::Home(Provider::Cursor, &home.label);
            let Some(result) = crate::watch::reading(subject, || {
                let ownership = self.owners_with(home, processes, &mut ask);
                if stop.load(Ordering::Relaxed) {
                    return None;
                }
                let mut result =
                    CursorCollector::collect(self, home, processes, &ownership.sessions);
                result.diagnostics.splice(0..0, ownership.diagnostics);
                Some(result)
            }) else {
                break;
            };
            results.push((home.id(Provider::Cursor), result));
        }
        results
    }

    /// The processes that run the home's chats, by the store each holds
    /// open. A forced stop leaves the `-wal`, and a CLI that resumes such a
    /// chat opens it in place without changing the folder.
    /// `ask` tells which candidates hold the files.
    pub(crate) fn owners_with(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        ask: impl FnOnce(&[PathBuf], &[ProcessKey]) -> crate::platform::FileOwners,
    ) -> Ownership {
        let mut result = Ownership::default();
        let source = format!("cursor:{}", home.label);
        let cursor: Vec<&ProcessInfo> = processes
            .iter()
            .filter(|p| crate::platform::provider_for_process(p) == Some(Provider::Cursor))
            .collect();
        // A worker or ACP server holds no chat of the CLI, so whatever store
        // it holds is no session.
        let chatting: Vec<&ProcessInfo> = cursor
            .iter()
            .copied()
            .filter(|p| mode(&p.args).may_chat())
            .collect();
        let ours = |p: &&ProcessInfo| {
            p.home()
                .is_some_and(|path| crate::homes::listed(std::slice::from_ref(home), path))
        };
        let plural = |n: usize| if n == 1 { ("", "s") } else { ("es", "") };
        let servers = cursor
            .iter()
            .filter(|p| ours(p) && mode(&p.args) == Mode::Acp)
            .count();
        if servers > 0 {
            let (es, _) = plural(servers);
            result.diagnostics.push(Diagnostic::info(
                &source,
                format!(
                    "Sessions of {servers} Cursor ACP process{es} are not shown: TTAM does not read the sessions of the CLI's ACP mode."
                ),
            ));
        }
        if chatting.is_empty() {
            return result;
        }
        let found = self.homes.entry(home.path.clone()).or_default().find(
            &LAYOUT,
            &home.path.join(LAYOUT.dir),
            &source,
            &chatting,
            |p| p.provider_home.is_none() || ours(&p),
            ask,
        );
        result.sessions = found.sessions;
        result.diagnostics.extend(found.diagnostics);
        let found_none =
            |p: &&ProcessInfo| !result.sessions.iter().any(|s| s.holders.contains(&p.key));
        let without = chatting
            .iter()
            .filter(|p| ours(p) && mode(&p.args) == Mode::Cli && found_none(p))
            .count();
        if without > 0 {
            let (es, s) = plural(without);
            result.diagnostics.push(Diagnostic::info(
                &source,
                format!(
                    "{without} Cursor CLI process{es} show{s} no chat. A CLI holds no chat store before a new chat's first prompt, and a chat it resumed is looked for among the older chat stores and may not be found yet."
                ),
            ));
        }
        result
    }

    /// The rows of the home's live chats, each shown through the first live
    /// process that holds its store.
    pub(crate) fn collect(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        stores: &[Held],
    ) -> ProviderResult {
        let mut out = ProviderResult::default();
        let source = format!("cursor:{}", home.label);
        let live: HashMap<ProcessKey, &ProcessInfo> =
            processes.iter().map(|p| (p.key, p)).collect();
        let limit = format!("live chat limit ({MAX_SESSIONS}) reached; not collected");
        let mut selected: Vec<(&Held, ProcessKey)> = Vec::new();
        let mut left_out = false;
        for held in stores {
            let first = held.holders.iter().copied().find(|k| live.contains_key(k));
            let limited = first.is_some() && selected.len() == MAX_SESSIONS;
            left_out |= limited;
            for &holder in &held.holders {
                let (status, reason) = if !live.contains_key(&holder) {
                    (
                        VerdictStatus::Rejected,
                        "owner no longer matches a live process creation identity",
                    )
                } else if limited {
                    (VerdictStatus::Unknown, limit.as_str())
                } else if Some(holder) != first {
                    (
                        VerdictStatus::Rejected,
                        "another process holds the same chat store",
                    )
                } else {
                    selected.push((held, holder));
                    continue;
                };
                out.verdict(
                    Verdict::new(Provider::Cursor, "session owner", status, reason)
                        .process(holder)
                        .session(held.id.clone())
                        .detail(held.evidence),
                );
            }
        }
        if left_out {
            out.diagnostics.push(Diagnostic::warning(
                &source,
                format!("More than {MAX_SESSIONS} live Cursor chats; the others are not shown."),
            ));
        }
        let state = self.homes.entry(home.path.clone()).or_default();
        state.holders = stores
            .iter()
            .flat_map(|held| held.holders.iter().copied())
            .filter(|key| live.contains_key(key))
            .collect();
        let home_id = home.id(Provider::Cursor);
        let deadline = Instant::now() + COLLECTION_BUDGET;
        for (held, holder) in selected {
            let process = live[&holder];
            let id = held.id.as_str();
            let dir = &held.dir;
            let conversation = Conversation::new(Provider::Cursor, home_id.clone(), id);
            let runs = mode(&process.args);
            let cli = runs == Mode::Cli;
            let mut agent = Agent {
                id: crate::wire::row_id(&conversation, holder, None),
                parent_id: None,
                kind: RowKind::Session,
                provider: Provider::Cursor,
                home_id: home_id.clone(),
                profile: home.label.clone(),
                conversation,
                child_id: None,
                liveness: Liveness::Confirmed,
                name: String::new(),
                owner: holder,
                shared_with: None,
                activity: Activity::Unknown,
                activity_source: Turn::Unread.source().into(),
                activity_since_ms: None,
                timeline: Vec::new(),
                evidence: held.evidence.into(),
                project: None,
                branch: None,
                worktree_of: None,
                surface: cli.then(|| "cli".into()),
                surface_source: cli.then(|| {
                    "Cursor CLI process with a chat: no subcommand, or agent, ls or resume".into()
                }),
                model: None,
                effort: None,
                version: None,
                agent_type: None,
                last_activity_ms: None,
                last_tool: None,
                // The CLI runs its chat from its start, a new one or the one
                // it resumed.
                started_at_ms: Some(process.started_at_ms).filter(|&at| cli && at > 0),
                usage: Usage::default(),
                notes: Vec::new(),
                prompt: crate::model::Prompt::Seen,
            };
            let meta = read_meta(dir);
            // Only the chat's own record names its folder: one CLI process
            // can hold chats of several folders. The path stays whole, as
            // the read of `meta.json` is bounded and a display cuts it.
            agent.project = meta
                .as_ref()
                .and_then(|m| m.cwd.as_deref())
                .map(|p| crate::model::clean_text(p.trim()))
                .filter(|p| !p.is_empty())
                .map(|p| crate::wire::strip_verbatim(&p));
            if meta.is_none() {
                agent.notes.push(
                    "The chat's meta.json could not be read, so its folder, title and whether it is a subagent's are unknown."
                        .into(),
                );
            }
            if Instant::now() >= deadline {
                out.diagnostics.push(Diagnostic::warning(
                    &source,
                    "Cursor metadata collection reached its time budget; remaining sessions have unknown metadata.",
                ));
                agent.notes.push(
                    "The chat's store was not read this pass, as Cursor metadata collection reached its time budget, so its model and context are unknown."
                        .into(),
                );
                out.incomplete = true;
            } else {
                match read_store(&dir.join("store.db"), deadline) {
                    Ok(store) if store.root => {
                        if store.unread_message {
                            agent.notes.push(
                                "A newer message of the chat's store could not be read, so its model is unknown."
                                    .into(),
                            );
                        }
                        agent.model = store.model;
                        agent.activity_source = store.turn.source().into();
                        if let Turn::Ended { at_ms } = store.turn {
                            agent.activity = Activity::Idle;
                            // The turn may be of a process before this one.
                            agent.activity_since_ms = Some(at_ms.max(process.started_at_ms));
                            agent.last_activity_ms = Some(at_ms);
                        }
                        if let Some((used, window)) = store.context {
                            agent.usage.context_tokens = Some(used);
                            agent.usage.context_source =
                                Some("Cursor chat store: the context tokens its root records".into());
                            if window > 0 {
                                agent.usage.context_capacity = Some(window);
                                agent.usage.context_capacity_source = Some(
                                    "Cursor chat store: the context window its root records".into(),
                                );
                            }
                        }
                    }
                    Ok(_) => agent.notes.push(
                        "The chat's store holds no root TTAM reads, so its model and context are unknown."
                            .into(),
                    ),
                    Err(_) => {
                        out.diagnostics.push(Diagnostic::info(
                            &source,
                            "A live Cursor chat's store could not be read this pass; its model and context are unknown.",
                        ));
                        agent.notes.push(
                            "The chat's store could not be read this pass, so its model and context are unknown."
                                .into(),
                        );
                    }
                }
            }
            if let Some(note) = mode_note(runs) {
                agent.notes.push(note.into());
            }
            // Cursor's own mark, which the CLI sets on the chat of a subagent
            // it runs; the parent it records was not observed.
            if meta.as_ref().and_then(|m| m.is_subagent) == Some(true) {
                agent.notes.push(
                    "Cursor marks this chat as a subagent's; its parent chat is not read, so it is shown as a root."
                        .into(),
                );
                out.unobserved_parents.push(agent.id.clone());
            }
            // Only a note: another process may hold the store and run the chat
            // while this one is suspended.
            if process.suspended {
                agent
                    .notes
                    .push("The process it is shown through is suspended.".into());
            }
            agent.name = meta
                .as_ref()
                .and_then(|m| m.title.as_deref().and_then(text))
                .or_else(|| {
                    agent
                        .project
                        .as_deref()
                        .and_then(|p| p.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next())
                        .and_then(text)
                })
                .unwrap_or_else(|| id.to_owned());
            let verdict = Verdict::new(
                Provider::Cursor,
                "session owner",
                VerdictStatus::Shown,
                "exact live process ownership",
            )
            .process(holder)
            .session(held.id.clone())
            .detail(held.evidence)
            .detail(format!("activity: {}", agent.activity_source))
            .detail(RESUMED)
            .row(agent.id.clone());
            out.verdict(crate::explain::row_details(verdict, &agent));
            out.agents.push(agent);
        }
        out
    }
}

impl super::Sessions for CursorCollector {
    fn collect(
        &mut self,
        homes: &crate::homes::PassHomes,
        processes: &mut [ProcessInfo],
        missed: &Missed,
        stop: &AtomicBool,
    ) -> Vec<(String, ProviderResult)> {
        self.collect_homes(homes, processes, stop, |files, candidates| {
            crate::platform::file_owners(files, candidates, missed, stop)
        })
    }

    fn unowned(
        &self,
        process: &ProcessInfo,
        listed: &[Home],
        present: &[Home],
        looks: &mut crate::homes::Looks,
    ) -> Option<Verdict> {
        // A holder without a row has a decision on the chat it holds.
        if self
            .homes
            .values()
            .any(|s| s.holders.contains(&process.key))
        {
            return None;
        }
        let not_read = crate::providers::home_not_read(process, listed, looks);
        Some(unowned(process, present, not_read))
    }

    fn forget(&mut self, home: &Path) {
        self.homes.remove(home);
    }
}

/// Chats as the CLI writes them, from invented values, for the tests and the
/// JSON samples. The CLI 2026.12.15 also records the newest run.
#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "it writes the provider's databases"
)]
pub(crate) mod fixture {
    use super::*;
    use serde_json::json;
    use std::fs;

    /// A chat as its store keeps it.
    pub(crate) struct Chat {
        pub messages: Vec<serde_json::Value>,
        /// The assistant message whose tool call is pending.
        pub in_flight: Option<serde_json::Value>,
        pub context: Option<(u64, u64)>,
        pub run: Option<Run>,
    }

    /// The record of the newest run that moved the root.
    #[derive(Clone, Default)]
    pub(crate) struct Run {
        pub record: Vec<u8>,
        /// A prompt was stored since.
        pub prompted: bool,
    }

    impl Run {
        pub(crate) fn new(status: u64, start: Option<u64>, end: Option<u64>) -> Self {
            let mut record = Vec::new();
            bytes_field(1, b"synthetic-run", &mut record);
            for (number, value) in [(2, Some(status)), (3, start), (4, end)] {
                if let Some(value) = value {
                    varint_into(number << 3, &mut record);
                    varint_into(value, &mut record);
                }
            }
            let prompted = false;
            Self { record, prompted }
        }
    }

    pub(crate) fn answer(model: &str) -> serde_json::Value {
        json!({"role": "assistant", "id": "m", "content": [
            {"type": "reasoning", "text": "…", "providerOptions": {"cursor": {"modelName": model}}},
            {"type": "text", "text": "Synthetic answer."}]})
    }

    pub(crate) fn prompt() -> serde_json::Value {
        json!({"role": "user", "content": [{"type": "text", "text": "Synthetic prompt."}]})
    }

    fn varint_into(mut value: u64, out: &mut Vec<u8>) {
        while value >= 0x80 {
            out.push(value as u8 | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }

    fn bytes_field(number: u64, bytes: &[u8], out: &mut Vec<u8>) {
        varint_into(number << 3 | 2, out);
        varint_into(bytes.len() as u64, out);
        out.extend_from_slice(bytes);
    }

    /// The chat's store at `path`, written anew, with an empty log beside it
    /// as a running CLI leaves one.
    pub(crate) fn store(path: &Path, id: &str, chat: &Chat) {
        for name in ["store.db", "store.db-wal", "store.db-shm"] {
            let _ = fs::remove_file(path.with_file_name(name));
        }
        let conn = database::fixture(path);
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        let mut root = Vec::new();
        for (n, message) in chat.messages.iter().enumerate() {
            let id = format!("{:064x}", n + 1);
            conn.execute(
                "INSERT INTO blobs VALUES (?1, ?2)",
                params![id, message.to_string().into_bytes()],
            )
            .unwrap();
            bytes_field(1, &unhex(&id).unwrap(), &mut root);
        }
        if let Some(message) = &chat.in_flight {
            bytes_field(4, message.to_string().as_bytes(), &mut root);
        }
        if let Some((used, window)) = chat.context {
            let mut context = Vec::new();
            varint_into(1 << 3, &mut context);
            varint_into(used, &mut context);
            varint_into(2 << 3, &mut context);
            varint_into(window, &mut context);
            bytes_field(5, &context, &mut root);
        }
        bytes_field(22, b"cli", &mut root);
        if let Some(run) = &chat.run {
            bytes_field(52, &run.record, &mut root);
        }
        let root_id = format!("{:064x}", 0xfeed);
        conn.execute("INSERT INTO blobs VALUES (?1, ?2)", params![root_id, root])
            .unwrap();
        if chat.run.as_ref().is_some_and(|run| run.prompted) {
            conn.execute(
                "INSERT INTO blobs VALUES (?1, ?2)",
                params![
                    format!("{:064x}", 0xbeef),
                    prompt().to_string().into_bytes()
                ],
            )
            .unwrap();
        }
        let meta = json!({"agentId": id, "latestRootBlobId": root_id, "name": "New Agent",
            "mode": "default", "isRunEverything": false, "createdAt": 1});
        conn.execute(
            "INSERT INTO meta VALUES ('0', ?1)",
            [hex(meta.to_string().as_bytes())],
        )
        .unwrap();
        drop(conn);
        fs::write(path.with_file_name("store.db-wal"), b"").unwrap();
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "the tests write the provider's databases"
)]
mod tests {
    use super::super::held::ASKED_PER_PASS;
    use super::super::listing::MAX_ENTRIES;
    use super::fixture::{Chat, Run, answer, prompt};
    use super::*;
    use crate::platform::{FileOwners, Holders};
    use serde_json::json;
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::fs;

    const CHAT: &str = "5c0ffee0-0000-4000-8000-000000000001";
    const OTHER: &str = "5c0ffee0-0000-4000-8000-000000000002";
    const OLD: &str = "5c0ffee0-0000-4000-8000-000000000003";
    const BUCKET: &str = "0123456789abcdef0123456789abcdef";
    const SECOND: &str = "fedcba9876543210fedcba9876543210";
    const VERSION: &str = "/opt/cursor-agent/versions/2026.11.22-e9042b2";
    const CWD: &str = "/work/synthetic project";

    fn args(words: &[&str]) -> Vec<String> {
        ["node".to_owned(), format!("{VERSION}/index.js")]
            .into_iter()
            .chain(words.iter().map(|word| (*word).to_owned()))
            .collect()
    }

    fn process(pid: u32, words: &[&str]) -> ProcessInfo {
        ProcessInfo {
            key: ProcessKey {
                pid,
                started: u64::from(pid) * 10,
            },
            parent_pid: None,
            launcher: None,
            executable: format!("{VERSION}/node").into(),
            args: args(words),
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
    fn the_arguments_tell_the_cli_from_its_worker_its_acp_server_and_its_commands() {
        for (words, expected) in [
            (&[][..], Mode::Cli),
            (&["-p", "say hi"], Mode::Cli),
            (&["--model", "auto", "fix the failing test"], Mode::Cli),
            // The value of an option is no subcommand.
            (&["--model", "status"], Mode::Cli),
            (&["--resume", CHAT], Mode::Cli),
            (&["--resume", "--force"], Mode::Cli),
            (&["-w", "feature", "--print", "go on"], Mode::Cli),
            (&["--", "status"], Mode::Cli),
            (&["agent", "fix it"], Mode::Cli),
            (&["ls"], Mode::Cli),
            (&["resume"], Mode::Cli),
            (&["worker-server"], Mode::Worker),
            (&["acp"], Mode::Acp),
            // A subcommand, or a one-word prompt.
            (&["status"], Mode::Unclear),
            (&["-p", "summarize"], Mode::Unclear),
            (&["about", "--format", "json"], Mode::Unclear),
            (&["--workspace=/work/x", "create-chat"], Mode::Unclear),
            // A value option without its value is not understood.
            (&["--model"], Mode::Unclear),
        ] {
            assert_eq!(mode(&args(words)), expected, "{words:?}");
        }
        // Windows gives no arguments for a process whose command line it
        // cannot read, and a list the scan cut may hide a subcommand.
        assert_eq!(mode(&[]), Mode::Unknown);
        let mut cut = args(&[]);
        cut.resize(crate::platform::MAX_ARGUMENTS, "--force".into());
        assert_eq!(mode(&cut), Mode::Unknown);
    }

    #[test]
    fn a_node_runtime_is_the_cursor_cli_by_its_installed_script() {
        let classified = |executable: &str, script: &str| {
            let process = ProcessInfo {
                executable: executable.into(),
                args: vec!["node".into(), script.into()],
                ..process(1, &[])
            };
            crate::platform::provider_for_process(&process)
        };
        for (executable, script) in [
            (
                r"C:\Users\someone\AppData\Local\cursor-agent\versions\2026.11.22-e9042b2\node.exe",
                r"C:\Users\someone\AppData\Local\cursor-agent\versions\2026.11.22-e9042b2\index.js",
            ),
            (
                "/home/someone/.local/share/cursor-agent/versions/2026.11.19-f005e9d/node",
                "/home/someone/.local/share/cursor-agent/versions/2026.11.19-f005e9d/index.js",
            ),
            (
                "/usr/bin/node",
                "/opt/cursor-agent/versions/2026.11.22-08-40-04-e9042b2/index.js",
            ),
        ] {
            assert_eq!(
                classified(executable, script),
                Some(Provider::Cursor),
                "{script}"
            );
        }
        for script in [
            "/opt/cursor-agent/versions/latest/index.js",
            "/opt/cursor-agent/index.js",
            "/opt/cursor-agent/versions/2026.11.22-e9042b2/pdf-worker.js",
            "/opt/other-agent/versions/2026.11.22-e9042b2/index.js",
            "/opt/cursor-agent/versions/2026.11.22-e9042b2x/index.js",
        ] {
            assert_eq!(classified("/usr/bin/node", script), None, "{script}");
        }
    }

    #[test]
    fn only_the_cli_with_a_chat_counts_as_the_agent_s_own_process() {
        use crate::model::ProcessRole;
        for (words, label, role) in [
            (&[][..], "Cursor CLI", ProcessRole::Cli(Provider::Cursor)),
            (
                &["worker-server"],
                "Cursor worker server",
                ProcessRole::Host,
            ),
            (&["acp"], "Cursor ACP server", ProcessRole::Host),
            (&["status"], "Cursor CLI or command", ProcessRole::Unknown),
        ] {
            let owner = crate::platform::owner_process(&process(1, words));
            assert_eq!(
                (owner.label.as_str(), owner.role),
                (label, role),
                "{words:?}"
            );
        }
        let unread = ProcessInfo {
            args: vec![],
            ..process(1, &[])
        };
        // Its script is not known either, so it is no Cursor process.
        assert_eq!(crate::platform::provider_for_process(&unread), None);
    }

    #[test]
    fn the_config_directory_follows_the_cli_s_variables() {
        let os = |s: &str| OsString::from(s);
        assert_eq!(config_dir(None, None), None);
        assert_eq!(config_dir(Some(&os("")), Some(&os(""))), None);
        assert_eq!(
            config_dir(Some(&os("/srv/cursor")), Some(&os("/x"))),
            Some(os("/srv/cursor"))
        );
        assert_eq!(
            config_dir(None, Some(&os("/home/someone/.config"))),
            Some(
                Path::new("/home/someone/.config")
                    .join("cursor")
                    .into_os_string()
            )
        );
    }

    /// A Cursor home as the CLI 2026.11.22 lays it out, with what TTAM reads.
    struct Fixture {
        _dir: tempfile::TempDir,
        home: Home,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = fs::canonicalize(dir.path()).unwrap().join(".cursor");
            fs::create_dir_all(path.join("chats")).unwrap();
            Self {
                _dir: dir,
                home: Home {
                    label: "cursor".into(),
                    path,
                    origin: crate::model::Origin::Named,
                },
            }
        }

        fn dir(&self, bucket: &str, id: &str) -> PathBuf {
            let dir = self.home.path.join("chats").join(bucket).join(id);
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn meta(&self, id: &str, title: Option<&str>, subagent: bool) {
            let mut meta = json!({"schemaVersion": 1, "createdAtMs": 1, "hasConversation": true,
                "updatedAtMs": 2, "cwd": CWD});
            if let Some(title) = title {
                meta["title"] = json!(title);
            }
            if subagent {
                meta["isSubagent"] = json!(true);
            }
            fs::write(self.dir(BUCKET, id).join("meta.json"), meta.to_string()).unwrap();
        }

        /// The chat's store, written anew.
        fn store(&self, id: &str, chat: &Chat) {
            fixture::store(&self.dir(BUCKET, id).join("store.db"), id, chat);
        }

        /// A pass in which each chat of `holds` is held by its process.
        fn pass(
            &self,
            collector: &mut CursorCollector,
            processes: &[ProcessInfo],
            holds: &[(&str, ProcessKey)],
        ) -> (ProviderResult, Vec<PathBuf>) {
            self.pass_answered(collector, processes, holds, true)
        }

        /// [`Self::pass`], with `complete` telling whether each question
        /// answered for every candidate.
        fn pass_answered(
            &self,
            collector: &mut CursorCollector,
            processes: &[ProcessInfo],
            holds: &[(&str, ProcessKey)],
            complete: bool,
        ) -> (ProviderResult, Vec<PathBuf>) {
            let asked = RefCell::new(Vec::new());
            let chats = self.home.path.join("chats");
            let mut results = collector.collect_homes(
                &read(&self.home),
                processes,
                &AtomicBool::new(false),
                |files, candidates| {
                    asked.borrow_mut().extend_from_slice(files);
                    FileOwners {
                        answers: files
                            .iter()
                            .map(|file| Holders {
                                owners: holds
                                    .iter()
                                    .filter(|(id, key)| {
                                        candidates.contains(key)
                                            && file.starts_with(&chats)
                                            && file.parent().unwrap().ends_with(id)
                                    })
                                    .map(|(_, key)| *key)
                                    .collect(),
                                complete,
                            })
                            .collect(),
                        ..FileOwners::default()
                    }
                },
            );
            let (_, result) = results.pop().expect("the home's result");
            (result, asked.into_inner())
        }
    }

    /// A pass that reads `home`.
    fn read(home: &Home) -> crate::homes::PassHomes {
        crate::homes::PassHomes {
            read: vec![home.clone()],
            unknown: Vec::new(),
        }
    }

    fn cli(home: &Home) -> ProcessInfo {
        ProcessInfo {
            provider_home: Some(crate::model::ProcessHome::Resolved(home.path.clone())),
            ..process(4100, &[])
        }
    }

    #[test]
    fn a_chat_whose_process_exited_has_no_row() {
        let f = Fixture::new();
        f.meta(CHAT, None, false);
        f.store(
            CHAT,
            &Chat {
                messages: vec![prompt()],
                in_flight: None,
                context: None,
                run: None,
            },
        );
        let cli = cli(&f.home);
        let mut collector = CursorCollector::new();
        let ownership =
            collector.owners_with(&f.home, std::slice::from_ref(&cli), |files, _| FileOwners {
                answers: files
                    .iter()
                    .map(|_| Holders {
                        owners: vec![cli.key],
                        complete: true,
                    })
                    .collect(),
                ..FileOwners::default()
            });
        // It exited after the question: the store left behind proves nothing.
        let result = collector.collect(&f.home, &[], &ownership.sessions);
        assert!(result.agents.is_empty());
        assert_eq!(result.verdicts.len(), 1);
        assert_eq!(result.verdicts[0].status, VerdictStatus::Rejected);
    }

    #[test]
    fn a_store_that_is_not_in_wal_mode_leaves_what_it_holds_unknown() {
        let f = Fixture::new();
        f.meta(CHAT, None, false);
        let path = f.dir(BUCKET, CHAT).join("store.db");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
                 CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
            )
            .unwrap();
        fs::write(path.with_file_name("store.db-wal"), b"").unwrap();
        let cli = cli(&f.home);
        let (result, _) = f.pass(
            &mut CursorCollector::new(),
            std::slice::from_ref(&cli),
            &[(CHAT, cli.key)],
        );
        let row = &result.agents[0];
        assert!(
            row.notes
                .iter()
                .any(|n| n.contains("store could not be read this pass")),
            "{:?}",
            row.notes
        );
        assert_eq!(
            (row.model.as_deref(), row.usage.context_tokens),
            (None, None)
        );
        // The folder and title come from meta.json, which does not depend on
        // the store.
        assert_eq!(row.project.as_deref(), Some(CWD));
    }

    #[test]
    fn a_store_is_asked_about_only_with_its_log_and_an_older_one_only_while_a_cli_shows_no_chat() {
        let f = Fixture::new();
        a_chat(&f, CHAT);
        // A clean exit checkpointed and removed the log.
        let other = f.dir(BUCKET, OTHER);
        fs::write(other.join("store.db"), b"").unwrap();
        // Another working directory's chat, still with its log.
        let old = f.dir(SECOND, OLD);
        fs::write(old.join("store.db"), b"").unwrap();
        fs::write(old.join("store.db-wal"), b"").unwrap();
        // Not a chat folder.
        fs::create_dir_all(f.home.path.join("chats").join("not-a-bucket").join(CHAT)).unwrap();
        let chats = f.home.path.join("chats");
        let both = [
            chats.join(BUCKET).join(CHAT).join("store.db"),
            chats.join(SECOND).join(OLD).join("store.db"),
        ];
        let cli = cli(&f.home);
        let (result, asked) = f.pass(&mut CursorCollector::new(), std::slice::from_ref(&cli), &[]);
        assert_eq!(asked, both);
        // The CLI holds none of them: no row, and a note says so.
        assert!(result.agents.is_empty());
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.starts_with("1 Cursor CLI process shows no chat.")),
            "{:?}",
            result.diagnostics
        );
        claims_nothing(&result);

        // Every folder was last changed before a CLI that started now: they
        // are asked about as older stores while it shows no chat.
        let late = ProcessInfo {
            started_at_ms: crate::model::now_ms() + 60_000,
            ..cli
        };
        let mut collector = CursorCollector::new();
        let (_, asked) = f.pass(&mut collector, std::slice::from_ref(&late), &[]);
        assert_eq!(asked, both);
        // It resumes one of them, found when they are looked at again; then
        // the older ones wait.
        until(
            || {
                f.pass(
                    &mut collector,
                    std::slice::from_ref(&late),
                    &[(OLD, late.key)],
                )
                .0
            },
            |result| result.agents.len() == 1,
        );
        let (_, asked) = f.pass(
            &mut collector,
            std::slice::from_ref(&late),
            &[(OLD, late.key)],
        );
        assert_eq!(asked, [both[1].clone()]);
    }

    #[test]
    fn a_cli_without_a_chat_is_explained_and_so_is_one_whose_chats_are_elsewhere() {
        let f = Fixture::new();
        let mut collector = CursorCollector::new();
        let home = std::slice::from_ref(&f.home);
        let cli = cli(&f.home);
        let _ = f.pass(&mut collector, std::slice::from_ref(&cli), &[]);
        let verdict = super::super::Sessions::unowned(
            &collector,
            &cli,
            home,
            home,
            &mut crate::homes::Looks::default(),
        )
        .unwrap();
        assert_eq!(verdict.status, VerdictStatus::Unknown);
        assert_eq!(verdict.reason, format!("Cursor CLI: {NOT_FOUND}"));
        let elsewhere = ProcessInfo {
            provider_home: Some(crate::model::ProcessHome::Resolved(
                "/srv/other-cursor".into(),
            )),
            ..cli.clone()
        };
        let verdict = super::super::Sessions::unowned(
            &collector,
            &elsewhere,
            home,
            home,
            &mut crate::homes::Looks::default(),
        )
        .unwrap();
        assert!(
            verdict.reason.contains("keeps its chats in"),
            "{}",
            verdict.reason
        );
        let worker = process(4101, &["worker-server"]);
        let verdict = super::super::Sessions::unowned(
            &collector,
            &worker,
            home,
            home,
            &mut crate::homes::Looks::default(),
        )
        .unwrap();
        assert_eq!(verdict.status, VerdictStatus::Rejected);
        assert_eq!(verdict.reason, "Cursor worker server");
    }

    #[test]
    fn a_chat_cursor_marks_as_a_subagent_s_is_shown_without_a_parent_it_could_run_in() {
        let f = Fixture::new();
        f.meta(CHAT, None, true);
        f.store(
            CHAT,
            &Chat {
                messages: vec![prompt()],
                in_flight: None,
                context: None,
                run: None,
            },
        );
        let cli = cli(&f.home);
        let (result, _) = f.pass(
            &mut CursorCollector::new(),
            std::slice::from_ref(&cli),
            &[(CHAT, cli.key)],
        );
        let row = &result.agents[0];
        assert_eq!(result.unobserved_parents, std::slice::from_ref(&row.id));
        assert!(
            row.notes.iter().any(|n| n.contains("subagent")),
            "{:?}",
            row.notes
        );
    }

    /// The kill check of `row`, on a snapshot that holds `result` as the
    /// collector adds it, with each process labelled as the platform labels
    /// it.
    fn kill_check(
        result: ProviderResult,
        processes: &[ProcessInfo],
        row: &str,
    ) -> Result<crate::kill::Target, crate::kill::Refusal> {
        let mut snapshot = crate::model::Snapshot::empty();
        crate::collector::absorb(&mut snapshot, &mut Vec::new(), "cursor-home".into(), result);
        for process in processes {
            snapshot
                .owners
                .insert(process.key, crate::platform::owner_process(process));
        }
        crate::kill::check_row(&snapshot, row, &[])
    }

    fn a_chat(f: &Fixture, id: &str) {
        f.meta(id, None, false);
        f.store(
            id,
            &Chat {
                messages: vec![prompt()],
                in_flight: None,
                context: None,
                run: None,
            },
        );
    }

    #[test]
    fn a_cursor_cli_is_never_ended_even_when_no_coverage_note_shows() {
        let f = Fixture::new();
        a_chat(&f, CHAT);
        let cli = cli(&f.home);
        let processes = std::slice::from_ref(&cli);
        let (result, _) = f.pass(&mut CursorCollector::new(), processes, &[(CHAT, cli.key)]);
        assert!(
            !result
                .diagnostics
                .iter()
                .any(|d| d.severity == crate::model::Severity::Warning),
            "{:?}",
            result.diagnostics
        );
        let row = result.agents[0].id.clone();
        let refusal = kill_check(result, processes, &row).unwrap_err();
        assert_eq!(refusal, crate::kill::CURSOR);
        assert!(
            refusal
                .to_string()
                .contains("cannot establish, at the moment it acts, that a Cursor CLI process holds only the chat shown"),
            "{refusal}"
        );
    }

    #[test]
    fn a_chat_whose_meta_json_names_no_folder_has_no_project_and_its_id_as_name() {
        let f = Fixture::new();
        let cli = cli(&f.home);
        let processes = std::slice::from_ref(&cli);
        let meta = f.dir(BUCKET, CHAT).join("meta.json");
        for (written, read) in [
            (Some(b"{\"cwd\": ".to_vec()), false),
            (
                Some(format!("{{\"cwd\": \"{}\"}}", "x".repeat(MAX_META as usize)).into_bytes()),
                false,
            ),
            (None, false),
            (Some(b"{\"schemaVersion\": 1}".to_vec()), true),
        ] {
            a_chat(&f, CHAT);
            match &written {
                Some(bytes) => fs::write(&meta, bytes).unwrap(),
                None => fs::remove_file(&meta).unwrap(),
            }
            let (result, _) = f.pass(&mut CursorCollector::new(), processes, &[(CHAT, cli.key)]);
            let row = &result.agents[0];
            assert_eq!(
                row.notes
                    .iter()
                    .any(|n| n.contains("meta.json could not be read")),
                !read,
                "{written:?}: {:?}",
                row.notes
            );
            // The process's working directory is not the chat's: one CLI
            // can hold chats of several folders.
            assert_eq!(row.project, None, "{written:?}");
            assert_eq!(row.name, CHAT, "{written:?}");
        }
    }

    #[test]
    fn a_long_working_directory_is_the_whole_project_and_names_an_untitled_chat() {
        let f = Fixture::new();
        a_chat(&f, CHAT);
        let cwd = format!("/work/{}synthetic folder", "deep/".repeat(40));
        assert!(cwd.chars().count() > MAX_TEXT);
        fs::write(
            f.dir(BUCKET, CHAT).join("meta.json"),
            json!({"cwd": cwd}).to_string(),
        )
        .unwrap();
        let row = first_row(&f, CHAT);
        assert_eq!(row.project.as_deref(), Some(cwd.as_str()));
        assert_eq!(row.name, "synthetic folder");
    }

    /// What a CLI's first pass shows of `id`.
    fn first_row(f: &Fixture, id: &str) -> Agent {
        let cli = cli(&f.home);
        let (result, _) = f.pass(
            &mut CursorCollector::new(),
            std::slice::from_ref(&cli),
            &[(id, cli.key)],
        );
        assert_eq!(result.agents.len(), 1, "{:?}", result.diagnostics);
        result.agents.into_iter().next().unwrap()
    }

    /// A second CLI of the fixture's home.
    fn second(home: &Home) -> ProcessInfo {
        ProcessInfo {
            key: ProcessKey {
                pid: 4200,
                started: 42_000,
            },
            ..cli(home)
        }
    }

    /// A transcript where the CLI writes one for the chat `id` of the
    /// fixture's working directory.
    fn transcript(f: &Fixture, id: &str, records: &[serde_json::Value]) {
        let path = f
            .home
            .path
            .join("projects/work-synthetic-project/agent-transcripts")
            .join(id)
            .join(format!("{id}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text: String = records.iter().map(|r| format!("{r}\n")).collect();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn a_live_chat_shows_what_its_store_and_meta_json_say_and_its_state_unknown() {
        let f = Fixture::new();
        f.meta(CHAT, Some("Synthetic task"), false);
        let cli = cli(&f.home);
        let processes = std::slice::from_ref(&cli);
        let holds = [(CHAT, cli.key)];
        let record = |role: &str| json!({"role": role, "message": {"content": [{"type": "text", "text": "…"}]}});
        let ended = json!({"type": "turn_ended", "status": "success"});
        let system = json!({"role": "system", "content": "…"});
        let mut collector = CursorCollector::new();
        for (chat, records, model) in [
            // A finished turn.
            (
                Chat {
                    messages: vec![system.clone(), prompt(), answer("synthetic-model-high")],
                    in_flight: None,
                    context: Some((12_800, 256_000)),
                    run: None,
                },
                vec![record("user"), record("assistant"), ended.clone()],
                Some("synthetic-model-high"),
            ),
            // A turn with a tool call pending.
            (
                Chat {
                    messages: vec![
                        system.clone(),
                        prompt(),
                        answer("synthetic-model-high"),
                        prompt(),
                    ],
                    in_flight: Some(answer("synthetic-model-low")),
                    context: Some((13_400, 256_000)),
                    run: None,
                },
                vec![
                    record("user"),
                    record("assistant"),
                    ended.clone(),
                    record("user"),
                ],
                Some("synthetic-model-low"),
            ),
            // A first prompt, and no transcript.
            (
                Chat {
                    messages: vec![system.clone(), prompt()],
                    in_flight: None,
                    context: None,
                    run: None,
                },
                Vec::new(),
                None,
            ),
        ] {
            f.store(CHAT, &chat);
            if !records.is_empty() {
                transcript(&f, CHAT, &records);
            }
            // A second pass sees what the first saw, and no more.
            for _ in 0..2 {
                let (result, _) = f.pass(&mut collector, processes, &holds);
                assert_eq!(result.agents.len(), 1, "{:?}", result.diagnostics);
                let row = &result.agents[0];
                assert_eq!(
                    (row.activity, row.activity_source.as_str()),
                    (Activity::Unknown, Turn::Unrecorded.source())
                );
                assert_eq!(row.model.as_deref(), model);
                assert_eq!(row.usage.context_tokens, chat.context.map(|(used, _)| used));
                assert_eq!(row.last_tool, None);
            }
        }
        f.store(
            CHAT,
            &Chat {
                messages: vec![prompt(), answer("synthetic-model-high")],
                in_flight: None,
                context: Some((12_800, 256_000)),
                run: None,
            },
        );
        let (result, _) = f.pass(&mut collector, processes, &holds);
        let row = &result.agents[0];
        assert_eq!(row.provider, Provider::Cursor);
        assert_eq!(row.conversation.session_id, CHAT);
        assert_eq!(row.liveness, Liveness::Confirmed);
        assert_eq!(row.evidence, crate::platform::CURSOR_OWNER);
        assert_eq!(row.name, "Synthetic task");
        assert_eq!(row.project.as_deref(), Some(CWD));
        assert_eq!(row.surface.as_deref(), Some("cli"));
        assert_eq!(row.usage.context_capacity, Some(256_000));
        assert!(row.usage.context_capacity_source.is_some());
        // Nothing on disk counts the output, dates the last activity or
        // gives an effort.
        assert_eq!(row.usage.output_since_start, None);
        assert_eq!(row.last_activity_ms, None);
        assert_eq!(row.effort, None);
        assert_eq!(row.started_at_ms, Some(1_000));
        assert!(row.notes.is_empty(), "{:?}", row.notes);
        assert!(
            result
                .verdicts
                .iter()
                .any(|v| v.status == VerdictStatus::Shown
                    && v.row_id.as_deref() == Some(row.id.as_str()))
        );
    }

    /// A turn that was stopped leaves its run as it was, and a prompt is stored
    /// before the root moves: neither shows as idle, nor as working. A record
    /// that does not hold together proves nothing and hides nothing else.
    #[test]
    fn a_chat_is_idle_once_its_newest_turn_has_a_recorded_end() {
        const START: u64 = 1_000;
        let f = Fixture::new();
        a_chat(&f, CHAT);
        let cli = cli(&f.home);
        assert_eq!(cli.started_at_ms, START);
        let mut collector = CursorCollector::new();
        let journal = f.dir(BUCKET, CHAT).join("store.db-journal");
        let mut state = |run: Option<Run>, read: bool| {
            let chat = Chat {
                messages: vec![prompt(), answer("synthetic-model-high")],
                in_flight: None,
                context: Some((12_800, 256_000)),
                run,
            };
            f.store(CHAT, &chat);
            if !read {
                fs::write(&journal, [0; 512]).unwrap();
            }
            let (result, _) = f.pass(
                &mut collector,
                std::slice::from_ref(&cli),
                &[(CHAT, cli.key)],
            );
            let _ = fs::remove_file(&journal);
            let row = &result.agents[0];
            assert_eq!(row.model.is_some(), read);
            assert_eq!(row.usage.context_tokens.is_some(), read);
            let turn = [
                Turn::Unread,
                Turn::Unrecorded,
                Turn::Open,
                Turn::Ended { at_ms: 0 },
            ]
            .map(Turn::source)
            .iter()
            .position(|source| *source == row.activity_source);
            let since = row.activity_since_ms.zip(row.last_activity_ms);
            (row.activity, turn.unwrap(), since)
        };
        let run = |status, start, end| Some(Run::new(status, Some(start), Some(end)));
        for status in [2, 3, 4] {
            let idle = (Activity::Idle, 3, Some((5_000, 5_000)));
            assert_eq!(state(run(status, 1, 5_000), true), idle);
        }
        // The chat a process resumed was idle before the process began.
        let resumed = (Activity::Idle, 3, Some((START, 500)));
        assert_eq!(state(run(2, 1, 500), true), resumed);
        let later = now_ms() + 3_600_000;
        // A completed run from 1 to 5,000, then what no message can hold, and
        // an end that is cut off, too large by 2^64 and no number.
        let damaged = [
            &[0x20, 0x88, 0x27, 0x00, 0x00][..],
            &[0x20, 0x88],
            &[
                0x20, 0x88, 0xa7, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02,
            ],
            &[0x20, 0x88, 0x27, 0x22, 0x00],
        ]
        .map(|end| Run {
            record: [&[0x10, 0x02, 0x18, 0x01], end].concat(),
            ..Run::default()
        });
        let prompted = Run {
            prompted: true,
            ..Run::new(2, Some(1), Some(5_000))
        };
        for (run, turn) in [
            (None, 1),
            (Some(Run::new(1, Some(1), None)), 2),
            (run(1, 1, 5_000), 2),
            (Some(prompted), 2),
            (Some(Run::new(2, Some(1), None)), 0),
            (Some(Run::new(2, None, Some(5_000))), 0),
            (run(2, 1, 0), 0),
            (run(2, 7_000, 5_000), 0),
            (run(2, 1, later), 0),
            (run(2, 1, u64::MAX), 0),
            (run(0, 1, 5_000), 0),
            (run(9, 1, 5_000), 0),
        ] {
            assert_eq!(state(run, true), (Activity::Unknown, turn, None));
        }
        for run in damaged {
            let record = run.record.clone();
            let shown = state(Some(run), true);
            assert_eq!(shown, (Activity::Unknown, 0, None), "{record:x?}");
        }
        let unread = (Activity::Unknown, 0, None);
        assert_eq!(state(run(2, 1, 5_000), false), unread);
    }

    /// Asserts that nothing a pass says claims to have seen everything: that
    /// a process holds no chat, that a pass was whole or that a holder is
    /// the only one.
    fn claims_nothing(result: &ProviderResult) {
        let texts = result
            .diagnostics
            .iter()
            .map(|d| d.message.as_str())
            .chain(result.verdicts.iter().map(|v| v.reason.as_str()))
            .chain(
                result
                    .agents
                    .iter()
                    .flat_map(|row| row.notes.iter().map(String::as_str)),
            );
        for text in texts {
            for word in ["verified", "eligible", "complete", "alone", "no other"] {
                assert!(!text.contains(word), "{word:?} in {text:?}");
            }
        }
    }

    #[test]
    fn a_row_s_state_is_unknown_whatever_its_process_and_a_suspension_is_a_note() {
        let f = Fixture::new();
        a_chat(&f, CHAT);
        let b = second(&f.home);
        let note = "The process it is shown through is suspended.";
        let mut collector = CursorCollector::new();
        // Suspended or not, the only holder found or one of two, in answers
        // that may or may not have missed a holder.
        for (suspended, both, whole) in [
            (false, false, true),
            (true, false, true),
            (true, true, true),
            (true, false, false),
        ] {
            let a = ProcessInfo {
                suspended,
                ..cli(&f.home)
            };
            let mut holds = vec![(CHAT, a.key)];
            if both {
                holds.push((CHAT, b.key));
            }
            let (result, _) =
                f.pass_answered(&mut collector, &[a.clone(), b.clone()], &holds, whole);
            claims_nothing(&result);
            let row = result.agents.iter().find(|row| row.owner == a.key).unwrap();
            assert_eq!(
                (row.activity, row.activity_source.as_str()),
                (Activity::Unknown, Turn::Unrecorded.source())
            );
            assert_eq!(
                row.notes.iter().any(|n| n == note),
                suspended,
                "{:?}",
                row.notes
            );
        }
    }

    #[test]
    fn a_cli_without_a_row_gets_one_verdict_whatever_a_pass_asked_and_a_second_holder_its_own() {
        let f = Fixture::new();
        a_chat(&f, CHAT);
        let home = std::slice::from_ref(&f.home);
        let hour_ago = crate::model::now_ms() - 3_600_000;
        let started = |pid: u32| ProcessInfo {
            started_at_ms: hour_ago,
            key: ProcessKey {
                pid,
                started: u64::from(pid) * 10,
            },
            ..cli(&f.home)
        };
        let (a, b, c) = (started(4100), started(4200), started(4300));
        let processes = [a.clone(), b.clone(), c.clone()];
        let unowned = |collector: &CursorCollector, process: &ProcessInfo| {
            super::super::Sessions::unowned(
                collector,
                process,
                home,
                home,
                &mut crate::homes::Looks::default(),
            )
            .map(|v| v.reason)
        };
        let one = format!("Cursor CLI: {NOT_FOUND}");
        let holds = [(CHAT, a.key), (CHAT, b.key)];
        let mut collector = CursorCollector::new();
        // A pass that asked about every store there is.
        let (result, _) = f.pass(&mut collector, &processes, &holds);
        assert_eq!(unasked(&result), None);
        assert_eq!(unowned(&collector, &c), Some(one.clone()));
        // The second holder's decision is on the chat it holds.
        assert_eq!(unowned(&collector, &b), None);
        assert!(
            result.verdicts.iter().any(|v| v.process == Some(b.key)
                && v.status == VerdictStatus::Rejected
                && v.reason == "another process holds the same chat store"),
            "{:?}",
            result.verdicts
        );
        // Older stores, more than a pass asks about while a CLI shows no
        // chat, and answers that may have missed a holder.
        let chats = f.home.path.join("chats");
        for n in 0..ASKED_PER_PASS + 2 {
            let dir = a_store(&chats, SECOND, &format!("5c0ffee3-0000-4000-8000-{n:012}"));
            set_folder_written(&dir, hour_ago - 3_600_000);
        }
        for whole in [false, true] {
            let (result, _) = f.pass_answered(&mut collector, &processes, &holds, whole);
            claims_nothing(&result);
            assert!(unasked(&result).is_some(), "{:?}", result.diagnostics);
            assert_eq!(unowned(&collector, &c), Some(one.clone()));
        }
        // A pass that stopped before the home.
        collector.collect_homes(
            &read(&f.home),
            &processes,
            &AtomicBool::new(true),
            |_, _| unreachable!("no home is asked about"),
        );
        assert_eq!(unowned(&collector, &c), Some(one));
    }

    #[cfg(unix)]
    #[test]
    fn a_chat_folder_that_could_not_be_read_gives_the_unreadable_note() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        a_chat(&f, CHAT);
        let dir = f.dir(BUCKET, CHAT);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
        // A user that reads it anyway, such as root, cannot run this check.
        let readable = fs::symlink_metadata(dir.join("store.db-wal")).is_ok();
        let cli = cli(&f.home);
        let (result, asked) = f.pass(
            &mut CursorCollector::new(),
            std::slice::from_ref(&cli),
            &[(CHAT, cli.key)],
        );
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        if readable {
            return;
        }
        assert!(asked.is_empty(), "{asked:?}");
        assert!(
            result.diagnostics.iter().any(|d| d
                .message
                .starts_with("The Cursor chats directory, or a folder in it, could not be read")),
            "{:?}",
            result.diagnostics
        );
    }

    #[test]
    fn holders_beyond_the_row_limit_are_said_once_and_not_taken_for_clis_without_a_chat() {
        let f = Fixture::new();
        let home = std::slice::from_ref(&f.home);
        let processes: Vec<ProcessInfo> = (0..MAX_SESSIONS as u32 + 2)
            .map(|n| ProcessInfo {
                key: ProcessKey {
                    pid: 5000 + n,
                    started: u64::from(5000 + n) * 10,
                },
                ..cli(&f.home)
            })
            .collect();
        let stores: Vec<Held> = processes
            .iter()
            .enumerate()
            .map(|(n, process)| {
                let id = format!("5c0ffee4-0000-4000-8000-{n:012}");
                Held {
                    dir: f.home.path.join("chats").join(BUCKET).join(&id),
                    id,
                    holders: vec![process.key],
                    evidence: crate::platform::CURSOR_OWNER,
                }
            })
            .collect();
        let mut collector = CursorCollector::new();
        let result = collector.collect(&f.home, &processes, &stores);
        assert_eq!(result.agents.len(), MAX_SESSIONS);
        let said = result
            .diagnostics
            .iter()
            .filter(|d| {
                d.message
                    .starts_with(&format!("More than {MAX_SESSIONS} live"))
            })
            .count();
        assert_eq!(said, 1);
        for process in &processes[MAX_SESSIONS..] {
            assert!(
                result
                    .verdicts
                    .iter()
                    .any(|v| v.process == Some(process.key)
                        && v.status == VerdictStatus::Unknown
                        && v.reason.starts_with("live chat limit")),
                "{:?}",
                result.verdicts
            );
            assert!(
                super::super::Sessions::unowned(
                    &collector,
                    process,
                    home,
                    home,
                    &mut crate::homes::Looks::default()
                )
                .is_none()
            );
        }
    }

    #[test]
    fn explain_states_on_each_row_that_a_chat_resumed_in_place_may_not_be_found() {
        let f = Fixture::new();
        a_chat(&f, CHAT);
        let (a, b) = (cli(&f.home), second(&f.home));
        let said = |result: &ProviderResult| {
            result.verdicts.iter().any(|v| {
                v.status == VerdictStatus::Shown
                    && v.process == Some(a.key)
                    && v.details
                        .iter()
                        .any(|d| d == "limit: a chat that a Cursor CLI process resumed in place may not have been found")
            })
        };
        // Whatever the pass asked: with a CLI that shows no chat, and
        // without.
        let mut collector = CursorCollector::new();
        let (result, _) = f.pass(&mut collector, &[a.clone(), b.clone()], &[(CHAT, a.key)]);
        assert!(said(&result));
        let (result, _) = f.pass(&mut collector, std::slice::from_ref(&a), &[(CHAT, a.key)]);
        assert!(said(&result));
    }

    #[test]
    fn stores_whose_holder_may_have_been_missed_are_counted_with_the_reads_that_failed() {
        let f = Fixture::new();
        a_chat(&f, CHAT);
        a_chat(&f, OTHER);
        let cli = cli(&f.home);
        let mut results = CursorCollector::new().collect_homes(
            &read(&f.home),
            std::slice::from_ref(&cli),
            &AtomicBool::new(false),
            |files, _| FileOwners {
                answers: files
                    .iter()
                    .map(|file| {
                        if file.parent().unwrap().ends_with(CHAT) {
                            Holders {
                                owners: vec![cli.key],
                                complete: true,
                            }
                        } else {
                            Holders {
                                owners: Vec::new(),
                                complete: false,
                            }
                        }
                    })
                    .collect(),
                failed: 1,
                ..FileOwners::default()
            },
        );
        let (_, result) = results.pop().unwrap();
        assert_eq!(result.agents.len(), 1);
        let missed: Vec<&str> = result
            .diagnostics
            .iter()
            .filter(|d| d.message.starts_with("No holder was found"))
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(
            missed,
            [
                "No holder was found for 1 Cursor chat store, and one may have been missed: 1 failed read. A chat may not be shown."
            ]
        );
    }

    #[test]
    fn a_root_that_was_not_read_leaves_the_model_and_context_unknown_and_says_so() {
        let f = Fixture::new();
        f.meta(CHAT, None, false);
        f.store(
            CHAT,
            &Chat {
                messages: vec![prompt(), answer("synthetic-model")],
                in_flight: None,
                context: Some((12_800, 256_000)),
                run: None,
            },
        );
        let store = f.dir(BUCKET, CHAT).join("store.db");
        let conn = rusqlite::Connection::open(&store).unwrap();
        conn.execute("UPDATE meta SET value = 'not hex' WHERE key = '0'", [])
            .unwrap();
        drop(conn);
        fs::write(store.with_file_name("store.db-wal"), b"").unwrap();
        let row = first_row(&f, CHAT);
        assert_eq!(
            (row.model.as_deref(), row.usage.context_tokens),
            (None, None)
        );
        assert!(
            row.notes
                .iter()
                .any(|n| n.contains("holds no root TTAM reads")),
            "{:?}",
            row.notes
        );
    }

    #[test]
    fn the_model_of_an_older_answer_is_not_shown_past_a_newer_message_that_was_not_read() {
        let f = Fixture::new();
        f.meta(CHAT, None, false);
        let mut large = answer("synthetic-model-new");
        large["content"][1]["text"] = json!("a".repeat(MAX_MESSAGE as usize));
        f.store(
            CHAT,
            &Chat {
                messages: vec![prompt(), answer("synthetic-model-old"), prompt(), large],
                in_flight: None,
                context: None,
                run: None,
            },
        );
        let row = first_row(&f, CHAT);
        assert_eq!(row.model, None);
        assert!(
            row.notes.iter().any(|n| n
                == "A newer message of the chat's store could not be read, so its model is unknown."),
            "{:?}",
            row.notes
        );
    }

    /// Passes until `found` holds of a pass's result. No note promises a
    /// number of passes; this one only ends a test that would not.
    fn until(mut pass: impl FnMut() -> ProviderResult, found: impl Fn(&ProviderResult) -> bool) {
        for _ in 0..2_000 {
            if found(&pass()) {
                return;
            }
        }
        panic!("never found");
    }

    /// The note on stores a pass left unasked.
    fn unasked(result: &ProviderResult) -> Option<&str> {
        result.diagnostics.iter().find_map(|d| {
            (d.message.starts_with("A Cursor chat may not be shown yet:")
                && d.severity == crate::model::Severity::Warning)
                .then_some(d.message.as_str())
        })
    }

    #[test]
    fn a_chat_opened_in_a_folder_of_a_large_chats_directory_is_found() {
        let f = Fixture::new();
        let chats = f.home.path.join("chats");
        // Folders that hold more entries than a pass reads, beside the
        // directory's own.
        let buckets: Vec<String> = (0..100u32).map(|n| format!("{n:032x}")).collect();
        for bucket in &buckets {
            for n in 0..3 {
                fs::create_dir_all(
                    chats
                        .join(bucket)
                        .join(format!("5c0ffee1-0000-4000-8000-{n:012}")),
                )
                .unwrap();
            }
        }
        let cli = cli(&f.home);
        let processes = std::slice::from_ref(&cli);
        let mut collector = CursorCollector::new();
        let (result, _) = f.pass(&mut collector, processes, &[]);
        let note = unasked(&result).expect("a read that spans passes is said");
        assert!(
            note.contains("the chats directory is still being read"),
            "{note}"
        );
        for _ in 0..5 {
            f.pass(&mut collector, processes, &[]);
        }
        // A chat opens in the folder read last.
        a_chat(&f, CHAT);
        fs::rename(
            f.dir(BUCKET, CHAT),
            chats.join(buckets.last().unwrap()).join(CHAT),
        )
        .unwrap();
        until(
            || f.pass(&mut collector, processes, &[(CHAT, cli.key)]).0,
            |result| !result.agents.is_empty(),
        );
    }

    /// While a pass cannot look at the home, what was found in it is kept:
    /// the first pass that reads it again asks about the chat found held
    /// before, also in a chats directory a pass does not read whole.
    #[test]
    fn a_chat_found_before_its_home_could_not_be_looked_at_is_shown_again_at_once() {
        let f = Fixture::new();
        let chats = f.home.path.join("chats");
        let buckets: Vec<String> = (0..100u32).map(|n| format!("{n:032x}")).collect();
        for bucket in &buckets {
            for n in 0..3 {
                a_store(&chats, bucket, &format!("5c0ffee1-0000-4000-8000-{n:012}"));
            }
        }
        a_chat(&f, CHAT);
        fs::rename(
            f.dir(BUCKET, CHAT),
            chats.join(buckets.last().unwrap()).join(CHAT),
        )
        .unwrap();
        let cli = cli(&f.home);
        let processes = std::slice::from_ref(&cli);
        let holds = [(CHAT, cli.key)];
        let mut collector = CursorCollector::new();
        until(
            || f.pass(&mut collector, processes, &holds).0,
            |result| !result.agents.is_empty(),
        );
        let away = crate::homes::PassHomes {
            read: Vec::new(),
            unknown: vec![f.home.clone()],
        };
        for _ in 0..2 {
            let results =
                collector.collect_homes(&away, processes, &AtomicBool::new(false), |_, _| {
                    unreachable!("a home that is not read is not asked about")
                });
            assert!(results.is_empty());
        }
        let (result, _) = f.pass(&mut collector, processes, &holds);
        assert_eq!(result.agents.len(), 1, "{:?}", result.diagnostics);
    }

    #[test]
    fn a_chat_resumed_in_place_is_found_among_the_older_stores() {
        let f = Fixture::new();
        let chats = f.home.path.join("chats");
        // Chats left with a log by forced stops, more than a pass asks about.
        for n in 0..40 {
            a_store(&chats, SECOND, &format!("5c0ffee1-0000-4000-8000-{n:012}"));
        }
        // The one a CLI resumed: its folder did not change since the CLI
        // started, as SQLite opens the log a forced stop left in place.
        a_chat(&f, CHAT);
        let cli = ProcessInfo {
            started_at_ms: crate::model::now_ms() + 60_000,
            ..cli(&f.home)
        };
        let processes = std::slice::from_ref(&cli);
        let mut collector = CursorCollector::new();
        until(
            || f.pass(&mut collector, processes, &[(CHAT, cli.key)]).0,
            |result| !result.agents.is_empty(),
        );
    }

    /// Dates a chat folder, as a process that changed it then would have.
    fn set_folder_written(dir: &Path, at_ms: u64) {
        let mut options = File::options();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
            };
            options
                .access_mode(FILE_WRITE_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
        }
        #[cfg(not(windows))]
        options.read(true);
        options
            .open(dir)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_millis(at_ms))
            .unwrap();
    }

    /// A chat folder with a store and its log, and no chat TTAM reads.
    fn a_store(chats: &Path, bucket: &str, id: &str) -> PathBuf {
        let dir = chats.join(bucket).join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("store.db"), b"").unwrap();
        fs::write(dir.join("store.db-wal"), b"").unwrap();
        dir
    }

    #[test]
    fn under_load_a_chat_opened_now_and_one_resumed_in_place_are_found() {
        let f = Fixture::new();
        let chats = f.home.path.join("chats");
        let hour_ago = crate::model::now_ms() - 3_600_000;
        // More fresh stores than a pass asks about, a share of the
        // questions kept for older stores, and nine stores held already.
        let fresh = if ASKED_PER_PASS < 64 {
            100
        } else {
            MAX_ENTRIES - 16
        };
        let older = 3 * (ASKED_PER_PASS / 4) + 5;
        for n in 0..fresh {
            a_store(
                &chats,
                &"1".repeat(32),
                &format!("5c0ffee1-0000-4000-8000-{n:012}"),
            );
        }
        let held: Vec<String> = (0..9)
            .map(|n| format!("5c0ffee2-0000-4000-8000-{n:012}"))
            .collect();
        for id in &held {
            a_chat(&f, id);
        }
        for n in 0..older {
            let dir = a_store(&chats, SECOND, &format!("5c0ffee3-0000-4000-8000-{n:012}"));
            set_folder_written(&dir, hour_ago - 3_600_000);
        }
        a_chat(&f, OLD);
        fs::rename(f.dir(BUCKET, OLD), chats.join(SECOND).join(OLD)).unwrap();
        set_folder_written(&chats.join(SECOND).join(OLD), hour_ago - 3_600_000);
        let started = |pid| ProcessInfo {
            started_at_ms: hour_ago,
            ..ProcessInfo {
                key: ProcessKey {
                    pid,
                    started: u64::from(pid) * 10,
                },
                ..cli(&f.home)
            }
        };
        // One CLI holds the nine, and one shows no chat, so the older stores
        // are asked about too.
        let (a, b) = (started(4100), started(4200));
        let processes = [a.clone(), b.clone()];
        let mut holds: Vec<(&str, ProcessKey)> =
            held.iter().map(|id| (id.as_str(), a.key)).collect();
        let collector = RefCell::new(CursorCollector::new());
        let pass =
            |holds: &[(&str, ProcessKey)]| f.pass(&mut collector.borrow_mut(), &processes, holds).0;
        until(|| pass(&holds), |result| result.agents.len() == held.len());
        // A chat opens now, in the folder of the fresh ones.
        a_chat(&f, CHAT);
        fs::rename(f.dir(BUCKET, CHAT), chats.join("1".repeat(32)).join(CHAT)).unwrap();
        holds.push((CHAT, a.key));
        until(|| pass(&holds), |result| result.agents.len() > held.len());
        // The other CLI resumes a chat whose folder did not change.
        holds.push((OLD, b.key));
        until(
            || pass(&holds),
            |result| result.agents.iter().any(|row| row.owner == b.key),
        );
    }

    #[test]
    fn a_resumed_chat_beyond_the_older_stores_a_read_keeps_is_found() {
        let f = Fixture::new();
        let chats = f.home.path.join("chats");
        // More older stores with a log than a whole read keeps, and the one
        // a CLI resumed sorts after all of them.
        let older = MAX_ENTRIES + ASKED_PER_PASS.min(64);
        for n in 0..older {
            a_store(&chats, SECOND, &format!("5c0ffee1-0000-4000-8000-{n:012}"));
        }
        a_chat(&f, CHAT);
        let last = chats.join("f".repeat(32));
        fs::create_dir_all(&last).unwrap();
        fs::rename(f.dir(BUCKET, CHAT), last.join(CHAT)).unwrap();
        let cli = ProcessInfo {
            started_at_ms: crate::model::now_ms() + 60_000,
            ..cli(&f.home)
        };
        let processes = std::slice::from_ref(&cli);
        let mut collector = CursorCollector::new();
        until(
            || f.pass(&mut collector, processes, &[(CHAT, cli.key)]).0,
            |result| !result.agents.is_empty(),
        );
    }

    #[test]
    fn the_coverage_note_counts_each_store_a_pass_left_unasked_once() {
        let f = Fixture::new();
        let chats = f.home.path.join("chats");
        let hour_ago = crate::model::now_ms() - 3_600_000;
        // More held older stores than a pass asks about first, so some of
        // them wait their turn with the others, beside recent stores and
        // older ones that none holds.
        let rotated = ASKED_PER_PASS - (ASKED_PER_PASS / 4).max(1);
        let first = rotated - (rotated / 4).max(1);
        let recent: BTreeSet<PathBuf> = (0..20)
            .map(|n| {
                a_store(
                    &chats,
                    &"1".repeat(32),
                    &format!("5c0ffee1-0000-4000-8000-{n:012}"),
                )
                .join("store.db")
            })
            .collect();
        let held: Vec<String> = (0..first + 2)
            .map(|n| format!("5c0ffee2-0000-4000-8000-{n:012}"))
            .collect();
        let older: BTreeSet<PathBuf> = held
            .iter()
            .cloned()
            .chain((0..10).map(|n| format!("5c0ffee3-0000-4000-8000-{n:012}")))
            .map(|id| {
                let dir = a_store(&chats, SECOND, &id);
                set_folder_written(&dir, hour_ago - 3_600_000);
                dir.join("store.db")
            })
            .collect();
        let started = |pid| ProcessInfo {
            started_at_ms: hour_ago,
            ..ProcessInfo {
                key: ProcessKey {
                    pid,
                    started: u64::from(pid) * 10,
                },
                ..cli(&f.home)
            }
        };
        // One CLI resumed the held ones, and one shows no chat, so the older
        // stores are asked about.
        let (a, b) = (started(4100), started(4200));
        let processes = [a.clone(), b];
        let holds: Vec<(&str, ProcessKey)> = held.iter().map(|id| (id.as_str(), a.key)).collect();
        let all: BTreeSet<PathBuf> = recent.union(&older).cloned().collect();
        let held_stores: BTreeSet<PathBuf> = holds
            .iter()
            .map(|(id, _)| chats.join(SECOND).join(id).join("store.db"))
            .collect();
        let mut collector = CursorCollector::new();
        let mut shown = 0;
        // What waits: the stores not asked about yet, and the held ones,
        // which are asked about again every pass.
        let mut unanswered = all.clone();
        let mut found = BTreeSet::new();
        for _ in 0..8 {
            let (result, asked) = f.pass(&mut collector, &processes, &holds);
            shown = shown.max(result.agents.len());
            let asked: BTreeSet<PathBuf> = asked.into_iter().collect();
            claims_nothing(&result);
            let left = unanswered
                .union(&found)
                .filter(|s| !asked.contains(*s))
                .count();
            unanswered.retain(|s| !asked.contains(s));
            found.extend(asked.intersection(&held_stores).cloned());
            let Some(note) = unasked(&result) else {
                assert_eq!(left, 0, "{:?}", result.diagnostics);
                continue;
            };
            assert!(
                note.contains(&format!("{left} chat stores wait to be asked about;")),
                "{note}"
            );
            assert!(
                note.contains(&format!(
                    "this pass asked about {}, and a pass asks about at most {ASKED_PER_PASS}",
                    asked.len()
                )),
                "{note}"
            );
        }
        // The held ones were found, more of them than a pass asks first.
        assert_eq!(shown, held.len().min(MAX_SESSIONS));
    }

    #[test]
    fn older_stores_are_asked_about_while_a_cli_shows_no_chat_and_wait_only_beyond_a_pass() {
        let f = Fixture::new();
        let chats = f.home.path.join("chats");
        let hour_ago = crate::model::now_ms() - 3_600_000;
        a_chat(&f, CHAT);
        // More older stores than a quarter of a pass, and fewer than a pass
        // leaves beside the current one.
        let older = (ASKED_PER_PASS / 4).max(1) + 1;
        assert!(older < ASKED_PER_PASS);
        for n in 0..older {
            let dir = a_store(&chats, SECOND, &format!("5c0ffee3-0000-4000-8000-{n:012}"));
            set_folder_written(&dir, hour_ago - 3_600_000);
        }
        let started = |pid| ProcessInfo {
            started_at_ms: hour_ago,
            ..ProcessInfo {
                key: ProcessKey {
                    pid,
                    started: u64::from(pid) * 10,
                },
                ..cli(&f.home)
            }
        };
        let (a, b) = (started(4100), started(4200));
        let holds = [(CHAT, a.key)];
        // The CLI shows its chat: the older stores are not asked about, and
        // no note says that any waits.
        let mut collector = CursorCollector::new();
        let one = std::slice::from_ref(&a);
        f.pass(&mut collector, one, &holds);
        let (result, asked) = f.pass(&mut collector, one, &holds);
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(unasked(&result), None);
        // A second CLI before its first prompt: the pass that sees it asks
        // about the current store and every older one, and no note stands.
        let both = [a.clone(), b];
        let (result, asked) = f.pass(&mut collector, &both, &holds);
        assert_eq!(asked.len(), 1 + older, "{asked:?}");
        assert_eq!(unasked(&result), None, "{:?}", result.diagnostics);
        for _ in 0..3 {
            let (result, _) = f.pass(&mut collector, &both, &holds);
            assert_eq!(unasked(&result), None, "{:?}", result.diagnostics);
        }
    }

    #[test]
    fn a_lone_older_store_keeps_one_question_from_the_changed_stores() {
        let f = Fixture::new();
        let chats = f.home.path.join("chats");
        let hour_ago = crate::model::now_ms() - 3_600_000;
        // More changed stores than a pass less its quarter, and with the one
        // older store no more than a pass asks about.
        let changed = ASKED_PER_PASS - ASKED_PER_PASS / 4 + 1;
        assert!(changed < ASKED_PER_PASS);
        for n in 0..changed {
            a_store(&chats, SECOND, &format!("5c0ffee3-0000-4000-8000-{n:012}"));
        }
        let dir = a_store(&chats, SECOND, "5c0ffee3-0000-4000-9000-000000000000");
        set_folder_written(&dir, hour_ago - 3_600_000);
        let cli = ProcessInfo {
            started_at_ms: hour_ago,
            ..cli(&f.home)
        };
        let processes = std::slice::from_ref(&cli);
        let (result, asked) = f.pass(&mut CursorCollector::new(), processes, &[]);
        assert_eq!(asked.len(), changed + 1, "{asked:?}");
        assert_eq!(unasked(&result), None, "{:?}", result.diagnostics);
    }

    #[test]
    fn a_worker_or_acp_process_owns_no_chat_and_a_one_word_prompt_leaves_the_surface_unknown() {
        let f = Fixture::new();
        a_chat(&f, CHAT);
        for words in [&["worker-server"][..], &["acp"]] {
            let server = ProcessInfo {
                provider_home: Some(crate::model::ProcessHome::Resolved(f.home.path.clone())),
                ..process(4102, words)
            };
            let (result, asked) = f.pass(
                &mut CursorCollector::new(),
                std::slice::from_ref(&server),
                &[(CHAT, server.key)],
            );
            assert!(result.agents.is_empty(), "{words:?}");
            assert!(asked.is_empty(), "{words:?}: {asked:?}");
        }
        // A one-word prompt, or a subcommand: the CLI's own list tells.
        let word = ProcessInfo {
            provider_home: Some(crate::model::ProcessHome::Resolved(f.home.path.clone())),
            ..process(4103, &["-p", "summarize"])
        };
        assert_eq!(label(&word), "Cursor CLI or command");
        let processes = std::slice::from_ref(&word);
        let (result, _) = f.pass(&mut CursorCollector::new(), processes, &[(CHAT, word.key)]);
        assert_eq!(result.agents.len(), 1);
        let row = &result.agents[0];
        // The wire promises no source without a surface; a note says why,
        // which `explain` and both detail views show.
        assert_eq!((&row.surface, &row.surface_source), (&None, &None));
        assert!(
            row.notes
                .iter()
                .any(|n| n.contains("may be a subcommand or a one-word prompt")),
            "{:?}",
            row.notes
        );
        let details: Vec<&String> = result
            .verdicts
            .iter()
            .filter(|v| v.row_id.as_deref() == Some(row.id.as_str()))
            .flat_map(|v| &v.details)
            .collect();
        assert!(
            details
                .iter()
                .any(|d| d.starts_with("note: ") && d.contains("one-word prompt")),
            "{details:?}"
        );
    }

    /// A chat is shown while a running process holds its store, as the
    /// system answers it, and not once that process has ended.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_chat_is_shown_while_a_running_process_holds_its_store() {
        let f = Fixture::new();
        let chat = Chat {
            messages: vec![prompt()],
            in_flight: None,
            context: None,
            run: None,
        };
        for id in [CHAT, OTHER] {
            f.meta(id, None, false);
            f.store(id, &chat);
        }
        let store = f.dir(BUCKET, CHAT).join("store.db");
        let holder = crate::platform::tests::Holder::start(&[&store]);
        let cli = ProcessInfo {
            key: holder.key(),
            ..cli(&f.home)
        };
        let mut collector = CursorCollector::new();
        let stop = AtomicBool::new(false);
        let mut pass = || {
            let mut results = collector.collect_homes(
                &read(&f.home),
                std::slice::from_ref(&cli),
                &stop,
                |files, candidates| {
                    crate::platform::file_owners(files, candidates, &Missed::default(), &stop)
                },
            );
            results.pop().expect("the home's result").1
        };
        let result = pass();
        assert_eq!(result.agents.len(), 1, "{:?}", result.diagnostics);
        let row = &result.agents[0];
        assert_eq!(row.conversation.session_id, CHAT);
        assert_eq!(row.liveness, Liveness::Confirmed);
        assert_eq!(row.evidence, crate::platform::CURSOR_OWNER);
        drop(holder);
        assert!(pass().agents.is_empty());
    }
}
