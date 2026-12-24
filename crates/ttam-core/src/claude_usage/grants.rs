//! Count the resets available now and find the next expiry among them.
//! An incomplete grant can make the whole count unknown.

use super::Found;
use crate::model::{Resets, unix_ms};
use crate::token_usage::{Failure, Object, lenient, object};
use serde::Deserialize;

/// The resets that `bytes`, a usage answer that is no refusal, reports at
/// `observed_at_ms`: those of every grant that is not paused, can be used
/// now and has not ended. An answer that does not state its eligibility and
/// its grants, or holds a grant without every field that decides whether it
/// counts, gives no count: one left out could make a number that is not the
/// account's.
pub(super) fn resets(bytes: &[u8], observed_at_ms: u64) -> Result<Found, Failure> {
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
