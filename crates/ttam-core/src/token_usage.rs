//! Plan usage that TTAM asks a provider's own usage endpoint for, with a
//! home's saved sign-in, where no executable of the provider can answer
//! without the risk of a model turn. The rules are the same for every such
//! provider and live here: a request goes only with a token that can be used
//! now, of the very account a sign-in check saw, and the token serves that
//! one request. It is never refreshed, kept or shown. The time bound is the
//! request's own ([`crate::http`]): the reads of the sign-in before and
//! after it are bounded in size, not in time, and a query cancelled during
//! the first builds no request.

use crate::http::{Bearer, Cancel, Client, HttpError, Limits, Origin, Request};
use crate::model::{UsageWindow, now_ms};
use crate::sign_in::{Account, AccountId};
use std::cell::Cell;
use std::fmt;
use std::marker::PhantomData;
use std::time::Duration;

/// The user agent of a request to a service that wants no other.
pub(crate) const USER_AGENT: &str = concat!("ttam/", env!("CARGO_PKG_VERSION"));

/// A provider's usage service: what a [`Reader`] needs to know to ask it.
pub trait Service: 'static {
    /// Where a home's sign-in is saved.
    type Place: Send + 'static;
    /// What the request needs to know of a sign-in besides its token.
    type Kind;
    /// Which store of its place a sign-in was read from.
    type Store: Copy;
    /// The only hosts it is asked at.
    const ORIGINS: &'static [Origin];

    /// The sign-in saved in `place`, as of the time `clock` gives once it
    /// was read. `cancel` stops a read of the keychain.
    fn saved(
        place: &Self::Place,
        cancel: Cancel<'_>,
        clock: fn() -> u64,
    ) -> (Saved<Self::Kind>, Self::Store);

    /// The request for the usage of `sign_in`'s account.
    fn request(sign_in: SignIn<Self::Kind>) -> Request;

    /// The windows of the `answer` to a request made at `asked_at_ms`.
    fn windows(
        answer: &[u8],
        asked_at_ms: u64,
        observed_at_ms: u64,
    ) -> Result<Vec<UsageWindow>, Failure>;
}

/// Asks the usage service `S` with a home's saved sign-in. It keeps no state
/// between queries.
pub struct Reader<S> {
    client: Client,
    /// The wall clock: an expiry and a reading are dated by it.
    clock: fn() -> u64,
    /// Runs before each read of the sign-in, so that a test can change it
    /// then.
    #[cfg(test)]
    before_read: Option<Box<tests::Hook>>,
    service: PhantomData<fn() -> S>,
}

impl<S: Service> Default for Reader<S> {
    fn default() -> Self {
        // No test reaches a provider: the real reader gets a transport that
        // refuses each request and counts it.
        #[cfg(test)]
        return Self::with_transport(Box::new(tests::Offline));
        #[cfg(not(test))]
        Self::of(Client::new(S::ORIGINS, Limits::default()))
    }
}

impl<S: Service> Reader<S> {
    fn of(client: Client) -> Self {
        Self {
            client,
            clock: now_ms,
            #[cfg(test)]
            before_read: None,
            service: PhantomData,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_transport(transport: Box<dyn crate::http::Transport>) -> Self {
        Self::of(Client::with_transport(
            S::ORIGINS,
            Limits::default(),
            transport,
        ))
    }

    #[cfg(test)]
    pub(crate) fn with_hook(
        transport: Box<dyn crate::http::Transport>,
        before_read: impl Fn(Cancel<'_>) + Send + Sync + 'static,
    ) -> Self {
        Self {
            before_read: Some(Box::new(before_read)),
            ..Self::with_transport(transport)
        }
    }

    /// This reader on the wall clock `clock`.
    #[cfg(test)]
    pub(crate) fn on_clock(self, clock: fn() -> u64) -> Self {
        Self { clock, ..self }
    }

    /// Reads the sign-in saved in `place` and asks with it, when it names
    /// `expected`, the account the caller saw signed in, and has not
    /// expired. The token is dropped, and zeroed, before this returns.
    pub fn read(&self, place: &S::Place, expected: Account, cancel: Cancel<'_>) -> Query {
        self.read_from(place, expected, cancel).0
    }

    /// [`Self::read`], with the store its last read took the sign-in from:
    /// the sign-in the query reports, when nothing was asked with it.
    pub fn read_from(
        &self,
        place: &S::Place,
        expected: Account,
        cancel: Cancel<'_>,
    ) -> (Query, S::Store) {
        let (saved, store) = self.saved(place, cancel);
        let store = Cell::new(store);
        let query = query(
            saved,
            expected,
            cancel,
            |sign_in| self.ask(sign_in, cancel),
            || {
                let (saved, now) = self.saved(place, cancel);
                store.set(now);
                saved
            },
        );
        (query, store.get())
    }

    fn saved(&self, place: &S::Place, cancel: Cancel<'_>) -> (Saved<S::Kind>, S::Store) {
        #[cfg(test)]
        if let Some(hook) = &self.before_read {
            hook(cancel);
        }
        S::saved(place, cancel, self.clock)
    }

    fn ask(&self, sign_in: SignIn<S::Kind>, cancel: Cancel<'_>) -> Result<Reading, Failure> {
        let asked_at_ms = (self.clock)();
        let answer = self
            .client
            .send(S::request(sign_in), cancel)
            .map_err(Failure::of)?;
        let observed_at_ms = (self.clock)();
        Ok(Reading {
            windows: S::windows(answer.body.bytes(), asked_at_ms, observed_at_ms)?,
            observed_at_ms,
        })
    }
}

/// What a home's saved sign-in says, as a provider's reader reads it. `K`
/// is what the provider's route needs to know of a usable sign-in besides
/// its token.
pub enum Saved<K> {
    Valid(SignIn<K>),
    /// The token's saved expiry has come. The provider's own tool renews
    /// it. TTAM never does.
    Expired {
        account: AccountId,
    },
    /// A sign-in with plan usage that names no account. Whose usage its
    /// token would read cannot be told, so it is not used.
    Unnamed,
    /// A sign-in whose token cannot read plan usage, such as an API key.
    WithoutQuota {
        account: Account,
    },
    /// No sign-in is saved.
    Missing,
    /// The provider's own tool signed out, which the saved sign-in says.
    SignedOut,
    /// The sign-in may be kept where TTAM does not read it: what TTAM
    /// knows of where.
    NotReadableHere(Unread),
    /// Something is saved but cannot be used. With what it says of its
    /// account when a sign-in check reads that from it, so that both agree.
    Unreadable {
        account: Option<Account>,
    },
}

impl<K> Saved<K> {
    /// What it says of its account, as a sign-in check reads it. `None`
    /// when that cannot be told now.
    pub(crate) fn account(&self) -> Option<Account> {
        match self {
            Self::Valid(sign_in) => Some(Account::Named(sign_in.account)),
            Self::Expired { account } => Some(Account::Named(*account)),
            Self::Unnamed => Some(Account::Unnamed),
            Self::WithoutQuota { account } => Some(*account),
            Self::Missing | Self::SignedOut => Some(Account::Absent),
            Self::NotReadableHere(_) => Some(Account::NotRead),
            Self::Unreadable { account } => *account,
        }
    }
}

impl<K: fmt::Debug> fmt::Debug for Saved<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Valid(sign_in) => f.debug_tuple("Valid").field(sign_in).finish(),
            Self::Expired { account } => {
                f.debug_struct("Expired").field("account", account).finish()
            }
            Self::Unnamed => f.write_str("Unnamed"),
            Self::WithoutQuota { account } => f
                .debug_struct("WithoutQuota")
                .field("account", account)
                .finish(),
            Self::Missing => f.write_str("Missing"),
            Self::SignedOut => f.write_str("SignedOut"),
            Self::NotReadableHere(unread) => {
                f.debug_tuple("NotReadableHere").field(unread).finish()
            }
            Self::Unreadable { account } => f
                .debug_struct("Unreadable")
                .field("account", account)
                .finish(),
        }
    }
}

/// A sign-in whose token can be used now.
pub struct SignIn<K> {
    pub token: Bearer,
    pub expires_at_ms: u64,
    pub kind: K,
    /// From a hash of what names the account, which is never kept.
    pub account: AccountId,
}

impl<K: fmt::Debug> fmt::Debug for SignIn<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignIn")
            .field("token", &"<hidden>")
            .field("expires_at_ms", &self.expires_at_ms)
            .field("kind", &self.kind)
            .field("account", &self.account)
            .finish()
    }
}

/// What one query found of the home's saved sign-in, and what came of it.
/// `R` is what the provider's answer is read as.
#[derive(Debug)]
pub enum Query<R = Reading> {
    /// The sign-in could not be read, so nothing was asked.
    Unreadable(Failure),
    /// The sign-in names this account, the one asked for: what the provider
    /// answered, or why no answer came.
    Asked(AccountId, Result<R, Failure>),
    /// The sign-in says this of its account, and nothing was asked.
    NotAsked(Account, NotAsked),
}

/// Why a sign-in that was read was not asked with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotAsked {
    Unavailable(Unavailable),
    Expired,
    Unnamed,
    /// It says what its account is, but the rest cannot be used.
    Damaged,
    /// It names another account than the one asked for.
    Other,
}

/// What TTAM knows of where a sign-in it does not read is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unread {
    /// The system's store of secrets, as [`keyring`] names it on this
    /// platform, where the provider keeps it when no setting picks another.
    Keyring,
    /// A setting, a marker or a second login picks a store or a login TTAM
    /// does not read, or which one is not known.
    Elsewhere,
    /// The macOS keychain, read with `[usage] keychain` on, did not give the
    /// item in this run of TTAM: it may be locked, or wait for an answer on
    /// the Mac's screen. Whether a sign-in is saved is not known.
    Withheld,
    /// The macOS keychain's tool found no such item, which it says also for
    /// some errors: not proof that none is saved.
    NotInKeychain,
}

/// Why a home has no plan usage to read. Not an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unavailable {
    NoSignIn,
    SignedOut,
    WithoutQuota,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    SignInUnreadable,
    /// The sign-in may be kept where TTAM does not read it, as the
    /// [`Unread`] says: whether one is saved is unknown. Not a failure of
    /// the read, so it is shown as an unusable sign-in.
    NotReadHere(Unread),
    /// No answer in time, or the connection failed.
    Unreachable,
    /// The provider refused the token: a 401.
    Rejected,
    /// A 403, which a provider may also answer to a request it refuses for
    /// another reason than the sign-in.
    Forbidden,
    /// The service turned the request away for now, as `seen` shows, and
    /// asked to wait what `retry_after` says, when it says something. Not a
    /// failure of the sign-in or the network.
    Refused {
        seen: TurnedAway,
        retry_after: Option<Duration>,
    },
    /// Another error status.
    Status,
    /// An answer that is not the usage report asked for.
    Answer,
    /// A usage report without one usable limit.
    NoWindows,
    /// One of the caller's cancel flags was set.
    Cancelled,
}

/// What a service turned a request away with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnedAway {
    /// A 429, or for Claude an answer that holds a `rate_limit_error`.
    RateLimit,
    /// A 503 that says when to ask again.
    ServiceUnavailable,
    /// A 403, which Claude Code waits after as after a rate limit.
    Forbidden,
}

impl Failure {
    pub fn of(error: HttpError) -> Self {
        match error {
            HttpError::Cancelled => Self::Cancelled,
            HttpError::TimedOut | HttpError::Connection | HttpError::Unreachable => {
                Self::Unreachable
            }
            HttpError::Status { status: 401, .. } => Self::Rejected,
            HttpError::Status { status: 403, .. } => Self::Forbidden,
            HttpError::Status {
                status: 429,
                retry_after,
            } => Self::Refused {
                seen: TurnedAway::RateLimit,
                retry_after,
            },
            // Without a time a 503 is an outage like any other.
            HttpError::Status {
                status: 503,
                retry_after: Some(retry_after),
            } => Self::Refused {
                seen: TurnedAway::ServiceUnavailable,
                retry_after: Some(retry_after),
            },
            HttpError::Status { .. } => Self::Status,
            HttpError::OriginNotAllowed
            | HttpError::Redirected
            | HttpError::TooLarge
            | HttpError::Unfinished
            | HttpError::Protocol => Self::Answer,
        }
    }
}

#[derive(Debug)]
pub struct Reading {
    pub windows: Vec<UsageWindow>,
    pub observed_at_ms: u64,
}

/// How a provider's rows say what its reader found. Each is one sentence
/// that names the provider and holds nothing read from the sign-in.
pub struct Words {
    /// Its first sentence is [`EXPIRED`] and what to do, so that it fits a
    /// line of a PLAN block: see [`expired_clause`].
    pub expired: &'static str,
    pub unnamed: &'static str,
    pub no_sign_in: &'static str,
    pub signed_out: &'static str,
    pub without_quota: &'static str,
    pub sign_in_unreadable: &'static str,
    /// That the sign-in is kept in the system's store of secrets, named by
    /// [`keyring`], which is not read.
    pub keyring: &'static str,
    /// That the sign-in may be kept where TTAM does not read it, without
    /// naming a store TTAM cannot tell.
    pub elsewhere: &'static str,
    pub unreachable: &'static str,
    pub rejected: &'static str,
    pub forbidden: &'static str,
    /// That the service turned the request away for now with a rate limit,
    /// without the wait.
    pub rate_limit: &'static str,
    /// That the service turned the request away for now with a 503, without
    /// the wait.
    pub service_unavailable: &'static str,
    pub status: &'static str,
    pub answer: &'static str,
    pub no_windows: &'static str,
    pub cancelled: &'static str,
    /// What a reading's figures are shares of, where the lines alone leave
    /// it open.
    pub shares: Option<&'static str>,
}

/// How every reason for an expired sign-in begins.
pub const EXPIRED: &str = "Sign-in expired";

/// The system's store of secrets, which TTAM does not read, as a person
/// knows it on this platform: a literal, for `concat!`.
#[cfg(target_os = "macos")]
macro_rules! keyring {
    () => {
        "the macOS keychain"
    };
}
#[cfg(windows)]
macro_rules! keyring {
    () => {
        "the Credential Manager"
    };
}
#[cfg(target_os = "linux")]
macro_rules! keyring {
    () => {
        "the system keyring"
    };
}
pub(crate) use keyring;

/// How a sentence about a sign-in kept in [`keyring`] ends. On macOS TTAM
/// reads the keychain unless that is turned off.
#[cfg(target_os = "macos")]
macro_rules! keyring_unread {
    () => {
        ", and reading it is turned off."
    };
}
#[cfg(not(target_os = "macos"))]
macro_rules! keyring_unread {
    () => {
        ", which TTAM does not read."
    };
}
pub(crate) use keyring_unread;

/// Why no sign-in was read from the macOS keychain, for every provider.
pub const NOT_IN_KEYCHAIN: &str =
    "No sign-in was found in the macOS keychain. TTAM looks again at its usual pace.";

/// Why a sign-in in the macOS keychain was not read, for every provider.
pub const WITHHELD: &str = "The macOS keychain did not give TTAM this sign-in: it may be locked, as over SSH, or wait for an answer on the Mac's screen. TTAM asks it again the next time it starts.";

/// What one line says of a sign-in found expired for `reason`: the reason's
/// first sentence, which says what renews it in at most 40 cells, or only
/// that it expired.
pub fn expired_clause(reason: Option<&str>) -> String {
    let clause = reason
        .filter(|reason| reason.starts_with(EXPIRED))
        .and_then(|reason| reason.split(". ").next())
        .unwrap_or(EXPIRED)
        .trim_end_matches('.');
    // The sentence's capital, mid-line.
    format!("s{}", &clause[1..])
}

impl fmt::Debug for Words {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Words").finish_non_exhaustive()
    }
}

impl Words {
    /// The words of `provider` when TTAM asks it with a saved sign-in, and
    /// `None` when only its own executable answers.
    pub fn of(provider: crate::model::Provider) -> Option<&'static Self> {
        use crate::model::Provider;
        match provider {
            Provider::Claude => Some(&crate::claude_usage::WORDS),
            Provider::Codex => None,
            Provider::Antigravity => Some(&crate::antigravity_usage::WORDS),
            Provider::Cursor => Some(&crate::cursor_usage::WORDS),
            Provider::Grok => Some(&crate::grok_usage::WORDS),
        }
    }

    pub fn failure(&self, failure: Failure) -> &'static str {
        match failure {
            Failure::SignInUnreadable => self.sign_in_unreadable,
            Failure::NotReadHere(unread) => self.unread(unread),
            Failure::Unreachable => self.unreachable,
            Failure::Rejected => self.rejected,
            Failure::Forbidden => self.forbidden,
            Failure::Refused { seen, .. } => self.turned_away(seen),
            Failure::Status => self.status,
            Failure::Answer => self.answer,
            Failure::NoWindows => self.no_windows,
            Failure::Cancelled => self.cancelled,
        }
    }

    pub fn turned_away(&self, seen: TurnedAway) -> &'static str {
        match seen {
            TurnedAway::RateLimit => self.rate_limit,
            TurnedAway::ServiceUnavailable => self.service_unavailable,
            TurnedAway::Forbidden => self.forbidden,
        }
    }

    pub fn unavailable(&self, why: Unavailable) -> &'static str {
        match why {
            Unavailable::NoSignIn => self.no_sign_in,
            Unavailable::SignedOut => self.signed_out,
            Unavailable::WithoutQuota => self.without_quota,
        }
    }

    pub fn unread(&self, unread: Unread) -> &'static str {
        match unread {
            Unread::Keyring => self.keyring,
            Unread::Elsewhere => self.elsewhere,
            Unread::Withheld => WITHHELD,
            Unread::NotInKeychain => NOT_IN_KEYCHAIN,
        }
    }
}

/// What a query does with `saved`, when a check saw `expected` signed in:
/// it asks, through `ask`, only with a usable token of that very account,
/// unless `cancel` was set while the sign-in was read. The token is dropped,
/// and zeroed, before the sign-in is read `again`, once a reading came.
///
/// The reading is taken only when that read is a usable sign-in of the
/// account asked with. A check knows a change of the sign-in only by its
/// stamp, which can keep a change from it: a rewrite in place within one
/// step of the system clock, or Antigravity's keyring entry with its size
/// and write time kept. So without this read a reading could go to the
/// account before, or be shown for a sign-in that can no longer be used.
/// Otherwise the reading is dropped, and the query says what that read
/// found, as if it had been the first.
pub fn query<K, R>(
    saved: Saved<K>,
    expected: Account,
    cancel: Cancel<'_>,
    ask: impl FnOnce(SignIn<K>) -> Result<R, Failure>,
    again: impl FnOnce() -> Saved<K>,
) -> Query<R> {
    match saved {
        Saved::Valid(sign_in) if Account::Named(sign_in.account) == expected => {
            let account = sign_in.account;
            if crate::http::cancelled(cancel) {
                return Query::Asked(account, Err(Failure::Cancelled));
            }
            match ask(sign_in) {
                Ok(reading) => match again() {
                    Saved::Valid(now) if now.account == account => {
                        Query::Asked(account, Ok(reading))
                    }
                    now => not_asked(now),
                },
                failed => Query::Asked(account, failed),
            }
        }
        saved => not_asked(saved),
    }
}

/// What `saved` says when nothing is asked with it.
pub(crate) fn not_asked<K, R>(saved: Saved<K>) -> Query<R> {
    let (account, why) = match saved {
        Saved::Valid(sign_in) => (Account::Named(sign_in.account), NotAsked::Other),
        Saved::Expired { account } => (Account::Named(account), NotAsked::Expired),
        Saved::Unnamed => (Account::Unnamed, NotAsked::Unnamed),
        Saved::WithoutQuota { account } => {
            (account, NotAsked::Unavailable(Unavailable::WithoutQuota))
        }
        Saved::Missing => (
            Account::Absent,
            NotAsked::Unavailable(Unavailable::NoSignIn),
        ),
        Saved::SignedOut => (
            Account::Absent,
            NotAsked::Unavailable(Unavailable::SignedOut),
        ),
        // A file that could not be read names no account, also not another.
        Saved::Unreadable {
            account: None | Some(Account::NotRead),
        } => return Query::Unreadable(Failure::SignInUnreadable),
        Saved::Unreadable {
            account: Some(account),
        } => (account, NotAsked::Damaged),
        Saved::NotReadableHere(unread) => return Query::Unreadable(Failure::NotReadHere(unread)),
    };
    Query::NotAsked(account, why)
}

/// A JSON object read from `bytes`. serde would also fill a struct from a
/// list, and reading into a value first would copy a token into memory that
/// is not zeroed.
pub(crate) fn object<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    (bytes.trim_ascii_start().first() == Some(&b'{'))
        .then(|| serde_json::from_slice(bytes).ok())
        .flatten()
}

/// An access token, copied straight from the zeroed buffer it was read into
/// into a [`Bearer`]. Reading fails for one that is not visible ASCII or
/// that was saved with a JSON escape: such a string reaches the visitor
/// unescaped in the parser's own buffer, which is freed without being
/// zeroed. The providers' tools write none.
pub(crate) struct Token(pub(crate) Bearer);

impl<'de> serde::Deserialize<'de> for Token {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Token;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an access token")
            }
            fn visit_borrowed_str<E: serde::de::Error>(self, value: &'de str) -> Result<Token, E> {
                Bearer::copy_from(value)
                    .map(Token)
                    .ok_or_else(|| E::custom("the access token is not visible ASCII"))
            }
            fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Token, E> {
                Err(E::custom("the access token holds a JSON escape"))
            }
        }
        deserializer.deserialize_str(Visitor)
    }
}

/// What an access token's own claims say of it. The token's signature is
/// not checked: TTAM only presents the token to its provider.
pub(crate) struct Claims {
    /// A hash of the subject: `Named`, or `Unnamed` without a string one.
    pub(crate) subject: Account,
    pub(crate) expiry: Expiry,
}

/// What a token's own `exp` says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Expiry {
    /// The claims hold none.
    Missing,
    /// In Unix milliseconds. A time before the epoch is the epoch: it has
    /// come all the same.
    At(u64),
    /// One that is not a number of seconds TTAM can tell.
    Unusable,
}

impl Expiry {
    fn of(exp: Option<serde_json::Value>) -> Self {
        let Some(exp) = exp else {
            return Self::Missing;
        };
        exp.as_f64()
            .filter(|exp| exp.is_finite() && *exp < (u64::MAX / 1000) as f64)
            .map_or(Self::Unusable, |exp| {
                Self::At((exp.max(0.0) * 1000.0) as u64)
            })
    }
}

impl Claims {
    /// The claims of `token`. `None` unless its second dot-separated part
    /// is a JSON object, which every JWT has.
    pub(crate) fn of(token: &str) -> Option<Self> {
        #[derive(serde::Deserialize)]
        struct Json {
            #[serde(default)]
            sub: Subject,
            #[serde(default, deserialize_with = "stated")]
            exp: Option<serde_json::Value>,
        }
        let claims: Json = payload(token)?;
        Some(Self {
            subject: claims.sub.0,
            expiry: Expiry::of(claims.exp),
        })
    }
}

/// The claims of `token` read as `T`, decoded into memory that is zeroed.
pub(crate) fn payload<T: serde::de::DeserializeOwned>(token: &str) -> Option<T> {
    let payload = token.split('.').nth(1)?;
    let claims = crate::secret::Secret::decoded(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD_INDIFFERENT,
        payload.as_bytes(),
    )?;
    object(claims.bytes())
}

/// A claim that is there, `null` too, with `#[serde(default)]` for one that
/// is not. Only for claims that hold no secret: the value is copied into
/// memory that is not zeroed.
pub(crate) fn stated<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    use serde::Deserialize;
    serde_json::Value::deserialize(deserializer).map(Some)
}

/// The account of a token's subject, which is hashed as it is read and never
/// kept. Anything but a string names no account.
struct Subject(Account);

impl Default for Subject {
    fn default() -> Self {
        Self(Account::Unnamed)
    }
}

impl<'de> serde::Deserialize<'de> for Subject {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer
            .deserialize_any(StrOr(
                |value: &str| Account::of(Some(value)),
                Account::Unnamed,
            ))
            .map(Subject)
    }
}

/// An RFC 3339 time, as Go and Rust write a token's expiry and a provider a
/// reset, in Unix milliseconds.
pub(crate) fn unix_ms(text: &str) -> Option<u64> {
    let at =
        time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()?;
    u64::try_from(at.unix_timestamp_nanos() / 1_000_000).ok()
}

/// The length in minutes of a period from `start` to `end`, in Unix
/// milliseconds, and its end. A period that ends before it starts says
/// nothing of when it ends.
pub(crate) fn period(start: Option<u64>, end: Option<u64>) -> (Option<u64>, Option<u64>) {
    const MINUTE_MS: u64 = 60_000;
    let end = end.filter(|end| start.is_none_or(|start| *end > start));
    let minutes = start
        .zip(end)
        .map(|(start, end)| (end - start + MINUTE_MS / 2) / MINUTE_MS);
    (minutes, end)
}

/// Maps a string with its function, and any other value, skipped, to its
/// fallback.
pub(crate) struct StrOr<F, T>(pub(crate) F, pub(crate) T);

impl<'de, T, F: FnOnce(&str) -> T> serde::de::Visitor<'de> for StrOr<F, T> {
    type Value = T;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any value")
    }
    fn visit_str<E>(self, value: &str) -> Result<T, E> {
        Ok((self.0)(value))
    }
    fn visit_bool<E>(self, _: bool) -> Result<T, E> {
        Ok(self.1)
    }
    fn visit_i64<E>(self, _: i64) -> Result<T, E> {
        Ok(self.1)
    }
    fn visit_u64<E>(self, _: u64) -> Result<T, E> {
        Ok(self.1)
    }
    fn visit_f64<E>(self, _: f64) -> Result<T, E> {
        Ok(self.1)
    }
    fn visit_unit<E>(self) -> Result<T, E> {
        Ok(self.1)
    }
    fn visit_none<E>(self) -> Result<T, E> {
        Ok(self.1)
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<T, A::Error> {
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(self.1)
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<T, A::Error> {
        while map
            .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
            .is_some()
        {}
        Ok(self.1)
    }
}

/// A structured part of a sign-in or an answer, read as `T` when it is an
/// object and as `None` when it is anything else. A derived `T` would also
/// be filled from a list by position, and would fail on another type with a
/// message that quotes the value in memory that is not zeroed.
pub(crate) struct Object<T>(pub(crate) Option<T>);

impl<T> Default for Object<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for Object<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);
        impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for ObjectVisitor<T> {
            type Value = Object<T>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any value")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Object<T>, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(|value| Object(Some(value)))
            }
            fn visit_str<E>(self, _: &str) -> Result<Object<T>, E> {
                Ok(Object(None))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Object<T>, E> {
                Ok(Object(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Object<T>, E> {
                Ok(Object(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Object<T>, E> {
                Ok(Object(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Object<T>, E> {
                Ok(Object(None))
            }
            fn visit_unit<E>(self) -> Result<Object<T>, E> {
                Ok(Object(None))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Object<T>, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(Object(None))
            }
        }
        deserializer.deserialize_any(ObjectVisitor(std::marker::PhantomData))
    }
}

/// What [`lenient`] reads: a value without parts. A structured part is an
/// [`Object`] or a [`crate::account_usage::lenient_list`], so that it is
/// never filled from a list by position.
pub(crate) trait Leaf: serde::de::DeserializeOwned {}

impl Leaf for String {}
impl Leaf for bool {}
impl Leaf for u64 {}
impl Leaf for f64 {}

/// A field of an unexpected type reads as absent, so that a change elsewhere
/// in an answer does not hide the parts that still read. Only for fields
/// that hold no secret: the value passes through a copy that is not zeroed.
pub(crate) fn lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Leaf,
{
    use serde::Deserialize;
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(T::deserialize(value).ok())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::http::{Method, Response, Route, Transport};
    use crate::model::WindowKind;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    /// What a reader runs before each read of the sign-in, so that a test
    /// can change it then.
    pub(crate) type Hook = dyn Fn(Cancel<'_>) + Send + Sync;

    pub(crate) const SIGNATURE: &str = "c3ludGhldGljLXNpZ25hdHVyZQ";

    /// A PLAN block's line holds about 45 cells: one line says what renews
    /// an expired sign-in in full, for every reason a row can give.
    #[test]
    fn every_expired_reason_says_what_renews_it_within_a_line() {
        use crate::model::Provider;
        let clauses = [
            (
                crate::claude_usage::WORDS.expired,
                "sign-in expired: TTAM renews it",
            ),
            (
                crate::antigravity_usage::WORDS.expired,
                "sign-in expired: start Antigravity",
            ),
            (
                crate::cursor_usage::WORDS.expired,
                "sign-in expired: start the Cursor CLI",
            ),
            (
                crate::grok_usage::WORDS.expired,
                "sign-in expired: start the Grok CLI",
            ),
            (
                crate::claude_usage::NOT_RENEWED,
                "sign-in expired: TTAM retries later",
            ),
            (
                crate::claude_usage::NOT_RENEWED_OFFLINE,
                "sign-in expired: start Claude Code",
            ),
            (
                crate::antigravity_usage::NOT_RENEWED,
                "sign-in expired: TTAM retries hourly",
            ),
        ];
        for words in Provider::ALL.into_iter().filter_map(Words::of) {
            assert!(
                clauses.iter().any(|(reason, _)| *reason == words.expired),
                "{}",
                words.expired
            );
        }
        for (reason, clause) in clauses {
            assert_eq!(expired_clause(Some(reason)), clause);
            assert!(clause.chars().count() <= 40, "{clause}");
            assert!(reason.len() > clause.len() + 2, "{reason}");
        }
        assert_eq!(
            expired_clause(Some("Retaining the timestamped previous reading.")),
            "sign-in expired"
        );
        assert_eq!(expired_clause(None), "sign-in expired");
    }

    pub(crate) fn url(text: &str) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text)
    }

    /// An invented JWT with these claims, in the shape a provider's tokens
    /// have.
    pub(crate) fn jwt(claims: &str) -> String {
        format!(
            "{}.{}.{SIGNATURE}",
            url(r#"{"alg":"HS256","typ":"JWT"}"#),
            url(claims)
        )
    }

    /// Tokens whose requests [`Offline`] counts, with the count.
    static WATCHED: Mutex<Vec<(&'static str, usize)>> = Mutex::new(Vec::new());

    /// The transport of every real reader in tests, so that no test reaches
    /// a provider.
    pub(crate) struct Offline;

    impl Transport for Offline {
        fn send(&self, request: Request, _: Cancel<'_>) -> Result<Response, HttpError> {
            for (token, asked) in WATCHED.lock().unwrap().iter_mut() {
                if request.bearer.is(token) {
                    *asked += 1;
                }
            }
            Err(HttpError::Connection)
        }
    }

    /// Count the requests the real readers make with `token` from now on.
    pub(crate) fn watch(token: &'static str) {
        WATCHED.lock().unwrap().push((token, 0));
    }

    /// The requests the real readers made with a watched `token`.
    pub(crate) fn asked_with(token: &str) -> usize {
        WATCHED
            .lock()
            .unwrap()
            .iter()
            .filter(|(watched, _)| *watched == token)
            .map(|(_, asked)| asked)
            .sum()
    }

    const TOKEN: &str = "synthetic-token-0001";

    fn named(name: &str) -> AccountId {
        let Account::Named(id) = Account::of(Some(name)) else {
            unreachable!("a name names its account");
        };
        id
    }

    fn valid(name: &str) -> Saved<()> {
        Saved::Valid(SignIn {
            token: Bearer::copy_from(TOKEN).unwrap(),
            expires_at_ms: u64::MAX,
            kind: (),
            account: named(name),
        })
    }

    pub(crate) fn running() -> [Arc<AtomicBool>; 1] {
        [Default::default()]
    }

    pub(crate) type Answer = Result<Vec<u8>, HttpError>;

    /// Gives every request the same answer, and keeps the requests.
    struct Script {
        answer: Answer,
        asked: Asked,
    }

    type Asked = Arc<Mutex<Vec<Request>>>;

    impl Transport for Script {
        fn send(&self, request: Request, _: Cancel<'_>) -> Result<Response, HttpError> {
            self.asked.lock().unwrap().push(request);
            self.answer.clone().map(Into::into)
        }
    }

    /// A reader whose service gives every request `answer`, with the
    /// requests made.
    pub(crate) fn scripted<S: Service>(answer: Answer) -> (Reader<S>, Asked) {
        let asked = Asked::default();
        let script = Script {
            answer,
            asked: Arc::clone(&asked),
        };
        (Reader::with_transport(Box::new(script)), asked)
    }

    /// What a window says besides when it was observed.
    pub(crate) type Shown = (Option<String>, WindowKind, f64, Option<u64>, Option<u64>);

    pub(crate) fn shown(windows: &[UsageWindow]) -> Vec<Shown> {
        windows
            .iter()
            .map(|w| {
                (
                    w.scope.clone(),
                    w.kind,
                    w.used_percent,
                    w.window_minutes,
                    w.resets_at_ms,
                )
            })
            .collect()
    }

    /// A service whose place holds what each read of the sign-in finds, in
    /// turn. Its store is the number of reads still to come and whether this
    /// one was cancelled. Its one window ends when the request was made.
    enum Synthetic {}

    const SYNTHETIC: Origin = Origin::https("usage.example.invalid");

    impl Service for Synthetic {
        type Place = Mutex<Vec<Saved<()>>>;
        type Kind = ();
        type Store = (usize, bool);
        const ORIGINS: &'static [Origin] = &[SYNTHETIC];

        fn saved(
            place: &Self::Place,
            cancel: Cancel<'_>,
            _: fn() -> u64,
        ) -> (Saved<()>, Self::Store) {
            let mut reads = place.lock().unwrap();
            let read = reads.remove(0);
            (read, (reads.len(), crate::http::cancelled(cancel)))
        }

        fn request(sign_in: SignIn<()>) -> Request {
            Request {
                origin: SYNTHETIC,
                route: Route::new("/usage"),
                user_agent: USER_AGENT,
                headers: &[],
                bearer: sign_in.token,
                method: Method::Get,
                keep: &[],
            }
        }

        fn windows(
            answer: &[u8],
            asked_at_ms: u64,
            observed_at_ms: u64,
        ) -> Result<Vec<UsageWindow>, Failure> {
            if answer != b"used" {
                return Err(Failure::NoWindows);
            }
            Ok(vec![UsageWindow {
                scope: None,
                kind: WindowKind::Other,
                label: None,
                used_percent: 1.0,
                window_minutes: None,
                resets_at_ms: Some(asked_at_ms),
                limited: None,
                observed_at_ms,
                earlier: None,
            }])
        }
    }

    #[test]
    fn a_reader_asks_once_between_two_reads_of_the_sign_in() {
        static NOW: AtomicU64 = AtomicU64::new(100);
        let one = Account::Named(named("one"));
        let (reader, asked) = scripted::<Synthetic>(Ok(b"used".to_vec()));
        let reader = reader.on_clock(|| NOW.fetch_add(1, Ordering::Relaxed));
        let place = Mutex::new(vec![valid("one"), valid("one"), valid("one")]);
        let (query, store) = reader.read_from(&place, one, &running());
        let Query::Asked(account, Ok(reading)) = query else {
            panic!("{query:?}");
        };
        assert_eq!((account, store), (named("one"), (1, false)));
        assert_eq!(reading.observed_at_ms, 101);
        assert_eq!(reading.windows[0].observed_at_ms, 101);
        assert_eq!(reading.windows[0].resets_at_ms, Some(100));
        let asked = std::mem::take(&mut *asked.lock().unwrap());
        assert_eq!(asked.len(), 1);
        assert!(asked[0].bearer.is(TOKEN));

        // Damaged once the answer came: the second read is what counts.
        let damaged = Saved::Unreadable { account: Some(one) };
        let place = Mutex::new(vec![valid("one"), damaged, valid("one")]);
        let (query, store) = reader.read_from(&place, one, &running());
        assert!(
            matches!(query, Query::NotAsked(account, NotAsked::Damaged) if account == one),
            "{query:?}"
        );
        assert_eq!(store, (1, false));
    }

    #[test]
    fn a_reader_asks_nothing_for_another_account_or_once_cancelled() {
        let (reader, asked) = scripted::<Synthetic>(Ok(b"used".to_vec()));
        let read = |expected: &str, cancel: Cancel<'_>| {
            let place = Mutex::new(vec![valid("one"), valid("one")]);
            reader.read_from(&place, Account::Named(named(expected)), cancel)
        };
        let (query, _) = read("two", &running());
        assert!(
            matches!(query, Query::NotAsked(_, NotAsked::Other)),
            "{query:?}"
        );
        let (query, (_, cancelled)) =
            read("one", &[Arc::default(), Arc::new(AtomicBool::new(true))]);
        assert!(cancelled);
        assert!(
            matches!(query, Query::Asked(_, Err(Failure::Cancelled))),
            "{query:?}"
        );
        assert!(asked.lock().unwrap().is_empty());
    }

    #[test]
    fn a_period_is_told_to_the_nearest_minute() {
        let minutes = |ms: u64| period(Some(1_000), Some(1_000 + ms)).0;
        assert_eq!([89_999, 90_000].map(minutes), [Some(1), Some(2)]);
    }

    #[test]
    fn a_failed_request_is_the_failure_and_is_not_repeated() {
        for (answer, failure) in [
            (Err(HttpError::Connection), Failure::Unreachable),
            (Err(status(401, None)), Failure::Rejected),
            (Err(HttpError::Cancelled), Failure::Cancelled),
            (Ok(vec![b' '; 256 * 1024 + 1]), Failure::Answer),
            (Ok(b"unused".to_vec()), Failure::NoWindows),
        ] {
            let (reader, asked) = scripted::<Synthetic>(answer);
            let place = Mutex::new(vec![valid("one"), valid("one")]);
            let query = reader.read(&place, Account::Named(named("one")), &running());
            assert!(
                matches!(query, Query::Asked(_, Err(found)) if found == failure),
                "{failure:?}: {query:?}"
            );
            assert_eq!(asked.lock().unwrap().len(), 1, "{failure:?}");
        }
    }

    #[test]
    fn a_query_cancelled_while_it_read_the_sign_in_builds_no_request() {
        let one = Account::Named(named("one"));
        let cancelled = running();
        cancelled[0].store(true, Ordering::Relaxed);
        let query = super::query::<(), Reading>(
            valid("one"),
            one,
            &cancelled,
            |_| panic!("asked"),
            || panic!("read again"),
        );
        assert!(
            matches!(query, Query::Asked(account, Err(Failure::Cancelled)) if account == named("one")),
            "{query:?}"
        );
    }

    #[test]
    fn a_query_cancelled_while_it_waits_for_the_answer_has_none() {
        /// The user quits while the request waits.
        struct Quit([Arc<AtomicBool>; 1]);
        impl Transport for Quit {
            fn send(&self, _: Request, cancel: Cancel<'_>) -> Result<Response, HttpError> {
                self.0[0].store(true, Ordering::Relaxed);
                if crate::http::cancelled(cancel) {
                    return Err(HttpError::Cancelled);
                }
                Ok(b"used".to_vec().into())
            }
        }
        let cancel = running();
        let reader = Reader::<Synthetic>::with_transport(Box::new(Quit(cancel.clone())));
        let place = Mutex::new(vec![valid("one"), valid("one")]);
        let query = reader.read(&place, Account::Named(named("one")), &cancel);
        assert!(
            matches!(query, Query::Asked(_, Err(Failure::Cancelled))),
            "{query:?}"
        );
    }

    fn reading() -> Result<Reading, Failure> {
        Ok(Reading {
            windows: Vec::new(),
            observed_at_ms: 1,
        })
    }

    #[test]
    fn only_a_usable_sign_in_of_the_account_checked_is_asked_with() {
        let one = Account::Named(named("one"));
        let mut asked = 0;
        let query = super::query(
            valid("one"),
            one,
            &running(),
            |_| {
                asked += 1;
                reading()
            },
            || valid("one"),
        );
        assert!(matches!(query, Query::Asked(account, Ok(_)) if account == named("one")));
        assert_eq!(asked, 1);
        let cases: [(Saved<()>, Account); 10] = [
            (valid("two"), one),
            (valid("one"), Account::Unnamed),
            (valid("one"), Account::Absent),
            (valid("one"), Account::NotRead),
            (
                Saved::Expired {
                    account: named("one"),
                },
                one,
            ),
            (Saved::Unnamed, Account::Unnamed),
            (Saved::WithoutQuota { account: one }, one),
            (Saved::Missing, Account::Absent),
            (Saved::SignedOut, Account::Absent),
            (Saved::Unreadable { account: Some(one) }, one),
        ];
        for (saved, expected) in cases {
            let shown = format!("{saved:?} for {expected:?}");
            let query = super::query::<(), Reading>(
                saved,
                expected,
                &running(),
                |_| panic!("asked: {shown}"),
                || panic!("read again: {shown}"),
            );
            assert!(matches!(query, Query::NotAsked(..)), "{shown}: {query:?}");
        }
        for (saved, failure) in [
            (
                Saved::Unreadable { account: None },
                Failure::SignInUnreadable,
            ),
            (
                Saved::NotReadableHere(Unread::Keyring),
                Failure::NotReadHere(Unread::Keyring),
            ),
        ] {
            let query = super::query::<(), Reading>(
                saved,
                one,
                &running(),
                |_| panic!("asked"),
                || panic!("read again"),
            );
            assert!(matches!(query, Query::Unreadable(found) if found == failure));
        }
    }

    /// A reading counts only when the sign-in read once it came is still a
    /// usable one of the account asked with: a check may not have seen it
    /// change. Otherwise that read is reported as the first would be.
    #[test]
    fn a_reading_is_taken_only_while_the_sign_in_is_still_a_usable_one_of_its_account() {
        let one = Account::Named(named("one"));
        type Again = fn() -> Saved<()>;
        let query =
            |again: Again| super::query(valid("one"), one, &running(), |_| reading(), again);
        assert!(
            matches!(query(|| valid("one")), Query::Asked(account, Ok(_)) if account == named("one"))
        );
        let two = Account::Named(named("two"));
        let cases: [(Again, Account, NotAsked); 5] = [
            (|| valid("two"), two, NotAsked::Other),
            // Damaged, or expired, while it still names the same account.
            (
                || Saved::Unreadable {
                    account: Some(Account::Named(named("one"))),
                },
                one,
                NotAsked::Damaged,
            ),
            (
                || Saved::Expired {
                    account: named("one"),
                },
                one,
                NotAsked::Expired,
            ),
            (
                || Saved::WithoutQuota {
                    account: Account::Named(named("one")),
                },
                one,
                NotAsked::Unavailable(Unavailable::WithoutQuota),
            ),
            (
                || Saved::Missing,
                Account::Absent,
                NotAsked::Unavailable(Unavailable::NoSignIn),
            ),
        ];
        for (again, now, reported) in cases {
            let query = query(again);
            assert!(
                matches!(query, Query::NotAsked(account, why) if account == now && why == reported),
                "{query:?}"
            );
        }
        for (again, failure) in [
            (
                (|| Saved::Unreadable { account: None }) as Again,
                Failure::SignInUnreadable,
            ),
            (
                || Saved::NotReadableHere(Unread::Elsewhere),
                Failure::NotReadHere(Unread::Elsewhere),
            ),
        ] {
            assert!(matches!(query(again), Query::Unreadable(found) if found == failure));
        }
        // A failure shows nothing of the account, so nothing is read again.
        let failed = super::query::<(), Reading>(
            valid("one"),
            one,
            &running(),
            |_| Err(Failure::Status),
            || panic!("read again"),
        );
        assert!(matches!(failed, Query::Asked(_, Err(Failure::Status))));
    }

    fn status(status: u16, retry_after: Option<u64>) -> HttpError {
        HttpError::Status {
            status,
            retry_after: retry_after.map(Duration::from_secs),
        }
    }

    #[test]
    fn only_a_401_blames_the_sign_in() {
        assert_eq!(Failure::of(status(401, None)), Failure::Rejected);
        assert_eq!(Failure::of(status(403, Some(30))), Failure::Forbidden);
        for code in [400, 404, 500, 503] {
            assert_eq!(Failure::of(status(code, None)), Failure::Status);
        }
        assert_eq!(Failure::of(status(500, Some(30))), Failure::Status);
        assert_eq!(Failure::of(HttpError::TimedOut), Failure::Unreachable);
        assert_eq!(Failure::of(HttpError::Redirected), Failure::Answer);
        assert_eq!(Failure::of(HttpError::Cancelled), Failure::Cancelled);
    }

    /// A 429 is a refusal with or without a time, a 503 only with one.
    #[test]
    fn a_service_that_asks_to_wait_refuses_rather_than_fails() {
        let thirty = Some(Duration::from_secs(30));
        assert_eq!(
            Failure::of(status(429, Some(30))),
            Failure::Refused {
                seen: TurnedAway::RateLimit,
                retry_after: thirty
            }
        );
        assert_eq!(
            Failure::of(status(429, None)),
            Failure::Refused {
                seen: TurnedAway::RateLimit,
                retry_after: None
            }
        );
        assert_eq!(
            Failure::of(status(503, Some(30))),
            Failure::Refused {
                seen: TurnedAway::ServiceUnavailable,
                retry_after: thirty
            }
        );
        assert_eq!(Failure::of(status(503, None)), Failure::Status);
    }

    /// Only a missing `exp` leaves another expiry to decide: one that is
    /// stated and not in the future has come.
    #[test]
    fn a_tokens_own_expiry_is_missing_a_time_or_unusable() {
        for (exp, expiry) in [
            (None, Expiry::Missing),
            (Some("4000000000"), Expiry::At(4_000_000_000_000)),
            (Some("4000000000.5"), Expiry::At(4_000_000_000_500)),
            (Some("0"), Expiry::At(0)),
            (Some("-1"), Expiry::At(0)),
            (Some("-1e300"), Expiry::At(0)),
            (Some("1e300"), Expiry::Unusable),
            (Some(r#""4000000000""#), Expiry::Unusable),
            (Some("null"), Expiry::Unusable),
            (Some("[4000000000]"), Expiry::Unusable),
        ] {
            let claims = match exp {
                Some(exp) => format!(r#"{{"sub":"synthetic","exp":{exp}}}"#),
                None => r#"{"sub":"synthetic"}"#.into(),
            };
            let claims = Claims::of(&jwt(&claims)).expect("a JWT");
            assert_eq!(claims.expiry, expiry, "{exp:?}");
        }
    }

    #[test]
    fn only_a_json_object_is_read_as_one() {
        #[derive(serde::Deserialize)]
        struct Fields {
            #[serde(default, deserialize_with = "lenient")]
            name: Option<String>,
        }
        let read = |json: &str| object::<Fields>(json.as_bytes()).map(|fields| fields.name);
        assert_eq!(read(r#" {"name":"a"}"#), Some(Some("a".into())));
        assert_eq!(read(r#"{"name":7}"#), Some(None));
        assert_eq!(read(r#"["a"]"#), None);
        assert_eq!(read("null"), None);
        assert_eq!(read("<html>"), None);
    }
}
