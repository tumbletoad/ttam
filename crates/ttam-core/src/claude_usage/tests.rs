mod grants;
mod resets;
mod web;

use super::*;
use crate::claude_sign_in::tests::{
    ACCOUNT, HIDDEN, ORGANIZATION, TOKEN, account_file, credentials, id,
};
use crate::claude_sign_in::{CREDENTIALS_FILE, Environment};
use crate::http::{HttpError, Method, RETRY_AFTER, Transport};
use crate::token_usage::{TurnedAway, Unavailable};
use std::path::Path;
use std::sync::{Arc, Mutex};

const NOW: u64 = 1_768_000_000_000;
pub(crate) const ENDS: &str = "2026-01-12T10:00:00Z";
pub(crate) const ENDS_MS: u64 = 1_768_212_000_000;
const LATER: &str = "2026-02-01T00:00:00Z";

/// An invented answer in the shape the service gave Claude Code, with
/// the windows the usage query reads beside the resets.
pub(crate) fn answer(program: &str) -> String {
    format!(
        r#"{{"five_hour":{{"utilization":12.0,"resets_at":"2026-01-10T12:00:00Z"}},"seven_day":{{"utilization":40.0,"resets_at":"{ENDS}"}},"cedar_ember":{program}}}"#
    )
}

pub(crate) fn grant(id: &str, left: u64, ends_at: Option<&str>) -> String {
    let ends = ends_at.map_or("null".to_owned(), |ends| format!(r#""{ends}""#));
    format!(
        r#"{{"id":"{id}","resets_left":{left},"resets_total":2,"ends_at":{ends},"paused":false,"usable_now":true,"type":"weekly","clears":["seven_day"]}}"#
    )
}

pub(crate) fn program(grants: &[String]) -> String {
    format!(
        r#"{{"eligible":true,"grants":[{}],"next_grant_id":"g1"}}"#,
        grants.join(",")
    )
}

fn running() -> [Arc<std::sync::atomic::AtomicBool>; 1] {
    [Default::default()]
}

struct Home {
    dir: tempfile::TempDir,
    place: Place,
}

fn home(credentials: &str) -> Home {
    home_in(credentials, Environment::default())
}

/// A home whose sign-in TTAM reads in `environment`, with the remote
/// sign-in files of Linux looked for in its folder `remote`.
fn home_in(credentials: &str, environment: Environment) -> Home {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(CREDENTIALS_FILE), credentials).unwrap();
    let account = dir.path().join(".claude.json");
    std::fs::write(&account, account_file(ACCOUNT, ORGANIZATION, false)).unwrap();
    let remote = dir.path().join("remote");
    std::fs::create_dir(&remote).unwrap();
    let place = Place::of(dir.path(), account, &environment).with_remote(remote);
    Home { dir, place }
}

fn valid() -> String {
    credentials(Some(ACCOUNT), 4_000_000_000_000)
}

/// Claude's usage service as the tests meet it: the profile says the
/// token is `owner`'s, and the usage answers carry `organization` in
/// their header. Each queue answers its route's next request, and an
/// empty one answers as the service usually does.
#[derive(Clone)]
pub(crate) struct Service(pub(crate) Arc<Scripts>);

pub(crate) struct Scripts {
    pub(crate) owner: Mutex<(String, String)>,
    pub(crate) organization: Mutex<Option<String>>,
    pub(crate) profiles: Mutex<std::collections::VecDeque<Result<Vec<u8>, HttpError>>>,
    pub(crate) usage: Mutex<std::collections::VecDeque<Result<Vec<u8>, HttpError>>>,
    /// The route of each request, `profile` or `usage`, in order.
    pub(crate) asked: Mutex<Vec<&'static str>>,
    /// The bearer of each request was this token.
    pub(crate) bearers: Mutex<Vec<bool>>,
    pub(crate) token: Mutex<String>,
    /// The `Retry-After` of a successful usage answer.
    pub(crate) retry_after: Mutex<Option<&'static str>>,
}

impl Default for Service {
    fn default() -> Self {
        Self(Arc::new(Scripts {
            owner: Mutex::new((ACCOUNT.into(), ORGANIZATION.into())),
            organization: Mutex::new(Some(ORGANIZATION.into())),
            profiles: Mutex::default(),
            usage: Mutex::default(),
            asked: Mutex::default(),
            bearers: Mutex::default(),
            token: Mutex::new(TOKEN.into()),
            retry_after: Mutex::default(),
        }))
    }
}

impl Service {
    pub(crate) fn asked(&self) -> Vec<&'static str> {
        self.0.asked.lock().unwrap().clone()
    }

    pub(crate) fn count(&self, route: &str) -> usize {
        self.asked().iter().filter(|asked| **asked == route).count()
    }

    pub(crate) fn then_usage(&self, answers: impl IntoIterator<Item = Result<Vec<u8>, HttpError>>) {
        self.0.usage.lock().unwrap().extend(answers);
    }

    pub(crate) fn then_profile(
        &self,
        answers: impl IntoIterator<Item = Result<Vec<u8>, HttpError>>,
    ) {
        self.0.profiles.lock().unwrap().extend(answers);
    }
}

/// An invented profile answer of `account` in `organization`, with
/// fields TTAM never reads beside the IDs.
pub(crate) fn profile_body(account: &str, organization: &str) -> Vec<u8> {
    format!(
        r#"{{"account":{{"uuid":"{account}","full_name":"Synthetic Person","display_name":"Synthetic","email":"someone@example.invalid","has_claude_max":true}},"organization":{{"uuid":"{organization}","name":"Synthetic Org","organization_type":"claude_max","rate_limit_tier":"default_claude_max_20x","plan_display_name":"Synthetic"}},"application":{{"uuid":"synthetic"}}}}"#
    )
    .into_bytes()
}

pub(crate) fn usage_body() -> Vec<u8> {
    answer(&program(&[grant("g1", 2, Some(ENDS))])).into_bytes()
}

impl Transport for Service {
    fn send(
        &self,
        request: crate::http::Request,
        _: Cancel<'_>,
    ) -> Result<crate::http::Response, HttpError> {
        assert!(request.origin == API && request.method == Method::Get);
        let token = self.0.token.lock().unwrap().clone();
        self.0
            .bearers
            .lock()
            .unwrap()
            .push(request.bearer.is(&token));
        if request.route == PROFILE {
            assert_eq!(request.headers, PROFILE_HEADERS);
            self.0.asked.lock().unwrap().push("profile");
            let next = self.0.profiles.lock().unwrap().pop_front();
            return next
                .unwrap_or_else(|| {
                    let (account, organization) = self.0.owner.lock().unwrap().clone();
                    Ok(profile_body(&account, &organization))
                })
                .map(Into::into);
        }
        assert!(request.route == USAGE, "{:?}", request.route);
        assert_eq!(request.headers, USAGE_HEADERS);
        // The reader of the resets alone does not check the
        // organization.
        let route = if request.keep.contains(&ORGANIZATION_ID) {
            "usage"
        } else {
            "resets"
        };
        self.0.asked.lock().unwrap().push(route);
        let next = self.0.usage.lock().unwrap().pop_front();
        let body = next.unwrap_or_else(|| Ok(usage_body()))?;
        let organization = self.0.organization.lock().unwrap().clone();
        let retry_after = *self.0.retry_after.lock().unwrap();
        let kept: Vec<(&'static str, &str)> = organization
            .as_deref()
            .map(|organization| (ORGANIZATION_ID, organization))
            .into_iter()
            .chain(retry_after.map(|wait| (RETRY_AFTER, wait)))
            .filter(|(name, _)| request.keep.contains(name))
            .collect();
        Ok(crate::http::Response::with_kept(body, &kept))
    }
}
