//! Claude's usage service: its answers, its refusals and whose they are.

mod program;
mod saved;

use super::*;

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

fn claude_resets(grants: &[String]) -> Result<Vec<u8>, HttpError> {
    use crate::claude_usage::tests::{answer, program};
    Ok(answer(&program(grants)).into_bytes())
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
                                fs::write(&changed, credentials(Some(ACCOUNT), 40_000_000_000_000))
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
            Change::Renewal => save_credentials(home, (ACCOUNT, ORGANIZATION), EXPIRES_AT_MS + 1),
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
                (Change::AccountFileOnly, When::BetweenPolls) => &[Some(1), None, None, None, None],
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
        answer(r#"{"eligible":false,"ineligible_reason":"unavailable","grants":[]}"#).into_bytes();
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
/// taken and nothing else starts. A home that is gone has none. Once they
/// are gone the same account is a new sign-in, asked afresh.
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

    let away = temp.path().join("away");
    fs::rename(&home.path, &away).unwrap();
    let gone = service.poll(3_600_000, false, &[]).remove(0);
    assert_eq!(gone.status.unusable, None, "{gone:?}");
    fs::rename(&away, &home.path).unwrap();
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
