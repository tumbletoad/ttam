//! Chats as the CLI writes them, from invented values, for the tests and the
//! JSON samples. The CLI 2026.12.15 also records the newest run.

use super::store::{hex, unhex};
use crate::providers::database;
use rusqlite::params;
use serde_json::json;
use std::fs;
use std::path::Path;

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
