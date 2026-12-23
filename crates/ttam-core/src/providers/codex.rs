//! Passive Codex metadata. A thread row is never evidence of a live session.
//!
//! Native history is read through its indexes, without loading transcript/item JSON.
//! In particular, an open writer lock means loaded, and a retained spawn edge does
//! not mean live. A native rollout token reading is usable only when its timestamp
//! covers the latest persisted turn; startup-only rollouts remain unknown.

use super::database::{self, Unread};
use crate::model::{
    Activity, Agent, Conversation, Diagnostic, Home, ProcessInfo, Prompt, Provider, ProviderResult,
    RowKind, SessionOwner, Usage, Verdict, VerdictStatus,
};
use crate::output::Written;
use rusqlite::{Connection, OptionalExtension, Row, types::ValueRef};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

const MAX_SESSIONS: usize = 256;
const MAX_HOME_ENTRIES: usize = 4096;
const MAX_DIAGNOSTICS: usize = 24;
const MAX_SCHEMA_COLUMNS: usize = 128;
#[cfg(not(test))]
const COLLECTION_BUDGET: Duration = Duration::from_millis(200);
/// Under a fully parallel test run the wall-clock budget would defer reads at
/// random. Tests that cover the deadline pass their own.
#[cfg(test)]
const COLLECTION_BUDGET: Duration = Duration::from_secs(30);
const MAX_ROLLOUT_HEADER: usize = 64 * 1024;
const MAX_ROLLOUT_TAIL: usize = 256 * 1024;
const MAX_ROLLOUT_LINE: usize = 64 * 1024;
const ROLLOUT_BYTE_BUDGET: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub struct CodexCollector {
    /// Per home and row: output counters keyed by session and owner, so a
    /// thread taken over by another process starts a new count.
    output: HashMap<PathBuf, HashMap<(String, crate::model::ProcessKey), OutputCounter>>,
    /// Per home and live session: the verified rollout and its last bounded read.
    rollouts: HashMap<PathBuf, HashMap<String, RolloutCache>>,
    /// Per home: the order its writer locks are asked about in.
    rotations: HashMap<PathBuf, crate::platform::Rotation>,
    /// A test's own collection budget in place of `COLLECTION_BUDGET`.
    #[cfg(test)]
    budget: Option<Duration>,
}

/// A cumulative output count and when it was recorded.
type Total = (u64, u64);

#[derive(Default)]
struct OutputCounter {
    previous: Option<u64>,
    observed_at_ms: Option<u64>,
    observed: u64,
}

impl OutputCounter {
    /// Take the reading of `usage`, which is one of the `totals` that the
    /// rollout's tail holds, and tell what is new. `None` if it has no count.
    fn observe(&mut self, usage: &mut Usage, totals: &[Total]) -> Option<Written> {
        let mut written = None;
        // Re-reading the bounded tail never replays its historical totals. A
        // decreasing counter starts a new baseline (compaction/fork/reset).
        if let Some(total) = usage.output_tokens
            && !matches!((self.observed_at_ms, usage.observed_at_ms), (Some(old), Some(new)) if new < old)
        {
            let written = written.insert(Written::default());
            if let Some(previous) = self.previous {
                match self.observed_at_ms.zip(usage.observed_at_ms) {
                    Some((old, new)) => self.date((old, previous), (new, total), totals, written),
                    None => self.count(None, total.saturating_sub(previous), written),
                }
            }
            self.previous = Some(total);
            self.observed_at_ms = usage.observed_at_ms;
        }
        usage.output_since_start = self.previous.map(|_| self.observed);
        written
    }

    /// Date what was written from the total `old` to `new` by the ones
    /// between them. Where the tail begins after `old`, nobody read some of
    /// them.
    fn date(&mut self, old: Total, new: Total, totals: &[Total], written: &mut Written) {
        let place = |total| totals.iter().rposition(|known| *known == total);
        let alone = [new];
        let read = place(new).map_or(&alone[..], |end| &totals[..=end]);
        let known = read.iter().rposition(|known| *known == old);
        let next = known.map_or_else(|| read.partition_point(|t| t.0 < old.0), |at| at + 1);
        let mut unread_ms = known.is_none().then_some(old.0);
        let mut before = old.1;
        for &(at_ms, total) in &read[next..] {
            let from_ms = unread_ms.take().unwrap_or(at_ms);
            self.count(
                Some((from_ms, at_ms)),
                total.saturating_sub(before),
                written,
            );
            before = total;
        }
    }

    fn count(&mut self, between: Option<(u64, u64)>, tokens: u64, written: &mut Written) {
        self.observed = self.observed.saturating_add(tokens);
        match between {
            Some((from_ms, to_ms)) => written.add_between(from_ms, to_ms, tokens),
            None => written.add(None, tokens),
        }
    }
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
        let mut diagnostics = Diagnostics::new(home);
        let mut verdicts = Vec::new();
        let owner_verdict = |owner: &SessionOwner, status, reason: &str| {
            let verdict = Verdict::new(Provider::Codex, "session owner", status, reason)
                .process(owner.owner)
                .detail(owner.evidence.clone());
            if valid_session_id(&owner.session_id) {
                verdict.session(owner.session_id.clone())
            } else {
                verdict
            }
        };
        let live: HashMap<_, _> = processes.iter().map(|p| (p.key, p)).collect();
        let mut selected = Vec::new();
        let mut selected_owners = HashMap::new();
        // Ownership discovery is separately bounded. Still cap our own input and output.
        for owner in owners.iter().take(MAX_HOME_ENTRIES) {
            if !valid_session_id(&owner.session_id) {
                diagnostics.warn("owner-id", "Ignoring an invalid Codex session identity.");
                verdicts.push(owner_verdict(
                    owner,
                    VerdictStatus::Rejected,
                    "invalid Codex session identity",
                ));
                continue;
            }
            if !live.contains_key(&owner.owner) {
                diagnostics.warn(
                    "owner-process",
                    "A Codex owner no longer matches a live process creation identity.",
                );
                verdicts.push(owner_verdict(
                    owner,
                    VerdictStatus::Rejected,
                    "owner no longer matches a live process creation identity",
                ));
                continue;
            }
            if selected_owners.contains_key(owner.session_id.as_str()) {
                diagnostics.info(
                    "duplicate-owner",
                    "Multiple ownership observations for a Codex session were deduplicated.",
                );
                verdicts.push(owner_verdict(
                    owner,
                    VerdictStatus::Rejected,
                    "duplicate ownership observation; the session is shown through its first owner",
                ));
                continue;
            }
            if selected.len() == MAX_SESSIONS {
                diagnostics.warn(
                    "session-cap",
                    "Codex live-session limit reached (256); coverage is incomplete.",
                );
                verdicts.push(owner_verdict(
                    owner,
                    VerdictStatus::Unknown,
                    "Codex live-session limit (256) reached; not collected",
                ));
                break;
            }
            selected_owners.insert(owner.session_id.as_str(), owner.owner);
            selected.push(owner);
        }
        // A second observation of the same (thread, process) is harmless.
        // A thread omitted at either cap, or shown through another process,
        // would be missing from the count used to decide whether to end it.
        let unchecked_owners = if owners.len() > MAX_HOME_ENTRIES {
            diagnostics.warn(
                "owner-cap",
                "Codex ownership input exceeded the bounded discovery limit.",
            );
            crate::platform::codex_candidates(processes).collect()
        } else {
            owners
                .iter()
                .filter(|o| selected_owners.get(o.session_id.as_str()) != Some(&o.owner))
                .map(|o| o.owner)
                .collect()
        };
        if selected.is_empty() {
            self.output.remove(&home.path);
            self.rollouts.remove(&home.path);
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
        let mut files = discover_databases(&home.path, &mut diagnostics);
        // Why a database holds no row of a thread that this pass looked up.
        let unread = |path: &Option<PathBuf>| {
            if !files.complete {
                "the home's files were not all listed"
            } else if path.is_none() {
                "none was found"
            } else {
                "it could not be read this pass"
            }
        };
        let state_unread = unread(&files.state);
        let history_unread = unread(&files.history);
        if !files.complete {
            // A partially enumerated home cannot establish which version is newest.
            files.state = None;
            files.history = None;
        }
        let ids: Vec<&str> = selected.iter().map(|o| o.session_id.as_str()).collect();
        let mut state = files
            .state
            .as_deref()
            .and_then(|p| read_state(p, &ids, deadline, &mut diagnostics));
        let mut history = files
            .history
            .as_deref()
            .and_then(|p| read_history(p, &ids, deadline, &mut diagnostics));
        if files.complete && files.history.is_none() {
            diagnostics.info("history-absent", "No indexed Codex turn-history database was found; native activity remains unknown.");
        }
        let mut agents = Vec::with_capacity(selected.len());
        let mut parents = HashMap::new();
        // Session IDs whose parent status was read this cycle: a named parent
        // or a confirmed root. Kill refuses every other row.
        let mut checked = HashSet::new();
        let mut rollout_bytes = ROLLOUT_BYTE_BUDGET;
        let rollouts = self.rollouts.entry(home.path.clone()).or_default();
        let home_id = home.id(Provider::Codex);

        // A native thread's context waits for its latest turn to be read
        // again after its rollout. One read of the history does that for
        // every thread, since each read rebuilds the index of its log.
        let mut rows = Vec::with_capacity(selected.len());
        for owner in selected {
            let process = live[&owner.owner];
            // Each thread, a spawned child thread too, is its own conversation.
            let conversation =
                Conversation::new(Provider::Codex, home_id.clone(), owner.session_id.clone());
            let mut agent = Agent {
                liveness: crate::model::Liveness::Confirmed,
                id: crate::wire::row_id(&conversation, owner.owner, None),
                kind: RowKind::Session,
                home_id: home_id.clone(),
                conversation,
                child_id: None,
                provider: Provider::Codex,
                profile: home.label.clone(),
                name: String::new(),
                parent_id: None,
                owner: owner.owner,
                activity: Activity::Unknown,
                activity_source: "exact live owner; turn state unavailable".into(),
                activity_since_ms: None,
                timeline: Vec::new(),
                evidence: owner.evidence.clone(),
                project: process.cwd.as_deref().map(crate::wire::display_path),
                branch: None,
                surface: None,
                surface_source: None,
                model: None,
                effort: None,
                version: None,
                agent_type: None,
                shared_with: None,
                last_activity_ms: None,
                last_tool: None,
                started_at_ms: (process.started_at_ms > 0).then_some(process.started_at_ms),
                usage: Usage::default(),
                notes: Vec::new(),
                prompt: Prompt::Seen,
            };
            // What the databases hold on the thread was read before the
            // deadline, so it counts also past it.
            const NO_TIME: &str = "the time budget ran out before its lookup";
            let state_row = match state.as_mut() {
                Some(state) => state.remove(&owner.session_id).ok_or(NO_TIME),
                None => Err(state_unread),
            };
            let history_row = match history.as_mut() {
                Some(history) => history.rows.remove(&owner.session_id).ok_or(NO_TIME),
                None => Err(history_unread),
            };
            let mut prompt = thread_prompt(&state_row, &history_row);
            let mut rollout_shows = "rollout: not looked at".to_owned();
            let mut context = None;
            if Instant::now() >= deadline {
                diagnostics.warn("deadline", "Codex metadata collection reached its time budget; remaining live owners have unknown metadata.");
                agent
                    .notes
                    .push("Metadata collection time budget reached.".into());
            } else {
                let mut rollout_path = owner.rollout_path.clone();
                // Only a thread row that was read, and whose source does not
                // say it is a subagent, can be a root without a spawn edge.
                let mut root_source = false;
                let row = state_row.unwrap_or_default();
                if let Some(meta) = row.thread {
                    root_source = is_root_source(meta.source.as_deref());
                    rollout_path =
                        rollout_path.or_else(|| meta.rollout_path.clone().map(PathBuf::from));
                    meta.apply(&mut agent);
                }
                match row.edge {
                    Some(Edge::Root) if root_source => {
                        checked.insert(owner.session_id.clone());
                    }
                    Some(Edge::To(Some(parent))) => {
                        checked.insert(owner.session_id.clone());
                        parents.insert(owner.session_id.clone(), parent);
                    }
                    // An edge without a parent leaves the parent unknown.
                    _ => {}
                }
                let row = history_row.unwrap_or_default();
                let turn = row.turn;
                if let Some(turn) = &turn {
                    turn.apply(&mut agent, &mut diagnostics);
                }
                if let Some(item) = row.item {
                    item.apply(&mut agent);
                }
                context = Some(native_tail(
                    rollouts,
                    history.as_ref(),
                    turn.as_ref(),
                    rollout_path.as_deref(),
                    &owner.session_id,
                    &mut rollout_bytes,
                    deadline,
                    &mut diagnostics,
                ));
                // The thread's identity-checked rollout is read for a turn
                // when no database showed one: a database elsewhere in the
                // home, or none read at all, says nothing about this
                // thread's turns.
                if prompt.is_err() {
                    let shown = match &rollout_path {
                        None => Err("no rollout path is known"),
                        Some(path) => read_rollout(
                            rollouts,
                            path,
                            &owner.session_id,
                            &mut rollout_bytes,
                            deadline,
                            &mut diagnostics,
                        )
                        .map(|reading| reading.turn),
                    };
                    match shown {
                        Ok(true) => prompt = Ok(()),
                        Ok(false) => {
                            rollout_shows = "rollout: shows no turn in what was read".into();
                        }
                        Err(why) => rollout_shows = format!("rollout: not read ({why})"),
                    }
                }
            }
            agent.prompt = match prompt {
                Ok(()) => Prompt::Seen,
                Err(mut why) => {
                    why.push(rollout_shows);
                    Prompt::NotSeen(why)
                }
            };
            rows.push((owner, process, agent, context));
        }
        let pending: Vec<&str> = rows
            .iter()
            .filter(|(.., context)| matches!(context, Some(Ok(_))))
            .map(|(owner, ..)| owner.session_id.as_str())
            .collect();
        let current = match &history {
            Some(history) if !pending.is_empty() => history.latest_turns(&pending, deadline),
            _ => HashMap::new(),
        };
        let mut output_written = HashMap::new();
        for (owner, process, mut agent, context) in rows {
            if let Some(context) = context {
                let unknown =
                    match context.and_then(|tail| tail.recheck(current.get(&owner.session_id))) {
                        Ok((usage, unknown)) => {
                            merge_rollout_usage(&mut agent.usage, usage);
                            unknown
                        }
                        Err(reason) => Some(reason),
                    };
                if let Some(reason) = unknown {
                    agent.notes.push(format!("Native context unknown: {reason}. Stored tokens_used is cumulative and never shown as context."));
                    diagnostics.info("native-context", "Native Codex context is unavailable without a fresh session-matched rollout token_count covering the latest persisted turn; startup snapshots and stored totals are excluded.");
                }
            }
            if agent.name.is_empty() {
                agent.name = agent
                    .project
                    .as_deref()
                    .and_then(project_basename)
                    .unwrap_or_else(|| format!("Codex {}", short_id(&owner.session_id)));
            }
            let written = self
                .output
                .entry(home.path.clone())
                .or_default()
                .entry((owner.session_id.clone(), owner.owner))
                .or_default()
                .observe(
                    &mut agent.usage,
                    rollouts
                        .get(&owner.session_id)
                        .map_or(&[], |cached| &cached.reading.totals),
                );
            output_written.extend(written.map(|written| (agent.id.clone(), written)));
            if process.suspended {
                agent.activity = Activity::Suspended;
                agent.activity_source = "native process suspension state".into();
                agent.activity_since_ms = None;
            }
            verdicts.push(context_details(
                owner_verdict(owner, VerdictStatus::Shown, "exact live process ownership")
                    .row(agent.id.clone()),
                &agent,
            ));
            agents.push(agent);
        }

        let live_ids: HashMap<_, _> = agents
            .iter()
            .map(|a| (a.conversation.session_id.clone(), a.id.clone()))
            .collect();
        let live_rows: HashSet<_> = agents
            .iter()
            .map(|a| (a.conversation.session_id.clone(), a.owner))
            .collect();
        if let Some(counters) = self.output.get_mut(&home.path) {
            counters.retain(|row, _| live_rows.contains(row));
        }
        rollouts.retain(|id, _| live_ids.contains_key(id));
        // Rows that name a parent without a resolved parent row. Such a row
        // may be a child thread inside its parent's process, so kill must
        // not treat it as a root.
        let mut unobserved_parents = Vec::new();
        // Rows whose parent status could not be read this cycle. Such a row
        // may also be a child thread in its parent's process.
        let mut unchecked_parents = Vec::new();
        for agent in &mut agents {
            if let Some(parent) = parents.get(&agent.conversation.session_id) {
                if !valid_session_id(parent)
                    || parent == &agent.conversation.session_id
                    || has_cycle(&agent.conversation.session_id, &parents)
                {
                    agent
                        .notes
                        .push("Invalid or cyclic parent metadata ignored.".into());
                    diagnostics.warn(
                        "parent-cycle",
                        "Invalid or cyclic Codex parent metadata was ignored.",
                    );
                    unobserved_parents.push(agent.id.clone());
                } else if let Some(parent_row) = live_ids.get(parent) {
                    agent.parent_id = Some(parent_row.clone());
                } else {
                    agent
                        .notes
                        .push("Parent is not among the collected live sessions in this home; shown as a root.".into());
                    unobserved_parents.push(agent.id.clone());
                }
            } else if !checked.contains(&agent.conversation.session_id) {
                agent
                    .notes
                    .push("Parent thread could not be checked this cycle.".into());
                unchecked_parents.push(agent.id.clone());
            }
        }
        verdicts.truncate(crate::model::MAX_VERDICTS);
        ProviderResult {
            agents,
            diagnostics: diagnostics.items,
            verdicts,
            unobserved_parents,
            unchecked_parents,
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
        self.output.remove(home);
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

fn merge_rollout_usage(usage: &mut Usage, fresh: Usage) {
    if fresh.source.is_some() {
        usage.input_tokens = fresh.input_tokens;
        usage.output_tokens = fresh.output_tokens;
        usage.cache_read_tokens = fresh.cache_read_tokens;
        usage.cache_write_tokens = fresh.cache_write_tokens;
        usage.stored_total_tokens = fresh.stored_total_tokens.or(usage.stored_total_tokens);
        usage.source = fresh.source;
        usage.observed_at_ms = fresh.observed_at_ms;
    }
    usage.context_tokens = fresh.context_tokens;
    usage.context_capacity = fresh.context_capacity;
    usage.context_capacity_source = fresh.context_capacity_source;
    usage.context_source = fresh.context_source;
    usage.context_observed_at_ms = fresh.context_observed_at_ms;
}

/// The newest rollout reading for a native thread, read after its latest
/// persisted turn, which must be read again before the reading is used. An
/// error means no reading is usable at all.
#[allow(clippy::too_many_arguments)]
fn native_tail(
    rollouts: &mut HashMap<String, RolloutCache>,
    history: Option<&History>,
    turn: Option<&TurnMeta>,
    path: Option<&Path>,
    id: &str,
    budget: &mut usize,
    deadline: Instant,
    diagnostics: &mut Diagnostics,
) -> Result<Tail, String> {
    if history.is_none() {
        return Err("no readable indexed turn history".into());
    }
    let Some(turn) = turn else {
        return Err("the thread has no persisted turn".into());
    };
    let Some(started) = turn.started else {
        return Err("the latest persisted turn has no start time".into());
    };
    let Some(turn_id) = turn.turn_id.clone() else {
        return Err("the latest persisted turn has no identity to recheck after the read".into());
    };
    let Some(path) = path else {
        return Err("no rollout path is recorded for this thread".into());
    };
    let telemetry =
        read_rollout(rollouts, path, id, budget, deadline, diagnostics).map_err(str::to_owned)?;
    Ok(Tail {
        usage: telemetry.usage,
        turn_id,
        started,
    })
}

/// A native thread's rollout reading and the turn it was read in.
struct Tail {
    usage: Usage,
    turn_id: String,
    started: u64,
}

impl Tail {
    /// The reading, limited to what was measured at or after the turn's
    /// start, plus why context is unknown when it is, given the thread's
    /// latest turn as read after the reading.
    fn recheck(self, current: Option<&TurnMeta>) -> Result<(Usage, Option<String>), String> {
        // A turn started during the tail read must not inherit the
        // preceding turn's context.
        match current {
            Some(current)
                if current.turn_id.as_deref() == Some(self.turn_id.as_str())
                    && current.started == Some(self.started) =>
            {
                Ok(current_reading(self.usage, self.started))
            }
            Some(_) => Err("the latest persisted turn changed before its recheck".into()),
            None => Err("the latest turn could not be read again after the read".into()),
        }
    }
}

/// Keeps only the parts of a native rollout reading measured at or after the
/// latest persisted turn start. Native rollouts can stop updating, so an older
/// reading is never presented as current, even when it is the newest one.
fn current_reading(mut usage: Usage, started: u64) -> (Usage, Option<String>) {
    if usage.observed_at_ms.is_none_or(|at| at < started) {
        usage.input_tokens = None;
        usage.output_tokens = None;
        usage.cache_read_tokens = None;
        usage.cache_write_tokens = None;
        usage.stored_total_tokens = None;
        usage.source = None;
        usage.observed_at_ms = None;
    }
    let unknown = match usage.context_observed_at_ms {
        None => {
            Some("the readable rollout tail has no timestamped token_count with last_token_usage")
        }
        Some(at) if at < started => Some(
            "the newest token_count predates the latest persisted turn start, so the current turn has no completed model call yet",
        ),
        Some(_) => None,
    };
    if unknown.is_some() {
        usage.context_tokens = None;
        usage.context_capacity = None;
        usage.context_capacity_source = None;
        usage.context_source = None;
        usage.context_observed_at_ms = None;
    } else if let Some(source) = &mut usage.context_source {
        source.push_str("; timestamp verified against latest persisted turn start");
    }
    (usage, unknown.map(str::to_owned))
}

/// Explain details for a shown row: sources and reasons, never content.
fn context_details(mut verdict: Verdict, agent: &Agent) -> Verdict {
    let usage = &agent.usage;
    verdict = verdict.detail(crate::explain::surface_detail(agent));
    verdict = verdict.detail(match usage.context_tokens {
        Some(tokens) => format!(
            "context {tokens} tokens ({})",
            usage.context_source.as_deref().unwrap_or("source unknown")
        ),
        None => "context unknown".into(),
    });
    verdict = verdict.detail(
        match (usage.context_capacity, &usage.context_capacity_source) {
            (Some(capacity), Some(source)) => format!("capacity {capacity} ({source})"),
            _ => "capacity unknown".into(),
        },
    );
    if let Some(out) = usage.output_since_start {
        verdict = verdict.detail(format!("output since start {out} tokens"));
    }
    for note in agent.notes.iter().take(6) {
        verdict = verdict.detail(format!("note: {note}"));
    }
    verdict
}

fn clean_metadata(value: String, max: usize) -> Option<String> {
    let clean: String = value
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(*c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    let clean = bounded(clean.trim().to_owned(), max);
    (!clean.is_empty()).then_some(clean)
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

fn has_cycle(start: &str, parents: &HashMap<String, String>) -> bool {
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

#[derive(Clone)]
struct Diagnostics {
    source: String,
    seen: HashSet<&'static str>,
    items: Vec<Diagnostic>,
}

impl Diagnostics {
    fn new(home: &Home) -> Self {
        Self {
            source: format!("codex:{}", home.label),
            seen: HashSet::new(),
            items: Vec::new(),
        }
    }
    fn warn(&mut self, key: &'static str, message: &str) {
        if self.items.len() < MAX_DIAGNOSTICS && self.seen.insert(key) {
            self.items.push(Diagnostic::warning(&self.source, message));
        }
    }
    fn info(&mut self, key: &'static str, message: &str) {
        if self.items.len() < MAX_DIAGNOSTICS && self.seen.insert(key) {
            self.items.push(Diagnostic::info(&self.source, message));
        }
    }
}

#[derive(Default)]
struct DatabaseFiles {
    state: Option<PathBuf>,
    history: Option<PathBuf>,
    complete: bool,
}

fn discover_databases(home: &Path, diagnostics: &mut Diagnostics) -> DatabaseFiles {
    let mut files = DatabaseFiles::default();
    let Ok(entries) = fs::read_dir(home) else {
        diagnostics.warn(
            "home-unreadable",
            "Codex home cannot be enumerated; session metadata coverage is incomplete.",
        );
        return files;
    };
    let mut state_version = None;
    let mut history_version = None;
    for (count, entry) in entries.enumerate() {
        crate::watch::progress();
        if count >= MAX_HOME_ENTRIES {
            diagnostics.warn(
                "home-cap",
                "Codex home enumeration reached its entry limit; database discovery is incomplete.",
            );
            return files;
        }
        let Ok(entry) = entry else {
            diagnostics.warn(
                "home-entry",
                "A Codex home entry could not be read; database discovery is incomplete.",
            );
            return files;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let target = if let Some(version) = database_version(name, "state_") {
            Some((version, &mut state_version, &mut files.state))
        } else {
            database_version(name, "thread_history_")
                .map(|version| (version, &mut history_version, &mut files.history))
        };
        if let Some((version, current, path)) = target {
            let metadata = match fs::metadata(entry.path()) {
                Ok(metadata) => metadata,
                Err(_) => {
                    diagnostics.warn("database-entry", "A Codex database candidate could not be inspected; latest-version discovery is incomplete.");
                    return files;
                }
            };
            if metadata.is_file() && current.is_none_or(|v| version > v) {
                *current = Some(version);
                *path = Some(entry.path());
            }
        }
    }
    files.complete = true;
    files
}

fn database_version(name: &str, prefix: &str) -> Option<u32> {
    let digits = name.strip_prefix(prefix)?.strip_suffix(".sqlite")?;
    if digits.is_empty() || digits.len() > 8 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Every read of a Codex database passes here, so that a test can count the
/// reads of a pass and change a database between them.
fn read<T>(
    path: &Path,
    deadline: Instant,
    query: impl FnMut(&Connection) -> rusqlite::Result<T>,
) -> Result<T, Unread> {
    #[cfg(test)]
    tests::before_read(path);
    database::read(path, deadline, query)
}

/// `query` on the database at `path`, as one moment of it, with the
/// diagnostics of the attempt that gave the answer. `None`, with a
/// diagnostic, when the budget is gone or the database gave no answer.
fn read_database<T>(
    path: &Path,
    deadline: Instant,
    diagnostics: &mut Diagnostics,
    key: &'static str,
    mut query: impl FnMut(&Connection, &mut Diagnostics) -> T,
) -> Option<T> {
    if Instant::now() >= deadline {
        diagnostics.warn("deadline", "Codex metadata collection reached its time budget; remaining live owners have unknown metadata.");
        return None;
    }
    let answer = read(path, deadline, |conn| {
        let mut attempt = diagnostics.clone();
        let value = query(conn, &mut attempt);
        Ok((value, attempt))
    });
    match answer {
        Ok((value, attempt)) => {
            *diagnostics = attempt;
            Some(value)
        }
        Err(Unread::Changing) => {
            diagnostics.warn(key, "A Codex metadata database changed during each read of this pass; affected fields remain unknown until a later pass reads it.");
            None
        }
        Err(Unread::Failed) => {
            diagnostics.warn(
                key,
                "A Codex metadata database could not be read; affected fields remain unknown.",
            );
            None
        }
        Err(Unread::NotWal) => {
            diagnostics.warn(
                key,
                "A Codex metadata database is not in a mode TTAM reads, WAL without a rollback journal; affected fields remain unknown.",
            );
            None
        }
    }
}

/// What the state database holds on each live thread, as far as the budget
/// reached.
fn read_state(
    path: &Path,
    ids: &[&str],
    deadline: Instant,
    diagnostics: &mut Diagnostics,
) -> Option<HashMap<String, StateRow>> {
    read_database(
        path,
        deadline,
        diagnostics,
        "state-open",
        |conn, diagnostics| {
            let state = StateDatabase::new(conn, diagnostics);
            let mut rows = HashMap::new();
            for id in ids.iter().take_while(|_| Instant::now() < deadline) {
                let thread = state.thread(id, diagnostics);
                let row = StateRow {
                    thread_read: thread.is_some(),
                    thread: thread.flatten(),
                    edge: state.edge(id, diagnostics),
                };
                rows.insert((*id).to_owned(), row);
            }
            rows
        },
    )
}

/// What the turn history holds on each live thread, as far as the budget
/// reached.
fn read_history(
    path: &Path,
    ids: &[&str],
    deadline: Instant,
    diagnostics: &mut Diagnostics,
) -> Option<History> {
    read_database(
        path,
        deadline,
        diagnostics,
        "history-open",
        |conn, diagnostics| {
            let history = HistoryDatabase::new(conn, diagnostics);
            let mut rows = HashMap::new();
            for id in ids.iter().take_while(|_| Instant::now() < deadline) {
                let turn = history.latest_turn(id, diagnostics);
                let row = HistoryRow {
                    turn_read: turn.is_some(),
                    turn: turn.flatten(),
                    item: history.latest_item(id, diagnostics),
                };
                rows.insert((*id).to_owned(), row);
            }
            History {
                path: path.to_path_buf(),
                turn_sql: history.turn_sql,
                rows,
            }
        },
    )
}

#[derive(Default)]
struct StateRow {
    thread: Option<ThreadMeta>,
    /// The thread lookup answered, so a `None` thread has no row.
    thread_read: bool,
    /// `None` when it is unknown.
    edge: Option<Edge>,
}

/// A thread's spawn edge.
enum Edge {
    /// It has none: a root.
    Root,
    /// The parent it names, if it names one.
    To(Option<String>),
}

/// Whether the state database or the turn history showed that the thread
/// started a prompt: Codex 0.171.0 writes a thread's row and its turn with
/// the first prompt, and a child thread exists because of one
/// (docs/design.md). Otherwise a line for each on what it showed or why it
/// was not read.
fn thread_prompt(
    state: &Result<StateRow, &str>,
    history: &Result<HistoryRow, &str>,
) -> Result<(), Vec<String>> {
    let state = match state {
        Ok(row) if row.thread.is_some() || matches!(row.edge, Some(Edge::To(_))) => {
            return Ok(());
        }
        Ok(row) if row.thread_read && row.edge.is_some() => {
            "state database: shows no thread row or spawn edge".to_owned()
        }
        Ok(_) => "state database: not read (its lookup could not be made)".to_owned(),
        Err(why) => format!("state database: not read ({why})"),
    };
    let history = match history {
        Ok(row) if row.turn.is_some() => return Ok(()),
        Ok(row) if row.turn_read => "turn history: shows no turn".to_owned(),
        Ok(_) => "turn history: not read (its lookup could not be made)".to_owned(),
        Err(why) => format!("turn history: not read ({why})"),
    };
    Err(vec![state, history])
}

/// The turn history of one pass: each live thread's row, and the lookup
/// that reads the threads' latest turns again later in the pass.
struct History {
    path: PathBuf,
    turn_sql: Option<String>,
    rows: HashMap<String, HistoryRow>,
}

#[derive(Default)]
struct HistoryRow {
    turn: Option<TurnMeta>,
    /// The turn lookup answered, so a `None` turn has none.
    turn_read: bool,
    item: Option<ItemMeta>,
}

impl History {
    /// The latest turn of each of `ids` as the history holds it now, all in
    /// one read. A thread is missing when it has no turn, its lookup failed
    /// or the read gave no answer.
    fn latest_turns(&self, ids: &[&str], deadline: Instant) -> HashMap<String, TurnMeta> {
        let Some(sql) = self.turn_sql.as_deref() else {
            return HashMap::new();
        };
        read(&self.path, deadline, |conn| {
            Ok(ids
                .iter()
                .filter_map(|id| Some(((*id).to_owned(), turn_row(conn, sql, id).ok().flatten()?)))
                .collect())
        })
        .unwrap_or_default()
    }
}

/// Only static, allowlisted table and column identifiers are interpolated into SQL.
fn columns(conn: &Connection, table: &'static str) -> rusqlite::Result<HashSet<String>> {
    let sql = match table {
        "threads" => "PRAGMA table_info('threads')",
        "thread_spawn_edges" => "PRAGMA table_info('thread_spawn_edges')",
        "thread_turns" => "PRAGMA table_info('thread_turns')",
        "thread_items" => "PRAGMA table_info('thread_items')",
        _ => unreachable!("non-allowlisted metadata table"),
    };
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query([])?;
    let mut out = HashSet::new();
    while let Some(row) = rows.next()? {
        if out.len() == MAX_SCHEMA_COLUMNS {
            return Err(rusqlite::Error::InvalidQuery);
        }
        out.insert(row.get(1)?);
    }
    Ok(out)
}

/// Refuse any schema/query shape requiring table scans or a temporary sort.
fn indexed(conn: &Connection, sql: &str) -> bool {
    let result = (|| -> rusqlite::Result<bool> {
        let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let mut rows = statement.query(["__metadata_probe__"])?;
        let mut search = false;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            count += 1;
            if count > 16 {
                return Ok(false);
            }
            let plan: String = row.get(3)?;
            if plan.contains("SCAN ") || plan.contains("TEMP B-TREE") {
                return Ok(false);
            }
            search |= plan.contains("SEARCH ");
        }
        Ok(search)
    })();
    result.unwrap_or(false)
}

fn text_expr(columns: &HashSet<String>, column: &'static str, max: usize) -> String {
    if columns.contains(column) {
        format!("CASE WHEN typeof({column})='text' THEN substr({column},1,{max}) END")
    } else {
        "NULL".into()
    }
}

fn integer_expr(columns: &HashSet<String>, column: &'static str) -> String {
    if columns.contains(column) {
        format!("CASE WHEN typeof({column})='integer' THEN {column} END")
    } else {
        "NULL".into()
    }
}

struct StateDatabase<'a> {
    conn: &'a Connection,
    thread_sql: Option<String>,
    parent_sql: Option<String>,
}

impl<'a> StateDatabase<'a> {
    fn new(conn: &'a Connection, diagnostics: &mut Diagnostics) -> Self {
        const TEXT: &[(&str, usize)] = &[
            ("cwd", 4096),
            ("source", 256),
            ("agent_path", 1024),
            ("agent_nickname", 128),
            ("agent_role", 128),
            ("model", 128),
            ("model_provider", 128),
            ("reasoning_effort", 64),
            ("cli_version", 64),
            ("history_mode", 64),
            ("rollout_path", 4096),
            ("name", 128),
            ("title", 128),
            ("agent_type", 128),
            ("originator", 128),
        ];
        let thread_columns = columns(conn, "threads").unwrap_or_default();
        let thread_sql = if thread_columns.contains("id") {
            let mut expressions: Vec<_> = TEXT
                .iter()
                .map(|&(name, max)| text_expr(&thread_columns, name, max))
                .collect();
            expressions.push(integer_expr(&thread_columns, "tokens_used"));
            expressions.push(integer_expr(&thread_columns, "updated_at_ms"));
            let sql = format!(
                "SELECT {} FROM threads WHERE id=?1 LIMIT 1",
                expressions.join(",")
            );
            if TEXT.iter().any(|(name, _)| {
                !matches!(*name, "name" | "title" | "agent_type" | "originator")
                    && !thread_columns.contains(*name)
            }) || !thread_columns.contains("tokens_used")
                || !thread_columns.contains("updated_at_ms")
            {
                diagnostics.info("thread-columns", "Codex thread schema omits some supported metadata columns; those fields remain unknown.");
            }
            indexed(conn, &sql).then_some(sql)
        } else {
            None
        };
        if thread_sql.is_none() {
            diagnostics.warn("thread-schema", "Codex threads schema has no usable indexed identity lookup; thread metadata was skipped.");
        }
        let edges = columns(conn, "thread_spawn_edges").unwrap_or_default();
        let parent_sql = if edges.contains("child_thread_id") && edges.contains("parent_thread_id")
        {
            let sql = format!(
                "SELECT {} FROM thread_spawn_edges WHERE child_thread_id=?1 LIMIT 1",
                text_expr(&edges, "parent_thread_id", 128)
            );
            indexed(conn, &sql).then_some(sql)
        } else {
            None
        };
        if parent_sql.is_none() {
            diagnostics.info(
                "edge-schema",
                "Codex parent metadata is unavailable through an indexed child lookup.",
            );
        }
        Self {
            conn,
            thread_sql,
            parent_sql,
        }
    }

    /// The thread's row: `None` when the lookup is unavailable or failed.
    fn thread(&self, id: &str, diagnostics: &mut Diagnostics) -> Option<Option<ThreadMeta>> {
        let sql = self.thread_sql.as_ref()?;
        match self
            .conn
            .query_row(sql, [id], |row| {
                Ok(ThreadMeta {
                    cwd: row.get(0)?,
                    source: row.get(1)?,
                    _agent_path: row.get(2)?,
                    nickname: row.get(3)?,
                    role: row.get(4)?,
                    model: row.get(5)?,
                    provider: row.get(6)?,
                    effort: row.get(7)?,
                    cli_version: row.get(8)?,
                    history_mode: row.get(9)?,
                    rollout_path: row.get(10)?,
                    name: row.get(11)?,
                    title: row.get(12)?,
                    agent_type: row.get(13)?,
                    originator: row.get(14)?,
                    tokens: nonnegative(row.get(15)?),
                    updated_ms: nonnegative(row.get(16)?),
                })
            })
            .optional()
        {
            Ok(meta) => Some(meta),
            Err(_) => {
                diagnostics.warn(
                    "thread-query",
                    "Codex thread metadata could not be read within its schema/time limits.",
                );
                None
            }
        }
    }

    /// The thread's spawn edge: `None` when the lookup is unavailable or
    /// failed.
    fn edge(&self, id: &str, diagnostics: &mut Diagnostics) -> Option<Edge> {
        let sql = self.parent_sql.as_ref()?;
        match self
            .conn
            .query_row(sql, [id], |row| row.get::<_, Option<String>>(0))
            .optional()
        {
            Ok(edge) => Some(edge.map_or(Edge::Root, Edge::To)),
            Err(_) => {
                diagnostics.warn(
                    "parent-query",
                    "Codex parent metadata could not be read within its schema/time limits.",
                );
                None
            }
        }
    }
}

/// Whether a thread source names a subagent, in any spelling.
fn names_subagent(source: &str) -> bool {
    let source = source.to_ascii_lowercase();
    source.contains("subagent") || source.contains("spawn")
}

/// Whether a thread source is affirmative evidence of a root session: it is
/// set and does not name a subagent. An absent or empty source is not.
fn is_root_source(source: Option<&str>) -> bool {
    source.is_some_and(|source| !source.trim().is_empty() && !names_subagent(source))
}

fn nonnegative(value: Option<i64>) -> Option<u64> {
    value.and_then(|n| n.try_into().ok())
}

struct ThreadMeta {
    cwd: Option<String>,
    source: Option<String>,
    _agent_path: Option<String>,
    nickname: Option<String>,
    role: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    effort: Option<String>,
    cli_version: Option<String>,
    history_mode: Option<String>,
    rollout_path: Option<String>,
    name: Option<String>,
    title: Option<String>,
    agent_type: Option<String>,
    originator: Option<String>,
    tokens: Option<u64>,
    updated_ms: Option<u64>,
}

/// A Codex thread's surface and the evidence that named it, from the
/// thread's `originator` and `source` as one record (`from`) holds them.
///
/// The originator is the client name the thread was started under: the
/// app-server takes it from its client, so a T3 Code thread says `T3 Code`.
/// The source alone cannot name the client: the app-server writes `vscode`
/// for every client, so that value is shown as `app-server`. A source that
/// names a subagent is no surface. Without either value the surface stays
/// unknown.
fn codex_surface(
    originator: Option<&str>,
    source: Option<&str>,
    from: &str,
) -> Option<(String, String)> {
    if let Some(raw) = originator
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| clean_metadata(s.to_owned(), 64))
    {
        let key: String = raw
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c == ' ' || c == '_' { '-' } else { c })
            .collect();
        let surface = match key.as_str() {
            "t3-code" | "t3code" => "t3-code".to_owned(),
            "codex-exec" => "exec".to_owned(),
            "codex-tui" | "codex-cli-rs" | "codex-cli" => "cli".to_owned(),
            "codex-vscode" => "vscode".to_owned(),
            "codex-desktop" => "codex-desktop".to_owned(),
            _ => raw.clone(),
        };
        return Some((surface, format!("Codex {from} originator {raw:?}")));
    }
    let raw = source
        .map(str::trim)
        .filter(|s| !s.is_empty() && !names_subagent(s) && !s.starts_with('{'))
        .and_then(|s| clean_metadata(s.to_owned(), 64))?;
    if raw.eq_ignore_ascii_case("vscode") {
        return Some((
            "app-server".into(),
            format!(
                "Codex {from} source {raw:?}, which the app-server writes for every client; no originator"
            ),
        ));
    }
    let source = format!("Codex {from} source {raw:?}; no originator");
    Some((raw, source))
}

impl ThreadMeta {
    fn apply(self, agent: &mut Agent) {
        agent.project = self
            .cwd
            .filter(|s| !s.is_empty())
            .map(|s| crate::wire::strip_verbatim(&s))
            .or(agent.project.take());
        (agent.surface, agent.surface_source) = codex_surface(
            self.originator.as_deref(),
            self.source.as_deref(),
            "thread row",
        )
        .unzip();
        if let Some(name) = [self.name, self.title, self.nickname]
            .into_iter()
            .flatten()
            .find_map(|s| clean_metadata(s, 128))
            .or_else(|| agent.project.as_deref().and_then(project_basename))
        {
            agent.name = name;
        }
        agent.version = self.cli_version.and_then(|s| clean_metadata(s, 64));
        agent.agent_type = self
            .agent_type
            .and_then(|s| clean_metadata(s, 128))
            .or_else(|| self.role.clone().and_then(|s| clean_metadata(s, 128)));
        agent.model = self.model.filter(|s| !s.is_empty());
        agent.effort = self.effort.filter(|s| !s.is_empty());
        for (label, value) in [
            ("Role", self.role),
            ("Model provider", self.provider),
            ("History mode", self.history_mode),
        ] {
            if let Some(value) = value.filter(|s| !s.is_empty()) {
                agent.notes.push(format!("{label}: {value}"));
            }
        }
        agent.usage.stored_total_tokens = self.tokens;
        agent.usage.observed_at_ms = self.updated_ms;
        if self.tokens.is_some() {
            agent.usage.source = Some(
                "Codex threads.tokens_used stored cumulative snapshot; current context unknown"
                    .into(),
            );
        }
    }
}

struct HistoryDatabase<'a> {
    conn: &'a Connection,
    turn_sql: Option<String>,
    item_sql: Option<String>,
}

impl<'a> HistoryDatabase<'a> {
    fn new(conn: &'a Connection, diagnostics: &mut Diagnostics) -> Self {
        let available = columns(conn, "thread_turns").unwrap_or_default();
        let turn_sql = if ["thread_id", "rollout_ordinal", "status"]
            .iter()
            .all(|name| available.contains(*name))
        {
            // Native started_at/completed_at integers are Unix seconds, unlike
            // the explicitly named *_ms thread/item columns.
            let time = |name: &'static str| {
                if available.contains(name) {
                    format!(
                        "CASE WHEN typeof({name})='text' THEN substr({name},1,64) WHEN typeof({name})='integer' THEN {name} END"
                    )
                } else {
                    "NULL".into()
                }
            };
            let sql = format!(
                "SELECT {},{},{},{},{} FROM thread_turns WHERE thread_id=?1 ORDER BY rollout_ordinal DESC LIMIT 1",
                text_expr(&available, "status", 64),
                time("started_at"),
                time("completed_at"),
                text_expr(&available, "root_turn_id", 128),
                text_expr(&available, "turn_id", 128)
            );
            if ["started_at", "completed_at", "root_turn_id"]
                .iter()
                .any(|name| !available.contains(*name))
            {
                diagnostics.info(
                    "turn-columns",
                    "Codex turn schema omits some supported timestamps or root-turn metadata.",
                );
            }
            indexed(conn, &sql).then_some(sql)
        } else {
            None
        };
        if turn_sql.is_none() {
            diagnostics.warn("turn-schema", "Codex latest-turn schema has no supported indexed lookup; activity remains unknown.");
        }
        let items = columns(conn, "thread_items").unwrap_or_default();
        // Inspected native 0.167 schema (2026-11-11): thread_turns has
        // status/start/end, thread_items has type/start/end and item_json. Neither
        // exposes token counters or a pending-approval state. Never fetch
        // content-bearing item_json or infer waiting from an old tool type.
        if !["context_tokens", "model_context_window", "last_token_usage"]
            .iter()
            .any(|name| available.contains(*name) || items.contains(*name))
        {
            diagnostics.info("native-token-columns", "Codex native turn/item tables expose no supported context token columns; only freshness-checked rollout telemetry can supply context.");
        }
        diagnostics.info("native-approval-coverage", "Codex native turn/item metadata has no supported pending-approval field; persisted inProgress does not distinguish working from approval waits.");
        let item_sql = if ["thread_id", "item_type", "updated_at_ordinal"]
            .iter()
            .all(|name| items.contains(*name))
        {
            let sql = format!(
                "SELECT {},{},{} FROM thread_items WHERE thread_id=?1 ORDER BY updated_at_ordinal DESC LIMIT 1",
                text_expr(&items, "item_type", 64),
                integer_expr(&items, "started_at_ms"),
                integer_expr(&items, "completed_at_ms")
            );
            indexed(conn, &sql).then_some(sql)
        } else {
            None
        };
        if item_sql.is_none() {
            diagnostics.info("item-schema", "Codex typed-item metadata has no supported indexed lookup; tool class remains unknown.");
        }
        Self {
            conn,
            turn_sql,
            item_sql,
        }
    }

    /// The thread's latest turn: `None` when the lookup is unavailable or
    /// failed.
    fn latest_turn(&self, id: &str, diagnostics: &mut Diagnostics) -> Option<Option<TurnMeta>> {
        let sql = self.turn_sql.as_ref()?;
        match turn_row(self.conn, sql, id) {
            Ok(turn) => {
                if turn.is_none() {
                    diagnostics.info("turn-missing", "Some live Codex owners have no persisted turn state; their activity remains unknown.");
                }
                Some(turn)
            }
            Err(_) => {
                diagnostics.warn(
                    "turn-query",
                    "Codex latest-turn state could not be read within its schema/time limits.",
                );
                None
            }
        }
    }

    fn latest_item(&self, id: &str, diagnostics: &mut Diagnostics) -> Option<ItemMeta> {
        let sql = self.item_sql.as_ref()?;
        let item = self
            .conn
            .query_row(sql, [id], |row| {
                Ok(ItemMeta {
                    kind: row.get(0)?,
                    started: nonnegative(row.get(1)?),
                    completed: nonnegative(row.get(2)?),
                })
            })
            .optional();
        match item {
            Ok(item) => item,
            Err(_) => {
                diagnostics.info(
                    "item-query",
                    "Codex typed-item metadata could not be read within its schema/time limits.",
                );
                None
            }
        }
    }
}

/// A thread's latest turn by the lookup `sql` that [`HistoryDatabase`]
/// built.
fn turn_row(conn: &Connection, sql: &str, id: &str) -> rusqlite::Result<Option<TurnMeta>> {
    conn.query_row(sql, [id], |row| {
        Ok(TurnMeta {
            status: row.get(0)?,
            started: sql_timestamp(row, 1)?,
            completed: sql_timestamp(row, 2)?,
            _root_turn: row.get(3)?,
            turn_id: row.get(4)?,
        })
    })
    .optional()
}

/// A thread's latest typed item.
struct ItemMeta {
    kind: Option<String>,
    started: Option<u64>,
    completed: Option<u64>,
}

impl ItemMeta {
    fn apply(self, agent: &mut Agent) {
        // Item type is metadata only. Never fetch item_json, including
        // tool arguments, output, messages or approval/error payloads.
        agent.last_tool = match self.kind.as_deref() {
            Some(
                "commandExecution"
                | "fileChange"
                | "mcpToolCall"
                | "dynamicToolCall"
                | "webSearch"
                | "imageView"
                | "collabAgentToolCall",
            ) => self.kind,
            _ => None,
        };
        if let Some(at) = self.completed.or(self.started) {
            agent.last_activity_ms = Some(
                agent
                    .last_activity_ms
                    .map_or(at, |previous| previous.max(at)),
            );
        }
    }
}

struct TurnMeta {
    turn_id: Option<String>,
    status: Option<String>,
    started: Option<u64>,
    completed: Option<u64>,
    _root_turn: Option<String>,
}

impl TurnMeta {
    fn apply(&self, agent: &mut Agent, diagnostics: &mut Diagnostics) {
        (agent.activity, agent.activity_since_ms) = match self.status.as_deref() {
            Some("inProgress") => (Activity::Working, self.started),
            Some("completed" | "interrupted" | "failed") => (Activity::Idle, self.completed),
            _ => {
                diagnostics.info(
                    "turn-status",
                    "An unrecognized Codex turn status was preserved as unknown activity.",
                );
                (Activity::Unknown, None)
            }
        };
        agent.activity_source =
            "Codex thread_turns latest persisted status (not live token generation)".into();
        agent.last_activity_ms = self.completed.or(self.started);
    }
}

fn sql_timestamp(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    Ok(match row.get_ref(index)? {
        ValueRef::Integer(value) if value >= 0 => (value as u64).checked_mul(1000),
        ValueRef::Text(value) => std::str::from_utf8(value).ok().and_then(parse_timestamp),
        _ => None,
    })
}

fn parse_timestamp(value: &str) -> Option<u64> {
    time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .ok()
        .and_then(|t| u64::try_from(t.unix_timestamp_nanos() / 1_000_000).ok())
}

// Selective serde types intentionally have no prompt, message, tool argument,
// preview or response fields. Unknown record types/payload fields are discarded.
#[derive(Deserialize)]
struct RolloutRecord {
    timestamp: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    payload: RolloutPayload,
}

/// Rollout identity only, parsed apart from the rest of the record so drift
/// in an unrelated field cannot drop it. `id` names the thread. Since Codex
/// 0.150 the payload also carries `session_id`, the root session, which for a
/// subagent thread is its parent; it identifies the thread only when `id` is
/// absent. These stay separate fields: a serde alias rejects a payload
/// carrying both as a duplicate field, which hid every 0.150+ rollout
/// (observed 2026-11-14).
#[derive(Deserialize)]
struct IdentityRecord {
    #[serde(rename = "type")]
    kind: String,
    payload: IdentityPayload,
}

#[derive(Deserialize)]
struct IdentityPayload {
    id: Option<String>,
    session_id: Option<String>,
}

impl IdentityPayload {
    fn thread(self) -> Option<String> {
        self.id.or(self.session_id)
    }
}

// No flatten/untagged payload or serde_json::Value: unknown content is skipped
// directly by serde rather than buffered as a generic JSON object.
#[derive(Deserialize)]
struct RolloutPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    info: Option<TokenInfo>,
}

#[derive(Deserialize)]
struct TokenInfo {
    total_token_usage: Option<Tokens>,
    last_token_usage: Option<Tokens>,
    model_context_window: Option<u64>,
}
#[derive(Deserialize)]
struct Tokens {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    cache_write_input_tokens: Option<u64>,
    total_tokens: Option<u64>,
}

impl Tokens {
    fn valid(&self) -> bool {
        if let Some(input) = self.input_tokens {
            let cached = self.cached_input_tokens.unwrap_or(0);
            let written = self.cache_write_input_tokens.unwrap_or(0);
            if cached
                .checked_add(written)
                .is_none_or(|cache| cache > input)
            {
                return false;
            }
            if let (Some(output), Some(total)) = (self.output_tokens, self.total_tokens)
                && input.checked_add(output).is_none_or(|sum| sum > total)
            {
                return false;
            }
        }
        true
    }
}

/// What a rollout's bounded tail shows: its newest timestamped token reading
/// and whether a turn started or ended there. Lifecycle, model and tool state
/// come from the indexed databases, never the rollout.
#[derive(Default, Clone)]
struct RolloutReading {
    usage: Usage,
    /// Every output count of the tail that has a date, oldest first.
    totals: Vec<Total>,
    /// A turn started or ended in what was read: the thread had a prompt.
    turn: bool,
}

impl RolloutReading {
    fn observe_tokens(&mut self, info: Option<TokenInfo>, at: Option<u64>) {
        // A capacity belongs to this exact latest-call measurement. Never reuse
        // capacity or context from a different token_count, including null info.
        self.usage.context_tokens = None;
        self.usage.context_capacity = None;
        self.usage.context_capacity_source = None;
        self.usage.context_source = None;
        self.usage.context_observed_at_ms = None;
        let Some(info) = info else {
            return;
        };
        if let Some(last) = info.last_token_usage.filter(Tokens::valid)
            && at.is_some()
            && last.total_tokens.is_some()
        {
            self.usage.context_tokens = last.total_tokens;
            self.usage.context_capacity = info.model_context_window.filter(|v| *v > 0);
            self.usage.context_capacity_source = self
                .usage
                .context_capacity
                .map(|_| "Codex token_count.info.model_context_window (same reading)".into());
            self.usage.context_source =
                Some("Codex token_count.info.last_token_usage.total_tokens (latest call)".into());
            self.usage.context_observed_at_ms = at;
        }
        if let Some(tokens) = info.total_token_usage.filter(Tokens::valid) {
            self.usage.input_tokens = tokens.input_tokens;
            self.usage.output_tokens = tokens.output_tokens;
            self.usage.cache_read_tokens = tokens.cached_input_tokens;
            self.usage.cache_write_tokens = tokens.cache_write_input_tokens;
            self.usage.stored_total_tokens = tokens.total_tokens;
            self.usage.observed_at_ms = at;
            self.totals.extend(at.zip(tokens.output_tokens));
            self.usage.source =
                Some("Codex token_count cumulative snapshot (historical; best effort)".into());
        }
    }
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

/// One live session's verified rollout and its last bounded read. The identity
/// header is read once per file. A later cycle re-reads the bounded tail only
/// when the file's length or modification time changed, so an idle session costs
/// no rollout bytes and the shared byte budget reaches more sessions. A changed
/// path or file, or a shrunken file, starts over with the header.
struct RolloutCache {
    path: PathBuf,
    file: Option<u128>,
    length: u64,
    modified: Option<SystemTime>,
    /// The fold over the tail read at `length`.
    reading: RolloutReading,
    /// False when the time budget ended the fold early or the byte budget
    /// shortened the tail: never reused.
    complete: bool,
}

/// A token that changes when the rollout path names a different file.
fn file_identity(metadata: &fs::Metadata) -> Option<u128> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((u128::from(metadata.dev()) << 64) | u128::from(metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        metadata
            .created()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_nanos())
    }
}

/// Reads (or reuses) the bounded rollout reading for one session. The error
/// is a short reason for notes; coverage diagnostics are recorded here.
fn read_rollout(
    cache: &mut HashMap<String, RolloutCache>,
    path: &Path,
    id: &str,
    budget: &mut usize,
    deadline: Instant,
    diagnostics: &mut Diagnostics,
) -> Result<RolloutReading, &'static str> {
    // The reads of the rollout before this one answered.
    crate::watch::progress();
    let result = (|| -> std::io::Result<Result<RolloutReading, &'static str>> {
        // Reject devices, pipes and directories before opening a path supplied
        // by ownership discovery. Only regular metadata files are eligible.
        if !fs::metadata(path)?.is_file() {
            return Ok(Err("the rollout path is not a regular file"));
        }
        let mut file = File::open(path)?;
        // Handle metadata: a path query can report a stale size on Windows
        // while the writer keeps the file open.
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Ok(Err("the rollout path is not a regular file"));
        }
        let length = metadata.len();
        let modified = metadata.modified().ok();
        let identity = file_identity(&metadata);
        if cache
            .get(id)
            .is_some_and(|c| c.path != path || c.file != identity || length < c.length)
        {
            cache.remove(id);
        }
        if let Some(cached) = cache.get(id)
            && cached.complete
            && cached.length == length
            && cached.modified == modified
        {
            return Ok(Ok(cached.reading.clone()));
        }
        if *budget < MAX_ROLLOUT_HEADER || Instant::now() >= deadline {
            diagnostics.warn(
                "rollout-budget",
                "Codex rollout telemetry byte/time budget reached; coverage is incomplete.",
            );
            return Ok(Err(
                "the rollout byte/time budget for this cycle was reached",
            ));
        }
        if !cache.contains_key(id)
            && let Err(reason) = read_header(&mut file, id, budget, diagnostics)?
        {
            return Ok(Err(reason));
        }
        // A tail the byte budget shortened can miss a reading that a full tail
        // holds, so it is not reused once more budget is available.
        let full_window =
            MAX_ROLLOUT_TAIL.min(*budget) as u64 >= length.min(MAX_ROLLOUT_TAIL as u64);
        let (reading, reached_end) = read_tail(&mut file, length, budget, deadline, diagnostics)?;
        cache.insert(
            id.to_owned(),
            RolloutCache {
                path: path.to_owned(),
                file: identity,
                length,
                modified,
                reading: reading.clone(),
                complete: reached_end && full_window,
            },
        );
        if !reached_end {
            // A partial fold can miss the newest reading; it is never current.
            return Ok(Err("the time budget ended the rollout read early"));
        }
        Ok(Ok(reading))
    })();
    match result {
        Ok(read) => read,
        Err(_) => {
            cache.remove(id);
            diagnostics.warn(
                "rollout-read",
                "A Codex rollout could not be read; its telemetry remains unknown.",
            );
            Err("the rollout could not be read")
        }
    }
}

/// Verifies the rollout's session identity from its bounded header.
fn read_header(
    file: &mut File,
    id: &str,
    budget: &mut usize,
    diagnostics: &mut Diagnostics,
) -> std::io::Result<Result<(), &'static str>> {
    let mut header = Vec::new();
    file.by_ref()
        .take(MAX_ROLLOUT_HEADER as u64)
        .read_to_end(&mut header)?;
    *budget = budget.saturating_sub(header.len());
    let identity = header
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty() && line.len() <= MAX_ROLLOUT_LINE)
        .find_map(|line| {
            serde_json::from_slice::<IdentityRecord>(line)
                .ok()
                .filter(|record| record.kind == "session_meta")
                .map(|record| record.payload)
        });
    let Some(identity) = identity else {
        diagnostics.warn(
            "rollout-identity",
            "A Codex rollout has no readable bounded session identity; it was ignored.",
        );
        return Ok(Err(
            "the rollout has no readable session identity in its bounded header",
        ));
    };
    if identity.thread().as_deref() != Some(id) {
        diagnostics.warn(
            "rollout-mismatch",
            "A Codex rollout identity differs from its verified owner; it was ignored.",
        );
        return Ok(Err("the rollout identity differs from the verified owner"));
    }
    Ok(Ok(()))
}

/// Folds the token readings and turn events of the bounded tail ending at
/// `length`. Cumulative counters replace prior snapshots, including
/// duplicate/forked historical records.
fn read_tail(
    file: &mut File,
    length: u64,
    budget: &mut usize,
    deadline: Instant,
    diagnostics: &mut Diagnostics,
) -> std::io::Result<(RolloutReading, bool)> {
    let mut reading = RolloutReading::default();
    let tail_size = MAX_ROLLOUT_TAIL.min(*budget);
    let start = length.saturating_sub(tail_size as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    // Stop at the measured length; later appends belong to the next cycle.
    file.take(length - start).read_to_end(&mut tail)?;
    *budget = budget.saturating_sub(tail.len());
    let skip = usize::from(start > 0);
    let mut complete = true;
    for line in tail.split(|b| *b == b'\n').skip(skip) {
        if Instant::now() >= deadline {
            diagnostics.warn(
                "rollout-budget",
                "Codex rollout telemetry byte/time budget reached; coverage is incomplete.",
            );
            complete = false;
            break;
        }
        // Rollouts interleave large content records; only token readings and
        // turn events are needed, so others are not parsed at all.
        if line.is_empty() || (!mentions_token_count(line) && !mentions_turn(line)) {
            continue;
        }
        if line.len() > MAX_ROLLOUT_LINE {
            diagnostics.info(
                "rollout-line",
                "Oversized Codex rollout records were skipped.",
            );
            continue;
        }
        let Ok(record) = serde_json::from_slice::<RolloutRecord>(line) else {
            diagnostics.info(
                "rollout-malformed",
                "Unrecognized or incomplete Codex rollout records were skipped.",
            );
            continue;
        };
        if record.kind != "event_msg" {
            continue;
        }
        let kind = record.payload.kind.as_deref();
        if kind.is_some_and(turn_event) {
            reading.turn = true;
        }
        // The turn-start guard is applied when the reading is used, so a
        // cached reading is checked against the current turn.
        let at = record.timestamp.as_deref().and_then(parse_timestamp);
        if kind == Some("token_count") && at.is_some() {
            reading.observe_tokens(record.payload.info, at);
        }
    }
    if start > 0 {
        diagnostics.info(
            "rollout-tail",
            "Codex rollout telemetry uses a bounded historical tail; earlier telemetry can be unavailable.",
        );
    }
    Ok((reading, complete))
}

fn mentions_token_count(line: &[u8]) -> bool {
    const NEEDLE: &[u8] = b"\"token_count\"";
    line.windows(NEEDLE.len()).any(|window| window == NEEDLE)
}

/// The `event_msg` kinds that a turn of the thread writes as it starts or
/// ends.
const TURN_EVENTS: [&str; 5] = [
    "task_started",
    "turn_started",
    "task_complete",
    "turn_complete",
    "turn_aborted",
];

fn turn_event(kind: &str) -> bool {
    TURN_EVENTS.contains(&kind)
}

fn mentions_turn(line: &[u8]) -> bool {
    TURN_EVENTS.iter().any(|kind| {
        line.windows(kind.len() + 2).any(|window| {
            window[0] == b'"'
                && window[window.len() - 1] == b'"'
                && &window[1..window.len() - 1] == kind.as_bytes()
        })
    })
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "the tests write the provider's databases"
)]
mod tests {
    use super::*;
    use crate::model::ProcessKey;
    use rusqlite::params;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use tempfile::TempDir;

    type Hook = Box<dyn FnMut(&Path)>;

    thread_local! {
        static BEFORE_READ: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// Called before each read of a Codex database.
    pub(super) fn before_read(path: &Path) {
        let Some(mut hook) = BEFORE_READ.with(|hook| hook.borrow_mut().take()) else {
            return;
        };
        hook(path);
        BEFORE_READ.with(|slot| *slot.borrow_mut() = Some(hook));
    }

    /// A pass over `ids` that runs `disturb` once, before its `at`-th read
    /// of the history database, counted from 0, with the number of reads it
    /// made of that database.
    fn collect_disturbed(
        fixture: &Fixture,
        ids: &[&str],
        at: usize,
        disturb: impl FnOnce(&Path) + 'static,
    ) -> (ProviderResult, usize) {
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                BEFORE_READ.with(|hook| *hook.borrow_mut() = None);
            }
        }
        let count = Rc::new(Cell::new(0));
        let counter = Rc::clone(&count);
        let mut disturb = Some(disturb);
        let history = fixture.home.path.join("thread_history_1.sqlite");
        BEFORE_READ.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |path: &Path| {
                if path != history {
                    return;
                }
                if counter.get() == at
                    && let Some(disturb) = disturb.take()
                {
                    disturb(path);
                }
                counter.set(counter.get() + 1);
            }))
        });
        let _clear = Clear;
        let result = fixture.collect(ids);
        (result, count.get())
    }

    struct Fixture {
        _temp: TempDir,
        home: Home,
        state: Connection,
        history: Connection,
        process: ProcessInfo,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = TempDir::new().unwrap();
            let home = Home {
                label: "synthetic".into(),
                path: temp.path().into(),
                origin: crate::model::Origin::Named,
            };
            let state = database::fixture(home.path.join("state_5.sqlite"));
            state
                .execute_batch(
                    "CREATE TABLE threads (
                    id TEXT PRIMARY KEY, cwd TEXT, source TEXT, agent_path TEXT,
                    agent_nickname TEXT, agent_role TEXT, model TEXT, model_provider TEXT,
                    reasoning_effort TEXT, cli_version TEXT, history_mode TEXT, tokens_used INTEGER,
                    updated_at_ms INTEGER, rollout_path TEXT,
                    title TEXT, first_user_message TEXT
                );
                CREATE TABLE thread_spawn_edges (
                    child_thread_id TEXT PRIMARY KEY, parent_thread_id TEXT, status TEXT
                );",
                )
                .unwrap();
            let history = database::fixture(home.path.join("thread_history_1.sqlite"));
            history.execute_batch(
                "CREATE TABLE thread_turns (
                    thread_id TEXT, turn_id TEXT, rollout_ordinal INTEGER, status TEXT,
                    started_at INTEGER, completed_at INTEGER, root_turn_id TEXT,
                    error_json TEXT, preview TEXT,
                    PRIMARY KEY(thread_id,turn_id)
                );
                CREATE INDEX idx_thread_turns_page ON thread_turns(thread_id,rollout_ordinal);
                CREATE TABLE thread_items (
                    thread_id TEXT, turn_id TEXT, item_id TEXT, rollout_ordinal INTEGER,
                    item_type TEXT, updated_at_ordinal INTEGER, started_at_ms INTEGER,
                    completed_at_ms INTEGER, item_json TEXT,
                    PRIMARY KEY(thread_id,turn_id,item_id)
                );
                CREATE INDEX idx_thread_items_updated_page ON thread_items(thread_id,updated_at_ordinal);"
            ).unwrap();
            Self {
                _temp: temp,
                home,
                state,
                history,
                process: process(),
            }
        }

        fn thread(&self, id: &str) {
            self.state.execute(
                "INSERT INTO threads (id,cwd,source,agent_nickname,agent_role,model,model_provider,reasoning_effort,cli_version,history_mode,tokens_used,updated_at_ms,title,first_user_message)
                 VALUES (?1,'/synthetic/project','appServer','Synthetic agent','worker','synthetic-model','synthetic-provider','high','0.167.1','paginated',987654,1794378000000,'Synthetic title','PRIVATE CONTENT SENTINEL')",
                [id],
            ).unwrap();
        }

        fn turn(&self, id: &str, ordinal: i64, status: &str) {
            self.history.execute(
                "INSERT INTO thread_turns (thread_id,turn_id,rollout_ordinal,status,started_at,completed_at,root_turn_id,error_json,preview)
                 VALUES (?1,?2,?3,?4,1794378000,?5,'synthetic-root','PRIVATE CONTENT SENTINEL','PRIVATE CONTENT SENTINEL')",
                params![id, format!("turn-{ordinal}"), ordinal, status, (status != "inProgress").then_some(1794378600_i64)],
            ).unwrap();
        }

        fn owner(&self, id: &str) -> SessionOwner {
            SessionOwner {
                session_id: id.into(),
                owner: self.process.key,
                evidence: "synthetic exact writer ownership".into(),
                rollout_path: None,
            }
        }

        fn collect(&self, ids: &[&str]) -> ProviderResult {
            let owners: Vec<_> = ids.iter().map(|id| self.owner(id)).collect();
            CodexCollector::new().collect(&self.home, std::slice::from_ref(&self.process), &owners)
        }
    }

    fn process() -> ProcessInfo {
        ProcessInfo {
            key: ProcessKey {
                pid: 4242,
                started: 123456,
            },
            parent_pid: None,
            launcher: None,
            executable: PathBuf::from("synthetic-codex"),
            args: vec![],
            cwd: None,
            started_at_ms: 1794377000000,
            start_uncertainty_ms: 0,
            cpu_percent: None,
            rss_bytes: 4096,
            suspended: false,
            provider_home: None,
        }
    }

    #[test]
    fn retained_completed_writer_is_loaded_idle_not_working() {
        let fixture = Fixture::new();
        fixture.thread("session");
        fixture.turn("session", 1, "inProgress");
        fixture.turn("session", 2, "completed");
        let result = fixture.collect(&["session"]);
        assert_eq!(result.agents.len(), 1);
        let agent = &result.agents[0];
        assert_eq!(agent.activity, Activity::Idle);
        assert_eq!(agent.last_activity_ms, Some(1794378600000));
        assert_eq!(agent.model.as_deref(), Some("synthetic-model"));
        assert!(agent.activity_source.contains("persisted"));
        assert!(
            !serde_json::to_string(&agent)
                .unwrap()
                .contains("PRIVATE CONTENT SENTINEL")
        );
    }

    #[test]
    fn stale_in_progress_rows_and_open_spawn_edges_create_no_agents() {
        let fixture = Fixture::new();
        fixture.thread("ghost-parent");
        fixture.thread("ghost-child");
        fixture.turn("ghost-child", 1, "inProgress");
        fixture
            .state
            .execute(
                "INSERT INTO thread_spawn_edges VALUES ('ghost-child','ghost-parent','open')",
                [],
            )
            .unwrap();
        assert!(fixture.collect(&[]).agents.is_empty());
        let result = fixture.collect(&["ghost-child"]);
        assert_eq!(result.agents.len(), 1);
        assert_eq!(result.agents[0].activity, Activity::Working);
        assert_eq!(result.agents[0].parent_id, None);
        assert!(
            result.agents[0]
                .notes
                .iter()
                .any(|n| n.contains("collected live"))
        );
    }

    #[test]
    fn a_child_thread_without_its_parent_row_cannot_be_killed() {
        let fixture = Fixture::new();
        fixture.thread("absent-parent");
        fixture.thread("lone-child");
        fixture
            .state
            .execute(
                "INSERT INTO thread_spawn_edges VALUES ('lone-child','absent-parent','closed')",
                [],
            )
            .unwrap();
        // The parent thread is not collected, so the child is the only row
        // in its Codex CLI process.
        let result = fixture.collect(&["lone-child"]);
        assert_eq!(result.agents.len(), 1);
        let child = result.agents[0].id.clone();
        assert_eq!(result.agents[0].parent_id, None);
        assert_eq!(result.unobserved_parents, std::slice::from_ref(&child));
        // The collector's handling of a Codex result.
        let mut snapshot = crate::model::Snapshot::empty();
        snapshot.agents = result.agents;
        snapshot
            .unobserved_parents
            .extend(result.unobserved_parents);
        snapshot.owners.insert(
            fixture.process.key,
            crate::model::OwnerProcess::cli(Provider::Codex),
        );
        assert!(matches!(
            crate::kill::check_row(&snapshot, &child, &[]),
            Err(crate::kill::Refusal::Unverified(why, _)) if why.contains("parent")
        ));
        let pid = fixture.process.key.pid.to_string();
        assert!(crate::kill::resolve(&snapshot, &pid, &[]).is_err());
    }

    /// Codex 0.171.0 writes a thread's row and its turn with the first
    /// prompt, and a child thread exists because of one: each alone shows a
    /// prompt, and a thread with none of them shows none.
    #[test]
    fn a_thread_row_a_turn_or_a_spawn_edge_shows_a_prompt() {
        let seen = |setup: &dyn Fn(&Fixture)| {
            let fixture = Fixture::new();
            setup(&fixture);
            fixture.collect(&["solo"]).agents[0].prompt == Prompt::Seen
        };
        assert!(!seen(&|_| {}));
        assert!(seen(&|f| f.thread("solo")));
        assert!(seen(&|f| f.turn("solo", 1, "inProgress")));
        for parent in [Some("parent"), None] {
            assert!(seen(&|f| {
                f.state
                    .execute(
                        "INSERT INTO thread_spawn_edges VALUES ('solo', ?1, 'open')",
                        [parent],
                    )
                    .unwrap();
            }));
        }
    }

    /// The rows and decisions of a result after the collector settled which
    /// sessions showed a prompt.
    fn settled(result: ProviderResult) -> (Vec<Agent>, Vec<Verdict>) {
        let mut snapshot = crate::model::Snapshot::empty();
        snapshot.agents = result.agents;
        let mut verdicts = result.verdicts;
        crate::collector::History::default().settle(&mut snapshot, &mut verdicts);
        (snapshot.agents, verdicts)
    }

    /// A thread with no prompt seen explains each source: what it showed,
    /// why it was not read, or that it was not looked at. A lookup that
    /// could not be made is not one that found nothing.
    #[test]
    fn a_thread_with_no_prompt_seen_names_what_each_source_showed() {
        let fixture = Fixture::new();
        let (rows, verdicts) = settled(fixture.collect(&["solo"]));
        assert!(rows.is_empty());
        let details = &verdicts
            .iter()
            .find(|v| v.reason == crate::model::NO_PROMPT_SEEN)
            .unwrap()
            .details;
        assert_eq!(
            details[1..],
            [
                "state database: shows no thread row or spawn edge",
                "turn history: shows no turn",
                "rollout: not read (no rollout path is known)",
            ]
        );
        fixture
            .history
            .execute_batch("DROP TABLE thread_turns")
            .unwrap();
        fixture
            .state
            .execute_batch("DROP TABLE thread_spawn_edges")
            .unwrap();
        let result = fixture.collect(&["solo"]);
        assert_eq!(
            result.agents[0].prompt,
            Prompt::NotSeen(vec![
                "state database: not read (its lookup could not be made)".into(),
                "turn history: not read (its lookup could not be made)".into(),
                "rollout: not read (no rollout path is known)".into(),
            ])
        );
    }

    /// A turn in the thread's identity-checked rollout shows a prompt also
    /// where the home's databases were read and hold no row of the thread.
    #[test]
    fn a_turn_in_the_rollout_shows_a_prompt_beside_databases_without_the_thread() {
        let fixture = Fixture::new();
        let path = fixture.home.path.join("synthetic-solo.jsonl");
        let owner = SessionOwner {
            rollout_path: Some(path.clone()),
            ..fixture.owner("solo")
        };
        let prompt = |rollout: &str| {
            fs::write(&path, rollout).unwrap();
            CodexCollector::new()
                .collect(
                    &fixture.home,
                    std::slice::from_ref(&fixture.process),
                    std::slice::from_ref(&owner),
                )
                .agents[0]
                .prompt
                .clone()
        };
        let header = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"solo\",\"source\":\"cli\"}}
";
        assert_eq!(
            prompt(header),
            Prompt::NotSeen(vec![
                "state database: shows no thread row or spawn edge".into(),
                "turn history: shows no turn".into(),
                "rollout: shows no turn in what was read".into(),
            ])
        );
        let turn = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}
";
        assert_eq!(prompt(&format!("{header}{turn}")), Prompt::Seen);
        // Another thread's rollout shows nothing of this one.
        let other = header.replace("solo", "other");
        assert!(matches!(
            prompt(&format!("{other}{turn}")),
            Prompt::NotSeen(why) if why[2].starts_with("rollout: not read")
        ));
    }

    /// A spawn edge that names no parent shows a prompt, and leaves the
    /// parent unknown, so kill refuses the thread.
    #[test]
    fn a_spawn_edge_without_a_parent_leaves_the_parent_unchecked() {
        let fixture = Fixture::new();
        fixture.thread("solo");
        fixture
            .state
            .execute_batch("INSERT INTO thread_spawn_edges VALUES ('solo', NULL, 'open')")
            .unwrap();
        let result = fixture.collect(&["solo"]);
        assert_eq!(result.agents[0].prompt, Prompt::Seen);
        assert!(refused_as_unchecked(&kill_check(result)));
    }

    /// Apply the collector's handling of a Codex result, treating the test
    /// processes as CLI instances.
    fn cli_snapshot(result: ProviderResult) -> crate::model::Snapshot {
        let mut snapshot = crate::model::Snapshot::empty();
        crate::collector::absorb(&mut snapshot, &mut Vec::new(), "synthetic".into(), result);
        for agent in &snapshot.agents {
            snapshot.owners.insert(
                agent.owner,
                crate::model::OwnerProcess::cli(Provider::Codex),
            );
        }
        snapshot
    }

    fn kill_check(result: ProviderResult) -> Result<crate::kill::Target, crate::kill::Refusal> {
        let snapshot = cli_snapshot(result);
        assert_eq!(snapshot.agents.len(), 1);
        crate::kill::check_row(&snapshot, &snapshot.agents[0].id, &[])
    }

    fn check_session(
        snapshot: &crate::model::Snapshot,
        session_id: &str,
    ) -> Result<crate::kill::Target, crate::kill::Refusal> {
        let row = snapshot
            .agents
            .iter()
            .find(|a| a.conversation.session_id == session_id)
            .unwrap();
        crate::kill::check_row(snapshot, &row.id, &[])
    }

    #[test]
    fn an_omitted_session_keeps_only_its_process_from_being_ended() {
        let fixture = Fixture::new();
        fixture.thread(ROOT);
        fixture.thread("other");
        let mut other = process();
        other.key.pid += 1;
        let mut filler = process();
        filler.key.pid += 2;
        let mut owners = vec![fixture.owner(ROOT), fixture.owner("other")];
        owners[1].owner = other.key;
        owners.extend((2..MAX_SESSIONS).map(|n| SessionOwner {
            owner: filler.key,
            ..fixture.owner(&format!("filler-{n}"))
        }));
        owners.push(fixture.owner(CHILD));
        let offered = kill_check(fixture.collect(&[ROOT])).unwrap();
        let result = CodexCollector::new().collect(
            &fixture.home,
            &[fixture.process.clone(), other, filler],
            &owners,
        );
        let snapshot = cli_snapshot(result);
        assert_eq!(snapshot.agents.len(), MAX_SESSIONS);
        assert!(check_session(&snapshot, "other").is_ok());
        assert!(matches!(
            crate::kill::check_row(&snapshot, &offered.row_id, &[]),
            Err(crate::kill::Refusal::Unverified(why, _)) if why.contains("ownership")
        ));
        assert!(crate::kill::still_stands(&offered, &snapshot, &[]).is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn an_unreadable_home_vetoes_an_otherwise_single_session() {
        let mut fixture = Fixture::new();
        fixture.thread(ROOT);
        let locks = fixture.home.path.join("thread-writer-locks");
        fs::create_dir(&locks).unwrap();
        let file = locks.join(format!("{ROOT}.lock"));
        fs::write(&file, "").unwrap();
        let holder = crate::platform::tests::Holder::start(&[&file]);
        fixture.process.key = holder.key();
        fixture.process.executable = "codex".into();
        // A bad path forces the native scan to fail after home discovery,
        // without relying on filesystem permissions or a scheduling race.
        let unreadable = Home {
            path: fixture.home.path.join("unreadable\0"),
            ..fixture.home.clone()
        };
        let homes = crate::homes::PassHomes {
            read: vec![fixture.home.clone(), unreadable],
            ..Default::default()
        };
        let mut results = crate::providers::Sessions::collect(
            &mut CodexCollector::new(),
            &homes,
            std::slice::from_mut(&mut fixture.process),
            &Default::default(),
            &AtomicBool::new(false),
        );
        let (home, gap) = results.pop().unwrap();
        assert!(gap.agents.is_empty());
        let mut snapshot = cli_snapshot(results.pop().unwrap().1);
        let offered = check_session(&snapshot, ROOT).unwrap();
        crate::collector::absorb(&mut snapshot, &mut Vec::new(), home, gap);
        assert!(matches!(
            crate::kill::check_row(&snapshot, &offered.row_id, &[]),
            Err(crate::kill::Refusal::Unverified(why, _)) if why.contains("ownership")
        ));
    }

    #[test]
    fn beyond_the_owner_input_cap_only_codex_processes_are_uncertain() {
        let mut fixture = Fixture::new();
        fixture.thread(ROOT);
        fixture.process.executable = "codex".into();
        let mut other = process();
        other.executable = "claude".into();
        other.key.pid += 1;
        let mut owners = vec![fixture.owner(ROOT); MAX_HOME_ENTRIES];
        owners.push(fixture.owner(CHILD));
        let result = CodexCollector::new().collect(
            &fixture.home,
            &[fixture.process.clone(), other],
            &owners,
        );
        assert_eq!(result.unchecked_owners, [fixture.process.key].into());
    }

    #[test]
    fn repeated_ownership_is_safe_only_for_the_same_process() {
        let fixture = Fixture::new();
        fixture.thread(ROOT);
        fixture.thread(CHILD);
        assert!(kill_check(fixture.collect(&[ROOT, ROOT])).is_ok());
        let mut other = process();
        other.key.pid += 1;
        let mut owners = [
            fixture.owner(ROOT),
            fixture.owner(ROOT),
            fixture.owner(CHILD),
        ];
        owners[1].owner = other.key;
        owners[2].owner = other.key;
        let result = CodexCollector::new().collect(
            &fixture.home,
            &[fixture.process.clone(), other],
            &owners,
        );
        let snapshot = cli_snapshot(result);
        assert!(check_session(&snapshot, ROOT).is_ok());
        assert!(matches!(
            check_session(&snapshot, CHILD),
            Err(crate::kill::Refusal::Unverified(why, _)) if why.contains("ownership")
        ));
    }

    fn refused_as_unchecked(check: &Result<crate::kill::Target, crate::kill::Refusal>) -> bool {
        matches!(
            check,
            Err(crate::kill::Refusal::Unverified(why, _)) if why.contains("could not be checked")
        )
    }

    #[test]
    fn an_unavailable_parent_read_keeps_a_lone_thread_from_being_killed() {
        // A healthy root whose parent lookup succeeded stays killable.
        let fixture = Fixture::new();
        fixture.thread("solo");
        let healthy = fixture.collect(&["solo"]);
        assert!(healthy.unchecked_parents.is_empty());
        assert!(kill_check(healthy).is_ok());

        // A thread row marked as a subagent, with no spawn edge.
        for source in ["subagent", r#"{"subagent":{"thread_spawn":{}}}"#] {
            let fixture = Fixture::new();
            fixture.thread("solo");
            fixture
                .state
                .execute("UPDATE threads SET source = ?1", [source])
                .unwrap();
            let check = kill_check(fixture.collect(&["solo"]));
            assert!(refused_as_unchecked(&check), "{source}: {check:?}");
        }

        // The thread row's source is not known: it is absent, or the
        // threads table has no indexed lookup and so was not read.
        let fixture = Fixture::new();
        fixture.thread("solo");
        fixture
            .state
            .execute_batch("UPDATE threads SET source = NULL")
            .unwrap();
        let check = kill_check(fixture.collect(&["solo"]));
        assert!(refused_as_unchecked(&check), "{check:?}");
        let fixture = Fixture::new();
        fixture.thread("solo");
        fixture
            .state
            .execute_batch(
                "UPDATE threads SET source = 'subagent';
                ALTER TABLE threads RENAME TO synthetic_threads;
                CREATE TABLE threads AS SELECT * FROM synthetic_threads;",
            )
            .unwrap();
        let check = kill_check(fixture.collect(&["solo"]));
        assert!(refused_as_unchecked(&check), "{check:?}");

        // The state database has no parent lookup.
        let fixture = Fixture::new();
        fixture.thread("solo");
        fixture
            .state
            .execute_batch("DROP TABLE thread_spawn_edges")
            .unwrap();
        let check = kill_check(fixture.collect(&["solo"]));
        assert!(refused_as_unchecked(&check), "{check:?}");

        // The parent query fails at run time.
        let fixture = Fixture::new();
        fixture.thread("solo");
        fixture
            .state
            .execute_batch(
                "DROP TABLE thread_spawn_edges;
                CREATE TABLE synthetic_edges (child_thread_id TEXT PRIMARY KEY, parent_thread_id TEXT);
                CREATE VIEW thread_spawn_edges AS SELECT child_thread_id,
                    json_extract(parent_thread_id,'$.id') AS parent_thread_id FROM synthetic_edges;
                INSERT INTO synthetic_edges VALUES ('solo','synthetic malformed json');",
            )
            .unwrap();
        let result = fixture.collect(&["solo"]);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("parent metadata could not be read"))
        );
        let check = kill_check(result);
        assert!(refused_as_unchecked(&check), "{check:?}");

        // The newest state database cannot be opened.
        let fixture = Fixture::new();
        fixture.thread("solo");
        fs::write(
            fixture.home.path.join("state_6.sqlite"),
            b"synthetic invalid SQLite",
        )
        .unwrap();
        let check = kill_check(fixture.collect(&["solo"]));
        assert!(refused_as_unchecked(&check), "{check:?}");
    }

    /// A warm pass whose one owner started before the deadline and met it
    /// in its rollout read is incomplete.
    #[test]
    fn a_rollout_read_that_meets_the_deadline_leaves_a_warm_pass_incomplete() {
        let temp = TempDir::new().unwrap();
        let home = Home {
            label: "synthetic".into(),
            path: temp.path().into(),
            origin: crate::model::Origin::Named,
        };
        let path = home.path.join("synthetic.jsonl");
        let process = process();
        let owner = SessionOwner {
            session_id: "session".into(),
            owner: process.key,
            evidence: "synthetic exact open file".into(),
            rollout_path: Some(path.clone()),
        };
        let header =
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session\",\"source\":\"cli\"}}\n";
        let event = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n";
        fs::write(&path, format!("{header}{event}")).unwrap();
        let mut collector = CodexCollector::new();
        let warm = collector.collect(
            &home,
            std::slice::from_ref(&process),
            std::slice::from_ref(&owner),
        );
        assert!(!warm.incomplete);
        // Grown by a tail that takes far longer to read than the budget,
        // which the owner's start is well within.
        let mut tail = String::from(header);
        while tail.len() < MAX_ROLLOUT_TAIL {
            tail.push_str(event);
        }
        fs::write(&path, tail).unwrap();
        collector.budget = Some(Duration::from_millis(2));
        let result = collector.collect(
            &home,
            std::slice::from_ref(&process),
            std::slice::from_ref(&owner),
        );
        assert_eq!(result.agents.len(), 1);
        assert!(result.incomplete, "{:?}", result.diagnostics);
    }

    #[test]
    fn a_skipped_parent_read_keeps_a_lone_thread_from_being_killed() {
        // The time budget ran out before the row's metadata was read.
        let fixture = Fixture::new();
        fixture.thread("solo");
        let mut collector = CodexCollector::new();
        collector.budget = Some(Duration::ZERO);
        let result = collector.collect(
            &fixture.home,
            std::slice::from_ref(&fixture.process),
            &[fixture.owner("solo")],
        );
        assert!(
            result.agents[0]
                .notes
                .iter()
                .any(|n| n.contains("time budget"))
        );
        let check = kill_check(result);
        assert!(refused_as_unchecked(&check), "{check:?}");
    }

    #[test]
    fn hierarchy_uses_only_live_owners_in_same_home_and_ignores_edge_status() {
        let fixture = Fixture::new();
        fixture.thread("parent");
        fixture.thread("child");
        fixture
            .state
            .execute(
                "INSERT INTO thread_spawn_edges VALUES ('child','parent','closed')",
                [],
            )
            .unwrap();
        let result = fixture.collect(&["parent", "child"]);
        let (parent, child) = (&result.agents[0], &result.agents[1]);
        assert_eq!(child.parent_id.as_deref(), Some(parent.id.as_str()));
        // A child thread is its own conversation, linked by row ID.
        assert_eq!(parent.conversation.session_id, "parent");
        assert_eq!(child.conversation.session_id, "child");
        assert_eq!(child.kind, RowKind::Session);
        assert_eq!(child.child_id, None);
        let home_id = fixture.home.id(Provider::Codex);
        for agent in [parent, child] {
            assert_eq!(agent.home_id, home_id);
            assert_eq!(agent.conversation.home_id, home_id);
            assert_eq!(agent.conversation.provider, Provider::Codex);
        }
        assert_ne!(parent.id, child.id);
        assert_eq!(
            fixture.collect(&["parent", "child"]).agents[1].id,
            child.id,
            "row IDs are stable across collections"
        );
        let schemas = crate::wire::schema_check::Schemas::load();
        for agent in [parent, child] {
            let value = serde_json::to_value(agent).unwrap();
            schemas.assert_valid(crate::wire::schema_check::SNAPSHOT, Some("Agent"), &value);
        }
        fixture
            .state
            .execute(
                "INSERT INTO thread_spawn_edges VALUES ('parent','child','open')",
                [],
            )
            .unwrap();
        let cyclic = fixture.collect(&["parent", "child"]);
        assert!(cyclic.agents.iter().all(|agent| agent.parent_id.is_none()));
    }

    #[test]
    fn stored_tokens_are_never_context_or_request_tokens() {
        let fixture = Fixture::new();
        fixture.thread("session");
        let result = fixture.collect(&["session"]);
        let agent = &result.agents[0];
        assert_eq!(agent.activity, Activity::Unknown);
        assert_eq!(agent.usage.stored_total_tokens, Some(987654));
        assert_eq!(agent.usage.observed_at_ms, Some(1794378000000));
        assert_eq!(agent.usage.context_tokens, None);
        assert_eq!(agent.usage.context_capacity, None);
        assert_eq!(agent.usage.input_tokens, None);
        assert_eq!(agent.usage.output_tokens, None);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("no supported context token columns"))
        );
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("pending-approval"))
        );
    }

    #[test]
    fn readable_names_are_bounded_clean_display_metadata_only() {
        let fixture = Fixture::new();
        fixture.thread("session");
        fixture.state.execute_batch("ALTER TABLE threads ADD COLUMN name TEXT; ALTER TABLE threads ADD COLUMN agent_type TEXT;").unwrap();
        let cases = [
            (
                Some(" \u{1b}Named\n thread\u{202e} "),
                Some("Title"),
                Some("Nickname"),
                "/synthetic/project",
                "Named thread",
            ),
            (
                Some("\n"),
                Some("Readable title"),
                Some("Nickname"),
                "/synthetic/project",
                "Readable title",
            ),
            (
                None,
                Some(" "),
                Some("Nickname"),
                "/synthetic/project",
                "Nickname",
            ),
            (None, None, None, "C:\\synthetic\\project\\", "project"),
            (None, None, None, "/", "Codex session"),
        ];
        for (name, title, nickname, cwd, expected) in cases {
            fixture.state.execute("UPDATE threads SET name=?1,title=?2,agent_nickname=?3,cwd=?4,agent_type='reviewer'", params![name, title, nickname, cwd]).unwrap();
            let result = fixture.collect(&["session"]);
            let agent = &result.agents[0];
            assert_eq!(agent.name, expected);
            assert_eq!(agent.version.as_deref(), Some("0.167.1"));
            assert_eq!(agent.agent_type.as_deref(), Some("reviewer"));
            assert!(
                !serde_json::to_string(agent)
                    .unwrap()
                    .contains("PRIVATE CONTENT SENTINEL")
            );
        }
        fixture
            .state
            .execute("UPDATE threads SET name=?1", ["🦎".repeat(200)])
            .unwrap();
        assert!(fixture.collect(&["session"]).agents[0].name.len() <= 128);
        let mut diagnostics = Diagnostics::new(&fixture.home);
        let empty = Connection::open_in_memory().unwrap();
        assert!(
            StateDatabase::new(&empty, &mut diagnostics)
                .thread_sql
                .is_none()
        );
        let sql = read_database(
            &fixture.home.path.join("state_5.sqlite"),
            Instant::now() + COLLECTION_BUDGET,
            &mut diagnostics,
            "test",
            |conn, diagnostics| StateDatabase::new(conn, diagnostics).thread_sql,
        )
        .flatten()
        .unwrap();
        assert!(!sql.contains("first_user_message"));
        assert!(!sql.contains("preview"));
        assert!(!sql.contains("SELECT *"));
    }

    fn rollout_with_tokens(at: &str, last: u64, cumulative_output: u64) -> String {
        format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"session\",\"history_mode\":\"native_paginated\",\"base_instructions\":\"PRIVATE CONTENT SENTINEL\"}}}}\n{}",
            token_line(at, last, cumulative_output)
        )
    }

    fn token_line(at: &str, last: u64, cumulative_output: u64) -> String {
        format!(
            "{{\"timestamp\":\"{at}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"total_tokens\":{last}}},\"total_token_usage\":{{\"total_tokens\":999999,\"output_tokens\":{cumulative_output}}},\"model_context_window\":200000}},\"content\":\"PRIVATE CONTENT SENTINEL\"}}}}\n"
        )
    }

    fn append(path: &Path, text: &str) {
        use std::io::Write;
        fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    #[test]
    fn native_context_requires_latest_turn_start_and_reading_timestamp() {
        let fixture = Fixture::new();
        fixture.thread("session");
        fixture.turn("session", 1, "completed");
        let path = fixture.home.path.join("native.jsonl");
        fixture
            .state
            .execute(
                "UPDATE threads SET rollout_path=?1",
                [path.to_str().unwrap()],
            )
            .unwrap();
        for at in ["2026-11-11T06:19:59Z", "invalid", ""] {
            fs::write(&path, rollout_with_tokens(at, 33000, 500)).unwrap();
            let agent = &fixture.collect(&["session"]).agents[0];
            assert_eq!(agent.activity, Activity::Idle);
            assert_eq!(agent.usage.context_tokens, None);
            assert_eq!(agent.usage.output_tokens, None);
            assert!(
                agent
                    .notes
                    .iter()
                    .any(|n| n.contains("Native context unknown"))
            );
        }
        fs::write(
            &path,
            rollout_with_tokens("2026-11-11T06:20:00Z", 33000, 500),
        )
        .unwrap();
        let fresh = fixture.collect(&["session"]);
        assert_eq!(fresh.agents[0].usage.context_tokens, Some(33000));
        assert_eq!(fresh.agents[0].usage.context_capacity, Some(200000));
        assert_eq!(
            fresh.agents[0].usage.context_observed_at_ms,
            Some(1794378000000)
        );
        assert_eq!(fresh.agents[0].usage.output_since_start, Some(0));
        assert_eq!(fresh.agents[0].activity, Activity::Idle);
        assert!(
            !serde_json::to_string(&fresh.agents[0])
                .unwrap()
                .contains("PRIVATE CONTENT SENTINEL")
        );
        fixture
            .history
            .execute("UPDATE thread_turns SET started_at=1794378001", [])
            .unwrap();
        assert_eq!(
            fixture.collect(&["session"]).agents[0].usage.context_tokens,
            None
        );
        fixture
            .history
            .execute("UPDATE thread_turns SET started_at=NULL", [])
            .unwrap();
        assert_eq!(
            fixture.collect(&["session"]).agents[0].usage.context_tokens,
            None
        );
    }

    #[test]
    fn native_output_baseline_survives_missing_reading_and_never_replays_history() {
        let fixture = Fixture::new();
        fixture.thread("session");
        fixture.turn("session", 1, "inProgress");
        let path = fixture.home.path.join("native.jsonl");
        let mut owner = fixture.owner("session");
        owner.rollout_path = Some(path.clone());
        let mut collector = CodexCollector::new();
        // Rollouts are append-only; each cycle sees one more reading.
        fs::write(&path, rollout_with_tokens("2026-11-11T06:19:59Z", 42, 1)).unwrap();
        for (at, total, expected) in [
            ("06:20:00", 500, 0),
            ("06:20:01", 520, 20),
            ("06:20:02", 5, 20),
            ("06:20:03", 8, 23),
        ] {
            append(&path, &token_line(&format!("2026-11-11T{at}Z"), 42, total));
            let result = collector.collect(
                &fixture.home,
                std::slice::from_ref(&fixture.process),
                std::slice::from_ref(&owner),
            );
            assert_eq!(result.agents[0].usage.output_since_start, Some(expected));
        }
        fixture
            .history
            .execute("UPDATE thread_turns SET started_at=1794378060", [])
            .unwrap();
        let result = collector.collect(
            &fixture.home,
            std::slice::from_ref(&fixture.process),
            &[owner],
        );
        assert_eq!(result.agents[0].usage.context_tokens, None);
        assert_eq!(result.agents[0].usage.output_since_start, Some(23));
    }

    /// Its token counts date the output, however late a pass reads them. A
    /// pass that reads none, for its budget or a new turn, moves nothing.
    #[test]
    fn a_rollout_dates_its_output() {
        let fixture = Fixture::new();
        fixture.thread("session");
        fixture.turn("session", 1, "inProgress");
        let path = fixture.home.path.join("native.jsonl");
        let mut owner = fixture.owner("session");
        owner.rollout_path = Some(path.clone());
        let mut collector = CodexCollector::new();
        let mut row = crate::output::Output::default();
        let date = |time: &str| format!("2026-11-11T{time}Z");
        let at = |time: &str| parse_timestamp(&date(time)).unwrap();
        let wrote = |time, total| append(&path, &token_line(&date(time), 42, total));
        // The tokens of the hour, since when they are counted, and whether
        // the row has been read twice.
        let mut pass = |time: &str, budget| {
            collector.budget = budget;
            let (home, owners) = (&fixture.home, std::slice::from_ref(&owner));
            let result = collector.collect(home, std::slice::from_ref(&fixture.process), owners);
            let agent = &result.agents[0];
            row.read(result.output_written.get(&agent.id), at(time));
            let from_ms = crate::output::hour_from([&row].into_iter(), at(time));
            let hour = row.hour(from_ms.unwrap_or(0));
            (hour.tokens, hour.since_ms, row.is_counted())
        };
        fs::write(&path, rollout_with_tokens(&date("06:20:00"), 42, 500)).unwrap();
        let first = Some(at("06:20:05"));
        assert_eq!(pass("06:20:05", None), (0, first, false));
        wrote("06:21:00", 3_500);
        let (none, all) = (Some(Duration::ZERO), None);
        assert_eq!(pass("06:22:00", none), (0, first, false));
        assert_eq!(pass("08:20:05", all), (0, first, true));
        wrote("08:20:10", 3_510);
        assert_eq!(pass("08:20:10", all), (10, first, true));
        let turn = |started: u64| {
            let sql = "UPDATE thread_turns SET started_at=?1";
            let started = i64::try_from(started / 1_000).unwrap();
            fixture.history.execute(sql, [started]).unwrap();
        };
        wrote("08:21:00", 3_600);
        turn(at("08:22:00"));
        assert_eq!(pass("08:22:00", all), (10, first, true));
        wrote("08:23:00", 3_607);
        assert_eq!(pass("08:23:00", all), (107, first, true));
        // What the bounded tail does not show has no date but the last
        // count and the next.
        wrote("08:24:00", 3_700);
        append(&path, &"{}\n".repeat(MAX_ROLLOUT_TAIL / 3 + 1));
        wrote("08:50:00", 4_000);
        wrote("08:51:00", 4_001);
        assert_eq!(pass("08:52:00", all), (501, first, true));
        assert_eq!(pass("09:24:00", all), (1, Some(at("08:50:00")), true));
    }

    #[test]
    fn output_since_start_restarts_when_another_process_takes_the_thread_over() {
        let fixture = Fixture::new();
        fixture.thread("session");
        fixture.turn("session", 1, "inProgress");
        let path = fixture.home.path.join("native.jsonl");
        let mut owner = fixture.owner("session");
        owner.rollout_path = Some(path.clone());
        let mut collector = CodexCollector::new();
        fs::write(&path, rollout_with_tokens("2026-11-11T06:19:59Z", 42, 1)).unwrap();
        let mut process = fixture.process.clone();
        let mut collect = |process: &ProcessInfo, owner: &SessionOwner| {
            collector.collect(
                &fixture.home,
                std::slice::from_ref(process),
                std::slice::from_ref(owner),
            )
        };
        append(&path, &token_line("2026-11-11T06:20:00Z", 42, 500));
        assert_eq!(
            collect(&process, &owner).agents[0].usage.output_since_start,
            Some(0)
        );
        append(&path, &token_line("2026-11-11T06:20:01Z", 42, 520));
        let first = collect(&process, &owner);
        assert_eq!(first.agents[0].usage.output_since_start, Some(20));
        // Another process now owns the thread: a new row with its own count.
        process.key = ProcessKey {
            pid: 4343,
            started: 223_456,
        };
        owner.owner = process.key;
        append(&path, &token_line("2026-11-11T06:20:02Z", 42, 530));
        let taken = collect(&process, &owner);
        let row = &taken.agents[0];
        assert_ne!(row.id, first.agents[0].id);
        assert_eq!(row.conversation, first.agents[0].conversation);
        assert_eq!(row.usage.output_since_start, Some(0));
        // The rollout cache stays with the conversation.
        assert_eq!(row.usage.context_tokens, Some(42));
        append(&path, &token_line("2026-11-11T06:20:03Z", 42, 545));
        assert_eq!(
            collect(&process, &owner).agents[0].usage.output_since_start,
            Some(15)
        );
    }

    #[test]
    /// A state database without the turn history, as a Codex before
    /// paginated history leaves it, names the thread but gives no activity
    /// or context: the rollout's events are not read for them.
    fn a_state_database_without_turn_history_leaves_activity_and_context_unknown() {
        let temp = TempDir::new().unwrap();
        let home = Home {
            label: "synthetic".into(),
            path: temp.path().into(),
            origin: crate::model::Origin::Named,
        };
        let path = home.path.join("synthetic.jsonl");
        let state = database::fixture(home.path.join("state_5.sqlite"));
        state.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY,title TEXT,history_mode TEXT,rollout_path TEXT,cli_version TEXT);").unwrap();
        state
            .execute(
                "INSERT INTO threads VALUES ('session','Readable title','legacy',?1,'0.164.0')",
                [path.to_str().unwrap()],
            )
            .unwrap();
        fs::write(
            &path,
            rollout_with_tokens("2026-11-11T06:20:00Z", 42, 500)
                .replace("native_paginated", "legacy")
                + "{\"type\":\"event_msg\",\"payload\":{\"type\":\"exec_approval_request\"}}\n",
        )
        .unwrap();
        let process = process();
        let owner = SessionOwner {
            session_id: "session".into(),
            owner: process.key,
            evidence: "synthetic exact open file".into(),
            rollout_path: None,
        };
        let result = CodexCollector::new().collect(&home, &[process], &[owner]);
        let agent = &result.agents[0];
        assert_eq!(agent.name, "Readable title");
        assert_eq!(agent.version.as_deref(), Some("0.164.0"));
        assert_eq!(agent.activity, Activity::Unknown);
        assert_eq!(agent.usage.context_tokens, None);
        assert_eq!(agent.usage.output_tokens, None);
    }

    #[test]
    fn latest_call_context_never_uses_cumulative_total_or_cross_record_capacity() {
        let mut meta = RolloutReading::default();
        let observe = |meta: &mut RolloutReading, info: &str, at: &str| {
            let record = serde_json::from_str::<RolloutRecord>(&format!(r#"{{"type":"event_msg","timestamp":"{at}","payload":{{"type":"token_count","info":{info},"content":"PRIVATE CONTENT SENTINEL"}}}}"#)).unwrap();
            meta.observe_tokens(record.payload.info, parse_timestamp(at));
        };
        observe(
            &mut meta,
            r#"{"last_token_usage":{"total_tokens":42},"total_token_usage":{"total_tokens":987654,"output_tokens":500},"model_context_window":200000}"#,
            "2026-11-11T06:20:00Z",
        );
        assert_eq!(meta.usage.context_tokens, Some(42));
        assert_eq!(meta.usage.context_capacity, Some(200000));
        assert_eq!(meta.usage.stored_total_tokens, Some(987654));
        assert_eq!(meta.usage.context_observed_at_ms, Some(1794378000000));
        observe(
            &mut meta,
            r#"{"last_token_usage":{"total_tokens":50}}"#,
            "2026-11-11T06:20:01Z",
        );
        assert_eq!(meta.usage.context_tokens, Some(50));
        assert_eq!(meta.usage.context_capacity, None);
        observe(
            &mut meta,
            r#"{"total_token_usage":{"total_tokens":999999},"model_context_window":400000}"#,
            "2026-11-11T06:20:02Z",
        );
        assert_eq!(meta.usage.context_tokens, None);
        assert_eq!(meta.usage.context_capacity, None);
        observe(
            &mut meta,
            r#"{"last_token_usage":{"total_tokens":100},"model_context_window":200000}"#,
            "invalid",
        );
        assert_eq!(meta.usage.context_tokens, None);
        observe(&mut meta, "null", "2026-11-11T06:20:03Z");
        assert_eq!(meta.usage.context_tokens, None);
    }

    #[test]
    fn output_since_start_counts_only_positive_post_baseline_deltas_and_rebaselines_resets() {
        let mut counter = OutputCounter::default();
        for (total, at, expected) in [
            (500, 10, 0),
            (500, 10, 0),
            (520, 11, 20),
            (490, 9, 20),
            (5, 12, 20),
            (8, 13, 23),
        ] {
            let mut usage = Usage {
                output_tokens: Some(total),
                observed_at_ms: Some(at),
                ..Usage::default()
            };
            counter.observe(&mut usage, &[]);
            assert_eq!(usage.output_since_start, Some(expected));
        }
        // It also began again between two passes: what came before counts.
        let mut usage = Usage {
            output_tokens: Some(9),
            observed_at_ms: Some(16),
            ..Usage::default()
        };
        counter.observe(&mut usage, &[(13, 8), (14, 30), (15, 2), (16, 9)]);
        assert_eq!(usage.output_since_start, Some(52));
        let mut unavailable = Usage::default();
        assert!(counter.observe(&mut unavailable, &[]).is_none());
        assert_eq!(unavailable.output_since_start, Some(52));
    }

    #[test]
    fn wal_completion_is_visible_while_writer_remains_open() {
        let fixture = Fixture::new();
        fixture.thread("session");
        fixture
            .history
            .pragma_update(None, "wal_autocheckpoint", 0)
            .unwrap();
        fixture.turn("session", 1, "inProgress");
        let owners = [fixture.owner("session")];
        let mut collector = CodexCollector::new();
        let before = collector.collect(
            &fixture.home,
            std::slice::from_ref(&fixture.process),
            &owners,
        );
        assert_eq!(before.agents[0].activity, Activity::Working);
        fixture.history.execute("UPDATE thread_turns SET status='completed',completed_at=1794378600 WHERE thread_id='session'", []).unwrap();
        assert!(
            fixture
                .home
                .path
                .join("thread_history_1.sqlite-wal")
                .exists()
        );
        let after = collector.collect(
            &fixture.home,
            std::slice::from_ref(&fixture.process),
            &owners,
        );
        assert_eq!(after.agents[0].activity, Activity::Idle);
        assert_eq!(after.agents[0].last_activity_ms, Some(1794378600000));
    }

    #[test]
    fn unsupported_schema_still_keeps_live_identity_and_available_metadata() {
        let temp = TempDir::new().unwrap();
        let home = Home {
            label: "schema-drift".into(),
            path: temp.path().into(),
            origin: crate::model::Origin::Named,
        };
        let state = database::fixture(home.path.join("state_11.sqlite"));
        state.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY,model TEXT); INSERT INTO threads VALUES ('session','future-model');").unwrap();
        let history = database::fixture(home.path.join("thread_history_3.sqlite"));
        history.execute_batch("CREATE TABLE thread_turns (thread_id TEXT,rollout_ordinal INTEGER,status TEXT); INSERT INTO thread_turns VALUES ('session',1,'inProgress');").unwrap();
        let process = process();
        let owner = SessionOwner {
            session_id: "session".into(),
            owner: process.key,
            evidence: "synthetic".into(),
            rollout_path: None,
        };
        let result = CodexCollector::new().collect(&home, &[process], &[owner]);
        assert_eq!(result.agents.len(), 1);
        assert_eq!(result.agents[0].model.as_deref(), Some("future-model"));
        assert_eq!(result.agents[0].activity, Activity::Unknown);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("indexed lookup"))
        );
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("omits"))
        );
    }

    #[test]
    fn schema_requiring_scan_or_sort_is_not_used() {
        let temp = TempDir::new().unwrap();
        let home = Home {
            label: "unindexed".into(),
            path: temp.path().into(),
            origin: crate::model::Origin::Named,
        };
        let state = database::fixture(home.path.join("state_5.sqlite"));
        state.execute_batch("CREATE TABLE threads (id TEXT,model TEXT); INSERT INTO threads VALUES ('session','must-not-read');").unwrap();
        let history = database::fixture(home.path.join("thread_history_1.sqlite"));
        history.execute_batch("CREATE TABLE thread_turns(thread_id TEXT,rollout_ordinal INTEGER,status TEXT); CREATE INDEX incomplete_index ON thread_turns(thread_id); INSERT INTO thread_turns VALUES ('session',1,'inProgress');").unwrap();
        let process = process();
        let owner = SessionOwner {
            session_id: "session".into(),
            owner: process.key,
            evidence: "synthetic".into(),
            rollout_path: None,
        };
        let result = CodexCollector::new().collect(&home, &[process], &[owner]);
        assert_eq!(result.agents[0].model, None);
        assert_eq!(result.agents[0].activity, Activity::Unknown);
    }

    #[test]
    fn unknown_status_is_unknown_and_terminal_statuses_idle() {
        let fixture = Fixture::new();
        for (index, status) in ["newFutureStatus", "interrupted", "failed", "in_progress"]
            .into_iter()
            .enumerate()
        {
            let id = format!("session-{index}");
            fixture.thread(&id);
            fixture.turn(&id, 1, status);
        }
        let result = fixture.collect(&["session-0", "session-1", "session-2", "session-3"]);
        let states: Vec<_> = result
            .agents
            .iter()
            .map(|a| (a.activity, a.activity_since_ms))
            .collect();
        let ended = Some(1_794_378_600_000);
        assert_eq!(
            states,
            [
                (Activity::Unknown, None),
                (Activity::Idle, ended),
                (Activity::Idle, ended),
                (Activity::Unknown, None)
            ]
        );
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|d| d.message.contains("unrecognized Codex turn status"))
                .count(),
            1
        );
    }

    #[test]
    fn unreadable_native_database_never_uses_rollout_activity_fallback() {
        let fixture = Fixture::new();
        fixture.thread("session");
        let path = fixture.home.path.join("synthetic-rollout.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session\"}}\n",
                "{\"type\":\"turn_context\",\"payload\":{\"model\":\"stale-rollout-model\"}}\n",
                "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n",
            ),
        )
        .unwrap();
        let mut owner = fixture.owner("session");
        owner.rollout_path = Some(path);
        // A newer, unreadable version must not fall back to either an older DB
        // or the stale native rollout file.
        fs::write(
            fixture.home.path.join("state_6.sqlite"),
            b"synthetic invalid SQLite",
        )
        .unwrap();
        let result = CodexCollector::new().collect(
            &fixture.home,
            std::slice::from_ref(&fixture.process),
            &[owner],
        );
        assert_eq!(result.agents[0].activity, Activity::Unknown);
        assert_eq!(result.agents[0].model, None);
    }

    #[test]
    fn ownership_requires_exact_process_creation_identity() {
        let fixture = Fixture::new();
        fixture.thread("session");
        fixture.turn("session", 1, "inProgress");
        let mut owner = fixture.owner("session");
        owner.owner.started += 1;
        let result = CodexCollector::new().collect(
            &fixture.home,
            std::slice::from_ref(&fixture.process),
            &[owner],
        );
        assert!(result.agents.is_empty());
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("creation identity"))
        );
    }

    #[test]
    fn typed_item_class_and_millisecond_timestamp_without_content() {
        let fixture = Fixture::new();
        fixture.thread("session");
        fixture.turn("session", 1, "completed");
        fixture.history.execute(
            "INSERT INTO thread_items VALUES ('session','turn-1','item-1',1,'commandExecution',20,1794378660000,1794378720000,'PRIVATE CONTENT SENTINEL')", []
        ).unwrap();
        let result = fixture.collect(&["session"]);
        let agent = &result.agents[0];
        assert_eq!(agent.activity, Activity::Idle);
        assert_eq!(agent.last_tool.as_deref(), Some("commandExecution"));
        assert_eq!(agent.last_activity_ms, Some(1794378720000));
        assert!(
            !serde_json::to_string(agent)
                .unwrap()
                .contains("PRIVATE CONTENT SENTINEL")
        );
    }

    #[test]
    fn read_only_connection_rejects_mutations() {
        let fixture = Fixture::new();
        let mut diagnostics = Diagnostics::new(&fixture.home);
        let insert = read_database(
            &fixture.home.path.join("state_5.sqlite"),
            Instant::now() + COLLECTION_BUDGET,
            &mut diagnostics,
            "test",
            |conn, _| conn.execute("INSERT INTO threads(id) VALUES ('forbidden')", []),
        );
        assert!(matches!(insert, Some(Err(_))), "{insert:?}");
        assert_eq!(
            fixture
                .state
                .query_row("SELECT count(*) FROM threads", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    /// A home without the state and history databases, as an older Codex
    /// leaves it, keeps its exactly owned row with what those databases
    /// would have given unknown. A turn in its identity-checked rollout
    /// still shows the prompt.
    #[test]
    fn a_home_without_databases_keeps_the_row_with_unknown_activity_and_parent() {
        let temp = TempDir::new().unwrap();
        let home = Home {
            label: "synthetic".into(),
            path: temp.path().into(),
            origin: crate::model::Origin::Named,
        };
        let path = home.path.join("synthetic.jsonl");
        let records = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session\",\"cwd\":\"/synthetic/rollout\",\"source\":\"cli\",\"base_instructions\":\"PRIVATE CONTENT SENTINEL\"}}
",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"content\":[{\"text\":\"PRIVATE CONTENT SENTINEL\"}]}}
",
            "{\"type\":\"turn_context\",\"payload\":{\"model\":\"rollout-model\",\"effort\":\"high\",\"instructions\":\"PRIVATE CONTENT SENTINEL\"}}
",
            "{\"timestamp\":\"2026-11-11T06:20:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}
",
            "{\"timestamp\":\"2026-11-11T06:21:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":100,\"output_tokens\":20,\"cached_input_tokens\":80,\"total_tokens\":120},\"last_token_usage\":{\"total_tokens\":120},\"model_context_window\":200000}}}
",
            "{\"timestamp\":\"2026-11-11T06:30:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"exec_approval_request\",\"command\":\"PRIVATE CONTENT SENTINEL\"}}
"
        );
        fs::write(&path, records).unwrap();
        let process = process();
        let collect = || {
            let owner = SessionOwner {
                session_id: "session".into(),
                owner: process.key,
                evidence: "synthetic exact open file".into(),
                rollout_path: Some(path.clone()),
            };
            CodexCollector::new().collect(&home, std::slice::from_ref(&process), &[owner])
        };
        let (rows, _) = settled(collect());
        let agent = &rows[0];
        assert_eq!(agent.activity, Activity::Unknown);
        assert_eq!(agent.model, None);
        assert_eq!(agent.surface, None);
        assert_eq!(agent.usage.context_tokens, None);
        assert_eq!(agent.usage.input_tokens, None);
        assert!(
            agent
                .notes
                .iter()
                .any(|n| n.contains("no readable indexed turn history"))
        );
        assert!(
            !serde_json::to_string(agent)
                .unwrap()
                .contains("PRIVATE CONTENT SENTINEL")
        );
        // Its parent is unknown, so it is not offered for ending.
        let check = kill_check(collect());
        assert!(refused_as_unchecked(&check), "{check:?}");
    }

    #[test]
    fn verbatim_working_directories_reach_the_row_without_their_prefix() {
        let fixture = Fixture::new();
        fixture.thread("session");
        for (cwd, expected) in [
            (
                r"\\?\C:\Users\u\Projects\thing",
                r"C:\Users\u\Projects\thing",
            ),
            (r"\\?\UNC\server\share\thing", r"\\server\share\thing"),
        ] {
            fixture
                .state
                .execute("UPDATE threads SET cwd = ?1", [cwd])
                .unwrap();
            let result = fixture.collect(&["session"]);
            assert_eq!(result.agents[0].project.as_deref(), Some(expected));
        }
    }

    #[test]
    fn surface_names_the_client_from_the_originator_and_never_guesses_from_vscode() {
        let cases: &[(Option<&str>, Option<&str>, Option<&str>)] = &[
            (Some("T3 Code"), Some("vscode"), Some("t3-code")),
            (Some("codex_exec"), Some("exec"), Some("exec")),
            (Some("codex-tui"), Some("vscode"), Some("cli")),
            (Some("codex_vscode"), Some("vscode"), Some("vscode")),
            (Some("Codex Desktop"), Some("vscode"), Some("codex-desktop")),
            (
                Some("Synthetic Client"),
                Some("vscode"),
                Some("Synthetic Client"),
            ),
            (Some("  "), Some("vscode"), Some("app-server")),
            (None, Some("vscode"), Some("app-server")),
            (None, Some("exec"), Some("exec")),
            (None, Some("cli"), Some("cli")),
            (None, Some("subagent"), None),
            (None, Some(r#"{"subagent":{"other":"guardian"}}"#), None),
            (Some("T3 Code"), Some(r#"{"subagent":{}}"#), Some("t3-code")),
            (None, None, None),
        ];
        for &(originator, source, expected) in cases {
            let found = codex_surface(originator, source, "thread row");
            assert_eq!(
                found.as_ref().map(|(surface, _)| surface.as_str()),
                expected,
                "{originator:?} {source:?}"
            );
            if let Some((_, evidence)) = found {
                match originator.map(str::trim).filter(|s| !s.is_empty()) {
                    Some(raw) => assert!(evidence.contains(&format!("originator {raw:?}"))),
                    None => {
                        assert!(evidence.contains("source") && evidence.contains("no originator"))
                    }
                }
            }
        }

        // Through the state database, with and without the column.
        let fixture = Fixture::new();
        fixture.thread("session");
        fixture
            .state
            .execute("UPDATE threads SET source = 'vscode'", [])
            .unwrap();
        let result = fixture.collect(&["session"]);
        assert_eq!(result.agents[0].surface.as_deref(), Some("app-server"));
        fixture
            .state
            .execute_batch(
                "ALTER TABLE threads ADD COLUMN originator TEXT;
                 UPDATE threads SET originator = 'T3 Code';",
            )
            .unwrap();
        let result = fixture.collect(&["session"]);
        let agent = &result.agents[0];
        assert_eq!(agent.surface.as_deref(), Some("t3-code"));
        assert_eq!(
            agent.surface_source.as_deref(),
            Some(r#"Codex thread row originator "T3 Code""#)
        );
        let verdict = result.verdicts.iter().find(|v| v.row_id.is_some()).unwrap();
        assert!(
            verdict
                .details
                .iter()
                .any(|d| d == r#"surface t3-code (Codex thread row originator "T3 Code")"#),
            "{:?}",
            verdict.details
        );
    }

    #[test]
    fn timestamp_parser_and_integer_seconds_preserve_units() {
        assert_eq!(parse_timestamp("2026-11-11T06:20:00Z"), Some(1794378000000));
        assert_eq!(parse_timestamp("not-a-time"), None);
        assert_eq!(parse_timestamp("1900-01-01T00:00:00Z"), None);
        let conn = Connection::open_in_memory().unwrap();
        let timestamps = conn
            .query_row(
                "SELECT 1794378000,9223372036854775807,-1,'2026-11-11T06:20:00Z'",
                [],
                |row| {
                    Ok((
                        sql_timestamp(row, 0)?,
                        sql_timestamp(row, 1)?,
                        sql_timestamp(row, 2)?,
                        sql_timestamp(row, 3)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            timestamps,
            (Some(1794378000000), None, None, Some(1794378000000))
        );
    }

    #[test]
    fn caps_live_rows_and_deduplicates_coverage_diagnostics() {
        let fixture = Fixture::new();
        let ids: Vec<_> = (0..300).map(|index| format!("session-{index}")).collect();
        let refs: Vec<_> = ids.iter().map(String::as_str).collect();
        let result = fixture.collect(&refs);
        assert_eq!(result.agents.len(), MAX_SESSIONS);
        assert!(result.diagnostics.len() <= MAX_DIAGNOSTICS);
        let messages: HashSet<_> = result.diagnostics.iter().map(|d| &d.message).collect();
        assert_eq!(messages.len(), result.diagnostics.len());
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("limit reached (256)"))
        );
    }

    const ROOT: &str = "019a0000-0000-7000-8000-00000000a001";
    const CHILD: &str = "019a0000-0000-7000-8000-00000000c001";

    /// Loads a synthetic paginated-history fixture: rollouts in the record
    /// shapes observed from Codex 0.167 app-servers (2026-11-14), with matching
    /// thread, spawn-edge and turn rows. Rollouts are copied into the temporary
    /// home so tests can append to them.
    fn paginated(fixture: &Fixture) -> serde_json::Value {
        let dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex/paginated-0.167");
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("fixture.json")).unwrap()).unwrap();
        for thread in manifest["threads"].as_array().unwrap() {
            let id = thread["id"].as_str().unwrap();
            let file = thread["rollout"].as_str().unwrap();
            let path = fixture.home.path.join(file);
            fs::copy(dir.join(file), &path).unwrap();
            fixture.state.execute(
                "INSERT INTO threads (id,source,model,cli_version,history_mode,tokens_used,updated_at_ms,rollout_path,first_user_message)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'PRIVATE CONTENT SENTINEL')",
                params![
                    id,
                    thread["source"].as_str(),
                    thread["model"].as_str(),
                    thread["cli_version"].as_str(),
                    thread["history_mode"].as_str(),
                    thread["tokens_used"].as_i64(),
                    thread["updated_at_ms"].as_i64(),
                    path.to_str().unwrap(),
                ],
            ).unwrap();
            if let Some(parent) = thread["parent"].as_str() {
                fixture
                    .state
                    .execute(
                        "INSERT INTO thread_spawn_edges VALUES (?1,?2,'open')",
                        params![id, parent],
                    )
                    .unwrap();
            }
        }
        for turn in manifest["turns"].as_array().unwrap() {
            fixture.history.execute(
                "INSERT INTO thread_turns (thread_id,turn_id,rollout_ordinal,status,started_at,completed_at,root_turn_id)
                 VALUES (?1,?2,?3,?4,?5,?6,?2)",
                params![
                    turn["thread"].as_str(),
                    turn["turn_id"].as_str(),
                    turn["ordinal"].as_i64(),
                    turn["status"].as_str(),
                    turn["started_at"].as_i64(),
                    turn["completed_at"].as_i64(),
                ],
            ).unwrap();
        }
        manifest
    }

    fn no_private_content(result: &ProviderResult) {
        for agent in &result.agents {
            assert!(
                !serde_json::to_string(agent)
                    .unwrap()
                    .contains("PRIVATE CONTENT SENTINEL")
            );
        }
        for verdict in &result.verdicts {
            assert!(
                !verdict
                    .details
                    .iter()
                    .any(|d| d.contains("PRIVATE CONTENT SENTINEL"))
            );
        }
    }

    #[test]
    fn paginated_rollouts_with_thread_and_root_session_ids_supply_native_context() {
        // Codex 0.150+ session_meta carries both `id` (the thread) and
        // `session_id` (the root session; a subagent's parent). Both the
        // hosted root and its child must yield their own latest-call context.
        let fixture = Fixture::new();
        paginated(&fixture);
        let result = fixture.collect(&[ROOT, CHILD]);
        no_private_content(&result);
        assert!(
            !result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("session identity")),
            "{:?}",
            result.diagnostics
        );
        let root = &result.agents[0];
        // This schema has no originator column, and `vscode` names no client.
        assert_eq!(root.surface.as_deref(), Some("app-server"));
        assert!(result.agents[1].surface.is_none());
        assert_eq!(root.activity, Activity::Idle);
        assert_eq!(root.usage.context_tokens, Some(42500));
        assert_eq!(root.usage.context_capacity, Some(475000));
        assert_eq!(
            root.usage.context_observed_at_ms,
            parse_timestamp("2026-11-11T06:10:12.750Z")
        );
        let source = root.usage.context_source.as_deref().unwrap();
        assert!(
            source.contains("last_token_usage") && source.contains("latest persisted turn start")
        );
        assert!(
            root.usage
                .context_capacity_source
                .as_deref()
                .unwrap()
                .contains("model_context_window")
        );
        assert_eq!(root.usage.output_tokens, Some(1600));
        assert_eq!(root.usage.output_since_start, Some(0));
        let child = &result.agents[1];
        assert_eq!(child.parent_id.as_deref(), Some(root.id.as_str()));
        assert_ne!(child.id, root.id);
        assert_eq!(child.usage.context_tokens, Some(18250));
        assert_eq!(child.usage.context_capacity, Some(272000));
        let shown = result
            .verdicts
            .iter()
            .find(|v| v.session_id.as_deref() == Some(ROOT))
            .unwrap();
        assert!(
            shown
                .details
                .iter()
                .any(|d| d.starts_with("context 42500 tokens"))
        );
        assert!(
            shown
                .details
                .iter()
                .any(|d| d.starts_with("capacity 475000"))
        );
    }

    #[test]
    fn cached_reading_is_rechecked_against_each_new_turn_and_explains_unknown() {
        let fixture = Fixture::new();
        paginated(&fixture);
        let path = fixture.home.path.join("root.jsonl");
        let mut collector = CodexCollector::new();
        let owners = [fixture.owner(ROOT)];
        let collect = |collector: &mut CodexCollector| {
            collector.collect(
                &fixture.home,
                std::slice::from_ref(&fixture.process),
                &owners,
            )
        };
        assert_eq!(
            collect(&mut collector).agents[0].usage.context_tokens,
            Some(42500)
        );
        // A new turn is persisted before its rollout records are visible: the
        // unchanged, cached reading predates it and is no longer current.
        fixture.history.execute(
            "INSERT INTO thread_turns (thread_id,turn_id,rollout_ordinal,status,started_at) VALUES (?1,'turn-3',60,'inProgress',1794377500)",
            [ROOT],
        ).unwrap();
        let waiting = collect(&mut collector);
        let agent = &waiting.agents[0];
        assert_eq!(agent.activity, Activity::Working);
        assert_eq!(agent.usage.context_tokens, None);
        assert_eq!(agent.usage.context_capacity, None);
        assert_eq!(agent.usage.output_tokens, None);
        assert_eq!(agent.usage.output_since_start, Some(0));
        let note = agent
            .notes
            .iter()
            .find(|n| n.starts_with("Native context unknown"))
            .unwrap();
        assert!(
            note.contains("predates the latest persisted turn start"),
            "{note}"
        );
        let details = &waiting.verdicts[0].details;
        assert!(details.iter().any(|d| d == "context unknown"));
        assert!(details.iter().any(|d| d.contains("predates the latest")));
        // The turn's first completed call lands in the rollout.
        append(&path, &token_line("2026-11-11T06:11:45.000Z", 47000, 2100));
        let fresh = collect(&mut collector);
        let usage = &fresh.agents[0].usage;
        assert_eq!(usage.context_tokens, Some(47000));
        assert_eq!(usage.context_capacity, Some(200000));
        assert_eq!(usage.output_since_start, Some(500));
        no_private_content(&fresh);
    }

    #[test]
    fn rollout_is_read_once_per_change_and_reverified_when_replaced() {
        let fixture = Fixture::new();
        paginated(&fixture);
        let path = fixture.home.path.join("root.jsonl");
        let length = fs::metadata(&path).unwrap().len() as usize;
        let mut cache = HashMap::new();
        let mut diagnostics = Diagnostics::new(&fixture.home);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut read = |budget: &mut usize| {
            read_rollout(&mut cache, &path, ROOT, budget, deadline, &mut diagnostics)
                .map(|meta| meta.usage.context_tokens)
        };
        // First read: bounded header plus the (whole, small) tail.
        let mut budget = ROLLOUT_BYTE_BUDGET;
        assert_eq!(read(&mut budget), Ok(Some(42500)));
        assert_eq!(ROLLOUT_BYTE_BUDGET - budget, 2 * length);
        // Unchanged: the cached reading costs no bytes.
        let mut budget = ROLLOUT_BYTE_BUDGET;
        assert_eq!(read(&mut budget), Ok(Some(42500)));
        assert_eq!(budget, ROLLOUT_BYTE_BUDGET);
        // Appended: only the tail is re-read; identity stays verified.
        append(&path, &token_line("2026-11-11T06:10:20.000Z", 43000, 1700));
        let grown = fs::metadata(&path).unwrap().len() as usize;
        let mut budget = ROLLOUT_BYTE_BUDGET;
        assert_eq!(read(&mut budget), Ok(Some(43000)));
        assert_eq!(ROLLOUT_BYTE_BUDGET - budget, grown);
        // Replaced by a shorter file with another identity: re-verified.
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/codex/paginated-0.167/child.jsonl"),
            &path,
        )
        .unwrap();
        let mut budget = ROLLOUT_BYTE_BUDGET;
        assert_eq!(
            read(&mut budget),
            Err("the rollout identity differs from the verified owner")
        );
        // A session_meta line beyond the bounded header stays unknown.
        let oversized = format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{ROOT}\",\"session_id\":\"{ROOT}\",\"base_instructions\":{{\"text\":\"{}\"}}}}}}\n{}",
            "x".repeat(MAX_ROLLOUT_HEADER),
            token_line("2026-11-11T06:10:20.000Z", 43000, 1700)
        );
        fs::write(&path, oversized).unwrap();
        let mut budget = ROLLOUT_BYTE_BUDGET;
        assert_eq!(
            read(&mut budget),
            Err("the rollout has no readable session identity in its bounded header")
        );
    }

    #[test]
    fn a_fold_cut_short_by_the_deadline_is_never_reused_or_current() {
        let fixture = Fixture::new();
        paginated(&fixture);
        let path = fixture.home.path.join("root.jsonl");
        let mut diagnostics = Diagnostics::new(&fixture.home);
        let mut file = File::open(&path).unwrap();
        let length = file.metadata().unwrap().len();
        let mut budget = ROLLOUT_BYTE_BUDGET;
        let (meta, complete) = read_tail(
            &mut file,
            length,
            &mut budget,
            Instant::now(),
            &mut diagnostics,
        )
        .unwrap();
        assert!(!complete);
        assert_eq!(meta.usage.context_tokens, None);
        let mut cache = HashMap::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut budget = ROLLOUT_BYTE_BUDGET;
        read_rollout(
            &mut cache,
            &path,
            ROOT,
            &mut budget,
            deadline,
            &mut diagnostics,
        )
        .unwrap();
        // Simulate a cut-short fold for the unchanged file: it is read again.
        let cached = cache.get_mut(ROOT).unwrap();
        cached.complete = false;
        cached.reading = RolloutReading::default();
        let mut budget = ROLLOUT_BYTE_BUDGET;
        let reading = read_rollout(
            &mut cache,
            &path,
            ROOT,
            &mut budget,
            deadline,
            &mut diagnostics,
        )
        .unwrap();
        assert_eq!(reading.usage.context_tokens, Some(42500));
        assert_eq!(ROLLOUT_BYTE_BUDGET - budget, length as usize);
        assert!(cache[ROOT].complete);
    }

    #[test]
    fn a_tail_shortened_by_the_byte_budget_is_read_again_with_more_budget() {
        let fixture = Fixture::new();
        let path = fixture.home.path.join("rollout.jsonl");
        let filler = format!(
            "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"content\":\"{}\"}}}}\n",
            "x".repeat(20 * 1024)
        );
        // The newest reading sits about 100 KiB before the end: inside a full
        // tail, outside one shortened to 64 KiB.
        let mut text = rollout_with_tokens("2026-11-11T06:20:10Z", 42, 10);
        for _ in 0..5 {
            text.push_str(&filler);
        }
        fs::write(&path, text).unwrap();
        let mut cache = HashMap::new();
        let mut diagnostics = Diagnostics::new(&fixture.home);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut read = |budget: &mut usize| {
            read_rollout(
                &mut cache,
                &path,
                "session",
                budget,
                deadline,
                &mut diagnostics,
            )
            .map(|meta| meta.usage.context_tokens)
        };
        let mut short = 2 * MAX_ROLLOUT_HEADER;
        assert_eq!(read(&mut short), Ok(None));
        let mut budget = ROLLOUT_BYTE_BUDGET;
        assert_eq!(read(&mut budget), Ok(Some(42)));
        assert!(budget < ROLLOUT_BYTE_BUDGET);
    }

    #[test]
    fn unchanged_rollouts_free_the_byte_budget_for_remaining_sessions() {
        // Nine native sessions whose first reads need more than one cycle's
        // byte budget: later cycles reach the rest instead of starving them.
        let fixture = Fixture::new();
        let filler = format!(
            "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"content\":\"{}\"}}}}\n",
            "PRIVATE CONTENT SENTINEL ".repeat(1600)
        );
        let ids: Vec<_> = (0..9).map(|i| format!("session-{i}")).collect();
        for (index, id) in ids.iter().enumerate() {
            fixture.thread(id);
            fixture.turn(id, 1, "completed");
            let path = fixture.home.path.join(format!("{id}.jsonl"));
            let mut text = format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"session_id\":\"{id}\",\"history_mode\":\"paginated\"}}}}\n"
            );
            for _ in 0..8 {
                text.push_str(&filler);
            }
            text.push_str(&token_line("2026-11-11T06:20:10Z", 1000 + index as u64, 10));
            fs::write(&path, text).unwrap();
            fixture
                .state
                .execute(
                    "UPDATE threads SET rollout_path=?1 WHERE id=?2",
                    params![path.to_str().unwrap(), id],
                )
                .unwrap();
        }
        let owners: Vec<_> = ids.iter().map(|id| fixture.owner(id)).collect();
        let mut collector = CodexCollector::new();
        let mut collect = || {
            collector.collect(
                &fixture.home,
                std::slice::from_ref(&fixture.process),
                &owners,
            )
        };
        let first = collect();
        let starved: Vec<_> = first
            .agents
            .iter()
            .filter(|a| a.usage.context_tokens.is_none())
            .collect();
        assert!(!starved.is_empty());
        assert!(
            starved
                .iter()
                .all(|a| a.notes.iter().any(|n| n.contains("budget")))
        );
        let second = collect();
        for (index, agent) in second.agents.iter().enumerate() {
            assert_eq!(agent.usage.context_tokens, Some(1000 + index as u64));
        }
        no_private_content(&second);
    }

    /// `count` native threads, each with a completed turn and a rollout
    /// whose newest reading, `1000 + index` tokens, follows the turn's start.
    fn native_threads(fixture: &Fixture, count: usize) -> Vec<String> {
        let ids: Vec<_> = (0..count).map(|i| format!("thread-{i}")).collect();
        for (index, id) in ids.iter().enumerate() {
            fixture.thread(id);
            fixture.turn(id, 1, "completed");
            let path = fixture.home.path.join(format!("{id}.jsonl"));
            let header = format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"session_id\":\"{id}\",\"history_mode\":\"paginated\"}}}}
"
            );
            let reading = token_line("2026-11-11T06:20:10Z", 1000 + index as u64, 10);
            fs::write(&path, format!("{header}{reading}")).unwrap();
            fixture
                .state
                .execute(
                    "UPDATE threads SET rollout_path=?1 WHERE id=?2",
                    params![path.to_str().unwrap(), id],
                )
                .unwrap();
        }
        ids
    }

    #[test]
    fn one_read_of_the_history_rechecks_every_thread_of_a_pass() {
        for count in [1, 4] {
            let fixture = Fixture::new();
            let ids = native_threads(&fixture, count);
            let ids: Vec<_> = ids.iter().map(String::as_str).collect();
            let (result, reads) = collect_disturbed(&fixture, &ids, 1, |_| {});
            // One read for the pass's rows, one that rechecks every thread's
            // latest turn after its rollout was read.
            assert_eq!(reads, 2, "{count} threads");
            assert_eq!(result.agents.len(), count);
            for (index, agent) in result.agents.iter().enumerate() {
                assert_eq!(agent.usage.context_tokens, Some(1000 + index as u64));
            }
        }
    }

    #[test]
    fn a_turn_that_starts_before_the_recheck_leaves_only_its_thread_unknown() {
        let fixture = Fixture::new();
        let ids = native_threads(&fixture, 3);
        let ids: Vec<_> = ids.iter().map(String::as_str).collect();
        // Every rollout has been read when the history is read again.
        let (result, _) = collect_disturbed(&fixture, &ids, 1, |path| {
            database::fixture(path)
                .execute(
                    "INSERT INTO thread_turns (thread_id,turn_id,rollout_ordinal,status,started_at) VALUES ('thread-1','turn-2',2,'inProgress',1794378030)",
                    [],
                )
                .unwrap();
        });
        let [first, changed, last] = &result.agents[..] else {
            panic!("three rows");
        };
        assert_eq!(first.usage.context_tokens, Some(1000));
        assert_eq!(last.usage.context_tokens, Some(1002));
        assert_eq!(changed.usage.context_tokens, None);
        assert!(
            changed
                .notes
                .iter()
                .any(|n| n.contains("the latest persisted turn changed before its recheck")),
            "{:?}",
            changed.notes
        );
    }

    #[test]
    fn a_recheck_that_gives_no_answer_leaves_every_thread_unknown() {
        let fixture = Fixture::new();
        let ids = native_threads(&fixture, 3);
        let ids: Vec<_> = ids.iter().map(String::as_str).collect();
        let (result, _) = collect_disturbed(&fixture, &ids, 1, |path| {
            // A rollback journal beside the database: no read answers.
            let mut journal = path.as_os_str().to_owned();
            journal.push("-journal");
            fs::write(journal, [1; 512]).unwrap();
        });
        assert_eq!(result.agents.len(), 3);
        for agent in &result.agents {
            // What the pass's first read gave stands.
            assert_eq!(agent.activity, Activity::Idle);
            assert_eq!(agent.usage.context_tokens, None);
            assert!(
                agent
                    .notes
                    .iter()
                    .any(|n| n.contains("the latest turn could not be read again after the read")),
                "{:?}",
                agent.notes
            );
        }
        assert!(
            !result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("could not be read")
                    || d.message.contains("not in a mode")),
            "{:?}",
            result.diagnostics
        );
    }

    #[test]
    fn future_source_variants_do_not_drop_session_identity() {
        for source in [
            r#"{"subagent":"future-subagent-kind"}"#,
            r#"{"futureSource":true}"#,
        ] {
            let record = format!(
                r#"{{"type":"session_meta","payload":{{"id":"session","source":{source},"unknownContent":{{"text":"PRIVATE CONTENT SENTINEL"}}}}}}"#
            );
            let identity: IdentityRecord = serde_json::from_str(&record).unwrap();
            assert_eq!(identity.payload.thread().as_deref(), Some("session"));
        }
        // The thread identity is `id`; `session_id` names the root session and
        // is consulted only in a payload without `id`.
        for (payload, expected) in [
            (r#"{"id":"child","session_id":"root"}"#, Some("child")),
            (r#"{"session_id":"root","id":"child"}"#, Some("child")),
            (r#"{"session_id":"root"}"#, Some("root")),
            (r#"{"id":null,"session_id":"root"}"#, Some("root")),
            (r#"{}"#, None),
        ] {
            let record = format!(r#"{{"type":"session_meta","payload":{payload}}}"#);
            let identity: IdentityRecord = serde_json::from_str(&record).unwrap();
            assert_eq!(identity.payload.thread().as_deref(), expected, "{payload}");
        }
        let invalid: RolloutRecord = serde_json::from_str(r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":50,"output_tokens":2,"total_tokens":12}}}}"#).unwrap();
        let mut meta = RolloutReading::default();
        meta.observe_tokens(invalid.payload.info, Some(1));
        assert_eq!(meta.usage.stored_total_tokens, None);
    }
}
