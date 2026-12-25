//! The saved sign-in of a Grok CLI home: its `auth.json`, one object that
//! holds each login under its scope. Only the CLI's own xAI login is read,
//! and of it only the access token with its subject and expiry
//! ([`Claims`]), the saved expiry, the sign-in mode and a hash of the user,
//! team and principal it is for: the refresh token, the email and
//! everything else are skipped unparsed. The login is read only when no
//! variable and no configuration file names a setting that may pick
//! another one (docs/design.md).

use crate::files::{Stamp, native_stamp, open_regular, regular_stamp};
use crate::http::Bearer;
use crate::model::unix_ms;
use crate::secret::{Raw, file};
use crate::sign_in::Account;
use crate::token_usage::{self, Claims, Expiry, Object, Unread, lenient, object, stated};
use serde::Deserialize;
use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::fmt;
use std::path::{Path, PathBuf};
use zeroize::Zeroize;

/// The largest saved file read. The CLI writes about 2 KiB per login.
pub(crate) const SAVED_MAX: usize = 64 * 1024;
pub(crate) const AUTH_FILE: &str = "auth.json";
/// The scope of the CLI's own login at xAI: the issuer, then the CLI's OAuth
/// client ID, which every copy of the CLI shares.
const XAI_SCOPE: &str = "https://auth.x.ai::b1a00492-073a-47ea-816f-4c329264a828";
/// What `auth_mode` says of an API key, which has no plan usage.
const API_KEY_MODE: &str = "api_key";
/// What `auth_mode` says of the CLI's own login.
const LOGIN_MODE: &str = "oidc";
/// The largest configuration file read.
const CONFIG_MAX: usize = 256 * 1024;
/// The configuration files the CLI reads in its home, and those of the
/// machine it reads on Unix (its documentation, docs/design.md).
const CONFIG_FILES: [&str; 3] = ["config.toml", "managed_config.toml", "requirements.toml"];
#[cfg(unix)]
const MACHINE_CONFIG: [&str; 2] = [
    "/etc/grok/managed_config.toml",
    "/etc/grok/requirements.toml",
];
#[cfg(not(unix))]
const MACHINE_CONFIG: [&str; 0] = [];
/// The names of the settings that pick the login the CLI signs in with:
/// the families of its variables, so that a variable it adds later to one
/// counts too, the variable of a key it signs in with while no login is
/// saved, and the keys of its `[auth]` table and of `[grok_com_config]`, its
/// alias, each `oauth2` and `oidc` key below a table of that name
/// (docs/design.md).
const VARIABLE_FAMILIES: [&str; 4] = [
    "GROK_AUTH_",
    "GROK_OIDC_",
    "GROK_OAUTH2_",
    "GROK_FORCE_LOGIN_",
];
const WITHOUT_LOGIN: &str = "CURSOR_API_KEY";
const CONFIG_KEYS: [&str; 6] = [
    "auth_provider_command",
    "force_cursor_sign_in",
    "force_login_team_uuid",
    "oauth2",
    "oidc",
    "preferred_method",
];

/// What one variable does to the login the CLI signs in with.
#[derive(Debug, PartialEq, Eq)]
enum Setting {
    None,
    /// The CLI signs in with something TTAM does not read, or with a login
    /// it picks, as a forced team or principal does.
    Elsewhere,
    /// A key of another service that the CLI signs in with while no login
    /// is saved.
    WithoutLogin,
}

/// What a file without the xAI login says, `without_login` being whether a
/// variable gives the CLI another service's key.
fn without_xai_login(without_login: bool) -> Saved {
    if without_login {
        Saved::NotReadableHere(Unread::Elsewhere)
    } else {
        Saved::Missing
    }
}

/// What the variable `name` set to `value` does to the login the CLI signs
/// in with.
fn variable(name: &str) -> Setting {
    let name = if cfg!(windows) {
        name.to_ascii_uppercase()
    } else {
        name.to_owned()
    };
    match name.as_str() {
        WITHOUT_LOGIN => Setting::WithoutLogin,
        "GROK_AUTH_PROVIDER_LABEL"
        | "GROK_AUTH_TOKEN_TTL"
        | "GROK_AUTH_EXPIRED"
        | "GROK_AUTH_EARLY_INVALIDATION_SECS"
        | "GROK_OAUTH2_REFERRER" => Setting::None,
        name if VARIABLE_FAMILIES
            .iter()
            .any(|family| name.starts_with(family) || name == family.trim_end_matches('_')) =>
        {
            Setting::Elsewhere
        }
        _ => Setting::None,
    }
}

/// Whether a configuration file names a setting that picks the login, as
/// far as its bytes tell: wherever a name stands, in a table, a key, an
/// experiment's patch, a value or a comment, in any case. Which file wins
/// and whether a setting applies is the CLI's to work out, not TTAM's. An
/// escape in a quoted key could spell a name, so it counts as naming one,
/// and so does a file that is not UTF-8, which cannot be told.
fn names_sign_in(bytes: &[u8]) -> bool {
    let named = VARIABLE_FAMILIES
        .iter()
        .map(|family| family.trim_end_matches('_'))
        .chain([WITHOUT_LOGIN])
        .chain(CONFIG_KEYS)
        .any(|name| {
            bytes
                .windows(name.len())
                .any(|window| window.eq_ignore_ascii_case(name.as_bytes()))
        });
    named || std::str::from_utf8(bytes).is_err() || has_code_escape(bytes)
}

/// Whether `bytes` hold a TOML escape that gives a character by its code,
/// `\u` with 4 hex digits, `\U` with 8 or `\x` with 2, after an odd run of
/// backslashes. A Windows path in a literal string, such as `'C:\Users'`,
/// has none.
fn has_code_escape(bytes: &[u8]) -> bool {
    let mut run = 0usize;
    for (at, byte) in bytes.iter().enumerate() {
        if *byte == b'\\' {
            run += 1;
            continue;
        }
        let digits = match byte {
            b'u' => 4,
            b'U' => 8,
            b'x' => 2,
            _ => 0,
        };
        if run % 2 == 1
            && digits > 0
            && bytes
                .get(at + 1..at + 1 + digits)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
        {
            return true;
        }
        run = 0;
    }
    false
}

/// What of the environment decides which login the CLI signs in with, as
/// this process inherited it, which the CLI is taken to inherit too.
#[derive(Clone, Debug, Default)]
pub(crate) struct Environment {
    elsewhere: bool,
    without_login: bool,
}

impl Environment {
    pub(crate) fn inherited() -> Self {
        Self::of_values(std::env::vars_os().map(|(name, value)| (name, value.into_encoded_bytes())))
    }

    #[cfg(test)]
    pub(crate) fn of<'a>(variables: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        Self::of_values(
            variables
                .into_iter()
                .map(|(name, value)| (name.into(), value.as_bytes().to_vec())),
        )
    }

    /// Each value is zeroed once it was looked at, since it may be a
    /// credential. The environment block it was copied from holds the same
    /// and stays as long as the process.
    fn of_values(variables: impl Iterator<Item = (std::ffi::OsString, Vec<u8>)>) -> Self {
        let mut environment = Self::default();
        for (name, mut value) in variables {
            if let Some(name) = name.to_str()
                && !value.is_empty()
            {
                match variable(name) {
                    Setting::None => {}
                    Setting::Elsewhere => environment.elsewhere = true,
                    Setting::WithoutLogin => environment.without_login = true,
                }
            }
            value.zeroize();
        }
        environment
    }
}

/// Where a home's sign-in is saved, and what the environment says of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    home: PathBuf,
    auth: PathBuf,
    without_login: bool,
}

impl Place {
    /// Where the CLI keeps the sign-in of `home` in `environment`. `None`
    /// when a variable makes it sign in with something else, which is never
    /// followed: a credential is not looked for by a variable.
    pub(crate) fn of(home: &Path, environment: &Environment) -> Option<Self> {
        (!environment.elsewhere).then(|| Self {
            home: home.into(),
            auth: home.join(AUTH_FILE),
            without_login: environment.without_login,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.auth
    }

    /// The configuration files, links followed: a configuration holds no
    /// sign-in, and one kept elsewhere behind a link is common.
    fn config_files(&self) -> Vec<Result<PathBuf, Raw>> {
        CONFIG_FILES
            .iter()
            .map(|name| self.home.join(name))
            .chain(MACHINE_CONFIG.iter().map(PathBuf::from))
            .map(|path| match std::fs::canonicalize(&path) {
                Ok(target) => Ok(target),
                Err(error) => Err(match error.kind() {
                    std::io::ErrorKind::NotFound => Raw::Missing,
                    // Waiting does not change that.
                    std::io::ErrorKind::PermissionDenied => Raw::NotRead,
                    _ => Raw::Failed,
                }),
            })
            .collect()
    }

    /// `Err` with what is saved when a configuration file names a setting
    /// that picks the login, or cannot be read.
    fn configuration(&self) -> Result<(), Saved> {
        for config in self.config_files() {
            let raw = match config {
                Ok(path) => file(&path, CONFIG_MAX),
                Err(raw) => raw,
            };
            match raw {
                Raw::Found(secret) if !names_sign_in(secret.bytes()) => {}
                Raw::Missing => {}
                Raw::Found(secret) if std::str::from_utf8(secret.bytes()).is_ok() => {
                    return Err(Saved::NotReadableHere(Unread::Elsewhere));
                }
                // A damaged or refused file leaves the sign-in untold, as a
                // sign-in file TTAM cannot read does.
                Raw::Found(_) | Raw::NotRead => {
                    return Err(Saved::Unreadable {
                        account: Some(Account::NotRead),
                    });
                }
                Raw::Failed => return Err(Saved::Unreadable { account: None }),
            }
        }
        Ok(())
    }

    /// What tells that the sign-in, or what picks it, may have changed.
    pub(crate) fn mark(&self) -> Mark {
        Mark {
            auth: native_stamp(&self.auth),
            config: self
                .config_files()
                .into_iter()
                .map(|config| config.ok().and_then(|path| native_stamp(&path)))
                .collect(),
        }
    }

    /// Whether each file that is there still opens: one that is locked or
    /// being written does not.
    pub(crate) fn opens(&self) -> bool {
        std::iter::once(Ok(self.auth.clone()))
            .chain(self.config_files())
            .flatten()
            .filter(|path| regular_stamp(path).is_some())
            .all(|path| open_regular(&path).is_ok_and(|file| file.is_some()))
    }
}

/// The stamps of `auth.json` and of each configuration file.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Mark {
    auth: Option<Stamp>,
    config: Vec<Option<Stamp>>,
}

impl Mark {
    /// The size of `auth.json`, which has the read bound.
    pub(crate) fn length(&self) -> u64 {
        self.auth.as_ref().map_or(0, |stamp| stamp.length)
    }
}

/// What a home's saved sign-in says.
pub type Saved = token_usage::Saved<()>;

/// A sign-in whose token can be used now. Its account is a hash of the
/// login's user, team and principal.
pub type SignIn = token_usage::SignIn<()>;

/// The sign-in saved in `place`, as of the time `clock` gives once it was
/// read. The configuration is read first: when it may pick a login TTAM
/// does not read, `auth.json` is not read either.
pub fn read(place: &Place, clock: impl FnOnce() -> u64) -> Saved {
    if let Err(saved) = place.configuration() {
        return saved;
    }
    match file(place.path(), SAVED_MAX) {
        Raw::Found(secret) => parse(secret.bytes(), clock(), place.without_login),
        Raw::Missing => without_xai_login(place.without_login),
        Raw::NotRead => Saved::Unreadable {
            account: Some(Account::NotRead),
        },
        Raw::Failed => Saved::Unreadable { account: None },
    }
}

/// The account the sign-in of `place` names, read for a sign-in check.
/// `None` when that cannot be told now.
pub(crate) fn account(place: &Place) -> Option<Account> {
    read(place, || 0).account()
}

/// The xAI login in `bytes` as of `now_ms`. Beside another login, which the
/// CLI may use instead by its configuration, nothing is read: which logins
/// there are is told first, so that no token is copied then.
fn parse(bytes: &[u8], now_ms: u64, without_login: bool) -> Saved {
    match object::<Logins<IgnoredAny>>(bytes) {
        None => Saved::Unreadable { account: None },
        Some(Logins { others: 1.., .. }) => Saved::NotReadableHere(Unread::Elsewhere),
        Some(Logins { xai: None, .. }) => without_xai_login(without_login),
        Some(_) => match object::<Logins<Object<Login>>>(bytes) {
            Some(Logins {
                xai: Some(Object(Some(login))),
                ..
            }) => login.saved(now_ms),
            _ => Saved::Unreadable { account: None },
        },
    }
}

/// The logins of `auth.json`: the xAI one, and how many others there are.
struct Logins<T> {
    xai: Option<T>,
    others: usize,
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Logins<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LoginsVisitor<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for LoginsVisitor<T> {
            type Value = Logins<T>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("logins by scope")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Logins<T>, A::Error> {
                let mut logins = Logins {
                    xai: None,
                    others: 0,
                };
                while let Some(scope) = map.next_key::<String>()? {
                    if scope != XAI_SCOPE {
                        map.next_value::<IgnoredAny>()?;
                        logins.others += 1;
                    } else if logins.xai.is_some() {
                        return Err(serde::de::Error::custom("the xAI login twice"));
                    } else {
                        logins.xai = Some(map.next_value()?);
                    }
                }
                Ok(logins)
            }
        }
        deserializer.deserialize_map(LoginsVisitor(std::marker::PhantomData))
    }
}

/// The fields read of the xAI login. A user signs in for themself, for a
/// team or for an organization (the CLI's documentation, docs/design.md),
/// each a login whose usage is its own: its account is the user within the
/// team and principal. None of these IDs is a secret.
#[derive(Deserialize)]
struct Login {
    #[serde(default)]
    key: Key,
    #[serde(default, deserialize_with = "lenient")]
    expires_at: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    auth_mode: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    user_id: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    team_id: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    principal_type: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    principal_id: Option<String>,
}

impl Login {
    /// Expired by the earlier of the time the login names and the token's
    /// own: without the first it is damaged. The account is read from the
    /// fields beside the token, so each part of it that the token states
    /// must be the saved one: a token of another user, team or principal
    /// would read that one's usage, and one token would read for two
    /// accounts.
    fn saved(self, now_ms: u64) -> Saved {
        let account = Account::within(
            self.user_id.as_deref(),
            (&self.team_id, &self.principal_type, &self.principal_id),
        );
        let damaged = Saved::Unreadable {
            account: Some(account),
        };
        match self.auth_mode.as_deref() {
            Some(API_KEY_MODE) => return Saved::WithoutQuota { account },
            Some(LOGIN_MODE) => {}
            _ => return damaged,
        }
        let Key::Usable(token, claims, stated) = self.key else {
            return damaged;
        };
        let Some(saved_expiry_ms) = self.expires_at.as_deref().and_then(unix_ms) else {
            return damaged;
        };
        let expires_at_ms = match claims.expiry {
            Expiry::Missing => saved_expiry_ms,
            Expiry::At(own) => own.min(saved_expiry_ms),
            Expiry::Unusable => return damaged,
        };
        let Account::Named(account) = account else {
            return Saved::Unnamed;
        };
        let agrees = |claim: &Option<serde_json::Value>, saved: &Option<String>| match claim {
            None => true,
            Some(serde_json::Value::Null) => saved.is_none(),
            Some(serde_json::Value::String(claim)) => saved.as_ref() == Some(claim),
            Some(_) => false,
        };
        if claims.subject != Account::of(self.user_id.as_deref())
            || !agrees(&stated.team_id, &self.team_id)
            || !agrees(&stated.principal_type, &self.principal_type)
            || !agrees(&stated.principal_id, &self.principal_id)
        {
            return damaged;
        }
        if expires_at_ms > now_ms {
            Saved::Valid(SignIn {
                token,
                expires_at_ms,
                kind: (),
                account,
            })
        } else {
            Saved::Expired { account }
        }
    }
}

/// What a token states of the team and principal it is for, in claims
/// named as the saved fields. Which of these xAI's tokens carry was not
/// observed (docs/design.md).
#[derive(Deserialize)]
struct Stated {
    #[serde(default, deserialize_with = "stated")]
    team_id: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "stated")]
    principal_type: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "stated")]
    principal_id: Option<serde_json::Value>,
}

/// The access token, copied straight from the zeroed buffer it was read into
/// into a [`Bearer`], with what its claims say.
#[derive(Default)]
enum Key {
    #[default]
    Absent,
    Usable(Bearer, Claims, Stated),
    /// A value that is not a token TTAM may send: not a JWT of visible
    /// ASCII, or one saved with a JSON escape.
    Unusable,
}

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;
        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = Key;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an access token")
            }
            fn visit_borrowed_str<E>(self, value: &'de str) -> Result<Key, E> {
                if value.is_empty() {
                    return Ok(Key::Absent);
                }
                Ok(Claims::of(value)
                    .zip(token_usage::payload::<Stated>(value))
                    .zip(Bearer::copy_from(value))
                    .map_or(Key::Unusable, |((claims, stated), token)| {
                        Key::Usable(token, claims, stated)
                    }))
            }
            // A string with a JSON escape reaches here unescaped in the
            // parser's own buffer, which is freed without being zeroed. The
            // CLI writes none, so such a token is not used.
            fn visit_str<E>(self, _: &str) -> Result<Key, E> {
                Ok(Key::Unusable)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Key, E> {
                Ok(Key::Unusable)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Key, E> {
                Ok(Key::Unusable)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Key, E> {
                Ok(Key::Unusable)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Key, E> {
                Ok(Key::Unusable)
            }
            fn visit_unit<E>(self) -> Result<Key, E> {
                Ok(Key::Absent)
            }
            fn visit_none<E>(self) -> Result<Key, E> {
                Ok(Key::Absent)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Key, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Key::Unusable)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Key, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Key::Unusable)
            }
        }
        deserializer.deserialize_any(KeyVisitor)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const USER: &str = "synthetic-grok-user-0001";
    const REFRESH: &str = "synthetic-grok-refresh-0001";
    const EMAIL: &str = "someone@example.invalid";
    /// As the CLI writes it: nanoseconds and UTC.
    pub(crate) const EXPIRY: &str = "2096-10-02T07:06:40.123456789Z";
    const EXPIRY_MS: u64 = 4_000_000_000_123;
    pub(crate) const BEFORE: u64 = EXPIRY_MS - 3_600_000;
    /// Where a token's own expiry, an hour after the saved one, leaves the
    /// saved one to count.
    pub(crate) const TOKEN_EXPIRY_S: u64 = 4_000_003_600;

    /// An invented access token of `user`, in the shape of xAI's: a JWT
    /// whose subject is the user, expiring at `exp`, in seconds.
    pub(crate) fn token_of(user: &str, exp: u64) -> String {
        crate::token_usage::tests::jwt(&format!(
            r#"{{"sub":"{user}","exp":{exp},"iat":3999981600,"iss":"https://auth.example.invalid","team_id":"synthetic-team"}}"#
        ))
    }

    /// The token of [`USER`].
    pub(crate) fn token() -> String {
        token_of(USER, TOKEN_EXPIRY_S)
    }

    /// The token of `user`, saved as the CLI saves it.
    pub(crate) fn login_of(user: &str, expires_at: &str) -> String {
        login(&token_of(user, TOKEN_EXPIRY_S), user, expires_at)
    }

    /// A login in the shape the CLI saves, with invented values.
    pub(crate) fn login(token: &str, user: &str, expires_at: &str) -> String {
        format!(
            r#"{{"key":"{token}","auth_mode":"oidc","create_time":"2096-10-02T01:06:40.123456789Z","user_id":"{user}","email":"{EMAIL}","first_name":"Synthetic","principal_type":"User","principal_id":"{user}","team_id":"synthetic-team","team_zero_data_retention":false,"coding_data_retention_opt_out":false,"coding_data_team":"personal","refresh_token":"{REFRESH}","expires_at":"{expires_at}","oidc_issuer":"https://auth.x.ai","oidc_client_id":"b1a00492-073a-47ea-816f-4c329264a828"}}"#
        )
    }

    /// `auth.json` with `login` as the xAI login, pretty-printed as the CLI
    /// writes it.
    pub(crate) fn saved(login: &str) -> String {
        format!("{{\n  \"{XAI_SCOPE}\": {login}\n}}")
    }

    pub(crate) fn valid() -> String {
        saved(&login(&token(), USER, EXPIRY))
    }

    fn home(json: &str) -> (tempfile::TempDir, Place) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(AUTH_FILE), json).unwrap();
        let place = Place::of(dir.path(), &Environment::default()).unwrap();
        (dir, place)
    }

    /// The account of the invented login of `user`.
    pub(crate) fn account(user: &str) -> Account {
        let Saved::Valid(sign_in) = parse(saved(&login_of(user, EXPIRY)).as_bytes(), BEFORE, false)
        else {
            unreachable!("the invented login is valid");
        };
        Account::Named(sign_in.account)
    }

    fn named() -> crate::sign_in::AccountId {
        let Account::Named(id) = account(USER) else {
            unreachable!("a user ID names its account");
        };
        id
    }

    #[test]
    fn the_xai_login_reads_as_a_valid_sign_in_of_its_user() {
        let (_dir, place) = home(&valid());
        let Saved::Valid(sign_in) = read(&place, || BEFORE) else {
            panic!("not valid");
        };
        assert!(sign_in.token.is(&token()));
        assert_eq!(sign_in.expires_at_ms, EXPIRY_MS);
        assert_eq!(sign_in.account, named());
        assert_eq!(super::account(&place), Some(Account::Named(named())));
    }

    /// A user signs in for themself, for a team or for an organization, each
    /// a login of its own whose usage is its own.
    #[test]
    fn the_same_user_for_another_team_or_principal_is_another_account() {
        let renewed = login(
            &token_of(USER, TOKEN_EXPIRY_S + 1),
            USER,
            "2096-10-02T13:06:40Z",
        );
        let (_dir, place) = home(&saved(&renewed));
        assert_eq!(super::account(&place), Some(Account::Named(named())));
        // A token that states nothing of the team and principal, and one
        // that states the other team.
        let silent = crate::token_usage::tests::jwt(&format!(
            r#"{{"sub":"{USER}","exp":{TOKEN_EXPIRY_S}}}"#
        ));
        let good = login(&silent, USER, EXPIRY);
        let two = crate::token_usage::tests::jwt(&format!(
            r#"{{"sub":"{USER}","exp":{TOKEN_EXPIRY_S},"team_id":"synthetic-team-two"}}"#
        ));
        for other in [
            good.replace("synthetic-team", "synthetic-team-two"),
            good.replace(r#""team_id":"synthetic-team","#, ""),
            good.replace(r#""principal_type":"User""#, r#""principal_type":"Team""#),
            good.replace(
                &format!(r#""principal_id":"{USER}""#),
                r#""principal_id":"synthetic-principal""#,
            ),
            login(&two, USER, EXPIRY).replace("synthetic-team\"", "synthetic-team-two\""),
        ] {
            let (_dir, place) = home(&saved(&other));
            let Saved::Valid(sign_in) = read(&place, || BEFORE) else {
                panic!("not valid: {other}");
            };
            assert_ne!(sign_in.account, named(), "{other}");
        }
    }

    /// One token reads for one account: a team or principal it states is
    /// the one saved beside it, or the login is damaged.
    #[test]
    fn a_token_that_states_another_team_or_principal_is_damaged_for_its_account() {
        let with = |claims: &str| {
            crate::token_usage::tests::jwt(&format!(
                r#"{{"sub":"{USER}","exp":{TOKEN_EXPIRY_S}{claims}}}"#
            ))
        };
        let fields = login("TOKEN", USER, EXPIRY);
        let two = fields.replace(
            r#""team_id":"synthetic-team""#,
            r#""team_id":"synthetic-team-two""#,
        );
        let no_team = fields.replace(r#""team_id":"synthetic-team","#, "");
        let cases = [
            // The saved team changed while the token still names the first.
            (&two, token()),
            (&no_team, token()),
            (&fields, with(r#","team_id":null"#)),
            (&fields, with(r#","team_id":7"#)),
            (&fields, with(r#","principal_type":"Team""#)),
            (&fields, with(r#","principal_id":"synthetic-principal""#)),
        ];
        for (fields, token) in cases {
            // The account the saved fields name, read with a token that
            // states nothing of it.
            let (_dir, place) = home(&saved(&fields.replace("TOKEN", &with(""))));
            let Saved::Valid(SignIn { account, .. }) = read(&place, || BEFORE) else {
                panic!("not valid: {fields}");
            };
            let (_dir, place) = home(&saved(&fields.replace("TOKEN", &token)));
            let saved = read(&place, || BEFORE);
            assert!(
                matches!(saved, Saved::Unreadable { account: Some(found) } if found == Account::Named(account)),
                "{fields}: {saved:?}"
            );
            assert_eq!(super::account(&place), Some(Account::Named(account)));
        }
        // What the token states and the saved fields agree.
        let stated = with(&format!(
            r#","team_id":"synthetic-team","principal_type":"User","principal_id":"{USER}""#
        ));
        for (fields, token) in [(&fields, stated), (&no_team, with(r#","team_id":null"#))] {
            let (_dir, place) = home(&saved(&fields.replace("TOKEN", &token)));
            let saved = read(&place, || BEFORE);
            assert!(matches!(saved, Saved::Valid(_)), "{fields}: {saved:?}");
        }
    }

    /// The saved expiry and the token's own count together: the earlier
    /// one ends the sign-in, and one the token states that is not after
    /// the epoch has come.
    #[test]
    fn a_tokens_own_expiry_that_has_come_expires_it() {
        for exp in ["0", "-1"] {
            let token = crate::token_usage::tests::jwt(&format!(
                r#"{{"sub":"{USER}","exp":{exp},"team_id":"synthetic-team"}}"#
            ));
            let (_dir, place) = home(&saved(&login(&token, USER, EXPIRY)));
            let saved = read(&place, || BEFORE);
            assert!(
                matches!(saved, Saved::Expired { account } if account == named()),
                "{exp}: {saved:?}"
            );
        }
        // Without one the saved expiry decides.
        let token = crate::token_usage::tests::jwt(&format!(r#"{{"sub":"{USER}"}}"#));
        let (_dir, place) = home(&saved(&login(&token, USER, EXPIRY)));
        let Saved::Valid(sign_in) = read(&place, || BEFORE) else {
            panic!("not valid");
        };
        assert_eq!(sign_in.expires_at_ms, EXPIRY_MS);
    }

    /// The saved expiry and the token's own count together: the earlier
    /// one ends the sign-in.
    #[test]
    fn a_token_is_expired_from_the_earlier_of_its_saved_and_its_own_expiry_on() {
        let token_expiry_ms = 3_999_999_940_000;
        let earlier = saved(&login(
            &token_of(USER, token_expiry_ms / 1000),
            USER,
            EXPIRY,
        ));
        for (json, expiry_ms) in [(valid(), EXPIRY_MS), (earlier, token_expiry_ms)] {
            let (_dir, place) = home(&json);
            let Saved::Valid(sign_in) = read(&place, || expiry_ms - 1) else {
                panic!("not valid before {expiry_ms}");
            };
            assert_eq!(sign_in.expires_at_ms, expiry_ms);
            for now in [expiry_ms, expiry_ms + 1] {
                let Saved::Expired { account } = read(&place, || now) else {
                    panic!("not expired at {now}");
                };
                assert_eq!(account, named());
            }
        }
    }

    #[test]
    fn without_a_login_no_sign_in_is_saved() {
        for json in ["{}", "{\n}\n"] {
            let (_dir, place) = home(json);
            assert!(matches!(read(&place, || BEFORE), Saved::Missing), "{json}");
            assert_eq!(super::account(&place), Some(Account::Absent));
        }
        let dir = tempfile::tempdir().unwrap();
        let place = Place::of(dir.path(), &Environment::default()).unwrap();
        assert!(matches!(read(&place, || BEFORE), Saved::Missing));
    }

    /// The CLI picks a login by its configuration, which TTAM does not
    /// read: beside another one, the xAI login may not be the one it uses.
    #[test]
    fn beside_another_login_nothing_is_read() {
        let other = format!(
            r#""https://idp.example.invalid::synthetic-client": {}"#,
            login_of("synthetic-other-user", EXPIRY)
        );
        for json in [
            format!("{{{other}}}"),
            format!(
                "{{\"{XAI_SCOPE}\": {}, {other}}}",
                login(&token(), USER, EXPIRY)
            ),
            format!(
                r#"{{"https://accounts.x.ai/sign-in": {}}}"#,
                login(&token(), USER, EXPIRY)
            ),
        ] {
            let (_dir, place) = home(&json);
            assert!(
                matches!(
                    read(&place, || BEFORE),
                    Saved::NotReadableHere(Unread::Elsewhere)
                ),
                "{json}"
            );
            assert_eq!(super::account(&place), Some(Account::NotRead));
        }
    }

    /// A home with `auth` as its `auth.json`, and its place in
    /// `environment`.
    fn configured(
        auth: Option<&str>,
        environment: &Environment,
    ) -> (tempfile::TempDir, Option<Place>) {
        let dir = tempfile::tempdir().unwrap();
        if let Some(auth) = auth {
            std::fs::write(dir.path().join(AUTH_FILE), auth).unwrap();
        }
        let place = Place::of(dir.path(), environment);
        (dir, place)
    }

    /// What the CLI's documentation says makes it sign in with another
    /// login is known by its family, so that a variable it adds later to
    /// one is covered too (docs/design.md).
    #[test]
    fn a_variable_of_a_family_that_picks_the_login_leaves_the_file_unread() {
        for name in [
            "GROK_AUTH",
            "GROK_AUTH_PATH",
            "GROK_AUTH_PROVIDER_COMMAND",
            "GROK_AUTH_SYNTHETIC_LATER",
            "GROK_OIDC_ISSUER",
            "GROK_OIDC_CLIENT_ID",
            "GROK_OIDC_AUDIENCE",
            "GROK_OAUTH2_ISSUER",
            "GROK_OAUTH2_CLIENT_ID",
            "GROK_OAUTH2_SCOPES",
            "GROK_OAUTH2_SYNTHETIC_LATER",
            "GROK_FORCE_LOGIN_SYNTHETIC_LATER",
            // A forced team or principal, whatever its value.
            "GROK_FORCE_LOGIN_TEAM_ID",
            "GROK_OAUTH2_PRINCIPAL_TYPE",
            "GROK_OAUTH2_PRINCIPAL_ID",
        ] {
            let environment = Environment::of([(name, "synthetic")]);
            let (dir, place) = configured(Some(&valid()), &environment);
            assert_eq!(place, None, "{name}");
            assert_eq!(
                crate::secret::tests::reads_under(&dir.path().join(AUTH_FILE)),
                0
            );
        }
        // Windows names its variables in any case.
        let environment = Environment::of([("grok_oauth2_issuer", "synthetic")]);
        assert_eq!(
            configured(Some(&valid()), &environment).1.is_none(),
            cfg!(windows)
        );
        // These pick no login, and an empty one is not set.
        for (name, value) in [
            ("GROK_AUTH_PROVIDER_LABEL", "Synthetic Corp"),
            ("GROK_AUTH_TOKEN_TTL", "3600"),
            ("GROK_AUTH_EXPIRED", "1"),
            ("GROK_AUTH_EARLY_INVALIDATION_SECS", "0"),
            ("GROK_OAUTH2_REFERRER", "synthetic"),
            ("GROK_AUTH", ""),
            ("GROK_OIDC_ISSUER", ""),
            ("XAI_API_KEY", "synthetic-key"),
            (
                "GROK_CLI_CHAT_PROXY_BASE_URL",
                "https://proxy.example.invalid/v1",
            ),
        ] {
            let environment = Environment::of([(name, value)]);
            let (_dir, place) = configured(Some(&valid()), &environment);
            let saved = read(&place.expect(name), || BEFORE);
            assert!(matches!(saved, Saved::Valid(_)), "{name}: {saved:?}");
        }
    }

    /// A Cursor API key signs the CLI in when no login is saved: then no
    /// sign-in is saved, but the CLI may still use one.
    #[test]
    fn another_services_key_leaves_no_sign_in_unknown_rather_than_none() {
        let key = Environment::of([("CURSOR_API_KEY", "synthetic-cursor-key")]);
        for auth in [None, Some("{}")] {
            let (_dir, place) = configured(auth, &key);
            let saved = read(&place.unwrap(), || BEFORE);
            assert!(
                matches!(saved, Saved::NotReadableHere(Unread::Elsewhere)),
                "{auth:?}: {saved:?}"
            );
            let (_dir, place) = configured(auth, &Environment::default());
            assert!(matches!(read(&place.unwrap(), || BEFORE), Saved::Missing));
        }
        let (_dir, place) = configured(Some(&valid()), &key);
        assert!(matches!(read(&place.unwrap(), || BEFORE), Saved::Valid(_)));
    }

    /// A home with a valid login whose configuration files are `files`,
    /// read as the CLI would be started for it: whether TTAM read the
    /// login, and how often it read `auth.json`.
    fn read_with_files(files: &[(&str, &[u8])]) -> (Saved, usize) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(AUTH_FILE), valid()).unwrap();
        for (name, content) in files {
            std::fs::write(dir.path().join(name), content).unwrap();
        }
        let place = Place::of(dir.path(), &Environment::default()).unwrap();
        let saved = read(&place, || BEFORE);
        let reads = crate::secret::tests::reads_under(&dir.path().join(AUTH_FILE));
        (saved, reads)
    }

    /// Where a name of a setting that picks the login stands, and whether
    /// the CLI would apply it, is not worked out: the login is not read.
    #[test]
    fn a_configuration_that_names_a_sign_in_setting_leaves_the_file_unread() {
        let principal = format!(
            "[grok_com_config.oauth2]\nprincipal_type = \"User\"\nprincipal_id = \"{USER}\"\n"
        );
        let cases: Vec<Vec<(&str, &str)>> = vec![
            // An experiment's patch, applied to its file before the files merge.
            vec![(
                "config.toml",
                "[[experiments]]\nid = \"synthetic-ramp\"\npercent = 100\n\n[experiments.arms.on.auth]\nauth_provider_command = \"/synthetic/provider\"\n",
            )],
            // A managed value that the user's own file overrides.
            vec![
                (
                    "managed_config.toml",
                    "[auth]\nforce_cursor_sign_in = true\n",
                ),
                ("config.toml", "[auth]\nforce_cursor_sign_in = false\n"),
            ],
            // A requirements file the CLI refuses to start with.
            vec![(
                "requirements.toml",
                "[grok_com_config]\nforce_login_team_uuid = \"synthetic-team\"\nforce_login_team_uuid = \"synthetic-team\"\n",
            )],
            // A table, a dotted key, an inline table, an array of tables
            // and a comment.
            vec![(
                "config.toml",
                "[auth]\nauth_provider_command = \"/synthetic/provider\"\n",
            )],
            vec![(
                "config.toml",
                "grok_com_config.oidc.issuer = \"https://idp.example.invalid\"\n",
            )],
            vec![(
                "config.toml",
                "auth = { oauth2 = { client_id = \"synthetic\" } }\n",
            )],
            vec![(
                "config.toml",
                "[[grok_com_config.oauth2]]\nissuer = \"x\"\n",
            )],
            vec![(
                "config.toml",
                "# preferred_method = \"oidc\"\n[ui]\ncompact_mode = true\n",
            )],
            // A forced team or a configured principal the login is of.
            vec![(
                "config.toml",
                "[auth]\nforce_login_team_uuid = \"synthetic-team\"\n",
            )],
            vec![("config.toml", principal.as_str())],
            // A variable set by the configuration, in any case.
            vec![(
                "config.toml",
                "[env]\nGROK_AUTH_PATH = \"/synthetic/auth.json\"\n",
            )],
            vec![("config.toml", "[env]\ncursor_api_key = \"synthetic\"\n")],
            vec![("config.toml", "[AUTH]\nOIDC = { issuer = \"x\" }\n")],
            // A name spelled with an escape.
            vec![(
                "config.toml",
                "[auth]\n\"\\u006fidc\" = { issuer = \"x\" }\n",
            )],
            vec![("config.toml", "[auth]\n\"\\x6fidc\" = { issuer = \"x\" }\n")],
        ];
        for files in cases {
            let bytes: Vec<(&str, &[u8])> = files
                .iter()
                .map(|(name, content)| (*name, content.as_bytes()))
                .collect();
            let (saved, reads) = read_with_files(&bytes);
            assert!(
                matches!(saved, Saved::NotReadableHere(Unread::Elsewhere)),
                "{files:?}: {saved:?}"
            );
            assert_eq!(reads, 0, "{files:?}");
        }
    }

    /// A damaged configuration, one too large, or one that is no file, is
    /// a sign-in that cannot be read, not one kept where TTAM does not look.
    #[test]
    fn a_configuration_that_cannot_be_read_is_an_unreadable_sign_in() {
        let large = "#".repeat(CONFIG_MAX + 1);
        for content in [b"[ui]\ntheme = \"\xff\"\n".as_slice(), large.as_bytes()] {
            let (saved, reads) = read_with_files(&[("config.toml", content)]);
            assert!(
                matches!(
                    saved,
                    Saved::Unreadable {
                        account: Some(Account::NotRead)
                    }
                ),
                "{saved:?}"
            );
            assert_eq!(reads, 0);
        }
        let (saved, _) = read_with_files(&[("config.toml", "#".repeat(CONFIG_MAX).as_bytes())]);
        assert!(matches!(saved, Saved::Valid(_)), "{saved:?}");
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(AUTH_FILE), valid()).unwrap();
        std::fs::create_dir(dir.path().join("requirements.toml")).unwrap();
        let place = Place::of(dir.path(), &Environment::default()).unwrap();
        assert!(matches!(
            read(&place, || BEFORE),
            Saved::Unreadable {
                account: Some(Account::NotRead)
            }
        ));
    }

    /// The keys the CLI writes in normal use name no setting that picks the
    /// login, nor does a key that only looks like one.
    #[test]
    fn an_ordinary_configuration_is_read() {
        let config = r#"[ui]
screen_mode = "fullscreen"
compact_mode = true
vim_mode = false
theme = "synthetic-dark"
cursor_blink = true
show_timestamps = true

[ui.contextual_hints]
plan_mode = false
small_screen = false

[hints]
fork_worktree_mode = true
new_session_worktree_mode = true
api_key_models_note_seen = true

[models]
default = "grok-synthetic"
default_reasoning_effort = "high"

[memory]
enabled = true

[memory_v2]
enabled = false

[cli]
show_tips = false

[compat.cursor]
rules = true

[mcp_servers.synthetic]
command = "npx"
args = ["-y", "@synthetic/mcp-server"]
cwd = 'C:\Users\synthetic\work'
env = { SYNTHETIC_HOME = "C:\\Users\\synthetic" }

[mcp_servers.remote]
url = "https://mcp.example.invalid/mcp"
oauth_client_id = "synthetic-client"
oauth_scopes = ["read"]
oauth = { callbackPort = 33419, redirectHost = "localhost" }

[model.synthetic]
api_key = "synthetic-key"
auth_provider = "synthetic-helper"

[auth_provider.synthetic-helper]
command = "/synthetic/helper"

[auth]
auth_provider_label = "Synthetic Corp"
auth_token_ttl = 3600
"#;
        for name in CONFIG_FILES {
            let (saved, _) = read_with_files(&[(name, config.as_bytes())]);
            assert!(matches!(saved, Saved::Valid(_)), "{name}: {saved:?}");
        }
    }

    /// A configuration kept elsewhere behind a link is the CLI's own all
    /// the same.
    #[cfg(unix)]
    #[test]
    fn a_linked_configuration_is_read_through_its_link() {
        let elsewhere = tempfile::tempdir().unwrap();
        let target = elsewhere.path().join("grok.toml");
        std::fs::write(&target, "[auth]\nauth_provider_command = \"/synthetic\"\n").unwrap();
        let (dir, place) = configured(Some(&valid()), &Environment::default());
        std::os::unix::fs::symlink(&target, dir.path().join("config.toml")).unwrap();
        assert!(matches!(
            read(&place.unwrap(), || BEFORE),
            Saved::NotReadableHere(Unread::Elsewhere)
        ));
    }

    /// A configuration TTAM is refused is a sign-in it cannot read, and the
    /// sign-in file is left unread.
    #[cfg(unix)]
    #[test]
    fn a_refused_configuration_is_an_unreadable_sign_in() {
        use std::os::unix::fs::PermissionsExt;
        let locked = tempfile::tempdir().unwrap();
        let (dir, place) = configured(Some(&valid()), &Environment::default());
        std::os::unix::fs::symlink(
            locked.path().join("grok.toml"),
            dir.path().join("config.toml"),
        )
        .unwrap();
        std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
        let refused = std::fs::canonicalize(dir.path().join("config.toml"))
            .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied);
        let saved = refused.then(|| read(&place.unwrap(), || BEFORE));
        std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        // A process that may look into any folder cannot be refused here.
        let Some(saved) = saved else { return };
        assert!(
            matches!(
                saved,
                Saved::Unreadable {
                    account: Some(Account::NotRead)
                }
            ),
            "{saved:?}"
        );
        assert_eq!(crate::secret::tests::reads_under(dir.path()), 0);
    }

    /// The other login decides, so the xAI login's token is not even
    /// copied.
    #[test]
    fn beside_another_login_the_token_is_not_copied() {
        let json = format!(
            "{{\"{XAI_SCOPE}\": {}, \"https://idp.example.invalid::synthetic\": {{}}}}",
            login(&token(), USER, EXPIRY)
        );
        let (_dir, place) = home(&json);
        let copies = crate::http::tests::copies();
        assert!(matches!(
            read(&place, || BEFORE),
            Saved::NotReadableHere(Unread::Elsewhere)
        ));
        assert_eq!(crate::http::tests::copies(), copies);
    }

    #[test]
    fn an_api_key_has_no_plan_usage_to_ask() {
        let json = saved(&login(&token(), USER, EXPIRY).replace(r#""oidc""#, r#""api_key""#));
        let (_dir, place) = home(&json);
        let saved = read(&place, || BEFORE);
        assert!(
            matches!(saved, Saved::WithoutQuota { account } if account == Account::Named(named())),
            "{saved:?}"
        );
    }

    #[test]
    fn a_login_whose_user_id_is_not_a_string_names_no_account() {
        for user_id in ["42", "null", r#""""#, r#"{"id":"synthetic"}"#] {
            let json = saved(&login(&token(), USER, EXPIRY).replace(
                &format!(r#""user_id":"{USER}""#),
                &format!(r#""user_id":{user_id}"#),
            ));
            let (_dir, place) = home(&json);
            assert!(
                matches!(read(&place, || BEFORE), Saved::Unnamed),
                "{user_id}"
            );
            assert_eq!(super::account(&place), Some(Account::Unnamed));
        }
        let json =
            saved(&login(&token(), USER, EXPIRY).replace(&format!(r#""user_id":"{USER}","#), ""));
        let (_dir, place) = home(&json);
        assert!(matches!(read(&place, || BEFORE), Saved::Unnamed));
    }

    /// A token TTAM may not send, one that is not the saved user's own, a
    /// sign-in mode TTAM does not know, or no time the login expires,
    /// leaves the login damaged, and the account it names still known, so
    /// that a check and a query agree on it.
    #[test]
    fn a_token_that_cannot_be_used_or_has_no_expiry_is_damaged_for_its_account() {
        let token = token();
        let good = login(&token, USER, EXPIRY);
        let escaped = token.replacen('.', &format!("{}u002e", '\\'), 1);
        let cases = [
            good.replace(&token, &escaped),
            good.replace(&format!(r#""{token}""#), r#""two words""#),
            good.replace(&format!(r#""{token}""#), "42"),
            good.replace(&format!(r#""{token}""#), r#""""#),
            good.replace(&format!(r#""key":"{token}","#), ""),
            // Not a JWT, so whose token it is cannot be told.
            good.replace(&token, "synthetic.grok-opaque"),
            // The token of another user than the login names, or of none.
            good.replace(
                &token,
                &token_of("synthetic-grok-user-0002", TOKEN_EXPIRY_S),
            ),
            good.replace(
                &token,
                &crate::token_usage::tests::jwt(&format!(r#"{{"exp":{TOKEN_EXPIRY_S}}}"#)),
            ),
            // An expiry of its own that is no time.
            good.replace(
                &token,
                &crate::token_usage::tests::jwt(&format!(r#"{{"sub":"{USER}","exp":"soon"}}"#)),
            ),
            good.replace(
                &token,
                &crate::token_usage::tests::jwt(&format!(r#"{{"sub":"{USER}","exp":null}}"#)),
            ),
            // A sign-in mode TTAM does not know, or none.
            good.replace(r#""auth_mode":"oidc""#, r#""auth_mode":"device""#),
            good.replace(r#""auth_mode":"oidc","#, ""),
            good.replace(EXPIRY, "tomorrow"),
            good.replace(&format!(r#""expires_at":"{EXPIRY}","#), ""),
            good.replace(&format!(r#""{EXPIRY}""#), "4000000000"),
        ];
        for json in cases {
            let (_dir, place) = home(&saved(&json));
            let saved = read(&place, || BEFORE);
            assert!(
                matches!(saved, Saved::Unreadable { account: Some(account) } if account == Account::Named(named())),
                "{json}: {saved:?}"
            );
            assert_eq!(
                super::account(&place),
                Some(Account::Named(named())),
                "{json}"
            );
        }
    }

    #[test]
    fn a_file_that_is_not_a_json_object_of_logins_is_unreadable() {
        for json in [
            "not json".to_string(),
            format!("[{}]", login(&token(), USER, EXPIRY)),
            format!(r#"{{"{XAI_SCOPE}": "{}"}}"#, token()),
            format!(
                "{{\"{XAI_SCOPE}\": {0}, \"{XAI_SCOPE}\": {0}}}",
                login(&token(), USER, EXPIRY)
            ),
            valid()[..valid().len() / 2].to_string(),
        ] {
            let (_dir, place) = home(&json);
            assert!(
                matches!(read(&place, || BEFORE), Saved::Unreadable { account: None }),
                "{json}"
            );
            assert_eq!(super::account(&place), None, "{json}");
        }
    }

    /// A parse error would quote the value in a message that is freed
    /// without being zeroed.
    #[test]
    fn a_login_that_is_no_object_is_read_without_an_error_that_quotes_it() {
        for value in [
            format!(r#""{}""#, token()),
            format!(r#"["{}"]"#, token()),
            "42".into(),
            "null".into(),
        ] {
            let json = format!(r#"{{"{XAI_SCOPE}": {value}}}"#);
            assert!(
                serde_json::from_str::<Logins<Object<Login>>>(&json).is_ok(),
                "{json}"
            );
            let (_dir, place) = home(&json);
            assert!(
                matches!(read(&place, || BEFORE), Saved::Unreadable { account: None }),
                "{json}"
            );
        }
    }

    #[test]
    fn a_file_that_is_not_regular_or_too_large_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(AUTH_FILE)).unwrap();
        let place = Place::of(dir.path(), &Environment::default()).unwrap();
        assert_eq!(super::account(&place), Some(Account::NotRead));
        // The login padded to `length` bytes of the whole file.
        let padded = |length: usize| {
            let login = login(&token(), USER, EXPIRY);
            let bare = saved(&format!(r#"{},"padding":""}}"#, &login[..login.len() - 1]));
            let padding = "x".repeat(length - bare.len());
            let login = format!(r#"{},"padding":"{padding}"}}"#, &login[..login.len() - 1]);
            saved(&login)
        };
        let json = padded(SAVED_MAX + 1);
        assert_eq!(json.len(), SAVED_MAX + 1);
        let (_dir, place) = home(&json);
        assert_eq!(super::account(&place), Some(Account::NotRead));
        let (_dir, place) = home(&padded(SAVED_MAX));
        assert!(matches!(read(&place, || BEFORE), Saved::Valid(_)));
    }

    /// What a login holds besides its expiry, which is shown as a time.
    pub(crate) const HIDDEN: [&str; 6] = [
        crate::token_usage::tests::SIGNATURE,
        USER,
        REFRESH,
        EMAIL,
        "synthetic-team",
        "example.invalid",
    ];

    #[test]
    fn no_debug_output_holds_the_token_or_the_account() {
        let (_dir, place) = home(&valid());
        for now in [BEFORE, EXPIRY_MS] {
            let text = format!("{:?}", read(&place, || now));
            for secret in HIDDEN.iter().copied().chain([token().as_str()]) {
                assert!(!text.contains(secret), "{text}");
            }
        }
    }
}
