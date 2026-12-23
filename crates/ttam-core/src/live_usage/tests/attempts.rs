//! The row after every kind of finished attempt, for every state it was in before.

use super::*;

/// [`at`] `ms`, with a wall clock that reads `ms` then.
fn moment(ms: u64) -> Moment {
    Moment {
        at: at(ms),
        at_ms: ms,
    }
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
        Kind::ProviderReading => Attempt::Provider(Answer::Reading(reading_at(ATTEMPT_AT, 20.0))),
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
fn expected(kind: Kind, named: bool, unread: bool) -> (bool, Shows, Option<&'static str>, bool) {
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
        Kind::ProviderSignedOut if unread => (true, Shows::Before, Some(SIGNED_OUT_UNREAD), false),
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
                    let case =
                        format!("{kind:?} seen {account:?} unread {unread} before {before_index}");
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
