//! What TTAM knows of a home's usage, and what each finished attempt changes in
//! it: [`transition`] is the one place that decides.

use super::attempt::{Answer, Attempt, Refusal};
use super::route::Mode;
use crate::model::{Moment, Unusable, now_ms};
use crate::sign_in::{Account, Generation};
use crate::token_usage::{Failure, NotAsked, Words};
use std::time::{Duration, Instant};

/// Consecutive failures double the wait, up to this. `u` retries at once.
pub(super) const BACKOFF_MAX_MS: u64 = 5 * 60 * 1000;
/// How often an account without plan usage is asked again, in case its
/// sign-in or plan changed.
pub(super) const UNAVAILABLE_RECHECK_MS: u64 = 30 * 60 * 1000;

pub(super) const SIGNED_OUT_CONTRADICTED: &str =
    "The provider found no signed-in account, but the home's sign-in file names one.";
pub(super) const SIGNED_OUT_UNREAD: &str =
    "The provider found no signed-in account while the home's sign-in file could not be read.";
pub(super) const SIGN_IN_CHANGED: &str =
    "The home's saved sign-in changed while it was asked, so its answer was not used.";

/// The sign-in a check saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Seen {
    pub(super) generation: Generation,
    pub(super) account: Account,
    /// When the generation began after a switch, 0 for the first one.
    pub(super) since_ms: u64,
}

/// Why a finished attempt left its slot without a new answer, as the row
/// says it.
#[derive(Debug)]
pub(super) enum Fault {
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
    /// again, so a reading under [`crate::model::LIVE_FOR`] old stays live,
    /// and silent.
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
/// comes, and after any other it is live while
/// [`crate::model::AccountReading::resolve`] says so.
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

/// How the newest refresh of a fact ended, when it ended without an answer.
/// The answer before stays, with its own time.
#[derive(Debug)]
pub(super) enum Ended {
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
pub(super) struct Fact {
    /// The provider's newest answer.
    pub(super) answer: Option<Answer>,
    /// `None` when the newest refresh ended in `answer`.
    pub(super) ended: Option<Ended>,
    /// On the steady clock, so a change of the wall clock neither stalls
    /// nor floods the queries.
    pub(super) last_attempt: Option<Instant>,
    pub(super) failures: u32,
    /// When `u` asked for it, until an attempt for it starts or, of the
    /// resets, one brings them.
    pub(super) requested: Option<Instant>,
    /// Due from then on, whatever the wait: an attempt asked for the next,
    /// or the service turned it away until then.
    pub(super) soon: Option<Instant>,
    /// When the reading in `answer` was taken.
    pub(super) read_at: Option<Instant>,
    /// A fault since the latest answer questions the reading shown (see
    /// [`Fault::questions_reading`]): nothing the slot shows is live until
    /// the provider answers.
    pub(super) unsure: bool,
}

impl Fact {
    /// Take a query's answer for this generation, taken at `at`.
    pub(super) fn answered(&mut self, answer: Answer, at: Instant) {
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

    pub(super) fn failed(&mut self, fault: Fault) {
        self.unsure |= fault.questions_reading();
        self.ended = Some(Ended::Failed(fault.said()));
        self.failures = self.failures.saturating_add(1);
    }

    /// When the wait since its latest attempt ends, `None` before the
    /// first: `cadence` while it answers, doubled with each failure in a
    /// row, and a long one after an answer that it has nothing to read.
    pub(super) fn waited(&self, cadence: u64) -> Option<Instant> {
        let wait = match self.answer {
            Some(Answer::Unavailable { .. }) if self.ended.is_none() => UNAVAILABLE_RECHECK_MS,
            _ => (cadence << self.failures.min(8)).min(BACKOFF_MAX_MS.max(cadence)),
        };
        self.last_attempt
            .map(|last| last + Duration::from_millis(wait))
    }
}

#[derive(Debug, Default)]
pub(super) struct State {
    pub(super) usage: Fact,
    pub(super) unbilled_profile_ms: Option<u64>,
    /// A routed home's usage resets: read with its usage in web mode, and
    /// on their own otherwise.
    pub(super) resets: Fact,
    /// Refusals without an answer of the service between.
    pub(super) refusals: u32,
    /// The service turned the newest request away: none goes before this,
    /// also on `u`, on the steady clock, and the row names it on the wall
    /// clock. Over once the next request starts.
    pub(super) held_until: Option<Moment>,
    /// When a check first saw this sign-in: a slot not yet asked for it has
    /// waited since then.
    pub(super) seen_at: Option<Instant>,
    /// How a routed home is asked.
    pub(super) mode: Mode,
}

impl State {
    /// Preserve the provider's retry wait even when a profile update
    /// invalidates the last successful answers.
    pub(super) fn apply_profile(&mut self, profile: Option<u64>) {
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
    pub(super) fn take(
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
    pub(super) fn holds(&self, at: Instant) -> bool {
        self.held_until.is_some_and(|until| at < until.at)
    }
}
