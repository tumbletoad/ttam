//! One home that is asked: what is known of it, the query that runs for it, when
//! the next one is due and the row it shows.

use super::attempt::{Answer, Attempt, Done, empty, source_name};
use super::job::Job;
use super::program::{NoProgram, not_started};
use super::route::{self, ChildMode, Not, On};
use super::state::{Ended, Fact, Fault, Seen, State};
use crate::account_usage::overridden;
use crate::homes::Presence;
use crate::model::{
    AccountReading, AccountUsage, Home, LIVE_FOR, Live, Moment, Origin, Provider, ResetCredits,
};
use crate::sign_in::{Generation, SignIn, Unknown};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::Instant;

/// How often an active home's usage is asked: one in which a session
/// works, or did until [`super::ACTIVE_FOR`] ago.
pub(super) const CADENCE_MS: u64 = 60 * 1000;
/// How often any other home's usage is asked: nothing in it spends the
/// account, so its figures change only with a reset or use elsewhere.
pub(super) const IDLE_CADENCE_MS: u64 = 5 * 60 * 1000;
/// How often a Claude account's usage resets are asked: they change when
/// one is granted, used or ends, not with every turn.
const RESETS_CADENCE_MS: u64 = 10 * 60 * 1000;

/// The note of a reading kept after the latest attempt failed.
const FAILED_NOTE: &str = "Live refresh failed; retaining the timestamped previous reading.";
/// The note of a reading kept while the home or its sign-in cannot be read,
/// which the row's error says.
const UNSEEN_NOTE: &str = "Retaining the timestamped previous reading.";
/// The note of a reading of TTAM's own once it is not live, when nothing
/// failed: it is five minutes old, or dated after the time it is
/// shown at once the wall clock stepped back.
pub(super) const STALE_NOTE: &str =
    "Retaining the timestamped previous reading until TTAM asks again.";

pub(super) struct Slot {
    pub(super) provider: Provider,
    /// The home's ID, by which its rows name it.
    pub(super) id: String,
    pub(super) home: Home,
    /// A Claude home whose saved sign-in TTAM may read: asked by request
    /// first, and its usage resets are a fact of their own beside its usage.
    pub(super) routed: bool,
    /// `programs` is on for the provider.
    program: bool,
    /// The sign-in of the home that `state` and the passive row shown are
    /// for: the one the latest successful check saw.
    pub(super) seen: Option<Seen>,
    /// Why the latest check could not say which account is signed in.
    pub(super) unknown: Option<Unknown>,
    /// What of the Claude home's own settings overrides its saved sign-in, as
    /// the latest check found. Kept here too: the settings can change during
    /// a pass that polls again with the passive rows it began with.
    pub(super) overridden: Option<&'static str>,
    /// What the latest poll's pass saw of the home's directory.
    pub(super) presence: Presence,
    /// A check could not read the sign-in while the query in `task` or
    /// `finished` was out. The provider may not have read it either.
    pub(super) unread: bool,
    /// What is known for `seen`. Replaced as a whole when it changes.
    pub(super) state: State,
    /// The running query, for the generation it was started for.
    pub(super) task: Option<Task>,
    /// A finished attempt, for the generation it was started for, with when
    /// the pass that started it began, until a check can say whether that
    /// generation is still the home's.
    pub(super) finished: Option<(Generation, Instant, Done)>,
    /// Until when the home's passive reading of `seen` keeps its usage
    /// fresh, on the steady clock, as the latest poll found it (see
    /// [`super::route::passive_fresh_until`]).
    pub(super) passive_fresh_until: Option<Instant>,
    /// When the pass began whose attempt last started Antigravity to renew
    /// the home's sign-in, whoever is signed in.
    pub(super) renewed: Option<Instant>,
    /// Until when the home is active, on the steady clock:
    /// [`super::ACTIVE_FOR`] after the latest poll that was told a session
    /// works in it.
    pub(super) active_until: Option<Instant>,
}

impl Slot {
    pub(super) fn new(provider: Provider, home: Home, routed: bool, program: bool) -> Self {
        Self {
            provider,
            id: home.id(provider),
            home,
            routed,
            program,
            seen: None,
            unknown: None,
            overridden: None,
            presence: Presence::Unknown,
            unread: false,
            state: State::default(),
            task: None,
            finished: None,
            passive_fresh_until: None,
            renewed: None,
            active_until: None,
        }
    }

    /// Whether TTAM may start the provider's program in the home.
    pub(super) fn programs(&self) -> bool {
        self.no_program().is_none()
    }

    /// Why TTAM may not start the provider's program in the home, if so.
    pub(super) fn no_program(&self) -> Option<NoProgram> {
        if !self.program {
            Some(NoProgram::Off)
        } else if self.home.origin == Origin::Process {
            Some(NoProgram::Found)
        } else {
            None
        }
    }

    /// Which kinds of route are on for the home: TTAM's own request for a
    /// provider without a program that answers, and for Claude where TTAM
    /// reads its sign-in; the program where the provider has one and it may
    /// start in the home.
    pub(super) fn on(&self) -> On {
        let program = self.provider.spec().executable.is_some();
        On {
            request: self.routed || !program,
            program: program && self.programs(),
        }
    }

    /// Whether `row` is about this home.
    pub(super) fn is_for(&self, row: &AccountUsage) -> bool {
        row.home_id == self.id
    }

    /// Move the result of a query that has finished to `finished`.
    pub(super) fn reap(&mut self) {
        let Some(result) = self
            .task
            .as_ref()
            .and_then(|task| match task.receiver.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Done::from(Attempt::Failed(
                    "Account refresh worker stopped unexpectedly.".into(),
                ))),
                Err(mpsc::TryRecvError::Empty) => None,
            })
        else {
            return;
        };
        if let Some(task) = self.task.take() {
            // A result is sent only after child cleanup and pipe joins.
            let _ = task.worker.join();
            if matches!(result, Done::Renewed(_)) {
                self.renewed = Some(task.started);
            }
            self.finished = Some((task.generation, task.started, result));
        }
    }

    /// Run `job`, which sets `work` running, on a worker of its own for the
    /// sign-in of `generation`, by the pass that began at `at`. `stop` ends
    /// it too: the service's own, which ends every query at one moment.
    pub(super) fn start(
        &mut self,
        at: Instant,
        generation: Generation,
        work: Work,
        stop: &Arc<AtomicBool>,
        job: Job,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        let flags = [Arc::clone(&cancel), Arc::clone(stop)];
        let (sender, receiver) = mpsc::channel();
        match thread::Builder::new()
            .name("ttam-account-usage".into())
            .spawn(move || {
                let _ = sender.send(job(&flags));
            }) {
            Ok(worker) => {
                self.unread = false;
                self.task = Some(Task {
                    home: (self.provider, self.home.label.clone()),
                    started: at,
                    generation,
                    work,
                    cancel,
                    receiver,
                    worker,
                })
            }
            Err(_) => self.state.usage.failed(Fault::Failed(
                "Unable to start account refresh worker.".into(),
            )),
        }
    }

    /// When the slot is due, the one place that says: when its usage is, or
    /// a routed home's resets are, `None` before the first attempt. A
    /// refusal's wait holds it.
    pub(super) fn due_at(&self) -> Option<Instant> {
        if let Some(until) = self.state.held_until {
            return Some(until.at);
        }
        let usage = self.usage_due();
        if !self.routed {
            return usage;
        }
        usage
            .zip(self.resets_due())
            .map(|(usage, resets)| usage.min(resets))
    }

    /// When the usage is due: once the wait since its latest attempt has
    /// ended, `None` before the first, or from its `soon`. An active home
    /// waits [`CADENCE_MS`] where that wait ends while it is still active,
    /// any other [`IDLE_CADENCE_MS`]; a Claude home always [`LIVE_FOR`],
    /// for its service allows less. While a fresh reading stands in for the
    /// answer, nothing is asked until it is stale.
    pub(super) fn usage_due(&self) -> Option<Instant> {
        if let Some(soon) = self.state.usage.soon {
            return Some(soon);
        }
        let usage = &self.state.usage;
        let waited = match self.provider {
            Provider::Claude => usage.waited(LIVE_FOR.as_millis() as u64),
            _ => usage
                .waited(CADENCE_MS)
                .filter(|due| self.active_until.is_some_and(|until| *due < until))
                .or_else(|| usage.waited(IDLE_CADENCE_MS)),
        };
        match self.own_fresh_until().max(self.passive_fresh_until) {
            Some(fresh) => waited.max(Some(fresh)),
            None => waited,
        }
    }

    /// When a routed home's resets are due, `None` before the first read,
    /// or from their `soon`: only TTAM's own answer holds them, so no fresh
    /// reading puts them off.
    pub(super) fn resets_due(&self) -> Option<Instant> {
        let resets = &self.state.resets;
        resets.soon.or_else(|| resets.waited(RESETS_CADENCE_MS))
    }

    /// Until when TTAM's own reading of a Claude account's usage is fresh.
    fn own_fresh_until(&self) -> Option<Instant> {
        let read = match self.state.usage.answer {
            Some(Answer::Reading(_)) if self.provider == Provider::Claude => {
                self.state.usage.read_at
            }
            _ => None,
        };
        read.map(|read| read + LIVE_FOR)
    }

    /// Since when the slot has waited, by which waiting slots are admitted:
    /// the end of its wait, or since its sign-in was first seen when it was
    /// never asked for it, or since `u` asked for it if that came first.
    /// `None`: no sign-in seen, so nothing to admit.
    pub(super) fn since(&self) -> Option<Instant> {
        let due = self.due_at().or(self.state.seen_at)?;
        let requested = [self.state.usage.requested, self.state.resets.requested];
        Some(requested.into_iter().flatten().fold(due, Instant::min))
    }

    /// Take what the pass saw of the home's directory. Returns whether the
    /// home's sign-in may be checked.
    pub(super) fn look(&mut self, presence: Presence) -> bool {
        self.presence = presence;
        match presence {
            Presence::There => return true,
            // A file beside the home, such as the default Claude home's
            // account file, can outlive it: nothing of the home is read.
            Presence::Gone => {
                self.forget();
                self.unknown = None;
                self.overridden = None;
                self.finished = None;
            }
            // The provider may not have read the sign-in either.
            Presence::Unknown => self.unread |= self.task.is_some() || self.finished.is_some(),
        }
        false
    }

    /// Weigh a finished query, once a check could read the sign-in. After
    /// `threshold` requests in a row that did not reach Claude's usage service
    /// its home is read through Claude Code, where TTAM may start it. A
    /// refusal waits a share of `jitter` more. Returns whether the home's
    /// sign-in is read again.
    pub(super) fn weigh(&mut self, now: Moment, threshold: u32, jitter: fn() -> f64) -> bool {
        let Some(seen) = self.seen.filter(|_| self.unknown.is_none()) else {
            return false;
        };
        let Some((asked, started, attempt)) = self.finished.take() else {
            return false;
        };
        // A pass may take an attempt long after it ended. Dated by its
        // start, what it read is asked again no later than it shows as
        // cached; a wait it asks for runs from this pass, so it never
        // ends before the service's own wait.
        let (usage, resets, turn) = match attempt {
            Done::Claude(claude) => (claude.usage, claude.resets, Some(claude.turn)),
            Done::Attempt(attempt) | Done::Renewed(attempt) => (Some(attempt), None, None),
            Done::Resets(attempt) => (None, Some(attempt), None),
        };
        let (unread, program) = (self.unread, self.programs());
        let state = &mut self.state;
        let read_again = state.take(seen, unread, asked, started, usage, resets, now, jitter);
        if let Some(turn) = turn
            && asked == seen.generation
            && state.mode.take(turn, now.at, threshold, jitter(), program)
        {
            state.usage.soon = Some(now.at);
        }
        read_again
    }

    /// Record what a check of the home's sign-in said at `at`. Another
    /// sign-in forgets what the one before answered, and is asked again. A
    /// running query is cancelled, and what it found is not taken for the
    /// new one.
    pub(super) fn checked(&mut self, sign_in: SignIn, at: Instant) {
        self.overridden = None;
        let seen = match sign_in {
            SignIn::Overridden(name) => {
                self.unknown = None;
                self.overridden = Some(name);
                self.forget();
                return;
            }
            SignIn::Known {
                account,
                generation,
                since_ms,
            } => Seen {
                generation,
                account,
                since_ms,
            },
            SignIn::Unknown(why) => {
                self.unknown = Some(why);
                self.unread |= self.task.is_some() || self.finished.is_some();
                // Claude Code may use another sign-in meanwhile: nothing read
                // for the one before is shown, and the next is a new one.
                if why == Unknown::AccountFile {
                    self.forget();
                }
                return;
            }
        };
        self.unknown = None;
        if self.seen == Some(seen) {
            return;
        }
        self.forget();
        self.seen = Some(seen);
        self.state.seen_at = Some(at);
    }

    /// Why what the slot shows of `fact` is not live, when it is not: the
    /// home or its sign-in could not be read, or the newest attempt failed.
    fn error(&self, fact: &Fact) -> Option<String> {
        self.unseen().or_else(|| match &fact.ended {
            Some(Ended::Failed(error)) => Some(error.clone()),
            Some(Ended::Unusable { .. }) | None => None,
        })
    }

    /// Why the home or its sign-in could not be read, when it could not.
    pub(super) fn unseen(&self) -> Option<String> {
        if self.presence == Presence::Unknown {
            return Some(crate::account_usage::UNKNOWN_HOME.into());
        }
        self.unknown.map(|why| why.why().to_owned())
    }

    /// Forget the sign-in seen and what it answered, and cancel its query.
    pub(super) fn forget(&mut self) {
        self.seen = None;
        self.state = State::default();
        if let Some(task) = &self.task {
            task.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// The reading to hand on: of the passive reading and the latest
    /// answer, the newer one as a whole by the time each shows at `now_ms`
    /// on the wall clock, for the sign-in seen last, then how the newest
    /// refresh ended. A reading keeps a live form only while nothing stands
    /// against it: the slot saw the home and its sign-in, and no fault since
    /// its latest answer questions the reading. A sign-in found unusable
    /// shows at once beside TTAM's own reading, which it was asked with.
    pub(super) fn show(
        &self,
        passive: Option<&AccountReading>,
        at: Instant,
        now_ms: u64,
    ) -> AccountReading {
        if let Some(name) = self.overridden.filter(|_| self.unseen().is_none()) {
            return overridden(&self.home, name);
        }
        let usage = &self.state.usage;
        let generation = self.seen.map(|seen| seen.generation);
        let mut error = self.error(usage);
        let passive = passive.filter(|passive| passive.row.sign_in == generation);
        let passive_at = passive.and_then(|passive| passive.resolve(now_ms).observed_at_ms);
        let claude = self.provider == Provider::Claude;
        let open = generation.is_some() && self.unseen().is_none() && !usage.unsure;
        let unusable = match usage.ended {
            Some(Ended::Unusable { why, reason }) => Some((why, reason)),
            Some(Ended::Failed(_)) | None => None,
        };
        let mut reading = match &usage.answer {
            Some(Answer::Reading(reading)) if passive_at <= reading.row.observed_at_ms => {
                let mut reading = (**reading).clone();
                let row = &mut reading.row;
                if row.plan.is_none() {
                    row.plan = passive.and_then(|passive| passive.row.plan.clone());
                }
                // A reading of TTAM's own says what it was asked as while it
                // is live: a failure of a later attempt says nothing of its
                // figures. Unlike a passive reading it needs no account TTAM
                // could name: the provider answered with the home's own
                // sign-in, so it is that home's usage whoever the account
                // is, while a passive record cannot be tied to a sign-in
                // TTAM could not identify.
                reading.live = (open && unusable.is_none()).then(|| Live::as_shown(row));
                row.source = cached(&row.source, self.provider);
                row.note = Some(
                    match (&usage.ended, &error) {
                        (Some(Ended::Failed(_)), _) => FAILED_NOTE,
                        (_, Some(_)) => UNSEEN_NOTE,
                        _ => STALE_NOTE,
                    }
                    .into(),
                );
                reading
            }
            Some(Answer::Unavailable {
                reason,
                plan,
                at_ms,
                ..
            }) if passive_at <= Some(*at_ms) => {
                let mut row = empty(self.provider, &self.home);
                row.plan = plan.clone();
                row.note = None;
                row.status.unavailable = Some(reason.clone());
                AccountReading::new(row)
            }
            _ => {
                let mut reading = passive
                    .cloned()
                    .unwrap_or_else(|| AccountReading::new(empty(self.provider, &self.home)));
                if !open {
                    reading.live = None;
                }
                // Why the passive reader could not read it, where it could not.
                error = error.or_else(|| reading.row.status.error.clone());
                reading
            }
        };
        let read = reading.has_windows() || reading.row.observed_at_ms.is_some();
        let row = &mut reading.row;
        // The sign-in found unusable says why nothing newer is read: in the
        // note of a reading, which a live passive one hides while it is
        // live, else in place of one.
        if let Some((why, reason)) = unusable {
            row.status.unusable = Some(why);
            if read {
                row.note = Some(reason.into());
            } else {
                row.note = None;
                row.status.unavailable = Some(reason.into());
            }
        }
        // Only the provider's program could ask it, which is not started.
        // The look is the one the mode keeps, so nothing is read here.
        let mode = &self.state.mode;
        let usable = || mode.child != Some(ChildMode::SignIn);
        if route::next(self.provider, self.on(), mode, usable, false, at).route == Err(Not::Off)
            && let Some(why) = self.no_program()
        {
            row.note = Some(not_started(self.provider, why));
        }
        // The label the home is listed under now, also on a reading asked
        // under another.
        row.profile.clone_from(&self.home.label);
        // One Claude plan has one name on every row, whichever reading is
        // the newer: the account file's, and the label the query for this
        // sign-in gave only where the file gives none.
        if claude {
            let named = passive.and_then(|passive| passive.row.plan.as_deref());
            // The program may repeat the old tier from its saved sign-in.
            let answered = usage
                .answer
                .as_ref()
                .filter(|_| self.state.unbilled_profile_ms.is_none())
                .and_then(Answer::plan);
            row.plan = named.or(answered).map(str::to_owned);
        }
        if self.routed {
            row.reset_credits = self.resets();
        }
        // A cancelled query of the sign-in before may still be ending.
        row.status.refreshing = self
            .task
            .as_ref()
            .is_some_and(|task| Some(task.generation) == generation);
        row.status.error = error;
        let held = self.state.held_until.filter(|_| self.state.holds(at));
        row.status.retry_at_ms = held.map(|until| until.at_ms);
        row.sign_in = generation;
        reading
    }

    /// What a routed home's row says of its resets: the reading of the
    /// sign-in seen last, kept with its own time after a read that failed
    /// or found the sign-in unusable, and what the newest finished read
    /// found when that is not the reading: an error, or why nothing was
    /// asked. `None` before a read finished.
    fn resets(&self) -> Option<ResetCredits> {
        let fact = &self.state.resets;
        let error = self.error(fact);
        let (reading, mut unavailable) = match &fact.answer {
            Some(Answer::Resets(resets)) => (Some(*resets), None),
            Some(Answer::Unavailable { reason, .. }) => (None, Some(reason.clone())),
            Some(Answer::Reading(_)) | None => (None, None),
        };
        if let Some(Ended::Unusable { reason, .. }) = &fact.ended {
            unavailable = Some((*reason).to_owned());
        }
        // An error is set by the newest finished read, or by a check that
        // could not read the sign-in since: the answer before it is older.
        let unavailable = unavailable.filter(|_| error.is_none());
        (reading.is_some() || error.is_some() || unavailable.is_some()).then_some(ResetCredits {
            reading,
            error,
            unavailable,
        })
    }
}

/// The source of a kept reading that was read live from `source`, of
/// `provider`: it says which route read it.
fn cached(source: &str, provider: Provider) -> String {
    match source.strip_prefix("live ") {
        Some(route) => format!("cached {route}"),
        None => format!("cached {}", source_name(provider)),
    }
}

/// What admitting a slot sets running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Work {
    /// A process of the provider's own program, which holds the whole
    /// program in memory: a queued poll runs one at a time.
    Process,
    /// A request TTAM makes itself, which holds no process.
    Request,
}

pub(super) struct Task {
    /// The home it asks for, by provider and label.
    pub(super) home: (Provider, String),
    /// When the pass that started it began, on the steady clock.
    pub(super) started: Instant,
    pub(super) generation: Generation,
    pub(super) work: Work,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) receiver: mpsc::Receiver<Done>,
    pub(super) worker: JoinHandle<()>,
}
