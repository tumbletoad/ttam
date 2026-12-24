use super::super::DAY;
use super::{
    CLAUDE_ACCOUNT, CLAUDE_FIVE_HOURS, CLAUDE_ORGANIZATION, HOUR, Machine, NOW, iso, write,
};
use crate::http::{Cancel, HttpError, Request, Transport};
use crate::live_usage::LiveUsageService;
use crate::model::*;
use serde_json::json;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const CURSOR_ACCOUNT: &str = "synthetic|cursor-account";

/// Sign the Codex home `home` in to the invented account `account`.
pub(super) fn codex_sign_in(home: &Path, account: &str) {
    let auth = json!({"auth_mode": "chatgpt", "tokens": {"account_id": account}});
    fs::write(home.join("auth.json"), auth.to_string()).unwrap();
}

/// Save an Antigravity sign-in in `home` at `at` that lives an hour, for
/// the invented account when `named`.
pub(super) fn antigravity_sign_in(home: &Path, named: bool, at: u64) {
    let mut saved: serde_json::Value = serde_json::from_str(
        &crate::antigravity_sign_in::tests::saved_json("consumer", &iso(at + HOUR)),
    )
    .unwrap();
    if !named {
        saved.as_object_mut().unwrap().remove("id_token_email");
    }
    let path = home.join(crate::antigravity_sign_in::TOKEN_FILE);
    write(&path, &saved.to_string(), at);
}

/// Sign the user `user` in to the invented Cursor account, as an older CLI
/// saves it on every platform: the tokens in `auth.json`, whose access
/// token lives 60 days.
pub(super) fn cursor_sign_in(user: &Path) {
    let path = crate::cursor_sign_in::tests::auth_file(user);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let token = crate::cursor_sign_in::tests::token_of(CURSOR_ACCOUNT, (NOW + 60 * DAY) / 1_000);
    fs::write(&path, crate::cursor_sign_in::tests::plain(&token)).unwrap();
}

/// When the token the Grok CLI renewed an hour ago expires, and that of
/// the Grok home whose request the service turns away.
pub(super) const GROK_EXPIRES: u64 = NOW + 5 * HOUR;
pub(super) const BUSY_EXPIRES: u64 = NOW + 4 * HOUR;

/// Sign the Grok home `home` in to the invented account, with a token the
/// CLI renewed an hour ago, which expires at `expires`.
pub(super) fn grok_sign_in(home: &Path, expires: u64) {
    use crate::grok_sign_in::tests::{USER, login, saved};
    let at = NOW - HOUR;
    let path = home.join(crate::grok_sign_in::AUTH_FILE);
    let token = grok_token(expires);
    write(&path, &saved(&login(&token, USER, &iso(expires))), at);
}

fn grok_token(expires: u64) -> String {
    crate::grok_sign_in::tests::token_of(crate::grok_sign_in::tests::USER, expires / 1_000)
}

/// What a provider's executable writes to a usage query of `home`: Claude
/// Code's two control responses, or the Codex app server's three replies.
/// The Codex home on the Free plan has a monthly window.
fn provider_lines(provider: Provider, home: &Home) -> Vec<String> {
    let lines = match provider {
        Provider::Claude => vec![
            json!({"type": "control_response", "response": {"subtype": "success",
                "request_id": "init", "response": {"account": {
                    "subscriptionType": "Claude Max", "apiProvider": "firstParty"}}}}),
            json!({"type": "control_response", "response": {"subtype": "success",
                "request_id": "usage", "response": {"rate_limits_available": true,
                    "rate_limits": {
                        "five_hour": {"utilization": 6, "resets_at": iso(CLAUDE_FIVE_HOURS)},
                        "seven_day": null,
                        "model_scoped": [{"display_name": "Synthetic model", "utilization": 40,
                            "resets_at": iso(NOW + 2 * DAY)}]}}}}),
        ],
        Provider::Codex => {
            let (plan, limits) = if home.label == "free" {
                (
                    "free",
                    json!({"codex": {"limitId": "codex", "planType": "free",
                        "primary": {"usedPercent": 12, "windowDurationMins": null}}}),
                )
            } else {
                (
                    "plus",
                    json!({"codex": {"limitId": "codex", "planType": "plus", "primary": null,
                            "secondary": {"usedPercent": 100, "windowDurationMins": 10_080,
                                "resetsAt": (NOW + 3 * DAY) / 1_000},
                            "credits": {"hasCredits": true, "unlimited": false,
                                "balance": "1,200"},
                            "rateLimitReachedType": "weekly"},
                        "codex_synthetic": {"limitId": "codex_synthetic",
                            "limitName": "synthetic-bucket",
                            "primary": {"usedPercent": 100, "windowDurationMins": 300},
                            "rateLimitReachedType": "rate_limit_reached"}}),
                )
            };
            vec![
                json!({"id": 0, "result": {"userAgent": "codex_app_server/0.167.1"}}),
                json!({"id": 1, "result": {"account": {"type": "chatgpt", "planType": plan}}}),
                json!({"id": 2, "result": {"rateLimitsByLimitId": limits}}),
            ]
        }
        Provider::Antigravity | Provider::Cursor | Provider::Grok => {
            unreachable!("{provider:?} is asked through its usage endpoint")
        }
    };
    lines.iter().map(|line| line.to_string()).collect()
}

/// Google's quota summary for the invented Antigravity account, in the
/// shape it gave on 2026-11-22: three model families, each with a
/// five-hour and a weekly bucket. The third family's buckets are untouched,
/// so their resets lie one full window after the request.
struct QuotaSummary {
    requested: fn() -> u64,
}

impl Transport for QuotaSummary {
    fn send(&self, _: Request, _: Cancel<'_>) -> Result<crate::http::Response, HttpError> {
        let requested = (self.requested)();
        let bucket = |id: &str, window: &str, reset: u64, remaining: f64| {
            json!({"bucketId": id, "window": window, "resetTime": iso(reset),
                "remainingFraction": remaining})
        };
        let summary = json!({"groups": [
            {"displayName": "Gemini Models", "buckets": [
                bucket("gemini-5h", "5h", NOW + 3 * HOUR, 0.75),
                bucket("gemini-weekly", "weekly", NOW + 4 * DAY, 0.5)]},
            {"displayName": "Claude and GPT models", "buckets": [
                bucket("3p-5h", "5h", NOW + HOUR, 0.1875),
                bucket("3p-weekly", "weekly", NOW + 5 * DAY, 0.6875)]},
            {"buckets": [
                bucket("gemini-argon-5h", "5h", requested + 5 * HOUR, 1.0),
                bucket("gemini-argon-weekly", "weekly", requested + 7 * DAY, 1.0)]}]});
        Ok(summary.to_string().into_bytes().into())
    }
}

/// Claude's usage service for the invented Claude account: the profile of
/// its token, and its usage with its resets: one grant of two resets that
/// ends in four days, and one of a reset that has none left.
struct ClaudeService;

impl Transport for ClaudeService {
    fn send(&self, request: Request, _: Cancel<'_>) -> Result<crate::http::Response, HttpError> {
        if request.route == crate::claude_usage::PROFILE {
            let profile = json!({"account": {"uuid": CLAUDE_ACCOUNT},
                "organization": {"uuid": CLAUDE_ORGANIZATION}});
            return Ok(profile.to_string().into_bytes().into());
        }
        let grant = |id: &str, left: u64, ends: u64| {
            json!({"id": id, "resets_left": left, "resets_total": 2, "ends_at": iso(ends),
                "paused": false, "usable_now": true, "type": "weekly", "clears": ["seven_day"]})
        };
        let answer = json!({
            "five_hour": {"utilization": 6.0, "resets_at": iso(CLAUDE_FIVE_HOURS)},
            "seven_day": null,
            "limits": [{"kind": "weekly_scoped", "group": "weekly", "percent": 40.0,
                "resets_at": iso(NOW + 2 * DAY),
                "scope": {"model": {"display_name": "Synthetic model"}}}],
            "cedar_ember": {"eligible": true, "next_grant_id": "synthetic-grant-1", "grants": [
                grant("synthetic-grant-1", 2, NOW + 4 * DAY),
                grant("synthetic-grant-0", 0, NOW + DAY)]}});
        Ok(crate::http::Response::with_kept(
            answer.to_string().into_bytes(),
            &[(crate::claude_usage::ORGANIZATION_ID, CLAUDE_ORGANIZATION)],
        ))
    }
}

/// Cursor's usage of the current period for the invented Cursor account, in
/// the shape it gave on 2026-11-22: a billing cycle of 30 days that began
/// ten days ago, with the plan's whole share and its two parts.
struct PeriodUsage;

impl Transport for PeriodUsage {
    fn send(&self, _: Request, _: Cancel<'_>) -> Result<crate::http::Response, HttpError> {
        let usage = json!({
            "billingCycleStart": (NOW - 10 * DAY).to_string(),
            "billingCycleEnd": (NOW + 20 * DAY).to_string(),
            "planUsage": {"totalSpend": 840, "includedSpend": 840, "autoPercentUsed": 31.5,
                "apiPercentUsed": 12, "totalPercentUsed": 21},
            "spendLimitUsage": {"pooledLimit": "0", "limitType": "user"},
            "displayThreshold": 200});
        Ok(usage.to_string().into_bytes().into())
    }
}

/// The billing of the invented Grok account, in the shape a free account's
/// gave on 2026-11-22: one weekly period that began two days ago, with the
/// plan's share and the one product that used it. A request with the token
/// of the home "busy" is turned away for 30 seconds.
struct Billing;

impl Transport for Billing {
    fn send(&self, request: Request, _: Cancel<'_>) -> Result<crate::http::Response, HttpError> {
        if request.bearer.is(&grok_token(BUSY_EXPIRES)) {
            return Err(HttpError::Status {
                status: 429,
                retry_after: Some(Duration::from_secs(30)),
            });
        }
        let (start, end) = (iso(NOW - 2 * DAY), iso(NOW + 5 * DAY));
        let billing = json!({"config": {
            "currentPeriod": {"type": "USAGE_PERIOD_TYPE_WEEKLY", "start": start, "end": end},
            "creditUsagePercent": 22.0,
            "productUsage": [{"product": "GrokBuild", "usagePercent": 22.0}],
            "isUnifiedBillingUser": true,
            "prepaidBalance": {"val": 0},
            "topUpMethod": "TOP_UP_METHOD_SAVED_PAYMENT_METHOD",
            "billingPeriodStart": start,
            "billingPeriodEnd": end}});
        Ok(billing.to_string().into_bytes().into())
    }
}

/// The account query service of a monitor on `machine` with usage queries
/// on, whose providers answer at the time `answered` gives.
pub(super) fn scripted_service(machine: &Machine, answered: fn() -> u64) -> LiveUsageService {
    LiveUsageService::scripted(
        Some(machine.dir.path().into()),
        machine.reader_homes(),
        &PerProvider::default(),
        Arc::new(provider_lines),
        answered,
        |provider| -> Box<dyn Transport> {
            match provider {
                Provider::Antigravity => Box::new(QuotaSummary {
                    requested: answered,
                }),
                Provider::Cursor => Box::new(PeriodUsage),
                Provider::Grok => Box::new(Billing),
                Provider::Claude => Box::new(ClaudeService),
                Provider::Codex => unreachable!("Codex is asked through its executable"),
            }
        },
    )
}
