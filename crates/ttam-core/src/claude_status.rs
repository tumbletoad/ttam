//! Passive, allowlisted Claude statusline observations from an optional,
//! user-installed status line export (docs/account-usage.md). The
//! cache is unscoped, so it is attributable only to the user's default Claude
//! home.
use crate::model::{Diagnostic, Home, UsageWindow, WindowKind};
use serde::Deserialize;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const FILE_BYTES: usize = 64 * 1024;
const READ_BYTES: usize = 512 * 1024;
pub(crate) const FILES: usize = 64;
const ENTRIES: usize = 256;
const MAX_AGE_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone)]
pub struct StatuslineReading {
    pub session_id: String,
    pub written_at_ms: u64,
    pub context_capacity: Option<u64>,
    /// Account-wide windows, read when the reading was written.
    pub windows: Vec<UsageWindow>,
}

/// `$XDG_CACHE_HOME`, where the export writes when it is set.
pub fn cache_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// The export's directory: in `cache_home`, else in `~/.cache`.
pub fn directory(cache_home: Option<&Path>, user_home: &Path) -> PathBuf {
    cache_home
        .map_or_else(|| user_home.join(".cache"), Path::to_path_buf)
        .join("ttam/claude-statusline")
}

pub fn read_cache(
    user_home: &Path,
    claude_home: &Home,
    at_ms: u64,
) -> (Vec<StatuslineReading>, Vec<Diagnostic>) {
    let directory = directory(cache_home().as_deref(), user_home);
    read_directory(user_home, claude_home, &directory, at_ms)
}

pub(crate) fn read_directory(
    user_home: &Path,
    claude_home: &Home,
    directory: &Path,
    at_ms: u64,
) -> (Vec<StatuslineReading>, Vec<Diagnostic>) {
    use crate::watch::{Subject, reading};
    let default_home = crate::homes::default_home(crate::model::Provider::Claude, user_home);
    // Cache records carry no profile identity. Never use the global
    // cache for another home, even if a session ID happens to match.
    let default = same_path(&claude_home.path, &default_home)
        || reading(Subject::UserFolder, || fs::canonicalize(&default_home))
            .is_ok_and(|path| path == claude_home.path);
    let linked = || {
        reading(Subject::Folder(&claude_home.path), || {
            fs::symlink_metadata(&claude_home.path)
        })
        .is_ok_and(|m| m.file_type().is_symlink())
    };
    if !default || linked() {
        return (Vec::new(), Vec::new());
    }
    reading(Subject::StatusExport, || read_export(directory, at_ms))
}

/// The readings of the status line export folder `directory` at `at_ms`.
fn read_export(directory: &Path, at_ms: u64) -> (Vec<StatuslineReading>, Vec<Diagnostic>) {
    let mut diagnostics = Vec::new();
    match fs::symlink_metadata(directory) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            diagnostics.push(Diagnostic::info("claude-statusline", "Claude statusline cache directory is absent; live limits and session context capacity may be unavailable."));
            return (Vec::new(), diagnostics);
        }
        _ => {
            diagnostics.push(Diagnostic::warning(
                "claude-statusline",
                "Claude statusline cache directory is unreadable or is not an ordinary directory.",
            ));
            return (Vec::new(), diagnostics);
        }
    }
    let Ok(entries) = fs::read_dir(directory) else {
        diagnostics.push(Diagnostic::warning(
            "claude-statusline",
            "Claude statusline cache directory is unreadable.",
        ));
        return (Vec::new(), diagnostics);
    };
    let mut paths = Vec::new();
    for (index, entry) in entries.enumerate() {
        // One mark spans the whole folder: each read that answered moves it.
        crate::watch::progress();
        if index >= ENTRIES {
            warn(
                &mut diagnostics,
                "Claude statusline directory entry budget exhausted; coverage is partial.",
            );
            break;
        }
        let Ok(entry) = entry else {
            warn(
                &mut diagnostics,
                "Claude statusline directory entry is unreadable.",
            );
            continue;
        };
        if entry.path().extension().is_some_and(|s| s == "json") {
            paths.push(entry.path());
        }
    }
    paths.sort();
    let mut remaining = READ_BYTES;
    let mut readings = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        crate::watch::progress();
        #[cfg(test)]
        tests::before_read();
        if index >= FILES || remaining == 0 {
            warn(
                &mut diagnostics,
                "Claude statusline file/read budget exhausted; coverage is partial.",
            );
            break;
        }
        let Ok(mut file) = open_regular(path) else {
            warn(
                &mut diagnostics,
                "Claude statusline source is unreadable or not a regular file.",
            );
            continue;
        };
        let Ok(meta) = file.metadata() else { continue };
        if meta.len() > FILE_BYTES as u64 || meta.len() > remaining as u64 {
            warn(
                &mut diagnostics,
                "Claude statusline source exceeds the 64 KiB file or collection read budget.",
            );
            continue;
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        let limit = (FILE_BYTES + 1).min(remaining);
        let result = file.by_ref().take(limit as u64).read_to_end(&mut bytes);
        remaining = remaining.saturating_sub(bytes.len());
        if result.is_err() || bytes.len() > FILE_BYTES || bytes.len() as u64 != meta.len() {
            warn(
                &mut diagnostics,
                "Claude statusline source changed during read or is unreadable.",
            );
            continue;
        }
        let Ok(cache) = serde_json::from_slice::<Cache>(&bytes) else {
            warn(
                &mut diagnostics,
                "Claude statusline cache has invalid JSON or an unknown schema.",
            );
            continue;
        };
        let Some(written_at_ms) = cache.written_at.and_then(|v| v.timestamp(false)) else {
            continue;
        };
        if !valid_session(&cache.session_id)
            || at_ms.saturating_sub(written_at_ms) > MAX_AGE_MS
            || written_at_ms > at_ms.saturating_add(5 * 60 * 1000)
        {
            continue;
        }
        let limits = cache.rate_limits.unwrap_or_default();
        let windows = [
            (limits.five_hour, WindowKind::Session, 300),
            (limits.seven_day, WindowKind::Weekly, 10_080),
        ]
        .into_iter()
        .filter_map(|(window, kind, minutes)| window?.window(kind, minutes, written_at_ms))
        .collect();
        readings.push(StatuslineReading {
            session_id: cache.session_id,
            written_at_ms,
            context_capacity: cache.context_window_size.filter(|n| *n > 0),
            windows,
        });
    }
    (readings, diagnostics)
}

fn warn(diagnostics: &mut Vec<Diagnostic>, message: &str) {
    if diagnostics.len() < 16 && !diagnostics.iter().any(|d| d.message == message) {
        diagnostics.push(Diagnostic::warning("claude-statusline", message));
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    let a = fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let b = fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn valid_session(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn open_regular(path: &Path) -> std::io::Result<File> {
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file");
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(invalid());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(invalid());
    }
    Ok(file)
}

#[derive(Deserialize)]
struct Cache {
    session_id: String,
    written_at: Option<Timestamp>,
    context_window_size: Option<u64>,
    rate_limits: Option<Limits>,
}
#[derive(Default, Deserialize)]
struct Limits {
    five_hour: Option<Window>,
    seven_day: Option<Window>,
}
#[derive(Deserialize)]
struct Window {
    used_percentage: Option<f64>,
    resets_at: Option<Timestamp>,
}
impl Window {
    fn window(self, kind: WindowKind, minutes: u64, written_at_ms: u64) -> Option<UsageWindow> {
        let used_percent = self.used_percentage.filter(|n| n.is_finite() && *n >= 0.)?;
        Some(UsageWindow {
            scope: None,
            kind,
            label: None,
            used_percent,
            window_minutes: Some(minutes),
            resets_at_ms: self.resets_at.and_then(|t| t.timestamp(true)),
            limited: None,
            observed_at_ms: written_at_ms,
            earlier: None,
        })
    }
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Timestamp {
    Number(u64),
    Text(String),
}
impl Timestamp {
    fn timestamp(self, allow_seconds: bool) -> Option<u64> {
        let number = match self {
            Self::Number(n) => Some(n),
            Self::Text(s) => {
                if let Ok(n) = s.parse() {
                    Some(n)
                } else {
                    return OffsetDateTime::parse(&s, &Rfc3339)
                        .ok()
                        .and_then(|t| u64::try_from(t.unix_timestamp_nanos() / 1_000_000).ok());
                }
            }
        }?;
        if allow_seconds && number < 100_000_000_000 {
            number.checked_mul(1000)
        } else {
            Some(number)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;
    const SESSION: &str = "11111111-2222-4333-8444-555555555555";
    const NOW: u64 = 1_800_000_000_000;

    thread_local! {
        static BEFORE_READ: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
    }

    pub(super) fn before_read() {
        BEFORE_READ.with_borrow(|hook| {
            if let Some(hook) = hook {
                hook();
            }
        });
    }

    /// The export folder is one read for the watch: a full folder whose
    /// files each answer well inside the limit, though all of them take
    /// longer than a one-shot command waits, never stands still.
    #[test]
    fn a_full_export_folder_that_answers_file_by_file_never_stands_still() {
        use crate::watch::{GIVE_UP, STILL, Watch};
        use std::cell::Cell;
        use std::rc::Rc;
        use std::time::Duration;
        let (temp, home, dir) = fixture();
        for n in 0..FILES {
            fs::write(dir.join(format!("{n:02}.json")), "{}").unwrap();
        }
        let watch = Watch::new();
        let _watched = watch.install();
        let (took, stood) = (
            Rc::new(Cell::new(Duration::ZERO)),
            Rc::new(Cell::new(false)),
        );
        // Each file takes a second.
        let each = Duration::from_secs(1);
        BEFORE_READ.set(Some(Box::new({
            let (watch, took, stood) = (
                std::sync::Arc::clone(&watch),
                Rc::clone(&took),
                Rc::clone(&stood),
            );
            move || {
                watch.expire(each);
                took.set(took.get() + each);
                stood.set(stood.get() || watch.still(STILL).is_some());
            }
        })));
        read_directory(temp.path(), &home, &dir, NOW);
        BEFORE_READ.set(None);
        assert!(took.get() > GIVE_UP, "{:?}", took.get());
        assert!(!stood.get(), "a pass whose reads answer stood still");
    }

    fn fixture() -> (tempfile::TempDir, Home, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let home = Home {
            label: "synthetic".into(),
            path: temp.path().join(".claude"),
            origin: crate::model::Origin::Named,
        };
        fs::create_dir_all(&home.path).unwrap();
        let directory = temp.path().join("cache");
        fs::create_dir_all(&directory).unwrap();
        (temp, home, directory)
    }

    #[test]
    fn valid_capacity_windows_and_allowlist_expire_after_one_day() {
        let (temp, home, dir) = fixture();
        fs::write(dir.join("fresh.json"), json!({
            "session_id":SESSION, "written_at":NOW, "context_window_size":200_000,
            "rate_limits":{"five_hour":{"used_percentage":23.5,"resets_at":"2027-01-16T08:00:00Z","secret":"private"},"seven_day":{"used_percentage":60,"resets_at":1_800_000_100}},
            "message":{"text":"private"}, "credentials":"private"
        }).to_string()).unwrap();
        let (readings, diagnostics) = read_directory(temp.path(), &home, &dir, NOW);
        assert!(diagnostics.is_empty());
        assert_eq!(readings.len(), 1);
        assert_eq!(readings[0].context_capacity, Some(200_000));
        let windows = &readings[0].windows;
        assert_eq!(
            (windows[0].kind, windows[0].used_percent),
            (WindowKind::Session, 23.5)
        );
        assert_eq!(
            (windows[1].kind, windows[1].resets_at_ms),
            (WindowKind::Weekly, Some(1_800_000_100_000))
        );
        assert!(windows.iter().all(|w| w.observed_at_ms == NOW));
        assert!(!format!("{:?}", readings[0]).contains("private"));
        assert!(
            read_directory(temp.path(), &home, &dir, NOW + MAX_AGE_MS + 1)
                .0
                .is_empty()
        );
    }

    #[test]
    fn custom_profiles_invalid_ids_and_oversized_files_are_ignored() {
        let (temp, mut home, dir) = fixture();
        fs::write(
            dir.join("invalid.json"),
            json!({"session_id":"../bad","written_at":NOW,"context_window_size":200000})
                .to_string(),
        )
        .unwrap();
        fs::write(dir.join("huge.json"), " ".repeat(FILE_BYTES + 1)).unwrap();
        let (readings, diagnostics) = read_directory(temp.path(), &home, &dir, NOW);
        assert!(readings.is_empty());
        assert!(diagnostics.iter().any(|d| d.message.contains("64 KiB")));
        fs::write(
            dir.join("valid.json"),
            json!({"session_id":SESSION,"written_at":NOW,"context_window_size":200000}).to_string(),
        )
        .unwrap();
        home.path = temp.path().join("other-profile");
        // Another home gets nothing, and needs no note: it is the rule.
        let (readings, diagnostics) = read_directory(temp.path(), &home, &dir, NOW);
        assert!(readings.is_empty());
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    #[test]
    fn missing_directory_explains_unavailable_coverage() {
        let (temp, home, dir) = fixture();
        let (readings, diagnostics) = read_directory(temp.path(), &home, &dir.join("absent"), NOW);
        assert!(readings.is_empty());
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("directory is absent"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn fifo_and_symlink_cache_files_are_rejected_without_opening() {
        use std::os::unix::ffi::OsStrExt;
        let (temp, home, dir) = fixture();
        let fifo = dir.join("fifo.json");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid temporary path; user-only FIFO mode.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let regular = temp.path().join("regular");
        fs::write(&regular, "{}").unwrap();
        std::os::unix::fs::symlink(regular, dir.join("link.json")).unwrap();
        let (readings, diagnostics) = read_directory(temp.path(), &home, &dir, NOW);
        assert!(readings.is_empty());
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("not a regular file"))
        );
    }
}
