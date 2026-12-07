//! The saved sign-in of the Cursor CLI. The CLI keeps one per user, in a
//! place fixed by the platform, whichever home it runs with. Of the saved
//! JSON only the access token is read, and of the token only its expiry and
//! a hash of its subject ([`Claims`]): the refresh token is only seen to be
//! there.

use crate::account_usage::{Stamp, native_stamp, open_regular, regular_stamp, same_path};
use crate::http::{Bearer, Cancel};
use crate::keychain::{self, Item, Keychain};
use crate::secret::{Raw, Secret, file};
use crate::sign_in::Account;
use crate::token_usage::{self, Claims, Expiry, Unread, lenient, object};
use serde::Deserialize;
use serde::de::Visitor;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};

/// The largest saved file read. The CLI writes under 2 KiB.
pub(crate) const SAVED_MAX: usize = 64 * 1024;
const AUTH_FILE: &str = "auth.json";
/// The file beside `auth.json` that holds the tokens on Windows, encrypted
/// for the current user.
const PROTECTED_FILE: &str = "auth.dpapi";
/// What `auth.json` says once the tokens moved to a store.
const IN_SECRET_STORE: &str = "os-secret-store";

/// Where the Cursor CLI keeps one user's sign-in: the directory of its
/// `auth.json`, and the store it keeps its tokens in otherwise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    dir: PathBuf,
    store: Store,
    /// The macOS keychain, when TTAM reads it.
    keychain: Option<Keychain>,
}

/// The variable that names the folder the CLI keeps its sign-in's directory
/// in.
#[cfg(windows)]
pub(crate) const BASE_VARIABLE: &str = "APPDATA";
#[cfg(not(windows))]
pub(crate) const BASE_VARIABLE: &str = "XDG_CONFIG_HOME";
/// The variable that picks the CLI's store: `file` or `memory`.
const STORE_VARIABLE: &str = "AGENT_CLI_CREDENTIAL_STORE";
/// The variable that, set to `1`, points the CLI on Windows at the
/// Credential Manager.
const CREDENTIAL_MANAGER_VARIABLE: &str = "CURSOR_CLI_WINDOWS_CREDENTIAL_MANAGER";

/// What of the environment decides where the CLI keeps its sign-in, as this
/// process inherited it, which the CLI is taken to inherit too. Outside
/// tests only [`Environment::inherited`] makes one.
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct Environment {
    /// [`BASE_VARIABLE`].
    pub(crate) base: Option<OsString>,
    store: Option<OsString>,
    credential_manager: Option<OsString>,
    /// The CLI keeps its sign-in in the macOS Keychain where no variable
    /// picks another store.
    pub(crate) keychain: bool,
}

impl Environment {
    pub(crate) fn inherited() -> Self {
        Self {
            base: std::env::var_os(BASE_VARIABLE),
            store: std::env::var_os(STORE_VARIABLE),
            credential_manager: std::env::var_os(CREDENTIAL_MANAGER_VARIABLE),
            keychain: cfg!(target_os = "macos"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Platform {
    Windows,
    Unix,
}

const PLATFORM: Platform = if cfg!(windows) {
    Platform::Windows
} else {
    Platform::Unix
};

/// Where the CLI keeps its tokens, as its environment picks it. All but
/// [`Store::Memory`] and [`Store::Keychain`] read `auth.json` first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Store {
    /// `auth.json` alone.
    File,
    /// Only the CLI's own memory: nothing is saved.
    Memory,
    /// `auth.dpapi` beside `auth.json`, on Windows.
    Dpapi,
    /// The Windows Credential Manager, which is not read.
    CredentialManager,
    /// The Secret Service keyring on Linux, which is not read. The CLI uses
    /// it only when its environment has a session bus and a display, which
    /// TTAM cannot tell, so it is taken to.
    SecretService,
    /// The macOS keychain, read only when the user turns that on. The CLI
    /// then keeps no file.
    Keychain,
}

impl Store {
    fn of(platform: Platform, environment: &Environment) -> Self {
        let named =
            |value: &Option<OsString>, name: &str| value.as_deref() == Some(OsStr::new(name));
        match platform {
            _ if named(&environment.store, "file") => Self::File,
            _ if named(&environment.store, "memory") => Self::Memory,
            _ if environment.keychain => Self::Keychain,
            Platform::Windows if named(&environment.credential_manager, "1") => {
                Self::CredentialManager
            }
            Platform::Windows => Self::Dpapi,
            Platform::Unix => Self::SecretService,
        }
    }
}

impl Place {
    /// Where the CLI keeps the sign-in of the user whose home directory is
    /// `user_home`, in `environment`: `AppData\Roaming\Cursor` on Windows,
    /// `.config/cursor` elsewhere. `None` when [`BASE_VARIABLE`] names
    /// another folder, which the CLI then keeps it in: a credential is never
    /// looked for by a variable.
    pub(crate) fn of(user_home: &Path, environment: &Environment) -> Option<Self> {
        #[cfg(windows)]
        let (own, name) = (user_home.join("AppData").join("Roaming"), "Cursor");
        #[cfg(not(windows))]
        let (own, name) = (user_home.join(".config"), "cursor");
        if let Some(base) = environment.base.as_deref().filter(|base| !base.is_empty())
            && !same_dir(Path::new(base), &own)
        {
            return None;
        }
        Some(Self {
            dir: own.join(name),
            store: Store::of(PLATFORM, environment),
            keychain: None,
        })
    }

    /// The place, whose sign-in in the macOS keychain is read from
    /// `keychain`.
    pub(crate) fn with_keychain(self, keychain: Option<Keychain>) -> Self {
        Self { keychain, ..self }
    }

    /// The keychain its sign-in is read from, when it is kept in the macOS
    /// keychain and TTAM reads that.
    pub(crate) fn keychain(&self) -> Option<&Keychain> {
        self.keychain
            .as_ref()
            .filter(|_| self.store == Store::Keychain)
    }

    /// The place of the user whose home directory is `user_home`, where no
    /// variable moved it.
    #[cfg(test)]
    pub(crate) fn of_user(user_home: &Path) -> Self {
        Self::of(user_home, &Environment::default()).expect("no variable moves it")
    }

    /// [`Self::of_user`], with the CLI's tokens kept in `store`.
    #[cfg(test)]
    pub(crate) fn with_store(user_home: &Path, store: Store) -> Self {
        Self {
            store,
            ..Self::of_user(user_home)
        }
    }

    /// The files [`read`] may read.
    fn files(&self) -> impl Iterator<Item = PathBuf> + '_ {
        let names: &[&str] = match self.store {
            Store::Dpapi => &[AUTH_FILE, PROTECTED_FILE],
            Store::File | Store::CredentialManager | Store::SecretService => &[AUTH_FILE],
            Store::Memory | Store::Keychain => &[],
        };
        names.iter().map(|name| self.dir.join(name))
    }

    /// What tells that the saved sign-in may have changed.
    pub(crate) fn mark(&self) -> Mark {
        Mark(self.files().map(|path| native_stamp(&path)).collect())
    }

    /// Whether each saved file that is there still opens: one that is locked
    /// or being written does not.
    pub(crate) fn opens(&self) -> bool {
        self.files()
            .filter(|path| regular_stamp(path).is_some())
            .all(|path| open_regular(&path).is_ok_and(|file| file.is_some()))
    }
}

/// Whether two spellings name one directory, also through a link.
fn same_dir(left: &Path, right: &Path) -> bool {
    same_path(left, right)
        || matches!(
            (std::fs::canonicalize(left), std::fs::canonicalize(right)),
            (Ok(left), Ok(right)) if left == right
        )
}

/// The stamp of each file the sign-in may be saved in.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Mark(Vec<Option<Stamp>>);

impl Mark {
    pub(crate) fn length(&self) -> u64 {
        self.0
            .iter()
            .flatten()
            .map(|stamp| stamp.length)
            .max()
            .unwrap_or(0)
    }
}

/// What a user's saved Cursor sign-in says.
pub type Saved = token_usage::Saved<()>;

/// A sign-in whose token can be used now. Its account is a hash of the
/// token's subject.
pub type SignIn = token_usage::SignIn<()>;

/// The sign-in saved in `place`, as of the time `clock` gives once it was
/// read, read in the CLI's own order (docs/design.md): a credential in
/// `auth.json`, then a sign-out that file records, then the store the CLI
/// keeps its tokens in. A store that is not read here is never stood in for
/// by another one. `cancel` stops a read of the keychain.
pub fn read(place: &Place, cancel: Cancel<'_>, clock: impl FnOnce() -> u64) -> Saved {
    if let Some(keychain) = place.keychain() {
        return from_keychain(keychain, cancel, clock);
    }
    match place.store {
        Store::Memory => return Saved::NotReadableHere(Unread::Elsewhere),
        Store::Keychain => return Saved::NotReadableHere(Unread::Keyring),
        Store::File | Store::Dpapi | Store::CredentialManager | Store::SecretService => {}
    }
    let marked = match file(&place.dir.join(AUTH_FILE), SAVED_MAX) {
        Raw::Found(secret) => match stored(secret.bytes()) {
            Some(Stored::Credential(token)) => return credential(token, clock()),
            Some(Stored::SignedOut) => return Saved::SignedOut,
            Some(Stored::Nothing { marked }) => marked,
            None => return Saved::Unreadable { account: None },
        },
        Raw::Missing => false,
        raw => return unread(raw),
    };
    match place.store {
        Store::File => Saved::Missing,
        Store::Dpapi => protected(place, marked, clock),
        Store::CredentialManager | Store::SecretService | Store::Keychain => {
            Saved::NotReadableHere(Unread::Keyring)
        }
        Store::Memory => Saved::NotReadableHere(Unread::Elsewhere),
    }
}

/// The access token the CLI keeps in the macOS keychain. An API key in
/// its place is not read. What it says of its account is noted for the
/// sign-in checks, unless the read was stopped.
fn from_keychain(keychain: &Keychain, cancel: Cancel<'_>, clock: impl FnOnce() -> u64) -> Saved {
    let item = Item::cursor();
    let saved = match keychain.read(&item, SAVED_MAX, cancel) {
        keychain::Read::Found(secret) => {
            match std::str::from_utf8(secret.bytes()).ok().and_then(Jwt::of) {
                Some(jwt) => jwt.saved(clock()),
                None => Saved::Unreadable { account: None },
            }
        }
        keychain::Read::NotFound => Saved::NotReadableHere(Unread::NotInKeychain),
        keychain::Read::Withheld => Saved::NotReadableHere(Unread::Withheld),
    };
    if !crate::http::cancelled(cancel) {
        keychain.found(&item, saved.account());
    }
    saved
}

/// What a sign-in check reads of `place`: the account its token names.
/// `None` when that cannot be told now. Of the keychain, what the usage
/// worker's latest read found: a check starts no program.
pub(crate) fn account(place: &Place) -> Option<Account> {
    match place.keychain() {
        Some(keychain) => Some(keychain.account(&Item::cursor())),
        None => read(place, &[], || 0).account(),
    }
}

/// A file that is there and was not read whole.
fn unread(raw: Raw) -> Saved {
    Saved::Unreadable {
        account: matches!(raw, Raw::NotRead).then_some(Account::NotRead),
    }
}

/// A credential the CLI signs in with, by its access token if it has one.
fn credential(token: Option<Jwt>, now_ms: u64) -> Saved {
    match token {
        Some(jwt) => jwt.saved(now_ms),
        None => Saved::WithoutQuota {
            account: Account::Unnamed,
        },
    }
}

/// `auth.dpapi`, which holds the JSON `auth.json` would, encrypted for the
/// current user. `marked`: `auth.json` says the tokens moved to a store, so
/// without this file they are in one that is not read, such as the
/// Credential Manager of a CLI whose environment differs from TTAM's.
fn protected(place: &Place, marked: bool, clock: impl FnOnce() -> u64) -> Saved {
    match file(&place.dir.join(PROTECTED_FILE), SAVED_MAX) {
        Raw::Found(secret) => {
            match unprotected(secret.bytes()).and_then(|json| stored(json.bytes())) {
                Some(Stored::Credential(token)) => credential(token, clock()),
                Some(Stored::SignedOut | Stored::Nothing { .. }) => Saved::Missing,
                None => Saved::Unreadable { account: None },
            }
        }
        Raw::Missing if marked => Saved::NotReadableHere(Unread::Elsewhere),
        Raw::Missing => Saved::Missing,
        raw => unread(raw),
    }
}

/// The JSON of `auth.dpapi`, decrypted for the current user.
#[cfg(not(windows))]
fn unprotected(_: &[u8]) -> Option<Secret> {
    None
}

/// The JSON of `auth.dpapi`, decrypted for the current user.
#[cfg(windows)]
fn unprotected(bytes: &[u8]) -> Option<Secret> {
    #[derive(Deserialize)]
    struct Protected {
        #[serde(default, deserialize_with = "lenient")]
        version: Option<u64>,
        #[serde(default, deserialize_with = "lenient")]
        dpapi: Option<String>,
    }
    let protected: Protected = object(bytes)?;
    let encoded = protected.dpapi.filter(|_| protected.version == Some(1))?;
    let blob = Secret::decoded(
        &base64::engine::general_purpose::STANDARD,
        encoded.as_bytes(),
    )?;
    dpapi::unprotect(blob.bytes())
}

#[cfg(windows)]
mod dpapi {
    use super::{SAVED_MAX, Secret};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };
    use zeroize::Zeroize;

    /// `blob` decrypted for the current user, with no entropy, as the CLI
    /// encrypts it. `None` when the platform refuses, for example for a blob
    /// of another user.
    pub(super) fn unprotect(blob: &[u8]) -> Option<Secret> {
        let input = CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(blob.len()).ok()?,
            pbData: blob.as_ptr().cast_mut(),
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: `input` points to `blob`, which outlives the call and is
        // only read; every optional pointer is null; `output` is a valid out
        // pointer.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 || output.pbData.is_null() {
            return None;
        }
        // SAFETY: on success `output` holds one LocalAlloc allocation of
        // `cbData` bytes, writable and owned by the caller until LocalFree.
        unsafe {
            let bytes = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
            let secret = (bytes.len() <= SAVED_MAX).then(|| Secret::copy_of(bytes));
            bytes.zeroize();
            LocalFree(output.pbData.cast());
            secret
        }
    }

    /// `data` encrypted for the current user, as the CLI writes it.
    #[cfg(test)]
    pub(crate) fn protect(data: &[u8]) -> Vec<u8> {
        use windows_sys::Win32::Security::Cryptography::CryptProtectData;
        let input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr().cast_mut(),
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: as in `unprotect`.
        unsafe {
            assert_ne!(
                CryptProtectData(
                    &input,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                ),
                0
            );
            let blob = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            LocalFree(output.pbData.cast());
            blob
        }
    }
}

/// What a saved JSON holds, as the CLI decides it.
enum Stored {
    /// A credential: an access token, a refresh token, an API key or
    /// Bedrock keys. With the access token, when there is one.
    Credential(Option<Jwt>),
    SignedOut,
    /// No credential. `marked` when the file says the tokens moved to a
    /// store.
    Nothing {
        marked: bool,
    },
}

fn stored(bytes: &[u8]) -> Option<Stored> {
    // Of every credential but the access token only whether it is there is
    // seen, and everything else is skipped unparsed.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Json {
        #[serde(default)]
        access_token: Token,
        #[serde(default)]
        refresh_token: Field,
        #[serde(default)]
        api_key: Field,
        #[serde(default)]
        bedrock_credentials: Bedrock,
        #[serde(default, deserialize_with = "lenient")]
        stored_in: Option<String>,
        #[serde(default, deserialize_with = "lenient")]
        signed_out: Option<bool>,
    }
    let json: Json = object(bytes)?;
    Some(if let Token(Some(jwt)) = json.access_token {
        Stored::Credential(Some(jwt))
    } else if json.refresh_token == Field::Filled
        || json.api_key == Field::Filled
        || json.bedrock_credentials.0
    {
        Stored::Credential(None)
    } else if json.signed_out == Some(true) {
        Stored::SignedOut
    } else {
        Stored::Nothing {
            marked: json.stored_in.as_deref() == Some(IN_SECRET_STORE),
        }
    })
}

/// An access token and what its claims say.
struct Jwt {
    token: Bearer,
    /// `None`: the claims hold no usable `exp`.
    expires_at_ms: Option<u64>,
    /// `Named` or `Unnamed`.
    account: Account,
}

impl Jwt {
    /// Expired only by a time the token names: without one it is damaged.
    fn saved(self, now_ms: u64) -> Saved {
        let Some(expires_at_ms) = self.expires_at_ms else {
            return Saved::Unreadable {
                account: Some(self.account),
            };
        };
        let Account::Named(account) = self.account else {
            return Saved::Unnamed;
        };
        if expires_at_ms > now_ms {
            Saved::Valid(SignIn {
                token: self.token,
                expires_at_ms,
                kind: (),
                account,
            })
        } else {
            Saved::Expired { account }
        }
    }

    /// `None` unless `token` is visible ASCII and a JWT.
    fn of(token: &str) -> Option<Self> {
        let claims = Claims::of(token)?;
        Some(Self {
            token: Bearer::copy_from(token)?,
            expires_at_ms: match claims.expiry {
                Expiry::At(expires_at_ms) => Some(expires_at_ms),
                Expiry::Missing | Expiry::Unusable => None,
            },
            account: claims.subject,
        })
    }
}

/// The access token, read straight from the zeroed buffer it was read into.
/// Empty or null is none.
#[derive(Default)]
struct Token(Option<Jwt>);

impl<'de> Deserialize<'de> for Token {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TokenVisitor;
        impl<'de> Visitor<'de> for TokenVisitor {
            type Value = Token;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an access token")
            }
            fn visit_borrowed_str<E: serde::de::Error>(self, value: &'de str) -> Result<Token, E> {
                if value.is_empty() {
                    return Ok(Token(None));
                }
                Jwt::of(value)
                    .map(|jwt| Token(Some(jwt)))
                    .ok_or_else(|| E::custom("the access token is not a JWT"))
            }
            // A string with a JSON escape reaches here unescaped in the
            // parser's own buffer, which is freed without being zeroed. No
            // JWT holds one, so such a token is not used.
            fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Token, E> {
                Err(E::custom("the access token holds a JSON escape"))
            }
            fn visit_unit<E>(self) -> Result<Token, E> {
                Ok(Token(None))
            }
            fn visit_none<E>(self) -> Result<Token, E> {
                Ok(Token(None))
            }
        }
        deserializer.deserialize_any(TokenVisitor)
    }
}

/// What a credential field holds, which is all that is seen of it.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Field {
    #[default]
    NoString,
    Empty,
    Filled,
}

impl<'de> Deserialize<'de> for Field {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Skipped as raw JSON: a string read as one would be unescaped into
        // the parser's own buffer, which is freed without being zeroed.
        let raw = <&serde_json::value::RawValue>::deserialize(deserializer)?.get();
        Ok(match raw.len() {
            _ if !raw.starts_with('"') => Self::NoString,
            2 => Self::Empty,
            _ => Self::Filled,
        })
    }
}

/// Whether `bedrockCredentials` is a credential, as the CLI decides it: an
/// object whose `accessKey` and `secretKey` are both strings, not both
/// empty.
#[derive(Default)]
struct Bedrock(bool);

impl<'de> Deserialize<'de> for Bedrock {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Keys {
            #[serde(default)]
            access_key: Field,
            #[serde(default)]
            secret_key: Field,
        }
        let raw = <&serde_json::value::RawValue>::deserialize(deserializer)?.get();
        if !raw.starts_with('{') {
            return Ok(Self(false));
        }
        let keys: Keys = serde_json::from_str(raw).map_err(serde::de::Error::custom)?;
        let key = |field| field != Field::NoString;
        Ok(Self(
            key(keys.access_key)
                && key(keys.secret_key)
                && (keys.access_key == Field::Filled || keys.secret_key == Field::Filled),
        ))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use base64::Engine;

    pub(crate) use crate::token_usage::tests::jwt;
    use crate::token_usage::tests::{SIGNATURE, url};

    pub(crate) const SUBJECT: &str = "synthetic|user_0001";
    const REFRESH: &str = "synthetic-refresh-0001";
    /// In 2096, so a reader that asks the clock sees it valid.
    pub(crate) const EXPIRY_S: u64 = 4_000_000_000;
    const EXPIRY_MS: u64 = EXPIRY_S * 1000;
    pub(crate) const BEFORE: u64 = EXPIRY_MS - 3_600_000;

    /// A token of `subject` that expires at `exp`, in seconds.
    pub(crate) fn token_of(subject: &str, exp: u64) -> String {
        jwt(&format!(
            r#"{{"sub":"{subject}","time":"1790000000","randomness":"rnd-7c1e","exp":{exp},"iss":"https://synthetic.invalid","scope":"openid profile","aud":"https://synthetic.invalid","type":"session"}}"#
        ))
    }

    pub(crate) fn token() -> String {
        token_of(SUBJECT, EXPIRY_S)
    }

    pub(crate) fn plain(token: &str) -> String {
        format!(r#"{{"accessToken":"{token}","refreshToken":"{REFRESH}"}}"#)
    }

    /// A user home with the CLI's directory, the directory, and its place.
    pub(crate) fn user() -> (tempfile::TempDir, PathBuf, Place) {
        let home = tempfile::tempdir().unwrap();
        let place = Place::of_user(home.path());
        std::fs::create_dir_all(&place.dir).unwrap();
        let dir = place.dir.clone();
        (home, dir, place)
    }

    pub(crate) fn saved_plain(json: &str) -> (tempfile::TempDir, Place) {
        let (home, dir, place) = user();
        std::fs::write(dir.join(AUTH_FILE), json).unwrap();
        (home, place)
    }

    /// The CLI's `auth.json` of the user whose home directory is `user`.
    pub(crate) fn auth_file(user: &Path) -> PathBuf {
        Place::of_user(user).dir.join(AUTH_FILE)
    }

    fn named() -> crate::sign_in::AccountId {
        let Account::Named(id) = Account::of(Some(SUBJECT)) else {
            unreachable!("a subject names its account");
        };
        id
    }

    #[test]
    fn the_place_is_the_clis_own_per_platform() {
        let place = Place::of_user(Path::new("/synthetic/user"));
        #[cfg(windows)]
        assert_eq!(
            place.dir,
            Path::new("/synthetic/user/AppData/Roaming/Cursor")
        );
        #[cfg(not(windows))]
        assert_eq!(place.dir, Path::new("/synthetic/user/.config/cursor"));
    }

    #[test]
    fn the_store_is_the_one_the_cli_picks() {
        let environment = |store: Option<&str>, credential_manager: Option<&str>| Environment {
            base: None,
            store: store.map(OsString::from),
            credential_manager: credential_manager.map(OsString::from),
            keychain: false,
        };
        let keychain = |store: Option<&str>| Environment {
            keychain: true,
            ..environment(store, None)
        };
        let cases = [
            (Platform::Windows, None, None, Store::Dpapi),
            (Platform::Windows, None, Some("1"), Store::CredentialManager),
            (Platform::Windows, None, Some("true"), Store::Dpapi),
            (Platform::Windows, None, Some(""), Store::Dpapi),
            (Platform::Windows, Some("file"), Some("1"), Store::File),
            (Platform::Windows, Some("memory"), None, Store::Memory),
            (Platform::Windows, Some("default"), None, Store::Dpapi),
            (Platform::Unix, None, None, Store::SecretService),
            (Platform::Unix, None, Some("1"), Store::SecretService),
            (Platform::Unix, Some("file"), None, Store::File),
            (Platform::Unix, Some("memory"), None, Store::Memory),
        ];
        for (platform, store, credential_manager, expected) in cases {
            assert_eq!(
                Store::of(platform, &environment(store, credential_manager)),
                expected,
                "{platform:?} {store:?} {credential_manager:?}"
            );
        }
        let on_macos = [
            (None, Store::Keychain),
            (Some("default"), Store::Keychain),
            (Some("file"), Store::File),
            (Some("memory"), Store::Memory),
        ];
        for (store, expected) in on_macos {
            assert_eq!(Store::of(PLATFORM, &keychain(store)), expected, "{store:?}");
        }
    }

    const MARKER: &str = r#"{"storedIn":"os-secret-store"}"#;
    const SIGNED_OUT: &str = r#"{"signedOut":true}"#;

    /// A user home whose CLI keeps its tokens in `store`, with `auth.json`
    /// and `auth.dpapi` saved as given. An `auth.dpapi` of `{` is damaged,
    /// so a reader that reads it says so.
    fn saved_in(
        store: Store,
        auth: Option<&str>,
        protected: Option<&str>,
    ) -> (tempfile::TempDir, Place) {
        let home = tempfile::tempdir().unwrap();
        let place = Place::with_store(home.path(), store);
        std::fs::create_dir_all(&place.dir).unwrap();
        for (name, content) in [(AUTH_FILE, auth), (PROTECTED_FILE, protected)] {
            if let Some(content) = content {
                std::fs::write(place.dir.join(name), content).unwrap();
            }
        }
        (home, place)
    }

    fn kind(saved: &Saved) -> &'static str {
        match saved {
            Saved::Valid(_) => "valid",
            Saved::Expired { .. } => "expired",
            Saved::Unnamed => "unnamed",
            Saved::WithoutQuota { .. } => "without token",
            Saved::Missing => "missing",
            Saved::SignedOut => "signed out",
            Saved::NotReadableHere(_) => "not read here",
            Saved::Unreadable { .. } => "unreadable",
        }
    }

    /// The CLI's own order (docs/design.md): a credential in `auth.json`,
    /// then a sign-out it records there, then the store. A store TTAM does
    /// not read is never stood in for by another one.
    #[test]
    fn each_store_is_read_in_the_clis_own_order() {
        let valid = plain(&token());
        let damaged = Some("{");
        let cases: &[(Store, Option<&str>, Option<&str>, &str)] = &[
            (Store::File, Some(&valid), damaged, "valid"),
            (Store::File, None, damaged, "missing"),
            (Store::File, Some(MARKER), damaged, "missing"),
            (Store::File, Some(SIGNED_OUT), damaged, "signed out"),
            (Store::Dpapi, Some(&valid), damaged, "valid"),
            (Store::Dpapi, None, None, "missing"),
            (Store::Dpapi, Some("{}"), None, "missing"),
            (Store::Dpapi, Some(MARKER), None, "not read here"),
            (Store::Dpapi, None, damaged, "unreadable"),
            (Store::Dpapi, Some(MARKER), damaged, "unreadable"),
            (Store::Dpapi, Some(SIGNED_OUT), damaged, "signed out"),
            (Store::CredentialManager, Some(&valid), damaged, "valid"),
            (Store::CredentialManager, None, damaged, "not read here"),
            (
                Store::CredentialManager,
                Some(MARKER),
                damaged,
                "not read here",
            ),
            (
                Store::CredentialManager,
                Some(SIGNED_OUT),
                damaged,
                "signed out",
            ),
            (Store::SecretService, Some(&valid), damaged, "valid"),
            (Store::SecretService, None, None, "not read here"),
            (Store::SecretService, Some("{}"), None, "not read here"),
            (Store::SecretService, Some(MARKER), damaged, "not read here"),
            (Store::SecretService, Some(SIGNED_OUT), None, "signed out"),
            (Store::Memory, Some(&valid), damaged, "not read here"),
            (Store::Memory, None, None, "not read here"),
            (Store::Keychain, Some(&valid), damaged, "not read here"),
        ];
        for &(store, auth, protected, expected) in cases {
            let (_home, place) = saved_in(store, auth, protected);
            let saved = read(&place, &[], || BEFORE);
            assert_eq!(kind(&saved), expected, "{store:?} {auth:?} {protected:?}");
            let reads = |name| crate::secret::tests::reads_under(&place.dir.join(name));
            if store != Store::Dpapi {
                assert_eq!(reads(PROTECTED_FILE), 0, "{store:?} {auth:?}");
            }
            if matches!(store, Store::Memory | Store::Keychain) {
                assert_eq!(reads(AUTH_FILE), 0, "{store:?}");
            }
        }
    }

    /// The case an older `auth.dpapi` would hide: the CLI uses the
    /// Credential Manager, so the file it left behind is never read.
    #[cfg(windows)]
    #[test]
    fn a_protected_file_the_cli_no_longer_uses_is_not_read() {
        let (_home, place) = saved_in(
            Store::CredentialManager,
            Some(MARKER),
            Some(&protected_file(&plain(&token()))),
        );
        assert!(matches!(
            read(&place, &[], || BEFORE),
            Saved::NotReadableHere(Unread::Keyring)
        ));
        assert_eq!(account(&place), Some(Account::NotRead));
        assert_eq!(
            crate::secret::tests::reads_under(&place.dir.join(PROTECTED_FILE)),
            0
        );
    }

    /// The CLI takes Bedrock keys for a sign-in when both are strings and
    /// one is not empty. Only that is seen of them.
    #[test]
    fn bedrock_keys_are_a_sign_in_without_an_access_token() {
        let keys = |access: &str, secret: &str| {
            format!(
                r#"{{"bedrockCredentials":{{"accessKey":{access},"secretKey":{secret},"sessionToken":"synthetic-session"}}}}"#
            )
        };
        let escaped = format!(r#""synthetic{}u002daccess""#, '\\');
        let cases = [
            (keys(r#""synthetic-access""#, r#""synthetic-secret""#), true),
            (keys(r#""""#, r#""synthetic-secret""#), true),
            (keys(&escaped, r#""""#), true),
            (keys(r#""""#, r#""""#), false),
            (keys(r#""synthetic-access""#, "7"), false),
            (keys("null", r#""synthetic-secret""#), false),
            (
                r#"{"bedrockCredentials":{"accessKey":"synthetic-access"}}"#.into(),
                false,
            ),
            (r#"{"bedrockCredentials":"synthetic-access"}"#.into(), false),
            (
                r#"{"bedrockCredentials":["synthetic-access"]}"#.into(),
                false,
            ),
        ];
        for (json, credential) in cases {
            for store in [
                Store::File,
                Store::Dpapi,
                Store::CredentialManager,
                Store::SecretService,
            ] {
                let (_home, place) = saved_in(store, Some(&json), Some("{"));
                let saved = read(&place, &[], || BEFORE);
                let shown = format!("{saved:?}");
                let case = format!("{store:?} {json}: {shown}");
                assert_eq!(
                    matches!(
                        saved,
                        Saved::WithoutQuota {
                            account: Account::Unnamed
                        }
                    ),
                    credential,
                    "{case}"
                );
                for value in ["synthetic", "access", "secret", "session"] {
                    assert!(!shown.contains(value), "{case}");
                }
            }
        }
    }

    /// On macOS the CLI keeps its sign-in in the Keychain, and a file
    /// beside it is not the CLI's.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_sign_in_in_the_macos_keychain_is_not_read() {
        let (home, dir, _) = user();
        std::fs::write(dir.join(AUTH_FILE), plain(&token())).unwrap();
        let environment = Environment {
            base: None,
            store: None,
            ..Environment::inherited()
        };
        let place = Place::of(home.path(), &environment).unwrap();
        assert!(matches!(
            read(&place, &[], || BEFORE),
            Saved::NotReadableHere(Unread::Keyring)
        ));
        assert_eq!(crate::secret::tests::reads_under(&dir), 0);
    }

    /// With the keychain read, the access token there is the sign-in, and
    /// a check sees the account the latest read found without starting the
    /// tool.
    #[cfg(unix)]
    #[test]
    fn a_sign_in_in_the_macos_keychain_is_read_when_turned_on() {
        use crate::keychain::tests::{holding, runs};
        let (_home, dir, _) = user();
        // A file beside it is not the CLI's.
        std::fs::write(
            dir.join(AUTH_FILE),
            plain(&token_of("someone-else", EXPIRY_S)),
        )
        .unwrap();
        let tool = tempfile::tempdir().unwrap();
        let place = Place::with_store(_home.path(), Store::Keychain)
            .with_keychain(Some(holding(tool.path(), Some(&token()))));
        assert_eq!(account(&place), Some(Account::NotRead));
        assert_eq!(runs(tool.path()), 0);
        let Saved::Valid(sign_in) = read(&place, &[], || BEFORE) else {
            panic!("not valid");
        };
        assert!(sign_in.token.is(&token()));
        assert_eq!(sign_in.account, named());
        assert_eq!(account(&place), Some(Account::Named(named())));
        assert_eq!(runs(tool.path()), 1);
        assert_eq!(crate::secret::tests::reads_under(&dir), 0);

        // Not proof that none is saved.
        let missing = tempfile::tempdir().unwrap();
        let place = place.with_keychain(Some(holding(missing.path(), None)));
        assert!(matches!(
            read(&place, &[], || BEFORE),
            Saved::NotReadableHere(Unread::NotInKeychain)
        ));
        assert_eq!(account(&place), Some(Account::NotRead));

        let damaged = tempfile::tempdir().unwrap();
        let place = place.with_keychain(Some(holding(damaged.path(), Some("not a token"))));
        assert!(matches!(
            read(&place, &[], || BEFORE),
            Saved::Unreadable { account: None }
        ));
        // Read again by a query, the one thing that reads the item.
        assert_eq!(account(&place), Some(Account::NotRead));
    }

    #[test]
    fn a_plain_file_with_a_token_reads_as_a_valid_sign_in() {
        let (_home, place) = saved_plain(&plain(&token()));
        let Saved::Valid(sign_in) = read(&place, &[], || BEFORE) else {
            panic!("not valid");
        };
        assert!(sign_in.token.is(&token()));
        assert_eq!(sign_in.expires_at_ms, EXPIRY_MS);
        assert_eq!(sign_in.account, named());
        assert_eq!(account(&place), Some(Account::Named(named())));
    }

    /// The JSON of `auth.dpapi` for `json`, as the CLI writes it.
    #[cfg(windows)]
    fn protected_file(json: &str) -> String {
        let blob = dpapi::protect(json.as_bytes());
        let encoded = base64::engine::general_purpose::STANDARD.encode(blob);
        format!(r#"{{"version":1,"dpapi":"{encoded}"}}"#)
    }

    /// Save `json` as the CLI does on Windows: in `auth.dpapi`, behind the
    /// marker in `auth.json`.
    #[cfg(windows)]
    fn save_protected(place: &Place, json: &str) {
        std::fs::write(
            place.dir.join(AUTH_FILE),
            r#"{"storedIn":"os-secret-store"}"#,
        )
        .unwrap();
        std::fs::write(place.dir.join(PROTECTED_FILE), protected_file(json)).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn the_marker_file_and_a_protected_file_read_as_a_valid_sign_in() {
        let (_home, dir, place) = user();
        let json = format!(
            r#"{{"accessToken":"{}","refreshToken":"{REFRESH}","dpopKey":"synthetic"}}"#,
            token()
        );
        save_protected(&place, &json);
        let Saved::Valid(sign_in) = read(&place, &[], || BEFORE) else {
            panic!("not valid");
        };
        assert!(sign_in.token.is(&token()));
        assert_eq!(sign_in.account, named());

        // The CLI reads the protected file without the marker too.
        std::fs::remove_file(dir.join(AUTH_FILE)).unwrap();
        assert!(matches!(read(&place, &[], || BEFORE), Saved::Valid(_)));
    }

    #[cfg(windows)]
    #[test]
    fn a_protected_file_that_does_not_decrypt_is_unreadable() {
        let (_home, dir, place) = user();
        std::fs::write(dir.join(AUTH_FILE), r#"{"storedIn":"os-secret-store"}"#).unwrap();
        let file = protected_file(&plain(&token()));
        let cases = [
            r#"{"version":1,"dpapi":"c3ludGhldGlj"}"#.to_string(),
            r#"{"version":2,"dpapi":"c3ludGhldGlj"}"#.to_string(),
            r#"{"version":1,"dpapi":"not base64!"}"#.to_string(),
            file.replace(r#""version":1"#, r#""version":"1""#),
            "{".to_string(),
        ];
        for case in cases {
            std::fs::write(dir.join(PROTECTED_FILE), &case).unwrap();
            assert!(
                matches!(
                    read(&place, &[], || BEFORE),
                    Saved::Unreadable { account: None }
                ),
                "{case}"
            );
            assert_eq!(account(&place), None, "{case}");
        }
    }

    #[test]
    fn a_marker_without_a_protected_file_is_a_store_not_read_here() {
        let (_home, place) = saved_plain(r#"{"storedIn":"os-secret-store"}"#);
        assert!(matches!(
            read(&place, &[], || BEFORE),
            Saved::NotReadableHere(_)
        ));
        assert_eq!(account(&place), Some(Account::NotRead));
    }

    #[test]
    fn tokens_in_the_plain_file_come_before_the_store() {
        let (_home, dir, place) = user();
        std::fs::write(dir.join(AUTH_FILE), plain(&token())).unwrap();
        std::fs::write(dir.join(PROTECTED_FILE), "{").unwrap();
        assert!(matches!(read(&place, &[], || BEFORE), Saved::Valid(_)));
    }

    #[test]
    fn a_file_without_a_credential_holds_no_sign_in() {
        for json in [
            None,
            Some(r#"{"dpopKey":"synthetic","accessToken":""}"#),
            Some(r#"{"refreshToken":"","apiKey":7,"accessToken":null}"#),
        ] {
            let (_home, place) = saved_in(Store::File, json, None);
            assert!(
                matches!(read(&place, &[], || BEFORE), Saved::Missing),
                "{json:?}"
            );
            assert_eq!(account(&place), Some(Account::Absent), "{json:?}");
        }
        let (_home, place) = saved_in(Store::File, Some(SIGNED_OUT), None);
        assert!(matches!(read(&place, &[], || BEFORE), Saved::SignedOut));
        assert_eq!(account(&place), Some(Account::Absent));
        // Without the directory.
        let home = tempfile::tempdir().unwrap();
        let place = Place::with_store(home.path(), Store::File);
        assert!(matches!(read(&place, &[], || BEFORE), Saved::Missing));
    }

    #[test]
    fn a_sign_in_without_an_access_token_has_no_plan_usage_to_ask() {
        for json in [
            format!(r#"{{"refreshToken":"{REFRESH}"}}"#),
            // A hyphen written as a JSON escape.
            format!(r#"{{"refreshToken":"synthetic{}u002drefresh"}}"#, '\\'),
            r#"{"apiKey":"synthetic-key"}"#.to_string(),
            r#"{"accessToken":null,"apiKey":"synthetic-key"}"#.to_string(),
        ] {
            let (_home, place) = saved_plain(&json);
            assert!(
                matches!(
                    read(&place, &[], || BEFORE),
                    Saved::WithoutQuota {
                        account: Account::Unnamed
                    }
                ),
                "{json}"
            );
        }
    }

    #[test]
    fn a_token_is_expired_from_its_expiry_on() {
        let (_home, place) = saved_plain(&plain(&token()));
        assert!(matches!(
            read(&place, &[], || EXPIRY_MS - 1),
            Saved::Valid(_)
        ));
        for now in [EXPIRY_MS, EXPIRY_MS + 1] {
            let Saved::Expired { account } = read(&place, &[], || now) else {
                panic!("not expired at {now}");
            };
            assert_eq!(account, named());
        }
    }

    #[test]
    fn a_token_without_a_usable_expiry_is_damaged_not_expired() {
        for claims in [
            format!(r#"{{"sub":"{SUBJECT}"}}"#),
            format!(r#"{{"sub":"{SUBJECT}","exp":"{EXPIRY_S}"}}"#),
            format!(r#"{{"sub":"{SUBJECT}","exp":null}}"#),
            format!(r#"{{"sub":"{SUBJECT}","exp":1e300}}"#),
        ] {
            let (_home, place) = saved_plain(&plain(&jwt(&claims)));
            let saved = read(&place, &[], || BEFORE);
            assert!(
                matches!(saved, Saved::Unreadable { account: Some(account) } if account == Account::Named(named())),
                "{claims}: {saved:?}"
            );
        }
    }

    #[test]
    fn a_token_whose_own_expiry_is_not_after_the_epoch_has_expired() {
        for exp in ["0", "-1"] {
            let claims = format!(r#"{{"sub":"{SUBJECT}","exp":{exp}}}"#);
            let (_home, place) = saved_plain(&plain(&jwt(&claims)));
            let saved = read(&place, &[], || BEFORE);
            assert!(
                matches!(saved, Saved::Expired { account } if account == named()),
                "{claims}: {saved:?}"
            );
        }
    }

    #[test]
    fn a_fractional_expiry_and_a_padded_payload_are_read() {
        let claims = format!(r#"{{"sub":"{SUBJECT}","exp":{EXPIRY_S}.5}}"#);
        let padded = base64::engine::general_purpose::URL_SAFE.encode(&claims);
        let token = format!("{}.{padded}.{SIGNATURE}", url("{}"));
        let (_home, place) = saved_plain(&plain(&token));
        let Saved::Valid(sign_in) = read(&place, &[], || BEFORE) else {
            panic!("not valid");
        };
        assert_eq!(sign_in.expires_at_ms, EXPIRY_MS + 500);
    }

    #[test]
    fn a_token_whose_subject_is_not_a_string_names_no_account() {
        for sub in ["42", r#"{"id":"synthetic"}"#, "[1]", "null", r#""""#] {
            let claims = format!(r#"{{"sub":{sub},"exp":{EXPIRY_S}}}"#);
            let (_home, place) = saved_plain(&plain(&jwt(&claims)));
            assert!(
                matches!(read(&place, &[], || BEFORE), Saved::Unnamed),
                "{sub}"
            );
            assert_eq!(account(&place), Some(Account::Unnamed), "{sub}");
        }
        let (_home, place) = saved_plain(&plain(&jwt(&format!(r#"{{"exp":{EXPIRY_S}}}"#))));
        assert!(matches!(read(&place, &[], || BEFORE), Saved::Unnamed));
    }

    #[test]
    fn a_token_that_is_not_a_jwt_is_unreadable() {
        for token in [
            "opaque-synthetic-token".to_string(),
            format!("{}.not*base64.{SIGNATURE}", url("{}")),
            format!("{}.{}.{SIGNATURE}", url("{}"), url("[1,2]")),
            format!("{}.{}.{SIGNATURE}", url("{}"), url("not json")),
            "two words".to_string(),
        ] {
            let (_home, place) = saved_plain(&plain(&token));
            assert!(
                matches!(
                    read(&place, &[], || BEFORE),
                    Saved::Unreadable { account: None }
                ),
                "{token}"
            );
        }
        // The token's first dot, written as a JSON escape.
        let escaped = plain(&token()).replacen('.', &format!("{}u002e", '\\'), 1);
        for json in [
            r#"{"accessToken":42}"#.to_string(),
            "not json".to_string(),
            format!(r#"["{}"]"#, token()),
            escaped,
        ] {
            let (_home, place) = saved_plain(&json);
            assert!(
                matches!(
                    read(&place, &[], || BEFORE),
                    Saved::Unreadable { account: None }
                ),
                "{json}"
            );
            assert_eq!(account(&place), None, "{json}");
        }
    }

    #[test]
    fn a_file_that_is_not_regular_or_too_large_is_not_read() {
        let (_home, dir, place) = user();
        std::fs::create_dir(dir.join(AUTH_FILE)).unwrap();
        assert_eq!(account(&place), Some(Account::NotRead));
        #[cfg(unix)]
        {
            let elsewhere = tempfile::tempdir().unwrap();
            let target = elsewhere.path().join("saved");
            std::fs::write(&target, plain(&token())).unwrap();
            let (_home, dir, place) = user();
            std::os::unix::fs::symlink(&target, dir.join(AUTH_FILE)).unwrap();
            assert_eq!(account(&place), Some(Account::NotRead));
        }
        let mut json = plain(&token()).into_bytes();
        json.truncate(json.len() - 1);
        json.extend_from_slice(br#","padding":""#);
        json.resize(SAVED_MAX + 1 - 2, b'x');
        json.extend_from_slice(br#""}"#);
        assert_eq!(json.len(), SAVED_MAX + 1);
        let (_home, dir, place) = user();
        std::fs::write(dir.join(AUTH_FILE), &json).unwrap();
        assert_eq!(account(&place), Some(Account::NotRead));

        json.truncate(SAVED_MAX - 2);
        json.extend_from_slice(br#""}"#);
        std::fs::write(dir.join(AUTH_FILE), &json).unwrap();
        assert!(matches!(read(&place, &[], || BEFORE), Saved::Valid(_)));
    }

    #[test]
    fn the_mark_changes_with_either_file() {
        let (_home, dir, place) = user();
        let empty = place.mark();
        assert!(place.opens());
        std::fs::write(dir.join(AUTH_FILE), r#"{"storedIn":"os-secret-store"}"#).unwrap();
        let marked = place.mark();
        assert!(marked != empty);
        std::fs::write(dir.join(PROTECTED_FILE), "{}").unwrap();
        // Only the platform that keeps its tokens there looks at it.
        assert_eq!(place.mark() != marked, cfg!(windows));
        assert!(place.opens());
    }

    /// What a token holds beyond its expiry, which is shown as a time.
    pub(crate) const HIDDEN: [&str; 7] = [
        SUBJECT,
        "user_0001",
        REFRESH,
        SIGNATURE,
        "rnd-7c1e",
        "1790000000",
        "synthetic.invalid",
    ];

    #[test]
    fn no_debug_output_holds_the_token_or_its_claims() {
        let (_home, place) = saved_plain(&plain(&token()));
        for now in [BEFORE, EXPIRY_MS] {
            let text = format!("{:?}", read(&place, &[], || now));
            for secret in HIDDEN.iter().copied().chain([token().as_str()]) {
                assert!(!text.contains(secret), "{text}");
            }
        }
    }
}
