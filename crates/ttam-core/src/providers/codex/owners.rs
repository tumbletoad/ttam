//! Which of the observed session owners a pass reads.

use super::{MAX_HOME_ENTRIES, MAX_SESSIONS, valid_session_id};
use crate::diagnostics::Diagnostics;
use crate::model::{ProcessInfo, ProcessKey, Provider, SessionOwner, Verdict, VerdictStatus};
use std::collections::{HashMap, HashSet};

/// The owners a pass reads, and those it leaves out.
pub(super) struct Admitted<'a> {
    /// Each session once, with the process that holds it.
    pub(super) sessions: Vec<(&'a SessionOwner, &'a ProcessInfo)>,
    /// The processes that may hold a session no row of theirs shows, which
    /// would be missing from the count used to decide whether to end them.
    pub(super) unchecked: HashSet<ProcessKey>,
}

/// Take from `owners`, whose discovery has a bound of its own, the sessions
/// to read, and say of every other one why it is left out.
pub(super) fn admit<'a>(
    owners: &'a [SessionOwner],
    processes: &'a [ProcessInfo],
    verdicts: &mut Vec<Verdict>,
    diagnostics: &mut Diagnostics,
) -> Admitted<'a> {
    let live: HashMap<_, _> = processes.iter().map(|p| (p.key, p)).collect();
    let mut sessions = Vec::new();
    let mut shown_by = HashMap::new();
    for owner in owners.iter().take(MAX_HOME_ENTRIES) {
        let session = owner.session_id.as_str();
        let reason = match live.get(&owner.owner) {
            _ if !valid_session_id(session) => {
                diagnostics.warn(
                    "owner-id",
                    "A Codex session can be missing: a record of it has an invalid ID.",
                );
                "invalid Codex session identity"
            }
            None => {
                diagnostics.warn(
                    "owner-process",
                    "A Codex session can be missing: TTAM did not find the process that is recorded as holding it.",
                );
                "owner no longer matches a live process creation identity"
            }
            Some(_) if shown_by.contains_key(session) => {
                diagnostics.info(
                    "duplicate-owner",
                    "TTAM found more than one record of who holds a Codex session. The session shows once.",
                );
                "duplicate ownership observation; the session is shown through its first owner"
            }
            Some(_) if sessions.len() == MAX_SESSIONS => {
                diagnostics.warn(
                    "session-cap",
                    format!(
                        "Codex sessions can be missing: TTAM reads at most {MAX_SESSIONS} of a home in each scan, and found more."
                    ),
                );
                verdicts.push(verdict(
                    owner,
                    VerdictStatus::Unknown,
                    "Codex live-session limit (256) reached; not collected",
                ));
                break;
            }
            Some(process) => {
                shown_by.insert(session, owner.owner);
                sessions.push((owner, *process));
                continue;
            }
        };
        verdicts.push(verdict(owner, VerdictStatus::Rejected, reason));
    }
    let unchecked = if owners.len() > MAX_HOME_ENTRIES {
        diagnostics.warn(
            "owner-cap",
            format!("Codex sessions can be missing: TTAM found more than {MAX_HOME_ENTRIES} records of who holds them, and did not look at the others."),
        );
        crate::platform::codex_candidates(processes).collect()
    } else {
        // A second observation of the same session and process is harmless.
        owners
            .iter()
            .filter(|o| shown_by.get(o.session_id.as_str()) != Some(&o.owner))
            .map(|o| o.owner)
            .collect()
    };
    Admitted {
        sessions,
        unchecked,
    }
}

/// The decision on one observed owner.
pub(super) fn verdict(owner: &SessionOwner, status: VerdictStatus, reason: &str) -> Verdict {
    let verdict = Verdict::new(Provider::Codex, "session owner", status, reason)
        .process(owner.owner)
        .detail(owner.evidence.clone());
    if valid_session_id(&owner.session_id) {
        verdict.session(owner.session_id.clone())
    } else {
        verdict
    }
}
