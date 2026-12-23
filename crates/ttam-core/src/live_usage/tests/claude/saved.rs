//! The usage answer that Claude Code saved, and the status line's record of it,
//! beside TTAM's own requests.

use super::*;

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
            anthropic.then_profile(std::iter::repeat_with(|| Err(HttpError::Unreachable)).take(3));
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
