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

use crate::account_usage::Stamp;
use crate::account_usage::{
    CodexLimits, HOMES_MAX, Lenient, claude_usage, metadata_label, overridden,
};
use crate::antigravity_usage::QuotaReader;
use crate::claude_sign_in::Fingerprint;
use crate::claude_usage::{ClaudeReader, Found, Halves, Outcome, Refused};
use crate::cursor_usage::UsageReader;
use crate::grok_usage::BillingReader;
use crate::homes::{Looks, Presence};
use crate::model::{
    AccountReading, AccountStatus, AccountUsage, Home, LIVE_FOR, Live, Moment, Origin, PerProvider,
    Provider, ResetCredits, Resets, Unusable, now_ms,
};
use crate::settings::LiveQuery;
use crate::sign_in::{Account, AccountId, ClaudeConfigDir, Generation, SignIn, SignIns, Unknown};
use crate::token_usage::{Failure, NotAsked, Query, TurnedAway, Unread, Words};
use crate::watch::{Subject, reading};
use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

mod route;

use route::{ChildMode, Mode, Not, On, Route, Turn, UNREACHABLE_TO_CHILD, passive_fresh_until};

/// How often an active home's usage is asked: one in which a session
/// works, or did until [`ACTIVE_FOR`] ago.
const CADENCE_MS: u64 = 60 * 1000;
/// How often any other home's usage is asked: nothing in it spends the
/// account, so its figures change only with a reset or use elsewhere.
const IDLE_CADENCE_MS: u64 = 5 * 60 * 1000;
/// How long a home stays active after the last poll told a session works
/// in it.
const ACTIVE_FOR: Duration = Duration::from_secs(2 * 60);
/// How often a Claude account's usage resets are asked: they change when
/// one is granted, used or ends, not with every turn.
const RESETS_CADENCE_MS: u64 = 10 * 60 * 1000;
/// Consecutive failures double the wait, up to this. `u` retries at once.
const BACKOFF_MAX_MS: u64 = 5 * 60 * 1000;
/// How often an account without plan usage is asked again, in case its
/// sign-in or plan changed.
const UNAVAILABLE_RECHECK_MS: u64 = 30 * 60 * 1000;
/// The wait after a refusal that does not say how long, doubled with each
/// refusal in a row, up to [`crate::http::RETRY_AFTER_MAX`]. Claude Code
/// 2.1.330 waits the same.
const REFUSED_WAIT: Duration = Duration::from_secs(5 * 60);
/// The largest share added at random to a refusal's wait, so that the homes
/// and the TTAMs a service turned away do not all ask again at once.
const JITTER_MAX: f64 = 0.2;
const TIMEOUT: Duration = Duration::from_secs(20);
/// What a start of Claude Code that renews the sign-in gets: Claude Code 2.1.330
/// asks its usage, which renews the token, within 5 s.
const RENEWAL_TIMEOUT: Duration = Duration::from_secs(10);
/// The least time between two starts of Antigravity to renew one home's
/// sign-in, whether the first renewed it or not.
const AGY_RENEWAL_EVERY: Duration = Duration::from_secs(60 * 60);
/// The variables that would point `agy` at another home than the default
/// one, or have it save its sign-in in a file as it does over SSH.
const AGY_ELSEWHERE: &[&str] = &[
    "ANTIGRAVITY_GEMINI_DIR",
    "GEMINI_DIR",
    "ANTIGRAVITY_APP_DATA_DIR",
    "SSH_CONNECTION",
    "SSH_CLIENT",
    "SSH_TTY",
];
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
/// Why a Claude home found only from a running process shows its sign-in
/// expired: Claude Code is not started there to renew it.
const FOUND_EXPIRED: &str = "Sign-in expired: the Claude Code that uses this home renews it. TTAM starts none in a home it found only from a running process.";
/// Why a Claude home shows its sign-in expired while provider programs are
/// turned off.
const OFF_EXPIRED: &str = "Sign-in expired: the Claude Code that uses this home renews it. TTAM starts none: provider programs are turned off.";
/// Why a Claude home's reading by its usage service is no longer live once
/// TTAM finds that it may not use the home's saved sign-in.
const TO_CHILD: &str = "TTAM may no longer use this home's saved Claude sign-in, so Claude Code is asked for its usage instead.";
/// Why an answer of Claude Code is not taken.
const CHANGED: &str = "The saved Claude sign-in changed while Claude Code answered, so whose usage it read is not known; asked again.";
/// Why a Claude usage answer after a switch is not taken.
const CACHED_BEFORE: &str = "Claude Code may have answered from a usage reading older than the current sign-in or plan. TTAM will ask again later.";
/// Why a query found its home gone, or not to be looked at, as it was to start.
const HOME_NOT_THERE: &str =
    "The home's directory was not there when the account query was to start; nothing was started.";
const CANCELLED: &str = "Account refresh was cancelled.";
/// Why a query whose executable could not be started has no answer.
const NOT_STARTED: &str = "Unable to start the private account query process.";
/// How long Claude Code gets to exit by itself after its stdin closes, so it
/// can finish writing its own usage cache before the process tree is killed.
const CLAUDE_EXIT_GRACE: Duration = Duration::from_secs(3);
/// How long a one-shot mode waits for its live account queries: a query's
/// deadline, Claude Code's exit grace, and cleanup.
pub const ONE_SHOT_WAIT: Duration =
    Duration::from_secs(TIMEOUT.as_secs() + CLAUDE_EXIT_GRACE.as_secs() + CLEANUP.as_secs());
const STDERR_BYTES: usize = 256 * 1024;
const CODEX_OUTPUT: Output = Output {
    line: 64 * 1024,
    stdout: 1024 * 1024,
};
// Claude's initialize reply lists its commands, models and agents on one
// line: about 24 KiB observed with 2.1.325.
const CLAUDE_OUTPUT: Output = Output {
    line: 1024 * 1024,
    stdout: 4 * 1024 * 1024,
};

/// Bounds on a child's stdout: one line, and everything read.
#[derive(Clone, Copy)]
struct Output {
    line: usize,
    stdout: usize,
}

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

/// A provider whose own executable answers a usage query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Executable {
    Claude,
    Codex,
}

impl Executable {
    fn provider(self) -> Provider {
        match self {
            Self::Claude => Provider::Claude,
            Self::Codex => Provider::Codex,
        }
    }

    /// The variable that points the executable at a home.
    fn home_variable(self) -> &'static str {
        self.provider()
            .spec()
            .home_variable
            .expect("a provider asked through its executable selects a home by a variable")
    }
}

/// Antigravity's own program, started only so that it renews the default
/// home's expired sign-in: `agy models` does, without a model turn (agy
/// 1.5.15). What it prints and how it exits are not read.
#[derive(Clone)]
struct Agy {
    program: PathBuf,
    /// Before `models`: how a test starts its stand-in.
    #[cfg(test)]
    args: Vec<OsString>,
    /// Stands in for TTAM's own environment, as [`Launcher::inherit`] does.
    #[cfg(test)]
    inherit: Vec<(OsString, OsString)>,
    /// How many times a test's stand-in was started, also one ended before
    /// it could leave a mark.
    #[cfg(test)]
    started: Arc<std::sync::atomic::AtomicUsize>,
}

impl Agy {
    /// Run `agy models` until it ends, `timeout` has passed or `cancel` is
    /// set, then end it with whatever it started.
    fn renew(&self, timeout: Duration, cancel: crate::http::Cancel<'_>) {
        let mut command = Command::new(&self.program);
        #[cfg(test)]
        command
            .args(&self.args)
            .envs(self.inherit.iter().map(|(name, value)| (name, value)));
        command
            .arg("models")
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env(
                crate::platform::USAGE_QUERY_VARIABLE,
                crate::platform::USAGE_QUERY_MARK,
            );
        for name in AGY_ELSEWHERE {
            command.env_remove(name);
        }
        if crate::http::cancelled(cancel) {
            return;
        }
        let Ok(mut process) = ProcessTree::spawn(&mut command) else {
            return;
        };
        #[cfg(test)]
        self.started.fetch_add(1, Ordering::SeqCst);
        let started = Instant::now();
        while !process.exited() && started.elapsed() < timeout && !crate::http::cancelled(cancel) {
            thread::sleep(Duration::from_millis(25));
        }
        process.cleanup();
    }
}

/// How an Antigravity query may renew its home's expired sign-in.
struct Renewal {
    agy: Agy,
    reader: Arc<QuotaReader>,
    place: crate::antigravity_sign_in::Place,
    /// No start in the last [`AGY_RENEWAL_EVERY`].
    due: bool,
}

#[derive(Clone)]
struct Launcher {
    child: Executable,
    program: PathBuf,
    args: Vec<OsString>,
    #[cfg(test)]
    mock: Option<String>,
    /// Stands in for variables of TTAM's own environment, which a test
    /// cannot set without reaching every other test's children.
    #[cfg(test)]
    inherit: Vec<(OsString, OsString)>,
}

/// What a home's account answered a live query.
#[derive(Debug)]
enum Answer {
    Reading(Box<AccountReading>),
    /// The account has no plan usage to read, for example an API key
    /// sign-in. A true answer, not a failure. `plan` is what the provider
    /// said, if anything.
    Unavailable {
        reason: String,
        plan: Option<String>,
        at_ms: u64,
        /// The provider found no account signed in. Believed only where the
        /// home's sign-in file names none.
        signed_out: bool,
    },
    /// The usage resets of a Claude account.
    Resets(Resets),
}

impl Answer {
    /// The plan label the provider gave with this answer.
    fn plan(&self) -> Option<&str> {
        match self {
            Self::Reading(reading) => reading.row.plan.as_deref(),
            Self::Unavailable { plan, .. } => plan.as_deref(),
            Self::Resets(_) => None,
        }
    }

    fn unavailable(reason: &str, plan: Option<String>, at_ms: u64) -> Self {
        Self::Unavailable {
            reason: reason.into(),
            plan,
            at_ms,
            signed_out: false,
        }
    }

    fn signed_out(reason: &str, at_ms: u64) -> Self {
        Self::Unavailable {
            reason: reason.into(),
            plan: None,
            at_ms,
            signed_out: true,
        }
    }
}

/// A finished attempt: what it found, and whose sign-in it found it with.
#[derive(Debug)]
enum Attempt {
    /// No answer came, for a reason that says nothing of whose sign-in was
    /// used.
    Failed(String),
    /// The provider's own executable read the home's sign-in and answered,
    /// so whose answer this is follows from the generation it was asked in.
    Provider(Answer),
    /// TTAM read the home's sign-in itself, found it names this
    /// account, and asked with it: what the provider answered, or why no
    /// answer came, in `words`.
    Asked {
        account: AccountId,
        result: Result<Answer, Failure>,
        words: &'static Words,
    },
    /// TTAM asked with the home's sign-in of this account, and the service
    /// turned the request away for now: [`Refusal`].
    Refused {
        account: AccountId,
        refusal: Refusal,
    },
    /// TTAM read the home's sign-in itself, found it says this
    /// of its account, and asked nothing. `words` say why for the provider.
    Read {
        account: Account,
        why: NotAsked,
        words: &'static Words,
    },
    /// TTAM could not read the home's sign-in, and asked nothing.
    Unreadable(String),
    /// TTAM proved the home's credential to be another account's or another
    /// organization's than the sign-in names, as `why` says.
    Disowned(&'static str),
    /// The home's sign-in cannot be used, as `why` says, and the row says
    /// it in these words: a sign-in kept where TTAM does not read it, or an
    /// expired one the provider was started to renew and did not.
    Unusable(Unusable, &'static str),
}

/// What a query's worker hands its slot.
#[derive(Debug)]
enum Done {
    Attempt(Attempt),
    /// An attempt of a Claude home whose sign-in TTAM may read.
    Claude(Box<ClaudeAttempt>),
    /// An attempt that started Antigravity to renew the home's sign-in
    /// before it went on.
    Renewed(Attempt),
    /// A read of a Claude home's resets alone.
    Resets(Attempt),
}

impl From<Attempt> for Done {
    fn from(attempt: Attempt) -> Self {
        Self::Attempt(attempt)
    }
}

impl From<ClaudeAttempt> for Done {
    fn from(attempt: ClaudeAttempt) -> Self {
        Self::Claude(Box::new(attempt))
    }
}

/// What an attempt of a Claude home found of its usage and of its resets,
/// each when it found something to show, and what it does to how the home
/// is asked.
#[derive(Debug)]
struct ClaudeAttempt {
    usage: Option<Attempt>,
    resets: Option<Attempt>,
    turn: Turn,
}

/// The sign-in a check saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seen {
    generation: Generation,
    account: Account,
    /// When the generation began after a switch, 0 for the first one.
    since_ms: u64,
}

/// A service turned a request away for now.
#[derive(Clone, Copy, Debug)]
struct Refusal {
    seen: TurnedAway,
    /// The wait it asked for, when it said one.
    retry_after: Option<Duration>,
    words: &'static Words,
}

impl Refusal {
    /// What the service did.
    fn said(&self) -> &'static str {
        self.words.turned_away(self.seen)
    }

    /// How long no request goes after it, the `in_a_row`th refusal without
    /// an answer between: the wait it asked for when it said one, else
    /// [`REFUSED_WAIT`] doubled with each refusal in a row; at most an hour,
    /// and `jitter`, a share up to [`JITTER_MAX`], more.
    fn wait(&self, in_a_row: u32, jitter: f64) -> Duration {
        self.retry_after
            .unwrap_or_else(|| REFUSED_WAIT.saturating_mul(1 << in_a_row.saturating_sub(1).min(8)))
            .min(crate::http::RETRY_AFTER_MAX)
            .mul_f64(1.0 + jitter.clamp(0.0, JITTER_MAX))
    }
}

/// Why a finished attempt left its slot without a new answer, as the row
/// says it.
#[derive(Debug)]
enum Fault {
    /// The sign-in could not be read, or names its account but cannot be
    /// used.
    SignIn(String),
    /// The attempt read another sign-in than the check saw.
    Changed,
    /// The provider or its program answered signed out for a home whose
    /// sign-in names an account.
    SignedOut(&'static str),
    /// TTAM proved the credential to be another account's or another
    /// organization's.
    Disowned(&'static str),
    /// A request made with the sign-in seen failed, in the reader's words.
    Query(Failure, &'static Words),
    /// The service turned the request away for now.
    Refused(&'static str),
    /// No answer came, for a reason that says nothing of whose sign-in was
    /// used or whether it is accepted.
    Failed(String),
}

impl Fault {
    /// Whether it is evidence that the reading shown is not this home's
    /// account's. Such a fault ends the liveness of what the slot shows
    /// until an answer comes; any other only says why TTAM could not ask
    /// again, so a reading under [`LIVE_FOR`] old stays live, and silent.
    /// A rejection is such evidence where TTAM's own request is the only
    /// source; Claude's usage service's 401 is not a fault at all, but a
    /// renewal.
    fn questions_reading(&self) -> bool {
        match self {
            Self::Changed | Self::SignedOut(_) | Self::Disowned(_) => true,
            Self::Query(failure, _) => match failure {
                Failure::Rejected => true,
                Failure::SignInUnreadable
                | Failure::NotReadHere(_)
                | Failure::Unreachable
                | Failure::Forbidden
                | Failure::Refused { .. }
                | Failure::Status
                | Failure::Answer
                | Failure::NoWindows
                | Failure::Cancelled => false,
            },
            Self::SignIn(_) | Self::Refused(_) | Self::Failed(_) => false,
        }
    }

    /// What the row says.
    fn said(self) -> String {
        match self {
            Self::SignIn(why) | Self::Failed(why) => why,
            Self::Changed => SIGN_IN_CHANGED.into(),
            Self::SignedOut(why) | Self::Disowned(why) | Self::Refused(why) => why.into(),
            Self::Query(failure, words) => words.failure(failure).into(),
        }
    }
}

/// What [`transition`] found beside what it did to its fact.
#[derive(Debug, Default)]
struct Next {
    /// The attempt saw another sign-in than the check: the home's sign-in
    /// is read again, also when it looks unchanged, before anything is
    /// shown as live.
    read_again: bool,
    /// The service answered a request made with the sign-in seen.
    answered: bool,
    /// The service turned a request made with the sign-in seen away.
    refused: Option<Refusal>,
}

/// The one place that decides what a finished attempt does to one `fact` of
/// its slot, which saw `seen` at its latest check, for that sign-in.
/// `unread`: a check could not read the sign-in while it was out. What it
/// read is dated by `at`, when the pass that started it began.
///
/// It keeps this rule: what an attempt found with another sign-in than the
/// one the row names is never taken. An attempt that found no answer says
/// why beside the reading kept from before, which keeps its own time; after
/// a [`Fault`] that questions that reading nothing is live until an answer
/// comes, and after any other it is live while [`AccountReading::resolve`]
/// says so.
fn transition(seen: Seen, unread: bool, fact: &mut Fact, at: Instant, attempt: Attempt) -> Next {
    let mut next = Next::default();
    match attempt {
        Attempt::Failed(error) => fact.failed(Fault::Failed(error)),
        Attempt::Provider(Answer::Unavailable {
            signed_out: true, ..
        }) if matches!(seen.account, Account::Named(_)) => {
            fact.failed(Fault::SignedOut(SIGNED_OUT_CONTRADICTED))
        }
        // The provider may not have read the file at all, for example while
        // another process held it: a failed refresh.
        Attempt::Provider(Answer::Unavailable {
            signed_out: true, ..
        }) if unread => fact.failed(Fault::Failed(SIGNED_OUT_UNREAD.into())),
        Attempt::Provider(answer) => fact.answered(answer, at),
        Attempt::Asked {
            account,
            result,
            words,
        } if Account::Named(account) == seen.account => match result {
            Ok(answer) => {
                fact.answered(answer, at);
                next.answered = true;
            }
            Err(why) => fact.failed(Fault::Query(why, words)),
        },
        // A sign-in replaced with its stamp kept is noticed only by a read
        // after the request, and is a new generation that does not wait.
        // The service was reached, so the failures in a row end: the
        // refusal has its own wait.
        Attempt::Refused { account, refusal } if Account::Named(account) == seen.account => {
            fact.failed(Fault::Refused(refusal.said()));
            fact.failures = 0;
            next.refused = Some(refusal);
            next.read_again = true;
        }
        Attempt::Read {
            account,
            why,
            words,
        } if account == seen.account => match why {
            NotAsked::Unavailable(why) => fact.decided(
                Answer::unavailable(words.unavailable(why), None, now_ms()),
                at,
            ),
            NotAsked::Expired => fact.unusable(Unusable::Expired, words.expired),
            NotAsked::Unnamed => fact.unusable(Unusable::Unnamed, words.unnamed),
            NotAsked::Damaged => fact.failed(Fault::SignIn(words.sign_in_unreadable.into())),
            NotAsked::Other => {
                fact.failed(Fault::Changed);
                next.read_again = true;
            }
        },
        Attempt::Asked { .. } | Attempt::Read { .. } | Attempt::Refused { .. } => {
            fact.failed(Fault::Changed);
            next.read_again = true;
        }
        Attempt::Unreadable(error) => {
            fact.failed(Fault::SignIn(error));
            next.read_again = true;
        }
        Attempt::Disowned(why) => fact.failed(Fault::Disowned(why)),
        Attempt::Unusable(why, reason) => fact.unusable(why, reason),
    }
    next
}

struct Slot {
    provider: Provider,
    home: Home,
    /// A Claude home whose saved sign-in TTAM may read: asked by request
    /// first, and its usage resets are a fact of their own beside its usage.
    routed: bool,
    /// `programs` is on for the provider.
    program: bool,
    /// The sign-in of the home that `state` and the passive row shown are
    /// for: the one the latest successful check saw.
    seen: Option<Seen>,
    /// Why the latest check could not say which account is signed in.
    unknown: Option<Unknown>,
    /// What of the Claude home's own settings overrides its saved sign-in, as
    /// the latest check found. Kept here too: the settings can change during
    /// a pass that polls again with the passive rows it began with.
    overridden: Option<&'static str>,
    /// What the latest poll's pass saw of the home's directory.
    presence: Presence,
    /// A check could not read the sign-in while the query in `task` or
    /// `finished` was out. The provider may not have read it either.
    unread: bool,
    /// What is known for `seen`. Replaced as a whole when it changes.
    state: State,
    /// The running query, for the generation it was started for.
    task: Option<Task>,
    /// A finished attempt, for the generation it was started for, with when
    /// the pass that started it began, until a check can say whether that
    /// generation is still the home's.
    finished: Option<(Generation, Instant, Done)>,
    /// Until when the home's passive reading of `seen` keeps its usage
    /// fresh, on the steady clock, as the latest poll found it (see
    /// [`passive_fresh_until`]).
    passive_fresh_until: Option<Instant>,
    /// When the pass began whose attempt last started Antigravity to renew
    /// the home's sign-in, whoever is signed in.
    renewed: Option<Instant>,
    /// Until when the home is active, on the steady clock: [`ACTIVE_FOR`]
    /// after the latest poll that was told a session works in it.
    active_until: Option<Instant>,
}

/// How the newest refresh of a fact ended, when it ended without an answer.
/// The answer before stays, with its own time.
#[derive(Debug)]
enum Ended {
    /// The home's saved sign-in cannot be used, so nothing was asked. Not a
    /// failure: only the provider's own tool changes it.
    Unusable {
        why: Unusable,
        /// Why, as the row says it.
        reason: &'static str,
    },
    /// No answer came: why, as the row says it.
    Failed(String),
}

/// What a slot knows of one fact of its home for the sign-in seen: its
/// usage, or a Claude account's usage resets.
#[derive(Debug, Default)]
struct Fact {
    /// The provider's newest answer.
    answer: Option<Answer>,
    /// `None` when the newest refresh ended in `answer`.
    ended: Option<Ended>,
    /// On the steady clock, so a change of the wall clock neither stalls
    /// nor floods the queries.
    last_attempt: Option<Instant>,
    failures: u32,
    /// When `u` asked for it, until an attempt for it starts or, of the
    /// resets, one brings them.
    requested: Option<Instant>,
    /// Due from then on, whatever the wait: an attempt asked for the next,
    /// or the service turned it away until then.
    soon: Option<Instant>,
    /// When the reading in `answer` was taken.
    read_at: Option<Instant>,
    /// A fault since the latest answer questions the reading shown (see
    /// [`Fault::questions_reading`]): nothing the slot shows is live until
    /// the provider answers.
    unsure: bool,
}

impl Fact {
    /// Take a query's answer for this generation, taken at `at`.
    fn answered(&mut self, answer: Answer, at: Instant) {
        if matches!(answer, Answer::Reading(_)) {
            self.read_at = Some(at);
        }
        self.answer = Some(answer);
        self.ended = None;
        self.unsure = false;
        self.failures = 0;
    }

    /// Take what TTAM found of the sign-in without asking, as an answer:
    /// only an answer of the provider ends a doubt.
    fn decided(&mut self, answer: Answer, at: Instant) {
        let unsure = self.unsure;
        self.answered(answer, at);
        self.unsure = unsure;
    }

    /// The home's saved sign-in was found unusable, as `reason` says, so
    /// nothing was asked.
    fn unusable(&mut self, why: Unusable, reason: &'static str) {
        self.ended = Some(Ended::Unusable { why, reason });
        self.failures = 0;
    }

    fn failed(&mut self, fault: Fault) {
        self.unsure |= fault.questions_reading();
        self.ended = Some(Ended::Failed(fault.said()));
        self.failures = self.failures.saturating_add(1);
    }

    /// When the wait since its latest attempt ends, `None` before the
    /// first: `cadence` while it answers, doubled with each failure in a
    /// row, and a long one after an answer that it has nothing to read.
    fn waited(&self, cadence: u64) -> Option<Instant> {
        let wait = match self.answer {
            Some(Answer::Unavailable { .. }) if self.ended.is_none() => UNAVAILABLE_RECHECK_MS,
            _ => (cadence << self.failures.min(8)).min(BACKOFF_MAX_MS.max(cadence)),
        };
        self.last_attempt
            .map(|last| last + Duration::from_millis(wait))
    }
}

#[derive(Debug, Default)]
struct State {
    usage: Fact,
    unbilled_profile_ms: Option<u64>,
    /// A routed home's usage resets: read with its usage in web mode, and
    /// on their own otherwise.
    resets: Fact,
    /// Refusals without an answer of the service between.
    refusals: u32,
    /// The service turned the newest request away: none goes before this,
    /// also on `u`, on the steady clock, and the row names it on the wall
    /// clock. Over once the next request starts.
    held_until: Option<Moment>,
    /// When a check first saw this sign-in: a slot not yet asked for it has
    /// waited since then.
    seen_at: Option<Instant>,
    /// How a routed home is asked.
    mode: Mode,
}

impl State {
    /// Preserve the provider's retry wait even when a profile update
    /// invalidates the last successful answers.
    fn apply_profile(&mut self, profile: Option<u64>) {
        self.unbilled_profile_ms = profile;
        let Some(since) = profile else { return };
        for fact in [&mut self.usage, &mut self.resets] {
            let at = match &fact.answer {
                Some(Answer::Reading(reading)) => reading.row.observed_at_ms,
                Some(Answer::Resets(resets)) => Some(resets.observed_at_ms),
                Some(Answer::Unavailable { at_ms, .. }) => Some(*at_ms),
                None => continue,
            };
            if at < Some(since) {
                fact.answer = None;
                fact.read_at = None;
            }
        }
    }

    /// Take what an attempt asked for `asked` found of the usage and of the
    /// resets, each `None` where it found nothing to show. `at`: when the
    /// pass that started it began. A refusal taken at `taken` waits from
    /// then, with a share of `jitter` more. Returns whether the home's
    /// sign-in is read again.
    #[allow(clippy::too_many_arguments)]
    fn take(
        &mut self,
        seen: Seen,
        unread: bool,
        asked: Generation,
        at: Instant,
        usage: Option<Attempt>,
        resets: Option<Attempt>,
        taken: Moment,
        jitter: fn() -> f64,
    ) -> bool {
        if asked != seen.generation {
            // For a sign-in a check has seen replaced since, whose state went
            // with it.
            return false;
        }
        if resets.is_some() {
            self.resets.last_attempt = Some(at);
            self.resets.requested = None;
            self.resets.soon = None;
        }
        let (mut read_again, mut held) = (false, None);
        let mut answered = usage.is_some() || resets.is_some();
        for (fact, attempt) in [(&mut self.usage, usage), (&mut self.resets, resets)] {
            let Some(attempt) = attempt else {
                continue;
            };
            let next = transition(seen, unread, fact, at, attempt);
            read_again |= next.read_again;
            answered &= next.answered;
            // The halves of one refused answer are one refusal, whose wait
            // runs from when it is taken. A fact it turned away is due once
            // the wait is over.
            if let Some(refusal) = next.refused {
                let until: Moment = *held.get_or_insert_with(|| {
                    self.refusals = self.refusals.saturating_add(1);
                    let wait = refusal.wait(self.refusals, jitter());
                    Moment {
                        at: taken.at + wait,
                        at_ms: taken.at_ms.saturating_add(wait.as_millis() as u64),
                    }
                });
                fact.soon = Some(until.at);
            }
        }
        // The refusals in a row end with an answer of every fact asked.
        match held {
            Some(until) => self.held_until = Some(until),
            None if answered => self.refusals = 0,
            None => {}
        }
        read_again
    }

    /// Whether a refusal holds every request at `at`.
    fn holds(&self, at: Instant) -> bool {
        self.held_until.is_some_and(|until| at < until.at)
    }
}

impl Slot {
    fn new(provider: Provider, home: Home, routed: bool, program: bool) -> Self {
        Self {
            provider,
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
    fn programs(&self) -> bool {
        self.no_program().is_none()
    }

    /// Why TTAM may not start the provider's program in the home, if so.
    fn no_program(&self) -> Option<NoProgram> {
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
    fn on(&self) -> On {
        let program = self.provider.spec().executable.is_some();
        On {
            request: self.routed || !program,
            program: program && self.programs(),
        }
    }

    /// Move the result of a query that has finished to `finished`.
    fn reap(&mut self) {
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
    /// sign-in of `generation`, by the pass that began at `at`.
    fn start(
        &mut self,
        at: Instant,
        generation: Generation,
        work: Work,
        cancel: Arc<AtomicBool>,
        job: Box<dyn FnOnce() -> Done + Send>,
    ) {
        let (sender, receiver) = mpsc::channel();
        match thread::Builder::new()
            .name("ttam-account-usage".into())
            .spawn(move || {
                let _ = sender.send(job());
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
    fn due_at(&self) -> Option<Instant> {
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
    fn usage_due(&self) -> Option<Instant> {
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
    fn resets_due(&self) -> Option<Instant> {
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
    fn since(&self) -> Option<Instant> {
        let due = self.due_at().or(self.state.seen_at)?;
        let requested = [self.state.usage.requested, self.state.resets.requested];
        Some(requested.into_iter().flatten().fold(due, Instant::min))
    }

    /// Record what a check of the home's sign-in said at `at`. Another
    /// sign-in forgets what the one before answered, and is asked again. A
    /// running query is cancelled, and what it found is not taken for the
    /// new one.
    fn checked(&mut self, sign_in: SignIn, at: Instant) {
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
    fn unseen(&self) -> Option<String> {
        if self.presence == Presence::Unknown {
            return Some(crate::account_usage::UNKNOWN_HOME.into());
        }
        self.unknown.map(|why| why.why().to_owned())
    }

    /// Forget the sign-in seen and what it answered, and cancel its query.
    fn forget(&mut self) {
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
    fn show(&self, passive: Option<&AccountReading>, at: Instant, now_ms: u64) -> AccountReading {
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

/// A share of a wait from 0 to [`JITTER_MAX`], at random.
fn jitter() -> f64 {
    getrandom::u32().map_or(0.0, |random| {
        f64::from(random) / f64::from(u32::MAX) * JITTER_MAX
    })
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

/// What admitting a slot sets running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    /// A process of the provider's own program, which holds the whole
    /// program in memory: a queued poll runs one at a time.
    Process,
    /// A request TTAM makes itself, which holds no process.
    Request,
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

/// Exit the process now, with every account query process it started and
/// their descendants, whatever the queries are doing. On Windows they are
/// born in the job this process joins before its first query, which the
/// system ends as the process exits. On Unix their process groups are ended
/// first, as [`groups`] says.
pub fn exit(code: i32) -> ! {
    #[cfg(unix)]
    groups::end_all();
    std::process::exit(code)
}

struct Task {
    /// The home it asks for, by provider and label.
    home: (Provider, String),
    /// When the pass that started it began, on the steady clock.
    started: Instant,
    generation: Generation,
    work: Work,
    cancel: Arc<AtomicBool>,
    receiver: mpsc::Receiver<Done>,
    worker: JoinHandle<()>,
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
    /// reading gets its own. A finished query is weighed by [`transition`]
    /// only once a check made in the same poll could read the home's
    /// sign-in, and no query starts while it cannot or the home's directory
    /// is not there, as `looks`, the pass's looks at the homes, says. A home
    /// that could not be looked at is held as it is: its sign-in is not
    /// checked, a share that fails reporting the file as missing, and what
    /// was shown is kept, not live, until a pass looks at it again. Of a
    /// home that is gone nothing is read or kept. A home's sign-in is
    /// checked once per poll, and read again once when an attempt saw
    /// another one. `starts` says which queries may start, and `admission`
    /// how many of them start in this poll; an in-flight query is never
    /// doubled. `working` names the homes in which a session works now.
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

/// What a provider whose executable writes `lines` answers, read at `at`.
#[cfg(test)]
fn scripted(child: Executable, home: &Home, lines: &[String], at: fn() -> u64) -> Attempt {
    let mut exchange = match child {
        Executable::Codex => Exchange::Codex {
            home,
            expected: 0,
            plan: None,
        },
        Executable::Claude => Exchange::Claude {
            home,
            usage_sent: false,
            plan: None,
        },
    };
    for line in lines {
        match exchange.line(line.as_bytes(), at()) {
            Ok(Step::Done(answer)) => return Attempt::Provider(answer),
            Ok(Step::Skip | Step::Send(_)) => {}
            Err(error) => return Attempt::Failed(error),
        }
    }
    Attempt::Failed("Account server closed before the account query completed.".into())
}

#[cfg(test)]
impl LiveUsageService {
    /// A service that asks `homes` as `queries` say: Claude and Codex
    /// through the lines their executables would write, as `lines` gives
    /// them for a provider and a home, every other provider through the
    /// transport `endpoint` gives it, all at the time `at` gives, and a
    /// refusal waits what the service asks, without jitter.
    pub(crate) fn scripted(
        user_home: Option<PathBuf>,
        homes: PerProvider<Vec<Home>>,
        queries: &PerProvider<LiveQuery>,
        lines: Lines,
        at: fn() -> u64,
        endpoint: impl Fn(Provider) -> Box<dyn crate::http::Transport>,
    ) -> Self {
        let mut service = Self::new(user_home, homes, queries);
        service.clock = at;
        service.jitter = || 0.0;
        if service.claude.is_some() {
            service.claude = Some(Arc::new(
                ClaudeReader::with_transport(endpoint(Provider::Claude)).on_clock(at),
            ));
        }
        for (provider, source) in service.sources.iter_mut() {
            if source.is_some() {
                *source = Some(Ok(
                    match Reader::through(provider, || endpoint(provider), at) {
                        Ok(reader) => Source::Reader(reader),
                        Err(child) => Source::Script {
                            child,
                            lines: Arc::clone(&lines),
                            at,
                        },
                    },
                ));
            }
        }
        service
    }

    /// Wait until every running query has delivered its result, which the
    /// next poll takes, as a poll a while after the queries started would.
    pub(crate) fn settle(&self) {
        let began = Instant::now();
        for task in self.tasks() {
            while !task.worker.is_finished() {
                assert!(
                    began.elapsed() < Duration::from_secs(60),
                    "a usage query worker did not end within a minute"
                );
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// The IDs of the homes that hold a slot, each once, in slot order.
    pub(crate) fn slot_homes(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for slot in &self.slots {
            let id = slot.home.id(slot.provider);
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    /// This service with the queries of Claude and Codex, where it queries
    /// them, run by the synthetic fixture `mode` of the tests below.
    pub(crate) fn mocked(mut self, mode: &str) -> Self {
        for provider in [Provider::Claude, Provider::Codex] {
            if self.sources[provider].is_some() {
                self.sources[provider] = Some(Ok(Source::Child(tests::mock_launcher(mode))));
            }
        }
        self.timeout = Duration::from_secs(4);
        self
    }
}

pub(crate) const CODEX_LIVE_SOURCE: &str = "live Codex app-server account query";
pub(crate) const CLAUDE_LIVE_SOURCE: &str = "live Claude Code usage query";
pub(crate) const CLAUDE_LIVE_NOTE: &str = "Queried now. Claude Code can answer from its own cache: under a minute old, or older when its fetch fails.";
/// The note of a reading kept after the latest attempt failed.
const FAILED_NOTE: &str = "Live refresh failed; retaining the timestamped previous reading.";
/// The note of a reading kept while the home or its sign-in cannot be read,
/// which the row's error says.
const UNSEEN_NOTE: &str = "Retaining the timestamped previous reading.";
/// The note of a reading of TTAM's own once it is not live, when nothing
/// failed: it is five minutes old, or dated after the time it is
/// shown at once the wall clock stepped back.
const STALE_NOTE: &str = "Retaining the timestamped previous reading until TTAM asks again.";

fn source_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "Claude Code usage query",
        Provider::Codex => "Codex app-server account query",
        Provider::Antigravity => "Antigravity quota summary",
        Provider::Cursor => "Cursor period usage",
        Provider::Grok => "Grok billing",
    }
}

fn empty(provider: Provider, home: &Home) -> AccountUsage {
    AccountUsage {
        provider,
        home_id: home.id(provider),
        profile: home.label.clone(),
        same_account: None,
        plan: None,
        windows: Vec::new(),
        observed_at_ms: None,
        source: source_name(provider).into(),
        note: Some("No successful live account reading yet.".into()),
        status: AccountStatus::default(),
        reset_credits: None,
        sign_in: None,
    }
}

/// Never `--bare`: it turns off the OAuth sign-in this query depends on.
const CLAUDE_ARGS: &[&str] = &[
    "--print",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--no-session-persistence",
    "--settings",
    r#"{"disableAllHooks":true}"#,
    "--setting-sources=",
    "--strict-mcp-config",
    "--mcp-config",
    r#"{"mcpServers":{}}"#,
    "--tools",
    "",
    "--no-chrome",
];
const CODEX_ARGS: &[&str] = &["app-server", "--listen", "stdio://"];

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

fn resolve_launcher(
    child: Executable,
    explicit: Option<&Path>,
    user_home: Option<&Path>,
) -> Result<Launcher, String> {
    let provider = child.provider();
    // Claude's native installer location, when PATH does not have it.
    let (args, installed) = match child {
        Executable::Claude => (
            CLAUDE_ARGS,
            Some(if cfg!(windows) {
                "claude.exe"
            } else {
                "claude"
            }),
        ),
        Executable::Codex => (CODEX_ARGS, None),
    };
    let program = if let Some(path) = explicit {
        resolve_candidate(Some(child), path).or_else(|| {
            (path.components().count() == 1)
                .then(|| find_on_path(Some(child), path.as_os_str()))
                .flatten()
        })
    } else {
        provider.spec().executable.and_then(|name| {
            find_on_path(Some(child), std::ffi::OsStr::new(name)).or_else(|| {
                resolve_candidate(Some(child), &user_home?.join(".local/bin").join(installed?))
            })
        })
    };
    program
        .map(|program| Launcher {
            child,
            program,
            args: args.iter().map(OsString::from).collect(),
            #[cfg(test)]
            mock: None,
            #[cfg(test)]
            inherit: Vec::new(),
        })
        .ok_or_else(|| {
            let (product, id) = (provider.spec().product, provider.id());
            format!(
                "{product} executable was not found. Name the native {product} executable with binary in [{id}] or --binary {id}=PATH."
            )
        })
}

/// The executable `name` on PATH. `child`: the provider whose npm shim is
/// followed to its native binary; `None` follows none.
fn find_on_path(child: Option<Executable>, name: &std::ffi::OsStr) -> Option<PathBuf> {
    for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).take(128)
    {
        // Do not execute a current-directory binary accidentally.
        if directory.as_os_str().is_empty() || !directory.is_absolute() {
            continue;
        }
        #[cfg(windows)]
        for extension in ["exe", "cmd", "ps1"] {
            let mut path = directory.join(name);
            if path.extension().is_none() {
                path.set_extension(extension);
            }
            if let Some(program) = resolve_candidate(child, &path) {
                return Some(program);
            }
        }
        #[cfg(not(windows))]
        if let Some(program) = resolve_candidate(child, &directory.join(name)) {
            return Some(program);
        }
    }
    None
}

fn resolve_candidate(child: Option<Executable>, path: &Path) -> Option<PathBuf> {
    reading(Subject::Folder(path.parent().unwrap_or(path)), || {
        resolve_in(child, path)
    })
}

#[cfg_attr(not(windows), allow(unused_variables))]
fn resolve_in(child: Option<Executable>, path: &Path) -> Option<PathBuf> {
    if !path.is_file() {
        return None;
    }
    #[cfg(windows)]
    {
        let extension = path.extension()?.to_string_lossy().to_ascii_lowercase();
        if extension == "cmd" || extension == "ps1" || extension == "js" {
            // npm shell shims are never passed to cmd.exe or PowerShell. Find
            // their packaged native binary in known layouts instead.
            return match child? {
                Executable::Claude => claude_npm_binary(path.parent()?),
                Executable::Codex => native_npm_binary(path.parent()?),
            };
        }
        if extension != "exe" {
            return None;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.metadata().ok()?.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    std::fs::canonicalize(path).ok()
}

/// The native executable an npm install of Claude Code ships beside its
/// shims. A JavaScript-only install is not run: set `binary` in `[claude]`.
#[cfg(windows)]
fn claude_npm_binary(directory: &Path) -> Option<PathBuf> {
    [
        directory.join("node_modules/@anthropic-ai/claude-code/bin/claude.exe"),
        directory.join("bin/claude.exe"),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
    .and_then(|candidate| std::fs::canonicalize(candidate).ok())
}

#[cfg(windows)]
fn native_npm_binary(directory: &Path) -> Option<PathBuf> {
    #[cfg(target_arch = "aarch64")]
    let (package, triple) = ("codex-win32-arm64", "aarch64-pc-windows-msvc");
    #[cfg(not(target_arch = "aarch64"))]
    let (package, triple) = ("codex-win32-x64", "x86_64-pc-windows-msvc");
    for base in [
        directory.join("node_modules/@openai/codex"),
        directory.join(".."),
        directory.to_path_buf(),
    ] {
        for vendor in [
            base.join(format!("node_modules/@openai/{package}/vendor/{triple}")),
            base.join(format!("vendor/{triple}")),
        ] {
            for layout in ["bin/codex.exe", "codex/codex.exe"] {
                let candidate = vendor.join(layout);
                if candidate.is_file() {
                    return std::fs::canonicalize(candidate).ok();
                }
            }
        }
    }
    None
}

enum PipeEvent {
    Line(Vec<u8>),
    Failed(&'static str),
    Eof,
}

/// No stderr content is retained. stdout is line- and aggregate-bounded before
/// deserialization, including unsolicited startup logs and notifications.
fn read_pipe(
    mut reader: impl Read,
    stdout: Option<Output>,
    sender: mpsc::SyncSender<PipeEvent>,
    stop: Arc<AtomicBool>,
) {
    let mut buffer = [0_u8; 4096];
    let mut line = Vec::new();
    let mut total = 0_usize;
    let limit = stdout.map_or(STDERR_BYTES, |output| output.stdout);
    let line_limit = stdout.map_or(0, |output| output.line);
    let stdout = stdout.is_some();
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match reader.read(&mut buffer) {
            Ok(0) => {
                if stdout {
                    if !line.is_empty() && sender.send(PipeEvent::Line(line)).is_err() {
                        return;
                    }
                    let _ = sender.send(PipeEvent::Eof);
                }
                return;
            }
            Ok(count) => {
                total += count;
                if total > limit {
                    let _ = sender.send(PipeEvent::Failed(
                        "Account server output exceeded the bounded read limit.",
                    ));
                    return;
                }
                if !stdout {
                    continue;
                }
                for byte in &buffer[..count] {
                    if *byte == b'\n' {
                        if sender
                            .send(PipeEvent::Line(std::mem::take(&mut line)))
                            .is_err()
                        {
                            return;
                        }
                    } else if line.len() >= line_limit {
                        let _ = sender.send(PipeEvent::Failed(
                            "Account server response exceeded the bounded line limit.",
                        ));
                        return;
                    } else {
                        line.push(*byte);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(3))
            }
            Err(_) => {
                let _ = sender.send(PipeEvent::Failed("Account server pipe could not be read."));
                return;
            }
        }
    }
}

#[derive(Deserialize)]
struct Response {
    id: Option<u64>,
    result: Option<ResponseResult>,
    error: Option<RpcError>,
    // Notification/server-request params, tokens and account email are ignored.
}
#[derive(Deserialize)]
struct RpcError {
    code: Option<i64>,
}
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ResponseResult {
    /// `Some(None)` for an explicit `null`: a home signed in to no account.
    /// `None` when the field is missing.
    #[serde(default, deserialize_with = "present")]
    account: Option<Option<CodexAccount>>,
    rate_limits: Option<CodexLimits>,
    /// One bucket per metered limit. `codex` is the account's own; the
    /// others are read as scoped windows. A malformed bucket is skipped.
    rate_limits_by_limit_id: Option<HashMap<String, Lenient<CodexLimits>>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexAccount {
    #[serde(rename = "type")]
    kind: String,
    plan_type: Option<String>,
}

fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// The reading of Codex's answer to `account/rateLimits/read`: one
/// record of every bucket. `plan` is the one `account/read` named, used
/// where the bucket names none.
fn codex_reading(
    home: &Home,
    mut result: ResponseResult,
    plan: Option<String>,
    at_ms: u64,
) -> Result<AccountReading, String> {
    let mut buckets = result.rate_limits_by_limit_id.take().unwrap_or_default();
    let limits = buckets
        .remove("codex")
        .and_then(Lenient::value)
        .or_else(|| {
            result
                .rate_limits
                .filter(|limits| limits.limit_id.as_deref().is_none_or(|id| id == "codex"))
        })
        .ok_or_else(|| "Account server returned no Codex rate-limit bucket.".to_owned())?;
    let mut others: Vec<(String, CodexLimits)> = buckets
        .into_iter()
        .filter_map(|(id, limits)| limits.value().map(|limits| (id, limits)))
        .collect();
    others.sort_by(|a, b| a.0.cmp(&b.0));
    let mut row = empty(Provider::Codex, home);
    row.plan = limits
        .plan_type
        .as_deref()
        .and_then(metadata_label)
        .or(plan);
    row.status.credits = limits.credits();
    row.observed_at_ms = Some(at_ms);
    row.source = CODEX_LIVE_SOURCE.into();
    row.note = None;
    let plan = row.plan.clone();
    let plan = plan.as_deref();
    let mut windows = limits.windows(None, plan, at_ms);
    row.status.limited = crate::model::limit_window(&mut windows, limits.limited());
    for (id, other) in &others {
        if let Some(scope) = other.scope(id) {
            windows.extend(other.windows(Some(scope), plan, at_ms));
        }
    }
    if windows.is_empty() && row.status.credits.is_none() && row.status.limited.is_none() {
        return Err("Account server returned no valid usage windows or credit state.".into());
    }
    let mut reading = AccountReading::new(row);
    reading.observe(at_ms, windows);
    Ok(reading)
}

const INITIALIZE: &[u8] = concat!(
    "{\"id\":0,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"ttam\",\"title\":\"TTAM\",\"version\":\"",
    env!("CARGO_PKG_VERSION"),
    "\"}}}\n"
)
.as_bytes();
const INITIALIZED: &[u8] = b"{\"method\":\"initialized\"}\n";
const ACCOUNT: &[u8] =
    b"{\"id\":1,\"method\":\"account/read\",\"params\":{\"refreshToken\":false}}\n";
const LIMITS: &[u8] = b"{\"id\":2,\"method\":\"account/rateLimits/read\"}\n";

// Control requests only. A `"type":"user"` message would start a model turn
// and is never sent. `skip_behaviors` keeps Claude Code from scanning local
// transcripts for its usage insights.
const CLAUDE_INITIALIZE: &[u8] = b"{\"type\":\"control_request\",\"request_id\":\"init\",\"request\":{\"subtype\":\"initialize\"}}\n";
const CLAUDE_USAGE: &[u8] = b"{\"type\":\"control_request\",\"request_id\":\"usage\",\"request\":{\"subtype\":\"get_usage\",\"skip_behaviors\":true}}\n";

const CLAUDE_UNAVAILABLE: &str = "This Claude account does not expose subscription usage limits.";
const SIGNED_OUT_CONTRADICTED: &str =
    "The provider found no signed-in account, but the home's sign-in file names one.";
const SIGNED_OUT_UNREAD: &str =
    "The provider found no signed-in account while the home's sign-in file could not be read.";
const SIGN_IN_CHANGED: &str =
    "The home's saved sign-in changed while it was asked, so its answer was not used.";

#[derive(Deserialize)]
struct ClaudeMessage {
    #[serde(rename = "type")]
    kind: Option<String>,
    response: Option<ClaudeReply>,
    // Every other stream message, and the account email, is ignored.
}
#[derive(Deserialize)]
struct ClaudeReply {
    subtype: Option<String>,
    request_id: Option<String>,
    response: Option<ClaudeBody>,
}
#[derive(Deserialize, Default)]
struct ClaudeBody {
    account: Option<ClaudeAccount>,
    rate_limits_available: Option<bool>,
    /// Read by [`claude_usage`], as every Claude usage answer is.
    rate_limits: Option<Box<serde_json::value::RawValue>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeAccount {
    subscription_type: Option<String>,
    api_provider: Option<String>,
}

fn claude_reading(
    home: &Home,
    body: ClaudeBody,
    plan: Option<String>,
    at_ms: u64,
) -> Result<Answer, String> {
    if body.rate_limits_available == Some(false) {
        return Ok(Answer::unavailable(CLAUDE_UNAVAILABLE, plan, at_ms));
    }
    let limits = body
        .rate_limits
        .ok_or("Claude Code returned no usage limits.")?;
    let mut reading = claude_usage(
        limits.get().as_bytes(),
        empty(Provider::Claude, home),
        at_ms,
    )
    .map_err(|_| "Claude Code's usage answer could not be read.")?
    .ok_or("Claude Code returned no valid usage windows.")?;
    let row = &mut reading.row;
    row.plan = plan;
    row.source = CLAUDE_LIVE_SOURCE.into();
    row.note = Some(CLAUDE_LIVE_NOTE.into());
    Ok(Answer::Reading(Box::new(reading)))
}

enum Step {
    Skip,
    Send(&'static [&'static [u8]]),
    Done(Answer),
}

/// One provider's request sequence. Only typed replies matching the request
/// that is outstanding are used; startup logging and notifications are
/// tolerated and count against the same byte budget.
enum Exchange<'a> {
    Codex {
        home: &'a Home,
        expected: u64,
        plan: Option<String>,
    },
    Claude {
        home: &'a Home,
        usage_sent: bool,
        plan: Option<String>,
    },
}

impl Exchange<'_> {
    fn first(&self) -> &'static [u8] {
        match self {
            Self::Codex { .. } => INITIALIZE,
            Self::Claude { .. } => CLAUDE_INITIALIZE,
        }
    }

    /// What the provider's output line `line`, read at `at_ms`, leads to.
    fn line(&mut self, line: &[u8], at_ms: u64) -> Result<Step, String> {
        match self {
            Self::Codex {
                home,
                expected,
                plan,
            } => {
                let Ok(response) = serde_json::from_slice::<Response>(line) else {
                    return Ok(Step::Skip);
                };
                if response.id != Some(*expected) {
                    return Ok(Step::Skip);
                }
                if let Some(error) = response.error {
                    return Err(error.code.map_or_else(
                        || "Account server rejected an account query.".into(),
                        |code| format!("Account server rejected an account query (code {code})."),
                    ));
                }
                let result = response
                    .result
                    .ok_or("Account server returned an incomplete response.")?;
                match *expected {
                    0 => {
                        *expected = 1;
                        Ok(Step::Send(&[INITIALIZED, ACCOUNT]))
                    }
                    1 => {
                        let account = result
                            .account
                            .ok_or("Account server returned an incomplete account reply.")?;
                        let Some(account) = account else {
                            let reason = "Codex home has no signed-in account.";
                            return Ok(Step::Done(Answer::signed_out(reason, at_ms)));
                        };
                        if !matches!(account.kind.as_str(), "chatgpt" | "chatgptAuthTokens") {
                            let reason = "This Codex account does not expose ChatGPT plan usage.";
                            return Ok(Step::Done(Answer::unavailable(reason, None, at_ms)));
                        }
                        *plan = account.plan_type.as_deref().and_then(metadata_label);
                        *expected = 2;
                        Ok(Step::Send(&[LIMITS]))
                    }
                    _ => Ok(Step::Done(Answer::Reading(Box::new(codex_reading(
                        home,
                        result,
                        plan.take(),
                        at_ms,
                    )?)))),
                }
            }
            Self::Claude {
                home,
                usage_sent,
                plan,
            } => {
                let Ok(message) = serde_json::from_slice::<ClaudeMessage>(line) else {
                    return Ok(Step::Skip);
                };
                let Some(reply) = message
                    .response
                    .filter(|_| message.kind.as_deref() == Some("control_response"))
                else {
                    return Ok(Step::Skip);
                };
                let expected = if *usage_sent { "usage" } else { "init" };
                if reply.request_id.as_deref() != Some(expected) {
                    return Ok(Step::Skip);
                }
                if reply.subtype.as_deref() != Some("success") {
                    return Err(if *usage_sent {
                        "Claude Code rejected the usage query. It may be signed out or too old to answer usage queries."
                    } else {
                        "Claude Code rejected the private usage session."
                    }
                    .into());
                }
                let body = reply.response.unwrap_or_default();
                if *usage_sent {
                    return claude_reading(home, body, plan.take(), at_ms).map(Step::Done);
                }
                if let Some(account) = body.account {
                    if account
                        .api_provider
                        .as_deref()
                        .is_some_and(|provider| provider != "firstParty")
                    {
                        return Ok(Step::Done(Answer::unavailable(
                            CLAUDE_UNAVAILABLE,
                            None,
                            at_ms,
                        )));
                    }
                    *plan = account
                        .subscription_type
                        .as_deref()
                        .and_then(metadata_label);
                }
                *usage_sent = true;
                Ok(Step::Send(&[CLAUDE_USAGE]))
            }
        }
    }
}

/// The attempt of a query that read a home's saved sign-in itself, said in
/// the reader's `words`, with what the provider answered read as `answer`
/// says.
fn endpoint_attempt<R>(
    words: &'static Words,
    query: Query<R>,
    answer: impl FnOnce(R) -> Answer,
) -> Attempt {
    match query {
        Query::Asked(account, Err(Failure::Refused { seen, retry_after })) => Attempt::Refused {
            account,
            refusal: Refusal {
                seen,
                retry_after,
                words,
            },
        },
        Query::Asked(account, result) => Attempt::Asked {
            account,
            result: result.map(answer),
            words,
        },
        Query::NotAsked(account, why) => Attempt::Read {
            account,
            why,
            words,
        },
        Query::Unreadable(Failure::NotReadHere(unread)) => {
            Attempt::Unusable(Unusable::NotReadHere, words.unread(unread))
        }
        Query::Unreadable(why) => Attempt::Unreadable(words.failure(why).into()),
    }
}

/// A query of a home's usage, run by the provider's own executable. Its
/// `ready` is asked last before the executable starts, and nothing starts
/// where it says no.
type Run = Box<dyn FnOnce(Ready<'_>, crate::http::Cancel<'_>) -> Result<Attempt, Unstarted> + Send>;

type Ready<'a> = &'a mut dyn FnMut() -> bool;

/// Why a query started no executable.
#[derive(Debug)]
enum Unstarted {
    /// Its `ready` said no.
    NotReady,
    Failed(String),
}

impl Unstarted {
    /// The attempt of a query whose `ready` cannot say no.
    fn attempt(self) -> Attempt {
        match self {
            Self::NotReady => Attempt::Failed(NOT_STARTED.into()),
            Self::Failed(error) => Attempt::Failed(error),
        }
    }
}

/// Ask the provider program for usage, rejecting answers it may have
/// cached before `since_ms`. A renewal ignores the answer entirely.
fn launcher_query(
    launcher: &Launcher,
    provider: Provider,
    home: &Home,
    since_ms: u64,
    sign_ins: &SignIns,
    timeout: Duration,
    renewal: bool,
) -> Run {
    let home = home.clone();
    let launcher = launcher.clone();
    let config_dir = sign_ins.claude_config_dir(&home);
    // Claude Code may silently reuse a reading from the previous plan or sign-in.
    let switched = (provider == Provider::Claude && since_ms > 0 && !renewal)
        .then(|| sign_ins.claude_account_file(&home));
    Box::new(move |ready: Ready<'_>, cancel: crate::http::Cancel<'_>| {
        let cached_before = || {
            switched.as_ref().is_some_and(|file| {
                file.as_deref()
                    .and_then(|file| crate::account_usage::claude_cache_before(file, since_ms))
                    != Some(false)
            })
        };
        // Looked at before the query starts, since a reading saved while it
        // runs, by it or by another session, hides the one it answered from,
        // and again once it ended, since the file may have held none at the
        // first look and one when Claude Code read it.
        let before = cached_before();
        Ok(
            match query(&home, &config_dir, &launcher, timeout, cancel, ready)? {
                Ok(Answer::Reading(_)) if before || cached_before() => {
                    Attempt::Failed(CACHED_BEFORE.into())
                }
                Ok(answer) => Attempt::Provider(answer),
                Err(error) => Attempt::Failed(error),
            },
        )
    })
}

/// Why TTAM may not start a provider's program in a home.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoProgram {
    /// `programs` is off for the provider.
    Off,
    /// The home was found only from a running process, and may be another
    /// program's scratch folder that the program would write to.
    Found,
}

/// What the row says of a home that only the provider's program could ask,
/// which `why` keeps from starting.
fn not_started(provider: Provider, why: NoProgram) -> String {
    match why {
        NoProgram::Off => format!(
            "{} is not started: provider programs are turned off.",
            provider.spec().product
        ),
        NoProgram::Found => found_only(provider),
    }
}

/// Why a home found only from a running process, which may be another
/// program's scratch folder, is not asked through `provider`'s program, and
/// how the user has it asked.
fn found_only(provider: Provider) -> String {
    format!(
        "{} is not started in a home TTAM found only from a running process. Add the home with {} to have its usage asked.",
        provider.spec().product,
        crate::homes::how_to_add(provider),
    )
}

/// Whether Claude Code, started by `launcher`, fetches nothing, so renews
/// no sign-in: it answers from its cache under this variable.
fn offline(launcher: &Launcher) -> bool {
    const NAME: &str = "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC";
    #[cfg(test)]
    if launcher
        .inherit
        .iter()
        .any(|(name, value)| name == NAME && !value.is_empty())
    {
        return true;
    }
    #[cfg(not(test))]
    let _ = launcher;
    std::env::var_os(NAME).is_some_and(|value| !value.is_empty())
}

/// The attempt of a Claude home that Claude Code answered.
fn claude_child(attempt: Attempt) -> Done {
    ClaudeAttempt {
        usage: Some(attempt),
        resets: None,
        turn: Turn::Child,
    }
    .into()
}

/// The attempt of a Claude home that asked Claude's usage service, or found
/// that it may not, where Claude Code may be started unless `no_program`.
fn web_attempt(web: crate::claude_usage::Web, no_program: Option<NoProgram>) -> Done {
    use crate::claude_usage::{OTHER_ACCOUNT, OTHER_ORGANIZATION, RESETS, WORDS};
    let crate::claude_usage::Web {
        outcome,
        proof,
        reached,
    } = web;
    let disowned = |why| (Some(Attempt::Disowned(why)), Some(Attempt::Disowned(why)));
    let ((usage, resets), turn) = match outcome {
        // The reading before is kept until Claude Code answers.
        Outcome::Child => (
            (
                no_program
                    .is_none()
                    .then(|| Attempt::Failed(TO_CHILD.into())),
                None,
            ),
            Turn::ToChild,
        ),
        Outcome::Renew(account, token) => {
            let expired = |words| match no_program {
                None => Attempt::Read {
                    account: Account::Named(account),
                    why: NotAsked::Expired,
                    words,
                },
                Some(NoProgram::Found) => Attempt::Unusable(Unusable::Expired, FOUND_EXPIRED),
                Some(NoProgram::Off) => Attempt::Unusable(Unusable::Expired, OFF_EXPIRED),
            };
            (
                (Some(expired(&WORDS)), Some(expired(&RESETS))),
                Turn::Renew { reached, token },
            )
        }
        Outcome::OtherAccount => (disowned(OTHER_ACCOUNT), Turn::Web { proof, reached }),
        Outcome::OtherOrganization => (disowned(OTHER_ORGANIZATION), Turn::Web { proof, reached }),
        Outcome::Query(query) => {
            let (usage, resets) = halves(query);
            (
                (
                    Some(endpoint_attempt(&WORDS, usage, |reading| {
                        Answer::Reading(reading)
                    })),
                    Some(endpoint_attempt(&RESETS, resets, resets_answer)),
                ),
                Turn::Web { proof, reached },
            )
        }
    };
    ClaudeAttempt {
        usage,
        resets,
        turn,
    }
    .into()
}

/// `query` as two queries, one for each half of its answer.
fn halves(query: Query<Halves>) -> (Query<Box<AccountReading>>, Query<Found>) {
    match query {
        Query::Unreadable(why) => (Query::Unreadable(why), Query::Unreadable(why)),
        Query::Asked(account, Ok(Halves { usage, resets })) => {
            (Query::Asked(account, usage), Query::Asked(account, resets))
        }
        Query::Asked(account, Err(why)) => (
            Query::Asked(account, Err(why)),
            Query::Asked(account, Err(why)),
        ),
        Query::NotAsked(account, why) => {
            (Query::NotAsked(account, why), Query::NotAsked(account, why))
        }
    }
}

/// Start Claude Code by `child` only to renew `token`, the token of the
/// account `expected` that the sign-in saved in `place` held, expired or
/// rejected: it renews it when it asks its usage. Its answer is not used.
/// It starts only while a read of the sign-in, the last thing before the
/// start, finds that token of that account. Anything else starts nothing and
/// is handed to a web attempt, which proves another token before it asks
/// with it and shows what the files hold as it does for any read. Not
/// renewed: the sign-in still holds that token once Claude Code ended, or
/// it could not be started.
fn renew(
    reader: &ClaudeReader,
    place: &crate::claude_sign_in::Place,
    child: Result<Run, String>,
    offline: bool,
    expected: Account,
    token: Fingerprint,
    cancel: crate::http::Cancel<'_>,
) -> Done {
    let holds = || reader.holds(place, expected, token, cancel);
    let not_renewed = |stamps: crate::claude_sign_in::Stamps| Turn::NotRenewed {
        credentials: stamps.credentials().cloned(),
    };
    let started = match child {
        Ok(child) => child(&mut || holds().is_some(), cancel).map(drop),
        Err(error) => Err(Unstarted::Failed(error)),
    };
    let (failed, turn) = match started {
        Err(Unstarted::NotReady) => (None, Turn::Replaced),
        _ if crate::http::cancelled(cancel) => (None, Turn::Child),
        Err(Unstarted::Failed(error)) => match holds() {
            Some(stamps) => (Some(error), not_renewed(stamps)),
            None => (None, Turn::Replaced),
        },
        Ok(()) => (None, holds().map_or(Turn::Replaced, not_renewed)),
    };
    let (usage, resets) = match (failed, &turn) {
        (Some(error), _) => (Some(Attempt::Failed(error)), None),
        (None, Turn::NotRenewed { .. }) => {
            let reason = if offline {
                crate::claude_usage::NOT_RENEWED_OFFLINE
            } else {
                crate::claude_usage::NOT_RENEWED
            };
            (
                Some(Attempt::Unusable(Unusable::Expired, reason)),
                Some(Attempt::Unusable(Unusable::Expired, reason)),
            )
        }
        _ => (None, None),
    };
    ClaudeAttempt {
        usage,
        resets,
        turn,
    }
    .into()
}

/// The stamp of the credentials file of the Claude home `home`, `Some(None)`
/// where it is absent: `None` where Claude Code may sign in with something
/// else, so there is nothing to compare.
fn credentials(sign_ins: &SignIns, home: &Home) -> Option<Option<Stamp>> {
    reading(Subject::SignIn(Provider::Claude, &home.label), || {
        credentials_in(&sign_ins.claude_place(home))
    })
}

/// [`credentials`] of the sign-in saved in `place`.
fn credentials_in(place: &crate::claude_sign_in::Place) -> Option<Option<Stamp>> {
    place
        .look()
        .ok()
        .map(|stamps| stamps.credentials().cloned())
}

/// The usage `reading` of `provider`'s `home`, said in its `words`.
fn usage_reading(
    provider: Provider,
    home: &Home,
    words: &Words,
    reading: crate::token_usage::Reading,
) -> AccountReading {
    let mut row = empty(provider, home);
    row.observed_at_ms = Some(reading.observed_at_ms);
    row.source = format!("live {}", source_name(provider));
    row.note = words.shares.map(Into::into);
    let mut answer = AccountReading::new(row);
    answer.observe(reading.observed_at_ms, reading.windows);
    answer
}

/// What a Claude account's resets answered.
fn resets_answer(found: Found) -> Answer {
    match found {
        Found::Resets(resets) => Answer::Resets(resets),
        Found::NotEligible { observed_at_ms } => {
            Answer::unavailable(crate::claude_usage::NOT_ELIGIBLE, None, observed_at_ms)
        }
    }
}

/// Start `launcher`'s executable for `home` once `ready` says yes, and read
/// its answer within `timeout`. `Err`: nothing was started.
fn query(
    home: &Home,
    claude_config_dir: &ClaudeConfigDir,
    launcher: &Launcher,
    timeout: Duration,
    cancel: crate::http::Cancel<'_>,
    ready: Ready<'_>,
) -> Result<Result<Answer, String>, Unstarted> {
    let started = Instant::now();
    if crate::http::cancelled(cancel) {
        return Err(Unstarted::Failed(CANCELLED.into()));
    }
    let mut command = Command::new(&launcher.program);
    #[cfg(test)]
    command.envs(launcher.inherit.iter().map(|(name, value)| (name, value)));
    command
        .args(&launcher.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Do not accidentally substitute credentials inherited from the monitor's
    // host environment for the identity managed by this home.
    let variable = launcher.child.home_variable();
    let (inherited, output, exchange, exit_grace) = match launcher.child {
        Executable::Codex => {
            command.current_dir(&home.path).env(variable, &home.path);
            (
                &[
                    "OPENAI_API_KEY",
                    "CODEX_API_KEY",
                    "OPENAI_ACCESS_TOKEN",
                    "CODEX_ACCESS_TOKEN",
                    "CHATGPT_ACCESS_TOKEN",
                    "ACCESS_TOKEN",
                ][..],
                CODEX_OUTPUT,
                Exchange::Codex {
                    home,
                    expected: 0,
                    plan: None,
                },
                Duration::ZERO,
            )
        }
        Executable::Claude => {
            // A neutral directory: nothing project-scoped is picked up, and
            // the home itself is not registered as a project.
            command.current_dir(std::env::temp_dir());
            // The account file this reads is the one the sign-in check reads.
            match claude_config_dir {
                ClaudeConfigDir::Unset => command.env_remove(variable),
                ClaudeConfigDir::Set(dir) => command.env(variable, dir),
            };
            command.env("DISABLE_AUTOUPDATER", "1");
            crate::claude_sign_in::without_other_sign_ins(&mut command);
            (
                &[
                    // Markers of an enclosing Claude Code session.
                    "CLAUDECODE",
                    "CLAUDE_CODE_ENTRYPOINT",
                    "CLAUDE_CODE_SSE_PORT",
                ][..],
                CLAUDE_OUTPUT,
                Exchange::Claude {
                    home,
                    usage_sent: false,
                    plan: None,
                },
                CLAUDE_EXIT_GRACE,
            )
        }
    };
    for key in inherited {
        command.env_remove(key);
    }
    command.env(
        crate::platform::USAGE_QUERY_VARIABLE,
        crate::platform::USAGE_QUERY_MARK,
    );
    #[cfg(test)]
    if let Some(mode) = &launcher.mock {
        command
            .env("TTAM_TEST_USAGE_MOCK", mode)
            .env("TTAM_TEST_USAGE_HOME", &home.path);
    }
    // The pass's look decides what is reported. This one exists only so
    // that no provider program runs in a home that is not there at this
    // moment: the provider would make it, and a sign-in missing with it
    // reads as signed out.
    if crate::homes::Looks::default().presence(&home.path) != Presence::There {
        return Err(Unstarted::Failed(HOME_NOT_THERE.into()));
    }
    if !ready() {
        return Err(Unstarted::NotReady);
    }
    // The sign-in may have changed while `ready` looked.
    if crate::http::cancelled(cancel) {
        return Err(Unstarted::Failed(CANCELLED.into()));
    }
    let process =
        ProcessTree::spawn(&mut command).map_err(|_| Unstarted::Failed(NOT_STARTED.into()))?;
    Ok(converse(
        process, exchange, output, exit_grace, started, timeout, cancel,
    ))
}

/// Hold the exchange of the query process `process`, started at `started`,
/// until it answers or `timeout` has passed, then end it.
fn converse(
    mut process: ProcessTree,
    mut exchange: Exchange<'_>,
    output: Output,
    exit_grace: Duration,
    started: Instant,
    timeout: Duration,
    cancel: crate::http::Cancel<'_>,
) -> Result<Answer, String> {
    let mut stdin = process
        .child
        .stdin
        .take()
        .ok_or("Account server stdin is unavailable.")?;
    let stdout = process
        .child
        .stdout
        .take()
        .ok_or("Account server stdout is unavailable.")?;
    let stderr = process
        .child
        .stderr
        .take()
        .ok_or("Account server stderr is unavailable.")?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // An unusual descendant can detach from the process group while still
        // inheriting a pipe. Nonblocking reads let cleanup stop our readers
        // without waiting on, or killing, that now-unattributable process.
        for fd in [stdout.as_raw_fd(), stderr.as_raw_fd()] {
            // SAFETY: these descriptors belong to the live owned pipe handles.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            {
                return Err("Account server pipes could not be bounded.".into());
            }
        }
    }
    let (sender, receiver) = mpsc::sync_channel(32);
    let err_sender = sender.clone();
    let stop_readers = Arc::new(AtomicBool::new(false));
    let out_stop = stop_readers.clone();
    let err_stop = stop_readers.clone();
    let out_worker = thread::spawn(move || read_pipe(stdout, Some(output), sender, out_stop));
    let err_worker = thread::spawn(move || read_pipe(stderr, None, err_sender, err_stop));
    let result = (|| -> Result<Answer, String> {
        let send = |stdin: &mut std::process::ChildStdin, message: &[u8]| {
            stdin
                .write_all(message)
                .and_then(|_| stdin.flush())
                .map_err(|_| "Account server request could not be written.".to_owned())
        };
        send(&mut stdin, exchange.first())?;
        loop {
            if crate::http::cancelled(cancel) {
                return Err(CANCELLED.into());
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err("Account refresh timed out after its bounded deadline.".into());
            }
            match receiver.recv_timeout(remaining.min(Duration::from_millis(25))) {
                Ok(PipeEvent::Line(line)) => match exchange.line(&line, now_ms())? {
                    Step::Skip => {}
                    Step::Send(messages) => {
                        for message in messages {
                            send(&mut stdin, message)?;
                        }
                    }
                    Step::Done(answer) => return Ok(answer),
                },
                Ok(PipeEvent::Failed(error)) => return Err(error.into()),
                Ok(PipeEvent::Eof) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("Account server closed before the account query completed.".into());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    })();
    drop(stdin);
    if matches!(result, Ok(Answer::Reading(_))) {
        // With its input closed Claude Code ends the session and saves its
        // own state. Let it finish that write instead of killing it midway.
        let closed = Instant::now();
        while closed.elapsed() < exit_grace && !crate::http::cancelled(cancel) && !process.exited()
        {
            // Keep draining, so a full pipe cannot hold the exit up.
            if matches!(
                receiver.recv_timeout(Duration::from_millis(10)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ) {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
    process.cleanup();
    stop_readers.store(true, Ordering::Relaxed);
    // Drop the receiver first so a bounded-channel sender cannot block a join.
    drop(receiver);
    let _ = out_worker.join();
    let _ = err_worker.join();
    result
}

/// A private process group on Unix and a kill-on-close job on Windows, so
/// cleanup ends the query process with its descendants and never enumerates
/// or kills unrelated host processes. The Windows process starts suspended,
/// is put in its job before it runs any code, then resumes.
struct ProcessTree {
    child: Child,
    cleaned: bool,
    #[cfg(windows)]
    job: std::os::windows::io::OwnedHandle,
}

impl ProcessTree {
    fn spawn(command: &mut Command) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
            #[cfg(target_os = "linux")]
            {
                let parent = std::process::id() as libc::pid_t;
                // SAFETY: the closure calls only prctl and getppid, which
                // are async-signal-safe, between fork and exec.
                unsafe {
                    command.pre_exec(move || {
                        // The parent is the thread that spawns, the query's
                        // worker, which outlives the query process.
                        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                        if libc::getppid() != parent {
                            return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                        }
                        Ok(())
                    });
                }
            }
            Ok(Self {
                child: groups::spawn(command)?,
                cleaned: false,
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::Foundation::HANDLE;
            use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
            #[link(name = "ntdll")]
            unsafe extern "system" {
                fn NtResumeProcess(handle: HANDLE) -> i32;
            }
            process_job()?;
            let job = kill_on_close_job()?;
            command.creation_flags(0x08000000 | 0x00000004); // CREATE_NO_WINDOW | CREATE_SUSPENDED
            let mut child = command.spawn()?;
            // SAFETY: both handles are live and owned here.
            unsafe {
                if AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) == 0
                    || NtResumeProcess(child.as_raw_handle()) < 0
                {
                    let error = std::io::Error::last_os_error();
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error);
                }
            }
            Ok(Self {
                child,
                job,
                cleaned: false,
            })
        }
    }

    /// Whether the child has exited, without reaping it on Unix: its PID and
    /// process group must stay reserved until `cleanup` signals the group.
    fn exited(&mut self) -> bool {
        #[cfg(unix)]
        {
            let pid: libc::id_t = self.child.id();
            // SAFETY: a zeroed siginfo_t is valid, and waitid only writes it.
            // WNOWAIT leaves the child waitable for `cleanup`.
            unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                libc::waitid(
                    libc::P_PID,
                    pid,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                ) != 0
                    || info.si_pid() != 0
            }
        }
        #[cfg(windows)]
        {
            !matches!(self.child.try_wait(), Ok(None))
        }
    }

    fn cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        #[cfg(unix)]
        {
            // The child is not reaped before this call, so its PID/group cannot
            // be recycled into an unrelated process group during this query.
            if let Ok(pid) = i32::try_from(self.child.id()) {
                // SAFETY: this group was created exclusively for our child.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
            groups::forget(self.child.id());
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            // SAFETY: this private job is owned and its handle remains open.
            unsafe {
                windows_sys::Win32::System::JobObjects::TerminateJobObject(
                    self.job.as_raw_handle(),
                    1,
                );
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// A job that ends every process in it when its last handle closes.
#[cfg(windows)]
fn kill_on_close_job() -> std::io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    // SAFETY: the job handle is owned at once. The struct pointer and size
    // match the Windows ABI.
    unsafe {
        let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if raw.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const _,
            std::mem::size_of_val(&limits) as u32,
        ) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(job)
    }
}

/// Put this process in a kill-on-close job before it starts its first query
/// process. A process is born in its creator's job, so no query process or
/// descendant of one exists outside it at any moment, and the job's only
/// handle closes as this process ends, for whatever reason: the system then
/// ends every process still in it. A query process's own job nests inside.
#[cfg(windows)]
fn process_job() -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    static JOB: std::sync::OnceLock<Result<std::os::windows::io::OwnedHandle, i32>> =
        std::sync::OnceLock::new();
    let joined = JOB.get_or_init(|| {
        let job = kill_on_close_job().map_err(|error| error.raw_os_error().unwrap_or(0))?;
        // SAFETY: the job handle is live, and the pseudo handle of this
        // process needs no closing.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == 0 {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
        }
        Ok(job)
    });
    match joined {
        Ok(_) => Ok(()),
        Err(code) => Err(std::io::Error::from_raw_os_error(*code)),
    }
}

/// The process groups of the query processes this process has started and
/// not reaped. A Unix process group outlives the process that made it, so an
/// exit that does not wait for the queries ends these first.
///
/// The lock is held only to change or read the list, never across the
/// creation of a process, so the exit never waits for one. The exit sets
/// `ENDING` before it reads the list, and a creation reads the flag after it
/// registered its group. A group registered after the exit read the list is
/// missed: its creation ends it on seeing the flag, unless the process has
/// exited first, which nothing prevents.
#[cfg(unix)]
mod groups {
    use std::process::{Child, Command};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, MutexGuard, PoisonError};

    static GROUPS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    static ENDING: AtomicBool = AtomicBool::new(false);

    fn lock() -> MutexGuard<'static, Vec<u32>> {
        GROUPS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// End the group that `pid` leads.
    fn end(pid: u32) {
        if let Ok(pid) = i32::try_from(pid) {
            // SAFETY: each group was made for one of our query processes,
            // which is not reaped while it is registered.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }

    /// Start `command`, which leads a group of its own, and register the
    /// group, unless the exit has begun. A group the exit has not read may
    /// outlive it: the kernel's parent-death signal ends the query process,
    /// but not a process it started in that moment.
    pub(super) fn spawn(command: &mut Command) -> std::io::Result<Child> {
        if ENDING.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("ttam is exiting"));
        }
        let child = command.spawn()?;
        lock().push(child.id());
        if ENDING.load(Ordering::SeqCst) {
            end(child.id());
        }
        Ok(child)
    }

    /// Forget a group before its leader is reaped, so an exit never signals
    /// a group whose ID was given to another process.
    pub(super) fn forget(pid: u32) {
        lock().retain(|group| *group != pid);
    }

    /// End every registered group, and every group registered from now on.
    pub(super) fn end_all() {
        ENDING.store(true, Ordering::SeqCst);
        for &pid in lock().iter() {
            end(pid);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::route::{RENEWAL_WAIT_MAX, RenewalHeld};
    use super::*;
    use crate::account_usage::SAVED_SOURCE;
    use crate::claude_usage::tests::Service;
    use crate::http::{Cancel, HttpError, Request, Transport};
    use crate::model::{UsageWindow, WindowKind};
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::AtomicU64;
    use tempfile::TempDir;

    pub(crate) fn home(root: &Path, label: &str) -> Home {
        let path = root.join(label);
        fs::create_dir_all(&path).unwrap();
        Home {
            path,
            label: label.into(),
            origin: crate::model::Origin::Named,
        }
    }

    /// The row Claude Code's answer `rate_limits` to a usage query gives,
    /// read a minute ago, or why it gives none.
    fn claude_answer(rate_limits: &str) -> Result<AccountUsage, String> {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "custom");
        let mut exchange = Exchange::Claude {
            home: &home,
            usage_sent: true,
            plan: None,
        };
        let line = format!(
            r#"{{"type":"control_response","response":{{"subtype":"success","request_id":"usage","response":{{"rate_limits_available":true,"rate_limits":{rate_limits}}}}}}}"#
        );
        let at = now_ms() - 60_000;
        match exchange.line(line.as_bytes(), at)? {
            Step::Done(Answer::Reading(reading)) => Ok(reading.resolve(now_ms())),
            _ => panic!("not a reading: {rate_limits}"),
        }
    }

    #[test]
    fn claude_codes_answer_reads_reset_times_limits_and_extra_usage() {
        use crate::account_usage::tests::reset_times;
        for (resets, expected) in reset_times() {
            let row = claude_answer(&format!(
                r#"{{"five_hour":{{"utilization":10,"resets_at":{resets}}},
                "seven_day":{{"utilization":20,"resets_at":{resets}}},
                "limits":[{{"kind":"weekly_scoped","group":"weekly","percent":30,"resets_at":{resets},"scope":{{"model":{{"display_name":"Synthetic"}}}}}}]}}"#
            ))
            .unwrap();
            let scoped = row
                .windows
                .iter()
                .find(|w| w.scope.as_deref() == Some("Synthetic"))
                .expect(&resets);
            for (window, used) in [
                (row.own(WindowKind::Session).expect(&resets), 10.0),
                (row.own(WindowKind::Weekly).expect(&resets), 20.0),
                (scoped, 30.0),
            ] {
                assert_eq!(window.used_percent, used, "{resets}");
                assert_eq!(window.resets_at_ms, expected, "{resets}");
            }
        }
        let row = claude_answer(
            r#"{"five_hour":null,"seven_day":{"utilization":100,"locked_reason":"synthetic_week_limit"},"locked_reason":"synthetic_account_limit"}"#,
        )
        .unwrap();
        assert_eq!(
            row.status.limited.as_deref(),
            Some("synthetic_account_limit")
        );
        assert_eq!(
            row.own(WindowKind::Weekly).unwrap().limited.as_deref(),
            Some("synthetic_week_limit")
        );
        let row = claude_answer(
            r#"{"five_hour":null,"seven_day":null,"extra_usage":{"is_enabled":true,"used_credits":5,"monthly_limit":20}}"#,
        )
        .unwrap();
        assert_eq!(row.status.extra_usage.as_deref(), Some("extra usage 25%"));
        assert!(row.windows.is_empty());
        assert_eq!(row.source, CLAUDE_LIVE_SOURCE);
        let row = claude_answer(
            r#"{"seven_day":{"utilization":20},"spend":{"enabled":true,"percent":50}}"#,
        )
        .unwrap();
        assert_eq!(row.status.extra_usage, None);
        for nothing in [
            r#"{"five_hour":null,"spend":{"enabled":true,"percent":50,"used_credits":5,"monthly_limit":10}}"#,
            r#"{"five_hour":"full"}"#,
            "[]",
        ] {
            assert!(claude_answer(nothing).is_err(), "{nothing}");
        }
    }

    /// Sign a Codex home in to the synthetic account `id`.
    pub(crate) fn sign_in(home: &Path, id: &str) {
        crate::providers::rewrite(
            &home.join("auth.json"),
            &format!(
                r#"{{"auth_mode":"chatgpt","tokens":{{"access_token":"PRIVATE TOKEN","account_id":"{id}"}}}}"#
            ),
        );
    }

    /// How long a Claude reading is fresh, in milliseconds.
    const FRESH_MS: u64 = LIVE_FOR.as_millis() as u64;

    /// `ms` after a moment shared by every test, on the steady clock.
    fn at(ms: u64) -> Instant {
        static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        *START.get_or_init(Instant::now) + Duration::from_millis(ms)
    }

    /// [`at`] `ms`, with a wall clock that reads `ms` then.
    fn moment(ms: u64) -> Moment {
        Moment {
            at: at(ms),
            at_ms: ms,
        }
    }

    fn not_cancelled() -> [Arc<AtomicBool>; 1] {
        [Arc::new(AtomicBool::new(false))]
    }

    /// A service with the sign-in owner it is polled with, and how its polls
    /// admit queries: as the live view does, unless a test says otherwise.
    struct Live {
        service: LiveUsageService,
        sign_ins: SignIns,
        admission: Admission,
        /// The wall clock the service's answers are dated by, at which each
        /// pass shows its readings, as a pass in TTAM does: now, unless a
        /// test says otherwise.
        wall: fn() -> u64,
        /// How much later than `wall` each pass shows its readings: a pass
        /// that waited that long after the answers it shows.
        late: u64,
        /// Where `wall` takes the steady time of the latest poll from, when
        /// it moves with it (see `moving!`).
        moves: Option<&'static AtomicU64>,
        /// The homes each poll is told a session works in. `None`: every
        /// home, so that each is asked every minute.
        working: Option<Working>,
    }

    /// A wall clock of the calling test's own, `$base` plus the steady time
    /// of the service's latest poll, once the test hands the cell it gives
    /// to [`Live::moves`]: both clocks move together, as in TTAM.
    macro_rules! moving {
        ($base:path) => {{
            static AT: AtomicU64 = AtomicU64::new(0);
            fn wall() -> u64 {
                $base() + AT.load(Ordering::SeqCst)
            }
            (wall as fn() -> u64, &AT)
        }};
    }

    impl Live {
        fn new(service: LiveUsageService) -> Self {
            Self {
                service,
                sign_ins: SignIns::new(None, None),
                admission: Admission::Queued,
                wall: now_ms,
                late: 0,
                moves: None,
                working: None,
            }
        }

        /// What each poll is told of the homes in which a session works.
        fn working(&self) -> Working {
            self.working.clone().unwrap_or_else(|| {
                self.service
                    .slots
                    .iter()
                    .map(|slot| (slot.provider, slot.home.id(slot.provider)))
                    .collect()
            })
        }

        /// [`LiveUsageService::poll`] with the passive readings that show
        /// `passive`, at `at_ms` on the steady clock, each reading it hands on
        /// shown at `at_ms` (see [`Self::wall`]). `force` starts every query.
        fn poll(&mut self, at_ms: u64, force: bool, passive: &[AccountUsage]) -> Vec<AccountUsage> {
            let starts = if force { Starts::All } else { Starts::Due };
            self.poll_starting(at_ms, starts, passive)
        }

        /// [`Self::poll`], starting what `starts` permits.
        fn poll_starting(
            &mut self,
            at_ms: u64,
            starts: Starts,
            passive: &[AccountUsage],
        ) -> Vec<AccountUsage> {
            self.poll_readings(at_ms, starts, &readings(passive))
        }

        /// [`Self::poll_starting`] with the passive readings `passive`.
        fn poll_readings(
            &mut self,
            at_ms: u64,
            starts: Starts,
            passive: &[AccountReading],
        ) -> Vec<AccountUsage> {
            if let Some(moves) = self.moves {
                moves.store(at_ms, Ordering::SeqCst);
            }
            let working = self.working();
            let readings = self.service.poll(
                &mut self.sign_ins,
                &mut Looks::default(),
                at(at_ms),
                starts,
                self.admission,
                passive,
                &working,
            );
            let shown = (self.wall)() + self.late;
            readings.iter().map(|r| r.resolve(shown)).collect()
        }

        /// [`LiveUsageService::finish`] of a pass that starts what is due
        /// now, as [`Self::poll`] is, shown now.
        fn finish(&mut self, passive: &[AccountUsage]) -> Vec<AccountUsage> {
            let readings = self.service.finish(
                &mut self.sign_ins,
                &mut Looks::default(),
                Instant::now(),
                Starts::Due,
                &readings(passive),
            );
            let shown = (self.wall)() + self.late;
            readings.iter().map(|r| r.resolve(shown)).collect()
        }

        /// [`Self::finish`] as a one-shot pass run at `at_ms` would do it.
        fn finish_at(&mut self, at_ms: u64) -> Vec<AccountUsage> {
            let readings = self.service.finish_by(
                &mut self.sign_ins,
                &mut Looks::default(),
                at(at_ms),
                Starts::Due,
                &[],
                || at(at_ms),
            );
            let shown = (self.wall)() + self.late;
            readings.iter().map(|r| r.resolve(shown)).collect()
        }

        /// The rows of a pass at `at_ms` with the passive readings that show
        /// `passive`, that starts nothing, shown five minutes after the wall
        /// clock: once what was read by now is no longer live.
        fn stale(&mut self, at_ms: u64, passive: &[AccountUsage]) -> Vec<AccountUsage> {
            self.late = LIVE_FOR.as_millis() as u64;
            let rows = self.poll_starting(at_ms, Starts::Nothing, passive);
            self.late = 0;
            rows
        }

        /// An empty passive row of `home`, read for the sign-in there now.
        fn passive(&mut self, provider: Provider, home: &Home) -> AccountUsage {
            let mut row = empty(provider, home);
            if let SignIn::Known { generation, .. } = self.sign_ins.check(provider, home) {
                row.sign_in = Some(generation);
            }
            row
        }
    }

    impl std::ops::Deref for Live {
        type Target = LiveUsageService;
        fn deref(&self) -> &LiveUsageService {
            &self.service
        }
    }

    impl std::ops::DerefMut for Live {
        fn deref_mut(&mut self) -> &mut LiveUsageService {
            &mut self.service
        }
    }

    fn readings(rows: &[AccountUsage]) -> Vec<AccountReading> {
        rows.iter().cloned().map(AccountReading::from).collect()
    }

    /// An account-wide five-hour window at this share, as the only window.
    fn used(used_percent: f64) -> Vec<UsageWindow> {
        used_at(used_percent, 1)
    }

    /// [`used`], observed at `at_ms`.
    fn used_at(used_percent: f64, at_ms: u64) -> Vec<UsageWindow> {
        vec![UsageWindow {
            scope: None,
            kind: WindowKind::Session,
            label: None,
            used_percent,
            window_minutes: Some(300),
            resets_at_ms: None,
            limited: None,
            observed_at_ms: at_ms,
            earlier: None,
        }]
    }

    /// A process that exits without waiting for its queries, as the end of
    /// `ttam query` does, leaves no query process and no descendant of one:
    /// the child test below starts one that starts another, and exits.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn an_exit_that_waits_for_nothing_leaves_no_query_process_or_descendant() {
        let temp = TempDir::new().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "live_usage::tests::exits_with_a_query_process_running",
                "--ignored",
                "--nocapture",
            ])
            .env("TTAM_TEST_EXIT_DIR", temp.path())
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        assert_tree_ended(temp.path());
    }

    /// An exit while another query process is being created ends every
    /// query process tree registered before it: the creation holds nothing
    /// the exit waits for. The process being created never runs its
    /// program, as its parent is gone.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_exit_during_a_creation_ends_every_registered_query_process_tree() {
        let temp = TempDir::new().unwrap();
        for dir in ["registered", "created"] {
            fs::create_dir_all(temp.path().join(dir)).unwrap();
        }
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "live_usage::tests::exits_while_a_query_process_is_created",
                "--ignored",
                "--nocapture",
            ])
            .env("TTAM_TEST_EXIT_DIR", temp.path())
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        assert_tree_ended(&temp.path().join("registered"));
        let held = fs::read_to_string(temp.path().join("held")).unwrap();
        let (pid, token) = held.split_once(' ').unwrap();
        let (pid, token) = (pid.parse().unwrap(), token.parse().unwrap());
        wait_until("the process being created outlived its parent", || {
            !runs(pid, token)
        });
        assert!(!temp.path().join("created/synthetic-tree").exists());
    }

    // Run only by the test above.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "exits the process it runs in"]
    fn exits_while_a_query_process_is_created() {
        use std::io::Read as _;
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let Some(dir) = std::env::var_os("TTAM_TEST_EXIT_DIR").map(PathBuf::from) else {
            return;
        };
        let tree = |home: &Path| {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "live_usage::tests::mock_app_server",
                    "--ignored",
                    "--nocapture",
                ])
                .env("TTAM_TEST_USAGE_MOCK", "tree")
                .env("TTAM_TEST_USAGE_HOME", home)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            command
        };
        let registered = dir.join("registered");
        std::mem::forget(ProcessTree::spawn(&mut tree(&registered)).unwrap());
        wait_until("the tree did not start", || {
            registered.join("synthetic-tree").exists() && registered.join("synthetic-leaf").exists()
        });
        // The second creation says it is under way, then waits before its
        // exec until this process has exited. The wait is bounded, so a
        // failed exit cannot leave it behind.
        let (mut under_way, saying) = std::io::pipe().unwrap();
        let said = saying.as_raw_fd();
        let parent = std::process::id() as libc::pid_t;
        let mut held = tree(&dir.join("created"));
        // SAFETY: only getpid, write, getppid and nanosleep, which are
        // async-signal-safe, run between fork and exec.
        unsafe {
            held.pre_exec(move || {
                let pid = libc::getpid().to_ne_bytes();
                libc::write(said, pid.as_ptr().cast(), pid.len());
                let pause = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 5_000_000,
                };
                for _ in 0..HANG.as_millis() / 5 {
                    if libc::getppid() != parent {
                        break;
                    }
                    libc::nanosleep(&pause, std::ptr::null_mut());
                }
                Ok(())
            });
        }
        thread::spawn(move || {
            let _ = ProcessTree::spawn(&mut held);
        });
        let mut pid = [0; size_of::<libc::pid_t>()];
        under_way.read_exact(&mut pid).unwrap();
        let pid = u32::try_from(libc::pid_t::from_ne_bytes(pid)).unwrap();
        let token = crate::platform::creation_token(pid).unwrap().unwrap();
        fs::write(dir.join("held"), format!("{pid} {token}")).unwrap();
        exit(0);
    }

    /// A panic that ends the process unwinds the thread that holds the
    /// collector, and dropping its service ends each query process with its
    /// descendants, long before the query's own timeout would.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_panic_that_unwinds_leaves_no_query_process_or_descendant() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut service = service(vec![home.clone()], "tree");
            service.timeout = LINGER;
            service.poll(1000, false, &[]);
            wait_until("the tree did not start", || {
                home.path.join("synthetic-tree").exists()
                    && home.path.join("synthetic-leaf").exists()
            });
            panic!("synthetic failure with a query running");
        }));
        assert!(panicked.is_err());
        assert_tree_ended(&home.path);
    }

    /// A query cancelled by the time it may start, as while its sign-in is
    /// read, starts nothing.
    #[test]
    fn a_query_cancelled_while_it_makes_ready_starts_nothing() {
        let temp = TempDir::new().unwrap();
        let claude = home(temp.path(), "claude");
        let cancel = not_cancelled();
        let result = query(
            &claude,
            &ClaudeConfigDir::Set(claude.path.clone()),
            &mock_launcher("claude-success"),
            HANG,
            &cancel,
            &mut || {
                cancel[0].store(true, Ordering::Relaxed);
                true
            },
        );
        assert!(
            matches!(&result, Err(Unstarted::Failed(why)) if why == CANCELLED),
            "{result:?}"
        );
        assert!(!claude.path.join("synthetic-marker").exists());
    }

    /// Every TTAM instance tells a usage query from an agent session by the
    /// marker in its environment, so the query process carries it, and so
    /// does what that process starts.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_query_process_and_its_descendants_carry_the_usage_query_marker() {
        let temp = TempDir::new().unwrap();
        let codex = home(temp.path(), "codex");
        let mut service = service(vec![codex.clone()], "tree");
        service.timeout = LINGER;
        service.poll(1000, false, &[]);
        wait_until("the tree did not start", || {
            codex.path.join("synthetic-tree").exists() && codex.path.join("synthetic-leaf").exists()
        });
        drop(service);
        assert_tree_ended(&codex.path);
        for name in ["synthetic-tree-marker", "synthetic-leaf-marker"] {
            assert_eq!(fs::read_to_string(codex.path.join(name)).unwrap(), "1");
        }
        let claude = home(temp.path(), "claude");
        let result = query(
            &claude,
            &ClaudeConfigDir::Set(claude.path.clone()),
            &mock_launcher("claude-success"),
            HANG,
            &not_cancelled(),
            &mut || true,
        );
        assert!(matches!(result, Ok(Ok(_))), "{result:?}");
        assert_eq!(
            fs::read_to_string(claude.path.join("synthetic-marker")).unwrap(),
            "1"
        );
    }

    /// Wait until the tree a "tree" query process started in `dir` has ended.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn assert_tree_ended(dir: &Path) {
        for name in ["synthetic-tree", "synthetic-leaf"] {
            let text = fs::read_to_string(dir.join(name)).unwrap();
            let (pid, token) = text.split_once(' ').unwrap();
            let (pid, token): (u32, u64) = (pid.parse().unwrap(), token.parse().unwrap());
            wait_until(
                &format!("{name} outlived the process that started it"),
                || !runs(pid, token),
            );
        }
    }

    /// Whether `pid` still runs as the process `token` names. A zombie
    /// waiting for its new parent to reap it has ended.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn runs(pid: u32, token: u64) -> bool {
        #[cfg(target_os = "linux")]
        if fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z'))
        }) {
            return false;
        }
        matches!(crate::platform::creation_token(pid), Ok(Some(t)) if t == token)
    }

    // Run only by the test above.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    #[ignore = "exits the process it runs in"]
    fn exits_with_a_query_process_running() {
        let Some(dir) = std::env::var_os("TTAM_TEST_EXIT_DIR").map(PathBuf::from) else {
            return;
        };
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "live_usage::tests::mock_app_server",
                "--ignored",
                "--nocapture",
            ])
            .env("TTAM_TEST_USAGE_MOCK", "tree")
            .env("TTAM_TEST_USAGE_HOME", &dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let tree = ProcessTree::spawn(&mut command).unwrap();
        wait_until("the tree did not start", || {
            dir.join("synthetic-tree").exists() && dir.join("synthetic-leaf").exists()
        });
        std::mem::forget(tree);
        exit(0);
    }

    pub(super) fn mock_launcher(mode: &str) -> Launcher {
        Launcher {
            child: if mode.starts_with("claude") {
                Executable::Claude
            } else {
                Executable::Codex
            },
            program: std::env::current_exe().unwrap(),
            args: [
                "--exact",
                "live_usage::tests::mock_app_server",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ]
            .into_iter()
            .map(OsString::from)
            .collect(),
            mock: Some(mode.into()),
            inherit: Vec::new(),
        }
    }

    fn service(homes: Vec<Home>, mode: &str) -> Live {
        let homes = if mode.starts_with("claude") {
            PerProvider::claude_codex(homes, Vec::new())
        } else {
            PerProvider::claude_codex(Vec::new(), homes)
        };
        let mut service = LiveUsageService::new(None, homes, &missing_binaries());
        service.sources = PerProvider::from_fn(|_| Some(Ok(Source::Child(mock_launcher(mode)))));
        // Each mock re-executes the test binary, which on a loaded machine
        // can take seconds.
        service.timeout = HANG;
        Live::new(service)
    }

    /// Bounds every wait for an event: a loaded machine stays far below
    /// it, so only a hang reaches it.
    const HANG: Duration = Duration::from_secs(60);
    /// How long a fixture holds on when nothing ends it: longer than two
    /// waits of `HANG` in a row, so a test never mistakes its end for the
    /// event it waits for.
    const LINGER: Duration = Duration::from_secs(180);

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let began = Instant::now();
        while !done() {
            assert!(began.elapsed() < HANG, "{what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Whether the first home's query has sent its answer, which the
    /// service has not taken yet.
    fn answer_waits(service: &Live) -> bool {
        service.slots[0]
            .task
            .as_ref()
            .is_some_and(|task| task.worker.is_finished())
    }

    /// Whether a mock has written its PID and is inside its initialize
    /// request.
    fn initializing(home: &Home) -> bool {
        fs::read_to_string(home.path.join("synthetic-calls"))
            .is_ok_and(|calls| calls.contains("initialize"))
    }

    /// While a home is asked, and after its query failed, its entry never
    /// says that nothing is asked.
    #[test]
    fn an_entry_that_is_asked_never_says_that_no_request_is_made() {
        let temp = TempDir::new().unwrap();
        let codex = home(temp.path(), ".codex");
        let homes = PerProvider::claude_codex(Vec::new(), vec![codex]);
        let mut sign_ins = SignIns::new(Some(temp.path().into()), None);
        let (passive, _) = crate::account_usage::AccountUsageCollector::new().collect(
            &mut sign_ins,
            &homes,
            &mut Default::default(),
            crate::model::Moment::now(),
        );
        let mut service = LiveUsageService::scripted(
            Some(temp.path().into()),
            homes,
            &PerProvider::default(),
            Arc::new(|_, _| vec!["not an answer".into()]),
            now_ms,
            |_| Box::new(crate::token_usage::tests::Offline),
        );
        let asking = service.poll(
            &mut sign_ins,
            &mut Looks::default(),
            Instant::now(),
            Starts::All,
            Admission::Queued,
            &passive,
            &Working::new(),
        );
        service.settle();
        let failed = service.poll(
            &mut sign_ins,
            &mut Looks::default(),
            Instant::now(),
            Starts::Nothing,
            Admission::Queued,
            &passive,
            &Working::new(),
        );
        for (entry, refreshing) in [(&asking[0].row, true), (&failed[0].row, false)] {
            assert_eq!(entry.status.refreshing, refreshing, "{entry:?}");
            assert_eq!(entry.status.error.is_some(), !refreshing, "{entry:?}");
            let note = entry.note.as_deref().unwrap_or_default().to_lowercase();
            assert!(!note.contains("no account requests"), "{note}");
        }
    }

    fn missing_binaries() -> PerProvider<LiveQuery> {
        crate::settings::queries_with(PerProvider::claude_codex(
            Some(PathBuf::from("missing-synthetic-claude")),
            Some(PathBuf::from("missing-synthetic-codex")),
        ))
    }

    /// The looks at a Claude home's saved sign-in that the thread that
    /// collects makes after its check, to route the home's query and to see
    /// whether a held renewal's sign-in changed, name that sign-in while
    /// they read, so that one that does not answer is told.
    #[test]
    fn a_look_at_a_sign_in_on_the_collecting_thread_names_it() {
        use crate::watch::Watch;
        let tmp = tempfile::tempdir().unwrap();
        let home = home(tmp.path(), "work");
        let (mut live, _, _) = claude_web(tmp.path(), &home);
        let slot = &mut live.service.slots[0];
        assert!(slot.routed);
        slot.presence = Presence::There;
        slot.state.mode.held = Some(RenewalHeld {
            until: Instant::now() + Duration::from_secs(3600),
            credentials: None,
            looked: None,
        });
        let watch = Watch::new();
        let looks: [&(dyn Fn(&mut Live) + Sync); 2] = [
            &|live| {
                live.service.route(0, &live.sign_ins, Instant::now());
            },
            &|live| live.service.unhold(&live.sign_ins, Instant::now()),
        ];
        for look in looks {
            let hold = watch.hold("the saved sign-in of claude:work");
            std::thread::scope(|scope| {
                let looking = scope.spawn(|| {
                    let _watched = watch.install();
                    look(&mut live);
                });
                hold.entered();
                hold.release();
                looking.join().unwrap();
            });
        }
    }

    /// Building a collector reads the folder of a configured home, of a
    /// home that may not exist yet and of a program looked for on `PATH`:
    /// each is named while it is read, not as the configuration file, so
    /// that a share that does not answer is told by its folder.
    #[test]
    fn building_names_each_folder_it_reads() {
        use crate::watch::{Subject, Watch, reading};
        let tmp = tempfile::tempdir().unwrap();
        let spare = tmp.path().join("spare");
        let home = Home {
            path: spare.clone(),
            label: "spare".into(),
            origin: crate::model::Origin::Named,
        };
        let watch = Watch::new();
        let reads: [&(dyn Fn() + Sync); 3] = [
            &|| {
                reading(Subject::Config, || {
                    crate::settings::expand_path(&spare, tmp.path()).unwrap()
                });
            },
            &|| {
                crate::homes::pending(std::slice::from_ref(&home));
            },
            &|| {
                resolve_candidate(Some(Executable::Codex), &spare.join("codex"));
            },
        ];
        for read in reads {
            let hold = watch.hold(&Subject::Folder(&spare).to_string());
            std::thread::scope(|scope| {
                let reading = scope.spawn(|| {
                    let _watched = watch.install();
                    read();
                });
                hold.entered();
                hold.release();
                reading.join().unwrap();
            });
        }
    }

    /// A one-shot command waits for the workers of its account queries as
    /// they end, and one that cannot end, as in a read of a saved sign-in
    /// that does not answer, makes it give up, naming that worker's home.
    #[test]
    fn a_command_that_ends_its_queries_waits_for_each_worker_by_its_home() {
        let out = crate::watch::test_support::child("live_usage::tests::ending_child", "held");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(crate::watch::EXIT_GAVE_UP),
            "{stderr}"
        );
        assert!(
            stderr.contains("ttam: gave up after 30 s waiting for claude:work\n"),
            "{stderr}"
        );
        assert!(!String::from_utf8_lossy(&out.stdout).contains("RESULT"));
    }

    #[test]
    #[ignore = "a child of a_command_that_ends_its_queries_waits_for_each_worker_by_its_home"]
    fn ending_child() {
        use crate::watch::{GIVE_UP, Watch, one_shot};
        if crate::watch::test_support::child_case().is_none() {
            return;
        }
        let home = Home {
            path: PathBuf::from("/synthetic/work"),
            label: "work".into(),
            origin: crate::model::Origin::Named,
        };
        let homes = PerProvider::claude_codex(vec![home], Vec::new());
        let mut service = LiveUsageService::new(None, homes, &missing_binaries());
        let (_answers, receiver) = mpsc::channel();
        // Its read does not answer, and no cancellation reaches it.
        let worker = thread::spawn(|| {
            loop {
                thread::park();
            }
        });
        service.slots[0].task = Some(Task {
            home: (Provider::Claude, "work".into()),
            started: Instant::now(),
            generation: Generation::synthetic(1),
            work: Work::Request,
            cancel: Arc::default(),
            receiver,
            worker,
        });
        let watch = Watch::new();
        crate::watch::test_support::stands_still_in(&watch, "claude:work", GIVE_UP);
        one_shot(&watch, GIVE_UP, || {
            service.shutdown();
            println!("RESULT");
        });
    }

    fn settle(service: &mut Live, at_ms: u64, passive: &[AccountUsage]) -> Vec<AccountUsage> {
        let mut rows = Vec::new();
        // Also a query cancelled for a sign-in before, which no row shows.
        wait_until("synthetic account query did not settle", || {
            rows = service.poll(at_ms, false, passive);
            service.tasks().next().is_none()
        });
        rows
    }

    // Re-executed only with a synthetic CODEX_HOME by the tests above. The
    // ignored entry is not a real account integration test.
    #[test]
    #[ignore = "synthetic child-process protocol fixture"]
    fn mock_app_server() {
        let Ok(mode) = std::env::var("TTAM_TEST_USAGE_MOCK") else {
            return;
        };
        if mode == "descendant-wait" {
            thread::sleep(LINGER);
            return;
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if mode == "tree" || mode == "tree-leaf" {
            let dir = PathBuf::from(std::env::var_os("TTAM_TEST_USAGE_HOME").unwrap());
            if mode == "tree" {
                let mut leaf = Command::new(std::env::current_exe().unwrap());
                leaf.args(["--exact", "live_usage::tests::mock_app_server", "--ignored"])
                    .env("TTAM_TEST_USAGE_MOCK", "tree-leaf")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                std::mem::forget(leaf.spawn().unwrap());
            }
            let pid = std::process::id();
            let token = crate::platform::creation_token(pid).unwrap().unwrap();
            let name = if mode == "tree" {
                "synthetic-tree"
            } else {
                "synthetic-leaf"
            };
            let marker = std::env::var(crate::platform::USAGE_QUERY_VARIABLE).unwrap_or_default();
            fs::write(dir.join(format!("{name}-marker")), marker).unwrap();
            let part = dir.join(format!("{name}.part"));
            fs::write(&part, format!("{pid} {token}")).unwrap();
            fs::rename(part, dir.join(name)).unwrap();
            thread::sleep(LINGER);
            return;
        }
        let root = PathBuf::from(std::env::var_os("TTAM_TEST_USAGE_HOME").unwrap());
        if mode.starts_with("claude") {
            return mock_claude(&mode, &root);
        }
        if mode.starts_with("agy") {
            return mock_agy(&mode, &root);
        }
        assert_eq!(
            std::env::var_os("CODEX_HOME").as_deref(),
            Some(root.as_os_str())
        );
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            let pid = std::process::id();
            let token = crate::platform::creation_token(pid).unwrap().unwrap();
            let part = root.join("synthetic-pid.part");
            fs::write(&part, format!("{pid} {token}")).unwrap();
            fs::rename(part, root.join("synthetic-pid")).unwrap();
        }
        // The account this server signed in to as it started.
        let account = fs::read_to_string(root.join("auth.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|auth| auth["tokens"]["account_id"].as_str().map(String::from));
        let mut trace = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("synthetic-calls"))
            .unwrap();
        let mut stdout = std::io::stdout().lock();
        // libtest's progress label has no newline before a test starts.
        writeln!(stdout).unwrap();
        stdout.flush().unwrap();
        for line in BufReader::new(std::io::stdin().lock()).lines() {
            let value: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
            let method = value["method"].as_str().unwrap();
            writeln!(trace, "{method}").unwrap();
            trace.flush().unwrap();
            match method {
                "initialize" => {
                    if mode == "timeout" {
                        thread::sleep(LINGER);
                        return;
                    }
                    if mode == "huge" {
                        stdout
                            .write_all(&vec![b'x'; CODEX_OUTPUT.line + 2])
                            .unwrap();
                        stdout.flush().unwrap();
                        thread::sleep(LINGER);
                        return;
                    }
                    if mode == "stderr" {
                        std::io::stderr()
                            .write_all(&vec![b'x'; STDERR_BYTES + 1])
                            .unwrap();
                        thread::sleep(LINGER);
                        return;
                    }
                    if mode == "truncated" {
                        writeln!(stdout, "{{\"id\":0,").unwrap();
                        return;
                    }
                    if mode == "error" {
                        writeln!(stdout, "{{\"id\":0,\"error\":{{\"code\":-32001,\"message\":\"PRIVATE TOKEN\"}}}}").unwrap();
                        return;
                    }
                    writeln!(stdout, "{{\"id\":0,\"result\":{{\"userAgent\":\"mock\"}}}}").unwrap();
                }
                "initialized" => continue,
                "account/read" => {
                    assert_eq!(value["params"]["refreshToken"], false);
                    match mode.as_str() {
                        "apikey" => writeln!(
                            stdout,
                            "{{\"id\":1,\"result\":{{\"account\":{{\"type\":\"apiKey\"}}}}}}"
                        ),
                        "signed-out" => {
                            writeln!(stdout, "{{\"id\":1,\"result\":{{\"account\":null}}}}")
                        }
                        // As Codex answers when it cannot read its sign-in.
                        "reads-sign-in" if account.is_none() => {
                            writeln!(stdout, "{{\"id\":1,\"result\":{{\"account\":null}}}}")
                        }
                        "account-missing" => writeln!(stdout, "{{\"id\":1,\"result\":{{}}}}"),
                        "no-plan" => writeln!(
                            stdout,
                            "{{\"id\":1,\"result\":{{\"account\":{{\"type\":\"chatgpt\"}}}}}}"
                        ),
                        _ => writeln!(stdout, "{{\"id\":1,\"result\":{{\"account\":{{\"type\":\"chatgpt\",\"planType\":\"pro\",\"email\":\"PRIVATE EMAIL\"}}}}}}"),
                    }
                    .unwrap();
                }
                "account/rateLimits/read" => {
                    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                    if mode == "descendant" {
                        let mut command = Command::new(std::env::current_exe().unwrap());
                        command
                            .args([
                                "--exact",
                                "live_usage::tests::mock_app_server",
                                "--ignored",
                                "--nocapture",
                            ])
                            .env("TTAM_TEST_USAGE_MOCK", "descendant-wait");
                        let child = command.spawn().unwrap();
                        let token = crate::platform::creation_token(child.id())
                            .unwrap()
                            .unwrap();
                        fs::write(
                            root.join("synthetic-descendant"),
                            format!("{} {token}", child.id()),
                        )
                        .unwrap();
                        // The service's group/job owns this fixture descendant.
                        std::mem::forget(child);
                    }
                    if mode == "switch" && account.as_deref() == Some("synthetic-a") {
                        // Another account signs in while this one answers.
                        sign_in(&root, "synthetic-b");
                    }
                    let used = if root.file_name().unwrap() == "second"
                        || account.as_deref() == Some("synthetic-b")
                    {
                        71
                    } else {
                        42
                    };
                    writeln!(stdout, "{{\"method\":\"account/chatgptAuthTokens/refresh\",\"id\":88,\"params\":{{\"PRIVATE\":\"TOKEN\"}}}}").unwrap();
                    let limits = match mode.as_str() {
                        "same-name" => Some(
                            r#"{"rateLimitsByLimitId":{"codex":{"limitId":"codex","primary":{"usedPercent":5,"windowDurationMins":300}},"codex_a":{"limitId":"codex_a","limitName":"Synthetic","primary":{"usedPercent":30,"windowDurationMins":300}},"codex_b":{"limitId":"codex_b","limitName":"Synthetic","secondary":{"usedPercent":60,"windowDurationMins":10080}}}}"#,
                        ),
                        "no-plan" => Some(
                            r#"{"rateLimits":{"limitId":"codex","primary":{"usedPercent":12}}}"#,
                        ),
                        _ => None,
                    };
                    if let Some(limits) = limits {
                        writeln!(stdout, "{{\"id\":2,\"result\":{limits}}}").unwrap();
                        stdout.flush().unwrap();
                        thread::sleep(LINGER);
                        return;
                    }
                    writeln!(stdout, "{{\"id\":2,\"result\":{{\"rateLimitsByLimitId\":{{\"codex\":{{\"limitId\":\"codex\",\"planType\":\"pro\",\"primary\":{{\"usedPercent\":{used},\"windowDurationMins\":300,\"resetsAt\":2000000000}},\"secondary\":null,\"credits\":{{\"hasCredits\":true,\"unlimited\":false,\"balance\":\"1200\"}},\"rateLimitReachedType\":\"weekly\"}},\"codex_synthetic\":{{\"limitId\":\"codex_synthetic\",\"limitName\":\"Synthetic bucket\",\"primary\":{{\"usedPercent\":12,\"windowDurationMins\":null}},\"secondary\":{{\"usedPercent\":30,\"windowDurationMins\":10080,\"resetsAt\":2000000000}},\"futureField\":{{\"PRIVATE\":\"TOKEN\"}}}},\"broken\":7}}}}}}").unwrap();
                    stdout.flush().unwrap();
                    // Keep the process and pipes alive: success must clean up.
                    thread::sleep(LINGER);
                    return;
                }
                _ => panic!("forbidden account fixture method"),
            }
            stdout.flush().unwrap();
        }
    }

    /// Stands in for `claude --print` in stream-json mode. Anything but the
    /// two control requests fails the fixture.
    fn mock_claude(mode: &str, root: &Path) {
        let mut trace = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("synthetic-calls"))
            .unwrap();
        fs::write(
            root.join("synthetic-config-dir"),
            std::env::var("CLAUDE_CONFIG_DIR").unwrap_or_else(|_| "unset".into()),
        )
        .unwrap();
        for key in ["ANTHROPIC_API_KEY", "CLAUDECODE"] {
            assert!(std::env::var_os(key).is_none(), "{key} was inherited");
        }
        fs::write(
            root.join("synthetic-marker"),
            std::env::var(crate::platform::USAGE_QUERY_VARIABLE).unwrap_or_default(),
        )
        .unwrap();
        let received: Vec<String> = std::env::vars_os()
            .filter_map(|(name, _)| name.into_string().ok())
            .filter(|name| SENTINELS.iter().any(|sent| sent.eq_ignore_ascii_case(name)))
            .collect();
        fs::write(root.join("synthetic-received"), received.join("\n")).unwrap();
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout).unwrap();
        for line in BufReader::new(std::io::stdin().lock()).lines() {
            let value: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
            assert_eq!(
                value["type"], "control_request",
                "a model turn was requested"
            );
            let subtype = value["request"]["subtype"].as_str().unwrap();
            writeln!(trace, "{subtype}").unwrap();
            trace.flush().unwrap();
            let id = value["request_id"].as_str().unwrap();
            let reply = |stdout: &mut std::io::StdoutLock, body: &str| {
                writeln!(stdout, "{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\"request_id\":\"{id}\",\"response\":{body}}}}}").unwrap();
                stdout.flush().unwrap();
            };
            match subtype {
                "initialize" => {
                    writeln!(
                        stdout,
                        "{{\"type\":\"system\",\"subtype\":\"init\",\"note\":\"PRIVATE CONTENT\"}}"
                    )
                    .unwrap();
                    // A reply to some other request must not advance the query.
                    writeln!(stdout, "{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\"request_id\":\"usage\",\"response\":{{\"rate_limits\":{{\"seven_day\":{{\"utilization\":99}}}}}}}}}}").unwrap();
                    let provider = if mode == "claude-api-key" {
                        "anthropicApiKey"
                    } else {
                        "firstParty"
                    };
                    reply(
                        &mut stdout,
                        &format!(
                            "{{\"commands\":[\"PRIVATE CONTENT\"],\"account\":{{\"email\":\"PRIVATE EMAIL\",\"organization\":\"PRIVATE ORG\",\"subscriptionType\":\"Claude Max\",\"apiProvider\":\"{provider}\"}}}}"
                        ),
                    );
                }
                "get_usage" => {
                    assert_eq!(value["request"]["skip_behaviors"], true);
                    match mode {
                        "claude-rejected" => {
                            writeln!(stdout, "{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"error\",\"request_id\":\"{id}\",\"error\":\"PRIVATE TOKEN\"}}}}").unwrap();
                            stdout.flush().unwrap();
                        }
                        "claude-unavailable" => reply(
                            &mut stdout,
                            "{\"rate_limits_available\":false,\"rate_limits\":null}",
                        ),
                        "claude-empty" => reply(
                            &mut stdout,
                            "{\"rate_limits_available\":true,\"rate_limits\":{\"five_hour\":null,\"seven_day\":null}}",
                        ),
                        _ => reply(
                            &mut stdout,
                            "{\"session\":{\"secret\":\"PRIVATE TOKEN\"},\"subscription_type\":\"max\",\"rate_limits_available\":true,\"rate_limits\":{\"five_hour\":null,\"seven_day\":{\"utilization\":37,\"resets_at\":\"2033-05-18T03:33:20.5+00:00\",\"locked_reason\":null},\"seven_day_opus\":null,\"limits\":[{\"kind\":\"weekly_scoped\",\"group\":\"weekly\",\"percent\":91,\"resets_at\":\"2033-05-18T03:33:20Z\",\"scope\":{\"model\":{\"id\":null,\"display_name\":\"Synthetic\"},\"surface\":null},\"is_active\":false}],\"model_scoped\":[{\"display_name\":\"Synthetic\",\"utilization\":90},{\"display_name\":\"Second\",\"utilization\":4}],\"extra_usage\":{\"is_enabled\":false,\"monthly_limit\":null,\"daily\":null},\"spend\":{\"enabled\":false}}}",
                        ),
                    }
                    if mode == "claude-lingers" {
                        // Ignores its closed input: cleanup must still end it.
                        thread::sleep(LINGER);
                    }
                }
                _ => panic!("forbidden usage fixture request"),
            }
        }
        // Input closed after a completed query: a normal exit, as Claude Code
        // makes to save its own state.
        // The reading it fetched, as Claude Code saves it, or one from an
        // hour before that it found in the file and answered from.
        let fetched_ms = match mode {
            "claude-fetches" => Some(now_ms()),
            "claude-finds-old" => Some(now_ms() - 60 * 60 * 1000),
            _ => None,
        };
        if let Some(fetched_ms) = fetched_ms {
            let file = root.join(".claude.json");
            let mut saved: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
            saved["cachedUsageUtilization"] = serde_json::json!({
                "accountUuid": saved["oauthAccount"]["accountUuid"].clone(),
                "fetchedAtMs": fetched_ms,
                "utilization": {"seven_day": {"utilization": 61}},
            });
            fs::write(&file, saved.to_string()).unwrap();
        }
        fs::write(root.join("synthetic-exit"), "clean").unwrap();
    }

    #[test]
    fn claude_query_sends_only_control_requests_and_lets_the_cli_exit() {
        let temp = TempDir::new().unwrap();
        let custom = home(temp.path(), "custom");
        let mut service = service(vec![custom.clone()], "claude-success");
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(row.provider, Provider::Claude);
        assert_eq!(row.home_id, custom.id(Provider::Claude));
        // The absent five-hour window stays unknown. It is not 0%.
        assert!(row.own(WindowKind::Session).is_none());
        let week = row.own(WindowKind::Weekly).unwrap();
        assert_eq!(
            (week.used_percent, week.window_minutes, week.resets_at_ms),
            (37.0, Some(10080), Some(2_000_000_000_500))
        );
        assert_eq!(row.plan.as_deref(), Some("Claude Max"));
        assert_eq!(
            row.status.extra_usage.as_deref(),
            Some("extra usage disabled")
        );
        // `limits` names the period; `model_scoped` adds what it lacks.
        let scoped: Vec<_> = row
            .scoped()
            .iter()
            .map(|w| (w.scope.as_deref(), w.kind, w.used_percent, w.window_minutes))
            .collect();
        assert_eq!(
            scoped,
            [
                (Some("Synthetic"), WindowKind::Weekly, 91.0, Some(10_080)),
                (Some("Second"), WindowKind::Weekly, 4.0, None)
            ]
        );
        assert_eq!(row.scoped()[0].resets_at_ms, Some(2_000_000_000_000));
        assert!(row.status.live && row.status.error.is_none() && row.observed_at_ms.is_some());
        // Live windows are read at the query time.
        assert!(
            row.windows
                .iter()
                .all(|w| Some(w.observed_at_ms) == row.observed_at_ms)
        );
        assert!(row.source.contains("Claude Code usage query"));
        assert!(!serde_json::to_string(&row).unwrap().contains("PRIVATE"));
        assert_eq!(
            fs::read_to_string(custom.path.join("synthetic-calls")).unwrap(),
            "initialize\nget_usage\n"
        );
        assert_eq!(
            fs::read_to_string(custom.path.join("synthetic-exit")).unwrap(),
            "clean"
        );
        // A custom home is selected explicitly. The default home is not, since
        // that would move Claude Code's account file.
        assert_eq!(
            PathBuf::from(fs::read_to_string(custom.path.join("synthetic-config-dir")).unwrap()),
            custom.path
        );
        let default = home(temp.path(), ".claude");
        let result = query(
            &default,
            &ClaudeConfigDir::Unset,
            &mock_launcher("claude-success"),
            HANG,
            &not_cancelled(),
            &mut || true,
        );
        assert!(matches!(result, Ok(Ok(_))), "{result:?}");
        assert_eq!(
            fs::read_to_string(default.path.join("synthetic-config-dir")).unwrap(),
            "unset"
        );
    }

    /// Variables a test hands the query's Claude Code: of the sign-in
    /// families, in the cases Windows finds them under, and the last of
    /// none. The mock records each it receives, in any case.
    const SENTINELS: [&str; 9] = [
        "ANTHROPIC_API_KEY",
        "Anthropic_Base_Url",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_SECURESTORAGE_CONFIG_DIR",
        "CLAUDE_CODE_CUSTOM_OAUTH_URL",
        "CLAUDE_CODE_HOST_OWNED_CONFIG_DIR",
        "ANTHROPIC_PROFILE",
        "TTAM_TEST_UNRELATED_PROXY",
    ];

    /// A variable under which Claude Code may use another sign-in, or keep
    /// its sign-in or account file elsewhere, would make the query answer
    /// for that sign-in, shown as the home's. Every other variable, such as
    /// a proxy, still reaches it.
    #[test]
    fn a_claude_query_receives_no_variable_that_gives_claude_code_another_sign_in() {
        let temp = TempDir::new().unwrap();
        let custom = home(temp.path(), "custom");
        let mut launcher = mock_launcher("claude-success");
        let mut sent: Vec<&str> = SENTINELS.to_vec();
        // Elsewhere two cases of one name are two variables.
        if cfg!(unix) {
            sent.push("anthropic_api_key");
        }
        launcher.inherit = sent
            .iter()
            .map(|name| (name.into(), "synthetic".into()))
            .collect();
        let result = query(
            &custom,
            &ClaudeConfigDir::Set(custom.path.clone()),
            &launcher,
            HANG,
            &not_cancelled(),
            &mut || true,
        );
        assert!(matches!(result, Ok(Ok(_))), "{result:?}");
        let received = fs::read_to_string(custom.path.join("synthetic-received")).unwrap();
        let received: Vec<&str> = received.lines().collect();
        assert_eq!(received, ["TTAM_TEST_UNRELATED_PROXY"]);
    }

    #[test]
    fn claude_failures_are_explicit_sanitized_and_never_wait_out_the_grace() {
        for (mode, expected) in [
            ("claude-rejected", "rejected the usage query"),
            ("claude-empty", "no valid usage windows"),
        ] {
            let temp = TempDir::new().unwrap();
            let mut service = service(vec![home(temp.path(), "first")], mode);
            service.poll(1000, false, &[]);
            let rows = settle(&mut service, 1000, &[]);
            let error = rows[0].status.error.as_deref().unwrap();
            assert!(error.contains(expected), "mode {mode}: {error}");
            assert!(!error.contains("PRIVATE"));
            assert!(rows[0].observed_at_ms.is_none() && rows[0].status.unavailable.is_none());
        }
        // A child that ignores its closed input is killed after the grace.
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        let started = Instant::now();
        let result = query(
            &home,
            &ClaudeConfigDir::Set(home.path.clone()),
            &mock_launcher("claude-lingers"),
            HANG,
            &not_cancelled(),
            &mut || true,
        );
        assert!(matches!(result, Ok(Ok(_))), "{result:?}");
        // It would linger far longer: cleanup ended it.
        assert!((CLAUDE_EXIT_GRACE..HANG).contains(&started.elapsed()));
        assert!(!home.path.join("synthetic-exit").exists());
    }

    #[test]
    fn an_account_without_plan_usage_is_unavailable_not_failed_and_never_backs_off() {
        for (mode, expected) in [
            ("claude-api-key", "does not expose subscription usage"),
            ("claude-unavailable", "does not expose subscription usage"),
            ("apikey", "does not expose ChatGPT plan usage"),
            ("signed-out", "no signed-in account"),
        ] {
            let temp = TempDir::new().unwrap();
            let home = home(temp.path(), "first");
            let mut service = service(vec![home.clone()], mode);
            // A passive reading older than the answer is not shown for it.
            let provider = service.slots[0].provider;
            let mut passive = service.passive(provider, &home);
            passive.plan = Some("Synthetic plan".into());
            passive.windows = used(50.0);
            passive.observed_at_ms = Some(5);
            let passive = [passive];
            service.poll(1000, false, &passive);
            let row = settle(&mut service, 1000, &passive).remove(0);
            let reason = row.status.unavailable.as_deref().unwrap();
            assert!(reason.contains(expected), "mode {mode}: {reason}");
            assert!(row.status.error.is_none(), "mode {mode}");
            assert!(row.observed_at_ms.is_none() && row.own(WindowKind::Session).is_none());
            // Claude's plan is the account file's on every row; Codex shows
            // only a plan its answer names.
            let plan = (provider == Provider::Claude).then_some("Synthetic plan");
            assert_eq!(row.plan.as_deref(), plan, "mode {mode}");
            // Asked again at one long interval, however often it answers so.
            for round in 1..=2 {
                let at = 1000 + round * UNAVAILABLE_RECHECK_MS;
                // A Claude home's resets, asked on their own, have answered.
                service.poll(at - 1, false, &passive);
                service.service.settle();
                let before = service.poll(at - 1, false, &passive);
                assert!(!before[0].status.refreshing, "mode {mode} round {round}");
                assert!(service.poll(at, false, &passive)[0].status.refreshing);
                let row = settle(&mut service, at, &passive).remove(0);
                assert!(row.status.unavailable.is_some() && row.status.error.is_none());
            }
        }
    }

    #[test]
    fn failures_back_off_and_a_forced_refresh_retries_at_once() {
        let temp = TempDir::new().unwrap();
        let mut service = Live::new(LiveUsageService::new(
            None,
            PerProvider::claude_codex(
                vec![home(temp.path(), "claude")],
                vec![home(temp.path(), "codex")],
            ),
            &crate::settings::queries_with(PerProvider::claude_codex(
                Some(temp.path().join("missing-claude.exe")),
                Some(temp.path().join("missing-codex.exe")),
            )),
        ));
        let attempts = |service: &Live| -> Vec<_> {
            service
                .slots
                .iter()
                .map(|s| s.state.usage.last_attempt)
                .collect()
        };
        // Each poll after every query before it has answered: a Claude
        // home's sign-in is read before its launcher is needed, and its
        // usage waits for its resets asked on their own.
        let poll = |service: &mut Live, at_ms: u64, force: bool| {
            service.service.settle();
            service.poll(at_ms, force, &[])
        };
        poll(&mut service, 1000, false);
        let rows = poll(&mut service, 1000, false);
        assert!(rows[0].status.error.as_ref().unwrap().contains("Claude"));
        assert!(rows[1].status.error.as_ref().unwrap().contains("Codex"));
        // A Codex failure doubles its wait, two quadruple it, then it is
        // capped. A Claude home waits its five minutes, the cap, throughout.
        poll(&mut service, 1000 + 2 * CADENCE_MS - 1, false);
        assert_eq!(attempts(&service), [Some(at(1000)); 2]);
        let second = 1000 + 2 * CADENCE_MS;
        poll(&mut service, second, false);
        assert_eq!(attempts(&service), [Some(at(1000)), Some(at(second))]);
        let claude = 1000 + BACKOFF_MAX_MS;
        poll(&mut service, claude - 1, false);
        assert_eq!(attempts(&service), [Some(at(1000)), Some(at(second))]);
        poll(&mut service, claude, false);
        assert_eq!(attempts(&service), [Some(at(claude)), Some(at(second))]);
        let forced = second + 4 * CADENCE_MS - 1;
        poll(&mut service, forced, false);
        assert_eq!(attempts(&service), [Some(at(claude)), Some(at(second))]);
        poll(&mut service, forced, true);
        assert_eq!(attempts(&service), [Some(at(forced)); 2]);
        service.service.settle();
        for slot in &mut service.slots {
            slot.state.usage.failures = 30;
        }
        service.poll(forced + BACKOFF_MAX_MS - 1, false, &[]);
        assert_eq!(attempts(&service), [Some(at(forced)); 2]);
        poll(&mut service, forced + BACKOFF_MAX_MS, false);
        assert_eq!(attempts(&service), [Some(at(forced + BACKOFF_MAX_MS)); 2]);
    }

    /// A service whose only home has answered with `reading` and that starts
    /// no query.
    fn answered(provider: Provider, home: &Home, reading: AccountUsage) -> Live {
        let mut homes = PerProvider::default();
        homes[provider] = vec![home.clone()];
        let mut service = Live::new(LiveUsageService::new(None, homes, &missing_binaries()));
        service.stopped = true;
        // Learn which account is signed in, so the answer is that account's.
        service.poll(0, false, &[]);
        service.slots[0].state.usage.answer = Some(Answer::Reading(Box::new(reading.into())));
        service
    }

    #[test]
    fn a_live_reading_matches_its_provider_replaces_windows_and_keeps_the_account_file_plan() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "shared");
        let mut live = answered(Provider::Claude, &home, empty(Provider::Claude, &home));
        let mut passive = vec![
            live.passive(Provider::Claude, &home),
            live.passive(Provider::Codex, &home),
        ];
        passive[0].plan = Some("Claude Max 20x".into());
        passive[0].windows = used(80.0);
        passive[0].observed_at_ms = Some(5);
        // Same path, other provider: the IDs differ, so neither row may leak.
        let mut reading = empty(Provider::Claude, &home);
        reading.windows = vec![UsageWindow {
            kind: WindowKind::Weekly,
            ..used_at(12.0, 9000).remove(0)
        }];
        reading.observed_at_ms = Some(9000);
        live.slots[0].state.usage.answer = Some(Answer::Reading(Box::new(reading.into())));
        let rows = live.poll(9000, false, &passive);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].plan.as_deref(), Some("Claude Max 20x"));
        assert!(rows[0].own(WindowKind::Session).is_none());
        assert_eq!(rows[0].own(WindowKind::Weekly).unwrap().used_percent, 12.0);
        assert_eq!(rows[0].observed_at_ms, Some(9000));
        assert!(rows[1].observed_at_ms.is_none() && !rows[1].status.live);
        let mut named = empty(Provider::Claude, &home);
        named.plan = Some("Claude Ultra".into());
        named.observed_at_ms = Some(9001);
        live.slots[0].state.usage.answer = Some(Answer::Reading(Box::new(named.into())));
        // The account file names the plan, also where the child names it
        // otherwise; the child's label stands in only where the file gives none.
        let rows = live.poll(9001, false, &passive);
        assert_eq!(rows[0].plan.as_deref(), Some("Claude Max 20x"));
        passive[0].plan = None;
        let rows = live.poll(9001, false, &passive);
        assert_eq!(rows[0].plan.as_deref(), Some("Claude Ultra"));
        // Also under a newer passive reading, whose windows are the ones shown.
        passive[0].windows = used_at(80.0, 9002);
        passive[0].observed_at_ms = Some(9002);
        let rows = live.poll(9002, false, &passive);
        assert_eq!(rows[0].plan.as_deref(), Some("Claude Ultra"));
        assert_eq!(rows[0].observed_at_ms, Some(9002));
        assert_eq!(rows[0].own(WindowKind::Session).unwrap().used_percent, 80.0);
    }

    #[test]
    fn a_live_reading_replaces_scoped_windows_and_a_pending_query_keeps_them() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "shared");
        let limit = |scope: &str, share| UsageWindow {
            scope: Some(scope.into()),
            kind: WindowKind::Weekly,
            ..used(share).remove(0)
        };
        // A pending or failed query keeps the passive windows.
        let mut pending = service(vec![home.clone()], "claude-success");
        pending.sources[Provider::Claude] = Some(Err("synthetic failure".into()));
        let mut passive = vec![pending.passive(Provider::Claude, &home)];
        passive[0].observed_at_ms = Some(5);
        passive[0].windows = vec![limit("Synthetic", 80.0), limit("Old", 10.0)];
        let rows = pending.poll(1000, false, &passive);
        assert_eq!(rows[0].scoped().len(), 2);
        assert!(rows[0].status.refreshing, "{:?}", rows[0]);
        pending.service.settle();
        let rows = pending.poll(1000, false, &passive);
        assert_eq!(rows[0].scoped().len(), 2);
        assert_eq!(rows[0].status.error.as_deref(), Some("synthetic failure"));
        // A live reading replaces them, also with fewer or none.
        let mut reading = empty(Provider::Claude, &home);
        reading.observed_at_ms = Some(9000);
        reading.windows = vec![limit("Synthetic", 12.0)];
        let mut live = answered(Provider::Claude, &home, reading);
        passive[0].sign_in = live.passive(Provider::Claude, &home).sign_in;
        let rows = live.poll(9000, false, &passive);
        assert_eq!(rows[0].scoped().len(), 1);
        assert_eq!(rows[0].scoped()[0].used_percent, 12.0);
        let mut none = empty(Provider::Claude, &home);
        none.observed_at_ms = Some(9500);
        live.slots[0].state.usage.answer = Some(Answer::Reading(Box::new(none.into())));
        let rows = live.poll(9500, false, &passive);
        assert!(rows[0].windows.is_empty());
    }

    #[test]
    fn construction_without_poll_and_empty_profiles_spawn_nothing() {
        let temp = TempDir::new().unwrap();
        let profile = home(temp.path(), "first");
        let service = service(vec![profile.clone()], "success");
        assert!(!profile.path.join("synthetic-calls").exists());
        drop(service);
        assert!(!profile.path.join("synthetic-calls").exists());
        let mut empty = self::service(Vec::new(), "success");
        assert!(empty.poll(1, true, &[]).is_empty());
    }

    #[test]
    fn a_provider_switched_off_starts_no_query_while_the_other_does() {
        let temp = TempDir::new().unwrap();
        let claude = home(temp.path(), "claude");
        let codex = home(temp.path(), "codex");
        let mut queries = missing_binaries();
        queries[Provider::Codex].enabled = false;
        let mut service = Live::new(LiveUsageService::new(
            None,
            PerProvider::claude_codex(vec![claude.clone()], vec![codex.clone()]),
            &queries,
        ));
        service.sources[Provider::Claude] =
            Some(Ok(Source::Child(mock_launcher("claude-success"))));
        service.timeout = HANG;
        // A home found later is not queried either.
        let found = home(temp.path(), "codex-found");
        service.set_homes(Provider::Codex, &[codex.clone(), found.clone()]);
        let passive = vec![
            service.passive(Provider::Codex, &codex),
            service.passive(Provider::Codex, &found),
        ];
        // The switched-off provider's rows pass through as the passive
        // readers gave them.
        let unchanged = |rows: &[AccountUsage]| {
            serde_json::to_value(&rows[..2]).unwrap() == serde_json::to_value(&passive).unwrap()
        };
        let rows = service.poll(1, true, &passive);
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(unchanged(&rows), "{rows:?}");
        assert!(rows[2].status.refreshing);
        let rows = settle(&mut service, 2, &passive);
        assert!(unchanged(&rows), "{rows:?}");
        assert_eq!(rows[2].provider, Provider::Claude);
        assert!(rows[2].status.live, "{:?}", rows[2]);
        assert!(claude.path.join("synthetic-calls").exists());
    }

    /// A home whose directory is missing shows its passive entry, with no
    /// query and no failure, and is asked as soon as the directory appears.
    #[test]
    fn a_missing_home_is_not_queried_until_its_directory_appears() {
        let temp = TempDir::new().unwrap();
        let missing = Home {
            path: temp.path().join("claude-missing"),
            label: "claude-missing".into(),
            origin: crate::model::Origin::Named,
        };
        let mut service = service(vec![missing.clone()], "claude-success");
        let passive = vec![service.passive(Provider::Claude, &missing)];
        for at_ms in [1, 2] {
            let rows = service.poll(at_ms, true, &passive);
            assert_eq!(
                serde_json::to_value(&rows).unwrap(),
                serde_json::to_value(&passive).unwrap()
            );
        }
        assert!(!missing.path.exists());
        fs::create_dir_all(&missing.path).unwrap();
        assert!(service.poll(3, false, &passive)[0].status.refreshing);
        let rows = settle(&mut service, 4, &passive);
        assert!(rows[0].status.live, "{:?}", rows[0]);
    }

    #[test]
    fn missing_binary_returns_explicit_error_without_processes() {
        let temp = TempDir::new().unwrap();
        let profile = home(temp.path(), "first");
        let mut service = Live::new(LiveUsageService::new(
            None,
            PerProvider::claude_codex(Vec::new(), vec![profile.clone()]),
            &crate::settings::queries_with(PerProvider::claude_codex(
                None,
                Some(temp.path().join("missing-codex.exe")),
            )),
        ));
        let rows = service.poll(1, false, &[]);
        assert!(!rows[0].status.refreshing);
        assert!(
            rows[0]
                .status
                .error
                .as_ref()
                .unwrap()
                .contains("executable was not found")
        );
        assert!(!profile.path.join("synthetic-calls").exists());
    }

    #[test]
    fn query_order_scoping_multiple_profiles_and_one_minute_cadence() {
        let temp = TempDir::new().unwrap();
        let homes = vec![home(temp.path(), "first"), home(temp.path(), "second")];
        let mut service = service(homes.clone(), "success");
        // The second query process waits for the first to end.
        assert_eq!(refreshing(&service.poll(1000, false, &[])), [true, false]);
        let rows = settle(&mut service, 1000, &[]);
        assert_eq!(rows[0].own(WindowKind::Session).unwrap().used_percent, 42.0);
        assert_eq!(rows[1].own(WindowKind::Session).unwrap().used_percent, 71.0);
        assert!(rows.iter().all(|row| row.status.live
            && row.status.error.is_none()
            && row.observed_at_ms.is_some()));
        assert_eq!(
            rows[0].status.credits.as_ref().unwrap().balance.as_deref(),
            Some("1200")
        );
        assert_eq!(rows[0].status.limited.as_deref(), Some("weekly"));
        // Another bucket's windows are scoped to its name. A window without a
        // length is kept; a malformed bucket is skipped.
        let scoped: Vec<_> = rows[0]
            .scoped()
            .iter()
            .map(|w| {
                (
                    w.scope.as_deref(),
                    w.kind,
                    w.used_percent,
                    w.window_minutes,
                    w.resets_at_ms,
                    Some(w.observed_at_ms),
                )
            })
            .collect();
        let at = rows[0].observed_at_ms;
        assert_eq!(
            scoped,
            [
                (
                    Some("Synthetic bucket"),
                    WindowKind::Session,
                    12.0,
                    None,
                    None,
                    at
                ),
                (
                    Some("Synthetic bucket"),
                    WindowKind::Weekly,
                    30.0,
                    Some(10_080),
                    Some(2_000_000_000_000),
                    at
                ),
            ]
        );
        let serialized = serde_json::to_string(&rows).unwrap();
        assert!(!serialized.contains("PRIVATE"));
        assert!(!serialized.contains("email"));
        for home in &homes {
            assert_eq!(
                fs::read_to_string(home.path.join("synthetic-calls")).unwrap(),
                "initialize\ninitialized\naccount/read\naccount/rateLimits/read\n"
            );
        }
        assert!(
            service
                .poll(1000 + CADENCE_MS - 1, false, &[])
                .iter()
                .all(|r| !r.status.refreshing)
        );
        assert_eq!(
            refreshing(&service.poll(1000 + CADENCE_MS, false, &[])),
            [true, false]
        );
        service.shutdown();
    }

    /// Which of `homes` a poll at `at_ms` asks, `u` pressed when `force`,
    /// told that a session works in those `working` marks.
    fn asked_at(
        service: &mut Live,
        homes: &[Home],
        working: &[bool],
        at_ms: u64,
        force: bool,
    ) -> Vec<bool> {
        let calls = |home: &Home| {
            fs::read_to_string(home.path.join("synthetic-calls"))
                .map_or(0, |calls| calls.matches("account/rateLimits/read").count())
        };
        service.working = Some(
            homes
                .iter()
                .zip(working)
                .filter(|(_, working)| **working)
                .map(|(home, _)| (Provider::Codex, home.id(Provider::Codex)))
                .collect(),
        );
        let before: Vec<usize> = homes.iter().map(calls).collect();
        service.poll(at_ms, force, &[]);
        settle(service, at_ms, &[]);
        homes
            .iter()
            .map(calls)
            .zip(before)
            .map(|(after, before)| after > before)
            .collect()
    }

    /// A home in which no session works is asked every five minutes.
    #[test]
    fn an_idle_home_is_asked_every_five_minutes() {
        let temp = TempDir::new().unwrap();
        let homes = [home(temp.path(), "idle")];
        sign_in(&homes[0].path, "synthetic-account");
        let mut service = service(homes.to_vec(), "success");
        let mut asked = |at_ms| asked_at(&mut service, &homes, &[false], at_ms, false);
        assert_eq!(asked(1000), [true]);
        assert_eq!(asked(1000 + CADENCE_MS), [false]);
        assert_eq!(asked(1000 + IDLE_CADENCE_MS - 1), [false]);
        assert_eq!(asked(1000 + IDLE_CADENCE_MS), [true]);
        service.shutdown();
    }

    #[test]
    fn a_working_home_is_asked_every_minute() {
        let temp = TempDir::new().unwrap();
        let homes = [home(temp.path(), "working")];
        sign_in(&homes[0].path, "synthetic-account");
        let mut service = service(homes.to_vec(), "success");
        let mut asked = |at_ms| asked_at(&mut service, &homes, &[true], at_ms, false);
        assert_eq!(asked(1000), [true]);
        assert_eq!(asked(1000 + CADENCE_MS - 1), [false]);
        assert_eq!(asked(1000 + CADENCE_MS), [true]);
        assert_eq!(asked(1000 + 2 * CADENCE_MS), [true]);
        service.shutdown();
    }

    /// A home that turns working is asked once its last query is a minute
    /// old: at once when it is older, and not before.
    #[test]
    fn a_home_that_turns_working_is_asked_once_its_last_query_is_a_minute_old() {
        let temp = TempDir::new().unwrap();
        let homes = [home(temp.path(), "early"), home(temp.path(), "late")];
        sign_in(&homes[0].path, "synthetic-early");
        sign_in(&homes[1].path, "synthetic-late");
        let mut service = service(homes.to_vec(), "success");
        let mut asked = |working, at_ms| asked_at(&mut service, &homes, working, at_ms, false);
        assert_eq!(asked(&[false, false], 1000), [true, true]);
        assert_eq!(asked(&[true, false], 1000 + CADENCE_MS / 2), [false, false]);
        assert_eq!(asked(&[true, false], 1000 + CADENCE_MS - 1), [false, false]);
        assert_eq!(
            asked(&[true, true], 1000 + 3 * CADENCE_MS / 2),
            [true, true]
        );
        service.shutdown();
    }

    /// A home stays active for two minutes after the last poll that saw a
    /// session work in it: a turn that just ended still moves the figures.
    #[test]
    fn a_home_stays_active_two_minutes_after_its_last_working_session() {
        let temp = TempDir::new().unwrap();
        let homes = [home(temp.path(), "home")];
        sign_in(&homes[0].path, "synthetic-account");
        let mut service = service(homes.to_vec(), "success");
        let mut asked = |working, at_ms| asked_at(&mut service, &homes, &[working], at_ms, false);
        assert_eq!(asked(true, 1000), [true]);
        assert_eq!(asked(false, 1000 + CADENCE_MS), [true]);
        assert_eq!(asked(false, 1000 + 2 * CADENCE_MS), [false]);
        assert_eq!(asked(false, 1000 + CADENCE_MS + IDLE_CADENCE_MS), [true]);
        service.shutdown();
    }

    /// `u` asks a home at once, whether a session works in it or not.
    #[test]
    fn u_asks_a_home_at_once_whether_it_works_or_not() {
        let temp = TempDir::new().unwrap();
        let homes = [home(temp.path(), "idle"), home(temp.path(), "working")];
        sign_in(&homes[0].path, "synthetic-idle");
        sign_in(&homes[1].path, "synthetic-working");
        let mut service = service(homes.to_vec(), "success");
        let working = [false, true];
        assert_eq!(
            asked_at(&mut service, &homes, &working, 1000, false),
            [true, true]
        );
        assert_eq!(
            asked_at(&mut service, &homes, &working, 2000, true),
            [true, true]
        );
        service.shutdown();
    }

    /// The cadence is per home: two homes signed in to one account are each
    /// asked, and each at most once a minute while its sign-in stays the
    /// same. A home that another account signs in to is asked at once, and
    /// its minute starts again from then.
    #[test]
    fn two_homes_of_one_sign_in_are_each_asked_once_a_minute() {
        let temp = TempDir::new().unwrap();
        let homes = vec![home(temp.path(), "first"), home(temp.path(), "second")];
        for home in &homes {
            sign_in(&home.path, "synthetic-account");
        }
        let mut service = service(homes.clone(), "success");
        let calls = |home: &Home| {
            fs::read_to_string(home.path.join("synthetic-calls"))
                .map_or(0, |calls| calls.matches("account/rateLimits/read").count())
        };
        // Which homes a poll at `at_ms` asks, one after the other.
        let mut queried = |at_ms: u64| {
            let before: Vec<usize> = homes.iter().map(calls).collect();
            service.poll(at_ms, false, &[]);
            settle(&mut service, at_ms, &[]);
            let after = homes.iter().map(calls);
            after
                .zip(before)
                .map(|(after, before)| after > before)
                .collect::<Vec<_>>()
        };
        assert_eq!(queried(1000), [true, true]);
        assert_eq!(queried(1000 + CADENCE_MS - 1), [false, false]);
        assert_eq!(queried(1000 + CADENCE_MS), [true, true]);
        sign_in(&homes[0].path, "synthetic-other");
        let switched = 1001 + CADENCE_MS;
        assert_eq!(queried(switched), [true, false]);
        assert_eq!(queried(2000 + CADENCE_MS), [false, false]);
        assert_eq!(queried(1000 + 2 * CADENCE_MS), [false, true]);
        assert_eq!(queried(switched + CADENCE_MS), [true, false]);
        assert_eq!((calls(&homes[0]), calls(&homes[1])), (4, 3));
        service.shutdown();
    }

    #[test]
    fn errors_timeout_and_output_limits_are_bounded_and_sanitized() {
        for (mode, expected) in [
            ("error", "code -32001"),
            ("timeout", "deadline"),
            ("huge", "line limit"),
            ("stderr", "read limit"),
            ("truncated", "closed"),
        ] {
            let temp = TempDir::new().unwrap();
            let mut service = service(vec![home(temp.path(), "first")], mode);
            // Only the timeout case needs a short deadline. The others must
            // finish before it, even on a loaded machine.
            if mode == "timeout" {
                service.timeout = Duration::from_millis(250);
            }
            service.poll(1000, false, &[]);
            let rows = settle(&mut service, 1000, &[]);
            let error = rows[0].status.error.as_deref().unwrap();
            assert!(error.contains(expected), "mode {mode}: {error}");
            assert!(!error.contains("PRIVATE"));
            assert!(rows[0].observed_at_ms.is_none());
        }
    }

    #[test]
    fn a_failed_refresh_shows_the_newer_of_the_kept_and_the_passive_reading_and_the_failure() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        let mut service = service(vec![home.clone()], "success");
        service.poll(1000, false, &[]);
        let first = settle(&mut service, 1000, &[]).remove(0);
        let kept_at = first.observed_at_ms.unwrap();
        service.sources[Provider::Codex] = Some(Ok(Source::Child(mock_launcher("error"))));
        assert!(service.poll(1001, true, &[])[0].status.refreshing);
        // An older passive reading yields to the kept live one.
        let mut passive = service.passive(Provider::Codex, &home);
        passive.windows = used_at(9.0, kept_at - 1);
        passive.observed_at_ms = Some(kept_at - 1);
        let failed = settle(&mut service, 1001, std::slice::from_ref(&passive)).remove(0);
        assert_eq!(failed.observed_at_ms, Some(kept_at));
        assert_eq!(failed.own(WindowKind::Session).unwrap().used_percent, 42.0);
        // The failure says nothing of figures under five minutes old.
        assert!(failed.status.live && failed.status.error.is_none());
        let failed = service
            .stale(1001, std::slice::from_ref(&passive))
            .remove(0);
        assert_eq!(failed.observed_at_ms, Some(kept_at));
        assert!(
            failed
                .status
                .error
                .as_deref()
                .unwrap()
                .contains("code -32001")
        );
        assert!(!failed.status.live);
        assert!(failed.source.contains("cached"));
        // A newer one, as Claude Code writes its own cache during a query,
        // wins, and the row still says that the refresh failed.
        passive.windows = used_at(9.0, kept_at + 1);
        passive.observed_at_ms = Some(kept_at + 1);
        let newer = service.poll(1002, false, &[passive]).remove(0);
        assert_eq!(newer.observed_at_ms, Some(kept_at + 1));
        assert_eq!(newer.own(WindowKind::Session).unwrap().used_percent, 9.0);
        assert!(
            newer
                .status
                .error
                .as_deref()
                .unwrap()
                .contains("code -32001")
        );
        assert!(!newer.status.refreshing);
    }

    #[test]
    fn an_answer_for_the_account_signed_in_before_is_discarded() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        let mut service = service(vec![home.clone()], "success");
        sign_in(&home.path, "synthetic-a");
        assert!(service.poll(1000, false, &[])[0].status.refreshing);
        // The mock has answered; the service has not taken the answer yet.
        let calls = home.path.join("synthetic-calls");
        wait_until("no answer", || answer_waits(&service));
        // Another account signs in: the late answer is not shown for it, and
        // the new account is asked at once.
        sign_in(&home.path, "synthetic-b");
        let row = service.poll(1001, false, &[]).remove(0);
        assert!(row.observed_at_ms.is_none() && row.own(WindowKind::Session).is_none());
        assert!(row.status.error.is_none() && row.status.refreshing);
        let row = settle(&mut service, 1001, &[]).remove(0);
        assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 71.0);
        assert_eq!(
            fs::read_to_string(&calls)
                .unwrap()
                .matches("rateLimits")
                .count(),
            2
        );
        // When the account changes again, the kept reading is dropped, and so
        // is a passive row still read for the account before.
        let mut stale = service.passive(Provider::Codex, &home);
        sign_in(&home.path, "synthetic-a");
        stale.windows = used(71.0);
        stale.observed_at_ms = Some(now_ms());
        let row = service.poll(1002, false, &[stale]).remove(0);
        assert!(row.observed_at_ms.is_none() && row.status.refreshing);
        service.shutdown();
    }

    /// While a pass cannot look at a home, as a share that stopped answering
    /// reports its files as missing, its sign-in and what it showed are kept,
    /// not live, and nothing is asked or taken; a pass that looks at it again
    /// goes on with the same sign-in.
    #[test]
    fn a_home_that_could_not_be_looked_at_is_held_as_it_is() {
        let temp = TempDir::new().unwrap();
        let share = temp.path().join("share");
        let away = temp.path().join("away");
        let home = home(&share, "first");
        let calls = || {
            fs::read_to_string(away.join("first").join("synthetic-calls"))
                .or_else(|_| fs::read_to_string(home.path.join("synthetic-calls")))
                .unwrap()
                .matches("rateLimits")
                .count()
        };
        let mut service = service(vec![home.clone()], "success");
        sign_in(&home.path, "synthetic-a");
        service.poll(1000, false, &[]);
        let first = settle(&mut service, 1000, &[]).remove(0);
        assert!(first.status.live && first.sign_in.is_some());
        let held = |service: &mut Live, at_ms: u64, force: bool| {
            let row = service.poll(at_ms, force, &[]).remove(0);
            assert_eq!(row.sign_in, first.sign_in);
            assert_eq!(row.observed_at_ms, first.observed_at_ms);
            assert_eq!(row.windows, first.windows);
            assert!(!row.status.live && !row.status.refreshing, "{row:?}");
            assert_eq!(
                row.status.error.as_deref(),
                Some(crate::account_usage::UNKNOWN_HOME)
            );
        };
        fs::rename(&share, &away).unwrap();
        held(&mut service, 1001, false);
        held(&mut service, 1002, true);
        assert_eq!(calls(), 1);
        // Back, the same sign-in is shown live, and the query asked for
        // meanwhile starts.
        fs::rename(&away, &share).unwrap();
        let back = service.poll(1003, false, &[]).remove(0);
        assert_eq!(back.sign_in, first.sign_in);
        assert_eq!(back.observed_at_ms, first.observed_at_ms);
        assert!(back.status.live && back.status.error.is_none(), "{back:?}");
        assert!(back.status.refreshing);
        // An answer that arrives while the home cannot be looked at waits
        // until it can.
        wait_until("no answer", || answer_waits(&service));
        fs::rename(&share, &away).unwrap();
        held(&mut service, 1004, false);
        fs::rename(&away, &share).unwrap();
        let answered = service.poll(1005, false, &[]).remove(0);
        assert_eq!(answered.sign_in, first.sign_in);
        assert!(answered.observed_at_ms >= first.observed_at_ms);
        assert!(answered.status.live && !answered.status.refreshing);
        assert_eq!(calls(), 2);
    }

    /// `ttam usage` asks nothing of a home its pass could not look at, also
    /// when the home is back while it runs, and is incomplete.
    #[test]
    fn a_usage_report_with_a_home_that_could_not_be_looked_at_is_incomplete() {
        let temp = TempDir::new().unwrap();
        let share = temp.path().join("share");
        let away = temp.path().join("away");
        let home = home(&share, "first");
        sign_in(&home.path, "synthetic-a");
        let Live {
            service,
            mut sign_ins,
            ..
        } = service(vec![home.clone()], "success");
        let mut looks = Looks::default();
        fs::rename(&share, &away).unwrap();
        assert_eq!(looks.presence(&home.path), Presence::Unknown);
        fs::rename(&away, &share).unwrap();
        let report = crate::usage::report(
            &PerProvider::claude_codex(Vec::new(), vec![home.clone()]),
            &mut looks,
            &mut sign_ins,
            crate::account_usage::AccountUsageCollector::new(),
            Some(service),
            Vec::new(),
            &crate::model::Moment::now,
        );
        assert_eq!(report.homes[0].present, None);
        // The home is listed, with its row.
        assert_eq!(report.account_usage.len(), 1);
        let row = &report.account_usage[0];
        assert_eq!(row.sign_in, None);
        assert_eq!(
            row.status.error.as_deref(),
            Some(crate::account_usage::UNKNOWN_HOME)
        );
        assert!(!report.complete());
        assert!(!home.path.join("synthetic-calls").exists());
    }

    /// Keeps a file from being read, its length and write time unchanged, as
    /// a writer's lock on Windows does.
    struct Unreadable {
        #[cfg(windows)]
        _lock: fs::File,
        #[cfg(unix)]
        path: PathBuf,
    }

    impl Unreadable {
        fn new(path: &Path) -> Self {
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                let lock = fs::OpenOptions::new().read(true).share_mode(0).open(path);
                Self {
                    _lock: lock.unwrap(),
                }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
                Self { path: path.into() }
            }
        }
    }

    #[cfg(unix)]
    impl Drop for Unreadable {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
        }
    }

    #[test]
    fn an_answer_for_the_old_account_waits_out_an_unreadable_sign_in_and_is_discarded() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        sign_in(&home.path, "synthetic-a");
        let mut service = service(vec![home.clone()], "success");
        assert!(service.poll(1000, false, &[])[0].status.refreshing);
        // A's answer is in; the service has not taken it yet.
        let calls = home.path.join("synthetic-calls");
        wait_until("no answer", || answer_waits(&service));
        // B signs in, and its sign-in cannot be read for one poll.
        sign_in(&home.path, "synthetic-b");
        let auth = home.path.join("auth.json");
        let lock = Unreadable::new(&auth);
        if fs::read(&auth).is_ok() {
            eprintln!("skipped: this user can read any file");
            return;
        }
        let during = service.poll(1001, false, &[]).remove(0);
        assert_eq!(
            during.own(WindowKind::Session).map(|w| w.used_percent),
            None,
            "A's answer was taken"
        );
        assert_eq!(
            during.status.error.as_deref(),
            Some(Unknown::Unreadable.why())
        );
        drop(lock);
        let row = settle(&mut service, 1002, &[]).remove(0);
        assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 71.0);
        assert!(row.status.error.is_none());
        let asked = fs::read_to_string(&calls).unwrap();
        assert_eq!(asked.matches("rateLimits").count(), 2);
        service.shutdown();
    }

    #[test]
    fn a_locked_sign_in_is_not_taken_for_a_signed_out_home_and_is_asked_again_once_it_opens() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        sign_in(&home.path, "synthetic-a");
        let mut service = service(vec![home.clone()], "reads-sign-in");
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 42.0);
        // Locked, unchanged: Codex cannot read it and finds no account.
        let auth = home.path.join("auth.json");
        let lock = Unreadable::new(&auth);
        if fs::read(&auth).is_ok() {
            eprintln!("skipped: this user can read any file");
            return;
        }
        let due = 1000 + CADENCE_MS;
        service.poll(due, false, &[]);
        let row = settle(&mut service, due, &[]).remove(0);
        assert_eq!(row.status.unavailable, None);
        assert_eq!(row.status.error.as_deref(), Some(Unknown::Unreadable.why()));
        drop(lock);
        let row = service.poll(due + 1, false, &[]).remove(0);
        assert!(
            row.status.refreshing,
            "not asked again once the file opened"
        );
        let row = settle(&mut service, due + 1, &[]).remove(0);
        assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 42.0);
        assert!(row.status.error.is_none() && row.status.unavailable.is_none());
        service.shutdown();
    }

    /// A signed-out answer for a sign-in that names no account is a failed
    /// refresh: the reading stays live and silent while it is fresh.
    #[test]
    fn a_signed_out_answer_from_a_query_that_met_an_unreadable_sign_in_keeps_the_reading() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        // A sign-in that names no account: the provider's word is all there is.
        let auth = home.path.join("auth.json");
        fs::write(
            &auth,
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"PRIVATE TOKEN"}}"#,
        )
        .unwrap();
        let mut service = service(vec![home.clone()], "success");
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 42.0);
        // The next query is out while another process holds the file, and
        // answers as Codex does when it cannot read its sign-in.
        service.stopped = true;
        let generation = service.slots[0].seen.unwrap().generation;
        service.slots[0].finished = Some((
            generation,
            Instant::now(),
            Done::from(Attempt::Provider(Answer::signed_out(
                "Codex home has no signed-in account.",
                now_ms(),
            ))),
        ));
        let lock = Unreadable::new(&auth);
        if fs::read(&auth).is_ok() {
            eprintln!("skipped: this user can read any file");
            return;
        }
        service.poll(2000, false, &[]);
        drop(lock);
        let row = service.poll(2001, false, &[]).remove(0);
        assert_eq!(row.status.unavailable, None);
        assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 42.0);
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        service.shutdown();
    }

    #[test]
    fn no_query_starts_once_the_pass_that_polls_is_stopped() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        sign_in(&home.path, "synthetic-a");
        let mut service = service(vec![home.clone()], "success");
        service.stop.store(true, Ordering::Relaxed);
        let row = service.poll(1000, true, &[]).remove(0);
        assert!(!row.status.refreshing, "a stopped pass started a query");
        service.stop.store(false, Ordering::Relaxed);
        assert!(service.poll(1000, false, &[])[0].status.refreshing);
        service.shutdown();
    }

    #[test]
    fn a_home_whose_sign_in_names_an_account_has_failed_when_the_provider_finds_none() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        sign_in(&home.path, "synthetic-a");
        let mut service = service(vec![home.clone()], "signed-out");
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(row.status.unavailable, None);
        let error = row.status.error.unwrap();
        assert!(error.contains("sign-in file names one"), "{error}");
        let retry = 1000 + 2 * CADENCE_MS;
        assert!(!service.poll(retry - 1, false, &[])[0].status.refreshing);
        assert!(service.poll(retry, false, &[])[0].status.refreshing);
        service.shutdown();
    }

    /// A home that goes after the pass saw it there starts no provider
    /// program, though Claude Code would start in a directory of its own and
    /// the missing sign-in reads as signed out: the attempt fails, and
    /// nothing makes the home again.
    #[test]
    fn a_home_gone_after_the_pass_looked_at_it_starts_no_provider_program() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "moved");
        let away = temp.path().join("away");
        let Live {
            mut service,
            mut sign_ins,
            ..
        } = service(vec![home.clone()], "claude-success");
        let mut looks = Looks::default();
        assert_eq!(looks.presence(&home.path), Presence::There);
        fs::rename(&home.path, &away).unwrap();
        let mut poll = |service: &mut LiveUsageService| {
            service
                .poll(
                    &mut sign_ins,
                    &mut looks,
                    at(1000),
                    Starts::All,
                    Admission::Queued,
                    &[],
                    &Working::new(),
                )
                .remove(0)
        };
        poll(&mut service);
        service.settle();
        let row = poll(&mut service);
        assert_eq!(row.row.status.error.as_deref(), Some(HOME_NOT_THERE));
        assert!(!home.path.exists());
        assert!(!away.join("synthetic-calls").exists());
        service.shutdown();
    }

    /// A default Claude home whose directory is gone is not read, though
    /// the account file beside it still holds a reading, and `ttam usage`
    /// with it is incomplete.
    #[test]
    fn a_gone_default_claude_home_is_not_read_and_its_report_is_incomplete() {
        let temp = TempDir::new().unwrap();
        let default = Home {
            path: temp.path().join(".claude"),
            label: ".claude".into(),
            origin: crate::model::Origin::Named,
        };
        fs::write(
            temp.path().join(".claude.json"),
            r#"{"oauthAccount":{"accountUuid":"synthetic-a"},"cachedUsageUtilization":{"accountUuid":"synthetic-a","fetchedAtMs":1000000,"utilization":{"five_hour":{"utilization":11}}}}"#,
        )
        .unwrap();
        let Live { service, .. } = service(vec![default.clone()], "claude-success");
        let report = crate::usage::report(
            &PerProvider::claude_codex(vec![default.clone()], Vec::new()),
            &mut Looks::default(),
            &mut SignIns::new(Some(temp.path().into()), None),
            crate::account_usage::AccountUsageCollector::with_cache_home(Some(
                temp.path().join("cache"),
            )),
            Some(service),
            Vec::new(),
            &crate::model::Moment::now,
        );
        assert_eq!(report.homes[0].present, Some(false));
        let row = &report.account_usage[0];
        assert!(
            row.observed_at_ms.is_none() && row.windows.is_empty(),
            "{row:?}"
        );
        assert_eq!(row.sign_in, None);
        assert_eq!(
            row.note.as_deref(),
            Some(crate::account_usage::MISSING_HOME)
        );
        assert!(!report.complete());
        assert!(!default.path.exists());
    }

    #[test]
    fn an_explicitly_selected_default_claude_home_is_known_by_the_account_file_inside_it() {
        let temp = TempDir::new().unwrap();
        let default = home(temp.path(), ".claude");
        let account_file = |path: &Path, id: &str, used: u32| {
            crate::providers::rewrite(
                path,
                &format!(
                    r#"{{"oauthAccount":{{"accountUuid":"{id}"}},"cachedUsageUtilization":{{"accountUuid":"{id}","fetchedAtMs":1000000,"utilization":{{"five_hour":{{"utilization":{used}}}}}}}}}"#
                ),
            );
        };
        // Claude Code without CLAUDE_CONFIG_DIR uses the file beside the
        // home. With the variable naming the home, it uses the one inside.
        account_file(&temp.path().join(".claude.json"), "synthetic-a", 11);
        account_file(&default.path.join(".claude.json"), "synthetic-b", 22);
        // The status line export is unscoped: it is the account beside the
        // home's, here A's.
        let statusline = temp.path().join(".cache/ttam/claude-statusline");
        fs::create_dir_all(&statusline).unwrap();
        fs::write(
            statusline.join("synthetic.json"),
            format!(r#"{{"session_id":"11111111-2222-4333-8444-555555555555","written_at":{},"rate_limits":{{"five_hour":{{"used_percentage":81}}}}}}"#, now_ms()),
        )
        .unwrap();
        let read = |sign_ins: &mut SignIns| -> Vec<AccountUsage> {
            crate::account_usage::AccountUsageCollector::new()
                .collect(
                    sign_ins,
                    &PerProvider::claude_codex(vec![default.clone()], Vec::new()),
                    &mut Default::default(),
                    crate::model::Moment::now(),
                )
                .0
                .iter()
                .map(|r| r.resolve(now_ms()))
                .collect()
        };
        // `XDG_CACHE_HOME` moves the export out of this fixture.
        if std::env::var_os("XDG_CACHE_HOME").is_none() {
            let unset = read(&mut SignIns::new(Some(temp.path().into()), None));
            assert_eq!(
                unset[0].own(WindowKind::Session).unwrap().used_percent,
                81.0
            );
        }
        let mut service = service(vec![default.clone()], "claude-success");
        service.sign_ins = SignIns::new(Some(temp.path().into()), Some(default.path.clone()));
        let passive = read(&mut service.sign_ins);
        assert_eq!(
            passive[0].own(WindowKind::Session).unwrap().used_percent,
            22.0
        );
        service.poll(1000, false, &passive);
        let row = settle(&mut service, 1000, &passive).remove(0);
        assert_eq!(row.own(WindowKind::Weekly).unwrap().used_percent, 37.0);
        let config_dir = fs::read_to_string(default.path.join("synthetic-config-dir")).unwrap();
        assert_eq!(PathBuf::from(config_dir), default.path);
        // Another account signing in there drops the answer, and asks again.
        account_file(&default.path.join(".claude.json"), "synthetic-c", 33);
        let row = service.poll(1001, false, &passive).remove(0);
        assert!(row.observed_at_ms.is_none() && row.status.refreshing);
        service.shutdown();
    }

    /// An account file of [`ACCOUNT`] in `organization`, whose usage cache
    /// was fetched a second before this.
    fn organization_file(file: &Path, organization: &str, cached: bool) {
        use crate::claude_sign_in::tests::ACCOUNT;
        let fetched_ms = now_ms() - 1000;
        let cache = format!(
            r#","cachedUsageUtilization":{{"accountUuid":"{ACCOUNT}","fetchedAtMs":{fetched_ms},"utilization":{{"five_hour":{{"utilization":44}}}}}}"#
        );
        fs::write(
            file,
            format!(
                r#"{{"oauthAccount":{{"accountUuid":"{ACCOUNT}","organizationUuid":"{organization}"}}{}}}"#,
                if cached { cache.as_str() } else { "" }
            ),
        )
        .unwrap();
    }

    const OTHER_ORGANIZATION: &str = "00000000-0000-4000-8000-00000000c0a1";

    /// One account signs in to several organizations, and the limits are the
    /// organization's, while Claude Code 2.1.330 answers a usage query from
    /// its cache of the account, whichever organization, when its fetch
    /// fails, and does not say so. After a switch of the organization alone
    /// nothing read before it is shown for the new one: not the answer of a
    /// query that was out, not the cache, and no answer while that cache is
    /// still one fetched before the switch, however long after it.
    #[test]
    fn a_claude_organization_switch_shows_nothing_of_the_organization_before() {
        use crate::claude_sign_in::tests::ORGANIZATION;
        let temp = TempDir::new().unwrap();
        let custom = home(temp.path(), "custom");
        let file = custom.path.join(".claude.json");
        let mut collector = crate::account_usage::AccountUsageCollector::new();
        let mut passive = |sign_ins: &mut SignIns| -> Vec<AccountUsage> {
            collector
                .collect(
                    sign_ins,
                    &PerProvider::claude_codex(vec![custom.clone()], Vec::new()),
                    &mut Default::default(),
                    crate::model::Moment::now(),
                )
                .0
                .iter()
                .map(|r| r.resolve(now_ms()))
                .collect()
        };
        organization_file(&file, ORGANIZATION, true);
        let mut service = service(vec![custom.clone()], "claude-success");
        let before = passive(&mut service.sign_ins);
        assert_eq!(
            before[0].own(WindowKind::Session).unwrap().used_percent,
            44.0
        );
        // The first sign-in seen is taken as it is: nothing before it can be
        // told apart.
        service.poll(1000, false, &before);
        let row = settle(&mut service, 1000, &before).remove(0);
        assert!(row.status.live, "{row:?}");
        assert!(service.poll(1001, true, &before)[0].status.refreshing);
        wait_until("no answer", || answer_waits(&service));
        organization_file(&file, OTHER_ORGANIZATION, true);
        service.sign_ins.forget(Provider::Claude, &custom);
        let after = passive(&mut service.sign_ins);
        assert!(after[0].own(WindowKind::Session).is_none(), "{after:?}");
        // The answer out across the switch is dropped, and the new sign-in
        // is asked at once.
        let row = service.poll(1002, false, &after).remove(0);
        assert!(row.windows.is_empty() && row.status.refreshing, "{row:?}");
        let calls = || fs::read_to_string(custom.path.join("synthetic-calls")).unwrap();
        for at in [1002, 1002 + 2 * 60 * 60 * 1000] {
            service.poll(at, true, &after);
            let row = settle(&mut service, at, &after).remove(0);
            assert!(
                !row.status.live && row.windows.is_empty() && row.observed_at_ms.is_none(),
                "{row:?}"
            );
            assert_eq!(row.status.error.as_deref(), Some(CACHED_BEFORE));
        }
        assert_eq!(calls().matches("get_usage").count(), 4);
        // A cache Claude Code cleared holds nothing of the one before.
        organization_file(&file, OTHER_ORGANIZATION, false);
        let at = 1003 + 2 * 60 * 60 * 1000;
        service.poll(at, true, &after);
        let row = settle(&mut service, at, &after).remove(0);
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(row.own(WindowKind::Weekly).unwrap().used_percent, 37.0);
        service.shutdown();
    }

    /// Every slot of a home follows the switch its sign-in owner saw, also
    /// one that first polls after it, as `ttam usage` does after its passive
    /// read. An answer is taken only when no reading from before the switch
    /// was saved as its query started: one saved while it ran, by it or by
    /// another session, does not show which reading it answered from.
    #[test]
    fn a_claude_answer_after_a_switch_is_taken_once_a_reading_saved_after_it_was_there_first() {
        use crate::claude_sign_in::tests::ORGANIZATION;
        let temp = TempDir::new().unwrap();
        let custom = home(temp.path(), "custom");
        let file = custom.path.join(".claude.json");
        organization_file(&file, ORGANIZATION, true);
        let mut service = service(vec![custom.clone()], "claude-success");
        let (wall, at) = moving!(now_ms);
        (service.wall, service.moves) = (wall, Some(at));
        // A rewrite of the same length within one step of the file
        // system's clock keeps the file's stamp.
        let mut since = || {
            service.sign_ins.forget(Provider::Claude, &custom);
            match service.sign_ins.check(Provider::Claude, &custom) {
                SignIn::Known { since_ms, .. } => since_ms,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(since(), 0);
        organization_file(&file, OTHER_ORGANIZATION, true);
        assert!(since() > 0);
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert!(!row.status.live && row.windows.is_empty(), "{row:?}");
        assert_eq!(row.status.error.as_deref(), Some(CACHED_BEFORE));
        // This query saves a reading from after the switch while it runs,
        // and answers 37 % all the same, as from the one before.
        service.sources =
            PerProvider::from_fn(|_| Some(Ok(Source::Child(mock_launcher("claude-fetches")))));
        service.poll(1001, true, &[]);
        let row = settle(&mut service, 1001, &[]).remove(0);
        assert!(!row.status.live && row.windows.is_empty(), "{row:?}");
        assert_eq!(row.status.error.as_deref(), Some(CACHED_BEFORE));
        // The next one starts with that reading saved.
        service.poll(1002, true, &[]);
        let row = settle(&mut service, 1002, &[]).remove(0);
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(row.own(WindowKind::Weekly).unwrap().used_percent, 37.0);
        // A file that held no reading as the query started and holds one
        // from before the switch once it ended may have held it when Claude
        // Code read it.
        organization_file(&file, OTHER_ORGANIZATION, false);
        service.sources =
            PerProvider::from_fn(|_| Some(Ok(Source::Child(mock_launcher("claude-finds-old")))));
        // The reading before is fresh, and the failure is said once it is not.
        service.poll(1003, true, &[]);
        let row = settle(&mut service, 1003, &[]).remove(0);
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        let row = service.poll(1002 + FRESH_MS, false, &[]).remove(0);
        assert!(!row.status.live, "{row:?}");
        assert_eq!(row.status.error.as_deref(), Some(CACHED_BEFORE), "{row:?}");
        service.shutdown();
    }

    /// A query cancelled by a switch may take a moment to end: the row of the
    /// new sign-in does not say that it is being refreshed.
    #[test]
    fn a_query_of_the_sign_in_before_does_not_show_the_new_one_as_refreshing() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        sign_in(&home.path, "synthetic-a");
        let mut service = service(vec![home.clone()], "timeout");
        assert!(service.poll(1000, false, &[])[0].status.refreshing);
        wait_until("not started", || initializing(&home));
        sign_in(&home.path, "synthetic-b");
        let row = service.poll(1001, false, &[]).remove(0);
        assert!(!row.status.refreshing, "{row:?}");
        service.shutdown();
    }

    /// Where TTAM cannot tell which account file Claude Code takes, the
    /// home asks and shows nothing, and the answer of a query out then is
    /// never taken: its Claude Code may have used another sign-in.
    #[test]
    fn a_claude_home_whose_account_file_cannot_be_told_asks_and_shows_nothing() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, account_file};
        let temp = TempDir::new().unwrap();
        let custom = home(temp.path(), "custom");
        fs::write(
            custom.path.join(".claude.json"),
            account_file(ACCOUNT, ORGANIZATION, false),
        )
        .unwrap();
        let mut service = service(vec![custom.clone()], "claude-success");
        assert!(service.poll(1000, false, &[])[0].status.refreshing);
        wait_until("no answer", || answer_waits(&service));
        let legacy = custom.path.join(".config.json");
        fs::write(&legacy, "").unwrap();
        let row = service.poll(1001, true, &[]).remove(0);
        assert!(
            !row.status.live && !row.status.refreshing && row.windows.is_empty(),
            "{row:?}"
        );
        assert_eq!(
            row.status.error.as_deref(),
            Some(Unknown::AccountFile.why())
        );
        let calls = || fs::read_to_string(custom.path.join("synthetic-calls")).unwrap();
        assert_eq!(calls().matches("get_usage").count(), 1);
        // The same account after it is a new sign-in, asked afresh.
        fs::remove_file(&legacy).unwrap();
        let row = service.poll(1002, false, &[]).remove(0);
        assert!(row.windows.is_empty() && row.status.refreshing, "{row:?}");
        let row = settle(&mut service, 1002, &[]).remove(0);
        assert!(row.status.live, "{row:?}");
        assert_eq!(calls().matches("get_usage").count(), 2);
        service.shutdown();
    }

    #[test]
    fn a_codex_home_whose_account_file_names_no_account_is_queried_until_one_does() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        // No auth.json: the sign-in may be in the OS keyring.
        let mut service = service(vec![home.clone()], "success");
        service.poll(1000, false, &[]);
        let first = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(first.own(WindowKind::Session).unwrap().used_percent, 42.0);
        assert!(first.status.live && first.status.error.is_none());
        // One over the read bound is not read, so it names no account
        // either. It is another sign-in than none: what the one before
        // answered is not shown for it, and it is asked at once.
        let oversized = |id: &str| {
            fs::write(
                home.path.join("auth.json"),
                format!(
                    r#"{{"tokens":{{"account_id":"{id}"}},"pad":"{}"}}"#,
                    "x".repeat(64 * 1024)
                ),
            )
            .unwrap();
        };
        oversized("synthetic-a");
        let row = service.poll(1001, false, &[]).remove(0);
        assert!(row.observed_at_ms.is_none() && row.status.refreshing);
        assert!(row.status.error.is_none());
        let row = settle(&mut service, 1001, &[]).remove(0);
        assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 42.0);
        let unread = row.sign_in;
        assert_ne!(unread, first.sign_in);
        // A switch inside it is not seen.
        oversized("synthetic-b");
        assert_eq!(service.poll(1002, false, &[]).remove(0).sign_in, unread);
        // One that names an account starts a new generation.
        sign_in(&home.path, "synthetic-a");
        let row = service.poll(1003, false, &[]).remove(0);
        assert!(row.observed_at_ms.is_none() && row.status.refreshing);
        assert_ne!(row.sign_in, unread);
        service.shutdown();
    }

    #[test]
    fn a_query_that_finishes_while_the_sign_in_is_unreadable_does_not_hold_a_one_shot_run() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        sign_in(&home.path, "synthetic-a");
        let mut service = service(vec![home.clone()], "success");
        assert!(service.poll(1000, false, &[])[0].status.refreshing);
        let calls = home.path.join("synthetic-calls");
        wait_until("no answer", || {
            fs::read_to_string(&calls).is_ok_and(|c| c.contains("rateLimits"))
        });
        // A token refresh rewrites A's sign-in, which cannot be read for now.
        let auth = home.path.join("auth.json");
        fs::write(
            &auth,
            r#"{"tokens":{"access_token":"PRIVATE TOKEN, REFRESHED","account_id":"synthetic-a"}}"#,
        )
        .unwrap();
        let lock = Unreadable::new(&auth);
        if fs::read(&auth).is_ok() {
            eprintln!("skipped: this user can read any file");
            return;
        }
        let began = Instant::now();
        let row = service.finish(&[]).remove(0);
        assert!(began.elapsed() < ONE_SHOT_WAIT, "held the run");
        assert!(!row.status.refreshing);
        assert_eq!(row.status.error.as_deref(), Some(Unknown::Unreadable.why()));
        assert!(row.own(WindowKind::Session).is_none());
        // Still A: the answer that waited is A's, and nobody is asked again.
        drop(lock);
        let row = service.poll(1000, false, &[]).remove(0);
        assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 42.0);
        assert!(row.status.error.is_none() && !row.status.refreshing);
        let asked = fs::read_to_string(&calls).unwrap();
        assert_eq!(asked.matches("rateLimits").count(), 1);
    }

    #[test]
    fn an_oversized_account_file_keeps_its_homes_live_usage_and_one_diagnostic_names_it() {
        let temp = TempDir::new().unwrap();
        let work = home(temp.path(), ".claude-work");
        fs::File::create(work.path.join(".claude.json"))
            .unwrap()
            .set_len(crate::account_usage::CLAUDE_MAX as u64 + 1)
            .unwrap();
        let mut service = service(vec![work.clone()], "claude-success");
        service.sign_ins = SignIns::new(Some(temp.path().into()), None);
        let mut collector = crate::account_usage::AccountUsageCollector::new();
        let mut passive = Vec::new();
        for _ in 0..2 {
            let (rows, diagnostics) = collector.collect(
                &mut service.sign_ins,
                &PerProvider::claude_codex(vec![work.clone()], Vec::new()),
                &mut Default::default(),
                crate::model::Moment::now(),
            );
            let named: Vec<_> = diagnostics
                .iter()
                .filter(|d| d.message.contains(".claude-work"))
                .collect();
            assert_eq!(named.len(), 1, "{diagnostics:?}");
            assert!(named[0].message.contains("4 MiB"), "{}", named[0].message);
            passive = rows.iter().map(|r| r.resolve(now_ms())).collect();
        }
        service.poll(1000, false, &passive);
        let row = settle(&mut service, 1000, &passive).remove(0);
        assert_eq!(row.own(WindowKind::Weekly).unwrap().used_percent, 37.0);
        assert!(row.status.live && row.status.error.is_none());
        service.shutdown();
    }

    #[test]
    fn an_account_that_signs_in_during_a_one_shot_wait_gets_its_own_answer() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        sign_in(&home.path, "synthetic-a");
        let mut service = service(vec![home.clone()], "switch");
        // The passive rows were read before the wait, for A.
        let before = [service.passive(Provider::Codex, &home)];
        service.poll(now_ms(), true, &before);
        // B signs in while A's query answers. A's answer is not B's.
        let row = service.finish(&before).remove(0);
        assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 71.0);
        assert!(row.status.error.is_none() && !row.status.refreshing);
        let calls = fs::read_to_string(home.path.join("synthetic-calls")).unwrap();
        assert_eq!(calls.matches("rateLimits").count(), 2);
    }

    #[test]
    fn a_signed_out_codex_home_shows_no_plan_from_an_old_rollout() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        let mut service = service(vec![home.clone()], "signed-out");
        let mut old = service.passive(Provider::Codex, &home);
        old.plan = Some("Plus".into());
        old.windows = used(50.0);
        old.observed_at_ms = Some(now_ms() - 3_600_000);
        let old = [old];
        service.poll(now_ms(), false, &old);
        let row = settle(&mut service, now_ms(), &old).remove(0);
        assert!(row.status.unavailable.is_some());
        assert_eq!(row.plan, None);
        let json = serde_json::to_value(&row).unwrap();
        assert_eq!(json["plan"], serde_json::Value::Null);
    }

    #[test]
    fn a_passive_reading_taken_after_an_unavailable_answer_wins() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        let mut service = service(vec![home.clone()], "apikey");
        service.poll(now_ms(), false, &[]);
        // The provider has answered; the service has not taken the answer.
        wait_until("no answer", || answer_waits(&service));
        // A passive reading of the same millisecond would not be newer.
        let answered_at = now_ms();
        wait_until("the clock stood still", || now_ms() > answered_at);
        let mut newer = service.passive(Provider::Codex, &home);
        let read_at = now_ms();
        newer.windows = used_at(9.0, read_at);
        newer.observed_at_ms = Some(read_at);
        let row = settle(&mut service, now_ms(), &[newer]).remove(0);
        assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 9.0);
        assert!(row.status.unavailable.is_none());
    }

    #[test]
    fn a_failed_check_after_an_unavailable_answer_backs_off_like_any_failure() {
        let temp = TempDir::new().unwrap();
        let mut service = service(vec![home(temp.path(), "first")], "apikey");
        service.poll(1000, false, &[]);
        assert!(
            settle(&mut service, 1000, &[])[0]
                .status
                .unavailable
                .is_some()
        );
        service.sources[Provider::Codex] = Some(Ok(Source::Child(mock_launcher("error"))));
        service.poll(2000, true, &[]);
        assert!(settle(&mut service, 2000, &[])[0].status.error.is_some());
        // Retried after the failure backoff, not after the 30-minute interval.
        service.sources[Provider::Codex] = Some(Ok(Source::Child(mock_launcher("apikey"))));
        let retry = 2000 + 2 * CADENCE_MS;
        assert!(!service.poll(retry - 1, false, &[])[0].status.refreshing);
        assert!(service.poll(retry, false, &[])[0].status.refreshing);
        // A fresh answer restores the 30-minute interval.
        let row = settle(&mut service, retry, &[]).remove(0);
        assert!(row.status.unavailable.is_some() && row.status.error.is_none());
        assert!(
            !service.poll(retry + 2 * CADENCE_MS, false, &[])[0]
                .status
                .refreshing
        );
    }

    #[test]
    fn an_account_reply_without_its_account_is_a_failure_not_a_signed_out_home() {
        let temp = TempDir::new().unwrap();
        let mut service = service(vec![home(temp.path(), "first")], "account-missing");
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert!(row.status.error.as_deref().unwrap().contains("incomplete"));
        assert!(row.status.unavailable.is_none());
    }

    /// A rollout record a running session writes after TTAM's own answer is
    /// the newer reading, live by the rule every reading follows. A failed
    /// query says nothing of it while it is under five minutes old.
    #[test]
    fn a_rollout_newer_than_a_successful_live_reading_is_shown_as_live() {
        use crate::account_usage::{
            AccountUsageCollector, CODEX_CACHED_SOURCE, CODEX_ROLLOUT_SOURCE,
        };
        /// When the query answers; the session writes its record a
        /// millisecond later, and the rows are shown then.
        const T: u64 = 1_800_000_000_000;
        fn answered() -> u64 {
            T
        }
        fn shown() -> u64 {
            T + 1
        }
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        sign_in(&home.path, "synthetic-a");
        let lines = |lines: Vec<String>| -> Lines { Arc::new(move |_, _| lines.clone()) };
        let mut service = Live::new(LiveUsageService::new(
            None,
            PerProvider::claude_codex(Vec::new(), vec![home.clone()]),
            &PerProvider::default(),
        ));
        service.sources[Provider::Codex] = Some(Ok(Source::Script {
            child: Executable::Codex,
            lines: lines(vec![
                r#"{"id":0,"result":{"userAgent":"codex_app_server/0.167.1"}}"#.into(),
                r#"{"id":1,"result":{"account":{"type":"chatgpt","planType":"plus"}}}"#.into(),
                r#"{"id":2,"result":{"rateLimitsByLimitId":{"codex":{"limitId":"codex","primary":{"usedPercent":42,"windowDurationMins":300}}}}}"#.into(),
            ]),
            at: answered,
        }));
        service.wall = shown;
        service.poll(1000, false, &[]);
        let read = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(read.observed_at_ms, Some(T));
        assert!(read.status.live, "{read:?}");
        // The running session writes a rollout record after the answer,
        // which the passive reader reads.
        let date = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(shown()) * 1_000_000)
            .unwrap();
        let day = home.path.join(format!(
            "sessions/{:04}/{:02}/{:02}",
            date.year(),
            date.month() as u8,
            date.day()
        ));
        fs::create_dir_all(&day).unwrap();
        let stamp = date
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        fs::write(
            day.join("synthetic.jsonl"),
            format!(
                "{{\"timestamp\":\"{stamp}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{{\"primary\":{{\"used_percent\":9.0,\"window_minutes\":300}}}}}}}}\n"
            ),
        )
        .unwrap();
        let rollout = AccountUsageCollector::with_cache_home(None)
            .collect(
                &mut service.sign_ins,
                &PerProvider::claude_codex(Vec::new(), vec![home.clone()]),
                &mut Looks::default(),
                crate::model::Moment {
                    at_ms: shown(),
                    at: at(1001),
                },
            )
            .0;
        assert_eq!(rollout[0].row.observed_at_ms, Some(shown()));
        let row = service.poll_readings(1001, Starts::Due, &rollout).remove(0);
        assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 9.0);
        assert!(
            row.status.live && row.source == CODEX_ROLLOUT_SOURCE,
            "{row:?}"
        );
        // A failed query says nothing of it while it is under five minutes
        // old, and is said once it is not.
        service.sources[Provider::Codex] = Some(Ok(Source::Script {
            child: Executable::Codex,
            lines: lines(vec!["not an answer".into()]),
            at: answered,
        }));
        service.poll(1002, true, &[]);
        settle(&mut service, 1002, &[]);
        let row = service
            .poll_readings(1002, Starts::Nothing, &rollout)
            .remove(0);
        assert_eq!(row.observed_at_ms, Some(shown()));
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        service.late = FRESH_MS;
        let row = service
            .poll_readings(1002, Starts::Nothing, &rollout)
            .remove(0);
        assert!(!row.status.live && row.status.error.is_some(), "{row:?}");
        assert_eq!(row.source, CODEX_CACHED_SOURCE);
    }

    /// The wall clock at which the fresh rollout tests begin.
    fn rollout_base() -> u64 {
        1_800_000_000_000
    }

    /// A Codex home whose app-server answers `answers` times with the
    /// account's five-hour and weekly windows and a bucket "Synthetic"'s
    /// five-hour window, then fails, dated by `wall`, which moves with the
    /// steady clock through `moves`.
    fn codex_asked(
        root: &Path,
        (wall, moves): (fn() -> u64, &'static AtomicU64),
        answers: usize,
    ) -> (Live, Home) {
        let home = home(root, "codex");
        sign_in(&home.path, "synthetic-a");
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let lines: Lines = Arc::new(move |_, _| {
            if asked.fetch_add(1, Ordering::SeqCst) >= answers {
                return vec!["not an answer".into()];
            }
            vec![
                r#"{"id":0,"result":{"userAgent":"codex_app_server/0.167.1"}}"#.into(),
                r#"{"id":1,"result":{"account":{"type":"chatgpt","planType":"plus"}}}"#.into(),
                r#"{"id":2,"result":{"rateLimitsByLimitId":{"codex":{"limitId":"codex","primary":{"usedPercent":10,"windowDurationMins":300},"secondary":{"usedPercent":20,"windowDurationMins":10080}},"codex_synthetic":{"limitId":"codex_synthetic","limitName":"Synthetic","primary":{"usedPercent":30,"windowDurationMins":300}}}}}"#.into(),
            ]
        });
        let mut service = Live::new(LiveUsageService::new(
            None,
            PerProvider::claude_codex(Vec::new(), vec![home.clone()]),
            &PerProvider::default(),
        ));
        service.sources[Provider::Codex] = Some(Ok(Source::Script {
            child: Executable::Codex,
            lines,
            at: wall,
        }));
        service.wall = wall;
        service.clock = wall;
        service.moves = Some(moves);
        service.jitter = || 0.0;
        (service, home)
    }

    /// A report of the limit of `minutes` under `scope`, read at `at_ms` on
    /// the wall clock.
    fn report(scope: Option<&str>, minutes: u64, at_ms: u64) -> UsageWindow {
        UsageWindow {
            scope: scope.map(Into::into),
            kind: WindowKind::of_minutes(minutes),
            label: None,
            used_percent: 50.0,
            window_minutes: Some(minutes),
            resets_at_ms: None,
            limited: None,
            observed_at_ms: at_ms,
            earlier: None,
        }
    }

    /// Rollout reports of the account's five-hour and weekly windows and of
    /// the bucket "Synthetic", read that long after the first answer.
    fn reports(session: u64, week: u64, synthetic: u64) -> Vec<UsageWindow> {
        let base = rollout_base();
        vec![
            report(None, 300, base + session),
            report(None, 10080, base + week),
            report(Some("synthetic"), 300, base + synthetic),
        ]
    }

    /// The passive reading of `home` for the sign-in there now, of an
    /// account the passive reader could name: rollouts that report
    /// `windows`.
    fn rollout(service: &mut Live, home: &Home, windows: Vec<UsageWindow>) -> [AccountReading; 1] {
        let mut row = service.passive(Provider::Codex, home);
        row.windows = windows;
        let mut reading = AccountReading::from(row);
        reading.live = Some(crate::model::Live {
            source: crate::account_usage::CODEX_ROLLOUT_SOURCE.into(),
            note: None,
        });
        [reading]
    }

    /// Whether a pass at `at_ms`, that starts what is due, starts a query.
    fn asks(service: &mut Live, at_ms: u64, passive: &[AccountReading]) -> bool {
        service.poll_readings(at_ms, Starts::Due, passive)[0]
            .status
            .refreshing
    }

    /// The home's first query, at 0 on the steady clock, answered.
    fn answer_first(service: &mut Live) {
        assert!(asks(service, 0, &[]));
        settle(service, 0, &[]);
    }

    #[test]
    fn rollouts_newer_than_every_limit_answered_put_the_query_off_from_the_oldest() {
        let temp = TempDir::new().unwrap();
        let (mut service, home) = codex_asked(temp.path(), moving!(rollout_base), 1);
        answer_first(&mut service);
        let passive = rollout(&mut service, &home, reports(20_000, 30_000, 25_000));
        for at_ms in [CADENCE_MS, 79_999] {
            assert!(!asks(&mut service, at_ms, &passive), "{at_ms}");
        }
        assert!(asks(&mut service, 80_000, &passive));
    }

    #[test]
    fn a_limit_without_a_newer_report_leaves_the_query_due() {
        for windows in [
            reports(20_000, 30_000, 25_000)[..2].to_vec(),
            reports(20_000, 30_000, 0),
        ] {
            let temp = TempDir::new().unwrap();
            let (mut service, home) = codex_asked(temp.path(), moving!(rollout_base), 1);
            answer_first(&mut service);
            let passive = rollout(&mut service, &home, windows);
            assert!(!asks(&mut service, CADENCE_MS - 1, &passive));
            assert!(asks(&mut service, CADENCE_MS, &passive));
        }
    }

    #[test]
    fn a_reported_window_that_has_reset_leaves_the_query_due() {
        let temp = TempDir::new().unwrap();
        let (mut service, home) = codex_asked(temp.path(), moving!(rollout_base), 1);
        answer_first(&mut service);
        let mut windows = reports(20_000, 30_000, 25_000);
        windows[1].resets_at_ms = Some(rollout_base() + 70_000);
        let passive = rollout(&mut service, &home, windows);
        assert!(!asks(&mut service, 69_999, &passive));
        assert!(asks(&mut service, 70_000, &passive));
    }

    #[test]
    fn a_refresh_asks_at_once_while_rollouts_are_newer() {
        let temp = TempDir::new().unwrap();
        let (mut service, home) = codex_asked(temp.path(), moving!(rollout_base), 1);
        answer_first(&mut service);
        let passive = rollout(&mut service, &home, reports(20_000, 30_000, 25_000));
        assert!(!asks(&mut service, 65_000, &passive));
        let rows = service.poll_readings(65_001, Starts::All, &passive);
        assert!(rows[0].status.refreshing);
    }

    #[test]
    fn rollouts_not_tied_to_the_sign_in_seen_leave_the_query_due() {
        for sign_in in [None, Some(Generation::synthetic(u64::MAX))] {
            let temp = TempDir::new().unwrap();
            let (mut service, home) = codex_asked(temp.path(), moving!(rollout_base), 1);
            answer_first(&mut service);
            let mut passive = rollout(&mut service, &home, reports(20_000, 30_000, 25_000));
            passive[0].row.sign_in = sign_in;
            assert!(asks(&mut service, CADENCE_MS, &passive), "{sign_in:?}");
        }
    }

    #[test]
    fn rollouts_the_passive_reader_cannot_attribute_leave_the_query_due() {
        let temp = TempDir::new().unwrap();
        let (mut service, home) = codex_asked(temp.path(), moving!(rollout_base), 1);
        answer_first(&mut service);
        let mut passive = rollout(&mut service, &home, reports(20_000, 30_000, 25_000));
        passive[0].live = None;
        passive[0].row.status.error = Some(crate::account_usage::UNIDENTIFIED.into());
        assert!(asks(&mut service, CADENCE_MS, &passive));
    }

    #[test]
    fn rollouts_newer_than_a_failed_query_leave_its_backoff_as_it_is() {
        let temp = TempDir::new().unwrap();
        let (mut service, home) = codex_asked(temp.path(), moving!(rollout_base), 1);
        answer_first(&mut service);
        assert!(service.poll(10_000, true, &[])[0].status.refreshing);
        settle(&mut service, 10_000, &[]);
        let passive = rollout(&mut service, &home, reports(120_000, 125_000, 125_000));
        assert!(!asks(&mut service, 129_999, &passive));
        assert!(asks(&mut service, 130_000, &passive));
    }

    #[test]
    fn shutdown_cancels_workers_and_reaps_private_processes_promptly() {
        let temp = TempDir::new().unwrap();
        let homes = vec![home(temp.path(), "first"), home(temp.path(), "second")];
        let mut service = service(homes.clone(), "timeout");
        let asked = Instant::now();
        service.poll(1000, false, &[]);
        wait_until("the query process did not start", || {
            initializing(&homes[0])
        });
        service.shutdown();
        // Neither query answers, so only the cancel ends them before their
        // deadline.
        assert!(asked.elapsed() < HANG);
        assert!(
            service
                .poll(1001, true, &[])
                .iter()
                .all(|r| !r.status.refreshing)
        );
        // The second waited its turn, which never came.
        assert!(!homes[1].path.join("synthetic-calls").exists());
    }

    /// The PID and creation token of the query process a Codex mock
    /// started in `home` last.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn process_of(home: &Home) -> (u32, u64) {
        let text = fs::read_to_string(home.path.join("synthetic-pid")).unwrap();
        let (pid, token) = text.split_once(' ').unwrap();
        (pid.parse().unwrap(), token.parse().unwrap())
    }

    fn refreshing(rows: &[AccountUsage]) -> Vec<bool> {
        rows.iter().map(|row| row.status.refreshing).collect()
    }

    /// A home dropped by `set_homes` has its query cancelled, and
    /// `set_homes` does not wait for it: its process counts as running
    /// until a later poll reaps it, so the next one starts only after it
    /// has ended.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_home_dropped_by_set_homes_has_its_query_cancelled_and_reaped_before_the_next_starts() {
        let temp = TempDir::new().unwrap();
        let (first, second) = (home(temp.path(), "first"), home(temp.path(), "second"));
        let mut service = service(vec![first.clone(), second.clone()], "timeout");
        let asked = Instant::now();
        assert_eq!(refreshing(&service.poll(1000, false, &[])), [true, false]);
        wait_until("the query process did not start", || initializing(&first));
        let (pid, token) = process_of(&first);
        assert!(runs(pid, token), "the query process is not running");
        service.set_homes(Provider::Codex, std::slice::from_ref(&second));
        // Nothing was joined: the dropped query still counts as running.
        let processes = service.tasks().filter(|task| task.work == Work::Process);
        assert_eq!(processes.count(), 1);
        // The query never answers, so only the cancel ends it before its
        // deadline; the kept home's query starts once it has.
        let mut rows = Vec::new();
        wait_until("the kept home's query did not start", || {
            rows = service.poll(1001, false, &[]);
            rows[0].status.refreshing
        });
        assert!(asked.elapsed() < HANG);
        assert!(
            !runs(pid, token),
            "the dropped home's query process still runs"
        );
        assert!(service.ending.is_empty());
        let homes: Vec<&str> = rows.iter().map(|row| row.home_id.as_str()).collect();
        assert_eq!(homes, [second.id(Provider::Codex).as_str()]);
        service.shutdown();
    }

    /// Queries that start a process run one after the other, never two at
    /// once, the one due longest first. A home that waits its turn is not
    /// refreshing.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn queries_that_start_a_process_run_one_at_a_time_the_one_due_longest_first() {
        let temp = TempDir::new().unwrap();
        let homes: Vec<Home> = (0..5)
            .map(|n| home(temp.path(), &format!("home-{n}")))
            .collect();
        let mut service = service(homes.clone(), "success");
        // Each home was last asked at another time, the last one longest ago.
        service.poll_starting(0, Starts::Nothing, &[]);
        for (n, slot) in service.slots.iter_mut().enumerate() {
            slot.state.usage.last_attempt = Some(at(1000 + 100 * (4 - n as u64)));
        }
        let at_ms = 1400 + CADENCE_MS;
        let mut started = Vec::new();
        let mut processes = Vec::new();
        wait_until("the queries did not all run", || {
            let rows = service.poll(at_ms, false, &[]);
            let refreshing: Vec<usize> = (0..rows.len())
                .filter(|&n| rows[n].status.refreshing)
                .collect();
            assert!(refreshing.len() <= 1, "{refreshing:?}");
            let new: Vec<usize> = refreshing
                .into_iter()
                .filter(|n| !started.contains(n))
                .collect();
            for n in new {
                let alive = processes
                    .iter()
                    .filter(|&&(pid, token)| runs(pid, token))
                    .count();
                assert_eq!(alive, 0, "a query process ran as home {n}'s started");
                started.push(n);
                let pid = homes[n].path.join("synthetic-pid");
                wait_until("the query process did not start", || pid.exists());
                processes.push(process_of(&homes[n]));
            }
            started.len() == homes.len() && service.tasks().next().is_none()
        });
        assert_eq!(started, [4, 3, 2, 1, 0]);
        let rows = service.poll(at_ms, false, &[]);
        assert!(rows.iter().all(|row| row.status.live), "{rows:?}");
    }

    /// The pace is the entry point's: a view that polls every few seconds
    /// starts one query process per poll, and a pass of `ttam query` or
    /// `ttam stream`, whose next pass may be a minute away, every one due.
    #[test]
    fn a_queued_poll_starts_one_query_process_and_an_at_once_poll_every_due_one() {
        for (admission, started) in [
            (Admission::Queued, [true, false, false]),
            (Admission::AtOnce, [true, true, true]),
        ] {
            let temp = TempDir::new().unwrap();
            let homes: Vec<Home> = (0..3)
                .map(|n| home(temp.path(), &format!("home-{n}")))
                .collect();
            let mut service = service(homes, "success");
            service.admission = admission;
            assert_eq!(
                refreshing(&service.poll(1000, false, &[])),
                started,
                "{admission:?}"
            );
            settle(&mut service, 1000, &[]);
        }
    }

    /// A home found while others wait their turn queues behind them: one
    /// never asked waits from when its sign-in was first seen.
    #[test]
    fn a_home_found_while_others_wait_queues_behind_them() {
        let temp = TempDir::new().unwrap();
        let homes: Vec<Home> = ["first", "waiting", "found"]
            .into_iter()
            .map(|label| home(temp.path(), label))
            .collect();
        let mut service = service(homes[..2].to_vec(), "success");
        service.poll(1000, false, &[]);
        settle(&mut service, 1000, &[]);
        let at_ms = 1000 + CADENCE_MS;
        assert_eq!(refreshing(&service.poll(at_ms, false, &[])), [true, false]);
        service.set_homes(Provider::Codex, &homes);
        let mut started = vec![0];
        wait_until("the waiting homes did not run", || {
            let rows = service.poll(at_ms + 1, false, &[]);
            for (n, row) in rows.iter().enumerate() {
                if row.status.refreshing && !started.contains(&n) {
                    started.push(n);
                }
            }
            started.len() == 3 && service.tasks().next().is_none()
        });
        assert_eq!(started, [0, 1, 2]);
    }

    /// Requests TTAM makes itself hold no process: homes on different
    /// accounts are asked in one poll, two homes on one account in two. The
    /// one that waits shows its reading, not that it is refreshing.
    #[test]
    fn requests_of_different_accounts_start_together_and_of_one_account_a_poll_apart() {
        let temp = TempDir::new().unwrap();
        let homes = [".grok", ".grok-second", ".grok-other"].map(|label| home(temp.path(), label));
        let users = [
            "synthetic-grok-one",
            "synthetic-grok-one",
            "synthetic-grok-two",
        ];
        for (home, user) in homes.iter().zip(users) {
            grok_sign_in(home, user, VALID);
        }
        let (xai, asked) = scripted((0..6).map(|_| grok_billing("10")).collect(), false);
        let mut service = grok_homes_service(&homes, xai);
        assert_eq!(
            refreshing(&service.poll(1000, false, &[])),
            [true, false, true]
        );
        let read = settle(&mut service, 1000, &[]);
        assert!(read.iter().all(|row| row.status.live), "{read:?}");
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        let rows = service.poll(1000 + CADENCE_MS, false, &[]);
        assert_eq!(refreshing(&rows), [true, false, true]);
        assert!(rows[1].status.live, "{:?}", rows[1]);
        assert_eq!(rows[1].observed_at_ms, read[1].observed_at_ms);
        assert_eq!(scopes(&rows[1]), [("", WindowKind::Weekly, 10.0)]);
        settle(&mut service, 1000 + CADENCE_MS, &[]);
        assert_eq!(asked.load(Ordering::SeqCst), 6);
    }

    /// A home that waits its turn is checked again when it would start: one
    /// no longer listed, one whose directory went and one whose sign-in can
    /// no longer be read do not start, and the others go on.
    #[test]
    fn a_waiting_home_that_is_gone_or_cannot_be_read_does_not_start() {
        let temp = TempDir::new().unwrap();
        let homes: Vec<Home> = ["first", "dropped", "moved", "locked", "last"]
            .into_iter()
            .map(|label| home(temp.path(), label))
            .collect();
        for home in &homes {
            sign_in(&home.path, "synthetic-account");
        }
        let mut service = service(homes.clone(), "success");
        assert_eq!(
            refreshing(&service.poll(1000, false, &[])),
            [true, false, false, false, false]
        );
        let auth = homes[3].path.join("auth.json");
        let lock = Unreadable::new(&auth);
        if fs::read(&auth).is_ok() {
            eprintln!("skipped: this user can read any file");
            return;
        }
        let listed: Vec<Home> = homes
            .iter()
            .filter(|home| home.label != "dropped")
            .cloned()
            .collect();
        service.set_homes(Provider::Codex, &listed);
        fs::remove_dir_all(&homes[2].path).unwrap();
        let rows = settle(&mut service, 1000, &[]);
        let asked = |home: &Home| home.path.join("synthetic-calls").exists();
        assert!(asked(&homes[0]) && asked(&homes[4]));
        assert!(!asked(&homes[1]) && !asked(&homes[3]));
        assert!(!homes[2].path.exists());
        assert!(rows.iter().all(|row| !row.status.refreshing), "{rows:?}");
        assert_eq!(
            rows[2].status.error.as_deref(),
            Some(Unknown::Unreadable.why())
        );
        // Read again, the locked home is asked.
        drop(lock);
        service.poll(1000, false, &[]);
        settle(&mut service, 1000, &[]);
        assert!(asked(&homes[3]));
    }

    /// A query's last attempt is when it was admitted: a home that waited
    /// its turn is next due a full minute after it ran.
    #[test]
    fn a_home_admitted_late_is_next_due_a_minute_after_it_ran() {
        let temp = TempDir::new().unwrap();
        let homes = vec![home(temp.path(), "first"), home(temp.path(), "second")];
        let mut service = service(homes, "success");
        assert_eq!(refreshing(&service.poll(1000, false, &[])), [true, false]);
        // The second starts in a poll half a second later.
        settle(&mut service, 1500, &[]);
        assert_eq!(
            refreshing(&service.poll(1000 + CADENCE_MS, false, &[])),
            [true, false]
        );
        settle(&mut service, 1000 + CADENCE_MS, &[]);
        assert_eq!(
            refreshing(&service.poll(1499 + CADENCE_MS, false, &[])),
            [false, false]
        );
        assert_eq!(
            refreshing(&service.poll(1500 + CADENCE_MS, false, &[])),
            [false, true]
        );
        service.shutdown();
    }

    /// `u` once refreshes every home, the processes one after the other,
    /// also in polls that start nothing that is due, as while the usage pane
    /// is hidden.
    #[test]
    fn u_once_refreshes_every_home_one_process_after_the_other() {
        let temp = TempDir::new().unwrap();
        let homes: Vec<Home> = (0..3)
            .map(|n| home(temp.path(), &format!("home-{n}")))
            .collect();
        let mut service = service(homes.clone(), "success");
        service.poll(1000, false, &[]);
        settle(&mut service, 1000, &[]);
        let calls = |home: &Home| {
            fs::read_to_string(home.path.join("synthetic-calls"))
                .map_or(0, |calls| calls.matches("account/rateLimits/read").count())
        };
        assert!(homes.iter().all(|home| calls(home) == 1));
        assert_eq!(
            refreshing(&service.poll(2000, true, &[])),
            [true, false, false]
        );
        wait_until("`u` did not refresh every home", || {
            let rows = service.poll_starting(2001, Starts::Nothing, &[]);
            assert!(refreshing(&rows).iter().filter(|r| **r).count() <= 1);
            service.tasks().next().is_none() && homes.iter().all(|home| calls(home) == 2)
        });
        assert!(
            service
                .slots
                .iter()
                .all(|slot| slot.state.usage.requested.is_none())
        );
    }

    /// A one-shot pass starts every query at once, also those a queued poll
    /// left waiting their turn, and waits for their answers.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_one_shot_pass_starts_every_query_at_once_and_waits_for_them() {
        let temp = TempDir::new().unwrap();
        let homes: Vec<Home> = (0..3)
            .map(|n| home(temp.path(), &format!("home-{n}")))
            .collect();
        let mut service = service(homes.clone(), "timeout");
        let stop = Arc::clone(&service.stop);
        let overlapped = std::cell::Cell::new(false);
        // The queries never answer: once every process has started, the
        // pass is stopped.
        let Live {
            service: live,
            sign_ins,
            ..
        } = &mut service;
        live.finish_by(
            sign_ins,
            &mut Looks::default(),
            at(1000),
            Starts::All,
            &[],
            || {
                if !stop.load(Ordering::Relaxed)
                    && homes
                        .iter()
                        .all(|home| home.path.join("synthetic-pid").exists())
                {
                    let alive = homes.iter().map(process_of);
                    overlapped.set(alive.filter(|&(pid, token)| runs(pid, token)).count() == 3);
                    stop.store(true, Ordering::Relaxed);
                }
                at(1000)
            },
        );
        assert!(overlapped.get(), "the processes did not run at once");
        let temp = TempDir::new().unwrap();
        let homes: Vec<Home> = (0..3)
            .map(|n| home(temp.path(), &format!("home-{n}")))
            .collect();
        let mut waiting = self::service(homes, "success");
        assert_eq!(
            refreshing(&waiting.poll(1000, false, &[])),
            [true, false, false]
        );
        let rows = waiting.finish_at(1000);
        assert!(
            rows.iter()
                .all(|row| row.status.live && !row.status.refreshing),
            "{rows:?}"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn successful_query_also_reaps_descendants_holding_pipe_handles() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        let started = Instant::now();
        let result = query(
            &home,
            &ClaudeConfigDir::Unset,
            &mock_launcher("descendant"),
            HANG,
            &not_cancelled(),
            &mut || true,
        );
        assert!(matches!(result, Ok(Ok(_))), "{result:?}");
        // The descendant holds the pipes for as long as it lingers.
        assert!(started.elapsed() < HANG);
        let descendant = fs::read_to_string(home.path.join("synthetic-descendant")).unwrap();
        let (pid, token) = descendant.split_once(' ').unwrap();
        let (pid, token) = (pid.parse().unwrap(), Some(token.parse().unwrap()));
        // Its group or job was killed. On Linux another parent reaps it
        // soon after.
        wait_until("the descendant outlived its query", || {
            crate::platform::creation_token(pid).unwrap() != token
        });
    }

    #[test]
    fn limit_bucket_validation_and_expired_window_metadata() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        let result = serde_json::from_str::<ResponseResult>(r#"{"rateLimits":{"limitId":"other","primary":{"usedPercent":40,"windowDurationMins":300}}}"#).unwrap();
        assert!(codex_reading(&home, result, None, 2000).is_err());
        let result = serde_json::from_str::<ResponseResult>(r#"{"rateLimits":{"primary":{"usedPercent":40,"windowDurationMins":300,"resetsAt":1}}}"#).unwrap();
        let row = codex_reading(&home, result, None, 2000)
            .unwrap()
            .resolve(2000);
        assert_eq!(
            row.own(WindowKind::Session).unwrap().resets_at_ms,
            Some(1000)
        );
        // A share beyond 100% is no reading.
        let result = serde_json::from_str::<ResponseResult>(
            r#"{"rateLimits":{"primary":{"usedPercent":200,"windowDurationMins":300}}}"#,
        )
        .unwrap();
        assert!(codex_reading(&home, result, None, 2000).is_err());
    }

    /// The account server's reason that names the week is the weekly
    /// window's: the account of a kept answer is limited until that week
    /// resets, not after. The window keeps what was read of the week before.
    #[test]
    fn a_kept_live_codex_reason_ends_with_the_week_it_names() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        let result = serde_json::from_str::<ResponseResult>(r#"{"rateLimits":{"secondary":{"usedPercent":100,"windowDurationMins":10080,"resetsAt":9},"rateLimitReachedType":"weekly"}}"#).unwrap();
        let reading = codex_reading(&home, result, None, 2000).unwrap();
        let said = |at_ms| {
            let row = reading.resolve(at_ms);
            let week = row.own(WindowKind::Weekly).unwrap().limited.clone();
            (week, row.status.limited)
        };
        assert_eq!(said(8999), (Some("weekly".into()), Some("weekly".into())));
        assert_eq!(said(9000), (Some("weekly".into()), None));
    }

    #[test]
    fn two_live_codex_buckets_of_one_name_keep_the_windows_of_both() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        let mut service = service(vec![home.clone()], "same-name");
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(
            row.shares(1000),
            [
                (None, WindowKind::Session, Some(300), 5.0),
                (Some("Synthetic"), WindowKind::Session, Some(300), 30.0),
                (Some("Synthetic"), WindowKind::Weekly, Some(10_080), 60.0),
            ]
        );
        service.shutdown();
    }

    #[test]
    fn a_live_codex_window_without_a_length_or_plan_is_primary_whatever_a_passive_row_names() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        let mut service = service(vec![home.clone()], "no-plan");
        let mut passive = service.passive(Provider::Codex, &home);
        passive.plan = Some("free".into());
        passive.observed_at_ms = Some(5);
        let passive = [passive];
        service.poll(1000, false, &passive);
        let row = settle(&mut service, 1000, &passive).remove(0);
        assert_eq!(row.plan.as_deref(), Some("free"));
        assert_eq!(row.shares(1000), [(None, WindowKind::Other, None, 12.0)]);
        let primary = &row.windows[0];
        assert_eq!(
            (primary.label.as_deref(), primary.resets_at_ms),
            (Some("primary"), None)
        );
        service.shutdown();
    }

    #[test]
    fn codex_free_and_go_have_a_monthly_primary_only_when_it_has_no_duration() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "first");
        let kinds = |limits: &str, plan: Option<&str>| -> Vec<(WindowKind, Option<u64>)> {
            let result =
                serde_json::from_str::<ResponseResult>(&format!(r#"{{"rateLimits":{limits}}}"#))
                    .unwrap();
            codex_reading(&home, result, plan.map(str::to_owned), 2000)
                .unwrap()
                .resolve(2000)
                .windows
                .iter()
                .map(|w| (w.kind, w.window_minutes))
                .collect()
        };
        use WindowKind::*;
        let bare = r#"{"primary":{"usedPercent":12},"secondary":{"usedPercent":3}}"#;
        // The plan comes from the bucket, else from the account.
        assert_eq!(
            kinds(r#"{"planType":"free","primary":{"usedPercent":12}}"#, None),
            [(Monthly, None)]
        );
        assert_eq!(kinds(bare, Some("go")), [(Monthly, None), (Weekly, None)]);
        assert_eq!(kinds(bare, Some("plus")), [(Session, None), (Weekly, None)]);
        // Without a plan the primary window's period is not known.
        assert_eq!(kinds(bare, None), [(Other, None), (Weekly, None)]);
        // An explicit duration wins, and the kind follows from it.
        assert_eq!(
            kinds(
                r#"{"primary":{"usedPercent":12,"windowDurationMins":300}}"#,
                Some("free")
            ),
            [(Session, Some(300))]
        );
        assert_eq!(
            kinds(
                r#"{"primary":{"usedPercent":12,"windowDurationMins":44640}}"#,
                Some("plus")
            ),
            [(Monthly, Some(44_640))]
        );
    }

    #[cfg(windows)]
    #[test]
    fn npm_cmd_resolves_native_executable_without_a_shell() {
        let temp = TempDir::new().unwrap();
        let shim = temp.path().join("codex.cmd");
        fs::write(&shim, "DO NOT EXECUTE").unwrap();
        let binary = temp.path().join("node_modules/@openai/codex/node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc/bin/codex.exe");
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, "synthetic, never executed").unwrap();
        let launcher = resolve_launcher(Executable::Codex, Some(&shim), None).unwrap();
        assert_eq!(launcher.program, fs::canonicalize(binary).unwrap());
        assert_eq!(
            launcher.args,
            ["app-server", "--listen", "stdio://"].map(OsString::from)
        );
    }

    #[cfg(windows)]
    #[test]
    fn claude_resolves_its_npm_native_binary_or_the_native_install_directory() {
        let temp = TempDir::new().unwrap();
        let shim = temp.path().join("claude.cmd");
        fs::write(&shim, "DO NOT EXECUTE").unwrap();
        assert!(resolve_launcher(Executable::Claude, Some(&shim), None).is_err());
        let binary = temp
            .path()
            .join("node_modules/@anthropic-ai/claude-code/bin/claude.exe");
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, "synthetic, never executed").unwrap();
        let launcher = resolve_launcher(Executable::Claude, Some(&shim), None).unwrap();
        assert_eq!(launcher.program, fs::canonicalize(binary).unwrap());
        assert!(launcher.args.iter().all(|arg| arg != "--bare"));
        assert_eq!(launcher.args[0], "--print");
        let native = temp.path().join(".local/bin/claude.exe");
        fs::create_dir_all(native.parent().unwrap()).unwrap();
        fs::write(&native, "synthetic, never executed").unwrap();
        assert_eq!(
            resolve_candidate(Some(Executable::Claude), &native),
            fs::canonicalize(&native).ok()
        );
    }

    // Antigravity: Google's quota summary, asked with the home's saved
    // sign-in through a scripted transport. Every value is invented.

    use crate::antigravity_usage::WORDS as AGY_WORDS;

    /// Answers each request with the next scripted answer, counts the
    /// requests, and can hold a request until one of its cancel flags is set.
    struct Google {
        answers: std::sync::Mutex<std::collections::VecDeque<Result<Vec<u8>, HttpError>>>,
        asked: Arc<std::sync::atomic::AtomicUsize>,
        hold: bool,
    }

    impl Transport for Google {
        fn send(&self, _: Request, cancel: Cancel<'_>) -> Result<crate::http::Response, HttpError> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            if self.hold {
                let began = Instant::now();
                while began.elapsed() < LINGER {
                    if cancel.iter().any(|flag| flag.load(Ordering::Relaxed)) {
                        return Err(HttpError::Cancelled);
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
            self.answers
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(HttpError::Connection))
                .map(Into::into)
        }
    }

    /// Two families in the shape Google answered on 2026-11-22.
    const SUMMARY: &str = r#"{"groups":[
        {"displayName":"Gemini Models","buckets":[
            {"bucketId":"gemini-5h","window":"5h","resetTime":"2999-01-01T05:00:00Z","remainingFraction":0.75},
            {"bucketId":"gemini-weekly","window":"weekly","resetTime":"2999-01-07T00:00:00Z","remainingFraction":0.5}]},
        {"displayName":"Claude and GPT models","buckets":[
            {"bucketId":"3p-weekly","window":"weekly","remainingFraction":1}]}]}"#;
    const VALID: &str = "2999-01-01T00:00:00Z";
    const EXPIRED: &str = "2001-01-01T00:00:00Z";

    /// A sign-in of an Antigravity profile home, as the CLI writes it.
    fn agy_json(token: &str, email: &str, expiry: &str) -> String {
        format!(
            r#"{{"token":{{"access_token":"{token}","refresh_token":"1//synthetic-refresh","expiry":"{expiry}"}},"auth_method":"consumer","id_token_email":"{email}"}}"#
        )
    }

    /// Save a sign-in in an Antigravity profile home, as the CLI writes it.
    fn agy_sign_in(home: &Path, token: &str, email: &str, expiry: &str) {
        fs::write(
            home.join(crate::antigravity_sign_in::TOKEN_FILE),
            agy_json(token, email, expiry),
        )
        .unwrap();
    }

    /// Changes that the next queries make to a sign-in just before they
    /// read it, one each, as when it is replaced between a check and a
    /// query's own read.
    type BeforeRead = Arc<std::sync::Mutex<std::collections::VecDeque<Box<dyn FnOnce() + Send>>>>;

    fn before_read_hook(changes: &BeforeRead) -> impl Fn(Cancel<'_>) + Send + Sync + 'static {
        let changes = Arc::clone(changes);
        move |_| {
            let change = changes.lock().unwrap().pop_front();
            if let Some(change) = change {
                change();
            }
        }
    }

    /// [`agy_service`], whose queries first make the changes it returns.
    fn agy_service_before_read(homes: Vec<Home>, google: Google) -> (Live, BeforeRead) {
        let changes = BeforeRead::default();
        let mut service = agy_service(homes, scripted(vec![], false).0);
        service.sources[Provider::Antigravity] =
            Some(Ok(Source::Reader(Reader::Antigravity(Arc::new(
                QuotaReader::with_hook(Box::new(google), before_read_hook(&changes)),
            )))));
        (service, changes)
    }

    /// Answers as `google` does, and as it answers its first request saves
    /// `then` over the sign-in at `path`, with the file's size and write
    /// time kept: another account signs in after the query read the one
    /// before. `hidden`: behind a stamp that does not show the change.
    struct ReplacedOnSend {
        path: PathBuf,
        then: std::sync::Mutex<Option<String>>,
        moved: bool,
        hidden: bool,
        google: Google,
    }

    impl Transport for ReplacedOnSend {
        fn send(
            &self,
            request: Request,
            cancel: Cancel<'_>,
        ) -> Result<crate::http::Response, HttpError> {
            if let Some(then) = self.then.lock().unwrap().take() {
                assert_eq!(fs::metadata(&self.path).unwrap().len(), then.len() as u64);
                if self.hidden {
                    crate::account_usage::tests::hide_changes(&self.path);
                }
                crate::sign_in::tests::replace_keeping_time(&self.path, &then, self.moved);
            }
            self.google.send(request, cancel)
        }
    }

    /// A service for `homes` of Antigravity alone, asking through `google`.
    fn agy_service(homes: Vec<Home>, google: impl Transport + 'static) -> Live {
        let mut service = Live::new(LiveUsageService::new(
            None,
            PerProvider::from_fn(|p| {
                if p == Provider::Antigravity {
                    homes.clone()
                } else {
                    Vec::new()
                }
            }),
            &PerProvider::default(),
        ));
        service.sources[Provider::Antigravity] = Some(Ok(Source::Reader(Reader::Antigravity(
            Arc::new(QuotaReader::with_transport(Box::new(google))),
        ))));
        service
    }

    fn scripted(
        answers: Vec<Result<Vec<u8>, HttpError>>,
        hold: bool,
    ) -> (Google, Arc<std::sync::atomic::AtomicUsize>) {
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let google = Google {
            answers: std::sync::Mutex::new(answers.into()),
            asked: asked.clone(),
            hold,
        };
        (google, asked)
    }

    fn summary() -> Result<Vec<u8>, HttpError> {
        Ok(SUMMARY.as_bytes().to_vec())
    }

    fn scopes(row: &AccountUsage) -> Vec<(&str, WindowKind, f64)> {
        row.windows
            .iter()
            .map(|w| (w.scope.as_deref().unwrap_or(""), w.kind, w.used_percent))
            .collect()
    }

    // The renewal of the default home's sign-in by `agy models`, with a test
    // binary standing in for `agy` and a file for the Credential Manager.

    const AGY_EMAIL: &str = "renewed@example.invalid";
    const AGY_RENEWED: &str = "ya29.synthetic-renewed";
    /// One run of the stand-in, as `mock_agy` records it: started with
    /// `models` last, its input at its end, the mark of a usage query, none
    /// of the variables that point `agy` elsewhere, in the temporary folder.
    #[cfg(windows)]
    const AGY_RUN: &str = "models stdin=closed marker=1 elsewhere= cwd=temp\n";

    /// Stands in for `agy models`: records how it was started, and in mode
    /// `agy-renew` saves a renewed sign-in as `agy` would.
    fn mock_agy(mode: &str, home: &Path) {
        let mut buffer = [0u8; 16];
        let stdin = match std::io::stdin().read(&mut buffer) {
            Ok(0) => "closed",
            _ => "open",
        };
        let elsewhere: Vec<&str> = AGY_ELSEWHERE
            .iter()
            .copied()
            .filter(|name| std::env::var_os(name).is_some())
            .collect();
        let temp = std::env::current_dir()
            .ok()
            .and_then(|dir| fs::canonicalize(dir).ok())
            == fs::canonicalize(std::env::temp_dir()).ok();
        let run = format!(
            "{} stdin={stdin} marker={} elsewhere={} cwd={}\n",
            std::env::args().next_back().unwrap_or_default(),
            std::env::var(crate::platform::USAGE_QUERY_VARIABLE).unwrap_or_default(),
            elsewhere.join(","),
            if temp { "temp" } else { "other" },
        );
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(home.join("synthetic-agy-runs"))
            .unwrap()
            .write_all(run.as_bytes())
            .unwrap();
        if mode == "agy-renew" {
            agy_credential(home, AGY_RENEWED, VALID);
        }
    }

    /// The runs of the stand-in for `agy` in `home`.
    fn agy_runs(home: &Home) -> String {
        fs::read_to_string(home.path.join("synthetic-agy-runs")).unwrap_or_default()
    }

    /// Save a sign-in of [`AGY_EMAIL`] where a test reads the Credential
    /// Manager entry of the default home `home`.
    fn agy_credential(home: &Path, token: &str, expiry: &str) {
        fs::write(
            home.join(crate::antigravity_sign_in::tests::CREDENTIAL_MANAGER),
            agy_json(token, AGY_EMAIL, expiry),
        )
        .unwrap();
    }

    /// Answers every request with [`SUMMARY`], and records whether each
    /// went with the renewed token.
    #[derive(Clone, Default)]
    struct Bearers(Arc<std::sync::Mutex<Vec<bool>>>);

    impl Transport for Bearers {
        fn send(
            &self,
            request: Request,
            _: Cancel<'_>,
        ) -> Result<crate::http::Response, HttpError> {
            self.0.lock().unwrap().push(request.bearer.is(AGY_RENEWED));
            summary().map(Into::into)
        }
    }

    /// A service for the default Antigravity home of `user`, asking through
    /// `google`, whose renewals start the stand-in for `agy` in `mode` with
    /// every variable that points `agy` elsewhere set in TTAM's environment.
    fn agy_renewing(user: &Path, mode: &str, google: impl Transport + 'static) -> (Live, Home) {
        agy_renewing_queried(user, mode, google, &PerProvider::default())
    }

    /// [`agy_renewing`], asked as `queries` say, with the home added after
    /// the start.
    fn agy_renewing_queried(
        user: &Path,
        mode: &str,
        google: impl Transport + 'static,
        queries: &PerProvider<LiveQuery>,
    ) -> (Live, Home) {
        let home = home(&user.join(".gemini"), "antigravity-cli");
        let mut service = Live::new(LiveUsageService::new(None, PerProvider::default(), queries));
        service.sources[Provider::Antigravity] = Some(Ok(Source::Reader(Reader::Antigravity(
            Arc::new(QuotaReader::with_transport(Box::new(google))),
        ))));
        service.set_homes(Provider::Antigravity, std::slice::from_ref(&home));
        service.sign_ins = SignIns::new(Some(user.into()), None);
        service.timeout = HANG;
        let mut inherit: Vec<(OsString, OsString)> = AGY_ELSEWHERE
            .iter()
            .map(|name| (name.into(), "synthetic".into()))
            .collect();
        inherit.push(("TTAM_TEST_USAGE_MOCK".into(), mode.into()));
        inherit.push(("TTAM_TEST_USAGE_HOME".into(), home.path.clone().into()));
        service.agy = Some(Agy {
            program: std::env::current_exe().unwrap(),
            args: [
                "--exact",
                "live_usage::tests::mock_app_server",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ]
            .into_iter()
            .map(OsString::from)
            .collect(),
            inherit,
            started: Arc::default(),
        });
        (service, home)
    }

    /// An expired sign-in of the default home, read from the Credential
    /// Manager, starts `agy models` once, and the quota is asked in the same
    /// attempt with the token it saved.
    #[cfg(windows)]
    #[test]
    fn an_expired_credential_manager_sign_in_is_renewed_by_agy_and_asked_with_at_once() {
        let user = TempDir::new().unwrap();
        let google = Bearers::default();
        let (mut service, home) = agy_renewing(user.path(), "agy-renew", google.clone());
        agy_credential(&home.path, "ya29.synthetic-expired", EXPIRED);
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(agy_runs(&home), AGY_RUN);
        assert_eq!(*google.0.lock().unwrap(), [true]);
        assert!(row.status.live && row.status.unusable.is_none(), "{row:?}");
        assert!(!scopes(&row).is_empty());
    }

    /// With provider programs off, an expired sign-in of the default home
    /// is not renewed: no `agy` starts, nothing is asked with the expired
    /// token, and the row says the sign-in expired.
    #[cfg(windows)]
    #[test]
    fn with_programs_off_an_expired_credential_manager_sign_in_starts_no_agy() {
        let user = TempDir::new().unwrap();
        let google = Bearers::default();
        let mut queries = PerProvider::<LiveQuery>::default();
        queries[Provider::Antigravity].programs = false;
        let (mut service, home) =
            agy_renewing_queried(user.path(), "agy-renew", google.clone(), &queries);
        agy_credential(&home.path, "ya29.synthetic-expired", EXPIRED);
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(
            service.agy.as_ref().unwrap().started.load(Ordering::SeqCst),
            0
        );
        assert_eq!(agy_runs(&home), "");
        assert!(google.0.lock().unwrap().is_empty());
        assert_eq!(row.status.unusable, Some(Unusable::Expired), "{row:?}");
        assert_eq!(row.status.unavailable.as_deref(), Some(AGY_WORDS.expired));
    }

    /// The read that finds the default home's sign-in expired decides: a
    /// token file it read is not renewed, also when the file is gone right
    /// after and the Credential Manager holds an expired sign-in.
    #[cfg(windows)]
    #[test]
    fn an_expired_token_file_gone_after_its_read_starts_no_agy() {
        static TOKEN_FILE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
        /// The clock of the query's read, taken once the token file was
        /// read: it removes that file.
        fn removing() -> u64 {
            if let Some(path) = TOKEN_FILE.lock().unwrap().take() {
                fs::remove_file(path).unwrap();
            }
            1_800_000_000_000
        }
        let user = TempDir::new().unwrap();
        let (mut service, home) = agy_renewing(user.path(), "agy-renew", Bearers::default());
        service.sources[Provider::Antigravity] = Some(Ok(Source::Reader(Reader::Antigravity(
            Arc::new(QuotaReader::with_transport(Box::new(Bearers::default())).on_clock(removing)),
        ))));
        agy_credential(&home.path, "ya29.synthetic-expired", EXPIRED);
        agy_sign_in(&home.path, "ya29.synthetic-expired", AGY_EMAIL, EXPIRED);
        *TOKEN_FILE.lock().unwrap() = Some(home.path.join(crate::antigravity_sign_in::TOKEN_FILE));
        service.poll(1000, false, &[]);
        // Without polling again: a later query reads the Credential Manager.
        service.settle();
        assert!(
            TOKEN_FILE.lock().unwrap().is_none(),
            "the token file was not read"
        );
        assert_eq!(agy_runs(&home), "");
        assert_eq!(
            service.agy.as_ref().unwrap().started.load(Ordering::SeqCst),
            0
        );
    }

    /// A worker already cancelled starts no `agy`.
    #[test]
    fn a_cancelled_renewal_starts_nothing() {
        let user = TempDir::new().unwrap();
        let (service, home) = agy_renewing(user.path(), "agy-renew", Bearers::default());
        let agy = service.agy.clone().unwrap();
        agy.renew(HANG, &[Arc::new(AtomicBool::new(true))]);
        assert_eq!(agy.started.load(Ordering::SeqCst), 0);
        assert_eq!(agy_runs(&home), "");
    }

    /// A start that leaves the sign-in expired says so, and is followed by
    /// none within the hour, also on `u`, then by one.
    #[cfg(windows)]
    #[test]
    fn a_renewal_that_did_not_renew_is_tried_again_only_an_hour_after_it_started() {
        const HOUR: u64 = 60 * 60 * 1000;
        let user = TempDir::new().unwrap();
        let google = Bearers::default();
        let (mut service, home) = agy_renewing(user.path(), "agy-keep", google.clone());
        agy_credential(&home.path, "ya29.synthetic-expired", EXPIRED);
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(agy_runs(&home), AGY_RUN);
        assert_eq!(row.status.unusable, Some(Unusable::Expired), "{row:?}");
        let not_renewed = crate::antigravity_usage::NOT_RENEWED;
        assert_eq!(row.status.unavailable.as_deref(), Some(not_renewed));
        for at_ms in [1000 + CADENCE_MS, 1000 + HOUR - 1] {
            service.poll(at_ms, true, &[]);
            let row = settle(&mut service, at_ms, &[]).remove(0);
            assert_eq!(row.status.unavailable.as_deref(), Some(not_renewed));
        }
        assert_eq!(agy_runs(&home), AGY_RUN, "started again within the hour");
        service.poll(1000 + HOUR, true, &[]);
        settle(&mut service, 1000 + HOUR, &[]);
        assert_eq!(agy_runs(&home), AGY_RUN.repeat(2));
        assert!(google.0.lock().unwrap().is_empty());
    }

    /// A stand-in that never ends is ended at the deadline, with what it
    /// started; it carries the mark that keeps it out of the agents table.
    #[cfg(windows)]
    #[test]
    fn a_renewal_that_does_not_end_is_ended_at_its_deadline_with_its_descendants() {
        let user = TempDir::new().unwrap();
        let (mut service, home) = agy_renewing(user.path(), "tree", Bearers::default());
        service.timeout = Duration::from_secs(8);
        agy_credential(&home.path, "ya29.synthetic-expired", EXPIRED);
        let began = Instant::now();
        service.poll(1000, false, &[]);
        wait_until("the stand-in did not start", || {
            home.path.join("synthetic-tree").exists() && home.path.join("synthetic-leaf").exists()
        });
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert!(began.elapsed() >= service.timeout);
        assert_tree_ended(&home.path);
        for name in ["synthetic-tree-marker", "synthetic-leaf-marker"] {
            assert_eq!(fs::read_to_string(home.path.join(name)).unwrap(), "1");
        }
        assert_eq!(
            row.status.unavailable.as_deref(),
            Some(crate::antigravity_usage::NOT_RENEWED)
        );
    }

    /// Only the default home's sign-in read from the Credential Manager is
    /// renewed: a profile home and a default home with its token file are
    /// not, and off Windows the Credential Manager is not read at all.
    #[test]
    fn no_other_antigravity_sign_in_starts_agy() {
        let user = TempDir::new().unwrap();
        let profile = home(&user.path().join("profiles"), "antigravity-acp");
        agy_sign_in(&profile.path, "ya29.synthetic-expired", AGY_EMAIL, EXPIRED);
        let (mut service, default) = agy_renewing(user.path(), "agy-renew", Bearers::default());
        service.set_homes(Provider::Antigravity, &[default.clone(), profile.clone()]);
        agy_credential(&default.path, "ya29.synthetic-expired", EXPIRED);
        // Off Windows the default home is not read without its token file.
        if cfg!(windows) {
            agy_sign_in(&default.path, "ya29.synthetic-expired", AGY_EMAIL, EXPIRED);
        }
        service.poll(1000, false, &[]);
        let rows = settle(&mut service, 1000, &[]);
        assert_eq!(agy_runs(&default), "");
        let expired = rows
            .iter()
            .filter(|row| row.status.unusable == Some(Unusable::Expired))
            .count();
        assert_eq!(expired, if cfg!(windows) { 2 } else { 1 }, "{rows:?}");
        for row in rows
            .iter()
            .filter(|row| row.status.unusable == Some(Unusable::Expired))
        {
            assert_eq!(row.status.unavailable.as_deref(), Some(AGY_WORDS.expired));
        }
    }

    /// The default home's sign-in in the macOS keychain: the first query's
    /// read tells the checks whose it is, and the next asks with it. The
    /// checks start no tool: each query reads the item once before it asks
    /// and once after.
    #[cfg(unix)]
    #[test]
    fn a_default_home_in_the_macos_keychain_is_asked_once_a_read_named_its_account() {
        use crate::keychain::tests::{holding, runs};
        let user = TempDir::new().unwrap();
        let tool = TempDir::new().unwrap();
        let home = home(&user.path().join(".gemini"), "antigravity-cli");
        let keychain = holding(
            tool.path(),
            Some(&agy_json("ya29.synthetic-keychain", AGY_EMAIL, VALID)),
        );
        let (google, asked) = scripted(vec![summary()], false);
        let mut service = agy_service(vec![home.clone()], google);
        service.sign_ins =
            SignIns::new(Some(user.path().into()), None).with_keychain(keychain, "synthetic");
        let mut row = None;
        for at in 1..=5 {
            service.poll(1000 * at, false, &[]);
            let rows = settle(&mut service, 1000 * at, &[]);
            if rows[0].status.live {
                row = Some(rows[0].clone());
                break;
            }
        }
        let row = row.expect("no reading from the keychain's sign-in");
        assert_eq!(scopes(&row).len(), 3);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert_eq!(runs(tool.path()), 3);
    }

    /// An expired sign-in in the macOS keychain is not renewed: Antigravity
    /// renews it when it next runs.
    #[cfg(unix)]
    #[test]
    fn an_expired_sign_in_in_the_macos_keychain_does_not_start_agy() {
        use crate::keychain::tests::holding;
        let user = TempDir::new().unwrap();
        let tool = TempDir::new().unwrap();
        let (mut service, default) = agy_renewing(user.path(), "agy-renew", Bearers::default());
        let keychain = holding(
            tool.path(),
            Some(&agy_json("ya29.synthetic-expired", AGY_EMAIL, EXPIRED)),
        );
        service.sign_ins =
            SignIns::new(Some(user.path().into()), None).with_keychain(keychain, "synthetic");
        let mut rows = Vec::new();
        for at in 1..=3 {
            service.poll(1000 * at, false, &[]);
            rows = settle(&mut service, 1000 * at, &[]);
        }
        assert_eq!(rows[0].status.unusable, Some(Unusable::Expired), "{rows:?}");
        assert_eq!(
            rows[0].status.unavailable.as_deref(),
            Some(AGY_WORDS.expired)
        );
        assert_eq!(agy_runs(&default), "");
    }

    /// An item the keychain's tool did not find is the quiet state with its
    /// note, not "no sign-in saved", and is looked for again at the usual
    /// pace: a sign-in made meanwhile is read.
    #[cfg(unix)]
    #[test]
    fn a_sign_in_not_found_in_the_keychain_is_looked_for_again() {
        use crate::keychain::tests::{holding, runs};
        let user = TempDir::new().unwrap();
        let tool = TempDir::new().unwrap();
        let home = home(&user.path().join(".gemini"), "antigravity-cli");
        let (google, asked) = scripted(vec![summary()], false);
        let mut service = agy_service(vec![home.clone()], google);
        service.sign_ins = SignIns::new(Some(user.path().into()), None)
            .with_keychain(holding(tool.path(), None), "synthetic");
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(row.status.unusable, Some(Unusable::NotReadHere), "{row:?}");
        assert_eq!(
            (row.status.error, row.status.unavailable.as_deref()),
            (None, Some(crate::token_usage::NOT_IN_KEYCHAIN))
        );
        assert_eq!(runs(tool.path()), 1);
        // Signed in meanwhile.
        holding(
            tool.path(),
            Some(&agy_json("ya29.synthetic-later", AGY_EMAIL, VALID)),
        );
        let mut live = false;
        for step in 1..=4 {
            let at = 1000 + step * CADENCE_MS;
            service.poll(at, false, &[]);
            live = settle(&mut service, at, &[])[0].status.live;
            if live {
                break;
            }
        }
        assert!(live, "the sign-in made meanwhile was not read");
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    /// An item that names no account TTAM can tell is read again at the
    /// usual pace and on a manual refresh: only a query reads the keychain,
    /// so a sign-in made again is read.
    #[cfg(unix)]
    #[test]
    fn a_keychain_item_that_names_no_account_is_read_again() {
        use crate::keychain::tests::{holding, runs};
        let user = TempDir::new().unwrap();
        let tool = TempDir::new().unwrap();
        let home = home(&user.path().join(".gemini"), "antigravity-cli");
        let (google, asked) = scripted(vec![summary(), summary()], false);
        let mut service = agy_service(vec![home.clone()], google);
        service.sign_ins = SignIns::new(Some(user.path().into()), None)
            .with_keychain(holding(tool.path(), Some("not a sign-in")), "synthetic");
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(
            row.status.error.as_deref(),
            Some("The saved Antigravity sign-in could not be read."),
            "{row:?}"
        );
        assert_eq!(runs(tool.path()), 1);
        // Signed in again, read at the usual pace.
        holding(
            tool.path(),
            Some(&agy_json("ya29.synthetic-later", AGY_EMAIL, VALID)),
        );
        let mut live = None;
        for step in 1..=4 {
            let at = 1000 + step * CADENCE_MS;
            service.poll(at, false, &[]);
            if settle(&mut service, at, &[])[0].status.live {
                live = Some(at);
                break;
            }
        }
        let at = live.expect("the sign-in made again was not read");
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        // Broken again, and signed in again: `u` reads it at once.
        holding(tool.path(), Some("not a sign-in"));
        service.poll(at + CADENCE_MS, true, &[]);
        let row = settle(&mut service, at + CADENCE_MS, &[]).remove(0);
        assert!(!row.status.live, "{row:?}");
        holding(
            tool.path(),
            Some(&agy_json("ya29.synthetic-again", AGY_EMAIL, VALID)),
        );
        service.poll(at + CADENCE_MS + 1, true, &[]);
        let row = settle(&mut service, at + CADENCE_MS + 1, &[]).remove(0);
        assert!(row.status.live, "{row:?}");
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    /// A keychain that did not give the sign-in is the quiet state with its
    /// note, and is not asked again in the run.
    #[cfg(unix)]
    #[test]
    fn a_keychain_that_did_not_give_the_sign_in_is_not_asked_again() {
        let user = TempDir::new().unwrap();
        let tool = TempDir::new().unwrap();
        let home = home(&user.path().join(".gemini"), "antigravity-cli");
        let runs = tool.path().join("runs");
        let keychain = crate::keychain::tests::standing_in(
            tool.path(),
            &format!("echo run >> '{}'; exit 36", runs.display()),
            Duration::from_secs(5),
        );
        let (google, asked) = scripted(vec![summary()], false);
        let mut service = agy_service(vec![home.clone()], google);
        service.sign_ins =
            SignIns::new(Some(user.path().into()), None).with_keychain(keychain, "synthetic");
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(row.status.unusable, Some(Unusable::NotReadHere), "{row:?}");
        assert_eq!(row.status.error, None);
        assert_eq!(
            row.status.unavailable.as_deref(),
            Some(crate::token_usage::WITHHELD)
        );
        service.poll(1000 + CADENCE_MS, false, &[]);
        settle(&mut service, 1000 + CADENCE_MS, &[]);
        assert_eq!(fs::read_to_string(&runs).unwrap().lines().count(), 1);
        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_antigravity_home_shows_a_reading_with_its_families() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "antigravity");
        agy_sign_in(
            &home.path,
            "ya29.synthetic-families",
            "a@example.invalid",
            VALID,
        );
        let (google, asked) = scripted(vec![summary()], false);
        let mut service = agy_service(vec![home.clone()], google);
        assert!(service.poll(1000, false, &[])[0].status.refreshing);
        let rows = settle(&mut service, 1000, &[]);
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.provider, Provider::Antigravity);
        assert_eq!(row.home_id, home.id(Provider::Antigravity));
        assert_eq!(
            scopes(row),
            [
                ("Gemini Models", WindowKind::Session, 25.0),
                ("Gemini Models", WindowKind::Weekly, 50.0),
                ("Claude and GPT models", WindowKind::Weekly, 0.0),
            ]
        );
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(row.plan, None);
        assert!(row.observed_at_ms.is_some());
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        let json = serde_json::to_string(&rows).unwrap();
        assert!(!json.contains("synthetic-families") && !json.contains("example.invalid"));
    }

    #[test]
    fn antigravity_reports_of_one_limit_show_as_one_window_with_the_higher_share() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "antigravity");
        agy_sign_in(&home.path, "ya29.synthetic-one", "a@example.invalid", VALID);
        // One bucket reported twice, and another bucket of the same family
        // and period.
        let answer = br#"{"groups":[{"displayName":"Gemini Models","buckets":[
            {"bucketId":"gemini-5h","window":"5h","remainingFraction":0.75},
            {"bucketId":"gemini-5h","window":"5h","remainingFraction":0.25},
            {"bucketId":"gemini-5h-pro","window":"5h","remainingFraction":0.5}]}]}"#;
        let (google, _) = scripted(vec![Ok(answer.to_vec())], false);
        let mut service = agy_service(vec![home.clone()], google);
        service.poll(1000, false, &[]);
        let rows = settle(&mut service, 1000, &[]);
        assert_eq!(
            scopes(&rows[0]),
            [("Gemini Models", WindowKind::Session, 75.0)]
        );
    }

    #[test]
    fn switched_off_antigravity_usage_reads_no_sign_in_and_asks_nothing() {
        const TOKEN: &str = "ya29.synthetic-switched-off";
        crate::token_usage::tests::watch(TOKEN);
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "antigravity");
        agy_sign_in(&home.path, TOKEN, "a@example.invalid", VALID);
        let homes = PerProvider::from_fn(|p| {
            if p == Provider::Antigravity {
                vec![home.clone()]
            } else {
                Vec::new()
            }
        });
        // `[antigravity] usage = false`, or TTAM's own requests, its one
        // route, off: the service gives its homes no slot.
        let usage = LiveQuery {
            enabled: false,
            ..LiveQuery::default()
        };
        let requests = LiveQuery {
            requests: false,
            ..LiveQuery::default()
        };
        for off in [&usage, &requests] {
            let mut queries = PerProvider::<LiveQuery>::default();
            queries[Provider::Antigravity] = off.clone();
            let mut service = Live::new(LiveUsageService::new(None, homes.clone(), &queries));
            service.set_homes(Provider::Antigravity, &homes[Provider::Antigravity]);
            assert!(service.poll(1000, true, &[]).is_empty());
            assert!(service.finish(&[]).is_empty());
        }
        // The master switch off, and the provider's own off, in `ttam usage`.
        let settings = |antigravity: &LiveQuery| crate::settings::Settings {
            homes: homes.clone(),
            interval: Duration::from_secs(1),
            diagnostics: vec![],
            live_usage: None,
            keychain: false,
            requests: true,
            programs: true,
            queries: PerProvider::from_fn(|p| match p {
                Provider::Antigravity => antigravity.clone(),
                _ => LiveQuery::default(),
            }),
        };
        for (live, antigravity) in [
            (false, &LiveQuery::default()),
            (true, &usage),
            (true, &requests),
        ] {
            let report = crate::usage::read(
                &settings(antigravity),
                live,
                vec![],
                &mut Default::default(),
            );
            assert!(
                report.account_usage.is_empty(),
                "{:?}",
                report.account_usage
            );
            // Its homes are not listed, so they do not make the report
            // incomplete: here there is no home at all.
            assert!(report.homes.is_empty());
        }
        assert_eq!(crate::secret::tests::reads_under(temp.path()), 0);
        assert_eq!(crate::token_usage::tests::asked_with(TOKEN), 0);
    }

    // Cursor: its dashboard service, asked with the user's saved Cursor CLI
    // sign-in through a scripted transport. Every value is invented.

    /// A service for the default Cursor home of the user home `user`,
    /// asking through `cursor`, with the checks of that user's sign-ins.
    fn cursor_service(user: &Path, cursor: impl Transport + 'static) -> (Live, Home) {
        let home = home(user, ".cursor");
        let mut homes = PerProvider::<Vec<Home>>::default();
        homes[Provider::Cursor] = vec![home.clone()];
        let mut service = Live::new(LiveUsageService::new(None, homes, &PerProvider::default()));
        service.sign_ins = SignIns::new(Some(user.into()), None);
        service.sources[Provider::Cursor] = Some(Ok(Source::Reader(Reader::Cursor(Arc::new(
            UsageReader::with_transport(Box::new(cursor)),
        )))));
        (service, home)
    }

    /// Save the Cursor CLI's sign-in of `user` with a token of `subject`,
    /// as an older CLI keeps it on every platform.
    fn cursor_sign_in(user: &Path, subject: &str, exp: u64) {
        let path = crate::cursor_sign_in::tests::auth_file(user);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let token = crate::cursor_sign_in::tests::token_of(subject, exp);
        fs::write(path, crate::cursor_sign_in::tests::plain(&token)).unwrap();
    }

    fn period_usage() -> Result<Vec<u8>, HttpError> {
        Ok(
            crate::cursor_usage::tests::answer(r#""1790000000000""#, r#""1792678400000""#)
                .into_bytes(),
        )
    }

    #[test]
    fn a_cursor_home_shows_the_usage_of_the_users_cli_sign_in() {
        let temp = TempDir::new().unwrap();
        cursor_sign_in(temp.path(), "synthetic|cursor-one", 4_000_000_000);
        let (cursor, asked) = scripted(vec![period_usage()], false);
        let (mut service, home) = cursor_service(temp.path(), cursor);
        assert!(service.poll(1000, false, &[])[0].status.refreshing);
        let rows = settle(&mut service, 1000, &[]);
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.provider, Provider::Cursor);
        assert_eq!(row.home_id, home.id(Provider::Cursor));
        assert_eq!(
            scopes(row),
            [
                ("", WindowKind::Monthly, 6.0),
                ("Auto and Composer", WindowKind::Monthly, 12.5),
                ("Other models", WindowKind::Monthly, 0.25),
            ]
        );
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(row.source, "live Cursor period usage");
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        let json = serde_json::to_string(&rows).unwrap();
        assert!(!json.contains("cursor-one") && !json.contains("synthetic.invalid"));
    }

    #[test]
    fn a_cursor_account_switch_drops_the_reading_and_an_expired_token_asks_nothing() {
        let temp = TempDir::new().unwrap();
        cursor_sign_in(temp.path(), "synthetic|cursor-one", 4_000_000_000);
        let (cursor, asked) = scripted(vec![period_usage(), period_usage()], false);
        let (mut service, _) = cursor_service(temp.path(), cursor);
        service.poll(1000, false, &[]);
        assert!(settle(&mut service, 1000, &[])[0].status.live);
        // Another account signs in, whose token has expired: nothing of the
        // first account is shown, and nothing is asked.
        cursor_sign_in(temp.path(), "synthetic|cursor-two-x", 1);
        service
            .sign_ins
            .forget(Provider::Cursor, &service.service.slots[0].home);
        service.poll(2000, true, &[]);
        let rows = settle(&mut service, 2000, &[]);
        let row = &rows[0];
        assert_eq!(row.observed_at_ms, None, "{row:?}");
        assert!(row.windows.is_empty() && !row.status.live, "{row:?}");
        assert_eq!(row.status.unusable, Some(Unusable::Expired));
        assert_eq!(
            row.status.unavailable.as_deref(),
            Some(crate::cursor_usage::WORDS.expired)
        );
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    /// A token sent just before it expires can reach Cursor after: Cursor
    /// refuses it with a 401. The row says that the sign-in was not
    /// accepted, and once the expiry has passed, that it expired. Neither
    /// shows the earlier reading as live.
    #[test]
    fn a_cursor_token_refused_as_it_expires_says_so_and_then_that_it_expired() {
        use std::sync::atomic::AtomicU64;
        const EXPIRY_S: u64 = 4_000_000_000;
        static NOW: AtomicU64 = AtomicU64::new(EXPIRY_S * 1000 - 1000);
        fn clock() -> u64 {
            NOW.load(Ordering::Relaxed)
        }
        let temp = TempDir::new().unwrap();
        cursor_sign_in(temp.path(), "synthetic|cursor-one", EXPIRY_S);
        let (cursor, asked) = scripted(vec![period_usage(), Err(HttpError::status(401))], false);
        let (mut service, _) = cursor_service(temp.path(), scripted(vec![], false).0);
        service.sources[Provider::Cursor] = Some(Ok(Source::Reader(Reader::Cursor(Arc::new(
            UsageReader::with_transport(Box::new(cursor)).on_clock(clock),
        )))));
        service.wall = clock;
        service.poll(1000, false, &[]);
        let read = settle(&mut service, 1000, &[]).remove(0);
        assert!(read.status.live, "{read:?}");
        service.poll(2000, true, &[]);
        let row = settle(&mut service, 2000, &[]).remove(0);
        assert_eq!(
            row.status.error.as_deref(),
            Some(crate::cursor_usage::WORDS.rejected)
        );
        assert!(!row.status.live && row.status.unusable.is_none(), "{row:?}");
        assert!(row.source.starts_with("cached "), "{row:?}");
        assert_eq!(row.observed_at_ms, read.observed_at_ms);
        NOW.store(EXPIRY_S * 1000, Ordering::Relaxed);
        service.poll(3000, true, &[]);
        let row = settle(&mut service, 3000, &[]).remove(0);
        assert_eq!(row.status.unusable, Some(Unusable::Expired), "{row:?}");
        assert_eq!(row.status.error, None);
        assert!(!row.status.live);
        assert_eq!(row.observed_at_ms, read.observed_at_ms);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    /// Not knowing where the CLI keeps the sign-in is neither a damaged one
    /// nor none at all.
    #[test]
    fn a_cursor_sign_in_ttam_does_not_read_is_neither_failed_nor_missing_and_asks_nothing() {
        let temp = TempDir::new().unwrap();
        cursor_sign_in(temp.path(), "synthetic|cursor-one", 4_000_000_000);
        let (cursor, asked) = scripted(vec![period_usage()], false);
        let (mut service, home) = cursor_service(temp.path(), cursor);
        service.sign_ins = SignIns::new(None, None);
        service.poll(1000, false, &[]);
        let rows = settle(&mut service, 1000, &[]);
        let row = &rows[0];
        assert_eq!(row.observed_at_ms, None);
        assert_eq!(row.status.unusable, Some(Unusable::NotReadHere), "{row:?}");
        assert_eq!(row.status.error, None);
        assert_eq!(
            row.status.unavailable.as_deref(),
            Some(crate::cursor_usage::WORDS.elsewhere)
        );
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        let report = crate::usage::UsageReport::new(
            vec![crate::model::HomeInfo::of(
                Provider::Cursor,
                &home,
                crate::homes::Presence::There,
            )],
            rows.clone(),
            vec![],
            1000,
        );
        assert!(report.complete());
    }

    #[test]
    fn switched_off_cursor_usage_reads_no_sign_in_and_asks_nothing() {
        const SUBJECT: &str = "synthetic|cursor-switched-off";
        let temp = TempDir::new().unwrap();
        cursor_sign_in(temp.path(), SUBJECT, 4_000_000_000);
        let home = home(temp.path(), ".cursor");
        let mut homes = PerProvider::<Vec<Home>>::default();
        homes[Provider::Cursor] = vec![home];
        // `[cursor] usage = false`: the service gives its homes no slot.
        let mut queries = PerProvider::<LiveQuery>::default();
        queries[Provider::Cursor].enabled = false;
        let mut service = Live::new(LiveUsageService::new(None, homes.clone(), &queries));
        service.sign_ins = SignIns::new(Some(temp.path().into()), None);
        service.set_homes(Provider::Cursor, &homes[Provider::Cursor]);
        assert!(service.poll(1000, true, &[]).is_empty());
        assert!(service.finish(&[]).is_empty());
        assert_eq!(crate::secret::tests::reads_under(temp.path()), 0);
    }

    // Grok: xAI's billing service, asked with the home's saved Grok CLI
    // sign-in through a scripted transport. Every value is invented.

    /// A service for the Grok home in `user`, asking through `xai`.
    fn grok_service(user: &Path, xai: impl Transport + 'static) -> (Live, Home) {
        let home = home(user, ".grok");
        let mut homes = PerProvider::<Vec<Home>>::default();
        homes[Provider::Grok] = vec![home.clone()];
        let mut service = Live::new(LiveUsageService::new(None, homes, &PerProvider::default()));
        service.sources[Provider::Grok] = Some(Ok(Source::Reader(Reader::Grok(Arc::new(
            BillingReader::with_transport(Box::new(xai)),
        )))));
        (service, home)
    }

    /// Save the Grok CLI's sign-in of `home` for the user `user`, with a
    /// token that expires at `expires_at`.
    fn grok_sign_in(home: &Home, user: &str, expires_at: &str) {
        use crate::grok_sign_in::tests::{login_of, saved};
        let path = home.path.join(crate::grok_sign_in::AUTH_FILE);
        fs::write(path, saved(&login_of(user, expires_at))).unwrap();
    }

    fn grok_billing(used: &str) -> Result<Vec<u8>, HttpError> {
        Ok(crate::grok_usage::tests::answer(Some(used), "").into_bytes())
    }

    #[test]
    fn a_grok_home_shows_the_weekly_share_of_its_cli_sign_in() {
        let temp = TempDir::new().unwrap();
        let (xai, asked) = scripted(vec![grok_billing("16.0")], false);
        let (mut service, home) = grok_service(temp.path(), xai);
        grok_sign_in(&home, "synthetic-grok-one", VALID);
        assert!(service.poll(1000, false, &[])[0].status.refreshing);
        let rows = settle(&mut service, 1000, &[]);
        let row = &rows[0];
        assert_eq!(
            (row.provider, row.home_id.clone()),
            (Provider::Grok, home.id(Provider::Grok))
        );
        assert_eq!(scopes(row), [("", WindowKind::Weekly, 16.0)]);
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(row.source, "live Grok billing");
        assert_eq!(row.plan, None);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        let json = serde_json::to_string(&rows).unwrap();
        for hidden in crate::grok_sign_in::tests::HIDDEN
            .iter()
            .chain(&["synthetic-grok-one"])
        {
            assert!(!json.contains(hidden), "{json}");
        }
    }

    /// The service answered 503 once while its billing backend was down
    /// (2026-11-22): the reading before stays, as cached, with the failure.
    #[test]
    fn a_grok_server_error_keeps_the_reading_before_as_cached_and_says_so() {
        let temp = TempDir::new().unwrap();
        let (xai, asked) = scripted(
            vec![
                grok_billing("16.0"),
                Err(HttpError::status(503)),
                grok_billing("20"),
            ],
            false,
        );
        let (mut service, home) = grok_service(temp.path(), xai);
        grok_sign_in(&home, "synthetic-grok-one", VALID);
        service.poll(1000, false, &[]);
        let read = settle(&mut service, 1000, &[]).remove(0);
        assert!(read.status.live);
        service.poll(2000, true, &[]);
        let row = settle(&mut service, 2000, &[]).remove(0);
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        let row = service.stale(2000, &[]).remove(0);
        assert_eq!(
            row.status.error.as_deref(),
            Some(crate::grok_usage::WORDS.status)
        );
        assert!(!row.status.live, "{row:?}");
        assert!(row.source.starts_with("cached"), "{row:?}");
        assert_eq!(row.observed_at_ms, read.observed_at_ms);
        assert_eq!(scopes(&row), [("", WindowKind::Weekly, 16.0)]);
        service.poll(3000, true, &[]);
        let row = settle(&mut service, 3000, &[]).remove(0);
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(scopes(&row), [("", WindowKind::Weekly, 20.0)]);
        assert_eq!(asked.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_grok_account_switch_drops_the_reading_and_an_expired_token_asks_nothing() {
        let temp = TempDir::new().unwrap();
        let (xai, asked) = scripted(vec![grok_billing("16.0")], false);
        let (mut service, home) = grok_service(temp.path(), xai);
        grok_sign_in(&home, "synthetic-grok-one", VALID);
        service.poll(1000, false, &[]);
        assert!(settle(&mut service, 1000, &[])[0].status.live);
        grok_sign_in(&home, "synthetic-grok-two-x", EXPIRED);
        service.sign_ins.forget(Provider::Grok, &home);
        service.poll(2000, true, &[]);
        let row = settle(&mut service, 2000, &[]).remove(0);
        assert_eq!(row.observed_at_ms, None, "{row:?}");
        assert!(row.windows.is_empty() && !row.status.live, "{row:?}");
        assert_eq!(row.status.unusable, Some(Unusable::Expired));
        assert_eq!(
            row.status.unavailable.as_deref(),
            Some(crate::grok_usage::WORDS.expired)
        );
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    /// A token sent just before it expires can reach xAI after: the service
    /// refuses it with a 401. The row says that the sign-in was not
    /// accepted, and once the expiry has passed, that it expired and that
    /// the CLI renews it or asks to sign in again. Neither shows the
    /// earlier reading as live.
    #[test]
    fn a_grok_token_refused_as_it_expires_says_so_and_then_that_it_expired() {
        use std::sync::atomic::AtomicU64;
        const EXPIRY_MS: u64 = 4_000_000_000_000;
        static NOW: AtomicU64 = AtomicU64::new(EXPIRY_MS - 1000);
        fn clock() -> u64 {
            NOW.load(Ordering::Relaxed)
        }
        let temp = TempDir::new().unwrap();
        let (xai, asked) = scripted(
            vec![grok_billing("16.0"), Err(HttpError::status(401))],
            false,
        );
        let (mut service, home) = grok_service(temp.path(), scripted(vec![], false).0);
        service.sources[Provider::Grok] = Some(Ok(Source::Reader(Reader::Grok(Arc::new(
            BillingReader::with_transport(Box::new(xai)).on_clock(clock),
        )))));
        service.wall = clock;
        // The saved expiry, which is earlier than the token's own.
        grok_sign_in(&home, "synthetic-grok-one", "2096-10-02T07:06:40Z");
        service.poll(1000, false, &[]);
        let read = settle(&mut service, 1000, &[]).remove(0);
        assert!(read.status.live, "{read:?}");
        service.poll(2000, true, &[]);
        let row = settle(&mut service, 2000, &[]).remove(0);
        assert_eq!(
            row.status.error.as_deref(),
            Some(crate::grok_usage::WORDS.rejected)
        );
        assert!(!row.status.live && row.status.unusable.is_none(), "{row:?}");
        assert!(row.source.starts_with("cached "), "{row:?}");
        assert_eq!(row.observed_at_ms, read.observed_at_ms);
        NOW.store(EXPIRY_MS, Ordering::Relaxed);
        service.poll(3000, true, &[]);
        let row = settle(&mut service, 3000, &[]).remove(0);
        assert_eq!(row.status.unusable, Some(Unusable::Expired), "{row:?}");
        assert_eq!(row.status.error, None);
        assert!(!row.status.live);
        assert_eq!(row.observed_at_ms, read.observed_at_ms);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        // The note, not a reason of its own, says what renews the sign-in.
        assert_eq!(row.status.unavailable, None);
        let note = row.note.as_deref();
        assert!(note.unwrap().contains("asks to sign in again"), "{row:?}");
        assert_eq!(
            crate::token_usage::expired_clause(note),
            "sign-in expired: start the Grok CLI"
        );
    }

    // Refusals: a service that turns a request away for now. Grok stands for
    // every reader; Claude's own shapes are in its resets tests.

    fn refused(status: u16, retry_after: Option<u64>) -> Result<Vec<u8>, HttpError> {
        Err(HttpError::Status {
            status,
            retry_after: retry_after.map(Duration::from_secs),
        })
    }

    /// Whether `u` at `at_ms` asks the service again, by `asked`.
    fn asks_on_u(service: &mut Live, at_ms: u64, asked: &std::sync::atomic::AtomicUsize) -> bool {
        let before = asked.load(Ordering::SeqCst);
        service.poll(at_ms, true, &[]);
        settle(service, at_ms, &[]);
        asked.load(Ordering::SeqCst) > before
    }

    /// A wall clock that stands still at a time of its own.
    const WALL: u64 = 1_800_000_000_000;

    /// A refusal keeps the reading before with its own time, live while it
    /// is under five minutes old, and then says that the service turned the
    /// request away and until when TTAM waits; `u` does not pass the wait,
    /// which is what the service asked, with up to a fifth more at random.
    #[test]
    fn a_refused_home_keeps_its_reading_and_waits_what_the_service_asked_also_on_u() {
        let shares: [(f64, fn() -> f64); 2] = [(0.0, || 0.0), (JITTER_MAX, || JITTER_MAX)];
        for (jitter, draw) in shares {
            let temp = TempDir::new().unwrap();
            let (xai, asked) = scripted(
                vec![
                    grok_billing("16.0"),
                    refused(429, Some(30)),
                    grok_billing("20"),
                ],
                false,
            );
            let (mut service, home) = grok_service(temp.path(), xai);
            service.jitter = draw;
            service.clock = || WALL;
            grok_sign_in(&home, "synthetic-grok-one", VALID);
            service.poll(1000, false, &[]);
            let read = settle(&mut service, 1000, &[]).remove(0);
            assert!(read.status.live);
            assert!(asks_on_u(&mut service, 2000, &asked));
            let row = service.poll(2000, false, &[]).remove(0);
            assert!(row.status.live && row.status.error.is_none(), "{row:?}");
            let row = service.stale(2000, &[]).remove(0);
            let why = row.status.error.clone().expect("the refusal is said");
            assert_eq!(why, crate::grok_usage::WORDS.rate_limit);
            let until = 2000 + (30_000.0 * (1.0 + jitter)) as u64;
            assert_eq!(row.status.retry_at_ms, Some(WALL + until - 2000));
            assert!(
                !row.status.live && row.source.starts_with("cached"),
                "{row:?}"
            );
            assert_eq!(row.observed_at_ms, read.observed_at_ms);
            assert_eq!(scopes(&row), [("", WindowKind::Weekly, 16.0)]);
            for early in [2001, 2000 + 30_000 - 1, until - 1] {
                assert!(!asks_on_u(&mut service, early, &asked), "{jitter} {early}");
                let row = service.stale(early, &[]).remove(0);
                assert_eq!(row.status.error.as_deref(), Some(why.as_str()));
                assert!(!row.status.refreshing);
            }
            assert!(asks_on_u(&mut service, until + 1, &asked), "{jitter}");
            let row = service.poll(until + 1, false, &[]).remove(0);
            assert!(row.status.live && row.status.error.is_none(), "{row:?}");
            assert_eq!(scopes(&row), [("", WindowKind::Weekly, 20.0)]);
            assert_eq!(asked.load(Ordering::SeqCst), 3);
        }
    }

    /// Without a positive `Retry-After` the wait is five minutes, doubled
    /// with each refusal in a row; a reading ends the row.
    #[test]
    fn a_refusal_without_a_time_waits_five_minutes_then_ten_until_a_reading() {
        const MIN: u64 = 60_000;
        let temp = TempDir::new().unwrap();
        let (xai, asked) = scripted(
            vec![
                grok_billing("16.0"),
                refused(429, None),
                refused(429, None),
                grok_billing("20"),
                refused(429, None),
            ],
            false,
        );
        let (mut service, home) = grok_service(temp.path(), xai);
        service.jitter = || 0.0;
        service.clock = || WALL;
        grok_sign_in(&home, "synthetic-grok-one", VALID);
        service.poll(1000, false, &[]);
        settle(&mut service, 1000, &[]);
        let says = |service: &mut Live, at_ms: u64, wait: u64| {
            let row = service.stale(at_ms, &[]).remove(0);
            assert_eq!(row.status.retry_at_ms, Some(WALL + wait));
        };
        let mut at = 2000;
        assert!(asks_on_u(&mut service, at, &asked));
        says(&mut service, at, 5 * MIN);
        assert!(!asks_on_u(&mut service, at + 5 * MIN - 1, &asked));
        at += 5 * MIN;
        assert!(asks_on_u(&mut service, at, &asked));
        says(&mut service, at, 10 * MIN);
        assert!(!asks_on_u(&mut service, at + 10 * MIN - 1, &asked));
        at += 10 * MIN;
        assert!(asks_on_u(&mut service, at, &asked));
        assert!(service.poll(at, false, &[])[0].status.live);
        // A reading came between: the next refusal is a first one again.
        assert!(asks_on_u(&mut service, at + 1, &asked));
        says(&mut service, at + 1, 5 * MIN);
        assert_eq!(asked.load(Ordering::SeqCst), 5);
    }

    /// Whatever the service asks, the wait ends within the hour: the doubling
    /// stops there, and a `Retry-After` is read as at most an hour, with the
    /// jitter on top.
    #[test]
    fn a_refusals_wait_is_at_most_an_hour() {
        const MIN: u64 = 60_000;
        let temp = TempDir::new().unwrap();
        let mut answers = vec![grok_billing("16.0")];
        answers.extend((0..12).map(|_| refused(429, None)));
        answers.extend([refused(429, Some(7200)), grok_billing("20")]);
        let (xai, asked) = scripted(answers, false);
        let (mut service, home) = grok_service(temp.path(), xai);
        service.jitter = || 0.0;
        service.clock = || WALL;
        grok_sign_in(&home, "synthetic-grok-one", VALID);
        service.poll(1000, false, &[]);
        settle(&mut service, 1000, &[]);
        let mut at = 2000;
        assert!(asks_on_u(&mut service, at, &asked));
        // Each refusal comes once the wait before is over.
        for refusal in 1..=12 {
            let wait = ((5 * MIN) << (refusal - 1).min(8)).min(60 * MIN);
            assert!(!asks_on_u(&mut service, at + wait - 1, &asked), "{refusal}");
            at += wait;
            if refusal == 12 {
                assert_eq!(wait, 60 * MIN);
                let retry = service.stale(at - 1, &[])[0].status.retry_at_ms;
                assert_eq!(retry, Some(WALL + 60 * MIN));
                service.jitter = || JITTER_MAX;
            }
            assert!(asks_on_u(&mut service, at, &asked), "{refusal}");
        }
        let wait = 72 * MIN;
        assert!(!asks_on_u(&mut service, at + wait - 1, &asked));
        assert!(asks_on_u(&mut service, at + wait, &asked));
        assert!(service.poll(at + wait, false, &[])[0].status.live);
        assert_eq!(asked.load(Ordering::SeqCst), 15);
    }

    /// A refusal says what the service did and names one moment from which
    /// TTAM may ask again, the same in every later snapshot while it holds,
    /// though the wall clock moves on; the next request's start ends it.
    #[test]
    fn a_refusal_names_one_moment_to_ask_again_until_the_next_request_starts() {
        fn base() -> u64 {
            WALL
        }
        let temp = TempDir::new().unwrap();
        let (xai, asked) = scripted(
            vec![
                grok_billing("16.0"),
                refused(429, Some(30)),
                grok_billing("20"),
            ],
            false,
        );
        let (mut service, home) = grok_service(temp.path(), xai);
        let (wall, at) = moving!(base);
        service.jitter = || 0.0;
        service.clock = wall;
        service.moves = Some(at);
        grok_sign_in(&home, "synthetic-grok-one", VALID);
        service.poll(1000, false, &[]);
        let read = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(read.status.retry_at_ms, None);
        assert!(asks_on_u(&mut service, 2000, &asked));
        let retry = Some(WALL + 2000 + 30_000);
        for later in [2000, 3000, 31_999] {
            let row = service.stale(later, &[]).remove(0);
            assert_eq!(row.status.retry_at_ms, retry, "{later}");
            assert_eq!(
                row.status.error.as_deref(),
                Some(crate::grok_usage::WORDS.rate_limit)
            );
        }
        // The moment has come: nothing holds the home, asked again or not.
        assert_eq!(service.stale(32_000, &[])[0].status.retry_at_ms, None);
        let row = service.poll(32_000, true, &[]).remove(0);
        assert!(row.status.refreshing, "{row:?}");
        assert_eq!(row.status.retry_at_ms, None);
        let row = settle(&mut service, 32_000, &[]).remove(0);
        assert_eq!(row.status.retry_at_ms, None);
        assert_eq!(asked.load(Ordering::SeqCst), 3);
    }

    /// A service for the Grok homes `homes`, asking through `xai`.
    fn grok_homes_service(homes: &[Home], xai: impl Transport + 'static) -> Live {
        let mut per = PerProvider::<Vec<Home>>::default();
        per[Provider::Grok] = homes.to_vec();
        let mut service = Live::new(LiveUsageService::new(None, per, &PerProvider::default()));
        service.sources[Provider::Grok] = Some(Ok(Source::Reader(Reader::Grok(Arc::new(
            BillingReader::with_transport(Box::new(xai)),
        )))));
        service.jitter = || 0.0;
        service
    }

    #[test]
    fn the_jitter_on_a_wait_is_up_to_a_fifth_at_random() {
        let draws: Vec<f64> = (0..1000).map(|_| jitter()).collect();
        assert!(draws.iter().all(|share| (0.0..=JITTER_MAX).contains(share)));
        assert!(draws.iter().any(|share| *share != draws[0]));
    }

    /// A 503 is a refusal when it says when to ask again, and otherwise a
    /// failure, which `u` retries at once.
    #[test]
    fn a_503_refuses_with_a_time_and_fails_without_one() {
        let temp = TempDir::new().unwrap();
        let (xai, asked) = scripted(
            vec![
                grok_billing("16.0"),
                refused(503, Some(30)),
                refused(503, None),
                grok_billing("20"),
            ],
            false,
        );
        let (mut service, home) = grok_service(temp.path(), xai);
        service.jitter = || 0.0;
        grok_sign_in(&home, "synthetic-grok-one", VALID);
        service.poll(1000, false, &[]);
        settle(&mut service, 1000, &[]);
        assert!(asks_on_u(&mut service, 2000, &asked));
        let row = service.stale(2000, &[]).remove(0);
        assert!(
            row.status
                .error
                .unwrap_or_default()
                .starts_with(crate::grok_usage::WORDS.service_unavailable)
        );
        assert!(!asks_on_u(&mut service, 2000 + 30_000 - 1, &asked));
        assert!(asks_on_u(&mut service, 2000 + 30_000, &asked));
        let row = service.stale(2000 + 30_000, &[]).remove(0);
        assert_eq!(
            row.status.error.as_deref(),
            Some(crate::grok_usage::WORDS.status)
        );
        assert!(asks_on_u(&mut service, 2000 + 30_001, &asked));
        assert!(service.poll(2000 + 30_001, false, &[])[0].status.live);
        assert_eq!(asked.load(Ordering::SeqCst), 4);
    }

    /// A one-shot pass asks nothing while a wait holds, and says why.
    #[test]
    fn a_one_shot_pass_does_not_pass_a_wait() {
        let temp = TempDir::new().unwrap();
        let (xai, asked) = scripted(
            vec![
                grok_billing("16.0"),
                refused(429, Some(1800)),
                grok_billing("20"),
            ],
            false,
        );
        let (mut service, home) = grok_service(temp.path(), xai);
        service.jitter = || 0.0;
        service.clock = || WALL;
        grok_sign_in(&home, "synthetic-grok-one", VALID);
        service.poll(1000, false, &[]);
        settle(&mut service, 1000, &[]);
        assert!(asks_on_u(&mut service, 2000, &asked));
        // Long after the minute between two requests, within the half hour
        // the service asked for, once the reading before is not live.
        service.late = FRESH_MS;
        let row = service.finish_at(2000 + 10 * 60_000).remove(0);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        assert_eq!(
            row.status.error.as_deref(),
            Some(crate::grok_usage::WORDS.rate_limit)
        );
        assert_eq!(row.status.retry_at_ms, Some(WALL + 30 * 60_000));
        assert!(!row.status.live && !row.status.refreshing);
    }

    /// Each home waits for its own refusal: two homes of one account are
    /// each turned away once before both wait, and a home of the account
    /// that was answered is asked as usual meanwhile.
    #[test]
    fn two_homes_of_one_account_are_each_turned_away_once_and_wait_by_themselves() {
        const MIN: u64 = 60_000;
        let temp = TempDir::new().unwrap();
        let homes = [".grok", ".grok-second"].map(|label| home(temp.path(), label));
        for home in &homes {
            grok_sign_in(home, "synthetic-grok-one", VALID);
        }
        let (xai, asked) = scripted(
            vec![
                grok_billing("10"),
                grok_billing("10"),
                refused(429, None),
                grok_billing("11"),
                refused(429, None),
                grok_billing("20"),
                grok_billing("20"),
            ],
            false,
        );
        let mut service = grok_homes_service(&homes, xai);
        service.poll(1000, false, &[]);
        settle(&mut service, 1000, &[]);
        // Which homes wait, as their rows say once their readings are five
        // minutes old: until then each is live and says nothing.
        let waits = |service: &mut Live, at_ms: u64| -> Vec<bool> {
            let rows = settle(service, at_ms, &[]);
            assert!(
                rows.iter()
                    .all(|row| row.status.live && row.status.error.is_none()),
                "{rows:?}"
            );
            service
                .stale(at_ms, &[])
                .iter()
                .map(|row| {
                    assert!(!row.status.live, "{row:?}");
                    let why = row.status.error.as_deref().unwrap_or_default();
                    why.starts_with(crate::grok_usage::WORDS.rate_limit)
                })
                .collect()
        };
        // Both are asked; one is turned away, the other is read.
        service.poll(2000, true, &[]);
        let first = waits(&mut service, 2000);
        assert_eq!(asked.load(Ordering::SeqCst), 4);
        assert_eq!(first.iter().filter(|waits| **waits).count(), 1, "{first:?}");
        // The other is asked again on `u`, and turned away in its turn.
        service.poll(2001, true, &[]);
        assert_eq!(waits(&mut service, 2001), [true, true]);
        assert_eq!(asked.load(Ordering::SeqCst), 5);
        assert!(!asks_on_u(&mut service, 2002, &asked));
        // Each wait ends five minutes after its own refusal, and the home is
        // due then.
        service.poll(2000 + 5 * MIN, false, &[]);
        let now_waits = waits(&mut service, 2000 + 5 * MIN);
        assert_eq!(asked.load(Ordering::SeqCst), 6);
        let flipped: Vec<bool> = first.iter().map(|waits| !waits).collect();
        assert_eq!(now_waits, flipped);
        service.poll(2001 + 5 * MIN, false, &[]);
        let rows = settle(&mut service, 2001 + 5 * MIN, &[]);
        assert_eq!(asked.load(Ordering::SeqCst), 7);
        assert!(rows.iter().all(|row| row.status.live), "{rows:?}");
    }

    /// A refusal makes its home's sign-in be read again: one replaced with
    /// its stamp kept that names another account is asked for at once.
    #[test]
    fn a_home_that_signed_in_to_another_account_during_a_refused_request_is_asked_at_once() {
        use crate::grok_sign_in::tests::{login_of, saved};
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), ".grok");
        grok_sign_in(&home, "synthetic-grok-aaaa", VALID);
        let (google, asked) = scripted(vec![refused(429, None), grok_billing("90")], false);
        // B's sign-in, as long as A's, saved over it as the refusal comes.
        let transport = ReplacedOnSend {
            path: home.path.join(crate::grok_sign_in::AUTH_FILE),
            then: Some(saved(&login_of("synthetic-grok-bbbb", VALID))).into(),
            moved: false,
            hidden: true,
            google,
        };
        let mut service = grok_homes_service(std::slice::from_ref(&home), transport);
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert!(row.status.live, "B is asked for its own: {row:?}");
        assert_eq!(scopes(&row), [("", WindowKind::Weekly, 90.0)]);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    /// A home removed and listed again has a slot of its own, without the
    /// wait of the slot it had.
    #[test]
    fn a_home_removed_and_added_again_starts_without_a_wait() {
        let temp = TempDir::new().unwrap();
        let (xai, asked) = scripted(
            vec![grok_billing("16.0"), refused(429, None), grok_billing("20")],
            false,
        );
        let (mut service, home) = grok_service(temp.path(), xai);
        grok_sign_in(&home, "synthetic-grok-one", VALID);
        service.poll(1000, false, &[]);
        settle(&mut service, 1000, &[]);
        assert!(asks_on_u(&mut service, 2000, &asked));
        assert!(!asks_on_u(&mut service, 2001, &asked));
        service.set_homes(Provider::Grok, &[]);
        service.set_homes(Provider::Grok, std::slice::from_ref(&home));
        service.poll(2002, false, &[]);
        let row = settle(&mut service, 2002, &[]).remove(0);
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
    }

    /// A home listed under another label, as a configured path that turns
    /// out to be a link to a found home is, keeps its slot: its reading and
    /// its refusal's wait, on a due poll and on `u`, with the new label.
    #[test]
    fn a_home_listed_under_another_label_keeps_its_reading_and_its_wait() {
        const MIN: u64 = 60_000;
        let temp = TempDir::new().unwrap();
        let (xai, asked) = scripted(
            vec![grok_billing("16.0"), refused(429, None), grok_billing("20")],
            false,
        );
        let (mut service, home) = grok_service(temp.path(), xai);
        service.jitter = || 0.0;
        grok_sign_in(&home, "synthetic-grok-one", VALID);
        service.poll(1000, false, &[]);
        let read = settle(&mut service, 1000, &[]).remove(0);
        assert!(asks_on_u(&mut service, 2000, &asked));
        let relabelled = Home {
            label: "work".into(),
            ..home.clone()
        };
        service.set_homes(Provider::Grok, std::slice::from_ref(&relabelled));
        for at_ms in [2000 + 2 * MIN, 2000 + 5 * MIN - 1] {
            assert!(!asks_on_u(&mut service, at_ms, &asked), "{at_ms}");
            let row = service.stale(at_ms, &[]).remove(0);
            assert_eq!(row.profile, "work");
            let why = row.status.error.as_deref().unwrap_or_default();
            assert!(
                why.starts_with(crate::grok_usage::WORDS.rate_limit),
                "{row:?}"
            );
            assert_eq!(row.observed_at_ms, read.observed_at_ms);
            assert_eq!(scopes(&row), [("", WindowKind::Weekly, 16.0)]);
        }
        service.poll(2000 + 5 * MIN, false, &[]);
        let row = settle(&mut service, 2000 + 5 * MIN, &[]).remove(0);
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        assert!(row.status.live && row.profile == "work", "{row:?}");
    }

    /// A home is one home under every spelling of its path that gives its
    /// ID: listed again under another, it keeps its sign-in, its reading and
    /// its refusal's wait.
    #[test]
    fn a_home_listed_under_another_spelling_of_its_path_keeps_its_sign_in_reading_and_wait() {
        const MIN: u64 = 60_000;
        let temp = TempDir::new().unwrap();
        let (xai, asked) = scripted(
            vec![grok_billing("16.0"), refused(429, None), grok_billing("20")],
            false,
        );
        let (mut service, home) = grok_service(temp.path(), xai);
        service.jitter = || 0.0;
        grok_sign_in(&home, "synthetic-grok-one", VALID);
        service.poll(1000, false, &[]);
        let read = settle(&mut service, 1000, &[]).remove(0);
        assert!(asks_on_u(&mut service, 2000, &asked));
        // Windows paths do not tell case apart; elsewhere a trailing
        // separator is the spelling the ID drops.
        let path = home.path.display().to_string();
        let respelled = Home {
            path: PathBuf::from(if cfg!(windows) {
                path.to_uppercase()
            } else {
                format!("{path}/")
            }),
            ..home.clone()
        };
        assert_eq!(respelled.id(Provider::Grok), home.id(Provider::Grok));
        service.set_homes(Provider::Grok, std::slice::from_ref(&respelled));
        assert!(!asks_on_u(&mut service, 2000 + 5 * MIN - 1, &asked));
        let row = service.stale(2000 + 5 * MIN - 1, &[]).remove(0);
        assert_eq!(row.sign_in, read.sign_in);
        let why = row.status.error.as_deref().unwrap_or_default();
        assert!(
            why.starts_with(crate::grok_usage::WORDS.rate_limit),
            "{row:?}"
        );
        assert_eq!(row.observed_at_ms, read.observed_at_ms);
        assert_eq!(scopes(&row), [("", WindowKind::Weekly, 16.0)]);
        service.poll(2000 + 5 * MIN, false, &[]);
        let row = settle(&mut service, 2000 + 5 * MIN, &[]).remove(0);
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        assert!(row.status.live, "{row:?}");
    }

    #[test]
    fn switched_off_grok_usage_reads_no_sign_in_and_asks_nothing() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), ".grok");
        grok_sign_in(&home, "synthetic-grok-switched-off", VALID);
        let mut homes = PerProvider::<Vec<Home>>::default();
        homes[Provider::Grok] = vec![home];
        // `[grok] usage = false`: the service gives its homes no slot.
        let mut queries = PerProvider::<LiveQuery>::default();
        queries[Provider::Grok].enabled = false;
        let mut service = Live::new(LiveUsageService::new(None, homes.clone(), &queries));
        service.set_homes(Provider::Grok, &homes[Provider::Grok]);
        assert!(service.poll(1000, true, &[]).is_empty());
        assert!(service.finish(&[]).is_empty());
        assert_eq!(crate::secret::tests::reads_under(temp.path()), 0);
    }

    // Claude: its usage service asked with the home's saved sign-in (web
    // mode), or Claude Code asked (child mode), never both in one attempt.

    /// The time the scripted Claude home is read at.
    fn claude_clock() -> u64 {
        crate::claude_usage::tests::ENDS_MS - 3 * 24 * 3_600_000
    }

    /// Claude Code's answer to a usage query, read at [`claude_clock`].
    fn claude_usage_lines(_: Provider, _: &Home) -> Vec<String> {
        vec![
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{"account":{"subscriptionType":"Claude Max"}}}}"#.into(),
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"usage","response":{"rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":6}}}}}"#.into(),
        ]
    }

    /// A Claude home of the user `user`, signed in to `account` in the
    /// sign-in and the account file both.
    fn claude_home(user: &Path, account: &str) -> Home {
        use crate::claude_sign_in::tests::{ORGANIZATION, account_file, credentials};
        let home = home(user, ".claude-work");
        fs::write(
            home.path.join(".claude.json"),
            account_file(account, ORGANIZATION, false),
        )
        .unwrap();
        fs::write(
            home.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
            credentials(Some(account), 4_000_000_000_000),
        )
        .unwrap();
        home
    }

    /// A service for the Claude home `home` of `user`, whose usage service
    /// is `anthropic`.
    fn claude_service(user: &Path, home: &Home, anthropic: impl Transport + 'static) -> Live {
        claude_service_with(user, home, anthropic, Arc::new(claude_usage_lines))
    }

    fn claude_service_with(
        user: &Path,
        home: &Home,
        anthropic: impl Transport + 'static,
        lines: Lines,
    ) -> Live {
        claude_service_on(user, home, anthropic, lines, claude_clock)
    }

    /// [`claude_service_with`], on the wall clock `clock`.
    fn claude_service_on(
        user: &Path,
        home: &Home,
        anthropic: impl Transport + 'static,
        lines: Lines,
        clock: fn() -> u64,
    ) -> Live {
        let homes = PerProvider::claude_codex(vec![home.clone()], Vec::new());
        claude_service_queried(
            user,
            homes,
            &PerProvider::default(),
            anthropic,
            lines,
            clock,
        )
    }

    /// [`claude_service_on`] for `homes`, asked as `queries` say.
    fn claude_service_queried(
        user: &Path,
        homes: PerProvider<Vec<Home>>,
        queries: &PerProvider<LiveQuery>,
        anthropic: impl Transport + 'static,
        lines: Lines,
        clock: fn() -> u64,
    ) -> Live {
        let anthropic: Box<dyn Transport> = Box::new(anthropic);
        let anthropic = std::sync::Mutex::new(Some(anthropic));
        let mut service = LiveUsageService::scripted(
            Some(user.into()),
            homes,
            queries,
            lines,
            clock,
            |provider| match provider {
                Provider::Claude => anthropic.lock().unwrap().take().expect("asked once"),
                _ => Box::new(crate::token_usage::tests::Offline),
            },
        );
        service.jitter = || 0.0;
        service.clock = clock;
        Live {
            service,
            sign_ins: SignIns::new(Some(user.into()), None),
            admission: Admission::Queued,
            wall: clock,
            late: 0,
            moves: None,
            working: None,
        }
    }

    /// Claude Code as the tests start it: how often it was, and the
    /// credentials it saves when it runs, as a renewal does.
    #[derive(Clone, Default)]
    struct ClaudeCode {
        started: Arc<std::sync::atomic::AtomicUsize>,
        saves: Arc<std::sync::Mutex<Option<String>>>,
        /// It gives no answer.
        fails: Arc<AtomicBool>,
    }

    impl ClaudeCode {
        fn started(&self) -> usize {
            self.started.load(Ordering::SeqCst)
        }

        fn renews_to(&self, credentials: Option<String>) {
            *self.saves.lock().unwrap() = credentials;
        }

        fn fails(&self, fails: bool) {
            self.fails.store(fails, Ordering::SeqCst);
        }
    }

    /// A service for the Claude home `home` of `user`, with the usage
    /// service and the Claude Code it asks.
    fn claude_web(user: &Path, home: &Home) -> (Live, Service, ClaudeCode) {
        claude_web_on(user, home, claude_clock)
    }

    /// [`claude_web`], on the wall clock `clock`.
    fn claude_web_on(user: &Path, home: &Home, clock: fn() -> u64) -> (Live, Service, ClaudeCode) {
        let homes = PerProvider::claude_codex(vec![home.clone()], Vec::new());
        claude_web_queried(user, homes, &PerProvider::default(), clock)
    }

    /// [`claude_web_on`] for `homes`, asked as `queries` say.
    fn claude_web_queried(
        user: &Path,
        homes: PerProvider<Vec<Home>>,
        queries: &PerProvider<LiveQuery>,
        clock: fn() -> u64,
    ) -> (Live, Service, ClaudeCode) {
        let anthropic = Service::default();
        let code = ClaudeCode::default();
        let lines: Lines = {
            let code = code.clone();
            Arc::new(move |provider, home: &Home| {
                code.started.fetch_add(1, Ordering::SeqCst);
                if let Some(credentials) = code.saves.lock().unwrap().clone() {
                    fs::write(
                        home.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
                        credentials,
                    )
                    .unwrap();
                }
                if code.fails.load(Ordering::SeqCst) {
                    return vec!["not an answer".into()];
                }
                claude_usage_lines(provider, home)
            })
        };
        let service = claude_service_queried(user, homes, queries, anthropic.clone(), lines, clock);
        (service, anthropic, code)
    }

    fn claude_resets(grants: &[String]) -> Result<Vec<u8>, HttpError> {
        use crate::claude_usage::tests::{answer, program};
        Ok(answer(&program(grants)).into_bytes())
    }

    /// Every running query delivered, then a poll that starts none.
    fn settled(service: &mut Live, at_ms: u64) -> AccountUsage {
        service.service.settle();
        service.poll(at_ms, false, &[]).remove(0)
    }

    /// Polls at `at_ms` that start what is due until no query runs, as a
    /// view polling every moment would, with the row then.
    fn run(service: &mut Live, at_ms: u64, force: bool) -> AccountUsage {
        service.poll(at_ms, force, &[]);
        for _ in 0..8 {
            service.service.settle();
            let row = service.poll(at_ms, false, &[]).remove(0);
            if service.tasks().next().is_none() {
                return row;
            }
        }
        panic!("the queries did not end");
    }

    fn usage_asks(anthropic: &Service) -> usize {
        anthropic.count("usage")
    }

    /// Valid invented credentials of `account` with another token.
    fn renewed(account: Option<&str>) -> String {
        use crate::claude_sign_in::tests::{TOKEN, credentials};
        credentials(account, 4_100_000_000_000).replace(TOKEN, RENEWED)
    }

    const RENEWED: &str = "sk-ant-oat01-synthetic-access-0002";

    // Claude Code's own saved usage answer, which other programs keep fresh,
    // and TTAM's own attempts, which go every few minutes.

    /// The five-hour share of the answer [`save_answer`] saves, which no
    /// answer of the service gives.
    pub(crate) const SAVED_SHARE: f64 = 33.0;

    /// Claude Code's account file of `home`, of [`ACCOUNT`] in
    /// `organization`, with the usage answer it saved for the account
    /// `cached` at `fetched_at_ms`, without the resets, as Claude Code saves
    /// it. `pad` gives each rewrite a length of its own, so that the passive
    /// reader sees it whatever the file system's clock step.
    ///
    /// [`ACCOUNT`]: crate::claude_sign_in::tests::ACCOUNT
    fn save_answer(home: &Home, organization: &str, cached: &str, fetched_at_ms: u64, pad: usize) {
        use crate::claude_sign_in::tests::{ACCOUNT, account_file};
        let file = account_file(ACCOUNT, organization, false);
        let path = home.path.join(".claude.json");
        save_answer_in(&path, &file, cached, fetched_at_ms, pad);
    }

    /// `file`, an account file, with the saved answer [`save_answer`] gives,
    /// written to `path`.
    pub(crate) fn save_answer_in(
        path: &Path,
        file: &str,
        cached: &str,
        fetched_at_ms: u64,
        pad: usize,
    ) {
        use crate::claude_usage::tests::answer;
        let answer = answer("null").replace(
            r#""utilization":12.0"#,
            &format!(r#""utilization":{SAVED_SHARE}"#),
        );
        fs::write(
            path,
            format!(
                r#"{},"cachedUsageUtilization":{{"accountUuid":"{cached}","fetchedAtMs":{fetched_at_ms},"utilization":{answer}}},"padding":"{}"}}"#,
                file.strip_suffix('}').unwrap(),
                "x".repeat(pad)
            ),
        )
        .unwrap();
    }

    /// What a view shows of `home` at `at_ms`, with the passive reading
    /// `collector` gives then: a poll that starts what is due, or every
    /// query with `force`, then polls until no query runs.
    fn watch(
        service: &mut Live,
        collector: &mut crate::account_usage::AccountUsageCollector,
        home: &Home,
        at_ms: u64,
        force: bool,
    ) -> AccountUsage {
        let starts = if force { Starts::All } else { Starts::Due };
        watch_starting(service, collector, home, at_ms, starts)
    }

    /// [`watch`], whose first poll starts what `starts` permits.
    fn watch_starting(
        service: &mut Live,
        collector: &mut crate::account_usage::AccountUsageCollector,
        home: &Home,
        at_ms: u64,
        mut starts: Starts,
    ) -> AccountUsage {
        for _ in 0..8 {
            let row = look(service, collector, home, at_ms, starts);
            starts = Starts::Due;
            if service.tasks().next().is_none() {
                return row;
            }
            service.settle();
        }
        panic!("the queries did not end");
    }

    /// One poll of [`watch`] at `at_ms`, which starts what `starts` permits.
    fn look(
        service: &mut Live,
        collector: &mut crate::account_usage::AccountUsageCollector,
        home: &Home,
        at_ms: u64,
        starts: Starts,
    ) -> AccountUsage {
        let homes = PerProvider::claude_codex(vec![home.clone()], Vec::new());
        let wall = (service.clock)();
        let moment = crate::model::Moment {
            at_ms: wall,
            at: at(at_ms),
        };
        let working = service.working();
        let Live {
            service,
            sign_ins,
            admission,
            ..
        } = &mut *service;
        let passive = collector
            .collect(sign_ins, &homes, &mut Looks::default(), moment)
            .0;
        service
            .poll(
                sign_ins,
                &mut Looks::default(),
                at(at_ms),
                starts,
                *admission,
                &passive,
                &working,
            )
            .remove(0)
            .resolve(wall)
    }

    /// The share of the five-hour window `row` shows.
    fn session(row: &AccountUsage) -> Option<f64> {
        row.own(WindowKind::Session).map(|w| w.used_percent)
    }

    /// Without a fresh saved answer TTAM's own attempts go five minutes
    /// apart, also while a session works in the home. Its reading is live until it is five minutes old, then a
    /// cached reading with its age.
    #[test]
    fn claude_attempts_go_five_minutes_apart_and_a_reading_is_live_while_fresh() {
        use crate::claude_sign_in::tests::ACCOUNT;
        use crate::claude_usage::SOURCE;
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web_on(temp.path(), &home, wall);
        let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
        for at_ms in (0..FRESH_MS).step_by(30_000) {
            WALL.store(claude_clock() + at_ms, Ordering::SeqCst);
            let row = watch(&mut service, &mut collector, &home, at_ms, false);
            assert!(row.status.live && row.status.error.is_none(), "{row:?}");
            assert_eq!(
                (row.source.as_str(), row.observed_at_ms),
                (SOURCE, Some(claude_clock()))
            );
        }
        assert_eq!(usage_asks(&anthropic), 1);
        WALL.store(claude_clock() + FRESH_MS - 1, Ordering::SeqCst);
        watch(&mut service, &mut collector, &home, FRESH_MS - 1, false);
        assert_eq!(usage_asks(&anthropic), 1);
        WALL.store(claude_clock() + FRESH_MS, Ordering::SeqCst);
        let row = watch(&mut service, &mut collector, &home, FRESH_MS, false);
        assert_eq!(usage_asks(&anthropic), 2);
        let read = wall();
        assert!(
            row.status.live && row.observed_at_ms == Some(read),
            "{row:?}"
        );
        // Nothing asked, as while PLAN is not seen: stale at ten minutes.
        WALL.store(claude_clock() + 2 * FRESH_MS - 1, Ordering::SeqCst);
        let row = watch_starting(
            &mut service,
            &mut collector,
            &home,
            2 * FRESH_MS - 1,
            Starts::Nothing,
        );
        assert!(row.status.live, "{row:?}");
        WALL.store(claude_clock() + 2 * FRESH_MS, Ordering::SeqCst);
        let row = watch_starting(
            &mut service,
            &mut collector,
            &home,
            2 * FRESH_MS,
            Starts::Nothing,
        );
        assert!(!row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(row.observed_at_ms, Some(read));
        assert_eq!(row.source, "cached Claude usage service");
        assert_eq!((usage_asks(&anthropic), code.started()), (2, 0));
    }

    /// Half an hour in which another program saves Claude Code's usage
    /// answer every two minutes, in web mode: the row is live throughout,
    /// from the newest reading, with its source and its own time. TTAM's own
    /// attempts go ten minutes apart, the first at once, and read the resets,
    /// which keep their time between.
    #[test]
    fn a_claude_answer_saved_every_two_minutes_keeps_the_row_live_and_asks_every_ten() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION};
        use crate::claude_usage::SOURCE;
        use crate::claude_usage::tests::ENDS_MS;
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web_on(temp.path(), &home, wall);
        let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
        let (mut saved, mut own) = (0, None);
        for at_ms in (0..=1_800_000).step_by(10_000) {
            WALL.store(claude_clock() + at_ms, Ordering::SeqCst);
            if at_ms % 120_000 == 0 {
                saved = wall() - 1000;
                save_answer(
                    &home,
                    ORGANIZATION,
                    ACCOUNT,
                    saved,
                    (at_ms / 10_000) as usize,
                );
            }
            let row = watch(&mut service, &mut collector, &home, at_ms, false);
            if at_ms % 600_000 == 0 {
                own = Some(wall());
            }
            assert_eq!(
                usage_asks(&anthropic) as u64,
                at_ms / 600_000 + 1,
                "{at_ms}"
            );
            assert!(row.status.live && row.status.error.is_none(), "{row:?}");
            let shown = match own {
                Some(own) if own >= saved => (SOURCE, own, 12.0),
                _ => (SAVED_SOURCE, saved, SAVED_SHARE),
            };
            assert_eq!(
                (row.source.as_str(), row.observed_at_ms, session(&row)),
                (shown.0, Some(shown.1), Some(shown.2))
            );
            let resets = row.reset_credits.map(|resets| {
                assert_eq!((resets.error, resets.unavailable), (None, None));
                let reading = resets.reading.expect("read");
                (
                    reading.available,
                    reading.next_expires_at_ms,
                    reading.observed_at_ms,
                )
            });
            assert_eq!(resets, own.map(|own| (2, Some(ENDS_MS), own)));
        }
        assert_eq!(code.started(), 0);
    }

    /// What an attempt read is as old as the attempt: Claude Code that
    /// answers at once, taken by the next pass ten minutes later, as an
    /// idle `ttam query` does, shows its reading as cached and is asked
    /// again in that pass, not five minutes after it.
    #[test]
    fn a_claude_answer_taken_late_is_as_old_as_its_attempt() {
        use crate::claude_sign_in::tests::ACCOUNT;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (wall, at) = moving!(claude_clock);
        let (mut service, _, code) = claude_web_on(temp.path(), &home, wall);
        service.moves = Some(at);
        service.admission = Admission::AtOnce;
        // `[claude] requests = false`: Claude Code answers.
        service.service.claude = None;
        service.service.slots[0].routed = false;
        service.poll(1000, false, &[]);
        service.service.settle();
        assert_eq!(code.started(), 1);
        let row = service.poll(1000 + 2 * FRESH_MS, false, &[]).remove(0);
        assert_eq!(row.observed_at_ms, Some(claude_clock() + 1000));
        assert!(!row.status.live && row.status.refreshing, "{row:?}");
        service.service.settle();
        assert_eq!(code.started(), 2);
    }

    /// Claude Code that takes three seconds to end is asked again no later
    /// than its reading turns cached: a poll a second after that starts
    /// the next query.
    #[test]
    fn claude_code_slow_to_end_is_asked_again_once_its_reading_is_cached() {
        use crate::claude_sign_in::tests::ACCOUNT;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (wall, at) = moving!(claude_clock);
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let lines: Lines = {
            let starts = starts.clone();
            Arc::new(move |provider, home: &Home| {
                // Only the first, so that the test does not wait for the next.
                if starts.fetch_add(1, Ordering::SeqCst) == 0 {
                    thread::sleep(Duration::from_secs(3));
                }
                claude_usage_lines(provider, home)
            })
        };
        let mut service = claude_service_on(temp.path(), &home, Service::default(), lines, wall);
        service.moves = Some(at);
        service.admission = Admission::AtOnce;
        // `[claude] requests = false`: Claude Code answers.
        service.service.claude = None;
        service.service.slots[0].routed = false;
        service.poll(1000, false, &[]);
        service.service.settle();
        assert!(service.poll(4000, false, &[]).remove(0).status.live);
        let row = service.poll(1000 + FRESH_MS + 1000, false, &[]).remove(0);
        assert_eq!(row.observed_at_ms, Some(claude_clock() + 1000));
        assert!(!row.status.live && row.status.refreshing, "{row:?}");
        service.service.settle();
        assert_eq!(starts.load(Ordering::SeqCst), 2);
    }

    /// A refusal taken late waits the service's whole `Retry-After` from
    /// the pass that took it, also on `u`.
    #[test]
    fn a_refusal_taken_late_waits_its_retry_after_from_when_it_is_taken() {
        use crate::claude_sign_in::tests::ACCOUNT;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, _) = claude_web(temp.path(), &home);
        *anthropic.0.retry_after.lock().unwrap() = Some("10");
        let refused = br#"{"error":{"type":"rate_limit_error","message":"synthetic"}}"#;
        anthropic.then_usage(std::iter::repeat_with(|| Ok(refused.to_vec())).take(3));
        service.admission = Admission::AtOnce;
        service.poll(1000, false, &[]);
        service.service.settle();
        let row = service.poll(6000, false, &[]).remove(0);
        assert!(row.status.error.is_some(), "{row:?}");
        assert_eq!(usage_asks(&anthropic), 1);
        run(&mut service, 6000 + 10_000 - 1, true);
        assert_eq!(usage_asks(&anthropic), 1);
        run(&mut service, 6000 + 10_000, true);
        assert_eq!(usage_asks(&anthropic), 2);
    }

    /// With the resets switched off, and in child mode, where the resets
    /// slot keeps its own ten minutes, a saved answer that stays fresh
    /// starts no Claude Code and asks no usage.
    #[test]
    fn a_fresh_saved_claude_answer_starts_nothing_without_resets_or_in_child_mode() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION};
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        for off in [true, false] {
            let temp = TempDir::new().unwrap();
            let home = claude_home(temp.path(), ACCOUNT);
            let (mut service, anthropic, code) = claude_web_on(temp.path(), &home, wall);
            let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
            if off {
                // `[claude] requests = false`: Claude Code answers, and
                // no sign-in is read.
                service.service.claude = None;
                service.service.slots[0].routed = false;
            } else {
                // Three attempts that could not reach the service: child
                // mode.
                anthropic
                    .then_profile(std::iter::repeat_with(|| Err(HttpError::Unreachable)).take(3));
            }
            for at_ms in [1000, 2000, 3000] {
                WALL.store(claude_clock() + at_ms, Ordering::SeqCst);
                watch(&mut service, &mut collector, &home, at_ms, true);
            }
            assert_eq!(code.started(), if off { 3 } else { 1 });
            let (started, asked) = (code.started(), usage_asks(&anthropic));
            let mut saved = 0;
            for at_ms in (20_000..=1_220_000).step_by(10_000) {
                WALL.store(claude_clock() + at_ms, Ordering::SeqCst);
                if at_ms % 120_000 == 20_000 {
                    saved = wall() - 1000;
                    save_answer(
                        &home,
                        ORGANIZATION,
                        ACCOUNT,
                        saved,
                        (at_ms / 10_000) as usize,
                    );
                }
                let row = watch(&mut service, &mut collector, &home, at_ms, false);
                assert!(row.status.live && row.status.error.is_none(), "{row:?}");
                assert_eq!(
                    (row.source.as_str(), row.observed_at_ms),
                    (SAVED_SOURCE, Some(saved))
                );
            }
            assert_eq!((code.started(), usage_asks(&anthropic)), (started, asked));
            // The resets of a home in child mode are asked every ten minutes.
            assert_eq!(anthropic.count("resets"), if off { 0 } else { 2 });
        }
    }

    #[test]
    fn claude_code_cannot_restore_an_old_paid_plan_from_its_own_cache() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION};
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "custom");
        let mut service = service(vec![home.clone()], "claude-success");
        let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
        let file = format!(
            r#"{{"oauthAccount":{{"accountUuid":"{ACCOUNT}","organizationUuid":"{ORGANIZATION}","organizationType":"claude_pro","billingType":"none","profileFetchedAt":2000}}}}"#
        );
        let path = home.path.join(".claude.json");
        save_answer_in(&path, &file, ACCOUNT, 1000, 0);
        let row = watch(&mut service, &mut collector, &home, 0, true);
        assert!(row.plan.is_none() && row.windows.is_empty());
        assert_eq!(row.status.error.as_deref(), Some(CACHED_BEFORE));
        save_answer_in(&path, &file, ACCOUNT, 3000, 10);
        let row = watch(&mut service, &mut collector, &home, 30_000, true);
        assert!(row.plan.is_none() && row.status.live, "{row:?}");
        assert_eq!(row.own(WindowKind::Weekly).unwrap().used_percent, 37.0);
    }

    #[test]
    fn a_claude_profile_without_billing_supersedes_older_paid_usage_even_after_a_refusal() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION};
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, _) = claude_web_on(temp.path(), &home, wall);
        let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
        anthropic.then_usage([
            Ok(crate::claude_usage::tests::usage_body()),
            refused(429, Some(3600)),
        ]);
        WALL.store(claude_clock(), Ordering::SeqCst);
        let first = watch(&mut service, &mut collector, &home, 0, false);
        assert!(first.status.live && first.reset_credits.unwrap().reading.is_some());

        let profile = claude_clock() + FRESH_MS;
        let file = format!(
            r#"{{"oauthAccount":{{"accountUuid":"{ACCOUNT}","organizationUuid":"{ORGANIZATION}","organizationType":"claude_max","organizationRateLimitTier":"default_claude_max_20x","billingType":"none","profileFetchedAt":{profile}}}}}"#
        );
        let path = home.path.join(".claude.json");
        save_answer_in(&path, &file, ACCOUNT, claude_clock() - 1, 0);
        WALL.store(profile, Ordering::SeqCst);
        let row = watch(&mut service, &mut collector, &home, FRESH_MS, false);
        assert!(row.status.retry_at_ms.is_some());
        assert_eq!(row.plan, None);
        assert_eq!(row.observed_at_ms, None);
        assert!(row.windows.is_empty() && row.status.extra_usage.is_none());
        assert!(row.reset_credits.and_then(|r| r.reading).is_none());

        // A later reading is still useful, even during the retry wait.
        WALL.store(profile + 30_000, Ordering::SeqCst);
        save_answer_in(&path, &file, ACCOUNT, wall(), 10);
        let later = watch(
            &mut service,
            &mut collector,
            &home,
            FRESH_MS + 30_000,
            false,
        );
        assert_eq!(session(&later), Some(SAVED_SHARE));
        assert!(later.status.live && later.plan.is_none());
        assert_eq!(usage_asks(&anthropic), 2);
    }

    /// A refusal of TTAM's own attempt says nothing of the fresh readings
    /// that keep coming: the usage does not say it while it is live. The
    /// resets keep their reading with its time and say the refusal from the
    /// pass that took it, and once nothing is fresh the usage says it too.
    /// Until when TTAM waits is fixed when the refusal is taken.
    #[test]
    fn a_refusal_is_said_by_the_usage_only_once_no_fresh_claude_reading_is_shown() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION};
        use crate::claude_usage::WORDS;
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, _) = claude_web_on(temp.path(), &home, wall);
        let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
        anthropic.then_usage([
            Ok(crate::claude_usage::tests::usage_body()),
            refused(429, Some(3600)),
        ]);
        let said = WORDS.rate_limit;
        WALL.store(claude_clock(), Ordering::SeqCst);
        let first = watch(&mut service, &mut collector, &home, 0, false);
        let read = first.reset_credits.expect("read").reading.expect("a count");
        let mut saved = 0;
        let mut retry = None;
        for at_ms in (30_000..=1_050_000).step_by(30_000) {
            WALL.store(claude_clock() + at_ms, Ordering::SeqCst);
            if at_ms % 120_000 == 60_000 && at_ms <= 720_000 {
                saved = wall() - 1000;
                save_answer(
                    &home,
                    ORGANIZATION,
                    ACCOUNT,
                    saved,
                    (at_ms / 10_000) as usize,
                );
            }
            let row = watch(&mut service, &mut collector, &home, at_ms, false);
            let resets = row.reset_credits.clone().expect("read");
            assert_eq!(resets.reading, Some(read), "{at_ms}");
            let refused = usage_asks(&anthropic) == 2;
            if refused && retry.is_none() {
                retry = Some(wall() + 3_600_000);
            }
            assert_eq!(row.status.retry_at_ms, retry, "{at_ms}");
            assert_eq!(resets.error.as_deref(), refused.then_some(said), "{at_ms}");
            if at_ms < FRESH_MS || (saved > 0 && wall() < saved + FRESH_MS) {
                assert!(row.status.live && row.status.error.is_none(), "{row:?}");
            } else {
                assert!(!row.status.live, "{row:?}");
                assert_eq!(row.status.error.as_deref(), Some(said));
                assert_eq!(row.observed_at_ms, Some(saved));
            }
        }
        assert_eq!(usage_asks(&anthropic), 2);
    }

    /// A saved answer dated after now is not fresh: it defers nothing and
    /// is not live, though the passive reader shows it as cached.
    #[test]
    fn a_saved_claude_answer_dated_in_the_future_defers_nothing_and_is_not_live() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION};
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, _) = claude_web_on(temp.path(), &home, wall);
        let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
        WALL.store(claude_clock(), Ordering::SeqCst);
        save_answer(&home, ORGANIZATION, ACCOUNT, wall() + 60_000, 0);
        let row = watch(&mut service, &mut collector, &home, 0, false);
        assert_eq!(anthropic.asked(), ["profile", "usage"]);
        assert_eq!(row.observed_at_ms, Some(wall() + 60_000), "{row:?}");
        assert!(!row.status.live && row.status.error.is_none(), "{row:?}");
        assert!(row.source.starts_with("cached "), "{row:?}");
    }

    /// The default home has a status line reading beside the saved answer,
    /// with other figures: the newer of the two is shown whole, with its
    /// own source and time, live while fresh.
    #[test]
    fn the_default_claude_home_shows_its_status_line_or_its_saved_answer_whole() {
        use crate::account_usage::STATUSLINE_SOURCE;
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, account_file, credentials};
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        let temp = TempDir::new().unwrap();
        let default = home(temp.path(), ".claude");
        fs::write(
            default.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
            credentials(Some(ACCOUNT), 4_000_000_000_000),
        )
        .unwrap();
        let file = account_file(ACCOUNT, ORGANIZATION, false);
        let statusline = temp.path().join(".cache/ttam/claude-statusline");
        fs::create_dir_all(&statusline).unwrap();
        let (mut service, anthropic, _) = claude_web_on(temp.path(), &default, wall);
        let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
        let base = now_ms();
        // The status line's shares are above the saved answer's, so a
        // window of each would be shown if they were mixed.
        for (step, (written, fetched)) in [(1000, 2000), (4000, 3000)].into_iter().enumerate() {
            let at_ms = 10_000 * (step as u64 + 1);
            WALL.store(base + at_ms, Ordering::SeqCst);
            fs::write(
                statusline.join("synthetic.json"),
                format!(r#"{{"session_id":"11111111-2222-4333-8444-555555555555","written_at":{},"rate_limits":{{"five_hour":{{"used_percentage":81}},"seven_day":{{"used_percentage":45}}}}}}"#, base + written),
            )
            .unwrap();
            save_answer_in(
                &temp.path().join(".claude.json"),
                &file,
                ACCOUNT,
                base + fetched,
                step,
            );
            let row = watch_starting(
                &mut service,
                &mut collector,
                &default,
                at_ms,
                Starts::Nothing,
            );
            let shown = if fetched > written {
                (SAVED_SOURCE, base + fetched, SAVED_SHARE)
            } else {
                (STATUSLINE_SOURCE, base + written, 81.0)
            };
            assert_eq!(
                (row.source.as_str(), row.observed_at_ms, session(&row)),
                (shown.0, Some(shown.1), Some(shown.2))
            );
            assert!(row.status.live, "{row:?}");
        }
        // Older than five minutes, the status line reading is cached.
        WALL.store(base + 4000 + FRESH_MS, Ordering::SeqCst);
        let row = watch_starting(
            &mut service,
            &mut collector,
            &default,
            4000 + FRESH_MS,
            Starts::Nothing,
        );
        assert!(!row.status.live, "{row:?}");
        assert_eq!(row.source, "cached Claude statusline cache");
        assert!(anthropic.asked().is_empty());
    }

    /// Beside a sign-in TTAM found expired, a status line reading newer than
    /// Claude Code's saved answer gives the row its time: live while fresh,
    /// without the expired mark, and once old it says why it is not
    /// refreshed.
    #[test]
    fn a_status_line_reading_beside_an_expired_sign_in_says_why_once_old() {
        use crate::account_usage::{STATUSLINE_CACHED, STATUSLINE_SOURCE};
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, account_file, credentials};
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        let temp = TempDir::new().unwrap();
        let default = home(temp.path(), ".claude");
        fs::write(
            default.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
            credentials(Some(ACCOUNT), 1),
        )
        .unwrap();
        let statusline = temp.path().join(".cache/ttam/claude-statusline");
        fs::create_dir_all(&statusline).unwrap();
        let base = claude_clock();
        WALL.store(base, Ordering::SeqCst);
        save_answer_in(
            &temp.path().join(".claude.json"),
            &account_file(ACCOUNT, ORGANIZATION, false),
            ACCOUNT,
            base - 2000,
            0,
        );
        let written = base - 1000;
        fs::write(
            statusline.join("synthetic.json"),
            format!(r#"{{"session_id":"11111111-2222-4333-8444-555555555555","written_at":{written},"rate_limits":{{"five_hour":{{"used_percentage":81}},"seven_day":{{"used_percentage":45}}}}}}"#),
        )
        .unwrap();
        let (mut service, anthropic, code) = claude_web_on(temp.path(), &default, wall);
        let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
        look(&mut service, &mut collector, &default, 0, Starts::All);
        service.settle();
        let row = look(&mut service, &mut collector, &default, 0, Starts::Nothing);
        assert_eq!(code.started(), 0);
        assert!(anthropic.asked().is_empty());
        assert_eq!(row.observed_at_ms, Some(written), "{row:?}");
        assert_eq!(row.source, STATUSLINE_SOURCE, "{row:?}");
        assert!(row.status.live && row.status.unusable.is_none(), "{row:?}");
        WALL.store(written + FRESH_MS, Ordering::SeqCst);
        let row = look(&mut service, &mut collector, &default, 0, Starts::Nothing);
        assert_eq!(row.observed_at_ms, Some(written), "{row:?}");
        assert_eq!(row.source, STATUSLINE_CACHED, "{row:?}");
        assert!(!row.status.live, "{row:?}");
        assert_eq!(row.status.unusable, Some(Unusable::Expired));
        let expired = crate::claude_usage::WORDS.expired;
        assert_eq!(row.note.as_deref(), Some(expired));
    }

    /// The default Claude home of `user`, signed in to [`ACCOUNT`], with
    /// Claude Code's answer saved at `saved_at_ms`.
    ///
    /// [`ACCOUNT`]: crate::claude_sign_in::tests::ACCOUNT
    fn default_claude_home(user: &Path, saved_at_ms: u64) -> Home {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, account_file, credentials};
        let default = home(user, ".claude");
        fs::write(
            default.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
            credentials(Some(ACCOUNT), 4_000_000_000_000),
        )
        .unwrap();
        let file = account_file(ACCOUNT, ORGANIZATION, false);
        save_answer_in(&user.join(".claude.json"), &file, ACCOUNT, saved_at_ms, 0);
        default
    }

    /// A status line record of `user`'s default Claude home, written at
    /// `written_at_ms`, of the five-hour window the scripted answers report.
    fn write_statusline(user: &Path, written_at_ms: u64, used_percent: u32) {
        let dir = user.join(".cache/ttam/claude-statusline");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("synthetic.json"),
            format!(r#"{{"session_id":"11111111-2222-4333-8444-555555555555","written_at":{written_at_ms},"rate_limits":{{"five_hour":{{"used_percentage":{used_percent},"resets_at":"2026-01-10T12:00:00Z"}}}}}}"#),
        )
        .unwrap();
    }

    /// TTAM's own answer is shown when it is newer than what the passive
    /// reading shows, also when that reading holds a newer record: a status
    /// line record of a lower share in the same window shows the older
    /// saved answer, so it does not displace the answer.
    #[test]
    fn a_status_line_record_that_shows_an_older_answer_leaves_ttams_newer_one() {
        use crate::claude_usage::tests::{answer, program};
        const MIN: u64 = 60_000;
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        let base = claude_clock();
        let temp = TempDir::new().unwrap();
        let default = default_claude_home(temp.path(), base);
        let (mut service, anthropic, _) = claude_web_on(temp.path(), &default, wall);
        let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
        let own = answer(&program(&[])).replace(r#""utilization":12.0"#, r#""utilization":85.0"#);
        anthropic.then_usage([Ok(own.into_bytes())]);
        WALL.store(base + 5 * MIN, Ordering::SeqCst);
        let row = watch_starting(&mut service, &mut collector, &default, 5 * MIN, Starts::All);
        assert_eq!(
            (row.observed_at_ms, session(&row)),
            (Some(base + 5 * MIN), Some(85.0))
        );
        WALL.store(base + 6 * MIN, Ordering::SeqCst);
        write_statusline(temp.path(), base + 6 * MIN, 20);
        let row = watch_starting(
            &mut service,
            &mut collector,
            &default,
            6 * MIN,
            Starts::Nothing,
        );
        assert_eq!(
            (row.observed_at_ms, session(&row)),
            (Some(base + 5 * MIN), Some(85.0))
        );
        assert!(row.status.live, "{row:?}");
    }

    /// With the resets switched off, a fresh saved answer starts no Claude
    /// Code, also beside a newer status line record; once the saved answer
    /// is stale, Claude Code is asked.
    #[test]
    fn a_fresh_saved_claude_answer_beside_a_status_line_record_starts_nothing() {
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        let base = claude_clock();
        let temp = TempDir::new().unwrap();
        let default = default_claude_home(temp.path(), base);
        write_statusline(temp.path(), base + 60_000, 20);
        let (mut service, _, code) = claude_web_on(temp.path(), &default, wall);
        // `[claude] requests = false`: Claude Code answers.
        service.service.claude = None;
        service.service.slots[0].routed = false;
        let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
        for at_ms in (60_000..FRESH_MS).step_by(30_000) {
            WALL.store(base + at_ms, Ordering::SeqCst);
            let row = watch(&mut service, &mut collector, &default, at_ms, false);
            assert!(row.status.live, "{row:?}");
        }
        assert_eq!(code.started(), 0);
        WALL.store(base + FRESH_MS, Ordering::SeqCst);
        watch(&mut service, &mut collector, &default, FRESH_MS, false);
        assert_eq!(code.started(), 1);
    }

    /// `u` with fresh readings and a sign-in that has expired since TTAM's
    /// own: the renewal goes at once and the web attempt after it, and
    /// meanwhile the row shows the saved answer.
    #[test]
    fn u_with_a_fresh_saved_claude_answer_renews_an_expired_sign_in_and_asks_at_once() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, credentials};
        use crate::claude_usage::SOURCE;
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web_on(temp.path(), &home, wall);
        let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
        WALL.store(claude_clock(), Ordering::SeqCst);
        let row = watch(&mut service, &mut collector, &home, 0, false);
        assert_eq!(row.source, SOURCE);
        fs::write(
            home.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
            credentials(Some(ACCOUNT), 1_000_000_000_000),
        )
        .unwrap();
        code.renews_to(Some(renewed(Some(ACCOUNT))));
        *anthropic.0.token.lock().unwrap() = RENEWED.into();
        WALL.store(claude_clock() + 10_000, Ordering::SeqCst);
        save_answer(&home, ORGANIZATION, ACCOUNT, wall() - 1000, 0);
        let row = watch(&mut service, &mut collector, &home, 10_000, false);
        assert_eq!((row.source.as_str(), code.started()), (SAVED_SOURCE, 0));
        assert_eq!(usage_asks(&anthropic), 1);
        look(&mut service, &mut collector, &home, 10_000, Starts::All);
        service.settle();
        // The attempt found the sign-in expired.
        let row = look(&mut service, &mut collector, &home, 10_000, Starts::Nothing);
        assert!(row.status.live && row.source == SAVED_SOURCE, "{row:?}");
        assert_eq!(session(&row), Some(SAVED_SHARE));
        let row = watch(&mut service, &mut collector, &home, 10_000, false);
        assert_eq!(code.started(), 1);
        assert_eq!(anthropic.asked(), ["profile", "usage", "profile", "usage"]);
        assert!(row.status.live && row.source == SOURCE, "{row:?}");
        assert_eq!(row.observed_at_ms, Some(wall()));
    }

    /// A reset count read by TTAM is kept, with its time, while a pass
    /// cannot look at the home.
    #[test]
    fn a_claude_reset_count_is_kept_while_the_home_cannot_be_looked_at() {
        use crate::claude_sign_in::tests::ACCOUNT;
        let temp = TempDir::new().unwrap();
        let share = temp.path().join("share");
        fs::create_dir_all(&share).unwrap();
        let home = claude_home(&share, ACCOUNT);
        let (mut service, _, _) = claude_web(temp.path(), &home);
        let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
        let first = watch(&mut service, &mut collector, &home, 0, false);
        let read = first.reset_credits.expect("read").reading.expect("a count");
        fs::rename(&share, temp.path().join("away")).unwrap();
        let row = watch(&mut service, &mut collector, &home, 10_000, false);
        let resets = row.reset_credits.expect("kept");
        assert_eq!(resets.reading, Some(read));
        assert_eq!(
            resets.error.as_deref(),
            Some(crate::account_usage::UNKNOWN_HOME)
        );
    }

    /// `u` asks at once also while the saved answer is fresh: the user asked.
    /// A refusal's wait still holds it.
    #[test]
    fn u_asks_while_the_saved_claude_answer_is_fresh_and_a_refusal_still_holds_it() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION};
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web_on(temp.path(), &home, wall);
        let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
        WALL.store(claude_clock(), Ordering::SeqCst);
        save_answer(&home, ORGANIZATION, ACCOUNT, wall() - 1000, 0);
        watch(&mut service, &mut collector, &home, 0, false);
        assert_eq!(anthropic.asked(), ["profile", "usage"]);
        WALL.store(claude_clock() + 10_000, Ordering::SeqCst);
        watch(&mut service, &mut collector, &home, 10_000, false);
        assert_eq!(usage_asks(&anthropic), 1);
        watch(&mut service, &mut collector, &home, 10_000, true);
        assert_eq!(usage_asks(&anthropic), 2);
        anthropic.then_usage([refused(429, None)]);
        WALL.store(claude_clock() + 20_000, Ordering::SeqCst);
        watch(&mut service, &mut collector, &home, 20_000, true);
        assert_eq!(usage_asks(&anthropic), 3);
        WALL.store(claude_clock() + 30_000, Ordering::SeqCst);
        watch(&mut service, &mut collector, &home, 30_000, true);
        assert_eq!((usage_asks(&anthropic), code.started()), (3, 0));
    }

    /// A saved answer of another account defers nothing and is never shown.
    /// Of an organization switch the home witnessed, an answer saved before
    /// it is not this sign-in's and is not shown, while one saved at it is
    /// the reading. The switch and the saved answers are dated by one clock.
    #[test]
    fn a_saved_claude_answer_of_another_sign_in_defers_nothing_and_is_not_live() {
        use crate::claude_sign_in::tests::{ACCOUNT, EXPIRES_AT_MS, ORGANIZATION, credentials_for};
        use crate::claude_usage::SOURCE;
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        const OTHER_ACCOUNT: &str = "00000000-0000-4000-8000-00000000c1a1";
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, _) = claude_web_on(temp.path(), &home, wall);
        let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
        for (step, at_ms) in [0, FRESH_MS].into_iter().enumerate() {
            WALL.store(claude_clock() + at_ms, Ordering::SeqCst);
            save_answer(&home, ORGANIZATION, OTHER_ACCOUNT, wall() - 1000, step);
            let row = watch(&mut service, &mut collector, &home, at_ms, false);
            assert_eq!(usage_asks(&anthropic), step + 1);
            assert_eq!(row.source, SOURCE, "{row:?}");
            assert_ne!(session(&row), Some(SAVED_SHARE));
        }
        // Both sides of a witnessed switch, each in a home of its own.
        for (offset, taken) in [(-1_i64, false), (0, true)] {
            let temp = TempDir::new().unwrap();
            let home = claude_home(temp.path(), ACCOUNT);
            let (mut service, anthropic, _) = claude_web_on(temp.path(), &home, wall);
            let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
            let base = now_ms();
            WALL.store(base, Ordering::SeqCst);
            watch(&mut service, &mut collector, &home, 0, false);
            assert_eq!(usage_asks(&anthropic), 1);
            *anthropic.0.owner.lock().unwrap() = (ACCOUNT.into(), OTHER_ORGANIZATION.into());
            *anthropic.0.organization.lock().unwrap() = Some(OTHER_ORGANIZATION.into());
            fs::write(
                home.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
                credentials_for(Some(ACCOUNT), Some(OTHER_ORGANIZATION), EXPIRES_AT_MS),
            )
            .unwrap();
            save_answer(&home, OTHER_ORGANIZATION, ACCOUNT, base, 1);
            service.sign_ins.forget(Provider::Claude, &home);
            let since = match service.sign_ins.check(Provider::Claude, &home) {
                SignIn::Known { since_ms, .. } => since_ms,
                other => panic!("{other:?}"),
            };
            assert!(since > 0);
            let fetched = since.checked_add_signed(offset).unwrap();
            save_answer(&home, OTHER_ORGANIZATION, ACCOUNT, fetched, 2);
            WALL.store(since + 1000, Ordering::SeqCst);
            let row = watch_starting(&mut service, &mut collector, &home, 10_000, Starts::Nothing);
            assert_eq!(usage_asks(&anthropic), 1);
            if taken {
                assert!(row.status.live && row.source == SAVED_SOURCE, "{row:?}");
                assert_eq!(row.observed_at_ms, Some(fetched));
            } else {
                assert!(!row.status.live && row.source != SAVED_SOURCE, "{row:?}");
                assert_ne!(session(&row), Some(SAVED_SHARE));
            }
        }
    }

    /// `ttam usage` with a fresh saved answer still asks once: only TTAM's
    /// own answer holds the resets. It starts no Claude Code.
    #[test]
    fn a_one_shot_report_with_a_fresh_saved_claude_answer_asks_once_for_the_resets() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION};
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        save_answer(&home, ORGANIZATION, ACCOUNT, now_ms() - 1000, 0);
        let (live, anthropic, code) = claude_web_on(temp.path(), &home, now_ms);
        let Live {
            service,
            mut sign_ins,
            ..
        } = live;
        let report = crate::usage::report(
            &PerProvider::claude_codex(vec![home.clone()], Vec::new()),
            &mut Looks::default(),
            &mut sign_ins,
            crate::account_usage::AccountUsageCollector::with_cache_home(None),
            Some(service),
            Vec::new(),
            &crate::model::Moment::now,
        );
        assert!(report.complete(), "{report:?}");
        let row = &report.account_usage[0];
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(row.source, crate::claude_usage::SOURCE);
        let resets = row.reset_credits.as_ref().expect("asked");
        assert!(resets.reading.is_some(), "{resets:?}");
        assert_eq!(anthropic.asked(), ["profile", "usage"]);
        assert_eq!(code.started(), 0);
    }

    /// `ttam usage` without a live query follows the one rule too: Claude
    /// Code's saved answer is the reading, live while under five minutes
    /// old.
    #[test]
    fn a_report_without_a_query_says_a_saved_claude_answer_live_only_while_fresh() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION};
        let fetched = now_ms() - 60 * 60_000;
        // How old the answer is when the report reads it and when it is
        // made, and whether it is live then.
        for (read, made, live) in [
            (1000, 1000, true),
            (FRESH_MS - 100, FRESH_MS + 100, false),
            (FRESH_MS + 1000, FRESH_MS + 1000, false),
        ] {
            let temp = TempDir::new().unwrap();
            let home = claude_home(temp.path(), ACCOUNT);
            save_answer(&home, ORGANIZATION, ACCOUNT, fetched, 0);
            let times = std::cell::Cell::new([fetched + read, fetched + made].into_iter());
            let clock = || {
                let mut rest = times.take();
                let at_ms = rest.next().unwrap_or(fetched + made);
                times.set(rest);
                crate::model::Moment {
                    at_ms,
                    at: Instant::now(),
                }
            };
            let report = crate::usage::report(
                &PerProvider::claude_codex(vec![home.clone()], Vec::new()),
                &mut Looks::default(),
                &mut SignIns::new(Some(temp.path().into()), None),
                crate::account_usage::AccountUsageCollector::with_cache_home(None),
                None,
                Vec::new(),
                &clock,
            );
            let row = &report.account_usage[0];
            assert_eq!(report.captured_at_ms, fetched + made);
            assert_eq!(row.status.live, live, "{read} {made}: {row:?}");
            assert_eq!(row.source == SAVED_SOURCE, live, "{row:?}");
            assert_eq!(session(row), Some(SAVED_SHARE));
        }
    }

    /// `ttam usage` without a live query asks nothing, so a home whose
    /// sign-in cannot be read says why, and not that a query failed.
    #[test]
    fn a_report_without_a_query_says_why_a_sign_in_could_not_be_read() {
        use crate::claude_sign_in::tests::ACCOUNT;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        fs::write(home.path.join(".claude.json"), "{").unwrap();
        let report = crate::usage::report(
            &PerProvider::claude_codex(vec![home.clone()], Vec::new()),
            &mut Looks::default(),
            &mut SignIns::new(Some(temp.path().into()), None),
            crate::account_usage::AccountUsageCollector::with_cache_home(None),
            None,
            Vec::new(),
            &crate::model::Moment::now,
        );
        let row = &report.account_usage[0];
        // No query ran, so the reason names none and nothing waits.
        assert_eq!(
            row.status.error.as_deref(),
            Some(
                "The home's saved sign-in could not be read, so which account is signed in is unknown."
            )
        );
        assert_eq!(row.status.retry_at_ms, None);
        assert_eq!(row.observed_at_ms, None);
        assert!(!row.status.refreshing && row.status.unavailable.is_none());
    }

    /// Whether TTAM's own reading is live follows the wall clock it is
    /// dated by, also when that clock steps back: a reading dated after the
    /// time it is shown at is not live. When TTAM asks follows the steady
    /// clock, which a step does not move.
    #[test]
    fn a_claude_reading_is_not_live_once_the_wall_clock_steps_back_before_it() {
        use crate::claude_sign_in::tests::ACCOUNT;
        use crate::claude_usage::SOURCE;
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, _) = claude_web_on(temp.path(), &home, wall);
        WALL.store(claude_clock(), Ordering::SeqCst);
        let row = run(&mut service, 1000, false);
        assert!(row.status.live && row.source == SOURCE, "{row:?}");
        WALL.store(claude_clock() - 60_000, Ordering::SeqCst);
        let row = run(&mut service, 61_000, false);
        assert_eq!(
            (row.status.live, row.source.as_str(), row.observed_at_ms),
            (false, "cached Claude usage service", Some(claude_clock())),
        );
        assert!(row.status.error.is_none(), "{row:?}");
        assert_eq!(usage_asks(&anthropic), 1);
    }

    /// With the macOS keychain read, a Claude home is asked directly with
    /// the sign-in there, tied to its account file as a credentials file
    /// is, and Claude Code is not started.
    #[cfg(unix)]
    #[test]
    fn a_claude_sign_in_in_the_macos_keychain_is_asked_directly() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        use crate::keychain::tests::{holding, runs};
        let temp = TempDir::new().unwrap();
        let tool = TempDir::new().unwrap();
        let home = claude_home(temp.path(), "someone-else");
        fs::write(
            home.path.join(".claude.json"),
            crate::claude_sign_in::tests::account_file(
                ACCOUNT,
                crate::claude_sign_in::tests::ORGANIZATION,
                false,
            ),
        )
        .unwrap();
        let keychain = holding(
            tool.path(),
            Some(&credentials(Some(ACCOUNT), 4_000_000_000_000)),
        );
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        service.sign_ins =
            SignIns::new(Some(temp.path().into()), None).with_keychain(keychain, "synthetic");
        let row = run(&mut service, 1000, false);
        assert!(
            row.status.live && row.own(WindowKind::Session).is_some(),
            "{row:?}"
        );
        assert_eq!(row.source, crate::claude_usage::SOURCE);
        assert_eq!(anthropic.asked(), ["profile", "usage"]);
        assert_eq!(code.started(), 0);
        assert!(runs(tool.path()) >= 1);
    }

    /// A Claude item the keychain did not give starts no Claude Code, which
    /// would read the same item through its own process and could bring
    /// macOS to ask again: the cached reading stays, with the note, for the
    /// rest of the run, and nothing starts it once the account file is
    /// gone.
    #[cfg(unix)]
    #[test]
    fn a_claude_item_the_keychain_did_not_give_starts_no_claude_code() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION};
        use crate::claude_usage::WORDS;
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        let temp = TempDir::new().unwrap();
        let tool = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web_on(temp.path(), &home, wall);
        let runs = tool.path().join("runs");
        let keychain = crate::keychain::tests::standing_in(
            tool.path(),
            &format!("echo run >> '{}'; exit 36", runs.display()),
            Duration::from_secs(5),
        );
        service.sign_ins =
            SignIns::new(Some(temp.path().into()), None).with_keychain(keychain, "synthetic");
        let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
        WALL.store(claude_clock(), Ordering::SeqCst);
        save_answer(&home, ORGANIZATION, ACCOUNT, wall() - 10 * 60_000, 0);
        for at in [0, FRESH_MS, 2 * FRESH_MS] {
            WALL.store(claude_clock() + at, Ordering::SeqCst);
            let row = watch(&mut service, &mut collector, &home, at, true);
            assert!(row.source.starts_with("cached "), "{row:?}");
            assert_eq!(session(&row), Some(SAVED_SHARE));
            assert_eq!(row.status.unusable, Some(Unusable::NotReadHere), "{row:?}");
            assert_eq!(
                row.note.as_deref(),
                Some(WORDS.unread(crate::token_usage::Unread::Withheld))
            );
        }
        // Nor once the account file names no account to check a sign-in
        // against.
        fs::remove_file(home.path.join(".claude.json")).unwrap();
        for at in [3 * FRESH_MS, 4 * FRESH_MS, 5 * FRESH_MS] {
            WALL.store(claude_clock() + at, Ordering::SeqCst);
            watch(&mut service, &mut collector, &home, at, true);
        }
        assert_eq!(code.started(), 0);
        assert!(anthropic.asked().is_empty());
        assert_eq!(fs::read_to_string(&runs).unwrap().lines().count(), 1);
    }

    /// One answer of Claude's usage service gives the usage and the resets,
    /// each with the time the answer came, from the route the source names;
    /// the profile is asked once for the token. A failed request keeps both
    /// readings with their own time, cached, and says why.
    #[test]
    fn a_claude_home_in_web_mode_shows_its_usage_and_resets_of_one_answer() {
        use crate::claude_sign_in::tests::{ACCOUNT, HIDDEN};
        use crate::claude_usage::tests::ENDS_MS;
        use crate::claude_usage::{RESETS, SOURCE, WORDS};
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (wall, at) = moving!(claude_clock);
        let (mut service, anthropic, code) = claude_web_on(temp.path(), &home, wall);
        service.moves = Some(at);
        let row = run(&mut service, 1000, false);
        assert!(
            row.status.live && row.own(WindowKind::Session).is_some(),
            "{row:?}"
        );
        assert_eq!(
            (row.source.as_str(), row.note.as_deref(), row.observed_at_ms),
            (SOURCE, None, Some(claude_clock() + 1000))
        );
        let resets = row.reset_credits.clone().expect("asked");
        let reading = resets.reading.expect("read");
        assert_eq!(
            (
                reading.available,
                reading.next_expires_at_ms,
                reading.observed_at_ms
            ),
            (2, Some(ENDS_MS), claude_clock() + 1000)
        );
        assert_eq!((resets.error, resets.unavailable), (None, None));
        let json = serde_json::to_string(&row).unwrap();
        assert!(HIDDEN.iter().all(|hidden| !json.contains(hidden)), "{json}");
        assert_eq!(anthropic.asked(), ["profile", "usage"]);
        // Every five minutes one request answers both, with the proof kept.
        run(&mut service, 1000 + FRESH_MS - 1, false);
        assert_eq!(anthropic.asked(), ["profile", "usage"]);
        let second = run(&mut service, 1000 + FRESH_MS, false);
        assert_eq!(anthropic.asked(), ["profile", "usage", "usage"]);
        let read = second.reset_credits.and_then(|resets| resets.reading);
        let read = read.expect("the second answer's resets");
        assert_eq!(
            (read.available, read.observed_at_ms),
            (2, claude_clock() + 1000 + FRESH_MS)
        );
        anthropic.then_usage([Err(HttpError::status(500))]);
        let failed = run(&mut service, 1000 + 2 * FRESH_MS, false);
        assert!(!failed.status.live, "{failed:?}");
        assert_eq!(failed.status.error.as_deref(), Some(WORDS.status));
        assert_eq!(failed.source, "cached Claude usage service");
        assert_eq!(failed.observed_at_ms, second.observed_at_ms);
        let resets = failed.reset_credits.expect("asked");
        assert_eq!(
            (resets.reading, resets.error.as_deref()),
            (Some(read), Some(RESETS.status))
        );
        assert_eq!(code.started(), 0);
    }

    /// A refusal, in any shape Claude Code takes as one, keeps both readings
    /// with their own time, says what the service did and until when TTAM
    /// waits, holds `u`, and starts no process.
    #[test]
    fn a_refused_claude_answer_keeps_both_readings_waits_and_starts_no_process() {
        use crate::claude_sign_in::tests::ACCOUNT;
        use crate::claude_usage::WORDS;
        let in_band = br#"{"error":{"type":"rate_limit_error","message":"synthetic"}}"#.to_vec();
        for (answer, said, wait) in [
            (refused(429, None), WORDS.rate_limit, 300_000),
            (refused(403, None), WORDS.forbidden, 300_000),
            (refused(503, Some(30)), WORDS.service_unavailable, 30_000),
            (Ok(in_band), WORDS.rate_limit, 300_000),
        ] {
            let temp = TempDir::new().unwrap();
            let home = claude_home(temp.path(), ACCOUNT);
            let (wall, at) = moving!(claude_clock);
            let (mut service, anthropic, code) = claude_web_on(temp.path(), &home, wall);
            service.moves = Some(at);
            let first = run(&mut service, 1000, false);
            let read = first.reset_credits.clone().unwrap().reading;
            assert!(read.is_some());
            anthropic.then_usage([answer]);
            let later = 1000 + FRESH_MS;
            let row = run(&mut service, later, false);
            assert_eq!(row.status.error.as_deref(), Some(said));
            assert_eq!(row.status.retry_at_ms, Some(claude_clock() + later + wait));
            assert!(!row.status.live, "{row:?}");
            assert_eq!(row.observed_at_ms, first.observed_at_ms);
            let resets = row.reset_credits.clone().expect("asked");
            assert_eq!(
                (resets.reading, resets.error.as_deref()),
                (read, Some(said))
            );
            let asked = anthropic.asked().len();
            run(&mut service, later + 1, true);
            assert_eq!(anthropic.asked().len(), asked, "{said}");
            assert_eq!(code.started(), 0, "{said}");
        }
    }

    /// Any answer the service gave ends the refusals in a row, also one that
    /// says the account is outside the resets programme: the next refusal
    /// waits as a first one.
    #[test]
    fn an_answer_that_is_not_a_reading_ends_the_refusals_in_a_row() {
        use crate::claude_sign_in::tests::ACCOUNT;
        use crate::claude_usage::tests::answer;
        const MIN: u64 = 60_000;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (wall, at) = moving!(claude_clock);
        let (mut service, anthropic, _) = claude_web_on(temp.path(), &home, wall);
        service.moves = Some(at);
        run(&mut service, 1000, false);
        let outside = answer(r#"{"eligible":false,"grants":[]}"#).into_bytes();
        anthropic.then_usage([refused(429, None), Ok(outside), refused(429, None)]);
        let asks = |service: &mut Live, at_ms: u64| {
            let before = usage_asks(&anthropic);
            run(service, at_ms, true);
            usage_asks(&anthropic) > before
        };
        let mut at = 2000;
        assert!(asks(&mut service, at));
        assert!(!asks(&mut service, at + 5 * MIN - 1));
        at += 5 * MIN;
        assert!(asks(&mut service, at));
        let resets = service
            .poll(at, false, &[])
            .remove(0)
            .reset_credits
            .expect("asked");
        assert!(
            resets.error.is_none() && resets.unavailable.is_some(),
            "{resets:?}"
        );
        at += 1;
        assert!(asks(&mut service, at));
        let retry = service.poll(at, false, &[]).remove(0).status.retry_at_ms;
        assert_eq!(
            retry,
            Some(claude_clock() + at + 5 * MIN),
            "the refusal before is not counted"
        );
        assert!(!asks(&mut service, at + 5 * MIN - 1));
        assert!(asks(&mut service, at + 5 * MIN));
        assert_eq!(usage_asks(&anthropic), 5);
    }

    /// A refusal inside a successful answer waits what its `Retry-After`
    /// asks, as one with an error status does, and five minutes without one.
    #[test]
    fn a_refusal_inside_a_successful_answer_waits_what_its_retry_after_asks() {
        use crate::claude_sign_in::tests::ACCOUNT;
        const MIN: u64 = 60_000;
        let in_band = br#"{"error":{"type":"rate_limit_error","message":"synthetic"}}"#;
        for (retry_after, wait) in [(Some("1800"), 30), (None, 5)] {
            let temp = TempDir::new().unwrap();
            let home = claude_home(temp.path(), ACCOUNT);
            let (mut service, anthropic, _) = claude_web(temp.path(), &home);
            *anthropic.0.retry_after.lock().unwrap() = retry_after;
            anthropic.then_usage(std::iter::repeat_with(|| Ok(in_band.to_vec())).take(3));
            let status = run(&mut service, 1000, false).status;
            assert_eq!(
                status.error.as_deref(),
                Some(crate::claude_usage::WORDS.rate_limit)
            );
            assert_eq!(status.retry_at_ms, Some(claude_clock() + wait * MIN));
            assert_eq!(usage_asks(&anthropic), 1);
            run(&mut service, 1000 + wait * MIN - 1, true);
            assert_eq!(usage_asks(&anthropic), 1);
            run(&mut service, 1000 + wait * MIN, true);
            assert_eq!(usage_asks(&anthropic), 2);
        }
    }

    /// A proof is the token's: after a switch of the account file it is
    /// asked again, and a token whose profile names another account than
    /// the account file asks no usage and starts no Claude Code, also later.
    /// Switched back, the home is asked as before.
    #[test]
    fn a_token_of_another_account_than_the_account_file_asks_nothing_and_starts_nothing() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, account_file};
        use crate::claude_usage::OTHER_ACCOUNT;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        // Credentials that name no account: only the profile says whose.
        fs::write(
            home.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
            crate::claude_sign_in::tests::credentials(None, 4_000_000_000_000),
        )
        .unwrap();
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        assert!(
            run(&mut service, 1000, false)
                .reset_credits
                .unwrap()
                .reading
                .is_some()
        );
        let other = "00000000-0000-4000-8000-00000000c1a1";
        let switch = |service: &mut Live, account: &str| {
            fs::write(
                home.path.join(".claude.json"),
                account_file(account, ORGANIZATION, false),
            )
            .unwrap();
            service.sign_ins.forget(Provider::Claude, &home);
        };
        switch(&mut service, other);
        let row = run(&mut service, 2000, false);
        assert_eq!(row.status.error.as_deref(), Some(OTHER_ACCOUNT));
        assert!(!row.status.live && row.observed_at_ms.is_none(), "{row:?}");
        let resets = row.reset_credits.expect("said");
        assert_eq!(
            (resets.reading, resets.error.as_deref()),
            (None, Some(OTHER_ACCOUNT))
        );
        assert_eq!(anthropic.asked(), ["profile", "usage", "profile"]);
        // The proof says so for this token: nothing is asked again.
        run(&mut service, 2000 + 10 * CADENCE_MS, true);
        assert_eq!(anthropic.asked(), ["profile", "usage", "profile"]);
        assert_eq!(code.started(), 0);
        switch(&mut service, ACCOUNT);
        assert!(run(&mut service, 3000 + 10 * CADENCE_MS, false).status.live);
        assert_eq!(
            anthropic.asked(),
            ["profile", "usage", "profile", "profile", "usage"]
        );
    }

    /// A fresh saved answer of the account file's account is the reading.
    /// A credential proven to be another account's or organization's
    /// questions it: it is shown cached with why, beside the resets, at
    /// once. A sign-in that changed before the request, or a failure of the
    /// service, says nothing of it. Either way the home is asked again when
    /// it was before.
    #[test]
    fn a_fresh_saved_claude_answer_is_not_live_once_the_attempt_questions_the_sign_in() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, credentials};
        use crate::claude_usage::{OTHER_ACCOUNT, OTHER_ORGANIZATION};
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        #[derive(Clone, Copy, Debug)]
        enum Case {
            OtherAccount,
            OtherOrganization,
            ChangedBeforeTheRequest,
            ServerError,
        }
        for case in [
            Case::OtherAccount,
            Case::OtherOrganization,
            Case::ChangedBeforeTheRequest,
            Case::ServerError,
        ] {
            let temp = TempDir::new().unwrap();
            let home = claude_home(temp.path(), ACCOUNT);
            let file = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
            WALL.store(claude_clock(), Ordering::SeqCst);
            let fetched = wall() - 60_000;
            save_answer(&home, ORGANIZATION, ACCOUNT, fetched, 0);
            let (mut service, anthropic, code) = claude_web_on(temp.path(), &home, wall);
            let mut collector = crate::account_usage::AccountUsageCollector::with_cache_home(None);
            let said = match case {
                Case::OtherAccount => {
                    // Credentials that name no account: only the profile says
                    // whose.
                    fs::write(&file, credentials(None, 4_000_000_000_000)).unwrap();
                    *anthropic.0.owner.lock().unwrap() = (
                        "00000000-0000-4000-8000-00000000c1a1".into(),
                        ORGANIZATION.into(),
                    );
                    Some(OTHER_ACCOUNT)
                }
                Case::OtherOrganization => {
                    *anthropic.0.organization.lock().unwrap() =
                        Some("00000000-0000-4000-8000-00000000c0a1".into());
                    Some(OTHER_ORGANIZATION)
                }
                Case::ChangedBeforeTheRequest => {
                    let once = std::sync::Once::new();
                    let changed = file.clone();
                    service.claude = Some(Arc::new(
                        ClaudeReader::with_transport(Box::new(anthropic.clone()))
                            .on_clock(wall)
                            .before_request(move || {
                                once.call_once(|| {
                                    fs::write(
                                        &changed,
                                        credentials(Some(ACCOUNT), 40_000_000_000_000),
                                    )
                                    .unwrap()
                                })
                            }),
                    ));
                    None
                }
                Case::ServerError => {
                    anthropic.then_usage([Err(HttpError::status(500))]);
                    None
                }
            };
            let row = watch(&mut service, &mut collector, &home, 1000, false);
            assert_eq!(row.observed_at_ms, Some(fetched), "{case:?}: {row:?}");
            assert_eq!(session(&row), Some(SAVED_SHARE), "{case:?}");
            assert_eq!(row.status.live, said.is_none(), "{case:?}: {row:?}");
            let prefix = if said.is_none() { "live " } else { "cached " };
            assert!(row.source.starts_with(prefix), "{case:?}: {row:?}");
            assert_eq!(row.status.error.as_deref(), said, "{case:?}");
            if let Some(said) = said {
                let resets = row.reset_credits.expect("said");
                assert_eq!(resets.error.as_deref(), Some(said), "{case:?}");
            }
            assert_eq!(code.started(), 0, "{case:?}");
        }
    }

    /// A credentials file that grew past what TTAM reads, found when the
    /// answer came, names no other sign-in: the answer is not taken, and
    /// the reading before stays live and silent while it is fresh.
    #[test]
    fn a_claude_sign_in_too_large_to_read_after_the_answer_is_an_ordinary_failure() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            WALL.load(Ordering::SeqCst)
        }
        WALL.store(claude_clock(), Ordering::SeqCst);
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let file = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
        let (mut service, anthropic, code) = claude_web_on(temp.path(), &home, wall);
        // Off at 0; once armed, its second read is the one after the answer.
        let armed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reads = Arc::clone(&armed);
        service.claude = Some(Arc::new(
            ClaudeReader::with_hook(Box::new(anthropic.clone()), move |_| {
                if reads.load(Ordering::SeqCst) > 0 && reads.fetch_add(1, Ordering::SeqCst) == 2 {
                    let grown = credentials(Some(ACCOUNT), 4_000_000_000_000);
                    fs::write(&file, format!("{grown}{}", " ".repeat(256 * 1024))).unwrap();
                }
            })
            .on_clock(wall),
        ));
        let read = run(&mut service, 1000, false);
        assert!(read.status.live, "{read:?}");
        armed.store(1, Ordering::SeqCst);
        let row = run(&mut service, 2000, true);
        assert_eq!(armed.load(Ordering::SeqCst), 3);
        assert_eq!(usage_asks(&anthropic), 2);
        assert_eq!(row.observed_at_ms, read.observed_at_ms, "{row:?}");
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(code.started(), 0);
    }

    /// A sign-in saved without the account it is for is proven by the
    /// profile once; a write of the account file that keeps its account
    /// keeps the proof, and another token is proven again before the usage
    /// is asked with it.
    #[test]
    fn a_claude_sign_in_that_names_no_account_is_proven_once_per_token() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, account_file, credentials};
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let credentials_file = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
        fs::write(&credentials_file, credentials(None, 4_000_000_000_000)).unwrap();
        let (mut service, anthropic, _) = claude_web(temp.path(), &home);
        assert!(run(&mut service, 1000, false).status.live);
        run(&mut service, 1000 + FRESH_MS, false);
        assert_eq!(anthropic.asked(), ["profile", "usage", "usage"]);
        // Claude Code rewrites its account file about every minute.
        fs::write(
            home.path.join(".claude.json"),
            account_file(ACCOUNT, ORGANIZATION, false).replacen("{", r#"{"numStartups":7,"#, 1),
        )
        .unwrap();
        assert!(run(&mut service, 1000 + 2 * FRESH_MS, false).status.live);
        assert_eq!(anthropic.asked(), ["profile", "usage", "usage", "usage"]);
        fs::write(&credentials_file, renewed(None)).unwrap();
        *anthropic.0.token.lock().unwrap() = RENEWED.into();
        assert!(run(&mut service, 1000 + 3 * FRESH_MS, false).status.live);
        assert_eq!(
            anthropic.asked(),
            ["profile", "usage", "usage", "usage", "profile", "usage"]
        );
        let bearers = anthropic.0.bearers.lock().unwrap().clone();
        assert_eq!(bearers[4..], [true, true]);
    }

    /// The two slots of one Claude home, its usage and its resets, under a
    /// change of the sign-in at each moment a read can meet one: between
    /// polls, before the reset request and after its answer. A count shown
    /// was always read with the account and organization the home names
    /// then, none survives a change of either, and a renewal of the same
    /// sign-in keeps it. No token is sent while the two files disagree.
    #[test]
    fn a_claude_reset_count_is_only_ever_shown_for_the_account_and_organization_it_was_read_for() {
        use crate::claude_sign_in::CREDENTIALS_FILE;
        use crate::claude_sign_in::tests::{
            ACCOUNT, EXPIRES_AT_MS, ORGANIZATION, account_file, credentials_for,
        };
        use std::sync::Mutex;

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum When {
            BetweenPolls,
            BeforeRequest,
            AfterAnswer,
        }
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Change {
            Account,
            Organization,
            /// Only the account file names another account: the saved
            /// sign-in is still the one before.
            AccountFileOnly,
            Renewal,
        }
        const OTHER_ACCOUNT: &str = "00000000-0000-4000-8000-00000000c1a1";
        const OTHER_ORGANIZATION: &str = "00000000-0000-4000-8000-00000000c0a1";

        /// Each request answers as many resets as its number, so a count
        /// says which request read it.
        struct Counting {
            home: PathBuf,
            /// Who the account file and the credentials name at each
            /// request.
            asked: Arc<Mutex<Vec<(Account, Account)>>>,
        }
        impl Transport for Counting {
            fn send(
                &self,
                request: Request,
                _: Cancel<'_>,
            ) -> Result<crate::http::Response, HttpError> {
                // The service knows whose a token is: the account the
                // credentials name.
                let text = fs::read_to_string(self.home.join(CREDENTIALS_FILE)).unwrap();
                let json: serde_json::Value = serde_json::from_str(&text).unwrap();
                let saved = |key: &str| json["claudeAiOauth"][key].as_str().unwrap().to_owned();
                if request.route == crate::claude_usage::PROFILE {
                    let body = crate::claude_usage::tests::profile_body(
                        &saved("accountUuid"),
                        &saved("organizationUuid"),
                    );
                    return Ok(body.into());
                }
                let mut asked = self.asked.lock().unwrap();
                asked.push(names(&self.home));
                let grant = crate::claude_usage::tests::grant("g1", asked.len() as u64, None);
                let organization = saved("organizationUuid");
                Ok(crate::http::Response::with_kept(
                    claude_resets(&[grant])?,
                    &[(crate::claude_usage::ORGANIZATION_ID, organization.as_str())],
                ))
            }
        }

        /// Who the account file and the credentials of `home` name.
        fn names(home: &Path) -> (Account, Account) {
            let ids = |file: &str, outer: &str| {
                let text = fs::read_to_string(home.join(file)).unwrap();
                let json: serde_json::Value = serde_json::from_str(&text).unwrap();
                let named = &json[outer];
                // Its own hash, so that a test of the identity does not take it
                // from the code it checks.
                Account::within(
                    named["accountUuid"].as_str(),
                    named["organizationUuid"].as_str(),
                )
            };
            (
                ids(".claude.json", "oauthAccount"),
                ids(CREDENTIALS_FILE, "claudeAiOauth"),
            )
        }

        fn save(home: &Path, (account, organization): (&str, &str), credentials: bool) {
            crate::providers::rewrite(
                &home.join(".claude.json"),
                &account_file(account, organization, false),
            );
            if credentials {
                save_credentials(home, (account, organization), EXPIRES_AT_MS);
            }
        }

        fn save_credentials(home: &Path, (account, organization): (&str, &str), expires: u64) {
            crate::providers::rewrite(
                &home.join(CREDENTIALS_FILE),
                &credentials_for(Some(account), Some(organization), expires),
            );
        }

        fn apply(home: &Path, change: Change) {
            match change {
                Change::Account => save(home, (OTHER_ACCOUNT, ORGANIZATION), true),
                Change::Organization => save(home, (ACCOUNT, OTHER_ORGANIZATION), true),
                Change::AccountFileOnly => save(home, (OTHER_ACCOUNT, ORGANIZATION), false),
                Change::Renewal => {
                    save_credentials(home, (ACCOUNT, ORGANIZATION), EXPIRES_AT_MS + 1)
                }
            }
        }

        let moments = [When::BetweenPolls, When::BeforeRequest, When::AfterAnswer];
        let changes = [
            Change::Account,
            Change::Organization,
            Change::AccountFileOnly,
            Change::Renewal,
        ];
        for when in moments {
            for change in changes {
                let case = format!("{change:?} {when:?}");
                let temp = TempDir::new().unwrap();
                let home = claude_home(temp.path(), ACCOUNT);
                let asked = Arc::<Mutex<Vec<(Account, Account)>>>::default();
                let transport = Counting {
                    home: home.path.clone(),
                    asked: Arc::clone(&asked),
                };
                // The read of the sign-in, counted over the whole test, at
                // which the change is made: the second query's first or
                // second.
                let at_read = match when {
                    When::BetweenPolls => 0,
                    When::BeforeRequest => 3,
                    When::AfterAnswer => 4,
                };
                let reads = Arc::new(Mutex::new(0));
                let path = home.path.clone();
                let hook = {
                    let reads = Arc::clone(&reads);
                    move |_: Cancel<'_>| {
                        let mut reads = reads.lock().unwrap();
                        *reads += 1;
                        if *reads == at_read {
                            apply(&path, change);
                        }
                    }
                };
                let mut service =
                    claude_service(temp.path(), &home, crate::token_usage::tests::Offline);
                service.service.claude = Some(Arc::new(
                    ClaudeReader::with_hook(Box::new(transport), hook).on_clock(claude_clock),
                ));
                let mut shown = Vec::new();
                // With `starts`, a poll that starts queries, and once they have
                // answered one that starts none, whose row is looked at.
                let mut observe = |service: &mut Live, at_ms: u64, starts: Option<bool>| {
                    if let Some(force) = starts {
                        service.poll(at_ms, force, &[]);
                        service.service.settle();
                    }
                    let row = service
                        .service
                        .poll(
                            &mut service.sign_ins,
                            &mut Looks::default(),
                            at(at_ms),
                            Starts::Nothing,
                            Admission::Queued,
                            &[],
                            &Working::new(),
                        )
                        .remove(0)
                        .resolve(at_ms);
                    let now = names(&home.path).0;
                    let count = row
                        .reset_credits
                        .as_ref()
                        .and_then(|resets| resets.reading)
                        .map(|reading| reading.available);
                    if let Some(count) = count {
                        let (file, saved) = asked.lock().unwrap()[count as usize - 1];
                        assert!(
                            file == now && saved == now,
                            "{case}: count {count} read for another sign-in"
                        );
                    }
                    shown.push(count);
                };
                observe(&mut service, 1000, Some(false));
                if when == When::BetweenPolls {
                    apply(&home.path, change);
                }
                observe(&mut service, 1500, None);
                for at_ms in [2000, 3000, 4000] {
                    observe(&mut service, at_ms, Some(true));
                }
                let asked = asked.lock().unwrap();
                assert!(
                    asked.iter().all(|(file, saved)| file == saved),
                    "{case}: a token was sent while the files disagreed: {asked:?}"
                );
                let expected: &[Option<u64>] = match (change, when) {
                    (Change::Renewal, _) => &[Some(1), Some(1), Some(2), Some(3), Some(4)],
                    (Change::AccountFileOnly, When::BetweenPolls) => {
                        &[Some(1), None, None, None, None]
                    }
                    (Change::AccountFileOnly, _) => &[Some(1), Some(1), None, None, None],
                    (_, When::BetweenPolls) => &[Some(1), None, Some(2), Some(3), Some(4)],
                    (_, When::BeforeRequest) => &[Some(1), Some(1), None, Some(2), Some(3)],
                    (_, When::AfterAnswer) => &[Some(1), Some(1), None, Some(3), Some(4)],
                };
                assert_eq!(shown, expected, "{case}");
            }
        }
    }

    /// An organization of another type than a string in the account file
    /// leaves the usage row as it is without one: its account known and its
    /// usage asked through Claude Code. Only the resets, which are the
    /// organization's, cannot be tied to the row and are not asked, also
    /// with them switched off.
    #[test]
    fn a_claude_organization_that_is_not_a_string_leaves_the_usage_and_asks_no_resets() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, account_file};
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        fs::write(
            home.path.join(".claude.json"),
            account_file(ACCOUNT, ORGANIZATION, false)
                .replace(&format!(r#""{ORGANIZATION}""#), r#"{"id":"synthetic"}"#),
        )
        .unwrap();
        let (anthropic, asked) = scripted(vec![], false);
        let mut service = claude_service(temp.path(), &home, anthropic);
        // Taken for web mode first: the account file then says it may not.
        let row = run(&mut service, 1000, false);
        assert!(
            row.sign_in.is_some() && row.status.live && row.own(WindowKind::Session).is_some(),
            "{row:?}"
        );
        let resets = row.reset_credits.expect("asked");
        assert_eq!(
            (resets.reading, resets.unavailable.as_deref()),
            (None, Some(crate::claude_usage::RESETS.unnamed))
        );
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        // With the resets switched off.
        let homes = PerProvider::claude_codex(vec![home.clone()], Vec::new());
        let mut queries = PerProvider::<LiveQuery>::default();
        queries[Provider::Claude].requests = false;
        let mut service = LiveUsageService::new(None, homes.clone(), &queries);
        service.sources[Provider::Claude] = Some(Ok(Source::Script {
            child: Executable::Claude,
            lines: Arc::new(claude_usage_lines),
            at: claude_clock,
        }));
        let mut service = Live {
            service,
            sign_ins: SignIns::new(Some(temp.path().into()), None),
            admission: Admission::Queued,
            wall: claude_clock,
            late: 0,
            moves: None,
            working: None,
        };
        service.set_homes(Provider::Claude, &homes[Provider::Claude]);
        service.poll(1000, true, &[]);
        let rows = service.finish(&[]);
        assert!(
            rows.len() == 1 && rows[0].sign_in.is_some() && rows[0].status.live,
            "{rows:?}"
        );
    }

    /// A home where Claude Code may read another account file is not read
    /// for its resets, on every platform: the row's resets say so in
    /// `unavailable`, as every provider's sign-in that is not read here
    /// does, and nothing is asked.
    #[test]
    fn a_claude_home_with_a_legacy_configuration_file_reads_no_sign_in_and_says_so() {
        let temp = TempDir::new().unwrap();
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, account_file};
        let home = claude_home(temp.path(), ACCOUNT);
        // Claude Code takes it for the account file, and reads its switches
        // from it, so it names the same account and organization here.
        fs::write(
            home.path.join(".config.json"),
            account_file(ACCOUNT, ORGANIZATION, false),
        )
        .unwrap();
        let (anthropic, asked) = scripted(vec![], false);
        let mut service = claude_service(temp.path(), &home, anthropic);
        // The resets are read once the usage, which might have asked the
        // service, has its answer.
        let row = run(&mut service, 1000, false);
        let resets = row.reset_credits.expect("asked");
        assert_eq!(
            (resets.reading, resets.unavailable, resets.error.as_deref()),
            (
                None,
                Some(crate::claude_usage::RESETS.elsewhere.into()),
                None
            )
        );
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        let credentials = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
        assert_eq!(crate::secret::tests::reads_under(&credentials), 0);
    }

    /// An account outside the programme says so, without a count, with
    /// every answer of its usage.
    #[test]
    fn a_claude_account_outside_the_resets_programme_says_so_without_a_count() {
        use crate::claude_usage::tests::answer;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), crate::claude_sign_in::tests::ACCOUNT);
        let (mut service, anthropic, _) = claude_web(temp.path(), &home);
        let outside = answer(r#"{"eligible":false,"grants":[],"exhausted":[]}"#).into_bytes();
        anthropic.then_usage([Ok(outside.clone()), Ok(outside)]);
        let row = run(&mut service, 1000, false);
        assert!(row.status.live, "{row:?}");
        let resets = row.reset_credits.expect("asked");
        assert_eq!(resets.reading, None);
        assert_eq!(
            resets.unavailable.as_deref(),
            Some(crate::claude_usage::NOT_ELIGIBLE)
        );
        assert_eq!(resets.error, None);
        let row = run(&mut service, 1000 + FRESH_MS, false);
        assert_eq!(usage_asks(&anthropic), 2);
        assert!(row.reset_credits.unwrap().unavailable.is_some());
    }

    /// The usage and the resets of one answer are taken each on its own:
    /// resets that cannot be read leave the usage live and keep the count
    /// read before with its time, and usage that cannot be read leaves the
    /// resets read, as Claude Code 2.1.330 takes an unavailable programme.
    #[test]
    fn an_unreadable_half_of_an_answer_leaves_the_other() {
        use crate::claude_usage::tests::{answer, grant, program};
        use crate::claude_usage::{RESETS, WORDS};
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), crate::claude_sign_in::tests::ACCOUNT);
        let (wall, at) = moving!(claude_clock);
        let (mut service, anthropic, _) = claude_web_on(temp.path(), &home, wall);
        service.moves = Some(at);
        let unavailable =
            answer(r#"{"eligible":false,"ineligible_reason":"unavailable","grants":[]}"#)
                .into_bytes();
        let no_usage = format!(r#"{{"cedar_ember":{}}}"#, program(&[grant("g1", 3, None)]));
        anthropic.then_usage([
            Ok(answer(&program(&[grant("g1", 2, None)])).into_bytes()),
            Ok(unavailable),
            Ok(no_usage.into_bytes()),
        ]);
        let first = run(&mut service, 1000, false);
        let reading = first
            .reset_credits
            .clone()
            .unwrap()
            .reading
            .expect("a count");
        let row = run(&mut service, 1000 + FRESH_MS, false);
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        let usage_read = row.observed_at_ms;
        let resets = row.reset_credits.expect("asked");
        assert_eq!(
            (
                resets.reading,
                resets.unavailable.as_deref(),
                resets.error.as_deref()
            ),
            (Some(reading), None, Some(RESETS.no_windows))
        );
        let row = run(&mut service, 1000 + 2 * FRESH_MS, false);
        assert!(!row.status.live, "{row:?}");
        assert_eq!(row.status.error.as_deref(), Some(WORDS.no_windows));
        assert_eq!(row.observed_at_ms, usage_read);
        let resets = row.reset_credits.expect("asked");
        assert_eq!(
            (
                resets.reading.map(|reading| reading.available),
                resets.error
            ),
            (Some(3), None)
        );
    }

    /// What the resets say describes the newest answer only: a request that
    /// failed after one that found the account not eligible says that it
    /// failed, and no longer that the account is not eligible, also while
    /// the usage read with them is fresh, and after.
    #[test]
    fn a_failed_reset_read_after_not_eligible_says_only_that_it_failed() {
        use crate::claude_usage::tests::answer;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), crate::claude_sign_in::tests::ACCOUNT);
        let (wall, at) = moving!(claude_clock);
        let (mut service, anthropic, _) = claude_web_on(temp.path(), &home, wall);
        service.moves = Some(at);
        let outside = answer(r#"{"eligible":false,"grants":[]}"#).into_bytes();
        anthropic.then_usage([Ok(outside), Err(HttpError::status(500))]);
        let resets = run(&mut service, 1000, false).reset_credits.expect("asked");
        assert!(resets.unavailable.is_some() && resets.error.is_none());
        let failed = Some(ResetCredits {
            reading: None,
            error: Some(crate::claude_usage::RESETS.status.into()),
            unavailable: None,
        });
        let row = run(&mut service, 2000, true);
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(row.reset_credits, failed);
        let row = service.poll(1000 + FRESH_MS, false, &[]).remove(0);
        assert_eq!(row.reset_credits, failed);
    }

    /// An expired sign-in asks nothing and starts Claude Code once, whose
    /// answer reaches no row; once it renewed the sign-in, the new token is
    /// proven and the usage asked. Until then the row says it expired.
    #[test]
    fn an_expired_claude_sign_in_is_renewed_by_claude_code_whose_answer_is_not_used() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        use crate::claude_usage::{SOURCE, WORDS};
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let credentials_file = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
        fs::write(
            &credentials_file,
            credentials(Some(ACCOUNT), 1_000_000_000_000),
        )
        .unwrap();
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        code.renews_to(Some(renewed(Some(ACCOUNT))));
        *anthropic.0.token.lock().unwrap() = RENEWED.into();
        service.poll(1000, false, &[]);
        let row = settled(&mut service, 1000);
        assert_eq!(row.status.unusable, Some(Unusable::Expired), "{row:?}");
        assert_eq!(row.status.unavailable.as_deref(), Some(WORDS.expired));
        service.service.settle();
        assert_eq!(code.started(), 1, "the renewal starts at once");
        assert!(anthropic.asked().is_empty());
        let row = run(&mut service, 1000, false);
        assert!(row.status.live, "{row:?}");
        assert_eq!(row.source, SOURCE);
        // The web answer's 12 %, never Claude Code's 6 %.
        assert_eq!(
            row.own(WindowKind::Session).map(|w| w.used_percent),
            Some(12.0)
        );
        assert_eq!(anthropic.asked(), ["profile", "usage"]);
        assert_eq!(code.started(), 1);
    }

    /// A start of Claude Code that does not renew the sign-in is not
    /// repeated for 30 minutes, then an hour, also on `u`, until the
    /// credentials file changes; the row says so, with the reading before,
    /// once that is no longer live.
    #[test]
    fn a_renewal_that_did_not_renew_waits_doubling_until_the_credentials_change() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        use crate::claude_usage::NOT_RENEWED;
        const MIN: u64 = 60_000;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let credentials_file = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
        let (wall, at) = moving!(claude_clock);
        let (mut service, anthropic, code) = claude_web_on(temp.path(), &home, wall);
        service.moves = Some(at);
        let first = run(&mut service, 1000, false);
        assert!(first.status.live);
        crate::providers::rewrite(
            &credentials_file,
            &credentials(Some(ACCOUNT), 1_000_000_000_000),
        );
        let row = run(&mut service, 1000 + FRESH_MS, false);
        assert_eq!(code.started(), 1);
        assert_eq!(row.status.unusable, Some(Unusable::Expired), "{row:?}");
        assert_eq!(row.note.as_deref(), Some(NOT_RENEWED));
        assert_eq!(
            row.observed_at_ms, first.observed_at_ms,
            "the reading before"
        );
        let held = 1000 + FRESH_MS;
        run(&mut service, held + 1, true);
        run(&mut service, held + 30 * MIN - 1, false);
        assert_eq!(code.started(), 1);
        // The sign-in is read again, still expired, and renewed again.
        run(&mut service, held + 30 * MIN, false);
        assert_eq!(code.started(), 2);
        let looked = held + 30 * MIN + 58 * MIN;
        run(&mut service, looked, true);
        assert_eq!(code.started(), 2, "the second waits an hour");
        // Claude Code renewed it by itself: asked within a minute.
        crate::providers::rewrite(&credentials_file, &renewed(Some(ACCOUNT)));
        *anthropic.0.token.lock().unwrap() = RENEWED.into();
        assert!(!run(&mut service, looked + MIN - 1, false).status.live);
        let row = run(&mut service, looked + MIN, false);
        assert!(row.status.live, "{row:?}");
        assert_eq!(code.started(), 2);
        assert_eq!(anthropic.asked(), ["profile", "usage", "profile", "usage"]);
    }

    /// A token the service rejects is renewed as an expired one is.
    #[test]
    fn a_rejected_claude_token_is_renewed_once() {
        use crate::claude_sign_in::tests::ACCOUNT;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        anthropic.then_usage([Err(HttpError::status(401))]);
        code.renews_to(Some(renewed(Some(ACCOUNT))));
        let row = run(&mut service, 1000, false);
        assert!(row.status.live, "{row:?}");
        assert_eq!(code.started(), 1);
        assert_eq!(anthropic.asked(), ["profile", "usage", "profile", "usage"]);
    }

    /// A home found only from a running process may be another program's
    /// scratch folder: no program is started in it for its usage, in a pass
    /// or on `u`, and its row says how to have it asked. Named, the same
    /// homes start theirs.
    #[test]
    fn no_program_is_started_in_a_home_found_only_from_a_process() {
        use crate::claude_sign_in::{CREDENTIALS_FILE, tests::ACCOUNT};
        for origin in [Origin::Process, Origin::Named] {
            let temp = TempDir::new().unwrap();
            let claude = Home {
                origin,
                ..claude_home(temp.path(), ACCOUNT)
            };
            // Without a sign-in TTAM reads, only Claude Code could answer.
            fs::remove_file(claude.path.join(CREDENTIALS_FILE)).unwrap();
            let codex = Home {
                origin,
                ..home(temp.path(), "codex-run")
            };
            sign_in(&codex.path, "synthetic-a");
            let started: Arc<PerProvider<AtomicU64>> = Arc::default();
            let lines: Lines = {
                let started = Arc::clone(&started);
                Arc::new(move |provider, _: &Home| {
                    started[provider].fetch_add(1, Ordering::SeqCst);
                    Vec::new()
                })
            };
            let mut service = Live {
                service: LiveUsageService::scripted(
                    Some(temp.path().into()),
                    PerProvider::claude_codex(vec![claude], vec![codex]),
                    &PerProvider::default(),
                    lines,
                    claude_clock,
                    |_| Box::new(crate::token_usage::tests::Offline),
                ),
                sign_ins: SignIns::new(Some(temp.path().into()), None),
                admission: Admission::AtOnce,
                wall: claude_clock,
                late: 0,
                moves: None,
                working: None,
            };
            for (at_ms, u) in [(1000, false), (2000, true)] {
                service.poll(at_ms, u, &[]);
                service.service.settle();
                let rows = service.poll(at_ms, false, &[]);
                for provider in [Provider::Claude, Provider::Codex] {
                    let started = started[provider].load(Ordering::SeqCst);
                    assert_eq!(started > 0, origin == Origin::Named, "{provider:?}");
                    if origin == Origin::Process {
                        // Not asked is no failure: the note says how to ask.
                        let row = rows.iter().find(|row| row.provider == provider).unwrap();
                        assert_eq!(
                            (row.status.error.as_deref(), row.note.clone()),
                            (None, Some(found_only(provider))),
                            "{row:?}"
                        );
                    }
                }
            }
        }
    }

    /// A found Claude home is asked only with its saved sign-in. One the
    /// service rejects shows as expired, with no Claude Code started to
    /// renew it, until the agent that uses the home renews it. Without one
    /// TTAM may use it is not asked and says how to have it asked, until one
    /// appears. A service that cannot be reached keeps its error and is
    /// asked again, never read through Claude Code.
    #[test]
    fn a_found_claude_home_is_asked_only_by_ttams_own_request() {
        use crate::claude_sign_in::{CREDENTIALS_FILE, tests::ACCOUNT};
        use crate::claude_usage::{SOURCE, WORDS};
        let found = |temp: &TempDir| Home {
            origin: Origin::Process,
            ..claude_home(temp.path(), ACCOUNT)
        };
        let temp = TempDir::new().unwrap();
        let home = found(&temp);
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        anthropic.then_usage([Err(HttpError::status(401))]);
        let row = run(&mut service, 1000, false);
        assert_eq!(
            (row.status.unusable, row.status.error.as_deref()),
            (Some(Unusable::Expired), None),
            "{row:?}"
        );
        fs::write(home.path.join(CREDENTIALS_FILE), renewed(Some(ACCOUNT))).unwrap();
        *anthropic.0.token.lock().unwrap() = RENEWED.into();
        let row = run(&mut service, 2000, true);
        assert!(row.status.live && row.source == SOURCE, "{row:?}");
        assert_eq!(code.started(), 0);

        let temp = TempDir::new().unwrap();
        let home = found(&temp);
        let credentials = home.path.join(CREDENTIALS_FILE);
        let saved = fs::read(&credentials).unwrap();
        fs::remove_file(&credentials).unwrap();
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        let row = run(&mut service, 1000, true);
        assert_eq!(
            (row.status.error.as_deref(), row.note.clone()),
            (None, Some(found_only(Provider::Claude))),
            "{row:?}"
        );
        assert!(anthropic.asked().is_empty());
        fs::write(&credentials, saved).unwrap();
        let row = run(&mut service, 2000, false);
        assert!(row.status.live && row.source == SOURCE, "{row:?}");
        assert_eq!(code.started(), 0);

        let temp = TempDir::new().unwrap();
        let home = found(&temp);
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        anthropic.then_profile((0..3).map(|_| Err(HttpError::Unreachable)));
        for at_ms in [1000, 2000, 3000] {
            let row = run(&mut service, at_ms, true);
            assert_eq!(row.status.error.as_deref(), Some(WORDS.unreachable));
        }
        let row = run(&mut service, 4000, true);
        assert!(row.status.live && row.source == SOURCE, "{row:?}");
        assert_eq!(code.started(), 0);
    }

    /// A found Claude home with TTAM's own requests off has no route left:
    /// Claude Code may not start there, so it is asked nothing, and its row
    /// says how to have it asked.
    #[test]
    fn a_found_claude_home_with_requests_off_is_asked_nothing() {
        use crate::claude_sign_in::tests::ACCOUNT;
        let temp = TempDir::new().unwrap();
        let home = Home {
            origin: Origin::Process,
            ..claude_home(temp.path(), ACCOUNT)
        };
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        // `[claude] requests = false`: no Claude sign-in is read.
        service.service.claude = None;
        service.service.slots[0].routed = false;
        let row = run(&mut service, 1000, true);
        assert_eq!(
            (row.status.error.as_deref(), row.note.clone()),
            (None, Some(found_only(Provider::Claude))),
            "{row:?}"
        );
        assert!(anthropic.asked().is_empty());
        assert_eq!(code.started(), 0);
    }

    /// With provider programs off, a Claude home is asked by its usage
    /// service alone: an expired sign-in shows as expired with no Claude
    /// Code started to renew it, and a home without a sign-in TTAM may use
    /// is not asked and says why.
    #[test]
    fn with_programs_off_a_claude_home_is_asked_by_its_usage_service_alone() {
        use crate::claude_sign_in::{CREDENTIALS_FILE, tests::ACCOUNT};
        // `[claude] programs = false`, with the home added after the start.
        let made = |user: &Path, home: &Home| {
            let mut queries = PerProvider::<LiveQuery>::default();
            queries[Provider::Claude].programs = false;
            let (mut service, anthropic, code) =
                claude_web_queried(user, PerProvider::default(), &queries, claude_clock);
            service.set_homes(Provider::Claude, std::slice::from_ref(home));
            (service, anthropic, code)
        };
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = made(temp.path(), &home);
        anthropic.then_usage([Err(HttpError::status(401))]);
        let row = run(&mut service, 1000, false);
        assert_eq!(
            (row.status.unusable, row.status.unavailable.as_deref()),
            (
                Some(Unusable::Expired),
                Some(
                    "Sign-in expired: the Claude Code that uses this home renews it. TTAM starts none: provider programs are turned off."
                )
            ),
            "{row:?}"
        );
        assert_eq!(code.started(), 0);

        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        fs::remove_file(home.path.join(CREDENTIALS_FILE)).unwrap();
        let (mut service, anthropic, code) = made(temp.path(), &home);
        let row = run(&mut service, 1000, true);
        assert_eq!(
            (row.status.error.as_deref(), row.note.as_deref()),
            (
                None,
                Some("Claude Code is not started: provider programs are turned off.")
            ),
            "{row:?}"
        );
        assert!(anthropic.asked().is_empty());
        assert_eq!(code.started(), 0);
    }

    /// Three attempts in a row that cannot reach the service read the home
    /// through Claude Code, at once; every 30 minutes the service is tried
    /// instead, and an answer returns the home to it. Fewer, or an answer
    /// between, or another sign-in, keep it asking the service.
    #[test]
    fn a_claude_service_that_cannot_be_reached_three_times_is_read_through_claude_code() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, account_file};
        use crate::claude_usage::SOURCE;
        const MIN: u64 = 60_000;
        let unreachable = || Err(HttpError::Unreachable);
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        anthropic.then_profile([unreachable(), unreachable(), unreachable()]);
        for at in [1000, 2000] {
            let row = run(&mut service, at, true);
            assert_eq!(
                row.status.error.as_deref(),
                Some(crate::claude_usage::WORDS.unreachable)
            );
        }
        assert_eq!(code.started(), 0);
        let row = run(&mut service, 3000, true);
        assert_eq!(code.started(), 1, "Claude Code at once");
        assert!(
            row.status.live && row.source == CLAUDE_LIVE_SOURCE,
            "{row:?}"
        );
        // Each request by its route: the resets, which each attempt asked
        // with the usage, wait their own interval, and `u` was answered.
        let routes = |anthropic: &Service| {
            ["profile", "usage", "resets"].map(|route| anthropic.count(route))
        };
        assert_eq!(routes(&anthropic), [3, 0, 0]);
        run(&mut service, 3000 + FRESH_MS - 1, false);
        assert_eq!(code.started(), 1);
        run(&mut service, 3000 + FRESH_MS, false);
        assert_eq!(code.started(), 2);
        assert_eq!(routes(&anthropic), [3, 0, 0]);
        // The service again after 30 minutes, which answers: one request of
        // the home to its usage endpoint, never the resets beside it.
        let row = run(&mut service, 3000 + 30 * MIN, false);
        assert_eq!(routes(&anthropic), [4, 1, 0]);
        assert!(row.status.live && row.source == SOURCE, "{row:?}");
        run(&mut service, 3000 + 30 * MIN + FRESH_MS, false);
        assert_eq!(code.started(), 2);
        assert_eq!(routes(&anthropic), [4, 2, 0]);

        // Two, an answer, two more, a switch, two more: never three in a row.
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        anthropic.then_profile([unreachable(), unreachable()]);
        let mut at = 1000;
        let mut step = |service: &mut Live| {
            at += 1000;
            run(service, at, true)
        };
        step(&mut service);
        step(&mut service);
        assert!(step(&mut service).status.live);
        anthropic.then_usage([unreachable(), unreachable()]);
        step(&mut service);
        step(&mut service);
        fs::write(
            home.path.join(".claude.json"),
            account_file("00000000-0000-4000-8000-00000000c1a1", ORGANIZATION, false),
        )
        .unwrap();
        service.sign_ins.forget(Provider::Claude, &home);
        *anthropic.0.owner.lock().unwrap() = (
            "00000000-0000-4000-8000-00000000c1a1".into(),
            ORGANIZATION.into(),
        );
        anthropic.then_profile([unreachable(), unreachable()]);
        step(&mut service);
        step(&mut service);
        step(&mut service);
        assert_eq!(code.started(), 0);
    }

    /// `ttam usage` and the other one-shot passes: an expired sign-in is
    /// renewed and then asked, and a service that cannot be reached once is
    /// read through Claude Code in the time left.
    #[test]
    fn a_one_shot_pass_renews_then_asks_and_reads_an_unreachable_home_through_claude_code() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        use crate::claude_usage::SOURCE;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let credentials_file = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
        fs::write(
            &credentials_file,
            credentials(Some(ACCOUNT), 1_000_000_000_000),
        )
        .unwrap();
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        code.renews_to(Some(renewed(Some(ACCOUNT))));
        *anthropic.0.token.lock().unwrap() = RENEWED.into();
        let began = Instant::now();
        let rows = service.finish(&[]);
        assert!(began.elapsed() < ONE_SHOT_WAIT);
        assert!(rows[0].status.live && rows[0].source == SOURCE, "{rows:?}");
        assert_eq!((code.started(), anthropic.asked().len()), (1, 2));

        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        anthropic.then_profile([Err(HttpError::Unreachable)]);
        let rows = service.finish(&[]);
        assert!(
            rows[0].status.live && rows[0].source == CLAUDE_LIVE_SOURCE,
            "{rows:?}"
        );
        assert_eq!(code.started(), 1);
        assert_eq!(anthropic.count("profile"), 1);
    }

    /// Claude Code's answer for a home read through it because the service
    /// cannot be reached is shown only while the sign-in is the one the
    /// row's account was proven for: credentials replaced by another token,
    /// before the start or while it runs, show nothing of its answer.
    #[test]
    fn claude_codes_answer_without_the_service_is_shown_only_for_the_token_proven() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        use crate::claude_usage::UNTIED;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let credentials_file = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
        // Credentials that name no account: only the proof ties the token.
        let proven = credentials(None, 4_000_000_000_000);
        crate::providers::rewrite(&credentials_file, &proven);
        let anthropic = Service::default();
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // Credentials Claude Code saves before it answers.
        let saves = Arc::new(std::sync::Mutex::new(None::<String>));
        let lines: Lines = {
            let (started, saves, file) = (
                Arc::clone(&started),
                Arc::clone(&saves),
                credentials_file.clone(),
            );
            Arc::new(move |_, _: &Home| {
                started.fetch_add(1, Ordering::SeqCst);
                if let Some(saved) = saves.lock().unwrap().take() {
                    crate::providers::rewrite(&file, &saved);
                }
                // Claude Code answers for whoever its token is.
                let used = if fs::read_to_string(&file).unwrap().contains(RENEWED) {
                    50
                } else {
                    6
                };
                vec![
                    claude_usage_lines(Provider::Claude, &home_of(&file))[0].clone(),
                    format!(
                        r#"{{"type":"control_response","response":{{"subtype":"success","request_id":"usage","response":{{"rate_limits_available":true,"rate_limits":{{"five_hour":{{"utilization":{used}}}}}}}}}}}"#
                    ),
                ]
            })
        };
        fn home_of(file: &Path) -> Home {
            Home {
                label: String::new(),
                path: file.parent().unwrap().into(),
                origin: crate::model::Origin::Sibling,
            }
        }
        let used = |row: &AccountUsage| row.own(WindowKind::Session).map(|w| w.used_percent);
        let (wall, at) = moving!(claude_clock);
        let mut service = claude_service_on(temp.path(), &home, anthropic.clone(), lines, wall);
        service.moves = Some(at);
        assert!(run(&mut service, 1000, false).status.live);
        anthropic.then_usage(std::iter::repeat_with(|| Err(HttpError::Unreachable)).take(3));
        run(&mut service, 2000, true);
        run(&mut service, 3000, true);
        let row = run(&mut service, 4000, true);
        assert!(
            row.status.live && row.source == CLAUDE_LIVE_SOURCE,
            "{row:?}"
        );
        assert_eq!((used(&row), started.load(Ordering::SeqCst)), (Some(6.0), 1));
        // Only the credentials change: the account file names the same
        // account, and no check sees another sign-in.
        crate::providers::rewrite(&credentials_file, &renewed(None));
        let row = run(&mut service, 4000 + FRESH_MS, false);
        assert_eq!(row.status.error.as_deref(), Some(UNTIED));
        assert!(!row.status.live, "{row:?}");
        assert_eq!((used(&row), started.load(Ordering::SeqCst)), (Some(6.0), 1));
        // Claude Code replaces the proven token while it runs.
        crate::providers::rewrite(&credentials_file, &proven);
        *saves.lock().unwrap() = Some(renewed(None));
        let row = run(&mut service, 4000 + 2 * FRESH_MS, false);
        assert_eq!(started.load(Ordering::SeqCst), 2);
        assert_eq!(row.status.error.as_deref(), Some(UNTIED));
        assert_eq!(used(&row), Some(6.0), "{row:?}");
    }

    /// A Claude sign-in in the macOS keychain has no stamp: Claude Code's
    /// answer without the service is taken only where a read of the item
    /// once it answered finds the token of the account read before it
    /// started. Another account's item, or a read the keychain does not
    /// give, takes nothing of the answer.
    #[cfg(unix)]
    #[test]
    fn claude_codes_answer_is_taken_only_while_the_keychain_holds_the_token_checked() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        let other = "00000000-0000-4000-8000-00000000c1a1";
        let temp = TempDir::new().unwrap();
        let tool = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let secret = tool.path().join("secret");
        let refuse = tool.path().join("refuse");
        fs::write(&secret, credentials(Some(ACCOUNT), 4_000_000_000_000)).unwrap();
        let keychain = crate::keychain::tests::standing_in(
            tool.path(),
            &format!(
                "[ -e '{}' ] && exit 36; attributes \"$login\"; printf 'password: \"' >&2; /bin/cat '{}' >&2; printf '\"\\n' >&2",
                refuse.display(),
                secret.display()
            ),
            Duration::from_secs(5),
        );
        let anthropic = Service::default();
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // What Claude Code does to the keychain item before it answers.
        let then = Arc::new(std::sync::Mutex::new(None::<Box<dyn FnOnce() + Send>>));
        let lines: Lines = {
            let (started, then, secret) = (Arc::clone(&started), Arc::clone(&then), secret.clone());
            Arc::new(move |provider, home: &Home| {
                started.fetch_add(1, Ordering::SeqCst);
                if let Some(then) = then.lock().unwrap().take() {
                    then();
                }
                // Claude Code answers for whoever its item is.
                let used = if fs::read_to_string(&secret).unwrap().contains(RENEWED) {
                    50
                } else {
                    6
                };
                vec![
                    claude_usage_lines(provider, home)[0].clone(),
                    format!(
                        r#"{{"type":"control_response","response":{{"subtype":"success","request_id":"usage","response":{{"rate_limits_available":true,"rate_limits":{{"five_hour":{{"utilization":{used}}}}}}}}}}}"#
                    ),
                ]
            })
        };
        let used = |row: &AccountUsage| row.own(WindowKind::Session).map(|w| w.used_percent);
        let (wall, at) = moving!(claude_clock);
        let mut service = claude_service_on(temp.path(), &home, anthropic.clone(), lines, wall);
        service.sign_ins =
            SignIns::new(Some(temp.path().into()), None).with_keychain(keychain, "synthetic");
        service.moves = Some(at);
        assert!(run(&mut service, 1000, false).status.live);
        anthropic.then_usage(std::iter::repeat_with(|| Err(HttpError::Unreachable)).take(3));
        run(&mut service, 2000, true);
        run(&mut service, 3000, true);
        let row = run(&mut service, 4000, true);
        assert!(
            row.status.live && row.source == CLAUDE_LIVE_SOURCE,
            "{row:?}"
        );
        assert_eq!((used(&row), started.load(Ordering::SeqCst)), (Some(6.0), 1));
        // The item switches to another account while Claude Code runs; the
        // account file still names the account checked.
        *then.lock().unwrap() = Some(Box::new({
            let secret = secret.clone();
            move || fs::write(&secret, renewed(Some(other))).unwrap()
        }));
        let row = run(&mut service, 4000 + FRESH_MS, false);
        assert_eq!(started.load(Ordering::SeqCst), 2);
        assert!(!row.status.live, "{row:?}");
        assert_eq!(used(&row), Some(6.0), "{row:?}");
        // The read after the answer is not given.
        fs::write(&secret, credentials(Some(ACCOUNT), 4_000_000_000_000)).unwrap();
        *then.lock().unwrap() = Some(Box::new({
            let refuse = refuse.clone();
            move || fs::write(&refuse, "").unwrap()
        }));
        let row = run(&mut service, 4000 + 2 * FRESH_MS, false);
        assert_eq!(started.load(Ordering::SeqCst), 3);
        assert!(!row.status.live, "{row:?}");
        // Nor is Claude Code started again for the item in this run.
        fs::remove_file(&refuse).unwrap();
        let row = run(&mut service, 4000 + 3 * FRESH_MS, false);
        assert_eq!(started.load(Ordering::SeqCst), 3, "{row:?}");
        assert_eq!(used(&row), Some(6.0), "{row:?}");
    }

    /// A start of Claude Code after a rejected token that saves that same
    /// token again did not renew it: the home waits, and neither the
    /// service nor Claude Code is asked again at once.
    #[test]
    fn a_renewal_that_saves_the_rejected_token_again_did_not_renew() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        anthropic.then_usage(std::iter::repeat_with(|| Err(HttpError::status(401))).take(3));
        // The same token, saved with a later expiry.
        code.renews_to(Some(credentials(Some(ACCOUNT), 4_100_000_000_000)));
        let row = run(&mut service, 1000, false);
        assert_eq!(row.status.unusable, Some(Unusable::Expired), "{row:?}");
        assert_eq!((code.started(), usage_asks(&anthropic)), (1, 1));
        run(&mut service, 1000 + CADENCE_MS, true);
        assert_eq!((code.started(), usage_asks(&anthropic)), (1, 1));
    }

    /// A sign-in that another Claude Code renewed while the renewal waited
    /// for its turn starts nothing: the new token is proven and asked with.
    #[test]
    fn a_sign_in_renewed_while_its_renewal_waited_starts_no_claude_code() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let credentials_file = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
        fs::write(
            &credentials_file,
            credentials(Some(ACCOUNT), 1_000_000_000_000),
        )
        .unwrap();
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        service.poll(1000, false, &[]);
        service.service.settle();
        fs::write(&credentials_file, renewed(Some(ACCOUNT))).unwrap();
        *anthropic.0.token.lock().unwrap() = RENEWED.into();
        let row = run(&mut service, 1000, false);
        assert!(row.status.live, "{row:?}");
        assert_eq!(code.started(), 0);
        assert_eq!(anthropic.asked(), ["profile", "usage"]);
    }

    /// What a test's Claude Code does to the home's credentials file while
    /// it runs.
    type Act = fn(&Path);

    /// A service for the Claude home `home` of `user`, whose Claude Code
    /// does the next of `acts` to the credentials file at each start while
    /// there are any, and answers 50 % from such a start, 6 % from any
    /// other. With the usage service and how often Claude Code started.
    fn claude_acting(
        user: &Path,
        home: &Home,
        acts: Vec<Act>,
    ) -> (Live, Service, Arc<std::sync::atomic::AtomicUsize>) {
        let anthropic = Service::default();
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let acts = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(
            acts,
        )));
        let lines: Lines = {
            let started = Arc::clone(&started);
            Arc::new(move |provider, home: &Home| {
                started.fetch_add(1, Ordering::SeqCst);
                let act = acts.lock().unwrap().pop_front();
                let used = match act {
                    Some(act) => {
                        act(&home.path.join(crate::claude_sign_in::CREDENTIALS_FILE));
                        50
                    }
                    None => 6,
                };
                vec![
                    claude_usage_lines(provider, home)[0].clone(),
                    format!(
                        r#"{{"type":"control_response","response":{{"subtype":"success","request_id":"usage","response":{{"rate_limits_available":true,"rate_limits":{{"five_hour":{{"utilization":{used}}}}}}}}}}}"#
                    ),
                ]
            })
        };
        let service = claude_service_with(user, home, anthropic.clone(), lines);
        (service, anthropic, started)
    }

    /// Claude Code's answer is taken only where the credentials file did not
    /// appear, go or change while it ran, also when it changed back: in
    /// child mode for a service that cannot be reached, and for a home that
    /// may not use its sign-in. Nothing of such an answer is shown, and the
    /// home is asked again at once against what the files hold then.
    #[test]
    fn claude_codes_answer_is_taken_only_where_the_credentials_did_not_change_while_it_ran() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        use crate::claude_usage::{SOURCE, UNTIED};
        let used = |row: &AccountUsage| row.own(WindowKind::Session).map(|w| w.used_percent);
        let change: Act = |file| crate::providers::rewrite(file, &renewed(Some(ACCOUNT)));
        let back: Act = |file| {
            let was = fs::read(file).unwrap();
            std::thread::sleep(Duration::from_millis(20));
            fs::write(file, r#"{"mcpOAuth":{"synthetic":{}}}"#).unwrap();
            std::thread::sleep(Duration::from_millis(20));
            fs::write(file, was).unwrap();
        };
        let gone: Act = |file| fs::remove_file(file).unwrap();

        // Read through Claude Code because the service cannot be reached.
        for (act, starts) in [(change, 2), (back, 2), (gone, 1)] {
            let temp = TempDir::new().unwrap();
            let home = claude_home(temp.path(), ACCOUNT);
            let (mut service, anthropic, started) = claude_acting(temp.path(), &home, vec![act]);
            anthropic.then_profile(std::iter::repeat_with(|| Err(HttpError::Unreachable)).take(3));
            run(&mut service, 1000, true);
            run(&mut service, 2000, true);
            let row = run(&mut service, 3000, true);
            assert_eq!(started.load(Ordering::SeqCst), starts, "{row:?}");
            match starts {
                2 => assert!(row.status.live && used(&row) == Some(6.0), "{row:?}"),
                _ => {
                    assert_eq!(row.status.error.as_deref(), Some(UNTIED), "{row:?}");
                    assert_eq!(used(&row), None);
                }
            }
        }

        // Where every run writes the file, the second answer in a row that
        // is not taken waits for the home's next turn, and the row says why.
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, started) =
            claude_acting(temp.path(), &home, vec![change, back, change, back]);
        anthropic.then_profile(std::iter::repeat_with(|| Err(HttpError::Unreachable)).take(3));
        run(&mut service, 1000, true);
        run(&mut service, 2000, true);
        let row = run(&mut service, 3000, true);
        assert_eq!(started.load(Ordering::SeqCst), 2, "{row:?}");
        assert_eq!(row.status.error.as_deref(), Some(CHANGED), "{row:?}");
        assert!(!row.status.live && used(&row).is_none(), "{row:?}");

        // A home that may not use its saved sign-in: one without a sign-in,
        // and one without a credentials file, in which Claude Code saves a
        // sign-in that is then proven and asked with.
        let unusable: Act =
            |file| crate::providers::rewrite(file, r#"{"mcpOAuth":{"synthetic":{}}}"#);
        let appear: Act =
            |file| fs::write(file, credentials(Some(ACCOUNT), 4_000_000_000_000)).unwrap();
        for (act, file_there) in [
            (unusable, true),
            (back, true),
            (gone, true),
            (appear, false),
        ] {
            let temp = TempDir::new().unwrap();
            let home = claude_home(temp.path(), ACCOUNT);
            let file = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
            if file_there {
                crate::providers::rewrite(&file, r#"{"mcpOAuth":{}}"#);
            } else {
                fs::remove_file(&file).unwrap();
            }
            let (mut service, anthropic, started) = claude_acting(temp.path(), &home, vec![act]);
            let row = run(&mut service, 1000, false);
            assert!(row.status.live, "{row:?}");
            if file_there {
                assert_eq!(started.load(Ordering::SeqCst), 2, "{row:?}");
                assert_eq!(used(&row), Some(6.0), "{row:?}");
            } else {
                assert_eq!(started.load(Ordering::SeqCst), 1, "{row:?}");
                assert_eq!(row.source, SOURCE);
                assert_eq!(anthropic.asked(), ["profile", "usage"]);
            }
        }
    }

    /// A renewal queued for one token starts no Claude Code once the
    /// credentials file names another account than the account file, is
    /// gone, or cannot be opened: each is what a read of it shows.
    #[test]
    fn a_renewal_starts_nothing_once_the_sign_in_no_longer_holds_its_token() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials, hold};
        let other = "00000000-0000-4000-8000-00000000c1a1";
        for case in ["another account", "gone", "locked"] {
            let temp = TempDir::new().unwrap();
            let home = claude_home(temp.path(), ACCOUNT);
            let file = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
            fs::write(&file, credentials(Some(ACCOUNT), 1_000_000_000_000)).unwrap();
            let (mut service, anthropic, code) = claude_web(temp.path(), &home);
            code.renews_to(Some(renewed(Some(ACCOUNT))));
            service.poll(1000, false, &[]);
            service.service.settle();
            let _held = match case {
                "another account" => {
                    fs::write(&file, credentials(Some(other), 1_000_000_000_000)).unwrap();
                    None
                }
                "gone" => {
                    fs::remove_file(&file).unwrap();
                    None
                }
                _ => Some(hold(&file)),
            };
            // The renewal is due at once, and finds the sign-in changed.
            service.poll(1000, false, &[]);
            service.service.settle();
            service.poll_starting(1000, Starts::Nothing, &[]);
            assert_eq!(code.started(), 0, "{case}");
            assert!(service.slots[0].state.mode.renew.is_none(), "{case}");
            if case == "another account" {
                // A web attempt reads it, and asks nothing with it.
                let row = run(&mut service, 1000, false);
                assert_eq!(code.started(), 0, "{case}");
                assert!(anthropic.asked().is_empty(), "{case}");
                assert!(
                    row.status.error.is_some() && !row.status.live,
                    "{case} {row:?}"
                );
            }
        }
    }

    /// A renewal that worked during the web retry of a home read through
    /// Claude Code, because the service could not be reached, is followed
    /// by a web attempt, which proves the new token and asks with it.
    #[test]
    fn a_renewal_during_the_web_retry_of_an_unreachable_home_is_followed_by_a_web_attempt() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        use crate::claude_usage::SOURCE;
        const MIN: u64 = 60_000;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        anthropic.then_profile(std::iter::repeat_with(|| Err(HttpError::Unreachable)).take(3));
        for at in [1000, 2000, 3000] {
            run(&mut service, at, true);
        }
        assert_eq!(code.started(), 1);
        fs::write(
            home.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
            credentials(Some(ACCOUNT), 1_000_000_000_000),
        )
        .unwrap();
        // Renewed to a token whose credentials name no account: only the
        // profile ties it.
        code.renews_to(Some(renewed(None)));
        *anthropic.0.token.lock().unwrap() = RENEWED.into();
        let row = run(&mut service, 3000 + 30 * MIN, false);
        assert_eq!(code.started(), 2);
        assert!(row.status.live && row.source == SOURCE, "{row:?}");
        assert_eq!(
            ["profile", "usage"].map(|route| anthropic.count(route)),
            [4, 1]
        );
    }

    /// A credentials file that is removed takes the home out of web mode as
    /// one that cannot be used does: its web reading, no longer fresh, says
    /// why, and its proof goes, before Claude Code answers.
    #[test]
    fn a_web_reading_is_not_live_once_the_credentials_file_is_removed() {
        use crate::claude_sign_in::tests::ACCOUNT;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (wall, at) = moving!(claude_clock);
        let (mut service, _, code) = claude_web_on(temp.path(), &home, wall);
        service.moves = Some(at);
        let first = run(&mut service, 1000, false);
        assert!(first.status.live);
        fs::remove_file(home.path.join(crate::claude_sign_in::CREDENTIALS_FILE)).unwrap();
        let later = 1000 + FRESH_MS;
        let row = service.poll(later, false, &[]).remove(0);
        assert!(!row.status.live && row.status.refreshing, "{row:?}");
        assert_eq!(row.status.error.as_deref(), Some(TO_CHILD));
        assert_eq!(row.source, "cached Claude usage service");
        assert_eq!(row.observed_at_ms, first.observed_at_ms);
        assert!(service.slots[0].state.mode.proof.is_none());
        let row = settled(&mut service, later);
        assert!(
            row.status.live && row.source == CLAUDE_LIVE_SOURCE,
            "{row:?}"
        );
        assert_eq!(code.started(), 1);
    }

    /// A web reading of the account the home names is live while it is
    /// fresh, also once its credentials file is removed and `u` is pressed:
    /// a failure of TTAM's own route says nothing of its figures. It keeps
    /// its own time and source while Claude Code, asked in its place, gives
    /// no answer, and at five minutes old it is cached and says why.
    #[test]
    fn a_fresh_web_reading_stays_live_after_its_credentials_file_is_removed() {
        use crate::claude_sign_in::tests::ACCOUNT;
        use crate::claude_usage::SOURCE;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (wall, at) = moving!(claude_clock);
        let code = ClaudeCode::default();
        let started = Arc::clone(&code.started);
        let silent: Lines = Arc::new(move |_, _: &Home| {
            started.fetch_add(1, Ordering::SeqCst);
            Vec::new()
        });
        let mut service = claude_service_on(temp.path(), &home, Service::default(), silent, wall);
        service.moves = Some(at);
        let first = run(&mut service, 1000, false);
        assert!(first.status.live && first.source == SOURCE, "{first:?}");
        fs::remove_file(home.path.join(crate::claude_sign_in::CREDENTIALS_FILE)).unwrap();
        for (at_ms, force) in [(61_000, true), (1000 + FRESH_MS - 1, false)] {
            let row = run(&mut service, at_ms, force);
            assert_eq!(
                (
                    row.status.live,
                    row.source.as_str(),
                    row.observed_at_ms,
                    row.status.error.as_deref()
                ),
                (true, SOURCE, first.observed_at_ms, None),
                "at {at_ms}"
            );
        }
        assert_eq!(code.started(), 1);
        let row = run(&mut service, 1000 + FRESH_MS, false);
        assert_eq!(
            (
                row.status.live,
                row.source.as_str(),
                row.observed_at_ms,
                row.status.error.as_deref()
            ),
            (
                false,
                "cached Claude usage service",
                first.observed_at_ms,
                Some("Account server closed before the account query completed.")
            )
        );
    }

    /// A refusal of the resets alone holds the home's usage endpoint for
    /// its wait: the usage slot's web attempt waits too, also on `u`.
    #[test]
    fn a_refused_resets_request_holds_the_web_attempt_of_the_usage_too() {
        use crate::claude_sign_in::tests::ACCOUNT;
        const MIN: u64 = 60_000;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, _) = claude_web(temp.path(), &home);
        anthropic.then_profile(std::iter::repeat_with(|| Err(HttpError::Unreachable)).take(3));
        for at in [1000, 2000, 3000] {
            run(&mut service, at, true);
        }
        anthropic.then_usage([refused(429, Some(3600))]);
        let held = run(&mut service, 3000 + MIN, true).status.retry_at_ms;
        assert!(held.is_some(), "the home's row says until when it is held");
        let routes = |anthropic: &Service| {
            ["profile", "usage", "resets"].map(|route| anthropic.count(route))
        };
        assert_eq!(routes(&anthropic), [3, 0, 1]);
        // The web retry is due after 30 minutes, and waits out the hour.
        let row = run(&mut service, 3000 + 30 * MIN, false);
        assert_eq!(row.status.retry_at_ms, held);
        run(&mut service, 3000 + 31 * MIN, true);
        assert_eq!(routes(&anthropic), [3, 0, 1]);
        let row = run(&mut service, 3000 + 62 * MIN, false);
        assert_eq!(routes(&anthropic), [4, 1, 1], "{row:?}");
        assert!(row.status.live, "{row:?}");
        assert_eq!(row.status.retry_at_ms, None);
    }

    /// Claude Code asks the usage endpoint too, so a refusal of the resets
    /// alone holds a home read through it: no Claude Code starts for the
    /// wait, also on `u`, and one starts once it has passed.
    #[test]
    fn a_refused_resets_request_holds_claude_code_too() {
        use crate::claude_sign_in::tests::ACCOUNT;
        const MIN: u64 = 60_000;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        anthropic.then_profile(std::iter::repeat_with(|| Err(HttpError::Unreachable)).take(3));
        for at in [1000, 2000, 3000] {
            run(&mut service, at, true);
        }
        anthropic.then_usage([refused(429, Some(600))]);
        run(&mut service, 3000 + MIN, true);
        assert_eq!(anthropic.count("resets"), 1);
        let started = code.started();
        for minute in 2..=10 {
            run(&mut service, 3000 + minute * MIN, minute % 2 == 0);
            assert_eq!(code.started(), started, "minute {minute}");
        }
        let row = run(&mut service, 3000 + 12 * MIN, false);
        assert_eq!(code.started(), started + 1, "{row:?}");
        assert!(
            row.status.live && row.source == CLAUDE_LIVE_SOURCE,
            "{row:?}"
        );
    }

    /// A home its pass could not look at keeps the wait after a renewal that
    /// did not renew: how its credentials file looks then is no change.
    #[test]
    fn a_home_that_cannot_be_looked_at_keeps_the_wait_after_a_renewal() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        const MIN: u64 = 60_000;
        let temp = TempDir::new().unwrap();
        let share = temp.path().join("share");
        let away = temp.path().join("away");
        let home = claude_home(&share, ACCOUNT);
        fs::write(
            home.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
            credentials(Some(ACCOUNT), 1_000_000_000_000),
        )
        .unwrap();
        let (mut service, _, code) = claude_web(&share, &home);
        run(&mut service, 1000, false);
        assert_eq!(code.started(), 1, "a renewal that did not renew");
        fs::rename(&share, &away).unwrap();
        assert_eq!(
            Looks::default().presence(&home.path),
            Presence::Unknown,
            "the share is away"
        );
        service.poll(1000 + 2 * MIN, false, &[]);
        fs::rename(&away, &share).unwrap();
        run(&mut service, 1000 + 2 * MIN + 1, true);
        run(&mut service, 1000 + 30 * MIN - 1, false);
        assert_eq!(code.started(), 1);
        run(&mut service, 1000 + 30 * MIN, false);
        assert_eq!(code.started(), 2);
    }

    /// A sign-in renewed by another program while a renewal that did not
    /// renew holds the home is read by a web attempt, also in the web
    /// retry of a home read through Claude Code: no Claude Code starts.
    #[test]
    fn a_sign_in_renewed_elsewhere_during_the_wait_is_read_by_a_web_attempt() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        use crate::claude_usage::{NOT_RENEWED, SOURCE};
        const MIN: u64 = 60_000;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let credentials_file = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
        let (wall, at) = moving!(claude_clock);
        let (mut service, anthropic, code) = claude_web_on(temp.path(), &home, wall);
        service.moves = Some(at);
        anthropic.then_profile(std::iter::repeat_with(|| Err(HttpError::Unreachable)).take(3));
        for at in [1000, 2000, 3000] {
            run(&mut service, at, true);
        }
        assert_eq!(code.started(), 1);
        crate::providers::rewrite(
            &credentials_file,
            &credentials(Some(ACCOUNT), 1_000_000_000_000),
        );
        let row = run(&mut service, 3000 + 30 * MIN, false);
        assert_eq!(code.started(), 2);
        assert_eq!(row.note.as_deref(), Some(NOT_RENEWED), "{row:?}");
        crate::providers::rewrite(&credentials_file, &renewed(Some(ACCOUNT)));
        *anthropic.0.token.lock().unwrap() = RENEWED.into();
        let row = run(&mut service, 3000 + 31 * MIN, false);
        assert_eq!(code.started(), 2);
        assert!(row.status.live && row.source == SOURCE, "{row:?}");
        assert_eq!(
            ["profile", "usage"].map(|route| anthropic.count(route)),
            [4, 1]
        );
    }

    /// A renewal reads the sign-in before Claude Code starts and once it
    /// ended, and nothing else: not the account file's usage cache, which a
    /// query after a switch reads to judge an answer a renewal drops.
    #[test]
    fn a_renewal_after_a_switch_reads_only_the_sign_in() {
        use crate::account_usage::tests::opens_of;
        use crate::claude_sign_in::tests::{ORGANIZATION, account_file, credentials};
        let (first, other) = (
            "00000000-0000-4000-8000-00000000c1a0",
            "00000000-0000-4000-8000-00000000c1a1",
        );
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), first);
        let account = home.path.join(".claude.json");
        let (mut service, anthropic, _) = claude_web(temp.path(), &home);
        service.sources[Provider::Claude] =
            Some(Ok(Source::Child(mock_launcher("claude-success"))));
        assert!(run(&mut service, 1000, false).status.live);
        // A switch to another account, whose token has expired.
        crate::providers::rewrite(&account, &account_file(other, ORGANIZATION, false));
        crate::providers::rewrite(
            &home.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
            &credentials(Some(other), 1_000_000_000_000),
        );
        let later = 1000 + CADENCE_MS;
        service.poll(later, false, &[]);
        service.service.settle();
        assert!(service.slots[0].seen.is_some_and(|seen| seen.since_ms > 0));
        // How often the account file had been opened as each read of the
        // sign-in began.
        let reads = Arc::new(std::sync::Mutex::new(Vec::new()));
        let hook = {
            let (reads, account) = (Arc::clone(&reads), account.clone());
            move |_: crate::http::Cancel<'_>| reads.lock().unwrap().push(opens_of(&account))
        };
        service.claude = Some(Arc::new(
            ClaudeReader::with_hook(Box::new(anthropic.clone()), hook).on_clock(claude_clock),
        ));
        service.poll(later, false, &[]);
        assert!(service.tasks().next().is_some(), "the renewal runs");
        service.service.settle();
        let ended = opens_of(&account);
        let reads = reads.lock().unwrap().clone();
        assert_eq!(reads.len(), 2, "{reads:?}");
        assert_eq!(reads[1] - reads[0], ended - reads[1], "{reads:?} {ended}");
    }

    /// A Claude Code that could not be started says so on the row, and
    /// holds the home as a renewal that did not renew does.
    #[test]
    fn a_renewal_whose_claude_code_could_not_be_started_says_so() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        use crate::claude_usage::NOT_RENEWED;
        const MIN: u64 = 60_000;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, _, code) = claude_web(temp.path(), &home);
        let program = temp.path().join("not-a-program");
        fs::write(&program, "synthetic").unwrap();
        let unstartable = Source::Child(Launcher {
            child: Executable::Claude,
            program,
            args: Vec::new(),
            mock: None,
            inherit: Vec::new(),
        });
        let script = service.sources[Provider::Claude].replace(Ok(unstartable));
        fs::write(
            home.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
            credentials(Some(ACCOUNT), 1_000_000_000_000),
        )
        .unwrap();
        let row = run(&mut service, 1000, false);
        assert_eq!(row.status.error.as_deref(), Some(NOT_STARTED), "{row:?}");
        assert_ne!(row.note.as_deref(), Some(NOT_RENEWED), "{row:?}");
        service.sources[Provider::Claude] = script;
        run(&mut service, 1000 + 2 * MIN, true);
        run(&mut service, 1000 + 30 * MIN - 1, false);
        assert_eq!(code.started(), 0, "held");
        run(&mut service, 1000 + 30 * MIN, false);
        assert_eq!(code.started(), 1);
    }

    /// `u` asks a home's resets once: an answer of the usage and the resets
    /// together serves it, so the resets slot does not ask again on its own
    /// when the home is read through Claude Code next.
    #[test]
    fn a_combined_answer_serves_the_resets_that_u_asked_for() {
        use crate::claude_sign_in::tests::ACCOUNT;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        assert!(run(&mut service, 1000, true).reset_credits.is_some());
        anthropic.then_usage(std::iter::repeat_with(|| Err(HttpError::Unreachable)).take(3));
        // Each miss waits five minutes before the next.
        for miss in 1..=3 {
            run(&mut service, 1000 + miss * FRESH_MS, false);
        }
        assert_eq!(code.started(), 1, "read through Claude Code");
        assert_eq!(anthropic.count("resets"), 0);
    }

    /// The wait after renewals that did not renew is at most four hours,
    /// also with its share at random.
    #[test]
    fn a_renewal_wait_with_its_jitter_is_at_most_four_hours() {
        let mut mode = Mode::default();
        let waits: Vec<Duration> = (0..5)
            .map(|_| {
                mode.take(
                    Turn::NotRenewed { credentials: None },
                    at(0),
                    3,
                    JITTER_MAX,
                    true,
                );
                mode.held.as_ref().unwrap().until - at(0)
            })
            .collect();
        let minutes = |minutes: f64| Duration::from_secs_f64(minutes * 60.0);
        assert_eq!(
            waits,
            [
                minutes(36.0),
                minutes(72.0),
                minutes(144.0),
                RENEWAL_WAIT_MAX,
                RENEWAL_WAIT_MAX
            ]
        );
    }

    /// A home read by its usage service needs no Claude Code program: the
    /// launcher's error shows only on a row that needs a renewal.
    #[test]
    fn a_claude_home_read_by_its_usage_service_needs_no_claude_code_program() {
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (wall, at) = moving!(claude_clock);
        let (mut service, anthropic, code) = claude_web_on(temp.path(), &home, wall);
        service.moves = Some(at);
        const MISSING: &str = "Synthetic: the Claude Code program was not found.";
        service.sources[Provider::Claude] = Some(Err(MISSING.into()));
        let row = run(&mut service, 1000, false);
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(anthropic.asked(), ["profile", "usage"]);
        fs::write(
            home.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
            credentials(Some(ACCOUNT), 1_000_000_000_000),
        )
        .unwrap();
        let row = run(&mut service, 1000 + FRESH_MS, false);
        assert_eq!(row.status.error.as_deref(), Some(MISSING), "{row:?}");
        assert!(!row.status.live);
        assert_eq!(code.started(), 0);
    }

    /// In a one-shot pass, a usage request that cannot connect after the
    /// profile answered is a first miss, which reads the home through
    /// Claude Code in the time left; with too little time left none starts.
    #[test]
    fn a_one_shot_pass_reads_through_claude_code_after_a_miss_that_followed_an_answer() {
        use crate::claude_sign_in::tests::ACCOUNT;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        anthropic.then_usage([Err(HttpError::Unreachable)]);
        let rows = service.finish(&[]);
        assert!(
            rows[0].status.live && rows[0].source == CLAUDE_LIVE_SOURCE,
            "{rows:?}"
        );
        assert_eq!(code.started(), 1);
        assert_eq!((anthropic.count("profile"), usage_asks(&anthropic)), (1, 1));

        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        // A query's own deadline under the least a Claude Code start needs
        // stands for a pass with that little time left.
        service.timeout = CHILD_MIN - Duration::from_secs(1);
        anthropic.then_profile([Err(HttpError::Unreachable)]);
        let rows = service.finish(&[]);
        assert_eq!(
            rows[0].status.error.as_deref(),
            Some(crate::claude_usage::WORDS.unreachable)
        );
        assert_eq!(code.started(), 0);
    }

    /// In a one-shot pass a keychain read that ran out its time says so and
    /// starts no Claude Code, and the pass ends with nothing left to ask;
    /// after an item not found, Claude Code still has the time to answer.
    #[cfg(unix)]
    #[test]
    fn a_one_shot_pass_after_a_keychain_read_says_what_happened() {
        use crate::claude_sign_in::tests::ACCOUNT;
        use crate::keychain::tests::{holding, standing_in};
        let temp = TempDir::new().unwrap();
        let tool = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        let keychain = standing_in(tool.path(), "exec sleep 30", Duration::from_millis(300));
        service.sign_ins =
            SignIns::new(Some(temp.path().into()), None).with_keychain(keychain, "synthetic");
        let row = service.finish(&[]).remove(0);
        assert_eq!(row.status.unusable, Some(Unusable::NotReadHere), "{row:?}");
        assert_eq!(
            row.status.unavailable.as_deref(),
            Some(crate::token_usage::WITHHELD)
        );
        assert!(!row.status.refreshing, "{row:?}");
        assert_eq!(code.started(), 0);
        assert!(anthropic.asked().is_empty());

        let temp = TempDir::new().unwrap();
        let tool = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, _, code) = claude_web(temp.path(), &home);
        service.sign_ins = SignIns::new(Some(temp.path().into()), None)
            .with_keychain(holding(tool.path(), None), "synthetic");
        let row = service.finish(&[]).remove(0);
        assert!(
            row.status.live && row.source == CLAUDE_LIVE_SOURCE,
            "{row:?}"
        );
        assert_eq!(code.started(), 1);
    }

    /// A web reading no longer fresh says so once an attempt finds that the
    /// home may not use its sign-in, also while Claude Code waits its turn:
    /// it keeps its windows and time, cached, and the proof goes.
    #[test]
    fn a_web_reading_is_not_live_once_the_home_may_not_use_its_sign_in() {
        use crate::claude_sign_in::tests::ACCOUNT;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (wall, at) = moving!(claude_clock);
        let (mut service, _, code) = claude_web_on(temp.path(), &home, wall);
        service.moves = Some(at);
        let first = run(&mut service, 1000, false);
        assert!(first.status.live);
        assert!(service.slots[0].state.mode.proof.is_some());
        // Claude Code may find a sign-in TTAM does not know of.
        fs::write(
            home.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
            r#"{"mcpOAuth":{}}"#,
        )
        .unwrap();
        let later = 1000 + FRESH_MS;
        service.poll(later, false, &[]);
        service.service.settle();
        // No query may start: Claude Code waits.
        let row = service.poll_starting(later, Starts::Nothing, &[]).remove(0);
        assert!(!row.status.live, "{row:?}");
        assert_eq!(row.status.error.as_deref(), Some(TO_CHILD));
        assert_eq!(row.source, "cached Claude usage service");
        assert_eq!(
            (row.observed_at_ms, row.windows.len()),
            (first.observed_at_ms, first.windows.len())
        );
        assert!(service.slots[0].state.mode.proof.is_none());
        assert_eq!(code.started(), 0);
        let row = run(&mut service, later, false);
        assert!(
            row.status.live && row.source == CLAUDE_LIVE_SOURCE,
            "{row:?}"
        );
    }

    /// A home read through Claude Code has its resets asked on their own,
    /// every ten minutes beside the usage every five; a refused read of
    /// them leaves the usage row as it is.
    #[test]
    fn in_child_mode_the_resets_are_read_every_ten_minutes_and_a_refusal_leaves_the_usage() {
        use crate::claude_sign_in::tests::ACCOUNT;
        use crate::claude_usage::RESETS;
        const MIN: u64 = 60_000;
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        anthropic.then_profile(std::iter::repeat_with(|| Err(HttpError::Unreachable)).take(3));
        for at in [1000, 2000, 3000] {
            run(&mut service, at, true);
        }
        // Those attempts asked the resets with the usage: `u` asks them on
        // their own.
        assert_eq!((code.started(), anthropic.count("resets")), (1, 0));
        let first = run(&mut service, 3000 + MIN, true);
        let read = first.reset_credits.clone().unwrap().reading;
        assert!(read.is_some(), "{first:?}");
        assert_eq!((code.started(), anthropic.count("resets")), (2, 1));
        for minute in 2..11 {
            run(&mut service, 3000 + minute * MIN, false);
        }
        assert_eq!((code.started(), anthropic.count("resets")), (3, 1));
        anthropic.then_usage([refused(429, None)]);
        let row = run(&mut service, 3000 + 11 * MIN, false);
        assert_eq!((code.started(), anthropic.count("resets")), (4, 2));
        assert!(
            row.status.live && row.status.error.is_none() && row.source == CLAUDE_LIVE_SOURCE,
            "{row:?}"
        );
        let resets = row.reset_credits.expect("asked");
        assert_eq!(resets.reading, read);
        assert!(
            resets
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with(RESETS.rate_limit)),
            "{resets:?}"
        );
    }

    /// An answer of the sign-in before a switch, taken after it, does not
    /// count as the new sign-in's resets check: read through Claude Code,
    /// the new one has its resets asked as soon as Claude Code answered.
    #[test]
    fn an_answer_of_the_sign_in_before_does_not_put_off_the_resets_of_the_next() {
        use crate::claude_sign_in::tests::{ORGANIZATION, account_file, credentials};
        let other = "00000000-0000-4000-8000-00000000c1a1";
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), crate::claude_sign_in::tests::ACCOUNT);
        let (mut service, anthropic, _) = claude_web(temp.path(), &home);
        assert!(run(&mut service, 1000, false).status.live);
        // The usage and resets of the account before, asked together.
        service.poll(2000, true, &[]);
        service.service.settle();
        fs::write(
            home.path.join(".claude.json"),
            account_file(other, ORGANIZATION, false),
        )
        .unwrap();
        fs::write(
            home.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
            credentials(Some(other), 4_000_000_000_000),
        )
        .unwrap();
        service.sign_ins.forget(Provider::Claude, &home);
        service.poll_starting(3000, Starts::Nothing, &[]);
        // The new account is read through Claude Code, its resets on their
        // own.
        service.slots[0].state.mode.child = Some(ChildMode::Unreachable {
            web_at: at(3_600_000),
        });
        assert_eq!(anthropic.count("resets"), 0);
        run(&mut service, 4000, false);
        assert_eq!(anthropic.count("resets"), 1);
    }

    /// Asserts that `row` shows no account by the home's own settings, and
    /// nothing else, as the passive reader's row does.
    fn assert_overridden(row: &AccountUsage) {
        assert_eq!(row.status.unusable, Some(Unusable::Overridden), "{row:?}");
        assert!(
            row.status
                .unavailable
                .as_deref()
                .is_some_and(|why| why.contains("ANTHROPIC_AUTH_TOKEN")),
            "{row:?}"
        );
        assert!(
            !row.status.live
                && !row.status.refreshing
                && row.status.error.is_none()
                && row.note.is_none()
                && row.plan.is_none()
                && row.windows.is_empty()
                && row.reset_credits.is_none(),
            "{row:?}"
        );
        let json = serde_json::to_string(row).unwrap();
        assert!(!json.contains(crate::claude_settings::tests::HIDDEN));
    }

    /// Whatever is saved in a Claude home whose own settings hand Claude
    /// Code another sign-in, and however it may be asked, nothing saved is
    /// read, the service is not asked and Claude Code is not started, also
    /// to renew and on `u`. Without the settings the home is asked as ever.
    #[test]
    fn a_claude_home_its_own_settings_override_reads_asks_and_starts_nothing() {
        use crate::claude_settings::tests::{gateway, save};
        use crate::claude_sign_in::tests::{ACCOUNT, credentials};
        let programs_off = || {
            let mut queries = PerProvider::<LiveQuery>::default();
            queries[Provider::Claude].programs = false;
            queries
        };
        let on = PerProvider::<LiveQuery>::default;
        for (case, saved, origin, queries) in [
            ("valid", Some(4_000_000_000_000), Origin::Named, on()),
            ("expired", Some(1), Origin::Named, on()),
            ("none", None, Origin::Named, on()),
            ("found", None, Origin::Process, on()),
            ("off", None, Origin::Named, programs_off()),
        ] {
            let temp = TempDir::new().unwrap();
            let mut home = claude_home(temp.path(), ACCOUNT);
            home.origin = origin;
            let file = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
            match saved {
                Some(expires) => fs::write(&file, credentials(Some(ACCOUNT), expires)).unwrap(),
                None => fs::remove_file(&file).unwrap(),
            }
            save(&home.path, &gateway());
            let homes = PerProvider::claude_codex(vec![home.clone()], Vec::new());
            let (mut service, anthropic, code) =
                claude_web_queried(temp.path(), homes, &queries, claude_clock);
            for (at_ms, force) in [(1000, false), (2000, true), (3_600_000, false)] {
                assert_overridden(&run(&mut service, at_ms, force));
            }
            assert_overridden(&service.finish(&[]).remove(0));
            assert_eq!(crate::secret::tests::reads_under(&file), 0, "{case}");
            assert!(anthropic.asked().is_empty(), "{case}");
            assert_eq!(code.started(), 0, "{case}");

            save(&home.path, "{}");
            let row = run(&mut service, 3_601_000, false);
            assert_ne!(row.status.unusable, Some(Unusable::Overridden), "{case}");
            let asked = anthropic.asked().len() + code.started();
            assert_eq!(asked > 0, !matches!(case, "found" | "off"), "{case}");
        }
    }

    /// Settings written while a query is out, in a pass that goes on with
    /// the passive rows it began with, show at once: the answer is never
    /// taken and nothing else starts. Once they are gone the same account is
    /// a new sign-in, asked afresh.
    #[test]
    fn settings_that_override_a_claude_sign_in_end_its_query_and_its_reading() {
        use crate::claude_settings::tests::{gateway, save};
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), crate::claude_sign_in::tests::ACCOUNT);
        let (mut service, anthropic, code) = claude_web(temp.path(), &home);
        let mut passive = service.passive(Provider::Claude, &home);
        passive.plan = Some("Synthetic plan".into());
        passive.windows = used_at(12.0, claude_clock());
        passive.observed_at_ms = Some(claude_clock());
        let passive = [passive];
        let first = service.poll(1000, false, &passive).remove(0);
        assert!(first.status.refreshing && first.plan.is_some(), "{first:?}");
        save(&home.path, &gateway());
        assert_overridden(&service.poll(1001, false, &passive)[0]);
        service.settle();
        let asked = anthropic.asked().len();
        for at_ms in [1002, 3_600_000] {
            assert_overridden(&service.poll(at_ms, true, &passive)[0]);
            service.settle();
        }
        assert_eq!((anthropic.asked().len(), code.started()), (asked, 0));

        fs::remove_file(home.path.join("settings.json")).unwrap();
        let row = service.poll(3_600_001, false, &[]).remove(0);
        assert!(row.windows.is_empty() && row.status.refreshing, "{row:?}");
        assert!(row.sign_in.is_some() && row.sign_in != first.sign_in);
        assert!(run(&mut service, 3_600_002, false).status.live);
    }

    /// `[claude] requests = false`, or Claude's usage off: no Claude
    /// sign-in is read and nothing is asked, while the usage still is.
    #[test]
    fn switched_off_claude_resets_read_no_sign_in_and_ask_nothing() {
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), crate::claude_sign_in::tests::ACCOUNT);
        let homes = PerProvider::claude_codex(vec![home.clone()], Vec::new());
        for usage in [true, false] {
            let mut queries = PerProvider::<LiveQuery>::default();
            queries[Provider::Claude].requests = false;
            queries[Provider::Claude].enabled = usage;
            let mut service = LiveUsageService::new(None, homes.clone(), &queries);
            if usage {
                service.sources[Provider::Claude] = Some(Ok(Source::Script {
                    child: Executable::Claude,
                    lines: Arc::new(claude_usage_lines),
                    at: claude_clock,
                }));
            }
            assert!(service.claude.is_none());
            let mut service = Live {
                service,
                sign_ins: SignIns::new(Some(temp.path().into()), None),
                admission: Admission::Queued,
                wall: claude_clock,
                late: 0,
                moves: None,
                working: None,
            };
            service.set_homes(Provider::Claude, &homes[Provider::Claude]);
            service.poll(1000, true, &[]);
            let rows = service.finish(&[]);
            assert_eq!(rows.len(), usize::from(usage));
            assert!(
                rows.iter()
                    .all(|row| row.reset_credits.is_none() && row.status.live)
            );
        }
        let credentials = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
        assert_eq!(crate::secret::tests::reads_under(&credentials), 0);
    }

    #[test]
    fn an_expired_sign_in_without_an_earlier_reading_is_unavailable_and_asks_nothing() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "antigravity");
        agy_sign_in(
            &home.path,
            "ya29.synthetic-expired",
            "a@example.invalid",
            EXPIRED,
        );
        let (google, asked) = scripted(vec![summary()], false);
        let mut service = agy_service(vec![home.clone()], google);
        service.poll(1000, false, &[]);
        let rows = settle(&mut service, 1000, &[]);
        let row = &rows[0];
        assert_eq!(row.observed_at_ms, None);
        assert_eq!(row.status.unavailable.as_deref(), Some(AGY_WORDS.expired));
        assert_eq!(row.status.error, None);
        assert!(!row.status.live && row.status.unusable == Some(Unusable::Expired));
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        // `ttam usage` does not exit 3 for it, and its JSON says why.
        let report = crate::usage::UsageReport::new(
            vec![crate::model::HomeInfo::of(
                Provider::Antigravity,
                &home,
                crate::homes::Presence::There,
            )],
            rows.clone(),
            vec![],
            1000,
        );
        assert!(report.complete());
        let json = serde_json::to_value(&report).unwrap();
        crate::wire::schema_check::Schemas::load().assert_valid(
            crate::wire::schema_check::USAGE,
            None,
            &json,
        );
        let entry = &json["account_usage"][0];
        assert_eq!(entry["observed_at_ms"], serde_json::Value::Null);
        assert_eq!(entry["status"]["unavailable"], AGY_WORDS.expired);
        assert_eq!(entry["status"]["error"], serde_json::Value::Null);
        // Rechecked at the normal pace, without backoff: a check reads the
        // sign-in again a minute later, not before.
        let reads = crate::secret::tests::reads_under(&home.path);
        settle(&mut service, 1000 + CADENCE_MS - 1, &[]);
        assert_eq!(crate::secret::tests::reads_under(&home.path), reads);
        settle(&mut service, 1000 + CADENCE_MS, &[]);
        assert_eq!(crate::secret::tests::reads_under(&home.path), reads + 1);
        assert_eq!(service.slots[0].state.usage.failures, 0);
        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }

    // On Windows the default home's keyring is the Credential Manager, which
    // a test must not read.
    #[cfg(not(windows))]
    #[test]
    fn a_default_home_without_its_token_file_is_elsewhere_not_without_plan_usage() {
        let user = TempDir::new().unwrap();
        let home = home(&user.path().join(".gemini"), "antigravity-cli");
        let (google, asked) = scripted(vec![summary()], false);
        let mut service = agy_service(vec![home.clone()], google);
        service.sign_ins = SignIns::new(Some(user.path().into()), None);
        service.poll(1000, false, &[]);
        let rows = settle(&mut service, 1000, &[]);
        let row = &rows[0];
        assert_eq!(row.observed_at_ms, None);
        assert_eq!(row.status.unusable, Some(Unusable::NotReadHere), "{row:?}");
        assert_eq!(row.status.error, None);
        assert_eq!(row.status.unavailable.as_deref(), Some(AGY_WORDS.keyring));
        // The reason is what the account's line shows after "no reading:".
        let why = row.status.unavailable.as_deref().unwrap();
        assert!(!why.contains("no plan usage"), "{why}");
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        let report = crate::usage::UsageReport::new(
            vec![crate::model::HomeInfo::of(
                Provider::Antigravity,
                &home,
                crate::homes::Presence::There,
            )],
            rows.clone(),
            vec![],
            1000,
        );
        assert!(report.complete());
    }

    #[test]
    fn an_expired_sign_in_keeps_the_earlier_reading_with_its_age_neither_live_nor_failed() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "antigravity");
        agy_sign_in(
            &home.path,
            "ya29.synthetic-kept",
            "a@example.invalid",
            VALID,
        );
        let (google, asked) = scripted(vec![summary()], false);
        let mut service = agy_service(vec![home.clone()], google);
        service.poll(1000, false, &[]);
        let read = settle(&mut service, 1000, &[]).remove(0);
        // An hour later the token has expired; the account is the same.
        agy_sign_in(
            &home.path,
            "ya29.synthetic-kept",
            "a@example.invalid",
            EXPIRED,
        );
        service.late = 3_600_000;
        service.poll(2000, true, &[]);
        let rows = settle(&mut service, 2000, &[]);
        let row = &rows[0];
        assert_eq!(row.observed_at_ms, read.observed_at_ms);
        assert_eq!(scopes(row), scopes(&read));
        assert!(!row.status.live && row.status.error.is_none(), "{row:?}");
        assert!(row.status.unusable == Some(Unusable::Expired) && row.status.unavailable.is_none());
        assert_eq!(row.note.as_deref(), Some(AGY_WORDS.expired));
        assert_eq!(row.source, "cached Antigravity quota summary");
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        let report = crate::usage::UsageReport::new(
            vec![crate::model::HomeInfo::of(
                Provider::Antigravity,
                &home,
                crate::homes::Presence::There,
            )],
            rows.clone(),
            vec![],
            2000,
        );
        assert!(report.complete());
        let json = serde_json::to_value(&report).unwrap();
        crate::wire::schema_check::Schemas::load().assert_valid(
            crate::wire::schema_check::USAGE,
            None,
            &json,
        );
        let entry = &json["account_usage"][0];
        assert_eq!(entry["note"], AGY_WORDS.expired);
        assert_eq!(entry["status"]["live"], false);
        assert_eq!(entry["status"]["error"], serde_json::Value::Null);
        assert_eq!(entry["status"]["unavailable"], serde_json::Value::Null);
        assert_eq!(
            entry["observed_at_ms"],
            serde_json::json!(read.observed_at_ms)
        );
        // A launch of the CLI renews the token: the next query reads anew.
        agy_sign_in(
            &home.path,
            "ya29.synthetic-kept",
            "a@example.invalid",
            VALID,
        );
        let (google, _) = scripted(vec![summary()], false);
        service.sources[Provider::Antigravity] = Some(Ok(Source::Reader(Reader::Antigravity(
            Arc::new(QuotaReader::with_transport(Box::new(google))),
        ))));
        service.late = 0;
        service.poll(3000, true, &[]);
        let row = settle(&mut service, 3000, &[]).remove(0);
        assert!(row.status.live && row.status.unusable.is_none() && row.note.is_none());
    }

    #[test]
    fn an_answer_read_with_another_accounts_sign_in_is_not_shown_for_the_one_checked() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "antigravity");
        let (a, b) = (
            ("ya29.synthetic-aaaa", "a@example.invalid"),
            ("ya29.synthetic-bbbb", "b@example.invalid"),
        );
        agy_sign_in(&home.path, a.0, a.1, VALID);
        let (google, asked) = scripted(vec![summary(), summary()], false);
        let (mut service, before_read) = agy_service_before_read(vec![home.clone()], google);
        service.poll(1000, false, &[]);
        let read = settle(&mut service, 1000, &[]).remove(0);
        let reads = || crate::secret::tests::reads_under(&home.path);
        // Checks see A before and after; the query between them reads B,
        // once valid and once expired. Neither of B's tokens is sent: the
        // query asks only with the sign-in of the account the check saw.
        for (expiry, at) in [(VALID, 2000), (EXPIRED, 3000)] {
            let before = reads();
            let path = home.path.clone();
            before_read
                .lock()
                .unwrap()
                .push_back(Box::new(move || agy_sign_in(&path, b.0, b.1, expiry)));
            service.poll(at, true, &[]);
            wait_until("the query did not read the sign-in", || reads() > before);
            agy_sign_in(&home.path, a.0, a.1, VALID);
            let row = settle(&mut service, at, &[]).remove(0);
            // What came with B is not shown, and A's reading is no longer
            // the latest word: it is cached, with the reason.
            assert_eq!(scopes(&row), scopes(&read), "{expiry}");
            assert_eq!(row.observed_at_ms, read.observed_at_ms, "{expiry}");
            assert!(!row.status.live, "{expiry}");
            assert_eq!(row.status.error.as_deref(), Some(SIGN_IN_CHANGED));
            assert_eq!(row.source, "cached Antigravity quota summary");
            assert!(row.status.unusable.is_none(), "{expiry}");
            assert_eq!(asked.load(Ordering::SeqCst), 1, "{expiry}");
        }
        // The next query reads A again, and its answer is live.
        service.poll(4000, true, &[]);
        let row = settle(&mut service, 4000, &[]).remove(0);
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    /// Which reading a row shows after an attempt: the one from before, the
    /// attempt's own, or none.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Shows {
        Before,
        Attempt,
        Nothing,
    }

    /// An attempt of each kind, made fresh for each case. `same` is the
    /// account the row's check saw, and `other` one it did not.
    #[derive(Clone, Copy, Debug)]
    enum Kind {
        Failed,
        ProviderReading,
        ProviderSignedOut,
        ProviderUnavailable,
        AskedReading {
            same: bool,
        },
        /// A server error: says nothing of the sign-in.
        AskedFailed {
            same: bool,
        },
        /// The provider rejected the credential: a 401.
        AskedRejected {
            same: bool,
        },
        /// The sign-in changed before the request went.
        AskedUnreadable {
            same: bool,
        },
        AskedRefused {
            same: bool,
        },
        ReadExpired {
            same: bool,
        },
        ReadUnnamed {
            same: bool,
        },
        ReadUnavailable {
            same: bool,
        },
        ReadDamaged {
            same: bool,
        },
        ReadOther {
            same: bool,
        },
        Unreadable,
        Disowned,
    }

    const BEFORE_AT: u64 = 100;
    const ATTEMPT_AT: u64 = 200;

    fn reading_at(at_ms: u64, used: f64) -> Box<AccountReading> {
        let home = Home {
            label: "table".into(),
            path: PathBuf::from("synthetic-table-home"),
            origin: crate::model::Origin::Named,
        };
        let mut row = empty(Provider::Antigravity, &home);
        row.observed_at_ms = Some(at_ms);
        row.source = "live Antigravity quota summary".into();
        row.note = None;
        let mut reading = AccountReading::new(row);
        reading.observe(at_ms, used_at(used, at_ms));
        Box::new(reading)
    }

    fn attempt(kind: Kind, seen: Account, other: Account) -> Attempt {
        let account = |same: bool| if same { seen } else { other };
        // A request goes only with a sign-in that names its account: for a
        // row that names none, the one asked with is always another.
        let asked = |same: bool| match account(same) {
            Account::Named(id) => id,
            _ => match Account::of(Some("c")) {
                Account::Named(id) => id,
                _ => unreachable!(),
            },
        };
        let read = |same: bool, why| Attempt::Read {
            account: account(same),
            why,
            words: &AGY_WORDS,
        };
        match kind {
            Kind::Failed => Attempt::Failed("synthetic failure".into()),
            Kind::ProviderReading => {
                Attempt::Provider(Answer::Reading(reading_at(ATTEMPT_AT, 20.0)))
            }
            Kind::ProviderSignedOut => {
                Attempt::Provider(Answer::signed_out("synthetic signed out", now_ms()))
            }
            Kind::ProviderUnavailable => {
                Attempt::Provider(Answer::unavailable("synthetic API key", None, now_ms()))
            }
            Kind::AskedReading { same } => Attempt::Asked {
                account: asked(same),
                result: Ok(Answer::Reading(reading_at(ATTEMPT_AT, 20.0))),
                words: &AGY_WORDS,
            },
            Kind::AskedFailed { same } => Attempt::Asked {
                account: asked(same),
                result: Err(Failure::Status),
                words: &AGY_WORDS,
            },
            Kind::AskedRejected { same } => Attempt::Asked {
                account: asked(same),
                result: Err(Failure::Rejected),
                words: &AGY_WORDS,
            },
            Kind::AskedUnreadable { same } => Attempt::Asked {
                account: asked(same),
                result: Err(Failure::SignInUnreadable),
                words: &AGY_WORDS,
            },
            Kind::AskedRefused { same } => Attempt::Refused {
                account: asked(same),
                refusal: Refusal {
                    seen: TurnedAway::RateLimit,
                    retry_after: None,
                    words: &AGY_WORDS,
                },
            },
            Kind::ReadExpired { same } => read(same, NotAsked::Expired),
            Kind::ReadUnnamed { same } => read(same, NotAsked::Unnamed),
            Kind::ReadUnavailable { same } => read(
                same,
                NotAsked::Unavailable(crate::token_usage::Unavailable::NoSignIn),
            ),
            Kind::ReadDamaged { same } => read(same, NotAsked::Damaged),
            Kind::ReadOther { same } => read(same, NotAsked::Other),
            Kind::Unreadable => Attempt::Unreadable("synthetic unreadable".into()),
            Kind::Disowned => Attempt::Disowned("synthetic other account"),
        }
    }

    /// What the rule says a row shows after `kind`, from a slot whose check
    /// saw a named account or not, `unread` while it was out: whether a
    /// reading under five minutes old stays live, which reading, the error
    /// the row says once it is not live (at once, where the attempt
    /// questions the reading), and whether the sign-in is read again.
    fn expected(
        kind: Kind,
        named: bool,
        unread: bool,
    ) -> (bool, Shows, Option<&'static str>, bool) {
        let other = (false, Shows::Before, Some(SIGN_IN_CHANGED), true);
        match kind {
            Kind::Failed => (true, Shows::Before, Some("synthetic failure"), false),
            Kind::ProviderReading => (true, Shows::Attempt, None, false),
            Kind::AskedReading { same: true } if named => (true, Shows::Attempt, None, false),
            Kind::AskedFailed { same: true } if named => {
                (true, Shows::Before, Some(AGY_WORDS.status), false)
            }
            Kind::AskedRejected { same: true } if named => {
                (false, Shows::Before, Some(AGY_WORDS.rejected), false)
            }
            Kind::AskedUnreadable { same: true } if named => (
                true,
                Shows::Before,
                Some(AGY_WORDS.sign_in_unreadable),
                false,
            ),
            // Said with the wait, below. The sign-in is read again: one
            // replaced with its stamp kept may name another account.
            Kind::AskedRefused { same: true } if named => {
                (true, Shows::Before, Some(AGY_WORDS.rate_limit), true)
            }
            Kind::ProviderSignedOut if named => {
                (false, Shows::Before, Some(SIGNED_OUT_CONTRADICTED), false)
            }
            Kind::ProviderSignedOut if unread => {
                (true, Shows::Before, Some(SIGNED_OUT_UNREAD), false)
            }
            Kind::ProviderSignedOut
            | Kind::ProviderUnavailable
            | Kind::ReadUnavailable { same: true } => (false, Shows::Nothing, None, false),
            // An unusable sign-in keeps the reading from before, cached.
            Kind::ReadExpired { same: true } | Kind::ReadUnnamed { same: true } => {
                (false, Shows::Before, None, false)
            }
            Kind::ReadDamaged { same: true } => (
                true,
                Shows::Before,
                Some(AGY_WORDS.sign_in_unreadable),
                false,
            ),
            Kind::AskedReading { .. }
            | Kind::AskedFailed { .. }
            | Kind::AskedRejected { .. }
            | Kind::AskedUnreadable { .. }
            | Kind::AskedRefused { .. }
            | Kind::ReadExpired { same: false }
            | Kind::ReadUnnamed { same: false }
            | Kind::ReadUnavailable { same: false }
            | Kind::ReadDamaged { same: false }
            | Kind::ReadOther { .. } => other,
            Kind::Unreadable => (true, Shows::Before, Some("synthetic unreadable"), true),
            Kind::Disowned => (false, Shows::Before, Some("synthetic other account"), false),
        }
    }

    #[test]
    fn every_finished_attempt_leaves_a_row_live_only_for_the_sign_in_it_names() {
        let named = |id| Account::of(Some(id));
        let accounts = [
            named("a"),
            Account::Unnamed,
            Account::Absent,
            Account::NotRead,
        ];
        let others = [named("b"), named("a"), Account::Unnamed, Account::Absent];
        let kinds = [
            Kind::Failed,
            Kind::ProviderReading,
            Kind::ProviderSignedOut,
            Kind::ProviderUnavailable,
            Kind::Unreadable,
            Kind::Disowned,
        ]
        .into_iter()
        .chain([true, false].into_iter().flat_map(|same| {
            [
                Kind::AskedReading { same },
                Kind::AskedFailed { same },
                Kind::AskedRejected { same },
                Kind::AskedUnreadable { same },
                Kind::AskedRefused { same },
                Kind::ReadExpired { same },
                Kind::ReadUnnamed { same },
                Kind::ReadUnavailable { same },
                Kind::ReadDamaged { same },
                Kind::ReadOther { same },
            ]
        }));
        // Before: nothing, a live reading, an expired sign-in that keeps
        // one, and an account without plan usage.
        // Each was asked last at `at(0)`.
        let befores: [fn() -> State; 4] = [
            || State {
                usage: Fact {
                    last_attempt: Some(at(0)),
                    ..Fact::default()
                },
                ..State::default()
            },
            || State {
                usage: Fact {
                    answer: Some(Answer::Reading(reading_at(BEFORE_AT, 10.0))),
                    last_attempt: Some(at(0)),
                    ..Fact::default()
                },
                ..State::default()
            },
            || State {
                usage: Fact {
                    answer: Some(Answer::Reading(reading_at(BEFORE_AT, 10.0))),
                    ended: Some(Ended::Unusable {
                        why: Unusable::Expired,
                        reason: AGY_WORDS.expired,
                    }),
                    last_attempt: Some(at(0)),
                    ..Fact::default()
                },
                ..State::default()
            },
            || State {
                usage: Fact {
                    answer: Some(Answer::unavailable("synthetic API key", None, now_ms())),
                    last_attempt: Some(at(0)),
                    ..Fact::default()
                },
                ..State::default()
            },
        ];
        let now = Generation::synthetic(2);
        let mut cases = 0;
        for kind in kinds {
            for (account, other) in accounts.into_iter().zip(others) {
                for unread in [false, true] {
                    for (before_index, before) in befores.iter().enumerate() {
                        let has_before = matches!(before_index, 1 | 2);
                        let seen = Seen {
                            generation: now,
                            account,
                            since_ms: 0,
                        };
                        let case = format!(
                            "{kind:?} seen {account:?} unread {unread} before {before_index}"
                        );
                        // For a sign-in the check has seen replaced: nothing changes.
                        let earlier = take(
                            seen,
                            unread,
                            before(),
                            Generation::synthetic(1),
                            at(0),
                            attempt(kind, account, other),
                            moment(0),
                            || 0.0,
                        );
                        assert!(!earlier.read_again, "{case}");
                        let kept = shown(seen, earlier.state);
                        let was = shown(seen, before());
                        assert_eq!(kept.status.live, was.status.live, "{case}");
                        assert_eq!(kept.observed_at_ms, was.observed_at_ms, "{case}");

                        let next = take(
                            seen,
                            unread,
                            before(),
                            now,
                            at(0),
                            attempt(kind, account, other),
                            moment(0),
                            || 0.0,
                        );
                        // Only a refusal of a request made with the sign-in seen
                        // makes the slot wait.
                        let refused = matches!(kind, Kind::AskedRefused { same: true })
                            && matches!(account, Account::Named(_));
                        assert_eq!(next.state.holds(at(0)), refused, "{case}");
                        let (fresh, shows, error, read_again) =
                            expected(kind, matches!(account, Account::Named(_)), unread);
                        // When the next attempt goes is what it was before
                        // `live` had one meaning, whether or not the attempt
                        // questions the reading: a refusal waits what it
                        // says, every other failure counts one in a row, an
                        // account without plan usage is asked again in half
                        // an hour, and any other answer waits the cadence.
                        let wait = if refused {
                            REFUSED_WAIT.as_millis() as u64
                        } else if error.is_some() {
                            CADENCE_MS << 1
                        } else if shows == Shows::Nothing {
                            UNAVAILABLE_RECHECK_MS
                        } else {
                            CADENCE_MS
                        };
                        let slot = table_slot(seen, next.state);
                        assert_eq!(
                            slot.due_at(),
                            Some(at(0) + Duration::from_millis(wait)),
                            "{case}"
                        );
                        let row = slot.show(None, Instant::now(), 1000).resolve(1000);
                        let error = error.map(str::to_owned);
                        let read_at = match shows {
                            Shows::Attempt => Some(ATTEMPT_AT),
                            Shows::Before if has_before => Some(BEFORE_AT),
                            Shows::Before | Shows::Nothing => None,
                        };
                        // Shown under five minutes after either reading.
                        let live = fresh && read_at.is_some();
                        let error = error.filter(|_| !live);
                        assert_eq!(row.status.live, live, "{case}: {row:?}");
                        assert_eq!(row.status.error, error, "{case}");
                        assert_eq!(next.read_again, read_again, "{case}");
                        assert_eq!(row.observed_at_ms, read_at, "{case}: {row:?}");
                        if read_at.is_some() {
                            let prefix = if live { "live " } else { "cached " };
                            assert!(row.source.starts_with(prefix), "{case}: {row:?}");
                        }
                        // What questions the reading still does after a
                        // failure that does not, until an answer comes.
                        if read_at.is_some() && !fresh && error.is_some() {
                            let questioned = take(
                                seen,
                                unread,
                                before(),
                                now,
                                at(0),
                                attempt(kind, account, other),
                                moment(0),
                                || 0.0,
                            );
                            let failed = take(
                                seen,
                                false,
                                questioned.state,
                                now,
                                at(0),
                                Attempt::Failed("synthetic failure".into()),
                                moment(0),
                                || 0.0,
                            );
                            let row = shown(seen, failed.state);
                            assert!(!row.status.live, "{case}: {row:?}");
                            assert_eq!(
                                row.status.error.as_deref(),
                                Some("synthetic failure"),
                                "{case}"
                            );
                        }
                        let unusable = match kind {
                            Kind::ReadExpired { same: true } => Some(Unusable::Expired),
                            Kind::ReadUnnamed { same: true } => Some(Unusable::Unnamed),
                            _ => None,
                        };
                        assert_eq!(row.status.unusable, unusable, "{case}");
                        cases += 1;
                    }
                }
            }
        }
        assert_eq!(cases, 26 * 4 * 2 * 4);
    }

    /// The row a slot for an Antigravity home shows with `state`.
    fn shown(seen: Seen, state: State) -> AccountUsage {
        table_slot(seen, state)
            .show(None, Instant::now(), 1000)
            .resolve(1000)
    }

    /// A passive reading of the account the home names, observed after a
    /// fault that questions whose the reading is, names only the account
    /// file's account: it settles nothing, also after an attempt that asked
    /// nothing. An answer does.
    #[test]
    fn a_passive_reading_does_not_settle_whose_the_reading_is() {
        const SHOWN: u64 = 1_800_000_060_000;
        let generation = Generation::synthetic(1);
        let seen = Seen {
            generation,
            account: Account::of(Some("a")),
            since_ms: 0,
        };
        let mut passive = *reading_at(SHOWN - 1000, 30.0);
        passive.row.sign_in = Some(generation);
        passive.live = Some(crate::model::Live::as_shown(&passive.row));
        let mut state = State {
            usage: Fact {
                last_attempt: Some(at(0)),
                ..Fact::default()
            },
            ..State::default()
        };
        state.usage.failed(Fault::Changed);
        let row = |state| {
            table_slot(seen, state)
                .show(Some(&passive), Instant::now(), SHOWN)
                .resolve(SHOWN)
        };
        let doubted = row(std::mem::take(&mut state));
        assert_eq!(doubted.observed_at_ms, Some(SHOWN - 1000));
        assert!(!doubted.status.live, "{doubted:?}");
        assert_eq!(doubted.status.error.as_deref(), Some(SIGN_IN_CHANGED));
        let mut state = State {
            usage: Fact {
                last_attempt: Some(at(0)),
                ..Fact::default()
            },
            ..State::default()
        };
        state.usage.failed(Fault::Changed);
        state
            .usage
            .answered(Answer::Reading(reading_at(SHOWN - 2000, 10.0)), at(0));
        let answered = row(state);
        assert_eq!(answered.observed_at_ms, Some(SHOWN - 1000));
        assert!(answered.status.live, "{answered:?}");
        // The token is proven another account's; a later attempt finds the
        // sign-in without the scopes the usage needs and asks nothing. A
        // passive reading observed after that is not live either.
        let mut state = State {
            usage: Fact {
                last_attempt: Some(at(0)),
                ..Fact::default()
            },
            ..State::default()
        };
        state
            .usage
            .failed(Fault::Disowned(crate::claude_usage::OTHER_ACCOUNT));
        let asked_nothing = Attempt::Read {
            account: seen.account,
            why: NotAsked::Unavailable(crate::token_usage::Unavailable::WithoutQuota),
            words: &crate::claude_usage::WORDS,
        };
        let next = take(
            seen,
            false,
            state,
            generation,
            at(0),
            asked_nothing,
            moment(0),
            || 0.0,
        );
        let shown = now_ms() + 86_400_000;
        let mut later = *reading_at(shown - 1000, 30.0);
        later.row.sign_in = Some(generation);
        later.live = Some(crate::model::Live::as_shown(&later.row));
        let row = table_slot(seen, next.state)
            .show(Some(&later), Instant::now(), shown)
            .resolve(shown);
        assert_eq!(row.observed_at_ms, Some(shown - 1000));
        assert!(!row.status.live, "{row:?}");
    }

    /// What a finished usage attempt leaves of `state`, as [`State::take`]
    /// takes it, and whether the home's sign-in is read again.
    #[allow(clippy::too_many_arguments)]
    fn take(
        seen: Seen,
        unread: bool,
        mut state: State,
        asked: Generation,
        at: Instant,
        attempt: Attempt,
        taken: Moment,
        jitter: fn() -> f64,
    ) -> Taken {
        let read_again = state.take(seen, unread, asked, at, Some(attempt), None, taken, jitter);
        Taken { state, read_again }
    }

    struct Taken {
        state: State,
        read_again: bool,
    }

    /// A slot for an Antigravity home whose check saw `seen`, with `state`.
    fn table_slot(seen: Seen, state: State) -> Slot {
        let home = Home {
            label: "table".into(),
            path: PathBuf::from("synthetic-table-home"),
            origin: crate::model::Origin::Named,
        };
        let mut slot = Slot::new(Provider::Antigravity, home, false, true);
        slot.presence = Presence::There;
        slot.seen = Some(seen);
        slot.state = state;
        // A session works in it throughout.
        slot.active_until = Some(at(0) + Duration::from_secs(60 * 60));
        slot
    }

    /// A query reads A's sign-in and asks with it. Before the answer is
    /// taken, B's sign-in replaces A's with the same size and write time,
    /// in place or moved over it, also behind a stamp that does not show the
    /// change. A's answer is not shown for B, not even for one poll.
    #[test]
    fn an_answer_whose_sign_in_was_replaced_after_its_query_read_it_is_never_shown() {
        let asked_itself = Provider::ALL
            .into_iter()
            .filter(|provider| provider.spec().executable.is_none());
        for (provider, hidden) in
            asked_itself.flat_map(|provider| [(provider, false), (provider, true)])
        {
            let temp = TempDir::new().unwrap();
            let (google, asked) = scripted(
                match provider {
                    Provider::Claude | Provider::Codex => {
                        unreachable!("asked through its executable")
                    }
                    Provider::Antigravity => {
                        vec![summary(), Ok(SUMMARY.replace("0.75", "0.10").into_bytes())]
                    }
                    Provider::Grok => vec![grok_billing("16.0"), grok_billing("90")],
                    Provider::Cursor => vec![
                        period_usage(),
                        period_usage().map(|answer| {
                            String::from_utf8(answer)
                                .unwrap()
                                .replace(r#""totalPercentUsed": 6"#, r#""totalPercentUsed": 90"#)
                                .into_bytes()
                        }),
                    ],
                },
                false,
            );
            let mut service = match provider {
                Provider::Claude | Provider::Codex => unreachable!("asked through its executable"),
                Provider::Antigravity => {
                    let home = home(temp.path(), "antigravity");
                    agy_sign_in(
                        &home.path,
                        "ya29.synthetic-aaaa",
                        "a@example.invalid",
                        VALID,
                    );
                    let path = home.path.join(crate::antigravity_sign_in::TOKEN_FILE);
                    let then = agy_json("ya29.synthetic-bbbb", "b@example.invalid", VALID);
                    let transport = ReplacedOnSend {
                        path,
                        then: Some(then).into(),
                        moved: false,
                        hidden,
                        google,
                    };
                    agy_service(vec![home], transport)
                }
                Provider::Grok => {
                    use crate::grok_sign_in::tests::{login_of, saved};
                    let path = temp
                        .path()
                        .join(".grok")
                        .join(crate::grok_sign_in::AUTH_FILE);
                    // B's sign-in, as long as A's: another user of the same
                    // length.
                    let then = saved(&login_of("synthetic-grok-bbbb", VALID));
                    let transport = ReplacedOnSend {
                        path,
                        then: Some(then).into(),
                        moved: false,
                        hidden,
                        google,
                    };
                    let (service, home) = grok_service(temp.path(), transport);
                    grok_sign_in(&home, "synthetic-grok-aaaa", VALID);
                    service
                }
                Provider::Cursor => {
                    cursor_sign_in(temp.path(), "synthetic|cursor-one", 4_000_000_000);
                    let then = crate::cursor_sign_in::tests::plain(
                        &crate::cursor_sign_in::tests::token_of(
                            "synthetic|cursor-two",
                            4_000_000_000,
                        ),
                    );
                    let transport = ReplacedOnSend {
                        path: crate::cursor_sign_in::tests::auth_file(temp.path()),
                        then: Some(then).into(),
                        moved: true,
                        hidden,
                        google,
                    };
                    cursor_service(temp.path(), transport).0
                }
            };
            service.poll(1000, false, &[]);
            wait_until("no answer", || answer_waits(&service));
            let row = service.poll(1000, false, &[]).remove(0);
            assert!(
                row.windows.is_empty(),
                "{provider:?} hidden {hidden}: A's answer for B: {row:?}"
            );
            assert!(!row.status.live, "{provider:?} hidden {hidden}: {row:?}");
            // B is asked for its own.
            let row = settle(&mut service, 1000, &[]).remove(0);
            assert!(row.status.live, "{provider:?}: {row:?}");
            assert_eq!(row.windows[0].used_percent, 90.0, "{provider:?}");
            assert_eq!(asked.load(Ordering::SeqCst), 2, "{provider:?}");
        }
    }

    /// Whether a sign-in has expired is judged by a time taken once it was
    /// read, so that a slow read cannot make a token that expired during
    /// it look valid.
    #[test]
    fn a_reader_takes_the_time_only_after_it_read_the_sign_in() {
        /// The folder whose reads the clock counts, and how many there had
        /// been at its first call.
        static FIRST: std::sync::Mutex<Option<(PathBuf, Option<usize>)>> =
            std::sync::Mutex::new(None);
        fn clock() -> u64 {
            if let Some((dir, first @ None)) = &mut *FIRST.lock().unwrap() {
                *first = Some(crate::secret::tests::reads_under(dir));
            }
            1_800_000_000_000
        }
        let asked_itself = Provider::ALL
            .into_iter()
            .filter(|provider| provider.spec().executable.is_none());
        for provider in asked_itself {
            let temp = TempDir::new().unwrap();
            let (home, mut sign_ins) = match provider {
                Provider::Claude | Provider::Codex => unreachable!("asked through its executable"),
                Provider::Antigravity => {
                    let home = home(temp.path(), "antigravity");
                    agy_sign_in(
                        &home.path,
                        "ya29.synthetic-clock",
                        "a@example.invalid",
                        VALID,
                    );
                    (home, SignIns::new(None, None))
                }
                Provider::Cursor => {
                    cursor_sign_in(temp.path(), "synthetic|cursor-clock", 4_000_000_000);
                    (
                        home(temp.path(), ".cursor"),
                        SignIns::new(Some(temp.path().into()), None),
                    )
                }
                Provider::Grok => {
                    let home = home(temp.path(), ".grok");
                    grok_sign_in(&home, "synthetic-grok-clock", VALID);
                    (home, SignIns::new(None, None))
                }
            };
            let SignIn::Known { account, .. } = sign_ins.check(provider, &home) else {
                panic!("{provider:?}: unknown");
            };
            let reader = Reader::through(
                provider,
                || Box::new(crate::token_usage::tests::Offline),
                clock,
            )
            .unwrap_or_else(|_| unreachable!("asked by TTAM"));
            let before = crate::secret::tests::reads_under(temp.path());
            *FIRST.lock().unwrap() = Some((temp.path().into(), None));
            let query = reader.ask(&mut sign_ins, &home, account)(&not_cancelled());
            assert!(matches!(query, Query::Asked(..)), "{provider:?}: {query:?}");
            let first = FIRST.lock().unwrap().take().and_then(|(_, first)| first);
            assert!(
                first.is_some_and(|reads| reads > before),
                "{provider:?}: the time was taken before the sign-in was read"
            );
        }
    }

    #[test]
    fn a_query_that_reads_another_account_than_the_check_ends_the_live_reading() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "antigravity");
        agy_sign_in(
            &home.path,
            "ya29.synthetic-aaaa",
            "a@example.invalid",
            VALID,
        );
        let other = Ok(SUMMARY.replace("0.75", "0.10").into_bytes());
        let (google, asked) = scripted(vec![summary(), other], false);
        let (mut service, before_read) = agy_service_before_read(vec![home.clone()], google);
        service.poll(1000, false, &[]);
        let read = settle(&mut service, 1000, &[]).remove(0);
        assert!(read.status.live);
        // B signs in between the check and the query's own read.
        let path = home.path.clone();
        before_read.lock().unwrap().push_back(Box::new(move || {
            agy_sign_in(&path, "ya29.synthetic-bbbb", "b@example.invalid", VALID)
        }));
        service.poll(2000, true, &[]);
        let row = settle(&mut service, 2000, &[]).remove(0);
        // The query that read B asked nothing with it: the row is B's, A's
        // reading is gone, and B is asked for its own.
        assert_ne!(row.sign_in, read.sign_in);
        assert_ne!(scopes(&row), scopes(&read));
        let b_used = (1.0 - 0.10) * 100.0;
        assert_eq!(
            scopes(&row)[0],
            ("Gemini Models", WindowKind::Session, b_used)
        );
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_sign_in_that_names_its_account_in_place_of_an_unnamed_one_is_asked_once() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "antigravity");
        agy_unnamed(&home.path, "ya29.synthetic-unnamed");
        let (google, asked) = scripted(vec![summary()], false);
        let (mut service, before_read) = agy_service_before_read(vec![home.clone()], google);
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(row.status.unusable, Some(Unusable::Unnamed), "{row:?}");
        // A signs in between the check and the query's own read.
        let path = home.path.clone();
        before_read.lock().unwrap().push_back(Box::new(move || {
            agy_sign_in(&path, "ya29.synthetic-aaaa", "a@example.invalid", VALID)
        }));
        service.poll(2000, true, &[]);
        let row = settle(&mut service, 2000, &[]).remove(0);
        // The query that found A asked nothing with it, since the check saw
        // another sign-in; A is asked once the check sees it too.
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    /// Save a sign-in with plan quota that names no account.
    fn agy_unnamed(home: &Path, token: &str) {
        fs::write(
            home.join(crate::antigravity_sign_in::TOKEN_FILE),
            format!(
                r#"{{"token":{{"access_token":"{token}","expiry":"{VALID}"}},"auth_method":"consumer"}}"#
            ),
        )
        .unwrap();
    }

    #[test]
    fn a_sign_in_that_names_no_account_is_never_asked_and_says_so() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "antigravity");
        let (google, asked) = scripted(vec![summary(), summary()], false);
        let mut service = agy_service(vec![home.clone()], google);
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        let no_sign_in = AGY_WORDS.no_sign_in;
        assert_eq!(row.status.unavailable.as_deref(), Some(no_sign_in));
        // From no sign-in to one that names no account is a change a check
        // sees: it is read at once, not after the half-hour recheck.
        agy_unnamed(&home.path, "ya29.synthetic-unnamed-1");
        let row = settle(&mut service, 1001, &[]).remove(0);
        assert_eq!(row.status.unusable, Some(Unusable::Unnamed), "{row:?}");
        assert_eq!(row.status.unavailable.as_deref(), Some(AGY_WORDS.unnamed));
        assert!(!row.status.live && row.status.error.is_none());
        assert!(row.windows.is_empty() && row.observed_at_ms.is_none());
        // Another one that names no account, read by a query of its own, is
        // not asked either.
        agy_unnamed(&home.path, "ya29.synthetic-unnamed-22");
        settle(&mut service, 1002, &[]);
        let reads = crate::secret::tests::reads_under(&home.path);
        service.poll(1003, true, &[]);
        let row = settle(&mut service, 1003, &[]).remove(0);
        assert!(crate::secret::tests::reads_under(&home.path) > reads);
        assert_eq!(row.status.unusable, Some(Unusable::Unnamed));
        assert!(!row.status.live && row.status.error.is_none(), "{row:?}");
        assert!(row.windows.is_empty() && row.observed_at_ms.is_none());
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        // `ttam usage` counts it as answered, and its JSON keeps to the
        // schema.
        let report = crate::usage::UsageReport::new(
            vec![crate::model::HomeInfo::of(
                Provider::Antigravity,
                &home,
                crate::homes::Presence::There,
            )],
            vec![row.clone()],
            vec![],
            1003,
        );
        assert!(report.complete());
        let json = serde_json::to_value(&report).unwrap();
        crate::wire::schema_check::Schemas::load().assert_valid(
            crate::wire::schema_check::USAGE,
            None,
            &json,
        );
        assert_eq!(
            json["account_usage"][0]["status"]["unavailable"],
            AGY_WORDS.unnamed
        );
    }

    /// What the query's own read of the sign-in finds says nothing of whose
    /// the reading is: the row says it once the reading is five minutes
    /// old.
    #[test]
    fn a_query_that_cannot_read_the_sign_in_leaves_a_fresh_reading_live_and_silent() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "antigravity");
        agy_sign_in(
            &home.path,
            "ya29.synthetic-aaaa",
            "a@example.invalid",
            VALID,
        );
        let file = home.path.join(crate::antigravity_sign_in::TOKEN_FILE);
        let saved = fs::read_to_string(&file).unwrap();
        let (google, asked) = scripted(vec![summary(), summary()], false);
        let (mut service, before_read) = agy_service_before_read(vec![home.clone()], google);
        service.poll(1000, false, &[]);
        let read = settle(&mut service, 1000, &[]).remove(0);
        assert!(read.status.live);
        // Between the check and the query's own read the sign-in cannot be
        // read, as while another process writes it, and before the next
        // check it can again.
        let reads = || crate::secret::tests::reads_under(&home.path);
        let before = reads();
        let damaged = "x".repeat(saved.len());
        before_read
            .lock()
            .unwrap()
            .push_back(Box::new(move || fs::write(file, damaged).unwrap()));
        service.poll(2000, true, &[]);
        wait_until("the query did not read the sign-in", || reads() != before);
        fs::write(
            home.path.join(crate::antigravity_sign_in::TOKEN_FILE),
            &saved,
        )
        .unwrap();
        let row = settle(&mut service, 2000, &[]).remove(0);
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(scopes(&row), scopes(&read));
        assert_eq!(row.observed_at_ms, read.observed_at_ms);
        assert_eq!(row.source, "live Antigravity quota summary");
        assert_eq!(row.sign_in, read.sign_in);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        service.late = FRESH_MS;
        let row = service.poll_starting(2000, Starts::Nothing, &[]).remove(0);
        assert!(!row.status.live, "{row:?}");
        assert_eq!(
            row.status.error.as_deref(),
            Some(AGY_WORDS.sign_in_unreadable)
        );
        assert_eq!(row.source, "cached Antigravity quota summary");
    }

    #[test]
    fn a_damaged_sign_in_that_names_its_account_says_it_could_not_be_read() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "antigravity");
        agy_sign_in(&home.path, "ya29.synthetic-dmg", "a@example.invalid", "");
        let (google, asked) = scripted(vec![summary()], false);
        let mut service = agy_service(vec![home.clone()], google);
        service.poll(1000, false, &[]);
        let row = settle(&mut service, 1000, &[]).remove(0);
        assert_eq!(
            row.status.error.as_deref(),
            Some(AGY_WORDS.sign_in_unreadable),
            "{row:?}"
        );
        assert!(!row.status.live && row.observed_at_ms.is_none());
        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }

    /// A sign-in damaged after a reading says nothing of whose the reading
    /// is: the row says it once the reading is five minutes old.
    #[test]
    fn a_sign_in_damaged_after_a_reading_leaves_it_live_until_it_is_old() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "antigravity");
        let (token, email) = ("ya29.synthetic-later", "a@example.invalid");
        agy_sign_in(&home.path, token, email, VALID);
        let (google, asked) = scripted(vec![summary(), summary()], false);
        let mut service = agy_service(vec![home.clone()], google);
        service.poll(1000, false, &[]);
        let read = settle(&mut service, 1000, &[]).remove(0);
        assert!(read.status.live);
        agy_sign_in(&home.path, token, email, "");
        service.poll(2000, true, &[]);
        let row = settle(&mut service, 2000, &[]).remove(0);
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        assert_eq!(row.observed_at_ms, read.observed_at_ms);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        service.late = FRESH_MS;
        let row = service.poll_starting(2000, Starts::Nothing, &[]).remove(0);
        assert_eq!(
            row.status.error.as_deref(),
            Some(AGY_WORDS.sign_in_unreadable),
            "{row:?}"
        );
        assert!(!row.status.live);
        assert_eq!(row.observed_at_ms, read.observed_at_ms);
        assert_eq!(row.source, "cached Antigravity quota summary");
    }

    #[test]
    fn an_antigravity_account_switch_drops_the_earlier_reading() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "antigravity");
        agy_sign_in(
            &home.path,
            "ya29.synthetic-first",
            "first@example.invalid",
            VALID,
        );
        let (google, asked) = scripted(vec![summary(), Err(HttpError::status(500))], false);
        let mut service = agy_service(vec![home.clone()], google);
        service.poll(1000, false, &[]);
        assert!(settle(&mut service, 1000, &[])[0].observed_at_ms.is_some());
        agy_sign_in(
            &home.path,
            "ya29.synthetic-second",
            "second@example.invalid",
            VALID,
        );
        // The new account is asked at once, and its failure shows nothing of
        // the account before.
        let row = settle(&mut service, 1001, &[]).remove(0);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        assert_eq!(row.observed_at_ms, None, "{row:?}");
        assert!(row.windows.is_empty());
        assert!(row.status.error.is_some());
    }

    #[test]
    fn a_quit_or_a_stopped_pass_during_a_quota_request_returns_promptly() {
        for stop in [false, true] {
            let temp = TempDir::new().unwrap();
            let home = home(temp.path(), "antigravity");
            agy_sign_in(
                &home.path,
                "ya29.synthetic-held",
                "a@example.invalid",
                VALID,
            );
            let (google, asked) = scripted(vec![summary()], true);
            let mut service = agy_service(vec![home.clone()], google);
            service.poll(1000, false, &[]);
            wait_until("the request did not start", || {
                asked.load(Ordering::SeqCst) > 0
            });
            assert_eq!(asked.load(Ordering::SeqCst), 1);
            let started = Instant::now();
            if stop {
                // The pass that polls is stopped: the request ends by itself.
                service.stop.store(true, Ordering::Relaxed);
                wait_until("the stopped request still runs", || {
                    !service.poll(1001, false, &[])[0].status.refreshing
                });
            } else {
                service.shutdown();
            }
            // The request is held for as long as it lingers.
            let elapsed = started.elapsed();
            assert!(elapsed < HANG, "stop {stop}: {elapsed:?}");
            assert!(!service.poll(1002, false, &[])[0].status.refreshing);
        }
    }

    /// What `live` means for every provider TTAM asks other than Claude,
    /// whose own rules are tested above: a reading under five minutes old at
    /// the output's clock that nothing stands against.
    mod one_meaning {
        use super::*;

        /// The wall clock a test starts at.
        const T0: u64 = 1_800_000_000_000;

        /// What one query of TTAM's finds. Codex, asked through its
        /// executable, has only `Read`, `Fail` and `SignedOut`.
        #[derive(Clone, Copy, Debug)]
        enum Outcome {
            Read,
            /// A server error, or for Codex an answer that is not one.
            Fail,
            /// The service turns the request away.
            Refuse,
            /// The service does not accept the credential: a 401.
            Reject,
            /// No answer in time.
            TimedOut,
            /// The service cannot be reached.
            Unreachable,
            /// An answer that is not a usage report.
            Garbled,
            /// Codex finds no signed-in account.
            SignedOut,
        }

        /// One home of `provider` in `root`, whose sign-in names one
        /// account, asked through a script of `outcomes` on the clock
        /// `wall`, which also shows the rows; with how often it was asked.
        fn edge(
            provider: Provider,
            root: &Path,
            wall: fn() -> u64,
            outcomes: &[Outcome],
        ) -> (Live, Home, Arc<std::sync::atomic::AtomicUsize>) {
            let body = |outcome: &Outcome| match outcome {
                Outcome::Read => match provider {
                    Provider::Antigravity => summary(),
                    Provider::Cursor => period_usage(),
                    Provider::Grok => grok_billing("16.0"),
                    Provider::Claude | Provider::Codex => unreachable!(),
                },
                Outcome::Fail => Err(HttpError::status(500)),
                Outcome::Refuse => refused(429, Some(30)),
                Outcome::Reject => Err(HttpError::status(401)),
                Outcome::TimedOut => Err(HttpError::TimedOut),
                Outcome::Unreachable => Err(HttpError::Unreachable),
                Outcome::Garbled => Ok(b"not a usage report".to_vec()),
                Outcome::SignedOut => unreachable!("Codex only"),
            };
            let answers = || scripted(outcomes.iter().map(body).collect(), false);
            let (mut service, home, asked) = match provider {
                Provider::Codex => {
                    let home = home(root, ".codex");
                    sign_in(&home.path, "synthetic-edge");
                    let queue: std::sync::Mutex<std::collections::VecDeque<Outcome>> =
                        std::sync::Mutex::new(outcomes.iter().copied().collect());
                    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    let counted = Arc::clone(&asked);
                    let lines: Lines = Arc::new(move |_, _| {
                        counted.fetch_add(1, Ordering::SeqCst);
                        match queue.lock().unwrap().pop_front() {
                        Some(Outcome::Read) => vec![
                            r#"{"id":0,"result":{"userAgent":"codex_app_server/0.167.1"}}"#.into(),
                            r#"{"id":1,"result":{"account":{"type":"chatgpt","planType":"plus"}}}"#.into(),
                            r#"{"id":2,"result":{"rateLimitsByLimitId":{"codex":{"limitId":"codex","primary":{"usedPercent":12,"windowDurationMins":300}}}}}"#.into(),
                        ],
                        Some(Outcome::SignedOut) => vec![
                            r#"{"id":0,"result":{"userAgent":"codex_app_server/0.167.1"}}"#.into(),
                            r#"{"id":1,"result":{"account":null}}"#.into(),
                        ],
                        _ => vec!["not an answer".into()],
                    }
                    });
                    let mut service = Live::new(LiveUsageService::new(
                        None,
                        PerProvider::claude_codex(Vec::new(), vec![home.clone()]),
                        &PerProvider::default(),
                    ));
                    service.sources[Provider::Codex] = Some(Ok(Source::Script {
                        child: Executable::Codex,
                        lines,
                        at: wall,
                    }));
                    (service, home, asked)
                }
                Provider::Antigravity => {
                    let home = home(root, "antigravity");
                    agy_sign_in(
                        &home.path,
                        "ya29.synthetic-edge",
                        "edge@example.invalid",
                        VALID,
                    );
                    let mut service = agy_service(vec![home.clone()], scripted(vec![], false).0);
                    let (answers, asked) = answers();
                    service.sources[provider] = Some(Ok(Source::Reader(Reader::Antigravity(
                        Arc::new(QuotaReader::with_transport(Box::new(answers)).on_clock(wall)),
                    ))));
                    (service, home, asked)
                }
                Provider::Cursor => {
                    cursor_sign_in(root, "synthetic|cursor-edge", 4_000_000_000);
                    let (mut service, home) = cursor_service(root, scripted(vec![], false).0);
                    let (answers, asked) = answers();
                    service.sources[provider] = Some(Ok(Source::Reader(Reader::Cursor(Arc::new(
                        UsageReader::with_transport(Box::new(answers)).on_clock(wall),
                    )))));
                    (service, home, asked)
                }
                Provider::Grok => {
                    let (mut service, home) = grok_service(root, scripted(vec![], false).0);
                    grok_sign_in(&home, "synthetic-grok-edge", VALID);
                    let (answers, asked) = answers();
                    service.sources[provider] = Some(Ok(Source::Reader(Reader::Grok(Arc::new(
                        BillingReader::with_transport(Box::new(answers)).on_clock(wall),
                    )))));
                    (service, home, asked)
                }
                Provider::Claude => unreachable!("Claude has rules of its own"),
            };
            service.wall = wall;
            service.clock = wall;
            service.jitter = || 0.0;
            (service, home, asked)
        }

        const PROVIDERS: [Provider; 4] = [
            Provider::Codex,
            Provider::Antigravity,
            Provider::Cursor,
            Provider::Grok,
        ];

        /// The row after a query started at `at_ms` on the steady clock.
        fn ask(service: &mut Live, at_ms: u64) -> AccountUsage {
            service.poll(at_ms, true, &[]);
            settle(service, at_ms, &[]).remove(0)
        }

        /// The row a pass at `at_ms` that starts nothing shows.
        fn look(service: &mut Live, at_ms: u64) -> AccountUsage {
            service.poll_starting(at_ms, Starts::Nothing, &[]).remove(0)
        }

        #[test]
        fn a_reading_is_live_under_five_minutes_before_the_outputs_clock_and_not_after_it() {
            static WALL: AtomicU64 = AtomicU64::new(T0);
            fn wall() -> u64 {
                WALL.load(Ordering::SeqCst)
            }
            for provider in PROVIDERS {
                let temp = TempDir::new().unwrap();
                WALL.store(T0, Ordering::SeqCst);
                let (mut service, _, _) = edge(provider, temp.path(), wall, &[Outcome::Read]);
                let read = ask(&mut service, 1000);
                assert_eq!(read.observed_at_ms, Some(T0), "{provider:?}: {read:?}");
                for (shown, live) in [
                    (T0, true),
                    (T0 + 299_999, true),
                    (T0 + 300_000, false),
                    (T0 + 3_600_000, false),
                    // Dated after the output's clock, as after the wall
                    // clock stepped back.
                    (T0 - 1, false),
                ] {
                    WALL.store(shown, Ordering::SeqCst);
                    let row = look(&mut service, 1000);
                    assert_eq!(row.status.live, live, "{provider:?} at {shown}: {row:?}");
                    let prefix = if live { "live " } else { "cached " };
                    assert!(row.source.starts_with(prefix), "{provider:?}: {row:?}");
                    assert_eq!(row.status.error, None, "{provider:?}: {row:?}");
                    if !live {
                        assert_eq!(row.note.as_deref(), Some(STALE_NOTE), "{provider:?}");
                    }
                    assert_eq!(row.observed_at_ms, Some(T0));
                }
            }
        }

        #[test]
        fn a_failed_or_refused_query_says_nothing_of_a_reading_under_five_minutes_old() {
            static WALL: AtomicU64 = AtomicU64::new(T0);
            fn wall() -> u64 {
                WALL.load(Ordering::SeqCst)
            }
            for provider in PROVIDERS {
                let mut cases = vec![(Outcome::Fail, None)];
                if provider != Provider::Codex {
                    cases.push((Outcome::Refuse, Some(T0 + 60_000 + 30_000)));
                }
                for (outcome, retry) in cases {
                    let temp = TempDir::new().unwrap();
                    WALL.store(T0, Ordering::SeqCst);
                    let (mut service, _, _) =
                        edge(provider, temp.path(), wall, &[Outcome::Read, outcome]);
                    assert!(ask(&mut service, 1000).status.live, "{provider:?}");
                    WALL.store(T0 + 60_000, Ordering::SeqCst);
                    let row = ask(&mut service, 61_000);
                    assert!(
                        row.status.live && row.status.error.is_none(),
                        "{provider:?}: {row:?}"
                    );
                    assert!(row.source.starts_with("live "), "{provider:?}: {row:?}");
                    WALL.store(T0 + 299_999, Ordering::SeqCst);
                    assert!(look(&mut service, 61_000).status.live, "{provider:?}");
                    WALL.store(T0 + 300_000, Ordering::SeqCst);
                    let row = look(&mut service, 61_000);
                    assert!(!row.status.live, "{provider:?}: {row:?}");
                    assert!(row.source.starts_with("cached "), "{provider:?}: {row:?}");
                    assert_eq!(row.observed_at_ms, Some(T0));
                    assert!(row.status.error.is_some(), "{provider:?}: {row:?}");
                    assert_eq!(row.status.retry_at_ms, retry, "{provider:?}");
                }
            }
        }

        /// Every outcome of a query of each provider, a minute after a
        /// reading: one that says the reading may not be the account's, a
        /// rejected sign-in among them where TTAM alone asks with it, ends
        /// its liveness and says why at once; any other leaves it live and
        /// silent. Either kind leaves
        /// the next query when it went before: two minutes after a failure,
        /// and after a refusal once the wait the service asked for is over.
        /// An answer then makes the row live again.
        #[test]
        fn every_outcome_leaves_a_fresh_reading_live_and_silent_or_says_at_once_what_questions_it()
        {
            static WALL: AtomicU64 = AtomicU64::new(T0);
            fn wall() -> u64 {
                WALL.load(Ordering::SeqCst)
            }
            for provider in PROVIDERS {
                let cases: Vec<(Outcome, Option<&str>)> = match provider {
                    Provider::Codex => vec![
                        (Outcome::Fail, None),
                        (Outcome::SignedOut, Some(SIGNED_OUT_CONTRADICTED)),
                    ],
                    _ => vec![
                        (Outcome::Fail, None),
                        (Outcome::TimedOut, None),
                        (Outcome::Unreachable, None),
                        (Outcome::Garbled, None),
                        (Outcome::Refuse, None),
                        (Outcome::Reject, Some(Words::of(provider).unwrap().rejected)),
                    ],
                };
                for (outcome, questions) in cases {
                    let case = format!("{provider:?} {outcome:?}");
                    let temp = TempDir::new().unwrap();
                    WALL.store(T0, Ordering::SeqCst);
                    let script = [Outcome::Read, outcome, Outcome::Read];
                    let (mut service, _, asked) = edge(provider, temp.path(), wall, &script);
                    assert!(ask(&mut service, 1000).status.live, "{case}");
                    WALL.store(T0 + 60_000, Ordering::SeqCst);
                    let row = ask(&mut service, 61_000);
                    assert_eq!(row.observed_at_ms, Some(T0), "{case}: {row:?}");
                    assert_eq!(row.status.live, questions.is_none(), "{case}: {row:?}");
                    let prefix = if questions.is_none() {
                        "live "
                    } else {
                        "cached "
                    };
                    assert!(row.source.starts_with(prefix), "{case}: {row:?}");
                    assert_eq!(row.status.error.as_deref(), questions, "{case}");
                    let next = 61_000
                        + match outcome {
                            Outcome::Refuse => 30_000,
                            _ => 2 * CADENCE_MS,
                        };
                    let before = asked.load(Ordering::SeqCst);
                    service.poll(next - 1, false, &[]);
                    settle(&mut service, next - 1, &[]);
                    assert_eq!(asked.load(Ordering::SeqCst), before, "{case}");
                    service.poll(next, false, &[]);
                    let row = settle(&mut service, next, &[]).remove(0);
                    assert_eq!(asked.load(Ordering::SeqCst), before + 1, "{case}");
                    assert!(
                        row.status.live && row.status.error.is_none(),
                        "{case}: {row:?}"
                    );
                }
            }
            claude_web_outcomes();
        }

        /// When the one Claude home in `service` is asked next for its usage
        /// and for its resets, and how, at `now_ms` on the steady clock: what
        /// an attempt's outcome leaves of the scheduling, which the meaning
        /// of `live` does not touch.
        fn plan(service: &Live, now_ms: u64) -> Vec<String> {
            let since = |instant: Instant| instant.saturating_duration_since(at(0)).as_millis();
            service
                .service
                .slots
                .iter()
                .map(|slot| {
                    let mode = &slot.state.mode;
                    let child = mode.child.map(|child| match child {
                        ChildMode::SignIn => "sign-in".to_owned(),
                        ChildMode::Unreachable { web_at } => format!("web at {}", since(web_at)),
                    });
                    format!(
                        "usage due {:?} failures {} resets due {:?} failures {} held {} renew {} child {child:?} renewal held {}",
                        slot.usage_due().map(since),
                        slot.state.usage.failures,
                        slot.resets_due().map(since),
                        slot.state.resets.failures,
                        slot.state.holds(at(now_ms)),
                        mode.renew.is_some(),
                        mode.holds(at(now_ms)),
                    )
                })
                .collect()
        }

        /// Each outcome of an attempt of a Claude home, by its name, a
        /// minute after TTAM's own reading and, but for one case, half a
        /// minute after a newer one Claude Code saved. One that proves the
        /// token or its answer another account's or organization's ends the
        /// liveness of the reading shown and says why at once, beside the
        /// resets. A rejected token is renewed: TTAM's own reading, kept
        /// beside the sign-in TTAM then finds expired and not renewed, is
        /// not live and says why at once, while Claude Code's saved answer
        /// stays live. Any other outcome only says why TTAM could not ask
        /// again: the reading stays live and silent, and the row says it
        /// once the reading is five minutes old. When each slot is asked
        /// next, and how, is what it was before `live` had one meaning.
        fn claude_web_outcomes() {
            use crate::account_usage::AccountUsageCollector;
            use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, TOKEN, credentials, hold};
            use crate::claude_usage::{
                NOT_RENEWED, OTHER_ACCOUNT, OTHER_ORGANIZATION, UNTIED, WORDS,
            };
            static WALL: AtomicU64 = AtomicU64::new(0);
            fn wall() -> u64 {
                WALL.load(Ordering::SeqCst)
            }
            #[derive(Clone, Copy, Debug, PartialEq, Eq)]
            enum Case {
                /// The service answers 401; Claude Code, started to renew
                /// the token, leaves it as it was.
                Rejected,
                /// The same, with TTAM's own reading the one shown.
                RejectedOwn,
                /// Credentials that are not JSON: Claude Code is asked, and
                /// gives no answer.
                Damaged,
                /// The same, and Claude Code answers.
                DamagedAnswered,
                /// Read through Claude Code after three misses of the
                /// service, the credentials name another account.
                OtherAccountInFallback,
                /// The same, with the credentials file held by another
                /// process.
                LockedInFallback,
                /// An answer without the organization header.
                NoOrganization,
                /// A new token, whose profile names another account.
                OtherProfile,
                /// An answer for another organization.
                OtherOrganization,
            }
            let other = "00000000-0000-4000-8000-00000000c1a1";
            let w0 = claude_clock();
            let saved = w0 + 30_000;
            let mut plans: Vec<(Case, &str, Vec<String>)> = Vec::new();
            for case in [
                Case::Rejected,
                Case::RejectedOwn,
                Case::Damaged,
                Case::DamagedAnswered,
                Case::OtherAccountInFallback,
                Case::LockedInFallback,
                Case::NoOrganization,
                Case::OtherProfile,
                Case::OtherOrganization,
            ] {
                let temp = TempDir::new().unwrap();
                let home = claude_home(temp.path(), ACCOUNT);
                let file = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
                WALL.store(w0, Ordering::SeqCst);
                let (mut service, anthropic, code) = claude_web_on(temp.path(), &home, wall);
                let mut collector = AccountUsageCollector::with_cache_home(None);
                let row = watch(&mut service, &mut collector, &home, 0, false);
                assert!(row.status.live, "{case:?}: {row:?}");
                if matches!(case, Case::OtherAccountInFallback | Case::LockedInFallback) {
                    anthropic.then_usage([
                        Err(HttpError::Unreachable),
                        Err(HttpError::Unreachable),
                        Err(HttpError::Unreachable),
                    ]);
                    for step in 1..=3 {
                        watch(&mut service, &mut collector, &home, step * 1000, true);
                    }
                    assert_eq!(code.started(), 1, "{case:?}");
                }
                WALL.store(w0 + 60_000, Ordering::SeqCst);
                let shown = if case == Case::RejectedOwn {
                    w0
                } else {
                    save_answer(&home, ORGANIZATION, ACCOUNT, saved, 0);
                    saved
                };
                let row = super::look(&mut service, &mut collector, &home, 60_000, Starts::Nothing);
                assert!(row.status.live, "{case:?}: {row:?}");
                assert_eq!(row.observed_at_ms, Some(shown), "{case:?}: {row:?}");
                // What questions the reading, said at once.
                let mut held = None;
                let questions = match case {
                    Case::Rejected | Case::RejectedOwn => {
                        anthropic.then_usage([Err(HttpError::status(401))]);
                        None
                    }
                    Case::Damaged | Case::DamagedAnswered => {
                        fs::write(&file, r#"{"claudeAiOauth":"#).unwrap();
                        code.fails(case == Case::Damaged);
                        None
                    }
                    Case::OtherAccountInFallback => {
                        fs::write(&file, credentials(Some(other), 4_000_000_000_000)).unwrap();
                        None
                    }
                    Case::LockedInFallback => {
                        held = Some(hold(&file));
                        None
                    }
                    Case::NoOrganization => {
                        *anthropic.0.organization.lock().unwrap() = None;
                        None
                    }
                    Case::OtherProfile => {
                        let token = credentials(Some(ACCOUNT), 4_000_000_000_000)
                            .replace(TOKEN, "sk-ant-oat01-synthetic-other");
                        fs::write(&file, token).unwrap();
                        *anthropic.0.owner.lock().unwrap() = (other.into(), ORGANIZATION.into());
                        Some(OTHER_ACCOUNT)
                    }
                    Case::OtherOrganization => {
                        *anthropic.0.organization.lock().unwrap() =
                            Some("00000000-0000-4000-8000-00000000c0a1".into());
                        Some(OTHER_ORGANIZATION)
                    }
                };
                let started = code.started();
                super::look(&mut service, &mut collector, &home, 60_000, Starts::All);
                service.settle();
                // Read through Claude Code, the resets are asked once it
                // answered.
                super::look(&mut service, &mut collector, &home, 60_000, Starts::Nothing);
                service.settle();
                let row = super::look(&mut service, &mut collector, &home, 60_000, Starts::Nothing);
                drop(held);
                plans.push((case, "attempt", plan(&service, 60_000)));
                assert_eq!(code.started(), started, "{case:?}");
                let check = |row: &AccountUsage, said: Option<&str>, when: &str| {
                    assert_eq!(row.observed_at_ms, Some(shown), "{case:?} {when}: {row:?}");
                    assert_eq!(row.status.live, said.is_none(), "{case:?} {when}: {row:?}");
                    let prefix = if said.is_none() { "live " } else { "cached " };
                    assert!(row.source.starts_with(prefix), "{case:?} {when}: {row:?}");
                    assert_eq!(row.status.error.as_deref(), said, "{case:?} {when}");
                    if let Some(said) = said {
                        let resets = row.reset_credits.as_ref().expect("said");
                        assert_eq!(resets.error.as_deref(), Some(said), "{case:?} {when}");
                    }
                };
                // TTAM's own reading, kept beside the sign-in it found
                // unusable, says why at once.
                let kept = |row: &AccountUsage, note: &str, when: &str| {
                    assert_eq!(row.observed_at_ms, Some(shown), "{case:?} {when}: {row:?}");
                    assert!(!row.status.live, "{case:?} {when}: {row:?}");
                    assert!(
                        row.source.starts_with("cached "),
                        "{case:?} {when}: {row:?}"
                    );
                    assert_eq!(row.status.error, None, "{case:?} {when}");
                    assert_eq!(row.note.as_deref(), Some(note), "{case:?} {when}");
                    assert_eq!(
                        row.status.unusable,
                        Some(Unusable::Expired),
                        "{case:?} {when}"
                    );
                };
                if case == Case::RejectedOwn {
                    kept(&row, WORDS.expired, "attempt");
                } else {
                    check(&row, questions, "attempt");
                }
                // What TTAM does next: renew the token, or ask Claude Code.
                match case {
                    Case::Rejected | Case::RejectedOwn | Case::Damaged | Case::DamagedAnswered => {
                        let row = watch(&mut service, &mut collector, &home, 60_000, false);
                        assert_eq!(code.started(), started + 1, "{case:?}");
                        plans.push((case, "next", plan(&service, 60_000)));
                        if case == Case::DamagedAnswered {
                            // Claude Code's own answer, of now.
                            assert!(row.status.live, "{case:?}: {row:?}");
                            assert_eq!(row.status.error, None, "{case:?}");
                            continue;
                        }
                        if case == Case::RejectedOwn {
                            kept(&row, NOT_RENEWED, "next");
                        } else {
                            check(&row, None, "next");
                        }
                    }
                    Case::OtherAccountInFallback
                    | Case::LockedInFallback
                    | Case::NoOrganization
                    | Case::OtherProfile
                    | Case::OtherOrganization => {}
                }
                // Once the reading is five minutes old, the row says why
                // TTAM could not ask again.
                let (error, note) = match case {
                    Case::Rejected | Case::RejectedOwn => (None, Some(NOT_RENEWED)),
                    Case::Damaged => (
                        Some("Account server closed before the account query completed."),
                        None,
                    ),
                    Case::OtherAccountInFallback | Case::LockedInFallback => (Some(UNTIED), None),
                    Case::NoOrganization => (Some(WORDS.failure(Failure::Answer)), None),
                    Case::OtherProfile | Case::OtherOrganization => (questions, None),
                    Case::DamagedAnswered => unreachable!(),
                };
                WALL.store(shown + 300_000, Ordering::SeqCst);
                let row = super::look(&mut service, &mut collector, &home, 60_000, Starts::Nothing);
                assert_eq!(row.observed_at_ms, Some(shown), "{case:?}: {row:?}");
                assert!(!row.status.live, "{case:?}: {row:?}");
                assert!(row.source.starts_with("cached "), "{case:?}: {row:?}");
                assert_eq!(row.status.error.as_deref(), error, "{case:?}");
                if note.is_some() {
                    assert_eq!(row.note.as_deref(), note, "{case:?}");
                    assert_eq!(row.status.unusable, Some(Unusable::Expired), "{case:?}");
                }
            }
            // As on main: a renewal at once after a 401, Claude Code at
            // once after damaged credentials, each failure counted as before.
            // The resets are asked ten minutes after the attempt, whatever
            // it found.
            let plan = |due: u64,
                        failures: u32,
                        renew: bool,
                        child: &str,
                        held: bool,
                        resets: u32| {
                let child = match child {
                    "" => "None".to_owned(),
                    child => format!("Some({child:?})"),
                };
                format!(
                    "usage due Some({due}) failures {failures} resets due Some(660000) failures {resets} held false renew {renew} child {child} renewal held {held}"
                )
            };
            let expected: Vec<(Case, &str, Vec<String>)> = vec![
                (
                    Case::Rejected,
                    "attempt",
                    vec![plan(60_000, 0, true, "", false, 0)],
                ),
                (
                    Case::Rejected,
                    "next",
                    vec![plan(360_000, 0, true, "", true, 0)],
                ),
                (
                    Case::RejectedOwn,
                    "attempt",
                    vec![plan(60_000, 0, true, "", false, 0)],
                ),
                (
                    Case::RejectedOwn,
                    "next",
                    vec![plan(360_000, 0, true, "", true, 0)],
                ),
                (
                    Case::Damaged,
                    "attempt",
                    vec![plan(60_000, 1, false, "sign-in", false, 1)],
                ),
                (
                    Case::Damaged,
                    "next",
                    vec![plan(360_000, 2, false, "sign-in", false, 1)],
                ),
                (
                    Case::DamagedAnswered,
                    "attempt",
                    vec![plan(60_000, 1, false, "sign-in", false, 1)],
                ),
                (
                    Case::DamagedAnswered,
                    "next",
                    vec![plan(360_000, 0, false, "sign-in", false, 1)],
                ),
                (
                    Case::OtherAccountInFallback,
                    "attempt",
                    vec![plan(360_000, 1, false, "web at 1803000", false, 4)],
                ),
                (
                    Case::LockedInFallback,
                    "attempt",
                    vec![plan(360_000, 1, false, "web at 1803000", false, 4)],
                ),
                (
                    Case::NoOrganization,
                    "attempt",
                    vec![plan(360_000, 1, false, "", false, 1)],
                ),
                (
                    Case::OtherProfile,
                    "attempt",
                    vec![plan(360_000, 1, false, "", false, 1)],
                ),
                (
                    Case::OtherOrganization,
                    "attempt",
                    vec![plan(360_000, 1, false, "", false, 1)],
                ),
            ];
            assert_eq!(plans, expected);
        }

        /// A failure leaves a fresh reading live; a home that could not be
        /// looked at, a sign-in its check cannot read and one TTAM finds
        /// expired do not, and say why at once.
        #[test]
        fn nothing_that_stands_against_a_fresh_reading_leaves_it_live() {
            static WALL: AtomicU64 = AtomicU64::new(T0);
            fn wall() -> u64 {
                WALL.load(Ordering::SeqCst)
            }
            for provider in PROVIDERS {
                let temp = TempDir::new().unwrap();
                let share = temp.path().join("share");
                let away = temp.path().join("away");
                fs::create_dir_all(&share).unwrap();
                WALL.store(T0, Ordering::SeqCst);
                let script = [Outcome::Read, Outcome::Fail, Outcome::Read];
                let (mut service, home, _) = edge(provider, &share, wall, &script);
                assert!(ask(&mut service, 1000).status.live, "{provider:?}");
                assert!(ask(&mut service, 2000).status.live, "{provider:?}");
                // The home cannot be looked at.
                fs::rename(&share, &away).unwrap();
                let row = look(&mut service, 2000);
                assert!(!row.status.live, "{provider:?}: {row:?}");
                assert_eq!(
                    row.status.error.as_deref(),
                    Some(crate::account_usage::UNKNOWN_HOME),
                    "{provider:?}"
                );
                fs::rename(&away, &share).unwrap();
                assert!(look(&mut service, 2000).status.live, "{provider:?}");
                // The sign-in cannot be read.
                let file = match provider {
                    Provider::Codex => home.path.join("auth.json"),
                    Provider::Antigravity => home.path.join(crate::antigravity_sign_in::TOKEN_FILE),
                    Provider::Cursor => crate::cursor_sign_in::tests::auth_file(&share),
                    Provider::Grok => home.path.join(crate::grok_sign_in::AUTH_FILE),
                    Provider::Claude => unreachable!(),
                };
                let saved = fs::read(&file).unwrap();
                fs::write(&file, "x".repeat(saved.len() + 1)).unwrap();
                service.sign_ins.forget(provider, &home);
                let row = look(&mut service, 2000);
                assert!(
                    !row.status.live && row.status.error.is_some(),
                    "{provider:?}: {row:?}"
                );
                fs::write(&file, &saved).unwrap();
                service.sign_ins.forget(provider, &home);
                assert!(look(&mut service, 2000).status.live, "{provider:?}");
                // The sign-in has expired. Codex, asked through its
                // executable, has no sign-in TTAM finds unusable.
                match provider {
                    Provider::Codex => continue,
                    Provider::Antigravity => agy_sign_in(
                        &home.path,
                        "ya29.synthetic-edge",
                        "edge@example.invalid",
                        EXPIRED,
                    ),
                    Provider::Cursor => cursor_sign_in(&share, "synthetic|cursor-edge", 1),
                    Provider::Grok => grok_sign_in(&home, "synthetic-grok-edge", EXPIRED),
                    Provider::Claude => unreachable!(),
                }
                service.sign_ins.forget(provider, &home);
                let row = ask(&mut service, 3000);
                assert!(!row.status.live, "{provider:?}: {row:?}");
                assert_eq!(row.status.unusable, Some(Unusable::Expired), "{provider:?}");
                assert_eq!(row.observed_at_ms, Some(T0), "{provider:?}");
                let expired = Words::of(provider).unwrap().expired;
                assert_eq!(row.note.as_deref(), Some(expired), "{provider:?}");
            }
        }
    }

    /// A seeded model of one home of each provider whose usage TTAM asks
    /// itself with the home's saved sign-in. Random events replace, lock or
    /// remove the saved sign-in, poll the service, and move the one worker
    /// through its own read of the sign-in and its request. After every poll
    /// the row must keep the rule of [`transition`].
    mod model {
        use super::*;
        use std::sync::{Condvar, Mutex};
        use std::thread::ThreadId;

        /// What names each of the two accounts in its sign-in.
        const NAMES: [&str; 2] = ["a@example.invalid", "b@example.invalid"];
        const AGY_TOKENS: [&str; 2] = ["ya29.synthetic-model-a", "ya29.synthetic-model-b"];
        /// Every saved sign-in has this length, so that one can replace
        /// another with the file's size and write time kept.
        const LENGTH: usize = 720;
        const SEEDS: u64 = 160;
        /// Runs at a time: each waits for its worker much of the time.
        const TOGETHER: u64 = 8;
        const STEPS: usize = 48;
        const CURSOR_VALID: u64 = 4_000_000_000;
        const GROK_SCOPE: &str = "https://auth.x.ai::b1a00492-073a-47ea-816f-4c329264a828";

        /// A provider whose reader the model runs.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Route {
            Antigravity,
            Cursor,
            Grok,
        }

        impl Route {
            /// The route of every provider asked with a home's saved sign-in.
            fn all() -> Vec<Self> {
                Provider::ALL
                    .into_iter()
                    .filter_map(|provider| {
                        let route = match provider {
                            Provider::Claude | Provider::Codex => None,
                            Provider::Antigravity => Some(Self::Antigravity),
                            Provider::Cursor => Some(Self::Cursor),
                            Provider::Grok => Some(Self::Grok),
                        };
                        assert_eq!(
                            route.is_some(),
                            provider.spec().executable.is_none(),
                            "{provider:?}"
                        );
                        route
                    })
                    .collect()
            }

            /// The account `who`'s sign-in names.
            fn account(self, who: usize) -> Account {
                match self {
                    Self::Antigravity | Self::Cursor => Account::of(Some(NAMES[who])),
                    Self::Grok => crate::grok_sign_in::tests::account(NAMES[who]),
                }
            }

            /// The access token of `who`'s sign-in.
            fn token(self, who: usize, valid: bool) -> String {
                match self {
                    Self::Antigravity => AGY_TOKENS[who].into(),
                    // Its saved expiry says whether it is valid.
                    Self::Grok => crate::grok_sign_in::tests::token_of(NAMES[who], CURSOR_VALID),
                    Self::Cursor => crate::cursor_sign_in::tests::token_of(
                        NAMES[who],
                        if valid { CURSOR_VALID } else { 1 },
                    ),
                }
            }

            fn content(self, file: File) -> Option<String> {
                let json = match (self, file) {
                    (_, File::Absent) => return None,
                    (_, File::Damaged) => return Some("x".repeat(LENGTH)),
                    (Self::Antigravity, File::Unnamed) => format!(
                        r#"{{"token":{{"access_token":"ya29.synthetic-model-u","expiry":"{VALID}"}},"auth_method":"consumer","pad":""#
                    ),
                    (Self::Antigravity, File::DamagedOf { who }) => format!(
                        r#"{{"token":{{"access_token":"{}","expiry":"some day"}},"auth_method":"consumer","id_token_email":"{}","pad":""#,
                        AGY_TOKENS[who], NAMES[who]
                    ),
                    (Self::Antigravity, File::Named { who, valid }) => format!(
                        r#"{{"token":{{"access_token":"{}","expiry":"{}"}},"auth_method":"consumer","id_token_email":"{}","pad":""#,
                        AGY_TOKENS[who],
                        if valid { VALID } else { EXPIRED },
                        NAMES[who]
                    ),
                    (Self::Cursor, File::Unnamed) => format!(
                        r#"{{"accessToken":"{}","pad":""#,
                        crate::cursor_sign_in::tests::jwt(&format!(r#"{{"exp":{CURSOR_VALID}}}"#))
                    ),
                    (Self::Cursor, File::DamagedOf { who }) => format!(
                        r#"{{"accessToken":"{}","refreshToken":"synthetic-model-refresh","pad":""#,
                        crate::cursor_sign_in::tests::jwt(&format!(
                            r#"{{"sub":"{}"}}"#,
                            NAMES[who]
                        ))
                    ),
                    (Self::Cursor, File::Named { who, valid }) => format!(
                        r#"{{"accessToken":"{}","refreshToken":"synthetic-model-refresh","pad":""#,
                        self.token(who, valid)
                    ),
                    // Padded inside the login: another key beside it would
                    // be another login.
                    (Self::Grok, File::Unnamed) => format!(
                        r#"{{"{GROK_SCOPE}":{{"key":"{}","expires_at":"{VALID}","auth_mode":"oidc","pad":""#,
                        crate::token_usage::tests::jwt(&format!(r#"{{"exp":{CURSOR_VALID}}}"#))
                    ),
                    (Self::Grok, File::DamagedOf { who }) => format!(
                        r#"{{"{GROK_SCOPE}":{{"key":"{}","expires_at":"some day","auth_mode":"oidc","user_id":"{}","principal_type":"User","principal_id":"{}","team_id":"synthetic-team","pad":""#,
                        self.token(who, true),
                        NAMES[who],
                        NAMES[who]
                    ),
                    (Self::Grok, File::Named { who, valid }) => format!(
                        r#"{{"{GROK_SCOPE}":{{"key":"{}","expires_at":"{}","auth_mode":"oidc","user_id":"{}","principal_type":"User","principal_id":"{}","team_id":"synthetic-team","pad":""#,
                        self.token(who, valid),
                        if valid { VALID } else { EXPIRED },
                        NAMES[who],
                        NAMES[who]
                    ),
                };
                let close = if self == Self::Grok { "\"}}" } else { "\"}" };
                Some(format!(
                    "{json}{}{close}",
                    "p".repeat(LENGTH - json.len() - close.len())
                ))
            }

            /// The `n`th answer, whose first window reports a share of the
            /// plan that no other answer does, and that share.
            fn answer(self, n: usize) -> (f64, Vec<u8>) {
                let remaining = (n + 1) as f64 / 1024.0;
                let used = (1.0 - remaining) * 100.0;
                let answer = match self {
                    Self::Antigravity => format!(
                        r#"{{"buckets":[{{"bucketId":"gemini-5h","window":"5h","remainingFraction":{remaining}}}]}}"#
                    ),
                    Self::Cursor => format!(r#"{{"planUsage":{{"totalPercentUsed":{used}}}}}"#),
                    Self::Grok => format!(r#"{{"config":{{"creditUsagePercent":{used}}}}}"#),
                };
                (used, answer.into_bytes())
            }

            fn words(self) -> &'static Words {
                match self {
                    Self::Antigravity => &AGY_WORDS,
                    Self::Cursor => &crate::cursor_usage::WORDS,
                    Self::Grok => &crate::grok_usage::WORDS,
                }
            }

            /// A service for one home of the provider, whose reader asks
            /// through `transport` and runs `hook` before it reads the
            /// sign-in, and the path of the sign-in file.
            fn service(
                self,
                root: &Path,
                transport: Transport,
                hook: impl Fn(Cancel<'_>) + Send + Sync + 'static,
            ) -> (Live, PathBuf) {
                let transport = Box::new(transport);
                match self {
                    Self::Antigravity => {
                        let home = home(root, "antigravity");
                        let path = home.path.join(crate::antigravity_sign_in::TOKEN_FILE);
                        let mut service = agy_service(vec![home], scripted(vec![], false).0);
                        service.sources[Provider::Antigravity] = Some(Ok(Source::Reader(
                            Reader::Antigravity(Arc::new(QuotaReader::with_hook(transport, hook))),
                        )));
                        (service, path)
                    }
                    Self::Cursor => {
                        let (mut service, _) = cursor_service(root, scripted(vec![], false).0);
                        let path = crate::cursor_sign_in::tests::auth_file(root);
                        fs::create_dir_all(path.parent().unwrap()).unwrap();
                        service.sources[Provider::Cursor] = Some(Ok(Source::Reader(
                            Reader::Cursor(Arc::new(UsageReader::with_hook(transport, hook))),
                        )));
                        (service, path)
                    }
                    Self::Grok => {
                        let (mut service, home) = grok_service(root, scripted(vec![], false).0);
                        let path = home.path.join(crate::grok_sign_in::AUTH_FILE);
                        service.sources[Provider::Grok] = Some(Ok(Source::Reader(Reader::Grok(
                            Arc::new(BillingReader::with_hook(transport, hook)),
                        ))));
                        (service, path)
                    }
                }
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum File {
            Absent,
            Named {
                who: usize,
                valid: bool,
            },
            Unnamed,
            /// Names no account.
            Damaged,
            /// Names `who`'s account, but cannot be used.
            DamagedOf {
                who: usize,
            },
        }

        /// What a read of the sign-in finds.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Found {
            Unreadable,
            Absent,
            Unnamed,
            Named { who: usize, valid: bool },
            DamagedOf { who: usize },
        }

        /// What a row says of the sign-in.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Names {
            Absent,
            Unnamed,
            Named(usize),
        }

        impl File {
            fn names(self) -> Option<Names> {
                match self {
                    Self::Absent => Some(Names::Absent),
                    Self::Named { who, .. } | Self::DamagedOf { who } => Some(Names::Named(who)),
                    Self::Unnamed => Some(Names::Unnamed),
                    Self::Damaged => None,
                }
            }
        }

        /// Where the worker waits for the test: before it reads the
        /// sign-in, and with its request. Either wait ends when the worker
        /// is cancelled.
        #[derive(Default)]
        struct Gates {
            at: Mutex<At>,
            moved: Condvar,
        }

        #[derive(Default)]
        struct At {
            waiting: Option<Waiting>,
            release: Option<Release>,
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Waiting {
            Read,
            /// With the token of this account, `None` for another.
            Send(Option<usize>),
        }

        enum Release {
            Read,
            Answer(Result<Vec<u8>, HttpError>),
        }

        impl Gates {
            fn wait(&self, waiting: Waiting, cancel: Cancel<'_>) -> Option<Release> {
                let mut at = self.at.lock().unwrap();
                at.waiting = Some(waiting);
                self.moved.notify_all();
                let began = Instant::now();
                loop {
                    let release = at.release.take();
                    let cancelled = cancel.iter().any(|flag| flag.load(Ordering::Relaxed));
                    if release.is_some() || cancelled || began.elapsed() > LINGER {
                        at.waiting = None;
                        self.moved.notify_all();
                        return release;
                    }
                    at = self
                        .moved
                        .wait_timeout(at, Duration::from_millis(5))
                        .unwrap()
                        .0;
                }
            }

            fn release(&self, release: Release) {
                let mut at = self.at.lock().unwrap();
                assert!(at.waiting.is_some(), "a release for a worker at no gate");
                at.release = Some(release);
                self.moved.notify_all();
            }

            fn waiting(&self) -> Option<Waiting> {
                let at = self.at.lock().unwrap();
                at.release.is_none().then_some(at.waiting).flatten()
            }
        }

        struct Transport {
            gates: Arc<Gates>,
            route: Route,
        }

        impl crate::http::Transport for Transport {
            fn send(
                &self,
                request: Request,
                cancel: Cancel<'_>,
            ) -> Result<crate::http::Response, HttpError> {
                let who = (0..NAMES.len())
                    .position(|who| request.bearer.is(&self.route.token(who, true)));
                match self.gates.wait(Waiting::Send(who), cancel) {
                    Some(Release::Answer(answer)) => answer.map(Into::into),
                    Some(Release::Read) | None => Err(HttpError::Cancelled),
                }
            }
        }

        /// One attempt, in the order they started.
        #[derive(Default)]
        struct Try {
            /// The account of the sign-in the check saw when it started.
            asked_for: Option<Account>,
            /// What it read, at which step.
            read: Option<(Found, usize)>,
            /// What it read again once its answer came, at which step.
            confirmed: Option<(Found, usize)>,
            finished: bool,
            /// Cancelled because a check saw another sign-in.
            void: bool,
        }

        struct Model {
            file: File,
            locked: Option<Unreadable>,
            /// The step of the latest write or removal of the file that its
            /// stamp shows, and the file it left.
            changed_at: usize,
            shown: File,
            /// The step of the latest poll whose check could read the file.
            checked_at: usize,
            mtimes: u64,
            tries: Vec<Try>,
            /// The share each answer reports, and the attempt it went to.
            answers: Vec<(f64, usize)>,
            running: Option<(ThreadId, usize)>,
            log: Vec<String>,
            /// Polls whose row was live, which a model that exercises the
            /// rule has.
            live: usize,
        }

        impl Model {
            fn found(&self) -> Found {
                match self.file {
                    _ if self.locked.is_some() => Found::Unreadable,
                    File::Absent => Found::Absent,
                    File::Named { who, valid } => Found::Named { who, valid },
                    File::Unnamed => Found::Unnamed,
                    File::Damaged => Found::Unreadable,
                    File::DamagedOf { who } => Found::DamagedOf { who },
                }
            }

            /// The newest attempt that finished for the sign-in seen.
            fn newest(&self) -> Option<usize> {
                (0..self.tries.len())
                    .rev()
                    .find(|&i| self.tries[i].finished && !self.tries[i].void)
            }
        }

        struct Rng(u64);

        impl Rng {
            fn below(&mut self, n: usize) -> usize {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                (self.0 % n as u64) as usize
            }
        }

        #[derive(Debug)]
        enum Event {
            /// `hidden`: behind a stamp that does not show the change.
            Write {
                file: File,
                keep_time: bool,
                hidden: bool,
            },
            Remove,
            Lock,
            Unlock,
            Poll {
                advance: u64,
                force: bool,
            },
            Read,
            Answer(u8),
        }

        fn locks_work() -> bool {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("probe");
            fs::write(&path, "probe").unwrap();
            let lock = Unreadable::new(&path);
            let works = fs::read(&path).is_err();
            drop(lock);
            works
        }

        /// Wait until the worker waits at a gate or has ended, and note
        /// when it has ended. A cancelled worker leaves its gate by itself,
        /// so it is waited for until it has ended: a release sent to it as
        /// it leaves would reach no gate.
        fn sync(service: &Live, gates: &Gates, model: &mut Model) {
            let began = Instant::now();
            loop {
                let (ended, cancelled) =
                    service.slots[0]
                        .task
                        .as_ref()
                        .map_or((true, false), |task| {
                            (
                                task.worker.is_finished(),
                                task.cancel.load(Ordering::Relaxed),
                            )
                        });
                {
                    let at = gates.at.lock().unwrap();
                    if at.release.is_none() && (ended || at.waiting.is_some() && !cancelled) {
                        break;
                    }
                }
                assert!(
                    began.elapsed() < HANG,
                    "the worker did not move:\n{}",
                    model.log.join("\n")
                );
                thread::sleep(Duration::from_millis(1));
            }
            if let (Some(task), Some((_, index))) = (&service.slots[0].task, model.running)
                && task.worker.is_finished()
            {
                model.tries[index].finished = true;
            }
        }

        /// The polls of the run whose row was live.
        fn run(route: Route, seed: u64, locks: bool) -> usize {
            let temp = TempDir::new().unwrap();
            let gates = Arc::new(Gates::default());
            let hook = Arc::clone(&gates);
            let transport = Transport {
                gates: Arc::clone(&gates),
                route,
            };
            let (mut service, path) = route.service(temp.path(), transport, move |cancel| {
                hook.wait(Waiting::Read, cancel);
            });
            let mut model = Model {
                file: File::Absent,
                locked: None,
                changed_at: 0,
                shown: File::Absent,
                checked_at: 0,
                mtimes: 0,
                tries: Vec::new(),
                answers: Vec::new(),
                running: None,
                log: Vec::new(),
                live: 0,
            };
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut at_ms = 1000;
            for step in 1..=STEPS {
                // Weighted toward what makes a reading and then disturbs it.
                let waiting = gates.waiting();
                let mut events: Vec<(usize, Event)> = vec![(
                    4,
                    Event::Poll {
                        advance: [0, CADENCE_MS, 3 * CADENCE_MS, 10 * CADENCE_MS][rng.below(4)],
                        force: rng.below(3) == 0,
                    },
                )];
                if model.locked.is_none() {
                    let file = [
                        File::Named {
                            who: 0,
                            valid: true,
                        },
                        File::Named {
                            who: 0,
                            valid: true,
                        },
                        File::Named {
                            who: 1,
                            valid: true,
                        },
                        File::Named {
                            who: 1,
                            valid: true,
                        },
                        File::Named {
                            who: rng.below(2),
                            valid: false,
                        },
                        File::Unnamed,
                        File::Damaged,
                        File::DamagedOf { who: rng.below(2) },
                    ][rng.below(8)];
                    let keep_time = model.file != File::Absent && rng.below(2) == 0;
                    // A stamp can hide a rewrite, never a file appearing.
                    let hidden = model.file != File::Absent && rng.below(3) == 0;
                    events.push((
                        3,
                        Event::Write {
                            file,
                            keep_time,
                            hidden,
                        },
                    ));
                    if model.file != File::Absent {
                        events.push((1, Event::Remove));
                        if locks {
                            let lock = if waiting == Some(Waiting::Read) { 3 } else { 1 };
                            events.push((lock, Event::Lock));
                        }
                    }
                } else {
                    events.push((3, Event::Unlock));
                }
                match waiting {
                    Some(Waiting::Read) => events.push((4, Event::Read)),
                    Some(Waiting::Send(_)) => {
                        events.push((4, Event::Answer([0, 0, 0, 0, 1, 2][rng.below(6)])))
                    }
                    None => {}
                }
                let mut pick = rng.below(events.iter().map(|(weight, _)| weight).sum());
                let index = events
                    .iter()
                    .position(|(weight, _)| {
                        let here = pick < *weight;
                        pick = pick.saturating_sub(*weight);
                        here
                    })
                    .unwrap();
                let (_, event) = events.swap_remove(index);
                model.log.push(format!("{step}: {event:?}"));
                match event {
                    // A write in place gets a write time of its own, so that
                    // a stamp hides a change only when the event says so.
                    Event::Write {
                        file,
                        keep_time,
                        hidden,
                    } => {
                        if hidden {
                            crate::account_usage::tests::hide_changes(&path);
                        } else {
                            crate::account_usage::tests::show_changes(&path);
                        }
                        let content = route.content(file).unwrap();
                        if keep_time {
                            crate::sign_in::tests::replace_keeping_time(&path, &content, true);
                        } else {
                            model.mtimes += 1;
                            fs::write(&path, content).unwrap();
                            fs::File::options()
                                .write(true)
                                .open(&path)
                                .unwrap()
                                .set_modified(
                                    std::time::SystemTime::UNIX_EPOCH
                                        + Duration::from_secs(1_700_000_000 + model.mtimes),
                                )
                                .unwrap();
                        }
                        model.file = file;
                        // A stamp hidden after a change it showed, before a
                        // check saw that change, still shows it: the next
                        // check reads the file as it is then.
                        if !hidden || model.changed_at > model.checked_at {
                            model.changed_at = step;
                            model.shown = file;
                        }
                    }
                    Event::Remove => {
                        crate::account_usage::tests::show_changes(&path);
                        fs::remove_file(&path).unwrap();
                        model.file = File::Absent;
                        model.changed_at = step;
                        model.shown = File::Absent;
                    }
                    Event::Lock => model.locked = Some(Unreadable::new(&path)),
                    Event::Unlock => model.locked = None,
                    Event::Read => {
                        let (_, index) = model.running.unwrap();
                        let found = Some((model.found(), step));
                        // The second read of an attempt is the one after its answer.
                        let attempt = &mut model.tries[index];
                        if attempt.read.is_none() {
                            attempt.read = found;
                        } else {
                            attempt.confirmed = found;
                        }
                        gates.release(Release::Read);
                    }
                    Event::Answer(kind) => {
                        let (_, index) = model.running.unwrap();
                        let answer = match kind {
                            0 => {
                                let (used, answer) = route.answer(model.answers.len());
                                model.answers.push((used, index));
                                Ok(answer)
                            }
                            1 => Err(HttpError::status(500)),
                            _ => Err(HttpError::TimedOut),
                        };
                        gates.release(Release::Answer(answer));
                    }
                    Event::Poll { advance, force } => {
                        at_ms += advance;
                        let row = service.poll(at_ms, force, &[]).remove(0);
                        let seen = service.slots[0].seen.map(|seen| seen.account);
                        check(route, &model, &row, seen, seed, step);
                        if model.locked.is_none() {
                            model.checked_at = step;
                        }
                        model.live += usize::from(row.status.live);
                        if let Some(task) = &service.slots[0].task {
                            let id = task.worker.thread().id();
                            if model.running.is_none_or(|(running, _)| running != id) {
                                model.tries.push(Try {
                                    asked_for: seen,
                                    ..Try::default()
                                });
                                model.running = Some((id, model.tries.len() - 1));
                            }
                            if task.cancel.load(Ordering::Relaxed) {
                                let (_, index) = model.running.unwrap();
                                model.tries[index].void = true;
                            }
                        }
                    }
                }
                sync(&service, &gates, &mut model);
                // A token goes only with a request for the account whose
                // sign-in the check saw.
                if let Some(Waiting::Send(who)) = gates.waiting() {
                    let (_, index) = model.running.unwrap();
                    let token_of = who.map(|who| route.account(who));
                    assert!(
                        token_of.is_some() && token_of == model.tries[index].asked_for,
                        "{route:?} seed {seed}, step {step}: a request with the token of {who:?} for {:?}
events:
{}",
                        model.tries[index].asked_for,
                        model.log.join(
                            "
"
                        )
                    );
                }
            }
            service.shutdown();
            crate::account_usage::tests::show_changes(&path);
            model.live
        }

        /// The rule, after every poll, in what a user sees of the row, which
        /// names the sign-in of `seen`.
        fn check(
            route: Route,
            model: &Model,
            row: &AccountUsage,
            seen: Option<Account>,
            seed: u64,
            step: usize,
        ) {
            macro_rules! fail {
                ($($why:tt)*) => {
                    panic!(
                        "{route:?} seed {seed}, step {step}: {}\n{row:?}\nevents:\n{}",
                        format!($($why)*),
                        model.log.join("\n")
                    )
                };
            }
            let shown = row.windows.first().map(|window| {
                model
                    .answers
                    .iter()
                    .find(|(used, _)| *used == window.used_percent)
                    .map(|(_, index)| *index)
                    .unwrap_or_else(|| fail!("a reading that no answer gave"))
            });
            // A reading shown is one asked with a usable sign-in of its
            // account, and that still was one once the answer came: a
            // change the stamp does not show is not seen by a check.
            let named = shown.map(|index| {
                let attempt = &model.tries[index];
                match (attempt.read, attempt.confirmed) {
                    (
                        Some((Found::Named { who, valid: true }, _)),
                        Some((
                            Found::Named {
                                who: again,
                                valid: true,
                            },
                            at,
                        )),
                    ) if again == who => (who, at),
                    other => fail!("a reading asked with a sign-in read as {other:?}"),
                }
            });
            // It is the reading of the account the row names, live or cached.
            if let Some((who, _)) = named
                && seen != Some(route.account(who))
            {
                fail!("the reading of account {who} for the sign-in of {seen:?}");
            }
            // Live only with a reading, and never after a newer finished
            // attempt found a sign-in that names anything but the reading's
            // account, before its request or once its answer came. A sign-in
            // it could not read, or found expired, says nothing of whose the
            // reading is.
            if row.status.live {
                let Some(index) = shown else {
                    fail!("live without a reading")
                };
                let who = named.map(|(who, _)| who);
                let names_another = |found: Option<(Found, usize)>| match found {
                    Some((Found::Named { who: read, .. } | Found::DamagedOf { who: read }, _)) => {
                        Some(read) != who
                    }
                    Some((Found::Unnamed | Found::Absent, _)) => true,
                    Some((Found::Unreadable, _)) | None => false,
                };
                if let Some(newer) = (index + 1..model.tries.len()).find(|&newer| {
                    let attempt = &model.tries[newer];
                    attempt.finished
                        && !attempt.void
                        && (names_another(attempt.read) || names_another(attempt.confirmed))
                }) {
                    fail!(
                        "live with attempt {index}'s reading after attempt {newer} read another sign-in"
                    );
                }
            }
            // A sign-in state shown without an error or a query out is the
            // one saved, unless the stamp has not shown its change: a check
            // sees every change the stamp shows, also one that keeps the
            // file's size and write time.
            if row.status.error.is_some() || row.status.refreshing || model.locked.is_some() {
                return;
            }
            let newest_read = model
                .newest()
                .and_then(|index| model.tries[index].read)
                .map(|(_, at)| at);
            let claim = match (
                named,
                row.status.unusable,
                row.status.unavailable.as_deref(),
            ) {
                (Some((who, at)), _, _) => Some((Names::Named(who), at)),
                (None, Some(Unusable::Unnamed), _) => newest_read.map(|at| (Names::Unnamed, at)),
                (None, _, Some(reason)) if reason == route.words().no_sign_in => {
                    newest_read.map(|at| (Names::Absent, at))
                }
                _ => None,
            };
            if let (Some((claim, read_at)), Some(saved)) = (claim, model.shown.names())
                && claim != saved
                && model.changed_at > read_at
            {
                fail!(
                    "shows {claim:?}, read at step {read_at}, for a sign-in saved as {saved:?} at step {}",
                    model.changed_at
                );
            }
        }

        #[test]
        fn random_sign_in_changes_never_leave_a_row_live_for_another_attempt_or_account() {
            let locks = locks_work();
            for route in Route::all() {
                let some = move |first| {
                    let seeds = (first..=SEEDS).step_by(TOGETHER as usize);
                    seeds.map(|seed| run(route, seed, locks)).sum::<usize>()
                };
                let live: usize = thread::scope(|scope| {
                    let parts = (1..=TOGETHER).map(|first| scope.spawn(move || some(first)));
                    let parts: Vec<_> = parts.collect();
                    parts.into_iter().map(|part| part.join().unwrap()).sum()
                });
                assert!(live > 0, "{route:?}: no row was ever live");
            }
        }
    }
}
