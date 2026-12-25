//! When Claude Code is started: to renew a sign-in, or to answer in the service's
//! place.

use super::*;

/// Every running query delivered, then a poll that starts none.
fn settled(service: &mut Live, at_ms: u64) -> AccountUsage {
    service.service.settle();
    service.poll(at_ms, false, &[]).remove(0)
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
    let routes =
        |anthropic: &Service| ["profile", "usage", "resets"].map(|route| anthropic.count(route));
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
    let unusable: Act = |file| crate::providers::rewrite(file, r#"{"mcpOAuth":{"synthetic":{}}}"#);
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
    let routes =
        |anthropic: &Service| ["profile", "usage", "resets"].map(|route| anthropic.count(route));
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
    use crate::claude_sign_in::tests::{ORGANIZATION, account_file, credentials};
    use crate::files::tests::opens_of;
    let (first, other) = (
        "00000000-0000-4000-8000-00000000c1a0",
        "00000000-0000-4000-8000-00000000c1a1",
    );
    let temp = TempDir::new().unwrap();
    let home = claude_home(temp.path(), first);
    let account = home.path.join(".claude.json");
    let (mut service, anthropic, _) = claude_web(temp.path(), &home);
    service.sources[Provider::Claude] = Some(Ok(Source::Child(mock_launcher("claude-success"))));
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

/// A Claude Code that is told to fetch nothing renews no sign-in, and the
/// row says how to sign in again.
#[test]
fn a_renewal_by_a_claude_code_that_fetches_nothing_says_so() {
    use crate::claude_sign_in::tests::{ACCOUNT, credentials};
    let temp = TempDir::new().unwrap();
    let home = claude_home(temp.path(), ACCOUNT);
    fs::write(
        home.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
        credentials(Some(ACCOUNT), 1_000_000_000_000),
    )
    .unwrap();
    let (mut service, ..) = claude_web(temp.path(), &home);
    let mut launcher = mock_launcher("claude-success");
    let quiet = "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC";
    launcher.inherit.push((quiet.into(), "1".into()));
    service.sources[Provider::Claude] = Some(Ok(Source::Child(launcher)));
    let row = run(&mut service, 1000, false);
    assert_eq!(row.status.unusable, Some(Unusable::Expired), "{row:?}");
    let said = Some(crate::claude_usage::NOT_RENEWED_OFFLINE);
    assert_eq!(row.status.unavailable.as_deref(), said);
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
