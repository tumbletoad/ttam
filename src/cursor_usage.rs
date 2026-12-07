//! Cursor plan usage, from Cursor's dashboard service asked with the user's
//! own saved Cursor CLI sign-in. The service is not a documented public API:
//! it is what Cursor's own clients ask. The token serves only this request,
//! to a fixed address of Cursor's, and is never refreshed, kept or shown.

use crate::cursor_sign_in::{self as saved, Place, SignIn};
use crate::http::{Cancel, Client, Limits, Method, Origin, Request, Route};
use crate::model::{UsageWindow, WindowKind, now_ms};
use crate::sign_in::Account;
use crate::token_usage::{Failure, Object, Query, Reading, Words, lenient, object};
use crate::wire::MAX_SAFE_INTEGER;
use serde::Deserialize;

const API: Origin = Origin::https("api2.cursor.sh");
static ORIGINS: [Origin; 1] = [API];
const ROUTE: Route = Route::new("/aiserver.v1.DashboardService/GetCurrentPeriodUsage");
const USER_AGENT: &str = concat!("ttam/", env!("CARGO_PKG_VERSION"));
/// The Connect protocol's marker for a unary JSON call.
const HEADERS: &[(&str, &str)] = &[("connect-protocol-version", "1")];
const ANSWER_MAX: usize = 256 * 1024;
const MINUTE_MS: u64 = 60_000;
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
        ", which TTAM does not read."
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

/// Asks Cursor's dashboard service. It keeps no state between queries.
pub struct UsageReader {
    client: Client,
    /// The wall clock: an expiry and a reading are dated by it.
    clock: fn() -> u64,
    /// Runs before each read of the sign-in, so that a test can change it
    /// then.
    #[cfg(test)]
    before_read: Option<Box<crate::token_usage::tests::Hook>>,
}

impl Default for UsageReader {
    fn default() -> Self {
        Self::new()
    }
}

impl UsageReader {
    pub fn new() -> Self {
        // No test reaches Cursor: the real reader gets a transport that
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

    /// Asks for the current period's usage. The plan's name has an endpoint
    /// of its own, which is not asked: the token serves one request.
    fn query(&self, sign_in: SignIn, cancel: Cancel<'_>) -> Result<Reading, Failure> {
        let request = Request {
            origin: API,
            route: ROUTE,
            user_agent: USER_AGENT,
            headers: HEADERS,
            bearer: sign_in.token,
            method: Method::Post(b"{}"),
            keep: &[],
        };
        let body = self.client.send(request, cancel).map_err(Failure::of)?.body;
        let observed_at_ms = (self.clock)();
        Ok(Reading {
            windows: usage(body.bytes(), observed_at_ms)?,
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

/// The windows of a `GetCurrentPeriodUsage` answer: the plan's whole share
/// first, then its two parts. Cursor's percentages count bonus usage, as its
/// dashboard shows them.
fn usage(body: &[u8], observed_at_ms: u64) -> Result<Vec<UsageWindow>, Failure> {
    let answer: Usage = object(body).ok_or(Failure::Answer)?;
    let start = answer.billing_cycle_start.as_ref().and_then(millis);
    // A cycle that ends before it starts says nothing of when it ends.
    let end = answer
        .billing_cycle_end
        .as_ref()
        .and_then(millis)
        .filter(|end| start.is_none_or(|start| *end > start));
    let minutes = start
        .zip(end)
        .map(|(start, end)| (end - start + MINUTE_MS / 2) / MINUTE_MS);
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
    use crate::cursor_sign_in::tests::{HIDDEN, SUBJECT, plain, saved_plain, token, token_of};
    use crate::http::{Bearer, HttpError, Transport};
    use crate::token_usage::{NotAsked, TurnedAway, Unavailable};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    const START: u64 = 1_790_000_000_000;
    /// A 31-day cycle.
    const END: u64 = START + 31 * 24 * 60 * MINUTE_MS;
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
            assert_eq!(request.method, Method::Post(b"{}"));
            assert_eq!(request.origin, API);
            assert_eq!(request.route, ROUTE);
            assert_eq!(
                request.user_agent,
                concat!("ttam/", env!("CARGO_PKG_VERSION"))
            );
            assert_eq!(request.headers, [("connect-protocol-version", "1")]);
            assert!(request.bearer.is(&token()));
            *self.asked.lock().unwrap() += 1;
            self.answer.clone().map(Into::into)
        }
    }

    fn scripted(answer: Answer) -> (UsageReader, Arc<Mutex<usize>>) {
        let asked = Arc::new(Mutex::new(0));
        let script = Script {
            answer,
            asked: asked.clone(),
        };
        (UsageReader::with_transport(Box::new(script)), asked)
    }

    fn running() -> [Arc<AtomicBool>; 1] {
        [Arc::new(AtomicBool::new(false))]
    }

    fn named() -> Account {
        Account::of(Some(SUBJECT))
    }

    fn sign_in() -> SignIn {
        let Account::Named(account) = named() else {
            unreachable!("a subject names its account");
        };
        SignIn {
            token: Bearer::copy_from(&token()).unwrap(),
            expires_at_ms: u64::MAX,
            kind: (),
            account,
        }
    }

    fn usage_ok() -> Answer {
        Ok(answer(&format!(r#""{START}""#), &format!(r#""{END}""#)).into_bytes())
    }

    #[test]
    fn a_reading_has_the_windows_from_one_request_and_one_observation_time() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NOW: AtomicU64 = AtomicU64::new(START);
        fn ticking() -> u64 {
            NOW.fetch_add(1, Ordering::Relaxed)
        }
        let (reader, asked) = scripted(usage_ok());
        let Ok(reading) = reader.on_clock(ticking).query(sign_in(), &running()) else {
            panic!("no reading");
        };
        assert_eq!(*asked.lock().unwrap(), 1);
        assert_eq!(reading.windows.len(), 3);
        assert!(
            reading
                .windows
                .iter()
                .all(|w| w.observed_at_ms == reading.observed_at_ms)
        );
    }

    #[test]
    fn a_failed_usage_request_is_the_failure() {
        let cases = [
            (Err(HttpError::TimedOut), Failure::Unreachable),
            (Err(HttpError::Connection), Failure::Unreachable),
            (Err(HttpError::status(401)), Failure::Rejected),
            (Err(HttpError::status(403)), Failure::Forbidden),
            (Err(HttpError::status(500)), Failure::Status),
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
        let (reader, asked) = scripted(usage_ok());
        let cancel = [Arc::new(AtomicBool::new(true))];
        let outcome = reader.query(sign_in(), &cancel);
        assert!(matches!(outcome, Err(Failure::Cancelled)));
        assert_eq!(*asked.lock().unwrap(), 0);
    }

    #[test]
    fn the_reader_asks_with_the_saved_sign_in_of_the_account_checked() {
        let (_home, place) = saved_plain(&plain(&token()));
        let (reader, asked) = scripted(usage_ok());
        let query = reader.read(&place, named(), &running());
        let Query::Asked(account, Ok(reading)) = query else {
            panic!("{query:?}");
        };
        assert_eq!(*asked.lock().unwrap(), 1);
        assert_eq!(Account::Named(account), named());
        assert_eq!(reading.windows[0].scope, None);
        for expected in [
            Account::of(Some("synthetic|another")),
            Account::Unnamed,
            Account::Absent,
            Account::NotRead,
        ] {
            let (reader, asked) = scripted(usage_ok());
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
        let (home, place) = saved_plain(&plain(&token()));
        let path = crate::cursor_sign_in::tests::auth_file(home.path());
        let damaged = plain(&crate::cursor_sign_in::tests::jwt(&format!(
            r#"{{"sub":"{SUBJECT}"}}"#
        )));
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let asked = Arc::new(Mutex::new(0));
        let script = Script {
            answer: usage_ok(),
            asked: asked.clone(),
        };
        let reader = UsageReader::with_hook(Box::new(script), move |_| {
            if reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                std::fs::write(&path, &damaged).unwrap();
            }
        });
        let query = reader.read(&place, named(), &running());
        assert!(
            matches!(query, Query::NotAsked(account, NotAsked::Damaged) if account == named()),
            "{query:?}"
        );
        assert_eq!(*asked.lock().unwrap(), 1);
    }

    #[test]
    fn without_a_usable_sign_in_no_request_is_made() {
        let expired = token_of(SUBJECT, 1);
        let unnamed = crate::cursor_sign_in::tests::jwt(r#"{"exp":4000000000}"#);
        let cases = [
            (Some(plain(&expired)), "expired"),
            (Some(plain(&unnamed)), "unnamed"),
            (
                Some(r#"{"apiKey":"synthetic-key"}"#.into()),
                "without token",
            ),
            (Some(r#"{"signedOut":true}"#.into()), "signed out"),
            // On Linux the CLI may keep it in a keyring, which is not read.
            (
                None,
                if cfg!(windows) {
                    "missing"
                } else {
                    "not read here"
                },
            ),
            (Some("{".into()), "unreadable"),
            (
                Some(r#"{"storedIn":"os-secret-store"}"#.into()),
                "not read here",
            ),
        ];
        for (json, case) in cases {
            let (_home, dir, place) = crate::cursor_sign_in::tests::user();
            if let Some(json) = json {
                std::fs::write(dir.join("auth.json"), json).unwrap();
            }
            let (reader, asked) = scripted(usage_ok());
            let query = reader.read(&place, named(), &running());
            let matched = match case {
                "expired" => {
                    matches!(query, Query::NotAsked(account, NotAsked::Expired) if account == named())
                }
                "unnamed" => matches!(query, Query::NotAsked(Account::Unnamed, NotAsked::Unnamed)),
                "without token" => matches!(
                    query,
                    Query::NotAsked(
                        Account::Unnamed,
                        NotAsked::Unavailable(Unavailable::WithoutQuota)
                    )
                ),
                "missing" => matches!(
                    query,
                    Query::NotAsked(
                        Account::Absent,
                        NotAsked::Unavailable(Unavailable::NoSignIn)
                    )
                ),
                "signed out" => matches!(
                    query,
                    Query::NotAsked(
                        Account::Absent,
                        NotAsked::Unavailable(Unavailable::SignedOut)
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
    fn no_query_or_message_holds_the_token_or_its_claims() {
        let (_home, place) = saved_plain(&plain(&token()));
        let mut texts = vec![
            format!(
                "{:?}",
                scripted(usage_ok()).0.read(&place, named(), &running())
            ),
            format!(
                "{:?}",
                scripted(usage_ok())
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
