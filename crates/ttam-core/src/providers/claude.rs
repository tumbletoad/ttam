//! Passive Claude Code discovery. Metadata is evidence only when tied to a live
//! process incarnation. Only selected metadata is decoded; message/result
//! payloads are skipped. Credentials and hooks are never accessed.

mod children;
#[cfg(test)]
mod fixtures;
mod prompt;
mod read;
mod registration;
mod rows;
mod stream;
#[cfg(test)]
mod tests;

use crate::claude_status::StatuslineReading;
use crate::explain::{OUTPUT_DETAIL, row_details};
use crate::model::{
    Activity, Agent, Conversation, Diagnostic, Home, ProcessInfo, ProcessKey, Prompt, Provider,
    ProviderResult, Verdict, VerdictStatus, now_ms, unix_ms,
};
use crate::platform::PidDomain;
use crate::providers::is_uuid as uuid;
use children::{DISCOVERY_KEEP, Listing, Parsed, WriterPlan};
use prompt::PromptScan;
use read::{Budget, MAX_ENTRIES, RECENT_BYTES, Stamp, StartupBudget};
use registration::{
    Pass, Registration, RegistrationCache, argument_session, coding_cli, match_registration,
    registration_evidence, registration_subject, turn_shown, uses_home,
};
use rows::{apply_capacity, apply_transcript, root_agent};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use stream::{HeaderMemo, Observation, Stream, StreamKind};

const MAX_DEPTH: usize = 16;

pub(crate) const CONTEXT_ASSISTANT: &str =
    "newest deduplicated assistant call: input + cache read + cache creation + output";

/// One row's share of a transcript stream's output count. Streams follow the
/// transcript, so a new row for the same conversation (a restarted process,
/// another writer) would otherwise inherit output it never produced.
#[derive(Clone, Copy)]
pub(crate) struct RowOutput {
    /// The stream count when this row's current stream segment began.
    base: u64,
    last: u64,
    /// Output counted in earlier stream segments of this row.
    carried: u64,
}

impl RowOutput {
    /// The row's share after its stream counted `total`, and its output
    /// since it was first observed: none at its first observation.
    pub(crate) fn observe(previous: Option<Self>, total: u64) -> (Self, u64) {
        let mut row = previous.unwrap_or(Self {
            base: total,
            last: total,
            carried: 0,
        });
        // A re-created stream counts from zero again.
        if total < row.last {
            row.carried += row.last - row.base;
            row.base = 0;
        }
        row.last = total;
        (row, row.carried + (total - row.base))
    }
}

type WriterRank = (bool, bool, u64, u64, u32);

/// Why [`ClaudeCollector::place`] left a process without a home.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unplaced {
    /// This many homes register it.
    Several(usize),
    /// A home's registration pass was incomplete this cycle, so the
    /// registrations seen do not settle its home.
    Incomplete,
    /// A listed home that could not be looked at this cycle may register it
    /// too, so the registrations seen do not settle its home.
    HomeNotLookedAt,
}

#[derive(Default)]
pub struct ClaudeCollector {
    streams: HashMap<PathBuf, Stream>,
    /// Processes [`ClaudeCollector::place`] left without a home this cycle,
    /// and why: no home shows them, and [`Sessions::unowned`] records the
    /// one decision.
    unplaced: HashMap<ProcessKey, Unplaced>,
    /// Per home: this cycle's registration pass, read before the homes are
    /// reconciled and continued by the home's collection.
    passes: HashMap<PathBuf, Pass>,
    /// Per home, so even a busy home cannot keep another from advancing.
    registration_cache: HashMap<PathBuf, RegistrationCache>,
    /// Per unplaced process: stale registrations of its PID, as details for
    /// the collector's one decision on it.
    stale: HashMap<ProcessKey, Vec<String>>,
    generation: u64,
    /// How many passes each home has had, and the count of the home being
    /// collected: what rotates its roots and their children. `generation`
    /// counts every home's collections, so with two homes it would give one
    /// of them only odd numbers and the same root would always go first.
    turns: HashMap<PathBuf, u64>,
    turn: u64,
    /// The wall clock this cycle reads registrations and transcripts against.
    now: u64,
    startup: StartupBudget,
    domain: PidDomain,
    /// Parsed metadata by path: the file's length and mtime when it was read,
    /// the parse, and the last cycle it was used in. An unchanged file is
    /// never read again; the cache never creates or keeps a live row.
    parsed: HashMap<PathBuf, (Stamp, Parsed, u64)>,
    /// Last admitted rows per home. A parse cache eviction cannot end one.
    rows: HashMap<PathBuf, HashMap<String, Observation>>,
    /// Child transcript header results by path, kept apart from streams so
    /// an evicted stream can reuse a checked identity or a permanent skip.
    headers: HashMap<PathBuf, HeaderMemo>,
    /// Child discovery state per directory.
    listings: HashMap<PathBuf, Listing>,
    /// Directory entries traversed by child-listing snapshots this cycle.
    traversed: usize,
    /// Workflow run directories and native child metadata files that last
    /// held a possible live child, with the cycle they were last confirmed
    /// in. They are rechecked every cycle whatever the listing window covers.
    /// Discovery only: every admission is re-evaluated from the files.
    active: HashMap<PathBuf, u64>,
    /// How far each root transcript was read for a first prompt.
    prompt_scans: HashMap<PathBuf, PromptScan>,
}

struct Root {
    registration: Option<Registration>,
    process: ProcessInfo,
    resumed: bool,
    session: String,
    evidence: String,
}

impl Root {
    fn conversation(&self, home: &Home) -> Conversation {
        Conversation::new(
            Provider::Claude,
            home.id(Provider::Claude),
            self.session.clone(),
        )
    }

    fn child_id(&self, home: &Home, segment: &str) -> String {
        crate::wire::row_id(&self.conversation(home), self.process.key, Some(segment))
    }
}

/// A child's identity among one root's children: its workflow run (`None`
/// for a native subagent) and its agent ID. Agent IDs can repeat across
/// workflow runs.
type ChildKey = (Option<String>, String);

struct Candidate {
    subject: &'static str,
    key: ChildKey,
    /// The provider's parent agent ID, if any.
    parent: Option<String>,
    started: u64,
    agent: Option<Agent>,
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
fn parent_key(candidates: &[Candidate], run: &Option<String>, parent: &str) -> Option<ChildKey> {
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

fn writer_rank(root: &Root) -> WriterRank {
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

#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum Scalar {
    Number(u64),
    Text(String),
}
impl Scalar {
    fn number(&self) -> Option<u64> {
        match self {
            Self::Number(n) => Some(*n),
            Self::Text(s) => s.parse().ok(),
        }
    }
    fn timestamp(&self) -> Option<u64> {
        if let Some(number) = self.number() {
            return Some(number);
        }
        let Self::Text(s) = self else {
            return None;
        };
        unix_ms(s)
    }
}

fn safe_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl ClaudeCollector {
    pub fn new() -> Self {
        Self::in_domain(PidDomain::current())
    }

    /// A collector for the processes of `domain`, which may be another
    /// machine's: synthetic data reads as on either platform.
    pub(crate) fn in_domain(domain: PidDomain) -> Self {
        Self {
            domain,
            ..Self::default()
        }
    }

    pub fn collect(&mut self, home: &Home, processes: &[ProcessInfo]) -> ProviderResult {
        let now = now_ms();
        let (statusline, mut diagnostics) = crate::settings::user_home()
            .map(|user_home| crate::claude_status::read_cache(&user_home, home, now))
            .unwrap_or_default();
        let mut out = self.collect_with(home, processes, &statusline, now);
        out.diagnostics.append(&mut diagnostics);
        out
    }

    /// Collection with explicit statusline observations, at `now`, the
    /// wall clock in milliseconds (tests give both).
    pub fn collect_with(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        statusline: &[StatuslineReading],
        now: u64,
    ) -> ProviderResult {
        self.generation = self.generation.wrapping_add(1);
        let turn = self.turns.entry(home.path.clone()).or_default();
        *turn = turn.wrapping_add(1);
        self.turn = *turn;
        self.now = now;
        let generation = self.generation;
        self.startup = StartupBudget::default();
        self.traversed = 0;
        // This cycle's registration pass, read before the homes were
        // reconciled; a home collected on its own reads it now.
        let pass = match self.passes.remove(&home.path) {
            Some(pass) => pass,
            None => self.registration_pass(home, processes),
        };
        let Pass {
            mut budget,
            mut out,
            read,
            complete,
        } = pass;
        let mut roots: HashMap<(String, ProcessKey), Root> = HashMap::new();
        let mut rejected: HashMap<u32, String> = HashMap::new();
        let by_pid: HashMap<_, _> = processes.iter().map(|p| (p.key.pid, p)).collect();
        for (name, reg) in read {
            let process = by_pid.get(&reg.pid).copied();
            match match_registration(&reg, process, &self.domain) {
                // The collector records the one decision on such a process.
                Ok(p) if self.unplaced.contains_key(&p.key) => {}
                // One process incarnation belongs to one home. A copy of a home
                // can hold another home's registration.
                Ok(p) if p.provider_home.is_some() && !uses_home(p, home) => {
                    let mut verdict = Verdict::new(
                        Provider::Claude,
                        registration_subject(&name),
                        VerdictStatus::Rejected,
                        "registration names a process that belongs to another home",
                    )
                    .process(p.key)
                    .detail(format!("registered PID {}", reg.pid));
                    if uuid(&reg.session_id) {
                        verdict = verdict.session(reg.session_id.clone());
                    }
                    out.verdict(verdict);
                }
                Ok(p) => {
                    roots.insert(
                        (reg.session_id.clone(), p.key),
                        Root {
                            registration: Some(reg),
                            process: p.clone(),
                            resumed: false,
                            session: String::new(),
                            evidence: registration_evidence(&self.domain).into(),
                        },
                    );
                }
                Err(mismatch) => {
                    let subject = registration_subject(&name);
                    if let Some(message) = mismatch.diagnostic() {
                        warn(&mut out, message);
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
                    let mut verdict =
                        Verdict::new(Provider::Claude, subject, mismatch.status(), reason)
                            .detail(format!("registered PID {}", reg.pid));
                    if uuid(&reg.session_id) {
                        verdict = verdict.session(reg.session_id.clone());
                    }
                    if let Some(p) = process {
                        verdict = verdict.process(p.key);
                    }
                    out.verdict(verdict);
                }
            }
        }
        let registered: HashSet<_> = roots.keys().map(|(_, key)| *key).collect();
        for p in processes
            .iter()
            .filter(|p| coding_cli(p) && uses_home(p, home))
        {
            // Registrations track in-process session switches; startup args do not.
            if registered.contains(&p.key) {
                continue;
            }
            if p.key.started == 0 {
                warn(
                    &mut out,
                    "process creation identity is unavailable; owner omitted",
                );
                out.verdict(
                    Verdict::new(
                        Provider::Claude,
                        "process",
                        VerdictStatus::Unknown,
                        "live Claude Code CLI whose creation identity is unavailable; owner omitted",
                    )
                    .process(p.key),
                );
                continue;
            }
            // Its registration may be one this pass did not read, naming a
            // later session than its startup arguments.
            if !complete {
                out.verdict(
                    Verdict::new(
                        Provider::Claude,
                        "process",
                        VerdictStatus::Unknown,
                        "live Claude Code CLI without a registration read this cycle, while the home's registration pass was incomplete; its startup arguments are not used",
                    )
                    .process(p.key),
                );
                continue;
            }
            if let Some((session, resumed)) = argument_session(&p.args) {
                let entry = roots
                    .entry((session.clone(), p.key))
                    .or_insert_with(|| Root {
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
                    });
                entry.resumed |= resumed;
            } else {
                let mut verdict = Verdict::new(
                    Provider::Claude,
                    "process",
                    VerdictStatus::Unknown,
                    "live Claude Code CLI without session evidence: no accepted registration and no single --session-id/--resume UUID argument",
                )
                .process(p.key);
                if let Some(reason) = rejected.get(&p.key.pid) {
                    verdict =
                        verdict.detail(format!("its registration was not accepted: {reason}"));
                }
                out.verdict(verdict);
            }
        }
        let mut roots: Vec<_> = roots.into_iter().collect();
        roots.sort_by(|a, b| a.0.cmp(&b.0));
        if roots.len() > 32 {
            warn(&mut out, "live root limit reached; coverage is partial");
            for ((session, key), _) in roots.drain(32..) {
                out.verdict(
                    Verdict::new(
                        Provider::Claude,
                        "session",
                        VerdictStatus::Unknown,
                        "live root limit (32) reached; this session was not collected",
                    )
                    .process(key)
                    .session(session),
                );
            }
        }
        // A conversation can be open in several live CLIs. Account for its
        // transcript exactly once, preferring the process most likely writing.
        let mut writers: HashMap<String, (ProcessKey, WriterRank)> = HashMap::new();
        for ((session, _), root) in &roots {
            let rank = writer_rank(root);
            let writer = writers
                .entry(session.clone())
                .or_insert((root.process.key, rank));
            if rank > writer.1 {
                *writer = (root.process.key, rank);
            }
        }
        // Each pass starts at another root, so no root's children always
        // come last for stream slots and metadata reads.
        if !roots.is_empty() {
            let start = (self.turn % roots.len() as u64) as usize;
            roots.rotate_left(start);
        }
        // Discover the work before reserving any reads. A writer with no
        // children or only cached metadata needs no share of the file limit.
        let mut projects = None;
        let mut pending = Vec::with_capacity(roots.len());
        let mut writers_left = writers.len();
        for ((session, _), mut root) in roots {
            root.session = session;
            let plan = (writers[&root.session].0 == root.process.key).then(|| {
                let entry_cap =
                    budget.entries + MAX_ENTRIES.saturating_sub(budget.entries) / writers_left;
                writers_left -= 1;
                self.plan_writer(home, &root, entry_cap, &mut projects, &mut budget, &mut out)
            });
            pending.push((root, plan));
        }
        let plans = pending.iter_mut().filter_map(|(_, plan)| plan.as_mut());
        WriterPlan::share_reads(plans, &mut budget);
        let mut writers_left = writers.len();
        let mut unresolved = Vec::new();
        for (root, plan) in pending {
            let mut agent = root_agent(home, &root, self.now);
            let root_id = agent.id.clone();
            let measured = statusline
                .iter()
                .filter(|r| r.session_id == root.session && r.context_capacity.is_some())
                .max_by_key(|r| r.written_at_ms)
                .and_then(|r| r.context_capacity);
            let verdict = Verdict::new(
                Provider::Claude,
                "session",
                VerdictStatus::Shown,
                root.evidence.clone(),
            )
            .process(root.process.key)
            .session(root.session.clone())
            .row(root_id.clone());
            let writer = writers[&root.session].0;
            // Evidence of a prompt that costs no read: a turn of its
            // registration.
            let keeps_transcript = !root
                .process
                .args
                .iter()
                .any(|arg| arg == "--no-session-persistence");
            let registration = match &root.registration {
                Some(registration) => turn_shown(registration, keeps_transcript),
                None => Err("registration: none found"),
            };
            let Some(plan) = plan else {
                agent.prompt = match registration {
                    Ok(()) => Prompt::Seen,
                    Err(registration) => Prompt::NotSeen(vec![
                        registration.into(),
                        // The writer's own decision says what its lookup
                        // found: a prompt it shows makes this one a row too.
                        format!(
                            "transcript: lookup left to PID {}, which shares the conversation",
                            writer.pid
                        ),
                    ]),
                };
                agent.shared_with = Some(writer);
                agent.notes.push(format!(
                    "Conversation transcript accounted to likely writer PID {}.",
                    writer.pid
                ));
                apply_capacity(&mut agent, measured);
                out.verdict(verdict.detail(format!(
                    "shared conversation; transcript accounted to likely writer PID {}",
                    writer.pid
                )));
                out.agents.push(agent);
                continue;
            };
            let allowance = budget.remaining / writers_left;
            writers_left -= 1;
            let mut root_budget = budget.part(allowance);
            root_budget.files_left += plan.reads;
            let transcript = plan.transcript;
            let mut candidates = Vec::new();
            // Read after child discovery and the row's own read, which need
            // the bytes more.
            let mut prompt = |this: &mut Self, budget: &mut Budget, out: &mut ProviderResult| {
                let Err(registration) = registration else {
                    return Prompt::Seen;
                };
                match this.transcript_prompt(
                    &home.path,
                    &root.session,
                    transcript.as_deref(),
                    &mut projects,
                    budget,
                    out,
                ) {
                    Ok(()) => Prompt::Seen,
                    Err(mut why) => {
                        why.insert(0, registration.into());
                        Prompt::NotSeen(why)
                    }
                }
            };
            if let Some(path) = &transcript {
                // Child ownership/status sources are processed before heavy
                // root logs, while reserving a fair recent root observation.
                let root_log_reserve = (root_budget.remaining / 3).min(RECENT_BYTES);
                root_budget.remaining -= root_log_reserve;
                self.children(
                    home,
                    &root,
                    plan.children,
                    &mut root_budget,
                    &mut out,
                    &mut candidates,
                );
                root_budget.remaining += root_log_reserve;
                let data = self.scan(
                    path,
                    StreamKind::RootTranscript,
                    generation,
                    &mut root_budget,
                    &mut out,
                );
                // A reply the row's reader found settles it before the scan
                // from the start, which a long first prompt keeps for passes.
                agent.prompt = if data.replied {
                    Prompt::Seen
                } else {
                    prompt(self, &mut root_budget, &mut out)
                };
                apply_transcript(&mut agent, &data, &mut out);
                // What is still to be read can hold the next message.
                if agent.activity == Activity::Idle
                    && data.complete
                    && let Some(failure) = data.failure
                {
                    agent.activity = Activity::Failed;
                    agent
                        .activity_source
                        .push_str("; the newest message is an API error");
                    agent.failure = Some(failure.kind);
                    // A dialog that you open and close gives `idle` a later date.
                    agent.activity_since_ms = failure.at;
                }
                apply_capacity(&mut agent, measured);
            } else {
                agent.prompt = prompt(self, &mut root_budget, &mut out);
                agent
                    .notes
                    .push("transcript not found within bounded project discovery".into());
                apply_capacity(&mut agent, measured);
            }
            // The stale status of a helper's registration hides no activity.
            if agent.prompt == Prompt::Seen
                && agent
                    .notes
                    .iter()
                    .any(|n| n.starts_with("registration status is stale"))
            {
                warn(
                    &mut out,
                    "registration activity status is stale or has no understood timestamp",
                );
            }
            out.verdict(row_details(verdict, &agent));
            out.agents.push(agent);
            // Resolve explicit nesting only through live candidates. Unknown or
            // terminal parents never silently turn into root children. Parent
            // keys are fixed before admission, so the order candidates were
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
                    if candidate.agent.is_none() {
                        continue;
                    }
                    let parent = match parent_key {
                        // Each was already seen to run in this process.
                        None => Some((root_id.clone(), 0)),
                        Some(None) => None,
                        Some(Some(key)) => admitted.get(key).cloned(),
                    };
                    if let Some((parent_id, parent_started)) = parent {
                        if candidate.started < parent_started {
                            continue;
                        }
                        let mut child = candidate.agent.take().expect("checked above");
                        child.parent_id = Some(parent_id);
                        admitted
                            .insert(candidate.key.clone(), (child.id.clone(), candidate.started));
                        out.verdict(row_details(
                            Verdict::new(
                                Provider::Claude,
                                candidate.subject,
                                VerdictStatus::Shown,
                                child.evidence.clone(),
                            )
                            .process(root.process.key)
                            .session(root.session.clone())
                            .row(child.id.clone()),
                            &child,
                        ));
                        out.agents.push(child);
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
            if candidates.iter().any(|c| c.agent.is_some()) {
                warn(
                    &mut out,
                    "child hierarchy has a missing, stale, cyclic or too-deep parent; children omitted",
                );
                for candidate in &candidates {
                    let Some(child) = &candidate.agent else {
                        continue;
                    };
                    unresolved.push(child.id.clone());
                    out.verdict(
                        Verdict::new(
                            Provider::Claude,
                            candidate.subject,
                            VerdictStatus::Rejected,
                            "parent is missing, not live, started later, cyclic or too deep",
                        )
                        .process(root.process.key)
                        .session(root.session.clone())
                        .detail(format!("child {}", candidate.label())),
                    );
                }
            }
            budget.settle(allowance, root_budget);
        }
        // This home's streams that this cycle did not use are dropped.
        // Other homes' streams were used by their own collections.
        self.streams
            .retain(|path, s| s.generation == generation || !path.starts_with(&home.path));
        let recent = |seen: u64| generation.wrapping_sub(seen) < DISCOVERY_KEEP;
        self.parsed.retain(|_, (_, _, seen)| recent(*seen));
        self.headers.retain(|_, memo| recent(memo.seen));
        self.listings.retain(|_, listing| recent(listing.seen));
        self.active.retain(|_, seen| recent(*seen));
        self.prompt_scans.retain(|_, scan| recent(scan.seen));
        self.observe_rows(home, unresolved, &mut out);
        // Verdict details were written before the per-row normalization above.
        let since: HashMap<&str, u64> = out
            .agents
            .iter()
            .filter_map(|a| Some((a.id.as_str(), a.usage.output_since_start?)))
            .collect();
        for verdict in &mut out.verdicts {
            let Some(value) = verdict.row_id.as_deref().and_then(|id| since.get(id)) else {
                continue;
            };
            for detail in &mut verdict.details {
                if detail.starts_with(OUTPUT_DETAIL) {
                    *detail = format!("{OUTPUT_DETAIL}{value} tokens");
                }
            }
        }
        if budget.remaining == 0 {
            warn(
                &mut out,
                "512 KiB collection read budget exhausted; coverage is partial",
            );
        }
        out.incomplete = budget.remaining == 0 || !complete;
        out
    }
}

impl crate::providers::Sessions for ClaudeCollector {
    fn collect(
        &mut self,
        homes: &crate::homes::PassHomes,
        processes: &mut [ProcessInfo],
        _: &crate::model::Missed,
        _: &std::sync::atomic::AtomicBool,
    ) -> Vec<(String, ProviderResult)> {
        // Every home's registrations first, then one home per process, then
        // each home's rows.
        fn subject(home: &Home) -> crate::watch::Subject<'_> {
            crate::watch::Subject::Home(Provider::Claude, &home.label)
        }
        for home in &homes.read {
            crate::watch::reading(subject(home), || self.read_registrations(home, processes));
        }
        self.place(homes, processes);
        homes
            .read
            .iter()
            .map(|home| {
                let rows = crate::watch::reading(subject(home), || self.collect(home, processes));
                (home.id(Provider::Claude), rows)
            })
            .collect()
    }

    fn unowned(
        &self,
        process: &ProcessInfo,
        listed: &[Home],
        present: &[Home],
        looks: &mut crate::homes::Looks,
    ) -> Option<Verdict> {
        self.unowned_decision(process, listed, present, looks)
    }

    fn withheld(&self) -> Vec<ProcessKey> {
        self.unplaced
            .iter()
            .filter_map(|(key, why)| match why {
                Unplaced::HomeNotLookedAt | Unplaced::Incomplete => Some(*key),
                Unplaced::Several(_) => None,
            })
            .collect()
    }

    // What is kept per file, such as parses, stream progress and prompt
    // scans, is not keyed by home: it ages out in the collections of the
    // homes that stay.
    fn forget(&mut self, home: &Path) {
        self.passes.remove(home);
        self.registration_cache.remove(home);
        self.rows.remove(home);
    }
}

fn warn(out: &mut ProviderResult, message: &str) {
    if out.diagnostics.len() < 64 && !out.diagnostics.iter().any(|d| d.message == message) {
        out.diagnostics.push(Diagnostic::warning("claude", message));
    }
}
