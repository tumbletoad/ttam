//! Sign-ins that Claude Code, Antigravity and the Cursor CLI keep in the
//! macOS login keychain, read when the host turns that on. Each app
//! writes and reads its item through Apple's own `security` tool, so every
//! such item lets that tool read it (docs/design.md), and TTAM reads it the
//! same way: the tool by its absolute path, as a short-lived child of the
//! usage worker, never of the pass that checks the homes.
//!
//! The tool has no mode that fails instead of asking. A locked keychain, or
//! an item whose access list wants confirmation, brings a dialog to the
//! screen, and ending the tool at its time limit does not take the dialog
//! back. So an item whose read was refused, ran out of time or gave an
//! unclear answer is not read again in that run of TTAM. One the tool says
//! it did not find, which can also be an error of its search, and a read
//! TTAM cancelled are read again. The tool also searches the user's
//! other keychains when it cannot open the one it is given, so an answer is
//! taken only when it says it came from the login keychain.

use crate::http::Cancel;
use crate::secret::Secret;
use crate::sign_in::Account;
use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TOOL: &str = "/usr/bin/security";
/// The tool answers in a few milliseconds unless it waits on a dialog,
/// which TTAM does not wait for, and a one-shot pass keeps the rest of its
/// time for Claude Code.
pub(crate) const TIME_LIMIT: Duration = Duration::from_secs(3);
/// The tool's exit code for `errSecItemNotFound`, the low byte of -25300.
/// It also says that for a keychain file that is not there, and for other
/// errors of its search.
const NOT_FOUND: i32 = 44;
/// The most of an item's attributes read. They come to under 2 KiB.
const ATTRIBUTES_MAX: usize = 64 * 1024;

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
    /// sign-in checks, which run no tool.
    found: Mutex<HashMap<Item, Account>>,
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
    /// The tool found no such item. It says that also for some errors of
    /// its search, so it is not proof that none is saved. It brings no
    /// dialog, so the item may be looked for again at any time.
    NotFound,
    /// It did not come back, or it is not read again in this run: whether
    /// one is saved is not known.
    Withheld,
}

impl Keychain {
    /// The login keychain of the user whose home directory is `user_home`,
    /// when reading it is `on`, on macOS.
    pub fn login(on: bool, user_home: Option<&Path>) -> Option<Self> {
        Self::login_read_by(Path::new(TOOL), on, user_home)
    }

    /// [`Self::login`], read by `tool`.
    fn login_read_by(tool: &Path, on: bool, user_home: Option<&Path>) -> Option<Self> {
        #[cfg(any(test, feature = "test-support"))]
        if crate::test_support::bounded() {
            return None;
        }
        let file = user_home?
            .join("Library")
            .join("Keychains")
            .join("login.keychain-db");
        (on && cfg!(target_os = "macos")).then(|| Self::with(tool, file, TIME_LIMIT))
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
            Ran::NotFound => Read::NotFound,
            Ran::Stopped => Read::Withheld,
            Ran::Withheld => {
                self.0.withheld.lock().unwrap().insert(item.clone());
                Read::Withheld
            }
        }
    }

    /// Note what the latest read of `item` found of its account. One that
    /// names none TTAM can tell is `NotRead` to a check, as before the
    /// first read: a check that could not tell would hold back the query,
    /// the only thing that reads the item again.
    pub(crate) fn found(&self, item: &Item, account: Option<Account>) {
        let account = account.unwrap_or(Account::NotRead);
        self.0.found.lock().unwrap().insert(item.clone(), account);
    }

    /// What the latest read of `item` found of its account, for a sign-in
    /// check: `NotRead` before the first.
    pub(crate) fn account(&self, item: &Item) -> Account {
        let found = self.0.found.lock().unwrap();
        found.get(item).copied().unwrap_or(Account::NotRead)
    }

    fn run(&self, item: &Item, max: usize, cancel: Cancel<'_>) -> Ran {
        if crate::http::cancelled(cancel) {
            return Ran::Stopped;
        }
        // The tool searches the user's whole search list when it cannot open
        // the keychain it is given, so an answer is taken only when it names
        // the login keychain, by the path the tool prints: the resolved one.
        let Some(login) = self.named() else {
            return Ran::Withheld;
        };
        // The arguments name the item and the keychain, never a secret. No
        // variable of TTAM's reaches the tool. `-g` prints the attributes,
        // the keychain first, and the secret apart from them.
        let mut command = Command::new(&self.0.tool);
        command
            .args([
                "find-generic-password",
                "-s",
                &item.service,
                "-a",
                &item.account,
                "-g",
            ])
            .arg(&self.0.file)
            .env_clear()
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let Ok(mut child) = command.spawn() else {
            return Ran::Stopped;
        };
        let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Ran::Stopped;
        };
        let attributes = std::thread::spawn(move || {
            let mut attributes = Vec::new();
            let read = stdout
                .take(ATTRIBUTES_MAX as u64 + 1)
                .read_to_end(&mut attributes);
            (read.is_ok() && attributes.len() <= ATTRIBUTES_MAX).then_some(attributes)
        });
        // `password: "<text>"`, or `password: 0x<hex>  "<escaped>"` with up
        // to four characters for each byte.
        let bound = 6 * max + 32;
        let secret = std::thread::spawn(move || Secret::read(&mut stderr, bound));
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
        let attributes = attributes.join().ok().flatten();
        let secret = secret.join().ok().and_then(Result::ok).flatten();
        match status {
            Err(ran) => ran,
            Ok(status) if status.success() => match (attributes, secret) {
                (Some(attributes), Some(secret)) if of(&attributes, &login, item) => {
                    framed(secret.bytes(), max).map_or(Ran::Withheld, Ran::Found)
                }
                _ => Ran::Withheld,
            },
            Ok(status) if status.code() == Some(NOT_FOUND) => Ran::NotFound,
            Ok(_) => Ran::Withheld,
        }
    }

    /// The bytes of the login keychain's path as the tool names it, when it
    /// is a file.
    fn named(&self) -> Option<Vec<u8>> {
        let path = std::fs::canonicalize(&self.0.file).ok()?;
        let file = std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_file());
        file.then(|| path.into_os_string().into_encoded_bytes())
    }
}

/// How one run of the tool ended.
enum Ran {
    Found(Secret),
    NotFound,
    /// Not started, or ended for `cancel`: it may be read again.
    Stopped,
    /// Refused, unclear or out of time: not read again in this run.
    Withheld,
}

/// Whether the attributes the tool printed are of `item` in the keychain
/// whose path is `login`, and of no other.
fn of(attributes: &[u8], login: &[u8], item: &Item) -> bool {
    let Ok(attributes) = std::str::from_utf8(attributes) else {
        return false;
    };
    let mut lines = attributes.lines();
    let keychain = lines
        .next()
        .and_then(|line| line.strip_prefix("keychain: "));
    let named = match keychain.and_then(|path| printed(path.as_bytes())) {
        Some(Printed::Text(path)) => path == login,
        Some(Printed::Hex(path)) => {
            Secret::from_hex(path).is_some_and(|path| path.bytes() == login)
        }
        None => false,
    };
    named
        && lines
            .clone()
            .any(|line| line == format!("    \"svce\"<blob>=\"{}\"", item.service))
        && lines.any(|line| line == format!("    \"acct\"<blob>=\"{}\"", item.account))
}

/// A value as the tool prints it: between quotes when every byte is
/// printable (a backslash is not), else `0x` and its hex, then two spaces
/// and, between quotes, its bytes with those that are not printable
/// escaped.
enum Printed<'a> {
    Text(&'a [u8]),
    Hex(&'a [u8]),
}

/// `value` as the tool prints it. `None` for anything else, such as output
/// cut short: a value whose closing quote is missing, or with a line break
/// inside, which the tool escapes.
fn printed(value: &[u8]) -> Option<Printed<'_>> {
    if value.contains(&b'\n') {
        return None;
    }
    if let Some(text) = value.strip_prefix(b"\"") {
        return text.strip_suffix(b"\"").map(Printed::Text);
    }
    let digits = value.strip_prefix(b"0x")?;
    let end = digits
        .iter()
        .position(|digit| !digit.is_ascii_hexdigit())
        .unwrap_or(digits.len());
    let (hex, echo) = digits.split_at(end);
    echo.strip_prefix(b"  \"")?.strip_suffix(b"\"")?;
    Some(Printed::Hex(hex))
}

/// The secret in what the tool printed apart from the attributes, when it
/// holds at most `max` bytes: nothing for an empty one, else [`printed`].
fn framed(output: &[u8], max: usize) -> Option<Secret> {
    let line = output.strip_prefix(b"password: ")?.strip_suffix(b"\n")?;
    let secret = match printed(line) {
        _ if line.is_empty() => Secret::copy_of(line),
        Some(Printed::Text(text)) => Secret::copy_of(text),
        Some(Printed::Hex(hex)) => Secret::from_hex(hex)?,
        None => return None,
    };
    (secret.bytes().len() <= max).then_some(secret)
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
    fn the_secret_is_text_between_quotes_or_hex() {
        let read = |output: &[u8], max| framed(output, max).map(|secret| secret.bytes().to_vec());
        assert_eq!(
            read(b"password: \"{\"a\":\"b c\"}\"\n", 64),
            Some(b"{\"a\":\"b c\"}".to_vec())
        );
        assert_eq!(
            read(
                b"password: 0x6C696E65310A6C696E6532  \"line1\\012line2\"\n",
                64
            ),
            Some(b"line1\nline2".to_vec())
        );
        assert_eq!(
            read(b"password: 0x615C62  \"a\\134b\"\n", 64),
            Some(b"a\\b".to_vec())
        );
        assert_eq!(read(b"password: \n", 64), Some(Vec::new()));
        assert_eq!(read(b"password: \"abcd\"\n", 4), Some(b"abcd".to_vec()));
        assert_eq!(read(b"password: \"abcd\"\n", 3), None);
        assert_eq!(read(b"password: 0x61626364  \"abcd\"\n", 3), None);
        assert_eq!(read(b"password: \"abc\"", 64), None);
        assert_eq!(read(b"password: \"abc\n", 64), None);
        assert_eq!(read(b"\"abc\"\n", 64), None);
        assert_eq!(read(b"password: 0xZZ  \"x\"\n", 64), None);
        assert_eq!(read(b"password: 0x616  \"a\"\n", 64), None);
        // An echo that is not closed, or a line break inside either form:
        // output the tool does not print whole.
        assert_eq!(read(b"password: 0x61  \"a\n", 64), None);
        assert_eq!(read(b"password: 0x61  \"\n", 64), None);
        assert_eq!(read(b"password: 0x61\n", 64), None);
        assert_eq!(read(b"password: 0x61  \"a\n\"\n", 64), None);
        assert_eq!(read(b"password: \"a\nb\"\n", 64), None);
    }

    /// A keychain read by a stand-in for the tool, a shell script that runs
    /// `body`, with a keychain file that is there. In `body`,
    /// `attributes <keychain>` prints the attributes of the item asked for
    /// as found in that keychain, `$login` is the keychain file as the tool
    /// names it, and `answer <secret>` prints both for a printable secret.
    #[cfg(unix)]
    pub(crate) fn standing_in(dir: &Path, body: &str, time_limit: Duration) -> Keychain {
        let file = dir.join("synthetic.keychain-db");
        std::fs::write(&file, "").unwrap();
        let login = std::fs::canonicalize(&file).unwrap();
        let tool = dir.join("security");
        let script = format!(
            "#!/bin/sh\n\
             login='{}'\n\
             svce=\"$3\"; acct=\"$5\"\n\
             attributes() {{ printf 'keychain: \"%s\"\\nversion: 256\\nclass: \"genp\"\\nattributes:\\n    \"acct\"<blob>=\"%s\"\\n    \"svce\"<blob>=\"%s\"\\n' \"$1\" \"$acct\" \"$svce\"; }}\n\
             answer() {{ attributes \"$login\"; printf 'password: \"%s\"\\n' \"$1\" >&2; }}\n\
             {body}\n",
            login.display()
        );
        // Another process writes the script. Linux starts no file that is open
        // for writing, and one written here stays so for a moment in each
        // process that another test starts meanwhile.
        let mut writer = Command::new("/bin/sh")
            .args(["-c", "cat > \"$0\" && chmod 755 \"$0\""])
            .arg(&tool)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = writer.stdin.take().unwrap();
        std::io::Write::write_all(&mut input, script.as_bytes()).unwrap();
        drop(input);
        assert!(writer.wait().unwrap().success());
        Keychain::with(&tool, file, time_limit)
    }

    /// A keychain whose stand-in gives `secret` for every item, or says
    /// that it holds none, and notes each run in `dir`.
    #[cfg(unix)]
    pub(crate) fn holding(dir: &Path, secret: Option<&str>) -> Keychain {
        let runs = dir.join("runs");
        let answer = match secret {
            Some(secret) => {
                let file = dir.join("secret");
                std::fs::write(&file, secret).unwrap();
                format!(
                    "attributes \"$login\"; printf 'password: \"' >&2; /bin/cat '{}' >&2; printf '\"\\n' >&2",
                    file.display()
                )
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
            Read::NotFound => ("not found", None),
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
            "printf '%s|' \"$@\" > '{}'; env > '{}'; answer synthetic-token",
            args.display(),
            env.display()
        );
        let keychain = standing_in(dir.path(), &body, TIME_LIMIT);
        assert_eq!(run(&keychain), ("found", Some(b"synthetic-token".to_vec())));
        let file = dir.path().join("synthetic.keychain-db");
        assert_eq!(
            std::fs::read_to_string(&args).unwrap(),
            format!(
                "find-generic-password|-s|cursor-access-token|-a|cursor-user|-g|{}|",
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

    /// The tool searches the whole search list when it cannot open the
    /// keychain it was given: an answer from another keychain, or of
    /// another item, is not taken, and that read is not made again.
    #[cfg(unix)]
    #[test]
    fn only_the_item_in_the_login_keychain_is_taken() {
        for body in [
            "attributes /synthetic/other.keychain-db; printf 'password: \"%s\"\\n' synthetic >&2",
            "acct=someone-else; answer synthetic",
            "svce=other-service; answer synthetic",
            "printf 'password: \"%s\"\\n' synthetic >&2",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let count = dir.path().join("count");
            let body = format!("echo run >> '{}'; {body}", count.display());
            let keychain = standing_in(dir.path(), &body, TIME_LIMIT);
            assert_eq!(run(&keychain).0, "withheld", "{body}");
            assert_eq!(run(&keychain).0, "withheld", "{body}");
            assert_eq!(std::fs::read_to_string(&count).unwrap(), "run\n", "{body}");
        }
        // Without the login keychain's file the tool is not started.
        let dir = tempfile::tempdir().unwrap();
        let keychain = holding(dir.path(), Some("synthetic"));
        std::fs::remove_file(dir.path().join("synthetic.keychain-db")).unwrap();
        assert_eq!(run(&keychain).0, "withheld");
        assert_eq!(runs(dir.path()), 0);
    }

    /// A login keychain whose path is not ASCII, as in a user folder with
    /// an accent or another script, is printed in hex: it is the login
    /// keychain all the same, and another keychain printed so is not.
    #[cfg(unix)]
    #[test]
    fn a_login_keychain_whose_path_is_not_ascii_is_named_in_hex() {
        /// `path` as the tool prints a value with a byte that is not
        /// printable: its hex, and an echo with those bytes in octal.
        fn in_hex(path: &Path) -> (String, String) {
            let bytes = path.as_os_str().as_encoded_bytes();
            let hex = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
            let echo = bytes
                .iter()
                .map(|&byte| match byte {
                    b' '..=b'~' if byte != b'\\' => char::from(byte).to_string(),
                    _ => format!("\\{byte:03o}"),
                })
                .collect();
            (hex, echo)
        }
        let root = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(root.path())
            .unwrap()
            .join("Ren\u{e9} \u{30c6}");
        std::fs::create_dir(&dir).unwrap();
        let login = dir.join("synthetic.keychain-db");
        let other = dir.join("other.keychain-db");
        for (keychain, read) in [(&login, "found"), (&other, "withheld")] {
            let (hex, echo) = in_hex(keychain);
            let body = format!(
                "printf 'keychain: 0x%s  \"%s\"\\nattributes:\\n    \"acct\"<blob>=\"%s\"\\n    \"svce\"<blob>=\"%s\"\\n' '{hex}' '{echo}' \"$acct\" \"$svce\"; printf 'password: \"%s\"\\n' synthetic >&2"
            );
            let keychain = standing_in(&dir, &body, TIME_LIMIT);
            assert_eq!(run(&keychain).0, read, "{body}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_item_not_found_is_looked_for_again() {
        let dir = tempfile::tempdir().unwrap();
        let keychain = holding(dir.path(), None);
        assert_eq!(run(&keychain).0, "not found");
        assert_eq!(run(&keychain).0, "not found");
        assert_eq!(runs(dir.path()), 2);
    }

    /// A refusal, an answer cut short, or a locked keychain over SSH: not
    /// read again in this run.
    #[cfg(unix)]
    #[test]
    fn a_read_that_did_not_come_back_is_not_made_again_in_the_run() {
        for body in [
            "exit 36",
            "exit 128",
            "exit 51",
            "attributes \"$login\"; printf 'password: \"cut-short' >&2",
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
        // A busy machine may start the stand-in so late that its time is over
        // before it wrote its PID. One with more time then follows.
        let stood_in = [300, 3_000, 15_000].into_iter().find_map(|limit| {
            let dir = tempfile::tempdir().unwrap();
            let pid = dir.path().join("pid");
            let body = format!("echo $$ > '{}'; exec sleep 30", pid.display());
            let keychain = standing_in(dir.path(), &body, Duration::from_millis(limit));
            let started = Instant::now();
            assert_eq!(run(&keychain).0, "withheld");
            assert!(started.elapsed() < Duration::from_secs(25));
            let pid = std::fs::read_to_string(&pid).ok()?;
            Some((keychain, pid, dir))
        });
        let (keychain, pid, _dir) = stood_in.expect("the stand-in never ran");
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
        let secret = |answer: String| {
            let dir = tempfile::tempdir().unwrap();
            let body = format!("attributes \"$login\"; {{ {answer}; }} >&2");
            let keychain = standing_in(dir.path(), &body, TIME_LIMIT);
            run(&keychain).0
        };
        let text = |bytes: usize| {
            format!("printf 'password: \"'; head -c {bytes} /dev/zero | tr '\\0' a; printf '\"\\n'")
        };
        assert_eq!(secret(text(64)), "found");
        assert_eq!(secret(text(65)), "withheld");
        assert_eq!(secret(text(200)), "withheld");
        let hex = |bytes: usize| {
            format!(
                "printf 'password: 0x'; head -c {bytes} /dev/zero | tr '\\0' 0; printf '  \"x\"\\n'"
            )
        };
        assert_eq!(secret(hex(128)), "found");
        assert_eq!(secret(hex(130)), "withheld");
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

    /// The login keychain of a user home that has none, as every test's
    /// own home, starts no tool: with the keychain read by default, this
    /// keeps a test that runs TTAM in a home it made away from the real
    /// keychain.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_login_keychain_of_a_home_without_one_starts_no_tool() {
        let (tool, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        holding(tool.path(), None);
        let keychain =
            Keychain::login_read_by(&tool.path().join("security"), true, Some(home.path()))
                .unwrap();
        let items = [
            Item::claude(None, Some("synthetic")).unwrap(),
            Item::cursor(),
            Item::antigravity(),
        ];
        for item in &items {
            assert!(matches!(keychain.read(item, 64, &[]), Read::Withheld));
        }
        assert_eq!(runs(tool.path()), 0);
        // The same home with a login keychain: the tool is asked.
        let folder = home.path().join("Library").join("Keychains");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("login.keychain-db"), "").unwrap();
        let keychain =
            Keychain::login_read_by(&tool.path().join("security"), true, Some(home.path()))
                .unwrap();
        assert!(matches!(keychain.read(&items[1], 64, &[]), Read::NotFound));
        assert_eq!(runs(tool.path()), 1);
    }

    /// A login keychain in `user_home`, read by a stand-in in `tool` that
    /// notes each run.
    #[cfg(target_os = "macos")]
    fn login_with_a_file(tool: &Path, user_home: &Path) -> Option<Keychain> {
        holding(tool, None);
        let folder = user_home.join("Library").join("Keychains");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("login.keychain-db"), "").unwrap();
        Keychain::login_read_by(&tool.join("security"), true, Some(user_home))
    }

    /// A build bounded to a test's fixture reads no keychain, also where
    /// the fixture holds a login keychain: no folder bounds the keychain.
    /// Unbounded, the same home's keychain is read.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_bounded_build_reads_no_keychain() {
        let (tool, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let keychain = login_with_a_file(tool.path(), home.path()).unwrap();
        assert!(matches!(
            keychain.read(&Item::cursor(), 64, &[]),
            Read::NotFound
        ));
        assert_eq!(runs(tool.path()), 1);
        let fixture = tempfile::tempdir().unwrap();
        crate::test_support::bounded_child("keychain::tests::bounded_keychain", fixture.path());
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "run by a_bounded_build_reads_no_keychain"]
    fn bounded_keychain() {
        let Some(fixture) = std::env::var_os(crate::test_support::HOMES) else {
            return;
        };
        let fixture = Path::new(&fixture);
        let tool = fixture.join("tool");
        std::fs::create_dir(&tool).unwrap();
        assert!(login_with_a_file(&tool, fixture).is_none());
        assert!(Keychain::login(true, Some(fixture)).is_none());
        assert_eq!(runs(&tool), 0);
    }

    /// The real tool, against a keychain file of the test's own, never the
    /// login keychain: an item the tool saved is read as the apps read
    /// theirs, also from a folder whose name is not ASCII. Every item here
    /// lets the tool read it and the keychain stays unlocked, so nothing can
    /// bring a dialog.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_tool_reads_an_item_it_saved_in_a_keychain_of_the_tests_own() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Ren\u{e9}");
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("synthetic.keychain-db");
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
        // Names no app uses, so that no lookup here can find a real item,
        // whichever keychain the tool searches.
        let saved = Item::of("ttam-test-saved", "ttam-test");
        let absent = Item::of("ttam-test-absent", "ttam-test");
        let token = "synthetic-token";
        assert!(
            tool(&[
                "add-generic-password",
                "-s",
                &saved.service,
                "-a",
                &saved.account,
                "-w",
                token,
                path
            ])
            .success()
        );
        let keychain = Keychain::with(Path::new(TOOL), file.clone(), TIME_LIMIT);
        let Read::Found(secret) = keychain.read(&saved, 64, &[]) else {
            panic!("the saved item was not read");
        };
        assert!(
            secret.bytes() == token.as_bytes(),
            "another secret was read"
        );
        assert!(matches!(keychain.read(&absent, 64, &[]), Read::NotFound));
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
