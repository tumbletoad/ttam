use super::*;
use crate::account_usage::tests::{claude_fixture, home, reset_times, sign_ins};
use crate::account_usage::{AccountUsageCollector, BYTE_BUDGET, NO_READING, diagnostics};
use crate::homes::Looks;
use crate::model::{PerProvider, Unusable, WINDOWS_MAX, now_ms};
use crate::sign_in::Unknown;
use std::fs::{self, File};
use tempfile::TempDir;

/// The row [`read_claude`] reads, shown now, and the account it names.
fn claude_row(
    path: &Path,
    home: &Home,
    budget: &mut usize,
    diagnostics: &mut Diagnostics,
) -> (AccountUsage, Option<Account>) {
    let at = now_ms();
    let (reading, account) = read_claude(path, home, 0, at, budget, diagnostics);
    (reading.resolve(at), account)
}

#[test]
fn matching_claude_cache_preserves_stale_time_and_exports_no_identity_or_secrets() {
    let temp = TempDir::new().unwrap();
    claude_fixture(temp.path(), "synthetic-current", 12.5);
    let (rows, _) = AccountUsageCollector::new().rows(
        &mut sign_ins(temp.path()),
        &PerProvider::claude_codex([home(temp.path(), ".claude")].to_vec(), [].to_vec()),
    );
    let row = &rows[0];
    assert_eq!(row.plan.as_deref(), Some("Claude Max 20x"));
    assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 12.5);
    assert_eq!(row.own(WindowKind::Session).unwrap().resets_at_ms, None);
    assert_eq!(row.observed_at_ms, Some(1000000));
    assert!(row.source.contains("cached"));
    assert!(row.note.as_ref().unwrap().contains("historical"));
    let output = serde_json::to_string(&rows).unwrap();
    for forbidden in [
        "PRIVATE",
        "synthetic-current",
        "emailAddress",
        "accountUuid",
    ] {
        assert!(!output.contains(forbidden));
    }
}

#[test]
fn mismatch_and_custom_claude_homes_do_not_use_global_usage() {
    let temp = TempDir::new().unwrap();
    claude_fixture(temp.path(), "different-synthetic-account", 15.0);
    let (rows, diagnostics) = AccountUsageCollector::new().rows(
        &mut sign_ins(temp.path()),
        &PerProvider::claude_codex(
            [home(temp.path(), ".claude"), home(temp.path(), "custom")].to_vec(),
            [].to_vec(),
        ),
    );
    assert!(
        rows.iter()
            .all(|row| row.own(WindowKind::Session).is_none()
                && row.own(WindowKind::Weekly).is_none())
    );
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("does not match"))
    );
    assert_eq!(rows[1].plan, None);
}

#[test]
fn each_claude_home_reads_its_own_account_file() {
    let temp = TempDir::new().unwrap();
    // The default home's account file is beside it; another home's is in it.
    claude_fixture(temp.path(), "synthetic-current", 12.0);
    let second = temp.path().join(".claude-2");
    fs::create_dir_all(&second).unwrap();
    claude_fixture(&second, "synthetic-current", 64.0);
    let empty_home = temp.path().join("empty");
    fs::create_dir_all(&empty_home).unwrap();
    let homes = [
        home(temp.path(), ".claude"),
        home(temp.path(), ".claude-2"),
        home(temp.path(), "empty"),
    ];
    let (rows, _) = AccountUsageCollector::new().rows(
        &mut sign_ins(temp.path()),
        &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
    );
    let used: Vec<_> = rows
        .iter()
        .map(|row| row.own(WindowKind::Session).map(|w| w.used_percent))
        .collect();
    assert_eq!(used, [Some(12.0), Some(64.0), None]);
    assert_eq!(rows[1].profile, ".claude-2");
    assert_eq!(rows[1].home_id, homes[1].id(Provider::Claude));
    assert_ne!(rows[0].home_id, rows[1].home_id);
}

/// Claude Code 2.1.330 takes a non-empty legacy `.config.json` in the
/// home for its account file, beside the default home's `.claude.json`
/// too, which it then leaves unused with its old cache. Where TTAM
/// cannot tell which file it takes, the row shows nothing and says why.
#[test]
fn a_claude_home_with_a_legacy_configuration_file_reads_its_cache_there_or_nothing() {
    let temp = TempDir::new().unwrap();
    claude_fixture(temp.path(), "synthetic-current", 12.0);
    let default = home(temp.path(), ".claude");
    fs::create_dir_all(&default.path).unwrap();
    claude_fixture(&default.path, "synthetic-current", 55.0);
    let legacy = default.path.join(".config.json");
    fs::rename(default.path.join(".claude.json"), &legacy).unwrap();
    let homes = PerProvider::claude_codex(vec![default], Vec::new());
    let mut collector = AccountUsageCollector::new();
    let mut sign_ins = sign_ins(temp.path());
    let (rows, _) = collector.rows(&mut sign_ins, &homes);
    assert_eq!(
        rows[0].own(WindowKind::Session).map(|w| w.used_percent),
        Some(55.0)
    );
    assert!(
        rows[0].source.contains(".config.json"),
        "{}",
        rows[0].source
    );
    fs::write(&legacy, "").unwrap();
    let (rows, _) = collector.rows(&mut sign_ins, &homes);
    assert!(
        rows[0].windows.is_empty() && rows[0].observed_at_ms.is_none(),
        "{:?}",
        rows[0]
    );
    assert_eq!(
        rows[0].note.as_deref(),
        Some(Unknown::AccountFile.why()),
        "{:?}",
        rows[0]
    );
    // Nor is the reading from before shown once the settings cannot be read
    // either.
    let settings = temp.path().join(".claude/settings.json");
    fs::create_dir(&settings).unwrap();
    let (rows, _) = collector.rows(&mut sign_ins, &homes);
    assert_eq!(
        rows[0].status.error.as_deref(),
        Some(Unknown::Settings.why())
    );
    assert!(rows[0].windows.is_empty(), "{:?}", rows[0]);
    fs::remove_dir(&settings).unwrap();
    // Without it, `.claude.json` beside the home is the account file, of
    // a sign-in after one TTAM could not follow: a reading fetched before
    // is not shown.
    fs::remove_file(&legacy).unwrap();
    let (rows, _) = collector.rows(&mut sign_ins, &homes);
    assert_ne!(rows[0].note.as_deref(), Some(Unknown::AccountFile.why()));
    assert!(rows[0].windows.is_empty(), "{:?}", rows[0]);
    claude_fixture(temp.path(), "synthetic-current", 12.0);
    let mut cache = fs::read_to_string(temp.path().join(".claude.json")).unwrap();
    cache = cache.replace("1000000", &now_ms().to_string());
    fs::write(temp.path().join(".claude.json"), cache).unwrap();
    let (rows, _) = AccountUsageCollector::new().rows(&mut sign_ins, &homes);
    assert_eq!(
        rows[0].own(WindowKind::Session).map(|w| w.used_percent),
        Some(12.0)
    );
}

/// A home whose own settings hand Claude Code another sign-in shows
/// nothing of the account saved there: no plan, no saved answer, no
/// status line reading and no shared account, at once, and also when a
/// later look fails. Without the settings it is an ordinary home again,
/// whose account is seen afresh.
#[test]
fn a_claude_home_its_own_settings_override_shows_no_account() {
    use crate::claude_settings::tests::{HIDDEN, gateway, save};
    let temp = TempDir::new().unwrap();
    claude_fixture(temp.path(), "synthetic-current", 12.0);
    let default = home(temp.path(), ".claude");
    let other = home(temp.path(), ".claude-other");
    fs::create_dir_all(&other.path).unwrap();
    fs::copy(
        temp.path().join(".claude.json"),
        other.path.join(".claude.json"),
    )
    .unwrap();
    let export = temp.path().join(".cache/ttam/claude-statusline");
    fs::create_dir_all(&export).unwrap();
    let exported = |at: u64| {
        fs::write(
            export.join("synthetic.json"),
            serde_json::json!({
                "session_id": "11111111-2222-4333-8444-555555555555",
                "rate_limits": {"five_hour": {"used_percentage": 71.0, "resets_at": at / 1000 + 3600}},
                "written_at": at,
            })
            .to_string(),
        )
        .unwrap();
    };
    exported(now_ms());
    let homes = PerProvider::claude_codex(vec![default.clone(), other.clone()], Vec::new());
    let mut collector = AccountUsageCollector::with_cache_home(None);
    let mut sign_ins = sign_ins(temp.path());
    let mut rows = || {
        let (mut rows, diagnostics) = collector.rows(&mut sign_ins, &homes);
        sign_ins.same_accounts(&homes, &mut Looks::default(), &mut rows);
        (rows, diagnostics)
    };
    let (before, _) = rows();
    assert_eq!(
        before[0].own(WindowKind::Session).map(|w| w.used_percent),
        Some(71.0),
        "{:?}",
        before[0]
    );
    assert!(before[0].plan.is_some());
    assert_eq!(before[1].same_account, Some(before[0].home_id.clone()));

    let nothing_shown = |row: &AccountUsage| {
        assert!(
            row.plan.is_none() && row.windows.is_empty() && row.observed_at_ms.is_none(),
            "{row:?}"
        );
        assert!(!row.status.live && row.sign_in.is_none(), "{row:?}");
    };
    save(&default.path, &gateway());
    let (after, diagnostics) = rows();
    nothing_shown(&after[0]);
    assert_eq!(after[0].status.unusable, Some(Unusable::Overridden));
    assert_eq!(after[0].status.error, None);
    assert!(
        after[0]
            .status
            .unavailable
            .as_deref()
            .unwrap()
            .contains("ANTHROPIC_AUTH_TOKEN")
    );
    assert_eq!(
        (&after[0].same_account, &after[1].same_account),
        (&None, &None)
    );
    assert!(after[1].plan.is_some(), "{:?}", after[1]);
    assert!(!format!("{after:?}{diagnostics:?}").contains(HIDDEN));
    assert!(!serde_json::to_string(&after).unwrap().contains(HIDDEN));

    save(&default.path, "{");
    let (damaged, _) = rows();
    nothing_shown(&damaged[0]);
    assert_eq!(
        damaged[0].status.error.as_deref(),
        Some(Unknown::Settings.why())
    );

    save(&default.path, "{}");
    let (again, _) = rows();
    assert!(again[0].plan.is_some() && again[0].windows.is_empty());
    assert_eq!(again[0].status.unusable, None);
    assert!(again[0].sign_in.is_some() && again[0].sign_in != before[0].sign_in);
    assert_eq!(again[1].same_account, Some(again[0].home_id.clone()));
    exported(now_ms() + 1);
    assert!(rows().0[0].own(WindowKind::Session).is_some());
}

/// A settings file that cannot be read leaves the account unknown: what
/// was shown stays, no longer live, and is this account's again after.
#[test]
fn a_claude_home_whose_settings_cannot_be_read_keeps_its_reading_but_not_live() {
    let temp = TempDir::new().unwrap();
    claude_fixture(temp.path(), "synthetic-current", 12.0);
    let default = home(temp.path(), ".claude");
    let homes = PerProvider::claude_codex(vec![default.clone()], Vec::new());
    let mut collector = AccountUsageCollector::with_cache_home(None);
    let mut sign_ins = sign_ins(temp.path());
    let first = collector.rows(&mut sign_ins, &homes).0.remove(0);
    crate::claude_settings::tests::save(&default.path, "{");
    let unknown = collector.rows(&mut sign_ins, &homes).0.remove(0);
    assert_eq!(unknown.windows, first.windows);
    assert!(!unknown.status.live);
    assert_eq!(
        unknown.status.error.as_deref(),
        Some(Unknown::Settings.why())
    );
    crate::claude_settings::tests::save(&default.path, "{}");
    let after = collector.rows(&mut sign_ins, &homes).0.remove(0);
    assert_eq!((after.windows, after.status.error), (first.windows, None));
    assert_eq!(after.sign_in, first.sign_in);
}

#[test]
fn invalid_percentage_partial_and_huge_claude_files_are_bounded() {
    let temp = TempDir::new().unwrap();
    claude_fixture(temp.path(), "synthetic-current", 1000.0);
    let homes = [home(temp.path(), ".claude")];
    let (rows, _) = AccountUsageCollector::new().rows(
        &mut sign_ins(temp.path()),
        &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
    );
    assert!(rows[0].own(WindowKind::Session).is_none());
    assert!(rows[0].own(WindowKind::Weekly).is_some());
    fs::write(temp.path().join(".claude.json"), b"{\"oauthAccount\":").unwrap();
    let (rows, diagnostics) = AccountUsageCollector::new().rows(
        &mut sign_ins(temp.path()),
        &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
    );
    assert!(rows[0].own(WindowKind::Session).is_none());
    assert!(!diagnostics.is_empty());
    File::create(temp.path().join(".claude.json"))
        .unwrap()
        .set_len((CLAUDE_MAX + 1) as u64)
        .unwrap();
    let (rows, diagnostics) = AccountUsageCollector::new().rows(
        &mut sign_ins(temp.path()),
        &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
    );
    assert!(rows[0].own(WindowKind::Session).is_none());
    // Too large to tell even which account is signed in.
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("4 MiB read bound"))
    );
}

#[test]
fn a_claude_profile_without_billing_does_not_confirm_a_paid_personal_tier() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("synthetic.json");
    let home = home(temp.path(), ".claude");
    let read = |kind: &str, billing: &str, fetched: u64, profile: &str| {
        fs::write(&path, format!(r#"{{"oauthAccount":{{"accountUuid":"same","organizationType":"{kind}","billingType":{billing},"profileFetchedAt":{profile}}},"cachedUsageUtilization":{{"accountUuid":"same","fetchedAtMs":{fetched},"utilization":{{"seven_day":{{"utilization":38}}}}}}}}"#)).unwrap();
        claude_row(&path, &home, &mut BYTE_BUDGET.clone(), &mut diagnostics()).0
    };
    for kind in ["claude_max", "claude_pro"] {
        let old = read(kind, r#""none""#, 1000, "2000");
        assert_eq!(old.plan, None);
        assert!(old.windows.is_empty() && old.observed_at_ms.is_none());
        assert!(old.note.unwrap().contains("billing"));
        assert_eq!(read(kind, r#""none""#, 2000, "2000").windows.len(), 1);
        let undated = read(kind, r#""none""#, 1000, "null");
        assert!(undated.plan.is_none() && undated.windows.len() == 1);
        for billing in [r#""stripe_subscription""#, "null", "42"] {
            let active = read(kind, billing, 1000, "2000");
            assert!(active.plan.is_some() && active.windows.len() == 1);
        }
    }
    for kind in ["claude_team", "claude_enterprise", "claude_free"] {
        let other = read(kind, r#""none""#, 1000, "2000");
        assert!(other.plan.is_some() && other.windows.len() == 1);
    }
}

#[test]
fn a_claude_organization_with_a_personal_rate_limit_keeps_its_plan_and_usage() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("synthetic.json");
    for (kind, expected) in [
        ("claude_team", "Claude Team"),
        ("claude_enterprise", "Claude Enterprise"),
        ("claude_free", "Claude Free"),
    ] {
        let file = format!(
            r#"{{"oauthAccount":{{"accountUuid":"same","organizationType":"{kind}","organizationRateLimitTier":"default_claude_max_20x","billingType":"none","profileFetchedAt":2000}}}}"#
        );
        crate::live_usage::tests::save_answer_in(&path, &file, "same", 1000, 0);
        let row = claude_row(
            &path,
            &home(temp.path(), ".claude"),
            &mut BYTE_BUDGET.clone(),
            &mut diagnostics(),
        )
        .0;
        assert_eq!(row.plan.as_deref(), Some(expected));
        assert_eq!(row.observed_at_ms, Some(1000));
    }
}

#[test]
fn a_claude_plan_is_named_by_a_display_name_claude_code_accepts_else_by_type_and_tier() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("synthetic.json");
    let plan = |name: &str| {
        fs::write(&path, format!(r#"{{"oauthAccount":{{"organizationType":"claude_max","organizationRateLimitTier":"default_claude_max_20x","accountUuid":"same","planDisplayName":{name}}}}}"#)).unwrap();
        claude_row(
            &path,
            &home(temp.path(), ".claude"),
            &mut BYTE_BUDGET.clone(),
            &mut diagnostics(),
        )
        .0
        .plan
    };
    let forty = format!("\"{}\"", "a".repeat(40));
    for (name, expected) in [
        (r#""Ultra""#, "Claude Ultra"),
        (r#""Max 20x+""#, "Claude Max 20x+"),
        (r#""Équipe 2.0""#, "Claude Équipe 2.0"),
        (r#""九""#, "Claude 九"),
        (&forty, &*format!("Claude {}", "a".repeat(40))),
    ] {
        assert_eq!(plan(name).as_deref(), Some(expected), "{name}");
    }
    for name in [
        r#""Ultra\u001b[31m""#,
        r#""Ul\ttra""#,
        r#""Ultra\n""#,
        r#"" Ultra""#,
        r#""Ultra-""#,
        r#""Ultra!""#,
        r#""""#,
        &format!("\"{}\"", "a".repeat(41)),
        "null",
        "42",
    ] {
        assert_eq!(plan(name).as_deref(), Some("Claude Max 20x"), "{name}");
    }
}

#[test]
fn claude_locked_reason_and_extra_usage_are_allowlisted_metadata() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("synthetic.json");
    // Read a minute ago: a five-hour window without a reset has not
    // ended yet.
    let fetched = now_ms() - 60_000;
    fs::write(&path, format!(r#"{{"oauthAccount":{{"accountUuid":"same"}},"cachedUsageUtilization":{{"accountUuid":"same","fetchedAtMs":{fetched},"utilization":{{"five_hour":{{"utilization":100,"locked_reason":"organization_policy"}},"extra_usage":{{"is_enabled":true,"utilization":12,"token":"PRIVATE TOKEN"}}}}}}}}"#)).unwrap();
    let row = claude_row(
        &path,
        &home(temp.path(), ".claude"),
        &mut BYTE_BUDGET.clone(),
        &mut diagnostics(),
    )
    .0;
    assert_eq!(row.status.limited.as_deref(), Some("organization_policy"));
    assert_eq!(row.status.extra_usage.as_deref(), Some("extra usage 12%"));
    assert!(!serde_json::to_string(&row).unwrap().contains("PRIVATE"));
}

/// The row of an account file whose usage answer `utilization` was
/// fetched ten minutes ago, so that the row is no longer live.
fn claude_cached(utilization: &str) -> AccountUsage {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("synthetic.json");
    let fetched = now_ms() - 10 * 60_000;
    fs::write(&path, format!(r#"{{"oauthAccount":{{"accountUuid":"same"}},"cachedUsageUtilization":{{"accountUuid":"same","fetchedAtMs":{fetched},"utilization":{utilization}}}}}"#)).unwrap();
    claude_row(
        &path,
        &home(temp.path(), ".claude"),
        &mut BYTE_BUDGET.clone(),
        &mut diagnostics(),
    )
    .0
}

#[test]
fn a_usage_answer_that_cannot_be_read_says_so_and_keeps_the_plan() {
    for (utilization, said) in [(r#"{"five_hour":"full"}"#, true), ("{}", false)] {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("synthetic.json");
        let fetched = now_ms() - 60_000;
        fs::write(&path, format!(r#"{{"oauthAccount":{{"accountUuid":"same","organizationType":"claude_max","organizationRateLimitTier":"default_claude_max_20x"}},"cachedUsageUtilization":{{"accountUuid":"same","fetchedAtMs":{fetched},"utilization":{utilization}}}}}"#)).unwrap();
        let mut diagnostics = diagnostics();
        let (row, _) = claude_row(
            &path,
            &home(temp.path(), ".claude"),
            &mut BYTE_BUDGET.clone(),
            &mut diagnostics,
        );
        assert_eq!(row.plan.as_deref(), Some("Claude Max 20x"), "{utilization}");
        assert!(row.observed_at_ms.is_none() && row.windows.is_empty());
        let warned = diagnostics.items.iter().any(|item| {
            item.source == "account_usage"
                && item.message.contains("usage answer that could not be read")
        });
        assert_eq!(warned, said, "{utilization}");
    }
}

#[test]
fn a_reset_time_is_a_string_or_unix_seconds_and_anything_else_keeps_its_window() {
    for (resets, expected) in reset_times() {
        let row = claude_cached(&format!(
            r#"{{"five_hour":{{"utilization":10,"resets_at":{resets}}},
            "seven_day":{{"utilization":20,"resets_at":{resets}}},
            "limits":[{{"kind":"weekly_scoped","group":"weekly","percent":30,"resets_at":{resets},"scope":{{"model":{{"display_name":"Synthetic"}}}}}}]}}"#
        ));
        let session = row.own(WindowKind::Session).expect(&resets);
        let week = row.own(WindowKind::Weekly).expect(&resets);
        let scoped = row
            .windows
            .iter()
            .find(|w| w.scope.as_deref() == Some("Synthetic"))
            .expect(&resets);
        assert_eq!(
            [session.used_percent, week.used_percent, scoped.used_percent],
            [10.0, 20.0, 30.0],
            "{resets}"
        );
        for window in [session, week, scoped] {
            assert_eq!(window.resets_at_ms, expected, "{resets}");
        }
    }
}

#[test]
fn claude_says_the_account_or_one_window_is_limited() {
    let row = claude_cached(r#"{"locked_reason":"synthetic_account_limit"}"#);
    assert_eq!(
        row.status.limited.as_deref(),
        Some("synthetic_account_limit")
    );
    assert!(row.windows.is_empty());
    assert_eq!(row.note.as_deref(), Some(CACHED_NOTE));
    let row = claude_cached(
        r#"{"five_hour":{"utilization":40},"seven_day":{"utilization":100,"resets_at":1893456000,"locked_reason":"synthetic_week_limit"}}"#,
    );
    assert_eq!(row.own(WindowKind::Session).unwrap().limited, None);
    assert_eq!(
        row.own(WindowKind::Weekly).unwrap().limited.as_deref(),
        Some("synthetic_week_limit")
    );
}

#[test]
fn extra_usage_alone_is_a_reading_and_spend_is_not_extra_usage() {
    for (extra, label) in [
        (
            r#"{"is_enabled":false,"utilization":50}"#,
            "extra usage disabled",
        ),
        (r#"{"is_enabled":true,"utilization":12}"#, "extra usage 12%"),
        (
            r#"{"is_enabled":true,"utilization":null,"used_credits":5,"monthly_limit":20}"#,
            "extra usage 25%",
        ),
        (
            r#"{"is_enabled":true,"monthly_limit":null}"#,
            "extra usage enabled",
        ),
    ] {
        let row = claude_cached(&format!(r#"{{"five_hour":null,"extra_usage":{extra}}}"#));
        assert_eq!(row.status.extra_usage.as_deref(), Some(label), "{extra}");
        assert!(row.windows.is_empty());
        assert!(row.observed_at_ms.is_some());
        assert_eq!(row.note.as_deref(), Some(CACHED_NOTE));
    }
    let spend = r#""spend":{"enabled":true,"percent":50,"used_credits":5,"monthly_limit":10}"#;
    let row = claude_cached(&format!(r#"{{"seven_day":{{"utilization":20}},{spend}}}"#));
    assert_eq!(row.status.extra_usage, None);
    assert!(row.own(WindowKind::Weekly).is_some());
    let row = claude_cached(&format!(r#"{{"five_hour":null,{spend}}}"#));
    assert_eq!(row.status.extra_usage, None);
    assert_eq!(row.observed_at_ms, None);
    assert_eq!(row.note.as_deref(), Some(NO_READING));
}

/// The row a Claude home whose account cache holds `utilization` shows.
/// Not the default home, so no status line export is read.
fn claude_scoped(utilization: &str) -> AccountUsage {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "custom");
    fs::create_dir_all(&home.path).unwrap();
    fs::write(
        home.path.join(".claude.json"),
        format!(r#"{{"oauthAccount":{{"accountUuid":"same"}},"cachedUsageUtilization":{{"accountUuid":"same","fetchedAtMs":1000000,"utilization":{utilization}}}}}"#),
    )
    .unwrap();
    AccountUsageCollector::new()
        .rows(
            &mut sign_ins(temp.path()),
            &PerProvider::claude_codex([home].to_vec(), [].to_vec()),
        )
        .0
        .remove(0)
}

#[test]
fn claude_scoped_windows_come_from_limits_model_scoped_and_per_model_windows() {
    let row = claude_scoped(
        r#"{"five_hour":null,"seven_day":{"utilization":30,"resets_at":"2026-11-12T00:00:00Z","limit_dollars":null},
        "seven_day_opus":{"utilization":12.5,"resets_at":"2026-11-13T00:00:00Z"},"seven_day_sonnet":null,
        "limits":[
          {"kind":"weekly_all","group":"weekly","percent":30,"severity":"normal","resets_at":"2026-11-12T00:00:00Z","scope":null,"is_active":true},
          {"kind":"weekly_scoped","group":"weekly","percent":64,"severity":"normal","resets_at":"2026-11-12T00:00:00Z","scope":{"model":{"id":null,"display_name":"Synthetic"},"surface":null},"is_active":false,"future":{"nested":[1]}},
          {"kind":"daily_scoped","percent":5,"scope":{"model":null,"surface":{"display_name":"Synthetic surface"}}},
          {"kind":"monthly_scoped","percent":9,"scope":{"model":{"display_name":"Synthetic"}}},
          {"kind":"fortnight_scoped","group":"fortnight","percent":11,"scope":{"model":{"display_name":"Synthetic"}}},
          {"kind":"weekly_scoped","percent":"high","scope":{"model":{"display_name":"Malformed"}}},
          {"kind":"weekly_scoped","percent":101,"scope":{"model":{"display_name":"Too high"}}},
          {"kind":"weekly_scoped","percent":7,"scope":"PRIVATE CONTENT"},
          42
        ],
        "model_scoped":[{"display_name":"synthetic","utilization":99},{"display_name":"Other","utilization":3,"resets_at":"bad","locked_reason":"synthetic_lock"},{"display_name":null,"utilization":50}],
        "unknown_block":{"rows":[{"display_name":"PRIVATE CONTENT"}]}}"#,
    );
    let windows: Vec<_> = row
        .windows
        .iter()
        .map(|w| {
            (
                w.scope.as_deref(),
                w.kind,
                w.label.as_deref(),
                w.used_percent,
                w.window_minutes,
                w.resets_at_ms.is_some(),
                w.limited.as_deref(),
            )
        })
        .collect();
    use WindowKind::*;
    assert_eq!(
        windows,
        [
            // The account's own week, reported again in `limits`; its
            // five-hour window is absent.
            (None, Weekly, None, 30.0, Some(10_080), true, None),
            // The lowercase repeat in `model_scoped` is the same limit
            // in the same reading: its higher share, with the length and
            // reset `limits` gives, in the place and the name `limits`
            // gave it.
            (
                Some("Synthetic"),
                Weekly,
                None,
                99.0,
                Some(10_080),
                true,
                None
            ),
            (
                Some("Synthetic surface"),
                Other,
                None,
                5.0,
                Some(1440),
                false,
                None
            ),
            // One scope can have windows of several periods.
            (Some("Synthetic"), Monthly, None, 9.0, None, false, None),
            (
                Some("Synthetic"),
                Other,
                Some("fortnight"),
                11.0,
                None,
                false,
                None
            ),
            (
                Some("Other"),
                Weekly,
                None,
                3.0,
                None,
                false,
                Some("synthetic_lock")
            ),
            (Some("Opus"), Weekly, None, 12.5, Some(10_080), true, None),
        ]
    );
    assert_eq!(row.observed_at_ms, Some(1000000));
    // Every window carries the cache's own observation time.
    assert!(row.windows.iter().all(|w| w.observed_at_ms == 1000000));
    let output = serde_json::to_string(&row).unwrap();
    assert!(!output.contains("PRIVATE"));
    assert!(output.contains(r#""scope":"Synthetic surface","kind":"other""#));
}

#[test]
fn a_scoped_week_in_limits_and_model_scoped_shows_its_higher_share() {
    let row = claude_scoped(
        r#"{"limits":[{"kind":"weekly_scoped","group":"weekly","percent":64,"resets_at":"2030-01-01T00:00:00Z","locked_reason":"weekly_limit","scope":{"model":{"display_name":"Synthetic"}}}],
        "model_scoped":[{"display_name":"Synthetic","utilization":99}]}"#,
    );
    // The repeat without a reset keeps what `limits` says of the window.
    assert_eq!(
        row.shares(now_ms()),
        [(Some("Synthetic"), WindowKind::Weekly, Some(10_080), 99.0)]
    );
    let week = row.scoped()[0];
    assert_eq!(week.resets_at_ms, Some(1_893_456_000_000));
    assert!(week.limited.is_some());
    assert!(
        row.windows.iter().all(|w| w.used_percent != 64.0),
        "{row:?}"
    );
}

#[test]
fn an_account_wide_week_in_limits_is_the_accounts_week() {
    let row = claude_scoped(
        r#"{"seven_day":{"utilization":30},"limits":[{"kind":"weekly_all","group":"weekly","percent":32,"resets_at":"2030-01-01T00:00:00Z","scope":null},{"kind":"weekly_scoped","percent":7,"scope":{"model":{"display_name":""}}}]}"#,
    );
    // The same week twice: the higher share, once.
    assert_eq!(
        row.shares(now_ms()),
        [(None, WindowKind::Weekly, Some(10_080), 32.0)]
    );
    let week = row.own(WindowKind::Weekly).unwrap();
    assert_eq!(week.resets_at_ms, Some(1_893_456_000_000));
    // Without a separate `seven_day` it is still the account's week.
    // A scoped kind without its scope, or the limit of one surface, is
    // not.
    let row = claude_scoped(
        r#"{"limits":[{"kind":"weekly_all","group":"weekly","percent":32,"resets_at":"2030-01-01T00:00:00Z","scope":null},{"kind":"weekly_scoped","group":"weekly","percent":99},{"kind":"weekly_cowork","group":"weekly","percent":88,"scope":null}]}"#,
    );
    assert_eq!(
        row.shares(now_ms()),
        [(None, WindowKind::Weekly, Some(10_080), 32.0)]
    );
}

#[test]
fn a_claude_limit_that_names_no_period_is_its_model_scoped_weekly_limit_once() {
    let row = claude_scoped(
        r#"{"limits":[{"percent":40,"resets_at":"2026-11-12T00:00:00Z","scope":{"model":{"display_name":"Synthetic"}}}],
        "model_scoped":[{"display_name":"Synthetic","utilization":40}]}"#,
    );
    let scoped: Vec<_> = row
        .scoped()
        .iter()
        .map(|w| {
            (
                w.scope.as_deref(),
                w.kind,
                w.used_percent,
                w.resets_at_ms.is_some(),
            )
        })
        .collect();
    assert_eq!(
        scoped,
        [(Some("Synthetic"), WindowKind::Weekly, 40.0, true)]
    );
}

#[test]
fn claude_scoped_windows_absent_or_malformed_leave_the_reading_intact() {
    for utilization in [
        r#"{"seven_day":{"utilization":30}}"#,
        r#"{"seven_day":{"utilization":30},"limits":null,"model_scoped":null,"seven_day_opus":null}"#,
        r#"{"seven_day":{"utilization":30},"limits":"bogus","model_scoped":{"display_name":"x"},"seven_day_opus":"bogus"}"#,
        r#"{"seven_day":{"utilization":30},"limits":[{"scope":{"model":{"display_name":""}},"percent":5}],"model_scoped":[[],{"utilization":5}]}"#,
    ] {
        let row = claude_scoped(utilization);
        assert!(row.scoped().is_empty(), "{utilization}");
        assert_eq!(
            row.own(WindowKind::Weekly).map(|w| w.used_percent),
            Some(30.0),
            "{utilization}"
        );
    }
    // A reading with only a scoped window is still a reading.
    let row = claude_scoped(r#"{"model_scoped":[{"display_name":"Synthetic","utilization":0}]}"#);
    assert_eq!(row.scoped().len(), 1);
    assert_eq!(row.scoped()[0].used_percent, 0.0);
    assert_eq!(row.observed_at_ms, Some(1000000));
    // At most WINDOWS_MAX, however many the provider lists.
    let many: Vec<String> = (0..40)
        .map(|n| format!(r#"{{"display_name":"model {n}","utilization":{n}}}"#))
        .collect();
    let row = claude_scoped(&format!(r#"{{"model_scoped":[{}]}}"#, many.join(",")));
    assert_eq!(row.windows.len(), WINDOWS_MAX);
}

#[test]
fn statusline_shows_the_newest_report_of_each_window_and_keeps_age() {
    use crate::claude_status::StatuslineReading;
    let temp = TempDir::new().unwrap();
    let mut cache = unread(Provider::Claude, &home(temp.path(), ".claude"));
    let reading = |written, reset, used, kind| StatuslineReading {
        session_id: "synthetic".into(),
        written_at_ms: written,
        context_capacity: None,
        windows: vec![UsageWindow {
            scope: None,
            kind,
            label: None,
            used_percent: used,
            window_minutes: None,
            resets_at_ms: Some(reset),
            limited: None,
            observed_at_ms: written,
            earlier: None,
        }],
    };
    let at = 200_000_000;
    // Scoped windows from an older cache reading keep that reading's
    // time; the cache's own account-wide window is replaced.
    let scoped = UsageWindow {
        scope: Some("Synthetic".into()),
        kind: WindowKind::Weekly,
        label: None,
        used_percent: 50.0,
        window_minutes: Some(10_080),
        resets_at_ms: None,
        limited: None,
        observed_at_ms: at - 7_200_000,
        earlier: None,
    };
    let cached_week = UsageWindow {
        scope: None,
        ..scoped.clone()
    };
    cache.observe(at - 7_200_000, [cached_week, scoped]);
    use WindowKind::*;
    let readings = vec![
        reading(at - 100, at + 10000, 20.0, Session),
        reading(at - 200, at + 10000, 40.0, Session),
        reading(at - 300, at + 20000, 1.0, Session),
        // Reset since it was written.
        reading(at - 400, at - 1, 90.0, Session),
        reading(at - 500, at + 20000, 60.0, Weekly),
        reading(at - 86_400_001, at + 999999, 100.0, Session),
    ];
    merge_statusline(&mut cache, &readings, at, 0);
    let row = cache.resolve(at);
    // The newest report of each window, whatever its share.
    assert_eq!(row.own(Session).unwrap().used_percent, 20.0);
    assert_eq!(row.own(Weekly).unwrap().used_percent, 60.0);
    assert_eq!(row.observed_at_ms, Some(at - 500));
    assert_eq!(row.scoped()[0].observed_at_ms, at - 7_200_000);
    assert_eq!(row.windows.len(), 3);
    assert_eq!(row.source, STATUSLINE_SOURCE);
    // After an account switch, readings written before it are not used.
    let mut switched = unread(Provider::Claude, &home(temp.path(), ".claude"));
    merge_statusline(&mut switched, &readings, at, at - 250);
    let switched = switched.resolve(at);
    assert_eq!(switched.own(Session).unwrap().used_percent, 20.0);
    assert!(switched.own(Weekly).is_none());
    assert_eq!(switched.observed_at_ms, Some(at - 100));
    let mut none = unread(Provider::Claude, &home(temp.path(), ".claude"));
    merge_statusline(&mut none, &readings, at, at);
    let none = none.resolve(at);
    assert!(none.observed_at_ms.is_none() && none.source != STATUSLINE_SOURCE);
}

/// A row's source and note are of the record that gives it its time,
/// the newer of a saved answer at 80 % and a status line record at
/// 70 %, a minute apart. Live while that time is fresh, cached after.
#[test]
fn a_claude_row_names_the_record_its_time_is_of() {
    use crate::claude_status::StatuslineReading;
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("synthetic.json");
    let at = now_ms();
    let (older, newer) = (at - 2 * 60_000, at - 60_000);
    let reset = (at / 1000 + 7200) * 1000;
    let saved = "cached Claude usage (synthetic.json cachedUsageUtilization)";
    let home = home(temp.path(), ".claude");
    for (fetched, written, shown) in [
        (
            older,
            newer,
            (70.0, newer, STATUSLINE_SOURCE, STATUSLINE_CACHED),
        ),
        (newer, older, (80.0, newer, SAVED_SOURCE, saved)),
    ] {
        fs::write(&path, format!(r#"{{"oauthAccount":{{"accountUuid":"same"}},"cachedUsageUtilization":{{"accountUuid":"same","fetchedAtMs":{fetched},"utilization":{{"five_hour":{{"utilization":80,"resets_at":{}}}}}}}}}"#, reset / 1000)).unwrap();
        let used = 70.0;
        let (mut budget, mut diagnostics) = (usize::MAX, diagnostics());
        let (mut reading, _) = read_claude(&path, &home, 0, at, &mut budget, &mut diagnostics);
        let status = StatuslineReading {
            session_id: "synthetic".into(),
            written_at_ms: written,
            context_capacity: None,
            windows: vec![UsageWindow {
                scope: None,
                kind: WindowKind::Session,
                label: None,
                used_percent: used,
                window_minutes: Some(300),
                resets_at_ms: Some(reset),
                limited: None,
                observed_at_ms: written,
                earlier: None,
            }],
        };
        merge_statusline(&mut reading, &[status], at, 0);
        let (share, time, live, cached) = shown;
        let row = reading.resolve(at);
        let session = |row: &AccountUsage| row.own(WindowKind::Session).unwrap().used_percent;
        assert_eq!(
            (
                session(&row),
                row.observed_at_ms,
                row.status.live,
                row.source.as_str()
            ),
            (share, Some(time), true, live)
        );
        let later = reading.resolve(at + 5 * 60_000);
        assert_eq!(
            (session(&later), later.status.live, later.source.as_str()),
            (share, false, cached)
        );
    }
}

#[test]
fn the_statusline_shows_the_window_still_running_however_many_sessions_saw_one_end() {
    use crate::claude_status::StatuslineReading;
    let temp = TempDir::new().unwrap();
    let hour = 3_600_000;
    let at = 200_000_000;
    // Session files in the order they are read: five-hour windows at the
    // share each ended with, then the one running now.
    let readings: Vec<_> = [(23, 19, 90.0), (18, 14, 80.0), (13, 9, 70.0), (8, 4, 60.0)]
        .into_iter()
        .map(|(written, reset, used)| (at - written * hour, at - reset * hour, used))
        .chain([(at - hour, at + 4 * hour, 10.0)])
        .map(|(written, reset, used)| StatuslineReading {
            session_id: "synthetic".into(),
            written_at_ms: written,
            context_capacity: None,
            windows: vec![UsageWindow {
                scope: None,
                kind: WindowKind::Session,
                label: None,
                used_percent: used,
                window_minutes: Some(300),
                resets_at_ms: Some(reset),
                limited: None,
                observed_at_ms: written,
                earlier: None,
            }],
        })
        .collect();
    let mut reading = unread(Provider::Claude, &home(temp.path(), ".claude"));
    merge_statusline(&mut reading, &readings, at, 0);
    let row = reading.resolve(at);
    let five_hours = row.own(WindowKind::Session).unwrap();
    assert_eq!(
        (
            five_hours.used_percent,
            five_hours.window_minutes,
            five_hours.resets_at_ms
        ),
        (10.0, Some(300), Some(at + 4 * hour))
    );
    assert!(five_hours.current(at));
}

#[test]
fn the_statusline_never_takes_an_account_past_the_window_limit() {
    use crate::claude_status::StatuslineReading;
    let temp = TempDir::new().unwrap();
    let at = 200_000_000;
    let window = |scope: Option<String>, kind| UsageWindow {
        scope,
        kind,
        label: None,
        used_percent: 10.0,
        window_minutes: None,
        resets_at_ms: Some(at + 10_000),
        limited: None,
        observed_at_ms: at - 100,
        earlier: None,
    };
    let mut cache = unread(Provider::Claude, &home(temp.path(), ".claude"));
    cache.observe(
        at - 100,
        (0..WINDOWS_MAX).map(|n| window(Some(format!("model {n}")), WindowKind::Weekly)),
    );
    let reading = StatuslineReading {
        session_id: "synthetic".into(),
        written_at_ms: at - 100,
        context_capacity: None,
        windows: vec![
            window(None, WindowKind::Session),
            window(None, WindowKind::Weekly),
        ],
    };
    merge_statusline(&mut cache, &[reading], at, 0);
    let row = cache.resolve(at);
    assert_eq!(row.windows.len(), WINDOWS_MAX);
    assert!(row.own(WindowKind::Session).is_some() && row.own(WindowKind::Weekly).is_some());
}

#[test]
fn an_account_wide_limit_listed_after_the_most_scoped_ones_is_shown_and_limits_the_account() {
    let scoped: Vec<String> = (0..WINDOWS_MAX)
        .map(|n| {
            format!(
                r#"{{"kind":"weekly_scoped","group":"weekly","percent":{n},"scope":{{"model":{{"display_name":"model {n}"}}}}}}"#
            )
        })
        .collect();
    let row = claude_scoped(&format!(
        r#"{{"limits":[{},{{"kind":"weekly_all","group":"weekly","percent":100,"resets_at":"2030-01-01T00:00:00Z","locked_reason":"weekly_limit","scope":null}}]}}"#,
        scoped.join(",")
    ));
    assert_eq!(row.windows.len(), WINDOWS_MAX);
    assert_eq!(
        row.own(WindowKind::Weekly).map(|w| w.used_percent),
        Some(100.0)
    );
    assert_eq!(row.status.limited.as_deref(), Some("weekly_limit"));
}

#[test]
fn a_status_line_window_that_resets_before_the_output_gives_way_to_the_one_still_running() {
    use crate::claude_status::StatuslineReading;
    let temp = TempDir::new().unwrap();
    let at = 200_000_000;
    let reading = |reset, used| StatuslineReading {
        session_id: "synthetic".into(),
        written_at_ms: at - 1000,
        context_capacity: None,
        windows: vec![UsageWindow {
            scope: None,
            kind: WindowKind::Session,
            label: None,
            used_percent: used,
            window_minutes: Some(300),
            resets_at_ms: Some(reset),
            limited: None,
            observed_at_ms: at - 1000,
            earlier: None,
        }],
    };
    let mut reading_now = unread(Provider::Claude, &home(temp.path(), ".claude"));
    merge_statusline(
        &mut reading_now,
        &[reading(at + 2000, 90.0), reading(at + 3_600_000, 22.0)],
        at,
        0,
    );
    let row = reading_now.resolve(at + 4000);
    let five_hours = row.own(WindowKind::Session).unwrap();
    assert_eq!(
        (five_hours.used_percent, five_hours.window_minutes),
        (22.0, Some(300))
    );
    assert_eq!(five_hours.resets_at_ms, Some(at + 3_600_000));
    assert!(five_hours.current(at + 4000));
}

#[test]
fn a_limit_entry_without_a_period_joins_its_dated_entry_and_its_model_scoped_repeat() {
    let row = claude_scoped(
        r#"{"limits":[
          {"kind":"weekly_scoped","group":"weekly","percent":20,"resets_at":"2030-01-01T00:00:00Z","locked_reason":"weekly_limit","scope":{"model":{"display_name":"Synthetic"}}},
          {"percent":95,"scope":{"model":{"display_name":"Synthetic"}}}],
        "model_scoped":[{"display_name":"Synthetic","utilization":30}]}"#,
    );
    let scoped: Vec<_> = row
        .scoped()
        .iter()
        .map(|w| {
            (
                w.kind,
                w.used_percent,
                w.resets_at_ms.is_some(),
                w.limited.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        scoped,
        [(WindowKind::Weekly, 95.0, true, Some("weekly_limit"))]
    );
}

/// The windows `ttam --json usage --cached` lists for status line files
/// written in the order given.
fn status_line_windows(files: &[serde_json::Value]) -> serde_json::Value {
    let temp = TempDir::new().unwrap();
    let claude = home(temp.path(), ".claude");
    fs::create_dir_all(&claude.path).unwrap();
    let directory = temp.path().join("statusline");
    fs::create_dir_all(&directory).unwrap();
    for (n, file) in files.iter().enumerate() {
        fs::write(directory.join(format!("{n}.json")), file.to_string()).unwrap();
    }
    let at = now_ms();
    let (readings, _) = crate::claude_status::read_directory(temp.path(), &claude, &directory, at);
    assert_eq!(readings.len(), files.len());
    let mut reading = unread(Provider::Claude, &claude);
    merge_statusline(&mut reading, &readings, at, 0);
    serde_json::to_value(reading.resolve(at).windows).unwrap()
}

#[test]
fn status_line_files_show_the_same_windows_in_any_order() {
    let at = now_ms();
    let hour = 3_600_000;
    let file = |session: u8, written: u64, five_hour: serde_json::Value| {
        serde_json::json!({
            "session_id": format!("11111111-2222-4333-8444-55555555555{session}"),
            "written_at": written,
            "rate_limits": {"five_hour": five_hour},
        })
    };
    // 90% without a reset, 22% still running, and 90% reset since,
    // written at the same time as the first.
    let undated = file(1, at - 3 * hour, serde_json::json!({"used_percentage": 90}));
    let running = file(
        2,
        at - 60_000,
        serde_json::json!({"used_percentage": 22, "resets_at": (at + 2 * hour) / 1000}),
    );
    let reset = file(
        3,
        at - 3 * hour,
        serde_json::json!({"used_percentage": 90, "resets_at": (at - hour) / 1000}),
    );
    let forward = status_line_windows(&[undated.clone(), running.clone(), reset.clone()]);
    let backward = status_line_windows(&[reset, running, undated]);
    assert_eq!(forward, backward);
}

#[test]
fn an_account_wide_limit_entry_that_is_locked_limits_the_account() {
    let row = claude_scoped(
        r#"{"limits":[{"kind":"weekly_all","group":"weekly","percent":100,"resets_at":"2030-01-01T00:00:00Z","locked_reason":"weekly_limit","scope":null}]}"#,
    );
    assert_eq!(row.status.limited.as_deref(), Some("weekly_limit"));
}

#[test]
fn account_wide_windows_come_before_scoped_ones() {
    let row = claude_scoped(
        r#"{"limits":[
          {"kind":"weekly_scoped","group":"weekly","percent":64,"scope":{"model":{"display_name":"Synthetic"}}},
          {"kind":"weekly_all","group":"weekly","percent":30,"scope":null},
          {"kind":"weekly_scoped","group":"weekly","percent":12,"scope":{"model":{"display_name":"Second"}}}]}"#,
    );
    let scopes: Vec<_> = row.windows.iter().map(|w| w.scope.as_deref()).collect();
    assert_eq!(scopes, [None, Some("Synthetic"), Some("Second")]);
}

#[test]
fn a_newer_status_line_window_that_resets_later_than_an_older_one_can_end_replaces_it() {
    let at = now_ms();
    let hour = 3_600_000;
    let file = |session: u8, written: u64, five_hour: serde_json::Value| {
        serde_json::json!({
            "session_id": format!("11111111-2222-4333-8444-55555555555{session}"),
            "written_at": written,
            "rate_limits": {"five_hour": five_hour},
        })
    };
    let newer = file(
        2,
        at - 60_000,
        serde_json::json!({"used_percentage": 22, "resets_at": (at + 2 * hour) / 1000}),
    );
    let shown: Vec<_> = [
        // Without a reset, five hours after it was written at the latest.
        file(
            1,
            at - 20 * hour,
            serde_json::json!({"used_percentage": 90}),
        ),
        file(1, at - 4 * hour, serde_json::json!({"used_percentage": 90})),
        // The provider ended the window early.
        file(
            1,
            at - 30 * 60_000,
            serde_json::json!({"used_percentage": 60, "resets_at": (at + hour) / 1000}),
        ),
    ]
    .into_iter()
    .map(|older| status_line_windows(&[older, newer.clone()])[0]["used_percent"].clone())
    .collect();
    assert_eq!(shown, [22.0, 22.0, 22.0]);
}

/// The row of a Claude home whose account cache, fetched ten minutes
/// before `at`, holds `utilization`, once a status line record a minute
/// old reports the weekly window at 3 % with the reset `week_reset`.
fn after_a_status_line_week(utilization: &str, week_reset: u64, at: u64) -> AccountUsage {
    let week = UsageWindow {
        resets_at_ms: Some(week_reset),
        ..status_line_window(WindowKind::Weekly, 3.0)
    };
    with_status_lines(utilization, at - 10 * 60_000, &[(at - 60_000, week)], at)
}

/// An account-wide status line window of `kind` at `used` %, without a
/// reset.
fn status_line_window(kind: WindowKind, used: f64) -> UsageWindow {
    UsageWindow {
        scope: None,
        kind,
        label: None,
        used_percent: used,
        window_minutes: Some(if kind == WindowKind::Weekly {
            10_080
        } else {
            300
        }),
        resets_at_ms: None,
        limited: None,
        observed_at_ms: 0,
        earlier: None,
    }
}

/// The row at `at` of a Claude home whose account cache, fetched at
/// `fetched`, holds `utilization`, with one status line file per
/// `(written, window)`, read in this order.
fn with_status_lines(
    utilization: &str,
    fetched: u64,
    files: &[(u64, UsageWindow)],
    at: u64,
) -> AccountUsage {
    use crate::claude_status::StatuslineReading;
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "custom");
    fs::create_dir_all(&home.path).unwrap();
    fs::write(
        home.path.join(".claude.json"),
        format!(
            r#"{{"oauthAccount":{{"accountUuid":"same"}},"cachedUsageUtilization":{{"accountUuid":"same","fetchedAtMs":{fetched},"utilization":{utilization}}}}}"#
        ),
    )
    .unwrap();
    let (mut reading, _) = read_claude(
        &home.path.join(".claude.json"),
        &home,
        0,
        at,
        &mut BYTE_BUDGET.clone(),
        &mut diagnostics(),
    );
    let files: Vec<_> = files
        .iter()
        .map(|(written, window)| StatuslineReading {
            session_id: "synthetic".into(),
            written_at_ms: *written,
            context_capacity: None,
            windows: vec![UsageWindow {
                observed_at_ms: *written,
                ..window.clone()
            }],
        })
        .collect();
    merge_statusline(&mut reading, &files, at, 0);
    reading.resolve(at)
}

/// A saved answer newer than a status line file keeps the file's report
/// of a window the answer does not report.
#[test]
fn a_saved_answer_newer_than_a_status_line_keeps_the_window_only_the_status_line_reports() {
    let at = now_ms();
    let reset = (at + 30 * 3_600_000) / 1000;
    let row = with_status_lines(
        &format!(r#"{{"seven_day":{{"utilization":40,"resets_at":{reset}}}}}"#),
        at - 10 * 60_000,
        &[(
            at - 20 * 60_000,
            status_line_window(WindowKind::Session, 25.0),
        )],
        at,
    );
    let shown = |kind| row.own(kind).map(|w| w.used_percent);
    assert_eq!(
        (shown(WindowKind::Session), shown(WindowKind::Weekly)),
        (Some(25.0), Some(40.0))
    );
}

/// A five-hour limit the saved answer marks reached, then a status line
/// file at 90 % and a newer one at 100 %: the newest keeps the mark, in
/// whichever order the files are read.
#[test]
fn the_newest_status_line_decides_whatever_order_the_files_are_read_in() {
    let at = now_ms();
    let reset = (at + 3_600_000) / 1000;
    let saved = format!(
        r#"{{"five_hour":{{"utilization":100,"resets_at":{reset},"locked_reason":"synthetic_lock"}}}}"#
    );
    let older = (
        at - 5 * 60_000,
        status_line_window(WindowKind::Session, 90.0),
    );
    let newest = (at - 60_000, status_line_window(WindowKind::Session, 100.0));
    let marked = |files: &[(u64, UsageWindow)]| {
        let row = with_status_lines(&saved, at - 10 * 60_000, files, at);
        let session = row.own(WindowKind::Session).unwrap();
        (
            session.used_percent,
            session.resets_at_ms,
            row.status.limited.clone(),
        )
    };
    let expected = (
        100.0,
        Some(reset * 1000),
        Some("synthetic_lock".to_string()),
    );
    assert_eq!(marked(&[older.clone(), newest.clone()]), expected);
    assert_eq!(marked(&[newest, older]), expected);
}

/// A status line record newer than the account cache replaces the
/// cache's report of the week, also a reached limit the cache marked on
/// it, in either of the ways Claude marks it.
#[test]
fn a_newer_status_line_week_replaces_a_reached_limit_the_cache_marked() {
    let at = now_ms();
    let reset = (at + 30 * 3_600_000) / 1000;
    for utilization in [
        format!(
            r#"{{"seven_day":{{"utilization":100,"resets_at":{reset}}},"locked_reason":"weekly_limit"}}"#
        ),
        format!(
            r#"{{"seven_day":{{"utilization":100,"resets_at":{reset},"locked_reason":"weekly_limit"}}}}"#
        ),
    ] {
        let row = after_a_status_line_week(&utilization, reset * 1000, at);
        let week = row.own(WindowKind::Weekly).unwrap();
        assert_eq!((week.used_percent, week.limited.as_deref()), (3.0, None));
        assert_eq!(row.status.limited, None, "{utilization}");
    }
}
