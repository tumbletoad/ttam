//! Antigravity: the home's own sign-in, its renewal by `agy` and the keychain.

use super::*;

/// One run of the stand-in, as `mock_agy` records it: started with
/// `models` last, its input at its end, the mark of a usage query, none
/// of the variables that point `agy` elsewhere, in the temporary folder.
#[cfg(windows)]
const AGY_RUN: &str = "models stdin=closed marker=1 elsewhere= cwd=temp\n";

/// The runs of the stand-in for `agy` in `home`.
fn agy_runs(home: &Home) -> String {
    fs::read_to_string(home.path.join("synthetic-agy-runs")).unwrap_or_default()
}

/// Answers every request with [`SUMMARY`], and records whether each
/// went with the renewed token.
#[derive(Clone, Default)]
struct Bearers(Arc<std::sync::Mutex<Vec<bool>>>);

impl Transport for Bearers {
    fn send(&self, request: Request, _: Cancel<'_>) -> Result<crate::http::Response, HttpError> {
        self.0.lock().unwrap().push(request.bearer.is(AGY_RENEWED));
        summary().map(Into::into)
    }
}

/// A service for the default Antigravity home of `user`, asking through
/// `google`, whose renewals start the stand-in for `agy` in `mode` with
/// every variable that points `agy` elsewhere set in TTAM's environment.
fn agy_renewing(user: &Path, mode: &str, google: impl Transport + 'static) -> (Live, Home) {
    agy_renewing_queried(user, mode, google, &PerProvider::default())
}

/// [`agy_renewing`], asked as `queries` say, with the home added after
/// the start.
fn agy_renewing_queried(
    user: &Path,
    mode: &str,
    google: impl Transport + 'static,
    queries: &PerProvider<LiveQuery>,
) -> (Live, Home) {
    let home = home(&user.join(".gemini"), "antigravity-cli");
    let mut service = Live::new(LiveUsageService::new(None, PerProvider::default(), queries));
    service.sources[Provider::Antigravity] = Some(Ok(Source::Reader(Reader::Antigravity(
        Arc::new(QuotaReader::with_transport(Box::new(google))),
    ))));
    service.set_homes(Provider::Antigravity, std::slice::from_ref(&home));
    service.sign_ins = SignIns::new(Some(user.into()), None);
    service.timeout = HANG;
    let mut inherit: Vec<(OsString, OsString)> = AGY_ELSEWHERE
        .iter()
        .map(|name| (name.into(), "synthetic".into()))
        .collect();
    inherit.push(("TTAM_TEST_USAGE_MOCK".into(), mode.into()));
    inherit.push(("TTAM_TEST_USAGE_HOME".into(), home.path.clone().into()));
    service.agy = Some(Agy {
        program: std::env::current_exe().unwrap(),
        args: [
            "--exact",
            "live_usage::tests::mock_app_server",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ]
        .into_iter()
        .map(OsString::from)
        .collect(),
        inherit,
        started: Arc::default(),
    });
    (service, home)
}

/// An expired sign-in of the default home, read from the Credential
/// Manager, starts `agy models` once, and the quota is asked in the same
/// attempt with the token it saved.
#[cfg(windows)]
#[test]
fn an_expired_credential_manager_sign_in_is_renewed_by_agy_and_asked_with_at_once() {
    let user = TempDir::new().unwrap();
    let google = Bearers::default();
    let (mut service, home) = agy_renewing(user.path(), "agy-renew", google.clone());
    agy_credential(&home.path, "ya29.synthetic-expired", EXPIRED);
    service.poll(1000, false, &[]);
    let row = settle(&mut service, 1000, &[]).remove(0);
    assert_eq!(agy_runs(&home), AGY_RUN);
    assert_eq!(*google.0.lock().unwrap(), [true]);
    assert!(row.status.live && row.status.unusable.is_none(), "{row:?}");
    assert!(!scopes(&row).is_empty());
}

/// An expired sign-in that is another account's by the time the query reads
/// it starts no `agy`, and nothing is asked with it.
#[cfg(windows)]
#[test]
fn an_expired_sign_in_of_another_account_is_not_renewed() {
    let user = TempDir::new().unwrap();
    let google = Bearers::default();
    let (mut service, home) = agy_renewing(user.path(), "agy-renew", google.clone());
    agy_credential(&home.path, "ya29.synthetic-expired", EXPIRED);
    let query = job::Renewing {
        agy: service.agy.clone().unwrap(),
        reader: Arc::new(QuotaReader::with_transport(Box::new(google.clone()))),
        place: service.sign_ins.antigravity_place(&home),
        expected: Account::of(Some("before@example.invalid")),
        due: true,
        timeout: HANG,
    };
    query.job(&home)(&[]);
    assert_eq!(agy_runs(&home), "");
    assert!(google.0.lock().unwrap().is_empty());
}

/// With provider programs off, an expired sign-in of the default home
/// is not renewed: no `agy` starts, nothing is asked with the expired
/// token, and the row says the sign-in expired.
#[cfg(windows)]
#[test]
fn with_programs_off_an_expired_credential_manager_sign_in_starts_no_agy() {
    let user = TempDir::new().unwrap();
    let google = Bearers::default();
    let mut queries = PerProvider::<LiveQuery>::default();
    queries[Provider::Antigravity].programs = false;
    let (mut service, home) =
        agy_renewing_queried(user.path(), "agy-renew", google.clone(), &queries);
    agy_credential(&home.path, "ya29.synthetic-expired", EXPIRED);
    service.poll(1000, false, &[]);
    let row = settle(&mut service, 1000, &[]).remove(0);
    assert_eq!(
        service.agy.as_ref().unwrap().started.load(Ordering::SeqCst),
        0
    );
    assert_eq!(agy_runs(&home), "");
    assert!(google.0.lock().unwrap().is_empty());
    assert_eq!(row.status.unusable, Some(Unusable::Expired), "{row:?}");
    assert_eq!(row.status.unavailable.as_deref(), Some(AGY_WORDS.expired));
}

/// The read that finds the default home's sign-in expired decides: a
/// token file it read is not renewed, also when the file is gone right
/// after and the Credential Manager holds an expired sign-in.
#[cfg(windows)]
#[test]
fn an_expired_token_file_gone_after_its_read_starts_no_agy() {
    static TOKEN_FILE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
    /// The clock of the query's read, taken once the token file was
    /// read: it removes that file.
    fn removing() -> u64 {
        if let Some(path) = TOKEN_FILE.lock().unwrap().take() {
            fs::remove_file(path).unwrap();
        }
        1_800_000_000_000
    }
    let user = TempDir::new().unwrap();
    let (mut service, home) = agy_renewing(user.path(), "agy-renew", Bearers::default());
    service.sources[Provider::Antigravity] = Some(Ok(Source::Reader(Reader::Antigravity(
        Arc::new(QuotaReader::with_transport(Box::new(Bearers::default())).on_clock(removing)),
    ))));
    agy_credential(&home.path, "ya29.synthetic-expired", EXPIRED);
    agy_sign_in(&home.path, "ya29.synthetic-expired", AGY_EMAIL, EXPIRED);
    *TOKEN_FILE.lock().unwrap() = Some(home.path.join(crate::antigravity_sign_in::TOKEN_FILE));
    service.poll(1000, false, &[]);
    // Without polling again: a later query reads the Credential Manager.
    service.settle();
    assert!(
        TOKEN_FILE.lock().unwrap().is_none(),
        "the token file was not read"
    );
    assert_eq!(agy_runs(&home), "");
    assert_eq!(
        service.agy.as_ref().unwrap().started.load(Ordering::SeqCst),
        0
    );
}

/// A worker already cancelled starts no `agy`.
#[test]
fn a_cancelled_renewal_starts_nothing() {
    let user = TempDir::new().unwrap();
    let (service, home) = agy_renewing(user.path(), "agy-renew", Bearers::default());
    let agy = service.agy.clone().unwrap();
    agy.renew(HANG, &[Arc::new(AtomicBool::new(true))]);
    assert_eq!(agy.started.load(Ordering::SeqCst), 0);
    assert_eq!(agy_runs(&home), "");
}

/// A start that leaves the sign-in expired says so, and is followed by
/// none within the hour, also on `u`, then by one.
#[cfg(windows)]
#[test]
fn a_renewal_that_did_not_renew_is_tried_again_only_an_hour_after_it_started() {
    const HOUR: u64 = 60 * 60 * 1000;
    let user = TempDir::new().unwrap();
    let google = Bearers::default();
    let (mut service, home) = agy_renewing(user.path(), "agy-keep", google.clone());
    agy_credential(&home.path, "ya29.synthetic-expired", EXPIRED);
    service.poll(1000, false, &[]);
    let row = settle(&mut service, 1000, &[]).remove(0);
    assert_eq!(agy_runs(&home), AGY_RUN);
    assert_eq!(row.status.unusable, Some(Unusable::Expired), "{row:?}");
    let not_renewed = crate::antigravity_usage::NOT_RENEWED;
    assert_eq!(row.status.unavailable.as_deref(), Some(not_renewed));
    for at_ms in [1000 + CADENCE_MS, 1000 + HOUR - 1] {
        service.poll(at_ms, true, &[]);
        let row = settle(&mut service, at_ms, &[]).remove(0);
        assert_eq!(row.status.unavailable.as_deref(), Some(not_renewed));
    }
    assert_eq!(agy_runs(&home), AGY_RUN, "started again within the hour");
    service.poll(1000 + HOUR, true, &[]);
    settle(&mut service, 1000 + HOUR, &[]);
    assert_eq!(agy_runs(&home), AGY_RUN.repeat(2));
    assert!(google.0.lock().unwrap().is_empty());
}

/// A stand-in that never ends is ended at the deadline, with what it
/// started; it carries the mark that keeps it out of the agents table.
#[cfg(windows)]
#[test]
fn a_renewal_that_does_not_end_is_ended_at_its_deadline_with_its_descendants() {
    let user = TempDir::new().unwrap();
    let (mut service, home) = agy_renewing(user.path(), "tree", Bearers::default());
    service.timeout = Duration::from_secs(8);
    agy_credential(&home.path, "ya29.synthetic-expired", EXPIRED);
    let began = Instant::now();
    service.poll(1000, false, &[]);
    wait_until("the stand-in did not start", || {
        home.path.join("synthetic-tree").exists() && home.path.join("synthetic-leaf").exists()
    });
    let row = settle(&mut service, 1000, &[]).remove(0);
    assert!(began.elapsed() >= service.timeout);
    assert_tree_ended(&home.path);
    for name in ["synthetic-tree-marker", "synthetic-leaf-marker"] {
        assert_eq!(fs::read_to_string(home.path.join(name)).unwrap(), "1");
    }
    assert_eq!(
        row.status.unavailable.as_deref(),
        Some(crate::antigravity_usage::NOT_RENEWED)
    );
}

/// Only the default home's sign-in read from the Credential Manager is
/// renewed: a profile home and a default home with its token file are
/// not, and off Windows the Credential Manager is not read at all.
#[test]
fn no_other_antigravity_sign_in_starts_agy() {
    let user = TempDir::new().unwrap();
    let profile = home(&user.path().join("profiles"), "antigravity-acp");
    agy_sign_in(&profile.path, "ya29.synthetic-expired", AGY_EMAIL, EXPIRED);
    let (mut service, default) = agy_renewing(user.path(), "agy-renew", Bearers::default());
    service.set_homes(Provider::Antigravity, &[default.clone(), profile.clone()]);
    agy_credential(&default.path, "ya29.synthetic-expired", EXPIRED);
    // Off Windows the default home is not read without its token file.
    if cfg!(windows) {
        agy_sign_in(&default.path, "ya29.synthetic-expired", AGY_EMAIL, EXPIRED);
    }
    service.poll(1000, false, &[]);
    let rows = settle(&mut service, 1000, &[]);
    assert_eq!(agy_runs(&default), "");
    let expired = rows
        .iter()
        .filter(|row| row.status.unusable == Some(Unusable::Expired))
        .count();
    assert_eq!(expired, if cfg!(windows) { 2 } else { 1 }, "{rows:?}");
    for row in rows
        .iter()
        .filter(|row| row.status.unusable == Some(Unusable::Expired))
    {
        assert_eq!(row.status.unavailable.as_deref(), Some(AGY_WORDS.expired));
    }
}

/// The default home's sign-in in the macOS keychain: the first query's
/// read tells the checks whose it is, and the next asks with it. The
/// checks start no tool: each query reads the item once before it asks
/// and once after.
#[cfg(unix)]
#[test]
fn a_default_home_in_the_macos_keychain_is_asked_once_a_read_named_its_account() {
    use crate::keychain::tests::{holding, runs};
    let user = TempDir::new().unwrap();
    let tool = TempDir::new().unwrap();
    let home = home(&user.path().join(".gemini"), "antigravity-cli");
    let keychain = holding(
        tool.path(),
        Some(&agy_json("ya29.synthetic-keychain", AGY_EMAIL, VALID)),
    );
    let (google, asked) = scripted(vec![summary()], false);
    let mut service = agy_service(vec![home.clone()], google);
    service.sign_ins =
        SignIns::new(Some(user.path().into()), None).with_keychain(keychain, "synthetic");
    let mut row = None;
    for at in 1..=5 {
        service.poll(1000 * at, false, &[]);
        let rows = settle(&mut service, 1000 * at, &[]);
        if rows[0].status.live {
            row = Some(rows[0].clone());
            break;
        }
    }
    let row = row.expect("no reading from the keychain's sign-in");
    assert_eq!(scopes(&row).len(), 3);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(runs(tool.path()), 3);
}

/// An expired sign-in in the macOS keychain is not renewed: Antigravity
/// renews it when it next runs.
#[cfg(unix)]
#[test]
fn an_expired_sign_in_in_the_macos_keychain_does_not_start_agy() {
    use crate::keychain::tests::holding;
    let user = TempDir::new().unwrap();
    let tool = TempDir::new().unwrap();
    let (mut service, default) = agy_renewing(user.path(), "agy-renew", Bearers::default());
    let keychain = holding(
        tool.path(),
        Some(&agy_json("ya29.synthetic-expired", AGY_EMAIL, EXPIRED)),
    );
    service.sign_ins =
        SignIns::new(Some(user.path().into()), None).with_keychain(keychain, "synthetic");
    let mut rows = Vec::new();
    for at in 1..=3 {
        service.poll(1000 * at, false, &[]);
        rows = settle(&mut service, 1000 * at, &[]);
    }
    assert_eq!(rows[0].status.unusable, Some(Unusable::Expired), "{rows:?}");
    assert_eq!(
        rows[0].status.unavailable.as_deref(),
        Some(AGY_WORDS.expired)
    );
    assert_eq!(agy_runs(&default), "");
}

/// An item the keychain's tool did not find is the quiet state with its
/// note, not "no sign-in saved", and is looked for again at the usual
/// pace: a sign-in made meanwhile is read.
#[cfg(unix)]
#[test]
fn a_sign_in_not_found_in_the_keychain_is_looked_for_again() {
    use crate::keychain::tests::{holding, runs};
    let user = TempDir::new().unwrap();
    let tool = TempDir::new().unwrap();
    let home = home(&user.path().join(".gemini"), "antigravity-cli");
    let (google, asked) = scripted(vec![summary()], false);
    let mut service = agy_service(vec![home.clone()], google);
    service.sign_ins = SignIns::new(Some(user.path().into()), None)
        .with_keychain(holding(tool.path(), None), "synthetic");
    service.poll(1000, false, &[]);
    let row = settle(&mut service, 1000, &[]).remove(0);
    assert_eq!(row.status.unusable, Some(Unusable::NotReadHere), "{row:?}");
    assert_eq!(
        (row.status.error, row.status.unavailable.as_deref()),
        (None, Some(crate::token_usage::NOT_IN_KEYCHAIN))
    );
    assert_eq!(runs(tool.path()), 1);
    // Signed in meanwhile.
    holding(
        tool.path(),
        Some(&agy_json("ya29.synthetic-later", AGY_EMAIL, VALID)),
    );
    let mut live = false;
    for step in 1..=4 {
        let at = 1000 + step * CADENCE_MS;
        service.poll(at, false, &[]);
        live = settle(&mut service, at, &[])[0].status.live;
        if live {
            break;
        }
    }
    assert!(live, "the sign-in made meanwhile was not read");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

/// An item that names no account TTAM can tell is read again at the
/// usual pace and on a manual refresh: only a query reads the keychain,
/// so a sign-in made again is read.
#[cfg(unix)]
#[test]
fn a_keychain_item_that_names_no_account_is_read_again() {
    use crate::keychain::tests::{holding, runs};
    let user = TempDir::new().unwrap();
    let tool = TempDir::new().unwrap();
    let home = home(&user.path().join(".gemini"), "antigravity-cli");
    let (google, asked) = scripted(vec![summary(), summary()], false);
    let mut service = agy_service(vec![home.clone()], google);
    service.sign_ins = SignIns::new(Some(user.path().into()), None)
        .with_keychain(holding(tool.path(), Some("not a sign-in")), "synthetic");
    service.poll(1000, false, &[]);
    let row = settle(&mut service, 1000, &[]).remove(0);
    assert_eq!(
        row.status.error.as_deref(),
        Some("The saved Antigravity sign-in could not be read."),
        "{row:?}"
    );
    assert_eq!(runs(tool.path()), 1);
    // Signed in again, read at the usual pace.
    holding(
        tool.path(),
        Some(&agy_json("ya29.synthetic-later", AGY_EMAIL, VALID)),
    );
    let mut live = None;
    for step in 1..=4 {
        let at = 1000 + step * CADENCE_MS;
        service.poll(at, false, &[]);
        if settle(&mut service, at, &[])[0].status.live {
            live = Some(at);
            break;
        }
    }
    let at = live.expect("the sign-in made again was not read");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    // Broken again, and signed in again: `u` reads it at once.
    holding(tool.path(), Some("not a sign-in"));
    service.poll(at + CADENCE_MS, true, &[]);
    let row = settle(&mut service, at + CADENCE_MS, &[]).remove(0);
    assert!(!row.status.live, "{row:?}");
    holding(
        tool.path(),
        Some(&agy_json("ya29.synthetic-again", AGY_EMAIL, VALID)),
    );
    service.poll(at + CADENCE_MS + 1, true, &[]);
    let row = settle(&mut service, at + CADENCE_MS + 1, &[]).remove(0);
    assert!(row.status.live, "{row:?}");
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

/// A keychain that did not give the sign-in is the quiet state with its
/// note, and is not asked again in the run.
#[cfg(unix)]
#[test]
fn a_keychain_that_did_not_give_the_sign_in_is_not_asked_again() {
    let user = TempDir::new().unwrap();
    let tool = TempDir::new().unwrap();
    let home = home(&user.path().join(".gemini"), "antigravity-cli");
    let runs = tool.path().join("runs");
    let keychain = crate::keychain::tests::standing_in(
        tool.path(),
        &format!("echo run >> '{}'; exit 36", runs.display()),
        Duration::from_secs(5),
    );
    let (google, asked) = scripted(vec![summary()], false);
    let mut service = agy_service(vec![home.clone()], google);
    service.sign_ins =
        SignIns::new(Some(user.path().into()), None).with_keychain(keychain, "synthetic");
    service.poll(1000, false, &[]);
    let row = settle(&mut service, 1000, &[]).remove(0);
    assert_eq!(row.status.unusable, Some(Unusable::NotReadHere), "{row:?}");
    assert_eq!(row.status.error, None);
    assert_eq!(
        row.status.unavailable.as_deref(),
        Some(crate::token_usage::WITHHELD)
    );
    service.poll(1000 + CADENCE_MS, false, &[]);
    settle(&mut service, 1000 + CADENCE_MS, &[]);
    assert_eq!(fs::read_to_string(&runs).unwrap().lines().count(), 1);
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

#[test]
fn an_antigravity_home_shows_a_reading_with_its_families() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "antigravity");
    agy_sign_in(
        &home.path,
        "ya29.synthetic-families",
        "a@example.invalid",
        VALID,
    );
    let (google, asked) = scripted(vec![summary()], false);
    let mut service = agy_service(vec![home.clone()], google);
    assert!(service.poll(1000, false, &[])[0].status.refreshing);
    let rows = settle(&mut service, 1000, &[]);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.provider, Provider::Antigravity);
    assert_eq!(row.home_id, home.id(Provider::Antigravity));
    assert_eq!(
        scopes(row),
        [
            ("Gemini Models", WindowKind::Session, 25.0),
            ("Gemini Models", WindowKind::Weekly, 50.0),
            ("Claude and GPT models", WindowKind::Weekly, 0.0),
        ]
    );
    assert!(row.status.live && row.status.error.is_none(), "{row:?}");
    assert_eq!(row.plan, None);
    assert!(row.observed_at_ms.is_some());
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    let json = serde_json::to_string(&rows).unwrap();
    assert!(!json.contains("synthetic-families") && !json.contains("example.invalid"));
}

#[test]
fn antigravity_reports_of_one_limit_show_as_one_window_with_the_higher_share() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "antigravity");
    agy_sign_in(&home.path, "ya29.synthetic-one", "a@example.invalid", VALID);
    // One bucket reported twice, and another bucket of the same family
    // and period.
    let answer = br#"{"groups":[{"displayName":"Gemini Models","buckets":[
        {"bucketId":"gemini-5h","window":"5h","remainingFraction":0.75},
        {"bucketId":"gemini-5h","window":"5h","remainingFraction":0.25},
        {"bucketId":"gemini-5h-pro","window":"5h","remainingFraction":0.5}]}]}"#;
    let (google, _) = scripted(vec![Ok(answer.to_vec())], false);
    let mut service = agy_service(vec![home.clone()], google);
    service.poll(1000, false, &[]);
    let rows = settle(&mut service, 1000, &[]);
    assert_eq!(
        scopes(&rows[0]),
        [("Gemini Models", WindowKind::Session, 75.0)]
    );
}

#[test]
fn switched_off_antigravity_usage_reads_no_sign_in_and_asks_nothing() {
    const TOKEN: &str = "ya29.synthetic-switched-off";
    crate::token_usage::tests::watch(TOKEN);
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "antigravity");
    agy_sign_in(&home.path, TOKEN, "a@example.invalid", VALID);
    let homes = PerProvider::from_fn(|p| {
        if p == Provider::Antigravity {
            vec![home.clone()]
        } else {
            Vec::new()
        }
    });
    // `[antigravity] usage = false`, or TTAM's own requests, its one
    // route, off: the service gives its homes no slot.
    let usage = LiveQuery {
        enabled: false,
        ..LiveQuery::default()
    };
    let requests = LiveQuery {
        requests: false,
        ..LiveQuery::default()
    };
    for off in [&usage, &requests] {
        let mut queries = PerProvider::<LiveQuery>::default();
        queries[Provider::Antigravity] = off.clone();
        let mut service = Live::new(LiveUsageService::new(None, homes.clone(), &queries));
        service.set_homes(Provider::Antigravity, &homes[Provider::Antigravity]);
        assert!(service.poll(1000, true, &[]).is_empty());
        assert!(service.finish(&[]).is_empty());
    }
    // The master switch off, and the provider's own off, in `ttam usage`.
    let settings = |antigravity: &LiveQuery| crate::settings::Settings {
        homes: homes.clone(),
        interval: Duration::from_secs(1),
        diagnostics: vec![],
        live_usage: None,
        keychain: false,
        requests: true,
        programs: true,
        queries: PerProvider::from_fn(|p| match p {
            Provider::Antigravity => antigravity.clone(),
            _ => LiveQuery::default(),
        }),
    };
    for (live, antigravity) in [
        (false, &LiveQuery::default()),
        (true, &usage),
        (true, &requests),
    ] {
        let report = crate::usage::read(
            &settings(antigravity),
            live,
            vec![],
            &mut Default::default(),
        );
        assert!(
            report.account_usage.is_empty(),
            "{:?}",
            report.account_usage
        );
        // Its homes are not listed, so they do not make the report
        // incomplete: here there is no home at all.
        assert!(report.homes.is_empty());
    }
    assert_eq!(crate::secret::tests::reads_under(temp.path()), 0);
    assert_eq!(crate::token_usage::tests::asked_with(TOKEN), 0);
}

#[test]
fn a_quit_or_a_stopped_pass_during_a_quota_request_returns_promptly() {
    for stop in [false, true] {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "antigravity");
        agy_sign_in(
            &home.path,
            "ya29.synthetic-held",
            "a@example.invalid",
            VALID,
        );
        let (google, asked) = scripted(vec![summary()], true);
        let mut service = agy_service(vec![home.clone()], google);
        service.poll(1000, false, &[]);
        wait_until("the request did not start", || {
            asked.load(Ordering::SeqCst) > 0
        });
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        let started = Instant::now();
        if stop {
            // The pass that polls is stopped: the request ends by itself.
            service.stop.store(true, Ordering::Relaxed);
            wait_until("the stopped request still runs", || {
                !service.poll(1001, false, &[])[0].status.refreshing
            });
        } else {
            service.shutdown();
        }
        // The request is held for as long as it lingers.
        let elapsed = started.elapsed();
        assert!(elapsed < HANG, "stop {stop}: {elapsed:?}");
        assert!(!service.poll(1002, false, &[])[0].status.refreshing);
    }
}
