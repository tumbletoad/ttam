//! The live sessions of a home, each held by one of its Claude Code processes.

use super::registration::{
    Registration, argument_session, coding_cli, match_registration, registration_evidence,
    registration_subject, uses_home,
};
use super::{ClaudeCollector, Scalar, warn};
use crate::model::{
    Conversation, Home, ProcessInfo, ProcessKey, Provider, ProviderResult, Verdict, VerdictStatus,
};
use crate::providers::is_uuid as uuid;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;

const MAX_ROOTS: usize = 32;

pub(super) struct Root {
    pub(super) registration: Option<Registration>,
    pub(super) process: ProcessInfo,
    pub(super) resumed: bool,
    pub(super) session: String,
    pub(super) evidence: String,
}

impl Root {
    pub(super) fn conversation(&self, home: &Home) -> Conversation {
        Conversation::new(
            Provider::Claude,
            home.id(Provider::Claude),
            self.session.clone(),
        )
    }

    pub(super) fn child_id(&self, home: &Home, segment: &str) -> String {
        crate::wire::row_id(&self.conversation(home), self.process.key, Some(segment))
    }
}

type WriterRank = (bool, bool, u64, u64, u32);

pub(super) fn writer_rank(root: &Root) -> WriterRank {
    let registration = root.registration.as_ref();
    (
        !root.process.suspended,
        matches!(
            registration.and_then(|r| r.status.as_deref()),
            Some("busy" | "working" | "running")
        ),
        registration
            .and_then(|r| r.started_at.as_ref())
            .and_then(Scalar::timestamp)
            .unwrap_or(root.process.started_at_ms)
            .max(root.process.started_at_ms),
        root.process.key.started,
        root.process.key.pid,
    )
}

/// The process that most likely writes each conversation: one can be open in
/// several live CLIs, and its transcript counts for one of them only.
pub(super) fn writers(roots: &[Root]) -> HashMap<String, ProcessKey> {
    let mut writers: HashMap<&str, &Root> = HashMap::new();
    for root in roots {
        let writer = writers.entry(&root.session).or_insert(root);
        if writer_rank(root) > writer_rank(writer) {
            *writer = root;
        }
    }
    writers
        .into_iter()
        .map(|(session, writer)| (session.to_owned(), writer.process.key))
        .collect()
}

impl ClaudeCollector {
    /// The sessions the registrations of `home` name, and for a CLI without
    /// an accepted one the session its startup arguments name, in a fixed
    /// order. `read` is every registration of the home when it is `complete`.
    pub(super) fn roots(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        read: Vec<(OsString, Registration)>,
        complete: bool,
        out: &mut ProviderResult,
    ) -> Vec<Root> {
        let mut rejected = HashMap::new();
        let mut roots = self.registered(home, processes, read, &mut rejected, out);
        // Registrations track in-process session switches; startup args do not.
        let registered: HashSet<_> = roots.keys().map(|(_, key)| *key).collect();
        for p in processes
            .iter()
            .filter(|p| coding_cli(p) && uses_home(p, home) && !registered.contains(&p.key))
        {
            let undecided = |reason: &str| {
                Verdict::new(Provider::Claude, "process", VerdictStatus::Unknown, reason)
                    .process(p.key)
            };
            if p.key.started == 0 {
                warn(
                    out,
                    "process creation identity is unavailable; owner omitted",
                );
                out.verdict(undecided(
                    "live Claude Code CLI whose creation identity is unavailable; owner omitted",
                ));
            } else if !complete {
                // Its registration may be one this pass did not read, naming
                // a later session than its startup arguments.
                out.verdict(undecided("live Claude Code CLI without a registration read this cycle, while the home's registration pass was incomplete; its startup arguments are not used"));
            } else if let Some((session, resumed)) = argument_session(&p.args) {
                let root = Root {
                    registration: None,
                    process: p.clone(),
                    resumed,
                    session: session.clone(),
                    evidence: if resumed {
                        "live CLI --resume UUID (shared conversation may be ambiguous)"
                    } else {
                        "live CLI --session-id UUID"
                    }
                    .into(),
                };
                roots.insert((session, p.key), root);
            } else {
                let mut verdict = undecided(
                    "live Claude Code CLI without session evidence: no accepted registration and no single --session-id/--resume UUID argument",
                );
                if let Some(reason) = rejected.get(&p.key.pid) {
                    verdict =
                        verdict.detail(format!("its registration was not accepted: {reason}"));
                }
                out.verdict(verdict);
            }
        }
        let mut roots: Vec<_> = roots.into_values().collect();
        if roots.len() > MAX_ROOTS {
            warn(out, "live root limit reached; coverage is partial");
            for root in roots.drain(MAX_ROOTS..) {
                out.verdict(
                    Verdict::new(
                        Provider::Claude,
                        "session",
                        VerdictStatus::Unknown,
                        "live root limit (32) reached; this session was not collected",
                    )
                    .process(root.process.key)
                    .session(root.session),
                );
            }
        }
        roots
    }

    /// The sessions of the registrations that name a live process of `home`,
    /// and in `rejected`, by PID, why another was not accepted.
    fn registered(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        read: Vec<(OsString, Registration)>,
        rejected: &mut HashMap<u32, String>,
        out: &mut ProviderResult,
    ) -> BTreeMap<(String, ProcessKey), Root> {
        let by_pid: HashMap<_, _> = processes.iter().map(|p| (p.key.pid, p)).collect();
        let mut roots = BTreeMap::new();
        for (name, reg) in read {
            let process = by_pid.get(&reg.pid).copied();
            let matched = match_registration(&reg, process, &self.domain);
            let subject = registration_subject(&name);
            let (status, reason) = match matched {
                // The collector records the one decision on such a process.
                Ok(p) if self.unplaced.contains_key(&p.key) => continue,
                // One process incarnation belongs to one home. A copy of a home
                // can hold another home's registration.
                Ok(p) if p.provider_home.is_some() && !uses_home(p, home) => (
                    VerdictStatus::Rejected,
                    "registration names a process that belongs to another home".into(),
                ),
                Ok(p) => {
                    let root = Root {
                        process: p.clone(),
                        resumed: false,
                        session: reg.session_id.clone(),
                        evidence: registration_evidence(&self.domain).into(),
                        registration: Some(reg),
                    };
                    roots.insert((root.session.clone(), p.key), root);
                    continue;
                }
                Err(mismatch) => {
                    if let Some(message) = mismatch.diagnostic() {
                        warn(out, message);
                    }
                    let reason = mismatch.reason();
                    // A stale registration of an unplaced process's PID is a
                    // detail of the one decision on that process.
                    if let Some(p) = process.filter(|p| self.unplaced.contains_key(&p.key)) {
                        self.stale
                            .entry(p.key)
                            .or_default()
                            .push(format!("{subject} in home {:?}: {reason}", home.label));
                        continue;
                    }
                    rejected.insert(reg.pid, reason.clone());
                    (mismatch.status(), reason)
                }
            };
            let mut verdict = Verdict::new(Provider::Claude, subject, status, reason)
                .detail(format!("registered PID {}", reg.pid));
            if uuid(&reg.session_id) {
                verdict = verdict.session(reg.session_id);
            }
            if let Some(p) = process {
                verdict = verdict.process(p.key);
            }
            out.verdict(verdict);
        }
        roots
    }
}
