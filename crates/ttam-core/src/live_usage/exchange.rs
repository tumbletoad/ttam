//! What TTAM and a provider's program say to each other: the only requests it is
//! sent, and how its answer is read.

#[cfg(test)]
use super::attempt::Attempt;
use super::attempt::{Answer, empty};
#[cfg(test)]
use super::program::Executable;
use crate::account_usage::{CodexLimits, Lenient, claude_usage, metadata_label};
use crate::model::{AccountReading, Home, Provider};
use serde::Deserialize;
use std::collections::HashMap;

pub(crate) const CODEX_LIVE_SOURCE: &str = "live Codex app-server account query";
pub(crate) const CLAUDE_LIVE_SOURCE: &str = "live Claude Code usage query";
pub(crate) const CLAUDE_LIVE_NOTE: &str = "Queried now. Claude Code can answer from its own cache: under a minute old, or older when its fetch fails.";

const INITIALIZE: &[u8] = concat!(
    "{\"id\":0,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"ttam\",\"title\":\"TTAM\",\"version\":\"",
    env!("CARGO_PKG_VERSION"),
    "\"}}}\n"
)
.as_bytes();
const INITIALIZED: &[u8] = b"{\"method\":\"initialized\"}\n";
const ACCOUNT: &[u8] =
    b"{\"id\":1,\"method\":\"account/read\",\"params\":{\"refreshToken\":false}}\n";
const LIMITS: &[u8] = b"{\"id\":2,\"method\":\"account/rateLimits/read\"}\n";

// Control requests only. A `"type":"user"` message would start a model turn
// and is never sent. `skip_behaviors` keeps Claude Code from scanning local
// transcripts for its usage insights.
const CLAUDE_INITIALIZE: &[u8] = b"{\"type\":\"control_request\",\"request_id\":\"init\",\"request\":{\"subtype\":\"initialize\"}}\n";
const CLAUDE_USAGE: &[u8] = b"{\"type\":\"control_request\",\"request_id\":\"usage\",\"request\":{\"subtype\":\"get_usage\",\"skip_behaviors\":true}}\n";

const CLAUDE_UNAVAILABLE: &str = "This Claude account does not expose subscription usage limits.";

/// What a provider whose executable writes `lines` answers, read at `at`.
#[cfg(test)]
pub(super) fn scripted(
    child: Executable,
    home: &Home,
    lines: &[String],
    at: fn() -> u64,
) -> Attempt {
    let mut exchange = match child {
        Executable::Codex => Exchange::Codex {
            home,
            expected: 0,
            plan: None,
        },
        Executable::Claude => Exchange::Claude {
            home,
            usage_sent: false,
            plan: None,
        },
    };
    for line in lines {
        match exchange.line(line.as_bytes(), at()) {
            Ok(Step::Done(answer)) => return Attempt::Provider(answer),
            Ok(Step::Skip | Step::Send(_)) => {}
            Err(error) => return Attempt::Failed(error),
        }
    }
    Attempt::Failed("Account server closed before the account query completed.".into())
}

#[derive(Deserialize)]
struct Response {
    id: Option<u64>,
    result: Option<ResponseResult>,
    error: Option<RpcError>,
    // Notification/server-request params, tokens and account email are ignored.
}

#[derive(Deserialize)]
struct RpcError {
    code: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(super) struct ResponseResult {
    /// `Some(None)` for an explicit `null`: a home signed in to no account.
    /// `None` when the field is missing.
    #[serde(default, deserialize_with = "present")]
    account: Option<Option<CodexAccount>>,
    rate_limits: Option<CodexLimits>,
    /// One bucket per metered limit. `codex` is the account's own; the
    /// others are read as scoped windows. A malformed bucket is skipped.
    rate_limits_by_limit_id: Option<HashMap<String, Lenient<CodexLimits>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexAccount {
    #[serde(rename = "type")]
    kind: String,
    plan_type: Option<String>,
}

fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// The reading of Codex's answer to `account/rateLimits/read`: one
/// record of every bucket. `plan` is the one `account/read` named, used
/// where the bucket names none.
pub(super) fn codex_reading(
    home: &Home,
    mut result: ResponseResult,
    plan: Option<String>,
    at_ms: u64,
) -> Result<AccountReading, String> {
    let mut buckets = result.rate_limits_by_limit_id.take().unwrap_or_default();
    let limits = buckets
        .remove("codex")
        .and_then(Lenient::value)
        .or_else(|| {
            result
                .rate_limits
                .filter(|limits| limits.limit_id.as_deref().is_none_or(|id| id == "codex"))
        })
        .ok_or_else(|| "Account server returned no Codex rate-limit bucket.".to_owned())?;
    let mut others: Vec<(String, CodexLimits)> = buckets
        .into_iter()
        .filter_map(|(id, limits)| limits.value().map(|limits| (id, limits)))
        .collect();
    others.sort_by(|a, b| a.0.cmp(&b.0));
    let mut row = empty(Provider::Codex, home);
    row.plan = limits
        .plan_type
        .as_deref()
        .and_then(metadata_label)
        .or(plan);
    row.status.credits = limits.credits();
    row.observed_at_ms = Some(at_ms);
    row.source = CODEX_LIVE_SOURCE.into();
    row.note = None;
    let plan = row.plan.clone();
    let plan = plan.as_deref();
    let mut windows = limits.windows(None, plan, at_ms);
    row.status.limited = crate::model::limit_window(&mut windows, limits.limited());
    for (id, other) in &others {
        if let Some(scope) = other.scope(id) {
            windows.extend(other.windows(Some(scope), plan, at_ms));
        }
    }
    if windows.is_empty() && row.status.credits.is_none() && row.status.limited.is_none() {
        return Err("Account server returned no valid usage windows or credit state.".into());
    }
    let mut reading = AccountReading::new(row);
    reading.observe(at_ms, windows);
    Ok(reading)
}

#[derive(Deserialize)]
struct ClaudeMessage {
    #[serde(rename = "type")]
    kind: Option<String>,
    response: Option<ClaudeReply>,
    // Every other stream message, and the account email, is ignored.
}

#[derive(Deserialize)]
struct ClaudeReply {
    subtype: Option<String>,
    request_id: Option<String>,
    response: Option<ClaudeBody>,
}

#[derive(Deserialize, Default)]
struct ClaudeBody {
    account: Option<ClaudeAccount>,
    rate_limits_available: Option<bool>,
    /// Read by [`claude_usage`], as every Claude usage answer is.
    rate_limits: Option<Box<serde_json::value::RawValue>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeAccount {
    subscription_type: Option<String>,
    api_provider: Option<String>,
}

fn claude_reading(
    home: &Home,
    body: ClaudeBody,
    plan: Option<String>,
    at_ms: u64,
) -> Result<Answer, String> {
    if body.rate_limits_available == Some(false) {
        return Ok(Answer::unavailable(CLAUDE_UNAVAILABLE, plan, at_ms));
    }
    let limits = body
        .rate_limits
        .ok_or("Claude Code returned no usage limits.")?;
    let mut reading = claude_usage(
        limits.get().as_bytes(),
        empty(Provider::Claude, home),
        at_ms,
    )
    .map_err(|_| "Claude Code's usage answer could not be read.")?
    .ok_or("Claude Code returned no valid usage windows.")?;
    let row = &mut reading.row;
    row.plan = plan;
    row.source = CLAUDE_LIVE_SOURCE.into();
    row.note = Some(CLAUDE_LIVE_NOTE.into());
    Ok(Answer::Reading(Box::new(reading)))
}

pub(super) enum Step {
    Skip,
    Send(&'static [&'static [u8]]),
    Done(Answer),
}

/// One provider's request sequence. Only typed replies matching the request
/// that is outstanding are used; startup logging and notifications are
/// tolerated and count against the same byte budget.
pub(super) enum Exchange<'a> {
    Codex {
        home: &'a Home,
        expected: u64,
        plan: Option<String>,
    },
    Claude {
        home: &'a Home,
        usage_sent: bool,
        plan: Option<String>,
    },
}

impl Exchange<'_> {
    pub(super) fn first(&self) -> &'static [u8] {
        match self {
            Self::Codex { .. } => INITIALIZE,
            Self::Claude { .. } => CLAUDE_INITIALIZE,
        }
    }

    /// What the provider's output line `line`, read at `at_ms`, leads to.
    pub(super) fn line(&mut self, line: &[u8], at_ms: u64) -> Result<Step, String> {
        match self {
            Self::Codex {
                home,
                expected,
                plan,
            } => {
                let Ok(response) = serde_json::from_slice::<Response>(line) else {
                    return Ok(Step::Skip);
                };
                if response.id != Some(*expected) {
                    return Ok(Step::Skip);
                }
                if let Some(error) = response.error {
                    return Err(error.code.map_or_else(
                        || "Account server rejected an account query.".into(),
                        |code| format!("Account server rejected an account query (code {code})."),
                    ));
                }
                let result = response
                    .result
                    .ok_or("Account server returned an incomplete response.")?;
                match *expected {
                    0 => {
                        *expected = 1;
                        Ok(Step::Send(&[INITIALIZED, ACCOUNT]))
                    }
                    1 => {
                        let account = result
                            .account
                            .ok_or("Account server returned an incomplete account reply.")?;
                        let Some(account) = account else {
                            let reason = "Codex home has no signed-in account.";
                            return Ok(Step::Done(Answer::signed_out(reason, at_ms)));
                        };
                        if !matches!(account.kind.as_str(), "chatgpt" | "chatgptAuthTokens") {
                            let reason = "This Codex account does not expose ChatGPT plan usage.";
                            return Ok(Step::Done(Answer::unavailable(reason, None, at_ms)));
                        }
                        *plan = account.plan_type.as_deref().and_then(metadata_label);
                        *expected = 2;
                        Ok(Step::Send(&[LIMITS]))
                    }
                    _ => Ok(Step::Done(Answer::Reading(Box::new(codex_reading(
                        home,
                        result,
                        plan.take(),
                        at_ms,
                    )?)))),
                }
            }
            Self::Claude {
                home,
                usage_sent,
                plan,
            } => {
                let Ok(message) = serde_json::from_slice::<ClaudeMessage>(line) else {
                    return Ok(Step::Skip);
                };
                let Some(reply) = message
                    .response
                    .filter(|_| message.kind.as_deref() == Some("control_response"))
                else {
                    return Ok(Step::Skip);
                };
                let expected = if *usage_sent { "usage" } else { "init" };
                if reply.request_id.as_deref() != Some(expected) {
                    return Ok(Step::Skip);
                }
                if reply.subtype.as_deref() != Some("success") {
                    return Err(if *usage_sent {
                        "Claude Code rejected the usage query. It may be signed out or too old to answer usage queries."
                    } else {
                        "Claude Code rejected the private usage session."
                    }
                    .into());
                }
                let body = reply.response.unwrap_or_default();
                if *usage_sent {
                    return claude_reading(home, body, plan.take(), at_ms).map(Step::Done);
                }
                if let Some(account) = body.account {
                    if account
                        .api_provider
                        .as_deref()
                        .is_some_and(|provider| provider != "firstParty")
                    {
                        return Ok(Step::Done(Answer::unavailable(
                            CLAUDE_UNAVAILABLE,
                            None,
                            at_ms,
                        )));
                    }
                    *plan = account
                        .subscription_type
                        .as_deref()
                        .and_then(metadata_label);
                }
                *usage_sent = true;
                Ok(Step::Send(&[CLAUDE_USAGE]))
            }
        }
    }
}
