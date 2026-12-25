//! What the passes before this one saw of each row: the events, the timeline
//! and the output of its last hour, the sessions that have ended, and which rows
//! a pass that could not read everything leaves as they were.

use super::DEFAULT_GAP;
use crate::homes::PassHomes;
use crate::model::*;
use crate::output::{Hour, Output, Written, account_from, hour_from};
use crate::providers::t3_code::{Delegates, GRACE, Paused, Thread, Waiting, may_be_hosted};
use std::collections::{HashMap, HashSet, VecDeque};

/// The rows a pass cannot tell about: those of the homes whose directory
/// could not be looked at or whose collection was incomplete, and those of
/// the processes whose home it could not tell because of such a home. What
/// was last seen of them stands until a pass can tell.
#[derive(Default)]
pub(crate) struct Held {
    /// Home IDs.
    pub(super) homes: HashSet<String>,
    pub(super) processes: HashSet<ProcessKey>,
    pub(super) rows: HashSet<String>,
    /// See [`Snapshot::unobserved_parents`]: each is a child, although its row
    /// names no parent.
    orphans: HashSet<String>,
    /// The IDs of the homes the pass read.
    read: HashSet<String>,
}

impl Held {
    pub(super) fn homes(pass: &PerProvider<PassHomes>) -> Self {
        let ids = |of: fn(&PassHomes) -> &Vec<Home>| {
            pass.iter()
                .flat_map(move |(provider, homes)| {
                    of(homes).iter().map(move |home| home.id(provider))
                })
                .collect()
        };
        Self {
            homes: ids(|homes| &homes.unknown),
            read: ids(|homes| &homes.read),
            ..Self::default()
        }
    }

    /// A hold can cover a row, a home or a process. A process
    /// holds only a row of a home the pass read: a row of a home known to be
    /// gone ends, wherever its process may be now.
    fn holds(&self, id: &str, seen: &Seen) -> bool {
        self.rows.contains(id)
            || self.homes.contains(&seen.home_id)
            || (self.processes.contains(&seen.owner) && self.read.contains(&seen.home_id))
    }
}

/// Rows by their ID.
type Rows = HashMap<String, Seen>;

/// What [`History`] keeps of a row.
#[derive(Clone)]
struct Seen {
    name: String,
    activity: Activity,
    failure: Option<TurnFailure>,
    waiting_for: Option<WaitingFor>,
    /// When `activity` began, where the provider or a pass dated it.
    since_ms: Option<u64>,
    /// The last pass that read the row.
    read_ms: u64,
    /// Whether a pass since then could not read the row, which stays held.
    missed: bool,
    /// When the row's agent started.
    started_ms: Option<u64>,
    timeline: Vec<Stretch>,
    output: Output,
    parent: Option<String>,
    wait: Option<Wait>,
    /// The newest error of the row and the provider's date of it. Without
    /// the ID of its turn the date tells it from another.
    error: Option<(String, Option<u64>)>,
    provider: Provider,
    /// Of its conversation: the same in each process that resumes it.
    session_id: String,
    model: Option<String>,
    effort: Option<String>,
    project: Option<String>,
    worktree_of: Option<String>,
    home_id: String,
    owner: ProcessKey,
    /// Only a possible T3 Code session row can park or resume a thread.
    /// Its children and another session in a terminal keep their own events and hour.
    thread: Option<Thread>,
}

/// A row's wait for you. It goes on while the row is suspended or no pass can
/// tell its state.
#[derive(Clone, Copy)]
struct Wait {
    /// When the provider says that it began.
    since_ms: Option<u64>,
}

impl Wait {
    /// Compare only provider dates, before the pass supplies a missing one.
    fn after(old: Option<Self>, seen: &Seen) -> (Option<Self>, bool) {
        match seen.activity {
            Activity::Waiting => {}
            Activity::Suspended | Activity::Unknown => return (old, false),
            _ => return (None, false),
        }
        let since_ms = seen.since_ms;
        let Some(old) = old else {
            return (Some(Self { since_ms }), true);
        };
        let another = matches!((old.since_ms, since_ms), (Some(old), Some(new)) if new > old);
        let since_ms = since_ms.or(old.since_ms);
        (Some(Self { since_ms }), another)
    }
}

/// How far back a timeline goes.
const TIMELINE_MS: u64 = 60 * 60 * 1000;
/// At most this many stretches of a row are kept and sent.
const STRETCHES_MAX: usize = 100;
/// At most this many sessions that ended are kept and sent.
const ENDED_MAX: usize = 100;

/// What happened between the previous scan of a row and this one.
#[derive(Clone, Copy)]
enum Between {
    Observed,
    /// No pass read the row for a while. One that comes back goes on with its
    /// hour, but had no state to read while it was gone.
    Gap,
    /// Between two dated questions or errors we know when the second began,
    /// but not when the first ended.
    Calls {
        read_ms: u64,
        next_ms: u64,
    },
}

impl Between {
    /// `old` is the row in the pass before the one that read `seen`, and
    /// `calls` says that `seen` asks or fails anew.
    fn passes(old: Option<&Seen>, seen: &Seen, calls: bool, earlier: &Earlier<'_>) -> Self {
        let Some(last) = old else {
            return Self::Gap;
        };
        match seen.since_ms {
            Some(at) if calls && last.activity == seen.activity && at > last.read_ms => {
                Self::Calls {
                    read_ms: last.read_ms,
                    next_ms: at,
                }
            }
            _ if !earlier.gap && last.read_lately(earlier.at_ms) => Self::Observed,
            _ => Self::Gap,
        }
    }
}

/// What the rows of the pass at `at_ms` go on from.
struct Earlier<'a> {
    at_ms: u64,
    /// Whether the pass comes after a gap.
    gap: bool,
    held: &'a Held,
    /// The rows of the pass before it, if there was one.
    rows: Option<&'a Rows>,
    /// The parked rows whose thread is back.
    resumed: HashMap<Thread, Seen>,
    /// The sessions that had ended and have their row again.
    back: Rows,
}

/// What a row did up to the pass at `at_ms`, which read it as `seen`, after
/// `old` of an earlier pass. What a pass read stays as it was read, whatever
/// date a provider gives later: that can be the start of a turn that stopped
/// or waited since, or of one whose process was gone for a while. Such a date
/// only places the present state in time that no pass read.
fn timeline(old: Option<&Seen>, seen: &Seen, at_ms: u64, between: Between) -> Vec<Stretch> {
    let mut timeline = old.map_or_else(Vec::new, |old| old.timeline.clone());
    // The clock can have gone back.
    timeline.retain(|stretch| stretch.since_ms <= at_ms);
    let started_ms = seen.started_ms.filter(|&at| at <= at_ms).unwrap_or(0);
    // When what the scan at `read_ms` saw is no longer known. A state that
    // began at that scan keeps the millisecond.
    let known_until = |read_ms| {
        let point = timeline.last().is_some_and(|s| s.since_ms == read_ms);
        read_ms + u64::from(point)
    };
    if let Between::Calls { read_ms, next_ms } = between {
        // Adjacent questions or errors leave no unknown time.
        let next_ms = next_ms.max(started_ms);
        let end_ms = known_until(read_ms);
        if end_ms < next_ms {
            begin(&mut timeline, Activity::Unknown, end_ms);
        }
        timeline.push(Stretch::new(seen.activity, next_ms));
    } else {
        let read_ms = old.map(|old| old.read_ms.min(at_ms));
        if let Some(read_ms) = read_ms.filter(|_| matches!(between, Between::Gap)) {
            let end_ms = known_until(read_ms);
            begin(&mut timeline, Activity::Unknown, end_ms);
        }
        // A row's first state can have begun before the first pass that read
        // it, though not before its agent started.
        let first = match timeline.as_slice() {
            [] => true,
            [only] => only.activity == seen.activity,
            _ => false,
        };
        let since_ms = seen
            .since_ms
            .map(|at| at.max(started_ms))
            .filter(|&at| first || read_ms.is_none_or(|read_ms| at > read_ms));
        begin(&mut timeline, seen.activity, since_ms.unwrap_or(at_ms));
    }
    // A more precise description is not evidence that a new wait began.
    if seen.activity == Activity::Waiting
        && let Some(wait) = timeline.last_mut()
    {
        wait.waiting_for = seen.waiting_for;
    }
    let start = at_ms.saturating_sub(TIMELINE_MS);
    let over = timeline
        .iter()
        .skip(1)
        .take_while(|next| next.since_ms <= start);
    let over = over
        .count()
        .max(timeline.len().saturating_sub(STRETCHES_MAX));
    timeline.drain(..over);
    timeline
}

/// Let `timeline` go on with `activity` from `since_ms`.
fn begin(timeline: &mut Vec<Stretch>, activity: Activity, since_ms: u64) {
    while timeline.last().is_some_and(|last| {
        last.since_ms > since_ms || (last.since_ms == since_ms && last.activity != activity)
    }) {
        timeline.pop();
    }
    if timeline.last().is_none_or(|last| last.activity != activity) {
        timeline.push(Stretch::new(activity, since_ms));
    }
}

/// The rows above the row `id`, its parent first.
fn ancestors<'a>(rows: &'a Rows, id: &str) -> impl Iterator<Item = (&'a str, &'a Seen)> {
    let parent = |id: &str| {
        let (id, seen) = rows.get_key_value(rows.get(id)?.parent.as_deref()?)?;
        Some((id.as_str(), seen))
    };
    // No row is its own ancestor. The bound ends the walk if one were.
    std::iter::successors(parent(id), move |(id, _)| parent(id)).take(rows.len())
}

/// Move what each row that ended wrote to the nearest row above it that
/// `stays`, or to the topmost, which can be parked. The topmost ends as a
/// root row, also where its parent ended in a pass that could not tell of
/// it. A row whose output moved counts from then on when it comes back.
fn hand_on(rows: &mut Rows, stays: impl Fn(&str, &Seen) -> bool) {
    let ended = rows.iter().filter(|(id, seen)| !stays(id, seen));
    let heirs: Vec<(String, Option<String>)> = ended
        .map(|(id, _)| {
            let mut heir = None;
            for (above, seen) in ancestors(rows, id) {
                heir = Some(above.to_owned());
                if stays(above, seen) {
                    break;
                }
            }
            (id.clone(), heir)
        })
        .collect();
    for (id, heir) in heirs {
        let Some(seen) = rows.get_mut(&id) else {
            continue;
        };
        let Some(heir) = heir else {
            seen.parent = None;
            continue;
        };
        let (output, home) = (std::mem::take(&mut seen.output), seen.home_id.clone());
        if let Some(above) = rows.get_mut(&heir) {
            above.output.absorb(&above.home_id, &output, &home);
        }
    }
}

/// The longest rest between two passes that is no gap.
const REST_MS: u64 = DEFAULT_GAP.as_millis() as u64;
/// The time from one pass to the next that is no gap: at the slowest pace a
/// whole rest, and the second pass itself.
const LATELY_MS: u64 = REST_MS + 10_000;

/// Whether at most `most` ms passed from `then` to `at_ms`. After the clock
/// went back nothing is recent.
fn within(most: u64, then: u64, at_ms: u64) -> bool {
    at_ms.checked_sub(then).is_some_and(|ms| ms <= most)
}

impl Seen {
    /// What the pass at `at_ms` read of `agent`.
    fn of(agent: &Agent, at_ms: u64) -> Self {
        let since_ms = agent.activity_since_ms;
        let failed_ms = since_ms.filter(|_| agent.activity == Activity::Failed);
        let error = agent.error_id.clone();
        let error = error.or(failed_ms.map(|at| at.to_string()));
        Self {
            name: agent.name.clone(),
            activity: agent.activity,
            failure: agent.failure,
            waiting_for: agent.waiting_for,
            since_ms: since_ms.filter(|&at| at <= at_ms),
            read_ms: at_ms,
            missed: false,
            started_ms: agent.started_at_ms,
            timeline: Vec::new(),
            output: Output::default(),
            parent: agent.parent_id.clone(),
            wait: None,
            error: error.map(|id| (id, since_ms)),
            provider: agent.provider,
            session_id: agent.conversation.session_id.clone(),
            model: agent.model.clone(),
            effort: agent.effort.clone(),
            project: agent.project.clone(),
            worktree_of: agent.worktree_of.clone(),
            home_id: agent.home_id.clone(),
            owner: agent.owner,
            thread: may_be_hosted(agent)
                .then(|| (agent.provider, agent.conversation.session_id.clone())),
        }
    }

    /// Whether the state is another than that of the row `before`.
    fn turned(&self, before: Option<&Self>) -> bool {
        before.is_none_or(|row| row.activity != self.activity)
    }

    /// Whether the row shows an error that it did not show `before`. A row can
    /// show one error more than once: a dialog, or a part of its transcript
    /// still to be read, comes in between.
    fn fails(&self, before: Option<&Self>) -> bool {
        let known = before.and_then(|row| row.error.as_ref());
        self.activity == Activity::Failed
            && match (&self.error, known) {
                // What went back to an earlier turn has its older error.
                (Some((id, at)), Some((last, before))) => {
                    id != last && (at.is_none() || at >= before)
                }
                _ => self.turned(before),
            }
    }

    /// A pass dates only a state it saw begin. A row that is not new,
    /// or that the last passes could not read, may have had it long before.
    fn observed_since(&self, old: Option<&Self>) -> Option<u64> {
        match old {
            Some(old) if old.activity == Activity::Unknown || !old.read_lately(self.read_ms) => {
                None
            }
            Some(old) if old.activity == self.activity => old.since_ms,
            Some(_) => Some(self.read_ms),
            None => self
                .started_ms
                .is_some_and(|then| within(LATELY_MS, then, self.read_ms))
                .then_some(self.read_ms),
        }
    }

    /// Whether the time since a pass read the row is no gap in what is known
    /// of it.
    fn read_lately(&self, at_ms: u64) -> bool {
        let most = if self.missed { REST_MS } else { LATELY_MS };
        within(most, self.read_ms, at_ms)
    }

    /// Whether the two rows show one error of one session.
    fn same_error(&self, other: &Self) -> bool {
        let errors = self.error.as_ref().zip(other.error.as_ref());
        (self.provider, &self.home_id, &self.session_id)
            == (other.provider, &other.home_id, &other.session_id)
            && errors.is_some_and(|((id, _), (other, _))| id == other)
    }

    fn event(&self, id: &str, kind: EventKind, at_ms: u64) -> Event {
        Event {
            at_ms,
            kind,
            provider: self.provider,
            home_id: self.home_id.clone(),
            row_id: id.to_owned(),
            name: self.name.clone(),
            waiting_for: if kind == EventKind::Waiting {
                self.waiting_for
            } else {
                None
            },
            failure: if kind == EventKind::Failed {
                self.failure
            } else {
                None
            },
            model: self.model.clone(),
            effort: self.effort.clone(),
        }
    }

    /// The session `id`, which ended.
    fn told(&self, id: &str, hour_from_ms: u64) -> EndedSession {
        let hour = self.output.hour(hour_from_ms);
        let known = hour.tokens > 0 || self.output.is_counted();
        EndedSession {
            row_id: id.to_owned(),
            provider: self.provider,
            home_id: self.home_id.clone(),
            name: self.name.clone(),
            project: self.project.clone(),
            worktree_of: self.worktree_of.clone(),
            last_seen_ms: self.read_ms,
            timeline: self.timeline.clone(),
            output_last_hour: known.then_some(hour.tokens),
            output_counted_since_ms: hour.since_ms.filter(|_| known),
        }
    }
}

/// A row of a T3 Code thread that left a pass while the thread waits for its
/// delegates.
struct Parked {
    seen: Seen,
    thread: Thread,
    /// Only a previously verified delegate can sustain a wait through
    /// a gap in its home.
    delegates: Delegates,
    /// The last verified hosts still matter between the last delegate
    /// and the lead's next turn.
    hosts: HashSet<ProcessKey>,
    confirmed_ms: u64,
}

impl Parked {
    fn new(seen: &Seen, waiting: &Waiting, confirmed_ms: u64) -> Self {
        Self {
            seen: seen.clone(),
            thread: waiting.thread.clone(),
            delegates: waiting.delegates.clone(),
            hosts: waiting.delegates.values().copied().collect(),
            confirmed_ms,
        }
    }

    /// Only a fresh read can renew the handoff. Even while a home is
    /// unreadable, a fresh read can revoke a previous link.
    fn confirm(&mut self, waiting: Option<&Waiting>, paused: &Paused, at_ms: u64) {
        if !paused.fresh {
            return;
        }
        if waiting.is_some_and(|w| w.delegates == self.delegates) {
            self.confirmed_ms = at_ms;
            return;
        }
        let held = paused.held_delegates.get(&self.thread);
        self.delegates.retain(|d, host| {
            let Some(&current) = held.and_then(|links| links.get(d)) else {
                return false;
            };
            *host = current;
            paused.hosts.contains(host)
        });
        if let Some(waiting) = waiting {
            self.delegates
                .extend(waiting.delegates.iter().map(|(d, h)| (d.clone(), *h)));
        }
        if !self.delegates.is_empty() {
            self.hosts.clear();
            self.hosts.extend(self.delegates.values().copied());
            self.confirmed_ms = at_ms;
        } else if paused.resuming.contains(&self.thread) && !self.hosts.is_disjoint(&paused.hosts) {
            self.confirmed_ms = at_ms;
        }
    }

    fn stands(&self, waiting: Option<&Waiting>, paused: &Paused, at_ms: u64) -> bool {
        // A hidden lead may already have returned on another host.
        paused.unread.contains(&self.thread)
            || waiting.is_some()
            || (!self.hosts.is_disjoint(&paused.hosts)
                && (paused.resuming.contains(&self.thread)
                    || at_ms.saturating_sub(self.confirmed_ms) < GRACE.as_millis() as u64))
    }
}

/// The verified rows of the latest complete pass, and the lifecycle events of
/// one process's passes, newest first: a row first observed, no longer
/// observed, or entering `waiting` or `suspended`. A kept row has shown a
/// prompt. Kept rows are never shown: they only judge the rows a pass finds.
#[derive(Default)]
pub(crate) struct History {
    /// `None` before the first complete pass.
    rows: Option<Rows>,
    /// The parked rows by row ID: neither ended nor, when a row of their
    /// thread comes back, started.
    parked: HashMap<String, Parked>,
    /// A lead can first disappear during a failed read. Date its grace
    /// from the answer used to recognize the wait, not from this gap.
    last_answer_ms: u64,
    /// Since when the last hour of the rows can be counted.
    hour_from_ms: u64,
    /// The rows without a parent that ended, by row ID, which no kept or
    /// parked row has. The one read last is at the end. What any other row
    /// wrote has gone on to one above it.
    ended: Vec<(String, Seen)>,
    events: VecDeque<Event>,
    /// Only the interactive terminal keeps a longer scrollback. Machine
    /// snapshots and the browser keep the published limit of 30.
    pub(super) terminal: bool,
    /// See [`Snapshot::calls`].
    calls: u64,
}

impl History {
    /// Move each session row of a pass with no prompt seen to
    /// [`Snapshot::promptless`], with the decision that says so. A row kept
    /// on the same process has shown a prompt, as has a row with a child row
    /// in the pass, and so has every row of a conversation that one of these
    /// rows belongs to.
    pub(crate) fn settle(&self, snapshot: &mut Snapshot, verdicts: &mut [Verdict]) {
        let parents: HashSet<String> = snapshot
            .agents
            .iter()
            .filter_map(|a| a.parent_id.clone())
            .collect();
        for agent in &mut snapshot.agents {
            let kept = self.rows.as_ref().and_then(|rows| rows.get(&agent.id));
            if parents.contains(&agent.id) || kept.is_some_and(|seen| seen.owner == agent.owner) {
                agent.prompt = Prompt::Seen;
            }
        }
        let seen: HashSet<Conversation> = snapshot
            .agents
            .iter()
            .filter(|a| a.prompt == Prompt::Seen)
            .map(|a| a.conversation.clone())
            .collect();
        for agent in &mut snapshot.agents {
            if seen.contains(&agent.conversation) {
                agent.prompt = Prompt::Seen;
            }
        }
        let (rows, promptless): (Vec<_>, Vec<_>) = std::mem::take(&mut snapshot.agents)
            .into_iter()
            .partition(|a| a.prompt == Prompt::Seen);
        snapshot.agents = rows;
        for session in &promptless {
            let Prompt::NotSeen(why) = &session.prompt else {
                continue;
            };
            for verdict in verdicts
                .iter_mut()
                .filter(|v| v.row_id.as_deref() == Some(session.id.as_str()))
            {
                let shown_by = std::mem::replace(&mut verdict.reason, NO_PROMPT_SEEN.into());
                verdict.status = VerdictStatus::Rejected;
                verdict.row_id = None;
                verdict.details = std::iter::once(shown_by)
                    .chain(why.iter().cloned())
                    .collect();
            }
        }
        snapshot.promptless = promptless;
    }

    /// Take a complete pass into the history, and give it what the history
    /// knows: its events, the waits it saw begin, and when the state of each
    /// row began.
    pub(crate) fn record(
        &mut self,
        snapshot: &mut Snapshot,
        written: &HashMap<String, Written>,
        gap: bool,
        mut held: Held,
        paused: &Paused,
    ) {
        held.orphans.clone_from(&snapshot.unobserved_parents);
        let at_ms = snapshot.captured_at_ms;
        self.observe(&snapshot.agents, at_ms, gap, &held, paused);
        self.read_output(written, snapshot.captured_at_ms);
        self.date(&mut snapshot.agents);
        snapshot.events = self.events();
        snapshot.calls = self.calls;
        let ended = self.ended.iter().rev();
        snapshot.ended_sessions = ended
            .map(|(id, seen)| seen.told(id, self.hour_from_ms))
            .collect();
    }

    /// Compare the verified rows of a complete pass, observed at `at_ms`,
    /// with those kept, and keep them for the next. The first pass has none
    /// to compare with, and a pass after a gap records nothing either. The
    /// pass cannot tell about the rows `held` holds: a kept one stays, and
    /// its absence ends nothing. A session that ended and has its row again
    /// goes on with its hour and its question or error too, as when its
    /// process opens another one for a while.
    pub(crate) fn observe(
        &mut self,
        agents: &[Agent],
        at_ms: u64,
        gap: bool,
        held: &Held,
        paused: &Paused,
    ) {
        let rows = agents.iter().map(|a| (a.id.clone(), Seen::of(a, at_ms)));
        let mut current: Rows = rows.collect();
        let mut previous = self.rows.take();
        if let Some(previous) = &mut previous {
            hand_on(previous, |id, seen| {
                current.contains_key(id) || held.holds(id, seen)
            });
        }
        let left = previous.iter().flatten();
        let left = left.filter(|(id, seen)| !current.contains_key(*id) && !held.holds(id, seen));
        let (resumed, unparked) = self.park(left, &current, paused, at_ms);
        let back = |(id, _): &mut (String, Seen)| current.contains_key(id);
        let earlier = Earlier {
            at_ms,
            gap,
            held,
            rows: previous.as_ref(),
            resumed,
            back: self.ended.extract_if(.., back).collect(),
        };
        self.name_models(&current);
        for (id, seen) in &mut current {
            if let Some(kind) = self.go_on(id, seen, &earlier) {
                self.events.push_front(seen.event(id, kind, at_ms));
            }
        }
        let mut gone = Vec::new();
        for (id, mut seen) in previous.into_iter().flatten() {
            if current.contains_key(&id) || self.parked.contains_key(&id) {
                continue;
            }
            if held.holds(&id, &seen) {
                seen.missed = true;
                current.insert(id, seen);
            } else {
                gone.push((id, seen));
            }
        }
        gone.extend(unparked);
        for (id, seen) in gone.iter().filter(|_| !gap) {
            let event = seen.event(id, EventKind::Ended, at_ms);
            self.events.push_front(event);
        }
        self.events.truncate(if self.terminal {
            super::TERMINAL_EVENTS
        } else {
            JSON_EVENTS
        });
        self.end(gone, at_ms);
        self.rows = Some(current);
    }

    /// Park the session rows that `left` while their thread waits, as `paused`
    /// says, and give those that are parked no more: by thread where a row of
    /// the thread is back, which starts nothing, and then the rows that end.
    /// A parked row ends once its thread neither waits nor resumes, after
    /// [`GRACE`] for the handoff from its last delegate to its next turn while
    /// its host runs, and at once when it does not.
    fn park<'a>(
        &mut self,
        left: impl Iterator<Item = (&'a String, &'a Seen)>,
        current: &Rows,
        paused: &Paused,
        at_ms: u64,
    ) -> (HashMap<Thread, Seen>, Vec<(String, Seen)>) {
        if paused.fresh {
            self.last_answer_ms = at_ms;
        }
        let waits: HashMap<_, _> = paused.waiting.iter().map(|w| (&w.thread, w)).collect();
        for (id, seen) in left {
            if let Some(waiting) = seen.thread.as_ref().and_then(|t| waits.get(t)) {
                let parked = Parked::new(seen, waiting, self.last_answer_ms);
                self.parked.insert(id.clone(), parked);
            }
        }
        let live: HashSet<_> = current.values().filter_map(|s| s.thread.as_ref()).collect();
        let (mut resumed, mut over) = (HashMap::new(), Vec::new());
        self.parked.retain(|id, parked| {
            if live.contains(&parked.thread) {
                resumed.insert(parked.thread.clone(), parked.seen.clone());
                return false;
            }
            let waiting = waits.get(&parked.thread).copied();
            parked.confirm(waiting, paused, at_ms);
            let stands = parked.stands(waiting, paused, at_ms);
            if !stands {
                over.push((id.clone(), parked.seen.clone()));
            }
            stands
        });
        (resumed, over)
    }

    /// A row often has no model yet in the pass that first shows it.
    fn name_models(&mut self, current: &Rows) {
        for event in self.events.iter_mut().filter(|e| e.model.is_none()) {
            if let Some(seen) = current.get(&event.row_id)
                && seen.model.is_some()
            {
                event.model.clone_from(&seen.model);
                event.effort.clone_from(&seen.effort);
            }
        }
    }

    /// Let the row `id` go on from what `earlier` passes saw of it, count
    /// whether it calls you, and tell which event that is.
    fn go_on(&mut self, id: &str, seen: &mut Seen, earlier: &Earlier<'_>) -> Option<EventKind> {
        let old = earlier.rows.and_then(|rows| rows.get(id));
        let parked = seen.thread.as_ref().and_then(|t| earlier.resumed.get(t));
        let left = parked.or_else(|| earlier.back.get(id));
        let before = old.or(left);
        let (wait, asks) = Wait::after(before.and_then(|row| row.wait), seen);
        seen.wait = wait;
        let fails = seen.fails(before);
        // What you resume in another process is another row.
        let ended = self.ended.iter().map(|(_, row)| row);
        let mut others = earlier.rows.into_iter().flat_map(Rows::values).chain(ended);
        let told = fails && others.any(|row| row.same_error(seen));
        if !fails || seen.error.is_none() {
            let known = before.and_then(|row| row.error.clone());
            seen.error = known.or(seen.error.take());
        }
        // An error of a subagent goes to the agent that started it. What is
        // resumed shows the error it had before, and a long transcript can
        // take some passes to be read to an old one.
        let lately = |at| within(LATELY_MS, at, earlier.at_ms);
        let child = seen.parent.is_some() || earlier.held.orphans.contains(id);
        let news = !child && seen.since_ms.is_none_or(lately);
        let calls = asks || fails && news && !told;
        self.calls += u64::from(earlier.rows.is_some() && calls);

        let compare = earlier.rows.is_some() && !earlier.gap;
        let between = Between::passes(old, seen, asks || fails, earlier);
        if compare && seen.since_ms.is_none() {
            seen.since_ms = seen.observed_since(old);
        }
        seen.timeline = timeline(before, seen, earlier.at_ms, between);
        seen.output = match (old, left) {
            (Some(old), _) => old.output.clone(),
            (None, Some(left)) => left.output.resumed(),
            (None, None) => Output::default(),
        };
        match old {
            _ if !compare => None,
            Some(_) if fails => Some(EventKind::Failed),
            Some(_) if seen.activity == Activity::Failed => None,
            Some(_) if seen.turned(before) || matches!(between, Between::Calls { .. }) => {
                EventKind::for_activity(seen.activity)
            }
            Some(_) => None,
            None => parked.is_none().then_some(EventKind::Started),
        }
    }

    /// Keep the sessions among the rows that are `gone` for the hour that
    /// their timelines tell.
    fn end(&mut self, gone: Vec<(String, Seen)>, at_ms: u64) {
        let sessions = gone.into_iter().filter(|(_, seen)| seen.parent.is_none());
        self.ended.extend(sessions);
        self.ended
            .retain(|(_, seen)| within(TIMELINE_MS, seen.read_ms, at_ms));
        self.ended
            .sort_unstable_by(|(a, x), (b, y)| (x.read_ms, a).cmp(&(y.read_ms, b)));
        let over = self.ended.len().saturating_sub(ENDED_MAX);
        self.ended.drain(..over);
    }

    /// Add what is new in the rows of the pass just observed, at `at_ms`:
    /// `written` has it by row.
    fn read_output(&mut self, written: &HashMap<String, Written>, at_ms: u64) {
        let rows = self.rows.get_or_insert_default();
        for (id, seen) in &mut *rows {
            seen.output.read(written.get(id), at_ms);
        }
        for (_, seen) in &mut self.ended {
            seen.output.read(None, at_ms);
        }
        let ended = self.ended.iter().map(|(_, seen)| seen);
        let outputs = rows.values().chain(ended).map(|seen| &seen.output);
        self.hour_from_ms = hour_from(outputs, at_ms).unwrap_or(0);
    }

    /// Date the state of each row of the pass just observed, and tell its
    /// last hour. Nothing dates an unknown state.
    pub(crate) fn date(&self, agents: &mut [Agent]) {
        let mut wrote: HashMap<&str, Hour> = HashMap::new();
        for (rows, id) in self
            .rows
            .iter()
            .flat_map(|rows| rows.keys().map(move |id| (rows, id)))
        {
            let hour = rows[id].output.hour(self.hour_from_ms);
            for id in std::iter::once(id.as_str()).chain(ancestors(rows, id).map(|(id, _)| id)) {
                wrote.entry(id).or_default().add(hour);
            }
        }
        for agent in agents {
            let seen = self.rows.as_ref().and_then(|rows| rows.get(&agent.id));
            // No tokens at all is no zero while the row's own are not counted.
            let hour = wrote.get(agent.id.as_str()).filter(|hour| {
                hour.tokens > 0 || seen.is_some_and(|seen| seen.output.is_counted())
            });
            agent.usage.output_last_hour = hour.map(|hour| hour.tokens);
            agent.usage.output_counted_since_ms = hour.and_then(|hour| hour.since_ms);
            agent.activity_since_ms = seen
                .filter(|_| agent.activity != Activity::Unknown)
                .and_then(|seen| seen.since_ms);
            agent.timeline = seen.map_or_else(Vec::new, |seen| seen.timeline.clone());
        }
    }

    /// Tell each account of the pass just recorded what was written on it in
    /// the last hour. `signed_in` says since when a home is signed in to its
    /// account, as `SignIns::signed_in_since` does. A session is the row of
    /// `agents` with none of them above it, or one that ended.
    pub(crate) fn attribute(
        &self,
        accounts: &mut [AccountUsage],
        agents: &[Agent],
        at_ms: u64,
        mut signed_in: impl FnMut(Provider, &str) -> Option<u64>,
    ) {
        let shown: HashSet<_> = agents.iter().map(|agent| agent.id.as_str()).collect();
        let open = self.rows.iter().flat_map(|rows| {
            rows.iter().filter_map(|(id, seen)| {
                let above = ancestors(rows, id).map(|(id, _)| id);
                let shown = std::iter::once(id.as_str())
                    .chain(above)
                    .filter(|id| shown.contains(id));
                Some((shown.last()?, seen))
            })
        });
        let ended = self.ended.iter().map(|(id, seen)| (id.as_str(), seen));
        let sessions: Vec<_> = open.chain(ended).collect();
        for account in accounts {
            let home = account.home_id.as_str();
            let from_ms = match signed_in(account.provider, home) {
                None => continue,
                Some(0) => self.hour_from_ms,
                Some(since_ms) => {
                    let outputs = sessions.iter().map(|(_, seen)| &seen.output);
                    account_from(outputs, since_ms).max(self.hour_from_ms)
                }
            };
            let hours = sessions
                .iter()
                .map(|&(id, seen)| (id, seen.output.hour_of(&seen.home_id, home, from_ms)));
            let since_ms = hours.clone().filter_map(|(_, hour)| hour.since_ms).min();
            let Some(since_ms) = since_ms.filter(|&since_ms| since_ms <= at_ms) else {
                continue;
            };
            let output = AccountOutput::new(hours.map(|(id, hour)| (id, hour.tokens)), since_ms);
            // No tokens at all is no zero while no session of the home is counted.
            let counted = |seen: &Seen| seen.home_id == home && seen.output.is_counted();
            account.output = (output.output_last_hour > 0
                || sessions.iter().any(|(_, seen)| counted(seen)))
            .then_some(output);
        }
    }

    pub(crate) fn events(&self) -> Vec<Event> {
        self.events.iter().cloned().collect()
    }

    /// Whether a row is parked.
    pub(crate) fn parks(&self) -> bool {
        !self.parked.is_empty()
    }

    /// A missing row of a held thread cannot prove that its process ended.
    pub(super) fn held_threads(&self, held: &Held) -> HashSet<Thread> {
        if held.homes.is_empty() && held.processes.is_empty() && held.rows.is_empty() {
            return HashSet::new();
        }
        self.rows
            .iter()
            .flatten()
            .chain(self.parked.iter().map(|(id, p)| (id, &p.seen)))
            .filter(|(id, seen)| held.holds(id, seen))
            .filter_map(|(_, seen)| seen.thread.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests;
