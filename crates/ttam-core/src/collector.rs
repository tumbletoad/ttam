use crate::branch::Branches;
use crate::live_usage::{Admission, Starts, Working};
use crate::pace::Paces;
use crate::providers::t3_code::T3Code;
use crate::watch::Subject;
use crate::{
    homes::{Looks, PassHomes},
    model::*,
    platform::{Platform, owner_process, provider_for_process},
    providers::Sessions,
    settings::Settings,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Maximum number of recent events in the live terminal.
pub const TERMINAL_EVENTS: usize = 200;

mod history;
mod hosts;
#[cfg(test)]
mod tests;

use history::Held;
pub(crate) use history::History;
pub use hosts::USAGE_QUERY_LABEL;
pub(crate) use hosts::{hosts, rejected};
use hosts::{usage_query_verdict, waiting_verdict};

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
    /// what a provider read is incomplete ([`ProviderResult::incomplete`]).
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
        scan: ProcessSnapshot,
        began: Instant,
        usage: impl Into<UsagePass>,
    ) -> Snapshot {
        let gap = self
            .finished
            .is_some_and(|finished| began.saturating_duration_since(finished) > self.gap);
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
        snapshot.diagnostics.extend(scan.diagnostics);
        let (mut processes, usage_queries) = (scan.processes, scan.usage_queries);
        let mut looks = Looks::default();
        let homes = self.list_homes(&processes, &scan.missed, &mut looks, &mut snapshot);
        let pass = PerProvider::from_fn(|provider| PassHomes::of(&homes[provider], &mut looks));
        let read = self.read_sessions(&pass, &mut processes, &scan.missed, &mut snapshot);
        let Some(Read {
            held,
            written,
            incomplete,
        }) = read
        else {
            return snapshot;
        };
        self.history.settle(&mut snapshot, &mut self.verdicts);
        self.decide_on_the_rest(&snapshot, &processes, &homes, &pass, &mut looks);
        self.verdicts
            .extend(usage_queries.iter().filter_map(usage_query_verdict));
        let owners = verify_owners(&mut snapshot, &mut self.verdicts);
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
        self.sign_ins.begin_pass();
        let (passive, mut diagnostics) =
            self.account_usage
                .collect(&mut self.sign_ins, &homes, &mut looks, Moment::now());
        snapshot.diagnostics.append(&mut diagnostics);
        settle_order(&mut snapshot);
        self.branches.set(&mut snapshot.agents, crate::branch::WAIT);
        let working = working(&snapshot.agents);
        let readings = self.poll_usage(passive, usage.into(), &mut looks, &working);
        let captured = now_ms();
        show_usage(&mut snapshot, &readings, &mut self.paces, captured);
        self.sign_ins
            .same_accounts(&homes, &mut looks, &mut snapshot.account_usage);
        snapshot.captured_at_ms = captured;
        self.history
            .record(&mut snapshot, &written, gap, held, &paused);
        self.history.attribute(
            &mut snapshot.account_usage,
            &snapshot.agents,
            captured,
            |provider, home_id| {
                let mut homes = homes[provider].iter();
                let home = homes.find(|home| home.id(provider) == home_id)?;
                self.sign_ins.signed_in_since(provider, home)
            },
        );
        if let Some(lineage) = scan.lineage.as_deref()
            && crate::platform::ending_supported()
        {
            crate::kill::list_actions(&mut snapshot, lineage);
        }
        snapshot.collection_ms = began.elapsed().as_millis() as u64;
        self.settling = settles(self.generation, gap, incomplete);
        self.finished = Some(Instant::now());
        snapshot
    }
    /// Bring the listed homes up to date: forget the ones that are gone, and
    /// add the ones of running processes. The homes this pass reads.
    fn list_homes(
        &mut self,
        processes: &[ProcessInfo],
        missed: &Missed,
        looks: &mut Looks,
        snapshot: &mut Snapshot,
    ) -> PerProvider<Vec<Home>> {
        let mut gone = Vec::new();
        for (provider, homes) in self.settings.homes.iter_mut() {
            crate::homes::settle(homes, &mut self.pending[provider], looks);
            let in_use = crate::homes::in_use(provider, processes, missed);
            let pruned = crate::homes::prune(homes, in_use.as_ref(), looks);
            gone.extend(pruned.into_iter().map(|home| (provider, home)));
        }
        for (provider, home) in &gone {
            self.forget(*provider, home);
        }
        let adopted = crate::homes::adopt(
            &mut self.settings.homes,
            processes,
            self.sign_ins.user_home(),
            &self.temp_roots,
            looks,
        );
        snapshot.diagnostics.extend(adopted.diagnostics);
        let homes = self.settings.homes.clone();
        if let Some(service) = &mut self.live_usage {
            for (provider, homes) in homes.iter() {
                service.set_homes(provider, homes);
            }
        }
        snapshot.homes = home_infos(&homes, looks);
        for (provider, homes) in homes.iter() {
            snapshot
                .diagnostics
                .extend(crate::homes::absent(provider, homes, looks));
        }
        homes
    }
    /// Read every provider's sessions, or nothing more once the collector is
    /// to end.
    fn read_sessions(
        &mut self,
        pass: &PerProvider<PassHomes>,
        processes: &mut [ProcessInfo],
        missed: &Missed,
        snapshot: &mut Snapshot,
    ) -> Option<Read> {
        let mut read = Read {
            held: Held::homes(pass),
            written: HashMap::new(),
            incomplete: false,
        };
        self.verdicts.clear();
        for (provider, sessions) in self.sessions.iter_mut() {
            for (home_id, mut result) in
                sessions.collect(&pass[provider], processes, missed, &self.stop)
            {
                if result.incomplete {
                    read.held.homes.insert(home_id.clone());
                }
                read.held.rows.extend(result.unread_rows.drain());
                read.written.extend(result.output_written.drain());
                read.incomplete |= absorb(snapshot, &mut self.verdicts, home_id, result);
            }
            read.held.processes.extend(sessions.withheld());
            if self.stop.load(Ordering::Relaxed) {
                return None;
            }
        }
        Some(read)
    }
    /// Decide on each process that is no session's.
    fn decide_on_the_rest(
        &mut self,
        snapshot: &Snapshot,
        processes: &[ProcessInfo],
        homes: &PerProvider<Vec<Home>>,
        pass: &PerProvider<PassHomes>,
        looks: &mut Looks,
    ) {
        // A session's own provider already decided on its process.
        let decided: HashSet<_> = snapshot
            .agents
            .iter()
            .chain(&snapshot.promptless)
            .map(|a| a.owner)
            .collect();
        for process in processes {
            let verdict = match provider_for_process(process) {
                Some(_) if decided.contains(&process.key) => None,
                Some(provider) => self.sessions[provider].unowned(
                    process,
                    &homes[provider],
                    &pass[provider].read,
                    looks,
                ),
                None => rejected(process),
            };
            self.verdicts.extend(verdict);
        }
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

/// What a pass read of the sessions beside their rows.
struct Read {
    held: Held,
    /// The output of each row, by row ID.
    written: HashMap<String, crate::output::Written>,
    /// Whether what a provider read is incomplete ([`ProviderResult::incomplete`]).
    incomplete: bool,
}

/// Leave out the rows whose process exited while the pass read them, and the
/// links to them. The processes that still run.
fn verify_owners(snapshot: &mut Snapshot, verdicts: &mut [Verdict]) -> HashSet<ProcessKey> {
    let observed: HashSet<_> = snapshot.agents.iter().map(|a| a.owner).collect();
    let mut owners = HashSet::new();
    crate::watch::reading(Subject::Processes, || {
        for owner in observed {
            crate::watch::progress();
            let note = match crate::platform::verify_process(owner) {
                Ok(true) => {
                    owners.insert(owner);
                    continue;
                }
                Ok(false) => Diagnostic::info(
                    "TTAM",
                    "A hosting process exited or changed identity during collection.",
                ),
                Err(_) => Diagnostic::warning(
                    "TTAM",
                    "A hosting process could not be reverified after reading metadata; its rows \
                     were omitted.",
                ),
            };
            snapshot.diagnostics.push(note);
        }
    });
    snapshot.agents.retain(|a| owners.contains(&a.owner));
    unique_rows(&mut snapshot.agents, &mut snapshot.diagnostics);
    for verdict in verdicts {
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
    owners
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
        collector.history.terminal = true;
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
            "TTAM",
            "Additional coverage diagnostics were omitted.",
        ));
    }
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
            "TTAM",
            "Rows with a duplicate row ID were omitted.",
        ));
    }
}
