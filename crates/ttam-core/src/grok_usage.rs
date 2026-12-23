//! Grok plan usage, from xAI's billing service asked with the home's own
//! saved Grok CLI sign-in. The service is not a documented public API: it is
//! what the CLI itself asks. The token serves only this request, to a fixed
//! address of xAI's, and is never refreshed, kept or shown.

use crate::grok_sign_in::{self as saved, Place, SignIn};
use crate::http::{Cancel, Client, Limits, Method, Origin, Request, Route};
use crate::model::{UsageWindow, WindowKind, clean_text, now_ms};
use crate::sign_in::Account;
use crate::token_usage::{Failure, Object, Query, Reading, Words, lenient, object, unix_ms};
use serde::Deserialize;

const PROXY: Origin = Origin::https("cli-chat-proxy.grok.com");
static ORIGINS: [Origin; 1] = [PROXY];
const ROUTE: Route = Route::new("/v1/billing?format=credits");
const USER_AGENT: &str = concat!("ttam/", env!("CARGO_PKG_VERSION"));
const HEADERS: &[(&str, &str)] = &[("accept", "application/json")];
const ANSWER_MAX: usize = 64 * 1024;
const MINUTE_MS: u64 = 60_000;
/// The prefix of a period's type.
const PERIOD_TYPE: &str = "USAGE_PERIOD_TYPE_";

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

/// Asks xAI's billing service. It keeps no state between queries.
pub struct BillingReader {
    client: Client,
    /// The wall clock: an expiry and a reading are dated by it.
    clock: fn() -> u64,
    /// Runs before each read of the sign-in, so that a test can change it
    /// then.
    #[cfg(test)]
    before_read: Option<Box<crate::token_usage::tests::Hook>>,
}

impl Default for BillingReader {
    fn default() -> Self {
        Self::new()
    }
}

impl BillingReader {
    pub fn new() -> Self {
        // No test reaches xAI: the real reader gets a transport that refuses
        // each request and counts it.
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
            clock: now_ms,
            before_read: None,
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

    /// This reader on the wall clock `clock`.
    #[cfg(test)]
    pub(crate) fn on_clock(self, clock: fn() -> u64) -> Self {
        Self { clock, ..self }
    }

    /// Reads the sign-in saved in `place` and asks with it, when it names
    /// `expected`, the account the caller saw signed in, and has not
    /// expired. The token is dropped, and zeroed, before this returns.
    pub fn read(&self, place: &Place, expected: Account, cancel: Cancel<'_>) -> Query {
        crate::token_usage::query(
            self.saved(place, cancel),
            expected,
            cancel,
            |sign_in| self.query(sign_in, cancel),
            || self.saved(place, cancel),
        )
    }

    #[cfg_attr(not(test), allow(unused_variables))]
    fn saved(&self, place: &Place, cancel: Cancel<'_>) -> saved::Saved {
        #[cfg(test)]
        if let Some(hook) = &self.before_read {
            hook(cancel);
        }
        saved::read(place, self.clock)
    }

    fn query(&self, sign_in: SignIn, cancel: Cancel<'_>) -> Result<Reading, Failure> {
        let request = Request {
            origin: PROXY,
            route: ROUTE,
            user_agent: USER_AGENT,
            headers: HEADERS,
            bearer: sign_in.token,
            method: Method::Get,
            keep: &[],
        };
        let body = self.client.send(request, cancel).map_err(Failure::of)?.body;
        let observed_at_ms = (self.clock)();
        Ok(Reading {
            windows: billing(body.bytes(), observed_at_ms)?,
            observed_at_ms,
        })
    }
}

/// The default bounds allow for the slow answers the service gives at times:
/// one took over five seconds (2026-11-22).
fn limits() -> Limits {
    Limits {
        body_max: ANSWER_MAX,
        ..Limits::default()
    }
}

/// The windows of a billing answer: the plan's share used in its current
/// period, then the share of each product, when they say more than that.
/// The answer names no plan.
fn billing(body: &[u8], observed_at_ms: u64) -> Result<Vec<UsageWindow>, Failure> {
    let answer: Billing = object(body).ok_or(Failure::Answer)?;
    let config = answer.config.0.unwrap_or_default();
    let period = config.current_period.0.unwrap_or_default();
    let start = period.start.as_deref().and_then(unix_ms);
    // A period that ends before it starts says nothing of when it ends.
    let end = period
        .end
        .as_deref()
        .and_then(unix_ms)
        .filter(|end| start.is_none_or(|start| *end > start));
    let minutes = start
        .zip(end)
        .map(|(start, end)| (end - start + MINUTE_MS / 2) / MINUTE_MS);
    let name = period
        .kind
        .as_deref()
        .and_then(|kind| kind.strip_prefix(PERIOD_TYPE))
        .filter(|name| !name.is_empty() && *name != "UNSPECIFIED");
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
    use crate::grok_sign_in::tests::{BEFORE, HIDDEN, USER, token, valid};
    use crate::http::{Bearer, HttpError, Transport};
    use crate::token_usage::{NotAsked, TurnedAway, Unavailable};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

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

    type Shown = (Option<String>, WindowKind, f64, Option<u64>, Option<u64>);

    fn shown(windows: &[UsageWindow]) -> Vec<Shown> {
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

    type Answer = Result<Vec<u8>, HttpError>;

    /// Answers from a script and counts the requests.
    struct Script {
        answer: Answer,
        asked: Arc<Mutex<usize>>,
    }

    impl Transport for Script {
        fn send(
            &self,
            request: Request,
            _: Cancel<'_>,
        ) -> Result<crate::http::Response, HttpError> {
            assert_eq!(request.method, Method::Get);
            assert_eq!(request.origin, Origin::https("cli-chat-proxy.grok.com"));
            assert_eq!(request.route, Route::new("/v1/billing?format=credits"));
            assert_eq!(
                request.user_agent,
                concat!("ttam/", env!("CARGO_PKG_VERSION"))
            );
            assert_eq!(request.headers, [("accept", "application/json")]);
            assert!(request.bearer.is(&token()));
            *self.asked.lock().unwrap() += 1;
            self.answer.clone().map(Into::into)
        }
    }

    fn scripted(answer: Answer) -> (BillingReader, Arc<Mutex<usize>>) {
        let asked = Arc::new(Mutex::new(0));
        let script = Script {
            answer,
            asked: asked.clone(),
        };
        let reader = BillingReader::with_transport(Box::new(script)).on_clock(|| BEFORE);
        (reader, asked)
    }

    fn running() -> [Arc<AtomicBool>; 1] {
        [Arc::new(AtomicBool::new(false))]
    }

    fn named() -> Account {
        crate::grok_sign_in::tests::account(USER)
    }

    fn sign_in() -> SignIn {
        let Account::Named(account) = named() else {
            unreachable!("a user ID names its account");
        };
        SignIn {
            token: Bearer::copy_from(&token()).unwrap(),
            expires_at_ms: u64::MAX,
            kind: (),
            account,
        }
    }

    fn billing_ok() -> Answer {
        Ok(answer(Some("16.0"), "").into_bytes())
    }

    fn home(json: Option<&str>) -> (tempfile::TempDir, Place) {
        let dir = tempfile::tempdir().unwrap();
        if let Some(json) = json {
            std::fs::write(dir.path().join(saved::AUTH_FILE), json).unwrap();
        }
        let place = Place::of(dir.path(), &Default::default()).unwrap();
        (dir, place)
    }

    #[test]
    fn a_failed_billing_request_is_the_failure() {
        let cases = [
            (Err(HttpError::TimedOut), Failure::Unreachable),
            (Err(HttpError::Connection), Failure::Unreachable),
            (Err(HttpError::status(401)), Failure::Rejected),
            (Err(HttpError::status(403)), Failure::Forbidden),
            (Err(HttpError::status(503)), Failure::Status),
            (Err(HttpError::Redirected), Failure::Answer),
            (Err(HttpError::TooLarge), Failure::Answer),
            (Err(HttpError::Cancelled), Failure::Cancelled),
            (Ok(b"<html>".to_vec()), Failure::Answer),
            (Ok(b"{}".to_vec()), Failure::NoWindows),
        ];
        for (answer, failure) in cases {
            let (reader, _) = scripted(answer);
            let outcome = reader.query(sign_in(), &running());
            assert!(
                matches!(outcome, Err(found) if found == failure),
                "{failure:?}: {outcome:?}"
            );
        }
    }

    #[test]
    fn a_cancelled_query_sends_nothing() {
        let (reader, asked) = scripted(billing_ok());
        let cancel = [Arc::new(AtomicBool::new(true))];
        assert!(matches!(
            reader.query(sign_in(), &cancel),
            Err(Failure::Cancelled)
        ));
        assert_eq!(*asked.lock().unwrap(), 0);
    }

    #[test]
    fn the_reader_asks_with_the_saved_sign_in_of_the_account_checked() {
        let (_dir, place) = home(Some(&valid()));
        let (reader, asked) = scripted(billing_ok());
        let Query::Asked(account, Ok(reading)) = reader.read(&place, named(), &running()) else {
            panic!("not asked");
        };
        assert_eq!(*asked.lock().unwrap(), 1);
        assert_eq!(Account::Named(account), named());
        assert_eq!(shown(&reading.windows), [weekly(None, 16.0)]);
        for expected in [
            Account::of(Some("synthetic-grok-another")),
            Account::Unnamed,
            Account::Absent,
            Account::NotRead,
        ] {
            let (reader, asked) = scripted(billing_ok());
            let query = reader.read(&place, expected, &running());
            assert!(
                matches!(query, Query::NotAsked(account, NotAsked::Other) if account == named()),
                "{expected:?}: {query:?}"
            );
            assert_eq!(*asked.lock().unwrap(), 0, "{expected:?}");
        }
    }

    /// The read once the answer came finds the sign-in damaged, still of
    /// the same account: the reading is dropped.
    #[test]
    fn a_sign_in_damaged_once_the_answer_came_takes_no_reading() {
        let (dir, place) = home(Some(&valid()));
        let path = dir.path().join(saved::AUTH_FILE);
        let damaged = valid().replace(
            &format!(r#""expires_at":"{}","#, crate::grok_sign_in::tests::EXPIRY),
            "",
        );
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let asked = Arc::new(Mutex::new(0));
        let script = Script {
            answer: billing_ok(),
            asked: asked.clone(),
        };
        let reader = BillingReader::with_hook(Box::new(script), move |_| {
            if reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                std::fs::write(&path, &damaged).unwrap();
            }
        })
        .on_clock(|| BEFORE);
        let query = reader.read(&place, named(), &running());
        assert!(
            matches!(query, Query::NotAsked(account, NotAsked::Damaged) if account == named()),
            "{query:?}"
        );
        assert_eq!(*asked.lock().unwrap(), 1);
    }

    #[test]
    fn without_a_usable_sign_in_no_request_is_made() {
        use crate::grok_sign_in::tests::{login_of, saved as auth};
        let expired = auth(&login_of(USER, "2000-01-01T00:00:00Z"));
        let api_key = valid().replace(r#""oidc""#, r#""api_key""#);
        let unnamed = valid().replace(&format!(r#""{USER}""#), "null");
        let other = r#"{"https://idp.example.invalid::synthetic": {}}"#;
        let cases: [(Option<&str>, &str); 6] = [
            (Some(&expired), "expired"),
            (Some(&api_key), "api key"),
            (Some(&unnamed), "unnamed"),
            (None, "missing"),
            (Some(other), "not read here"),
            (Some("{"), "unreadable"),
        ];
        for (json, case) in cases {
            let (_dir, place) = home(json);
            let (reader, asked) = scripted(billing_ok());
            let query = reader.read(&place, named(), &running());
            let matched = match case {
                "expired" => {
                    matches!(query, Query::NotAsked(account, NotAsked::Expired) if account == named())
                }
                "api key" => matches!(
                    query,
                    Query::NotAsked(account, NotAsked::Unavailable(Unavailable::WithoutQuota)) if account == named()
                ),
                "unnamed" => matches!(query, Query::NotAsked(Account::Unnamed, NotAsked::Unnamed)),
                "missing" => matches!(
                    query,
                    Query::NotAsked(
                        Account::Absent,
                        NotAsked::Unavailable(Unavailable::NoSignIn)
                    )
                ),
                "not read here" => matches!(query, Query::Unreadable(Failure::NotReadHere(_))),
                _ => matches!(query, Query::Unreadable(Failure::SignInUnreadable)),
            };
            assert!(matched, "{case}: {query:?}");
            assert_eq!(*asked.lock().unwrap(), 0, "{case}");
        }
    }

    #[test]
    fn no_query_or_message_holds_the_token_or_the_account() {
        let (_dir, place) = home(Some(&valid()));
        let mut texts = vec![
            format!(
                "{:?}",
                scripted(billing_ok()).0.read(&place, named(), &running())
            ),
            format!(
                "{:?}",
                scripted(billing_ok())
                    .0
                    .read(&place, Account::Unnamed, &running())
            ),
            WORDS.expired.into(),
            WORDS.unnamed.into(),
        ];
        texts.extend(
            [
                Unavailable::NoSignIn,
                Unavailable::SignedOut,
                Unavailable::WithoutQuota,
            ]
            .map(|why| WORDS.unavailable(why).into()),
        );
        texts.extend(
            [
                Failure::SignInUnreadable,
                Failure::NotReadHere(crate::token_usage::Unread::Keyring),
                Failure::NotReadHere(crate::token_usage::Unread::Elsewhere),
                Failure::Unreachable,
                Failure::Rejected,
                Failure::Forbidden,
                Failure::Refused {
                    seen: TurnedAway::RateLimit,
                    retry_after: None,
                },
                Failure::Refused {
                    seen: TurnedAway::ServiceUnavailable,
                    retry_after: None,
                },
                Failure::Refused {
                    seen: TurnedAway::Forbidden,
                    retry_after: None,
                },
                Failure::Status,
                Failure::Answer,
                Failure::NoWindows,
                Failure::Cancelled,
            ]
            .map(|why| WORDS.failure(why).into()),
        );
        for text in texts {
            for secret in HIDDEN.iter().copied().chain([token().as_str()]) {
                assert!(!text.contains(secret), "{text}");
            }
        }
    }
}
