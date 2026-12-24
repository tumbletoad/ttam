//! Passive Codex metadata. A thread row is never evidence of a live session.
//!
//! Native history is read through its indexes, without loading transcript/item JSON.
//! In particular, an open writer lock means loaded, and a retained spawn edge does
//! not mean live. A native rollout token reading is usable only when its timestamp
//! covers the latest persisted turn; startup-only rollouts remain unknown.

mod databases;
mod owners;
mod parents;
mod rollout;
mod thread;

use super::MAX_DIAGNOSTICS;
use crate::diagnostics::Diagnostics;
use crate::explain::row_details;
use crate::model::{
    Home, ProcessInfo, Provider, ProviderResult, SessionOwner, Verdict, VerdictStatus,
};
pub(crate) use databases::TURN_STATUS;
use owners::Admitted;
use rollout::Rollout;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use thread::Pass;

const MAX_SESSIONS: usize = 256;
const MAX_HOME_ENTRIES: usize = 4096;

#[cfg(not(test))]
const COLLECTION_BUDGET: Duration = Duration::from_millis(200);
/// Under a fully parallel test run the wall-clock budget would defer reads at
/// random. Tests that cover the deadline pass their own.
#[cfg(test)]
const COLLECTION_BUDGET: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct CodexCollector {
    /// Per home and live session.
    rollouts: HashMap<PathBuf, HashMap<String, Rollout>>,
    /// Per home: the order its writer locks are asked about in.
    rotations: HashMap<PathBuf, crate::platform::Rotation>,
    /// A test's own collection budget in place of `COLLECTION_BUDGET`.
    #[cfg(test)]
    budget: Option<Duration>,
}

impl CodexCollector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn collect(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        owners: &[SessionOwner],
    ) -> ProviderResult {
        let mut diagnostics = diagnostics(home);
        let mut verdicts = Vec::new();
        let Admitted {
            sessions,
            unchecked: unchecked_owners,
        } = owners::admit(owners, processes, &mut verdicts, &mut diagnostics);
        let mut kept = self.rollouts.remove(&home.path).unwrap_or_default();
        if sessions.is_empty() {
            return ProviderResult {
                diagnostics: diagnostics.items,
                verdicts,
                unchecked_owners,
                ..ProviderResult::default()
            };
        }

        #[cfg(not(test))]
        let budget = COLLECTION_BUDGET;
        #[cfg(test)]
        let budget = self.budget.unwrap_or(COLLECTION_BUDGET);
        let deadline = Instant::now() + budget;
        let mut pass = Pass::open(home, &sessions, deadline, diagnostics);
        let mut threads: Vec<_> = sessions
            .into_iter()
            .map(|(owner, process)| {
                let rollout = kept.remove(&owner.session_id).unwrap_or_default();
                pass.read(owner, process, rollout)
            })
            .collect();
        let current = pass.latest_turns(&threads);
        let mut diagnostics = pass.diagnostics;
        let mut output_written = HashMap::new();
        for thread in &mut threads {
            let written = thread.settle(current.get(thread.session()), &mut diagnostics);
            let agent = &thread.agent;
            if let Some(written) = written {
                output_written.insert(agent.id.clone(), written);
            }
            let shown = owners::verdict(
                thread.owner,
                VerdictStatus::Shown,
                "exact live process ownership",
            );
            verdicts.push(row_details(shown.row(agent.id.clone()), agent));
        }
        verdicts.truncate(crate::model::MAX_VERDICTS);
        let unlinked = parents::link(&mut threads, &mut diagnostics);
        let mut agents = Vec::with_capacity(threads.len());
        let mut rollouts = HashMap::with_capacity(threads.len());
        for thread in threads {
            rollouts.insert(thread.session().to_owned(), thread.rollout);
            agents.push(thread.agent);
        }
        self.rollouts.insert(home.path.clone(), rollouts);
        ProviderResult {
            agents,
            diagnostics: diagnostics.items,
            verdicts,
            unobserved_parents: unlinked.unobserved,
            unchecked_parents: unlinked.unchecked,
            unchecked_owners,
            unread_rows: Default::default(),
            output_written,
            // Every bounded read stops at the deadline, inside an owner's
            // reads too, and the clock only moves on: a pass that met it
            // anywhere ends past it.
            incomplete: Instant::now() >= deadline,
        }
    }
}

impl crate::providers::Sessions for CodexCollector {
    fn collect(
        &mut self,
        homes: &crate::homes::PassHomes,
        processes: &mut [ProcessInfo],
        missed: &crate::model::Missed,
        stop: &AtomicBool,
    ) -> Vec<(String, ProviderResult)> {
        let homes = &homes.read;
        let mut results = Vec::with_capacity(homes.len());
        for home in homes {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let subject = crate::watch::Subject::Home(Provider::Codex, &home.label);
            let Some(result) = crate::watch::reading(subject, || {
                let rotation = self.rotations.entry(home.path.clone()).or_default();
                let ownership =
                    crate::platform::codex_owners(home, processes, missed, rotation, stop);
                if stop.load(Ordering::Relaxed) {
                    return None;
                }
                let mut result = self.collect(home, processes, &ownership.owners);
                result.unchecked_owners.extend(ownership.unchecked_owners);
                result.diagnostics.splice(0..0, ownership.diagnostics);
                Some(result)
            }) else {
                break;
            };
            results.push((home.id(Provider::Codex), result));
        }
        results
    }

    fn unowned(
        &self,
        process: &ProcessInfo,
        listed: &[Home],
        _: &[Home],
        looks: &mut crate::homes::Looks,
    ) -> Option<Verdict> {
        let home = crate::providers::home_not_read(process, listed, looks);
        Some(unowned(process, home))
    }

    fn forget(&mut self, home: &Path) {
        self.rollouts.remove(home);
        self.rotations.remove(home);
    }
}

/// The decision on a Codex process that owns no row: a session owner in a
/// home the pass did not read (`home`, see
/// [`crate::providers::home_not_read`]) or without ownership evidence, or
/// an infrastructure helper.
pub(crate) fn unowned(process: &ProcessInfo, home: Option<String>) -> Verdict {
    let mode = crate::platform::codex_mode(process);
    let label = mode.label();
    let owner = !matches!(mode, crate::platform::CodexMode::Helper(_));
    let (status, reason) = match (owner, home) {
        (true, Some(home)) => (VerdictStatus::Unknown, format!("{label} {home}")),
        (true, None) => (
            VerdictStatus::Unknown,
            format!(
                "{label} without exact session ownership evidence (no owned per-thread writer resource or open rollout)"
            ),
        ),
        (false, _) => (
            VerdictStatus::Rejected,
            format!("{label}: infrastructure helper, not a session owner"),
        ),
    };
    Verdict::new(Provider::Codex, "process", status, reason).process(process.key)
}

fn clean_metadata(value: String, max: usize) -> Option<String> {
    let clean: String = value
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(*c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    let clean = bounded(clean.trim().to_owned(), max);
    super::shows(&clean).then_some(clean)
}

fn project_basename(project: &str) -> Option<String> {
    project
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .and_then(|s| clean_metadata(s.to_owned(), 128))
}

fn short_id(id: &str) -> &str {
    &id[..id.len().min(8)] // identities are ASCII, checked before use
}

fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn diagnostics(home: &Home) -> Diagnostics {
    Diagnostics::new(format!("codex:{}", home.label), MAX_DIAGNOSTICS)
}

fn bounded(mut value: String, max: usize) -> String {
    if value.len() > max {
        let mut end = max;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        value.truncate(end);
    }
    value
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "the tests write the provider's databases"
)]
mod tests;
