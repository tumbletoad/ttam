//! Explicitly enabled, private, short-lived account queries. No agent server
//! is contacted and no model turn is created. Codex is asked through its own
//! executable, which TTAM hands no token. Claude is asked through its usage
//! service with the home's saved sign-in ([`crate::claude_usage`]) where TTAM
//! may read it and the service can be reached, else through its own
//! executable. Antigravity, the Cursor CLI and the Grok CLI have no
//! executable route without the risk of a model turn, so TTAM asks their
//! usage endpoints itself with the home's saved sign-in
//! ([`crate::token_usage`]).
//!
//! Codex: a private `codex app-server` receives only initialize, initialized,
//! account/read (refreshToken:false) and account/rateLimits/read. Codex can
//! perform its usual home/cache/startup and managed authentication refresh
//! writes. See <https://developers.openai.com/codex/app-server>.
//!
//! Claude: a private `claude --print` in stream-json mode receives only the
//! `initialize` and `get_usage` control requests, never a user message, so no
//! prompt reaches a model. Hooks, MCP servers, tools, settings files and
//! session persistence are disabled. Claude Code fetches the usage itself, can
//! refresh its managed authentication, and rewrites its own usage cache in
//! `.claude.json` on exit. It may answer from that cache: readings under a
//! minute old are reused, and an older one can be served when its fetch fails.
//! Where the service is asked, the same query is started only to renew an
//! expired sign-in, and its answer is not used.
//!
//! Antigravity: on Windows `agy models` is started only to renew the default
//! home's expired sign-in in the Credential Manager, at most once an hour.

use crate::account_usage::HOMES_MAX;
use crate::antigravity_usage::QuotaReader;
use crate::claude_usage::{ClaudeReader, Refused};
use crate::cursor_usage::UsageReader;
use crate::grok_usage::BillingReader;
use crate::homes::{Looks, Presence};
use crate::model::{
    AccountReading, AccountUsage, Home, Moment, PerProvider, Provider, Unusable, now_ms,
};
use crate::settings::LiveQuery;
use crate::sign_in::{Account, AccountId, SignIns};
use crate::token_usage::{Failure, NotAsked, Query, Unread, Words};
use crate::watch::{Subject, reading};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

mod attempt;
mod child;
mod exchange;
mod process;
mod program;
mod route;
mod slot;
mod state;
#[cfg(test)]
pub(crate) mod tests;

use attempt::{
    Answer, Attempt, ClaudeAttempt, Done, TO_CHILD, claude_child, empty, endpoint_attempt, jitter,
    resets_answer, usage_reading, web_attempt,
};
#[cfg(test)]
use child::Ready;
use child::{CLAUDE_EXIT_GRACE, Run, Unstarted, credentials, launcher_query, renew};
pub(crate) use exchange::CODEX_LIVE_SOURCE;
#[cfg(test)]
use exchange::scripted;
pub use process::exit;
use program::{Agy, Executable, Launcher, Renewal, find_on_path, offline, resolve_launcher};
use route::{Route, Turn, UNREACHABLE_TO_CHILD, passive_fresh_until};
use slot::{CADENCE_MS, Slot, Task, Work};
use state::{Fact, Fault, Seen};

/// How long a home stays active after the last poll told a session works
/// in it.
const ACTIVE_FOR: Duration = Duration::from_secs(2 * 60);
const TIMEOUT: Duration = Duration::from_secs(20);
/// What a start of Claude Code that renews the sign-in gets: Claude Code 2.1.330
/// asks its usage, which renews the token, within 5 s.
const RENEWAL_TIMEOUT: Duration = Duration::from_secs(10);
/// The least time between two starts of Antigravity to renew one home's
/// sign-in, whether the first renewed it or not.
const AGY_RENEWAL_EVERY: Duration = Duration::from_secs(60 * 60);
/// The least time a Claude Code query of a one-shot run is started with.
const CHILD_MIN: Duration = Duration::from_secs(10);
/// What a one-shot run keeps for cleanup after its last query.
const CLEANUP: Duration = Duration::from_secs(3);
// A keychain read that runs out its time leaves a one-shot pass the time to
// start Claude Code after it, when that may still run.
const _: () = assert!(
    crate::keychain::TIME_LIMIT.as_secs()
        + CHILD_MIN.as_secs()
        + CLAUDE_EXIT_GRACE.as_secs()
        + CLEANUP.as_secs()
        <= ONE_SHOT_WAIT.as_secs()
);
/// Why an answer of Claude Code is not taken.
const CHANGED: &str = "The saved Claude sign-in changed while Claude Code answered, so whose usage it read is not known; asked again.";
/// How long a one-shot mode waits for its live account queries: a query's
/// deadline, Claude Code's exit grace, and cleanup.
pub const ONE_SHOT_WAIT: Duration =
    Duration::from_secs(TIMEOUT.as_secs() + CLAUDE_EXIT_GRACE.as_secs() + CLEANUP.as_secs());

/// How a provider's homes are asked for their plan usage.
#[derive(Clone)]
enum Source {
    /// The provider's own executable, in a private short-lived process.
    Child(Launcher),
    /// The provider's usage endpoint, asked by TTAM itself with
    /// the home's saved sign-in.
    Reader(Reader),
    /// The output lines a provider's executable would write, read by the
    /// same exchange as a real query's, at the time `at` gives. No process
    /// is started.
    #[cfg(test)]
    Script {
        child: Executable,
        lines: Lines,
        at: fn() -> u64,
    },
}

/// The output lines a provider's executable writes to a usage query of a
/// home.
#[cfg(test)]
pub(crate) type Lines = Arc<dyn Fn(Provider, &Home) -> Vec<String> + Send + Sync>;

/// A provider whose usage endpoint TTAM asks itself.
#[derive(Clone)]
enum Reader {
    Antigravity(Arc<QuotaReader>),
    Cursor(Arc<UsageReader>),
    Grok(Arc<BillingReader>),
}

impl Reader {
    /// The reader of `provider`, when TTAM asks its usage endpoint itself,
    /// else the executable that answers. Which route a home's query takes
    /// is [`route::next`]'s.
    fn of(provider: Provider) -> Result<Self, Executable> {
        Ok(match provider {
            Provider::Claude => return Err(Executable::Claude),
            Provider::Codex => return Err(Executable::Codex),
            Provider::Antigravity => Self::Antigravity(Arc::new(QuotaReader::new())),
            Provider::Cursor => Self::Cursor(Arc::new(UsageReader::new())),
            Provider::Grok => Self::Grok(Arc::new(BillingReader::new())),
        })
    }

    /// [`Self::of`], with the reader asking through the transport
    /// `endpoint` gives, on the wall clock `clock`.
    #[cfg(test)]
    fn through(
        provider: Provider,
        endpoint: impl FnOnce() -> Box<dyn crate::http::Transport>,
        clock: fn() -> u64,
    ) -> Result<Self, Executable> {
        Ok(match Self::of(provider)? {
            Self::Antigravity(_) => Self::Antigravity(Arc::new(
                QuotaReader::with_transport(endpoint()).on_clock(clock),
            )),
            Self::Cursor(_) => Self::Cursor(Arc::new(
                UsageReader::with_transport(endpoint()).on_clock(clock),
            )),
            Self::Grok(_) => Self::Grok(Arc::new(
                BillingReader::with_transport(endpoint()).on_clock(clock),
            )),
        })
    }

    fn words(&self) -> &'static Words {
        match self {
            Self::Antigravity(_) => &crate::antigravity_usage::WORDS,
            Self::Cursor(_) => &crate::cursor_usage::WORDS,
            Self::Grok(_) => &crate::grok_usage::WORDS,
        }
    }

    /// The query of `home` that a worker runs, when the latest check saw
    /// `expected` signed in. The place of the sign-in is taken now, from
    /// the same [`SignIns`] that checks it.
    fn ask(
        &self,
        sign_ins: &mut SignIns,
        home: &Home,
        expected: Account,
    ) -> Box<dyn Fn(crate::http::Cancel<'_>) -> Query + Send> {
        match self {
            Self::Antigravity(reader) => {
                let reader = Arc::clone(reader);
                let place = sign_ins.antigravity_place(home);
                Box::new(move |cancel: crate::http::Cancel<'_>| {
                    reader.read(&place, expected, cancel).0
                })
            }
            Self::Cursor(reader) => {
                let reader = Arc::clone(reader);
                match sign_ins.cursor_place() {
                    Some(place) => Box::new(move |cancel: crate::http::Cancel<'_>| {
                        reader.read(&place, expected, cancel)
                    }),
                    None => Box::new(|_: crate::http::Cancel<'_>| {
                        Query::Unreadable(Failure::NotReadHere(Unread::Elsewhere))
                    }),
                }
            }
            Self::Grok(reader) => {
                let reader = Arc::clone(reader);
                match sign_ins.grok_place(home) {
                    Some(place) => Box::new(move |cancel: crate::http::Cancel<'_>| {
                        reader.read(&place, expected, cancel)
                    }),
                    None => Box::new(|_: crate::http::Cancel<'_>| {
                        Query::Unreadable(Failure::NotReadHere(Unread::Elsewhere))
                    }),
                }
            }
        }
    }
}

/// The homes in which a session works, by provider and home ID: what each
/// poll is told, so that it asks them more often.
pub type Working = std::collections::HashSet<(Provider, String)>;

/// Which queries a poll may start. A home `u` asked for is started in any
/// poll, once it is admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Starts {
    /// None: a query already running still delivers its result.
    Nothing,
    /// Those whose wait since their last attempt is over.
    Due,
    /// Every home without a running query, as `u` asks for.
    All,
}

/// Which facts of a slot wait to be asked.
#[derive(Clone, Copy, Debug)]
struct Waits {
    usage: bool,
    resets: bool,
}

/// What an admitted slot's query asks.
#[derive(Clone, Copy, Debug)]
enum Ask {
    /// The usage, by `route`, and a routed home's resets with it where
    /// Claude's usage service answers.
    Usage(Route),
    /// A routed home's resets alone.
    Resets,
}

/// How many of the queries that wait a poll starts. The entry point
/// chooses: a queue moves only as fast as the polls come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// For a view that polls every few seconds: a query that starts a
    /// process waits until no other runs, and two homes signed in to one
    /// account are not asked in one poll.
    Queued,
    /// Every query the poll may start starts in it: for a pass that waits
    /// for its answers, and for a machine interface whose next pass may
    /// come only a minute later, or never.
    AtOnce,
}

/// Construct this only when live usage was explicitly enabled. Construction
/// resolves a binary but does not start a process. Poll never waits on a query.
pub struct LiveUsageService {
    slots: Vec<Slot>,
    /// The cancelled queries of homes no longer listed, until they have
    /// ended: a process among them still counts as running.
    ending: Vec<Task>,
    /// How each provider's homes are asked, or why they cannot be. `None`:
    /// the provider is switched off, and none of its homes gets a slot.
    sources: PerProvider<Option<Result<Source, String>>>,
    /// Whether each provider's program may be started: `programs`.
    programs: PerProvider<bool>,
    /// What asks Claude's usage service with a Claude home's saved sign-in:
    /// its usage and resets in web mode, its resets alone in child mode.
    /// `None`: no Claude sign-in is read, every Claude home is read through
    /// Claude Code, and none has its resets read.
    claude: Option<Arc<ClaudeReader>>,
    /// What renews the expired sign-in of Antigravity's default home, saved
    /// in the Windows Credential Manager. `None`: not found, or Antigravity
    /// is not asked.
    agy: Option<Agy>,
    /// The homes past [`HOMES_MAX`] of each provider that is asked. Each
    /// keeps an entry that says why it is not read, also when no passive
    /// reader gives it one.
    capped: PerProvider<Vec<Home>>,
    timeout: Duration,
    /// The share added at random to a refusal's wait: [`jitter`], fixed in
    /// tests.
    jitter: fn() -> f64,
    /// The wall clock a provider's saved answer is dated by.
    clock: fn() -> u64,
    /// While a one-shot pass waits for its queries ([`Self::finish`]): by
    /// when they must have ended.
    one_shot: Option<Instant>,
    stopped: bool,
    /// Set by whoever stops the pass that polls: no query starts after it,
    /// and the running ones end.
    pub(crate) stop: Arc<AtomicBool>,
}

impl LiveUsageService {
    /// `user_home` locates a native installer's directory.
    pub fn new(
        user_home: Option<PathBuf>,
        homes: PerProvider<Vec<Home>>,
        queries: &PerProvider<LiveQuery>,
    ) -> Self {
        let sources = PerProvider::from_fn(|provider| {
            let query = &queries[provider];
            query
                .asks(provider)
                .then(|| source(provider, query.binary.as_deref(), user_home.as_deref()))
        });
        let claude = &queries[Provider::Claude];
        let reader = (claude.enabled && claude.requests).then(|| Arc::new(ClaudeReader::new()));
        let mut slots = Vec::new();
        let mut capped = PerProvider::<Vec<Home>>::default();
        for (provider, homes) in homes {
            if sources[provider].is_none() {
                continue;
            }
            let mut paths = std::collections::HashSet::new();
            capped[provider] = homes.iter().skip(HOMES_MAX).cloned().collect();
            for home in homes.into_iter().take(HOMES_MAX) {
                if paths.insert(home.path.clone()) {
                    let routed = provider == Provider::Claude && reader.is_some();
                    let program = queries[provider].programs;
                    slots.push(Slot::new(provider, home, routed, program));
                }
            }
        }
        // Only a sign-in read from the Windows Credential Manager is renewed,
        // and no test starts the real program.
        let antigravity = &queries[Provider::Antigravity];
        let agy = (antigravity.asks(Provider::Antigravity)
            && antigravity.programs
            && cfg!(windows)
            && !cfg!(test))
        .then(|| find_on_path(None, std::ffi::OsStr::new("agy")))
        .flatten()
        .map(|program| Agy {
            program,
            #[cfg(test)]
            args: Vec::new(),
            #[cfg(test)]
            inherit: Vec::new(),
            #[cfg(test)]
            started: Arc::default(),
        });
        Self {
            slots,
            ending: Vec::new(),
            sources,
            programs: PerProvider::from_fn(|provider| queries[provider].programs),
            claude: reader,
            agy,
            capped,
            timeout: TIMEOUT,
            jitter,
            clock: now_ms,
            one_shot: None,
            stopped: false,
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Whether any provider is queried at all.
    pub fn queries(&self) -> bool {
        self.sources.values().any(Option::is_some)
    }

    /// Whether `provider`'s homes are queried.
    pub fn asks(&self, provider: Provider) -> bool {
        self.sources[provider].is_some()
    }

    /// Query exactly `homes` of a provider from now on, within the same bound
    /// per provider: a new home's first query starts at a later poll, and a
    /// home no longer listed loses its slot, its running query cancelled
    /// without waiting for it to end. A home is known by its ID, so one
    /// listed under another label keeps what its slot holds.
    pub fn set_homes(&mut self, provider: Provider, homes: &[Home]) {
        if self.sources[provider].is_none() {
            return;
        }
        let wanted: Vec<(String, &Home)> = homes
            .iter()
            .take(HOMES_MAX)
            .map(|home| (home.id(provider), home))
            .collect();
        self.capped[provider] = homes.iter().skip(HOMES_MAX).cloned().collect();
        let (kept, gone): (Vec<Slot>, Vec<Slot>) = std::mem::take(&mut self.slots)
            .into_iter()
            .partition(|slot| {
                slot.provider != provider
                    || wanted.iter().any(|(id, _)| *id == slot.home.id(provider))
            });
        self.slots = kept;
        for task in gone.into_iter().filter_map(|slot| slot.task) {
            task.cancel.store(true, Ordering::Relaxed);
            self.ending.push(task);
        }
        let routed = provider == Provider::Claude && self.claude.is_some();
        let program = self.programs[provider];
        for (id, home) in wanted {
            let listed = self
                .slots
                .iter_mut()
                .find(|slot| slot.provider == provider && slot.home.id(provider) == id);
            match listed {
                Some(slot) => slot.home = home.clone(),
                None => self
                    .slots
                    .push(Slot::new(provider, home.clone(), routed, program)),
            }
        }
    }

    /// `passive` merged with every home's live state: of the passive reading
    /// and the latest live answer, the newer one for the sign-in `sign_ins`
    /// sees now, and whether a query runs or failed. A home without a passive
    /// reading gets its own. A finished query is weighed by
    /// [`state::transition`] only once a check made in the same poll could
    /// read the home's sign-in, and no query starts while it cannot or the
    /// home's directory is not there, as `looks`, the pass's looks at the
    /// homes, says. A home that could not be looked at is held as it is: its
    /// sign-in is not checked, a share that fails reporting the file as
    /// missing, and what was shown is kept, not live, until a pass looks at it
    /// again. Of a home that is gone nothing is read or kept. A home's sign-in
    /// is checked once per poll, and read again once when an attempt saw
    /// another one. `starts` says which queries may start, and `admission` how
    /// many of them start in this poll; an in-flight query is never doubled.
    /// `working` names the homes in which a session works now.
    #[allow(clippy::too_many_arguments)]
    pub fn poll(
        &mut self,
        sign_ins: &mut SignIns,
        looks: &mut Looks,
        at: Instant,
        starts: Starts,
        admission: Admission,
        passive: &[AccountReading],
        working: &Working,
    ) -> Vec<AccountReading> {
        let passive_row = |slot: &Slot| {
            let id = slot.home.id(slot.provider);
            passive
                .iter()
                .find(|passive| passive.row.provider == slot.provider && passive.row.home_id == id)
        };
        // Reaped first, so the check sees a sign-in written before the
        // answer was sent.
        for slot in &mut self.slots {
            slot.reap();
        }
        let (ended, ending): (Vec<Task>, Vec<Task>) = std::mem::take(&mut self.ending)
            .into_iter()
            .partition(|task| task.worker.is_finished());
        self.ending = ending;
        // A worker ends only after its process has.
        for task in ended {
            let _ = task.worker.join();
        }
        let threshold = match self.one_shot {
            Some(_) => 1,
            None => UNREACHABLE_TO_CHILD,
        };
        let jitter = self.jitter;
        let now_ms = (self.clock)();
        let now = Moment { at, at_ms: now_ms };
        for slot in &mut self.slots {
            if working.contains(&(slot.provider, slot.home.id(slot.provider))) {
                slot.active_until = Some(at + ACTIVE_FOR);
            }
            slot.presence = looks.presence(&slot.home.path);
            match slot.presence {
                Presence::There => {}
                // A file beside the home, such as the default Claude home's
                // account file, can outlive it: nothing of the home is read.
                Presence::Gone => {
                    slot.forget();
                    slot.unknown = None;
                    slot.overridden = None;
                    slot.finished = None;
                    continue;
                }
                Presence::Unknown => {
                    // The provider may not have read the sign-in either.
                    slot.unread |= slot.task.is_some() || slot.finished.is_some();
                    continue;
                }
            }
            let sign_in = sign_ins.check(slot.provider, &slot.home);
            slot.checked(sign_in, at);
            if let Some(seen) = slot.seen.filter(|_| slot.unknown.is_none())
                && let Some((asked, started, attempt)) = slot.finished.take()
            {
                // A pass may take an attempt long after it ended. Dated by its
                // start, what it read is asked again no later than it shows as
                // cached; a wait it asks for runs from this pass, so it never
                // ends before the service's own wait.
                let (usage, resets, turn) = match attempt {
                    Done::Claude(claude) => (claude.usage, claude.resets, Some(claude.turn)),
                    Done::Attempt(attempt) | Done::Renewed(attempt) => (Some(attempt), None, None),
                    Done::Resets(attempt) => (None, Some(attempt), None),
                };
                let (unread, program) = (slot.unread, slot.programs());
                let state = &mut slot.state;
                let read_again =
                    state.take(seen, unread, asked, started, usage, resets, now, jitter);
                if let Some(turn) = turn
                    && asked == seen.generation
                    && state.mode.take(turn, at, threshold, jitter(), program)
                {
                    state.usage.soon = Some(at);
                }
                if read_again {
                    sign_ins.forget(slot.provider, &slot.home);
                    let sign_in = sign_ins.check(slot.provider, &slot.home);
                    slot.checked(sign_in, at);
                }
            }
        }
        for slot in &mut self.slots {
            let passive = passive_row(slot);
            if slot.provider == Provider::Claude
                && let Some(row) =
                    passive.filter(|r| r.row.sign_in == slot.seen.map(|s| s.generation))
            {
                slot.state.apply_profile(row.unbilled_profile_ms);
            }
            slot.passive_fresh_until = passive_fresh_until(slot, passive, at, now_ms);
        }
        if starts == Starts::All {
            for slot in self.slots.iter_mut().filter(|slot| slot.task.is_none()) {
                slot.state.usage.requested.get_or_insert(at);
                if slot.routed {
                    slot.state.resets.requested.get_or_insert(at);
                }
            }
        }
        self.unhold(sign_ins, at);
        self.admit(sign_ins, at, starts, admission);
        let of_row = |row: &AccountUsage| {
            self.slots.iter().find(|slot| {
                slot.provider == row.provider && slot.home.id(slot.provider) == row.home_id
            })
        };
        let mut readings: Vec<AccountReading> = passive
            .iter()
            .map(|passive| {
                of_row(&passive.row).map_or_else(
                    || passive.clone(),
                    |slot| slot.show(Some(passive), at, now_ms),
                )
            })
            .collect();
        for slot in &self.slots {
            if passive_row(slot).is_none() {
                readings.push(slot.show(None, at, now_ms));
            }
        }
        for reading in &mut readings {
            reading.row.status.retry_at_ms = of_row(&reading.row)
                .filter(|slot| slot.state.holds(at))
                .and_then(|slot| Some(slot.state.held_until?.at_ms));
        }
        for (provider, homes) in self.capped.iter() {
            for home in homes {
                let id = home.id(provider);
                if !passive
                    .iter()
                    .any(|p| p.row.provider == provider && p.row.home_id == id)
                {
                    readings.push(crate::account_usage::capped(provider, home));
                }
            }
        }
        readings
    }

    /// End the wait after a renewal that did not renew when it has passed,
    /// or when the home's credentials file was seen changed: looked at once
    /// a minute, as a query would be, and only while the pass could look at
    /// the home. A changed file is a replaced sign-in, which a web attempt
    /// reads first, at once.
    fn unhold(&mut self, sign_ins: &SignIns, at: Instant) {
        for slot in &mut self.slots {
            let program = slot.programs();
            let Some(held) = &mut slot.state.mode.held else {
                continue;
            };
            if at >= held.until {
                slot.state.mode.held = None;
                slot.state.mode.renew = None;
                continue;
            }
            if slot.presence != Presence::There
                || held
                    .looked
                    .is_some_and(|looked| at < looked + Duration::from_millis(CADENCE_MS))
            {
                continue;
            }
            held.looked = Some(at);
            let changed =
                credentials(sign_ins, &slot.home).is_some_and(|now| now != held.credentials);
            if changed && slot.state.mode.take(Turn::Replaced, at, 0, 0.0, program) {
                slot.state.usage.soon = Some(at);
            }
        }
    }

    /// Start the queries that wait and are admissible, the one that has
    /// waited longest first. [`Admission::Queued`] starts a process only
    /// while no other runs, and asks two homes signed in to one account in
    /// different polls: Claude's usage service turned away the second of
    /// two requests 0.3 s apart (docs/design.md).
    fn admit(&mut self, sign_ins: &mut SignIns, at: Instant, starts: Starts, admission: Admission) {
        let mut order: Vec<usize> = (0..self.slots.len()).collect();
        order.sort_by_key(|&index| self.slots[index].since());
        let mut processes = self
            .tasks()
            .filter(|task| task.work == Work::Process)
            .count();
        let mut asked: Vec<((Provider, AccountId), PathBuf)> = Vec::new();
        for index in order {
            let Some((seen, waits)) = self.admissible(&self.slots[index], at, starts) else {
                continue;
            };
            let Some(ask) = self.ask(index, waits, sign_ins, at) else {
                continue;
            };
            let slot = &self.slots[index];
            let work = match ask {
                // Where Claude Code was not found, a Claude home whose sign-in
                // TTAM reads still waits its turn as a process: its attempt
                // reads the sign-in first, and may ask the service with it.
                // Any other program that was not found starts nothing.
                Ask::Usage(route) if slot.routed => route.work(),
                Ask::Usage(route) => match &self.sources[slot.provider] {
                    Some(Ok(Source::Child(_))) => route.work(),
                    _ => Work::Request,
                },
                Ask::Resets => Work::Request,
            };
            let account = match seen.account {
                Account::Named(id) => Some((slot.provider, id)),
                _ => None,
            };
            let busy = match work {
                Work::Process => processes > 0,
                Work::Request => account.is_some_and(|account| {
                    asked
                        .iter()
                        .any(|(other, home)| *other == account && *home != slot.home.path)
                }),
            };
            if busy && admission == Admission::Queued {
                continue;
            }
            match work {
                Work::Process => processes += 1,
                Work::Request => {
                    asked.extend(account.map(|account| (account, slot.home.path.clone())))
                }
            }
            self.start(index, seen, work, ask, at, sign_ins);
        }
    }

    /// The sign-in that a waiting slot's query may start for at `at`, in a
    /// poll that `starts` permits, and which of its facts wait: the one
    /// place that decides, besides how many may run at once. The query
    /// starts for the sign-in a check read in this poll, and a home no
    /// longer listed has no slot here: its request went with it.
    fn admissible(&self, slot: &Slot, at: Instant, starts: Starts) -> Option<(Seen, Waits)> {
        let waits = |fact: &Fact, due: Option<Instant>| {
            fact.requested.is_some()
                || match starts {
                    Starts::Nothing => false,
                    Starts::Due => due.is_none_or(|due| at >= due),
                    Starts::All => true,
                }
        };
        let waits = Waits {
            usage: waits(&slot.state.usage, slot.usage_due()),
            resets: slot.routed && waits(&slot.state.resets, slot.resets_due()),
        };
        // A query lets the provider write to its home, so it never runs
        // where the provider would make the missing home first. A refusal
        // holds every request, also one `u` asked for.
        let admissible = (waits.usage || waits.resets)
            && !self.stopped
            && !self.stop.load(Ordering::Relaxed)
            && slot.task.is_none()
            && slot.unknown.is_none()
            && slot.presence == Presence::There
            && !slot.state.holds(at)
            && !slot.state.mode.holds(at);
        slot.seen.filter(|_| admissible).map(|seen| (seen, waits))
    }

    /// What the admissible slot at `index` asks at `at`, of the facts that
    /// `waits` says wait: `None` when it asks nothing now. A routed home in
    /// web mode reads both in one request. Read through Claude Code, it
    /// asks its resets on their own when its usage does not wait, so they
    /// wait for any query of its usage to end.
    fn ask(&mut self, index: usize, waits: Waits, sign_ins: &SignIns, at: Instant) -> Option<Ask> {
        let slot = &self.slots[index];
        if (!slot.routed || waits.usage || slot.state.mode.child.is_none())
            && let Some(route) = self.route(index, sign_ins, at)
        {
            return Some(Ask::Usage(route));
        }
        let slot = &self.slots[index];
        (slot.routed && waits.resets && slot.state.mode.child.is_some() && slot.programs())
            .then_some(Ask::Resets)
    }

    /// Every query still running, also those of homes no longer listed.
    fn tasks(&self) -> impl Iterator<Item = &Task> {
        self.slots
            .iter()
            .filter_map(|slot| slot.task.as_ref())
            .chain(&self.ending)
    }

    /// Start the query of the slot at `index`, admitted at `at` for `seen`,
    /// which asks what `ask` says.
    fn start(
        &mut self,
        index: usize,
        seen: Seen,
        work: Work,
        ask: Ask,
        at: Instant,
        sign_ins: &mut SignIns,
    ) {
        // Where the sign-in is saved is taken now, which reads the home.
        let slot = &self.slots[index];
        let (provider, label) = (slot.provider, slot.home.label.clone());
        reading(Subject::SignIn(provider, &label), || {
            self.start_now(index, seen, work, ask, at, sign_ins);
        });
    }

    fn start_now(
        &mut self,
        index: usize,
        seen: Seen,
        work: Work,
        ask: Ask,
        at: Instant,
        sign_ins: &mut SignIns,
    ) {
        let child_time = self.child_time();
        let slot = &mut self.slots[index];
        let state = &mut slot.state;
        state.held_until = None;
        let fact = match ask {
            Ask::Resets => &mut state.resets,
            Ask::Usage(_) => &mut state.usage,
        };
        fact.requested = None;
        fact.soon = None;
        fact.last_attempt = Some(at);
        let cancel = Arc::new(AtomicBool::new(false));
        // The service's stop ends every query at the same moment.
        let flags = [Arc::clone(&cancel), Arc::clone(&self.stop)];
        let home = slot.home.clone();
        let job: Box<dyn FnOnce() -> Done + Send> = match ask {
            Ask::Resets => {
                let Some(reader) = self.claude.as_ref().map(Arc::clone) else {
                    return;
                };
                let place = sign_ins.claude_place(&home);
                Box::new(move || {
                    let query = reader.resets(&place, seen.account, &flags);
                    Done::Resets(endpoint_attempt(
                        &crate::claude_usage::RESETS,
                        query,
                        resets_answer,
                    ))
                })
            }
            Ask::Usage(route) => {
                // A provider switched off has no slot.
                let Some(source) = &self.sources[slot.provider] else {
                    return;
                };
                let timeout = match route {
                    Route::Renew { .. } => child_time.min(RENEWAL_TIMEOUT),
                    _ => child_time,
                };
                // The provider's own program, with whether it renews nothing.
                // A launcher that could not be found fails only a query that
                // needs it.
                let child: Result<(Run, bool), String> = match source {
                    Err(error) => Err(error.clone()),
                    Ok(Source::Reader(reader)) => {
                        let words = reader.words();
                        let read = reader.ask(sign_ins, &home, seen.account);
                        let provider = slot.provider;
                        let renewal = match (reader, &self.agy) {
                            (Reader::Antigravity(reader), Some(agy)) if slot.programs() => {
                                Some(Renewal {
                                    agy: agy.clone(),
                                    reader: Arc::clone(reader),
                                    place: sign_ins.antigravity_place(&home),
                                    due: slot
                                        .renewed
                                        .is_none_or(|last| at >= last + AGY_RENEWAL_EVERY),
                                })
                            }
                            _ => None,
                        };
                        let job = Box::new(move || {
                            let answer = |reading| {
                                Answer::Reading(Box::new(usage_reading(
                                    provider, &home, words, reading,
                                )))
                            };
                            let Some(renewal) = renewal else {
                                return endpoint_attempt(words, read(&flags), answer).into();
                            };
                            // Renewed only when the read that found the
                            // sign-in expired took it from the Credential
                            // Manager.
                            let (query, store) =
                                renewal.reader.read(&renewal.place, seen.account, &flags);
                            let expired = matches!(query,
                                Query::NotAsked(account, NotAsked::Expired) if account == seen.account);
                            if !expired
                                || store != crate::antigravity_sign_in::Store::CredentialManager
                            {
                                return endpoint_attempt(words, query, answer).into();
                            }
                            let not_renewed = Attempt::Unusable(
                                Unusable::Expired,
                                crate::antigravity_usage::NOT_RENEWED,
                            );
                            if !renewal.due {
                                return not_renewed.into();
                            }
                            renewal.agy.renew(child_time, &flags);
                            Done::Renewed(match read(&flags) {
                                Query::NotAsked(account, NotAsked::Expired)
                                    if account == seen.account =>
                                {
                                    not_renewed
                                }
                                query => endpoint_attempt(words, query, answer),
                            })
                        });
                        return slot.start(at, seen.generation, work, cancel, job);
                    }
                    Ok(Source::Child(launcher)) => Ok((
                        launcher_query(
                            launcher,
                            slot.provider,
                            &home,
                            seen.since_ms
                                .max(state.unbilled_profile_ms.unwrap_or_default()),
                            sign_ins,
                            timeout,
                            matches!(route, Route::Renew { .. }),
                        ),
                        offline(launcher),
                    )),
                    #[cfg(test)]
                    Ok(Source::Script { child, lines, at }) => {
                        let (child, lines, at) = (*child, Arc::clone(lines), *at);
                        let home = home.clone();
                        let query: Run = Box::new(move |ready: Ready<'_>, _| {
                            if !ready() {
                                return Err(Unstarted::NotReady);
                            }
                            Ok(scripted(child, &home, &lines(child.provider(), &home), at))
                        });
                        Ok((query, false))
                    }
                };
                match self.claude.as_ref().filter(|_| slot.routed) {
                    Some(reader) => {
                        let program = slot.no_program();
                        let reader = Arc::clone(reader);
                        let place = sign_ins.claude_place(&home);
                        let proof = slot.state.mode.proof;
                        let row = empty(Provider::Claude, &home);
                        Box::new(move || {
                            let cancel: crate::http::Cancel<'_> = &flags;
                            let (child, offline) = match child {
                                Ok((child, offline)) => (Ok(child), offline),
                                Err(error) => (Err(error), false),
                            };
                            let run = |child: Result<Run, String>| match child {
                                Ok(child) => {
                                    child(&mut || true, cancel).unwrap_or_else(Unstarted::attempt)
                                }
                                Err(error) => Attempt::Failed(error),
                            };
                            match route {
                                Route::Request => web_attempt(
                                    reader.web(&place, seen.account, proof, row, cancel),
                                    program,
                                ),
                                Route::Program { read } => {
                                    let check = match reader.launch(
                                        &place,
                                        seen.account,
                                        proof,
                                        read.then_some(row),
                                        cancel,
                                    ) {
                                        Ok(check) => check,
                                        Err(Refused::Web(web)) => {
                                            return web_attempt(web, program);
                                        }
                                        // Nothing proves whose token Claude
                                        // Code answers with here but the
                                        // token itself.
                                        Err(Refused::Untied) => {
                                            return claude_child(Attempt::Failed(
                                                crate::claude_usage::UNTIED.into(),
                                            ));
                                        }
                                    };
                                    let attempt = run(child);
                                    if reader.accepts(&place, &check, cancel) {
                                        claude_child(attempt)
                                    } else {
                                        ClaudeAttempt {
                                            usage: Some(Attempt::Failed(CHANGED.into())),
                                            resets: None,
                                            turn: Turn::Changed,
                                        }
                                        .into()
                                    }
                                }
                                Route::Renew { token } => renew(
                                    &reader,
                                    &place,
                                    child,
                                    offline,
                                    seen.account,
                                    token,
                                    cancel,
                                ),
                            }
                        })
                    }
                    None => match child {
                        Ok((child, _)) => Box::new(move || {
                            child(&mut || true, &flags)
                                .unwrap_or_else(Unstarted::attempt)
                                .into()
                        }),
                        Err(error) => return slot.state.usage.failed(Fault::Failed(error)),
                    },
                }
            }
        };
        slot.start(at, seen.generation, work, cancel, job);
    }

    /// What a Claude Code query started now gets: its deadline, or in a
    /// one-shot pass the time left less the exit grace and cleanup.
    fn child_time(&self) -> Duration {
        match self.one_shot {
            Some(by) => self.timeout.min(
                by.saturating_duration_since(Instant::now())
                    .saturating_sub(CLAUDE_EXIT_GRACE + CLEANUP),
            ),
            None => self.timeout,
        }
    }

    /// How the admissible home of the slot at `index` is asked at `at`, as
    /// [`route::next`] chooses: `None` when it is not asked now. A Claude
    /// home whose look finds no sign-in it may use is read through Claude
    /// Code from then on, until a read finds one it may use; where Claude
    /// Code may not start, its row says how to have it started.
    fn route(&mut self, index: usize, sign_ins: &SignIns, at: Instant) -> Option<Route> {
        // A process in a one-shot pass needs the time to answer.
        let short = self.one_shot.is_some() && self.child_time() < CHILD_MIN;
        let slot = &mut self.slots[index];
        let on = slot.on();
        let home = &slot.home;
        let usable = || match credentials(sign_ins, home) {
            Some(Some(_)) => true,
            // The keychain has no stamp to tell that one is saved.
            Some(None) => sign_ins.claude_place(home).reads_keychain(),
            None => false,
        };
        let next = route::next(slot.provider, on, &slot.state.mode, usable, short, at);
        if next.to_program {
            let state = &mut slot.state;
            if on.program {
                // A home asked before leaves web mode as an attempt that
                // finds it may not use its sign-in does, also while Claude
                // Code waits for its turn.
                if state.usage.last_attempt.is_some() {
                    state.usage.failed(Fault::Failed(TO_CHILD.into()));
                }
                state.usage.soon = Some(at);
            }
            state.mode.take(Turn::ToChild, at, 0, 0.0, on.program);
        }
        next.route.ok()
    }

    /// [`Self::poll`] at `at` with `starts`, admitting every query at once so
    /// that none waits its turn, and again until no query runs any more, or
    /// [`ONE_SHOT_WAIT`] has passed. A
    /// query still running then is reported as refreshing;
    /// [`Self::shutdown`] ends it.
    pub fn finish(
        &mut self,
        sign_ins: &mut SignIns,
        looks: &mut Looks,
        at: Instant,
        starts: Starts,
        passive: &[AccountReading],
    ) -> Vec<AccountReading> {
        self.finish_by(sign_ins, looks, at, starts, passive, Instant::now)
    }

    /// [`Self::finish`], with each later poll at the instant `now` gives.
    /// It asks each home once at most, so no poll is told which work.
    fn finish_by(
        &mut self,
        sign_ins: &mut SignIns,
        looks: &mut Looks,
        at: Instant,
        starts: Starts,
        passive: &[AccountReading],
        now: impl Fn() -> Instant,
    ) -> Vec<AccountReading> {
        let working = Working::new();
        let began = Instant::now();
        self.one_shot = Some(began + ONE_SHOT_WAIT);
        let mut readings = self.poll(
            sign_ins,
            looks,
            at,
            starts,
            Admission::AtOnce,
            passive,
            &working,
        );
        while self.tasks().next().is_some() && began.elapsed() < ONE_SHOT_WAIT {
            thread::sleep(Duration::from_millis(50));
            readings = self.poll(
                sign_ins,
                looks,
                now(),
                Starts::Due,
                Admission::AtOnce,
                passive,
                &working,
            );
        }
        self.one_shot = None;
        readings
    }

    /// Whether a poll was told that a session works in `home`.
    #[cfg(test)]
    pub(crate) fn told_working(&self, provider: Provider, home: &Home) -> bool {
        self.slots.iter().any(|slot| {
            slot.provider == provider && slot.home == *home && slot.active_until.is_some()
        })
    }

    /// Cancel and reap only this service's private children and descendants.
    /// Workers check cancellation at least every 25 ms, and a quota request
    /// every 20 ms without waiting for its answer; queries are bounded.
    pub fn shutdown(&mut self) {
        self.stopped = true;
        for task in self.tasks() {
            task.cancel.store(true, Ordering::Relaxed);
        }
        let ending = std::mem::take(&mut self.ending);
        for task in self
            .slots
            .iter_mut()
            .filter_map(|slot| slot.task.take())
            .chain(ending)
        {
            // A worker that reads a saved sign-in cannot be cancelled in
            // that read, and the command waits for it.
            let (provider, label) = &task.home;
            reading(Subject::Home(*provider, label), || task.worker.join()).ok();
        }
    }
}

impl Drop for LiveUsageService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// What answers `provider`'s homes: its reader, or the program found for it.
fn source(
    provider: Provider,
    explicit: Option<&Path>,
    user_home: Option<&Path>,
) -> Result<Source, String> {
    match Reader::of(provider) {
        Ok(reader) => Ok(Source::Reader(reader)),
        Err(child) => resolve_launcher(child, explicit, user_home).map(Source::Child),
    }
}
