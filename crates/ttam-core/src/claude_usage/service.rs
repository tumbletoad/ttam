//! Requests to Claude's profile and usage endpoints. Web mode requires a
//! profile proof. For resets alone the saved sign-in must name the account.

use super::grants::resets;
use super::{
    API, ClaudeReader, Found, Halves, ORGANIZATION_ID, Outcome, PROFILE, PROFILE_HEADERS, Proof,
    Reached, SOURCE, USAGE, USAGE_HEADERS, USER_AGENT, Web,
};
use crate::account_usage::claude_usage;
use crate::claude_sign_in::{self as saved, Fingerprint, Place, Rule, SignIn, Stamps, fingerprint};
use crate::http::{Bearer, Cancel, HttpError, Method, RETRY_AFTER, Request, Response};
use crate::model::AccountUsage;
use crate::sign_in::{Account, AccountId};
use crate::token_usage::{Failure, Object, Query, TurnedAway, lenient, not_asked, object};
use serde::Deserialize;
use zeroize::Zeroize;

impl ClaudeReader {
    /// Asks the usage with `sign_in`, of the account the check saw, once a
    /// proof holds for its token.
    pub(super) fn ask(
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

    pub(super) fn resets_of(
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

#[derive(Deserialize)]
struct InBand {
    #[serde(default, rename = "type", deserialize_with = "lenient")]
    kind: Option<String>,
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
