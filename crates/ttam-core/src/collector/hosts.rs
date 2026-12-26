//! The processes of a pass: the hosts of its rows, the helpers, and decisions
//! for `ttam explain`.

use crate::model::*;
use crate::platform::{process_label, provider_for_process, rejected_candidate};
use crate::providers::t3_code::Waiting;
use std::collections::{HashMap, HashSet, VecDeque};

/// The resources of the processes in `owners`, which own the rows, and a
/// helper for every other provider process, among them the usage queries
/// and the hosts of sessions with no prompt seen, and for each T3 Code
/// process that hosts `waiting` threads.
/// `history` holds each process's CPU rates of the passes before; a gap
/// starts it again.
pub(crate) fn hosts(
    snapshot: &mut Snapshot,
    processes: &[ProcessInfo],
    usage_queries: &[ProcessInfo],
    owners: &HashSet<ProcessKey>,
    waiting: &[Waiting],
    history: &mut HashMap<ProcessKey, VecDeque<f32>>,
    gap: bool,
) {
    if gap {
        history.clear();
    }
    let labelled = processes
        .iter()
        .map(|process| (process, process_label(process)))
        .chain(
            usage_queries
                .iter()
                .map(|process| (process, USAGE_QUERY_LABEL.to_owned())),
        );
    for (process, label) in labelled {
        let cpu_percent = process.cpu_percent.filter(|_| !gap);
        let history = history.entry(process.key).or_default();
        if let Some(cpu) = cpu_percent {
            history.push_back(cpu);
            while history.len() > 24 {
                history.pop_front();
            }
        }
        if owners.contains(&process.key) {
            snapshot.resources.push(ResourceUsage {
                owner: process.key,
                cpu_percent,
                rss_bytes: process.rss_bytes,
                cpu_history: history.iter().copied().collect(),
            });
        } else if let Some(provider) = provider_for_process(process) {
            snapshot.helpers.push(Helper {
                owner: process.key,
                label,
                detail: promptless_detail(&snapshot.promptless, process.key),
                provider: Some(provider),
                cpu_percent,
                cpu_history: history.iter().copied().collect(),
                rss_bytes: process.rss_bytes,
            });
        } else if let Some((label, detail, provider)) = waiting_helper(waiting, process.key) {
            snapshot.helpers.push(Helper {
                owner: process.key,
                label,
                detail: Some(detail),
                provider,
                cpu_percent,
                cpu_history: history.iter().copied().collect(),
                rss_bytes: process.rss_bytes,
            });
        }
    }
    let present: HashSet<_> = processes
        .iter()
        .chain(usage_queries)
        .map(|p| p.key)
        .collect();
    history.retain(|key, _| present.contains(key));
}

/// What a helper hosts of the sessions with no prompt seen, if any: one
/// session's surface or how many there are.
fn promptless_detail(promptless: &[Agent], owner: ProcessKey) -> Option<String> {
    let hosted: Vec<_> = promptless.iter().filter(|p| p.owner == owner).collect();
    let first = hosted.first()?;
    Some(match (hosted.len(), first.surface.as_deref()) {
        (1, Some(surface)) => format!("{NO_PROMPT_DETAIL}, {surface} session"),
        (1, None) => NO_PROMPT_DETAIL.into(),
        (n, _) => format!("{NO_PROMPT_DETAIL}, {n} sessions"),
    })
}

/// The label, detail and provider of the helper of the T3 Code process
/// `host`, when threads of it wait: one helper however many wait, so its
/// CPU and memory count once.
fn waiting_helper(
    waiting: &[Waiting],
    host: ProcessKey,
) -> Option<(String, String, Option<Provider>)> {
    let threads: Vec<_> = waiting.iter().filter(|w| w.host == host).collect();
    let first = threads.first()?;
    let label = match threads.len() {
        1 => "T3 Code thread".to_owned(),
        n => format!("{n} T3 Code threads"),
    };
    let delegates: usize = threads.iter().map(|w| w.delegates.len()).sum();
    let detail = match delegates {
        1 => "waiting for 1 delegate".to_owned(),
        n => format!("waiting for {n} delegates"),
    };
    let provider = Some(first.thread.0).filter(|p| threads.iter().all(|w| w.thread.0 == *p));
    Some((label, detail, provider))
}

/// The decision on a T3 Code thread that waits for its delegates.
pub(super) fn waiting_verdict(thread: &Waiting) -> Verdict {
    let delegates = match thread.delegates.len() {
        1 => "1 delegate".to_owned(),
        n => format!("{n} delegates"),
    };
    Verdict::new(
        thread.thread.0,
        "T3 Code thread",
        VerdictStatus::Rejected,
        format!("waits for {delegates} with a row; T3 Code ended its process and starts it again at the thread's next turn, so it is a helper of the T3 Code process"),
    )
    .process(thread.host)
    .session(thread.thread.1.clone())
}

/// The helper detail of a process whose sessions show no prompt.
const NO_PROMPT_DETAIL: &str = "no prompt seen";

/// The helper label of a provider process that a usage query of a TTAM
/// instance started.
pub const USAGE_QUERY_LABEL: &str = "TTAM usage query";

/// The decision on a provider process that a usage query of a TTAM
/// instance started.
pub(super) fn usage_query_verdict(process: &ProcessInfo) -> Option<Verdict> {
    let provider = provider_for_process(process)?;
    Some(
        Verdict::new(
            provider,
            "process",
            VerdictStatus::Rejected,
            "marked as a usage query of a TTAM instance (TTAM_USAGE_QUERY=1 in its environment), never an agent session",
        )
        .process(process.key),
    )
}

/// The decision on a process that passed the name filter and that no
/// provider classifies, when the platform says why it is no candidate.
pub(crate) fn rejected(process: &ProcessInfo) -> Option<Verdict> {
    let (provider, reason) = rejected_candidate(process)?;
    Some(Verdict::new(provider, "process", VerdictStatus::Rejected, reason).process(process.key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_history_belongs_to_one_process_and_restarts_after_a_gap() {
        let mut history = HashMap::new();
        let mut sample = |started, gap| {
            let process = ProcessInfo {
                cpu_percent: Some(2.0),
                ..ProcessInfo::new(ProcessKey { pid: 10, started }, "claude", Vec::new())
            };
            let mut s = Snapshot::empty();
            hosts(
                &mut s,
                &[],
                &[process],
                &HashSet::new(),
                &[],
                &mut history,
                gap,
            );
            s.helpers.remove(0).cpu_history
        };
        assert_eq!(sample(1, false), [2.0]);
        assert_eq!(sample(1, false), [2.0, 2.0]);
        assert_eq!(sample(2, false), [2.0]);
        assert!(sample(2, true).is_empty());
    }

    /// The threads a T3 Code process hosts are one helper of it, with its
    /// CPU and memory once, and it owns no row.
    #[test]
    fn waiting_threads_are_one_helper_of_their_t3_code_process() {
        let host = ProcessInfo {
            cpu_percent: Some(4.0),
            rss_bytes: 300 << 20,
            ..ProcessInfo::new(
                ProcessKey {
                    pid: 10,
                    started: 1,
                },
                "C:/Programs/T3 Code/T3 Code (Beta).exe",
                Vec::new(),
            )
        };
        let thread = |session: &str, delegates| Waiting {
            thread: (Provider::Claude, session.into()),
            host: host.key,
            delegates: (0..delegates)
                .map(|i| ((Provider::Claude, format!("{session}-{i}")), host.key))
                .collect(),
        };
        let mut snapshot = Snapshot::empty();
        hosts(
            &mut snapshot,
            std::slice::from_ref(&host),
            &[],
            &HashSet::new(),
            &[thread("a", 2), thread("b", 1)],
            &mut HashMap::new(),
            false,
        );
        let helpers: Vec<_> = snapshot
            .helpers
            .iter()
            .map(|h| {
                (
                    h.owner,
                    h.label.as_str(),
                    h.detail.as_deref(),
                    h.provider,
                    h.cpu_percent,
                    h.rss_bytes,
                )
            })
            .collect();
        assert_eq!(
            helpers,
            [(
                host.key,
                "2 T3 Code threads",
                Some("waiting for 3 delegates"),
                Some(Provider::Claude),
                Some(4.0),
                300 << 20
            )]
        );
        assert_eq!(snapshot.helpers[0].cpu_history, [4.0]);
        assert!(snapshot.resources.is_empty());

        // Without a waiting thread the T3 Code process is no helper.
        let mut snapshot = Snapshot::empty();
        hosts(
            &mut snapshot,
            &[host],
            &[],
            &HashSet::new(),
            &[],
            &mut HashMap::new(),
            false,
        );
        assert!(snapshot.helpers.is_empty());
    }
}
