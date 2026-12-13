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

use crate::account_usage::{Stamp, claude_usage};
use crate::claude_sign_in::{self as saved, Fingerprint, Place, Rule, SignIn, Stamps, fingerprint};
use crate::http::{
    Bearer, Cancel, Client, HttpError, Limits, Method, Origin, RETRY_AFTER, Request, Response,
    Route,
};
#[cfg(not(test))]
use crate::model::now_ms;
use crate::model::{AccountReading, AccountUsage, Resets};
use crate::sign_in::{Account, AccountId};
use crate::token_usage::{
    Failure, NotAsked, Object, Query, TurnedAway, Unread, Words, lenient, not_asked, object,
    unix_ms,
};
use serde::Deserialize;
use std::time::Duration;
use zeroize::Zeroize;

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

    /// Asks the usage with `sign_in`, of the account the check saw, once a
    /// proof holds for its token.
    fn ask(
        &self,
        place: &Place,
        sign_in: SignIn,
        row: AccountUsage,
        web: &mut Web,
        cancel: Cancel<'_>,
    ) -> Outcome {
        let SignIn {
            token,
            kind: saved::Kind { stamps, .. },
            account,
            ..
        } = sign_in;
        let asked = |result| Outcome::Query(Query::Asked(account, result));
        if crate::http::cancelled(cancel) {
            return asked(Err(Failure::Cancelled));
        }
        let sent = token.fingerprint();
        // The token that is sent is the one the proof was asked with.
        let proof = match web.proof.filter(|proof| proof.token == sent) {
            Some(proof) => proof,
            None => {
                web.proof = None;
                if let Err(failure) = self.unchanged(place, &stamps) {
                    return asked(Err(failure));
                }
                match self.profile(token.copy(), cancel) {
                    Ok((owner, organization)) => {
                        web.reached.push(Reached::Answered);
                        let proof = Proof {
                            token: sent,
                            owner,
                            organization,
                        };
                        web.proof = Some(proof);
                        proof
                    }
                    Err(failed) => return failed.outcome(account, sent, web),
                }
            }
        };
        if proof.owner != account {
            return Outcome::OtherAccount;
        }
        if let Err(failure) = self.unchanged(place, &stamps) {
            return asked(Err(failure));
        }
        let request = Request {
            origin: API,
            route: USAGE,
            user_agent: USER_AGENT,
            headers: USAGE_HEADERS,
            bearer: token,
            method: Method::Get,
            keep: &[RETRY_AFTER, ORGANIZATION_ID],
        };
        let response = match self.client.send(request, cancel) {
            Ok(response) => response,
            Err(error) => return Failed::Http(error).outcome(account, sent, web),
        };
        web.reached.push(Reached::Answered);
        // A refusal says nothing of whose the token is, and may come without
        // the header.
        if let Err(refused) = in_band(&response) {
            return asked(Err(refused));
        }
        // Without the header the answer names no organization: it is not
        // one that can be taken, and says nothing against the proof.
        let Some(organization) = response.header(ORGANIZATION_ID) else {
            return asked(Err(Failure::Answer));
        };
        if fingerprint(organization.as_bytes()) != proof.organization {
            web.proof = None;
            return Outcome::OtherOrganization;
        }
        let halves = halves(&response, row, (self.clock)());
        // Read again once the answer came: one of another account by then
        // takes nothing of it.
        match self.saved(place, Rule::Proven, cancel) {
            Some(saved::Saved::Valid(now)) if now.account == account => asked(Ok(halves)),
            now => Outcome::Query(not_asked(
                now.unwrap_or(saved::Saved::Unreadable { account: None }),
            )),
        }
    }

    /// Who the token `bearer` is for, as Claude's profile endpoint says: of
    /// its answer only the account's and the organization's IDs are read,
    /// and hashed at once. The answer's buffer is zeroed on every way out.
    fn profile(
        &self,
        bearer: Bearer,
        cancel: Cancel<'_>,
    ) -> Result<(AccountId, Fingerprint), Failed> {
        let request = Request {
            origin: API,
            route: PROFILE,
            user_agent: USER_AGENT,
            headers: PROFILE_HEADERS,
            bearer,
            method: Method::Get,
            keep: &[RETRY_AFTER],
        };
        let response = self.client.send(request, cancel).map_err(Failed::Http)?;
        let Profile {
            account: Object(account),
            organization: Object(organization),
        } = object(response.body.bytes()).ok_or(Failed::Answer)?;
        let mut account = account.and_then(|owner| owner.uuid);
        let mut organization = organization.and_then(|owner| owner.uuid);
        let owner = match (account.as_deref(), organization.as_deref()) {
            (Some(account), Some(organization))
                if !account.is_empty() && !organization.is_empty() =>
            {
                match saved::identity(Some(account), Some(organization)) {
                    Account::Named(owner) => Some((owner, fingerprint(organization.as_bytes()))),
                    _ => None,
                }
            }
            _ => None,
        };
        account.zeroize();
        organization.zeroize();
        owner.ok_or(Failed::Answer)
    }

    /// Whether `place` still has the stamps `stamps` it was read with:
    /// either file may have been written since.
    fn unchanged(&self, place: &Place, stamps: &Stamps) -> Result<(), Failure> {
        #[cfg(test)]
        if let Some(hook) = &self.before_request {
            hook();
        }
        match place.look() {
            Ok(now) if now == *stamps => Ok(()),
            Ok(_) => Err(Failure::SignInUnreadable),
            Err(failure) => Err(failure),
        }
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

    fn resets_of(
        &self,
        place: &Place,
        sign_in: SignIn,
        cancel: Cancel<'_>,
    ) -> Result<Found, Failure> {
        self.unchanged(place, &sign_in.kind.stamps)?;
        let request = Request {
            origin: API,
            route: USAGE,
            user_agent: USER_AGENT,
            headers: USAGE_HEADERS,
            bearer: sign_in.token,
            method: Method::Get,
            keep: &[RETRY_AFTER],
        };
        let response = self.client.send(request, cancel).map_err(refusal)?;
        in_band(&response)?;
        resets(response.body.bytes(), (self.clock)())
    }
}

/// Why a request of a web attempt brought no answer to read.
enum Failed {
    Http(HttpError),
    /// An answer that is not the one asked for.
    Answer,
}

impl Failed {
    /// What the attempt for `account`, which sent the token `sent`, found,
    /// with how the request ended noted in `web`.
    fn outcome(self, account: AccountId, sent: Fingerprint, web: &mut Web) -> Outcome {
        let error = match self {
            Self::Answer => {
                web.reached.push(Reached::Answered);
                return Outcome::Query(Query::Asked(account, Err(Failure::Answer)));
            }
            Self::Http(error) => error,
        };
        if error.answered() {
            web.reached.push(Reached::Answered);
        } else if error == HttpError::Unreachable {
            web.reached.push(Reached::Unreachable);
        }
        match error {
            HttpError::Status { status: 401, .. } => Outcome::Renew(account, sent),
            error => Outcome::Query(Query::Asked(account, Err(refusal(error)))),
        }
    }
}

/// The two IDs of a profile answer. Every other field, its email and names
/// among them, is skipped unread.
#[derive(Deserialize)]
struct Profile {
    #[serde(default)]
    account: Object<Owner>,
    #[serde(default)]
    organization: Object<Owner>,
}

#[derive(Deserialize)]
struct Owner {
    #[serde(default, deserialize_with = "lenient")]
    uuid: Option<String>,
}

/// The usage and the resets of `response`, an answer that is no refusal,
/// which `row`'s usage is read into, at `observed_at_ms`.
fn halves(response: &Response, row: AccountUsage, observed_at_ms: u64) -> Halves {
    let usage = match claude_usage(response.body.bytes(), row, observed_at_ms) {
        Ok(Some(mut reading)) => {
            reading.row.source = SOURCE.into();
            reading.row.note = None;
            Ok(Box::new(reading))
        }
        Ok(None) => Err(Failure::NoWindows),
        Err(_) => Err(Failure::Answer),
    };
    Halves {
        usage,
        resets: resets(response.body.bytes(), observed_at_ms),
    }
}

/// The service can answer a refusal with a 200 (Claude Code 2.1.330 calls
/// it an in-band error).
fn in_band(response: &Response) -> Result<(), Failure> {
    #[derive(Deserialize)]
    struct Body {
        #[serde(default)]
        error: Object<InBand>,
    }
    let refused = object::<Body>(response.body.bytes()).is_some_and(|body| {
        body.error
            .0
            .is_some_and(|error| error.kind.as_deref() == Some("rate_limit_error"))
    });
    if refused {
        return Err(Failure::Refused {
            seen: TurnedAway::RateLimit,
            retry_after: response.retry_after(),
        });
    }
    Ok(())
}

/// What a failed request means. Claude Code 2.1.330 waits after a 403 as
/// after a 429, and so does TTAM.
fn refusal(error: HttpError) -> Failure {
    match error {
        HttpError::Status {
            status: 403,
            retry_after,
        } => Failure::Refused {
            seen: TurnedAway::Forbidden,
            retry_after,
        },
        error => Failure::of(error),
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

/// The resets that `bytes`, a usage answer that is no refusal, reports at
/// `observed_at_ms`: those of every grant that is not paused, can be used
/// now and has not ended. An answer that does not state its eligibility and
/// its grants, or holds a grant without every field that decides whether it
/// counts, gives no count: one left out could make a number that is not the
/// account's.
fn resets(bytes: &[u8], observed_at_ms: u64) -> Result<Found, Failure> {
    let answer: Answer = object(bytes).ok_or(Failure::Answer)?;
    let program = answer.cedar_ember.0.ok_or(Failure::NoWindows)?;
    match program.eligible {
        // The service could not tell: Claude Code 2.1.330 takes this as no
        // answer, not as an account outside the programme.
        Some(false) if program.ineligible_reason.as_deref() == Some("unavailable") => {
            return Err(Failure::NoWindows);
        }
        Some(false) => return Ok(Found::NotEligible { observed_at_ms }),
        Some(true) => {}
        None => return Err(Failure::Answer),
    }
    let mut resets = Resets {
        available: 0,
        next_expires_at_ms: None,
        observed_at_ms,
    };
    for grant in program.grants.as_array().ok_or(Failure::Answer)? {
        let grant = grant
            .is_object()
            .then(|| Grant::deserialize(grant).ok())
            .flatten()
            .ok_or(Failure::Answer)?;
        if !grant_id(&grant.id) {
            return Err(Failure::Answer);
        }
        let ends = match grant.ends_at.as_deref() {
            None => None,
            Some(text) => Some(unix_ms(text).ok_or(Failure::Answer)?),
        };
        if grant.paused
            || !grant.usable_now
            || grant.resets_left == 0
            || ends.is_some_and(|ends| ends <= observed_at_ms)
        {
            continue;
        }
        resets.available = resets.available.saturating_add(grant.resets_left);
        resets.next_expires_at_ms = match (resets.next_expires_at_ms, ends) {
            (Some(next), Some(ends)) => Some(next.min(ends)),
            (next, ends) => next.or(ends),
        };
    }
    Ok(Found::Resets(resets))
}

#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    cedar_ember: Object<Program>,
}

#[derive(Deserialize)]
struct InBand {
    #[serde(default, rename = "type", deserialize_with = "lenient")]
    kind: Option<String>,
}

#[derive(Deserialize)]
struct Program {
    #[serde(default, deserialize_with = "lenient")]
    eligible: Option<bool>,
    #[serde(default, deserialize_with = "lenient")]
    ineligible_reason: Option<String>,
    /// Not a secret, so read whole before each grant is.
    #[serde(default)]
    grants: serde_json::Value,
}

/// A grant of one or more resets, with every field it must state. Claude
/// Code 2.1.330 requires only the identifier and the count and takes the
/// rest as false or absent, which would count a grant on a guess.
#[derive(Deserialize)]
struct Grant {
    id: String,
    resets_left: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    ends_at: Option<String>,
    paused: bool,
    usable_now: bool,
}

/// Claude Code's own pattern of a grant's identifier.
fn grant_id(id: &str) -> bool {
    (1..=40).contains(&id.len())
        && id
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::claude_sign_in::tests::{
        ACCOUNT, HIDDEN, ORGANIZATION, TOKEN, account_file, credentials, id,
    };
    use crate::claude_sign_in::{CREDENTIALS_FILE, Environment};
    use crate::http::{HttpError, Transport};
    use crate::token_usage::Unavailable;
    use crate::token_usage::Unread;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    const NOW: u64 = 1_768_000_000_000;
    pub(crate) const ENDS: &str = "2026-01-12T10:00:00Z";
    pub(crate) const ENDS_MS: u64 = 1_768_212_000_000;
    const LATER: &str = "2026-02-01T00:00:00Z";

    /// An invented answer in the shape the service gave Claude Code, with
    /// the windows the usage query reads beside the resets.
    pub(crate) fn answer(program: &str) -> String {
        format!(
            r#"{{"five_hour":{{"utilization":12.0,"resets_at":"2026-01-10T12:00:00Z"}},"seven_day":{{"utilization":40.0,"resets_at":"{ENDS}"}},"cedar_ember":{program}}}"#
        )
    }

    pub(crate) fn grant(id: &str, left: u64, ends_at: Option<&str>) -> String {
        let ends = ends_at.map_or("null".to_owned(), |ends| format!(r#""{ends}""#));
        format!(
            r#"{{"id":"{id}","resets_left":{left},"resets_total":2,"ends_at":{ends},"paused":false,"usable_now":true,"type":"weekly","clears":["seven_day"]}}"#
        )
    }

    pub(crate) fn program(grants: &[String]) -> String {
        format!(
            r#"{{"eligible":true,"grants":[{}],"next_grant_id":"g1"}}"#,
            grants.join(",")
        )
    }

    fn read(body: &str) -> Result<Resets, Failure> {
        match resets(body.as_bytes(), NOW)? {
            Found::Resets(resets) => Ok(resets),
            Found::NotEligible { .. } => panic!("not eligible"),
        }
    }

    #[test]
    fn the_usable_resets_of_live_grants_are_counted_with_the_first_end() {
        let body = answer(&program(&[
            grant("g1", 2, Some(LATER)),
            grant("g2", 1, Some(ENDS)),
            grant("g3", 1, None),
        ]));
        assert_eq!(
            read(&body),
            Ok(Resets {
                available: 4,
                next_expires_at_ms: Some(ENDS_MS),
                observed_at_ms: NOW
            })
        );
    }

    #[test]
    fn paused_ended_unusable_and_empty_grants_are_left_out() {
        let ended = "2026-01-01T00:00:00Z";
        let grants = [
            grant("g1", 1, Some(LATER)),
            grant("g2", 3, Some(ended)),
            grant("g3", 3, Some(ENDS)).replace(r#""paused":false"#, r#""paused":true"#),
            grant("g4", 3, Some(ENDS)).replace(r#""usable_now":true"#, r#""usable_now":false"#),
            grant("g9", 0, Some(ENDS)),
        ];
        let resets = read(&answer(&program(&grants))).unwrap();
        assert_eq!(
            (resets.available, resets.next_expires_at_ms),
            (1, Some(1_769_904_000_000))
        );
    }

    /// A count is given only for an answer that states eligibility and its
    /// grants in full: anything less is unknown, never a number.
    #[test]
    fn an_incomplete_answer_or_grant_gives_no_count() {
        let whole = grant("g1", 3, Some(ENDS));
        let parts = [
            (r#""id":"g1","#, ""),
            (r#""id":"g1""#, r#""id":"G 1""#),
            (r#""id":"g1""#, r#""id":"""#),
            (r#""id":"g1""#, r#""id":7"#),
            (r#""usable_now":true,"#, ""),
            (r#""paused":false,"#, ""),
            (r#""paused":false"#, r#""paused":"no""#),
            (r#""ends_at":"2026-01-12T10:00:00Z","#, ""),
            (r#""2026-01-12T10:00:00Z""#, r#""soon""#),
            (r#""resets_left":3"#, r#""resets_left":"3""#),
            (r#""resets_left":3"#, r#""resets_left":3.5"#),
            (r#""resets_left":3,"#, ""),
        ];
        let incomplete = [
            // The programme without its eligibility or its grants.
            answer("{}"),
            answer(r#"{"eligible":"yes","grants":[]}"#),
            answer(r#"{"eligible":true}"#),
            answer(r#"{"eligible":true,"grants":null}"#),
            answer(r#"{"eligible":true,"grants":{}}"#),
            // A grant with only a count and that it can be used now.
            answer(&program(&[r#"{"resets_left":4,"usable_now":true}"#.into()])),
            answer(&program(&[whole.clone(), r#"["g8",3]"#.into()])),
        ]
        .into_iter()
        .chain(parts.map(|(from, to)| {
            assert!(whole.contains(from), "{from}");
            answer(&program(&[
                grant("g0", 1, None),
                whole.replacen(from, to, 1),
            ]))
        }));
        for body in incomplete {
            assert_eq!(read(&body), Err(Failure::Answer), "{body}");
        }
    }

    /// An account outside the programme is said to be, as Claude's usage
    /// service gave it on 2026-11-23; an answer that says nothing of the
    /// programme leaves the resets unknown. Neither is zero resets.
    #[test]
    fn an_account_outside_the_programme_is_not_eligible_and_silence_is_unknown() {
        let outside = r#"{"at_limit":false,"cooldown_until":null,"eligible":false,"event_props":null,"exhausted":[],"grants":[],"ineligible_reason":"invented","next_grant_id":null,"weekly_resets_at":null}"#;
        assert_eq!(
            resets(answer(outside).as_bytes(), NOW),
            Ok(Found::NotEligible {
                observed_at_ms: NOW
            })
        );
        for silent in [
            r#"{"five_hour":{"utilization":1}}"#.to_owned(),
            answer("null"),
            answer(r#"["g1"]"#),
            // The service could not tell, which Claude Code 2.1.330 takes
            // as no answer.
            answer(r#"{"eligible":false,"ineligible_reason":"unavailable","grants":[]}"#),
        ] {
            assert_eq!(read(&silent), Err(Failure::NoWindows), "{silent}");
        }
        assert_eq!(read("[]"), Err(Failure::Answer));
        assert_eq!(read("<html>"), Err(Failure::Answer));
    }

    /// The user agent of each request a test transport was asked.
    type Asked = Arc<Mutex<Vec<String>>>;

    struct Scripted {
        answers: Mutex<Vec<Result<Vec<u8>, HttpError>>>,
        asked: Asked,
    }

    impl Transport for Scripted {
        fn send(
            &self,
            request: crate::http::Request,
            _: Cancel<'_>,
        ) -> Result<crate::http::Response, HttpError> {
            assert!(request.bearer.is(TOKEN));
            assert!(request.origin == API && request.route == USAGE);
            assert_eq!(request.method, Method::Get);
            self.asked
                .lock()
                .unwrap()
                .push(request.user_agent.to_owned());
            self.answers.lock().unwrap().remove(0).map(Into::into)
        }
    }

    fn scripted(answers: Vec<Result<Vec<u8>, HttpError>>) -> (Box<dyn Transport>, Asked) {
        let asked = Asked::default();
        (
            Box::new(Scripted {
                answers: Mutex::new(answers),
                asked: Arc::clone(&asked),
            }),
            asked,
        )
    }

    fn running() -> [Arc<std::sync::atomic::AtomicBool>; 1] {
        [Default::default()]
    }

    struct Home {
        dir: tempfile::TempDir,
        place: Place,
    }

    fn home(credentials: &str) -> Home {
        home_in(credentials, Environment::default())
    }

    /// A home whose sign-in TTAM reads in `environment`, with the remote
    /// sign-in files of Linux looked for in its folder `remote`.
    fn home_in(credentials: &str, environment: Environment) -> Home {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(CREDENTIALS_FILE), credentials).unwrap();
        let account = dir.path().join(".claude.json");
        std::fs::write(&account, account_file(ACCOUNT, ORGANIZATION, false)).unwrap();
        let remote = dir.path().join("remote");
        std::fs::create_dir(&remote).unwrap();
        let place = Place::of(dir.path(), account, &environment).with_remote(remote);
        Home { dir, place }
    }

    fn valid() -> String {
        credentials(Some(ACCOUNT), 4_000_000_000_000)
    }

    #[test]
    fn one_get_to_the_fixed_address_with_a_truthful_user_agent_reads_the_resets() {
        let body = answer(&program(&[grant("g1", 2, Some(LATER))])).into_bytes();
        let (transport, asked) = scripted(vec![Ok(body.clone()), Ok(body)]);
        let home = home(&valid());
        let reader = ClaudeReader::with_transport(transport).on_clock(|| NOW);
        let query = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
        let Query::Asked(account, Ok(Found::Resets(resets))) = query else {
            panic!("{query:?}");
        };
        assert_eq!(account, id(ACCOUNT));
        assert_eq!(resets.available, 2);
        assert_eq!(
            *asked.lock().unwrap(),
            [concat!("ttam/", env!("CARGO_PKG_VERSION"))]
        );
        // What a query says holds nothing read from the sign-in.
        let shown = format!(
            "{:?}",
            reader.resets(&home.place, Account::Named(id(ACCOUNT)), &[])
        );
        assert!(
            HIDDEN.iter().all(|hidden| !shown.contains(hidden)),
            "{shown}"
        );
    }

    /// Claude Code 2.1.330 takes a 429, a 403 and a 200 that holds a
    /// `rate_limit_error` as a refusal; TTAM does the same. A 503 without a
    /// time and any other error stay failures.
    #[test]
    fn a_rate_limit_or_a_403_in_any_shape_is_a_refusal() {
        let status = |status, seconds: Option<u64>| {
            Err(HttpError::Status {
                status,
                retry_after: seconds.map(std::time::Duration::from_secs),
            })
        };
        let refused = |seen, seconds: Option<u64>| Failure::Refused {
            seen,
            retry_after: seconds.map(std::time::Duration::from_secs),
        };
        let in_band = br#"{"error":{"type":"rate_limit_error","message":"synthetic"}}"#;
        let other_error = br#"{"error":{"type":"api_error","message":"synthetic"}}"#;
        for (answer, failure) in [
            (
                status(429, Some(30)),
                refused(TurnedAway::RateLimit, Some(30)),
            ),
            (status(429, None), refused(TurnedAway::RateLimit, None)),
            (status(403, None), refused(TurnedAway::Forbidden, None)),
            (
                status(403, Some(30)),
                refused(TurnedAway::Forbidden, Some(30)),
            ),
            (
                status(503, Some(30)),
                refused(TurnedAway::ServiceUnavailable, Some(30)),
            ),
            (Ok(in_band.to_vec()), refused(TurnedAway::RateLimit, None)),
            (status(503, None), Failure::Status),
            (status(401, None), Failure::Rejected),
            (Ok(other_error.to_vec()), Failure::NoWindows),
        ] {
            let shown = format!("{answer:?}");
            let (transport, asked) = scripted(vec![answer]);
            let home = home(&valid());
            let reader = ClaudeReader::with_transport(transport).on_clock(|| NOW);
            let query = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
            assert!(
                matches!(query, Query::Asked(_, Err(found)) if found == failure),
                "{shown}: {query:?}"
            );
            assert_eq!(asked.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn a_sign_in_of_another_account_or_that_names_none_asks_nothing() {
        let home = home(&valid());
        let reader = ClaudeReader::new();
        crate::token_usage::tests::watch(TOKEN);
        let other = Account::of(Some("00000000-0000-4000-8000-00000000c1a1"));
        assert!(matches!(
            reader.resets(&home.place, other, &running()),
            Query::NotAsked(account, NotAsked::Other) if account == Account::Named(id(ACCOUNT))
        ));
        std::fs::write(
            home.dir.path().join(CREDENTIALS_FILE),
            credentials(None, 4_000_000_000_000),
        )
        .unwrap();
        let row = Account::Named(id(ACCOUNT));
        assert!(matches!(
            reader.resets(&home.place, row, &running()),
            Query::NotAsked(account, NotAsked::Unnamed) if account == row
        ));
        std::fs::remove_file(home.dir.path().join(CREDENTIALS_FILE)).unwrap();
        assert!(matches!(
            reader.resets(&home.place, row, &running()),
            Query::NotAsked(account, NotAsked::Unavailable(Unavailable::NoSignIn)) if account == row
        ));
        // An account file that names no account leaves the sign-in unread.
        let reads = crate::secret::tests::reads_under(home.dir.path());
        for unnamed in [Account::Unnamed, Account::Absent] {
            assert!(matches!(
                reader.resets(&home.place, unnamed, &running()),
                Query::NotAsked(account, NotAsked::Unnamed) if account == unnamed
            ));
        }
        // One the check could not read is unreadable, not kept elsewhere.
        assert!(matches!(
            reader.resets(&home.place, Account::NotRead, &running()),
            Query::Unreadable(Failure::SignInUnreadable)
        ));
        assert_eq!(crate::secret::tests::reads_under(home.dir.path()), reads);
        assert_eq!(crate::token_usage::tests::asked_with(TOKEN), 0);
    }

    /// Claude Code may sign in with something other than the home's
    /// credentials file wherever a variable of one of these families is set
    /// in TTAM's environment, which it would inherit, or a file says the
    /// sign-in is kept elsewhere. Then nothing is read or asked, and the row
    /// says why in one sentence. Each family has a name Claude Code 2.1.330
    /// reads and one it does not know, which counts as well. A plain
    /// environment, also one of an enclosing Claude Code session, is asked.
    #[test]
    fn where_claude_code_may_use_another_sign_in_nothing_is_read_or_asked() {
        // A variable Claude Code 2.1.330 reads, and an invented one of its
        // family.
        let families = [
            // A token, a key or an account handed over.
            ("ANTHROPIC_API_KEY", "ANTHROPIC_API_KEY_SYNTHETIC"),
            ("ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_AUTH_TOKEN_SYNTHETIC"),
            (
                "ANTHROPIC_IDENTITY_TOKEN_FILE",
                "ANTHROPIC_IDENTITY_TOKEN_SYNTHETIC",
            ),
            ("CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_OAUTH_SYNTHETIC"),
            (
                "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
                "CLAUDE_CODE_API_KEY_SYNTHETIC",
            ),
            (
                "CLAUDE_CODE_GATEWAY_TOKEN",
                "CLAUDE_CODE_GATEWAY_TOKEN_SYNTHETIC",
            ),
            (
                "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
                "CLAUDE_CODE_SESSION_ACCESS_SYNTHETIC",
            ),
            (
                "CLAUDE_CODE_SESSIONS_OAUTH_TOKEN",
                "CLAUDE_CODE_SESSIONS_OAUTH_SYNTHETIC",
            ),
            (
                "CLAUDE_CODE_WEBSOCKET_AUTH_FILE_DESCRIPTOR",
                "CLAUDE_CODE_WEBSOCKET_AUTH_SYNTHETIC",
            ),
            (
                "CLAUDE_SESSION_INGRESS_TOKEN_FILE",
                "CLAUDE_SESSION_INGRESS_SYNTHETIC",
            ),
            (
                "CCR_AGENT_PROXY_TOKEN_FILE_DESCRIPTOR",
                "CCR_AGENT_PROXY_SYNTHETIC",
            ),
            ("CLAUDE_BG_AUTH_SNAPSHOT_PATH", "CLAUDE_BG_SYNTHETIC"),
            ("CLAUDE_CODE_ACCOUNT_UUID", "CLAUDE_CODE_ACCOUNT_SYNTHETIC"),
            (
                "CLAUDE_CODE_ORGANIZATION_UUID",
                "CLAUDE_CODE_ORGANIZATION_SYNTHETIC",
            ),
            ("CLAUDE_CODE_USER_EMAIL", "CLAUDE_CODE_USER_EMAIL_SYNTHETIC"),
            (
                "CLAUDE_CODE_LAUNCHER_RUNS_API_KEY_HELPER",
                "CLAUDE_CODE_LAUNCHER_SYNTHETIC",
            ),
            ("CLAUDE_CODE_HFI_BEARER_TOKEN", "CLAUDE_CODE_HFI_SYNTHETIC"),
            (
                "ANTHROPIC_CUSTOM_HEADERS",
                "ANTHROPIC_CUSTOM_HEADERS_SYNTHETIC",
            ),
            // Another provider or service address.
            ("CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_SYNTHETIC_CLOUD"),
            (
                "AWS_BEARER_TOKEN_BEDROCK",
                "AWS_BEARER_TOKEN_BEDROCK_SYNTHETIC",
            ),
            ("ANTHROPIC_BEDROCK_BASE_URL", "ANTHROPIC_BEDROCK_SYNTHETIC"),
            ("ANTHROPIC_VERTEX_PROJECT_ID", "ANTHROPIC_VERTEX_SYNTHETIC"),
            ("ANTHROPIC_FOUNDRY_RESOURCE", "ANTHROPIC_FOUNDRY_SYNTHETIC"),
            ("ANTHROPIC_AWS_WORKSPACE_ID", "ANTHROPIC_AWS_SYNTHETIC"),
            (
                "ANTHROPIC_GOOGLE_CLOUD_PROJECT",
                "ANTHROPIC_GOOGLE_CLOUD_SYNTHETIC",
            ),
            ("CLOUD_ML_REGION", "CLOUD_ML_REGION_SYNTHETIC"),
            ("ANTHROPIC_UNIX_SOCKET", "ANTHROPIC_UNIX_SOCKET_SYNTHETIC"),
            ("ANTHROPIC_BASE_URL", "ANTHROPIC_BASE_URL_SYNTHETIC"),
            (
                "CLAUDE_CODE_API_BASE_URL",
                "CLAUDE_CODE_API_BASE_URL_SYNTHETIC",
            ),
            // A profile or a federation.
            ("ANTHROPIC_PROFILE", "ANTHROPIC_PROFILE_SYNTHETIC"),
            ("ANTHROPIC_CONFIG_DIR", "ANTHROPIC_CONFIG_DIR_SYNTHETIC"),
            (
                "ANTHROPIC_FEDERATION_RULE_ID",
                "ANTHROPIC_FEDERATION_SYNTHETIC",
            ),
            (
                "ANTHROPIC_ORGANIZATION_ID",
                "ANTHROPIC_ORGANIZATION_SYNTHETIC",
            ),
            ("ANTHROPIC_WORKSPACE_ID", "ANTHROPIC_WORKSPACE_SYNTHETIC"),
            (
                "ANTHROPIC_SERVICE_ACCOUNT_ID",
                "ANTHROPIC_SERVICE_ACCOUNT_SYNTHETIC",
            ),
            (
                "CLAUDE_CODE_FEDERATION_CACHE_DIR",
                "CLAUDE_CODE_FEDERATION_SYNTHETIC",
            ),
            // The plain mode, which reads no saved login.
            ("CLAUDE_CODE_SIMPLE", "CLAUDE_CODE_SIMPLE_SYNTHETIC"),
            // Another place for the sign-in, or a forced one.
            (
                "CLAUDE_SECURESTORAGE_CONFIG_DIR",
                "CLAUDE_SECURESTORAGE_SYNTHETIC",
            ),
            (
                "CLAUDE_CODE_FORCE_WINDOWS_CREDMAN",
                "CLAUDE_CODE_FORCE_WINDOWS_SYNTHETIC",
            ),
            // Another sign-in address.
            (
                "CLAUDE_CODE_CUSTOM_OAUTH_URL",
                "CLAUDE_CODE_CUSTOM_OAUTH_SYNTHETIC",
            ),
            (
                "CLAUDE_LOCAL_OAUTH_API_BASE",
                "CLAUDE_LOCAL_OAUTH_SYNTHETIC",
            ),
            // A host that manages the sign-in.
            (
                "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
                "CLAUDE_CODE_PROVIDER_SYNTHETIC",
            ),
            (
                "CLAUDE_CODE_HOST_AUTH_ENV_VAR",
                "CLAUDE_CODE_HOST_AUTH_SYNTHETIC",
            ),
            (
                "CLAUDE_CODE_HOST_CREDS_FILE",
                "CLAUDE_CODE_HOST_CREDS_SYNTHETIC",
            ),
            (
                "CLAUDE_CODE_HOST_OWNED_CONFIG_DIR",
                "CLAUDE_CODE_HOST_OWNED_SYNTHETIC",
            ),
            (
                "CLAUDE_CODE_SDK_HAS_OAUTH_REFRESH",
                "CLAUDE_CODE_SDK_HAS_SYNTHETIC",
            ),
            ("CLAUDE_CODE_REMOTE", "CLAUDE_CODE_REMOTE_SYNTHETIC"),
        ];
        let not_read = |environment: &[(&str, &str)], files: &dyn Fn(&Path), store: Unread| {
            let (transport, asked) = scripted(vec![]);
            let home = home_in(&valid(), Environment::of(environment.iter().copied()));
            files(home.dir.path());
            let credentials = home.dir.path().join(CREDENTIALS_FILE);
            let reader = ClaudeReader::with_transport(transport).on_clock(|| NOW);
            let query = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
            let case = format!("{environment:?}");
            assert!(
                matches!(
                    query,
                    Query::Unreadable(Failure::NotReadHere(found)) if found == store
                ),
                "{case}: {query:?}"
            );
            assert!(asked.lock().unwrap().is_empty(), "{case}");
            assert_eq!(crate::secret::tests::reads_under(&credentials), 0, "{case}");
        };
        for (known, invented) in families {
            for name in [known, invented] {
                not_read(&[(name, "1")], &|_| {}, Unread::Elsewhere);
            }
        }
        // Windows finds a variable under any case of its name, and lists it
        // as it was set.
        not_read(&[("anthropic_api_key", "1")], &|_| {}, Unread::Elsewhere);
        not_read(
            &[("Claude_Code_Use_Bedrock", "1")],
            &|_| {},
            Unread::Elsewhere,
        );
        // The files that say the sign-in is kept elsewhere, looked at for
        // each query.
        not_read(
            &[],
            &|home| {
                std::fs::write(home.join(".config.json"), "{}").unwrap();
            },
            Unread::Elsewhere,
        );
        // The account file says the Credential Manager holds the sign-in.
        #[cfg(windows)]
        not_read(
            &[],
            &|home| {
                std::fs::write(
                    home.join(".claude.json"),
                    account_file(ACCOUNT, ORGANIZATION, true),
                )
                .unwrap();
            },
            Unread::Keyring,
        );
        #[cfg(target_os = "linux")]
        for remote in [".oauth_token", ".api_key"] {
            not_read(
                &[],
                &|home| {
                    std::fs::write(home.join("remote").join(remote), "synthetic").unwrap();
                },
                Unread::Elsewhere,
            );
        }
        assert_eq!(
            RESETS.failure(Failure::NotReadHere(Unread::Elsewhere)),
            "Usage resets are not read here: Claude Code may sign in with something other than this home's credentials file."
        );
        // A plain environment, one of an enclosing session and an empty
        // value of a family are asked.
        let plain: [&[(&str, &str)]; 3] = [
            &[],
            &[
                ("CLAUDECODE", "1"),
                ("CLAUDE_CODE_ENTRYPOINT", "cli"),
                ("CLAUDE_CODE_SSE_PORT", "1"),
                ("CLAUDE_CODE_SESSION_ID", "synthetic"),
                ("CLAUDE_CODE_SESSION_ATTENDED", "1"),
                ("CLAUDE_CODE_MESSAGING_TOKEN", "synthetic"),
                ("CLAUDE_CODE_EXECPATH", "synthetic"),
                ("CLAUDE_CODE_CHILD_SESSION", "1"),
                ("CLAUDE_CONFIG_DIR", "synthetic"),
                ("CLAUDE_CODE_USE_POWERSHELL_TOOL", "1"),
                ("CLAUDE_CODE_USE_NATIVE_FILE_SEARCH", "1"),
                ("claude_code_use_cowork_plugins", "1"),
                ("CLAUDE_CODE_API_KEY_HELPER_TTL_MS", "1"),
                ("CLAUDE_CODE_SIMPLE_SYSTEM_PROMPT", "1"),
                ("ANTHROPIC_MODEL", "synthetic"),
            ],
            &[("ANTHROPIC_API_KEY", "")],
        ];
        for environment in plain {
            let body = answer(&program(&[grant("g1", 1, None)])).into_bytes();
            let (transport, asked) = scripted(vec![Ok(body)]);
            let home = home_in(&valid(), Environment::of(environment.iter().copied()));
            let reader = ClaudeReader::with_transport(transport).on_clock(|| NOW);
            let query = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
            assert!(
                matches!(query, Query::Asked(_, Ok(Found::Resets(_)))),
                "{environment:?}: {query:?}"
            );
            assert_eq!(asked.lock().unwrap().len(), 1);
        }
    }

    /// Both files are stamped, and the files that say the sign-in is kept
    /// elsewhere looked for, before the files are read, again after both
    /// reads and right before the request is built, and the same around the
    /// read once the answer came: a change of either file between those
    /// moments, even one that keeps the account and organization they name,
    /// or such a file that appears, sends nothing or takes no answer in that
    /// attempt. The next attempt asks once the home is as it was.
    #[test]
    fn a_file_that_changes_while_the_sign_in_is_read_sends_nothing() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum At {
            /// As the credentials file is opened, after the account file
            /// was read.
            BetweenTheReads,
            /// After both reads, as the request is about to be built.
            BeforeTheRequest,
            /// As the credentials file is opened for the read once the
            /// answer came.
            AfterTheAnswer,
        }
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Change {
            /// The same names, one byte longer: only its stamp tells.
            Grown(&'static str),
            /// A legacy `.config.json` appears.
            Marker,
        }
        let changes = [
            Change::Grown(".claude.json"),
            Change::Grown(CREDENTIALS_FILE),
            Change::Marker,
        ];
        for change in changes {
            for at in [
                At::BetweenTheReads,
                At::BeforeTheRequest,
                At::AfterTheAnswer,
            ] {
                let case = format!("{change:?} {at:?}");
                let body = answer(&program(&[grant("g1", 2, None)])).into_bytes();
                let (transport, asked) = scripted(vec![Ok(body.clone()), Ok(body)]);
                let home = home(&valid());
                let folder = home.dir.path().to_path_buf();
                let apply = move || match change {
                    Change::Grown(name) => {
                        let path = folder.join(name);
                        let text = std::fs::read_to_string(&path).unwrap();
                        std::fs::write(&path, format!("{text} ")).unwrap();
                    }
                    Change::Marker => std::fs::write(folder.join(".config.json"), "{}").unwrap(),
                };
                let opens = std::rc::Rc::new(std::cell::Cell::new(0));
                let reader = ClaudeReader::with_transport(transport).on_clock(|| NOW);
                let reader = if at == At::BeforeTheRequest {
                    let apply = apply.clone();
                    let once = std::sync::Once::new();
                    reader.before_request(move || once.call_once(&apply))
                } else {
                    let open = if at == At::BetweenTheReads { 1 } else { 2 };
                    let opens = std::rc::Rc::clone(&opens);
                    crate::account_usage::tests::set_before_open(Some(Box::new(
                        move |opened: &Path| {
                            if opened.ends_with(CREDENTIALS_FILE) {
                                opens.set(opens.get() + 1);
                                if opens.get() == open {
                                    apply();
                                }
                            }
                        },
                    )));
                    reader
                };
                let query = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
                crate::account_usage::tests::set_before_open(None);
                let failure = match change {
                    Change::Grown(_) => Failure::SignInUnreadable,
                    Change::Marker => Failure::NotReadHere(Unread::Elsewhere),
                };
                let (asks, failed) = match at {
                    At::AfterTheAnswer => {
                        (1, matches!(query, Query::Unreadable(f) if f == failure))
                    }
                    _ => (
                        0,
                        matches!(
                            query,
                            Query::Unreadable(f) | Query::Asked(_, Err(f)) if f == failure
                        ),
                    ),
                };
                assert!(failed, "{case}: {query:?}");
                assert_eq!(asked.lock().unwrap().len(), asks, "{case}");
                if change == Change::Marker {
                    std::fs::remove_file(home.dir.path().join(".config.json")).unwrap();
                }
                let again = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
                assert!(
                    matches!(again, Query::Asked(_, Ok(Found::Resets(_)))),
                    "{case}: {again:?}"
                );
            }
        }
        assert_eq!(
            WORDS.failure(Failure::SignInUnreadable),
            "The saved Claude sign-in could not be read, changed while it was read, or names another account or organization than the account file."
        );
    }

    /// A file that says the sign-in is kept elsewhere and cannot be looked
    /// for leaves the sign-in unreadable: nothing is read or asked.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_remote_sign_in_that_cannot_be_looked_for_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        let (transport, asked) = scripted(vec![]);
        let home = home(&valid());
        let remote = home.dir.path().join("remote");
        std::fs::set_permissions(&remote, std::fs::Permissions::from_mode(0o000)).unwrap();
        let look = std::fs::symlink_metadata(remote.join(".oauth_token"));
        let denied = look.is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied);
        let query = denied.then(|| {
            ClaudeReader::with_transport(transport)
                .on_clock(|| NOW)
                .resets(&home.place, Account::Named(id(ACCOUNT)), &running())
        });
        std::fs::set_permissions(&remote, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A process that may look into any folder cannot be denied here.
        let Some(query) = query else { return };
        assert!(
            matches!(query, Query::Unreadable(Failure::SignInUnreadable)),
            "{query:?}"
        );
        assert!(asked.lock().unwrap().is_empty());
        let credentials = home.dir.path().join(CREDENTIALS_FILE);
        assert_eq!(crate::secret::tests::reads_under(&credentials), 0);
    }

    /// The account file is read with the credentials, before the request and
    /// once the answer came: when it names another account or organization
    /// than the one the row was checked with, or than the credentials, the
    /// token is not sent, or the answer not taken.
    #[test]
    fn an_account_file_that_moved_on_since_the_check_sends_nothing_and_takes_nothing() {
        let switches = [
            ("00000000-0000-4000-8000-00000000c1a1", ORGANIZATION),
            (ACCOUNT, "00000000-0000-4000-8000-00000000c0a1"),
        ];
        for (account, organization) in switches {
            for switched_at in [1, 2] {
                let body = answer(&program(&[grant("g1", 2, None)])).into_bytes();
                let (transport, asked) = scripted(vec![Ok(body)]);
                let home = home(&valid());
                let path = home.dir.path().join(".claude.json");
                let reads = Arc::new(Mutex::new(0));
                let counted = Arc::clone(&reads);
                let reader = ClaudeReader::with_hook(transport, move |_| {
                    let mut reads = counted.lock().unwrap();
                    *reads += 1;
                    if *reads == switched_at {
                        std::fs::write(&path, account_file(account, organization, false)).unwrap();
                    }
                });
                let query = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
                let moved = crate::claude_sign_in::identity(Some(account), Some(organization));
                assert!(
                    matches!(query, Query::NotAsked(said, NotAsked::Damaged) if said == moved),
                    "{switched_at}: {query:?}"
                );
                assert_eq!(asked.lock().unwrap().len(), switched_at - 1);
            }
        }
    }

    /// A query cancelled before it reads the sign-in reads none.
    #[test]
    fn a_cancelled_query_reads_no_sign_in() {
        let (transport, asked) = scripted(vec![]);
        let home = home(&valid());
        let reader = ClaudeReader::with_hook(transport, |cancel| {
            cancel[0].store(true, std::sync::atomic::Ordering::Relaxed);
        });
        reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
        assert_eq!(crate::secret::tests::reads_under(home.dir.path()), 0);
        assert!(asked.lock().unwrap().is_empty());
    }

    /// The sign-in is read again once the answer came: one of another
    /// account by then takes nothing of it.
    #[test]
    fn an_answer_that_came_after_the_sign_in_changed_is_not_taken() {
        let (transport, asked) = scripted(vec![Ok(
            answer(&program(&[grant("g1", 2, None)])).into_bytes()
        )]);
        let home = home(&valid());
        let path = home.dir.path().join(CREDENTIALS_FILE);
        let reads = Arc::new(Mutex::new(0));
        let counted = Arc::clone(&reads);
        let reader = ClaudeReader::with_hook(transport, move |_| {
            let mut reads = counted.lock().unwrap();
            *reads += 1;
            if *reads == 2 {
                std::fs::write(
                    &path,
                    credentials(
                        Some("00000000-0000-4000-8000-00000000c1a1"),
                        4_000_000_000_000,
                    ),
                )
                .unwrap();
            }
        });
        let query = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
        assert!(
            matches!(query, Query::NotAsked(account, NotAsked::Damaged) if account == Account::Named(id(ACCOUNT))),
            "{query:?}"
        );
        assert_eq!(asked.lock().unwrap().len(), 1);
    }

    // Web mode: the profile proves whose the token is, then one answer gives
    // the usage and the resets.

    /// Claude's usage service as the tests meet it: the profile says the
    /// token is `owner`'s, and the usage answers carry `organization` in
    /// their header. Each queue answers its route's next request, and an
    /// empty one answers as the service usually does.
    #[derive(Clone)]
    pub(crate) struct Service(pub(crate) Arc<Scripts>);

    pub(crate) struct Scripts {
        pub(crate) owner: Mutex<(String, String)>,
        pub(crate) organization: Mutex<Option<String>>,
        pub(crate) profiles: Mutex<std::collections::VecDeque<Result<Vec<u8>, HttpError>>>,
        pub(crate) usage: Mutex<std::collections::VecDeque<Result<Vec<u8>, HttpError>>>,
        /// The route of each request, `profile` or `usage`, in order.
        pub(crate) asked: Mutex<Vec<&'static str>>,
        /// The bearer of each request was this token.
        pub(crate) bearers: Mutex<Vec<bool>>,
        pub(crate) token: Mutex<String>,
        /// The `Retry-After` of a successful usage answer.
        pub(crate) retry_after: Mutex<Option<&'static str>>,
    }

    impl Default for Service {
        fn default() -> Self {
            Self(Arc::new(Scripts {
                owner: Mutex::new((ACCOUNT.into(), ORGANIZATION.into())),
                organization: Mutex::new(Some(ORGANIZATION.into())),
                profiles: Mutex::default(),
                usage: Mutex::default(),
                asked: Mutex::default(),
                bearers: Mutex::default(),
                token: Mutex::new(TOKEN.into()),
                retry_after: Mutex::default(),
            }))
        }
    }

    impl Service {
        pub(crate) fn asked(&self) -> Vec<&'static str> {
            self.0.asked.lock().unwrap().clone()
        }

        pub(crate) fn count(&self, route: &str) -> usize {
            self.asked().iter().filter(|asked| **asked == route).count()
        }

        pub(crate) fn then_usage(
            &self,
            answers: impl IntoIterator<Item = Result<Vec<u8>, HttpError>>,
        ) {
            self.0.usage.lock().unwrap().extend(answers);
        }

        pub(crate) fn then_profile(
            &self,
            answers: impl IntoIterator<Item = Result<Vec<u8>, HttpError>>,
        ) {
            self.0.profiles.lock().unwrap().extend(answers);
        }
    }

    /// An invented profile answer of `account` in `organization`, with
    /// fields TTAM never reads beside the IDs.
    pub(crate) fn profile_body(account: &str, organization: &str) -> Vec<u8> {
        format!(
            r#"{{"account":{{"uuid":"{account}","full_name":"Synthetic Person","display_name":"Synthetic","email":"someone@example.invalid","has_claude_max":true}},"organization":{{"uuid":"{organization}","name":"Synthetic Org","organization_type":"claude_max","rate_limit_tier":"default_claude_max_20x","plan_display_name":"Synthetic"}},"application":{{"uuid":"synthetic"}}}}"#
        )
        .into_bytes()
    }

    pub(crate) fn usage_body() -> Vec<u8> {
        answer(&program(&[grant("g1", 2, Some(ENDS))])).into_bytes()
    }

    impl Transport for Service {
        fn send(
            &self,
            request: crate::http::Request,
            _: Cancel<'_>,
        ) -> Result<crate::http::Response, HttpError> {
            assert!(request.origin == API && request.method == Method::Get);
            let token = self.0.token.lock().unwrap().clone();
            self.0
                .bearers
                .lock()
                .unwrap()
                .push(request.bearer.is(&token));
            if request.route == PROFILE {
                assert_eq!(request.headers, PROFILE_HEADERS);
                self.0.asked.lock().unwrap().push("profile");
                let next = self.0.profiles.lock().unwrap().pop_front();
                return next
                    .unwrap_or_else(|| {
                        let (account, organization) = self.0.owner.lock().unwrap().clone();
                        Ok(profile_body(&account, &organization))
                    })
                    .map(Into::into);
            }
            assert!(request.route == USAGE, "{:?}", request.route);
            assert_eq!(request.headers, USAGE_HEADERS);
            // The reader of the resets alone does not check the
            // organization.
            let route = if request.keep.contains(&ORGANIZATION_ID) {
                "usage"
            } else {
                "resets"
            };
            self.0.asked.lock().unwrap().push(route);
            let next = self.0.usage.lock().unwrap().pop_front();
            let body = next.unwrap_or_else(|| Ok(usage_body()))?;
            let organization = self.0.organization.lock().unwrap().clone();
            let retry_after = *self.0.retry_after.lock().unwrap();
            let kept: Vec<(&'static str, &str)> = organization
                .as_deref()
                .map(|organization| (ORGANIZATION_ID, organization))
                .into_iter()
                .chain(retry_after.map(|wait| (RETRY_AFTER, wait)))
                .filter(|(name, _)| request.keep.contains(name))
                .collect();
            Ok(crate::http::Response::with_kept(body, &kept))
        }
    }

    fn web(reader: &ClaudeReader, home: &Home, proof: Option<Proof>) -> Web {
        let row = crate::model::AccountUsage {
            provider: crate::model::Provider::Claude,
            home_id: "synthetic".into(),
            profile: "default".into(),
            same_account: None,
            plan: None,
            windows: Vec::new(),
            observed_at_ms: None,
            source: String::new(),
            note: None,
            status: Default::default(),
            reset_credits: None,
            sign_in: None,
        };
        reader.web(
            &home.place,
            Account::Named(id(ACCOUNT)),
            proof,
            row,
            &running(),
        )
    }

    fn asked(web: &Web) -> &Halves {
        match &web.outcome {
            Outcome::Query(Query::Asked(account, Ok(halves))) if *account == id(ACCOUNT) => halves,
            outcome => panic!("{outcome:?}"),
        }
    }

    /// A sign-in saved without the account it is for is proven by the
    /// profile, asked once; then only the usage is asked, until the token is
    /// another. Of the profile only the two IDs are read: an email of
    /// another type does not matter. Nothing shown holds a secret.
    #[test]
    fn the_profile_proves_a_token_once_and_the_usage_is_asked_with_it() {
        let service = Service::default();
        let home = home(&credentials(None, 4_000_000_000_000));
        let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
        let first = web(&reader, &home, None);
        let halves = asked(&first);
        let usage = halves.usage.as_ref().unwrap();
        assert_eq!(usage.row.source, SOURCE);
        assert_eq!(
            (usage.row.observed_at_ms, usage.row.note.as_deref()),
            (Some(NOW), None)
        );
        assert!(
            matches!(halves.resets, Ok(Found::Resets(resets)) if resets.available == 2 && resets.observed_at_ms == NOW)
        );
        assert_eq!(first.reached, [Reached::Answered, Reached::Answered]);
        assert_eq!(service.asked(), ["profile", "usage"]);
        assert!(service.0.bearers.lock().unwrap().iter().all(|sent| *sent));
        let proof = first.proof.expect("proven");
        let second = web(&reader, &home, Some(proof));
        asked(&second);
        assert_eq!(second.proof, Some(proof));
        assert_eq!(service.asked(), ["profile", "usage", "usage"]);
        // Another token of the same account: proven again before the usage.
        let other = credentials(None, 4_000_000_000_000)
            .replace(TOKEN, "sk-ant-oat01-synthetic-access-0002");
        std::fs::write(home.dir.path().join(CREDENTIALS_FILE), other).unwrap();
        *service.0.token.lock().unwrap() = "sk-ant-oat01-synthetic-access-0002".into();
        let third = web(&reader, &home, Some(proof));
        asked(&third);
        assert_ne!(third.proof, Some(proof));
        assert_eq!(
            service.asked(),
            ["profile", "usage", "usage", "profile", "usage"]
        );
        let shown = format!("{first:?}{second:?}{third:?}");
        assert!(
            HIDDEN.iter().all(|hidden| !shown.contains(hidden)),
            "{shown}"
        );
        // An email that is not a string, and every other field, is skipped.
        let odd = String::from_utf8(profile_body(ACCOUNT, ORGANIZATION))
            .unwrap()
            .replace(r#""someone@example.invalid""#, r#"{"not":["a","string"]}"#);
        service.then_profile([Ok(odd.into_bytes())]);
        asked(&web(&reader, &home, None));
    }

    /// A token whose profile names another account than the account file
    /// reads no usage, also with a proof kept from before; a profile without
    /// both IDs, or not an object, proves nothing.
    #[test]
    fn a_profile_of_another_account_or_without_its_ids_asks_no_usage() {
        let service = Service::default();
        *service.0.owner.lock().unwrap() = (
            "00000000-0000-4000-8000-00000000c1a1".into(),
            ORGANIZATION.into(),
        );
        let home = home(&valid());
        let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
        let first = web(&reader, &home, None);
        assert!(matches!(first.outcome, Outcome::OtherAccount), "{first:?}");
        let again = web(&reader, &home, first.proof);
        assert!(matches!(again.outcome, Outcome::OtherAccount));
        assert_eq!(service.asked(), ["profile"]);
        let other_organization = String::from_utf8(profile_body(
            ACCOUNT,
            "00000000-0000-4000-8000-00000000c0a1",
        ))
        .unwrap();
        for body in [
            other_organization,
            r#"{"account":{"uuid":"00000000-0000-4000-8000-00000000c1a0"}}"#.to_owned(),
            r#"{"account":{"uuid":""},"organization":{"uuid":"00000000-0000-4000-8000-00000000c0a0"}}"#.to_owned(),
            r#"{"account":"00000000-0000-4000-8000-00000000c1a0"}"#.to_owned(),
            "[]".to_owned(),
            "<html>".to_owned(),
        ] {
            let service = Service::default();
            service.then_profile([Ok(body.clone().into_bytes())]);
            let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
            let web = web(&reader, &home, None);
            assert!(
                matches!(web.outcome, Outcome::OtherAccount | Outcome::Query(Query::Asked(_, Err(Failure::Answer)))),
                "{body}: {web:?}"
            );
            assert_eq!(service.asked(), ["profile"], "{body}");
        }
    }

    /// An answer for another organization than the proven one is not
    /// taken, and the proof goes with it.
    #[test]
    fn an_answer_of_another_organization_is_discarded_with_the_proof() {
        let service = Service::default();
        *service.0.organization.lock().unwrap() =
            Some("00000000-0000-4000-8000-00000000c0a1".into());
        let home = home(&valid());
        let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
        let web = web(&reader, &home, None);
        assert!(matches!(web.outcome, Outcome::OtherOrganization), "{web:?}");
        assert_eq!(
            (web.proof, web.reached),
            (None, vec![Reached::Answered, Reached::Answered])
        );
        assert_eq!(service.asked(), ["profile", "usage"]);
    }

    /// An answer that does not say its organization names none: it is an
    /// answer that cannot be taken, and the proof of the token stays.
    #[test]
    fn an_answer_without_its_organization_is_not_taken_and_keeps_the_proof() {
        let service = Service::default();
        *service.0.organization.lock().unwrap() = None;
        let home = home(&valid());
        let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
        let web = web(&reader, &home, None);
        assert!(
            matches!(
                web.outcome,
                Outcome::Query(Query::Asked(account, Err(Failure::Answer))) if account == id(ACCOUNT)
            ),
            "{web:?}"
        );
        assert!(web.proof.is_some(), "{web:?}");
        assert_eq!(web.reached, vec![Reached::Answered, Reached::Answered]);
        assert_eq!(service.asked(), ["profile", "usage"]);
        // The next attempt asks with the proof it kept.
        *service.0.organization.lock().unwrap() = Some(ORGANIZATION.into());
        asked(&self::web(&reader, &home, web.proof));
        assert_eq!(service.asked(), ["profile", "usage", "usage"]);
    }

    /// The saved scopes: both that Claude Code requires, or no list, are
    /// asked; a list without one is unavailable and asks nothing.
    #[test]
    fn a_sign_in_without_the_usage_scopes_asks_nothing_and_without_a_list_asks() {
        let both = valid();
        let scopes = r#""scopes":["user:inference","user:profile"]"#;
        assert!(both.contains(scopes));
        for (credentials, asks) in [
            (both.clone(), true),
            (both.replace(scopes, r#""scopes":"user:inference""#), true),
            (both.replace(&format!("{scopes},"), ""), true),
            (
                both.replace(scopes, r#""scopes":["user:inference"]"#),
                false,
            ),
            (both.replace(scopes, r#""scopes":["user:profile"]"#), false),
            (both.replace(scopes, r#""scopes":[]"#), false),
        ] {
            let service = Service::default();
            let home = home(&credentials);
            let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
            let web = web(&reader, &home, None);
            if asks {
                asked(&web);
            } else {
                assert!(
                    matches!(
                        web.outcome,
                        Outcome::Query(Query::NotAsked(
                            _,
                            NotAsked::Unavailable(crate::token_usage::Unavailable::WithoutQuota)
                        ))
                    ),
                    "{credentials}: {web:?}"
                );
                assert!(service.asked().is_empty(), "{credentials}");
            }
        }
    }

    /// What each answer of the service makes of an attempt: a refusal, a
    /// failure, a renewal, or an unreachable service.
    #[test]
    fn each_answer_of_the_service_is_a_refusal_a_failure_or_a_renewal() {
        let status = |status, seconds: Option<u64>| {
            Err(HttpError::Status {
                status,
                retry_after: seconds.map(Duration::from_secs),
            })
        };
        let refused = |seen, seconds: Option<u64>| {
            Some(Failure::Refused {
                seen,
                retry_after: seconds.map(Duration::from_secs),
            })
        };
        let in_band = br#"{"error":{"type":"rate_limit_error","message":"synthetic"}}"#.to_vec();
        let answered = Some(Reached::Answered);
        type Case = (Result<Vec<u8>, HttpError>, Option<Failure>, Option<Reached>);
        let cases: Vec<Case> = vec![
            (
                status(429, Some(30)),
                refused(TurnedAway::RateLimit, Some(30)),
                answered,
            ),
            (
                status(429, None),
                refused(TurnedAway::RateLimit, None),
                answered,
            ),
            (Ok(in_band), refused(TurnedAway::RateLimit, None), answered),
            (
                status(403, None),
                refused(TurnedAway::Forbidden, None),
                answered,
            ),
            (
                status(503, Some(30)),
                refused(TurnedAway::ServiceUnavailable, Some(30)),
                answered,
            ),
            (status(503, None), Some(Failure::Status), answered),
            (status(500, None), Some(Failure::Status), answered),
            (status(404, None), Some(Failure::Status), answered),
            (Err(HttpError::Redirected), Some(Failure::Answer), answered),
            (Err(HttpError::TooLarge), Some(Failure::Answer), answered),
            // Its head came before its body broke off.
            (Err(HttpError::Unfinished), Some(Failure::Answer), answered),
            (Err(HttpError::TimedOut), Some(Failure::Unreachable), None),
            (
                Err(HttpError::Unreachable),
                Some(Failure::Unreachable),
                Some(Reached::Unreachable),
            ),
            (status(401, None), None, answered),
        ];
        for (profile_first, (answer, failure, reached)) in [false, true]
            .into_iter()
            .flat_map(|first| cases.iter().map(move |case| (first, case.clone())))
        {
            let case = format!("{profile_first} {answer:?}");
            let service = Service::default();
            if profile_first {
                // A 200 of the profile is a profile; the in-band refusal is
                // the usage's.
                if answer.as_ref().is_ok() {
                    continue;
                }
                service.then_profile([answer]);
            } else {
                service.then_usage([answer]);
            }
            let home = home(&valid());
            let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
            let web = web(&reader, &home, None);
            match failure {
                Some(failure) => assert!(
                    matches!(web.outcome, Outcome::Query(Query::Asked(_, Err(found))) if found == failure),
                    "{case}: {web:?}"
                ),
                None => assert!(
                    matches!(web.outcome, Outcome::Renew(_, token) if token == crate::claude_sign_in::fingerprint(TOKEN.as_bytes())),
                    "{case}: {web:?}"
                ),
            }
            // Each request in order: the profile's answer, when it came
            // first, ends a row of misses before the usage's.
            let profile = (!profile_first).then_some(Reached::Answered);
            let expected: Vec<Reached> = profile.into_iter().chain(reached).collect();
            assert_eq!(web.reached, expected, "{case}");
            assert_eq!(
                service.asked().len(),
                if profile_first { 1 } else { 2 },
                "{case}"
            );
        }
    }

    /// An expired sign-in, or one that expires within a minute, asks nothing
    /// and is renewed by Claude Code.
    #[test]
    fn a_sign_in_that_expires_within_a_minute_asks_nothing() {
        for expires in [NOW - 1, NOW, NOW + 60_000, NOW + 60_001] {
            let service = Service::default();
            let home = home(&credentials(Some(ACCOUNT), expires));
            let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
            let web = web(&reader, &home, None);
            if expires > NOW + 60_000 {
                asked(&web);
            } else {
                assert!(
                    matches!(web.outcome, Outcome::Renew(_, _)),
                    "{expires}: {web:?}"
                );
                assert!(service.asked().is_empty());
            }
        }
    }

    /// A home whose sign-in TTAM may not use is read through Claude Code:
    /// where Claude Code may sign in with something else, where no sign-in
    /// is saved or it cannot be read, and where the account file names no
    /// account and organization. A read that changed while it ran is a
    /// failure, which says nothing of that.
    #[test]
    fn a_home_that_may_not_use_its_sign_in_is_read_through_claude_code() {
        let service = Service::default();
        let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
        let child = |home: &Home, expected: Account| {
            let web = reader.web(
                &home.place,
                expected,
                None,
                crate::model::AccountUsage {
                    provider: crate::model::Provider::Claude,
                    home_id: String::new(),
                    profile: String::new(),
                    same_account: None,
                    plan: None,
                    windows: Vec::new(),
                    observed_at_ms: None,
                    source: String::new(),
                    note: None,
                    status: Default::default(),
                    reset_credits: None,
                    sign_in: None,
                },
                &running(),
            );
            matches!(web.outcome, Outcome::Child)
        };
        let named = Account::Named(id(ACCOUNT));
        let elsewhere = home_in(&valid(), Environment::of([("ANTHROPIC_API_KEY", "1")]));
        assert!(child(&elsewhere, named));
        let legacy = home(&valid());
        std::fs::write(legacy.dir.path().join(".config.json"), "{}").unwrap();
        assert!(child(&legacy, named));
        let missing = home(&valid());
        std::fs::remove_file(missing.dir.path().join(CREDENTIALS_FILE)).unwrap();
        assert!(child(&missing, named));
        assert!(child(&home("{\"claudeAiOauth\":"), named));
        assert!(child(&home(r#"{"mcpOAuth":{}}"#), named));
        let unnamed = home(&valid());
        std::fs::write(
            unnamed.dir.path().join(".claude.json"),
            account_file(ACCOUNT, ORGANIZATION, false).replace(ORGANIZATION, ""),
        )
        .unwrap();
        assert!(child(&unnamed, named));
        for expected in [Account::Unnamed, Account::Absent, Account::NotRead] {
            assert!(child(&home(&valid()), expected));
        }
        // Credentials that name another account are not used, and are not
        // a reason to ask Claude Code.
        let other = home(&credentials(
            Some("00000000-0000-4000-8000-00000000c1a1"),
            4_000_000_000_000,
        ));
        assert!(!child(&other, named));
        assert!(service.asked().is_empty());
        // A file that changes while it is read.
        let changing = home(&valid());
        let grown = changing.dir.path().join(CREDENTIALS_FILE);
        crate::account_usage::tests::set_before_open(Some(Box::new(move |opened: &Path| {
            if opened == grown {
                let text = std::fs::read_to_string(&grown).unwrap();
                std::fs::write(&grown, format!("{text} ")).unwrap();
            }
        })));
        let web = web(&reader, &changing, None);
        crate::account_usage::tests::set_before_open(None);
        assert!(
            matches!(
                web.outcome,
                Outcome::Query(Query::Unreadable(Failure::SignInUnreadable))
            ),
            "{web:?}"
        );
        assert!(service.asked().is_empty());
    }

    /// The usage and the resets of one answer are read each on its own: one
    /// that cannot be read leaves the other.
    #[test]
    fn the_usage_and_the_resets_of_one_answer_are_read_each_on_its_own() {
        let service = Service::default();
        service.then_usage([
            Ok(answer(r#"{"eligible":"yes"}"#).into_bytes()),
            Ok(format!(
                r#"{{"five_hour":"soon","cedar_ember":{}}}"#,
                program(&[grant("g1", 1, None)])
            )
            .into_bytes()),
        ]);
        let home = home(&valid());
        let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
        let first = web(&reader, &home, None);
        let halves = asked(&first);
        assert!(
            halves.usage.is_ok() && halves.resets == Err(Failure::Answer),
            "{halves:?}"
        );
        let second = web(&reader, &home, first.proof);
        let halves = asked(&second);
        assert!(
            matches!(halves.usage, Err(Failure::NoWindows | Failure::Answer))
                && matches!(halves.resets, Ok(Found::Resets(_))),
            "{halves:?}"
        );
    }

    /// A refusal is read before the answer's organization: one that names
    /// none is a refusal with its own wait, and the proof stays. An answer
    /// that is no refusal still needs exactly the proven organization.
    #[test]
    fn a_refusal_without_the_organization_header_is_a_refusal_and_keeps_the_proof() {
        let in_band = br#"{"error":{"type":"rate_limit_error","message":"synthetic"}}"#.to_vec();
        let service = Service::default();
        *service.0.organization.lock().unwrap() = None;
        *service.0.retry_after.lock().unwrap() = Some("120");
        service.then_usage([Ok(in_band)]);
        let home = home(&valid());
        let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
        let web = web(&reader, &home, None);
        assert!(
            matches!(
                web.outcome,
                Outcome::Query(Query::Asked(_, Err(Failure::Refused {
                    seen: TurnedAway::RateLimit,
                    retry_after: Some(wait),
                }))) if wait == Duration::from_secs(120)
            ),
            "{web:?}"
        );
        assert!(web.proof.is_some());
    }

    /// An expired token that the profile proved another account's is not
    /// renewed for this one: renewed, it would still be that account's.
    #[test]
    fn an_expired_token_proven_another_accounts_is_not_renewed() {
        let service = Service::default();
        *service.0.owner.lock().unwrap() = (
            "00000000-0000-4000-8000-00000000c1a1".into(),
            ORGANIZATION.into(),
        );
        let home = home(&credentials(None, 4_000_000_000_000));
        let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
        let proof = web(&reader, &home, None).proof;
        assert!(proof.is_some());
        std::fs::write(
            home.dir.path().join(CREDENTIALS_FILE),
            credentials(None, NOW + 60_000),
        )
        .unwrap();
        let expired = web(&reader, &home, proof);
        assert!(
            matches!(expired.outcome, Outcome::OtherAccount),
            "{expired:?}"
        );
        // Without that proof it is renewed.
        assert!(matches!(
            web(&reader, &home, None).outcome,
            Outcome::Renew(_, _)
        ));
        assert_eq!(service.asked(), ["profile"]);
    }

    /// A credentials file that cannot be opened for the moment is a failed
    /// attempt, retried, and not a home that may not use its sign-in.
    #[test]
    fn a_credentials_file_that_cannot_be_opened_for_now_is_a_failure() {
        let service = Service::default();
        let home = home(&valid());
        let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
        let held = crate::claude_sign_in::tests::hold(&home.dir.path().join(CREDENTIALS_FILE));
        let web = web(&reader, &home, None);
        drop(held);
        assert!(
            matches!(
                web.outcome,
                Outcome::Query(Query::Unreadable(Failure::SignInUnreadable))
            ),
            "{web:?}"
        );
        assert!(service.asked().is_empty());
    }

    /// The sign-in Claude Code answers with is tied to an account by its
    /// credentials, or by a proof of its token; another token, or a proof of
    /// another account, ties nothing.
    #[test]
    fn a_sign_in_is_tied_by_the_ids_it_names_or_a_proof_of_its_token() {
        let service = Service::default();
        let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
        let account = id(ACCOUNT);
        let named = home(&valid());
        assert!(reader.tied(&named.place, account, None, &running()));
        let unnamed = home(&credentials(None, 4_000_000_000_000));
        assert!(!reader.tied(&unnamed.place, account, None, &running()));
        let proof = web(&reader, &unnamed, None).proof.expect("proven");
        assert!(reader.tied(&unnamed.place, account, Some(proof), &running()));
        // Expired, the token is still the one proven.
        std::fs::write(
            unnamed.dir.path().join(CREDENTIALS_FILE),
            credentials(None, NOW - 1),
        )
        .unwrap();
        assert!(reader.tied(&unnamed.place, account, Some(proof), &running()));
        std::fs::write(
            unnamed.dir.path().join(CREDENTIALS_FILE),
            credentials(None, 4_000_000_000_000).replace(TOKEN, "sk-ant-oat01-synthetic-other"),
        )
        .unwrap();
        assert!(!reader.tied(&unnamed.place, account, Some(proof), &running()));
        let other = id("00000000-0000-4000-8000-00000000c1a1");
        assert!(!reader.tied(&named.place, other, None, &running()));
        // A proof of the very token wins over the IDs the credentials name.
        *service.0.owner.lock().unwrap() = (
            "00000000-0000-4000-8000-00000000c1a1".into(),
            ORGANIZATION.into(),
        );
        let elsewhere = web(&reader, &named, None).proof.expect("proven");
        assert!(!reader.tied(&named.place, account, Some(elsewhere), &running()));
    }

    /// A renewal starts only while the sign-in holds the token it is for, of
    /// its account, whatever its expiry; nothing else is a reason to start.
    #[test]
    fn a_renewal_is_due_only_while_the_sign_in_holds_its_token() {
        let reader = ClaudeReader::with_transport(Box::new(Service::default())).on_clock(|| NOW);
        let home = home(&credentials(Some(ACCOUNT), NOW - 1));
        let file = home.dir.path().join(CREDENTIALS_FILE);
        let from = crate::claude_sign_in::fingerprint(TOKEN.as_bytes());
        let account = Account::Named(id(ACCOUNT));
        let holds = || {
            reader
                .holds(&home.place, account, from, &running())
                .is_some()
        };
        assert!(holds());
        // The same token saved again, with a later expiry.
        std::fs::write(&file, valid()).unwrap();
        assert!(holds());
        let other = id("00000000-0000-4000-8000-00000000c1a1");
        assert!(
            reader
                .holds(&home.place, Account::Named(other), from, &running())
                .is_none()
        );
        std::fs::write(
            &file,
            credentials(Some(ACCOUNT), NOW - 1).replace(TOKEN, "sk-ant-oat01-synthetic-other"),
        )
        .unwrap();
        assert!(!holds(), "another token, also an expired one");
        std::fs::write(&file, r#"{"mcpOAuth":{}}"#).unwrap();
        assert!(!holds(), "no sign-in");
        std::fs::write(
            &file,
            credentials(Some("00000000-0000-4000-8000-00000000c1a1"), NOW - 1),
        )
        .unwrap();
        assert!(!holds(), "credentials that contradict the account file");
        std::fs::remove_file(&file).unwrap();
        assert!(!holds(), "no credentials file");
    }

    /// A web reading, its usage and its resets, is dated by the wall clock
    /// when its answer came, not when the attempt began.
    #[test]
    fn a_web_reading_is_dated_when_its_answer_came() {
        static CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(NOW);
        struct Slow(Service);
        impl Transport for Slow {
            fn send(
                &self,
                request: crate::http::Request,
                cancel: Cancel<'_>,
            ) -> Result<crate::http::Response, HttpError> {
                let usage = request.route == USAGE;
                let answer = self.0.send(request, cancel);
                if usage {
                    CLOCK.fetch_add(5_000, std::sync::atomic::Ordering::SeqCst);
                }
                answer
            }
        }
        let home = home(&valid());
        let reader = ClaudeReader::with_transport(Box::new(Slow(Service::default())))
            .on_clock(|| CLOCK.load(std::sync::atomic::Ordering::SeqCst));
        let web = web(&reader, &home, None);
        let halves = asked(&web);
        let arrived = NOW + 5_000;
        assert_eq!(
            halves.usage.as_ref().unwrap().row.observed_at_ms,
            Some(arrived)
        );
        assert!(
            matches!(halves.resets, Ok(Found::Resets(resets)) if resets.observed_at_ms == arrived),
            "{halves:?}"
        );
    }
}
