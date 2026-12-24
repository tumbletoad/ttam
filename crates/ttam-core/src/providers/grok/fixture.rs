//! A session folder written as Grok CLI 1.0.92 writes one, from invented
//! values, for the tests and the JSON samples.

use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const TS: &str = "2026-11-24T08:00:00.000Z";

/// `<sessions>/<folder of cwd>/<id>`, made.
pub(crate) fn dir(home: &Path, cwd: &str, id: &str) -> PathBuf {
    let folder: String = cwd
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    let dir = home.join("sessions").join(folder).join(id);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// The events of a session's start, before any prompt.
pub(crate) fn start() -> Vec<serde_json::Value> {
    vec![
        json!({"ts": TS, "type": "mcp_config_resolved", "servers": [], "disabled": []}),
        json!({"ts": TS, "type": "mcp_init_completed", "total_servers": 0}),
    ]
}

/// The events of a turn on `model` up to `phase`, and its end when
/// `phase` is `None`.
pub(crate) fn turn(model: &str, phase: Option<&str>, at: &str) -> Vec<serde_json::Value> {
    let mut events = vec![
        json!({"ts": at, "type": "turn_started", "turn_number": 0, "model_id": model,
            "session_relationship": "primary"}),
        json!({"ts": at, "type": "loop_started", "loop_index": 0}),
        json!({"ts": at, "type": "phase_changed", "phase": "waiting_for_model"}),
        json!({"ts": at, "type": "first_token"}),
    ];
    events.extend(
        (0..40).map(|_| json!({"ts": at, "type": "phase_changed", "phase": "streaming_text"})),
    );
    match phase {
        None => events.push(json!({"ts": at, "type": "turn_ended", "outcome": "completed"})),
        Some(phase) => events.push(json!({"ts": at, "type": "phase_changed", "phase": phase})),
    }
    events
}

pub(crate) fn events(dir: &Path, events: &[serde_json::Value]) {
    let text: String = events.iter().map(|e| format!("{e}\n")).collect();
    fs::write(dir.join("events.jsonl"), text).unwrap();
}

pub(crate) fn summary(
    dir: &Path,
    id: &str,
    cwd: &str,
    model: &str,
    title: Option<&str>,
    created: &str,
) {
    let mut summary = json!({"info": {"id": id, "cwd": cwd}, "agent_id": id,
        "created_at": created, "updated_at": created, "num_messages": 2,
        "current_model_id": model, "agent_name": "grok-build-plan",
        "sandbox_profile": "off", "reasoning_effort": "high"});
    if let Some(title) = title {
        summary["generated_title"] = json!(title);
    }
    fs::write(dir.join("summary.json"), summary.to_string()).unwrap();
}

/// Another value for one field of a JSON file.
pub(crate) fn set(path: &Path, field: &str, value: &str) {
    let mut file: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    file[field] = json!(value);
    fs::write(path, file.to_string()).unwrap();
}

/// A session's kind as Grok CLI 1.0.116 writes it: `subagent`, `headless`
/// for one of `grok -p`, and none for one of the TUI.
pub(crate) fn session_kind(dir: &Path, kind: &str) {
    set(&dir.join("summary.json"), "session_kind", kind);
}

/// What Grok CLI 1.0.116 writes of a subagent: its session's kind, and in
/// the folder of the session that started it what it was started for.
pub(crate) fn subagent(root: &Path, dir: &Path, kind: &str, task: &str) {
    let id = dir.file_name().unwrap().to_str().unwrap();
    session_kind(dir, "subagent");
    let meta = root.join("subagents").join(id);
    fs::create_dir_all(&meta).unwrap();
    let meta = meta.join("meta.json");
    let told = json!({"subagent_id": id, "child_session_id": id, "subagent_type": kind,
        "parent_session_id": root.file_name().unwrap().to_str().unwrap(),
        "description": task, "prompt": "synthetic", "status": "running", "started_at": TS});
    fs::write(meta, told.to_string()).unwrap();
}

pub(crate) fn signals(dir: &Path, turns: u64, used: u64, window: u64) {
    let signals = json!({"turnCount": turns, "contextTokensUsed": used,
        "contextWindowTokens": window, "contextWindowUsage": used * 100 / window,
        "primaryModelId": "synthetic"});
    fs::write(dir.join("signals.json"), signals.to_string()).unwrap();
}
