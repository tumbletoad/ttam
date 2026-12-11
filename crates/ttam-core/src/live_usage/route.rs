//! The order in which TTAM asks a home's plan usage: `docs/account-usage.md`,
//! "The order of routes", is its specification.

use super::{Answer, CADENCE_MS, Fact, JITTER_MAX, Slot, Work};
use crate::account_usage::Stamp;
use crate::claude_sign_in::Fingerprint;
use crate::claude_usage::{Proof, Reached};
use crate::model::{AccountReading, LIVE_FOR, Provider};
use std::time::{Duration, Instant};

/// Web attempts in a row whose requests could not reach Claude's usage
/// service before the home is read through Claude Code instead.
pub(super) const UNREACHABLE_TO_CHILD: u32 = 3;
/// How often a Claude home read through Claude Code, because the service
/// could not be reached, asks the service again instead.
const WEB_RETRY: Duration = Duration::from_secs(30 * 60);
/// The wait after a start of Claude Code that did not renew the sign-in,
/// doubled with each in a row, up to [`RENEWAL_WAIT_MAX`].
const RENEWAL_WAIT: Duration = Duration::from_secs(30 * 60);
pub(super) const RENEWAL_WAIT_MAX: Duration = Duration::from_secs(4 * 60 * 60);

/// What an attempt of a Claude home does to its [`Mode`].
#[derive(Debug)]
pub(super) enum Turn {
    /// Claude's usage service was asked: the proof the home keeps, and how
    /// the requests ended.
    Web {
        proof: Option<Proof>,
        reached: Vec<Reached>,
    },
    /// Claude Code answered.
    Child,
    /// The credentials file appeared, went or changed while Claude Code
    /// ran, so whose sign-in it answered with is not known: nothing is
    /// taken, and the home is asked again, at once the first time.
    Changed,
    /// The home may not use its saved sign-in: Claude Code is asked, at
    /// once.
    ToChild,
    /// The sign-in has expired or was rejected: Claude Code is started to
    /// renew the token `token`, at once.
    Renew {
        reached: Vec<Reached>,
        token: Fingerprint,
    },
    /// The sign-in no longer holds the token to renew, or no longer did
    /// when the renewal came to start: the service is asked at once, which
    /// reads what it holds instead.
    Replaced,
    /// It did not. `credentials`: the stamp of the credentials file then.
    NotRenewed { credentials: Option<Stamp> },
}

/// How a Claude home whose sign-in TTAM may read is asked: by Claude's usage
/// service (web mode), or by Claude Code (child mode), never both in one
/// attempt. Kept for the sign-in seen, so that another one starts over in
/// web mode.
#[derive(Debug, Default)]
pub(super) struct Mode {
    /// Whose usage the home's token reads.
    pub(super) proof: Option<Proof>,
    /// `None` in web mode.
    pub(super) child: Option<ChildMode>,
    /// Web attempts in a row whose requests could not reach the service.
    pub(super) unreachable: u32,
    /// The token that has to be renewed before the service is asked again.
    pub(super) renew: Option<Fingerprint>,
    /// Renewals in a row that did not renew.
    pub(super) not_renewed: u32,
    /// After one that did not, nothing starts or is asked for the home until
    /// this has passed or the credentials file changed.
    pub(super) held: Option<RenewalHeld>,
    /// Claude Code's last answer was not taken because the credentials file
    /// changed while it ran.
    pub(super) changed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChildMode {
    /// The home may not use its saved sign-in. Each attempt reads it first.
    SignIn,
    /// The service could not be reached: asked again instead of Claude Code
    /// from `web_at`.
    Unreachable { web_at: Instant },
}

#[derive(Debug)]
pub(super) struct RenewalHeld {
    pub(super) until: Instant,
    pub(super) credentials: Option<Stamp>,
    /// When the credentials file was last looked at.
    pub(super) looked: Option<Instant>,
}

impl Mode {
    /// Take `turn`, which an attempt finished at `at`: `threshold` web
    /// attempts in a row that cannot reach the service read the home by
    /// Claude Code. Without `program`, Claude Code is never started in the
    /// home: it stays in web mode and renews nothing. Returns whether the
    /// home is due again at once.
    pub(super) fn take(
        &mut self,
        turn: Turn,
        at: Instant,
        threshold: u32,
        jitter: f64,
        program: bool,
    ) -> bool {
        match turn {
            Turn::Web { proof, reached } => {
                self.proof = proof;
                self.reached(&reached, at, threshold, program)
            }
            Turn::Child => {
                self.changed = false;
                false
            }
            // At once only the first time: where every run of Claude Code
            // writes the file, the home is asked at the pace of a failure,
            // not process after process.
            Turn::Changed => !std::mem::replace(&mut self.changed, true),
            Turn::ToChild => {
                self.child = Some(ChildMode::SignIn);
                // Proven for web mode, which the home has left.
                self.proof = None;
                program
            }
            Turn::Renew { reached, token } => {
                self.reached(&reached, at, threshold, program);
                if program {
                    self.renew = Some(token);
                }
                program
            }
            Turn::Replaced => {
                self.renew = None;
                self.not_renewed = 0;
                self.held = None;
                // The next attempt is a web attempt, whatever the mode was:
                // it proves the token before anything is taken of it.
                self.child = None;
                true
            }
            Turn::NotRenewed { credentials } => {
                self.not_renewed = self.not_renewed.saturating_add(1);
                let wait = RENEWAL_WAIT
                    .saturating_mul(1 << (self.not_renewed - 1).min(8))
                    .mul_f64(1.0 + jitter.clamp(0.0, JITTER_MAX))
                    .min(RENEWAL_WAIT_MAX);
                self.held = Some(RenewalHeld {
                    until: at + wait,
                    credentials,
                    looked: Some(at),
                });
                false
            }
        }
    }

    /// Take how the requests of a web attempt at `at` ended, in order. Any
    /// answer returns the home to web mode and ends the misses in a row,
    /// so a miss after it is a first one; `threshold` misses in a row read
    /// the home through Claude Code, and then one in place of a query every
    /// [`WEB_RETRY`], where `program`. Returns whether the home is now read
    /// through Claude Code, which it is at once.
    pub(super) fn reached(
        &mut self,
        reached: &[Reached],
        at: Instant,
        threshold: u32,
        program: bool,
    ) -> bool {
        // The sign-in could be used, whatever came of the request.
        if self.child == Some(ChildMode::SignIn) {
            self.child = None;
        }
        if reached.is_empty()
            && let Some(ChildMode::Unreachable { web_at }) = &mut self.child
        {
            *web_at = at + WEB_RETRY;
        }
        let mut switched = false;
        for reached in reached {
            match reached {
                Reached::Answered => {
                    self.unreachable = 0;
                    self.child = None;
                }
                Reached::Unreachable => {
                    self.unreachable = self.unreachable.saturating_add(1);
                    if program && (self.child.is_some() || self.unreachable >= threshold) {
                        switched |= self.child.is_none();
                        self.child = Some(ChildMode::Unreachable {
                            web_at: at + WEB_RETRY,
                        });
                    }
                }
            }
        }
        switched
    }

    /// Whether a renewal that did not renew holds the home at `at`.
    pub(super) fn holds(&self, at: Instant) -> bool {
        self.held.as_ref().is_some_and(|held| at < held.until)
    }
}

/// How an admitted Claude home whose sign-in TTAM may read is asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    Web,
    /// Claude Code, after a read of the sign-in when `read`: one the home
    /// may use is asked with instead.
    Child {
        read: bool,
    },
    /// Claude Code, only to renew the token `token`. Its answer is not
    /// used.
    Renew {
        token: Fingerprint,
    },
}

impl Route {
    pub(super) fn work(self) -> Work {
        match self {
            Self::Web => Work::Request,
            Self::Child { .. } | Self::Renew { .. } => Work::Process,
        }
    }
}

/// Until when `passive`, the home's passive reading, keeps `slot`'s usage
/// fresh, at `at` when the wall clock says `now_ms`: only a reading of the
/// sign-in the slot saw, of a home it could look at. Of Claude, Claude Code's
/// saved answer, which TTAM's own attempt would read again, for [`LIVE_FOR`].
/// Of Codex, rollout reports newer than every limit the latest answer listed
/// (see [`newer_than_answer`]), for the wait between two queries, counted
/// from the oldest of them.
pub(super) fn passive_fresh_until(
    slot: &Slot,
    passive: Option<&AccountReading>,
    at: Instant,
    now_ms: u64,
) -> Option<Instant> {
    let generation = slot.seen.filter(|_| slot.unseen().is_none())?.generation;
    let passive = passive.filter(|passive| passive.row.sign_in == Some(generation))?;
    let (observed_ms, lasts) = match slot.provider {
        Provider::Claude => (passive.saved?.fetched_at_ms, LIVE_FOR),
        Provider::Codex => (
            newer_than_answer(&slot.state.usage, passive, now_ms)?,
            Duration::from_millis(CADENCE_MS),
        ),
        _ => return None,
    };
    fresh_for(observed_ms, now_ms, lasts).map(|left| at + left)
}

/// When the oldest of the reports in `passive` was taken that are newer than
/// the limits `usage`'s answer listed, one for each of them, at `now_ms` on
/// the wall clock. A rollout names no account, so only a reading the passive
/// reader could tie to the account (one with a live form) after an answer
/// that nothing questions counts; and a report of a window that has ended by
/// now is of the window before. `None` when one limit has no such report.
fn newer_than_answer(usage: &Fact, passive: &AccountReading, now_ms: u64) -> Option<u64> {
    let Some(Answer::Reading(answer)) = &usage.answer else {
        return None;
    };
    if usage.ended.is_some() || usage.unsure || passive.live.is_none() {
        return None;
    }
    answer
        .windows()
        .map(|asked| {
            passive
                .windows()
                .find(|report| {
                    report.same_limit(asked)
                        && (asked.observed_at_ms + 1..=now_ms).contains(&report.observed_at_ms)
                        && report.current(now_ms)
                })
                .map(|report| report.observed_at_ms)
        })
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .min()
}

/// How much longer a reading observed at `observed_ms`, fresh for `lasts`, is
/// fresh at `now_ms` on the wall clock: `None` once it is that old, and for
/// one dated after `now_ms`.
fn fresh_for(observed_ms: u64, now_ms: u64, lasts: Duration) -> Option<Duration> {
    let age = Duration::from_millis(now_ms.checked_sub(observed_ms)?);
    lasts.checked_sub(age).filter(|left| !left.is_zero())
}
