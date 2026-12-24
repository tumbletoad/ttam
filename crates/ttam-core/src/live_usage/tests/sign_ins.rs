//! A reading belongs to one sign-in: switches, sign-outs and sign-ins that cannot
//! be read.

use super::*;

/// Whether the first home's query has sent its answer, which the
/// service has not taken yet.
fn answer_waits(service: &Live) -> bool {
    service.slots[0]
        .task
        .as_ref()
        .is_some_and(|task| task.worker.is_finished())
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

/// A home that is gone keeps nothing it answered: back with the same
/// sign-in, it is asked as for the first time.
#[test]
fn a_home_that_is_gone_keeps_nothing_it_answered() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "first");
    let away = temp.path().join("away");
    let mut service = service(vec![home.clone()], "success");
    sign_in(&home.path, "synthetic-a");
    service.poll(1000, false, &[]);
    assert!(settle(&mut service, 1000, &[])[0].status.live);
    // A second answer waits when the home goes.
    service.poll(1000, true, &[]);
    wait_until("no answer", || answer_waits(&service));
    fs::rename(&home.path, &away).unwrap();
    let gone = service.poll(1001, false, &[]).remove(0);
    assert!(
        gone.sign_in.is_none() && gone.windows.is_empty(),
        "{gone:?}"
    );
    fs::rename(&away, &home.path).unwrap();
    let back = service.poll(1002, false, &[]).remove(0);
    assert!(
        back.sign_in.is_some() && back.windows.is_empty(),
        "{back:?}"
    );
    assert!(settle(&mut service, 1002, &[])[0].status.live);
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
    // While the query is out its home cannot be looked at, or another
    // process holds the file.
    for held in [false, true] {
        let temp = TempDir::new().unwrap();
        let share = temp.path().join("share");
        let home = home(&share, "first");
        // A sign-in that names no account: the provider's word is all there
        // is.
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
        // The next query answers as Codex does when it cannot read its
        // sign-in.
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
        if held {
            let _lock = Unreadable::new(&auth);
            if fs::read(&auth).is_ok() {
                eprintln!("skipped: this user can read any file");
                continue;
            }
            service.poll(2000, false, &[]);
        } else {
            let away = temp.path().join("away");
            fs::rename(&share, &away).unwrap();
            service.poll(2000, false, &[]);
            fs::rename(&away, &share).unwrap();
        }
        let row = service.poll(2001, false, &[]).remove(0);
        assert_eq!(row.status.unavailable, None);
        assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 42.0);
        assert!(row.status.live && row.status.error.is_none(), "{row:?}");
        service.shutdown();
    }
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
///
/// [`ACCOUNT`]: crate::claude_sign_in::tests::ACCOUNT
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
        .set_len(crate::claude_sign_in::CLAUDE_MAX as u64 + 1)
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
                    &crate::cursor_sign_in::tests::token_of("synthetic|cursor-two", 4_000_000_000),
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
    static FIRST: std::sync::Mutex<Option<(PathBuf, Option<usize>)>> = std::sync::Mutex::new(None);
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
