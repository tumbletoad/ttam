//! Passive Codex metadata. A thread row is never evidence of a live session.
//!
//! Native history is read through its indexes, without loading transcript/item JSON.
//! In particular, an open writer lock means loaded, and a retained spawn edge does
//! not mean live. A native rollout token reading is usable only when its timestamp
//! covers the latest persisted turn; startup-only rollouts remain unknown.

mod databases;
mod rollout;

use crate::model::{
    Activity, Agent, Conversation, Diagnostic, Home, ProcessInfo, Prompt, Provider, ProviderResult,
    RowKind, SessionOwner, Usage, Verdict, VerdictStatus,
};
pub(crate) use databases::TURN_STATUS;
use databases::{
    Edge, History, TurnMeta, discover_databases, is_root_source, read_history, read_state,
    thread_prompt,
};
use rollout::{OutputCounter, ROLLOUT_BYTE_BUDGET, RolloutCache, read_rollout};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MAX_SESSIONS: usize = 256;
const MAX_HOME_ENTRIES: usize = 4096;
const MAX_DIAGNOSTICS: usize = 24;

#[cfg(not(test))]
const COLLECTION_BUDGET: Duration = Duration::from_millis(200);
/// Under a fully parallel test run the wall-clock budget would defer reads at
/// random. Tests that cover the deadline pass their own.
#[cfg(test)]
const COLLECTION_BUDGET: Duration = Duration::from_secs(30);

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
                actions: &[],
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
                failure: None,
                error_id: None,
                waiting_for: None,
                activity_since_ms: None,
                timeline: Vec::new(),
                evidence: owner.evidence.clone(),
                project: process.cwd.as_deref().map(crate::wire::display_path),
                branch: None,
                worktree_of: None,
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
            let counter = self
                .output
                .entry(home.path.clone())
                .or_default()
                .entry((owner.session_id.clone(), owner.owner))
                .or_default();
            // Without a count of the newest turn this pass read none.
            if agent.usage.output_tokens.is_some()
                && let Some(RolloutCache { reading, .. }) = rollouts.get(&owner.session_id)
            {
                counter.observe(&reading.totals);
                if reading.whole {
                    let written = std::mem::take(&mut counter.written);
                    output_written.insert(agent.id.clone(), written);
                }
            }
            agent.usage.output_since_start = counter.last.map(|_| counter.observed);
            if process.suspended {
                agent.activity = Activity::Suspended;
                (agent.failure, agent.error_id) = (None, None);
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

fn parse_timestamp(value: &str) -> Option<u64> {
    time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .ok()
        .and_then(|t| u64::try_from(t.unix_timestamp_nanos() / 1_000_000).ok())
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
