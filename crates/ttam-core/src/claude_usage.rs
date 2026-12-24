//! Claude's plan usage and usage resets, from Claude's usage service asked
//! with a home's own saved sign-in. The service is not a documented public
//! API: it is what Claude Code asks itself (docs/design.md). A token serves
//! only its request, to a fixed address of Anthropic's, and is never
//! refreshed, kept or shown. Display only: a reset is never redeemed.
//!
//! The usage is asked only with a token whose owner Claude's profile
//! endpoint confirmed as the account and organization the home's account
//! file names ([`Proof`]), and an answer is taken only for that
//! organization. One answer holds the usage and the resets, each taken on
//! its own ([`Halves`]).

mod grants;
mod service;
#[cfg(test)]
pub(crate) mod tests;

use crate::claude_sign_in::{self as saved, Fingerprint, Place, Rule, Stamps};
use crate::files::Stamp;
use crate::http::{Cancel, Client, Limits, Origin, Route};
#[cfg(not(test))]
use crate::model::now_ms;
use crate::model::{AccountReading, AccountUsage, Resets};
use crate::sign_in::{Account, AccountId};
use crate::token_usage::{Failure, NotAsked, Query, Unread, Words, not_asked};
use std::time::Duration;

const API: Origin = Origin::https("api.anthropic.com");
static ORIGINS: [Origin; 1] = [API];
pub(crate) const USAGE: Route = Route::new("/api/oauth/usage?cedar_ember=1");
pub(crate) const PROFILE: Route = Route::new("/api/oauth/profile");
const USER_AGENT: &str = concat!("ttam/", env!("CARGO_PKG_VERSION"));
/// The beta Claude Code sends with an OAuth token.
const USAGE_HEADERS: &[(&str, &str)] = &[
    ("accept", "application/json"),
    ("anthropic-beta", "oauth-2025-04-20"),
];
/// What Claude Code 2.1.330 sends when it asks who a token is.
const PROFILE_HEADERS: &[(&str, &str)] = &[
    ("content-type", "application/json"),
    ("cache-control", "no-cache"),
];
/// The header of a usage answer that names the organization it is for.
pub(crate) const ORGANIZATION_ID: &str = "anthropic-organization-id";
const ANSWER_MAX: usize = 256 * 1024;

/// The source of a reading this service answered.
pub const SOURCE: &str = "live Claude usage service";

/// Why an account outside the programme shows no resets. An answer, not a
/// failure.
pub const NOT_ELIGIBLE: &str = "This Claude account is not eligible for usage resets.";
pub const OTHER_ACCOUNT: &str = "The saved Claude sign-in belongs to another account than the account file, so its usage is not asked.";
pub const OTHER_ORGANIZATION: &str =
    "Claude's usage service answered for another organization than this sign-in's; not shown.";
pub const NOT_RENEWED: &str = "Sign-in expired: TTAM retries later. Starting Claude Code did not renew the saved Claude sign-in.";
/// Why Claude Code's answer is not shown where the service cannot be reached
/// to prove whose the token is.
pub const UNTIED: &str = "The saved Claude sign-in could not be tied to this account, so Claude Code's answer is not shown.";
/// Claude Code fetches nothing, so renews nothing, under
/// `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`.
pub const NOT_RENEWED_OFFLINE: &str = "Sign-in expired: start Claude Code. The Claude Code that TTAM starts does not renew the saved Claude sign-in while CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC is set; asked again later.";

/// What the usage half of an answer, and every failure of the service, says.
const USAGE_WORDS: Words = Words {
    expired: "Sign-in expired: TTAM renews it. It starts Claude Code, which renews the saved Claude sign-in when it runs.",
    unnamed: "The Claude account file names no account or no organization, so the saved sign-in cannot be tied to this account and its usage is not asked.",
    no_sign_in: "No Claude sign-in is saved in this home's credentials file.",
    signed_out: "Claude Code was signed out, so no sign-in is saved in this home.",
    without_quota: "This Claude account does not expose subscription usage limits.",
    sign_in_unreadable: "The saved Claude sign-in could not be read, changed while it was read, or names another account or organization than the account file.",
    keyring: concat!(
        "Claude Code keeps its sign-in in ",
        crate::token_usage::keyring!(),
        crate::token_usage::keyring_unread!()
    ),
    elsewhere: "Claude Code may sign in with something other than this home's credentials file.",
    unreachable: "Claude's usage service could not be reached.",
    rejected: "Claude's usage service did not accept the saved sign-in.",
    forbidden: "Claude's usage service refused the request (HTTP 403).",
    rate_limit: "Claude's usage service turned the request away (a rate limit).",
    service_unavailable: "Claude's usage service turned the request away (HTTP 503).",
    status: "Claude's usage service answered with an error.",
    answer: "Claude's usage service gave an answer that could not be read.",
    no_windows: "Claude's usage service returned no valid usage windows.",
    cancelled: "The usage query was stopped.",
    shares: None,
};

pub static WORDS: Words = USAGE_WORDS;

/// What the resets half of an answer says, and the reader of the resets
/// alone.
pub static RESETS: Words = Words {
    unnamed: "The saved Claude sign-in or the account file names no account or no organization, so the sign-in cannot be tied to this account and its resets are not asked.",
    without_quota: "This Claude sign-in has no usage resets to ask for.",
    keyring: concat!(
        "Usage resets are not read: Claude Code keeps its sign-in in ",
        crate::token_usage::keyring!(),
        crate::token_usage::keyring_unread!()
    ),
    elsewhere: "Usage resets are not read here: Claude Code may sign in with something other than this home's credentials file.",
    no_windows: "Claude's usage service did not say how many usage resets the account holds.",
    ..USAGE_WORDS
};

/// What an answer says of an account's resets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    Resets(Resets),
    /// The account is outside the programme, so it holds none. Not zero
    /// resets of an account that could hold some.
    NotEligible {
        observed_at_ms: u64,
    },
}

/// Whose usage a token reads, as Claude's profile endpoint answered for it.
/// A home keeps one between its attempts while its token is the same, also
/// one that names another account than its account file. Nothing in it is
/// a token or an ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Proof {
    token: Fingerprint,
    owner: AccountId,
    organization: Fingerprint,
}

/// What one attempt in web mode did.
#[derive(Debug)]
pub struct Web {
    pub outcome: Outcome,
    /// The proof the home keeps after the attempt.
    pub proof: Option<Proof>,
    /// How each of its requests that ended in one of these ways ended, in
    /// the order they were made.
    pub reached: Vec<Reached>,
}

/// How a request of an attempt ended, where that says whether the service
/// can be reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reached {
    /// The endpoint answered: a status, or at least the head of an answer.
    Answered,
    /// No secured connection came about.
    Unreachable,
}

/// What an attempt in web mode found.
#[derive(Debug)]
pub enum Outcome {
    /// The home may not use its saved sign-in here: Claude Code is asked
    /// instead. Nothing was asked.
    Child,
    /// What the sign-in said, and what the service answered when it was
    /// asked.
    Query(Query<Halves>),
    /// The profile names another account than the account file: nothing
    /// else is asked with the token.
    OtherAccount,
    /// The usage answer was for another organization than the token's: it
    /// is not taken.
    OtherOrganization,
    /// The sign-in has expired, or the service rejected its token, the one
    /// with this fingerprint: Claude Code renews it when it runs.
    Renew(AccountId, Fingerprint),
}

/// Why Claude Code is not started for a home.
#[derive(Debug)]
pub enum Refused {
    /// The attempt that took its place, or found it may not start.
    Web(Web),
    /// The service cannot be reached, and nothing ties the sign-in to the
    /// account the home was proven for.
    Untied,
}

/// What the answer of a Claude Code that [`ClaudeReader::launch`] started
/// is taken on.
#[derive(Debug)]
pub struct Check {
    /// The credentials file's stamp, where the home's files can be looked
    /// at.
    credentials: Option<Option<Stamp>>,
    /// What a read of a sign-in in the macOS keychain found.
    keychain: Option<Held>,
}

/// What a read of a sign-in in the macOS keychain found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Held {
    Token(AccountId, Fingerprint),
    NoToken,
    /// The keychain did not give it, or the account file changed while it
    /// was read.
    NotGiven,
}

impl Held {
    fn of(saved: &Option<saved::Saved>) -> Self {
        match saved {
            Some(saved::Saved::Valid(sign_in)) => {
                Self::Token(sign_in.account, sign_in.token.fingerprint())
            }
            None | Some(saved::Saved::NotReadableHere(Unread::Withheld)) => Self::NotGiven,
            Some(_) => Self::NoToken,
        }
    }
}

/// Whether the sign-in `saved` is `account`'s as far as can be told without
/// asking: the owner `proof` proved for its very token, or without such a
/// proof the account its credentials name.
fn tied(saved: Option<saved::Saved>, account: AccountId, proof: Option<Proof>) -> bool {
    match saved {
        Some(saved::Saved::Valid(sign_in)) if sign_in.account == account => {
            match proof.filter(|proof| proof.token == sign_in.token.fingerprint()) {
                Some(proof) => proof.owner == account,
                None => sign_in.kind.named,
            }
        }
        _ => false,
    }
}

fn withheld() -> Outcome {
    Outcome::Query(Query::Unreadable(Failure::NotReadHere(Unread::Withheld)))
}

/// The stamp of the credentials file in `place`, where it can be looked at.
fn credentials_in(place: &Place) -> Option<Option<Stamp>> {
    place
        .look()
        .ok()
        .map(|stamps| stamps.credentials().cloned())
}

/// The two parts of one usage answer, each read on its own.
#[derive(Debug)]
pub struct Halves {
    pub usage: Result<Box<AccountReading>, Failure>,
    pub resets: Result<Found, Failure>,
}

/// Asks Claude's usage service. It keeps no state between queries: a home's
/// [`Proof`] is the caller's.
pub struct ClaudeReader {
    client: Client,
    /// The wall clock: an expiry and a reading are dated by it.
    clock: fn() -> u64,
    /// Runs before each read of the sign-in, so that a test can change it
    /// then.
    #[cfg(test)]
    before_read: Option<Box<crate::token_usage::tests::Hook>>,
    #[cfg(test)]
    before_request: Option<Box<dyn Fn() + Send + Sync>>,
}

impl Default for ClaudeReader {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeReader {
    pub fn new() -> Self {
        // No test reaches Anthropic: the real reader gets a transport that
        // refuses each request and counts it.
        #[cfg(test)]
        return Self::with_transport(Box::new(crate::token_usage::tests::Offline));
        #[cfg(not(test))]
        Self {
            client: Client::new(&ORIGINS, limits()),
            clock: now_ms,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_transport(transport: Box<dyn crate::http::Transport>) -> Self {
        Self {
            client: Client::with_transport(&ORIGINS, limits(), transport),
            clock: crate::model::now_ms,
            before_read: None,
            before_request: None,
        }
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

    /// This reader, running `hook` right before it builds each request.
    #[cfg(test)]
    pub(crate) fn before_request(self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            before_request: Some(Box::new(hook)),
            ..self
        }
    }

    /// This reader on the wall clock `clock`.
    #[cfg(test)]
    pub(crate) fn on_clock(self, clock: fn() -> u64) -> Self {
        Self { clock, ..self }
    }

    /// The stamps the sign-in saved in `place` was read with, when it still
    /// holds `token`, the token a renewal is for, of the account `expected`:
    /// the one case in which Claude Code is started to renew it. Its token
    /// is dropped, and zeroed, at once.
    pub fn holds(
        &self,
        place: &Place,
        expected: Account,
        token: Fingerprint,
        cancel: Cancel<'_>,
    ) -> Option<Stamps> {
        match self.saved(place, Rule::Proven, cancel)? {
            saved::Saved::Valid(sign_in)
                if Account::Named(sign_in.account) == expected
                    && sign_in.token.fingerprint() == token =>
            {
                Some(sign_in.kind.stamps)
            }
            _ => None,
        }
    }

    /// Whether the sign-in saved in `place` is `account`'s as far as can be
    /// told without asking: the owner `proof` proved for its very token, or
    /// without such a proof the account its credentials name. Its token is
    /// dropped, and zeroed, at once.
    #[cfg(test)]
    pub fn tied(
        &self,
        place: &Place,
        account: AccountId,
        proof: Option<Proof>,
        cancel: Cancel<'_>,
    ) -> bool {
        tied(self.saved(place, Rule::Proven, cancel), account, proof)
    }

    /// One attempt in web mode for the home whose sign-in is saved in
    /// `place`, when a check saw `expected` signed in, with the proof
    /// `proof` the home kept. The usage half is read into `row`. The token
    /// is dropped, and zeroed, before this returns.
    pub fn web(
        &self,
        place: &Place,
        expected: Account,
        proof: Option<Proof>,
        row: AccountUsage,
        cancel: Cancel<'_>,
    ) -> Web {
        let saved = self.saved(place, Rule::Proven, cancel);
        self.decide(place, expected, proof, saved, row, cancel)
    }

    /// Whether Claude Code may be started for the home whose sign-in is
    /// saved in `place`, which a check saw `expected` signed in to: the one
    /// decision for every start whose answer is used. With `row`, a read of
    /// the sign-in that the home may use asks the service instead, as
    /// [`Self::web`] does; without, the service cannot be reached, and the
    /// sign-in must be tied to `expected` by `proof` or by its credentials.
    ///
    /// Claude Code picks its sign-in itself when it runs, which TTAM cannot
    /// see. A start gives the [`Check`] its answer is taken on: what was
    /// read before is still there once it answered.
    pub fn launch(
        &self,
        place: &Place,
        expected: Account,
        proof: Option<Proof>,
        row: Option<AccountUsage>,
        cancel: Cancel<'_>,
    ) -> Result<Check, Refused> {
        let credentials = credentials_in(place);
        let saved = self.saved(place, Rule::Proven, cancel);
        let keychain = place.reads_keychain().then(|| Held::of(&saved));
        match row {
            Some(row) => {
                let web = self.decide(place, expected, proof, saved, row, cancel);
                if !matches!(web.outcome, Outcome::Child) {
                    return Err(Refused::Web(web));
                }
            }
            // Claude Code would read the same item through its own process,
            // which macOS may answer with a dialog again.
            None if matches!(saved, Some(saved::Saved::NotReadableHere(Unread::Withheld))) => {
                return Err(Refused::Web(Web {
                    outcome: withheld(),
                    proof,
                    reached: Vec::new(),
                }));
            }
            None => {
                if !matches!(expected, Account::Named(account) if tied(saved, account, proof)) {
                    return Err(Refused::Untied);
                }
            }
        }
        Ok(Check {
            credentials,
            keychain,
        })
    }

    /// Whether the answer of Claude Code started on `check` may be taken:
    /// the credentials file is as it was, and a sign-in in the macOS
    /// keychain, which has no stamp, holds the same token of the same
    /// account when it is read again. A read the keychain does not give
    /// takes nothing.
    pub fn accepts(&self, place: &Place, check: &Check, cancel: Cancel<'_>) -> bool {
        credentials_in(place) == check.credentials
            && check.keychain.is_none_or(|before| {
                let after = Held::of(&self.saved(place, Rule::Proven, cancel));
                after != Held::NotGiven && after == before
            })
    }

    /// [`Self::web`] with the sign-in `saved`, read for it.
    ///
    /// The home may not use its saved sign-in, and nothing is asked, where
    /// Claude Code may sign in with something else, where the account file
    /// names no account and organization to prove a token against, and
    /// where no sign-in TTAM can read is saved: Claude Code may still find
    /// one TTAM does not know of. A sign-in the keychain did not give is
    /// none of those.
    fn decide(
        &self,
        place: &Place,
        expected: Account,
        proof: Option<Proof>,
        saved: Option<saved::Saved>,
        row: AccountUsage,
        cancel: Cancel<'_>,
    ) -> Web {
        let mut web = Web {
            outcome: Outcome::Child,
            proof,
            reached: Vec::new(),
        };
        web.outcome = match (expected, saved) {
            (_, Some(saved::Saved::NotReadableHere(Unread::Withheld))) => withheld(),
            (Account::Named(account), saved) => match saved {
                // Changed while it was read, or could not be opened for the
                // moment: a failed attempt, which says nothing of the mode.
                None => Outcome::Query(Query::Unreadable(Failure::SignInUnreadable)),
                Some(saved::Saved::Valid(sign_in))
                    if sign_in.account == account
                        && saved::expiring(sign_in.expires_at_ms, (self.clock)()) =>
                {
                    let token = sign_in.token.fingerprint();
                    match web.proof {
                        // Renewed, it would still be another account's.
                        Some(proof) if proof.token == token && proof.owner != account => {
                            Outcome::OtherAccount
                        }
                        _ => Outcome::Renew(account, token),
                    }
                }
                Some(saved::Saved::Valid(sign_in)) if sign_in.account == account => {
                    self.ask(place, sign_in, row, &mut web, cancel)
                }
                Some(
                    saved::Saved::NotReadableHere(_)
                    | saved::Saved::Missing
                    | saved::Saved::SignedOut
                    | saved::Saved::Unnamed
                    | saved::Saved::Unreadable {
                        account: None | Some(Account::NotRead),
                    },
                ) => Outcome::Child,
                Some(saved) => Outcome::Query(not_asked(saved)),
            },
            (_, _) => Outcome::Child,
        };
        web
    }

    /// Reads the sign-in saved in `place` and asks with it for the account's
    /// resets alone, when it and the account file both name `expected`, the
    /// account and organization the caller saw signed in, and it has not
    /// expired. Both are read again once the answer came, which is taken
    /// only when they still do. The token is dropped, and zeroed, before
    /// this returns. For a home that Claude Code itself is asked for.
    ///
    /// `expected` comes from the account file, which is not the file that
    /// holds the sign-in: without an account there, there is nothing to tie
    /// a sign-in to, and nothing is read. A sign-in that names no account,
    /// or none saved, says nothing against it, so the query says what it
    /// found for that account.
    pub fn resets(&self, place: &Place, expected: Account, cancel: Cancel<'_>) -> Query<Found> {
        match expected {
            Account::Named(_) => {}
            Account::NotRead => {
                // The account file itself could not be read: nothing says
                // that the sign-in is anywhere else.
                let failure = place.look().err().unwrap_or(Failure::SignInUnreadable);
                return Query::Unreadable(failure);
            }
            Account::Unnamed | Account::Absent => {
                return Query::NotAsked(expected, NotAsked::Unnamed);
            }
        }
        let read = || {
            self.saved(place, Rule::Named, cancel)
                .unwrap_or(saved::Saved::Unreadable { account: None })
        };
        match crate::token_usage::query(
            read(),
            expected,
            cancel,
            |sign_in| self.resets_of(place, sign_in, cancel),
            read,
        ) {
            Query::NotAsked(account, why) if !matches!(account, Account::Named(_)) => {
                Query::NotAsked(expected, why)
            }
            query => query,
        }
    }

    fn saved(&self, place: &Place, rule: Rule, cancel: Cancel<'_>) -> Option<saved::Saved> {
        #[cfg(test)]
        if let Some(hook) = &self.before_read {
            hook(cancel);
        }
        if crate::http::cancelled(cancel) {
            return None;
        }
        saved::read_whole(place, rule, cancel, self.clock)
    }
}

/// Claude Code's own 5 s for the usage, also for the profile: an attempt
/// takes at most twice that.
fn limits() -> Limits {
    Limits {
        connect: Duration::from_secs(4),
        read: Duration::from_secs(5),
        total: Duration::from_secs(5),
        body_max: ANSWER_MAX,
    }
}
