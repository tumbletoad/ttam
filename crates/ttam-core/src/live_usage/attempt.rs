//! What one attempt to ask a home's usage found, and how the answer of each route
//! becomes an attempt.

use super::program::NoProgram;
use super::route::Turn;
use crate::claude_usage::{Found, Halves, Outcome};
use crate::model::{AccountReading, AccountStatus, AccountUsage, Home, Provider, Resets, Unusable};
use crate::sign_in::{Account, AccountId};
use crate::token_usage::{Failure, NotAsked, Query, TurnedAway, Words};
use std::time::Duration;

/// The wait after a refusal that does not say how long, doubled with each
/// refusal in a row, up to [`crate::http::RETRY_AFTER_MAX`]. Claude Code
/// 2.1.330 waits the same.
pub(super) const REFUSED_WAIT: Duration = Duration::from_secs(5 * 60);
/// The largest share added at random to a refusal's wait, so that the homes
/// and the TTAMs a service turned away do not all ask again at once.
pub(super) const JITTER_MAX: f64 = 0.2;
/// Why a Claude home found only from a running process shows its sign-in
/// expired: Claude Code is not started there to renew it.
const FOUND_EXPIRED: &str = "Sign-in expired: the Claude Code that uses this home renews it. TTAM starts none in a home it found only from a running process.";
/// Why a Claude home shows its sign-in expired while provider programs are
/// turned off.
const OFF_EXPIRED: &str = "Sign-in expired: the Claude Code that uses this home renews it. TTAM starts none: provider programs are turned off.";
/// Why a Claude home's reading by its usage service is no longer live once
/// TTAM finds that it may not use the home's saved sign-in.
pub(super) const TO_CHILD: &str = "TTAM may no longer use this home's saved Claude sign-in, so Claude Code is asked for its usage instead.";

/// What a home's account answered a live query.
#[derive(Debug)]
pub(super) enum Answer {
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
    pub(super) fn plan(&self) -> Option<&str> {
        match self {
            Self::Reading(reading) => reading.row.plan.as_deref(),
            Self::Unavailable { plan, .. } => plan.as_deref(),
            Self::Resets(_) => None,
        }
    }

    pub(super) fn unavailable(reason: &str, plan: Option<String>, at_ms: u64) -> Self {
        Self::Unavailable {
            reason: reason.into(),
            plan,
            at_ms,
            signed_out: false,
        }
    }

    pub(super) fn signed_out(reason: &str, at_ms: u64) -> Self {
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
pub(super) enum Attempt {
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
pub(super) enum Done {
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
pub(super) struct ClaudeAttempt {
    pub(super) usage: Option<Attempt>,
    pub(super) resets: Option<Attempt>,
    pub(super) turn: Turn,
}

/// A service turned a request away for now.
#[derive(Clone, Copy, Debug)]
pub(super) struct Refusal {
    pub(super) seen: TurnedAway,
    /// The wait it asked for, when it said one.
    pub(super) retry_after: Option<Duration>,
    pub(super) words: &'static Words,
}

impl Refusal {
    /// What the service did.
    pub(super) fn said(&self) -> &'static str {
        self.words.turned_away(self.seen)
    }

    /// How long no request goes after it, the `in_a_row`th refusal without
    /// an answer between: the wait it asked for when it said one, else
    /// [`REFUSED_WAIT`] doubled with each refusal in a row; at most an hour,
    /// and `jitter`, a share up to [`JITTER_MAX`], more.
    pub(super) fn wait(&self, in_a_row: u32, jitter: f64) -> Duration {
        self.retry_after
            .unwrap_or_else(|| REFUSED_WAIT.saturating_mul(1 << in_a_row.saturating_sub(1).min(8)))
            .min(crate::http::RETRY_AFTER_MAX)
            .mul_f64(1.0 + jitter.clamp(0.0, JITTER_MAX))
    }
}

/// A share of a wait from 0 to [`JITTER_MAX`], at random.
pub(super) fn jitter() -> f64 {
    getrandom::u32().map_or(0.0, |random| {
        f64::from(random) / f64::from(u32::MAX) * JITTER_MAX
    })
}

pub(super) fn source_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "Claude Code usage query",
        Provider::Codex => "Codex app-server account query",
        Provider::Antigravity => "Antigravity quota summary",
        Provider::Cursor => "Cursor period usage",
        Provider::Grok => "Grok billing",
    }
}

pub(super) fn empty(provider: Provider, home: &Home) -> AccountUsage {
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
        output: None,
        sign_in: None,
    }
}

/// The attempt of a query that read a home's saved sign-in itself, said in
/// the reader's `words`, with what the provider answered read as `answer`
/// says.
pub(super) fn endpoint_attempt<R>(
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

/// The attempt of a Claude home that Claude Code answered.
pub(super) fn claude_child(attempt: Attempt) -> Done {
    ClaudeAttempt {
        usage: Some(attempt),
        resets: None,
        turn: Turn::Child,
    }
    .into()
}

/// The attempt of a Claude home that asked Claude's usage service, or found
/// that it may not, where Claude Code may be started unless `no_program`.
pub(super) fn web_attempt(web: crate::claude_usage::Web, no_program: Option<NoProgram>) -> Done {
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

/// The usage `reading` of `provider`'s `home`, said in its `words`.
pub(super) fn usage_reading(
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
pub(super) fn resets_answer(found: Found) -> Answer {
    match found {
        Found::Resets(resets) => Answer::Resets(resets),
        Found::NotEligible { observed_at_ms } => {
            Answer::unavailable(crate::claude_usage::NOT_ELIGIBLE, None, observed_at_ms)
        }
    }
}
