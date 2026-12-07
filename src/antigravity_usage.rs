//! Antigravity plan usage, from Google's quota summary asked with the home's
//! own saved sign-in. The token serves only this request, to a fixed address
//! of Google's, and is never refreshed, kept or shown.

use crate::account_usage::lenient_list;
use crate::antigravity_sign_in::{self as saved, Kind, Place, SignIn, Store};
use crate::http::{Cancel, Client, Limits, Method, Origin, Request, Route};
use crate::model::{UsageWindow, WindowKind, clean_text, now_ms};
use crate::sign_in::Account;
use crate::token_usage::{Failure, Query, Reading, Words, lenient, object, unix_ms};
use serde::Deserialize;

const DAILY: Origin = Origin::https("daily-cloudcode-pa.googleapis.com");
const PROD: Origin = Origin::https("cloudcode-pa.googleapis.com");
static ORIGINS: [Origin; 2] = [DAILY, PROD];
const ROUTE: Route = Route::new("/v1internal:retrieveUserQuotaSummary");
// Google answers 403 to a user agent without the word `antigravity`, and a
// 200 with only the Claude and GPT group to one without the product token
// `antigravity/hub/<version>`: the Gemini groups come only with it. 2.24.0 is
// the hub version T3 Code sends (observed 2026-11-22, agy 1.5.14).
const USER_AGENT: &str = concat!(
    "ttam/",
    env!("CARGO_PKG_VERSION"),
    " antigravity/hub/2.24.0"
);
const ANSWER_MAX: usize = 256 * 1024;
const MINUTE_MS: u64 = 60_000;
const SESSION_MINUTES: u64 = 300;
const WEEK_MINUTES: u64 = 7 * 24 * 60;

pub static WORDS: Words = Words {
    expired: "Sign-in expired: start Antigravity. Any Antigravity launch renews the saved sign-in, agy models among them, without a model turn.",
    unnamed: "The Antigravity sign-in names no account, so whose usage it would read is unknown and nothing is asked.",
    no_sign_in: "No Antigravity sign-in is saved for this home.",
    // Antigravity's saved sign-in never says that it signed out.
    signed_out: "No Antigravity sign-in is saved for this home.",
    without_quota: "This Antigravity sign-in has no plan quota, for example an API key.",
    sign_in_unreadable: "The saved Antigravity sign-in could not be read.",
    // Said only of the default home without its token file.
    keyring: concat!(
        "No token file here: Antigravity keeps its sign-in in ",
        crate::token_usage::keyring!(),
        ", which TTAM does not read."
    ),
    elsewhere: "Antigravity may keep its sign-in where TTAM does not read it.",
    unreachable: "Google's quota service could not be reached.",
    rejected: "Google's quota service did not accept the saved sign-in.",
    forbidden: "Google's quota service refused the request (HTTP 403).",
    rate_limit: "Google's quota service turned the request away (a rate limit).",
    service_unavailable: "Google's quota service turned the request away (HTTP 503).",
    status: "Google's quota service answered with an error.",
    answer: "Google's quota service gave an answer that could not be read.",
    no_windows: "Google's quota service reported no usable quota.",
    cancelled: "The quota query was stopped.",
    shares: None,
};

/// Why the default home's sign-in, saved in the Windows Credential Manager,
/// is still expired after TTAM started Antigravity to renew it.
pub const NOT_RENEWED: &str = "Sign-in expired: TTAM retries hourly. TTAM started agy models to renew the saved sign-in, which did not; it starts it again an hour after, and any Antigravity launch renews it sooner.";

/// Asks Google's quota summary. It keeps no state between queries.
pub struct QuotaReader {
    client: Client,
    /// The wall clock: an expiry and a reading are dated by it.
    clock: fn() -> u64,
    /// Runs before each read of the sign-in, so that a test can change it
    /// then.
    #[cfg(test)]
    before_read: Option<Box<crate::token_usage::tests::Hook>>,
}

impl Default for QuotaReader {
    fn default() -> Self {
        Self::new()
    }
}

impl QuotaReader {
    pub fn new() -> Self {
        // No test reaches Google: the real reader gets a transport that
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
            clock: now_ms,
            before_read: None,
        }
    }

    /// This reader on the wall clock `clock`.
    #[cfg(test)]
    pub(crate) fn on_clock(self, clock: fn() -> u64) -> Self {
        Self { clock, ..self }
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

    /// Reads the sign-in saved in `place` and asks with it, when it names
    /// `expected`, the account the caller saw signed in, and has not
    /// expired. The token is dropped, and zeroed, before this returns. With
    /// where the last read took its sign-in from: the sign-in the query
    /// reports, when nothing was asked with it.
    pub fn read(&self, place: &Place, expected: Account, cancel: Cancel<'_>) -> (Query, Store) {
        let store = std::cell::Cell::new(Store::TokenFile);
        let read_saved = || {
            let (saved, from) = self.saved(place, cancel);
            store.set(from);
            saved
        };
        let query = crate::token_usage::query(
            read_saved(),
            expected,
            cancel,
            |sign_in| self.query(sign_in, cancel),
            read_saved,
        );
        (query, store.get())
    }

    #[cfg_attr(not(test), allow(unused_variables))]
    fn saved(&self, place: &Place, cancel: Cancel<'_>) -> (saved::Saved, Store) {
        #[cfg(test)]
        if let Some(hook) = &self.before_read {
            hook(cancel);
        }
        saved::read(place, self.clock)
    }

    /// Asks the host that meters `sign_in`'s kind, and no other: the
    /// production host answered a personal sign-in with every bucket
    /// untouched, which would show as a false 0%. The token goes with the
    /// request.
    fn query(&self, sign_in: SignIn, cancel: Cancel<'_>) -> Result<Reading, Failure> {
        let origin = match sign_in.kind {
            Kind::Personal => DAILY,
            Kind::Business => PROD,
        };
        let requested_at_ms = (self.clock)();
        let request = Request {
            origin,
            route: ROUTE,
            user_agent: USER_AGENT,
            headers: &[],
            bearer: sign_in.token,
            method: Method::Post(b"{}"),
            keep: &[],
        };
        let body = self.client.send(request, cancel).map_err(Failure::of)?.body;
        let observed_at_ms = (self.clock)();
        Ok(Reading {
            windows: summary(body.bytes(), requested_at_ms, observed_at_ms)?,
            observed_at_ms,
        })
    }
}

fn limits() -> Limits {
    Limits {
        body_max: ANSWER_MAX,
        ..Limits::default()
    }
}

/// The windows of a quota summary asked at `requested_at_ms`. The summary
/// names no plan.
fn summary(
    body: &[u8],
    requested_at_ms: u64,
    observed_at_ms: u64,
) -> Result<Vec<UsageWindow>, Failure> {
    let summary: Summary = object(body).ok_or(Failure::Answer)?;
    let flat = [Group {
        display_name: None,
        buckets: summary.buckets,
    }];
    // The groups are read alone when they hold a usable bucket, so that a
    // limit listed both ways is not shown twice; otherwise the buckets
    // outside them are.
    [&summary.groups[..], &flat]
        .into_iter()
        .map(|groups| windows(groups, requested_at_ms, observed_at_ms))
        .find(|windows| !windows.is_empty())
        .ok_or(Failure::NoWindows)
}

/// A bucket reported twice, or two buckets of one family and period, are
/// reports of one limit, which the reading's observation joins.
fn windows(groups: &[Group], requested_at_ms: u64, observed_at_ms: u64) -> Vec<UsageWindow> {
    groups
        .iter()
        .flat_map(|group| {
            let name = group.display_name.as_deref();
            group
                .buckets
                .iter()
                .filter_map(move |bucket| window(name, bucket, requested_at_ms, observed_at_ms))
        })
        .collect()
}

fn window(
    group: Option<&str>,
    bucket: &Bucket,
    requested_at_ms: u64,
    observed_at_ms: u64,
) -> Option<UsageWindow> {
    let id = bucket.bucket_id.as_deref().filter(|id| !id.is_empty())?;
    if bucket.disabled == Some(true) {
        return None;
    }
    // `remainingFraction` shares the oneof `remaining` with `remainingAmount`,
    // so a zero is sent. A bucket without it counts an amount with no total,
    // and one outside the range is no fraction.
    let remaining = bucket
        .remaining_fraction
        .filter(|value| (0.0..=1.0).contains(value))?;
    let (kind, minutes, label) = match bucket.window.as_deref() {
        Some("5h") => (WindowKind::Session, Some(SESSION_MINUTES), None),
        Some("weekly") => (WindowKind::Weekly, Some(WEEK_MINUTES), None),
        other => (
            WindowKind::Other,
            None,
            named(bucket.display_name.as_deref()).or_else(|| named(other)),
        ),
    };
    let reset = bucket.reset_time.as_deref().and_then(unix_ms);
    // An untouched bucket reports a reset one full window from the request,
    // which moves with every request and is not a reset.
    let untouched = remaining == 1.0
        && bucket.description.is_none()
        && minutes.zip(reset).is_some_and(|(minutes, reset)| {
            let rolling = requested_at_ms.saturating_add(minutes * MINUTE_MS);
            reset.abs_diff(rolling) <= MINUTE_MS
        });
    Some(UsageWindow {
        scope: Some(named(group).unwrap_or_else(|| family(id))),
        kind,
        label,
        used_percent: (1.0 - remaining) * 100.0,
        window_minutes: minutes,
        resets_at_ms: reset.filter(|_| !untouched),
        limited: None,
        observed_at_ms,
    })
}

fn named(text: Option<&str>) -> Option<String> {
    text.map(str::trim)
        .filter(|text| !text.is_empty())
        .map(clean_text)
}

/// The model family of a bucket whose group has no name, by T3 Code's rules.
fn family(id: &str) -> String {
    let family = if id.starts_with("gemini-argon-") {
        "Gemini Argon"
    } else if id.starts_with("gemini-carbon-") {
        "Gemini Carbon"
    } else if id.starts_with("gemini-") {
        "Gemini"
    } else if id.starts_with("3p-") {
        "Claude & GPT (shared)"
    } else {
        return clean_text(id);
    };
    family.into()
}

// Every field and list entry is read leniently: one of an unexpected type is
// absent, so a change elsewhere in the answer does not hide the buckets that
// still read.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    #[serde(default, deserialize_with = "lenient_list")]
    groups: Vec<Group>,
    #[serde(default, deserialize_with = "lenient_list")]
    buckets: Vec<Bucket>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Group {
    #[serde(default, deserialize_with = "lenient")]
    display_name: Option<String>,
    #[serde(default, deserialize_with = "lenient_list")]
    buckets: Vec<Bucket>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bucket {
    #[serde(default, deserialize_with = "lenient")]
    bucket_id: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    window: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    display_name: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    description: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    remaining_fraction: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    reset_time: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    disabled: Option<bool>,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::antigravity_sign_in::tests::{EMAIL, TOKEN, saved_json};
    use crate::http::{Bearer, HttpError, Transport};
    use crate::token_usage::{NotAsked, TurnedAway, Unavailable};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    const REQUESTED: u64 = 1_795_300_000_000;

    fn iso(ms: u64) -> String {
        let at = time::OffsetDateTime::from_unix_timestamp_nanos(ms as i128 * 1_000_000).unwrap();
        at.format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    }

    /// An invented answer in the shape Google gave on 2026-11-22.
    fn multi_family() -> String {
        let week_reset = iso(REQUESTED + 3 * 24 * 60 * MINUTE_MS);
        let rolling_5h = iso(REQUESTED + SESSION_MINUTES * MINUTE_MS + 20_000);
        let rolling_week = iso(REQUESTED + WEEK_MINUTES * MINUTE_MS);
        let claude_reset = iso(REQUESTED + 90 * MINUTE_MS);
        format!(
            r#"{{
  "description": "Synthetic quota summary",
  "unknownTopLevel": {{"nested": [1, 2]}},
  "groups": [
    {{"displayName": "Gemini Models", "description": "Synthetic", "buckets": [
      {{"bucketId": "gemini-weekly", "displayName": "Weekly", "window": "weekly",
        "resetTime": "{week_reset}", "remainingFraction": 0.75, "extra": true}},
      {{"bucketId": "gemini-5h", "displayName": "5 hours", "window": "5h",
        "resetTime": "{rolling_5h}", "remainingFraction": 1}}
    ]}},
    {{"displayName": "Claude and GPT models", "buckets": [
      {{"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 1}},
      {{"bucketId": "3p-5h", "window": "5h", "resetTime": "{claude_reset}",
        "remainingFraction": 0.375}}
    ]}},
    {{"buckets": [
      {{"bucketId": "gemini-argon-weekly", "window": "weekly",
        "resetTime": "{rolling_week}", "remainingFraction": 1, "description": "Used"}},
      {{"bucketId": "gemini-argon-daily", "displayName": "Daily requests", "window": "daily",
        "remainingFraction": 0.875}},
      {{"bucketId": "gemini-argon-off", "window": "weekly", "remainingFraction": 0.5,
        "disabled": true}},
      {{"bucketId": "gemini-argon-none", "window": "weekly"}},
      {{"bucketId": "gemini-argon-text", "window": "weekly", "remainingFraction": "half"}},
      {{"bucketId": "gemini-argon-over", "window": "5h", "remainingFraction": 1.5}},
      {{"bucketId": "gemini-argon-under", "window": "weekly", "remainingFraction": -0.25}}
    ]}}
  ]
}}"#
        )
    }

    #[test]
    fn a_multi_family_answer_maps_to_scoped_windows() {
        let observed = REQUESTED + 400;
        let windows = summary(multi_family().as_bytes(), REQUESTED, observed).unwrap();
        let shown: Vec<_> = windows
            .iter()
            .map(|w| {
                (
                    w.scope.as_deref().unwrap(),
                    w.kind,
                    w.label.as_deref(),
                    w.used_percent,
                    w.window_minutes,
                    w.resets_at_ms,
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                (
                    "Gemini Models",
                    WindowKind::Weekly,
                    None,
                    25.0,
                    Some(10080),
                    Some(REQUESTED + 3 * 24 * 60 * MINUTE_MS)
                ),
                // Untouched: its reset is one window from the request.
                (
                    "Gemini Models",
                    WindowKind::Session,
                    None,
                    0.0,
                    Some(300),
                    None
                ),
                (
                    "Claude and GPT models",
                    WindowKind::Weekly,
                    None,
                    0.0,
                    Some(10080),
                    None
                ),
                (
                    "Claude and GPT models",
                    WindowKind::Session,
                    None,
                    62.5,
                    Some(300),
                    Some(REQUESTED + 90 * MINUTE_MS)
                ),
                // A description says it was used, so the reset stands.
                (
                    "Gemini Argon",
                    WindowKind::Weekly,
                    None,
                    0.0,
                    Some(10080),
                    Some(REQUESTED + WEEK_MINUTES * MINUTE_MS)
                ),
                (
                    "Gemini Argon",
                    WindowKind::Other,
                    Some("Daily requests"),
                    12.5,
                    None,
                    None
                ),
                // A fraction outside its range is no fraction: neither
                // `gemini-argon-over` nor `gemini-argon-under` is a window.
            ]
        );
        assert!(windows.iter().all(|w| w.observed_at_ms == observed));
        assert!(windows.iter().all(|w| w.limited.is_none()));
    }

    #[test]
    fn buckets_outside_groups_are_read_with_the_family_rules() {
        let answer = r#"{"groups": [{"displayName": "Empty", "buckets": []}], "buckets": [
            {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.5},
            {"bucketId": "gemini-carbon-weekly", "window": "weekly", "remainingFraction": 0.5},
            {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.5},
            {"bucketId": "other-pool", "window": "monthly", "remainingFraction": 0.5}
        ]}"#;
        let windows = summary(answer.as_bytes(), REQUESTED, REQUESTED).unwrap();
        let scopes: Vec<_> = windows
            .iter()
            .map(|w| (w.scope.as_deref().unwrap(), w.kind, w.label.as_deref()))
            .collect();
        assert_eq!(
            scopes,
            [
                ("Gemini", WindowKind::Session, None),
                ("Gemini Carbon", WindowKind::Weekly, None),
                ("Claude & GPT (shared)", WindowKind::Weekly, None),
                ("other-pool", WindowKind::Other, Some("monthly")),
            ]
        );
        assert_eq!(windows[0].used_percent, 50.0);
    }

    #[test]
    fn groups_without_a_usable_bucket_leave_the_buckets_outside_them() {
        let outside =
            r#""buckets": [{"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.25}]"#;
        for groups in [
            r#"[{"displayName": "Gemini Models", "buckets": [{}]}]"#,
            r#"[{"buckets": [{"bucketId": "gemini-5h", "window": "5h", "disabled": true}]}]"#,
        ] {
            let answer = format!(r#"{{"groups": {groups}, {outside}}}"#);
            let windows = summary(answer.as_bytes(), REQUESTED, REQUESTED)
                .unwrap_or_else(|failure| panic!("{failure:?}: {answer}"));
            assert_eq!(windows.len(), 1, "{answer}");
            assert_eq!(windows[0].scope.as_deref(), Some("Gemini"), "{answer}");
            assert_eq!(windows[0].used_percent, 75.0, "{answer}");
        }
        // A group with a usable bucket is the answer's whole form.
        let answer = format!(
            r#"{{"groups": [{{"displayName": "Gemini Models", "buckets": [{{"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.5}}]}}], {outside}}}"#
        );
        let windows = summary(answer.as_bytes(), REQUESTED, REQUESTED).unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].scope.as_deref(), Some("Gemini Models"));
    }

    #[test]
    fn a_malformed_bucket_or_group_leaves_the_valid_ones() {
        let valid = r#"{"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.5}"#;
        for malformed in [
            "null",
            "7",
            r#""text""#,
            r#"{"bucketId": ["x"], "window": 5}"#,
            // A list where an object is meant: not read by position.
            r#"["gemini-weekly", "weekly", null, null, 0.1]"#,
            r#"["Gemini Models", [{"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.1}]]"#,
        ] {
            let in_group = format!(
                r#"{{"groups": [{malformed}, {{"displayName": "Gemini Models", "buckets": [{malformed}, {valid}]}}]}}"#
            );
            let outside = format!(r#"{{"buckets": [{malformed}, {valid}]}}"#);
            for answer in [in_group, outside] {
                let windows = summary(answer.as_bytes(), REQUESTED, REQUESTED)
                    .unwrap_or_else(|failure| panic!("{failure:?}: {answer}"));
                assert_eq!(windows.len(), 1, "{answer}");
                assert_eq!(windows[0].kind, WindowKind::Session, "{answer}");
                assert_eq!(windows[0].used_percent, 50.0, "{answer}");
            }
        }
    }

    #[test]
    fn an_answer_without_a_usable_bucket_is_a_failure() {
        for answer in [
            r#"{}"#,
            r#"{"groups": []}"#,
            r#"{"groups": [{"buckets": [{"bucketId": "gemini-5h", "window": "5h"}]}]}"#,
        ] {
            assert_eq!(
                summary(answer.as_bytes(), REQUESTED, REQUESTED).unwrap_err(),
                Failure::NoWindows,
                "{answer}"
            );
        }
        for answer in ["<html>", "[]", "null", "7"] {
            assert_eq!(
                summary(answer.as_bytes(), REQUESTED, REQUESTED).unwrap_err(),
                Failure::Answer,
                "{answer}"
            );
        }
    }

    type Answers = Vec<(Origin, Result<Vec<u8>, HttpError>)>;

    /// Answers each host from a script and records the hosts asked.
    struct Script {
        answers: Answers,
        asked: Arc<Mutex<Vec<Origin>>>,
    }

    impl Transport for Script {
        fn send(
            &self,
            request: Request,
            _: Cancel<'_>,
        ) -> Result<crate::http::Response, HttpError> {
            assert_eq!(request.method, Method::Post(b"{}"));
            assert_eq!(request.route, ROUTE);
            assert!(request.user_agent.starts_with("ttam/"));
            assert!(request.user_agent.ends_with(" antigravity/hub/2.24.0"));
            assert!(request.bearer.is(TOKEN));
            self.asked.lock().unwrap().push(request.origin);
            self.answers
                .iter()
                .find(|(origin, _)| *origin == request.origin)
                .map(|(_, answer)| answer.clone())
                .unwrap_or(Err(HttpError::Connection))
                .map(Into::into)
        }
    }

    fn scripted(answers: Answers) -> (QuotaReader, Arc<Mutex<Vec<Origin>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let script = Script {
            answers,
            asked: asked.clone(),
        };
        (QuotaReader::with_transport(Box::new(script)), asked)
    }

    fn running() -> [Arc<AtomicBool>; 1] {
        [Arc::new(AtomicBool::new(false))]
    }

    fn named() -> crate::sign_in::AccountId {
        let Account::Named(id) = Account::of(Some(EMAIL)) else {
            unreachable!("an email names its account");
        };
        id
    }

    fn sign_in(kind: Kind) -> SignIn {
        SignIn {
            token: Bearer::copy_from(TOKEN).unwrap(),
            expires_at_ms: u64::MAX,
            kind,
            account: named(),
        }
    }

    fn ok() -> Result<Vec<u8>, HttpError> {
        Ok(br#"{"groups":[{"displayName":"Gemini Models","buckets":[
            {"bucketId":"gemini-weekly","window":"weekly","remainingFraction":0.5}]}]}"#
            .to_vec())
    }

    #[test]
    fn a_personal_sign_in_asks_the_daily_host() {
        let (reader, asked) = scripted(vec![(DAILY, ok()), (PROD, ok())]);
        let Ok(reading) = reader.query(sign_in(Kind::Personal), &running()) else {
            panic!("no reading");
        };
        assert_eq!(*asked.lock().unwrap(), [DAILY]);
        assert_eq!(reading.windows.len(), 1);
        assert_eq!(reading.windows[0].used_percent, 50.0);
    }

    #[test]
    fn a_reading_and_its_windows_carry_one_observation_time() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NOW: AtomicU64 = AtomicU64::new(REQUESTED);
        fn ticking() -> u64 {
            NOW.fetch_add(1, Ordering::Relaxed)
        }
        let (reader, _) = scripted(vec![(DAILY, ok())]);
        let Ok(reading) = reader
            .on_clock(ticking)
            .query(sign_in(Kind::Personal), &running())
        else {
            panic!("no reading");
        };
        assert!(
            reading
                .windows
                .iter()
                .all(|w| w.observed_at_ms == reading.observed_at_ms),
            "{reading:?}"
        );
    }

    #[test]
    fn a_business_sign_in_asks_the_production_host() {
        let (reader, asked) = scripted(vec![(DAILY, ok()), (PROD, ok())]);
        let outcome = reader.query(sign_in(Kind::Business), &running());
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(*asked.lock().unwrap(), [PROD]);
    }

    #[test]
    fn a_failing_metering_host_is_the_failure_and_no_other_host_is_asked() {
        let personal = (Kind::Personal, DAILY, PROD);
        let business = (Kind::Business, PROD, DAILY);
        let cases = [
            (personal, Err(HttpError::TimedOut), Failure::Unreachable),
            (personal, Ok(b"{}".to_vec()), Failure::NoWindows),
            (business, Err(HttpError::status(401)), Failure::Rejected),
            (business, Err(HttpError::status(500)), Failure::Status),
        ];
        for ((kind, host, other), answer, failure) in cases {
            let (reader, asked) = scripted(vec![(host, answer), (other, ok())]);
            let outcome = reader.query(sign_in(kind), &running());
            assert!(
                matches!(outcome, Err(found) if found == failure),
                "{kind:?}: {outcome:?}"
            );
            assert_eq!(*asked.lock().unwrap(), [host], "{kind:?}");
        }
    }

    /// Only a 401 says the sign-in was not accepted: Google answers 403 also
    /// to a request it refuses for another reason, and the status of any
    /// other error was read.
    #[test]
    fn each_error_status_says_only_what_it_shows() {
        let cases = [
            (
                401,
                "Google's quota service did not accept the saved sign-in.",
            ),
            (
                403,
                "Google's quota service refused the request (HTTP 403).",
            ),
            (
                429,
                "Google's quota service turned the request away (a rate limit).",
            ),
            (500, "Google's quota service answered with an error."),
            (503, "Google's quota service answered with an error."),
        ];
        for (status, shown) in cases {
            let (reader, _) = scripted(vec![(DAILY, Err(HttpError::status(status)))]);
            let outcome = reader.query(sign_in(Kind::Personal), &running());
            let Err(failure) = outcome else {
                panic!("{status}: {outcome:?}");
            };
            assert_eq!(WORDS.failure(failure), shown, "{status}");
        }
    }

    #[test]
    fn a_cancelled_query_is_stopped() {
        let (reader, _) = scripted(vec![(DAILY, Err(HttpError::Cancelled))]);
        let outcome = reader.query(sign_in(Kind::Personal), &running());
        assert!(matches!(outcome, Err(Failure::Cancelled)));

        let (reader, asked) = scripted(vec![(DAILY, ok())]);
        let cancel = [
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(true)),
        ];
        let outcome = reader.query(sign_in(Kind::Personal), &cancel);
        assert!(matches!(outcome, Err(Failure::Cancelled)));
        assert!(asked.lock().unwrap().is_empty());
    }

    fn profile(json: &str) -> (tempfile::TempDir, Place) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("antigravity-oauth-token"), json).unwrap();
        let place = Place::of(dir.path(), None);
        (dir, place)
    }

    #[test]
    fn the_reader_asks_with_a_profiles_saved_sign_in() {
        let (_dir, place) = profile(&saved_json("consumer", "2999-01-01T00:00:00Z"));
        let (reader, asked) = scripted(vec![(DAILY, ok())]);
        let query = reader.read(&place, Account::Named(named()), &running()).0;
        let Query::Asked(account, Ok(reading)) = query else {
            panic!("{query:?}");
        };
        assert_eq!(*asked.lock().unwrap(), [DAILY]);
        assert_eq!(account, named());
        assert_eq!(reading.windows[0].scope.as_deref(), Some("Gemini Models"));
    }

    /// The read once the answer came finds the sign-in damaged, still of
    /// the same account: the reading is dropped.
    #[test]
    fn a_sign_in_damaged_once_the_answer_came_takes_no_reading() {
        let (dir, place) = profile(&saved_json("consumer", "2999-01-01T00:00:00Z"));
        let path = dir.path().join("antigravity-oauth-token");
        let damaged = saved_json("consumer", "some day");
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let asked = Arc::new(Mutex::new(Vec::new()));
        let script = Script {
            answers: vec![(DAILY, ok())],
            asked: asked.clone(),
        };
        let reader = QuotaReader::with_hook(Box::new(script), move |_| {
            if reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                std::fs::write(&path, &damaged).unwrap();
            }
        });
        let query = reader.read(&place, Account::Named(named()), &running()).0;
        assert!(
            matches!(query, Query::NotAsked(account, NotAsked::Damaged) if account == Account::Named(named())),
            "{query:?}"
        );
        assert_eq!(*asked.lock().unwrap(), [DAILY]);
    }

    #[test]
    fn a_sign_in_of_another_account_than_the_one_asked_for_is_not_sent() {
        let (_dir, place) = profile(&saved_json("consumer", "2999-01-01T00:00:00Z"));
        for expected in [
            Account::of(Some("other@example.invalid")),
            Account::Unnamed,
            Account::Absent,
            Account::NotRead,
        ] {
            let (reader, asked) = scripted(vec![(DAILY, ok())]);
            let query = reader.read(&place, expected, &running()).0;
            assert!(
                matches!(query, Query::NotAsked(account, NotAsked::Other) if account == Account::Named(named())),
                "{expected:?}: {query:?}"
            );
            assert!(asked.lock().unwrap().is_empty(), "{expected:?}");
        }
    }

    #[test]
    fn without_a_usable_sign_in_no_request_is_made_and_the_reader_says_what_it_saw() {
        let expired = saved_json("consumer", "2001-01-01T00:00:00Z");
        let api_key = saved_json("gemini_api_key", "2999-01-01T00:00:00Z");
        let unnamed = saved_json("consumer", "2999-01-01T00:00:00Z").replace(EMAIL, "");
        let damaged = saved_json("consumer", "");
        let email = Account::Named(named());
        let cases: [(Option<&str>, &str, Option<Account>); 6] = [
            (Some(&expired), "expired", Some(email)),
            (Some(&api_key), "without quota", Some(email)),
            (Some(&unnamed), "unnamed", Some(Account::Unnamed)),
            (None, "missing", Some(Account::Absent)),
            (Some(&damaged), "damaged", Some(email)),
            (Some("{"), "unreadable", None),
        ];
        for (json, case, seen) in cases {
            let dir = tempfile::tempdir().unwrap();
            if let Some(json) = json {
                std::fs::write(dir.path().join("antigravity-oauth-token"), json).unwrap();
            }
            let (reader, asked) = scripted(vec![(DAILY, ok())]);
            let query = reader
                .read(&Place::of(dir.path(), None), email, &running())
                .0;
            let matched = matches!(
                (&query, case),
                (Query::NotAsked(_, NotAsked::Expired), "expired")
                    | (Query::NotAsked(_, NotAsked::Unnamed), "unnamed")
                    | (
                        Query::NotAsked(_, NotAsked::Unavailable(Unavailable::NoSignIn)),
                        "missing"
                    )
                    | (Query::NotAsked(_, NotAsked::Damaged), "damaged")
                    | (Query::Unreadable(Failure::SignInUnreadable), "unreadable")
                    | (
                        Query::NotAsked(_, NotAsked::Unavailable(Unavailable::WithoutQuota)),
                        "without quota",
                    )
            );
            assert!(matched, "{case}: {query:?}");
            let read = match query {
                Query::NotAsked(account, _) => Some(account),
                Query::Asked(account, _) => Some(Account::Named(account)),
                Query::Unreadable(_) => None,
            };
            assert_eq!(read, seen, "{case}");
            assert!(asked.lock().unwrap().is_empty(), "{case}");
        }
    }

    #[test]
    fn no_query_or_message_holds_the_token_or_the_email() {
        let (_dir, place) = profile(&saved_json("consumer", "2999-01-01T00:00:00Z"));
        let read = |expected| {
            scripted(vec![(DAILY, ok())])
                .0
                .read(&place, expected, &running())
                .0
        };
        let mut texts = vec![
            format!("{:?}", read(Account::Named(named()))),
            format!("{:?}", read(Account::Unnamed)),
            WORDS.expired.into(),
            WORDS.unnamed.into(),
        ];
        texts.extend(
            [Unavailable::NoSignIn, Unavailable::WithoutQuota]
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
            assert!(!text.contains(TOKEN), "{text}");
            assert!(
                !text.contains(EMAIL) && !text.contains("example.invalid"),
                "{text}"
            );
        }
    }
}
