//! Refusals: a service that turns a request away for now. Grok stands for
//! every reader; Claude's own shapes are in its resets tests.

use super::*;

/// Whether `u` at `at_ms` asks the service again, by `asked`.
fn asks_on_u(service: &mut Live, at_ms: u64, asked: &std::sync::atomic::AtomicUsize) -> bool {
    let before = asked.load(Ordering::SeqCst);
    service.poll(at_ms, true, &[]);
    settle(service, at_ms, &[]);
    asked.load(Ordering::SeqCst) > before
}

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
