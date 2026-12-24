//! A seeded model of one home of each provider whose usage TTAM asks
//! itself with the home's saved sign-in. Random events replace, lock or
//! remove the saved sign-in, poll the service, and move the one worker
//! through its own read of the sign-in and its request. After every poll
//! the row must keep the rule of [`crate::live_usage::state::State::take`].

use super::*;
use std::sync::{Condvar, Mutex};
use std::thread::ThreadId;

/// What names each of the two accounts in its sign-in.
const NAMES: [&str; 2] = ["a@example.invalid", "b@example.invalid"];
const AGY_TOKENS: [&str; 2] = ["ya29.synthetic-model-a", "ya29.synthetic-model-b"];
/// Every saved sign-in has this length, so that one can replace
/// another with the file's size and write time kept.
const LENGTH: usize = 720;
const SEEDS: u64 = 160;
/// Runs at a time: each waits for its worker much of the time.
const TOGETHER: u64 = 8;
const STEPS: usize = 48;
const CURSOR_VALID: u64 = 4_000_000_000;
const GROK_SCOPE: &str = "https://auth.x.ai::b1a00492-073a-47ea-816f-4c329264a828";

/// A provider whose reader the model runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Antigravity,
    Cursor,
    Grok,
}

impl Route {
    /// The route of every provider asked with a home's saved sign-in.
    fn all() -> Vec<Self> {
        Provider::ALL
            .into_iter()
            .filter_map(|provider| {
                let route = match provider {
                    Provider::Claude | Provider::Codex => None,
                    Provider::Antigravity => Some(Self::Antigravity),
                    Provider::Cursor => Some(Self::Cursor),
                    Provider::Grok => Some(Self::Grok),
                };
                assert_eq!(
                    route.is_some(),
                    provider.spec().executable.is_none(),
                    "{provider:?}"
                );
                route
            })
            .collect()
    }

    /// The account `who`'s sign-in names.
    fn account(self, who: usize) -> Account {
        match self {
            Self::Antigravity | Self::Cursor => Account::of(Some(NAMES[who])),
            Self::Grok => crate::grok_sign_in::tests::account(NAMES[who]),
        }
    }

    /// The access token of `who`'s sign-in.
    fn token(self, who: usize, valid: bool) -> String {
        match self {
            Self::Antigravity => AGY_TOKENS[who].into(),
            // Its saved expiry says whether it is valid.
            Self::Grok => crate::grok_sign_in::tests::token_of(NAMES[who], CURSOR_VALID),
            Self::Cursor => crate::cursor_sign_in::tests::token_of(
                NAMES[who],
                if valid { CURSOR_VALID } else { 1 },
            ),
        }
    }

    fn content(self, file: File) -> Option<String> {
        let json = match (self, file) {
            (_, File::Absent) => return None,
            (_, File::Damaged) => return Some("x".repeat(LENGTH)),
            (Self::Antigravity, File::Unnamed) => format!(
                r#"{{"token":{{"access_token":"ya29.synthetic-model-u","expiry":"{VALID}"}},"auth_method":"consumer","pad":""#
            ),
            (Self::Antigravity, File::DamagedOf { who }) => format!(
                r#"{{"token":{{"access_token":"{}","expiry":"some day"}},"auth_method":"consumer","id_token_email":"{}","pad":""#,
                AGY_TOKENS[who], NAMES[who]
            ),
            (Self::Antigravity, File::Named { who, valid }) => format!(
                r#"{{"token":{{"access_token":"{}","expiry":"{}"}},"auth_method":"consumer","id_token_email":"{}","pad":""#,
                AGY_TOKENS[who],
                if valid { VALID } else { EXPIRED },
                NAMES[who]
            ),
            (Self::Cursor, File::Unnamed) => format!(
                r#"{{"accessToken":"{}","pad":""#,
                crate::cursor_sign_in::tests::jwt(&format!(r#"{{"exp":{CURSOR_VALID}}}"#))
            ),
            (Self::Cursor, File::DamagedOf { who }) => format!(
                r#"{{"accessToken":"{}","refreshToken":"synthetic-model-refresh","pad":""#,
                crate::cursor_sign_in::tests::jwt(&format!(r#"{{"sub":"{}"}}"#, NAMES[who]))
            ),
            (Self::Cursor, File::Named { who, valid }) => format!(
                r#"{{"accessToken":"{}","refreshToken":"synthetic-model-refresh","pad":""#,
                self.token(who, valid)
            ),
            // Padded inside the login: another key beside it would
            // be another login.
            (Self::Grok, File::Unnamed) => format!(
                r#"{{"{GROK_SCOPE}":{{"key":"{}","expires_at":"{VALID}","auth_mode":"oidc","pad":""#,
                crate::token_usage::tests::jwt(&format!(r#"{{"exp":{CURSOR_VALID}}}"#))
            ),
            (Self::Grok, File::DamagedOf { who }) => format!(
                r#"{{"{GROK_SCOPE}":{{"key":"{}","expires_at":"some day","auth_mode":"oidc","user_id":"{}","principal_type":"User","principal_id":"{}","team_id":"synthetic-team","pad":""#,
                self.token(who, true),
                NAMES[who],
                NAMES[who]
            ),
            (Self::Grok, File::Named { who, valid }) => format!(
                r#"{{"{GROK_SCOPE}":{{"key":"{}","expires_at":"{}","auth_mode":"oidc","user_id":"{}","principal_type":"User","principal_id":"{}","team_id":"synthetic-team","pad":""#,
                self.token(who, valid),
                if valid { VALID } else { EXPIRED },
                NAMES[who],
                NAMES[who]
            ),
        };
        let close = if self == Self::Grok { "\"}}" } else { "\"}" };
        Some(format!(
            "{json}{}{close}",
            "p".repeat(LENGTH - json.len() - close.len())
        ))
    }

    /// The `n`th answer, whose first window reports a share of the
    /// plan that no other answer does, and that share.
    fn answer(self, n: usize) -> (f64, Vec<u8>) {
        let remaining = (n + 1) as f64 / 1024.0;
        let used = (1.0 - remaining) * 100.0;
        let answer = match self {
            Self::Antigravity => format!(
                r#"{{"buckets":[{{"bucketId":"gemini-5h","window":"5h","remainingFraction":{remaining}}}]}}"#
            ),
            Self::Cursor => format!(r#"{{"planUsage":{{"totalPercentUsed":{used}}}}}"#),
            Self::Grok => format!(r#"{{"config":{{"creditUsagePercent":{used}}}}}"#),
        };
        (used, answer.into_bytes())
    }

    fn words(self) -> &'static Words {
        match self {
            Self::Antigravity => &AGY_WORDS,
            Self::Cursor => &crate::cursor_usage::WORDS,
            Self::Grok => &crate::grok_usage::WORDS,
        }
    }

    /// A service for one home of the provider, whose reader asks
    /// through `transport` and runs `hook` before it reads the
    /// sign-in, and the path of the sign-in file.
    fn service(
        self,
        root: &Path,
        transport: Transport,
        hook: impl Fn(Cancel<'_>) + Send + Sync + 'static,
    ) -> (Live, PathBuf) {
        let transport = Box::new(transport);
        match self {
            Self::Antigravity => {
                let home = home(root, "antigravity");
                let path = home.path.join(crate::antigravity_sign_in::TOKEN_FILE);
                let mut service = agy_service(vec![home], scripted(vec![], false).0);
                service.sources[Provider::Antigravity] = Some(Ok(Source::Reader(
                    Reader::Antigravity(Arc::new(QuotaReader::with_hook(transport, hook))),
                )));
                (service, path)
            }
            Self::Cursor => {
                let (mut service, _) = cursor_service(root, scripted(vec![], false).0);
                let path = crate::cursor_sign_in::tests::auth_file(root);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                service.sources[Provider::Cursor] = Some(Ok(Source::Reader(Reader::Cursor(
                    Arc::new(UsageReader::with_hook(transport, hook)),
                ))));
                (service, path)
            }
            Self::Grok => {
                let (mut service, home) = grok_service(root, scripted(vec![], false).0);
                let path = home.path.join(crate::grok_sign_in::AUTH_FILE);
                service.sources[Provider::Grok] = Some(Ok(Source::Reader(Reader::Grok(Arc::new(
                    BillingReader::with_hook(transport, hook),
                )))));
                (service, path)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum File {
    Absent,
    Named {
        who: usize,
        valid: bool,
    },
    Unnamed,
    /// Names no account.
    Damaged,
    /// Names `who`'s account, but cannot be used.
    DamagedOf {
        who: usize,
    },
}

/// What a read of the sign-in finds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Found {
    Unreadable,
    Absent,
    Unnamed,
    Named { who: usize, valid: bool },
    DamagedOf { who: usize },
}

/// What a row says of the sign-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Names {
    Absent,
    Unnamed,
    Named(usize),
}

impl File {
    fn names(self) -> Option<Names> {
        match self {
            Self::Absent => Some(Names::Absent),
            Self::Named { who, .. } | Self::DamagedOf { who } => Some(Names::Named(who)),
            Self::Unnamed => Some(Names::Unnamed),
            Self::Damaged => None,
        }
    }
}

/// Where the worker waits for the test: before it reads the
/// sign-in, and with its request. Either wait ends when the worker
/// is cancelled.
#[derive(Default)]
struct Gates {
    at: Mutex<At>,
    moved: Condvar,
}

#[derive(Default)]
struct At {
    waiting: Option<Waiting>,
    release: Option<Release>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Waiting {
    Read,
    /// With the token of this account, `None` for another.
    Send(Option<usize>),
}

enum Release {
    Read,
    Answer(Result<Vec<u8>, HttpError>),
}

impl Gates {
    fn wait(&self, waiting: Waiting, cancel: Cancel<'_>) -> Option<Release> {
        let mut at = self.at.lock().unwrap();
        at.waiting = Some(waiting);
        self.moved.notify_all();
        let began = Instant::now();
        loop {
            let release = at.release.take();
            let cancelled = cancel.iter().any(|flag| flag.load(Ordering::Relaxed));
            if release.is_some() || cancelled || began.elapsed() > LINGER {
                at.waiting = None;
                self.moved.notify_all();
                return release;
            }
            at = self
                .moved
                .wait_timeout(at, Duration::from_millis(5))
                .unwrap()
                .0;
        }
    }

    fn release(&self, release: Release) {
        let mut at = self.at.lock().unwrap();
        assert!(at.waiting.is_some(), "a release for a worker at no gate");
        at.release = Some(release);
        self.moved.notify_all();
    }

    fn waiting(&self) -> Option<Waiting> {
        let at = self.at.lock().unwrap();
        at.release.is_none().then_some(at.waiting).flatten()
    }
}

struct Transport {
    gates: Arc<Gates>,
    route: Route,
}

impl crate::http::Transport for Transport {
    fn send(
        &self,
        request: Request,
        cancel: Cancel<'_>,
    ) -> Result<crate::http::Response, HttpError> {
        let who = (0..NAMES.len()).position(|who| request.bearer.is(&self.route.token(who, true)));
        match self.gates.wait(Waiting::Send(who), cancel) {
            Some(Release::Answer(answer)) => answer.map(Into::into),
            Some(Release::Read) | None => Err(HttpError::Cancelled),
        }
    }
}

/// One attempt, in the order they started.
#[derive(Default)]
struct Try {
    /// The account of the sign-in the check saw when it started.
    asked_for: Option<Account>,
    /// What it read, at which step.
    read: Option<(Found, usize)>,
    /// What it read again once its answer came, at which step.
    confirmed: Option<(Found, usize)>,
    finished: bool,
    /// Cancelled because a check saw another sign-in.
    void: bool,
}

struct Model {
    file: File,
    locked: Option<Unreadable>,
    /// The step of the latest write or removal of the file that its
    /// stamp shows, and the file it left.
    changed_at: usize,
    shown: File,
    /// The step of the latest poll whose check could read the file.
    checked_at: usize,
    mtimes: u64,
    tries: Vec<Try>,
    /// The share each answer reports, and the attempt it went to.
    answers: Vec<(f64, usize)>,
    running: Option<(ThreadId, usize)>,
    log: Vec<String>,
    /// Polls whose row was live, which a model that exercises the
    /// rule has.
    live: usize,
}

impl Model {
    fn found(&self) -> Found {
        match self.file {
            _ if self.locked.is_some() => Found::Unreadable,
            File::Absent => Found::Absent,
            File::Named { who, valid } => Found::Named { who, valid },
            File::Unnamed => Found::Unnamed,
            File::Damaged => Found::Unreadable,
            File::DamagedOf { who } => Found::DamagedOf { who },
        }
    }

    /// The newest attempt that finished for the sign-in seen.
    fn newest(&self) -> Option<usize> {
        (0..self.tries.len())
            .rev()
            .find(|&i| self.tries[i].finished && !self.tries[i].void)
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

#[derive(Debug)]
enum Event {
    /// `hidden`: behind a stamp that does not show the change.
    Write {
        file: File,
        keep_time: bool,
        hidden: bool,
    },
    Remove,
    Lock,
    Unlock,
    Poll {
        advance: u64,
        force: bool,
    },
    Read,
    Answer(u8),
}

fn locks_work() -> bool {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("probe");
    fs::write(&path, "probe").unwrap();
    let lock = Unreadable::new(&path);
    let works = fs::read(&path).is_err();
    drop(lock);
    works
}

/// Wait until the worker waits at a gate or has ended, and note
/// when it has ended. A cancelled worker leaves its gate by itself,
/// so it is waited for until it has ended: a release sent to it as
/// it leaves would reach no gate.
fn sync(service: &Live, gates: &Gates, model: &mut Model) {
    let began = Instant::now();
    loop {
        let (ended, cancelled) = service.slots[0]
            .task
            .as_ref()
            .map_or((true, false), |task| {
                (
                    task.worker.is_finished(),
                    task.cancel.load(Ordering::Relaxed),
                )
            });
        {
            let at = gates.at.lock().unwrap();
            if at.release.is_none() && (ended || at.waiting.is_some() && !cancelled) {
                break;
            }
        }
        assert!(
            began.elapsed() < HANG,
            "the worker did not move:\n{}",
            model.log.join("\n")
        );
        thread::sleep(Duration::from_millis(1));
    }
    if let (Some(task), Some((_, index))) = (&service.slots[0].task, model.running)
        && task.worker.is_finished()
    {
        model.tries[index].finished = true;
    }
}

/// The polls of the run whose row was live.
fn run(route: Route, seed: u64, locks: bool) -> usize {
    let temp = TempDir::new().unwrap();
    let gates = Arc::new(Gates::default());
    let hook = Arc::clone(&gates);
    let transport = Transport {
        gates: Arc::clone(&gates),
        route,
    };
    let (mut service, path) = route.service(temp.path(), transport, move |cancel| {
        hook.wait(Waiting::Read, cancel);
    });
    let mut model = Model {
        file: File::Absent,
        locked: None,
        changed_at: 0,
        shown: File::Absent,
        checked_at: 0,
        mtimes: 0,
        tries: Vec::new(),
        answers: Vec::new(),
        running: None,
        log: Vec::new(),
        live: 0,
    };
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut at_ms = 1000;
    for step in 1..=STEPS {
        // Weighted toward what makes a reading and then disturbs it.
        let waiting = gates.waiting();
        let mut events: Vec<(usize, Event)> = vec![(
            4,
            Event::Poll {
                advance: [0, CADENCE_MS, 3 * CADENCE_MS, 10 * CADENCE_MS][rng.below(4)],
                force: rng.below(3) == 0,
            },
        )];
        if model.locked.is_none() {
            let file = [
                File::Named {
                    who: 0,
                    valid: true,
                },
                File::Named {
                    who: 0,
                    valid: true,
                },
                File::Named {
                    who: 1,
                    valid: true,
                },
                File::Named {
                    who: 1,
                    valid: true,
                },
                File::Named {
                    who: rng.below(2),
                    valid: false,
                },
                File::Unnamed,
                File::Damaged,
                File::DamagedOf { who: rng.below(2) },
            ][rng.below(8)];
            let keep_time = model.file != File::Absent && rng.below(2) == 0;
            // A stamp can hide a rewrite, never a file appearing.
            let hidden = model.file != File::Absent && rng.below(3) == 0;
            events.push((
                3,
                Event::Write {
                    file,
                    keep_time,
                    hidden,
                },
            ));
            if model.file != File::Absent {
                events.push((1, Event::Remove));
                if locks {
                    let lock = if waiting == Some(Waiting::Read) { 3 } else { 1 };
                    events.push((lock, Event::Lock));
                }
            }
        } else {
            events.push((3, Event::Unlock));
        }
        match waiting {
            Some(Waiting::Read) => events.push((4, Event::Read)),
            Some(Waiting::Send(_)) => {
                events.push((4, Event::Answer([0, 0, 0, 0, 1, 2][rng.below(6)])))
            }
            None => {}
        }
        let mut pick = rng.below(events.iter().map(|(weight, _)| weight).sum());
        let index = events
            .iter()
            .position(|(weight, _)| {
                let here = pick < *weight;
                pick = pick.saturating_sub(*weight);
                here
            })
            .unwrap();
        let (_, event) = events.swap_remove(index);
        model.log.push(format!("{step}: {event:?}"));
        match event {
            // A write in place gets a write time of its own, so that
            // a stamp hides a change only when the event says so.
            Event::Write {
                file,
                keep_time,
                hidden,
            } => {
                if hidden {
                    crate::account_usage::tests::hide_changes(&path);
                } else {
                    crate::account_usage::tests::show_changes(&path);
                }
                let content = route.content(file).unwrap();
                if keep_time {
                    crate::sign_in::tests::replace_keeping_time(&path, &content, true);
                } else {
                    model.mtimes += 1;
                    fs::write(&path, content).unwrap();
                    fs::File::options()
                        .write(true)
                        .open(&path)
                        .unwrap()
                        .set_modified(
                            std::time::SystemTime::UNIX_EPOCH
                                + Duration::from_secs(1_700_000_000 + model.mtimes),
                        )
                        .unwrap();
                }
                model.file = file;
                // A stamp hidden after a change it showed, before a
                // check saw that change, still shows it: the next
                // check reads the file as it is then.
                if !hidden || model.changed_at > model.checked_at {
                    model.changed_at = step;
                    model.shown = file;
                }
            }
            Event::Remove => {
                crate::account_usage::tests::show_changes(&path);
                fs::remove_file(&path).unwrap();
                model.file = File::Absent;
                model.changed_at = step;
                model.shown = File::Absent;
            }
            Event::Lock => model.locked = Some(Unreadable::new(&path)),
            Event::Unlock => model.locked = None,
            Event::Read => {
                let (_, index) = model.running.unwrap();
                let found = Some((model.found(), step));
                // The second read of an attempt is the one after its answer.
                let attempt = &mut model.tries[index];
                if attempt.read.is_none() {
                    attempt.read = found;
                } else {
                    attempt.confirmed = found;
                }
                gates.release(Release::Read);
            }
            Event::Answer(kind) => {
                let (_, index) = model.running.unwrap();
                let answer = match kind {
                    0 => {
                        let (used, answer) = route.answer(model.answers.len());
                        model.answers.push((used, index));
                        Ok(answer)
                    }
                    1 => Err(HttpError::status(500)),
                    _ => Err(HttpError::TimedOut),
                };
                gates.release(Release::Answer(answer));
            }
            Event::Poll { advance, force } => {
                at_ms += advance;
                let row = service.poll(at_ms, force, &[]).remove(0);
                let seen = service.slots[0].seen.map(|seen| seen.account);
                check(route, &model, &row, seen, seed, step);
                if model.locked.is_none() {
                    model.checked_at = step;
                }
                model.live += usize::from(row.status.live);
                if let Some(task) = &service.slots[0].task {
                    let id = task.worker.thread().id();
                    if model.running.is_none_or(|(running, _)| running != id) {
                        model.tries.push(Try {
                            asked_for: seen,
                            ..Try::default()
                        });
                        model.running = Some((id, model.tries.len() - 1));
                    }
                    if task.cancel.load(Ordering::Relaxed) {
                        let (_, index) = model.running.unwrap();
                        model.tries[index].void = true;
                    }
                }
            }
        }
        sync(&service, &gates, &mut model);
        // A token goes only with a request for the account whose
        // sign-in the check saw.
        if let Some(Waiting::Send(who)) = gates.waiting() {
            let (_, index) = model.running.unwrap();
            let token_of = who.map(|who| route.account(who));
            assert!(
                token_of.is_some() && token_of == model.tries[index].asked_for,
                "{route:?} seed {seed}, step {step}: a request with the token of {who:?} for {:?}
events:
{}",
                model.tries[index].asked_for,
                model.log.join(
                    "
"
                )
            );
        }
    }
    service.shutdown();
    crate::account_usage::tests::show_changes(&path);
    model.live
}

/// The rule, after every poll, in what a user sees of the row, which
/// names the sign-in of `seen`.
fn check(
    route: Route,
    model: &Model,
    row: &AccountUsage,
    seen: Option<Account>,
    seed: u64,
    step: usize,
) {
    macro_rules! fail {
        ($($why:tt)*) => {
            panic!(
                "{route:?} seed {seed}, step {step}: {}\n{row:?}\nevents:\n{}",
                format!($($why)*),
                model.log.join("\n")
            )
        };
    }
    let shown = row.windows.first().map(|window| {
        model
            .answers
            .iter()
            .find(|(used, _)| *used == window.used_percent)
            .map(|(_, index)| *index)
            .unwrap_or_else(|| fail!("a reading that no answer gave"))
    });
    // A reading shown is one asked with a usable sign-in of its
    // account, and that still was one once the answer came: a
    // change the stamp does not show is not seen by a check.
    let named = shown.map(|index| {
        let attempt = &model.tries[index];
        match (attempt.read, attempt.confirmed) {
            (
                Some((Found::Named { who, valid: true }, _)),
                Some((
                    Found::Named {
                        who: again,
                        valid: true,
                    },
                    at,
                )),
            ) if again == who => (who, at),
            other => fail!("a reading asked with a sign-in read as {other:?}"),
        }
    });
    // It is the reading of the account the row names, live or cached.
    if let Some((who, _)) = named
        && seen != Some(route.account(who))
    {
        fail!("the reading of account {who} for the sign-in of {seen:?}");
    }
    // Live only with a reading, and never after a newer finished
    // attempt found a sign-in that names anything but the reading's
    // account, before its request or once its answer came. A sign-in
    // it could not read, or found expired, says nothing of whose the
    // reading is.
    if row.status.live {
        let Some(index) = shown else {
            fail!("live without a reading")
        };
        let who = named.map(|(who, _)| who);
        let names_another = |found: Option<(Found, usize)>| match found {
            Some((Found::Named { who: read, .. } | Found::DamagedOf { who: read }, _)) => {
                Some(read) != who
            }
            Some((Found::Unnamed | Found::Absent, _)) => true,
            Some((Found::Unreadable, _)) | None => false,
        };
        if let Some(newer) = (index + 1..model.tries.len()).find(|&newer| {
            let attempt = &model.tries[newer];
            attempt.finished
                && !attempt.void
                && (names_another(attempt.read) || names_another(attempt.confirmed))
        }) {
            fail!("live with attempt {index}'s reading after attempt {newer} read another sign-in");
        }
    }
    // A sign-in state shown without an error or a query out is the
    // one saved, unless the stamp has not shown its change: a check
    // sees every change the stamp shows, also one that keeps the
    // file's size and write time.
    if row.status.error.is_some() || row.status.refreshing || model.locked.is_some() {
        return;
    }
    let newest_read = model
        .newest()
        .and_then(|index| model.tries[index].read)
        .map(|(_, at)| at);
    let claim = match (
        named,
        row.status.unusable,
        row.status.unavailable.as_deref(),
    ) {
        (Some((who, at)), _, _) => Some((Names::Named(who), at)),
        (None, Some(Unusable::Unnamed), _) => newest_read.map(|at| (Names::Unnamed, at)),
        (None, _, Some(reason)) if reason == route.words().no_sign_in => {
            newest_read.map(|at| (Names::Absent, at))
        }
        _ => None,
    };
    if let (Some((claim, read_at)), Some(saved)) = (claim, model.shown.names())
        && claim != saved
        && model.changed_at > read_at
    {
        fail!(
            "shows {claim:?}, read at step {read_at}, for a sign-in saved as {saved:?} at step {}",
            model.changed_at
        );
    }
}

#[test]
fn random_sign_in_changes_never_leave_a_row_live_for_another_attempt_or_account() {
    let locks = locks_work();
    for route in Route::all() {
        let some = move |first| {
            let seeds = (first..=SEEDS).step_by(TOGETHER as usize);
            seeds.map(|seed| run(route, seed, locks)).sum::<usize>()
        };
        let live: usize = thread::scope(|scope| {
            let parts = (1..=TOGETHER).map(|first| scope.spawn(move || some(first)));
            let parts: Vec<_> = parts.collect();
            parts.into_iter().map(|part| part.join().unwrap()).sum()
        });
        assert!(live > 0, "{route:?}: no row was ever live");
    }
}
