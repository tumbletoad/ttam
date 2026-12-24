//! Which row each child of a session stands under.

use super::roots::Root;
use super::warn;
use crate::explain::row_details;
use crate::model::{Agent, Provider, ProviderResult, Verdict, VerdictStatus};
use std::collections::HashMap;

const MAX_DEPTH: usize = 16;

/// A child's identity among one root's children: its workflow run (`None`
/// for a native subagent) and its agent ID. Agent IDs can repeat across
/// workflow runs.
pub(super) type ChildKey = (Option<String>, String);

pub(super) struct Candidate {
    pub(super) subject: &'static str,
    pub(super) key: ChildKey,
    /// The provider's parent agent ID, if any.
    pub(super) parent: Option<String>,
    pub(super) started: u64,
    pub(super) agent: Option<Agent>,
}

impl Candidate {
    fn label(&self) -> String {
        match &self.key {
            (Some(run), id) => format!("{run}/{id}"),
            (None, id) => id.clone(),
        }
    }
}

/// Which candidate a child's parent agent ID names: a member of the child's
/// own workflow run first, then a native subagent. A native subagent may name
/// a workflow member only when exactly one run has that agent ID. `None`
/// when no candidate matches or the match would be a guess between runs.
pub(super) fn parent_key(
    candidates: &[Candidate],
    run: &Option<String>,
    parent: &str,
) -> Option<ChildKey> {
    let exists = |key: &ChildKey| candidates.iter().any(|c| &c.key == key);
    let own = (run.clone(), parent.to_owned());
    if exists(&own) {
        return Some(own);
    }
    let native = (None, parent.to_owned());
    if exists(&native) {
        return Some(native);
    }
    if run.is_some() {
        return None;
    }
    let mut members = candidates
        .iter()
        .filter(|c| c.key.0.is_some() && c.key.1 == parent);
    match (members.next(), members.next()) {
        (Some(only), None) => Some(only.key.clone()),
        _ => None,
    }
}

/// Give the children of `root`, whose row is `root_id`, their rows. Explicit
/// nesting resolves only through live candidates: an unknown or terminal
/// parent never silently turns a child into the root's. Gives the row IDs of
/// the children without one.
pub(super) fn admit(
    root: &Root,
    root_id: &str,
    mut candidates: Vec<Candidate>,
    out: &mut ProviderResult,
) -> Vec<String> {
    let verdict = |subject, status, reason: String| {
        Verdict::new(Provider::Claude, subject, status, reason)
            .process(root.process.key)
            .session(root.session.clone())
    };
    // Parent keys are fixed before admission, so the order candidates were
    // found in cannot change the hierarchy.
    let parents: Vec<Option<Option<ChildKey>>> = candidates
        .iter()
        .map(|c| {
            c.parent
                .as_deref()
                .map(|parent| parent_key(&candidates, &c.key.0, parent))
        })
        .collect();
    let mut admitted: HashMap<ChildKey, (String, u64)> = HashMap::new();
    for _ in 0..MAX_DEPTH {
        let mut changed = false;
        for (candidate, parent_key) in candidates.iter_mut().zip(&parents) {
            let parent = match parent_key {
                // Each was already seen to run in this process.
                None => Some((root_id, 0)),
                Some(None) => None,
                Some(Some(key)) => admitted.get(key).map(|(id, at)| (id.as_str(), *at)),
            };
            let Some((parent_id, _)) = parent.filter(|(_, at)| candidate.started >= *at) else {
                continue;
            };
            let Some(mut child) = candidate.agent.take() else {
                continue;
            };
            child.parent_id = Some(parent_id.to_owned());
            admitted.insert(candidate.key.clone(), (child.id.clone(), candidate.started));
            let shown = verdict(
                candidate.subject,
                VerdictStatus::Shown,
                child.evidence.clone(),
            );
            out.verdict(row_details(shown.row(child.id.clone()), &child));
            out.agents.push(child);
            changed = true;
        }
        if !changed {
            break;
        }
    }
    if candidates.iter().any(|c| c.agent.is_some()) {
        warn(
            out,
            "child hierarchy has a missing, stale, cyclic or too-deep parent; children omitted",
        );
    }
    let mut unresolved = Vec::new();
    for candidate in &candidates {
        let Some(child) = &candidate.agent else {
            continue;
        };
        unresolved.push(child.id.clone());
        out.verdict(
            verdict(
                candidate.subject,
                VerdictStatus::Rejected,
                "parent is missing, not live, started later, cyclic or too deep".into(),
            )
            .detail(format!("child {}", candidate.label())),
        );
    }
    unresolved
}
