//! The saved Antigravity sign-in of a home. Each home has one place for it,
//! chosen by where the home is. Of the saved JSON only the access token, its
//! expiry, the sign-in method and a hash of the account's email are read:
//! the refresh token is skipped unparsed.

use crate::files::same_path;
use crate::http::Cancel;
use crate::keychain::{self, Item, Keychain};
use crate::model::unix_ms;
use crate::secret::{Raw, Secret, file};
use crate::sign_in::Account;
use crate::token_usage::{self, Object, Token, Unread, object};
use serde::Deserialize;
use std::fmt;
use std::path::{Path, PathBuf};

/// The largest saved sign-in read. The CLI writes about 600 bytes.
pub(crate) const SAVED_MAX: usize = 64 * 1024;
pub(crate) const TOKEN_FILE: &str = "antigravity-oauth-token";
#[cfg(all(windows, not(test)))]
const KEYRING_TARGET: &str = "gemini:antigravity";

/// Where a home's sign-in is saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// The default home `~/.gemini/antigravity-cli`, with the path of its
    /// token file. The CLI saves its sign-in there when it believes it runs
    /// over SSH or has no keyring, and otherwise in the system keyring: on
    /// Windows the Credential Manager entry `gemini:antigravity`, on macOS
    /// the keychain item [`Item::antigravity`], shared by every program that
    /// runs the CLI with its default home. With the keychain, when TTAM
    /// reads it.
    DefaultHome(PathBuf, Option<Keychain>),
    /// The token file of a profile home. A host that runs
    /// `agy --gemini-dir <profile> --app-data-dir <dir>` gives the CLI the
    /// home `<profile>/<dir>`, and the CLI saves its sign-in there.
    File(PathBuf),
}

impl Place {
    /// The place of `home`'s sign-in. `user_home` holds the default home.
    /// A home found is recorded by its canonical path, which differs from
    /// the default home's spelling when that is a link.
    pub fn of(home: &Path, user_home: Option<&Path>) -> Self {
        let default = user_home.is_some_and(|user| {
            let default = user.join(".gemini").join("antigravity-cli");
            same_path(&default, home)
                || std::fs::canonicalize(&default).is_ok_and(|path| same_path(&path, home))
        });
        let file = home.join(TOKEN_FILE);
        if default {
            Self::DefaultHome(file, None)
        } else {
            Self::File(file)
        }
    }

    /// The place, whose default home is read from `keychain` without a
    /// token file.
    pub(crate) fn with_keychain(self, keychain: Option<Keychain>) -> Self {
        match self {
            Self::DefaultHome(file, _) => Self::DefaultHome(file, keychain),
            place => place,
        }
    }
}

/// What a home's saved sign-in says. Every sign-in the CLI saved names its
/// account's email (agy 1.5.14, 2026-11-22).
pub type Saved = token_usage::Saved<Kind>;

/// A sign-in whose token can be used now. Its account is a hash of the
/// account's email.
pub type SignIn = token_usage::SignIn<Kind>;

/// Which quota service meters a Google sign-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Personal,
    Business,
}

impl Kind {
    /// `None`: a sign-in without plan quota. The CLI's own names are
    /// `consumer`, `business` and `gemini_api_key`; the others are the names
    /// its ACP server uses. An unknown name is read as personal, so a new
    /// name for a Google sign-in still asks.
    fn of(method: Option<&str>) -> Option<Self> {
        match method {
            Some("business" | "oauth-business") => Some(Self::Business),
            Some("gemini_api_key" | "gemini-api-key" | "agent-platform") => None,
            _ => Some(Self::Personal),
        }
    }
}

/// Where a read took a home's sign-in from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Store {
    /// The home's token file, also when there was none to read.
    TokenFile,
    /// The default home's Credential Manager entry, read because the home
    /// had no token file.
    CredentialManager,
    /// The default home's macOS keychain item, read because the home had no
    /// token file. TTAM does not start Antigravity to renew it.
    Keychain,
}

/// The sign-in saved in `place`, as of the time `clock` gives once it was
/// read, and where it was read. `cancel` stops a read of the keychain.
pub fn read(place: &Place, cancel: Cancel<'_>, clock: impl FnOnce() -> u64) -> (Saved, Store) {
    let (raw, store) = match place {
        Place::DefaultHome(path, keychain) => match (file(path, SAVED_MAX), keychain) {
            (Raw::Missing, Some(keychain)) => {
                return (from_keychain(keychain, cancel, clock), Store::Keychain);
            }
            (Raw::Missing, None) => match keyring(path) {
                Some(raw) => (raw, Store::CredentialManager),
                None => return (Saved::NotReadableHere(Unread::Keyring), Store::TokenFile),
            },
            (raw, _) => (raw, Store::TokenFile),
        },
        Place::File(path) => (file(path, SAVED_MAX), Store::TokenFile),
    };
    let saved = match raw {
        Raw::Found(secret) => parse(secret.bytes(), clock()),
        Raw::Missing => Saved::Missing,
        Raw::NotRead | Raw::Failed => Saved::Unreadable { account: None },
    };
    (saved, store)
}

/// The default home's sign-in in the macOS keychain. What it says of its
/// account is noted for the sign-in checks, unless the read was stopped.
fn from_keychain(keychain: &Keychain, cancel: Cancel<'_>, clock: impl FnOnce() -> u64) -> Saved {
    let item = Item::antigravity();
    let saved = match keychain.read(&item, SAVED_MAX, cancel) {
        keychain::Read::Found(secret) => parse(secret.bytes(), clock()),
        keychain::Read::NotFound => Saved::NotReadableHere(Unread::NotInKeychain),
        keychain::Read::Withheld => Saved::NotReadableHere(Unread::Withheld),
    };
    if !crate::http::cancelled(cancel) {
        keychain.found(&item, saved.account());
    }
    saved
}

/// Why the Credential Manager gave no entry.
#[cfg(windows)]
enum NoCredential {
    Missing,
    Refused,
}

/// `read` applied to when the Credential Manager entry was last written, in
/// milliseconds since the Unix epoch, and to its blob, which is zeroed
/// before it is freed.
#[cfg(all(windows, not(test)))]
fn with_credential<T>(_: &Path, read: impl FnOnce(u64, &[u8]) -> T) -> Result<T, NoCredential> {
    use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
    use windows_sys::Win32::Security::Credentials::{
        CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW,
    };
    use zeroize::Zeroize;
    let target: Vec<u16> = KEYRING_TARGET.encode_utf16().chain([0]).collect();
    let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: `target` is a NUL-terminated wide string and `credential` a
    // valid out pointer.
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
        // SAFETY: no call in between can change the thread's last error.
        return Err(if unsafe { GetLastError() } == ERROR_NOT_FOUND {
            NoCredential::Missing
        } else {
            NoCredential::Refused
        });
    }
    // SAFETY: CredReadW succeeded, so `credential` points to one allocation
    // that holds the blob and stays valid and writable until CredFree.
    unsafe {
        let size = (*credential).CredentialBlobSize as usize;
        let blob = (*credential).CredentialBlob;
        let bytes: &mut [u8] = if blob.is_null() || size == 0 {
            &mut []
        } else {
            std::slice::from_raw_parts_mut(blob, size)
        };
        // FILETIME: 100 ns since 1601.
        let written = (u64::from((*credential).LastWritten.dwHighDateTime) << 32)
            | u64::from((*credential).LastWritten.dwLowDateTime);
        let written_ms = (written / 10_000).saturating_sub(11_644_473_600_000);
        let result = read(written_ms, bytes);
        bytes.zeroize();
        CredFree(credential.cast());
        Ok(result)
    }
}

/// A test reads a file beside the default home's token file in place of the
/// Credential Manager entry, which no test may read. The entry was written
/// when the file was.
#[cfg(all(windows, test))]
fn with_credential<T>(
    token_file: &Path,
    read: impl FnOnce(u64, &[u8]) -> T,
) -> Result<T, NoCredential> {
    let path = token_file.with_file_name(tests::CREDENTIAL_MANAGER);
    let blob = std::fs::read(&path).map_err(|_| NoCredential::Missing)?;
    let written = std::fs::metadata(&path)
        .and_then(|metadata| metadata.modified())
        .map_err(|_| NoCredential::Refused)?;
    let written_ms = written
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    Ok(read(written_ms, &blob))
}

/// The keyring entry of the default home whose token file is `token_file`.
/// `None`: the keyring is not read on this platform.
#[cfg(windows)]
fn keyring(token_file: &Path) -> Option<Raw> {
    #[cfg(any(test, feature = "test-support"))]
    if crate::test_support::bounded() {
        return None;
    }
    let raw = with_credential(token_file, |_, blob| {
        if blob.is_empty() {
            Raw::Missing
        } else if blob.len() > SAVED_MAX {
            Raw::NotRead
        } else {
            Raw::Found(Secret::copy_of(blob))
        }
    })
    .unwrap_or_else(|why| match why {
        NoCredential::Missing => Raw::Missing,
        NoCredential::Refused => Raw::Failed,
    });
    Some(raw)
}

#[cfg(not(windows))]
fn keyring(_: &Path) -> Option<Raw> {
    None
}

/// `go-keyring` may store the JSON encoded behind one of these prefixes.
const BASE64_PREFIX: &[u8] = b"go-keyring-base64:";
const HEX_PREFIX: &[u8] = b"go-keyring-encoded:";

/// `read` applied to the JSON in `bytes`, decoded from a `go-keyring`
/// prefix when it has one. `None` when the prefix does not decode.
fn with_json<T>(bytes: &[u8], read: impl FnOnce(&[u8]) -> T) -> Option<T> {
    if let Some(encoded) = bytes.strip_prefix(BASE64_PREFIX) {
        Secret::decoded(&base64::engine::general_purpose::STANDARD, encoded)
            .map(|decoded| read(decoded.bytes()))
    } else if let Some(encoded) = bytes.strip_prefix(HEX_PREFIX) {
        Secret::from_hex(encoded).map(|decoded| read(decoded.bytes()))
    } else {
        Some(read(bytes))
    }
}

/// The account `bytes` name, `Named` or `Unnamed`. Only the email is
/// parsed: the token is skipped unparsed. `None` when it is not a saved
/// sign-in.
fn account_of(bytes: &[u8]) -> Option<Account> {
    #[derive(Deserialize)]
    struct Named {
        id_token_email: Option<Email>,
    }
    let named = with_json(bytes, object::<Named>)??;
    Some(
        named
            .id_token_email
            .map_or(Account::Unnamed, |email| email.0),
    )
}

/// The account the token file at `path` names, read for a sign-in check:
/// the token is never parsed. `None` when the file cannot be read now.
pub(crate) fn file_account(path: &Path) -> Option<Account> {
    match file(path, SAVED_MAX) {
        Raw::Found(secret) => account_of(secret.bytes()),
        _ => None,
    }
}

/// When the keyring entry was last written and how large it is: what tells
/// a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyMark {
    pub written_ms: u64,
    pub length: u64,
}

/// The default home's keyring entry, as a sign-in check sees it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Keyring {
    /// No entry.
    Absent,
    /// This platform's keyring is not read.
    #[cfg_attr(windows, allow(dead_code))]
    NotReadHere,
    /// The store refused the read, or the entry is not a saved sign-in.
    Unreadable,
    /// As `known` said: nothing was parsed.
    Same(KeyMark),
    Changed(KeyMark, Account),
    /// What the usage worker's latest read of the macOS keychain item found:
    /// a check starts no program.
    Read(Account),
}

/// The keyring entry of the default home whose token file is `token_file`.
/// The Credential Manager gives an entry only whole, so each check fetches
/// the sign-in and zeroes it at once. Its account is parsed only when its
/// mark differs from `known`, and the token never is.
#[cfg(windows)]
pub(crate) fn keyring_account(token_file: &Path, known: Option<KeyMark>) -> Keyring {
    #[cfg(any(test, feature = "test-support"))]
    if crate::test_support::bounded() {
        return Keyring::NotReadHere;
    }
    with_credential(token_file, |written_ms, blob| {
        entry(blob, written_ms, known)
    })
    .unwrap_or_else(|why| match why {
        NoCredential::Missing => Keyring::Absent,
        NoCredential::Refused => Keyring::Unreadable,
    })
}

#[cfg(not(windows))]
pub(crate) fn keyring_account(_: &Path, _: Option<KeyMark>) -> Keyring {
    Keyring::NotReadHere
}

/// What a sign-in check knows of the default home's keychain item.
pub(crate) fn keychain_account(keychain: &Keychain) -> Keyring {
    Keyring::Read(keychain.account(&Item::antigravity()))
}

/// What a keyring entry last written at `written_ms` says, against what a
/// check saw before.
#[cfg_attr(not(windows), allow(dead_code))]
fn entry(blob: &[u8], written_ms: u64, known: Option<KeyMark>) -> Keyring {
    let mark = KeyMark {
        written_ms,
        length: blob.len() as u64,
    };
    if blob.is_empty() {
        Keyring::Absent
    } else if known == Some(mark) {
        Keyring::Same(mark)
    } else if blob.len() > SAVED_MAX {
        Keyring::Changed(mark, Account::NotRead)
    } else {
        account_of(blob).map_or(Keyring::Unreadable, |account| {
            Keyring::Changed(mark, account)
        })
    }
}

/// The account comes from [`account_of`], as a sign-in check reads it, also
/// when the rest of the sign-in cannot be used.
fn parse(bytes: &[u8], now_ms: u64) -> Saved {
    let Some(account) = account_of(bytes) else {
        return Saved::Unreadable { account: None };
    };
    let unreadable = Saved::Unreadable {
        account: Some(account),
    };
    let Some(Some(stored)) = with_json(bytes, object::<Stored>) else {
        return unreadable;
    };
    let Some(kind) = Kind::of(stored.auth_method.as_deref()) else {
        return Saved::WithoutQuota { account };
    };
    let Some(Object(Some(StoredToken {
        access_token: Some(Token(token)),
        expiry,
    }))) = stored.token
    else {
        return unreadable;
    };
    // Expired only by a time the sign-in names: without one it is damaged.
    let Some(expires_at_ms) = expiry.as_deref().and_then(unix_ms) else {
        return unreadable;
    };
    // `account_of` gives `Named` or `Unnamed` only.
    let Account::Named(account) = account else {
        return Saved::Unnamed;
    };
    if expires_at_ms > now_ms {
        Saved::Valid(SignIn {
            token,
            expires_at_ms,
            kind,
            account,
        })
    } else {
        Saved::Expired { account }
    }
}

// The fields read. The refresh token, the token type and everything else
// are skipped unparsed.
#[derive(Deserialize)]
struct Stored {
    token: Option<Object<StoredToken>>,
    auth_method: Option<String>,
}

#[derive(Deserialize)]
struct StoredToken {
    access_token: Option<Token>,
    expiry: Option<String>,
}

/// The account of an email, which is hashed as it is read and never kept.
struct Email(Account);

impl<'de> Deserialize<'de> for Email {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = Email;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an email")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Email, E> {
                Ok(Email(Account::of(Some(value))))
            }
        }
        deserializer.deserialize_str(Visitor)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// What a test reads in place of the Credential Manager entry, beside
    /// the default home's token file.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) const CREDENTIAL_MANAGER: &str = "synthetic-credential-manager";
    pub(crate) const TOKEN: &str = "ya29.synthetic-access-0001";
    const REFRESH: &str = "1//synthetic-refresh-0001";
    pub(crate) const EMAIL: &str = "someone@example.invalid";
    /// As Go writes it: fractional seconds and the local offset.
    const EXPIRY: &str = "2026-11-22T07:41:26.1234567+01:00";
    const EXPIRY_MS: u64 = 1_795_329_686_123;

    pub(crate) fn saved_json(method: &str, expiry: &str) -> String {
        format!(
            r#"{{"token":{{"access_token":"{TOKEN}","token_type":"Bearer","refresh_token":"{REFRESH}","expiry":"{expiry}","expires_in":3599}},"auth_method":"{method}","id_token_email":"{EMAIL}"}}"#
        )
    }

    fn profile(json: &[u8]) -> (tempfile::TempDir, Place) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("antigravity-acp");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join(TOKEN_FILE), json).unwrap();
        let place = Place::of(&home, Some(dir.path()));
        (dir, place)
    }

    const AN_HOUR_BEFORE: u64 = EXPIRY_MS - 3_600_000;

    #[test]
    fn a_profile_file_reads_as_a_valid_sign_in() {
        let (_dir, place) = profile(saved_json("consumer", EXPIRY).as_bytes());
        let Saved::Valid(sign_in) = read(&place, &[], || AN_HOUR_BEFORE).0 else {
            panic!("not valid");
        };
        assert!(sign_in.token.is(TOKEN));
        assert_eq!(sign_in.expires_at_ms, EXPIRY_MS);
        assert_eq!(sign_in.kind, Kind::Personal);
        assert_eq!(Account::Named(sign_in.account), Account::of(Some(EMAIL)));
    }

    #[test]
    fn a_token_saved_with_a_json_escape_is_not_used() {
        let json = saved_json("consumer", EXPIRY).replace(TOKEN, r"ya29.synthetic\/escaped");
        let (_dir, place) = profile(json.as_bytes());
        assert!(
            matches!(read(&place, &[], || AN_HOUR_BEFORE).0, Saved::Unreadable { account: Some(account) } if account == Account::of(Some(EMAIL))),
            "an escaped token was read"
        );
    }

    #[test]
    fn the_default_home_and_a_profile_home_each_have_their_place() {
        let user = Path::new("/synthetic/user");
        let default = user.join(".gemini").join("antigravity-cli");
        assert_eq!(
            Place::of(&default, Some(user)),
            Place::DefaultHome(default.join(TOKEN_FILE), None)
        );
        let profile = user.join("profiles").join("one").join("antigravity-acp");
        assert_eq!(
            Place::of(&profile, Some(user)),
            Place::File(profile.join(TOKEN_FILE))
        );
        assert_eq!(
            Place::of(&default, None),
            Place::File(default.join(TOKEN_FILE))
        );
    }

    /// Link `link` to the directory `target`: on Windows a junction, which
    /// needs no privilege. The reason when this platform would not do it.
    fn link_dir(target: &Path, link: &Path) -> Result<(), String> {
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(target, link).map_err(|e| e.to_string());
        #[cfg(windows)]
        let linked = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .output()
            .map_err(|e| e.to_string())
            .and_then(|out| {
                out.status
                    .success()
                    .then_some(())
                    .ok_or_else(|| String::from_utf8_lossy(&out.stderr).into_owned())
            });
        linked.map_err(|why| format!("cannot create a directory link here: {why}"))
    }

    #[test]
    fn a_default_home_reached_through_a_link_is_the_default_home() {
        let user = tempfile::tempdir().unwrap();
        let real = user.path().join("elsewhere");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(user.path().join(".gemini")).unwrap();
        let default = user.path().join(".gemini").join("antigravity-cli");
        if let Err(why) = link_dir(&real, &default) {
            println!("skipped: {why}");
            return;
        }
        // As discovery records it.
        let home = std::fs::canonicalize(&default).unwrap();
        assert_eq!(
            Place::of(&home, Some(user.path())),
            Place::DefaultHome(home.join(TOKEN_FILE), None)
        );
    }

    #[test]
    fn the_default_home_reads_its_token_file_before_the_keyring() {
        let user = tempfile::tempdir().unwrap();
        let home = user.path().join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(TOKEN_FILE), saved_json("consumer", EXPIRY)).unwrap();
        let Saved::Valid(sign_in) =
            read(&Place::of(&home, Some(user.path())), &[], || AN_HOUR_BEFORE).0
        else {
            panic!("not valid");
        };
        assert!(sign_in.token.is(TOKEN));
    }

    /// The default home in `user_home`, with no token file and a stand-in
    /// for its Credential Manager entry.
    #[cfg(windows)]
    fn in_the_credential_manager(user_home: &Path) -> PathBuf {
        let home = user_home.join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join(CREDENTIAL_MANAGER),
            saved_json("consumer", EXPIRY),
        )
        .unwrap();
        home
    }

    /// A build bounded to a test's fixture reads no Credential Manager
    /// entry, also of a default home in the fixture: the entry is not in
    /// any folder. Unbounded, the same home's entry is read.
    #[cfg(windows)]
    #[test]
    fn a_bounded_build_reads_no_credential_manager_entry() {
        let user = tempfile::tempdir().unwrap();
        let home = in_the_credential_manager(user.path());
        let place = Place::of(&home, Some(user.path()));
        assert!(matches!(
            read(&place, &[], || AN_HOUR_BEFORE),
            (Saved::Valid(_), Store::CredentialManager)
        ));
        let fixture = tempfile::tempdir().unwrap();
        crate::test_support::bounded_child(
            "antigravity_sign_in::tests::bounded_credential_manager",
            fixture.path(),
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "run by a_bounded_build_reads_no_credential_manager_entry"]
    fn bounded_credential_manager() {
        let Some(fixture) = std::env::var_os(crate::test_support::HOMES) else {
            return;
        };
        let user = Path::new(&fixture);
        let home = in_the_credential_manager(user);
        assert!(matches!(
            read(&Place::of(&home, Some(user)), &[], || AN_HOUR_BEFORE).0,
            Saved::NotReadableHere(Unread::Keyring)
        ));
        assert_eq!(
            keyring_account(&home.join(TOKEN_FILE), None),
            Keyring::NotReadHere
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn the_keyring_is_not_readable_here() {
        let user = tempfile::tempdir().unwrap();
        let home = user.path().join(".gemini").join("antigravity-cli");
        assert!(matches!(
            read(&Place::of(&home, Some(user.path())), &[], || 0).0,
            Saved::NotReadableHere(Unread::Keyring)
        ));
    }

    /// With the keychain read, the default home without a token file reads
    /// the CLI's item, in go-keyring's form, and a home with one reads only
    /// its file. A sign-in check knows what the latest read found.
    #[cfg(unix)]
    #[test]
    fn the_default_home_reads_the_macos_keychain_when_turned_on() {
        use crate::keychain::tests::{holding, runs};
        use base64::Engine;
        let user = tempfile::tempdir().unwrap();
        let home = user.path().join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&home).unwrap();
        let tool = tempfile::tempdir().unwrap();
        let stored = format!(
            "go-keyring-base64:{}",
            base64::engine::general_purpose::STANDARD.encode(saved_json("consumer", EXPIRY))
        );
        let keychain = holding(tool.path(), Some(&stored));
        let place = Place::of(&home, Some(user.path())).with_keychain(Some(keychain.clone()));
        assert_eq!(keychain_account(&keychain), Keyring::Read(Account::NotRead));
        let (Saved::Valid(sign_in), Store::Keychain) = read(&place, &[], || AN_HOUR_BEFORE) else {
            panic!("not valid from the keychain");
        };
        assert!(sign_in.token.is(TOKEN));
        assert_eq!(
            keychain_account(&keychain),
            Keyring::Read(Account::of(Some(EMAIL)))
        );
        assert_eq!(runs(tool.path()), 1);

        std::fs::write(home.join(TOKEN_FILE), saved_json("consumer", EXPIRY)).unwrap();
        assert!(matches!(
            read(&place, &[], || AN_HOUR_BEFORE),
            (Saved::Valid(_), Store::TokenFile)
        ));
        assert_eq!(runs(tool.path()), 1);

        let profile = user.path().join("antigravity-acp");
        let place = Place::of(&profile, Some(user.path())).with_keychain(Some(keychain));
        assert!(matches!(read(&place, &[], || 0).0, Saved::Missing));
        assert_eq!(runs(tool.path()), 1);
    }

    #[test]
    fn a_keyring_entry_is_parsed_for_its_account_only_when_it_changed() {
        let json = saved_json("consumer", EXPIRY);
        let mark = KeyMark {
            written_ms: 7,
            length: json.len() as u64,
        };
        assert_eq!(
            entry(json.as_bytes(), 7, None),
            Keyring::Changed(mark, Account::of(Some(EMAIL)))
        );
        // Unchanged: nothing is parsed, so even a blob that is not a
        // sign-in reads as the same.
        let other = "x".repeat(json.len());
        assert_eq!(entry(other.as_bytes(), 7, Some(mark)), Keyring::Same(mark));
        // A renewal writes it again.
        assert!(matches!(
            entry(json.as_bytes(), 8, Some(mark)),
            Keyring::Changed(KeyMark { written_ms: 8, .. }, _)
        ));
        assert_eq!(entry(b"not json", 9, Some(mark)), Keyring::Unreadable);
        assert_eq!(entry(b"", 9, Some(mark)), Keyring::Absent);
        let large = vec![b' '; SAVED_MAX + 1];
        assert!(matches!(
            entry(&large, 9, None),
            Keyring::Changed(_, Account::NotRead)
        ));
    }

    #[test]
    fn a_token_is_expired_from_its_saved_expiry_on() {
        let (_dir, place) = profile(saved_json("consumer", EXPIRY).as_bytes());
        assert!(matches!(
            read(&place, &[], || EXPIRY_MS - 1).0,
            Saved::Valid(_)
        ));
        for now in [EXPIRY_MS, EXPIRY_MS + 1] {
            let Saved::Expired { account } = read(&place, &[], || now).0 else {
                panic!("not expired at {now}");
            };
            assert_eq!(Account::Named(account), Account::of(Some(EMAIL)));
        }
    }

    #[test]
    fn a_token_without_a_readable_expiry_is_unreadable_not_expired() {
        let without = format!(
            r#"{{"token":{{"access_token":"{TOKEN}"}},"auth_method":"consumer","id_token_email":"{EMAIL}"}}"#
        );
        let mut saved: Vec<String> = ["", "tomorrow", "0001-01-01T00:00:00Z"]
            .map(|expiry| saved_json("consumer", expiry))
            .into();
        saved.push(without);
        for json in saved {
            let (_dir, place) = profile(json.as_bytes());
            assert!(
                matches!(
                    read(&place, &[], || AN_HOUR_BEFORE).0,
                    Saved::Unreadable { .. }
                ),
                "{json}"
            );
        }
    }

    #[test]
    fn both_go_keyring_prefixes_are_decoded() {
        use base64::Engine;
        let json = saved_json("consumer", EXPIRY);
        let base64 = format!(
            "go-keyring-base64:{}",
            base64::engine::general_purpose::STANDARD.encode(&json)
        );
        let hex: String = json.bytes().map(|byte| format!("{byte:02x}")).collect();
        let hex = format!("go-keyring-encoded:{hex}");
        for stored in [base64, hex] {
            let Saved::Valid(sign_in) = parse(stored.as_bytes(), AN_HOUR_BEFORE) else {
                panic!("not decoded");
            };
            assert!(sign_in.token.is(TOKEN));
        }
        assert!(matches!(
            parse(b"go-keyring-base64:not base64!", AN_HOUR_BEFORE),
            Saved::Unreadable { .. }
        ));
        assert!(matches!(
            parse(b"go-keyring-encoded:abc", AN_HOUR_BEFORE),
            Saved::Unreadable { .. }
        ));
    }

    #[test]
    fn the_sign_in_kind_follows_the_method() {
        let kind = |method| match parse(saved_json(method, EXPIRY).as_bytes(), AN_HOUR_BEFORE) {
            Saved::Valid(sign_in) => Some(sign_in.kind),
            Saved::WithoutQuota { .. } => None,
            other => panic!("{other:?}"),
        };
        assert_eq!(kind("consumer"), Some(Kind::Personal));
        assert_eq!(kind("oauth-personal"), Some(Kind::Personal));
        assert_eq!(kind("business"), Some(Kind::Business));
        assert_eq!(kind("oauth-business"), Some(Kind::Business));
        assert_eq!(kind("gemini_api_key"), None);
        assert_eq!(kind("agent-platform"), None);
        assert_eq!(kind("a-future-method"), Some(Kind::Personal));
    }

    #[test]
    fn an_api_key_sign_in_without_a_token_has_no_quota() {
        let saved = parse(br#"{"auth_method":"gemini_api_key"}"#, 0);
        assert!(matches!(
            saved,
            Saved::WithoutQuota {
                account: Account::Unnamed
            }
        ));
    }

    #[test]
    fn a_sign_in_without_an_access_token_is_unreadable() {
        for json in [
            r#"{"auth_method":"consumer"}"#,
            r#"{"token":{"expiry":"2026-11-22T07:41:26Z"},"auth_method":"consumer"}"#,
            r#"{"token":{"access_token":"two words","expiry":"2026-11-22T07:41:26Z"}}"#,
            "not json",
        ] {
            assert!(
                matches!(parse(json.as_bytes(), 0), Saved::Unreadable { .. }),
                "{json}"
            );
        }
    }

    /// A parse error would quote the value in a message that is freed
    /// without being zeroed.
    #[test]
    fn a_token_that_is_no_object_is_read_without_an_error_that_quotes_it() {
        let json =
            format!(r#"{{"token":"{TOKEN}","auth_method":"consumer","id_token_email":"{EMAIL}"}}"#);
        assert!(serde_json::from_str::<Stored>(&json).is_ok());
        assert!(
            matches!(parse(json.as_bytes(), 0), Saved::Unreadable { account: Some(account) } if account == Account::of(Some(EMAIL))),
            "{json}"
        );
    }

    #[test]
    fn a_sign_in_with_quota_that_names_no_account_is_not_used() {
        let json = format!(
            r#"{{"token":{{"access_token":"{TOKEN}","expiry":"{EXPIRY}"}},"auth_method":"consumer"}}"#
        );
        for now in [AN_HOUR_BEFORE, EXPIRY_MS] {
            assert!(
                matches!(parse(json.as_bytes(), now), Saved::Unnamed),
                "{now}"
            );
        }
        let empty = saved_json("consumer", EXPIRY).replace(EMAIL, "");
        assert!(matches!(
            parse(empty.as_bytes(), AN_HOUR_BEFORE),
            Saved::Unnamed
        ));
    }

    #[test]
    fn a_missing_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let place = Place::of(dir.path(), None);
        assert!(matches!(read(&place, &[], || 0).0, Saved::Missing));
    }

    #[test]
    fn a_file_that_is_not_regular_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(TOKEN_FILE)).unwrap();
        assert!(matches!(
            read(&Place::of(dir.path(), None), &[], || 0).0,
            Saved::Unreadable { .. }
        ));
        #[cfg(unix)]
        {
            let elsewhere = tempfile::tempdir().unwrap();
            let target = elsewhere.path().join("saved");
            std::fs::write(&target, saved_json("consumer", EXPIRY)).unwrap();
            let linked = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(&target, linked.path().join(TOKEN_FILE)).unwrap();
            assert!(matches!(
                read(&Place::of(linked.path(), None), &[], || AN_HOUR_BEFORE).0,
                Saved::Unreadable { .. }
            ));
        }
    }

    #[test]
    fn a_file_larger_than_its_bound_is_unreadable() {
        let mut json = saved_json("consumer", EXPIRY).into_bytes();
        json.truncate(json.len() - 1);
        json.extend_from_slice(br#","padding":""#);
        json.resize(SAVED_MAX + 1 - 2, b'x');
        json.extend_from_slice(br#""}"#);
        assert_eq!(json.len(), SAVED_MAX + 1);
        let (_dir, place) = profile(&json);
        assert!(matches!(
            read(&place, &[], || AN_HOUR_BEFORE).0,
            Saved::Unreadable { .. }
        ));

        json.truncate(SAVED_MAX - 2);
        json.extend_from_slice(br#""}"#);
        let (_dir, place) = profile(&json);
        assert!(matches!(
            read(&place, &[], || AN_HOUR_BEFORE).0,
            Saved::Valid(_)
        ));
    }

    #[test]
    fn no_debug_output_holds_the_token_or_the_email() {
        let json = saved_json("consumer", EXPIRY);
        for now in [AN_HOUR_BEFORE, EXPIRY_MS] {
            let text = format!("{:?}", parse(json.as_bytes(), now));
            assert!(!text.contains(TOKEN) && !text.contains(EMAIL), "{text}");
            assert!(
                !text.contains(REFRESH) && !text.contains("example.invalid"),
                "{text}"
            );
        }
    }
}
