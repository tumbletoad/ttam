//! Which live thread spawned which.

use super::databases::{Edge, is_root_source};
use super::thread::Thread;
use super::{MAX_SESSIONS, valid_session_id};
use crate::diagnostics::Diagnostics;
use std::collections::{HashMap, HashSet};

/// What a pass read of the parent of a thread.
pub(super) enum Parent {
    /// Nothing that tells: the row may be a child thread in its parent's
    /// process.
    Unchecked,
    Root,
    /// The session it names.
    Of(String),
}

impl Parent {
    /// `source` is the source of the thread row that was read.
    pub(super) fn of(edge: Option<Edge>, source: Option<&str>) -> Self {
        match edge {
            Some(Edge::To(Some(parent))) => Self::Of(parent),
            // Only a thread whose source does not say it is a subagent can
            // be a root without a spawn edge.
            Some(Edge::Root) if is_root_source(source) => Self::Root,
            // An edge without a parent leaves the parent unknown.
            _ => Self::Unchecked,
        }
    }
}

/// The IDs of the rows that kill must not treat as roots.
#[derive(Default)]
pub(super) struct Unlinked {
    /// They name a parent without a resolved parent row, so each may be a
    /// child thread inside its parent's process.
    pub(super) unobserved: Vec<String>,
    /// Their parent status could not be read this cycle.
    pub(super) unchecked: Vec<String>,
}

/// Point each row at its parent's.
pub(super) fn link(threads: &mut [Thread], diagnostics: &mut Diagnostics) -> Unlinked {
    let rows: HashMap<&str, String> = threads
        .iter()
        .map(|t| (t.session(), t.agent.id.clone()))
        .collect();
    let parents: HashMap<&str, String> = threads
        .iter()
        .filter_map(|t| match &t.parent {
            Parent::Of(parent) => Some((t.session(), parent.clone())),
            Parent::Unchecked | Parent::Root => None,
        })
        .collect();
    let mut unlinked = Unlinked::default();
    for thread in threads {
        let session = thread.session();
        let agent = &mut thread.agent;
        match &thread.parent {
            Parent::Root => {}
            Parent::Unchecked => {
                agent
                    .notes
                    .push("TTAM cannot tell whether another session started it.".into());
                unlinked.unchecked.push(agent.id.clone());
            }
            Parent::Of(parent)
                if !valid_session_id(parent)
                    || parent == session
                    || has_cycle(session, &parents) =>
            {
                agent.notes.push(
                    "TTAM could not verify the parent that Codex names for it, so it shows without one."
                        .into(),
                );
                diagnostics.warn(
                    "parent-cycle",
                    "A session shows without its parent: TTAM could not verify the one that Codex names.",
                );
                unlinked.unobserved.push(agent.id.clone());
            }
            Parent::Of(parent) => {
                match rows.get(parent.as_str()) {
                    Some(row) => agent.parent_id = Some(row.clone()),
                    None => {
                        agent.notes.push("TTAM shows no row for its parent in this home, so it shows without one.".into());
                        unlinked.unobserved.push(agent.id.clone());
                    }
                }
            }
        }
    }
    unlinked
}

fn has_cycle(start: &str, parents: &HashMap<&str, String>) -> bool {
    let mut visited = HashSet::new();
    let mut cursor = start;
    for _ in 0..=MAX_SESSIONS {
        if !visited.insert(cursor) {
            return true;
        }
        let Some(next) = parents.get(cursor) else {
            return false;
        };
        cursor = next;
    }
    true
}
