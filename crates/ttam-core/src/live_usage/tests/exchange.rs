//! What a program's answer says of the windows, the plan and the resets.

use super::*;

/// The row Claude Code's answer `rate_limits` to a usage query gives,
/// read a minute ago, or why it gives none.
fn claude_answer(rate_limits: &str) -> Result<AccountUsage, String> {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "custom");
    let mut exchange = Exchange::Claude {
        home: &home,
        usage_sent: true,
        plan: None,
    };
    let line = format!(
        r#"{{"type":"control_response","response":{{"subtype":"success","request_id":"usage","response":{{"rate_limits_available":true,"rate_limits":{rate_limits}}}}}}}"#
    );
    let at = now_ms() - 60_000;
    match exchange.line(line.as_bytes(), at)? {
        Step::Done(Answer::Reading(reading)) => Ok(reading.resolve(now_ms())),
        _ => panic!("not a reading: {rate_limits}"),
    }
}

#[test]
fn claude_codes_answer_reads_reset_times_limits_and_extra_usage() {
    use crate::account_usage::tests::reset_times;
    for (resets, expected) in reset_times() {
        let row = claude_answer(&format!(
            r#"{{"five_hour":{{"utilization":10,"resets_at":{resets}}},
            "seven_day":{{"utilization":20,"resets_at":{resets}}},
            "limits":[{{"kind":"weekly_scoped","group":"weekly","percent":30,"resets_at":{resets},"scope":{{"model":{{"display_name":"Synthetic"}}}}}}]}}"#
        ))
        .unwrap();
        let scoped = row
            .windows
            .iter()
            .find(|w| w.scope.as_deref() == Some("Synthetic"))
            .expect(&resets);
        for (window, used) in [
            (row.own(WindowKind::Session).expect(&resets), 10.0),
            (row.own(WindowKind::Weekly).expect(&resets), 20.0),
            (scoped, 30.0),
        ] {
            assert_eq!(window.used_percent, used, "{resets}");
            assert_eq!(window.resets_at_ms, expected, "{resets}");
        }
    }
    let row = claude_answer(
        r#"{"five_hour":null,"seven_day":{"utilization":100,"locked_reason":"synthetic_week_limit"},"locked_reason":"synthetic_account_limit"}"#,
    )
    .unwrap();
    assert_eq!(
        row.status.limited.as_deref(),
        Some("synthetic_account_limit")
    );
    assert_eq!(
        row.own(WindowKind::Weekly).unwrap().limited.as_deref(),
        Some("synthetic_week_limit")
    );
    let row = claude_answer(
        r#"{"five_hour":null,"seven_day":null,"extra_usage":{"is_enabled":true,"used_credits":5,"monthly_limit":20}}"#,
    )
    .unwrap();
    assert_eq!(row.status.extra_usage.as_deref(), Some("extra usage 25%"));
    assert!(row.windows.is_empty());
    assert_eq!(row.source, CLAUDE_LIVE_SOURCE);
    let row =
        claude_answer(r#"{"seven_day":{"utilization":20},"spend":{"enabled":true,"percent":50}}"#)
            .unwrap();
    assert_eq!(row.status.extra_usage, None);
    for nothing in [
        r#"{"five_hour":null,"spend":{"enabled":true,"percent":50,"used_credits":5,"monthly_limit":10}}"#,
        r#"{"five_hour":"full"}"#,
        "[]",
    ] {
        assert!(claude_answer(nothing).is_err(), "{nothing}");
    }
}

/// A service whose only home has answered with `reading` and that starts
/// no query.
fn answered(provider: Provider, home: &Home, reading: AccountUsage) -> Live {
    let mut homes = PerProvider::default();
    homes[provider] = vec![home.clone()];
    let mut service = Live::new(LiveUsageService::new(None, homes, &missing_binaries()));
    service.stopped = true;
    // Learn which account is signed in, so the answer is that account's.
    service.poll(0, false, &[]);
    service.slots[0].state.usage.answer = Some(Answer::Reading(Box::new(reading.into())));
    service
}

#[test]
fn a_live_reading_matches_its_provider_replaces_windows_and_keeps_the_account_file_plan() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "shared");
    let mut live = answered(Provider::Claude, &home, empty(Provider::Claude, &home));
    let mut passive = vec![
        live.passive(Provider::Claude, &home),
        live.passive(Provider::Codex, &home),
    ];
    passive[0].plan = Some("Claude Max 20x".into());
    passive[0].windows = used(80.0);
    passive[0].observed_at_ms = Some(5);
    // Same path, other provider: the IDs differ, so neither row may leak.
    let mut reading = empty(Provider::Claude, &home);
    reading.windows = vec![UsageWindow {
        kind: WindowKind::Weekly,
        ..used_at(12.0, 9000).remove(0)
    }];
    reading.observed_at_ms = Some(9000);
    live.slots[0].state.usage.answer = Some(Answer::Reading(Box::new(reading.into())));
    let rows = live.poll(9000, false, &passive);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].plan.as_deref(), Some("Claude Max 20x"));
    assert!(rows[0].own(WindowKind::Session).is_none());
    assert_eq!(rows[0].own(WindowKind::Weekly).unwrap().used_percent, 12.0);
    assert_eq!(rows[0].observed_at_ms, Some(9000));
    assert!(rows[1].observed_at_ms.is_none() && !rows[1].status.live);
    let mut named = empty(Provider::Claude, &home);
    named.plan = Some("Claude Ultra".into());
    named.observed_at_ms = Some(9001);
    live.slots[0].state.usage.answer = Some(Answer::Reading(Box::new(named.into())));
    // The account file names the plan, also where the child names it
    // otherwise; the child's label stands in only where the file gives none.
    let rows = live.poll(9001, false, &passive);
    assert_eq!(rows[0].plan.as_deref(), Some("Claude Max 20x"));
    passive[0].plan = None;
    let rows = live.poll(9001, false, &passive);
    assert_eq!(rows[0].plan.as_deref(), Some("Claude Ultra"));
    // Also under a newer passive reading, whose windows are the ones shown.
    passive[0].windows = used_at(80.0, 9002);
    passive[0].observed_at_ms = Some(9002);
    let rows = live.poll(9002, false, &passive);
    assert_eq!(rows[0].plan.as_deref(), Some("Claude Ultra"));
    assert_eq!(rows[0].observed_at_ms, Some(9002));
    assert_eq!(rows[0].own(WindowKind::Session).unwrap().used_percent, 80.0);
}

#[test]
fn a_live_reading_replaces_scoped_windows_and_a_pending_query_keeps_them() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "shared");
    let limit = |scope: &str, share| UsageWindow {
        scope: Some(scope.into()),
        kind: WindowKind::Weekly,
        ..used(share).remove(0)
    };
    // A pending or failed query keeps the passive windows.
    let mut pending = service(vec![home.clone()], "claude-success");
    pending.sources[Provider::Claude] = Some(Err("synthetic failure".into()));
    let mut passive = vec![pending.passive(Provider::Claude, &home)];
    passive[0].observed_at_ms = Some(5);
    passive[0].windows = vec![limit("Synthetic", 80.0), limit("Old", 10.0)];
    let rows = pending.poll(1000, false, &passive);
    assert_eq!(rows[0].scoped().len(), 2);
    assert!(rows[0].status.refreshing, "{:?}", rows[0]);
    pending.service.settle();
    let rows = pending.poll(1000, false, &passive);
    assert_eq!(rows[0].scoped().len(), 2);
    assert_eq!(rows[0].status.error.as_deref(), Some("synthetic failure"));
    // A live reading replaces them, also with fewer or none.
    let mut reading = empty(Provider::Claude, &home);
    reading.observed_at_ms = Some(9000);
    reading.windows = vec![limit("Synthetic", 12.0)];
    let mut live = answered(Provider::Claude, &home, reading);
    passive[0].sign_in = live.passive(Provider::Claude, &home).sign_in;
    let rows = live.poll(9000, false, &passive);
    assert_eq!(rows[0].scoped().len(), 1);
    assert_eq!(rows[0].scoped()[0].used_percent, 12.0);
    let mut none = empty(Provider::Claude, &home);
    none.observed_at_ms = Some(9500);
    live.slots[0].state.usage.answer = Some(Answer::Reading(Box::new(none.into())));
    let rows = live.poll(9500, false, &passive);
    assert!(rows[0].windows.is_empty());
}

#[test]
fn limit_bucket_validation_and_expired_window_metadata() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "first");
    let result = serde_json::from_str::<ResponseResult>(r#"{"rateLimits":{"limitId":"other","primary":{"usedPercent":40,"windowDurationMins":300}}}"#).unwrap();
    assert!(codex_reading(&home, result, None, 2000).is_err());
    let result = serde_json::from_str::<ResponseResult>(
        r#"{"rateLimits":{"primary":{"usedPercent":40,"windowDurationMins":300,"resetsAt":1}}}"#,
    )
    .unwrap();
    let row = codex_reading(&home, result, None, 2000)
        .unwrap()
        .resolve(2000);
    assert_eq!(
        row.own(WindowKind::Session).unwrap().resets_at_ms,
        Some(1000)
    );
    // A share beyond 100% is no reading.
    let result = serde_json::from_str::<ResponseResult>(
        r#"{"rateLimits":{"primary":{"usedPercent":200,"windowDurationMins":300}}}"#,
    )
    .unwrap();
    assert!(codex_reading(&home, result, None, 2000).is_err());
}

/// The account server's reason that names the week is the weekly
/// window's: the account of a kept answer is limited until that week
/// resets, not after. The window keeps what was read of the week before.
#[test]
fn a_kept_live_codex_reason_ends_with_the_week_it_names() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "first");
    let result = serde_json::from_str::<ResponseResult>(r#"{"rateLimits":{"secondary":{"usedPercent":100,"windowDurationMins":10080,"resetsAt":9},"rateLimitReachedType":"weekly"}}"#).unwrap();
    let reading = codex_reading(&home, result, None, 2000).unwrap();
    let said = |at_ms| {
        let row = reading.resolve(at_ms);
        let week = row.own(WindowKind::Weekly).unwrap().limited.clone();
        (week, row.status.limited)
    };
    assert_eq!(said(8999), (Some("weekly".into()), Some("weekly".into())));
    assert_eq!(said(9000), (Some("weekly".into()), None));
}

#[test]
fn two_live_codex_buckets_of_one_name_keep_the_windows_of_both() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "first");
    let mut service = service(vec![home.clone()], "same-name");
    service.poll(1000, false, &[]);
    let row = settle(&mut service, 1000, &[]).remove(0);
    assert_eq!(
        row.shares(1000),
        [
            (None, WindowKind::Session, Some(300), 5.0),
            (Some("Synthetic"), WindowKind::Session, Some(300), 30.0),
            (Some("Synthetic"), WindowKind::Weekly, Some(10_080), 60.0),
        ]
    );
    service.shutdown();
}

#[test]
fn a_live_codex_window_without_a_length_or_plan_is_primary_whatever_a_passive_row_names() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "first");
    let mut service = service(vec![home.clone()], "no-plan");
    let mut passive = service.passive(Provider::Codex, &home);
    passive.plan = Some("free".into());
    passive.observed_at_ms = Some(5);
    let passive = [passive];
    service.poll(1000, false, &passive);
    let row = settle(&mut service, 1000, &passive).remove(0);
    assert_eq!(row.plan.as_deref(), Some("free"));
    assert_eq!(row.shares(1000), [(None, WindowKind::Other, None, 12.0)]);
    let primary = &row.windows[0];
    assert_eq!(
        (primary.label.as_deref(), primary.resets_at_ms),
        (Some("primary"), None)
    );
    service.shutdown();
}

#[test]
fn codex_free_and_go_have_a_monthly_primary_only_when_it_has_no_duration() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "first");
    let kinds = |limits: &str, plan: Option<&str>| -> Vec<(WindowKind, Option<u64>)> {
        let result =
            serde_json::from_str::<ResponseResult>(&format!(r#"{{"rateLimits":{limits}}}"#))
                .unwrap();
        codex_reading(&home, result, plan.map(str::to_owned), 2000)
            .unwrap()
            .resolve(2000)
            .windows
            .iter()
            .map(|w| (w.kind, w.window_minutes))
            .collect()
    };
    use WindowKind::*;
    let bare = r#"{"primary":{"usedPercent":12},"secondary":{"usedPercent":3}}"#;
    // The plan comes from the bucket, else from the account.
    assert_eq!(
        kinds(r#"{"planType":"free","primary":{"usedPercent":12}}"#, None),
        [(Monthly, None)]
    );
    assert_eq!(kinds(bare, Some("go")), [(Monthly, None), (Weekly, None)]);
    assert_eq!(kinds(bare, Some("plus")), [(Session, None), (Weekly, None)]);
    // Without a plan the primary window's period is not known.
    assert_eq!(kinds(bare, None), [(Other, None), (Weekly, None)]);
    // An explicit duration wins, and the kind follows from it.
    assert_eq!(
        kinds(
            r#"{"primary":{"usedPercent":12,"windowDurationMins":300}}"#,
            Some("free")
        ),
        [(Session, Some(300))]
    );
    assert_eq!(
        kinds(
            r#"{"primary":{"usedPercent":12,"windowDurationMins":44640}}"#,
            Some("plus")
        ),
        [(Monthly, Some(44_640))]
    );
}
