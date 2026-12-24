//! One live thread, read from what the home's databases hold on it and from
//! its rollout.

use super::databases::{
    self, History, HistoryRow, StateRow, TurnMeta, discover_databases, read_history, read_state,
    thread_prompt,
};
use super::parents::Parent;
use super::rollout::{ROLLOUT_BYTE_BUDGET, Rollout, RolloutReading, read_rollout};
use super::{project_basename, short_id};
use crate::diagnostics::Diagnostics;
use crate::model::{
    Activity, Agent, Conversation, Home, ProcessInfo, Prompt, Provider, SessionOwner, Usage,
    Verdict,
};
use crate::output::Written;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// One pass over a home's live threads: what its databases held at the start,
/// or why nothing was read of one, and the time and bytes that are left.
pub(super) struct Pass<'a> {
    home: &'a Home,
    home_id: String,
    state: Result<HashMap<String, StateRow>, &'static str>,
    history: Result<History, &'static str>,
    rollout_bytes: usize,
    deadline: Instant,
    pub(super) diagnostics: Diagnostics,
}

impl<'a> Pass<'a> {
    pub(super) fn open(
        home: &'a Home,
        sessions: &[(&SessionOwner, &ProcessInfo)],
        deadline: Instant,
        mut diagnostics: Diagnostics,
    ) -> Self {
        const UNREAD: &str = "it could not be read this pass";
        let ids: Vec<&str> = sessions.iter().map(|s| s.0.session_id.as_str()).collect();
        let files = discover_databases(&home.path, &mut diagnostics);
        let state = files
            .state
            .and_then(|path| read_state(&path, &ids, deadline, &mut diagnostics).ok_or(UNREAD));
        if files.history == Err(databases::NOT_FOUND) {
            diagnostics.info("history-absent", "No indexed Codex turn-history database was found; native activity remains unknown.");
        }
        let history = files
            .history
            .and_then(|path| read_history(&path, &ids, deadline, &mut diagnostics).ok_or(UNREAD));
        Self {
            home,
            home_id: home.id(Provider::Codex),
            state,
            history,
            rollout_bytes: ROLLOUT_BYTE_BUDGET,
            deadline,
            diagnostics,
        }
    }

    /// Read a thread, whose `rollout` is what earlier passes kept of it.
    pub(super) fn read(
        &mut self,
        owner: &'a SessionOwner,
        process: &'a ProcessInfo,
        rollout: Rollout,
    ) -> Thread<'a> {
        // What the databases hold on the thread was read before the
        // deadline, so it counts also past it.
        const NO_TIME: &str = "the time budget ran out before its lookup";
        let state = match &mut self.state {
            Ok(rows) => rows.remove(&owner.session_id).ok_or(NO_TIME),
            Err(why) => Err(*why),
        };
        let history = match &mut self.history {
            Ok(history) => history.rows.remove(&owner.session_id).ok_or(NO_TIME),
            Err(why) => Err(*why),
        };
        let mut prompt = thread_prompt(&state, &history);
        // Each thread, a spawned child thread too, is its own conversation.
        let conversation = Conversation::new(
            Provider::Codex,
            self.home_id.clone(),
            owner.session_id.clone(),
        );
        let mut thread = Thread {
            owner,
            process,
            rollout,
            agent: Agent {
                profile: self.home.label.clone(),
                activity_source: "exact live owner; turn state unavailable".into(),
                evidence: owner.evidence.clone(),
                project: process.cwd.as_deref().map(crate::wire::display_path),
                started_at_ms: (process.started_at_ms > 0).then_some(process.started_at_ms),
                ..Agent::session(conversation, owner.owner)
            },
            parent: Parent::Unchecked,
            context: None,
        };
        if Instant::now() >= self.deadline {
            self.diagnostics.warn("deadline", "Codex metadata collection reached its time budget; remaining live owners have unknown metadata.");
            thread
                .agent
                .notes
                .push("Metadata collection time budget reached.".into());
            if let Err(why) = &mut prompt {
                why.push("rollout: not looked at".into());
            }
        } else {
            let state = state.unwrap_or_default();
            let path = self.fill(&mut thread, state, history.unwrap_or_default());
            if let Err(mut why) = prompt {
                prompt = self
                    .turn_in_rollout(&mut thread, path.as_deref())
                    .map_err(|shows| {
                        why.push(shows);
                        why
                    });
            }
        }
        thread.agent.prompt = match prompt {
            Ok(()) => Prompt::Seen,
            Err(why) => Prompt::NotSeen(why),
        };
        thread
    }

    /// Fill in what the databases hold on the thread and read its rollout
    /// for the context. Gives the rollout's path, if one is known.
    fn fill(
        &mut self,
        thread: &mut Thread,
        state: StateRow,
        history: HistoryRow,
    ) -> Option<PathBuf> {
        let mut path = thread.owner.rollout_path.clone();
        let mut source = None;
        if let Some(meta) = state.thread {
            path = path.or_else(|| meta.rollout_path.as_ref().map(PathBuf::from));
            source = meta.source.clone();
            meta.apply(&mut thread.agent);
        }
        thread.parent = Parent::of(state.edge, source.as_deref());
        if let Some(turn) = &history.turn {
            turn.apply(&mut thread.agent, &mut self.diagnostics);
        }
        if let Some(item) = history.item {
            item.apply(&mut thread.agent);
        }
        thread.context = Some(self.tail(thread, history.turn, path.as_deref()));
        path
    }

    /// Whether the thread's identity-checked rollout shows a turn, else what
    /// it shows. For a thread of which no database showed one: a database
    /// elsewhere in the home, or none read at all, says nothing about it.
    fn turn_in_rollout(&mut self, thread: &mut Thread, path: Option<&Path>) -> Result<(), String> {
        let reading = path
            .ok_or("no rollout path is known")
            .and_then(|path| self.rollout(thread, path));
        match reading {
            Ok(reading) if reading.turn => Ok(()),
            Ok(_) => Err("rollout: shows no turn in what was read".into()),
            Err(why) => Err(format!("rollout: not read ({why})")),
        }
    }

    /// The newest rollout reading for a native thread, read after `turn`, its
    /// latest persisted one, which must be read again before the reading is
    /// used. An error means no reading is usable at all.
    fn tail(
        &mut self,
        thread: &mut Thread,
        turn: Option<TurnMeta>,
        path: Option<&Path>,
    ) -> Result<Tail, String> {
        if self.history.is_err() {
            return Err("no readable indexed turn history".into());
        }
        let Some(turn) = turn else {
            return Err("the thread has no persisted turn".into());
        };
        let Some(started) = turn.started else {
            return Err("the latest persisted turn has no start time".into());
        };
        let Some(turn_id) = turn.turn_id else {
            return Err(
                "the latest persisted turn has no identity to recheck after the read".into(),
            );
        };
        let Some(path) = path else {
            return Err("no rollout path is recorded for this thread".into());
        };
        let telemetry = self.rollout(thread, path)?;
        Ok(Tail {
            usage: telemetry.usage,
            turn_id,
            started,
        })
    }

    fn rollout(
        &mut self,
        thread: &mut Thread,
        path: &Path,
    ) -> Result<RolloutReading, &'static str> {
        read_rollout(
            &mut thread.rollout,
            path,
            &thread.owner.session_id,
            &mut self.rollout_bytes,
            self.deadline,
            &mut self.diagnostics,
        )
    }

    /// The latest turn of each thread whose rollout was read, as the history
    /// holds it now. One read does that for them all, since each rebuilds
    /// the index of the database's log.
    pub(super) fn latest_turns(&self, threads: &[Thread]) -> HashMap<String, TurnMeta> {
        let ids: Vec<&str> = threads
            .iter()
            .filter(|thread| matches!(thread.context, Some(Ok(_))))
            .map(Thread::session)
            .collect();
        match &self.history {
            Ok(history) if !ids.is_empty() => history.latest_turns(&ids, self.deadline),
            _ => HashMap::new(),
        }
    }
}

/// A live thread and its row.
pub(super) struct Thread<'a> {
    pub(super) owner: &'a SessionOwner,
    process: &'a ProcessInfo,
    pub(super) rollout: Rollout,
    pub(super) agent: Agent,
    pub(super) parent: Parent,
    /// Its context, which waits for its latest turn to be read again, or why
    /// that is unknown. `None` when the pass had no time for it.
    context: Option<Result<Tail, String>>,
}

impl<'a> Thread<'a> {
    pub(super) fn session(&self) -> &'a str {
        &self.owner.session_id
    }

    /// Complete the row with the context, given the thread's latest turn as
    /// read after the rollout, and give the output not yet told.
    pub(super) fn settle(
        &mut self,
        current: Option<&TurnMeta>,
        diagnostics: &mut Diagnostics,
    ) -> Option<Written> {
        let agent = &mut self.agent;
        if let Some(context) = self.context.take() {
            let unknown = match context.and_then(|tail| tail.recheck(current)) {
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
                .unwrap_or_else(|| format!("Codex {}", short_id(&self.owner.session_id)));
        }
        // Without a count of the newest turn this pass read none.
        let written = agent
            .usage
            .output_tokens
            .and_then(|_| self.rollout.tell(self.owner.owner));
        agent.usage.output_since_start = self.rollout.output.since_start(self.owner.owner);
        if self.process.suspended {
            agent.activity = Activity::Suspended;
            (agent.failure, agent.error_id) = (None, None);
            agent.activity_source = "native process suspension state".into();
            agent.activity_since_ms = None;
        }
        written
    }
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
pub(super) fn context_details(mut verdict: Verdict, agent: &Agent) -> Verdict {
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
