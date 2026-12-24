//! What agy's databases say of a conversation: its row in the home's summaries
//! and the newest of its steps.

use crate::diagnostics::Diagnostics;
use crate::model::Activity;
use crate::providers::database::{self, Unread};
use rusqlite::{Connection, OptionalExtension, types::ValueRef};
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

/// The agy step type of a `run_command` tool call.
pub(super) const STEP_RUN_COMMAND: i64 = 132;
/// The agy step type of a user's input.
pub(super) const STEP_USER_INPUT: i64 = 14;
pub(super) const STEP_RUNNING: i64 = 2;
pub(super) const STEP_DONE: i64 = 3;

/// A conversation's row in `conversation_summaries.db`.
#[derive(Debug, Default, Clone)]
pub(super) struct Summary {
    status: Option<String>,
    not_fully_idle: Option<bool>,
    killed: Option<bool>,
    pub(super) workspace: Option<String>,
    pub(super) parent: Option<String>,
    pub(super) title: Option<String>,
    pub(super) agent: Option<String>,
}

/// The newest row of a conversation's `steps`: its type and status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Step {
    kind: Option<i64>,
    status: Option<i64>,
}

/// What a session is doing, from its newest step and its summary, and the
/// evidence.
pub(super) fn activity(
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

fn flag(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "1",
        Some(false) => "0",
        None => "unknown",
    }
}

/// The summary rows of `ids`, read from the home's summary database. `None`
/// when the database could not be read.
pub(super) fn summaries(
    home: &Path,
    ids: &[&str],
    deadline: Instant,
    diagnostics: &mut Diagnostics,
) -> Option<HashMap<String, Summary>> {
    if ids.is_empty() {
        return Some(HashMap::new());
    }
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
pub(super) fn newest_step(
    home: &Path,
    id: &str,
    deadline: Instant,
) -> Result<Option<Step>, Unread> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
