//! What a query's worker does, for each way a home is asked.

use super::Reader;
use super::attempt::{
    Answer, Attempt, ClaudeAttempt, Done, claude_child, empty, endpoint_attempt, resets_answer,
    usage_reading, web_attempt,
};
use super::child::{Run, Unstarted};
use super::program::{Agy, NoProgram};
use super::route::{Route, Turn};
use crate::antigravity_sign_in::{self, Store};
use crate::antigravity_usage::{self, QuotaReader};
use crate::claude_sign_in::{self, Fingerprint, Stamps};
use crate::claude_usage::{self, ClaudeReader, Proof, Refused};
use crate::http::{Cancel, cancelled};
use crate::model::{AccountUsage, Home, Provider, Unusable};
use crate::sign_in::{Account, SignIns};
use crate::token_usage::{NotAsked, Query, Reading, Words};
use std::sync::Arc;
use std::time::Duration;

/// Why an answer of Claude Code is not taken.
pub(super) const CHANGED: &str = "The saved Claude sign-in changed while Claude Code answered, so whose usage it read is not known; asked again.";

/// A query, until it has its answer or is cancelled.
pub(super) type Job = Box<dyn FnOnce(Cancel<'_>) -> Done + Send>;

/// Ask the resets of a Claude home on their own.
pub(super) fn resets(
    reader: Arc<ClaudeReader>,
    place: claude_sign_in::Place,
    expected: Account,
) -> Job {
    Box::new(move |cancel| {
        let query = reader.resets(&place, expected, cancel);
        Done::Resets(endpoint_attempt(
            &claude_usage::RESETS,
            query,
            resets_answer,
        ))
    })
}

/// Ask the usage endpoint of `provider` with the home's saved sign-in.
pub(super) fn request(
    provider: Provider,
    reader: &Reader,
    home: &Home,
    expected: Account,
    sign_ins: &mut SignIns,
) -> Job {
    let words = reader.words();
    let read = reader.ask(sign_ins, home, expected);
    let answer = answer(provider, home, words);
    Box::new(move |cancel| endpoint_attempt(words, read(cancel), answer).into())
}

/// How what an endpoint said of `home` becomes its answer.
fn answer(
    provider: Provider,
    home: &Home,
    words: &'static Words,
) -> impl FnOnce(Reading) -> Answer + Send + use<> {
    let home = home.clone();
    move |reading| Answer::Reading(Box::new(usage_reading(provider, &home, words, reading)))
}

/// Ask the provider's own program.
pub(super) fn program(child: Run) -> Job {
    Box::new(move |cancel| run(child, cancel).into())
}

fn run(child: Run, cancel: Cancel<'_>) -> Attempt {
    child(&mut || true, cancel).unwrap_or_else(Unstarted::attempt)
}

/// A query of Antigravity's usage endpoint that may start Antigravity to
/// renew the home's expired sign-in.
pub(super) struct Renewing {
    pub(super) agy: Agy,
    pub(super) reader: Arc<QuotaReader>,
    pub(super) place: antigravity_sign_in::Place,
    pub(super) expected: Account,
    /// No start in the last [`super::AGY_RENEWAL_EVERY`].
    pub(super) due: bool,
    /// How long Antigravity gets.
    pub(super) timeout: Duration,
}

impl Renewing {
    pub(super) fn job(self, home: &Home) -> Job {
        let answer = answer(Provider::Antigravity, home, &antigravity_usage::WORDS);
        Box::new(move |cancel| self.ask(answer, cancel))
    }

    fn ask(self, answer: impl FnOnce(Reading) -> Answer, cancel: Cancel<'_>) -> Done {
        let expired = |query: &Query| {
            matches!(query, Query::NotAsked(account, NotAsked::Expired)
                if *account == self.expected)
        };
        let not_renewed = || Attempt::Unusable(Unusable::Expired, antigravity_usage::NOT_RENEWED);
        let attempt = |query| endpoint_attempt(&antigravity_usage::WORDS, query, answer);

        let (query, store) = self.reader.read_from(&self.place, self.expected, cancel);
        // TTAM starts Antigravity only when the read that found the sign-in
        // expired took it from the Credential Manager.
        if !expired(&query) || store != Store::CredentialManager {
            return attempt(query).into();
        }
        if !self.due {
            return not_renewed().into();
        }
        self.agy.renew(self.timeout, cancel);
        let query = self.reader.read(&self.place, self.expected, cancel);
        Done::Renewed(if expired(&query) {
            not_renewed()
        } else {
            attempt(query)
        })
    }
}

/// A query of a Claude home whose saved sign-in TTAM may read.
pub(super) struct ClaudeQuery {
    pub(super) reader: Arc<ClaudeReader>,
    pub(super) place: claude_sign_in::Place,
    pub(super) expected: Account,
    pub(super) proof: Option<Proof>,
    /// Claude Code, or why it was not found.
    pub(super) child: Result<Run, String>,
    /// Claude Code fetches nothing, so renews no sign-in.
    pub(super) offline: bool,
    /// Why Claude Code may not be started in the home, if so.
    pub(super) no_program: Option<NoProgram>,
}

impl ClaudeQuery {
    pub(super) fn job(self, home: &Home, route: Route) -> Job {
        let row = empty(Provider::Claude, home);
        Box::new(move |cancel| match route {
            Route::Request => {
                let web = self
                    .reader
                    .web(&self.place, self.expected, self.proof, row, cancel);
                web_attempt(web, self.no_program)
            }
            Route::Program { read } => self.program(read.then_some(row), cancel),
            Route::Renew { token } => self.renew(token, cancel),
        })
    }

    /// Ask Claude Code. With `row`, a sign-in the home may use asks the
    /// service instead.
    fn program(self, row: Option<AccountUsage>, cancel: Cancel<'_>) -> Done {
        let launch = self
            .reader
            .launch(&self.place, self.expected, self.proof, row, cancel);
        let check = match launch {
            Ok(check) => check,
            Err(Refused::Web(web)) => return web_attempt(web, self.no_program),
            // Nothing proves whose token Claude Code answers with here but
            // the token itself.
            Err(Refused::Untied) => {
                return claude_child(Attempt::Failed(claude_usage::UNTIED.into()));
            }
        };
        let attempt = match self.child {
            Ok(child) => run(child, cancel),
            Err(error) => Attempt::Failed(error),
        };
        if self.reader.accepts(&self.place, &check, cancel) {
            return claude_child(attempt);
        }
        ClaudeAttempt {
            usage: Some(Attempt::Failed(CHANGED.into())),
            resets: None,
            turn: Turn::Changed,
        }
        .into()
    }

    /// Start Claude Code only to renew `token`, the token of the expected
    /// account that the saved sign-in held, expired or rejected: it renews it
    /// when it asks its usage. Its answer is not used. It starts only while a
    /// read of the sign-in, the last thing before the start, finds that token
    /// of that account. Anything else starts nothing and is handed to a web
    /// attempt, which proves another token before it asks with it and shows
    /// what the files hold as it does for any read. Not renewed: the sign-in
    /// still holds that token once Claude Code ended, or it could not be
    /// started.
    fn renew(self, token: Fingerprint, cancel: Cancel<'_>) -> Done {
        let holds = || self.reader.holds(&self.place, self.expected, token, cancel);
        let not_renewed = |stamps: Stamps| Turn::NotRenewed {
            credentials: stamps.credentials().cloned(),
        };
        let started = match self.child {
            Ok(child) => child(&mut || holds().is_some(), cancel).map(drop),
            Err(error) => Err(Unstarted::Failed(error)),
        };
        let (failed, turn) = match started {
            Err(Unstarted::NotReady) => (None, Turn::Replaced),
            _ if cancelled(cancel) => (None, Turn::Child),
            Err(Unstarted::Failed(error)) => match holds() {
                Some(stamps) => (Some(error), not_renewed(stamps)),
                None => (None, Turn::Replaced),
            },
            Ok(()) => (None, holds().map_or(Turn::Replaced, not_renewed)),
        };
        let expired = || {
            let reason = if self.offline {
                claude_usage::NOT_RENEWED_OFFLINE
            } else {
                claude_usage::NOT_RENEWED
            };
            Some(Attempt::Unusable(Unusable::Expired, reason))
        };
        let (usage, resets) = match (failed, &turn) {
            (Some(error), _) => (Some(Attempt::Failed(error)), None),
            (None, Turn::NotRenewed { .. }) => (expired(), expired()),
            _ => (None, None),
        };
        ClaudeAttempt {
            usage,
            resets,
            turn,
        }
        .into()
    }
}
