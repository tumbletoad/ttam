//! Grok plan usage, from xAI's billing service asked with the home's own
//! saved Grok CLI sign-in. The service is not a documented public API: it is
//! what the CLI itself asks. The token serves only this request, to a fixed
//! address of xAI's, and is never refreshed, kept or shown.

use crate::grok_sign_in::{self as saved, Place, Saved, SignIn};
use crate::http::{Cancel, Method, Origin, Request, Route};
use crate::model::{UsageWindow, WindowKind, clean_text, unix_ms};
use crate::token_usage::{
    Failure, Object, Reader, Service, USER_AGENT, Words, lenient, object, period,
};
use serde::Deserialize;

const PROXY: Origin = Origin::https("cli-chat-proxy.grok.com");
const ROUTE: Route = Route::new("/v1/billing?format=credits");
/// The prefix of a period's type.
const PERIOD_TYPE: &str = "USAGE_PERIOD_TYPE_";
/// A longer name of a period names none: each product's window has a copy.
const PERIOD_NAME_MAX: usize = 32;

pub static WORDS: Words = Words {
    // Its documentation says a renewal that fails asks to sign in again.
    expired: "Sign-in expired: start the Grok CLI. The Grok CLI renews the saved sign-in when it runs, or asks to sign in again when it cannot.",
    unnamed: "The Grok CLI sign-in names no account, so whose usage it would read is unknown and nothing is asked.",
    no_sign_in: "No Grok CLI sign-in is saved in this home.",
    signed_out: "The Grok CLI was signed out, so no sign-in is saved in this home.",
    without_quota: "This Grok CLI sign-in is an API key, so its plan usage is not asked.",
    sign_in_unreadable: "The saved Grok CLI sign-in or its configuration could not be read.",
    keyring: concat!(
        "The Grok CLI keeps its sign-in in ",
        crate::token_usage::keyring!(),
        ", which TTAM does not read."
    ),
    elsewhere: "A Grok setting or a second login picks the sign-in, which TTAM does not read.",
    unreachable: "Grok's billing service could not be reached.",
    rejected: "Grok's billing service did not accept the saved sign-in.",
    forbidden: "Grok's billing service refused the request (HTTP 403).",
    rate_limit: "Grok's billing service turned the request away (a rate limit).",
    service_unavailable: "Grok's billing service turned the request away (HTTP 503).",
    status: "Grok's billing service answered with an error.",
    answer: "Grok's billing service gave an answer that could not be read.",
    no_windows: "Grok's billing service reported no usable usage.",
    cancelled: "The usage query was stopped.",
    shares: None,
};

/// xAI's billing service.
pub enum BillingService {}

pub type BillingReader = Reader<BillingService>;

impl Service for BillingService {
    type Place = Place;
    type Kind = ();
    type Store = ();
    const ORIGINS: &'static [Origin] = &[PROXY];

    fn saved(place: &Place, _: Cancel<'_>, clock: fn() -> u64) -> (Saved, ()) {
        (saved::read(place, clock), ())
    }

    fn request(sign_in: SignIn) -> Request {
        Request {
            origin: PROXY,
            route: ROUTE,
            user_agent: USER_AGENT,
            headers: &[("accept", "application/json")],
            bearer: sign_in.token,
            method: Method::Get,
            keep: &[],
        }
    }

    fn windows(answer: &[u8], _: u64, observed_at_ms: u64) -> Result<Vec<UsageWindow>, Failure> {
        billing(answer, observed_at_ms)
    }
}

/// The windows of a billing answer: the plan's share used in its current
/// period, then the share of each product, when they say more than that.
/// The answer names no plan.
fn billing(body: &[u8], observed_at_ms: u64) -> Result<Vec<UsageWindow>, Failure> {
    let answer: Billing = object(body).ok_or(Failure::Answer)?;
    let config = answer.config.0.unwrap_or_default();
    let current = config.current_period.0.unwrap_or_default();
    let (minutes, end) = period(
        current.start.as_deref().and_then(unix_ms),
        current.end.as_deref().and_then(unix_ms),
    );
    let name = current
        .kind
        .as_deref()
        .and_then(|kind| kind.strip_prefix(PERIOD_TYPE))
        .filter(|name| (1..=PERIOD_NAME_MAX).contains(&name.len()) && *name != "UNSPECIFIED");
    let kind = match (minutes, name) {
        (Some(minutes), _) => WindowKind::of_minutes(minutes),
        (None, Some("WEEKLY")) => WindowKind::Weekly,
        (None, Some("MONTHLY")) => WindowKind::Monthly,
        (None, _) => WindowKind::Other,
    };
    let label = (kind == WindowKind::Other)
        .then(|| name.map(|name| clean_text(&name.to_lowercase())))
        .flatten();
    // A share of zero is left out of the answer, as protobuf's JSON leaves
    // out every zero. That is told only from a whole period.
    let share = |percent: Share| match percent {
        Share::Absent if minutes.is_some() => Some(0.0),
        Share::Absent | Share::Malformed => None,
        Share::Percent(percent) => (0.0..=100.0).contains(&percent).then_some(percent),
    };
    let window = |scope: Option<String>, used_percent: f64| UsageWindow {
        scope,
        kind,
        label: label.clone(),
        used_percent,
        window_minutes: minutes,
        resets_at_ms: end,
        limited: None,
        observed_at_ms,
        earlier: None,
    };
    let account = share(config.credit_usage_percent);
    let products: Vec<(String, f64)> = config
        .product_usage
        .into_iter()
        .filter_map(|product| {
            let name = product
                .product
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())?;
            Some((clean_text(name), share(product.usage_percent)?))
        })
        .collect();
    // One product that used what the whole plan did is the plan again.
    let same = matches!(&products[..], [(_, used)] if Some(*used) == account);
    let windows: Vec<UsageWindow> = account
        .map(|used| window(None, used))
        .into_iter()
        .chain(
            products
                .into_iter()
                .filter(|_| !same)
                .map(|(name, used)| window(Some(name), used)),
        )
        .collect();
    if windows.is_empty() {
        return Err(Failure::NoWindows);
    }
    Ok(windows)
}

/// A share as the answer gives it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Share {
    /// Left out, or `null`, which protobuf's JSON reads as zero.
    #[default]
    Absent,
    Percent(f64),
    /// Anything else, which says nothing.
    Malformed,
}

impl<'de> Deserialize<'de> for Share {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Null => Self::Absent,
            serde_json::Value::Number(number) => number
                .as_f64()
                .filter(|percent| percent.is_finite())
                .map_or(Self::Malformed, Self::Percent),
            _ => Self::Malformed,
        })
    }
}

// Every field is read leniently: one of an unexpected type is absent, so a
// change elsewhere in the answer does not hide the parts that still read.
#[derive(Deserialize)]
struct Billing {
    #[serde(default)]
    config: Object<Config>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    #[serde(default)]
    current_period: Object<Period>,
    #[serde(default)]
    credit_usage_percent: Share,
    #[serde(default, deserialize_with = "crate::account_usage::lenient_list")]
    product_usage: Vec<Product>,
}

#[derive(Default, Deserialize)]
struct Period {
    #[serde(default, rename = "type", deserialize_with = "lenient")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    start: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    end: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Product {
    #[serde(default, deserialize_with = "lenient")]
    product: Option<String>,
    #[serde(default)]
    usage_percent: Share,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::grok_sign_in::tests::{BEFORE, USER, account, token, valid};
    use crate::token_usage::Query;
    use crate::token_usage::tests::{Shown, running, scripted, shown};

    const START: &str = "2026-01-05T10:00:00.000+00:00";
    const END: &str = "2026-01-12T10:00:00.000+00:00";
    const END_MS: u64 = 1_768_212_000_000;
    const WEEK: u64 = 7 * 24 * 60;
    const OBSERVED: u64 = END_MS - 1_000;

    /// An invented answer in the shape the service gave on 2026-11-22, with
    /// the share `used` written as given.
    pub(crate) fn answer(used: Option<&str>, products: &str) -> String {
        let used = used.map_or(String::new(), |used| {
            format!(r#""creditUsagePercent": {used},"#)
        });
        format!(
            r#"{{"config": {{
  "currentPeriod": {{"type": "USAGE_PERIOD_TYPE_WEEKLY", "start": "{START}", "end": "{END}"}},
  {used}
  {products}
  "isUnifiedBillingUser": true,
  "prepaidBalance": {{"val": 0}},
  "topUpMethod": "TOP_UP_METHOD_SAVED_PAYMENT_METHOD",
  "billingPeriodStart": "{START}",
  "billingPeriodEnd": "{END}"}}}}"#
        )
    }

    fn weekly(scope: Option<&str>, used: f64) -> Shown {
        (
            scope.map(Into::into),
            WindowKind::Weekly,
            used,
            Some(WEEK),
            Some(END_MS),
        )
    }

    #[test]
    fn the_share_of_the_period_is_one_weekly_window() {
        let one = r#""productUsage": [{"product": "GrokBuild", "usagePercent": 25.0}],"#;
        let windows = billing(answer(Some("25.0"), one).as_bytes(), OBSERVED).unwrap();
        assert_eq!(shown(&windows), [weekly(None, 25.0)]);
        assert!(windows.iter().all(|w| w.observed_at_ms == OBSERVED));
        assert!(
            windows
                .iter()
                .all(|w| w.label.is_none() && w.limited.is_none())
        );
    }

    /// A free account before its first turn: the share is left out.
    #[test]
    fn a_share_left_out_of_a_whole_period_is_zero() {
        for used in [None, Some("null")] {
            let windows = billing(answer(used, "").as_bytes(), OBSERVED).unwrap();
            assert_eq!(shown(&windows), [weekly(None, 0.0)], "{used:?}");
        }
        // Without a whole period a share left out says nothing.
        let without = r#"{"config": {"currentPeriod": {"type": "USAGE_PERIOD_TYPE_WEEKLY", "end": "2026-01-12T10:00:00Z"}}}"#;
        assert_eq!(
            billing(without.as_bytes(), OBSERVED).unwrap_err(),
            Failure::NoWindows
        );
    }

    #[test]
    fn products_that_say_more_than_the_plan_have_a_window_each() {
        let two = r#""productUsage": [{"product": "GrokBuild", "usagePercent": 30},
            {"product": "Grok Imagine"}, {"usagePercent": 9}, {"product": "Broken", "usagePercent": "9"}],"#;
        let windows = billing(answer(Some("30"), two).as_bytes(), OBSERVED).unwrap();
        assert_eq!(
            shown(&windows),
            [
                weekly(None, 30.0),
                weekly(Some("GrokBuild"), 30.0),
                weekly(Some("Grok Imagine"), 0.0)
            ]
        );
        let other = r#""productUsage": [{"product": "GrokBuild", "usagePercent": 12}],"#;
        let windows = billing(answer(Some("30"), other).as_bytes(), OBSERVED).unwrap();
        assert_eq!(
            shown(&windows),
            [weekly(None, 30.0), weekly(Some("GrokBuild"), 12.0)]
        );
    }

    #[test]
    fn a_malformed_part_leaves_the_valid_ones() {
        let products = r#""productUsage": [{"product": "GrokBuild", "usagePercent": 40}],"#;
        for used in [r#""40""#, "true", "[40]"] {
            let windows = billing(answer(Some(used), products).as_bytes(), OBSERVED).unwrap();
            assert_eq!(shown(&windows), [weekly(Some("GrokBuild"), 40.0)], "{used}");
        }
        // A period or a product list of the wrong type leaves a share
        // without length or reset. A list where an object is meant is the
        // wrong type: its values are not read by their position.
        for answer in [
            r#"{"config": {"currentPeriod": "weekly", "creditUsagePercent": 5,
                "productUsage": "GrokBuild"}}"#
                .to_string(),
            format!(
                r#"{{"config": {{"currentPeriod": ["USAGE_PERIOD_TYPE_WEEKLY", "{START}", "{END}"],
                "creditUsagePercent": 5, "productUsage": [["GrokBuild", 70]]}}}}"#
            ),
        ] {
            let windows = billing(answer.as_bytes(), OBSERVED).unwrap();
            assert_eq!(
                shown(&windows),
                [(None, WindowKind::Other, 5.0, None, None)],
                "{answer}"
            );
        }
    }

    #[test]
    fn the_period_follows_its_length_and_otherwise_its_type() {
        let period = |kind: &str, start: &str, end: &str| {
            format!(
                r#"{{"config": {{"currentPeriod": {{"type": "{kind}", "start": "{start}", "end": "{end}"}}, "creditUsagePercent": 1}}}}"#
            )
        };
        let month_end = "2026-02-05T10:00:00Z";
        let long = PERIOD_TYPE.to_owned() + &"X".repeat(PERIOD_NAME_MAX + 1);
        let cases = [
            (
                period("USAGE_PERIOD_TYPE_MONTHLY", START, month_end),
                WindowKind::Monthly,
                None,
            ),
            (
                period("USAGE_PERIOD_TYPE_WEEKLY", START, month_end),
                WindowKind::Monthly,
                None,
            ),
            (
                period("USAGE_PERIOD_TYPE_MONTHLY", "", month_end),
                WindowKind::Monthly,
                None,
            ),
            (
                period("USAGE_PERIOD_TYPE_WEEKLY", "", ""),
                WindowKind::Weekly,
                None,
            ),
            (
                period("USAGE_PERIOD_TYPE_DAILY", START, "2026-01-06T10:00:00Z"),
                WindowKind::Other,
                Some("daily"),
            ),
            (
                period("USAGE_PERIOD_TYPE_UNSPECIFIED", "", ""),
                WindowKind::Other,
                None,
            ),
            (period("SOMETHING_ELSE", "", ""), WindowKind::Other, None),
            (period(&long, "", ""), WindowKind::Other, None),
        ];
        for (answer, kind, label) in cases {
            let windows = billing(answer.as_bytes(), OBSERVED).unwrap();
            assert_eq!(windows[0].kind, kind, "{answer}");
            assert_eq!(windows[0].label.as_deref(), label, "{answer}");
        }
    }

    /// A share outside 0 to 100 is no share, and a period that ends before
    /// it starts gives no length and no reset. The valid parts beside them
    /// still read.
    #[test]
    fn values_out_of_range_are_no_values() {
        let products = r#""productUsage": [{"product": "GrokBuild", "usagePercent": 40},
            {"product": "Grok Imagine", "usagePercent": 100.5}],"#;
        for used in ["250", "-4", "-0.01", "100.01"] {
            let windows = billing(answer(Some(used), products).as_bytes(), OBSERVED).unwrap();
            assert_eq!(shown(&windows), [weekly(Some("GrokBuild"), 40.0)], "{used}");
            assert_eq!(
                billing(answer(Some(used), "").as_bytes(), OBSERVED).unwrap_err(),
                Failure::NoWindows,
                "{used}"
            );
        }
        for (used, expected) in [("0", 0.0), ("100", 100.0), ("16.0", 16.0)] {
            let windows = billing(answer(Some(used), "").as_bytes(), OBSERVED).unwrap();
            assert_eq!(windows[0].used_percent, expected, "{used}");
        }
        let reversed = format!(
            r#"{{"config": {{"currentPeriod": {{"type": "USAGE_PERIOD_TYPE_WEEKLY", "start": "{END}", "end": "{START}"}}, "creditUsagePercent": 3}}}}"#
        );
        let windows = billing(reversed.as_bytes(), OBSERVED).unwrap();
        assert_eq!(
            shown(&windows),
            [(None, WindowKind::Weekly, 3.0, None, None)]
        );
    }

    #[test]
    fn an_answer_without_a_usable_share_is_a_failure() {
        for answer in [
            "{}",
            r#"{"config": {}}"#,
            r#"{"config": "none"}"#,
            r#"{"config": {"creditUsagePercent": "5"}}"#,
            // A list where an object is meant: not read by position.
            r#"{"config": [null, 47, []]}"#,
            r#"{"config": [{"type": "USAGE_PERIOD_TYPE_WEEKLY"}, 47]}"#,
        ] {
            assert_eq!(
                billing(answer.as_bytes(), OBSERVED).unwrap_err(),
                Failure::NoWindows,
                "{answer}"
            );
        }
        for answer in ["<html>", "[]", "null", r#"{"code":"x","error":"y""#] {
            assert_eq!(
                billing(answer.as_bytes(), OBSERVED).unwrap_err(),
                Failure::Answer,
                "{answer}"
            );
        }
    }

    #[test]
    fn the_billing_service_is_asked_with_the_homes_saved_sign_in() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(saved::AUTH_FILE), valid()).unwrap();
        let place = Place::of(home.path(), &Default::default()).unwrap();
        let (reader, asked) = scripted::<BillingService>(Ok(answer(Some("16.0"), "").into_bytes()));
        let query = reader
            .on_clock(|| BEFORE)
            .read(&place, account(USER), &running());
        let Query::Asked(_, Ok(reading)) = query else {
            panic!("{query:?}");
        };
        assert_eq!(shown(&reading.windows), [weekly(None, 16.0)]);
        let asked = asked.lock().unwrap();
        assert_eq!(asked[0].method, Method::Get);
        assert_eq!(asked[0].origin, Origin::https("cli-chat-proxy.grok.com"));
        assert_eq!(asked[0].route, Route::new("/v1/billing?format=credits"));
        assert_eq!(
            asked[0].user_agent,
            concat!("ttam/", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(asked[0].headers, [("accept", "application/json")]);
        assert!(asked[0].bearer.is(&token()));
    }
}
