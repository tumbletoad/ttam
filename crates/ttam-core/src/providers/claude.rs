//! Passive Claude Code discovery. Metadata is evidence only when tied to a live
//! process incarnation. Only selected metadata is decoded; message/result
//! payloads are skipped. Credentials and hooks are never accessed.

mod children;
#[cfg(test)]
mod fixtures;
mod hierarchy;
mod prompt;
mod read;
mod registration;
mod roots;
mod rows;
mod stream;
#[cfg(test)]
mod tests;

use crate::claude_status::StatuslineReading;
use crate::explain::{OUTPUT_DETAIL, row_details};
use crate::model::{
    Activity, Agent, Diagnostic, Home, ProcessInfo, ProcessKey, Prompt, Provider, ProviderResult,
    Verdict, VerdictStatus, now_ms, unix_ms,
};
use crate::platform::PidDomain;
use children::{DISCOVERY_KEEP, Listing, Parsed, WriterPlan};
use hierarchy::Candidate;
use prompt::{Projects, PromptScan};
use read::{Budget, MAX_ENTRIES, RECENT_BYTES, Stamp, StartupBudget};
use registration::{Pass, RegistrationCache, turn_shown};
use roots::Root;
use rows::{apply_capacity, apply_transcript, root_agent};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use stream::{HeaderMemo, Observation, Stream, StreamKind};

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
        let mut roots = self.roots(home, processes, read, complete, &mut out);
        let writers = roots::writers(&roots);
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
        for root in roots {
            let plan = (writers[&root.session] == root.process.key).then(|| {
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
            let (mut agent, children) = match plan {
                Some(plan) => {
                    let allowance = budget.remaining / writers_left;
                    writers_left -= 1;
                    let mut part = budget.part(allowance);
                    part.files_left += plan.reads;
                    let read =
                        self.read_writer(home, &root, plan, &mut projects, &mut part, &mut out);
                    budget.settle(allowance, part);
                    read
                }
                None => {
                    let writer = writers[&root.session];
                    (shared_agent(home, &root, writer), Vec::new())
                }
            };
            // A helper's state is not shown, so nothing of it is missing.
            if agent.prompt == Prompt::Seen
                && agent.activity_since_ms.is_none()
                && let Some(registration) = &root.registration
                && registration.status_at().is_none()
            {
                let note = "Its registration has no usable time for its state.";
                agent.notes.push(note.into());
                warn(
                    &mut out,
                    "The registration of a session has no usable time for its state. TTAM knows since when only if it saw the change.",
                );
            }
            let measured = statusline
                .iter()
                .filter(|r| r.session_id == root.session && r.context_capacity.is_some())
                .max_by_key(|r| r.written_at_ms)
                .and_then(|r| r.context_capacity);
            apply_capacity(&mut agent, measured);
            let verdict = Verdict::new(
                Provider::Claude,
                "session",
                VerdictStatus::Shown,
                root.evidence.clone(),
            )
            .process(root.process.key)
            .session(root.session.clone())
            .row(agent.id.clone());
            out.verdict(match agent.shared_with {
                Some(writer) => verdict.detail(format!(
                    "shared conversation; transcript accounted to likely writer PID {}",
                    writer.pid
                )),
                None => row_details(verdict, &agent),
            });
            let root_id = agent.id.clone();
            out.agents.push(agent);
            unresolved.extend(hierarchy::admit(&root, &root_id, children, &mut out));
        }
        self.drop_unused(home);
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
        for note in &mut out.diagnostics {
            note.source = home.source(Provider::Claude);
        }
        out
    }

    /// The row and the children of a session whose process writes its
    /// transcript, read within `budget`.
    fn read_writer(
        &mut self,
        home: &Home,
        root: &Root,
        plan: WriterPlan,
        projects: &mut Option<Projects>,
        budget: &mut Budget,
        out: &mut ProviderResult,
    ) -> (Agent, Vec<Candidate>) {
        let mut agent = root_agent(home, root);
        let mut children = Vec::new();
        let transcript = plan.transcript.as_deref();
        let data = transcript.map(|path| {
            // Child ownership/status sources are processed before heavy
            // root logs, while reserving a fair recent root observation.
            let root_log_reserve = (budget.remaining / 3).min(RECENT_BYTES);
            budget.remaining -= root_log_reserve;
            self.children(home, root, plan.children, budget, out, &mut children);
            budget.remaining += root_log_reserve;
            let kind = StreamKind::RootTranscript;
            self.scan(path, kind, self.generation, budget, out)
        });
        // Read after child discovery and the row's own read, which need the
        // bytes more. A reply the row's reader found settles it before the
        // scan from the start, which a long first prompt keeps for passes.
        agent.prompt = match registered_turn(root) {
            _ if data.as_ref().is_some_and(|data| data.replied) => Prompt::Seen,
            Ok(()) => Prompt::Seen,
            Err(registration) => {
                let session = &root.session;
                match self.transcript_prompt(&home.path, session, transcript, projects, budget, out)
                {
                    Ok(()) => Prompt::Seen,
                    Err(mut why) => {
                        why.insert(0, registration.into());
                        Prompt::NotSeen(why)
                    }
                }
            }
        };
        if let Some(data) = data {
            apply_transcript(&mut agent, &data, out);
            match data.failure.filter(|_| agent.activity == Activity::Idle) {
                Some(failure) if data.complete => {
                    agent.activity = Activity::Failed;
                    agent
                        .activity_source
                        .push_str("; the newest message is an API error");
                    agent.failure = Some(failure.kind);
                    // A dialog that you open and close gives `idle` a later
                    // date.
                    agent.activity_since_ms = failure.at;
                }
                // What is still to be read can hold the next message.
                Some(_) if !data.behind => warn(
                    out,
                    "A session shown idle can have failed: its last message is an error, and the record after that is not complete.",
                ),
                _ => {}
            }
        } else {
            agent
                .notes
                .push("transcript not found within bounded project discovery".into());
        }
        (agent, children)
    }

    /// Drop what is kept per file and no longer used.
    fn drop_unused(&mut self, home: &Home) {
        let generation = self.generation;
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
    }
}

/// Whether the session's registration shows a turn, which costs no read.
fn registered_turn(root: &Root) -> Result<(), &'static str> {
    let keeps_transcript = !root
        .process
        .args
        .iter()
        .any(|arg| arg == "--no-session-persistence");
    match &root.registration {
        Some(registration) => turn_shown(registration, keeps_transcript),
        None => Err("registration: none found"),
    }
}

/// The row of a session that `writer`, another process, most likely writes.
fn shared_agent(home: &Home, root: &Root, writer: ProcessKey) -> Agent {
    let mut agent = root_agent(home, root);
    agent.prompt = match registered_turn(root) {
        Ok(()) => Prompt::Seen,
        Err(registration) => Prompt::NotSeen(vec![
            registration.into(),
            // The writer's own decision says what its lookup found: a prompt
            // it shows makes this one a row too.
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
    agent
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

/// A note on the home that is collected, which gives it its source.
fn warn(out: &mut ProviderResult, message: &str) {
    if out.diagnostics.len() < 64 && !out.diagnostics.iter().any(|d| d.message == message) {
        out.diagnostics.push(Diagnostic::warning("", message));
    }
}
