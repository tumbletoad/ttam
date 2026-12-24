use crate::branch::Branches;
use crate::live_usage::{Admission, Starts, Working};
use crate::output::{Hour, Output, Written, hour_from};
use crate::pace::Paces;
use crate::providers::t3_code::{Delegates, GRACE, Paused, T3Code, Thread, Waiting, may_be_hosted};
use crate::watch::Subject;
use crate::{
    homes::{Looks, PassHomes},
    model::*,
    platform::{Platform, owner_process, process_label, provider_for_process, rejected_candidate},
    providers::Sessions,
    settings::Settings,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// The gap of `ttam query`, `ttam stream` and the terminal view, whose
/// passes follow each other at the interval unless the machine sleeps or a
/// consumer rests.
pub(crate) const DEFAULT_GAP: Duration = Duration::from_secs(60);

/// What a pass does about the live usage queries that are due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UsagePass {
    /// It starts none.
    Cached,
    /// It starts them, while anyone can see the answers, and shows the
    /// answers that have arrived.
    Live,
    /// It starts them and waits for their answers, as a one-shot mode does.
    Awaited,
}

impl From<UsageMode> for UsagePass {
    fn from(usage: UsageMode) -> Self {
        match usage {
            UsageMode::Cached => Self::Cached,
            UsageMode::Live => Self::Live,
        }
    }
}

/// The account rows a snapshot shows: `readings` as they stand at `at_ms`,
/// once nothing can change them any more, beside those of the last hour.
fn show_usage(snapshot: &mut Snapshot, readings: &[AccountReading], paces: &mut Paces, at_ms: u64) {
    snapshot.account_usage = readings.iter().map(|r| r.resolve(at_ms)).collect();
    paces.record(&mut snapshot.account_usage, at_ms);
    snapshot.usage_at_ms = Some(at_ms);
}

pub struct Collector {
    settings: Settings,
    platform: Platform,
    sessions: PerProvider<Box<dyn Sessions>>,
    generation: u64,
    history: History,
    t3_code: T3Code,
    cpu_history: HashMap<ProcessKey, VecDeque<f32>>,
    /// Also holds the user home the default homes and account files are in.
    sign_ins: crate::sign_in::SignIns,
    account_usage: crate::account_usage::AccountUsageCollector,
    live_usage: Option<crate::live_usage::LiveUsageService>,
    branches: Branches,
    paces: Paces,
    /// How many due usage queries a pass that does not wait for them starts.
    admission: Admission,
    /// The passive account readings of the latest collection, before the
    /// live state was merged in.
    passive_usage: Vec<AccountReading>,
    refresh_usage: Arc<AtomicBool>,
    /// Whether anyone can see the account usage of a live pass: false while
    /// the terminal view draws none. A live pass then starts only what `u`
    /// asked for.
    usage_shown: Arc<AtomicBool>,
    /// Set to end: the pass in progress reads no further Codex ownership or
    /// metadata, starts no usage query and ends the running ones, and its
    /// snapshot is incomplete.
    stop: Arc<AtomicBool>,
    verdicts: Vec<Verdict>,
    /// The homes that do not exist yet (see [`crate::homes::settle`]).
    pending: PerProvider<Vec<std::path::PathBuf>>,
    /// The folders beneath which a process alone adds no home
    /// ([`crate::homes::adopt`]).
    temp_roots: Vec<std::path::PathBuf>,
    /// When the latest complete pass finished.
    finished: Option<Instant>,
    /// A rest between two passes longer than this is a gap: the pass after
    /// it knows no CPU rate, starts the CPU history again, is settling and
    /// records no lifecycle event. A rate over the whole rest would read as
    /// current, sessions that started during it can need another pass to be
    /// found, and what changed during it happened at no moment a pass saw.
    gap: Duration,
    settling: bool,
}
impl Collector {
    /// A collector whose live passes admit usage queries as `admission` says.
    pub fn new(settings: Settings, admission: Admission) -> Self {
        crate::watch::collecting(|| Self::build(settings, admission))
    }
    fn build(settings: Settings, admission: Admission) -> Self {
        let sign_ins = crate::sign_in::SignIns::from_env(settings.keychain);
        let live_usage = (settings.live_usage == Some(true)).then(|| {
            crate::live_usage::LiveUsageService::new(
                sign_ins.user_home().map(Into::into),
                settings.homes.clone(),
                &settings.queries,
            )
        });
        let pending = PerProvider::from_fn(|p| crate::homes::pending(&settings.homes[p]));
        Self {
            settings,
            pending,
            temp_roots: crate::homes::temp_roots(),
            platform: Platform::new(),
            sessions: crate::providers::sessions(),
            generation: 0,
            history: History::default(),
            t3_code: T3Code::default(),
            cpu_history: HashMap::new(),
            sign_ins,
            account_usage: crate::account_usage::AccountUsageCollector::new(),
            live_usage,
            branches: Branches::default(),
            paces: Paces::default(),
            admission,
            passive_usage: Vec::new(),
            refresh_usage: Arc::new(AtomicBool::new(false)),
            usage_shown: Arc::new(AtomicBool::new(true)),
            stop: Arc::new(AtomicBool::new(false)),
            verdicts: Vec::new(),
            finished: None,
            gap: DEFAULT_GAP,
            settling: true,
        }
    }
    /// A collector whose passes end early once `stop` is set, together
    /// with the usage queries they started, and for which a rest longer
    /// than `gap` is a gap.
    pub fn with_stop(
        settings: Settings,
        admission: Admission,
        stop: Arc<AtomicBool>,
        gap: Duration,
    ) -> Self {
        Self {
            stop,
            gap,
            ..Self::new(settings, admission)
        }
    }
    /// Whether the latest pass may be incomplete, so another one is worth
    /// asking for: the first pass, the pass after a gap, and a pass in which
    /// a bounded read ran out of its budget.
    pub fn settling(&self) -> bool {
        self.settling
    }
    /// Per-candidate decisions from the latest `collect`, for `ttam explain`.
    pub fn verdicts(&self) -> &[Verdict] {
        &self.verdicts
    }
    /// The homes of the latest collection, also those found since start.
    pub fn homes(&self) -> &PerProvider<Vec<Home>> {
        &self.settings.homes
    }
    /// One pass, starting the live usage queries that are due.
    pub fn collect(&mut self) -> Snapshot {
        self.collect_with(UsageMode::Live)
    }
    /// One pass that starts live usage queries only when `usage` permits.
    pub fn collect_with(&mut self, usage: UsageMode) -> Snapshot {
        crate::watch::collecting(|| {
            let began = Instant::now();
            let scan = self.platform.scan();
            self.collect_from(scan, began, usage)
        })
    }
    /// The pass of a one-shot mode: it starts the live usage queries that
    /// are due and waits for them, bounded, so its snapshot is dated after
    /// every answer it shows.
    pub fn collect_once(&mut self) -> Snapshot {
        crate::watch::collecting(|| {
            let began = Instant::now();
            let scan = self.platform.scan();
            self.collect_from(scan, began, UsagePass::Awaited)
        })
    }
    /// Forget what is kept for `home`, which is no longer listed: a home made
    /// again at its path is a new home. Its live slot goes when the homes are
    /// next set.
    fn forget(&mut self, provider: Provider, home: &Home) {
        self.sign_ins.remove(provider, &home.path);
        self.account_usage.forget(provider, &home.path);
        self.sessions[provider].forget(&home.path);
    }
    /// One collection over an already scanned process inventory.
    fn collect_from(
        &mut self,
        process_snapshot: ProcessSnapshot,
        began: Instant,
        usage: impl Into<UsagePass>,
    ) -> Snapshot {
        let usage = usage.into();
        let gap = self
            .finished
            .is_some_and(|finished| began.saturating_duration_since(finished) > self.gap);
        let mut incomplete = false;
        let mut snapshot = Snapshot::empty();
        self.generation += 1;
        snapshot.generation = self.generation;
        snapshot.host = crate::platform::host_name().unwrap_or_else(|| "unknown host".into());
        #[cfg(target_os = "linux")]
        {
            snapshot.load_average = sysinfo::System::load_average()
                .ok()
                .map(|load| [load.one, load.five, load.fifteen]);
        }
        snapshot
            .diagnostics
            .extend(self.settings.diagnostics.clone());
        snapshot.diagnostics.extend(process_snapshot.diagnostics);
        let mut processes = process_snapshot.processes;
        let usage_queries = process_snapshot.usage_queries;
        let missed = process_snapshot.missed;
        let mut looks = Looks::default();
        let mut gone = Vec::new();
        for (provider, homes) in self.settings.homes.iter_mut() {
            crate::homes::settle(homes, &mut self.pending[provider], &mut looks);
            let in_use = crate::homes::in_use(provider, &processes, &missed);
            let pruned = crate::homes::prune(homes, in_use.as_ref(), &mut looks);
            gone.extend(pruned.into_iter().map(|home| (provider, home)));
        }
        for (provider, home) in &gone {
            self.forget(*provider, home);
        }
        let adopted = crate::homes::adopt(
            &mut self.settings.homes,
            &processes,
            self.sign_ins.user_home(),
            &self.temp_roots,
            &mut looks,
        );
        snapshot.diagnostics.extend(adopted.diagnostics);
        let homes = self.settings.homes.clone();
        if let Some(service) = &mut self.live_usage {
            for (provider, homes) in homes.iter() {
                service.set_homes(provider, homes);
            }
        }
        snapshot.homes = home_infos(&homes, &mut looks);
        for (provider, homes) in homes.iter() {
            snapshot
                .diagnostics
                .extend(crate::homes::absent(provider, homes, &mut looks));
        }
        let pass = PerProvider::from_fn(|provider| PassHomes::of(&homes[provider], &mut looks));
        let mut held = Held::homes(&pass);
        let mut written = HashMap::new();
        self.verdicts.clear();
        for (provider, sessions) in self.sessions.iter_mut() {
            for (home_id, mut result) in
                sessions.collect(&pass[provider], &mut processes, &missed, &self.stop)
            {
                if result.incomplete {
                    held.homes.insert(home_id.clone());
                }
                held.rows.extend(result.unread_rows.drain());
                written.extend(result.output_written.drain());
                incomplete |= absorb(&mut snapshot, &mut self.verdicts, home_id, result);
            }
            held.processes.extend(sessions.withheld());
            if self.stop.load(Ordering::Relaxed) {
                return snapshot;
            }
        }
        self.history.settle(&mut snapshot, &mut self.verdicts);
        // A session's own provider already decided on its process.
        let decided: HashSet<_> = snapshot
            .agents
            .iter()
            .chain(&snapshot.promptless)
            .map(|a| a.owner)
            .collect();
        for process in &processes {
            let verdict = match provider_for_process(process) {
                Some(_) if decided.contains(&process.key) => None,
                Some(provider) => self.sessions[provider].unowned(
                    process,
                    &homes[provider],
                    &pass[provider].read,
                    &mut looks,
                ),
                None => rejected(process),
            };
            self.verdicts.extend(verdict);
        }
        self.verdicts
            .extend(usage_queries.iter().filter_map(usage_query_verdict));
        let observed_owners: HashSet<_> = snapshot.agents.iter().map(|a| a.owner).collect();
        let mut owners = HashSet::new();
        crate::watch::reading(Subject::Processes, || {
            for owner in observed_owners {
                crate::watch::progress();
                match crate::platform::verify_process(owner) {
                    Ok(true)=>{owners.insert(owner);},
                    Ok(false)=>snapshot.diagnostics.push(Diagnostic::info("collector","A hosting process exited or changed identity during collection.")),
                    Err(_)=>snapshot.diagnostics.push(Diagnostic::warning("collector","A hosting process could not be reverified after reading metadata; its rows were omitted.")),
                }
            }
        });
        snapshot.agents.retain(|a| owners.contains(&a.owner));
        unique_rows(&mut snapshot.agents, &mut snapshot.diagnostics);
        for verdict in &mut self.verdicts {
            if verdict.status == VerdictStatus::Shown
                && verdict.process.is_some_and(|key| !owners.contains(&key))
            {
                verdict.status = VerdictStatus::Rejected;
                verdict.reason = format!(
                    "hosting process exited, changed identity or could not be reverified after metadata reads (was: {})",
                    verdict.reason
                );
            }
        }
        let ids: HashSet<_> = snapshot.agents.iter().map(|a| a.id.clone()).collect();
        for agent in &mut snapshot.agents {
            if agent.parent_id.as_ref().is_some_and(|p| !ids.contains(p)) {
                agent.parent_id = None;
                snapshot.unobserved_parents.insert(agent.id.clone());
                agent.notes.push("Parent is not currently observed.".into());
            }
        }
        for process in processes.iter().filter(|p| owners.contains(&p.key)) {
            snapshot.owners.insert(process.key, owner_process(process));
        }
        let paused = self.t3_code.paused(
            self.sign_ins.user_home(),
            &snapshot.agents,
            self.history.parks(),
            self.history.held_threads(&held),
            &processes,
            &mut snapshot.diagnostics,
        );
        self.verdicts
            .extend(paused.waiting.iter().map(waiting_verdict));
        hosts(
            &mut snapshot,
            &processes,
            &usage_queries,
            &owners,
            &paused.waiting,
            &mut self.cpu_history,
            gap,
        );
        if self.stop.load(Ordering::Relaxed) {
            return snapshot;
        }
        let (passive, mut diagnostics) =
            self.account_usage
                .collect(&mut self.sign_ins, &homes, &mut looks, Moment::now());
        snapshot.diagnostics.append(&mut diagnostics);
        settle_order(&mut snapshot);
        self.branches.set(&mut snapshot.agents, crate::branch::WAIT);
        let readings = self.poll_usage(passive, usage, &mut looks, &working(&snapshot.agents));
        let captured = now_ms();
        show_usage(&mut snapshot, &readings, &mut self.paces, captured);
        self.sign_ins
            .same_accounts(&homes, &mut looks, &mut snapshot.account_usage);
        snapshot.captured_at_ms = captured;
        self.history
            .record(&mut snapshot, &written, gap, &held, &paused);
        snapshot.collection_ms = began.elapsed().as_millis() as u64;
        self.settling = settles(self.generation, gap, incomplete);
        self.finished = Some(Instant::now());
        snapshot
    }
    /// Poll the live usage with `passive`, the passive readings, and
    /// `working` (see [`working`]).
    fn poll_usage(
        &mut self,
        passive: Vec<AccountReading>,
        usage: UsagePass,
        looks: &mut Looks,
        working: &Working,
    ) -> Vec<AccountReading> {
        let Some(service) = &mut self.live_usage else {
            return passive;
        };
        let force = self.refresh_usage.swap(false, Ordering::AcqRel);
        let starts = match usage {
            UsagePass::Cached => Starts::Nothing,
            UsagePass::Live | UsagePass::Awaited if force => Starts::All,
            UsagePass::Live if !self.usage_shown.load(Ordering::Acquire) => Starts::Nothing,
            UsagePass::Live | UsagePass::Awaited => Starts::Due,
        };
        self.passive_usage = passive;
        service.stop = Arc::clone(&self.stop);
        if usage == UsagePass::Awaited {
            service.finish(
                &mut self.sign_ins,
                looks,
                Instant::now(),
                starts,
                &self.passive_usage,
            )
        } else {
            service.poll(
                &mut self.sign_ins,
                looks,
                Instant::now(),
                starts,
                self.admission,
                &self.passive_usage,
                working,
            )
        }
    }
    /// Whether a pass that permits live usage can start any query: live usage
    /// is on and at least one provider is queried.
    pub fn queries_usage(&self) -> bool {
        self.live_usage
            .as_ref()
            .is_some_and(crate::live_usage::LiveUsageService::queries)
    }
}

/// The homes in which one of a pass's `agents` may work: a helper, not
/// among them, makes none active.
pub(crate) fn working(agents: &[Agent]) -> Working {
    agents
        .iter()
        .filter(|agent| agent.activity.may_work())
        .map(|agent| (agent.provider, agent.home_id.clone()))
        .collect()
}

/// The rows a pass cannot tell about: those of the homes whose directory
/// could not be looked at or whose collection was incomplete, and those of
/// the processes whose home it could not tell because of such a home. What
/// was last seen of them stands until a pass can tell.
#[derive(Default)]
pub(crate) struct Held {
    /// Home IDs.
    homes: HashSet<String>,
    processes: HashSet<ProcessKey>,
    rows: HashSet<String>,
    /// The IDs of the homes the pass read.
    read: HashSet<String>,
}

impl Held {
    fn homes(pass: &PerProvider<PassHomes>) -> Self {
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

/// What [`History`] keeps of a row.
#[derive(Clone)]
struct Seen {
    name: String,
    activity: Activity,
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
    provider: Provider,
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
    Gap,
    Questions { read_ms: u64, next_ms: u64 },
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
    if let Between::Questions { read_ms, next_ms } = between {
        // If the first question appeared at the scan itself, keep that
        // observed millisecond. Adjacent questions leave no unknown time.
        let next_ms = next_ms.max(started_ms);
        let point = timeline.last().is_some_and(|s| s.since_ms == read_ms);
        let end_ms = read_ms + u64::from(point);
        if end_ms < next_ms {
            begin(&mut timeline, Activity::Unknown, end_ms);
        }
        timeline.push(Stretch {
            activity: Activity::Waiting,
            since_ms: next_ms,
        });
    } else {
        let read_ms = old.map(|old| old.read_ms.min(at_ms));
        if let Some(read_ms) = read_ms.filter(|_| matches!(between, Between::Gap)) {
            begin(&mut timeline, Activity::Unknown, read_ms);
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
        timeline.push(Stretch { activity, since_ms });
    }
}

/// The rows above the row `id`, its parent first.
fn ancestors<'a>(
    rows: &'a HashMap<String, Seen>,
    id: &str,
) -> impl Iterator<Item = (&'a str, &'a Seen)> {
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
/// it. A subagent that comes back counts from then on.
fn hand_on(rows: &mut HashMap<String, Seen>, stays: impl Fn(&str, &Seen) -> bool) {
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

/// What a row and the rows below it wrote in the hour, by home.
#[derive(Default)]
struct Wrote<'a>(BTreeMap<&'a str, Hour>);

impl<'a> Wrote<'a> {
    fn add(&mut self, hours: impl Iterator<Item = (&'a str, Hour)>) {
        for (home, hour) in hours {
            self.0.entry(home).or_default().add(hour);
        }
    }

    fn all(&self) -> Hour {
        self.0.values().fold(Hour::default(), |mut all, hour| {
            all.add(*hour);
            all
        })
    }

    /// The part of each home that wrote, unless `home` wrote all of it.
    fn by_home(&self, home: &str) -> Vec<HomeOutput> {
        let wrote = self.0.iter().filter(|(_, hour)| hour.tokens > 0);
        if wrote.clone().all(|(&id, _)| id == home) {
            return Vec::new();
        }
        wrote
            .map(|(&id, hour)| HomeOutput {
                home_id: id.to_owned(),
                output_last_hour: hour.tokens,
                output_counted_since_ms: hour.since_ms,
            })
            .collect()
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

    fn event(&self, id: &str, kind: EventKind, at_ms: u64) -> Event {
        let name = &self.name;
        let message = match kind {
            EventKind::Started => format!("Observed {name}"),
            EventKind::Ended => format!("No longer observed: {name}"),
            EventKind::State => format!("{name}: {}", self.activity.label()),
        };
        Event {
            at_ms,
            message,
            kind,
            provider: Some(self.provider),
            label: name.clone(),
            row_id: Some(id.to_owned()),
            model: self.model.clone(),
            effort: self.effort.clone(),
        }
    }

    /// The session `id`, which ended.
    fn told(&self, id: &str, hour_from_ms: u64) -> EndedSession {
        let mut wrote = Wrote::default();
        wrote.add(self.output.hours(&self.home_id, hour_from_ms));
        let hour = wrote.all();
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
            output_by_home: wrote.by_home(&self.home_id),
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
    rows: Option<HashMap<String, Seen>>,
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
    /// See [`Snapshot::waits_begun`].
    waits_begun: u64,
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
        held: &Held,
        paused: &Paused,
    ) {
        self.observe(&snapshot.agents, snapshot.captured_at_ms, gap, held, paused);
        self.read_output(written, snapshot.captured_at_ms);
        self.date(&mut snapshot.agents);
        snapshot.events = self.events();
        snapshot.waits_begun = self.waits_begun;
        let ended = self.ended.iter().rev();
        snapshot.ended_sessions = ended
            .map(|(id, seen)| seen.told(id, self.hour_from_ms))
            .collect();
    }

    /// Compare the verified rows of a complete pass, observed at `at_ms`,
    /// with those kept, and keep them for the next. The first pass has none
    /// to compare with, and a pass after a gap records nothing either. The
    /// pass cannot tell about the rows `held` holds: a kept one stays, and
    /// its absence ends nothing. A session row of a thread that `paused`
    /// says waits and that leaves is parked, and a row of its thread that
    /// comes back starts nothing. A parked row ends once its thread neither
    /// waits nor resumes, after [`GRACE`] for the handoff from its last
    /// delegate to its next turn while its host runs, and at once when it
    /// does not. A session that ended and has its row again goes on with its
    /// hour too, as when its process opens another one for a while.
    pub(crate) fn observe(
        &mut self,
        agents: &[Agent],
        at_ms: u64,
        gap: bool,
        held: &Held,
        paused: &Paused,
    ) {
        let mut current: HashMap<_, _> = agents
            .iter()
            .map(|a| {
                let seen = Seen {
                    name: a.name.clone(),
                    activity: a.activity,
                    since_ms: a.activity_since_ms.filter(|&at| at <= at_ms),
                    read_ms: at_ms,
                    missed: false,
                    started_ms: a.started_at_ms,
                    timeline: Vec::new(),
                    output: Output::default(),
                    parent: a.parent_id.clone(),
                    wait: None,
                    provider: a.provider,
                    model: a.model.clone(),
                    effort: a.effort.clone(),
                    project: a.project.clone(),
                    worktree_of: a.worktree_of.clone(),
                    home_id: a.home_id.clone(),
                    owner: a.owner,
                    thread: may_be_hosted(a)
                        .then(|| (a.provider, a.conversation.session_id.clone())),
                };
                (a.id.clone(), seen)
            })
            .collect();
        let waits: HashMap<_, _> = paused.waiting.iter().map(|w| (&w.thread, w)).collect();
        if paused.fresh {
            self.last_answer_ms = at_ms;
        }
        let live: HashSet<_> = current.values().filter_map(|s| s.thread.clone()).collect();
        let mut previous = self.rows.take();
        if let Some(previous) = &mut previous {
            hand_on(previous, |id, seen| {
                current.contains_key(id) || held.holds(id, seen)
            });
        }
        for (id, seen) in previous.iter().flatten() {
            if !current.contains_key(id)
                && !held.holds(id, seen)
                && let Some(thread) = &seen.thread
                && let Some(&waiting) = waits.get(thread)
            {
                let parked = Parked {
                    seen: seen.clone(),
                    thread: thread.clone(),
                    delegates: waiting.delegates.clone(),
                    hosts: waiting.delegates.values().copied().collect(),
                    confirmed_ms: self.last_answer_ms,
                };
                self.parked.insert(id.clone(), parked);
            }
        }
        let mut resumed = HashMap::new();
        let mut unparked = Vec::new();
        let back: HashMap<_, _> = self
            .ended
            .extract_if(.., |(id, _)| current.contains_key(id))
            .collect();
        self.parked.retain(|id, parked| {
            let thread = &parked.thread;
            if live.contains(thread) {
                resumed.insert(thread.clone(), parked.seen.clone());
                return false;
            }
            let waiting = waits.get(thread).copied();
            parked.confirm(waiting, paused, at_ms);
            if parked.stands(waiting, paused, at_ms) {
                return true;
            }
            unparked.push((id.clone(), parked.seen.clone()));
            false
        });
        // A row often has no model yet in the pass that first shows it.
        for event in self.events.iter_mut().filter(|e| e.model.is_none()) {
            if let Some(seen) = event.row_id.as_ref().and_then(|id| current.get(id))
                && seen.model.is_some()
            {
                event.model.clone_from(&seen.model);
                event.effort.clone_from(&seen.effort);
            }
        }
        let compare = previous.is_some() && !gap;
        for (id, seen) in &mut current {
            let old = previous.as_ref().and_then(|rows| rows.get(id));
            let parked = seen.thread.as_ref().and_then(|t| resumed.get(t));
            let left = parked.or_else(|| back.get(id));
            let wait = old.or(parked).and_then(|row| row.wait);
            let (wait, another) = Wait::after(wait, seen);
            seen.wait = wait;
            self.waits_begun += u64::from(another && previous.is_some());

            // Between two dated questions we know when the second began,
            // but not when the first ended. Keep what the last pass saw.
            let between = match (old, seen.since_ms) {
                (Some(last), Some(at))
                    if another && last.activity == Activity::Waiting && at > last.read_ms =>
                {
                    Between::Questions {
                        read_ms: last.read_ms,
                        next_ms: at,
                    }
                }
                (Some(last), _) if !gap && last.read_lately(at_ms) => Between::Observed,
                // What comes back goes on with its hour, but had no state that
                // a pass could read while it was gone.
                _ => Between::Gap,
            };
            if compare && seen.since_ms.is_none() {
                seen.since_ms = seen.observed_since(old);
            }
            seen.timeline = timeline(old.or(left), seen, at_ms, between);
            seen.output = match (old, left) {
                (Some(old), _) => old.output.clone(),
                (None, Some(left)) => left.output.resumed(),
                (None, None) => Output::default(),
            };
            if compare {
                let kind = match old {
                    None if parked.is_some() => continue,
                    None => EventKind::Started,
                    Some(_) if matches!(between, Between::Questions { .. }) => EventKind::State,
                    Some(old)
                        if old.activity != seen.activity
                            && matches!(seen.activity, Activity::Waiting | Activity::Suspended) =>
                    {
                        EventKind::State
                    }
                    _ => continue,
                };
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
        for (id, seen) in gone.into_iter().chain(unparked) {
            if !gap {
                self.events
                    .push_front(seen.event(&id, EventKind::Ended, at_ms));
            }
            if seen.parent.is_none() {
                self.ended.push((id, seen));
            }
        }
        self.ended
            .retain(|(_, seen)| within(TIMELINE_MS, seen.read_ms, at_ms));
        self.ended
            .sort_unstable_by(|(a, x), (b, y)| (x.read_ms, a).cmp(&(y.read_ms, b)));
        let over = self.ended.len().saturating_sub(ENDED_MAX);
        self.ended.drain(..over);
        self.events.truncate(30);
        self.rows = Some(current);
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
        let mut wrote: HashMap<&str, Wrote> = HashMap::new();
        for (rows, id) in self
            .rows
            .iter()
            .flat_map(|rows| rows.keys().map(move |id| (rows, id)))
        {
            let seen = &rows[id];
            for id in std::iter::once(id.as_str()).chain(ancestors(rows, id).map(|(id, _)| id)) {
                let hours = seen.output.hours(&seen.home_id, self.hour_from_ms);
                wrote.entry(id).or_default().add(hours);
            }
        }
        for agent in agents {
            let seen = self.rows.as_ref().and_then(|rows| rows.get(&agent.id));
            // No tokens at all is no zero while the row's own are not counted.
            let wrote = wrote.get(agent.id.as_str());
            let hour = wrote.map(Wrote::all).filter(|hour| {
                hour.tokens > 0 || seen.is_some_and(|seen| seen.output.is_counted())
            });
            agent.usage.output_last_hour = hour.map(|hour| hour.tokens);
            agent.usage.output_counted_since_ms = hour.and_then(|hour| hour.since_ms);
            agent.usage.output_by_home =
                wrote.map_or_else(Vec::new, |wrote| wrote.by_home(&agent.home_id));
            agent.activity_since_ms = seen
                .filter(|_| agent.activity != Activity::Unknown)
                .and_then(|seen| seen.since_ms);
            agent.timeline = seen.map_or_else(Vec::new, |seen| seen.timeline.clone());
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
    fn held_threads(&self, held: &Held) -> HashSet<Thread> {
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

/// The terminal needs only the latest pass. It can finish drawing an
/// earlier one while the collector publishes the next.
pub struct LatestSnapshot(Mutex<Arc<Snapshot>>);

impl LatestSnapshot {
    pub fn new(initial: Snapshot) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Arc::new(initial))))
    }

    fn lock(&self) -> anyhow::Result<std::sync::MutexGuard<'_, Arc<Snapshot>>> {
        self.0
            .lock()
            .map_err(|_| anyhow::anyhow!("collector snapshot lock poisoned"))
    }

    pub fn current(&self) -> anyhow::Result<Arc<Snapshot>> {
        Ok(self.lock()?.clone())
    }

    pub fn publish(&self, snapshot: Snapshot) -> anyhow::Result<()> {
        // Allocate the new pass and free the previous one outside the lock.
        let mut next = Arc::new(snapshot);
        std::mem::swap(&mut *self.lock()?, &mut next);
        Ok(())
    }
}

/// The terminal view's collection: a pass each interval until `stop`. `u`
/// sets `refresh_usage`, and `usage_shown` says whether the view's last frame
/// drew account usage.
pub fn start_worker(
    settings: Settings,
    shared: Arc<LatestSnapshot>,
    stop: Arc<AtomicBool>,
    refresh_usage: Arc<AtomicBool>,
    usage_shown: Arc<AtomicBool>,
    watch: Arc<crate::watch::Watch>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let _watched = watch.install();
        let cadence = settings.interval;
        let mut collector = Collector::new(settings, Admission::Queued);
        collector.refresh_usage = refresh_usage;
        collector.usage_shown = usage_shown;
        collector.stop = Arc::clone(&stop);
        while !stop.load(Ordering::Relaxed) {
            let start = Instant::now();
            let result = collector.collect();
            if stop.load(Ordering::Relaxed) {
                return;
            }
            if shared.publish(result).is_err() {
                return;
            }
            while start.elapsed() < cadence && !stop.load(Ordering::Relaxed) {
                std::thread::sleep(
                    cadence
                        .saturating_sub(start.elapsed())
                        .min(Duration::from_millis(50)),
                );
            }
        }
    })
}

/// Whether pass `generation` settles: the first pass, one after a gap, and
/// one whose collection was incomplete.
pub(crate) fn settles(generation: u64, gap: bool, incomplete: bool) -> bool {
    generation == 1 || gap || incomplete
}

/// The JSON `homes`: by provider, each list in its own order, each home as
/// the pass's `looks` saw it.
pub fn home_infos(homes: &PerProvider<Vec<Home>>, looks: &mut Looks) -> Vec<HomeInfo> {
    let mut infos = Vec::new();
    for (provider, homes) in homes.iter() {
        for home in homes {
            infos.push(HomeInfo::of(provider, home, looks.presence(&home.path)));
        }
    }
    infos
}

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
                rss_bytes: process.rss_bytes,
            });
        } else if let Some((label, detail, provider)) = waiting_helper(waiting, process.key) {
            snapshot.helpers.push(Helper {
                owner: process.key,
                label,
                detail: Some(detail),
                provider,
                cpu_percent,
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
fn waiting_verdict(thread: &Waiting) -> Verdict {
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
fn usage_query_verdict(process: &ProcessInfo) -> Option<Verdict> {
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

/// Rows in their order, by profile and row ID, and each coverage
/// diagnostic once, at most 128.
pub(crate) fn settle_order(snapshot: &mut Snapshot) {
    snapshot
        .agents
        .sort_by(|a, b| a.profile.cmp(&b.profile).then(a.id.cmp(&b.id)));
    let mut diagnostics = HashSet::new();
    snapshot
        .diagnostics
        .retain(|d| diagnostics.insert((d.source.clone(), d.message.clone())));
    if snapshot.diagnostics.len() > 128 {
        snapshot.diagnostics.truncate(127);
        snapshot.diagnostics.push(Diagnostic::warning(
            "collector",
            "Additional coverage diagnostics were omitted.",
        ));
    }
}

/// The decision on a process that passed the name filter and that no
/// provider classifies, when the platform says why it is no candidate.
pub(crate) fn rejected(process: &ProcessInfo) -> Option<Verdict> {
    let (provider, reason) = rejected_candidate(process)?;
    Some(Verdict::new(provider, "process", VerdictStatus::Rejected, reason).process(process.key))
}

/// Add what collecting one home found. Its decisions are that home's.
/// Whether that collection was incomplete.
pub(crate) fn absorb(
    snapshot: &mut Snapshot,
    verdicts: &mut Vec<Verdict>,
    home_id: String,
    mut result: ProviderResult,
) -> bool {
    snapshot.agents.append(&mut result.agents);
    snapshot.diagnostics.append(&mut result.diagnostics);
    snapshot
        .unobserved_parents
        .extend(result.unobserved_parents);
    snapshot.unchecked_parents.extend(result.unchecked_parents);
    snapshot.unchecked_owners.extend(result.unchecked_owners);
    for verdict in &mut result.verdicts {
        verdict.home_id.get_or_insert_with(|| home_id.clone());
    }
    verdicts.append(&mut result.verdicts);
    result.incomplete
}

/// Row IDs are unique within a snapshot. Providers derive them from distinct
/// identities, so a duplicate means a provider fault; keep the first row.
fn unique_rows(agents: &mut Vec<Agent>, diagnostics: &mut Vec<Diagnostic>) {
    let mut seen = HashSet::new();
    let before = agents.len();
    agents.retain(|a| seen.insert(a.id.clone()));
    if agents.len() < before {
        diagnostics.push(Diagnostic::warning(
            "collector",
            "Rows with a duplicate row ID were omitted.",
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::tests::Records;

    #[test]
    fn a_slow_view_can_finish_its_pass_and_pick_up_the_latest_without_copying() {
        let shared = LatestSnapshot::new(Snapshot::empty());
        let first = shared.current().unwrap();
        let old = Arc::downgrade(&first);
        for generation in 1..=2 {
            let mut next = Snapshot::empty();
            next.generation = generation;
            shared.publish(next).unwrap();
        }
        assert_eq!(first.generation, 0);
        let latest = shared.current().unwrap();
        assert_eq!(latest.generation, 2);
        assert!(Arc::ptr_eq(&latest, &shared.current().unwrap()));
        drop(first);
        assert!(old.upgrade().is_none());
    }

    #[test]
    fn demo_resources_are_not_multiplied_by_sessions() {
        let s = crate::demo::snapshot();
        let owners: HashSet<_> = s.resources.iter().map(|r| r.owner).collect();
        assert_eq!(owners.len(), s.resources.len());
        assert!(s.resources.len() < s.agents.len());
    }
    /// A session with no prompt seen.
    fn not_seen(id: &str, conversation: &str, pid: u32, parent: Option<&str>) -> Agent {
        Agent {
            prompt: Prompt::NotSeen(vec!["synthetic".into()]),
            ..crate::kill::test_support::row(id, conversation, pid, parent, RowKind::Session)
        }
    }

    /// A row with a child row in the pass has started a prompt, and so has
    /// every row of a conversation that one of its rows shows started.
    #[test]
    fn a_child_row_or_a_row_of_the_conversation_shows_a_prompt() {
        let mut snapshot = Snapshot::empty();
        snapshot.agents = vec![
            not_seen("a", "shared", 10, None),
            Agent {
                prompt: Prompt::Seen,
                ..not_seen("b", "shared", 11, None)
            },
            not_seen("parent", "parent", 12, None),
            Agent {
                prompt: Prompt::Seen,
                ..not_seen("child", "child", 12, Some("parent"))
            },
            not_seen("c", "alone", 13, None),
        ];
        let mut verdicts = vec![
            Verdict::new(
                Provider::Claude,
                "session",
                VerdictStatus::Shown,
                "shown by",
            )
            .row(String::from("c")),
        ];
        History::default().settle(&mut snapshot, &mut verdicts);
        let ids = |rows: &[Agent]| rows.iter().map(|a| a.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&snapshot.agents), ["a", "b", "parent", "child"]);
        assert_eq!(ids(&snapshot.promptless), ["c"]);
        let decision = &verdicts[0];
        assert_eq!(
            (
                decision.status,
                decision.reason.as_str(),
                decision.row_id.as_deref()
            ),
            (VerdictStatus::Rejected, NO_PROMPT_SEEN, None)
        );
        assert_eq!(decision.details, ["shown by", "synthetic"]);
    }

    /// A prompt seen stays seen while its session is in the passes on the
    /// same process; a session that left a pass is judged by its evidence
    /// again when it comes back.
    #[test]
    fn a_prompt_seen_stays_seen_while_its_session_is_observed() {
        let mut history = History::default();
        let mut pass = |id: &str, prompt: Prompt| {
            let mut snapshot = Snapshot::empty();
            snapshot.agents = vec![Agent {
                prompt,
                ..not_seen(id, id, 10, None)
            }];
            history.settle(&mut snapshot, &mut []);
            history.observe(
                &snapshot.agents,
                1,
                false,
                &Held::default(),
                &Paused::default(),
            );
            (snapshot.agents.len(), snapshot.promptless.len())
        };
        let none = || Prompt::NotSeen(vec!["synthetic".into()]);
        assert_eq!(pass("a", none()), (0, 1));
        assert_eq!(pass("a", Prompt::Seen), (1, 0));
        assert_eq!(pass("a", none()), (1, 0));
        // A `/clear` put another session on the process.
        assert_eq!(pass("b", none()), (0, 1));
        assert_eq!(pass("a", none()), (0, 1));
    }

    /// An event names its row's model at the time. A row with no model yet,
    /// as a session before its first reply, gives its event the first model
    /// it reports; an event that names a model keeps it.
    #[test]
    fn an_event_names_the_first_model_its_row_reports() {
        let mut history = History::default();
        let mut pass = |at_ms: u64, row: Option<Option<&str>>| {
            let agents: Vec<Agent> = row
                .into_iter()
                .map(|model| Agent {
                    prompt: Prompt::Seen,
                    model: model.map(Into::into),
                    effort: model.map(|_| "high".into()),
                    ..not_seen("a", "a", 10, None)
                })
                .collect();
            history.observe(&agents, at_ms, false, &Held::default(), &Paused::default());
            history
                .events()
                .into_iter()
                .map(|e| (e.kind, e.model, e.effort))
                .collect::<Vec<_>>()
        };
        let named = |kind, model: &str| (kind, Some(model.to_owned()), Some("high".to_owned()));
        assert_eq!(pass(1, None), []);
        assert_eq!(pass(2, Some(None)), [(EventKind::Started, None, None)]);
        let started = named(EventKind::Started, "claude-opus-5-5");
        assert_eq!(
            pass(3, Some(Some("claude-opus-5-5"))),
            std::slice::from_ref(&started)
        );
        assert_eq!(
            pass(4, Some(Some("claude-sonnet-5-5"))),
            std::slice::from_ref(&started)
        );
        let ended = named(EventKind::Ended, "claude-sonnet-5-5");
        assert_eq!(pass(5, None), [ended, started]);
    }

    #[test]
    fn duplicate_row_ids_keep_the_first_row_with_a_diagnostic() {
        let mut agents = crate::demo::snapshot().agents;
        let unique = agents.len();
        let mut copy = agents[0].clone();
        copy.name = "duplicate".into();
        agents.push(copy);
        let mut diagnostics = vec![];
        unique_rows(&mut agents, &mut diagnostics);
        assert_eq!(agents.len(), unique);
        assert!(agents.iter().all(|a| a.name != "duplicate"));
        assert_eq!(diagnostics.len(), 1);
        unique_rows(&mut agents, &mut diagnostics);
        assert_eq!(diagnostics.len(), 1);
    }

    /// Usage is shown as of when its windows were chosen, not when the scan
    /// began: a window that reset in between is over.
    #[test]
    fn usage_is_shown_as_of_when_its_windows_were_chosen() {
        let now = now_ms();
        let mut snapshot = Snapshot::empty();
        snapshot.generation = 1;
        // The scan began four seconds ago. The five-hour window reset two
        // seconds ago, before the windows were chosen.
        snapshot.captured_at_ms = now - 4000;
        let mut reading = AccountReading::new(AccountUsage {
            provider: Provider::Claude,
            home_id: "claude-0000000000000001".into(),
            profile: "synthetic".into(),
            same_account: None,
            plan: None,
            windows: Vec::new(),
            observed_at_ms: Some(now - 10_000),
            source: "synthetic".into(),
            note: None,
            status: AccountStatus::default(),
            reset_credits: None,
            sign_in: None,
        });
        reading.observe(
            now - 10_000,
            [UsageWindow {
                scope: None,
                kind: WindowKind::Session,
                label: None,
                used_percent: 90.0,
                window_minutes: Some(300),
                resets_at_ms: Some(now - 2000),
                limited: None,
                observed_at_ms: now - 10_000,
                earlier: None,
            }],
        );
        show_usage(&mut snapshot, &[reading], &mut Paces::default(), now);
        assert_eq!(snapshot.usage_at_ms, Some(now));
        let row = &snapshot.account_usage[0];
        let five_hours = row.own(WindowKind::Session).unwrap();
        assert_eq!(row.windows.len(), 1);
        assert!(five_hours.current(snapshot.captured_at_ms) && !five_hours.current(now));
    }

    #[test]
    fn home_infos_list_every_home_with_distinct_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let home = |label: &str, dir: &str| Home {
            label: label.into(),
            path: tmp.path().join(dir),
            origin: crate::model::Origin::Named,
        };
        std::fs::create_dir(tmp.path().join(".codex-a")).unwrap();
        let settings = Settings {
            homes: PerProvider::from_fn(|provider| match provider {
                Provider::Claude => vec![home("claude", ".claude")],
                Provider::Codex => vec![home("a", ".codex-a"), home("a", ".codex_a")],
                Provider::Antigravity => vec![home("a", ".codex-a")],
                Provider::Cursor | Provider::Grok => Vec::new(),
            }),
            interval: Duration::from_secs(1),
            diagnostics: vec![],
            live_usage: Some(false),
            keychain: false,
            requests: true,
            programs: true,
            queries: PerProvider::default(),
        };
        let homes = home_infos(&settings.homes, &mut Looks::default());
        assert_eq!(homes.len(), 4);
        assert_eq!(homes[0].provider, Provider::Claude);
        assert_eq!(homes[0].present, Some(false));
        assert_eq!(
            (homes[1].present, homes[2].present),
            (Some(true), Some(false))
        );
        // One directory listed for two providers is two homes.
        assert_eq!(homes[3].provider, Provider::Antigravity);
        assert_eq!(homes[3].present, Some(true));
        let ids: HashSet<_> = homes.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids.len(), 4);
        assert_eq!(home_infos(&settings.homes, &mut Looks::default()), homes);
        assert!(
            homes
                .iter()
                .all(|h| std::path::Path::new(&h.path).is_absolute())
        );
    }

    fn synthetic_settings(claude: Vec<Home>) -> Settings {
        let mut homes = PerProvider::default();
        homes[Provider::Claude] = claude;
        Settings {
            homes,
            interval: Duration::from_secs(1),
            diagnostics: vec![],
            live_usage: Some(false),
            keychain: false,
            requests: true,
            programs: true,
            queries: PerProvider::default(),
        }
    }

    /// A live process this test started, presented as a Claude Code CLI with
    /// the given home. Its real PID and creation identity pass verification.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    struct FakeCli(std::process::Child, ProcessInfo);

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    impl FakeCli {
        fn start(home: Option<&Home>) -> Self {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "platform::tests::sleeper_child",
                    "--ignored",
                    "--test-threads=1",
                ])
                .env("TTAM_TEST_SLEEPER", "1")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let pid = child.id();
            let started = crate::platform::creation_token(pid).unwrap().unwrap();
            let info = ProcessInfo {
                key: ProcessKey { pid, started },
                parent_pid: None,
                launcher: None,
                executable: "/tools/claude".into(),
                args: vec![],
                cwd: None,
                started_at_ms: 0,
                start_uncertainty_ms: 0,
                cpu_percent: None,
                rss_bytes: 0,
                suspended: false,
                provider_home: home
                    .map(|home| crate::model::ProcessHome::Resolved(home.path.clone())),
            };
            Self(child, info)
        }
        /// Register `session` in a turn.
        fn register(&self, home: &Home, session: &str) {
            self.register_with(
                home,
                session,
                serde_json::json!({"status": "busy", "statusUpdatedAt": now_ms()}),
            );
        }

        /// Register `session` with the given fields besides its identity.
        fn register_with(&self, home: &Home, session: &str, fields: serde_json::Value) {
            let sessions = home.path.join("sessions");
            std::fs::create_dir_all(&sessions).unwrap();
            let mut registration = serde_json::json!({
                "pid": self.1.key.pid,
                "procStart": self.1.key.started.to_string(),
                "sessionId": session,
            });
            registration
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            crate::providers::rewrite(
                &sessions.join(format!("{}.json", self.1.key.pid)),
                &registration.to_string(),
            );
        }
    }

    /// The transcript of a session that has started its first prompt: the
    /// model's reply.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn prompted(home: &Home, session: &str) {
        transcript(
            home,
            session,
            "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-synthetic-1\",\"content\":[]}}\n",
        );
    }

    /// A transcript of `session` that holds `records`.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn transcript(home: &Home, session: &str, records: &str) {
        let project = home.path.join("projects").join("-synthetic");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join(format!("{session}.jsonl")), records).unwrap();
    }

    /// What Claude Code 2.1.330 writes in a transcript without a turn:
    /// `user` records of a meta line, a local command and its output, a
    /// tool result and a compaction summary, and a reply that came from no
    /// request.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    const NO_TURN: &str = concat!(
        "{\"type\":\"user\",\"isMeta\":true,\"message\":{\"content\":\"synthetic\"}}\n",
        "{\"type\":\"user\",\"message\":{\"content\":\"<command-name>/synthetic</command-name>\"}}\n",
        "{\"type\":\"user\",\"message\":{\"content\":\"<local-command-stdout>synthetic</local-command-stdout>\"}}\n",
        "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"content\":\"synthetic\"}]}}\n",
        "{\"type\":\"user\",\"isCompactSummary\":true,\"message\":{\"content\":\"synthetic\"}}\n",
        "{\"type\":\"assistant\",\"message\":{\"model\":\"<synthetic>\",\"content\":[]}}\n",
    );

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    impl Drop for FakeCli {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// One collection over `processes` with synthetic homes; the rows and
    /// decisions about `key`.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn decisions_about(
        collector: &mut Collector,
        processes: Vec<ProcessInfo>,
        key: ProcessKey,
    ) -> (Vec<Agent>, Vec<Verdict>) {
        let snapshot = collector.collect_from(
            ProcessSnapshot {
                processes,
                usage_queries: vec![],
                missed: Default::default(),
                diagnostics: vec![],
            },
            Instant::now(),
            UsageMode::Live,
        );
        let rows = snapshot
            .agents
            .into_iter()
            .filter(|row| row.owner == key)
            .collect();
        let verdicts = collector
            .verdicts()
            .iter()
            .filter(|v| v.process == Some(key))
            .cloned()
            .collect();
        (rows, verdicts)
    }

    fn made_home(root: &std::path::Path, label: &str) -> Home {
        let path = root.join(label);
        std::fs::create_dir_all(&path).unwrap();
        Home {
            label: label.into(),
            path: std::fs::canonicalize(&path).unwrap(),
            origin: crate::model::Origin::Named,
        }
    }

    /// `count` registrations of processes that do not run, named to sort
    /// before any real PID's registration.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn earlier_registrations(home: &Home, count: usize) {
        let sessions = home.path.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        for n in 0..count {
            std::fs::write(
                sessions.join(format!("0{n:05}.json")),
                serde_json::json!({
                    "pid": 4_000_000 + n,
                    "procStart": "1",
                    "sessionId": "77777777-7777-4777-8777-777777777777",
                })
                .to_string(),
            )
            .unwrap();
        }
    }

    /// Claude Code registers the process of a usage query like a session.
    /// It is still no row, no event and no session in any output, only a
    /// helper that says what it is, while the same process without the
    /// marker would be the registered session.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_registered_usage_query_is_a_helper_and_never_a_session() {
        const S: &str = "33333333-3333-4333-8333-333333333333";
        let tmp = tempfile::tempdir().unwrap();
        let home = made_home(tmp.path(), "home");
        let mut collector =
            Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
        let cli = FakeCli::start(Some(&home));
        cli.register(&home, S);
        let key = cli.1.key;
        let pass = |collector: &mut Collector, processes, usage_queries| {
            collector.collect_from(
                ProcessSnapshot {
                    processes,
                    usage_queries,
                    ..ProcessSnapshot::default()
                },
                Instant::now(),
                UsageMode::Live,
            )
        };
        for _ in 0..2 {
            let snapshot = pass(&mut collector, vec![], vec![cli.1.clone()]);
            assert!(snapshot.agents.is_empty(), "{:?}", snapshot.agents);
            assert!(snapshot.events.is_empty(), "{:?}", snapshot.events);
            assert!(snapshot.owners.is_empty());
            let helpers: Vec<_> = snapshot
                .helpers
                .iter()
                .map(|h| (h.owner, h.label.as_str(), h.provider))
                .collect();
            assert_eq!(helpers, [(key, USAGE_QUERY_LABEL, Some(Provider::Claude))]);
            let decisions: Vec<_> = collector
                .verdicts()
                .iter()
                .filter(|v| v.process == Some(key))
                .map(|v| (v.status, v.reason.as_str()))
                .collect();
            assert_eq!(
                decisions,
                [(
                    VerdictStatus::Rejected,
                    "marked as a usage query of a TTAM instance (TTAM_USAGE_QUERY=1 in its environment), never an agent session"
                )]
            );
        }
        let snapshot = pass(&mut collector, vec![cli.1.clone()], vec![]);
        let sessions: Vec<_> = snapshot
            .agents
            .iter()
            .map(|row| (row.owner, row.conversation.session_id.as_str()))
            .collect();
        assert_eq!(sessions, [(key, S)]);
    }

    /// One pass over `processes` with no usage queries.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn pass(collector: &mut Collector, processes: &[&FakeCli]) -> Snapshot {
        collector.collect_from(
            ProcessSnapshot {
                processes: processes.iter().map(|cli| cli.1.clone()).collect(),
                ..ProcessSnapshot::default()
            },
            Instant::now(),
            UsageMode::Cached,
        )
    }

    /// The kinds of the events a pass added, given how many there were.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn new_events(snapshot: &Snapshot, before: &mut usize) -> Vec<EventKind> {
        let added = snapshot.events.len() - *before;
        *before = snapshot.events.len();
        snapshot.events[..added].iter().map(|e| e.kind).collect()
    }

    /// A session with no prompt seen is a helper that says so: no row, no
    /// decision on its process but that one, and no event, whatever its
    /// registration shows short of a turn and its transcript short of a
    /// request to the model. A probe that lives for a moment leaves nothing
    /// else. The first prompt makes the session a row, which
    /// is when EVENTS says it started.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_session_with_no_prompt_seen_is_a_helper_and_no_event() {
        const S: &str = "44444444-4444-4444-8444-444444444444";
        const PROBE: &str = "55555555-5555-4555-8555-555555555555";
        let tmp = tempfile::tempdir().unwrap();
        let home = made_home(tmp.path(), "home");
        let mut collector =
            Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
        let (cli, probe) = (FakeCli::start(Some(&home)), FakeCli::start(Some(&home)));
        cli.register_with(&home, S, serde_json::json!({}));
        transcript(&home, S, NO_TURN);
        // Claude Code 2.1.330 gives a process `idle` as it starts.
        let start = now_ms();
        probe.register_with(
            &home,
            PROBE,
            serde_json::json!({"status": "idle", "startedAt": start, "statusUpdatedAt": start - 5}),
        );
        for processes in [&[&cli, &probe][..], &[&cli]] {
            let snapshot = pass(&mut collector, processes);
            assert!(snapshot.agents.is_empty(), "{:?}", snapshot.agents);
            assert!(snapshot.events.is_empty(), "{:?}", snapshot.events);
            let helpers: Vec<_> = snapshot
                .helpers
                .iter()
                .map(|h| (h.owner, h.label.clone(), h.detail.as_deref(), h.provider))
                .collect();
            let expected: Vec<_> = processes
                .iter()
                .map(|p| {
                    let label = process_label(&p.1);
                    (
                        p.1.key,
                        label,
                        Some("no prompt seen"),
                        Some(Provider::Claude),
                    )
                })
                .collect();
            assert_eq!(helpers, expected);
        }
        let decisions: Vec<_> = collector
            .verdicts()
            .iter()
            .filter(|v| v.process == Some(cli.1.key))
            .map(|v| (v.status, v.reason.as_str()))
            .collect();
        assert_eq!(decisions, [(VerdictStatus::Rejected, NO_PROMPT_SEEN)]);
        prompted(&home, S);
        let snapshot = pass(&mut collector, &[&cli]);
        assert!(snapshot.helpers.is_empty(), "{:?}", snapshot.helpers);
        let rows: Vec<_> = snapshot.agents.iter().map(|a| a.id.clone()).collect();
        assert_eq!(rows.len(), 1);
        let events: Vec<_> = snapshot
            .events
            .iter()
            .map(|e| (e.kind, e.row_id.clone()))
            .collect();
        assert_eq!(events, [(EventKind::Started, Some(rows[0].clone()))]);
    }

    /// Each source of evidence of a Claude prompt makes the session a row on
    /// its own, with one `started` event: a reply in its transcript, `busy`
    /// in its registration, and for a process that keeps no transcript
    /// `idle` updated after its start. A late `idle` of a process that keeps
    /// a transcript and a `--resume` of the session are no evidence.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn each_source_of_a_prompt_alone_makes_a_row() {
        const S: &str = "66666666-6666-4666-8666-666666666666";
        let start = now_ms() - 60_000;
        let idle =
            serde_json::json!({"status": "idle", "startedAt": start, "statusUpdatedAt": start - 5});
        let late = serde_json::json!({"status": "idle", "startedAt": start, "statusUpdatedAt": start + 4_000});
        let busy = serde_json::json!({"status": "busy"});
        let probe: &[&str] = &["claude", "--print", "--no-session-persistence"];
        let sources: [(&str, &[&str], serde_json::Value, bool, bool); 7] = [
            ("transcript", &["claude"], idle.clone(), true, true),
            ("busy", &["claude"], busy.clone(), false, true),
            ("busy without a transcript", probe, busy, false, true),
            (
                "idle after a turn without a transcript",
                probe,
                late.clone(),
                false,
                true,
            ),
            (
                "idle from the start without a transcript",
                probe,
                idle.clone(),
                false,
                false,
            ),
            ("idle after the start", &["claude"], late, false, false),
            (
                "resume",
                &["claude", "--resume", S],
                idle.clone(),
                false,
                false,
            ),
        ];
        for (source, args, registration, transcript, row) in sources {
            let tmp = tempfile::tempdir().unwrap();
            let home = made_home(tmp.path(), "home");
            let mut collector =
                Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
            let mut cli = FakeCli::start(Some(&home));
            cli.register_with(&home, S, idle.clone());
            let mut events = 0;
            pass(&mut collector, &[]);
            let snapshot = pass(&mut collector, &[&cli]);
            assert!(snapshot.agents.is_empty(), "{source}");
            assert_eq!(new_events(&snapshot, &mut events), [], "{source}");
            cli.1.args = args.iter().map(|a| (*a).to_owned()).collect();
            cli.register_with(&home, S, registration);
            if transcript {
                prompted(&home, S);
            }
            let snapshot = pass(&mut collector, &[&cli]);
            assert_eq!(snapshot.agents.len(), usize::from(row), "{source}");
            let started: &[EventKind] = if row { &[EventKind::Started] } else { &[] };
            assert_eq!(new_events(&snapshot, &mut events), started, "{source}");
        }
    }

    /// Claude Code 2.1.330 keeps a registration's status when `/clear` gives
    /// the process another session. The new session is a helper until its
    /// own turn, both for a collector that saw the change and for one that
    /// started after it.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_status_kept_from_the_session_before_shows_no_prompt() {
        const BEFORE: &str = "99999999-9999-4999-8999-999999999999";
        const AFTER: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let tmp = tempfile::tempdir().unwrap();
        let home = made_home(tmp.path(), "home");
        let mut collector =
            Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
        let cli = FakeCli::start(Some(&home));
        let start = now_ms() - 60_000;
        let ended = serde_json::json!({"status": "idle", "startedAt": start, "statusUpdatedAt": start + 4_000});
        cli.register_with(&home, BEFORE, ended.clone());
        prompted(&home, BEFORE);
        pass(&mut collector, &[]);
        let snapshot = pass(&mut collector, &[&cli]);
        let sessions = |snapshot: &Snapshot| {
            snapshot
                .agents
                .iter()
                .map(|a| a.conversation.session_id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(sessions(&snapshot), [BEFORE]);
        cli.register_with(&home, AFTER, ended);
        transcript(&home, AFTER, NO_TURN);
        let mut fresh = Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
        pass(&mut fresh, &[]);
        for collector in [&mut collector, &mut fresh] {
            let snapshot = pass(collector, &[&cli]);
            assert!(snapshot.agents.is_empty(), "{:?}", snapshot.agents);
            assert_eq!(snapshot.helpers.len(), 1);
        }
        prompted(&home, AFTER);
        for collector in [&mut collector, &mut fresh] {
            assert_eq!(sessions(&pass(collector, &[&cli])), [AFTER]);
        }
    }

    /// A pass in which no source can be read keeps a row a row and a helper
    /// a helper, with no event; a row ends with its process.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_pass_that_reads_no_source_changes_no_row_or_helper() {
        const ROW: &str = "77777777-7777-4777-8777-777777777777";
        const HELPER: &str = "88888888-8888-4888-8888-888888888888";
        let tmp = tempfile::tempdir().unwrap();
        let home = made_home(tmp.path(), "home");
        let mut collector =
            Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
        let (row, helper) = (FakeCli::start(Some(&home)), FakeCli::start(Some(&home)));
        row.register_with(&home, ROW, serde_json::json!({}));
        prompted(&home, ROW);
        helper.register_with(&home, HELPER, serde_json::json!({}));
        let mut events = 0;
        pass(&mut collector, &[]);
        let shown = |snapshot: &Snapshot| {
            (
                snapshot.agents.iter().map(|a| a.owner).collect::<Vec<_>>(),
                snapshot.helpers.iter().map(|h| h.owner).collect::<Vec<_>>(),
            )
        };
        let snapshot = pass(&mut collector, &[&row, &helper]);
        assert_eq!(shown(&snapshot), (vec![row.1.key], vec![helper.1.key]));
        assert_eq!(new_events(&snapshot, &mut events), [EventKind::Started]);
        // Its project folders are gone, so no transcript can be read.
        std::fs::remove_dir_all(home.path.join("projects")).unwrap();
        let snapshot = pass(&mut collector, &[&row, &helper]);
        assert_eq!(shown(&snapshot), (vec![row.1.key], vec![helper.1.key]));
        assert_eq!(new_events(&snapshot, &mut events), []);
        let snapshot = pass(&mut collector, &[&helper]);
        assert_eq!(new_events(&snapshot, &mut events), [EventKind::Ended]);
        let snapshot = pass(&mut collector, &[]);
        assert_eq!(new_events(&snapshot, &mut events), []);
    }

    /// A registration that cannot be read for a pass neither ends its row nor
    /// starts it again, and the row keeps the prompt it showed before.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_registration_unreadable_for_a_pass_neither_ends_nor_starts_its_row() {
        const S: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        let tmp = tempfile::tempdir().unwrap();
        let home = made_home(tmp.path(), "home");
        let mut collector =
            Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
        let cli = FakeCli::start(Some(&home));
        cli.register(&home, S);
        transcript(&home, S, NO_TURN);
        let mut events = 0;
        pass(&mut collector, &[]);
        let snapshot = pass(&mut collector, &[&cli]);
        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(new_events(&snapshot, &mut events), [EventKind::Started]);
        let registration = home
            .path
            .join("sessions")
            .join(format!("{}.json", cli.1.key.pid));
        std::fs::write(&registration, "{").unwrap();
        let snapshot = pass(&mut collector, &[&cli]);
        assert!(snapshot.agents.is_empty(), "{:?}", snapshot.agents);
        assert_eq!(new_events(&snapshot, &mut events), []);
        // No longer in a turn: only the prompt seen before makes it a row.
        cli.register_with(&home, S, serde_json::json!({}));
        let snapshot = pass(&mut collector, &[&cli]);
        assert_eq!(snapshot.agents.len(), 1, "{:?}", snapshot.promptless);
        assert_eq!(new_events(&snapshot, &mut events), []);
        let snapshot = pass(&mut collector, &[]);
        assert_eq!(new_events(&snapshot, &mut events), [EventKind::Ended]);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn an_unreadable_registration_in_another_home_does_not_end_a_live_session() {
        const S: &str = "11111111-1111-4111-8111-111111111111";
        let tmp = tempfile::tempdir().unwrap();
        let a = made_home(tmp.path(), "a");
        let b = made_home(tmp.path(), "b");
        let mut collector = Collector::new(
            synthetic_settings(vec![a.clone(), b.clone()]),
            Admission::Queued,
        );
        let cli = FakeCli::start(None);
        cli.register(&a, S);
        transcript(&a, S, NO_TURN);
        let first = pass(&mut collector, &[&cli]);
        assert_eq!(first.agents.len(), 1);
        let id = &first.agents[0].id;

        // The environment does not name a home. While B might also
        // register this process, it cannot be placed even in intact A.
        let sessions = b.path.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let broken = sessions.join("123456.json");
        std::fs::write(&broken, "{").unwrap();
        for _ in 0..2 {
            let held = pass(&mut collector, &[&cli]);
            assert!(held.agents.is_empty());
            assert_eq!(events_of(&held, id), []);
        }

        // Its turn has finished. Only the prompt seen before B failed
        // makes it a row again.
        cli.register_with(&a, S, serde_json::json!({}));
        std::fs::remove_file(&broken).unwrap();
        let back = pass(&mut collector, &[&cli]);
        assert_eq!(back.agents.len(), 1, "{:?}", back.promptless);
        assert_eq!(&back.agents[0].id, id);
        assert_eq!(events_of(&back, id), []);

        // The unreadable file cannot hide the exit of the process.
        std::fs::write(&broken, "{").unwrap();
        assert_eq!(events_of(&pass(&mut collector, &[&cli]), id), []);
        assert_eq!(
            events_of(&pass(&mut collector, &[]), id),
            [EventKind::Ended]
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn an_unreadable_child_holds_only_its_branch_of_the_event_history() {
        use std::fs;

        const S: &str = "11111111-1111-4111-8111-111111111111";
        let tmp = tempfile::tempdir().unwrap();
        let home = made_home(tmp.path(), "home");
        let mut collector =
            Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
        let mut cli = FakeCli::start(Some(&home));
        cli.1.started_at_ms = 1000;
        cli.register(&home, S);
        prompted(&home, S);
        let dir = home
            .path
            .join("projects/-synthetic")
            .join(S)
            .join("subagents");
        fs::create_dir_all(&dir).unwrap();
        for (id, parent) in [("one", None), ("two", Some("one")), ("other", None)] {
            let meta = serde_json::json!({"finished":false, "parentAgentId":parent});
            let header = serde_json::json!({"type":"user","sessionId":S,
                "agentId":id,"timestamp":1600,"parentAgentId":parent});
            fs::write(dir.join(format!("agent-{id}.meta.json")), meta.to_string()).unwrap();
            fs::write(dir.join(format!("agent-{id}.jsonl")), format!("{header}\n")).unwrap();
        }
        let first = pass(&mut collector, &[&cli]);
        let id = |child: &str| {
            first
                .agents
                .iter()
                .find(|a| a.child_id.as_deref() == Some(child))
                .unwrap()
                .id
                .as_str()
        };
        let path = dir.join("agent-one.jsonl");
        let parked = dir.join("parked");
        fs::rename(&path, &parked).unwrap();
        fs::write(dir.join("agent-other.meta.json"), r#"{"finished":true}"#).unwrap();
        for _ in 0..2 {
            let held = pass(&mut collector, &[&cli]);
            assert_eq!(held.agents.len(), 1);
            assert_eq!(events_of(&held, id("other")), [EventKind::Ended]);
            assert_eq!(events_of(&held, id("one")), []);
            assert_eq!(events_of(&held, id("two")), []);
        }
        fs::rename(&parked, &path).unwrap();
        let back = pass(&mut collector, &[&cli]);
        assert_eq!(back.agents.len(), 3);
        assert_eq!(events_of(&back, id("one")), []);
        assert_eq!(events_of(&back, id("two")), []);

        fs::rename(&path, &parked).unwrap();
        // A different identity ends the branch even when the nested
        // transcript itself is still unreadable.
        fs::rename(dir.join("agent-two.jsonl"), dir.join("held")).unwrap();
        pass(&mut collector, &[&cli]);
        let changed = fs::read_to_string(parked).unwrap().replace("one", "new");
        fs::write(path, changed).unwrap();
        let gone = pass(&mut collector, &[&cli]);
        assert_eq!(gone.agents.len(), 1);
        assert_eq!(events_of(&gone, id("one")), [EventKind::Ended]);
        assert_eq!(events_of(&gone, id("two")), [EventKind::Ended]);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn an_incomplete_registration_pass_places_no_process_by_absence() {
        const S1: &str = "11111111-1111-4111-8111-111111111111";
        const S2: &str = "22222222-2222-4222-8222-222222222222";
        let tmp = tempfile::tempdir().unwrap();
        let (real, copy) = (made_home(tmp.path(), "real"), made_home(tmp.path(), "copy"));
        let mut collector = Collector::new(
            synthetic_settings(vec![real.clone(), copy.clone()]),
            Admission::Queued,
        );
        // Its environment is unknown. The copy registers it as S1; the real
        // home registers it as S2, behind more registrations than two
        // cycles read.
        let cli = FakeCli::start(None);
        earlier_registrations(&real, 2 * 128);
        cli.register(&real, S2);
        cli.register(&copy, S1);
        for cycle in 1..=3 {
            let (rows, verdicts) = decisions_about(&mut collector, vec![cli.1.clone()], cli.1.key);
            assert!(rows.is_empty(), "cycle {cycle}: {rows:?}");
            assert_eq!(verdicts.len(), 1, "cycle {cycle}: {verdicts:?}");
            assert_eq!(verdicts[0].status, VerdictStatus::Unknown);
            let expected = if cycle < 3 { "incomplete" } else { "2 homes" };
            assert!(
                verdicts[0].reason.contains(expected),
                "cycle {cycle}: {verdicts:?}"
            );
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn startup_arguments_are_not_used_while_the_registration_pass_is_incomplete() {
        const S1: &str = "11111111-1111-4111-8111-111111111111";
        const S2: &str = "22222222-2222-4222-8222-222222222222";
        let tmp = tempfile::tempdir().unwrap();
        let home = made_home(tmp.path(), "home");
        let mut collector =
            Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
        // Started with S1, since resumed to S2, which its registration names
        // behind more registrations than one cycle reads.
        let mut cli = FakeCli::start(Some(&home));
        cli.1.args = vec!["--session-id".into(), S1.into()];
        earlier_registrations(&home, 128);
        cli.register(&home, S2);
        // A nonstandard name keeps this registration outside the first
        // pass even when the process's usual <pid>.json would go first.
        let sessions = home.path.join("sessions");
        std::fs::rename(
            sessions.join(format!("{}.json", cli.1.key.pid)),
            sessions.join("resumed.json"),
        )
        .unwrap();
        let (rows, verdicts) = decisions_about(&mut collector, vec![cli.1.clone()], cli.1.key);
        assert!(rows.is_empty(), "{rows:?}");
        assert_eq!(verdicts.len(), 1, "{verdicts:?}");
        assert_eq!(verdicts[0].status, VerdictStatus::Unknown);
        assert!(verdicts[0].reason.contains("incomplete"), "{verdicts:?}");
        let (rows, _) = decisions_about(&mut collector, vec![cli.1.clone()], cli.1.key);
        let sessions: Vec<&str> = rows
            .iter()
            .filter(|row| row.child_id.is_none())
            .map(|row| row.conversation.session_id.as_str())
            .collect();
        assert_eq!(sessions, [S2]);
    }

    #[test]
    fn a_missing_home_is_noted_only_while_it_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let home = Home {
            label: "later".into(),
            path: tmp.path().join("later"),
            origin: crate::model::Origin::Named,
        };
        let mut collector =
            Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
        let cycle = |collector: &mut Collector| {
            let snapshot = collector.collect_from(
                ProcessSnapshot {
                    processes: vec![],
                    usage_queries: vec![],
                    missed: Default::default(),
                    diagnostics: vec![],
                },
                Instant::now(),
                UsageMode::Live,
            );
            let noted = snapshot
                .diagnostics
                .iter()
                .any(|d| d.source == "claude:later" && d.message.contains("not present"));
            (snapshot.homes[0].present, noted)
        };
        assert_eq!(cycle(&mut collector), (Some(false), true));
        std::fs::create_dir_all(&home.path).unwrap();
        assert_eq!(cycle(&mut collector), (Some(true), false));
        assert_eq!(cycle(&mut collector), (Some(true), false));
    }

    #[test]
    fn a_stopped_pass_starts_no_usage_query() {
        let tmp = tempfile::tempdir().unwrap();
        let home = made_home(tmp.path(), "claude");
        let mut settings = synthetic_settings(vec![home]);
        settings.live_usage = Some(true);
        settings.queries[Provider::Claude].binary = Some(tmp.path().join("missing-claude"));
        let mut collector = Collector::new(settings, Admission::Queued);
        collector.sign_ins = crate::sign_in::SignIns::new(None, None);
        let stop = Arc::clone(&collector.stop);
        let mut pass = || {
            let snapshot = collector.collect_from(
                ProcessSnapshot {
                    processes: vec![],
                    usage_queries: vec![],
                    missed: Default::default(),
                    diagnostics: vec![],
                },
                Instant::now(),
                UsageMode::Live,
            );
            snapshot
                .account_usage
                .iter()
                .any(|row| row.status.refreshing || row.status.error.is_some())
        };
        stop.store(true, Ordering::Relaxed);
        // A query is due now: it runs, and fails for the missing executable.
        assert!(!pass(), "a stopped pass attempted a usage query");
        stop.store(false, Ordering::Relaxed);
        assert!(pass(), "a pass that runs to its end attempts the query");
    }

    /// A pass whose read of one home does not answer waits for that home
    /// by its name, and reads on once it answers.
    #[test]
    fn a_pass_held_in_one_home_waits_for_that_home() {
        use crate::watch::{STILL, Watch};
        let tmp = tempfile::tempdir().unwrap();
        let mut settings = synthetic_settings(vec![]);
        settings.homes[Provider::Codex] = vec![made_home(tmp.path(), "spare")];
        let mut collector = Collector::new(settings, Admission::Queued);
        collector.sign_ins = crate::sign_in::SignIns::new(None, None);
        let watch = Watch::new();
        let hold = watch.hold("codex:spare");
        let pass = {
            let watch = Arc::clone(&watch);
            std::thread::spawn(move || {
                let _watched = watch.install();
                collector.collect_from(
                    ProcessSnapshot::default(),
                    Instant::now(),
                    UsageMode::Cached,
                )
            })
        };
        hold.entered();
        watch.expire(STILL);
        assert_eq!(watch.still(STILL).unwrap().subject, "codex:spare");
        hold.release();
        let snapshot = pass.join().unwrap();
        assert!(watch.still(Duration::ZERO).is_none(), "the pass read on");
        assert_eq!(snapshot.homes.len(), 1);
    }

    #[test]
    fn a_one_shot_pass_is_dated_after_the_live_answers_it_shows() {
        let tmp = tempfile::tempdir().unwrap();
        let home = made_home(tmp.path(), "codex");
        crate::live_usage::tests::sign_in(&home.path, "synthetic-a");
        let mut settings = synthetic_settings(vec![]);
        settings.homes[Provider::Codex] = vec![home.clone()];
        settings.live_usage = Some(true);
        let mut collector = Collector::new(settings, Admission::Queued);
        collector.sign_ins = crate::sign_in::SignIns::new(None, None);
        collector.live_usage = collector
            .live_usage
            .take()
            .map(|service| service.mocked(""));
        let snapshot = collector.collect_once();
        let row = snapshot
            .account_usage
            .iter()
            .find(|row| row.home_id == home.id(Provider::Codex))
            .unwrap();
        assert!(row.status.live && !row.status.refreshing, "{row:?}");
        assert!(
            row.observed_at_ms.unwrap() <= snapshot.captured_at_ms,
            "observed at {:?}, captured at {}",
            row.observed_at_ms,
            snapshot.captured_at_ms
        );
        assert_eq!(snapshot.usage_at_ms, Some(snapshot.captured_at_ms));
    }

    /// Where no query asks Claude, with live usage off or with Claude's
    /// usage switched off, a Claude row is live exactly while the time it
    /// shows is under five minutes before the pass shows it, of an account
    /// TTAM could identify and a sign-in it could read, as where a query
    /// asks: a status line reading and Claude Code's saved answer alike,
    /// each with the source a query's row gives it.
    #[test]
    fn a_claude_reading_no_query_asks_for_is_live_while_under_five_minutes_old() {
        use crate::account_usage::{
            AccountUsageCollector, CLAUDE_MAX, SAVED_SOURCE, STATUSLINE_CACHED, STATUSLINE_SOURCE,
            UNIDENTIFIED,
        };
        use crate::claude_sign_in::CREDENTIALS_FILE;
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, account_file, credentials};
        use crate::live_usage::tests::{SAVED_SHARE, home, save_answer_in};
        const BASE: u64 = 1_900_000_000_000;
        const FRESH: u64 = 5 * 60 * 1000;
        const OTHER: &str = "00000000-0000-4000-8000-00000000c1a1";
        const SAVED_CACHED: &str = "cached Claude usage (.claude.json cachedUsageUtilization)";
        #[derive(Clone, Copy)]
        enum Wrote {
            /// Claude Code's saved answer for an account, fetched then.
            Saved(&'static str, u64),
            /// A status line record of the five hours written then, and one
            /// of the week written at the second time, if any.
            Statusline(u64, Option<u64>),
            /// A status line record of the five hours written then, beside
            /// an account file too large to tell whose account it is.
            Unidentified(u64),
        }
        /// A collector of the default Claude home of a new user, in which
        /// `wrote` was written, with or without a `service` that does not
        /// ask Claude, and the home.
        fn wrote_in(user: &std::path::Path, service: bool, wrote: Wrote) -> (Collector, Home) {
            let default = home(user, ".claude");
            std::fs::write(
                default.path.join(CREDENTIALS_FILE),
                credentials(Some(ACCOUNT), 4_000_000_000_000),
            )
            .unwrap();
            let account = user.join(".claude.json");
            let file = account_file(ACCOUNT, ORGANIZATION, false);
            let record = |name: &str, key: &str, at_ms: u64, share: u32| {
                let resets_at = BASE / 1000 + 4 * 60 * 60;
                let directory = user.join(".cache/ttam/claude-statusline");
                std::fs::create_dir_all(&directory).unwrap();
                std::fs::write(
                    directory.join(name),
                    format!(r#"{{"session_id":"11111111-2222-4333-8444-555555555555","written_at":{at_ms},"rate_limits":{{"{key}":{{"used_percentage":{share},"resets_at":{resets_at}}}}}}}"#),
                )
                .unwrap();
            };
            match wrote {
                Wrote::Saved(cached, at_ms) => save_answer_in(&account, &file, cached, at_ms, 0),
                Wrote::Statusline(at_ms, week) => {
                    std::fs::write(&account, &file).unwrap();
                    record("session.json", "five_hour", at_ms, 81);
                    if let Some(week) = week {
                        record("week.json", "seven_day", week, 40);
                    }
                }
                Wrote::Unidentified(at_ms) => {
                    std::fs::File::create(&account)
                        .unwrap()
                        .set_len(CLAUDE_MAX as u64 + 1)
                        .unwrap();
                    record("session.json", "five_hour", at_ms, 81);
                }
            }
            let mut settings = synthetic_settings(vec![default.clone()]);
            if service {
                settings.live_usage = Some(true);
                settings.queries[Provider::Claude].enabled = false;
            }
            let mut collector = Collector::new(settings, Admission::Queued);
            collector.sign_ins = crate::sign_in::SignIns::new(Some(user.into()), None);
            collector.account_usage = AccountUsageCollector::with_cache_home(None);
            assert_eq!(collector.live_usage.is_some(), service);
            (collector, default)
        }
        /// The Claude row of a pass that began at `began_ms` on the wall
        /// clock and is shown at `shown_ms`.
        fn pass(collector: &mut Collector, began_ms: u64, shown_ms: u64) -> AccountUsage {
            let now = Moment {
                at_ms: began_ms,
                at: Instant::now(),
            };
            let homes = collector.settings.homes.clone();
            let (passive, _) = collector.account_usage.collect(
                &mut collector.sign_ins,
                &homes,
                &mut Looks::default(),
                now,
            );
            let readings = collector.poll_usage(
                passive,
                UsagePass::Live,
                &mut Looks::default(),
                &Working::new(),
            );
            let mut snapshot = Snapshot::empty();
            show_usage(&mut snapshot, &readings, &mut collector.paces, shown_ms);
            snapshot
                .account_usage
                .into_iter()
                .find(|row| row.provider == Provider::Claude)
                .unwrap()
        }
        let session = |row: &AccountUsage| row.own(WindowKind::Session).map(|w| w.used_percent);
        // What was written, when the pass began and when it is shown after
        // BASE, and what the row says then.
        let cases = [
            (
                Wrote::Saved(ACCOUNT, BASE),
                FRESH - 1000,
                FRESH - 1000,
                true,
                SAVED_SOURCE,
            ),
            (
                Wrote::Saved(ACCOUNT, BASE),
                FRESH,
                FRESH,
                false,
                SAVED_CACHED,
            ),
            (
                Wrote::Saved(ACCOUNT, BASE + 60_000),
                0,
                0,
                false,
                SAVED_CACHED,
            ),
            // Fresh when the pass began, not when it is shown.
            (
                Wrote::Saved(ACCOUNT, BASE),
                FRESH - 100,
                FRESH + 100,
                false,
                SAVED_CACHED,
            ),
            (
                Wrote::Statusline(BASE, None),
                FRESH - 1000,
                FRESH - 1000,
                true,
                STATUSLINE_SOURCE,
            ),
            (
                Wrote::Statusline(BASE, None),
                FRESH,
                FRESH,
                false,
                STATUSLINE_CACHED,
            ),
            (
                Wrote::Statusline(BASE + 60_000, None),
                0,
                0,
                false,
                STATUSLINE_CACHED,
            ),
            (
                Wrote::Statusline(BASE, None),
                FRESH - 100,
                FRESH + 100,
                false,
                STATUSLINE_CACHED,
            ),
        ];
        for service in [false, true] {
            for (wrote, began, shown, live, source) in cases {
                let temp = tempfile::tempdir().unwrap();
                let (mut collector, _) = wrote_in(temp.path(), service, wrote);
                let row = pass(&mut collector, BASE + began, BASE + shown);
                let share = match wrote {
                    Wrote::Saved(..) => SAVED_SHARE,
                    Wrote::Statusline(..) | Wrote::Unidentified(_) => 81.0,
                };
                assert_eq!(
                    (row.status.live, row.source.as_str(), session(&row)),
                    (live, source, Some(share)),
                    "service {service}, {row:?}"
                );
                assert!(row.status.error.is_none(), "{row:?}");
            }
            // A record of the week six minutes old shows its time beside one
            // of the five hours a second old: the row is as old as that.
            let temp = tempfile::tempdir().unwrap();
            let week = BASE - 6 * 60 * 1000;
            let wrote = Wrote::Statusline(BASE - 1000, Some(week));
            let (mut collector, _) = wrote_in(temp.path(), service, wrote);
            let row = pass(&mut collector, BASE, BASE);
            assert_eq!(
                (row.status.live, row.source.as_str(), row.observed_at_ms),
                (false, STATUSLINE_CACHED, Some(week)),
                "service {service}, {row:?}"
            );
            assert_eq!(session(&row), Some(81.0));
            // A later record of that window has the earlier one beside it.
            let temp = tempfile::tempdir().unwrap();
            let wrote = Wrote::Statusline(BASE, None);
            let (mut collector, _) = wrote_in(temp.path(), service, wrote);
            let earlier = |row: AccountUsage| row.own(WindowKind::Session).unwrap().earlier;
            assert_eq!(earlier(pass(&mut collector, BASE, BASE)), None);
            let later = BASE + 20 * 60 * 1000;
            let write_later = |user: &std::path::Path| {
                let file = user.join(".cache/ttam/claude-statusline/session.json");
                let record = std::fs::read_to_string(&file).unwrap();
                let record = record
                    .replace(&BASE.to_string(), &later.to_string())
                    .replace("81", "90");
                std::fs::write(&file, record).unwrap();
            };
            write_later(temp.path());
            let before = EarlierShare {
                used_percent: 81.0,
                observed_at_ms: BASE,
            };
            assert_eq!(earlier(pass(&mut collector, later, later)), Some(before));
            // Another account's saved answer is not this sign-in's reading.
            let temp = tempfile::tempdir().unwrap();
            let (mut collector, _) = wrote_in(temp.path(), service, Wrote::Saved(OTHER, BASE));
            let row = pass(&mut collector, BASE + 1000, BASE + 1000);
            assert!(!row.status.live && session(&row).is_none(), "{row:?}");
            // A reading of an account TTAM could not identify is shown, not
            // live, and says why.
            let temp = tempfile::tempdir().unwrap();
            let (mut collector, _) = wrote_in(temp.path(), service, Wrote::Unidentified(BASE));
            let row = pass(&mut collector, BASE + 60_000, BASE + 60_000);
            assert_eq!(
                (
                    row.status.live,
                    row.source.as_str(),
                    row.status.error.as_deref()
                ),
                (false, STATUSLINE_CACHED, Some(UNIDENTIFIED)),
                "service {service}, {row:?}"
            );
            assert_eq!(session(&row), Some(81.0));
            // Nor is one beside the next, which may be another account's.
            write_later(temp.path());
            let row = pass(&mut collector, later, later);
            assert_eq!((session(&row), earlier(row)), (Some(90.0), None));
            // A sign-in that cannot be read keeps the reading shown, which is
            // then not live and says why.
            let temp = tempfile::tempdir().unwrap();
            let (mut collector, default) =
                wrote_in(temp.path(), service, Wrote::Saved(ACCOUNT, BASE));
            assert!(pass(&mut collector, BASE + 1000, BASE + 1000).status.live);
            std::fs::write(temp.path().join(".claude.json"), "{").unwrap();
            collector.sign_ins.forget(Provider::Claude, &default);
            let row = pass(&mut collector, BASE + 2000, BASE + 2000);
            assert!(!row.status.live && row.status.error.is_some(), "{row:?}");
            assert_eq!(
                (row.source.as_str(), session(&row)),
                (SAVED_CACHED, Some(SAVED_SHARE))
            );
        }
    }

    /// A shown row that works makes its home active for the usage queries;
    /// a helper, a process without a prompt seen, does not.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_working_row_makes_its_home_active_and_a_helper_does_not() {
        const S: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
        let tmp = tempfile::tempdir().unwrap();
        let home = made_home(tmp.path(), "home");
        let mut settings = synthetic_settings(vec![home.clone()]);
        settings.live_usage = Some(true);
        settings.queries[Provider::Claude].binary = Some(tmp.path().join("missing-claude"));
        let mut collector = Collector::new(settings, Admission::Queued);
        collector.sign_ins = crate::sign_in::SignIns::new(None, None);
        let cli = FakeCli::start(Some(&home));
        transcript(&home, S, NO_TURN);
        let active = |collector: &mut Collector| {
            let snapshot = collector.collect_from(
                ProcessSnapshot {
                    processes: vec![cli.1.clone()],
                    usage_queries: vec![],
                    missed: Default::default(),
                    diagnostics: vec![],
                },
                Instant::now(),
                UsageMode::Cached,
            );
            let service = collector.live_usage.as_ref().unwrap();
            (
                snapshot.agents.len(),
                service.told_working(Provider::Claude, &home),
            )
        };
        cli.register_with(&home, S, serde_json::json!({}));
        assert_eq!(active(&mut collector), (0, false), "a helper");
        cli.register(&home, S);
        assert_eq!(active(&mut collector), (1, true), "a working row");
    }

    #[test]
    fn a_cached_pass_starts_no_usage_query() {
        let tmp = tempfile::tempdir().unwrap();
        let home = made_home(tmp.path(), "claude");
        let mut settings = synthetic_settings(vec![home]);
        settings.live_usage = Some(true);
        settings.queries[Provider::Claude].binary = Some(tmp.path().join("missing-claude"));
        let mut collector = Collector::new(settings, Admission::Queued);
        collector.sign_ins = crate::sign_in::SignIns::new(None, None);
        assert!(collector.queries_usage());
        let mut attempted = |usage| {
            let snapshot =
                collector.collect_from(ProcessSnapshot::default(), Instant::now(), usage);
            snapshot
                .account_usage
                .iter()
                .any(|row| row.status.refreshing || row.status.error.is_some())
        };
        // A query is due now: it runs, and fails for the missing executable.
        assert!(
            !attempted(UsageMode::Cached),
            "a cached pass attempted a query"
        );
        assert!(
            attempted(UsageMode::Live),
            "a live pass attempts the due query"
        );
    }

    #[test]
    fn a_live_pass_starts_no_usage_query_while_no_usage_is_shown_unless_u_asks() {
        let tmp = tempfile::tempdir().unwrap();
        // Whether a live pass attempts the query that is due, which fails for
        // the missing executable.
        let attempted = |shown: bool, u: bool| {
            let home = made_home(tmp.path(), "claude");
            let mut settings = synthetic_settings(vec![home]);
            settings.live_usage = Some(true);
            settings.queries[Provider::Claude].binary = Some(tmp.path().join("missing-claude"));
            let mut collector = Collector::new(settings, Admission::Queued);
            collector.sign_ins = crate::sign_in::SignIns::new(None, None);
            collector.usage_shown.store(shown, Ordering::Release);
            collector.refresh_usage.store(u, Ordering::Release);
            let snapshot =
                collector.collect_from(ProcessSnapshot::default(), Instant::now(), UsageMode::Live);
            snapshot
                .account_usage
                .iter()
                .any(|row| row.status.refreshing || row.status.error.is_some())
        };
        assert!(attempted(true, false), "a shown pass asks what is due");
        assert!(!attempted(false, false), "a pass nobody sees asked");
        assert!(attempted(false, true), "u asks while no usage is shown");
    }

    #[test]
    fn usage_queries_need_live_usage_and_a_provider_queried() {
        let mut settings = synthetic_settings(vec![]);
        assert!(!Collector::new(settings.clone(), Admission::Queued).queries_usage());
        settings.live_usage = Some(true);
        assert!(Collector::new(settings.clone(), Admission::Queued).queries_usage());
        let mut off = settings.clone();
        for provider in Provider::ALL {
            off.queries[provider].enabled = false;
        }
        assert!(!Collector::new(off, Admission::Queued).queries_usage());
        // With either kind of route off, the other still asks some provider;
        // with both off, none is asked.
        let mut off = settings.clone();
        off.no_requests();
        assert!(Collector::new(off.clone(), Admission::Queued).queries_usage());
        off.no_programs();
        assert!(!Collector::new(off, Admission::Queued).queries_usage());
        let mut off = settings;
        off.no_programs();
        assert!(Collector::new(off, Admission::Queued).queries_usage());
    }

    /// When a pass that begins `rest` after the latest complete pass of
    /// `collector` begins, on the steady clock.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn after(collector: &Collector, rest: Duration) -> Instant {
        collector
            .finished
            .map_or_else(Instant::now, |finished| finished + rest)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn cpu_is_unknown_without_a_rate_and_a_gap_starts_its_history_again() {
        const GAP: Duration = Duration::from_secs(5);
        let tmp = tempfile::tempdir().unwrap();
        let home = made_home(tmp.path(), "claude");
        let mut collector = Collector::with_stop(
            synthetic_settings(vec![home.clone()]),
            Admission::Queued,
            Arc::default(),
            GAP,
        );
        let mut cli = FakeCli::start(Some(&home));
        cli.register(&home, "88888888-8888-4888-8888-888888888888");
        let mut pass = |collector: &mut Collector, rest: Duration, cpu: Option<f32>| {
            cli.1.cpu_percent = cpu;
            let snapshot = collector.collect_from(
                ProcessSnapshot {
                    processes: vec![cli.1.clone()],
                    usage_queries: vec![],
                    missed: Default::default(),
                    diagnostics: vec![],
                },
                after(collector, rest),
                UsageMode::Live,
            );
            let resource = snapshot
                .resources
                .iter()
                .find(|r| r.owner == cli.1.key)
                .expect("the session's process is measured")
                .clone();
            (
                resource.cpu_percent,
                resource.cpu_history,
                collector.settling(),
            )
        };
        let (soon, ms) = (Duration::ZERO, Duration::from_millis(1));
        // The scan knows no rate for a process it sees for the first time.
        assert_eq!(pass(&mut collector, soon, None), (None, vec![], true));
        assert_eq!(
            pass(&mut collector, soon, Some(4.0)),
            (Some(4.0), vec![4.0], false)
        );
        assert_eq!(
            pass(&mut collector, GAP - ms, Some(6.0)),
            (Some(6.0), vec![4.0, 6.0], false)
        );
        // After a gap the scan's rate is the average over all of it.
        assert_eq!(
            pass(&mut collector, GAP + ms, Some(9.0)),
            (None, vec![], true)
        );
        assert_eq!(
            pass(&mut collector, soon, Some(3.0)),
            (Some(3.0), vec![3.0], false)
        );
    }

    /// Row A, then B in A's place after a rest, then B and a new C soon
    /// after. A rest within the gap records B's start and A's end; a gap
    /// records neither, and is still what C's start is told against.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_pass_after_a_gap_records_no_event_and_is_the_baseline_of_the_next() {
        const GAP: Duration = Duration::from_secs(5);
        let ms = Duration::from_millis(1);
        for (rest, gap) in [(GAP - ms, false), (GAP + ms, true)] {
            let tmp = tempfile::tempdir().unwrap();
            let home = made_home(tmp.path(), "claude");
            let [a, b, c] = [
                "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
            ]
            .map(|session| {
                let cli = FakeCli::start(Some(&home));
                cli.register(&home, session);
                cli
            });
            let mut collector = Collector::with_stop(
                synthetic_settings(vec![home.clone()]),
                Admission::Queued,
                Arc::default(),
                GAP,
            );
            // The row of each running process, and every event, newest
            // first, as its kind and row.
            let mut pass = |rest: Duration, running: &[&FakeCli]| {
                let snapshot = collector.collect_from(
                    ProcessSnapshot {
                        processes: running.iter().map(|cli| cli.1.clone()).collect(),
                        usage_queries: vec![],
                        missed: Default::default(),
                        diagnostics: vec![],
                    },
                    after(&collector, rest),
                    UsageMode::Live,
                );
                let rows: Vec<String> = running
                    .iter()
                    .map(|cli| {
                        let row = snapshot.agents.iter().find(|row| row.owner == cli.1.key);
                        row.expect("each running process has its row").id.clone()
                    })
                    .collect();
                let events: Vec<(EventKind, String)> = snapshot
                    .events
                    .iter()
                    .map(|event| (event.kind, event.row_id.clone().unwrap()))
                    .collect();
                (rows, events)
            };
            let (rows, events) = pass(Duration::ZERO, &[&a]);
            assert!(events.is_empty(), "the first pass: {events:?}");
            let row_a = rows[0].clone();
            let (rows, events) = pass(rest, &[&b]);
            let mut expected = if gap {
                vec![]
            } else {
                vec![
                    (EventKind::Ended, row_a),
                    (EventKind::Started, rows[0].clone()),
                ]
            };
            assert_eq!(events, expected, "after a rest of {rest:?}");
            let (rows, events) = pass(Duration::ZERO, &[&b, &c]);
            expected.insert(0, (EventKind::Started, rows[1].clone()));
            assert_eq!(events, expected, "the pass after a rest of {rest:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_snapshot_is_dated_when_its_pass_finishes() {
        let tmp = tempfile::tempdir().unwrap();
        let home = made_home(tmp.path(), "codex");
        // Every writer lock is asked about, held or not, so these make the
        // pass long enough to tell its start from its end.
        let locks = home.path.join("thread-writer-locks");
        std::fs::create_dir_all(&locks).unwrap();
        for n in 0..64 {
            std::fs::write(
                locks.join(format!("00000000-0000-4000-8000-{n:012}.lock")),
                "",
            )
            .unwrap();
        }
        let mut settings = synthetic_settings(vec![]);
        settings.homes[Provider::Codex] = vec![home];
        let mut collector = Collector::new(settings, Admission::Queued);
        let codex = ProcessInfo {
            key: ProcessKey {
                pid: 4_100_001,
                started: 1,
            },
            parent_pid: None,
            launcher: None,
            executable: "C:\\tools\\codex.exe".into(),
            args: vec![],
            cwd: None,
            started_at_ms: 0,
            start_uncertainty_ms: 0,
            cpu_percent: None,
            rss_bytes: 0,
            suspended: false,
            provider_home: None,
        };
        let before = now_ms();
        let snapshot = collector.collect_from(
            ProcessSnapshot {
                processes: vec![codex],
                usage_queries: vec![],
                missed: Default::default(),
                diagnostics: vec![],
            },
            Instant::now(),
            UsageMode::Live,
        );
        let after = now_ms();
        let took = after - before;
        let left = after - snapshot.captured_at_ms;
        // A pass so short that all of it fits in the 20 ms is told by the half.
        assert!(
            left <= 20 && left < took - left,
            "dated {left} ms before the end of a pass of {took} ms"
        );
        assert!(
            took.abs_diff(snapshot.collection_ms) <= 20,
            "a pass of {took} ms is said to take {} ms",
            snapshot.collection_ms
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_found_home_leaves_every_output_once_its_directory_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let named = made_home(tmp.path(), "named");
        let found = Home {
            origin: crate::model::Origin::Sibling,
            ..made_home(tmp.path(), "found")
        };
        crate::live_usage::tests::sign_in(&named.path, "synthetic-a");
        crate::live_usage::tests::sign_in(&found.path, "synthetic-b");
        let mut settings = synthetic_settings(vec![]);
        settings.homes[Provider::Codex] = vec![named.clone(), found.clone()];
        settings.live_usage = Some(true);
        let mut collector = Collector::new(settings, Admission::Queued);
        collector.sign_ins = crate::sign_in::SignIns::new(None, None);
        collector.live_usage = collector
            .live_usage
            .take()
            .map(|service| service.mocked(""));
        // No process of this machine is looked at.
        let mut pass = || {
            collector.collect_from(
                ProcessSnapshot::default(),
                Instant::now(),
                UsagePass::Awaited,
            )
        };
        let shown = |snapshot: &Snapshot| {
            let homes: Vec<String> = snapshot.homes.iter().map(|h| h.id.clone()).collect();
            let rows: Vec<String> = snapshot
                .account_usage
                .iter()
                .map(|row| row.home_id.clone())
                .collect();
            (homes, rows)
        };
        let both = vec![named.id(Provider::Codex), found.id(Provider::Codex)];
        let snapshot = pass();
        assert_eq!(shown(&snapshot), (both.clone(), both));
        assert!(snapshot.account_usage.iter().all(|row| row.status.live));
        std::fs::remove_dir_all(&named.path).unwrap();
        std::fs::remove_dir_all(&found.path).unwrap();
        let one = vec![named.id(Provider::Codex)];
        let snapshot = pass();
        assert_eq!(shown(&snapshot), (one.clone(), one));
        assert_eq!(collector.homes()[Provider::Codex], [named]);
        assert!(
            !snapshot
                .diagnostics
                .iter()
                .any(|d| d.source == "codex:found"),
            "{:?}",
            snapshot.diagnostics
        );
    }

    /// A folder for a test's homes, and beside it one for a collector's
    /// `temp_roots`, beneath which a process alone adds no home: the test
    /// does not depend on where the system's temporary folder and the test
    /// binary are.
    fn homes_beside_temp(tmp: &tempfile::TempDir) -> (std::path::PathBuf, std::path::PathBuf) {
        let temp = tmp.path().join("temp");
        std::fs::create_dir_all(&temp).unwrap();
        (
            tmp.path().join("homes"),
            std::fs::canonicalize(&temp).unwrap(),
        )
    }

    /// A Codex CLI run by Node that does not run, in `home`, or in a home
    /// its environment does not tell with `None`.
    fn codex_in(home: Option<&Home>) -> ProcessInfo {
        ProcessInfo {
            key: ProcessKey {
                pid: 4_100_002,
                started: 1,
            },
            parent_pid: None,
            launcher: None,
            executable: "/usr/bin/node".into(),
            args: vec![
                "node".into(),
                "/usr/lib/node_modules/@openai/codex/bin/codex.js".into(),
            ],
            cwd: None,
            started_at_ms: 0,
            start_uncertainty_ms: 0,
            cpu_percent: None,
            rss_bytes: 0,
            suspended: false,
            provider_home: home.map(|home| crate::model::ProcessHome::Resolved(home.path.clone())),
        }
    }

    /// A home found from a process is listed while a process uses it: in
    /// `homes`, the account rows and live usage alike. It goes in the first
    /// complete pass in which none uses it. A pass that may have missed a
    /// process, could not tell a process's provider, or could not read or
    /// resolve one's home, keeps it with its live slot and its sign-in. A
    /// home found by its folder and a configured one stay without any
    /// process. Used again, the home begins a new sign-in.
    #[test]
    fn a_home_found_from_a_process_is_listed_while_a_process_uses_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, temp_dir) = homes_beside_temp(&tmp);
        let named = made_home(&root, "named");
        let sibling = Home {
            origin: crate::model::Origin::Sibling,
            ..made_home(&root, "sibling")
        };
        let adopted = made_home(&root, "adopted");
        for (home, account) in [(&named, "a"), (&sibling, "b"), (&adopted, "c")] {
            crate::live_usage::tests::sign_in(&home.path, &format!("synthetic-{account}"));
        }
        let mut settings = synthetic_settings(vec![]);
        settings.homes[Provider::Codex] = vec![named.clone(), sibling.clone()];
        settings.live_usage = Some(true);
        let mut collector = Collector::new(settings, Admission::Queued);
        collector.temp_roots = vec![temp_dir];
        collector.sign_ins = crate::sign_in::SignIns::new(None, None);
        collector.live_usage = collector
            .live_usage
            .take()
            .map(|service| service.mocked(""));
        let pass = |collector: &mut Collector, processes: Vec<ProcessInfo>, missed: Missed| {
            let snapshot = collector.collect_from(
                ProcessSnapshot {
                    processes,
                    missed,
                    ..ProcessSnapshot::default()
                },
                Instant::now(),
                UsagePass::Awaited,
            );
            let homes: Vec<String> = snapshot.homes.iter().map(|h| h.id.clone()).collect();
            let rows: Vec<String> = snapshot
                .account_usage
                .iter()
                .map(|row| row.home_id.clone())
                .collect();
            let slots = collector.live_usage.as_ref().unwrap().slot_homes();
            // A home found from a process starts no Codex for its usage.
            let found = adopted.id(Provider::Codex);
            assert!(
                snapshot
                    .account_usage
                    .iter()
                    .all(|row| { row.status.live == (row.home_id != found) })
            );
            let sign_in = snapshot
                .account_usage
                .iter()
                .find(|row| row.home_id == adopted.id(Provider::Codex))
                .map(|row| row.sign_in);
            ((homes, rows, slots), sign_in)
        };
        let ids = |homes: &[&Home]| {
            let ids: Vec<String> = homes.iter().map(|h| h.id(Provider::Codex)).collect();
            (ids.clone(), ids.clone(), ids)
        };
        let (with, without) = (ids(&[&named, &sibling, &adopted]), ids(&[&named, &sibling]));
        let used = || vec![codex_in(Some(&adopted))];
        let complete = Missed::default;
        let (shown, first) = pass(&mut collector, used(), complete());
        assert_eq!(shown, with);
        assert!(first.flatten().is_some());
        assert_eq!(
            collector.homes()[Provider::Codex][2].origin,
            crate::model::Origin::Process
        );
        let kept = (with.clone(), first);
        let missed = Missed::Pids([4_100_003].into());
        assert_eq!(pass(&mut collector, vec![], missed), kept);
        assert_eq!(pass(&mut collector, vec![], Missed::All), kept);
        // Its command line could not be read this time, so it is not told
        // from any other Node process, and its home is not read.
        let script_unread = ProcessInfo {
            args: vec![],
            provider_home: None,
            ..codex_in(None)
        };
        // It reached its home through a link that is gone since.
        let unresolved = ProcessInfo {
            provider_home: Some(crate::model::ProcessHome::Spelled(root.join("link"))),
            ..codex_in(None)
        };
        for held in [codex_in(None), script_unread, unresolved] {
            assert_eq!(pass(&mut collector, vec![held], complete()), kept);
        }
        assert_eq!(pass(&mut collector, vec![], complete()), (without, None));
        assert_eq!(collector.homes()[Provider::Codex], [named, sibling]);
        let (shown, again) = pass(&mut collector, used(), complete());
        assert_eq!(shown, with);
        assert!(again.flatten().is_some());
        assert_ne!(again, first);
    }

    /// A short-lived process may name a home in a folder that is deleted
    /// with it, which then cannot be looked at. The home is listed while the
    /// process runs, stays while a pass cannot prove it unused, and goes,
    /// with its account entry, in the first complete pass without the
    /// process. A configured home deleted the same way stays.
    #[test]
    fn a_deleted_home_found_from_a_process_goes_once_no_process_uses_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, temp_dir) = homes_beside_temp(&tmp);
        let adopted = made_home(&root.join("launch"), "codex");
        let named = made_home(&root.join("share"), "named");
        let mut settings = synthetic_settings(vec![]);
        settings.homes[Provider::Codex] = vec![named.clone()];
        let mut collector = Collector::new(settings, Admission::Queued);
        collector.temp_roots = vec![temp_dir];
        collector.sign_ins = crate::sign_in::SignIns::new(None, None);
        let pass = |collector: &mut Collector, processes: Vec<ProcessInfo>, missed: Missed| {
            let snapshot = collector.collect_from(
                ProcessSnapshot {
                    processes,
                    missed,
                    ..ProcessSnapshot::default()
                },
                Instant::now(),
                UsageMode::Cached,
            );
            let homes: Vec<String> = snapshot.homes.iter().map(|h| h.id.clone()).collect();
            let rows: Vec<String> = snapshot
                .account_usage
                .iter()
                .map(|row| row.home_id.clone())
                .collect();
            (homes, rows)
        };
        let ids = |homes: &[&Home]| {
            let ids: Vec<String> = homes.iter().map(|h| h.id(Provider::Codex)).collect();
            (ids.clone(), ids)
        };
        let (both, named_only) = (ids(&[&named, &adopted]), ids(&[&named]));
        let used = || vec![codex_in(Some(&adopted))];
        assert_eq!(pass(&mut collector, used(), Missed::default()), both);
        for home in [&adopted, &named] {
            std::fs::remove_dir_all(home.path.parent().unwrap()).unwrap();
        }
        // Its process runs, or a pass may have missed one.
        assert_eq!(pass(&mut collector, used(), Missed::default()), both);
        assert_eq!(pass(&mut collector, vec![], Missed::All), both);
        let missed = Missed::Pids([4_100_003].into());
        assert_eq!(pass(&mut collector, vec![], missed), both);
        assert_eq!(pass(&mut collector, vec![], Missed::default()), named_only);
        assert_eq!(collector.homes()[Provider::Codex], [named]);
    }

    /// The rows of a home found from a process end once, in the pass that
    /// takes the home out after its process ended, and no row of it stays.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn the_rows_of_a_home_found_from_a_process_end_once_with_it() {
        const S: &str = "66666666-6666-4666-8666-666666666666";
        let tmp = tempfile::tempdir().unwrap();
        let (root, temp_dir) = homes_beside_temp(&tmp);
        let home = made_home(&root, "adopted");
        let mut collector = Collector::new(synthetic_settings(vec![]), Admission::Queued);
        collector.temp_roots = vec![temp_dir];
        let cli = FakeCli::start(Some(&home));
        cli.register(&home, S);
        prompted(&home, S);
        let mut before = 0;
        let snapshot = pass(&mut collector, &[]);
        assert!(snapshot.homes.is_empty(), "{:?}", snapshot.homes);
        let snapshot = pass(&mut collector, &[&cli]);
        assert_eq!(snapshot.agents.len(), 1, "{:?}", snapshot.agents);
        assert_eq!(new_events(&snapshot, &mut before), [EventKind::Started]);
        let row = snapshot.agents[0].id.clone();
        drop(cli);
        for ended in [&[EventKind::Ended][..], &[]] {
            let snapshot = pass(&mut collector, &[]);
            assert!(snapshot.homes.is_empty(), "{:?}", snapshot.homes);
            assert!(snapshot.agents.is_empty(), "{:?}", snapshot.agents);
            assert!(snapshot.promptless.is_empty() && snapshot.helpers.is_empty());
            assert_eq!(new_events(&snapshot, &mut before), ended);
        }
        let ends = |snapshot: &Snapshot| {
            snapshot
                .events
                .iter()
                .filter(|e| e.kind == EventKind::Ended && e.row_id.as_ref() == Some(&row))
                .count()
        };
        assert_eq!(ends(&pass(&mut collector, &[])), 1);
    }

    /// A home beneath a found home that goes stays listed, since the folder
    /// that held it is gone too, and it is a home of its own.
    #[test]
    fn forgetting_a_home_keeps_what_is_kept_for_a_home_beneath_it() {
        let tmp = tempfile::tempdir().unwrap();
        let accounts = tmp.path().join("accounts");
        let outer = Home {
            origin: crate::model::Origin::Sibling,
            ..made_home(&accounts, "a")
        };
        let inner = Home {
            origin: crate::model::Origin::Sibling,
            ..made_home(&outer.path, "b")
        };
        crate::live_usage::tests::sign_in(&outer.path, "synthetic-a");
        crate::live_usage::tests::sign_in(&inner.path, "synthetic-b");
        let mut settings = synthetic_settings(vec![]);
        settings.homes[Provider::Codex] = vec![outer.clone(), inner.clone()];
        settings.live_usage = Some(true);
        let mut collector = Collector::new(settings, Admission::Queued);
        collector.sign_ins = crate::sign_in::SignIns::new(None, None);
        collector.live_usage = collector
            .live_usage
            .take()
            .map(|service| service.mocked(""));
        let pass = |collector: &mut Collector| {
            let snapshot = collector.collect_from(
                ProcessSnapshot::default(),
                Instant::now(),
                UsagePass::Awaited,
            );
            let row = |home: &Home| {
                let id = home.id(Provider::Codex);
                let row = snapshot.account_usage.iter().find(|row| row.home_id == id);
                row.cloned().unwrap()
            };
            (row(&outer), row(&inner))
        };
        let (outer_before, inner_before) = pass(&mut collector);
        assert!(inner_before.sign_in.is_some() && inner_before.status.live);
        // As a pass forgets the outer home once its directory is gone.
        collector.forget(Provider::Codex, &outer);
        let (outer_after, inner_after) = pass(&mut collector);
        assert_ne!(outer_after.sign_in, outer_before.sign_in);
        assert_eq!(inner_after.sign_in, inner_before.sign_in);
        let json = |row: &AccountUsage| serde_json::to_value(row).unwrap();
        assert_eq!(json(&inner_after), json(&inner_before));
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_process_whose_home_disappeared_gets_one_decision_naming_it() {
        use crate::model::Origin::{Named, Process};
        for (origin, share_gone) in [
            (Named, false),
            (Process, false),
            (Named, true),
            (Process, true),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let share = tmp.path().join("share");
            let gone = Home {
                origin,
                ..made_home(&share, "gone")
            };
            let mut collector =
                Collector::new(synthetic_settings(vec![gone.clone()]), Admission::Queued);
            let cli = FakeCli::start(Some(&gone));
            cli.register(&gone, "44444444-4444-4444-8444-444444444444");
            let (rows, _) = decisions_about(&mut collector, vec![cli.1.clone()], cli.1.key);
            assert_eq!(rows.len(), 1);
            // A folder that holds the home and is gone too reads like a
            // share that stopped answering: whether the home is gone cannot
            // be told, and a found one stays listed.
            let (removed, directory) = if share_gone {
                (&share, "directory could not be looked at")
            } else {
                (&gone.path, "directory is missing")
            };
            std::fs::remove_dir_all(removed).unwrap();
            let (rows, verdicts) = decisions_about(&mut collector, vec![cli.1.clone()], cli.1.key);
            assert!(rows.is_empty());
            assert_eq!(verdicts.len(), 1, "{verdicts:?}");
            assert_eq!(verdicts[0].status, VerdictStatus::Unknown);
            assert!(
                verdicts[0]
                    .reason
                    .contains(&crate::wire::display_path(&gone.path))
                    && verdicts[0].reason.contains(directory),
                "{verdicts:?}"
            );
            let listed = collector.homes()[Provider::Claude].contains(&gone);
            assert_eq!(
                listed,
                origin == Named || share_gone,
                "{origin:?} {share_gone}"
            );
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_suppressed_process_gets_one_decision_also_with_a_stale_registration() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b, c) = (
            made_home(tmp.path(), "a"),
            made_home(tmp.path(), "b"),
            made_home(tmp.path(), "c"),
        );
        let mut collector = Collector::new(
            synthetic_settings(vec![a.clone(), b.clone(), c.clone()]),
            Admission::Queued,
        );
        let cli = FakeCli::start(None);
        cli.register(&a, "55555555-5555-4555-8555-555555555555");
        cli.register(&b, "55555555-5555-4555-8555-555555555555");
        // Home c registers the same PID for an earlier process.
        std::fs::create_dir_all(c.path.join("sessions")).unwrap();
        std::fs::write(
            c.path.join(format!("sessions/{}.json", cli.1.key.pid)),
            serde_json::json!({
                "pid": cli.1.key.pid,
                "procStart": (cli.1.key.started - 1).to_string(),
                "sessionId": "66666666-6666-4666-8666-666666666666",
            })
            .to_string(),
        )
        .unwrap();
        let (rows, verdicts) = decisions_about(&mut collector, vec![cli.1.clone()], cli.1.key);
        assert!(rows.is_empty());
        assert_eq!(verdicts.len(), 1, "{verdicts:?}");
        assert_eq!(verdicts[0].status, VerdictStatus::Unknown);
        assert!(verdicts[0].reason.contains("2 homes"), "{verdicts:?}");
        // The stale registration is a detail of that decision.
        assert!(
            verdicts[0].details.iter().any(|d| d.contains("home \"c\"")),
            "{verdicts:?}"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn one_process_belongs_to_one_home_also_after_a_copy_and_a_resume() {
        const S1: &str = "11111111-1111-4111-8111-111111111111";
        const S2: &str = "22222222-2222-4222-8222-222222222222";
        let tmp = tempfile::tempdir().unwrap();
        let home = |label: &str| {
            let path = tmp.path().join(label);
            std::fs::create_dir_all(&path).unwrap();
            Home {
                label: label.into(),
                path: std::fs::canonicalize(&path).unwrap(),
                origin: crate::model::Origin::Named,
            }
        };
        let (a, b) = (home("a"), home("b"));
        let run = |cli: &FakeCli| {
            let mut collector = Collector::new(
                synthetic_settings(vec![a.clone(), b.clone()]),
                Admission::Queued,
            );
            let snapshot = collector.collect_from(
                ProcessSnapshot {
                    processes: vec![cli.1.clone()],
                    usage_queries: vec![],
                    missed: Default::default(),
                    diagnostics: vec![],
                },
                Instant::now(),
                UsageMode::Live,
            );
            let rows: Vec<(String, String)> = snapshot
                .agents
                .iter()
                .filter(|row| row.owner == cli.1.key)
                .map(|row| (row.home_id.clone(), row.conversation.session_id.clone()))
                .collect();
            let decisions: Vec<Verdict> = collector
                .verdicts()
                .iter()
                .filter(|v| v.process == Some(cli.1.key))
                .cloned()
                .collect();
            (rows, decisions)
        };

        // Home a was copied to b with its registration of S1, then the
        // process resumed S2 in place, which only a records.
        let unknown = FakeCli::start(None);
        unknown.register(&a, S2);
        unknown.register(&b, S1);
        let (rows, decisions) = run(&unknown);
        assert!(rows.is_empty(), "{rows:?}");
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(decisions[0].status, VerdictStatus::Unknown);
        assert!(decisions[0].reason.contains("2 homes"), "{decisions:?}");

        // Its environment names a: only a's registration counts.
        let known = FakeCli::start(Some(&a));
        known.register(&a, S2);
        known.register(&b, S1);
        let (rows, _) = run(&known);
        assert_eq!(rows, [(a.id(Provider::Claude), S2.to_owned())]);

        // Unknown, and registered in one home only: placed there.
        let single = FakeCli::start(None);
        single.register(&b, S1);
        let (rows, decisions) = run(&single);
        assert_eq!(rows, [(b.id(Provider::Claude), S1.to_owned())]);
        assert!(decisions.iter().all(|v| v.status == VerdictStatus::Shown));
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_configured_home_that_turns_into_a_link_to_the_default_home_is_that_home() {
        const SESSION: &str = "33333333-3333-4333-8333-333333333333";
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user");
        std::fs::create_dir_all(user.join(".claude")).unwrap();
        let user = std::fs::canonicalize(&user).unwrap();
        let default = Home {
            label: "claude".into(),
            path: user.join(".claude"),
            origin: crate::model::Origin::Named,
        };
        // The default home's account file is beside it.
        std::fs::write(
            user.join(".claude.json"),
            r#"{"oauthAccount":{"organizationType":"claude_max","accountUuid":"synthetic"},"cachedUsageUtilization":{"accountUuid":"synthetic","fetchedAtMs":1000000,"utilization":{"five_hour":{"utilization":12.5},"seven_day":{"utilization":42}}}}"#,
        )
        .unwrap();
        // Configured while missing, so it keeps its spelling for now.
        let configured = Home {
            label: "team".into(),
            path: tmp.path().join("accounts").join("team"),
            origin: crate::model::Origin::Named,
        };
        let mut collector = Collector::new(
            synthetic_settings(vec![configured.clone(), default.clone()]),
            Admission::Queued,
        );
        collector.sign_ins = crate::sign_in::SignIns::new(Some(user.clone()), None);
        let cli = FakeCli::start(Some(&default));
        cli.register(&default, SESSION);
        let cycle = |collector: &mut Collector| {
            collector.collect_from(
                ProcessSnapshot {
                    processes: vec![cli.1.clone()],
                    usage_queries: vec![],
                    missed: Default::default(),
                    diagnostics: vec![],
                },
                Instant::now(),
                UsageMode::Live,
            )
        };
        let first = cycle(&mut collector);
        assert_eq!(first.homes.len(), 2);
        assert_eq!(first.account_usage.len(), 2);

        std::fs::create_dir_all(configured.path.parent().unwrap()).unwrap();
        let linked = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&default.path, &configured.path).is_ok()
            }
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&configured.path)
                    .arg(&default.path)
                    .stdout(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success())
            }
        };
        if !linked {
            eprintln!("skipped: directory links are not allowed here");
            return;
        }
        for _ in 0..2 {
            let snapshot = cycle(&mut collector);
            // One home: the default home's path and ID, the configured label.
            let id = default.id(Provider::Claude);
            let homes: Vec<(&str, &str)> = snapshot
                .homes
                .iter()
                .map(|h| (h.label.as_str(), h.id.as_str()))
                .collect();
            assert_eq!(homes, [("team", id.as_str())]);
            assert_eq!(
                collector.homes()[Provider::Claude],
                [Home {
                    label: "team".into(),
                    path: default.path.clone(),
                    origin: crate::model::Origin::Named,
                }]
            );
            // One account entry, with the default account's passive reading.
            assert_eq!(snapshot.account_usage.len(), 1);
            let account = &snapshot.account_usage[0];
            assert_eq!(account.home_id, id);
            assert_eq!(account.observed_at_ms, Some(1_000_000));
            assert_eq!(
                account
                    .own(crate::model::WindowKind::Session)
                    .unwrap()
                    .used_percent,
                12.5
            );
            // The live query treats it as the default home.
            assert!(
                collector
                    .sign_ins
                    .default_claude_home(&collector.homes()[Provider::Claude][0])
            );
            // Its session is shown there, with no contradictory decision.
            let rows: Vec<&str> = snapshot
                .agents
                .iter()
                .filter(|row| row.owner == cli.1.key)
                .map(|row| row.home_id.as_str())
                .collect();
            assert_eq!(rows, [id.as_str()]);
            assert!(
                collector
                    .verdicts()
                    .iter()
                    .filter(|v| v.process == Some(cli.1.key))
                    .all(|v| v.status == VerdictStatus::Shown),
                "{:?}",
                collector.verdicts()
            );
        }
    }

    /// The events of `snapshot` about `row`, oldest first.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn events_of(snapshot: &Snapshot, row: &str) -> Vec<EventKind> {
        let mut kinds: Vec<_> = snapshot
            .events
            .iter()
            .filter(|event| event.row_id.as_deref() == Some(row))
            .map(|event| event.kind)
            .collect();
        kinds.reverse();
        kinds
    }

    /// A home whose directory a pass looked at and saw, saw gone, or could
    /// not look at, as a share that stopped answering: there the folder that
    /// holds it is missing too. A home that is there and whose sessions
    /// cannot be listed is still there.
    #[test]
    fn a_home_is_present_absent_or_unknown_as_the_pass_looked_at_it() {
        let tmp = tempfile::tempdir().unwrap();
        let there = made_home(tmp.path(), "there");
        let unlisted = made_home(tmp.path(), "unlisted");
        std::fs::write(unlisted.path.join("sessions"), "").unwrap();
        let home = |label: &str, path: std::path::PathBuf| Home {
            label: label.into(),
            path,
            origin: crate::model::Origin::Named,
        };
        let gone = home("gone", tmp.path().join("gone"));
        let unknown = home("unknown", tmp.path().join("share").join("unknown"));
        let homes = vec![there, unlisted, gone, unknown];
        let mut settings = synthetic_settings(homes.clone());
        // Another provider's home of the same label has a note of its own.
        settings.homes[Provider::Codex] =
            vec![home("unknown", tmp.path().join("share").join("codex"))];
        let mut collector = Collector::new(settings, Admission::Queued);
        let snapshot = collector.collect_from(
            ProcessSnapshot::default(),
            Instant::now(),
            UsageMode::Cached,
        );
        let present: Vec<_> = snapshot.homes.iter().map(|home| home.present).collect();
        assert_eq!(present, [Some(true), Some(true), Some(false), None, None]);
        let noted = |label: &str| {
            snapshot
                .diagnostics
                .iter()
                .filter(|d| d.source == label)
                .map(|d| (d.severity, d.message.as_str()))
                .collect::<Vec<_>>()
        };
        assert_eq!(noted("claude:there"), []);
        assert_eq!(
            noted("claude:gone"),
            [(Severity::Info, "Home directory is not present.")]
        );
        for source in ["claude:unknown", "codex:unknown"] {
            assert_eq!(
                noted(source),
                [(Severity::Warning, crate::homes::NOT_LOOKED_AT)]
            );
        }
        // Its sign-in is not read, so it does not show as signed out.
        let account = snapshot
            .account_usage
            .iter()
            .find(|row| row.home_id == homes[3].id(Provider::Claude))
            .unwrap();
        assert_eq!(account.sign_in, None);
        assert_eq!(
            account.note.as_deref(),
            Some(crate::account_usage::UNKNOWN_HOME)
        );
        let gone = snapshot
            .account_usage
            .iter()
            .find(|row| row.home_id == homes[2].id(Provider::Claude))
            .unwrap();
        assert_eq!(
            gone.note.as_deref(),
            Some(crate::account_usage::MISSING_HOME)
        );
    }

    /// While a home cannot be looked at, the rows last seen in it are not
    /// shown and do not end; once it is read again, a row still there does
    /// not start again and one that went ends. Another home's rows are
    /// compared as always.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn rows_of_a_home_that_could_not_be_looked_at_neither_end_nor_start_again() {
        const IN_A: &str = "11111111-1111-4111-8111-111111111111";
        const LATER: &str = "22222222-2222-4222-8222-222222222222";
        const STAYS: &str = "33333333-3333-4333-8333-333333333333";
        const GOES: &str = "44444444-4444-4444-8444-444444444444";
        let tmp = tempfile::tempdir().unwrap();
        let a = made_home(tmp.path(), "a");
        let share = tmp.path().join("share");
        let away = tmp.path().join("away");
        let b = made_home(&share, "b");
        let mut collector = Collector::new(
            synthetic_settings(vec![a.clone(), b.clone()]),
            Admission::Queued,
        );
        let in_a = FakeCli::start(Some(&a));
        in_a.register(&a, IN_A);
        let stays = FakeCli::start(Some(&b));
        stays.register(&b, STAYS);
        let goes = FakeCli::start(Some(&b));
        goes.register(&b, GOES);
        let later = FakeCli::start(Some(&a));
        let mut processes = vec![&in_a, &stays, &goes];
        let row = |snapshot: &Snapshot, cli: &FakeCli| {
            snapshot
                .agents
                .iter()
                .find(|row| row.owner == cli.1.key && row.child_id.is_none())
                .map(|row| row.id.clone())
        };
        let first = pass(&mut collector, &processes);
        let (stays_row, goes_row) = (row(&first, &stays).unwrap(), row(&first, &goes).unwrap());
        let in_a_row = row(&first, &in_a).unwrap();
        pass(&mut collector, &processes);

        std::fs::rename(&share, &away).unwrap();
        later.register(&a, LATER);
        processes.push(&later);
        let mut later_row = None;
        for _ in 0..2 {
            let held = pass(&mut collector, &processes);
            assert_eq!(held.homes[1].present, None);
            assert_eq!(row(&held, &stays), None);
            assert_eq!(row(&held, &goes), None);
            assert_eq!(row(&held, &in_a).as_ref(), Some(&in_a_row));
            later_row = row(&held, &later);
            assert!(later_row.is_some());
            assert!(
                held.events.iter().all(|e| e.kind != EventKind::Ended),
                "{:?}",
                held.events
            );
            let shown = crate::wire::display_path(&b.path);
            let home = &held.homes[1];
            assert_eq!(
                (home.provider, home.label.as_str(), home.path.as_str()),
                (Provider::Claude, "b", shown.as_str())
            );
            for cli in [&stays, &goes] {
                let decision = collector
                    .verdicts()
                    .iter()
                    .find(|v| v.process == Some(cli.1.key))
                    .unwrap();
                assert_eq!(decision.status, VerdictStatus::Unknown);
                assert!(
                    decision
                        .reason
                        .contains(&format!("in home \"b\" ({shown})"))
                        && decision.reason.contains("could not be looked at"),
                    "{decision:?}"
                );
            }
        }
        // `goes` ends while its home cannot be looked at.
        let registration = format!("{}.json", goes.1.key.pid);
        std::fs::remove_file(away.join("b").join("sessions").join(registration)).unwrap();
        processes.retain(|cli| cli.1.key != goes.1.key);
        std::fs::rename(&away, &share).unwrap();
        let back = pass(&mut collector, &processes);
        assert_eq!(back.homes[1].present, Some(true));
        assert_eq!(row(&back, &stays).as_ref(), Some(&stays_row));
        assert_eq!(events_of(&back, &stays_row), []);
        assert_eq!(events_of(&back, &goes_row), [EventKind::Ended]);
        assert_eq!(events_of(&back, &in_a_row), []);
        assert_eq!(
            events_of(&back, later_row.as_deref().unwrap()),
            [EventKind::Started]
        );

        // A home established as gone ends its rows.
        std::fs::remove_dir_all(&b.path).unwrap();
        let gone = pass(&mut collector, &processes);
        assert_eq!(gone.homes[1].present, Some(false));
        assert_eq!(events_of(&gone, &stays_row), [EventKind::Ended]);
        assert_eq!(events_of(&gone, &in_a_row), []);
    }

    /// A process whose environment does not name its home and that only
    /// home A registers is placed in A while every listed home is read.
    /// While home B cannot be looked at, B could register it too: it is not
    /// placed, and its row in A is neither shown nor ended, and does not
    /// start again once B is read.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_process_is_not_placed_while_a_listed_home_could_not_be_looked_at() {
        const S1: &str = "55555555-5555-4555-8555-555555555555";
        let tmp = tempfile::tempdir().unwrap();
        let a = made_home(tmp.path(), "a");
        let share = tmp.path().join("share");
        let away = tmp.path().join("away");
        let b = made_home(&share, "b");
        let mut collector = Collector::new(
            synthetic_settings(vec![a.clone(), b.clone()]),
            Admission::Queued,
        );
        let cli = FakeCli::start(None);
        cli.register(&a, S1);
        let sessions = |snapshot: &Snapshot| {
            snapshot
                .agents
                .iter()
                .filter(|row| row.owner == cli.1.key && row.child_id.is_none())
                .map(|row| {
                    (
                        row.id.clone(),
                        row.home_id.clone(),
                        row.conversation.session_id.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let first = sessions(&pass(&mut collector, &[&cli]));
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(
            (&first[0].1, first[0].2.as_str()),
            (&a.id(Provider::Claude), S1)
        );
        let id = first[0].0.clone();
        pass(&mut collector, &[&cli]);

        std::fs::rename(&share, &away).unwrap();
        for _ in 0..2 {
            let held = pass(&mut collector, &[&cli]);
            assert_eq!(sessions(&held), []);
            assert_eq!(events_of(&held, &id), []);
            let verdicts: Vec<_> = collector
                .verdicts()
                .iter()
                .filter(|v| v.process == Some(cli.1.key))
                .collect();
            assert_eq!(verdicts.len(), 1, "{verdicts:?}");
            assert_eq!(verdicts[0].status, VerdictStatus::Unknown);
            assert!(
                verdicts[0].reason.contains("could not be looked at"),
                "{verdicts:?}"
            );
        }
        std::fs::rename(&away, &share).unwrap();
        let back = pass(&mut collector, &[&cli]);
        assert_eq!(sessions(&back), first);
        assert_eq!(events_of(&back, &id), []);
    }

    /// A process withheld because home B cannot be looked at does not hold
    /// its row in home A once A is known to be gone: the row ends.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_withheld_process_does_not_hold_its_row_in_a_home_that_is_gone() {
        const S1: &str = "66666666-6666-4666-8666-666666666666";
        let tmp = tempfile::tempdir().unwrap();
        let a = made_home(tmp.path(), "a");
        let share = tmp.path().join("share");
        let b = made_home(&share, "b");
        let mut collector = Collector::new(
            synthetic_settings(vec![a.clone(), b.clone()]),
            Admission::Queued,
        );
        let cli = FakeCli::start(None);
        cli.register(&a, S1);
        let id = |snapshot: &Snapshot| {
            snapshot
                .agents
                .iter()
                .find(|row| row.owner == cli.1.key && row.child_id.is_none())
                .map(|row| row.id.clone())
        };
        let id = id(&pass(&mut collector, &[&cli])).unwrap();
        pass(&mut collector, &[&cli]);

        std::fs::remove_dir_all(&a.path).unwrap();
        std::fs::rename(&share, tmp.path().join("away")).unwrap();
        let snapshot = pass(&mut collector, &[&cli]);
        let present: Vec<_> = snapshot.homes.iter().map(|home| home.present).collect();
        assert_eq!(present, [Some(false), None]);
        assert_eq!(events_of(&snapshot, &id), [EventKind::Ended]);
    }

    /// Each provider's decision on a process whose home could not be looked
    /// at names that home.
    #[test]
    fn every_provider_names_the_home_it_could_not_look_at() {
        let tmp = tempfile::tempdir().unwrap();
        let share = tmp.path().join("share");
        let home = |provider: Provider| Home {
            label: format!("{}-share", provider.id()),
            path: share.join(provider.id()),
            origin: crate::model::Origin::Named,
        };
        let mut settings = synthetic_settings(Vec::new());
        let processes: Vec<_> = [
            (Provider::Claude, "/tools/claude", vec!["claude"]),
            (Provider::Codex, "/tools/codex", vec!["codex"]),
            (Provider::Antigravity, "/tools/agy", vec!["agy"]),
            (
                Provider::Cursor,
                "/tools/node",
                vec![
                    "node",
                    "/opt/cursor-agent/versions/2026.11.19-f005e9d/index.js",
                ],
            ),
            (Provider::Grok, "/tools/grok", vec!["grok"]),
        ]
        .into_iter()
        .enumerate()
        .map(|(n, (provider, executable, args))| {
            settings.homes[provider] = vec![home(provider)];
            ProcessInfo {
                key: ProcessKey {
                    pid: 4_100_000 + n as u32,
                    started: 1,
                },
                parent_pid: None,
                launcher: None,
                executable: executable.into(),
                args: args.into_iter().map(Into::into).collect(),
                cwd: None,
                started_at_ms: 0,
                start_uncertainty_ms: 0,
                cpu_percent: None,
                rss_bytes: 0,
                suspended: false,
                provider_home: Some(crate::model::ProcessHome::Resolved(home(provider).path)),
            }
        })
        .collect();
        let mut collector = Collector::new(settings, Admission::Queued);
        collector.collect_from(
            ProcessSnapshot {
                processes: processes.clone(),
                ..ProcessSnapshot::default()
            },
            Instant::now(),
            UsageMode::Cached,
        );
        for process in &processes {
            let provider = provider_for_process(process).unwrap();
            let decision = collector
                .verdicts()
                .iter()
                .find(|v| v.process == Some(process.key))
                .unwrap_or_else(|| panic!("{provider:?}: {:?}", collector.verdicts()));
            let shown = crate::wire::display_path(&home(provider).path);
            assert_eq!(decision.status, VerdictStatus::Unknown, "{decision:?}");
            assert!(
                decision.reason.contains(&format!(
                    "in home \"{}-share\" ({shown}), which is not available: its directory could not be looked at",
                    provider.id()
                )),
                "{decision:?}"
            );
        }
    }

    #[test]
    fn a_held_home_keeps_its_rows_without_events_until_it_is_read() {
        let agents = crate::demo::snapshot().agents;
        let row = &agents[0];
        let held = Held {
            homes: HashSet::from([row.home_id.clone()]),
            ..Held::default()
        };
        let others: Vec<_> = agents
            .iter()
            .filter(|a| a.home_id != row.home_id)
            .cloned()
            .collect();
        assert!(!others.is_empty());
        let mut history = History::default();
        history.observe(&agents, 1, false, &Held::default(), &Paused::default());
        history.observe(&others, 2, false, &held, &Paused::default());
        // A gap records nothing and still keeps what the held home showed.
        history.observe(&others, 3, true, &held, &Paused::default());
        assert!(history.events().is_empty(), "{:?}", history.events());
        history.observe(&agents, 4, false, &Held::default(), &Paused::default());
        assert!(history.events().is_empty(), "{:?}", history.events());
        history.observe(&others, 5, false, &Held::default(), &Paused::default());
        let events = history.events();
        assert!(events.iter().all(|e| e.kind == EventKind::Ended));
        let ended: HashSet<_> = events.iter().filter_map(|e| e.row_id.clone()).collect();
        let expected: HashSet<_> = agents
            .iter()
            .filter(|a| a.home_id == row.home_id)
            .map(|a| a.id.clone())
            .collect();
        assert_eq!(ended, expected);
    }

    /// A state is dated by its provider's record, else by the pass that saw
    /// it begin.
    #[test]
    fn a_state_began_when_its_provider_says_or_a_pass_saw_it_begin() {
        let none = (Held::default(), Paused::default());
        let mut history = History::default();
        let mut pass = |at_ms: u64, gap: bool, activity: Activity, recorded: Option<u64>| {
            let mut rows = crate::demo::snapshot().agents;
            rows.truncate(1);
            rows[0].activity = activity;
            rows[0].activity_since_ms = recorded;
            history.observe(&rows, at_ms, gap, &none.0, &none.1);
            history.date(&mut rows);
            rows[0].activity_since_ms
        };
        use Activity::{Idle, Unknown, Waiting, Working};
        assert_eq!(pass(100, false, Working, None), None, "already so");
        assert_eq!(pass(200, false, Working, None), None);
        assert_eq!(pass(300, false, Waiting, None), Some(300));
        assert_eq!(pass(400, false, Waiting, None), Some(300));
        assert_eq!(pass(500, false, Waiting, Some(290)), Some(290));
        assert_eq!(pass(600, false, Waiting, None), Some(290));
        assert_eq!(pass(700, false, Working, Some(650)), Some(650));
        assert_eq!(pass(800, false, Working, Some(790)), Some(790), "anew");
        assert_eq!(pass(900, false, Idle, Some(5_000)), Some(900), "to come");
        assert_eq!(pass(1_000, false, Unknown, None), None);
        assert_eq!(pass(1_100, false, Idle, None), None, "maybe before");
        assert_eq!(pass(1_200, false, Working, None), Some(1_200));
        assert_eq!(pass(90_000, true, Working, None), None, "after a gap");
        assert_eq!(pass(90_100, false, Working, None), None);
        assert_eq!(pass(90_200, false, Idle, None), Some(90_200));
        assert_eq!(pass(80_000, false, Idle, None), None, "the clock went back");
        assert_eq!(pass(80_100, false, Working, None), Some(80_100));
    }

    /// The first row of the demo after passes that read it as each of
    /// `passes`: when, after a gap or not, its activity and its record of it.
    fn after_passes(passes: &[(u64, bool, Activity, Option<u64>)]) -> Snapshot {
        let mut history = History::default();
        let mut snapshot = Snapshot::empty();
        snapshot
            .agents
            .push(crate::demo::snapshot().agents.remove(0));
        for &(at_ms, gap, activity, recorded) in passes {
            snapshot.captured_at_ms = at_ms;
            snapshot.agents[0].activity = activity;
            snapshot.agents[0].activity_since_ms = recorded;
            history.record(
                &mut snapshot,
                &HashMap::new(),
                gap,
                &Held::default(),
                &Paused::default(),
            );
        }
        snapshot
    }

    fn stretches(snapshot: &Snapshot) -> Vec<(Activity, u64)> {
        let stretches = snapshot.agents[0].timeline.iter();
        stretches.map(|s| (s.activity, s.since_ms)).collect()
    }

    fn timeline_of(passes: &[(u64, bool, Activity, Option<u64>)]) -> Vec<(Activity, u64)> {
        stretches(&after_passes(passes))
    }

    #[test]
    fn two_questions_on_successive_passes_are_two_waits() {
        use Activity::{Idle, Unknown, Waiting, Working};
        let snapshot = after_passes(&[
            (100, false, Idle, Some(10)),
            (200, false, Waiting, Some(150)),
            (300, false, Waiting, None),
            (400, false, Waiting, Some(350)),
            (500, false, Waiting, Some(350)),
            (600, false, Working, Some(520)),
        ]);
        assert_eq!(
            stretches(&snapshot),
            [
                (Idle, 10),
                (Waiting, 150),
                (Unknown, 300),
                (Waiting, 350),
                (Working, 520),
            ]
        );
        let events: Vec<_> = snapshot.events.iter().map(|e| (e.kind, e.at_ms)).collect();
        assert_eq!(events, [(EventKind::State, 400), (EventKind::State, 200)]);
        assert_eq!(snapshot.waits_begun, 2);
    }

    #[test]
    fn a_question_seen_for_one_instant_stays_in_the_history() {
        use Activity::{Unknown, Waiting, Working};
        for date in [Some(90), Some(200)] {
            // The first date can be even earlier than the scan that saw
            // work. Only the scan at 200 can attest to the first question.
            let first = [(100, false, Working, Some(50)), (200, false, Waiting, date)];
            for next in [201, 202, 250] {
                let mut passes = first.to_vec();
                passes.extend([
                    (next, false, Waiting, Some(next)),
                    (next, false, Waiting, Some(next)),
                    (400, false, Working, Some(350)),
                ]);
                let snapshot = after_passes(&passes);
                let mut expected = vec![(Working, 50), (Waiting, 200)];
                if next > 201 {
                    expected.push((Unknown, 201));
                }
                expected.extend([(Waiting, next), (Working, 350)]);
                assert_eq!(stretches(&snapshot), expected);
                assert_eq!(snapshot.waits_begun, 2);
                assert_eq!(snapshot.events.len(), 2);
            }
        }
    }

    #[test]
    fn only_a_question_dated_between_scans_splits_a_wait() {
        use Activity::{Unknown, Waiting};
        for date in [None, Some(30), Some(50), Some(80), Some(100), Some(201)] {
            let passes = [(100, false, Waiting, Some(50)), (200, false, Waiting, date)];
            let snapshot = after_passes(&passes);
            let start = date.unwrap_or(50).min(50);
            assert_eq!(stretches(&snapshot), [(Waiting, start)], "{date:?}");
            assert!(snapshot.events.is_empty(), "{date:?}");
        }
        // Without a date for the first question, do not assume there were two.
        let passes = [
            (100, false, Waiting, None),
            (200, false, Waiting, Some(150)),
        ];
        let undated = after_passes(&passes);
        assert_eq!(stretches(&undated), [(Waiting, 100)]);
        assert!(undated.events.is_empty());

        let passes = [
            (100, false, Waiting, Some(50)),
            (200, false, Waiting, Some(200)),
        ];
        assert_eq!(
            timeline_of(&passes),
            [(Waiting, 50), (Unknown, 100), (Waiting, 200)]
        );
    }

    #[test]
    fn a_timeline_joins_what_passes_saw_with_what_the_provider_records() {
        use Activity::{Idle, Unknown, Waiting, Working};
        let mut passes = vec![(100, false, Working, None), (200, false, Working, Some(50))];
        assert_eq!(
            timeline_of(&passes),
            [(Working, 50)],
            "before the first pass"
        );
        passes.push((300, false, Waiting, None));
        passes.push((400, false, Waiting, Some(290)));
        assert_eq!(
            timeline_of(&passes)[1..],
            [(Waiting, 300)],
            "as it was read"
        );
        // One turn after another is one time of work.
        passes.push((500, false, Working, Some(450)));
        passes.push((600, false, Working, Some(590)));
        passes.push((700, false, Unknown, None));
        passes.push((800, false, Working, Some(650)));
        passes.push((900, false, Idle, Some(870)));
        assert_eq!(
            timeline_of(&passes)[2..],
            [(Working, 450), (Unknown, 700), (Working, 800), (Idle, 870)]
        );
    }

    /// A Codex thread that a new process resumed was idle, or in a turn that
    /// its old process left open, long before.
    #[test]
    fn a_row_did_nothing_before_its_agent_started() {
        let mut history = History::default();
        let mut rows = crate::demo::snapshot().agents;
        rows.truncate(1);
        rows[0].activity = Activity::Idle;
        rows[0].activity_since_ms = Some(1_000);
        rows[0].started_at_ms = Some(50_000);
        history.observe(&rows, 60_000, false, &Held::default(), &Paused::default());
        history.date(&mut rows);
        assert_eq!(rows[0].timeline[0].since_ms, 50_000);
    }

    /// Passes at any pace, with dates old and new, the clock set back and the
    /// machine asleep: what was known up to a pass stays, and each stretch
    /// begins after the one before it and not after the pass.
    #[test]
    fn no_pass_changes_what_earlier_ones_read() {
        use Activity::{Idle, Unknown, Waiting, Working};
        let mut random = 7_u64;
        let mut upto = |n: u64| {
            random = random.wrapping_mul(6_364_136_223_846_793_005) + 1;
            (random >> 33) % n
        };
        let (mut passes, mut at) = (Vec::new(), 1_000_000);
        let mut before: Vec<(Activity, u64)> = Vec::new();
        for _ in 0..45 {
            let read = at;
            at = match upto(8) {
                0 => at - upto(200),
                _ => at + 1 + upto(100),
            };
            let activity = [Working, Working, Waiting, Idle, Unknown][upto(5) as usize];
            let recorded = (upto(3) > 0).then(|| at - upto(400));
            passes.push((at, upto(6) == 0, activity, recorded));
            let now = timeline_of(&passes);
            assert!(now.is_sorted_by(|a, b| a.1 < b.1), "{now:?}");
            let last = now.last().unwrap();
            assert!(last.0 == activity && last.1 <= at, "{now:?} at {at}");
            let kept = read.min(at);
            let known: Vec<_> = before.iter().filter(|s| s.1 < kept).skip(1).collect();
            let still: Vec<_> = now.iter().filter(|s| s.1 < kept).skip(1).collect();
            assert_eq!(still, known, "read at {read}, then {:?}", passes.last());
            before = now;
        }
    }

    /// A stopped turn that goes on keeps the date it began at.
    #[test]
    fn a_stop_within_a_turn_stays_in_its_timeline() {
        use Activity::{Suspended, Unknown, Working};
        let turn = Some(1_000);
        let mut passes = vec![
            (10_000, false, Working, turn),
            (20_000, false, Suspended, None),
            (50_000, false, Suspended, None),
            (60_000, false, Working, turn),
            (80_000, false, Working, turn),
        ];
        let stop = [(Working, 1_000), (Suspended, 20_000)];
        assert_eq!(timeline_of(&passes)[..2], stop);
        assert_eq!(timeline_of(&passes)[2..], [(Working, 60_000)]);
        // Stopped again, and continued while the machine slept.
        passes.push((90_000, false, Suspended, None));
        passes.push((95_000, false, Suspended, None));
        passes.push((900_000, true, Working, turn));
        passes.push((910_000, false, Working, turn));
        assert_eq!(
            timeline_of(&passes)[3..],
            [(Suspended, 90_000), (Unknown, 95_000), (Working, 900_000)]
        );
    }

    #[test]
    fn time_in_which_no_pass_read_a_row_is_unknown_in_its_timeline() {
        use Activity::{Idle, Unknown, Working};
        let after = |activity, recorded| {
            let passes = [
                (100, false, Working, None),
                (5_000, false, Working, None),
                (900_000, true, activity, recorded),
                (903_000, false, activity, recorded),
            ];
            timeline_of(&passes)[1..].to_vec()
        };
        let unknown = [(Unknown, 5_000), (Working, 900_000)];
        assert_eq!(after(Working, None), unknown);
        assert_eq!(after(Working, Some(90)), unknown, "a turn's old date");
        assert_eq!(
            after(Idle, Some(600_000)),
            [(Unknown, 5_000), (Idle, 600_000)]
        );
    }

    /// A pass that cannot read a row's home holds the row, for at most a
    /// minute.
    #[test]
    fn a_minute_in_which_a_home_could_not_be_read_is_unknown() {
        use Activity::{Unknown, Working};
        let held_until = |back: u64| {
            let mut history = History::default();
            let mut rows = crate::demo::snapshot().agents;
            rows.truncate(1);
            (rows[0].activity, rows[0].activity_since_ms) = (Working, None);
            let (mut held, paused) = (Held::default(), Paused::default());
            history.observe(&rows, 1_000, false, &held, &paused);
            held.homes.insert(rows[0].home_id.clone());
            for at_ms in (2_000..back).step_by(1_000) {
                history.observe(&[], at_ms, false, &held, &paused);
            }
            history.observe(&rows, back, false, &Held::default(), &paused);
            history.date(&mut rows);
            let stretches = rows[0].timeline.iter();
            stretches
                .map(|s| (s.activity, s.since_ms))
                .collect::<Vec<_>>()
        };
        assert_eq!(held_until(61_000), [(Working, 1_000)]);
        assert_eq!(held_until(62_000), [(Unknown, 1_000), (Working, 62_000)]);
    }

    /// The slowest pace starts a pass each minute, and a pass takes a moment.
    #[test]
    fn a_pass_each_minute_leaves_no_time_unread() {
        use Activity::Working;
        let passes = [0, 60_200, 120_100, 180_900].map(|at| (at + 100, false, Working, None));
        assert_eq!(timeline_of(&passes), [(Working, 100)]);
    }

    #[test]
    fn a_timeline_is_an_hour_and_bounded() {
        use Activity::{Idle, Working};
        const HOUR: u64 = 3_600_000;
        let each = |step: u64| {
            let passes: Vec<_> = (0..=2 * HOUR / step)
                .map(|i| {
                    (
                        i * step,
                        false,
                        if i % 2 == 0 { Working } else { Idle },
                        None,
                    )
                })
                .collect();
            timeline_of(&passes)
        };
        let slow = each(50_000);
        assert_eq!(slow.len(), 73);
        assert!(slow[0].1 <= HOUR && slow[1].1 > HOUR, "{slow:?}");
        let fast = each(10_000);
        assert_eq!(fast.len(), STRETCHES_MAX);
        assert_eq!(fast.last(), Some(&(Working, 2 * HOUR)));
    }

    /// A row that appears is dated only when it is new, and one of a home
    /// that could not be read only when that was short.
    #[test]
    fn a_state_that_may_have_begun_unseen_has_no_time() {
        const NOW: u64 = 10_000_000;
        let since = |started: Option<u64>| {
            let mut history = History::default();
            let none = (Held::default(), Paused::default());
            history.observe(&[], NOW - 1_000, false, &none.0, &none.1);
            let mut rows = crate::demo::snapshot().agents;
            rows.truncate(1);
            rows[0].activity_since_ms = None;
            rows[0].started_at_ms = started;
            history.observe(&rows, NOW, false, &none.0, &none.1);
            history.date(&mut rows);
            rows[0].activity_since_ms
        };
        assert_eq!(since(Some(NOW - 2_000)), Some(NOW));
        assert_eq!(since(Some(NOW - 3_600_000)), None);
        assert_eq!(since(Some(NOW + 500_000)), None, "by another clock");
        assert_eq!(since(None), None);

        let held_for = |ms: u64| {
            let mut history = History::default();
            let mut rows = crate::demo::snapshot().agents;
            rows.truncate(1);
            rows[0].activity_since_ms = None;
            rows[0].activity = Activity::Idle;
            let (mut held, paused) = (Held::default(), Paused::default());
            history.observe(&rows, NOW, false, &held, &paused);
            held.homes.insert(rows[0].home_id.clone());
            for at_ms in (NOW..NOW + ms).step_by(10_000) {
                history.observe(&[], at_ms, false, &held, &paused);
            }
            rows[0].activity = Activity::Working;
            history.observe(&rows, NOW + ms, false, &Held::default(), &paused);
            history.date(&mut rows);
            rows[0].activity_since_ms
        };
        assert_eq!(held_for(20_000), Some(NOW + 20_000));
        assert_eq!(held_for(3_600_000), None);
    }

    /// A row's id, its parent and its output count.
    type Wrote = (&'static str, Option<&'static str>, Option<u64>);

    /// What the last of `passes`, each with its minute, says of the row `id`:
    /// the tokens of the hour, and the minute they are counted from.
    fn wrote(passes: &[(u64, Vec<Wrote>)], held: &Held, id: &str) -> (Option<u64>, Option<u64>) {
        use crate::kill::test_support::{NOW, row};
        let mut history = History::default();
        let mut records: HashMap<&str, Records> = HashMap::new();
        let mut rows = Vec::new();
        for (minute, pass) in passes {
            let at_ms = NOW + minute * 60_000;
            let mut written = HashMap::new();
            rows = pass
                .iter()
                .map(|&(id, parent, output)| {
                    let mut row = row(id, id, 30, parent, RowKind::Session);
                    let records = records.entry(id).or_default();
                    let new = records.count(&mut row.usage, output, at_ms);
                    written.extend(new.map(|new| (id.to_owned(), new)));
                    row
                })
                .collect();
            history.observe(&rows, at_ms, false, held, &Paused::default());
            history.read_output(&written, at_ms);
            history.date(&mut rows);
        }
        let usage = &rows.iter().find(|row| row.id == id).unwrap().usage;
        let since = usage.output_counted_since_ms.map(|at| (at - NOW) / 60_000);
        (usage.output_last_hour, since)
    }

    /// What a row wrote before the first pass is unknown, and the rest leaves
    /// the hour as it ages.
    #[test]
    fn a_row_tells_what_it_wrote_in_the_last_hour() {
        let pass = |minute, output| (minute, vec![("a", None, output)]);
        for (passes, expected) in [
            (vec![pass(0, None)], (None, None)),
            // One pass tells nothing of what is new.
            (vec![pass(0, Some(900))], (None, None)),
            (vec![pass(0, None), pass(9, Some(900))], (None, None)),
            (
                vec![pass(0, None), pass(9, Some(900)), pass(10, Some(900))],
                (Some(0), Some(9)),
            ),
            (
                vec![pass(0, Some(900)), pass(5, Some(999))],
                (Some(99), Some(0)),
            ),
            (
                vec![pass(0, Some(900)), pass(5, Some(999)), pass(8, None)],
                (Some(99), Some(0)),
            ),
            (
                vec![
                    pass(0, Some(900)),
                    pass(5, Some(999)),
                    pass(30, Some(1_019)),
                    pass(60, Some(1_022)),
                ],
                (Some(122), Some(0)),
            ),
            (
                vec![
                    pass(0, Some(900)),
                    pass(5, Some(999)),
                    pass(30, Some(1_019)),
                    pass(70, Some(1_022)),
                ],
                (Some(23), Some(0)),
            ),
            (
                vec![pass(0, Some(500)), pass(120, Some(500))],
                (Some(0), Some(0)),
            ),
        ] {
            assert_eq!(
                wrote(&passes, &Held::default(), "a"),
                expected,
                "{passes:?}"
            );
        }
    }

    /// Each row has the rows below it, and keeps what they wrote once they
    /// ended, whichever ends first.
    #[test]
    fn a_row_tells_what_its_subagents_wrote() {
        let a = |output| ("a", None, Some(output));
        let b = |output| ("b", Some("a"), Some(output));
        let c = |output| ("c", Some("b"), Some(output));
        let after = |passes: &[(u64, Vec<Wrote>)], held: &Held, id| {
            let all = [(0, vec![a(0), b(0), c(0)]), (1, vec![a(1), b(20), c(300)])];
            wrote(&[&all, passes].concat(), held, id)
        };
        let none = Held::default();
        for (id, tokens) in [("a", 321), ("b", 320), ("c", 300)] {
            assert_eq!(after(&[], &none, id), (Some(tokens), Some(0)), "{id}");
        }
        for ends in [
            vec![(2, vec![a(1)])],
            vec![(2, vec![a(1), b(20)]), (3, vec![a(1)])],
        ] {
            assert_eq!(after(&ends, &none, "a"), (Some(321), Some(0)), "{ends:?}");
        }
        // A row whose own count no pass has read yet has theirs, and goes on
        // from there.
        let unread = |b| vec![("a", None, None), ("b", Some("a"), Some(b))];
        let alone = |output| vec![("a", None, output)];
        for (passes, expected) in [
            (vec![], (None, None)),
            (vec![(1, unread(570))], (Some(70), Some(0))),
            (
                vec![(1, unread(570)), (2, alone(None))],
                (Some(70), Some(0)),
            ),
            (
                vec![
                    (1, unread(570)),
                    (2, alone(None)),
                    (3, alone(Some(900))),
                    (4, alone(Some(905))),
                ],
                (Some(75), Some(0)),
            ),
        ] {
            let passes = [vec![(0, unread(500))], passes].concat();
            assert_eq!(wrote(&passes, &none, "a"), expected, "{passes:?}");
        }
        // One that comes back counts anew, so nothing counts twice.
        let back = [
            (2, vec![a(1)]),
            (3, vec![a(1), b(25)]),
            (4, vec![a(1), b(29)]),
        ];
        assert_eq!(after(&back, &none, "a"), (Some(325), Some(0)));
        assert_eq!(after(&back, &none, "b"), (Some(4), Some(3)));
        // One that a pass could not tell of has not ended.
        let held = Held {
            homes: HashSet::from(["claude-home".into()]),
            ..Held::default()
        };
        let missing = [(2, vec![a(1), b(20)])];
        assert_eq!(after(&missing, &held, "b"), (Some(320), Some(0)));
    }

    /// Where the records of one row do not say when it wrote something that
    /// is partly in the hour, the hour of every row begins after that, and
    /// after what another row wrote at a time not known that overlaps it. A
    /// session that ended has its part in it.
    #[test]
    fn the_hour_of_all_rows_begins_after_a_time_that_nobody_can_place() {
        use crate::kill::test_support::{NOW, row};
        let at = |minute: u64| NOW + minute * 60_000;
        let mut history = History::default();
        let mut told = Vec::new();
        let mut written: HashMap<_, Written> = HashMap::new();
        let a = written.entry("a".into()).or_default();
        a.add(Some(at(5)), 7);
        a.add(Some(at(44)), 2);
        a.add_between(at(30), at(48), 3);
        a.add(Some(at(49)), 4);
        let b = written.entry("b".into()).or_default();
        b.add_between(at(0), at(40), 50);
        let first = HashMap::from(["a", "b"].map(|id| (id.to_owned(), Written::default())));
        for (minute, written, open) in [
            (0, &first, 2),
            (50, &written, 2),
            (70, &first, 2),
            (71, &first, 1),
        ] {
            let mut rows =
                ["a", "b"].map(|id| row(id, id, 30, None, RowKind::Session))[..open].to_vec();
            let (held, idle) = (Held::default(), Paused::default());
            history.observe(&rows, at(minute), false, &held, &idle);
            history.read_output(written, at(minute));
            history.date(&mut rows);
            let hour = |row: &Agent| {
                (
                    row.usage.output_last_hour,
                    row.usage.output_counted_since_ms,
                )
            };
            told.push(rows.iter().map(hour).collect::<Vec<_>>());
        }
        let hour = |tokens, minute| (Some(tokens), Some(at(minute)));
        assert_eq!(told[1], [hour(16, 0), hour(50, 0)]);
        assert_eq!(told[2], [hour(4, 48), hour(0, 48)]);
        assert_eq!(told[3], [hour(4, 48)]);
        let (id, b) = &history.ended[0];
        let b = b.told(id, history.hour_from_ms);
        assert_eq!((b.output_last_hour, b.output_counted_since_ms), hour(0, 48));
    }

    /// A session is in the rows or has ended, with its whole hour, and in
    /// neither while no pass can tell. What it did is known until a pass last
    /// read it, also where that pass is long ago.
    #[test]
    fn a_session_that_ended_keeps_its_hour() {
        use crate::kill::test_support::{NOW, row};
        use Activity::{Idle, Unknown, Working};
        let at = |minute: u64| NOW + minute * 60_000;
        let session = |id, parent, activity, since| {
            let mut agent = row(id, id, 30, parent, RowKind::Session);
            agent.home_id = "home".into();
            (agent.activity, agent.activity_since_ms) = (activity, Some(at(since)));
            agent.started_at_ms = Some(at(0));
            agent
        };
        let rows = |minute| {
            // It comes back with a state from before it was gone, in another
            // folder, and ends again.
            let a = match minute {
                0..=20 => Some(session("a", None, Working, 0)),
                30..=35 => {
                    let mut a = session("a", None, Idle, 18);
                    a.project = Some("/moved".into());
                    Some(a)
                }
                _ => None,
            };
            let b = (minute <= 10).then(|| session("b", Some("a"), Working, 0));
            let c = (minute <= 33).then(|| session("c", None, Idle, 0));
            [a, b, c].into_iter().flatten().collect()
        };
        // What it wrote is known where that is nothing, too.
        for writes in [1, 0] {
            let mut history = History::default();
            let mut told = HashMap::new();
            for minute in 0..=100 {
                let mut snapshot = Snapshot::empty();
                snapshot.captured_at_ms = at(minute);
                snapshot.agents = rows(minute);
                let wrote = |all: &[(u64, u64)]| {
                    let mut written = Written::default();
                    for &(_, tokens) in all.iter().filter(|(when, _)| *when == minute) {
                        written.add(Some(at(minute)), tokens * writes);
                    }
                    written
                };
                let written = HashMap::from([
                    ("a".into(), wrote(&[(10, 5), (33, 70)])),
                    ("b".into(), wrote(&[(10, 40)])),
                ]);
                // No pass can tell of `c` until one that comes after a gap.
                let mut held = Held::default();
                if (34..41).contains(&minute) {
                    held.rows.insert("c".into());
                }
                let gap = minute == 41;
                history.record(&mut snapshot, &written, gap, &held, &Paused::default());
                let ago = |ms: u64| (ms - NOW) / 60_000;
                let did = |timeline: Vec<Stretch>| {
                    let did = timeline.iter().map(|s| (s.activity, ago(s.since_ms)));
                    did.collect::<Vec<_>>()
                };
                let open = snapshot.agents.into_iter().find(|row| row.id == "a");
                let open = open.map(|a| (did(a.timeline), a.usage.output_last_hour));
                let ended = snapshot.ended_sessions.into_iter().map(|past| {
                    let last = ago(past.last_seen_ms);
                    (past.row_id, last, did(past.timeline), past.output_last_hour)
                });
                told.insert(minute, (open, ended.collect::<Vec<_>>()));
            }
            let first = vec![(Working, 0)];
            let whole = vec![(Working, 0), (Unknown, 20), (Idle, 30)];
            let a = |last, did: &Vec<_>, tokens| {
                ("a".to_owned(), last, did.clone(), Some(tokens * writes))
            };
            let c = || ("c".to_owned(), 33, vec![(Idle, 0)], None);
            for (minute, open, ended) in [
                (11, Some((first.clone(), Some(45 * writes))), vec![]),
                (21, None, vec![a(20, &first, 45)]),
                (30, Some((whole.clone(), Some(45 * writes))), vec![]),
                (35, Some((whole.clone(), Some(115 * writes))), vec![]),
                (36, None, vec![a(35, &whole, 115)]),
                (40, None, vec![a(35, &whole, 115)]),
                (41, None, vec![a(35, &whole, 115), c()]),
                (93, None, vec![a(35, &whole, 70), c()]),
                (94, None, vec![a(35, &whole, 0)]),
                (95, None, vec![a(35, &whole, 0)]),
                (96, None, vec![]),
            ] {
                assert_eq!(told[&minute], (open, ended), "{minute}, {writes}");
            }
        }
    }

    /// The pass in which the session ends cannot tell of its subagent. What
    /// that wrote is told once: by the session if it comes back before the
    /// subagent ends, and else by the subagent itself.
    #[test]
    fn a_subagent_that_ends_after_its_session_tells_what_it_wrote() {
        use crate::kill::test_support::{NOW, row};
        let session = || row("a", "a", 30, None, RowKind::Session);
        let subagent = || row("b", "b", 30, Some("a"), RowKind::Subagent);
        let written = |tokens| {
            let mut written = Written::default();
            written.add(Some(NOW + 60_000), tokens);
            written
        };
        let both = HashMap::from([("a".into(), written(5)), ("b".into(), written(40))]);
        let own = |id: &str, tokens| (id.to_owned(), Some(tokens));
        for (back, open, ended) in [
            (false, vec![], vec![own("a", 5), own("b", 40)]),
            (true, vec![own("a", 45)], vec![]),
        ] {
            let mut history = History::default();
            let mut told = Vec::new();
            for (minute, agents, holds) in [
                (0, vec![session(), subagent()], false),
                (1, vec![session(), subagent()], false),
                (2, vec![], true),
                (3, back.then(session).into_iter().collect(), true),
                (4, back.then(session).into_iter().collect(), false),
            ] {
                let mut snapshot = Snapshot::empty();
                snapshot.captured_at_ms = NOW + minute * 60_000;
                snapshot.agents = agents;
                let held = Held {
                    rows: holds.then(|| "b".to_owned()).into_iter().collect(),
                    ..Held::default()
                };
                let written = match minute {
                    0 => &HashMap::from([("a".into(), written(0)), ("b".into(), written(0))]),
                    1 => &both,
                    _ => &HashMap::new(),
                };
                history.record(&mut snapshot, written, false, &held, &Paused::default());
                let rows = snapshot.agents.into_iter();
                let rows = rows.map(|row| (row.id, row.usage.output_last_hour));
                let past = snapshot.ended_sessions.into_iter();
                let mut past: Vec<_> = past.map(|p| (p.row_id, p.output_last_hour)).collect();
                past.sort();
                told.push((rows.collect::<Vec<_>>(), past));
            }
            assert_eq!(told[2], (vec![], vec![own("a", 5)]), "{back}");
            assert_eq!(told[4], (open, ended), "{back}");
        }
    }

    /// An agent of another home, and one of its own home below that, stay on
    /// the accounts they wrote on: while they are open, once they ended, once
    /// the session ended too, and when it comes back.
    #[test]
    fn output_is_told_by_home_where_another_home_wrote_some_of_it() {
        use crate::kill::test_support::{NOW, row};
        let at = |minute: u64| NOW + minute * 60_000;
        let agent = |id: &str, home: &str, parent, kind| Agent {
            home_id: home.into(),
            ..row(id, id, 30, parent, kind)
        };
        let lead = || agent("lead", "one", None, RowKind::Session);
        let others = [
            agent("own", "one", Some("lead"), RowKind::Subagent),
            agent("nested", "two", Some("lead"), RowKind::Session),
            agent("back", "one", Some("nested"), RowKind::Session),
        ];
        let part = |home: &str, tokens| (home.to_owned(), tokens, Some(NOW));
        let parts = |parts: &[HomeOutput]| -> Vec<_> {
            let part = |p: &HomeOutput| {
                let since = p.output_counted_since_ms;
                (p.home_id.clone(), p.output_last_hour, since)
            };
            parts.iter().map(part).collect()
        };
        let mut history = History::default();
        for (minute, session, nested) in [
            (0, true, true),
            (1, true, true),
            (2, true, false),
            (3, false, false),
            (4, true, false),
            (62, true, false),
        ] {
            let mut snapshot = Snapshot::empty();
            snapshot.captured_at_ms = at(minute);
            snapshot.agents.extend(session.then(lead));
            if nested {
                snapshot.agents.extend(others.clone());
            }
            let written = |(id, tokens): (&str, u64)| {
                let mut written = Written::default();
                if minute == 1 {
                    written.add(Some(at(1)), tokens);
                }
                (id.to_owned(), written)
            };
            let wrote = [("lead", 1), ("own", 20), ("nested", 300), ("back", 4_000)];
            let wrote = wrote.map(written).into_iter();
            let here = |id: &String| snapshot.agents.iter().any(|a| a.id == *id);
            let wrote = wrote.filter(|(id, _)| here(id)).collect();
            let (held, paused) = (Held::default(), Paused::default());
            history.record(&mut snapshot, &wrote, false, &held, &paused);
            let open = snapshot.agents.iter();
            let open = open.map(|a| (a.usage.output_last_hour, &a.usage.output_by_home));
            let ended = snapshot.ended_sessions.iter();
            let ended = ended.map(|e| (e.output_last_hour, &e.output_by_home));
            let told: Vec<_> = open.chain(ended).map(|(n, by)| (n, parts(by))).collect();
            let all = (Some(4_321), vec![part("one", 4_021), part("two", 300)]);
            let nothing = |tokens| (tokens, vec![]);
            let expected = match minute {
                0 => vec![nothing(None); 4],
                1 => vec![
                    all,
                    nothing(Some(20)),
                    (Some(4_300), vec![part("one", 4_000), part("two", 300)]),
                    nothing(Some(4_000)),
                ],
                62 => vec![nothing(Some(0))],
                _ => vec![all],
            };
            assert_eq!(told, expected, "{minute}");
        }
    }

    /// The latest are those that a pass read last, whenever it is known that
    /// they ended.
    #[test]
    fn the_latest_hundred_sessions_that_ended_are_told() {
        use crate::kill::test_support::{NOW, row};
        let first = || "0".to_owned();
        let mut history = History::default();
        for (pass, open, holds, ended) in [
            (0, 0..101, false, 0),
            (1, 1..101, true, 0),
            (2, 0..0, true, 100),
            (3, 0..0, false, 100),
        ] {
            let mut snapshot = Snapshot::empty();
            snapshot.captured_at_ms = NOW + pass * 1_000;
            let session = |id: u32| {
                let id = id.to_string();
                row(&id, &id, 30, None, RowKind::Session)
            };
            snapshot.agents = open.map(session).collect();
            let held = Held {
                rows: holds.then(first).into_iter().collect(),
                ..Held::default()
            };
            history.record(
                &mut snapshot,
                &HashMap::new(),
                false,
                &held,
                &Paused::default(),
            );
            let told = snapshot.ended_sessions.into_iter().map(|past| past.row_id);
            let told: HashSet<_> = told.collect();
            assert_eq!(
                (told.len(), told.contains("0")),
                (ended, false),
                "pass {pass}"
            );
        }
    }

    #[test]
    fn events_name_the_row_they_concern() {
        let mut history = History::default();
        let agents = crate::demo::snapshot().agents;
        history.observe(&agents[..1], 1, false, &Held::default(), &Paused::default());
        history.observe(
            &agents[1..2],
            2,
            false,
            &Held::default(),
            &Paused::default(),
        );
        let events = history.events();
        assert_eq!(events.len(), 2);
        let ids: HashSet<_> = events.iter().filter_map(|e| e.row_id.as_deref()).collect();
        assert_eq!(
            ids,
            HashSet::from([agents[0].id.as_str(), agents[1].id.as_str()])
        );
    }

    /// The T3 Code process of the T3 Code tests.
    const T3_HOST: ProcessKey = ProcessKey {
        pid: 10,
        started: 1,
    };

    /// A row that T3 Code hosts, `id` on the process `pid`.
    fn t3_row(id: &str, session: &str, pid: u32, kind: RowKind) -> Agent {
        Agent {
            surface: Some(crate::providers::t3_code::SURFACE.into()),
            ..crate::kill::test_support::row(id, session, pid, None, kind)
        }
    }

    /// A row begins to wait when it did not wait before or has a question that
    /// the provider dates later, and only once a pass has seen what there is.
    #[test]
    fn a_wait_begins_once_for_each_question() {
        use Activity::{Idle, Suspended, Unknown, Waiting, Working};
        let sessions = crate::demo::snapshot().agents;
        let mut history = History::default();
        let mut begun = 0;
        for (at_ms, rows, expected, why) in [
            (1, vec![(0, Waiting, None)], 0, "the first pass"),
            (2, vec![(0, Waiting, Some(1))], 0, "its date, read late"),
            (3, vec![(0, Suspended, None)], 0, "stopped"),
            (4, vec![(0, Unknown, None)], 0, "not known"),
            (5, vec![(0, Waiting, Some(1))], 0, "the same question"),
            (6, vec![(0, Waiting, None)], 0, "no date"),
            (7, vec![(0, Waiting, Some(99))], 0, "a date to come"),
            (8, vec![(0, Waiting, Some(1))], 0, "the same question again"),
            (
                9,
                vec![(0, Waiting, Some(8))],
                1,
                "another between two passes",
            ),
            (11, vec![(0, Suspended, None)], 0, "stopped again"),
            (
                13,
                vec![(0, Waiting, Some(12))],
                1,
                "another after the stop",
            ),
            (14, vec![(0, Working, None)], 0, "answered"),
            (15, vec![(0, Waiting, None), (1, Waiting, None)], 2, "two"),
            (16, vec![(1, Idle, None)], 0, "one ended, one answered"),
            (17, vec![(0, Waiting, None)], 1, "a new one that waits"),
        ] {
            let mut snapshot = Snapshot::empty();
            snapshot.captured_at_ms = at_ms;
            for (index, activity, since_ms) in rows {
                let mut agent = sessions[index].clone();
                (agent.activity, agent.activity_since_ms) = (activity, since_ms);
                snapshot.agents.push(agent);
            }
            history.record(
                &mut snapshot,
                &HashMap::new(),
                false,
                &Held::default(),
                &Paused::default(),
            );
            begun += expected;
            assert_eq!(snapshot.waits_begun, begun, "{at_ms}: {why}");
        }
        let mut rows = sessions[..1].to_vec();
        rows[0].activity = Activity::Waiting;
        let held = Held {
            rows: HashSet::from([rows[0].id.clone()]),
            ..Held::default()
        };
        history.observe(&[], 18, false, &held, &Paused::default());
        history.observe(&rows, 19, false, &Held::default(), &Paused::default());
        assert_eq!(history.waits_begun, begun, "one that a pass could not read");
    }

    /// What T3 Code's state says of the thread `lead-session` while its
    /// T3 Code process runs.
    fn lead_thread(waits: bool, resumes: bool) -> Paused {
        let thread = (Provider::Claude, String::from("lead-session"));
        let waiting = Waiting {
            thread: thread.clone(),
            host: T3_HOST,
            delegates: HashMap::from([((Provider::Claude, "delegate-session".into()), T3_HOST)]),
        };
        Paused {
            waiting: waits.then_some(waiting).into_iter().collect(),
            resuming: resumes.then_some(thread).into_iter().collect(),
            hosts: HashSet::from([T3_HOST]),
            fresh: true,
            ..Paused::default()
        }
    }

    fn lifecycle(history: &History) -> Vec<(EventKind, String, u64)> {
        let events = history.events().into_iter();
        events
            .map(|e| (e.kind, e.row_id.unwrap_or_default(), e.at_ms))
            .collect()
    }

    /// A T3 Code thread whose process T3 Code ends while it waits for its
    /// delegates neither ends nor starts again when its next turn starts
    /// another process; once it no longer waits without a row, it ends.
    #[test]
    fn a_waiting_t3_code_thread_neither_ends_nor_starts_again() {
        let lead = t3_row("lead", "lead-session", 30, RowKind::Session);
        let delegate = t3_row("delegate", "delegate-session", 20, RowKind::Session);
        let (waiting, resuming) = (lead_thread(true, false), lead_thread(false, true));
        let idle = lead_thread(false, false);
        let none = Held::default();
        let alone = std::slice::from_ref(&delegate);
        let mut history = History::default();
        history.observe(&[lead.clone(), delegate.clone()], 1, false, &none, &idle);
        history.observe(alone, 2, false, &none, &waiting);
        history.observe(alone, 3, false, &none, &waiting);
        history.observe(alone, 4, false, &none, &resuming);
        let resumed = t3_row("lead again", "lead-session", 31, RowKind::Session);
        history.observe(&[resumed.clone(), delegate.clone()], 5, false, &none, &idle);
        assert_eq!(lifecycle(&history), []);
        history.observe(alone, 6, false, &none, &idle);
        assert_eq!(lifecycle(&history), [(EventKind::Ended, resumed.id, 6)]);

        // A thread that stops waiting without a row of its own ends once
        // the handoff to its next turn is over.
        let mut history = History::default();
        history.observe(&[lead.clone(), delegate.clone()], 1, false, &none, &idle);
        history.observe(alone, 2, false, &none, &waiting);
        let over = 2 + GRACE.as_millis() as u64;
        history.observe(alone, over - 1, false, &none, &idle);
        assert_eq!(lifecycle(&history), []);
        history.observe(alone, over, false, &none, &idle);
        assert_eq!(lifecycle(&history), [(EventKind::Ended, lead.id, over)]);
    }

    /// The lead's conversation opened in a terminal is a row of its own: it
    /// gives the thread no hour and takes none from it.
    #[test]
    fn a_terminal_on_a_t3_code_thread_keeps_its_hour_to_itself() {
        use Activity::{Idle, Unknown, Working};
        let row = |id, pid, activity, since| Agent {
            activity,
            activity_since_ms: Some(since),
            started_at_ms: None,
            ..t3_row(id, "lead-session", pid, RowKind::Session)
        };
        let terminal = |since| Agent {
            surface: Some("cli".into()),
            ..row("terminal", 40, Idle, since)
        };
        let delegate = t3_row("delegate", "delegate-session", 20, RowKind::Session);
        let (waiting, idle) = (lead_thread(true, false), lead_thread(false, false));
        let none = Held::default();
        let hour = |history: &History, agent: Agent| {
            let mut rows = [agent];
            history.date(&mut rows);
            let [row] = rows;
            row.timeline
                .iter()
                .map(|s| (s.activity, s.since_ms))
                .collect::<Vec<_>>()
        };

        // It closes while the thread waits, with and without a lead before.
        for lead in [None, Some(row("lead", 30, Working, 500))] {
            let mut history = History::default();
            let first: Vec<_> = lead.clone().into_iter().collect();
            let with = |rows: &[Agent]| [rows, std::slice::from_ref(&delegate)].concat();
            history.observe(&with(&first), 1_000, false, &none, &idle);
            for at in [1_500, 41_500, 81_500] {
                history.observe(&with(&[terminal(1_000)]), at, false, &none, &waiting);
            }
            history.observe(&with(&[]), 88_000, false, &none, &waiting);
            assert_eq!(
                lifecycle(&history)[0],
                (EventKind::Ended, "terminal".into(), 88_000)
            );
            let back = row("lead again", 31, Working, 111_100);
            let opened = terminal(111_500);
            let both = with(&[back.clone(), opened.clone()]);
            history.observe(&both, 112_000, false, &none, &idle);
            let own = match lead {
                None => vec![(Working, 111_100)],
                Some(_) => vec![(Working, 500), (Unknown, 1_000), (Working, 111_100)],
            };
            assert_eq!(hour(&history, back), own);
            let own = [(Idle, 1_000), (Unknown, 81_500), (Idle, 111_500)];
            assert_eq!(hour(&history, opened), own);
        }
    }

    /// The time without a process is in no state that TTAM read.
    #[test]
    fn a_t3_code_thread_that_waited_for_its_delegates_keeps_its_hour() {
        use Activity::{Unknown, Working};
        let working = |id, pid, recorded| Agent {
            activity: Working,
            activity_since_ms: recorded,
            started_at_ms: None,
            ..t3_row(id, "lead-session", pid, RowKind::Session)
        };
        let old = Some(500);
        // The date its turn had before is no date of its return, whenever a
        // pass reads it; a later one is.
        for (id, dates, back) in [
            ("lead again", [None, None], 61_000),
            ("lead", [None, old], 61_000),
            ("lead again", [old, old], 61_000),
            ("lead", [old, old], 61_000),
            ("lead", [Some(55_000), Some(55_000)], 55_000),
        ] {
            let lead = working("lead", 30, old);
            let delegate = t3_row("delegate", "delegate-session", 20, RowKind::Session);
            let (waiting, idle) = (lead_thread(true, false), lead_thread(false, false));
            let none = Held::default();
            let alone = std::slice::from_ref(&delegate);
            let mut history = History::default();
            for at in [1_000, 31_000] {
                history.observe(&[lead.clone(), delegate.clone()], at, false, &none, &idle);
            }
            history.observe(alone, 41_000, false, &none, &waiting);
            history.observe(alone, 51_000, false, &none, &lead_thread(false, true));
            let mut rows = vec![];
            for (at, date) in [61_000, 81_000].into_iter().zip(dates) {
                rows = vec![working(id, 31, date), delegate.clone()];
                history.observe(&rows, at, false, &none, &idle);
            }
            history.date(&mut rows);
            let stretches = rows[0].timeline.iter().map(|s| (s.activity, s.since_ms));
            let hour = [(Working, 500), (Unknown, 31_000), (Working, back)];
            assert_eq!(stretches.collect::<Vec<_>>(), hour, "{id} {dates:?}");
        }
    }

    /// Nothing was written while it had no process, so the hour of the rows
    /// has no hole.
    #[test]
    fn a_t3_code_thread_that_comes_back_goes_on_with_what_it_wrote() {
        let mut records: HashMap<&str, Records> = HashMap::new();
        let mut history = History::default();
        for minute in 0..=70 {
            let at_ms = 60_000 * minute;
            let mut written = HashMap::new();
            let mut row = |id: &'static str, session, pid, output| {
                let mut row = t3_row(id, session, pid, RowKind::Session);
                let records = records.entry(id).or_default();
                let mut new = records.count(&mut row.usage, Some(output), at_ms).unwrap();
                if (id, minute) == ("lead again", 45) {
                    // What a reader counted before it first told is not the row's.
                    new.add(Some(at_ms), 500);
                }
                written.insert(id.to_owned(), new);
                row
            };
            let mut rows = vec![row("delegate", "delegate-session", 20, 7)];
            match minute {
                0..15 => rows.push(row("lead", "lead-session", 30, 100 * minute)),
                45.. => rows.push(row("lead again", "lead-session", 31, minute)),
                _ => {}
            }
            let thread = lead_thread((15..45).contains(&minute), false);
            history.observe(&rows, at_ms, false, &Held::default(), &thread);
            history.read_output(&written, at_ms);
            history.date(&mut rows);
            let lead = rows.iter().find(|row| row.id != "delegate");
            let lead = lead.map(|row| &row.usage);
            let usage = lead.map(|u| (u.output_last_hour, u.output_counted_since_ms));
            let wrote = match minute {
                1..15 => 100 * minute,
                0 | 15..45 => continue,
                45..=61 => 1_400 + minute - 45,
                // What it wrote in the first minutes leaves the hour.
                _ => 1_400 - 100 * (minute - 61) + minute - 45,
            };
            assert_eq!(usage, Some((Some(wrote), Some(0))), "{minute}");
        }
    }

    /// The parked conversation opened in a terminal is a row of its own that
    /// starts, and the thread's return to T3 Code still starts nothing. The
    /// answer that stands in for a failed read keeps a park but never renews
    /// it.
    #[test]
    fn only_a_t3_code_row_and_a_fresh_answer_carry_a_parked_thread() {
        let lead = t3_row("lead", "lead-session", 30, RowKind::Session);
        let delegate = t3_row("delegate", "delegate-session", 20, RowKind::Session);
        let back = t3_row("lead again", "lead-session", 31, RowKind::Session);
        let terminal = Agent {
            surface: Some("cli".into()),
            ..crate::kill::test_support::row("terminal", "lead-session", 40, None, RowKind::Session)
        };
        let (waiting, idle) = (lead_thread(true, false), lead_thread(false, false));
        let none = Held::default();
        let alone = std::slice::from_ref(&delegate);
        let mut history = History::default();
        history.observe(&[lead.clone(), delegate.clone()], 1, false, &none, &idle);
        history.observe(alone, 2, false, &none, &waiting);
        let opened = [terminal.clone(), delegate.clone()];
        history.observe(&opened, 3, false, &none, &waiting);
        let started = (EventKind::Started, terminal.id.clone(), 3);
        assert_eq!(lifecycle(&history), std::slice::from_ref(&started));
        history.observe(
            &[terminal.clone(), back, delegate.clone()],
            4,
            false,
            &none,
            &idle,
        );
        assert_eq!(lifecycle(&history), [started]);

        // A terminal session in the same conversation cannot take
        // the place of a T3 Code lead when it closes.
        let mut history = History::default();
        history.observe(&opened, 1, false, &none, &idle);
        history.observe(alone, 2, false, &none, &waiting);
        assert_eq!(lifecycle(&history), [(EventKind::Ended, terminal.id, 2)]);

        let stale = Paused {
            fresh: false,
            ..lead_thread(true, false)
        };
        let mut history = History::default();
        history.observe(&[lead.clone(), delegate.clone()], 1, false, &none, &idle);
        history.observe(alone, 2, false, &none, &waiting);
        let over = 2 + GRACE.as_millis() as u64;
        history.observe(alone, over - 1, false, &none, &stale);
        history.observe(alone, over, false, &none, &idle);
        assert_eq!(lifecycle(&history), [(EventKind::Ended, lead.id, over)]);
    }

    /// Between a lead's last delegate and its next turn a pass may show no
    /// row that T3 Code hosts: the parked lead stays while its T3 Code
    /// process runs, and ends when that process exits. A pass that cannot
    /// tell keeps it.
    #[test]
    fn a_parked_t3_code_thread_outlasts_a_handoff_while_its_t3_code_process_runs() {
        let lead = t3_row("lead", "lead-session", 30, RowKind::Session);
        let delegate = t3_row("delegate", "delegate-session", 20, RowKind::Session);
        let back = t3_row("lead again", "lead-session", 31, RowKind::Session);
        let idle = lead_thread(false, false);
        let none = Held::default();
        let parked = || {
            let mut history = History::default();
            history.observe(&[lead.clone(), delegate.clone()], 1, false, &none, &idle);
            let alone = std::slice::from_ref(&delegate);
            history.observe(alone, 2, false, &none, &lead_thread(true, false));
            history
        };
        let mut history = parked();
        history.observe(&[], 3, false, &none, &idle);
        history.observe(std::slice::from_ref(&back), 4, false, &none, &idle);
        let delegate_ended = (EventKind::Ended, delegate.id.clone(), 3);
        assert_eq!(lifecycle(&history), std::slice::from_ref(&delegate_ended));

        // T3 Code exits during the handoff.
        let mut history = parked();
        let exited = Paused {
            hosts: HashSet::new(),
            ..lead_thread(false, false)
        };
        history.observe(&[], 3, false, &none, &exited);
        let mut events = lifecycle(&history);
        events.sort_by(|a, b| a.1.cmp(&b.1));
        let mut expected = [delegate_ended, (EventKind::Ended, lead.id.clone(), 3)];
        expected.sort_by(|a, b| a.1.cmp(&b.1));
        assert_eq!(events, expected);

        // The lead's own home is also unreadable. It could have returned
        // elsewhere, even with no sign of the original host.
        let mut history = parked();
        let held = Held {
            homes: HashSet::from([delegate.home_id.clone()]),
            ..Held::default()
        };
        let unread = history.held_threads(&held);
        assert!(unread.contains(&(Provider::Claude, "delegate-session".into())));
        let unknown = Paused {
            unread,
            ..Paused::default()
        };
        let late = 3 * GRACE.as_millis() as u64;
        history.observe(&[], late, false, &held, &unknown);
        history.observe(&[back, delegate], late + 1, false, &none, &idle);
        assert_eq!(lifecycle(&history), []);
    }

    #[test]
    fn a_gap_in_another_thread_cannot_extend_a_finished_handoff() {
        let lead = t3_row("lead", "lead-session", 30, RowKind::Session);
        let delegate = t3_row("delegate", "delegate-session", 20, RowKind::Session);
        let other = t3_row("other", "other-session", 40, RowKind::Session);
        let all = [lead, delegate, other];
        let mut history = History::default();
        let none = Held::default();
        history.observe(&all, 1, false, &none, &lead_thread(false, false));
        history.observe(&all[1..], 2, false, &none, &lead_thread(true, false));
        let held = Held {
            processes: HashSet::from([all[2].owner]),
            read: HashSet::from([all[2].home_id.clone()]),
            ..Held::default()
        };
        let idle = Paused {
            unread: history.held_threads(&held),
            ..lead_thread(false, false)
        };
        let end = 2 + GRACE.as_millis() as u64;
        history.observe(&all[1..2], end - 1, false, &held, &idle);
        assert_eq!(lifecycle(&history), []);
        history.observe(&all[1..2], end, false, &held, &idle);
        assert_eq!(
            lifecycle(&history),
            [(EventKind::Ended, all[0].id.clone(), end)]
        );
    }

    /// The subagent and workflow rows of a waiting thread share its
    /// conversation but are not parked: they end and start as any row.
    #[test]
    fn the_children_of_a_waiting_t3_code_thread_keep_their_events() {
        let lead = t3_row("lead", "lead-session", 30, RowKind::Session);
        let child = t3_row("child", "lead-session", 30, RowKind::Subagent);
        let delegate = t3_row("delegate", "delegate-session", 20, RowKind::Session);
        let idle = lead_thread(false, false);
        let none = Held::default();
        let mut history = History::default();
        let all = [lead, child.clone(), delegate.clone()];
        history.observe(&all, 1, false, &none, &idle);
        let alone = std::slice::from_ref(&delegate);
        history.observe(alone, 2, false, &none, &lead_thread(true, false));
        assert_eq!(lifecycle(&history), [(EventKind::Ended, child.id, 2)]);
        let back = t3_row("lead again", "lead-session", 31, RowKind::Session);
        let member = t3_row("member", "lead-session", 31, RowKind::WorkflowAgent);
        let rows = [back, member.clone(), delegate];
        history.observe(&rows, 3, false, &none, &idle);
        assert_eq!(lifecycle(&history)[0], (EventKind::Started, member.id, 3));
        assert_eq!(lifecycle(&history).len(), 2);
    }

    /// One pass of the T3 Code part of a collection over `agents` and
    /// `processes`: the helpers it shows.
    fn t3_pass(
        t3_code: &mut T3Code,
        history: &mut History,
        home: &std::path::Path,
        agents: &[Agent],
        processes: &[ProcessInfo],
        held: &Held,
        at_ms: u64,
    ) -> Vec<String> {
        let paused = t3_code.paused(
            Some(home),
            agents,
            history.parks(),
            history.held_threads(held),
            processes,
            &mut Vec::new(),
        );
        let mut snapshot = Snapshot::empty();
        let owners = agents.iter().map(|a| a.owner).collect();
        hosts(
            &mut snapshot,
            processes,
            &[],
            &owners,
            &paused.waiting,
            &mut HashMap::new(),
            false,
        );
        history.observe(agents, at_ms, false, held, &paused);
        let helpers = snapshot.helpers.into_iter();
        helpers
            .map(|h| format!("{} · {}", h.label, h.detail.unwrap_or_default()))
            .collect()
    }

    /// One T3 Code process, with a Claude CLI process for each visible
    /// row and optionally another whose registration cannot be placed.
    struct Handoff {
        home: tempfile::TempDir,
        db: std::path::PathBuf,
        host: ProcessKey,
        unread_homes: HashSet<String>,
        state: T3Code,
        history: History,
    }

    impl Handoff {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let folder = home.path().join(".t3/userdata");
            std::fs::create_dir_all(&folder).unwrap();
            Self {
                db: crate::providers::t3_code::tests::database(&folder),
                home,
                host: T3_HOST,
                unread_homes: HashSet::new(),
                state: T3Code::default(),
                history: History::default(),
            }
        }

        fn update(&self, sql: &str) {
            crate::providers::database::fixture(&self.db)
                .execute_batch(sql)
                .unwrap();
        }

        fn pass(
            &mut self,
            visible: &[Agent],
            unread: Option<&Agent>,
            at_ms: u64,
        ) -> (Vec<String>, Vec<(EventKind, String, u64)>) {
            use crate::providers::t3_code::tests::process;
            let mut held = Held {
                homes: self.unread_homes.clone(),
                ..Held::default()
            };
            if let Some(row) = unread {
                held.processes.insert(row.owner);
                held.read.insert(row.home_id.clone());
            }
            let host = process(
                self.host.pid,
                self.host.started,
                None,
                "C:/Programs/T3 Code/T3 Code (Beta).exe",
            );
            let processes: Vec<_> = std::iter::once(host)
                .chain(visible.iter().chain(unread).map(|row| {
                    process(
                        row.owner.pid,
                        row.owner.started,
                        Some(self.host.pid),
                        "claude.exe",
                    )
                }))
                .collect();
            let mut helpers = t3_pass(
                &mut self.state,
                &mut self.history,
                self.home.path(),
                visible,
                &processes,
                &held,
                at_ms,
            );
            if unread.is_some() {
                // A CLI process with no row can appear as a separate helper.
                helpers.retain(|label| label.starts_with("T3 Code thread"));
            }
            (helpers, lifecycle(&self.history))
        }
    }

    /// The lead's next turn gives no lifecycle event, even when it stays
    /// queued past the usual handoff time. The delegate still ends.
    #[test]
    fn a_t3_code_thread_waits_as_a_helper_and_comes_back_without_events() {
        let mut handoff = Handoff::new();
        let both = [
            t3_row("lead", "lead-session", 30, RowKind::Session),
            t3_row("delegate", "claude-session", 20, RowKind::Session),
        ];
        let back = t3_row("lead again", "lead-session", 31, RowKind::Session);
        assert_eq!(handoff.pass(&both, None, 1), (vec![], vec![]));
        let waiting = vec!["T3 Code thread · waiting for 1 delegate".to_owned()];
        assert_eq!(handoff.pass(&both[1..], None, 2), (waiting, vec![]));
        handoff.update(
            "UPDATE orchestration_v2_projection_subagents SET status = 'completed'
               WHERE subagent_id = 's1';
             UPDATE orchestration_v2_projection_runs SET status = 'completed'
               WHERE run_id = 'r1';
             INSERT INTO orchestration_v2_projection_runs VALUES ('r9', 'lead', 'queued');",
        );
        let ended = vec![(EventKind::Ended, both[1].id.clone(), 3)];
        assert_eq!(handoff.pass(&[], None, 3), (vec![], ended.clone()));
        let late = 3 * GRACE.as_millis() as u64;
        assert_eq!(handoff.pass(&[], None, late), (vec![], ended.clone()));
        assert_eq!(handoff.pass(&[back], None, late + 1), (vec![], ended));
    }

    #[test]
    fn a_held_process_hides_its_own_thread_but_not_an_unrelated_handoff() {
        let mut handoff = Handoff::new();
        let all = [
            t3_row("lead", "lead-session", 30, RowKind::Session),
            t3_row("delegate", "claude-session", 20, RowKind::Session),
            t3_row("other", "other-session", 40, RowKind::Session),
        ];
        let quiet = (vec![], vec![]);
        assert_eq!(handoff.pass(&all, None, 1), quiet);
        // The lead might still have a row. Its delegate cannot make it a helper.
        assert_eq!(handoff.pass(&all[1..], Some(&all[0]), 2), quiet);
        // Now the lead is gone and only the unrelated process is uncertain.
        let waiting = vec!["T3 Code thread · waiting for 1 delegate".to_owned()];
        assert_eq!(
            handoff.pass(&all[1..2], Some(&all[2]), 3),
            (waiting, vec![])
        );
        // A lead turn can come and go without a visible lead row. It
        // does not finish the running delegate, even through a gap.
        let late = 3 + GRACE.as_millis() as u64;
        assert_eq!(handoff.pass(&all[2..], Some(&all[1]), late), quiet);
        handoff
            .update("INSERT INTO orchestration_v2_projection_runs VALUES ('r9', 'lead', 'queued')");
        assert_eq!(handoff.pass(&all[2..], Some(&all[1]), late + 1), quiet);
        handoff.update(
            "UPDATE orchestration_v2_projection_runs SET status='completed' WHERE run_id='r9'",
        );
        assert_eq!(handoff.pass(&all[2..], Some(&all[1]), late * 2), quiet);
        assert_eq!(handoff.pass(&all, None, late * 2 + 1), quiet);
    }

    #[test]
    fn a_replaced_delegate_needs_a_row_to_establish_another_wait() {
        let all = [
            t3_row("lead", "lead-session", 30, RowKind::Session),
            t3_row("first", "claude-session", 20, RowKind::Session),
            t3_row("next", "replacement", 40, RowKind::Session),
        ];
        let mut handoff = Handoff::new();
        let waiting = (
            vec!["T3 Code thread · waiting for 1 delegate".to_owned()],
            vec![],
        );
        assert_eq!(handoff.pass(&all, None, 1), (vec![], vec![]));
        assert_eq!(handoff.pass(&all[1..], None, 2), waiting);
        // The active session changes while the previous one is unreadable.
        handoff.update(
            "INSERT INTO orchestration_v2_projection_provider_threads
               SELECT 'next', replace(payload_json, 'claude-session', 'replacement')
                 FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id='p-claude';
             UPDATE orchestration_v2_projection_threads SET active_provider_thread_id='next'
               WHERE thread_id='claude'",
        );
        assert_eq!(handoff.pass(&all[2..], Some(&all[1]), 3), waiting);
        // Switching back cannot reuse evidence from the first wait.
        handoff.update(
            "UPDATE orchestration_v2_projection_threads SET active_provider_thread_id='p-claude'
               WHERE thread_id='claude'",
        );
        let end = 3 + GRACE.as_millis() as u64;
        let ended = (EventKind::Ended, all[0].id.clone(), end);
        assert_eq!(
            handoff.pass(&all[2..], Some(&all[1]), end),
            (vec![], vec![ended])
        );
    }

    #[test]
    fn a_broken_link_cannot_survive_a_gap_in_both_homes() {
        let both = [
            t3_row("lead", "lead-session", 30, RowKind::Session),
            Agent {
                home_id: "another".into(),
                ..t3_row("delegate", "claude-session", 20, RowKind::Session)
            },
        ];
        let end = 2 + GRACE.as_millis() as u64;
        for interrupted in [false, true] {
            let mut handoff = Handoff::new();
            assert_eq!(handoff.pass(&both, None, 1), (vec![], vec![]));
            assert_eq!(handoff.pass(&both[1..], None, 2).0.len(), 1);
            handoff.unread_homes = both.iter().map(|row| row.home_id.clone()).collect();
            if interrupted {
                handoff.update(
                    "UPDATE orchestration_v2_projection_threads SET archived_at='now' WHERE thread_id='claude'",
                );
            }
            assert_eq!(handoff.pass(&[], None, 9_002), (vec![], vec![]));
            handoff.update(
                "UPDATE orchestration_v2_projection_threads SET archived_at=NULL WHERE thread_id='claude'",
            );
            // Only the lead's home comes back. An uninterrupted link can
            // still cover the gap, a reopened one needs a visible delegate.
            handoff.unread_homes.remove(&both[0].home_id);
            let mut expected = Vec::new();
            if interrupted {
                expected.push((EventKind::Ended, both[0].id.clone(), end));
            }
            assert_eq!(handoff.pass(&[], None, end), (vec![], expected.clone()));
            handoff.unread_homes.clear();
            if interrupted {
                expected.insert(0, (EventKind::Started, both[0].id.clone(), end + 1));
            }
            assert_eq!(handoff.pass(&both, None, end + 1), (vec![], expected));
        }
    }

    fn handoff_rows() -> [Agent; 2] {
        [
            t3_row("lead", "lead-session", 30, RowKind::Session),
            Agent {
                home_id: "another".into(),
                ..t3_row("delegate", "claude-session", 20, RowKind::Session)
            },
        ]
    }

    #[test]
    fn a_cached_wait_cannot_move_to_another_host_after_a_partial_pass() {
        let both = handoff_rows();
        for restarted in [false, true] {
            let mut handoff = Handoff::new();
            handoff.pass(&both, None, 1_000);
            assert_eq!(handoff.pass(&both[1..], None, 2_000).0.len(), 1);
            // The thread database still confirms the link, but this pass
            // cannot see the delegate or verify a host for it.
            handoff.unread_homes.insert(both[1].home_id.clone());
            assert_eq!(handoff.pass(&[], None, 3_000), (vec![], vec![]));
            handoff.unread_homes.clear();
            handoff.update("PRAGMA journal_mode = DELETE");
            if restarted {
                handoff.host.started += 1;
            }
            let back = [
                t3_row("back", "lead-session", 31, RowKind::Session),
                Agent {
                    home_id: both[1].home_id.clone(),
                    ..t3_row("delegate", "claude-session", 21, RowKind::Session)
                },
            ];
            let (helpers, events) = handoff.pass(&back[1..], None, 4_000);
            assert_eq!(helpers.len(), usize::from(!restarted));
            let ended = (EventKind::Ended, both[0].id.clone(), 4_000);
            assert_eq!(events.contains(&ended), restarted);
            let (_, events) = handoff.pass(&back, None, 5_000);
            let started = (EventKind::Started, back[0].id.clone(), 5_000);
            assert_eq!(events.contains(&started), restarted);
        }
    }

    #[test]
    fn a_cached_wait_needs_the_new_host_verified_during_a_lead_gap() {
        let both = handoff_rows();
        let new = [Agent {
            home_id: both[1].home_id.clone(),
            ..t3_row("new", "claude-session", 21, RowKind::Session)
        }];
        for verified in [false, true] {
            let mut handoff = Handoff::new();
            handoff.pass(&both, None, 1_000);
            assert_eq!(handoff.pass(&both[1..], None, 2_000).0.len(), 1);
            // The thread link stays active on a fresh read. Only a
            // visible delegate can establish its new process.
            handoff.host.started += 1;
            handoff.unread_homes.insert(both[0].home_id.clone());
            let visible = if verified { &new[..] } else { &[] };
            assert!(handoff.pass(visible, None, 3_000).0.is_empty());
            handoff.unread_homes.clear();
            handoff.update("PRAGMA journal_mode = DELETE");
            let ended = (EventKind::Ended, both[0].id.clone(), 4_000);
            for at in [4_000, 5_000] {
                let (helpers, events) = handoff.pass(&new, None, at);
                assert_eq!(events.contains(&ended), !verified);
                assert_eq!(helpers.len(), usize::from(verified));
            }
            handoff.unread_homes.insert(new[0].home_id.clone());
            let (_, events) = handoff.pass(&[], None, 6_000);
            assert_eq!(
                events.iter().filter(|e| e.1 == both[0].id).count(),
                usize::from(!verified)
            );
        }
    }

    #[test]
    fn a_cached_wait_is_not_extended_by_a_delegate_with_no_verified_host() {
        use crate::providers::t3_code::tests::{expire_answer, process};
        let both = handoff_rows();
        let mut h = Handoff::new();
        h.pass(&both, None, 1_000);
        assert_eq!(h.pass(&both[1..], None, 2_000).0.len(), 1);
        // A visible row without a process link cannot confirm anything
        // about a wait while the lead's home is hidden.
        let host = process(
            T3_HOST.pid,
            T3_HOST.started,
            None,
            "C:/Programs/T3 Code/T3 Code (Beta).exe",
        );
        let owner = both[1].owner;
        let delegate = process(owner.pid, owner.started, None, "claude.exe");
        let mut held = Held::default();
        held.homes.insert(both[0].home_id.clone());
        t3_pass(
            &mut h.state,
            &mut h.history,
            h.home.path(),
            &both[1..],
            &[host, delegate],
            &held,
            29_000,
        );
        h.update("PRAGMA journal_mode = DELETE");
        expire_answer(&mut h.state);
        h.unread_homes.insert(both[1].home_id.clone());
        let deadline = 2_000 + GRACE.as_millis() as u64;
        let ended = (EventKind::Ended, both[0].id.clone(), deadline);
        assert_eq!(h.pass(&[], None, deadline), (vec![], vec![ended]));
    }

    #[test]
    fn a_cached_wait_starts_grace_at_the_last_read_even_when_first_parked_later() {
        let both = handoff_rows();
        let mut handoff = Handoff::new();
        handoff.pass(&both, None, 1_000);
        handoff.update("PRAGMA journal_mode = DELETE");
        assert_eq!(handoff.pass(&both[1..], None, 11_000).0.len(), 1);
        let deadline = 1_000 + GRACE.as_millis() as u64;
        handoff.unread_homes.insert(both[1].home_id.clone());
        assert_eq!(handoff.pass(&[], None, deadline - 1), (vec![], vec![]));
        crate::providers::t3_code::tests::expire_answer(&mut handoff.state);
        let ended = (EventKind::Ended, both[0].id.clone(), deadline);
        assert_eq!(handoff.pass(&[], None, deadline), (vec![], vec![ended]));
    }

    #[test]
    fn a_confirmed_link_renews_grace_even_while_both_homes_are_unreadable() {
        let both = handoff_rows();
        let grace = GRACE.as_millis() as u64;
        let mut handoff = Handoff::new();
        let quiet = (vec![], vec![]);
        assert_eq!(handoff.pass(&both, None, 1), quiet);
        assert_eq!(handoff.pass(&both[1..], None, 2).0.len(), 1);
        handoff.unread_homes = both.iter().map(|row| row.home_id.clone()).collect();
        for at in [grace, 2 * grace] {
            assert_eq!(handoff.pass(&[], None, at), quiet);
        }
        // The lead's home comes back just as T3 Code stops answering.
        // A cached answer cannot push the last confirmation forward.
        handoff.unread_homes.remove(&both[0].home_id);
        handoff.update("PRAGMA journal_mode = DELETE");
        assert_eq!(handoff.pass(&[], None, 2 * grace + 500), quiet);
        crate::providers::t3_code::tests::expire_answer(&mut handoff.state);
        assert_eq!(handoff.pass(&[], None, 3 * grace - 1), quiet);
        let ended = (EventKind::Ended, both[0].id.clone(), 3 * grace);
        assert_eq!(handoff.pass(&[], None, 3 * grace), (vec![], vec![ended]));
    }

    #[test]
    fn an_unreadable_delegate_cannot_extend_a_handoff_without_a_t3_code_answer() {
        let both = [
            t3_row("lead", "lead-session", 30, RowKind::Session),
            t3_row("delegate", "claude-session", 20, RowKind::Session),
        ];
        let grace = GRACE.as_millis() as u64;
        for missing in [true, false] {
            let mut handoff = Handoff::new();
            let quiet = (vec![], vec![]);
            assert_eq!(handoff.pass(&both, None, 1), quiet);
            assert_eq!(handoff.pass(&both[1..], None, 2).0.len(), 1);
            if missing {
                std::fs::remove_file(&handoff.db).unwrap();
            } else {
                handoff.update("PRAGMA journal_mode = DELETE");
            }
            let gap = Some(&both[1]);
            assert_eq!(handoff.pass(&[], gap, grace + 1), quiet);
            if !missing {
                crate::providers::t3_code::tests::expire_answer(&mut handoff.state);
            }
            let ended = (EventKind::Ended, both[0].id.clone(), grace + 2);
            assert_eq!(
                handoff.pass(&[], gap, grace + 2),
                (vec![], vec![ended.clone()])
            );
            assert_eq!(
                handoff.pass(&[], gap, grace * 3),
                (vec![], vec![ended.clone()])
            );
            let back = (EventKind::Started, both[0].id.clone(), grace * 3 + 1);
            assert_eq!(
                handoff.pass(&both, None, grace * 3 + 1),
                (vec![], vec![back, ended])
            );
        }
    }

    #[test]
    fn a_finished_handoff_ends_even_while_the_delegate_is_unreadable() {
        let both = [
            t3_row("lead", "lead-session", 30, RowKind::Session),
            t3_row("delegate", "claude-session", 20, RowKind::Session),
        ];
        for finish in [
            "UPDATE orchestration_v2_projection_runs SET status='completed' WHERE run_id='r1'",
            "UPDATE orchestration_v2_projection_subagents SET status='completed' WHERE subagent_id='s1'",
            "UPDATE orchestration_v2_projection_threads SET archived_at='now' WHERE thread_id='lead'",
        ] {
            let mut handoff = Handoff::new();
            assert_eq!(handoff.pass(&both, None, 1), (vec![], vec![]));
            let waiting = vec!["T3 Code thread · waiting for 1 delegate".to_owned()];
            assert_eq!(handoff.pass(&both[1..], None, 2), (waiting, vec![]));
            // The last fresh read with the link still active starts the
            // grace period, even when the delegate's row is missing.
            let grace = GRACE.as_millis() as u64;
            let gap = Some(&both[1]);
            assert_eq!(handoff.pass(&[], gap, grace), (vec![], vec![]));
            handoff.update(finish);
            assert_eq!(handoff.pass(&[], gap, 2 * grace - 1), (vec![], vec![]));
            let ended = (EventKind::Ended, both[0].id.clone(), 2 * grace);
            assert_eq!(
                handoff.pass(&[], gap, 2 * grace),
                (vec![], vec![ended]),
                "{finish}"
            );
        }
    }

    /// The threads a T3 Code process hosts are one helper of it, with its
    /// CPU and memory once, and it owns no row.
    #[test]
    fn waiting_threads_are_one_helper_of_their_t3_code_process() {
        let host = ProcessInfo {
            key: ProcessKey {
                pid: 10,
                started: 1,
            },
            parent_pid: None,
            launcher: None,
            executable: "C:/Programs/T3 Code/T3 Code (Beta).exe".into(),
            args: Vec::new(),
            cwd: None,
            started_at_ms: 0,
            start_uncertainty_ms: 0,
            cpu_percent: Some(4.0),
            rss_bytes: 300 << 20,
            suspended: false,
            provider_home: None,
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

    #[test]
    fn missing_evidence_is_not_a_confirmed_exit() {
        let mut history = History::default();
        history.observe(
            &crate::demo::snapshot().agents,
            1,
            false,
            &Held::default(),
            &Paused::default(),
        );
        history.observe(&[], 2, false, &Held::default(), &Paused::default());
        assert!(
            history
                .events()
                .iter()
                .all(|e| e.message.starts_with("No longer observed:"))
        );
    }
}
