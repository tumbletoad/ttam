//! Antigravity plan usage, from Google's quota summary asked with the home's
//! own saved sign-in. The token serves only this request, to a fixed address
//! of Google's, and is never refreshed, kept or shown.

use crate::account_usage::lenient_list;
use crate::antigravity_sign_in::{self as saved, Kind, Place, Saved, SignIn, Store};
use crate::http::{Cancel, Method, Origin, Request, Route};
use crate::model::{UsageWindow, WindowKind, clean_text};
use crate::token_usage::{Failure, Reader, Service, Words, lenient, object, unix_ms};
use serde::Deserialize;

const DAILY: Origin = Origin::https("daily-cloudcode-pa.googleapis.com");
const PROD: Origin = Origin::https("cloudcode-pa.googleapis.com");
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
        crate::token_usage::keyring_unread!()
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

/// Google's quota summary.
pub enum QuotaService {}

pub type QuotaReader = Reader<QuotaService>;

impl Service for QuotaService {
    type Place = Place;
    type Kind = Kind;
    type Store = Store;
    const ORIGINS: &'static [Origin] = &[DAILY, PROD];

    fn saved(place: &Place, cancel: Cancel<'_>, clock: fn() -> u64) -> (Saved, Store) {
        saved::read(place, cancel, clock)
    }

    /// Asks the host that meters `sign_in`'s kind, and no other: the
    /// production host answered a personal sign-in with every bucket
    /// untouched, which would show as a false 0%.
    fn request(sign_in: SignIn) -> Request {
        Request {
            origin: match sign_in.kind {
                Kind::Personal => DAILY,
                Kind::Business => PROD,
            },
            route: ROUTE,
            user_agent: USER_AGENT,
            headers: &[],
            bearer: sign_in.token,
            method: Method::Post(b"{}"),
            keep: &[],
        }
    }

    fn windows(
        answer: &[u8],
        asked_at_ms: u64,
        observed_at_ms: u64,
    ) -> Result<Vec<UsageWindow>, Failure> {
        summary(answer, asked_at_ms, observed_at_ms)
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
        earlier: None,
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
    use crate::http::HttpError;
    use crate::sign_in::Account;
    use crate::token_usage::Query;
    use crate::token_usage::tests::{running, scripted};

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
        // A slow answer: what is untouched is told by when it was asked for.
        let observed = REQUESTED + 10 * MINUTE_MS;
        let windows = QuotaService::windows(multi_family().as_bytes(), REQUESTED, observed);
        let windows = windows.unwrap();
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
            let failure = Failure::of(HttpError::status(status));
            assert_eq!(WORDS.failure(failure), shown, "{status}");
        }
    }

    /// Each kind of sign-in is metered by a host of its own, the only one
    /// asked.
    #[test]
    fn the_host_that_meters_the_sign_in_is_asked_with_it() {
        for (method, host) in [
            ("consumer", "daily-cloudcode-pa.googleapis.com"),
            ("business", "cloudcode-pa.googleapis.com"),
        ] {
            let home = tempfile::tempdir().unwrap();
            let json = saved_json(method, "2999-01-01T00:00:00Z");
            std::fs::write(home.path().join(saved::TOKEN_FILE), json).unwrap();
            let place = Place::of(home.path(), None);
            let (reader, asked) = scripted::<QuotaService>(Ok(multi_family().into_bytes()));
            let query = reader.read(&place, Account::of(Some(EMAIL)), &running());
            let Query::Asked(_, Ok(reading)) = query else {
                panic!("{method}: {query:?}");
            };
            assert_eq!(reading.windows.len(), 6);
            let asked = asked.lock().unwrap();
            assert_eq!(asked.len(), 1, "{method}");
            assert_eq!(asked[0].method, Method::Post(b"{}"));
            assert_eq!(asked[0].origin, Origin::https(host), "{method}");
            assert_eq!(
                asked[0].route,
                Route::new("/v1internal:retrieveUserQuotaSummary")
            );
            assert!(asked[0].user_agent.starts_with("ttam/"));
            assert!(asked[0].user_agent.ends_with(" antigravity/hub/2.24.0"));
            assert_eq!(asked[0].headers, []);
            assert!(asked[0].bearer.is(TOKEN));
        }
    }
}
