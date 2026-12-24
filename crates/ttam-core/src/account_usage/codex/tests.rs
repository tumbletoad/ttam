use super::*;
use crate::account_usage::tests::{home, sign_ins};
use crate::account_usage::{AccountUsageCollector, BYTE_BUDGET, RECHECK, UNIDENTIFIED, cache_key};
use crate::homes::Looks;
use crate::model::{AccountUsage, Moment, PerProvider, now_ms};
use crate::sign_in::{Account, SignIn, SignIns};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// The row [`read_codex`] reads, shown now.
fn codex_row(
    home: &Home,
    stamps: &[Stamp],
    since_ms: u64,
    budget: &mut usize,
    diagnostics: &mut Diagnostics,
) -> AccountUsage {
    let at = now_ms();
    read_codex(home, stamps, since_ms, at, budget, diagnostics).resolve(at)
}

#[test]
fn codex_rate_limits_are_historical_and_content_is_ignored() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "codex");
    let date = time::OffsetDateTime::now_utc().date();
    let day = home.path.join(format!(
        "sessions/{:04}/{:02}/{:02}",
        date.year(),
        date.month() as u8,
        date.day()
    ));
    fs::create_dir_all(&day).unwrap();
    fs::write(day.join("synthetic.jsonl"), concat!(
        "{\"type\":\"response_item\",\"payload\":{\"content\":\"PRIVATE CONTENT\"}}\n",
        "{\"timestamp\":\"2020-01-01T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":33.5,\"window_minutes\":300,\"resets_at\":1577836801},\"secondary\":{\"used_percent\":-1,\"window_minutes\":10080}}}}\n",
        "{\"timestamp\":\"invalid\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":99,\"window_minutes\":300}}}}\n",
        "{\"partial\":"
    )).unwrap();
    let (rows, _) = AccountUsageCollector::new().rows(
        &mut sign_ins(temp.path()),
        &PerProvider::claude_codex([].to_vec(), [home].to_vec()),
    );
    assert_eq!(rows[0].own(WindowKind::Session).unwrap().used_percent, 33.5);
    assert_eq!(
        rows[0].own(WindowKind::Session).unwrap().resets_at_ms,
        Some(1577836801000)
    );
    assert!(rows[0].own(WindowKind::Weekly).is_none());
    assert_eq!(rows[0].observed_at_ms, Some(1577836800000));
    assert!(rows[0].note.as_ref().unwrap().contains("historical"));
    assert!(!serde_json::to_string(&rows).unwrap().contains("PRIVATE"));
}

#[test]
fn codex_metadata_comes_from_the_same_newest_valid_limits_record() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "codex");
    let path = temp.path().join("synthetic.jsonl");
    fs::write(&path, concat!(
        "{\"timestamp\":\"2020-01-01T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"plan_type\":\"old\",\"primary\":{\"used_percent\":33,\"window_minutes\":300},\"credits\":{\"has_credits\":true,\"balance\":\"900\"}}}}\n",
        "{\"timestamp\":\"2020-01-02T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"plan_type\":\"pro\",\"primary\":{\"used_percent\":100,\"window_minutes\":300,\"resets_at\":1578009600},\"credits\":{\"has_credits\":false,\"unlimited\":false,\"balance\":\"0\"},\"rate_limit_reached_type\":\"weekly\",\"secret\":\"PRIVATE TOKEN\"}}}\n",
        "{\"timestamp\":\"2020-01-03T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":999,\"window_minutes\":300}}}}\n"
    )).unwrap();
    let row = codex_row(
        &home,
        &[regular_stamp(&path).unwrap()],
        0,
        &mut BYTE_BUDGET.clone(),
        &mut Diagnostics::default(),
    );
    assert_eq!(row.plan.as_deref(), Some("pro"));
    assert_eq!(row.status.limited.as_deref(), Some("weekly"));
    assert_eq!(
        row.status.credits.as_ref().unwrap().balance.as_deref(),
        Some("0")
    );
    assert_eq!(row.observed_at_ms, Some(1577923200000));
    assert!(!row.status.live);
    assert!(!serde_json::to_string(&row).unwrap().contains("PRIVATE"));
}

#[test]
fn two_codex_buckets_of_one_name_keep_the_windows_of_both() {
    let mut codex = CodexHome::new();
    codex.sign_in("synthetic-a");
    let read_s = now_ms() as i64 / 1000 - 60;
    let at = time::OffsetDateTime::from_unix_timestamp(read_s)
        .unwrap()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let record = |limits: &str| {
        format!(
            "{{\"timestamp\":\"{at}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{limits}}}}}\n"
        )
    };
    fs::write(
        &codex.rollout,
        record(r#"{"limit_id":"codex_a","limit_name":"Synthetic","primary":{"used_percent":30,"window_minutes":300}}"#)
            + &record(r#"{"limit_id":"codex_b","limit_name":"Synthetic","secondary":{"used_percent":60,"window_minutes":10080}}"#),
    )
    .unwrap();
    let row = codex.collect();
    assert_eq!(row.observed_at_ms, Some(read_s as u64 * 1000));
    assert_eq!(
        row.shares(now_ms()),
        [
            (Some("Synthetic"), WindowKind::Session, Some(300), 30.0),
            (Some("Synthetic"), WindowKind::Weekly, Some(10_080), 60.0),
        ]
    );
}

#[test]
fn two_windows_of_one_bucket_over_one_period_keep_the_higher_share() {
    // A five-hour and a four-hour window are both session windows.
    let pair = r#""primary":{"used_percent":20,"window_minutes":300},"secondary":{"used_percent":60,"window_minutes":240}"#;
    for (rate_limits, scope) in [
        (format!("{{{pair}}}"), None),
        (
            format!(r#"{{"limit_id":"codex_other","limit_name":"Synthetic",{pair}}}"#),
            Some("Synthetic".to_owned()),
        ),
    ] {
        let windows: Vec<_> = codex_record(&rate_limits)
            .into_iter()
            .map(|w| (w.scope, w.kind, w.used_percent, w.window_minutes))
            .collect();
        assert_eq!(
            windows,
            [(scope, WindowKind::Session, 60.0, Some(240))],
            "{rate_limits}"
        );
    }
}

#[test]
fn a_passive_codex_bucket_without_a_plan_follows_the_accounts_free_plan() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("synthetic.jsonl");
    fs::write(&path, concat!(
        "{\"timestamp\":\"2020-01-01T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex_other\",\"limit_name\":\"Synthetic\",\"primary\":{\"used_percent\":12}}}}\n",
        "{\"timestamp\":\"2020-01-01T00:01:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex\",\"plan_type\":\"free\",\"primary\":{\"used_percent\":3}}}}\n",
    )).unwrap();
    let row = codex_row(
        &home(temp.path(), "codex"),
        &[regular_stamp(&path).unwrap()],
        0,
        &mut BYTE_BUDGET.clone(),
        &mut Diagnostics::default(),
    );
    let kinds: Vec<_> = row
        .windows
        .iter()
        .map(|w| (w.scope.as_deref(), w.kind))
        .collect();
    assert_eq!(
        kinds,
        [
            (None, WindowKind::Monthly),
            (Some("Synthetic"), WindowKind::Monthly)
        ]
    );
}

#[test]
fn codex_other_buckets_are_scoped_windows_and_never_replace_the_account_windows() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "codex");
    let path = temp.path().join("synthetic.jsonl");
    fs::write(&path, concat!(
        "{\"timestamp\":\"2020-01-01T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex\",\"limit_name\":null,\"primary\":{\"used_percent\":20,\"window_minutes\":300}}}}\n",
        "{\"timestamp\":\"2020-01-02T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex_synthetic\",\"limit_name\":\"Synthetic bucket\",\"primary\":{\"used_percent\":10,\"window_minutes\":300},\"secondary\":{\"used_percent\":40,\"window_minutes\":10080,\"resets_at\":1578009600}}}}\n",
        "{\"timestamp\":\"2020-01-03T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex_synthetic\",\"limit_name\":\"synthetic BUCKET\",\"primary\":{\"used_percent\":50,\"window_minutes\":300},\"rate_limit_reached_type\":\"rate_limit_reached\"}}}\n",
        "{\"timestamp\":\"2020-01-01T12:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex_unnamed\",\"secondary\":{\"used_percent\":5,\"window_minutes\":10080}}}}\n",
        "{\"timestamp\":\"2020-01-01T13:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex_pair\",\"limit_name\":\"Pair\",\"primary\":{\"used_percent\":80,\"window_minutes\":300,\"resets_at\":1},\"secondary\":{\"used_percent\":40,\"window_minutes\":10080}}}}\n",
    )).unwrap();
    let row = codex_row(
        &home,
        &[regular_stamp(&path).unwrap()],
        0,
        &mut BYTE_BUDGET.clone(),
        &mut Diagnostics::default(),
    );
    // The account's own bucket keeps its windows and observation time.
    assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 20.0);
    assert_eq!(row.observed_at_ms, Some(1577836800000));
    assert!(row.status.limited.is_none());
    let scoped: Vec<_> = row
        .scoped()
        .iter()
        .map(|w| {
            (
                w.scope.as_deref().unwrap(),
                w.kind,
                w.used_percent,
                w.limited.as_deref(),
                w.observed_at_ms,
            )
        })
        .collect();
    use WindowKind::*;
    assert_eq!(
        scoped,
        [
            // Buckets in the order first read. The newest record of a
            // bucket replaces all its windows, and keeps its own time,
            // not the account's.
            (
                "synthetic BUCKET",
                Session,
                50.0,
                Some("rate_limit_reached"),
                1578009600000
            ),
            ("codex_unnamed", Weekly, 5.0, None, 1577880000000),
            // Both windows stay, also the one that has reset since.
            ("Pair", Session, 80.0, None, 1577883600000),
            ("Pair", Weekly, 40.0, None, 1577883600000),
        ]
    );
    // Two scopes with a weekly window each: both keep their scope in JSON.
    let json = serde_json::to_value(&row).unwrap();
    let weekly: Vec<&serde_json::Value> = json["windows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| w["kind"] == "weekly")
        .map(|w| &w["scope"])
        .collect();
    assert_eq!(
        weekly,
        [
            &serde_json::json!("codex_unnamed"),
            &serde_json::json!("Pair")
        ]
    );
}

/// The account's windows as one rollout record with `rate_limits` says.
fn codex_record(rate_limits: &str) -> Vec<UsageWindow> {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("synthetic.jsonl");
    fs::write(&path, format!(
        "{{\"timestamp\":\"2020-01-01T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{rate_limits}}}}}\n"
    )).unwrap();
    codex_row(
        &home(temp.path(), "codex"),
        &[regular_stamp(&path).unwrap()],
        0,
        &mut BYTE_BUDGET.clone(),
        &mut Diagnostics::default(),
    )
    .windows
}

#[test]
fn codex_free_and_go_have_a_monthly_primary_only_when_it_has_no_duration() {
    use WindowKind::*;
    let kinds = |rate_limits: &str| -> Vec<(WindowKind, Option<u64>)> {
        codex_record(rate_limits)
            .iter()
            .map(|w| (w.kind, w.window_minutes))
            .collect()
    };
    for plan in ["free", "go", "Free"] {
        assert_eq!(
            kinds(&format!(
                r#"{{"plan_type":"{plan}","primary":{{"used_percent":12}},"secondary":{{"used_percent":3}}}}"#
            )),
            [(Monthly, None), (Weekly, None)],
            "{plan}"
        );
        // An explicit duration wins, and the kind follows from it.
        assert_eq!(
            kinds(&format!(
                r#"{{"plan_type":"{plan}","primary":{{"used_percent":12,"window_minutes":300}}}}"#
            )),
            [(Session, Some(300))],
            "{plan}"
        );
    }
    assert_eq!(
        kinds(r#"{"plan_type":"plus","primary":{"used_percent":12}}"#),
        [(Session, None)]
    );
    // A scoped bucket follows its own plan.
    let scoped = codex_record(
        r#"{"limit_id":"codex_other","plan_type":"go","primary":{"used_percent":12}}"#,
    );
    assert_eq!(
        (scoped[0].scope.as_deref(), scoped[0].kind),
        (Some("codex_other"), Monthly)
    );
}

#[test]
fn a_codex_window_without_boundaries_is_kept_and_a_31_day_cycle_is_monthly() {
    let windows = codex_record(
        r#"{"primary":{"used_percent":12},"secondary":{"used_percent":7,"window_minutes":44640,"resets_at":1577923200}}"#,
    );
    let kept: Vec<_> = windows
        .iter()
        .map(|w| (w.kind, w.used_percent, w.window_minutes, w.resets_at_ms))
        .collect();
    assert_eq!(
        kept,
        [
            (WindowKind::Other, 12.0, None, None),
            (WindowKind::Monthly, 7.0, Some(44_640), Some(1577923200000)),
        ]
    );
    let json = serde_json::to_value(&windows[1]).unwrap();
    assert_eq!(json["kind"], "monthly");
    for (days, kind) in [
        (28, WindowKind::Monthly),
        (30, WindowKind::Monthly),
        (31, WindowKind::Monthly),
        (7, WindowKind::Weekly),
        (1, WindowKind::Other),
        (14, WindowKind::Other),
        (90, WindowKind::Other),
    ] {
        assert_eq!(WindowKind::of_minutes(days * 1440), kind, "{days} days");
    }
    assert_eq!(WindowKind::of_minutes(300), WindowKind::Session);
}

/// A Codex home with one rollout of today, read by one collector.
struct CodexHome {
    temp: TempDir,
    home: Home,
    rollout: PathBuf,
    collector: AccountUsageCollector,
    sign_ins: SignIns,
}

impl CodexHome {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "codex");
        let date = time::OffsetDateTime::now_utc().date();
        let day = home.path.join(format!(
            "sessions/{:04}/{:02}/{:02}",
            date.year(),
            date.month() as u8,
            date.day()
        ));
        fs::create_dir_all(&day).unwrap();
        Self {
            sign_ins: sign_ins(temp.path()),
            temp,
            home,
            rollout: day.join("synthetic.jsonl"),
            collector: AccountUsageCollector::new(),
        }
    }

    fn sign_in(&self, id: &str) {
        crate::providers::rewrite(
            &self.home.path.join("auth.json"),
            &format!(
                r#"{{"auth_mode":"chatgpt","OPENAI_API_KEY":null,"tokens":{{"id_token":"PRIVATE TOKEN","access_token":"PRIVATE TOKEN","refresh_token":"PRIVATE TOKEN","account_id":"{id}"}},"last_refresh":"2026-01-01T00:00:00Z"}}"#
            ),
        );
    }

    /// Token count records, each `(observed at, used percent)`.
    fn write(&self, records: &[(u64, f64)]) {
        let mut text = String::new();
        for (at_ms, used) in records {
            let at =
                time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(*at_ms) * 1_000_000)
                    .unwrap()
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap();
            text += &format!(
                "{{\"timestamp\":\"{at}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{{\"primary\":{{\"used_percent\":{used},\"window_minutes\":300}}}}}}}}\n"
            );
        }
        fs::write(&self.rollout, text).unwrap();
    }

    /// The home's row, read again now as the next ten-second check would.
    fn collect(&mut self) -> AccountUsage {
        self.read().resolve(now_ms())
    }

    /// The home's reading, read again now as the next ten-second check
    /// would.
    fn read(&mut self) -> AccountReading {
        let key = cache_key(Provider::Codex, &self.home.path);
        if let Some(cache) = self.collector.cache.get_mut(&key) {
            cache.checked = Instant::now() - RECHECK;
        }
        self.collector
            .collect(
                &mut self.sign_ins,
                &PerProvider::claude_codex([].to_vec(), std::slice::from_ref(&self.home).to_vec()),
                &mut Looks::default(),
                Moment::now(),
            )
            .0
            .remove(0)
    }
}

/// With no query of TTAM's own, as with live usage off, a Codex rollout
/// record is live by the rule every reading follows: under five minutes
/// before the output's clock and not after it, of an account TTAM could
/// identify.
#[test]
fn a_codex_rollout_record_is_live_under_five_minutes_before_the_outputs_clock() {
    let mut codex = CodexHome::new();
    codex.sign_in("synthetic-a");
    let written = now_ms() / 1000 * 1000 - 60_000;
    codex.write(&[(written, 30.0)]);
    let reading = codex.read();
    for (at, live) in [
        (written - 1, false),
        (written, true),
        (written + 299_999, true),
        (written + 300_000, false),
    ] {
        let row = reading.resolve(at);
        assert_eq!(row.status.live, live, "{at}: {row:?}");
        assert_eq!(row.observed_at_ms, Some(written));
        assert_eq!(row.status.error, None);
        let (source, note) = if live {
            (CODEX_ROLLOUT_SOURCE, CODEX_ROLLOUT_NOTE)
        } else {
            (CODEX_CACHED_SOURCE, CACHED_NOTE)
        };
        assert_eq!(row.source, source);
        assert_eq!(row.note.as_deref(), Some(note));
    }
    // Rollouts do not name their account, so one of a sign-in that
    // names none is not live, and says why.
    let mut unnamed = CodexHome::new();
    fs::write(
        unnamed.home.path.join("auth.json"),
        r#"{"OPENAI_API_KEY":"PRIVATE KEY"}"#,
    )
    .unwrap();
    unnamed.write(&[(written, 30.0)]);
    let row = unnamed.read().resolve(written + 1000);
    assert_eq!(row.observed_at_ms, Some(written));
    assert!(!row.status.live, "{row:?}");
    assert_eq!(row.status.error.as_deref(), Some(UNIDENTIFIED));
}

#[test]
fn a_codex_rollout_from_before_an_account_switch_is_not_shown_for_the_new_account() {
    let mut codex = CodexHome::new();
    let now = now_ms();
    codex.write(&[(now - 60_000, 30.0)]);
    codex.sign_in("synthetic-a");
    let first = codex.collect();
    assert_eq!(first.own(WindowKind::Session).unwrap().used_percent, 30.0);
    assert!(first.sign_in.is_some());
    // The same account after a token refresh is no switch.
    codex.sign_in("synthetic-a");
    let refreshed = codex.collect();
    assert_eq!(refreshed.observed_at_ms, first.observed_at_ms);
    assert_eq!(refreshed.sign_in, first.sign_in);
    // A rewrite of the same length within one tick of the file system's
    // clock keeps its stamp.
    std::thread::sleep(Duration::from_millis(20));
    codex.sign_in("synthetic-b");
    let switched = codex.collect();
    assert!(switched.observed_at_ms.is_none() && switched.own(WindowKind::Session).is_none());
    assert!(switched.sign_in.is_some() && switched.sign_in != first.sign_in);
    // A record written after the switch is shown.
    codex.write(&[(now - 60_000, 30.0), (now_ms() + 1, 55.0)]);
    let after = codex.collect();
    assert_eq!(after.own(WindowKind::Session).unwrap().used_percent, 55.0);
    assert_eq!(after.sign_in, switched.sign_in);
    let output = serde_json::to_string(&after).unwrap();
    assert!(!output.contains("PRIVATE") && !output.contains("synthetic-b"));
    // While the sign-in cannot be read, what was shown stays, and a newer
    // record is not taken for any account.
    codex.write(&[
        (now - 60_000, 30.0),
        (now_ms() + 1, 55.0),
        (now_ms() + 2, 66.0),
    ]);
    fs::write(codex.home.path.join("auth.json"), "{\"partial\":").unwrap();
    let unknown = codex.collect();
    assert_eq!(unknown.own(WindowKind::Session).unwrap().used_percent, 55.0);
    codex.sign_in("synthetic-b");
    let readable = codex.collect();
    assert_eq!(
        readable.own(WindowKind::Session).unwrap().used_percent,
        66.0
    );
    assert_eq!(readable.sign_in, switched.sign_in);
    // A sign-in file that is gone is a switch too.
    std::thread::sleep(Duration::from_millis(10));
    fs::remove_file(codex.home.path.join("auth.json")).unwrap();
    let absent = codex.collect();
    assert!(absent.observed_at_ms.is_none());
    assert!(matches!(
        codex.sign_ins.check(Provider::Codex, &codex.home),
        SignIn::Known {
            account: Account::Absent,
            ..
        }
    ));
}

#[test]
fn a_rollout_written_before_a_switch_is_found_is_not_the_new_accounts() {
    let mut codex = CodexHome::new();
    codex.sign_in("synthetic-a");
    let old = now_ms() - 60_000;
    codex.write(&[(old, 30.0)]);
    assert_eq!(
        codex
            .collect()
            .own(WindowKind::Session)
            .unwrap()
            .used_percent,
        30.0
    );
    // B signs in and a session writes a record, all before the next
    // check finds the switch: the record names no account, so it may
    // still be A's.
    codex.sign_in("synthetic-b");
    let between = now_ms();
    codex.write(&[(old, 30.0), (between, 55.0)]);
    std::thread::sleep(Duration::from_millis(5));
    assert!(codex.collect().own(WindowKind::Session).is_none());
    // A record written once the switch was found is B's.
    codex.write(&[(old, 30.0), (between, 55.0), (now_ms(), 77.0)]);
    assert_eq!(
        codex
            .collect()
            .own(WindowKind::Session)
            .unwrap()
            .used_percent,
        77.0
    );
}

#[test]
fn a_rollout_written_while_another_account_was_signed_in_is_not_shown_after_a_switch_back() {
    let mut codex = CodexHome::new();
    codex.sign_in("synthetic-a");
    let old = now_ms() - 60_000;
    codex.write(&[(old, 30.0)]);
    // No query answers: the live service only checks the sign-in.
    let mut live = crate::live_usage::LiveUsageService::new(
        None,
        PerProvider::claude_codex(Vec::new(), vec![codex.home.clone()]),
        &crate::settings::queries_with(PerProvider::claude_codex(
            None,
            Some(codex.temp.path().join("missing-codex")),
        )),
    );
    let first = codex.read();
    let mut poll = |codex: &mut CodexHome, passive: &AccountReading| {
        live.poll(
            &mut codex.sign_ins,
            &mut Looks::default(),
            std::time::Instant::now(),
            crate::live_usage::Starts::Due,
            crate::live_usage::Admission::Queued,
            std::slice::from_ref(passive),
            &crate::live_usage::Working::new(),
        )
        .remove(0)
        .resolve(now_ms())
    };
    assert_eq!(
        poll(&mut codex, &first)
            .own(WindowKind::Session)
            .unwrap()
            .used_percent,
        30.0
    );
    // Between two passive checks, B signs in and writes a record, then A
    // signs in again. Only the live service sees B.
    std::thread::sleep(Duration::from_millis(20));
    codex.sign_in("synthetic-b");
    std::thread::sleep(Duration::from_millis(20));
    poll(&mut codex, &first);
    codex.write(&[(old, 30.0), (now_ms(), 71.0)]);
    std::thread::sleep(Duration::from_millis(20));
    codex.sign_in("synthetic-a");
    std::thread::sleep(Duration::from_millis(20));
    poll(&mut codex, &first);
    let second = codex.read();
    assert_eq!(
        second
            .resolve(now_ms())
            .own(WindowKind::Session)
            .map(|w| w.used_percent),
        None
    );
    assert_eq!(
        poll(&mut codex, &second)
            .own(WindowKind::Session)
            .map(|w| w.used_percent),
        None
    );
}

/// A Codex rollout record of now minus a minute: `rate_limits` as written.
fn codex_line(rate_limits: &str) -> String {
    codex_line_at(now_ms() / 1000 * 1000 - 60_000, rate_limits)
}

/// A Codex rollout record of `at_ms`: `rate_limits` as written.
fn codex_line_at(at_ms: u64, rate_limits: &str) -> String {
    let at = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(at_ms) * 1_000_000)
        .unwrap()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    format!(
        "{{\"timestamp\":\"{at}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{rate_limits}}}}}\n"
    )
}

/// The row the Codex reader shows now for a rollout of `lines`.
fn codex_rollout(lines: &[String]) -> AccountUsage {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("synthetic.jsonl");
    fs::write(&path, lines.concat()).unwrap();
    codex_row(
        &home(temp.path(), "codex"),
        &[regular_stamp(&path).unwrap()],
        0,
        &mut BYTE_BUDGET.clone(),
        &mut Diagnostics::default(),
    )
}

#[test]
fn a_report_from_before_a_newer_reports_window_began_gives_way_to_it() {
    let now = now_ms();
    let hour = 3_600_000;
    // 98% nine hours ago, with neither a reset nor a length, so of the
    // five-hour window by its plan, and 12% now in a five-hour window that
    // ends in two hours: it began three hours ago.
    let row = codex_rollout(&[
        codex_line_at(
            now - 9 * hour,
            r#"{"limit_id":"codex_a","limit_name":"Synthetic","plan_type":"plus","primary":{"used_percent":98}}"#,
        ),
        codex_line_at(
            now - 60_000,
            &format!(
                r#"{{"limit_id":"codex_b","limit_name":"Synthetic","primary":{{"used_percent":12,"window_minutes":300,"resets_at":{}}}}}"#,
                (now + 2 * hour) / 1000
            ),
        ),
    ]);
    assert_eq!(
        row.shares(now),
        [(Some("Synthetic"), WindowKind::Session, Some(300), 12.0)]
    );
    assert_eq!(
        row.scoped()[0].resets_at_ms,
        Some((now + 2 * hour) / 1000 * 1000)
    );
}

#[test]
fn of_records_of_one_bucket_at_one_time_the_later_one_shows() {
    let now = now_ms();
    let at = now / 1000 * 1000 - 60_000;
    let bucket = |prefix: &str, used: u32, reset: u64| {
        codex_line_at(
            at,
            &format!(
                r#"{{{prefix}"primary":{{"used_percent":{used},"window_minutes":300,"resets_at":{}}}}}"#,
                reset / 1000
            ),
        )
    };
    for prefix in ["", r#""limit_id":"codex_a","limit_name":"Synthetic","#] {
        let running = bucket(prefix, 15, now + 3_600_000);
        let ended = bucket(prefix, 80, now - 2000);
        for (lines, used) in [
            ([running.clone(), ended.clone()], 80.0),
            ([ended.clone(), running.clone()], 15.0),
        ] {
            let row = codex_rollout(&lines);
            assert_eq!(row.windows.len(), 1, "{lines:?}");
            assert_eq!(row.windows[0].used_percent, used, "{lines:?}");
        }
    }
}

#[test]
fn a_passive_window_that_resets_during_a_failed_refresh_gives_way_to_the_one_still_running() {
    let mut codex = CodexHome::new();
    codex.sign_in("synthetic-a");
    let now = now_ms();
    // Two buckets of one name report one limit: 90% resets in two
    // seconds, 22% in five hours.
    let soon = now / 1000 + 2;
    let later = now / 1000 + 5 * 3600;
    fs::write(
        &codex.rollout,
        codex_line(&format!(r#"{{"limit_id":"codex_a","limit_name":"Synthetic","primary":{{"used_percent":90,"window_minutes":300,"resets_at":{soon}}}}}"#))
            + &codex_line(&format!(r#"{{"limit_id":"codex_b","limit_name":"Synthetic","primary":{{"used_percent":22,"window_minutes":300,"resets_at":{later}}}}}"#)),
    )
    .unwrap();
    let passive = [codex.read()];
    let mut live = crate::live_usage::LiveUsageService::new(
        None,
        PerProvider::claude_codex(Vec::new(), vec![codex.home.clone()]),
        &crate::settings::queries_with(PerProvider::claude_codex(
            None,
            Some(codex.temp.path().join("missing-codex")),
        )),
    );
    // The refresh fails four seconds on, after the 90% window reset.
    let at = now + 4000;
    let rows: Vec<AccountUsage> = live
        .poll(
            &mut codex.sign_ins,
            &mut Looks::default(),
            std::time::Instant::now(),
            crate::live_usage::Starts::All,
            crate::live_usage::Admission::Queued,
            &passive,
            &crate::live_usage::Working::new(),
        )
        .iter()
        .map(|r| r.resolve(at))
        .collect();
    // The failure says nothing of a record four seconds old.
    assert!(rows[0].status.live && rows[0].status.error.is_none());
    assert_eq!(
        rows[0].shares(at),
        [(Some("Synthetic"), WindowKind::Session, Some(300), 22.0)]
    );
    let running = rows[0]
        .scoped()
        .into_iter()
        .find(|w| w.current(at))
        .unwrap();
    assert_eq!(running.resets_at_ms, Some(later * 1000));
}
