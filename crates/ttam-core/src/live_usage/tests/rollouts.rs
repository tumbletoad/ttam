//! Codex's own reports in its session files put a query off.

use super::*;

/// A rollout record a running session writes after TTAM's own answer is
/// the newer reading, live by the rule every reading follows. A failed
/// query says nothing of it while it is under five minutes old.
#[test]
fn a_rollout_newer_than_a_successful_live_reading_is_shown_as_live() {
    use crate::account_usage::{AccountUsageCollector, CODEX_CACHED_SOURCE, CODEX_ROLLOUT_SOURCE};
    /// When the query answers; the session writes its record a
    /// millisecond later, and the rows are shown then.
    const T: u64 = 1_800_000_000_000;
    fn answered() -> u64 {
        T
    }
    fn shown() -> u64 {
        T + 1
    }
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "first");
    sign_in(&home.path, "synthetic-a");
    let lines = |lines: Vec<String>| -> Lines { Arc::new(move |_, _| lines.clone()) };
    let mut service = Live::new(LiveUsageService::new(
        None,
        PerProvider::claude_codex(Vec::new(), vec![home.clone()]),
        &PerProvider::default(),
    ));
    service.sources[Provider::Codex] = Some(Ok(Source::Script {
        child: Executable::Codex,
        lines: lines(vec![
            r#"{"id":0,"result":{"userAgent":"codex_app_server/0.167.1"}}"#.into(),
            r#"{"id":1,"result":{"account":{"type":"chatgpt","planType":"plus"}}}"#.into(),
            r#"{"id":2,"result":{"rateLimitsByLimitId":{"codex":{"limitId":"codex","primary":{"usedPercent":42,"windowDurationMins":300}}}}}"#.into(),
        ]),
        at: answered,
    }));
    service.wall = shown;
    service.poll(1000, false, &[]);
    let read = settle(&mut service, 1000, &[]).remove(0);
    assert_eq!(read.observed_at_ms, Some(T));
    assert!(read.status.live, "{read:?}");
    // The running session writes a rollout record after the answer,
    // which the passive reader reads.
    let date =
        time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(shown()) * 1_000_000).unwrap();
    let day = home.path.join(format!(
        "sessions/{:04}/{:02}/{:02}",
        date.year(),
        date.month() as u8,
        date.day()
    ));
    fs::create_dir_all(&day).unwrap();
    let stamp = date
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    fs::write(
        day.join("synthetic.jsonl"),
        format!(
            "{{\"timestamp\":\"{stamp}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{{\"primary\":{{\"used_percent\":9.0,\"window_minutes\":300}}}}}}}}\n"
        ),
    )
    .unwrap();
    let rollout = AccountUsageCollector::with_cache_home(None)
        .collect(
            &mut service.sign_ins,
            &PerProvider::claude_codex(Vec::new(), vec![home.clone()]),
            &mut Looks::default(),
            crate::model::Moment {
                at_ms: shown(),
                at: at(1001),
            },
        )
        .0;
    assert_eq!(rollout[0].row.observed_at_ms, Some(shown()));
    let row = service.poll_readings(1001, Starts::Due, &rollout).remove(0);
    assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 9.0);
    assert!(
        row.status.live && row.source == CODEX_ROLLOUT_SOURCE,
        "{row:?}"
    );
    // A failed query says nothing of it while it is under five minutes
    // old, and is said once it is not.
    service.sources[Provider::Codex] = Some(Ok(Source::Script {
        child: Executable::Codex,
        lines: lines(vec!["not an answer".into()]),
        at: answered,
    }));
    service.poll(1002, true, &[]);
    settle(&mut service, 1002, &[]);
    let row = service
        .poll_readings(1002, Starts::Nothing, &rollout)
        .remove(0);
    assert_eq!(row.observed_at_ms, Some(shown()));
    assert!(row.status.live && row.status.error.is_none(), "{row:?}");
    service.late = FRESH_MS;
    let row = service
        .poll_readings(1002, Starts::Nothing, &rollout)
        .remove(0);
    assert!(!row.status.live && row.status.error.is_some(), "{row:?}");
    assert_eq!(row.source, CODEX_CACHED_SOURCE);
}

/// The wall clock at which the fresh rollout tests begin.
fn rollout_base() -> u64 {
    1_800_000_000_000
}

/// A Codex home whose app-server answers `answers` times with the
/// account's five-hour and weekly windows and a bucket "Synthetic"'s
/// five-hour window, then fails, dated by `wall`, which moves with the
/// steady clock through `moves`.
fn codex_asked(
    root: &Path,
    (wall, moves): (fn() -> u64, &'static AtomicU64),
    answers: usize,
) -> (Live, Home) {
    let home = home(root, "codex");
    sign_in(&home.path, "synthetic-a");
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let lines: Lines = Arc::new(move |_, _| {
        if asked.fetch_add(1, Ordering::SeqCst) >= answers {
            return vec!["not an answer".into()];
        }
        vec![
            r#"{"id":0,"result":{"userAgent":"codex_app_server/0.167.1"}}"#.into(),
            r#"{"id":1,"result":{"account":{"type":"chatgpt","planType":"plus"}}}"#.into(),
            r#"{"id":2,"result":{"rateLimitsByLimitId":{"codex":{"limitId":"codex","primary":{"usedPercent":10,"windowDurationMins":300},"secondary":{"usedPercent":20,"windowDurationMins":10080}},"codex_synthetic":{"limitId":"codex_synthetic","limitName":"Synthetic","primary":{"usedPercent":30,"windowDurationMins":300}}}}}"#.into(),
        ]
    });
    let mut service = Live::new(LiveUsageService::new(
        None,
        PerProvider::claude_codex(Vec::new(), vec![home.clone()]),
        &PerProvider::default(),
    ));
    service.sources[Provider::Codex] = Some(Ok(Source::Script {
        child: Executable::Codex,
        lines,
        at: wall,
    }));
    service.wall = wall;
    service.clock = wall;
    service.moves = Some(moves);
    service.jitter = || 0.0;
    (service, home)
}

/// A report of the limit of `minutes` under `scope`, read at `at_ms` on
/// the wall clock.
fn report(scope: Option<&str>, minutes: u64, at_ms: u64) -> UsageWindow {
    UsageWindow {
        scope: scope.map(Into::into),
        kind: WindowKind::of_minutes(minutes),
        label: None,
        used_percent: 50.0,
        window_minutes: Some(minutes),
        resets_at_ms: None,
        limited: None,
        observed_at_ms: at_ms,
        earlier: None,
    }
}

/// Rollout reports of the account's five-hour and weekly windows and of
/// the bucket "Synthetic", read that long after the first answer.
fn reports(session: u64, week: u64, synthetic: u64) -> Vec<UsageWindow> {
    let base = rollout_base();
    vec![
        report(None, 300, base + session),
        report(None, 10080, base + week),
        report(Some("synthetic"), 300, base + synthetic),
    ]
}

/// The passive reading of `home` for the sign-in there now, of an
/// account the passive reader could name: rollouts that report
/// `windows`.
fn rollout(service: &mut Live, home: &Home, windows: Vec<UsageWindow>) -> [AccountReading; 1] {
    let mut row = service.passive(Provider::Codex, home);
    row.windows = windows;
    let mut reading = AccountReading::from(row);
    reading.live = Some(crate::model::Live {
        source: crate::account_usage::CODEX_ROLLOUT_SOURCE.into(),
        note: None,
    });
    [reading]
}

/// The home's first query, at 0 on the steady clock, answered.
fn answer_first(service: &mut Live) {
    assert!(asks(service, 0, &[]));
    settle(service, 0, &[]);
}

#[test]
fn rollouts_newer_than_every_limit_answered_put_the_query_off_from_the_oldest() {
    let temp = TempDir::new().unwrap();
    let (mut service, home) = codex_asked(temp.path(), moving!(rollout_base), 1);
    answer_first(&mut service);
    let passive = rollout(&mut service, &home, reports(20_000, 30_000, 25_000));
    for at_ms in [CADENCE_MS, 79_999] {
        assert!(!asks(&mut service, at_ms, &passive), "{at_ms}");
    }
    assert!(asks(&mut service, 80_000, &passive));
}

#[test]
fn a_limit_without_a_newer_report_leaves_the_query_due() {
    for windows in [
        reports(20_000, 30_000, 25_000)[..2].to_vec(),
        reports(20_000, 30_000, 0),
    ] {
        let temp = TempDir::new().unwrap();
        let (mut service, home) = codex_asked(temp.path(), moving!(rollout_base), 1);
        answer_first(&mut service);
        let passive = rollout(&mut service, &home, windows);
        assert!(!asks(&mut service, CADENCE_MS - 1, &passive));
        assert!(asks(&mut service, CADENCE_MS, &passive));
    }
}

#[test]
fn a_reported_window_that_has_reset_leaves_the_query_due() {
    let temp = TempDir::new().unwrap();
    let (mut service, home) = codex_asked(temp.path(), moving!(rollout_base), 1);
    answer_first(&mut service);
    let mut windows = reports(20_000, 30_000, 25_000);
    windows[1].resets_at_ms = Some(rollout_base() + 70_000);
    let passive = rollout(&mut service, &home, windows);
    assert!(!asks(&mut service, 69_999, &passive));
    assert!(asks(&mut service, 70_000, &passive));
}

#[test]
fn a_refresh_asks_at_once_while_rollouts_are_newer() {
    let temp = TempDir::new().unwrap();
    let (mut service, home) = codex_asked(temp.path(), moving!(rollout_base), 1);
    answer_first(&mut service);
    let passive = rollout(&mut service, &home, reports(20_000, 30_000, 25_000));
    assert!(!asks(&mut service, 65_000, &passive));
    let rows = service.poll_readings(65_001, Starts::All, &passive);
    assert!(rows[0].status.refreshing);
}

#[test]
fn rollouts_not_tied_to_the_sign_in_seen_leave_the_query_due() {
    for sign_in in [None, Some(Generation::synthetic(u64::MAX))] {
        let temp = TempDir::new().unwrap();
        let (mut service, home) = codex_asked(temp.path(), moving!(rollout_base), 1);
        answer_first(&mut service);
        let mut passive = rollout(&mut service, &home, reports(20_000, 30_000, 25_000));
        passive[0].row.sign_in = sign_in;
        assert!(asks(&mut service, CADENCE_MS, &passive), "{sign_in:?}");
    }
}

#[test]
fn rollouts_the_passive_reader_cannot_attribute_leave_the_query_due() {
    let temp = TempDir::new().unwrap();
    let (mut service, home) = codex_asked(temp.path(), moving!(rollout_base), 1);
    answer_first(&mut service);
    let mut passive = rollout(&mut service, &home, reports(20_000, 30_000, 25_000));
    passive[0].live = None;
    passive[0].row.status.error = Some(crate::account_usage::UNIDENTIFIED.into());
    assert!(asks(&mut service, CADENCE_MS, &passive));
}

#[test]
fn rollouts_newer_than_a_failed_query_leave_its_backoff_as_it_is() {
    let temp = TempDir::new().unwrap();
    let (mut service, home) = codex_asked(temp.path(), moving!(rollout_base), 1);
    answer_first(&mut service);
    assert!(service.poll(10_000, true, &[])[0].status.refreshing);
    settle(&mut service, 10_000, &[]);
    let passive = rollout(&mut service, &home, reports(120_000, 125_000, 125_000));
    assert!(!asks(&mut service, 129_999, &passive));
    assert!(asks(&mut service, 130_000, &passive));
}
