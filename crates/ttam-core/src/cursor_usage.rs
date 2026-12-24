//! Cursor plan usage, from Cursor's dashboard service asked with the user's
//! own saved Cursor CLI sign-in. The service is not a documented public API:
//! it is what Cursor's own clients ask. The token serves only this request,
//! to a fixed address of Cursor's, and is never refreshed, kept or shown.

use crate::cursor_sign_in::{self as saved, Place, Saved, SignIn};
use crate::http::{Cancel, Method, Origin, Request, Route};
use crate::model::{UsageWindow, WindowKind};
use crate::token_usage::{
    Failure, Object, Reader, Service, USER_AGENT, Words, lenient, object, period,
};
use crate::wire::MAX_SAFE_INTEGER;
use serde::Deserialize;

const API: Origin = Origin::https("api2.cursor.sh");
const ROUTE: Route = Route::new("/aiserver.v1.DashboardService/GetCurrentPeriodUsage");
/// The plan's two parts, `autoPercentUsed` and `apiPercentUsed`, named for
/// what they count, as Cursor's pricing names its pools: Auto with Cursor's
/// own Composer models, and every model picked by name besides.
const AUTO: &str = "Auto and Composer";
const OTHER_MODELS: &str = "Other models";

/// On Linux the CLI uses the keyring only where it has a session bus and a
/// display, which TTAM cannot tell.
#[cfg(any(target_os = "macos", windows))]
macro_rules! keeps {
    () => {
        "keeps"
    };
}
#[cfg(not(any(target_os = "macos", windows)))]
macro_rules! keeps {
    () => {
        "may keep"
    };
}

pub static WORDS: Words = Words {
    expired: "Sign-in expired: start the Cursor CLI. Any Cursor CLI launch renews the saved sign-in.",
    unnamed: "The Cursor CLI sign-in names no account, so whose usage it would read is unknown and nothing is asked.",
    no_sign_in: "No Cursor CLI sign-in is saved for this user.",
    signed_out: "The Cursor CLI was signed out, so no sign-in is saved for this user.",
    without_quota: "This Cursor CLI sign-in holds no access token, for example an API key, so its plan usage is not asked.",
    sign_in_unreadable: "The saved Cursor CLI sign-in could not be read.",
    keyring: concat!(
        "The Cursor CLI ",
        keeps!(),
        " its sign-in in ",
        crate::token_usage::keyring!(),
        crate::token_usage::keyring_unread!()
    ),
    elsewhere: "The Cursor CLI's settings keep its sign-in in memory or where TTAM does not read it.",
    unreachable: "Cursor's usage service could not be reached.",
    rejected: "Cursor's usage service did not accept the saved sign-in.",
    forbidden: "Cursor's usage service refused the request (HTTP 403).",
    rate_limit: "Cursor's usage service turned the request away (a rate limit).",
    service_unavailable: "Cursor's usage service turned the request away (HTTP 503).",
    status: "Cursor's usage service answered with an error.",
    answer: "Cursor's usage service gave an answer that could not be read.",
    no_windows: "Cursor's usage service reported no usable usage.",
    cancelled: "The usage query was stopped.",
    shares: Some(
        "The account line is the share of the whole plan used this billing cycle. Each part under it is a share of its own allowance, so the parts do not add up to it.",
    ),
};

/// Cursor's dashboard service.
pub enum DashboardService {}

pub type UsageReader = Reader<DashboardService>;

impl Service for DashboardService {
    type Place = Place;
    type Kind = ();
    type Store = ();
    const ORIGINS: &'static [Origin] = &[API];

    fn saved(place: &Place, cancel: Cancel<'_>, clock: fn() -> u64) -> (Saved, ()) {
        (saved::read(place, cancel, clock), ())
    }

    /// Asks for the current period's usage. The plan's name has an endpoint
    /// of its own, which is not asked: the token serves one request.
    fn request(sign_in: SignIn) -> Request {
        Request {
            origin: API,
            route: ROUTE,
            user_agent: USER_AGENT,
            // The Connect protocol's marker for a unary JSON call.
            headers: &[("connect-protocol-version", "1")],
            bearer: sign_in.token,
            method: Method::Post(b"{}"),
            keep: &[],
        }
    }

    fn windows(answer: &[u8], _: u64, observed_at_ms: u64) -> Result<Vec<UsageWindow>, Failure> {
        usage(answer, observed_at_ms)
    }
}

/// The windows of a `GetCurrentPeriodUsage` answer: the plan's whole share
/// first, then its two parts. Cursor's percentages count bonus usage, as its
/// dashboard shows them.
fn usage(body: &[u8], observed_at_ms: u64) -> Result<Vec<UsageWindow>, Failure> {
    let answer: Usage = object(body).ok_or(Failure::Answer)?;
    let (minutes, end) = period(
        answer.billing_cycle_start.as_ref().and_then(millis),
        answer.billing_cycle_end.as_ref().and_then(millis),
    );
    let shares = answer.plan_usage.0.unwrap_or_default();
    let windows: Vec<_> = [
        (None, shares.total_percent_used),
        (Some(AUTO), shares.auto_percent_used),
        (Some(OTHER_MODELS), shares.api_percent_used),
    ]
    .into_iter()
    .filter_map(|(scope, percent)| {
        let percent = percent.filter(|percent| (0.0..=100.0).contains(percent))?;
        Some(UsageWindow {
            scope: scope.map(String::from),
            kind: WindowKind::Monthly,
            label: None,
            used_percent: percent,
            window_minutes: minutes,
            resets_at_ms: end,
            limited: None,
            observed_at_ms,
            earlier: None,
        })
    })
    .collect();
    if windows.is_empty() {
        return Err(Failure::NoWindows);
    }
    Ok(windows)
}

/// A time in Unix milliseconds, which Connect sends as a decimal string for
/// an int64 and which may also come as a number. Zero is proto3's absent.
fn millis(value: &serde_json::Value) -> Option<u64> {
    let ms = match value {
        serde_json::Value::String(text) => text.parse::<u64>().ok()?,
        serde_json::Value::Number(number) => number.as_u64().or_else(|| {
            number
                .as_f64()
                .filter(|ms| ms.is_finite() && *ms >= 0.0 && *ms <= MAX_SAFE_INTEGER as f64)
                .map(|ms| ms as u64)
        })?,
        _ => return None,
    };
    (ms > 0 && ms <= MAX_SAFE_INTEGER).then_some(ms)
}

// Every field is read leniently: one of an unexpected type is absent, so a
// change elsewhere in the answer does not hide the shares that still read.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Usage {
    #[serde(default)]
    billing_cycle_start: Option<serde_json::Value>,
    #[serde(default)]
    billing_cycle_end: Option<serde_json::Value>,
    #[serde(default)]
    plan_usage: Object<Shares>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Shares {
    #[serde(default, deserialize_with = "lenient")]
    total_percent_used: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    auto_percent_used: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    api_percent_used: Option<f64>,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cursor_sign_in::tests::{SUBJECT, plain, saved_plain, token};
    use crate::sign_in::Account;
    use crate::token_usage::Query;
    use crate::token_usage::tests::{running, scripted, shown};

    const START: u64 = 1_790_000_000_000;
    /// A 31-day cycle.
    const END: u64 = START + 31 * 24 * 60 * 60_000;
    const OBSERVED: u64 = START + 1_000;

    /// An invented answer in the shape Cursor gave on 2026-11-22.
    pub(crate) fn answer(start: &str, end: &str) -> String {
        format!(
            r#"{{
  "billingCycleStart": {start},
  "billingCycleEnd": {end},
  "planUsage": {{"totalSpend": 8, "bonusSpend": 8, "remainingBonus": false,
    "bonusTooltip": "Synthetic tooltip", "autoPercentUsed": 12.5,
    "apiPercentUsed": 0.25, "totalPercentUsed": 6}},
  "spendLimitUsage": {{"pooledLimit": "0", "limitType": "user", "overallLimit": 0}},
  "displayThreshold": 200,
  "displayMessage": "Synthetic message",
  "autoBucketModels": ["synthetic-model-a", "synthetic-model-b"],
  "unknownTopLevel": {{"nested": [1, 2]}}
}}"#
        )
    }

    #[test]
    fn all_three_shares_map_to_monthly_windows_of_the_cycle() {
        let cycle = Some(31 * 24 * 60);
        let expected = vec![
            (None, WindowKind::Monthly, 6.0, cycle, Some(END)),
            (
                Some(AUTO.into()),
                WindowKind::Monthly,
                12.5,
                cycle,
                Some(END),
            ),
            (
                Some(OTHER_MODELS.into()),
                WindowKind::Monthly,
                0.25,
                cycle,
                Some(END),
            ),
        ];
        for (start, end) in [
            (format!(r#""{START}""#), format!(r#""{END}""#)),
            (START.to_string(), END.to_string()),
            (format!(r#""{START}""#), format!("{END}.0")),
        ] {
            let windows = usage(answer(&start, &end).as_bytes(), OBSERVED).unwrap();
            assert_eq!(shown(&windows), expected, "{start} {end}");
            assert!(windows.iter().all(|w| w.observed_at_ms == OBSERVED));
            assert!(
                windows
                    .iter()
                    .all(|w| w.label.is_none() && w.limited.is_none())
            );
        }
    }

    #[test]
    fn a_malformed_share_leaves_the_valid_ones() {
        let answer = format!(
            r#"{{"billingCycleStart":"{START}","billingCycleEnd":"{END}",
                "planUsage":{{"autoPercentUsed":40,"apiPercentUsed":"7","totalPercentUsed":null}}}}"#
        );
        let windows = usage(answer.as_bytes(), OBSERVED).unwrap();
        let scopes: Vec<_> = windows.iter().map(|w| w.scope.as_deref()).collect();
        assert_eq!(scopes, [Some(AUTO)]);
        assert_eq!(windows[0].used_percent, 40.0);
    }

    #[test]
    fn a_share_without_cycle_boundaries_has_no_length_and_no_reset() {
        for (start, end) in [
            (None, None),
            (Some(format!(r#""{START}""#)), None),
            (None, Some(format!(r#""{END}""#))),
            (Some(r#""0""#.into()), Some(r#""0""#.into())),
            (Some("true".into()), Some(r#"{"ms":1}"#.into())),
        ] {
            let mut fields = Vec::new();
            if let Some(start) = &start {
                fields.push(format!(r#""billingCycleStart":{start}"#));
            }
            if let Some(end) = &end {
                fields.push(format!(r#""billingCycleEnd":{end}"#));
            }
            fields.push(r#""planUsage":{"totalPercentUsed":3}"#.into());
            let answer = format!("{{{}}}", fields.join(","));
            let windows = usage(answer.as_bytes(), OBSERVED).unwrap();
            assert_eq!(windows.len(), 1, "{answer}");
            assert_eq!(windows[0].window_minutes, None, "{answer}");
            let reset = end.as_deref().filter(|end| end.contains(&END.to_string()));
            assert_eq!(windows[0].resets_at_ms, reset.map(|_| END), "{answer}");
        }
    }

    /// A share outside its range is no share, and a cycle that ends before
    /// it starts has no reset.
    #[test]
    fn values_out_of_range_are_absent() {
        let answer = format!(
            r#"{{"billingCycleStart":"{END}","billingCycleEnd":"{START}",
                "planUsage":{{"totalPercentUsed":250,"autoPercentUsed":-4,"apiPercentUsed":100}}}}"#
        );
        let windows = usage(answer.as_bytes(), OBSERVED).unwrap();
        assert_eq!(
            shown(&windows),
            [(
                Some(OTHER_MODELS.into()),
                WindowKind::Monthly,
                100.0,
                None,
                None
            )]
        );
        let answer = r#"{"planUsage":{"totalPercentUsed":100.5,"autoPercentUsed":-0.5}}"#;
        assert_eq!(
            usage(answer.as_bytes(), OBSERVED).unwrap_err(),
            Failure::NoWindows
        );
        for end in [
            r#""-1""#.to_string(),
            "-1".into(),
            format!(r#""{}""#, MAX_SAFE_INTEGER + 1),
            (MAX_SAFE_INTEGER + 1).to_string(),
            r#""soon""#.into(),
            "1e300".into(),
        ] {
            let answer = format!(
                r#"{{"billingCycleStart":"{START}","billingCycleEnd":{end},"planUsage":{{"totalPercentUsed":1}}}}"#
            );
            let windows = usage(answer.as_bytes(), OBSERVED).unwrap();
            assert_eq!(
                (windows[0].resets_at_ms, windows[0].window_minutes),
                (None, None),
                "{end}"
            );
        }
    }

    #[test]
    fn an_answer_without_a_usable_share_is_a_failure() {
        for answer in [
            "{}",
            r#"{"planUsage":{}}"#,
            r#"{"planUsage":"none"}"#,
            r#"{"planUsage":{"totalPercentUsed":"5","totalSpend":8}}"#,
            // A list where an object is meant: not read by position.
            r#"{"planUsage":[6,12.5,0.25]}"#,
        ] {
            assert_eq!(
                usage(answer.as_bytes(), OBSERVED).unwrap_err(),
                Failure::NoWindows,
                "{answer}"
            );
        }
        for answer in ["<html>", "[]", r#"[{"totalPercentUsed":5}]"#, "null"] {
            assert_eq!(
                usage(answer.as_bytes(), OBSERVED).unwrap_err(),
                Failure::Answer,
                "{answer}"
            );
        }
    }

    #[test]
    fn the_dashboard_service_is_asked_with_the_users_saved_sign_in() {
        let (_home, place) = saved_plain(&plain(&token()));
        let (reader, asked) = scripted::<DashboardService>(Ok(answer("null", "null").into_bytes()));
        let query = reader.read(&place, Account::of(Some(SUBJECT)), &running());
        let Query::Asked(_, Ok(reading)) = query else {
            panic!("{query:?}");
        };
        assert_eq!(reading.windows.len(), 3);
        let asked = asked.lock().unwrap();
        assert_eq!(asked[0].method, Method::Post(b"{}"));
        assert_eq!(asked[0].origin, Origin::https("api2.cursor.sh"));
        assert_eq!(
            asked[0].route,
            Route::new("/aiserver.v1.DashboardService/GetCurrentPeriodUsage")
        );
        assert_eq!(
            asked[0].user_agent,
            concat!("ttam/", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(asked[0].headers, [("connect-protocol-version", "1")]);
        assert!(asked[0].bearer.is(&token()));
    }
}
