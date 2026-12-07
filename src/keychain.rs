//! Sign-ins that Claude Code, Antigravity and the Cursor CLI keep in the
//! macOS login keychain, read only when `[usage] keychain` is on. Each app
//! writes and reads its item through Apple's own `security` tool, so every
//! such item lets that tool read it (docs/design.md), and TTAM reads it the
//! same way: the tool by its absolute path, as a short-lived child of the
//! usage worker, never of the pass that checks the homes.
//!
//! The tool has no mode that fails instead of asking. A locked keychain, or
//! an item whose access list wants confirmation, brings a dialog to the
//! screen, and ending the tool at its time limit does not take the dialog
//! back. So an item whose read did not end in the item or a certain absence
//! is not read again in that run of TTAM.

use crate::http::Cancel;
use crate::secret::Secret;
use crate::sign_in::Account;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TOOL: &str = "/usr/bin/security";
/// As long as `agy models` gets to renew a sign-in. The tool answers in a
/// few milliseconds unless it waits on a dialog.
const TIME_LIMIT: Duration = Duration::from_secs(20);
/// The tool's exit code for `errSecItemNotFound`, the low byte of -25300.
/// It also says that for a keychain file that is not there.
const NOT_FOUND: i32 = 44;

/// The login keychain of the user, as the usage worker reads it. A clone
/// shares what the run has learnt.
#[derive(Clone)]
pub struct Keychain(Arc<Inner>);

struct Inner {
    tool: PathBuf,
    /// Named in every call: the tool would otherwise take the first match in
    /// the search list.
    file: PathBuf,
    time_limit: Duration,
    /// Items not read again in this run.
    withheld: Mutex<HashSet<Item>>,
    /// What the latest read of each item found of its account, for the
    /// sign-in checks, which run no tool. `None`: it could not be used.
    found: Mutex<HashMap<Item, Option<Account>>>,
}

impl PartialEq for Keychain {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Keychain {}

impl std::fmt::Debug for Keychain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Keychain")
    }
}

/// A generic password, by its service and account.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Item {
    service: String,
    account: String,
}

impl Item {
    /// Antigravity's default home, as `go-keyring` names it.
    pub(crate) fn antigravity() -> Self {
        Self::of("gemini", "antigravity")
    }

    /// The Cursor CLI's access token.
    pub(crate) fn cursor() -> Self {
        Self::of("cursor-access-token", "cursor-user")
    }

    /// The Claude Code home that `config_dir` selects, `None` for the home
    /// used without one, as Claude Code 2.1.337 names its item: the first 8
    /// hex digits of the SHA-256 of the variable's text, and the user name
    /// as the account. `None` where TTAM cannot name it as Claude Code
    /// does: a folder that is not ASCII, which Claude Code normalises first,
    /// or no user name.
    pub(crate) fn claude(config_dir: Option<&Path>, user: Option<&str>) -> Option<Self> {
        let service = match config_dir {
            None => "Claude Code-credentials".to_owned(),
            Some(dir) => {
                let dir = dir.to_str().filter(|dir| dir.is_ascii())?;
                let digest = ring::digest::digest(&ring::digest::SHA256, dir.as_bytes());
                let hex: String = digest.as_ref()[..4]
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                format!("Claude Code-credentials-{hex}")
            }
        };
        let user = user.filter(|user| !user.is_empty())?;
        let plain = user
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte));
        Some(Self::of(
            &service,
            if plain { user } else { "claude-code-user" },
        ))
    }

    fn of(service: &str, account: &str) -> Self {
        Self {
            service: service.into(),
            account: account.into(),
        }
    }
}

/// What a read of an item found.
pub(crate) enum Read {
    Found(Secret),
    /// The keychain holds no such item.
    Missing,
    /// It did not come back, or it is not read again in this run: whether
    /// one is saved is not known.
    Withheld,
}

impl Keychain {
    /// The login keychain of the user whose home directory is `user_home`,
    /// when reading it is `on`, on macOS.
    pub fn login(on: bool, user_home: Option<&Path>) -> Option<Self> {
        let file = user_home?
            .join("Library")
            .join("Keychains")
            .join("login.keychain-db");
        (on && cfg!(target_os = "macos")).then(|| Self::with(Path::new(TOOL), file, TIME_LIMIT))
    }

    /// The keychain `file`, read by `tool`.
    pub(crate) fn with(tool: &Path, file: PathBuf, time_limit: Duration) -> Self {
        Self(Arc::new(Inner {
            tool: tool.to_path_buf(),
            file,
            time_limit,
            withheld: Mutex::default(),
            found: Mutex::default(),
        }))
    }

    /// The secret of `item`, when it holds at most `max` bytes, unless
    /// `cancel` is set first.
    pub(crate) fn read(&self, item: &Item, max: usize, cancel: Cancel<'_>) -> Read {
        if self.0.withheld.lock().unwrap().contains(item) {
            return Read::Withheld;
        }
        match self.run(item, max, cancel) {
            Ran::Found(secret) => Read::Found(secret),
            Ran::Missing => Read::Missing,
            Ran::Stopped => Read::Withheld,
            Ran::Withheld => {
                self.0.withheld.lock().unwrap().insert(item.clone());
                Read::Withheld
            }
        }
    }

    /// Note what the latest read of `item` found of its account.
    pub(crate) fn found(&self, item: &Item, account: Option<Account>) {
        self.0.found.lock().unwrap().insert(item.clone(), account);
    }

    /// What the latest read of `item` found of its account, for a sign-in
    /// check: `NotRead` before the first.
    pub(crate) fn account(&self, item: &Item) -> Option<Account> {
        self.0
            .found
            .lock()
            .unwrap()
            .get(item)
            .copied()
            .unwrap_or(Some(Account::NotRead))
    }

    fn run(&self, item: &Item, max: usize, cancel: Cancel<'_>) -> Ran {
        if crate::http::cancelled(cancel) {
            return Ran::Stopped;
        }
        // The arguments name the item and the keychain, never a secret. No
        // variable of TTAM's reaches the tool.
        let mut command = Command::new(&self.0.tool);
        command
            .args([
                "find-generic-password",
                "-s",
                &item.service,
                "-a",
                &item.account,
                "-w",
            ])
            .arg(&self.0.file)
            .env_clear()
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let Ok(mut child) = command.spawn() else {
            return Ran::Stopped;
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Ran::Stopped;
        };
        // Printable data comes as itself and a newline, anything else as hex
        // and a newline.
        let bound = 2 * max + 1;
        let drain = std::thread::spawn(move || Secret::read(&mut stdout, bound));
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(_) => break Err(Ran::Withheld),
            }
            if crate::http::cancelled(cancel) {
                break Err(Ran::Stopped);
            }
            if started.elapsed() >= self.0.time_limit {
                break Err(Ran::Withheld);
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        if status.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let output = drain.join().ok().and_then(Result::ok).flatten();
        match status {
            Err(ran) => ran,
            Ok(status) if status.success() => output
                .and_then(|output| framed(output.bytes()))
                .filter(|secret| secret.bytes().len() <= max)
                .map_or(Ran::Withheld, Ran::Found),
            Ok(status) if status.code() == Some(NOT_FOUND) && self.is_there() => Ran::Missing,
            Ok(_) => Ran::Withheld,
        }
    }

    /// Whether the keychain file is there, so that the tool's "not found"
    /// is about the item.
    fn is_there(&self) -> bool {
        std::fs::metadata(&self.0.file).is_ok_and(|metadata| metadata.is_file())
    }
}

/// How one run of the tool ended.
enum Ran {
    Found(Secret),
    Missing,
    /// Not started, or ended for `cancel`: it may be read again.
    Stopped,
    /// Refused, unclear or out of time: not read again in this run.
    Withheld,
}

/// The secret in what the tool printed: one line, as text or as hex.
/// `None` for anything else, such as output cut short.
fn framed(output: &[u8]) -> Option<Secret> {
    let line = output.strip_suffix(b"\n")?;
    if line.contains(&b'\n') {
        return None;
    }
    // None of the three apps saves a secret of hex digits alone.
    if !line.is_empty() && line.iter().all(u8::is_ascii_hexdigit) {
        Secret::from_hex(line)
    } else {
        Some(Secret::copy_of(line))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn the_items_are_named_as_the_apps_name_them() {
        let user = Some("synthetic.user-1");
        assert_eq!(
            Item::claude(None, user),
            Some(Item::of("Claude Code-credentials", "synthetic.user-1"))
        );
        // printf %s /synthetic/home/.claude-2 | shasum -a 256
        assert_eq!(
            Item::claude(Some(Path::new("/synthetic/home/.claude-2")), user),
            Some(Item::of(
                "Claude Code-credentials-83aeecb3",
                "synthetic.user-1"
            ))
        );
        assert_eq!(
            Item::claude(None, Some("synthetic user")),
            Some(Item::of("Claude Code-credentials", "claude-code-user"))
        );
        assert_eq!(Item::claude(None, None), None);
        assert_eq!(
            Item::claude(Some(Path::new("/synthetic/caf\u{e9}")), user),
            None
        );
        assert_eq!(
            Item::cursor(),
            Item::of("cursor-access-token", "cursor-user")
        );
        assert_eq!(Item::antigravity(), Item::of("gemini", "antigravity"));
    }

    #[test]
    fn the_tools_output_is_one_line_of_text_or_hex() {
        let read = |output: &[u8]| framed(output).map(|secret| secret.bytes().to_vec());
        assert_eq!(read(b"{\"a\":1}\n"), Some(b"{\"a\":1}".to_vec()));
        assert_eq!(
            read(b"6c696e65310a6c696e6532\n"),
            Some(b"line1\nline2".to_vec())
        );
        assert_eq!(read(b"636166c3a9\n"), Some("caf\u{e9}".as_bytes().to_vec()));
        assert_eq!(read(b"\n"), Some(Vec::new()));
        assert_eq!(read(b"{\"a\":1}"), None);
        assert_eq!(read(b"one\ntwo\n"), None);
        assert_eq!(read(b"abc\n"), None);
    }

    /// A stand-in for the tool: a shell script that runs `body`.
    #[cfg(unix)]
    pub(crate) fn stand_in(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("security");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A keychain read by a stand-in that runs `body`, with a keychain file
    /// that is there.
    #[cfg(unix)]
    pub(crate) fn standing_in(dir: &Path, body: &str, time_limit: Duration) -> Keychain {
        let file = dir.join("synthetic.keychain-db");
        std::fs::write(&file, "").unwrap();
        Keychain::with(&stand_in(dir, body), file, time_limit)
    }

    /// A keychain whose stand-in gives `secret` for every item, or says
    /// that it holds none, and notes each run in `dir`.
    #[cfg(unix)]
    pub(crate) fn holding(dir: &Path, secret: Option<&str>) -> Keychain {
        let runs = dir.join("runs");
        let answer = match secret {
            Some(secret) => {
                let file = dir.join("secret");
                std::fs::write(&file, format!("{secret}\n")).unwrap();
                format!("/bin/cat '{}'", file.display())
            }
            None => format!("exit {NOT_FOUND}"),
        };
        let body = format!("echo run >> '{}'; {answer}", runs.display());
        standing_in(dir, &body, TIME_LIMIT)
    }

    /// How many times the stand-in of [`holding`] in `dir` ran.
    #[cfg(unix)]
    pub(crate) fn runs(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("runs")).map_or(0, |runs| runs.lines().count())
    }

    #[cfg(unix)]
    fn run(keychain: &Keychain) -> (&'static str, Option<Vec<u8>>) {
        match keychain.read(&Item::cursor(), 64, &[]) {
            Read::Found(secret) => ("found", Some(secret.bytes().to_vec())),
            Read::Missing => ("missing", None),
            Read::Withheld => ("withheld", None),
        }
    }

    /// The tool is given the item and the keychain, and none of TTAM's
    /// variables.
    #[cfg(unix)]
    #[test]
    fn the_tool_gets_the_item_and_the_keychain_and_no_variable() {
        let dir = tempfile::tempdir().unwrap();
        let (args, env) = (dir.path().join("args"), dir.path().join("env"));
        let body = format!(
            "printf '%s|' \"$@\" > '{}'; env > '{}'; echo synthetic-token",
            args.display(),
            env.display()
        );
        let keychain = standing_in(dir.path(), &body, TIME_LIMIT);
        assert_eq!(run(&keychain), ("found", Some(b"synthetic-token".to_vec())));
        let file = dir.path().join("synthetic.keychain-db");
        assert_eq!(
            std::fs::read_to_string(&args).unwrap(),
            format!(
                "find-generic-password|-s|cursor-access-token|-a|cursor-user|-w|{}|",
                file.display()
            )
        );
        let env = std::fs::read_to_string(&env).unwrap();
        for inherited in ["HOME=", "PATH=/", "USER="] {
            assert!(
                !env.lines().any(|line| line.starts_with(inherited)),
                "{env}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_a_missing_item_in_a_keychain_that_is_there_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let keychain = standing_in(dir.path(), "exit 44", TIME_LIMIT);
        assert_eq!(run(&keychain).0, "missing");
        // A missing item is asked again: it may be saved later.
        assert_eq!(run(&keychain).0, "missing");
        std::fs::remove_file(dir.path().join("synthetic.keychain-db")).unwrap();
        assert_eq!(run(&keychain).0, "withheld");
    }

    /// A refusal, an answer that is not one line, or a locked keychain over
    /// SSH: not read again in this run.
    #[cfg(unix)]
    #[test]
    fn a_read_that_did_not_come_back_is_not_made_again_in_the_run() {
        for body in [
            "exit 36",
            "exit 128",
            "exit 51",
            "printf cut-short",
            "exit 0",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let count = dir.path().join("count");
            let body = format!("echo run >> '{}'; {body}", count.display());
            let keychain = standing_in(dir.path(), &body, TIME_LIMIT);
            assert_eq!(run(&keychain).0, "withheld", "{body}");
            assert_eq!(run(&keychain).0, "withheld", "{body}");
            assert_eq!(std::fs::read_to_string(&count).unwrap(), "run\n", "{body}");
            // Another item is read.
            let other = Item::antigravity();
            assert!(matches!(keychain.read(&other, 64, &[]), Read::Withheld));
            assert_eq!(
                std::fs::read_to_string(&count).unwrap(),
                "run\nrun\n",
                "{body}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_time_limit_ends_a_tool_that_does_not_answer() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        let body = format!("echo $$ > '{}'; exec sleep 30", pid.display());
        let keychain = standing_in(dir.path(), &body, Duration::from_millis(300));
        let started = Instant::now();
        assert_eq!(run(&keychain).0, "withheld");
        assert!(started.elapsed() < Duration::from_secs(10));
        let pid = std::fs::read_to_string(&pid).unwrap();
        // SAFETY: signal 0 only asks whether the process is there.
        let alive = unsafe { libc::kill(pid.trim().parse().unwrap(), 0) } == 0;
        assert!(!alive, "the stand-in still runs");
        // Not started again in this run.
        let started = Instant::now();
        assert_eq!(run(&keychain).0, "withheld");
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[cfg(unix)]
    #[test]
    fn a_cancelled_read_ends_the_tool_and_may_be_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let keychain = standing_in(dir.path(), "exec sleep 30", TIME_LIMIT);
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let started = Instant::now();
        assert!(matches!(
            keychain.read(&Item::cursor(), 64, &[Arc::clone(&cancel)]),
            Read::Withheld
        ));
        assert!(started.elapsed() < Duration::from_secs(10));
        canceller.join().unwrap();
        assert!(
            !keychain
                .0
                .withheld
                .lock()
                .unwrap()
                .contains(&Item::cursor())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_secret_larger_than_the_bound_is_not_taken() {
        // [`run`] reads at most 64 bytes, as text or as hex.
        let secret = |body: &str| {
            let dir = tempfile::tempdir().unwrap();
            let keychain = standing_in(dir.path(), body, TIME_LIMIT);
            run(&keychain).0
        };
        let text = |bytes: usize| format!("head -c {bytes} /dev/zero | tr '\\0' a; echo");
        assert_eq!(secret(&text(64)), "found");
        assert_eq!(secret(&text(65)), "withheld");
        assert_eq!(secret(&text(200)), "withheld");
        let hex = |bytes: usize| format!("head -c {bytes} /dev/zero | tr '\\0' 0; echo");
        assert_eq!(secret(&hex(128)), "found");
        assert_eq!(secret(&hex(130)), "withheld");
    }

    /// Off, or on another system, there is no keychain to read.
    #[test]
    fn the_keychain_is_read_only_when_on_and_on_macos() {
        let home = Path::new("/synthetic/home");
        assert!(Keychain::login(false, Some(home)).is_none());
        assert_eq!(
            Keychain::login(true, Some(home)).is_some(),
            cfg!(target_os = "macos")
        );
        assert!(Keychain::login(true, None).is_none());
    }

    /// The real tool, against a keychain file of the test's own, never the
    /// login keychain: an item the tool saved is read as the apps read
    /// theirs. Every item here lets the tool read it and the keychain stays
    /// unlocked, so nothing can bring a dialog.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_tool_reads_an_item_it_saved_in_a_keychain_of_the_tests_own() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("synthetic.keychain-db");
        let tool = |args: &[&str]| {
            Command::new(TOOL)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
        };
        let search_list = || {
            Command::new(TOOL)
                .args(["list-keychains", "-d", "user"])
                .output()
                .unwrap()
                .stdout
        };
        let before = search_list();
        let path = file.to_str().unwrap();
        assert!(tool(&["create-keychain", "-p", "synthetic-password", path]).success());
        let _gone = Gone(file.clone());
        assert_eq!(search_list(), before, "the search list changed");
        // No timeout and no lock on sleep: it stays unlocked while it is read.
        assert!(tool(&["set-keychain-settings", path]).success());
        let token = "synthetic-token";
        assert!(
            tool(&[
                "add-generic-password",
                "-s",
                "cursor-access-token",
                "-a",
                "cursor-user",
                "-w",
                token,
                path
            ])
            .success()
        );
        let keychain = Keychain::with(Path::new(TOOL), file.clone(), TIME_LIMIT);
        assert_eq!(run(&keychain), ("found", Some(token.as_bytes().to_vec())));
        assert!(matches!(
            keychain.read(&Item::antigravity(), 64, &[]),
            Read::Missing
        ));
        assert_eq!(search_list(), before, "the search list changed");
    }

    /// Deletes the keychain file at its path when dropped, also when the test
    /// fails.
    #[cfg(target_os = "macos")]
    struct Gone(PathBuf);

    #[cfg(target_os = "macos")]
    impl Drop for Gone {
        fn drop(&mut self) {
            let _ = Command::new(TOOL)
                .arg("delete-keychain")
                .arg(&self.0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}
