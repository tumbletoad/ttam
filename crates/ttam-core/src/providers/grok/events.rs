//! What the end of a session's `events.jsonl` tells of its newest turn.

use crate::model::{Activity, unix_ms};
use crate::providers::held::text;
use crate::token_usage::lenient;
use serde::Deserialize;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// The end of `events.jsonl` that is read: Grok writes a `phase_changed`
/// line for every streamed chunk, so the turn's state is at its end.
pub(super) const TAIL: u64 = 64 * 1024;

/// A line of `events.jsonl`, as far as it is read.
#[derive(Deserialize)]
pub(super) struct Event {
    #[serde(rename = "type")]
    kind: String,
    ts: Option<String>,
    phase: Option<String>,
    model_id: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    tool_name: Option<String>,
}

/// A turn's state, with what showed it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct State {
    pub(super) activity: Activity,
    pub(super) source: &'static str,
    /// When it began, where the tail reaches back that far.
    pub(super) since_ms: Option<u64>,
}

/// What the end of `events.jsonl` says.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Tail {
    /// The state of the newest turn, with what showed it; `None` when no
    /// turn event is in the tail.
    pub(super) state: Option<State>,
    /// A turn event is in the tail, of this process or of one before it.
    pub(super) turned: bool,
    /// When the newest line was written.
    pub(super) last_ms: Option<u64>,
    /// The model the newest `turn_started` names.
    pub(super) model: Option<String>,
    /// The tool of the newest `tool_started`, if that one names it.
    pub(super) tool: Option<String>,
}

/// The state a turn-level event shows. An approval asked for and not yet
/// answered waits; Grok writes the question and its answer in the same
/// millisecond for a call that needs none.
fn turn_event(event: &Event) -> Option<(Activity, &'static str)> {
    Some(match (event.kind.as_str(), event.phase.as_deref()) {
        ("turn_ended", _) => (Activity::Idle, "events.jsonl: the newest turn ended"),
        ("permission_requested", _) => (
            Activity::Waiting,
            "events.jsonl: a tool call waits for approval",
        ),
        ("tool_started", _) | ("phase_changed", Some("tool_execution")) => {
            (Activity::Working, "events.jsonl: a tool runs")
        }
        ("turn_started" | "loop_started" | "first_token" | "permission_resolved", _)
        | ("phase_changed", _) => (Activity::Working, "events.jsonl: a turn is under way"),
        _ => return None,
    })
}

/// The state the newest turn-level event written since `since` shows.
/// Grok writes no end event when its process stops mid-turn, so an older
/// event is the state of a process before this one: a session with a turn
/// only before its process started is idle.
pub(super) fn turn_state(events: &[Event], since: Option<u64>) -> Option<State> {
    let at = |event: &Event| event.ts.as_deref().and_then(unix_ms);
    let ours = |event: &&Event| match (since, at(event)) {
        (Some(since), Some(at)) => at >= since,
        _ => true,
    };
    let mut newest_first = events.iter().rev().filter(ours).filter_map(|event| {
        let (activity, source) = turn_event(event)?;
        Some((activity, source, event))
    });
    if let Some((activity, source, event)) = newest_first.next() {
        let mut since_ms = at(event);
        if activity == Activity::Working && event.kind != "turn_started" {
            // Work goes back to its turn's start or to your last answer. A
            // question answered in its own millisecond was not put to you.
            let began = newest_first.find_map(|(activity, _, event)| {
                let earlier = at(event);
                if activity != Activity::Working && earlier != since_ms {
                    return Some(since_ms);
                }
                since_ms = earlier;
                (event.kind == "turn_started").then_some(since_ms)
            });
            since_ms = began.flatten();
        }
        return Some(State {
            activity,
            source,
            since_ms,
        });
    }
    events
        .iter()
        .any(|e| turn_event(e).is_some())
        .then_some(State {
            activity: Activity::Idle,
            source: "events.jsonl: no turn began since its process started",
            since_ms: None,
        })
}

/// The tail of `events.jsonl`, its state as of a process that started at
/// `since`; `None` when it could not be read.
pub(super) fn read_tail(path: &Path, since: Option<u64>) -> Option<Tail> {
    crate::watch::progress();
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes).ok()?;
    let mut lines = bytes.split(|&b| b == b'\n');
    // A tail that starts within a line begins with the rest of it.
    if start > 0 {
        lines.next();
    }
    let events: Vec<Event> = lines
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect();
    Some(Tail {
        state: turn_state(&events, since),
        turned: events.iter().any(|e| turn_event(e).is_some()),
        last_ms: events
            .iter()
            .rev()
            .find_map(|e| e.ts.as_deref().and_then(unix_ms)),
        model: events
            .iter()
            .rev()
            .filter(|e| e.kind == "turn_started")
            .find_map(|e| e.model_id.as_deref().and_then(text)),
        tool: events
            .iter()
            .rev()
            .find(|e| e.kind == "tool_started")
            .and_then(|e| e.tool_name.as_deref().and_then(text)),
    })
}
