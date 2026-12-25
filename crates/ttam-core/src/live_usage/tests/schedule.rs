//! When each home is asked, and which queries run at the same time.

use super::*;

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
    let out =
        crate::watch::test_support::child("live_usage::tests::schedule::ending_child", "held");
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
    service.sources[Provider::Claude] = Some(Ok(Source::Child(mock_launcher("claude-success"))));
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
    assert!(
        rows.iter().all(|row| row.status.live
            && row.status.error.is_none()
            && row.observed_at_ms.is_some())
    );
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

/// The PID and creation token of the query process a Codex mock
/// started in `home` last.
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

/// A home past the bound per provider has one entry, which says why it is
/// not read, whether or not a passive reader gave it one.
#[test]
fn a_home_past_the_bound_has_one_entry() {
    let temp = TempDir::new().unwrap();
    let homes: Vec<Home> = (0..=HOMES_MAX)
        .map(|n| home(temp.path(), &format!("home-{n}")))
        .collect();
    let mut service = service(homes.clone(), "success");
    let past = crate::account_usage::capped(Provider::Codex, &homes[HOMES_MAX]).row;
    let mut rows = Vec::new();
    for _ in 0..2 {
        rows = service.poll_starting(1000, Starts::Nothing, &rows);
        assert_eq!(rows.len(), homes.len());
        assert_eq!(rows[HOMES_MAX].home_id, past.home_id);
        assert_eq!(rows[HOMES_MAX].note, past.note);
    }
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
