//! A chat's store, `store.db`: what its newest root records of the context and
//! the newest turn, and the model that the newest answer names.

use crate::model::now_ms;
use crate::providers::database::{self, Unread};
use crate::providers::held::{MAX_META, text};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use std::path::Path;
use std::time::Instant;

/// The largest root read: each message of the chat adds 34 bytes to it.
const MAX_ROOT: i64 = 4 * 1024 * 1024;
pub(super) const MAX_MESSAGE: i64 = 256 * 1024;
/// Messages read back from the newest to find the newest answer.
const NEWEST_MESSAGES: usize = 4;
/// A turn that was stopped looks like one that runs (docs/design.md).
pub(crate) const TURN_OPEN: &str = "the chat's store records no end of its newest turn, which runs, waits for you or was stopped without a record";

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
pub(super) enum Turn {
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
    pub(super) fn source(self) -> &'static str {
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
pub(super) struct Store {
    /// The store names a root TTAM could read.
    pub(super) root: bool,
    /// Tokens of the context, and the window, as the root records them.
    pub(super) context: Option<(u64, u64)>,
    pub(super) turn: Turn,
    /// The model the newest answer names.
    pub(super) model: Option<String>,
    /// The reader stopped at a message it could not read, which may be a
    /// newer answer that names another model.
    pub(super) unread_message: bool,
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

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn unhex(text: &str) -> Option<Vec<u8>> {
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

pub(super) fn read(path: &Path, deadline: Instant) -> Result<Store, Unread> {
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
