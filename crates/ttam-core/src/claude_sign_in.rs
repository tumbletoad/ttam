//! The saved sign-in of a Claude Code home, read to ask Claude's usage
//! service: the home's `.credentials.json`, where Claude Code keeps its
//! sign-in on Windows and Linux, beside the home's account file, and on
//! macOS the same JSON in the keychain, when TTAM reads that. The whole
//! credentials file, which also holds the refresh token and the sign-ins of
//! MCP servers, is read into a buffer that is zeroed after; of it only the
//! access token, its expiry, its scopes and the account and organization the
//! sign-in is for are taken.
//! Of the account file only the account and organization it names and the
//! switch that moves the sign-in into Windows Credential Manager are taken.
//! Nothing is read where TTAM's environment or a file it looks for says
//! that Claude Code may sign in with something else (docs/design.md).

use crate::files::{Stamp, native_stamp};
use crate::http::Cancel;
use crate::keychain::{self, Item, Keychain};
use crate::secret::{Raw, file};
use crate::sign_in::{Account, AccountId};
use crate::token_usage::{self, Failure, Object, Token, Unread, lenient, object};
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub(crate) const CREDENTIALS_FILE: &str = ".credentials.json";
/// The largest account file read.
pub(crate) const CLAUDE_MAX: usize = 4 * 1024 * 1024;
/// The largest credentials file read. Claude Code writes under 1 KiB for its
/// own sign-in, more with the sign-ins of MCP servers beside it.
const CREDENTIALS_MAX: usize = 256 * 1024;
/// A file in the home that Claude Code may take as its account file, and
/// reads its switches from first, when the home has it.
const LEGACY_CONFIG: &str = ".config.json";
/// The most entries of a home looked through for that file's exact name.
const LISTED_MAX: usize = 4096;
/// A token that expires within this is asked with no more: Claude Code
/// renews it first.
const EXPIRY_MARGIN_MS: u64 = 60 * 1000;

/// Whether a token that expires at `expires_at_ms` expires too soon, at
/// `now_ms`, to be asked with.
pub(crate) fn expiring(expires_at_ms: u64, now_ms: u64) -> bool {
    expires_at_ms <= now_ms.saturating_add(EXPIRY_MARGIN_MS)
}
/// The scopes Claude Code 2.1.330 requires of a sign-in before it asks the
/// usage service; without them it says that the usage is not available.
const USAGE_SCOPES: [&str; 2] = ["user:inference", "user:profile"];

/// Where Claude Code takes a token or a key on Linux before the saved
/// sign-in, when a file of it is there.
const REMOTE: &str = "/home/claude/.claude/remote";
const REMOTE_FILES: [&str; 2] = [".oauth_token", ".api_key"];

/// The families of variables, by the start of their names, under which
/// Claude Code 2.1.330 may use another sign-in than the home's credentials
/// file: it is handed a token, a key or an account, uses another provider
/// or service address, a profile or a federation, its plain mode (which
/// reads no saved login), another place for its sign-in, another sign-in
/// address, or a host that manages its sign-in. A name of a family counts
/// also when Claude Code does not read it yet, so that a variable it adds
/// later is covered. TTAM reads no sign-in for the resets where one is set in
/// its own environment, and the usage query's Claude Code receives none. A
/// home whose settings file sets one shows no account
/// ([`crate::claude_settings`]), by the first of them it sets.
const FAMILIES: [&str; 47] = [
    // A token, a key or an account handed over.
    "ANTHROPIC_API_KEY",
    // May carry an Authorization or x-api-key header.
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_IDENTITY_TOKEN",
    "CLAUDE_CODE_OAUTH_",
    "CLAUDE_CODE_API_KEY_",
    "CLAUDE_CODE_GATEWAY_TOKEN",
    "CLAUDE_CODE_SESSION_ACCESS_",
    "CLAUDE_CODE_SESSIONS_OAUTH_",
    "CLAUDE_CODE_WEBSOCKET_AUTH_",
    "CLAUDE_SESSION_INGRESS_",
    "CCR_AGENT_PROXY_",
    "CLAUDE_BG_",
    "CLAUDE_CODE_ACCOUNT_",
    "CLAUDE_CODE_ORGANIZATION_",
    "CLAUDE_CODE_USER_EMAIL",
    "CLAUDE_CODE_LAUNCHER_",
    "CLAUDE_CODE_HFI_",
    // Another provider or service address.
    "CLAUDE_CODE_USE_",
    "AWS_BEARER_TOKEN_BEDROCK",
    "ANTHROPIC_BEDROCK_",
    "ANTHROPIC_VERTEX_",
    "ANTHROPIC_FOUNDRY_",
    "ANTHROPIC_AWS_",
    "ANTHROPIC_GOOGLE_CLOUD_",
    "CLOUD_ML_REGION",
    "ANTHROPIC_UNIX_SOCKET",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_API_BASE_URL",
    // A profile or a federation.
    "ANTHROPIC_PROFILE",
    "ANTHROPIC_CONFIG_DIR",
    "ANTHROPIC_FEDERATION_",
    "ANTHROPIC_ORGANIZATION_",
    "ANTHROPIC_WORKSPACE_",
    "ANTHROPIC_SERVICE_ACCOUNT_",
    "CLAUDE_CODE_FEDERATION_",
    // The plain mode.
    "CLAUDE_CODE_SIMPLE",
    // Another place for the sign-in, or a forced one.
    "CLAUDE_SECURESTORAGE_",
    "CLAUDE_CODE_FORCE_WINDOWS_",
    // Another sign-in address.
    "CLAUDE_CODE_CUSTOM_OAUTH_",
    "CLAUDE_LOCAL_OAUTH_",
    // A host that manages the sign-in.
    "CLAUDE_CODE_PROVIDER_",
    "CLAUDE_CODE_HOST_AUTH_",
    "CLAUDE_CODE_HOST_CREDS_",
    "CLAUDE_CODE_HOST_OWNED_",
    "CLAUDE_CODE_SDK_HAS_",
    "CLAUDE_CODE_REMOTE",
];
/// Variables named as one of the [`FAMILIES`] that pick no sign-in: they
/// choose a tool or a prompt, or how long a key helper's answer holds.
const NOT_A_SIGN_IN: [&str; 6] = [
    "CLAUDE_CODE_API_KEY_HELPER_TTL_MS",
    "CLAUDE_CODE_SIMPLE_SYSTEM_PROMPT",
    "CLAUDE_CODE_USE_CCR_V2",
    "CLAUDE_CODE_USE_COWORK_PLUGINS",
    "CLAUDE_CODE_USE_NATIVE_FILE_SEARCH",
    "CLAUDE_CODE_USE_POWERSHELL_TOOL",
];

/// Whether Claude Code, started with TTAM's environment, may sign in with
/// something other than the credentials file. Only that is kept. Outside
/// tests only [`Environment::inherited`] makes one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct Environment {
    other_sign_in: bool,
    /// On macOS Claude Code keeps the sign-in in the keychain, which TTAM
    /// reads unless that is turned off.
    pub(crate) keychain: bool,
}

impl Environment {
    pub(crate) fn inherited() -> Self {
        Self {
            other_sign_in: sets_a_family(std::env::vars_os()),
            keychain: cfg!(target_os = "macos"),
        }
    }

    /// Of the variables `variables` alone, as on a system without a
    /// keychain.
    #[cfg(test)]
    pub(crate) fn of<N: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(
        variables: impl IntoIterator<Item = (N, V)>,
    ) -> Self {
        Self {
            other_sign_in: sets_a_family(variables),
            keychain: false,
        }
    }
}

/// Whether `variables` set one of the [`FAMILIES`]: with any value but an
/// empty one, which Claude Code takes as unset.
fn sets_a_family<N: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(
    variables: impl IntoIterator<Item = (N, V)>,
) -> bool {
    variables.into_iter().any(|(name, value)| {
        !value.as_ref().is_empty() && name.as_ref().to_str().and_then(family).is_some()
    })
}

/// One of the [`FAMILIES`]: its place there, then the start of its names.
pub(crate) type Family = (usize, &'static str);

/// Which of the [`FAMILIES`] the variable `name` is of, if any.
///
/// Without regard to ASCII case: Windows finds a variable under any case of
/// its name and lists it as it was set. Elsewhere this can only leave a
/// sign-in unread, or keep from the query a variable it would not read.
pub(crate) fn family(name: &str) -> Option<Family> {
    if NOT_A_SIGN_IN
        .iter()
        .any(|other| name.eq_ignore_ascii_case(other))
    {
        return None;
    }
    let name = name.as_bytes();
    FAMILIES.into_iter().enumerate().find(|(_, family)| {
        name.get(..family.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(family.as_bytes()))
    })
}

/// Keep every variable of the [`FAMILIES`] from the Claude Code that
/// `command` starts, whether it would inherit it from TTAM's environment
/// or `command` sets it: under one it may answer for another sign-in than
/// the home's. Everything else, such as a proxy, still reaches it.
pub(crate) fn without_other_sign_ins(command: &mut std::process::Command) {
    let names: Vec<std::ffi::OsString> = std::env::vars_os()
        .map(|(name, _)| name)
        .chain(
            command
                .get_envs()
                .filter(|(_, value)| value.is_some())
                .map(|(name, _)| name.to_os_string()),
        )
        .filter(|name| name.to_str().and_then(family).is_some())
        .collect();
    for name in names {
        command.env_remove(name);
    }
}

/// The account file Claude Code 2.1.330 takes in the home `home`, whose
/// account file without a legacy one is `main`. `None` where TTAM cannot
/// tell which file that is.
pub(crate) fn account_file(home: &Path, main: PathBuf) -> Option<PathBuf> {
    let legacy = home.join(LEGACY_CONFIG);
    match legacy_taken(std::fs::symlink_metadata(&legacy), || listed(home))? {
        true => Some(legacy),
        false => Some(main),
    }
}

/// Whether the legacy file that a look found as `look` is the account file:
/// not when nothing has its name, or what has it is neither a file nor a
/// link, which Claude Code does not take; it is when it is a non-empty file
/// that `listed` shows under exactly that name. Anything else Claude Code
/// decides on what TTAM does not follow: a link, an empty file, another
/// spelling of the name, a look or a listing that fails.
fn legacy_taken(
    look: std::io::Result<std::fs::Metadata>,
    listed: impl FnOnce() -> Option<bool>,
) -> Option<bool> {
    match look {
        Err(error) => (error.kind() == std::io::ErrorKind::NotFound).then_some(false),
        Ok(metadata) if metadata.file_type().is_symlink() => None,
        Ok(metadata) if !metadata.is_file() => Some(false),
        Ok(metadata) if metadata.len() > 0 => listed().and_then(|exact| exact.then_some(true)),
        Ok(_) => None,
    }
}

/// Whether the folder `home` lists [`LEGACY_CONFIG`] under that exact name,
/// within [`LISTED_MAX`] entries: on a file system that ignores case, a
/// look finds it under another spelling too.
fn listed(home: &Path) -> Option<bool> {
    let mut entries = std::fs::read_dir(home).ok()?;
    for _ in 0..LISTED_MAX {
        let Some(entry) = entries.next() else {
            return Some(false);
        };
        if entry.ok()?.file_name() == LEGACY_CONFIG {
            return Some(true);
        }
    }
    None
}

/// Where a Claude home's sign-in is saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    home: PathBuf,
    credentials: PathBuf,
    account_file: PathBuf,
    remote: PathBuf,
    environment: Environment,
    /// The keychain, when TTAM reads it, and the home's item in it: `None`
    /// where TTAM cannot name that as Claude Code does.
    keychain: Option<(Keychain, Option<Item>)>,
}

impl Place {
    /// The sign-in of the home `home`, whose account file is `account_file`,
    /// as Claude Code finds it in `environment`.
    pub(crate) fn of(home: &Path, account_file: PathBuf, environment: &Environment) -> Self {
        Self {
            home: home.to_path_buf(),
            credentials: home.join(CREDENTIALS_FILE),
            account_file,
            remote: PathBuf::from(REMOTE),
            environment: *environment,
            keychain: None,
        }
    }

    /// This place, whose sign-in in the macOS keychain is `item` of
    /// `keychain`, when TTAM reads that.
    pub(crate) fn with_keychain(self, keychain: Option<(Keychain, Option<Item>)>) -> Self {
        Self { keychain, ..self }
    }

    /// The keychain and the item the sign-in is read from, when Claude Code
    /// keeps it in the macOS keychain and TTAM reads that.
    fn keychain(&self) -> Option<&(Keychain, Option<Item>)> {
        self.keychain.as_ref().filter(|_| self.environment.keychain)
    }

    /// Whether the sign-in is read from the macOS keychain.
    pub(crate) fn reads_keychain(&self) -> bool {
        self.keychain().is_some()
    }

    /// This place, with Claude Code's remote sign-in files in `remote`.
    #[cfg(test)]
    pub(crate) fn with_remote(self, remote: PathBuf) -> Self {
        Self { remote, ..self }
    }

    /// The stamps of the account file and the credentials file, or why the
    /// sign-in is not read, as far as can be told before the account file
    /// is read: Claude Code's environment may give it another sign-in, a
    /// legacy `.config.json` in the home may be the account file it reads,
    /// and otherwise on macOS it is the keychain, which has no stamp. A look
    /// for one of those files that fails leaves the sign-in untold. Each
    /// comparison of the stamps looks for those files again, since one may
    /// appear at any time.
    pub(crate) fn look(&self) -> Result<Stamps, Failure> {
        if self.environment.other_sign_in {
            return Err(Failure::NotReadHere(Unread::Elsewhere));
        }
        let remote = REMOTE_FILES
            .iter()
            .filter(|_| cfg!(target_os = "linux"))
            .map(|file| self.remote.join(file));
        let mut failed = false;
        for path in std::iter::once(self.home.join(LEGACY_CONFIG)).chain(remote) {
            match found(std::fs::symlink_metadata(path)) {
                Some(true) => return Err(Failure::NotReadHere(Unread::Elsewhere)),
                Some(false) => {}
                None => failed = true,
            }
        }
        if failed {
            Err(Failure::SignInUnreadable)
        } else if self.reads_keychain() {
            Ok(Stamps([native_stamp(&self.account_file), None]))
        } else if self.environment.keychain {
            Err(Failure::NotReadHere(Unread::Keyring))
        } else {
            Ok(Stamps(
                [&self.account_file, &self.credentials].map(|path| native_stamp(path)),
            ))
        }
    }
}

/// Whether a look finds the file. Only a look that finds nothing confirms
/// that it is not there: one that fails otherwise, for want of a permission
/// say, tells neither.
fn found(look: std::io::Result<std::fs::Metadata>) -> Option<bool> {
    match look {
        Ok(_) => Some(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// Who a Claude sign-in is for: the account together with the organization,
/// since one account signs in to several organizations, each with its own
/// plan, limits and resets. Without an account it names no one.
pub(crate) fn identity(account: Option<&str>, organization: Option<&str>) -> Account {
    Account::within(
        account,
        organization.filter(|organization| !organization.is_empty()),
    )
}

/// The identity of a non-empty `account` in a non-empty `organization`.
fn tied(account: Option<&str>, organization: Option<&str>) -> Option<AccountId> {
    let organization = organization.filter(|organization| !organization.is_empty())?;
    match identity(account, Some(organization)) {
        Account::Named(id) => Some(id),
        _ => None,
    }
}

/// Whether an ID the credentials supply, `supplied`, is another than the
/// account file's `named`. An empty or absent one supplies none.
fn contradicts(supplied: Option<&str>, named: Option<&str>) -> bool {
    supplied.is_some_and(|supplied| !supplied.is_empty() && Some(supplied) != named)
}

/// A keyed hash of a token or an ID: SipHash-1-3 with a key drawn once per
/// run and never written, so that it tells two values apart within the run
/// and cannot be checked against a value outside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fingerprint(u64);

pub(crate) fn fingerprint(bytes: &[u8]) -> Fingerprint {
    use std::hash::BuildHasher;
    static KEY: std::sync::OnceLock<std::hash::RandomState> = std::sync::OnceLock::new();
    Fingerprint(KEY.get_or_init(std::hash::RandomState::new).hash_one(bytes))
}

/// Which sign-ins a reader takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    /// Only one whose credentials name the account and organization of the
    /// account file, for a reader that has nothing else to tie it to them,
    /// and that has not expired.
    Named,
    /// Any whose account file names an account and an organization, for a
    /// reader that proves whose the token is before it asks with it. Its
    /// scopes must allow the usage. It is handed over whatever its expiry:
    /// the reader decides by [`expiring`], and an expired token is the one
    /// a renewal is for.
    Proven,
}

/// What a home's saved sign-in says.
pub type Saved = token_usage::Saved<Kind>;

/// A sign-in of the account and organization its account file names, as
/// its [`Rule`] takes it.
pub type SignIn = token_usage::SignIn<Kind>;

/// What a reader knows of a Claude sign-in besides its token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kind {
    /// The stamps its files had before they were read.
    pub stamps: Stamps,
    /// The credentials themselves name the account and organization: the
    /// token can be tied to them without asking whose it is.
    pub named: bool,
}

/// The stamps of a home's account file and credentials file, which tell a
/// change of either between two looks: the file it is, its change time and
/// its size.
#[derive(Clone, PartialEq, Eq)]
pub struct Stamps([Option<Stamp>; 2]);

impl std::fmt::Debug for Stamps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Stamps")
    }
}

impl Stamps {
    /// The credentials file's stamp, which Claude Code changes when it
    /// renews the sign-in.
    pub(crate) fn credentials(&self) -> Option<&Stamp> {
        self.0[1].as_ref()
    }
}

/// The sign-in saved in `place` that `rule` takes, as of the time `clock`
/// gives once it was read. The two files are read one after the other.
/// `None` when either changed from before the first read to after the
/// second, or could not be opened or read for the moment, as while another
/// process holds it: that says nothing of what the files hold. `cancel`
/// stops a read of the keychain.
pub fn read_whole(
    place: &Place,
    rule: Rule,
    cancel: Cancel<'_>,
    clock: impl FnOnce() -> u64,
) -> Option<Saved> {
    let before = match place.look() {
        Ok(before) => before,
        Err(failure) => return Some(not_read(failure)),
    };
    let saved = read_files(place, rule, cancel, clock, &before)?;
    match place.look() {
        Ok(after) if after == before => Some(saved),
        Ok(_) => None,
        Err(failure) => Some(not_read(failure)),
    }
}

/// What is saved, as far as TTAM knows, where `failure` keeps it from
/// reading the sign-in.
fn not_read(failure: Failure) -> Saved {
    match failure {
        Failure::NotReadHere(unread) => Saved::NotReadableHere(unread),
        _ => Saved::Unreadable {
            account: Some(Account::NotRead),
        },
    }
}

/// The account file is read first: when it moves the sign-in into Windows
/// Credential Manager, the credentials file, which may still hold an older
/// one, is not read.
fn read_files(
    place: &Place,
    rule: Rule,
    cancel: Cancel<'_>,
    clock: impl FnOnce() -> u64,
    stamps: &Stamps,
) -> Option<Saved> {
    let account_file = match file(&place.account_file, CLAUDE_MAX) {
        Raw::Found(secret) => match object::<AccountFile>(secret.bytes()) {
            Some(account_file) => account_file,
            None => return Some(Saved::Unreadable { account: None }),
        },
        Raw::Missing => AccountFile::default(),
        Raw::NotRead => return Some(Saved::Unreadable { account: None }),
        Raw::Failed => return None,
    };
    if cfg!(windows) && account_file.credential_manager() {
        return Some(Saved::NotReadableHere(Unread::Keyring));
    }
    let credentials = match place.keychain() {
        Some((keychain, Some(item))) => match keychain.read(item, CREDENTIALS_MAX, cancel) {
            keychain::Read::Found(secret) => Raw::Found(secret),
            keychain::Read::NotFound => {
                return Some(Saved::NotReadableHere(Unread::NotInKeychain));
            }
            keychain::Read::Withheld => return Some(Saved::NotReadableHere(Unread::Withheld)),
        },
        // Claude Code reads it, as without the keychain.
        Some((_, None)) => return Some(Saved::NotReadableHere(Unread::Elsewhere)),
        None => file(&place.credentials, CREDENTIALS_MAX),
    };
    Some(match credentials {
        Raw::Found(secret) => parse(secret.bytes(), rule, clock(), &account_file, stamps),
        Raw::Missing => Saved::Missing,
        Raw::NotRead => Saved::Unreadable {
            account: Some(Account::NotRead),
        },
        Raw::Failed => return None,
    })
}

/// The sign-in in `bytes` as of `now_ms`, as `rule` takes it. The row's
/// identity comes from the account file, which without an account and an
/// organization names no one. Credentials that name another account or
/// organization than the account file, also only one of the two, are not
/// used; ones that name none are, under [`Rule::Proven`] only. Files that
/// name different ones say what the account file names, which is what a
/// check sees.
fn parse(
    bytes: &[u8],
    rule: Rule,
    now_ms: u64,
    account_file: &AccountFile,
    stamps: &Stamps,
) -> Saved {
    let Some(Credentials {
        oauth: Object(oauth),
    }) = object::<Credentials>(bytes)
    else {
        return Saved::Unreadable { account: None };
    };
    let Some(oauth) = oauth else {
        return Saved::Missing;
    };
    let named = account_file.oauth_account.0.as_ref();
    let named_account = named.and_then(|named| named.account_uuid.as_deref());
    let named_organization = named.and_then(|named| named.organization_uuid.as_deref());
    let Some(id) = tied(named_account, named_organization) else {
        return Saved::Unnamed;
    };
    let saved = tied(
        oauth.account_uuid.as_deref(),
        oauth.organization_uuid.as_deref(),
    );
    if rule == Rule::Named && saved.is_none() {
        return Saved::Unnamed;
    }
    let damaged = Saved::Unreadable {
        account: Some(Account::Named(id)),
    };
    let (Some(Token(token)), Some(expires_at_ms)) = (oauth.access_token, oauth.expires_at) else {
        return damaged;
    };
    if contradicts(oauth.account_uuid.as_deref(), named_account)
        || contradicts(oauth.organization_uuid.as_deref(), named_organization)
    {
        return damaged;
    }
    match rule {
        Rule::Proven if oauth.scopes == Scopes::Without => Saved::WithoutQuota {
            account: Account::Named(id),
        },
        Rule::Named if expires_at_ms <= now_ms => Saved::Expired { account: id },
        _ => Saved::Valid(SignIn {
            token,
            expires_at_ms,
            kind: Kind {
                stamps: stamps.clone(),
                named: saved == Some(id),
            },
            account: id,
        }),
    }
}

/// What a sign-in's saved scopes say of its usage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Scopes {
    /// No list of them: the usage is asked.
    #[default]
    Unstated,
    /// Every one of [`USAGE_SCOPES`].
    Usage,
    /// A list without one of them.
    Without,
}

impl<'de> Deserialize<'de> for Scopes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Not a secret: read whole.
        Ok(match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Array(scopes) => {
                let has = |wanted: &str| scopes.iter().any(|scope| scope.as_str() == Some(wanted));
                if USAGE_SCOPES.iter().all(|wanted| has(wanted)) {
                    Self::Usage
                } else {
                    Self::Without
                }
            }
            _ => Self::Unstated,
        })
    }
}

// The fields read. A field of an unexpected type reads as absent, except
// the token: one that cannot be read leaves the file unread.
#[derive(Deserialize)]
struct Credentials {
    #[serde(default, rename = "claudeAiOauth")]
    oauth: Object<Oauth>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Oauth {
    #[serde(default)]
    access_token: Option<Token>,
    #[serde(default, deserialize_with = "lenient")]
    expires_at: Option<u64>,
    #[serde(default, deserialize_with = "lenient")]
    account_uuid: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    organization_uuid: Option<String>,
    #[serde(default)]
    scopes: Scopes,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountFile {
    #[serde(default)]
    oauth_account: Object<SavedAccount>,
    /// Claude Code reads its switches from the first of these that is set.
    #[serde(default)]
    cached_growth_book_features: Option<Object<Switches>>,
    #[serde(default)]
    cached_feature_flags: Option<Object<Switches>>,
}

impl AccountFile {
    fn credential_manager(&self) -> bool {
        self.cached_growth_book_features
            .as_ref()
            .or(self.cached_feature_flags.as_ref())
            .and_then(|switches| switches.0.as_ref())
            .is_some_and(|switches| switches.credential_manager == Some(true))
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedAccount {
    #[serde(default, deserialize_with = "lenient")]
    account_uuid: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    organization_uuid: Option<String>,
}

#[derive(Deserialize)]
struct Switches {
    #[serde(
        default,
        rename = "tengu_windows_credman",
        deserialize_with = "lenient"
    )]
    credential_manager: Option<bool>,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const TOKEN: &str = "sk-ant-oat01-synthetic-access-0001";
    pub(crate) const REFRESH: &str = "sk-ant-ort01-synthetic-refresh-0001";
    pub(crate) const ACCOUNT: &str = "00000000-0000-4000-8000-00000000c1a0";
    pub(crate) const ORGANIZATION: &str = "00000000-0000-4000-8000-00000000c0a0";
    pub(crate) const EXPIRES_AT_MS: u64 = 4_000_000_000_000;
    /// What no output may hold.
    pub(crate) const HIDDEN: [&str; 4] = [TOKEN, REFRESH, ACCOUNT, ORGANIZATION];

    /// Keeps the file at `path` from being opened, without a change of its
    /// stamp, until it is dropped: as another process that holds it does.
    pub(crate) struct Held {
        #[cfg(windows)]
        _file: std::fs::File,
        #[cfg(unix)]
        path: PathBuf,
    }

    pub(crate) fn hold(path: &Path) -> Held {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(path)
                .unwrap();
            Held { _file: file }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
            Held { path: path.into() }
        }
    }

    #[cfg(unix)]
    impl Drop for Held {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        }
    }

    /// Invented credentials in the shape Claude Code 2.1.330 saves, with
    /// the sign-in of an MCP server beside its own.
    pub(crate) fn credentials(account: Option<&str>, expires_at_ms: u64) -> String {
        credentials_for(account, account.map(|_| ORGANIZATION), expires_at_ms)
    }

    /// Invented credentials of `account` in `organization`, each left out
    /// when `None`.
    pub(crate) fn credentials_for(
        account: Option<&str>,
        organization: Option<&str>,
        expires_at_ms: u64,
    ) -> String {
        let account = [("accountUuid", account), ("organizationUuid", organization)]
            .into_iter()
            .filter_map(|(key, value)| Some(format!(r#","{key}":"{}""#, value?)))
            .collect::<String>();
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"{TOKEN}","refreshToken":"{REFRESH}","expiresAt":{expires_at_ms},"refreshTokenExpiresAt":4100000000000,"scopes":["user:inference","user:profile"],"subscriptionType":"max","subscriptionTypeSource":"profile","rateLimitTier":"default_claude_max_20x"{account}}},"mcpOAuth":{{"synthetic|0001":{{"accessToken":"synthetic-mcp-token"}}}}}}"#
        )
    }

    /// An invented account file of `account` in `organization`, with the
    /// switch of Windows Credential Manager set to `credential_manager`.
    pub(crate) fn account_file(
        account: &str,
        organization: &str,
        credential_manager: bool,
    ) -> String {
        format!(
            r#"{{"oauthAccount":{{"accountUuid":"{account}","organizationUuid":"{organization}","emailAddress":"someone@example.invalid"}},"cachedGrowthBookFeatures":{{"tengu_windows_credman":{credential_manager},"tengu_other":1}},"primaryApiKey":"sk-ant-api03-synthetic"}}"#
        )
    }

    /// Who `account` in [`ORGANIZATION`] is.
    pub(crate) fn id(account: &str) -> AccountId {
        let Account::Named(id) = identity(Some(account), Some(ORGANIZATION)) else {
            unreachable!("a name names its account");
        };
        id
    }

    struct Home {
        // Held so that the folder outlives the place.
        dir: tempfile::TempDir,
        place: Place,
    }

    fn home(credentials: Option<&str>, account_file: Option<&str>) -> Home {
        let dir = tempfile::tempdir().unwrap();
        if let Some(credentials) = credentials {
            std::fs::write(dir.path().join(CREDENTIALS_FILE), credentials).unwrap();
        }
        let account_path = dir.path().join(".claude.json");
        if let Some(account_file) = account_file {
            std::fs::write(&account_path, account_file).unwrap();
        }
        let place = Place::of(dir.path(), account_path, &Environment::default());
        Home { dir, place }
    }

    fn saved(credentials: Option<&str>, account_file: Option<&str>) -> Saved {
        let home = home(credentials, account_file);
        read_whole(&home.place, Rule::Named, &[], || EXPIRES_AT_MS - 1).expect("steady files")
    }

    fn of_account() -> String {
        account_file(ACCOUNT, ORGANIZATION, false)
    }

    #[test]
    fn a_sign_in_that_names_the_rows_account_and_organization_is_valid() {
        let saved = saved(
            Some(&credentials(Some(ACCOUNT), EXPIRES_AT_MS)),
            Some(&of_account()),
        );
        let Saved::Valid(sign_in) = saved else {
            panic!("{saved:?}");
        };
        assert!(sign_in.token.is(TOKEN));
        assert_eq!(sign_in.account, id(ACCOUNT));
        assert_eq!(sign_in.expires_at_ms, EXPIRES_AT_MS);
        let shown = format!("{:?}", Saved::Valid(sign_in));
        assert!(
            HIDDEN.iter().all(|hidden| !shown.contains(hidden)),
            "{shown}"
        );
    }

    #[test]
    fn a_sign_in_is_used_only_when_both_files_name_the_same_account_and_organization() {
        const OTHER_ACCOUNT: &str = "00000000-0000-4000-8000-00000000c1a1";
        const OTHER_ORGANIZATION: &str = "00000000-0000-4000-8000-00000000c0a1";
        // The credentials' account and organization, the account file's,
        // and what the sign-in says: a sign-in, or what it says of the
        // account that a check reads from the account file.
        type Case<'a> = (
            Option<&'a str>,
            Option<&'a str>,
            &'a str,
            &'a str,
            Option<Account>,
        );
        let table: [Case; 9] = [
            (
                Some(ACCOUNT),
                Some(ORGANIZATION),
                ACCOUNT,
                ORGANIZATION,
                None,
            ),
            // Saved without the account or the organization it is for.
            (None, None, ACCOUNT, ORGANIZATION, Some(Account::Unnamed)),
            (
                Some(ACCOUNT),
                None,
                ACCOUNT,
                ORGANIZATION,
                Some(Account::Unnamed),
            ),
            (
                None,
                Some(ORGANIZATION),
                ACCOUNT,
                ORGANIZATION,
                Some(Account::Unnamed),
            ),
            (
                Some(ACCOUNT),
                Some(""),
                ACCOUNT,
                ORGANIZATION,
                Some(Account::Unnamed),
            ),
            // An account file without them: two missing are not equal.
            (
                Some(ACCOUNT),
                Some(ORGANIZATION),
                ACCOUNT,
                "",
                Some(Account::Unnamed),
            ),
            (
                Some(ACCOUNT),
                Some(ORGANIZATION),
                "",
                ORGANIZATION,
                Some(Account::Unnamed),
            ),
            // The account file names another account or organization.
            (
                Some(ACCOUNT),
                Some(ORGANIZATION),
                OTHER_ACCOUNT,
                ORGANIZATION,
                Some(identity(Some(OTHER_ACCOUNT), Some(ORGANIZATION))),
            ),
            (
                Some(ACCOUNT),
                Some(ORGANIZATION),
                ACCOUNT,
                OTHER_ORGANIZATION,
                Some(identity(Some(ACCOUNT), Some(OTHER_ORGANIZATION))),
            ),
        ];
        for (account, organization, file_account, file_organization, says) in table {
            let credentials = credentials_for(account, organization, EXPIRES_AT_MS);
            let file = account_file(file_account, file_organization, false);
            let saved = saved(Some(&credentials), Some(&file));
            match says {
                None => assert!(
                    matches!(&saved, Saved::Valid(sign_in) if sign_in.account == id(ACCOUNT)),
                    "{saved:?}"
                ),
                Some(says) => assert!(
                    !matches!(saved, Saved::Valid(_)) && saved.account() == Some(says),
                    "{credentials} {file}: {saved:?}"
                ),
            }
        }
        // An account file without the account object leaves it unnamed too.
        assert!(matches!(
            saved(Some(&credentials(Some(ACCOUNT), EXPIRES_AT_MS)), Some("{}")),
            Saved::Unnamed
        ));
    }

    #[test]
    fn an_expired_missing_or_damaged_sign_in_says_so() {
        assert!(matches!(
            saved(Some(&credentials(Some(ACCOUNT), EXPIRES_AT_MS - 1)), Some(&of_account())),
            Saved::Expired { account } if account == id(ACCOUNT)
        ));
        assert!(matches!(saved(None, Some(&of_account())), Saved::Missing));
        assert!(matches!(
            saved(Some(r#"{"mcpOAuth":{}}"#), Some(&of_account())),
            Saved::Missing
        ));
        for damaged in [
            credentials(Some(ACCOUNT), EXPIRES_AT_MS)
                .replace(r#""expiresAt":4000000000000"#, r#""expiresAt":"soon""#),
            credentials(Some(ACCOUNT), EXPIRES_AT_MS)
                .replace(&format!(r#""accessToken":"{TOKEN}","#), ""),
        ] {
            assert!(
                matches!(
                    saved(Some(&damaged), Some(&of_account())),
                    Saved::Unreadable { account: Some(_) }
                ),
                "{damaged}"
            );
        }
        for unreadable in [
            r#"{"claudeAiOauth":{"accessT"#.to_string(),
            "[]".into(),
            // Saved with a JSON escape, which Claude Code does not write.
            credentials(Some(ACCOUNT), EXPIRES_AT_MS).replace("sk-ant-oat01", r"sk\u002dant-oat01"),
        ] {
            assert!(
                matches!(
                    saved(Some(&unreadable), Some(&of_account())),
                    Saved::Unreadable { account: None }
                ),
                "{unreadable}"
            );
        }
        // A list where the sign-in's object is meant is not read by position.
        assert!(matches!(
            saved(
                Some(&format!(
                    r#"{{"claudeAiOauth":["{TOKEN}",{EXPIRES_AT_MS}]}}"#
                )),
                Some(&of_account())
            ),
            Saved::Missing
        ));
    }

    /// A reader that proves whose a token is takes credentials that name no
    /// account, with the scopes the usage needs (or no list of them), also
    /// once they expire, which it asks with no more from a minute before;
    /// one that names another account or organization than the account
    /// file, also only one of the two, is still not used, and an account
    /// file without an organization still names no one.
    #[test]
    fn a_proving_reader_takes_a_sign_in_without_ids_with_its_scopes_and_its_expiry() {
        let file = of_account();
        let proven = |credentials: &str, file: &str, now: u64| {
            let home = home(Some(credentials), Some(file));
            read_whole(&home.place, Rule::Proven, &[], || now).expect("steady files")
        };
        let unnamed = credentials(None, EXPIRES_AT_MS);
        assert!(matches!(
            proven(&unnamed, &file, 0),
            Saved::Valid(sign_in) if sign_in.account == id(ACCOUNT)
        ));
        assert!(matches!(saved(Some(&unnamed), Some(&file)), Saved::Unnamed));
        assert!(matches!(
            proven(&unnamed, &file, EXPIRES_AT_MS + 1),
            Saved::Valid(sign_in) if sign_in.expires_at_ms == EXPIRES_AT_MS && !sign_in.kind.named
        ));
        assert!(!expiring(EXPIRES_AT_MS, EXPIRES_AT_MS - 60_001));
        assert!(expiring(EXPIRES_AT_MS, EXPIRES_AT_MS - 60_000));
        assert!(matches!(
            proven(&credentials(Some(ACCOUNT), EXPIRES_AT_MS), &file, 0),
            Saved::Valid(sign_in) if sign_in.kind.named
        ));
        const OTHER_ACCOUNT: &str = "00000000-0000-4000-8000-00000000c1a1";
        const OTHER_ORGANIZATION: &str = "00000000-0000-4000-8000-00000000c0a1";
        for (account, organization) in [
            (Some(OTHER_ACCOUNT), Some(ORGANIZATION)),
            (Some(ACCOUNT), Some(OTHER_ORGANIZATION)),
            // One ID alone is checked too.
            (Some(OTHER_ACCOUNT), None),
            (None, Some(OTHER_ORGANIZATION)),
        ] {
            let other = credentials_for(account, organization, EXPIRES_AT_MS);
            assert!(
                matches!(
                    proven(&other, &file, 0),
                    Saved::Unreadable { account: Some(account) } if account == Account::Named(id(ACCOUNT))
                ),
                "{account:?} {organization:?}"
            );
        }
        // One ID alone that agrees ties nothing by itself.
        for (account, organization) in [(Some(ACCOUNT), None), (None, Some(ORGANIZATION))] {
            let partly = credentials_for(account, organization, EXPIRES_AT_MS);
            assert!(matches!(
                proven(&partly, &file, 0),
                Saved::Valid(sign_in) if !sign_in.kind.named
            ));
        }
        let no_organization = account_file(ACCOUNT, "", false);
        assert!(matches!(
            proven(&unnamed, &no_organization, 0),
            Saved::Unnamed
        ));
        let scopes = r#""scopes":["user:inference","user:profile"]"#;
        assert!(unnamed.contains(scopes));
        for (listed, usable) in [
            (
                r#""scopes":["user:profile","user:inference","user:sessions"]"#,
                true,
            ),
            (r#""scopes":null"#, true),
            (r#""scopes":["user:inference"]"#, false),
            (r#""scopes":["user:profile",7]"#, false),
        ] {
            // Checked before the expiry: nothing to renew for.
            let expired = credentials(None, 1).replace(scopes, listed);
            let found = proven(&expired, &file, 2);
            if usable {
                assert!(
                    matches!(found, Saved::Valid(ref sign_in) if sign_in.expires_at_ms == 1),
                    "{listed}: {found:?}"
                );
            } else {
                assert!(
                    matches!(found, Saved::WithoutQuota { account } if account == Account::Named(id(ACCOUNT))),
                    "{listed}: {found:?}"
                );
            }
        }
    }

    /// A fingerprint tells two tokens apart within the run and is not the
    /// token, nor its hash without the run's key.
    #[test]
    fn a_fingerprint_tells_tokens_apart_and_holds_nothing_of_them() {
        use std::hash::BuildHasher;
        let token = fingerprint(TOKEN.as_bytes());
        assert_eq!(token, fingerprint(TOKEN.as_bytes()));
        assert_ne!(token, fingerprint(REFRESH.as_bytes()));
        let unkeyed =
            std::hash::BuildHasherDefault::<std::collections::hash_map::DefaultHasher>::default()
                .hash_one(TOKEN.as_bytes());
        assert_ne!(token.0, unkeyed);
        assert!(!format!("{token:?}").contains(TOKEN));
    }

    /// Claude Code keeps the sign-in in Windows Credential Manager when a
    /// switch says so, and may leave an older one in the file.
    #[cfg(windows)]
    #[test]
    fn a_sign_in_moved_into_windows_credential_manager_is_not_read() {
        let credentials = credentials(Some(ACCOUNT), EXPIRES_AT_MS);
        let switched = account_file(ACCOUNT, ORGANIZATION, true);
        assert!(matches!(
            saved(Some(&credentials), Some(&switched)),
            Saved::NotReadableHere(Unread::Keyring)
        ));
        // No read of the credentials once the account file says so.
        let home = home(Some(&credentials), Some(&switched));
        let before = crate::secret::tests::reads_under(home.dir.path());
        read_whole(&home.place, Rule::Named, &[], || 0).expect("steady files");
        assert_eq!(
            crate::secret::tests::reads_under(home.dir.path()),
            before + 1
        );
    }

    /// Only a look that finds no file confirms that a file which says the
    /// sign-in is kept elsewhere is not there, and one that fails tells
    /// neither. Windows gives a test no way to fail a look without changing
    /// the folder's access rules, so the decision is checked on the errors
    /// themselves.
    #[test]
    fn only_a_marker_that_is_not_found_is_absent() {
        use std::io::{Error, ErrorKind};
        assert_eq!(found(Err(Error::from(ErrorKind::NotFound))), Some(false));
        for failed in [
            ErrorKind::PermissionDenied,
            ErrorKind::NotADirectory,
            ErrorKind::Other,
        ] {
            assert_eq!(found(Err(Error::from(failed))), None, "{failed:?}");
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        assert_eq!(found(std::fs::symlink_metadata(file.path())), Some(true));
    }

    /// A legacy file that cannot be looked at leaves the account file
    /// untold. Windows gives a test no way to fail a look without changing
    /// the folder's access rules, so that is checked on the looks
    /// themselves; the rest on files ([`crate::sign_in`] checks them too).
    #[test]
    fn a_legacy_file_that_cannot_be_looked_at_or_listed_leaves_the_account_file_untold() {
        use std::io::{Error, ErrorKind};
        let listed = |exact: Option<bool>| move || exact;
        assert_eq!(
            legacy_taken(Err(Error::from(ErrorKind::NotFound)), listed(None)),
            Some(false)
        );
        for failed in [ErrorKind::PermissionDenied, ErrorKind::Other] {
            assert_eq!(
                legacy_taken(Err(Error::from(failed)), listed(Some(true))),
                None,
                "{failed:?}"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(LEGACY_CONFIG);
        std::fs::write(&file, "{}").unwrap();
        let look = || std::fs::symlink_metadata(&file);
        assert_eq!(legacy_taken(look(), listed(Some(true))), Some(true));
        assert_eq!(legacy_taken(look(), listed(Some(false))), None);
        assert_eq!(legacy_taken(look(), listed(None)), None);
    }

    /// On macOS Claude Code keeps the sign-in in the keychain.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_sign_in_in_the_macos_keychain_is_not_read() {
        let home = home(
            Some(&credentials(Some(ACCOUNT), EXPIRES_AT_MS)),
            Some(&of_account()),
        );
        let place = Place::of(
            home.dir.path(),
            home.dir.path().join(".claude.json"),
            &Environment {
                other_sign_in: false,
                ..Environment::inherited()
            },
        );
        assert!(matches!(
            read_whole(&place, Rule::Named, &[], || 0).expect("steady files"),
            Saved::NotReadableHere(Unread::Keyring)
        ));
        assert_eq!(crate::secret::tests::reads_under(home.dir.path()), 0);
    }

    /// With the keychain read, the home's item holds the sign-in, tied to
    /// the account file as a credentials file is, and the file beside it is
    /// not Claude Code's. A home whose item cannot be named is not read.
    #[cfg(unix)]
    #[test]
    fn a_sign_in_in_the_macos_keychain_is_read_when_turned_on() {
        use crate::keychain::tests::{holding, runs};
        let home = home(
            Some(&credentials(Some("someone-else"), EXPIRES_AT_MS)),
            Some(&of_account()),
        );
        let tool = tempfile::tempdir().unwrap();
        let keychain = holding(
            tool.path(),
            Some(&credentials(Some(ACCOUNT), EXPIRES_AT_MS)),
        );
        let on_macos = Environment {
            other_sign_in: false,
            keychain: true,
        };
        let place = Place::of(
            home.dir.path(),
            home.dir.path().join(".claude.json"),
            &on_macos,
        );
        let item = crate::keychain::Item::claude(None, Some("synthetic"));
        let read = |place: &Place| {
            read_whole(place, Rule::Named, &[], || EXPIRES_AT_MS - 1).expect("steady files")
        };
        let Saved::Valid(sign_in) =
            read(&place.clone().with_keychain(Some((keychain.clone(), item))))
        else {
            panic!("not valid from the keychain");
        };
        assert!(sign_in.token.is(TOKEN));
        assert_eq!(sign_in.account, id(ACCOUNT));
        assert_eq!(runs(tool.path()), 1);
        let credentials = home.dir.path().join(CREDENTIALS_FILE);
        assert_eq!(crate::secret::tests::reads_under(&credentials), 0);

        // An item TTAM cannot name is left to Claude Code.
        assert!(matches!(
            read(&place.clone().with_keychain(Some((keychain, None)))),
            Saved::NotReadableHere(Unread::Elsewhere)
        ));
        assert_eq!(runs(tool.path()), 1);
        assert!(matches!(
            read(&place),
            Saved::NotReadableHere(Unread::Keyring)
        ));
    }
}
