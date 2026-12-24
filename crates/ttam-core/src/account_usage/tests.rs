use super::*;
#[cfg(windows)]
use crate::files::same_path;
use crate::model::{WindowKind, now_ms};
use tempfile::TempDir;

impl AccountUsageCollector {
    /// [`Self::collect`], each reading shown now.
    pub(super) fn rows(
        &mut self,
        sign_ins: &mut SignIns,
        homes: &PerProvider<Vec<Home>>,
    ) -> (Vec<AccountUsage>, Vec<Diagnostic>) {
        let (readings, diagnostics) =
            self.collect(sign_ins, homes, &mut Looks::default(), Moment::now());
        let at = now_ms();
        (
            readings.iter().map(|r| r.resolve(at)).collect(),
            diagnostics,
        )
    }
}

pub(super) fn home(root: &Path, name: &str) -> Home {
    Home {
        label: name.into(),
        path: root.join(name),
        origin: crate::model::Origin::Named,
    }
}
/// The sign-ins of a user whose home is `user`.
pub(super) fn sign_ins(user: &Path) -> SignIns {
    SignIns::new(Some(user.into()), None)
}
/// The default Claude home of the user `root`, and the account file
/// beside it.
pub(super) fn claude_fixture(root: &Path, cache_id: &str, utilization: f64) {
    fs::create_dir_all(root.join(".claude")).unwrap();
    fs::write(root.join(".claude.json"), format!(r#"{{"oauthAccount":{{"organizationType":"claude_max","organizationRateLimitTier":"default_claude_max_20x","accountUuid":"synthetic-current","emailAddress":"PRIVATE EMAIL"}},"cachedUsageUtilization":{{"accountUuid":"{cache_id}","fetchedAtMs":1000000,"utilization":{{"five_hour":{{"utilization":{utilization},"resets_at":"invalid"}},"seven_day":{{"utilization":42,"resets_at":"2026-11-12T00:00:00Z"}}}}}},"secret":"PRIVATE TOKEN","unknown":{{"messages":["PRIVATE CONTENT"]}}}}"#)).unwrap();
}

#[test]
fn cache_does_not_reread_within_ten_seconds() {
    let temp = TempDir::new().unwrap();
    claude_fixture(temp.path(), "synthetic-current", 12.0);
    let homes = [home(temp.path(), ".claude")];
    let mut collector = AccountUsageCollector::new();
    let mut signs = sign_ins(temp.path());
    let (first, _) = collector.rows(
        &mut signs,
        &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
    );
    claude_fixture(temp.path(), "different-account-longer", 99.0);
    let (cached, _) = collector.rows(
        &mut signs,
        &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
    );
    assert_eq!(
        first[0].own(WindowKind::Session).unwrap().used_percent,
        cached[0].own(WindowKind::Session).unwrap().used_percent
    );
    for cache in collector.cache.values_mut() {
        cache.checked = Instant::now() - RECHECK;
    }
    let (updated, _) = collector.rows(
        &mut signs,
        &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
    );
    assert!(updated[0].own(WindowKind::Session).is_none());
}

/// The entry of a home whose directory is missing says so, in passive
/// and live mode alike: no mode reads or queries it.
#[test]
fn a_missing_home_says_its_directory_is_missing() {
    let temp = TempDir::new().unwrap();
    let (claude, codex) = (home(temp.path(), ".claude-gone"), home(temp.path(), "gone"));
    let (rows, _) = AccountUsageCollector::new().rows(
        &mut sign_ins(temp.path()),
        &PerProvider::claude_codex([claude].to_vec(), [codex].to_vec()),
    );
    for row in &rows {
        assert!(row.observed_at_ms.is_none() && row.windows.is_empty());
        assert_eq!(row.note.as_deref(), Some(MISSING_HOME), "{}", row.profile);
    }
}

/// While a pass cannot look at a home, the reading it last showed keeps
/// its windows and its own time, is not live and says why: a status
/// line reading of Claude and a cached rollout reading of Codex alike.
#[test]
fn the_kept_reading_of_a_home_that_could_not_be_looked_at_is_not_live() {
    let temp = TempDir::new().unwrap();
    let user = temp.path().join("share");
    let (claude, codex) = (home(&user, ".claude"), home(&user, "codex"));
    claude_fixture(&user, "synthetic-current", 12.5);
    let cache = temp.path().join("cache");
    let statusline = crate::claude_status::directory(Some(&cache), &user);
    fs::create_dir_all(&statusline).unwrap();
    fs::write(
        statusline.join("synthetic.json"),
        format!(r#"{{"session_id":"11111111-2222-4333-8444-555555555555","written_at":{},"rate_limits":{{"five_hour":{{"used_percentage":81}},"seven_day":{{"used_percentage":60}}}}}}"#, now_ms()),
    )
    .unwrap();
    let date = time::OffsetDateTime::now_utc().date();
    let day = codex.path.join(format!(
        "sessions/{:04}/{:02}/{:02}",
        date.year(),
        date.month() as u8,
        date.day()
    ));
    fs::create_dir_all(&day).unwrap();
    fs::write(day.join("synthetic.jsonl"), "{\"timestamp\":\"2020-01-01T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":33.5,\"window_minutes\":300}}}}
").unwrap();
    let homes = PerProvider::claude_codex(vec![claude], vec![codex]);
    let mut collector = AccountUsageCollector::with_cache_home(Some(cache));
    let mut signs = sign_ins(&user);
    let (first, _) = collector.rows(&mut signs, &homes);
    assert!(first[0].status.live, "{:?}", first[0]);
    assert_eq!(
        first[0].own(WindowKind::Session).unwrap().used_percent,
        81.0
    );
    assert_eq!(
        first[1].own(WindowKind::Session).unwrap().used_percent,
        33.5
    );
    fs::rename(&user, temp.path().join("away")).unwrap();
    let (held, _) = collector.rows(&mut signs, &homes);
    for (row, before) in held.iter().zip(&first) {
        assert!(!row.status.live, "{row:?}");
        assert_eq!(row.status.error.as_deref(), Some(UNKNOWN_HOME));
        assert_eq!(row.windows, before.windows);
        assert_eq!(row.observed_at_ms, before.observed_at_ms);
    }
}

#[test]
fn invalid_values_and_empty_cache_stay_unknown() {
    assert!(percentage(f64::NAN).is_none());
    assert!(percentage(f64::INFINITY).is_none());
    assert!(percentage(-1.0).is_none());
    assert!(!valid_observation(u64::MAX, now_ms()));
    assert!(!valid_observation(0, now_ms()));
    let temp = TempDir::new().unwrap();
    let codex = home(temp.path(), "codex");
    fs::create_dir(&codex.path).unwrap();
    let (rows, _) = AccountUsageCollector::new().rows(
        &mut sign_ins(temp.path()),
        &PerProvider::claude_codex([].to_vec(), [codex].to_vec()),
    );
    assert_eq!(rows[0].note.as_deref(), Some(NO_READING));
    #[cfg(windows)]
    assert!(same_path(
        Path::new(r"\\?\C:\Synthetic\.claude"),
        Path::new(r"C:\Synthetic\.claude")
    ));
}

/// 2030-01-01T00:00:00Z.
const RESETS_S: u64 = 1_893_456_000;

/// Each reset time `resets_at` may be, and the time it reads as.
pub(crate) fn reset_times() -> Vec<(String, Option<u64>)> {
    let ms = Some(RESETS_S * 1000);
    vec![
        (r#""2030-01-01T00:00:00Z""#.into(), ms),
        (r#""2030-01-01T01:00:00+01:00""#.into(), ms),
        (RESETS_S.to_string(), ms),
        (format!("{RESETS_S}.0"), ms),
        (format!("{RESETS_S}.002"), Some(RESETS_S * 1000 + 2)),
        (
            r#""2030-01-01T00:00:00.002Z""#.into(),
            Some(RESETS_S * 1000 + 2),
        ),
        ("null".into(), None),
        ("true".into(), None),
        (r#""soon""#.into(), None),
        (format!(r#""{RESETS_S}""#), None),
        (r#"{"at":1}"#.into(), None),
        ("[1893456000]".into(), None),
        ("-1".into(), None),
        ("0".into(), None),
        ("1e300".into(), None),
        // Within the safe range as seconds, beyond it as milliseconds.
        ((crate::wire::MAX_SAFE_INTEGER / 1000 + 1).to_string(), None),
    ]
}

#[cfg(unix)]
#[test]
fn fifo_and_symlink_cache_paths_are_skipped_without_opening() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let temp = TempDir::new().unwrap();
    let fifo = temp.path().join(".claude.json");
    let path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: path is a valid NUL-terminated synthetic fixture path.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let homes = [home(temp.path(), ".claude")];
    let (rows, _) = AccountUsageCollector::new().rows(
        &mut sign_ins(temp.path()),
        &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
    );
    assert!(rows[0].own(WindowKind::Session).is_none());
    fs::remove_file(&fifo).unwrap();
    fs::write(temp.path().join("synthetic-target"), b"{}").unwrap();
    std::os::unix::fs::symlink(temp.path().join("synthetic-target"), fifo).unwrap();
    let (rows, _) = AccountUsageCollector::new().rows(
        &mut sign_ins(temp.path()),
        &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
    );
    assert!(rows[0].own(WindowKind::Session).is_none());
}
