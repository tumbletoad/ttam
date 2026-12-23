//! Live usage as a poll meets it, asked of stand-ins for the providers' programs
//! and usage services.

use super::attempt::{JITTER_MAX, REFUSED_WAIT, Refusal};
use super::child::{
    CACHED_BEFORE, CANCELLED, CODEX_OUTPUT, HOME_NOT_THERE, NOT_STARTED, STDERR_BYTES, query,
};
use super::exchange::{CLAUDE_LIVE_SOURCE, Exchange, ResponseResult, Step, codex_reading};
use super::process::{ProcessTree, exit};
use super::program::{AGY_ELSEWHERE, found_only, resolve_candidate};
use super::route::{ChildMode, Mode, RENEWAL_WAIT_MAX, RenewalHeld};
use super::slot::{IDLE_CADENCE_MS, STALE_NOTE};
use super::state::{
    BACKOFF_MAX_MS, Ended, SIGN_IN_CHANGED, SIGNED_OUT_CONTRADICTED, SIGNED_OUT_UNREAD, State,
    UNAVAILABLE_RECHECK_MS,
};
use super::*;
use crate::account_usage::SAVED_SOURCE;
use crate::antigravity_usage::WORDS as AGY_WORDS;
use crate::claude_usage::tests::Service;
use crate::http::{Cancel, HttpError, Request, Transport};
use crate::model::{LIVE_FOR, Origin, ResetCredits, UsageWindow, WindowKind};
use crate::sign_in::{ClaudeConfigDir, Generation, SignIn, Unknown};
use crate::token_usage::TurnedAway;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{atomic::AtomicU64, mpsc};
use tempfile::TempDir;

/// A wall clock of the calling test's own, `$base` plus the steady time
/// of the service's latest poll, once the test hands the cell it gives
/// to [`Live::moves`]: both clocks move together, as in TTAM.
macro_rules! moving {
    ($base:path) => {{
        static AT: AtomicU64 = AtomicU64::new(0);
        fn wall() -> u64 {
            $base() + AT.load(Ordering::SeqCst)
        }
        (wall as fn() -> u64, &AT)
    }};
}

mod antigravity;
mod attempts;
mod child;
mod claude;
mod cursor;
mod exchange;
mod grok;
mod model;
mod one_meaning;
mod process;
mod refusals;
mod rollouts;
mod schedule;
mod sign_ins;

pub(crate) fn home(root: &Path, label: &str) -> Home {
    let path = root.join(label);
    fs::create_dir_all(&path).unwrap();
    Home {
        path,
        label: label.into(),
        origin: crate::model::Origin::Named,
    }
}

/// Sign a Codex home in to the synthetic account `id`.
pub(crate) fn sign_in(home: &Path, id: &str) {
    crate::providers::rewrite(
        &home.join("auth.json"),
        &format!(
            r#"{{"auth_mode":"chatgpt","tokens":{{"access_token":"PRIVATE TOKEN","account_id":"{id}"}}}}"#
        ),
    );
}

/// How long a Claude reading is fresh, in milliseconds.
const FRESH_MS: u64 = LIVE_FOR.as_millis() as u64;

/// `ms` after a moment shared by every test, on the steady clock.
fn at(ms: u64) -> Instant {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *START.get_or_init(Instant::now) + Duration::from_millis(ms)
}

fn not_cancelled() -> [Arc<AtomicBool>; 1] {
    [Arc::new(AtomicBool::new(false))]
}

/// A service with the sign-in owner it is polled with, and how its polls
/// admit queries: as the live view does, unless a test says otherwise.
struct Live {
    service: LiveUsageService,
    sign_ins: SignIns,
    admission: Admission,
    /// The wall clock the service's answers are dated by, at which each
    /// pass shows its readings, as a pass in TTAM does: now, unless a
    /// test says otherwise.
    wall: fn() -> u64,
    /// How much later than `wall` each pass shows its readings: a pass
    /// that waited that long after the answers it shows.
    late: u64,
    /// Where `wall` takes the steady time of the latest poll from, when
    /// it moves with it (see `moving!`).
    moves: Option<&'static AtomicU64>,
    /// The homes each poll is told a session works in. `None`: every
    /// home, so that each is asked every minute.
    working: Option<Working>,
}

impl Live {
    fn new(service: LiveUsageService) -> Self {
        Self {
            service,
            sign_ins: SignIns::new(None, None),
            admission: Admission::Queued,
            wall: now_ms,
            late: 0,
            moves: None,
            working: None,
        }
    }

    /// What each poll is told of the homes in which a session works.
    fn working(&self) -> Working {
        self.working.clone().unwrap_or_else(|| {
            self.service
                .slots
                .iter()
                .map(|slot| (slot.provider, slot.home.id(slot.provider)))
                .collect()
        })
    }

    /// [`LiveUsageService::poll`] with the passive readings that show
    /// `passive`, at `at_ms` on the steady clock, each reading it hands on
    /// shown at `at_ms` (see [`Self::wall`]). `force` starts every query.
    fn poll(&mut self, at_ms: u64, force: bool, passive: &[AccountUsage]) -> Vec<AccountUsage> {
        let starts = if force { Starts::All } else { Starts::Due };
        self.poll_starting(at_ms, starts, passive)
    }

    /// [`Self::poll`], starting what `starts` permits.
    fn poll_starting(
        &mut self,
        at_ms: u64,
        starts: Starts,
        passive: &[AccountUsage],
    ) -> Vec<AccountUsage> {
        self.poll_readings(at_ms, starts, &readings(passive))
    }

    /// [`Self::poll_starting`] with the passive readings `passive`.
    fn poll_readings(
        &mut self,
        at_ms: u64,
        starts: Starts,
        passive: &[AccountReading],
    ) -> Vec<AccountUsage> {
        if let Some(moves) = self.moves {
            moves.store(at_ms, Ordering::SeqCst);
        }
        let working = self.working();
        let readings = self.service.poll(
            &mut self.sign_ins,
            &mut Looks::default(),
            at(at_ms),
            starts,
            self.admission,
            passive,
            &working,
        );
        let shown = (self.wall)() + self.late;
        readings.iter().map(|r| r.resolve(shown)).collect()
    }

    /// [`LiveUsageService::finish`] of a pass that starts what is due
    /// now, as [`Self::poll`] is, shown now.
    fn finish(&mut self, passive: &[AccountUsage]) -> Vec<AccountUsage> {
        let readings = self.service.finish(
            &mut self.sign_ins,
            &mut Looks::default(),
            Instant::now(),
            Starts::Due,
            &readings(passive),
        );
        let shown = (self.wall)() + self.late;
        readings.iter().map(|r| r.resolve(shown)).collect()
    }

    /// [`Self::finish`] as a one-shot pass run at `at_ms` would do it.
    fn finish_at(&mut self, at_ms: u64) -> Vec<AccountUsage> {
        let readings = self.service.finish_by(
            &mut self.sign_ins,
            &mut Looks::default(),
            at(at_ms),
            Starts::Due,
            &[],
            || at(at_ms),
        );
        let shown = (self.wall)() + self.late;
        readings.iter().map(|r| r.resolve(shown)).collect()
    }

    /// The rows of a pass at `at_ms` with the passive readings that show
    /// `passive`, that starts nothing, shown five minutes after the wall
    /// clock: once what was read by now is no longer live.
    fn stale(&mut self, at_ms: u64, passive: &[AccountUsage]) -> Vec<AccountUsage> {
        self.late = LIVE_FOR.as_millis() as u64;
        let rows = self.poll_starting(at_ms, Starts::Nothing, passive);
        self.late = 0;
        rows
    }

    /// An empty passive row of `home`, read for the sign-in there now.
    fn passive(&mut self, provider: Provider, home: &Home) -> AccountUsage {
        let mut row = empty(provider, home);
        if let SignIn::Known { generation, .. } = self.sign_ins.check(provider, home) {
            row.sign_in = Some(generation);
        }
        row
    }
}

impl std::ops::Deref for Live {
    type Target = LiveUsageService;
    fn deref(&self) -> &LiveUsageService {
        &self.service
    }
}

impl std::ops::DerefMut for Live {
    fn deref_mut(&mut self) -> &mut LiveUsageService {
        &mut self.service
    }
}

fn readings(rows: &[AccountUsage]) -> Vec<AccountReading> {
    rows.iter().cloned().map(AccountReading::from).collect()
}

/// An account-wide five-hour window at this share, as the only window.
fn used(used_percent: f64) -> Vec<UsageWindow> {
    used_at(used_percent, 1)
}

/// [`used`], observed at `at_ms`.
fn used_at(used_percent: f64, at_ms: u64) -> Vec<UsageWindow> {
    vec![UsageWindow {
        scope: None,
        kind: WindowKind::Session,
        label: None,
        used_percent,
        window_minutes: Some(300),
        resets_at_ms: None,
        limited: None,
        observed_at_ms: at_ms,
        earlier: None,
    }]
}

/// Wait until the tree a "tree" query process started in `dir` has ended.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn assert_tree_ended(dir: &Path) {
    for name in ["synthetic-tree", "synthetic-leaf"] {
        let text = fs::read_to_string(dir.join(name)).unwrap();
        let (pid, token) = text.split_once(' ').unwrap();
        let (pid, token): (u32, u64) = (pid.parse().unwrap(), token.parse().unwrap());
        wait_until(
            &format!("{name} outlived the process that started it"),
            || !runs(pid, token),
        );
    }
}

/// Whether `pid` still runs as the process `token` names. A zombie
/// waiting for its new parent to reap it has ended.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn runs(pid: u32, token: u64) -> bool {
    #[cfg(target_os = "linux")]
    if fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(") ")
            .is_some_and(|(_, rest)| rest.starts_with('Z'))
    }) {
        return false;
    }
    matches!(crate::platform::creation_token(pid), Ok(Some(t)) if t == token)
}

pub(super) fn mock_launcher(mode: &str) -> Launcher {
    Launcher {
        child: if mode.starts_with("claude") {
            Executable::Claude
        } else {
            Executable::Codex
        },
        program: std::env::current_exe().unwrap(),
        args: [
            "--exact",
            "live_usage::tests::mock_app_server",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ]
        .into_iter()
        .map(OsString::from)
        .collect(),
        mock: Some(mode.into()),
        inherit: Vec::new(),
    }
}

fn service(homes: Vec<Home>, mode: &str) -> Live {
    let homes = if mode.starts_with("claude") {
        PerProvider::claude_codex(homes, Vec::new())
    } else {
        PerProvider::claude_codex(Vec::new(), homes)
    };
    let mut service = LiveUsageService::new(None, homes, &missing_binaries());
    service.sources = PerProvider::from_fn(|_| Some(Ok(Source::Child(mock_launcher(mode)))));
    // Each mock re-executes the test binary, which on a loaded machine
    // can take seconds.
    service.timeout = HANG;
    Live::new(service)
}

/// Bounds every wait for an event: a loaded machine stays far below
/// it, so only a hang reaches it.
const HANG: Duration = Duration::from_secs(60);

/// How long a fixture holds on when nothing ends it: longer than two
/// waits of `HANG` in a row, so a test never mistakes its end for the
/// event it waits for.
const LINGER: Duration = Duration::from_secs(180);

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < HANG, "{what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Whether a mock has written its PID and is inside its initialize
/// request.
fn initializing(home: &Home) -> bool {
    fs::read_to_string(home.path.join("synthetic-calls"))
        .is_ok_and(|calls| calls.contains("initialize"))
}

fn missing_binaries() -> PerProvider<LiveQuery> {
    crate::settings::queries_with(PerProvider::claude_codex(
        Some(PathBuf::from("missing-synthetic-claude")),
        Some(PathBuf::from("missing-synthetic-codex")),
    ))
}

fn settle(service: &mut Live, at_ms: u64, passive: &[AccountUsage]) -> Vec<AccountUsage> {
    let mut rows = Vec::new();
    // Also a query cancelled for a sign-in before, which no row shows.
    wait_until("synthetic account query did not settle", || {
        rows = service.poll(at_ms, false, passive);
        service.tasks().next().is_none()
    });
    rows
}

// Re-executed only with a synthetic CODEX_HOME, through `mock_launcher`. The
// ignored entry is not a real account integration test.
#[test]
#[ignore = "synthetic child-process protocol fixture"]
fn mock_app_server() {
    let Ok(mode) = std::env::var("TTAM_TEST_USAGE_MOCK") else {
        return;
    };
    if mode == "descendant-wait" {
        thread::sleep(LINGER);
        return;
    }
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    if mode == "tree" || mode == "tree-leaf" {
        let dir = PathBuf::from(std::env::var_os("TTAM_TEST_USAGE_HOME").unwrap());
        if mode == "tree" {
            let mut leaf = Command::new(std::env::current_exe().unwrap());
            leaf.args(["--exact", "live_usage::tests::mock_app_server", "--ignored"])
                .env("TTAM_TEST_USAGE_MOCK", "tree-leaf")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            std::mem::forget(leaf.spawn().unwrap());
        }
        let pid = std::process::id();
        let token = crate::platform::creation_token(pid).unwrap().unwrap();
        let name = if mode == "tree" {
            "synthetic-tree"
        } else {
            "synthetic-leaf"
        };
        let marker = std::env::var(crate::platform::USAGE_QUERY_VARIABLE).unwrap_or_default();
        fs::write(dir.join(format!("{name}-marker")), marker).unwrap();
        let part = dir.join(format!("{name}.part"));
        fs::write(&part, format!("{pid} {token}")).unwrap();
        fs::rename(part, dir.join(name)).unwrap();
        thread::sleep(LINGER);
        return;
    }
    let root = PathBuf::from(std::env::var_os("TTAM_TEST_USAGE_HOME").unwrap());
    if mode.starts_with("claude") {
        return mock_claude(&mode, &root);
    }
    if mode.starts_with("agy") {
        return mock_agy(&mode, &root);
    }
    assert_eq!(
        std::env::var_os("CODEX_HOME").as_deref(),
        Some(root.as_os_str())
    );
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let pid = std::process::id();
        let token = crate::platform::creation_token(pid).unwrap().unwrap();
        let part = root.join("synthetic-pid.part");
        fs::write(&part, format!("{pid} {token}")).unwrap();
        fs::rename(part, root.join("synthetic-pid")).unwrap();
    }
    // The account this server signed in to as it started.
    let account = fs::read_to_string(root.join("auth.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|auth| auth["tokens"]["account_id"].as_str().map(String::from));
    let mut trace = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("synthetic-calls"))
        .unwrap();
    let mut stdout = std::io::stdout().lock();
    // libtest's progress label has no newline before a test starts.
    writeln!(stdout).unwrap();
    stdout.flush().unwrap();
    for line in BufReader::new(std::io::stdin().lock()).lines() {
        let value: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        let method = value["method"].as_str().unwrap();
        writeln!(trace, "{method}").unwrap();
        trace.flush().unwrap();
        match method {
            "initialize" => {
                if mode == "timeout" {
                    thread::sleep(LINGER);
                    return;
                }
                if mode == "huge" {
                    stdout
                        .write_all(&vec![b'x'; CODEX_OUTPUT.line + 2])
                        .unwrap();
                    stdout.flush().unwrap();
                    thread::sleep(LINGER);
                    return;
                }
                if mode == "stderr" {
                    std::io::stderr()
                        .write_all(&vec![b'x'; STDERR_BYTES + 1])
                        .unwrap();
                    thread::sleep(LINGER);
                    return;
                }
                if mode == "truncated" {
                    writeln!(stdout, "{{\"id\":0,").unwrap();
                    return;
                }
                if mode == "error" {
                    writeln!(
                        stdout,
                        "{{\"id\":0,\"error\":{{\"code\":-32001,\"message\":\"PRIVATE TOKEN\"}}}}"
                    )
                    .unwrap();
                    return;
                }
                writeln!(stdout, "{{\"id\":0,\"result\":{{\"userAgent\":\"mock\"}}}}").unwrap();
            }
            "initialized" => continue,
            "account/read" => {
                assert_eq!(value["params"]["refreshToken"], false);
                match mode.as_str() {
                    "apikey" => writeln!(
                        stdout,
                        "{{\"id\":1,\"result\":{{\"account\":{{\"type\":\"apiKey\"}}}}}}"
                    ),
                    "signed-out" => {
                        writeln!(stdout, "{{\"id\":1,\"result\":{{\"account\":null}}}}")
                    }
                    // As Codex answers when it cannot read its sign-in.
                    "reads-sign-in" if account.is_none() => {
                        writeln!(stdout, "{{\"id\":1,\"result\":{{\"account\":null}}}}")
                    }
                    "account-missing" => writeln!(stdout, "{{\"id\":1,\"result\":{{}}}}"),
                    "no-plan" => writeln!(
                        stdout,
                        "{{\"id\":1,\"result\":{{\"account\":{{\"type\":\"chatgpt\"}}}}}}"
                    ),
                    _ => writeln!(stdout, "{{\"id\":1,\"result\":{{\"account\":{{\"type\":\"chatgpt\",\"planType\":\"pro\",\"email\":\"PRIVATE EMAIL\"}}}}}}"),
                }
                .unwrap();
            }
            "account/rateLimits/read" => {
                #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                if mode == "descendant" {
                    let mut command = Command::new(std::env::current_exe().unwrap());
                    command
                        .args([
                            "--exact",
                            "live_usage::tests::mock_app_server",
                            "--ignored",
                            "--nocapture",
                        ])
                        .env("TTAM_TEST_USAGE_MOCK", "descendant-wait");
                    let child = command.spawn().unwrap();
                    let token = crate::platform::creation_token(child.id())
                        .unwrap()
                        .unwrap();
                    fs::write(
                        root.join("synthetic-descendant"),
                        format!("{} {token}", child.id()),
                    )
                    .unwrap();
                    // The service's group/job owns this fixture descendant.
                    std::mem::forget(child);
                }
                if mode == "switch" && account.as_deref() == Some("synthetic-a") {
                    // Another account signs in while this one answers.
                    sign_in(&root, "synthetic-b");
                }
                let used = if root.file_name().unwrap() == "second"
                    || account.as_deref() == Some("synthetic-b")
                {
                    71
                } else {
                    42
                };
                writeln!(stdout, "{{\"method\":\"account/chatgptAuthTokens/refresh\",\"id\":88,\"params\":{{\"PRIVATE\":\"TOKEN\"}}}}").unwrap();
                let limits = match mode.as_str() {
                    "same-name" => Some(
                        r#"{"rateLimitsByLimitId":{"codex":{"limitId":"codex","primary":{"usedPercent":5,"windowDurationMins":300}},"codex_a":{"limitId":"codex_a","limitName":"Synthetic","primary":{"usedPercent":30,"windowDurationMins":300}},"codex_b":{"limitId":"codex_b","limitName":"Synthetic","secondary":{"usedPercent":60,"windowDurationMins":10080}}}}"#,
                    ),
                    "no-plan" => {
                        Some(r#"{"rateLimits":{"limitId":"codex","primary":{"usedPercent":12}}}"#)
                    }
                    _ => None,
                };
                if let Some(limits) = limits {
                    writeln!(stdout, "{{\"id\":2,\"result\":{limits}}}").unwrap();
                    stdout.flush().unwrap();
                    thread::sleep(LINGER);
                    return;
                }
                writeln!(stdout, "{{\"id\":2,\"result\":{{\"rateLimitsByLimitId\":{{\"codex\":{{\"limitId\":\"codex\",\"planType\":\"pro\",\"primary\":{{\"usedPercent\":{used},\"windowDurationMins\":300,\"resetsAt\":2000000000}},\"secondary\":null,\"credits\":{{\"hasCredits\":true,\"unlimited\":false,\"balance\":\"1200\"}},\"rateLimitReachedType\":\"weekly\"}},\"codex_synthetic\":{{\"limitId\":\"codex_synthetic\",\"limitName\":\"Synthetic bucket\",\"primary\":{{\"usedPercent\":12,\"windowDurationMins\":null}},\"secondary\":{{\"usedPercent\":30,\"windowDurationMins\":10080,\"resetsAt\":2000000000}},\"futureField\":{{\"PRIVATE\":\"TOKEN\"}}}},\"broken\":7}}}}}}").unwrap();
                stdout.flush().unwrap();
                // Keep the process and pipes alive: success must clean up.
                thread::sleep(LINGER);
                return;
            }
            _ => panic!("forbidden account fixture method"),
        }
        stdout.flush().unwrap();
    }
}

/// Stands in for `claude --print` in stream-json mode. Anything but the
/// two control requests fails the fixture.
fn mock_claude(mode: &str, root: &Path) {
    let mut trace = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("synthetic-calls"))
        .unwrap();
    fs::write(
        root.join("synthetic-config-dir"),
        std::env::var("CLAUDE_CONFIG_DIR").unwrap_or_else(|_| "unset".into()),
    )
    .unwrap();
    for key in ["ANTHROPIC_API_KEY", "CLAUDECODE"] {
        assert!(std::env::var_os(key).is_none(), "{key} was inherited");
    }
    fs::write(
        root.join("synthetic-marker"),
        std::env::var(crate::platform::USAGE_QUERY_VARIABLE).unwrap_or_default(),
    )
    .unwrap();
    let received: Vec<String> = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| SENTINELS.iter().any(|sent| sent.eq_ignore_ascii_case(name)))
        .collect();
    fs::write(root.join("synthetic-received"), received.join("\n")).unwrap();
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout).unwrap();
    for line in BufReader::new(std::io::stdin().lock()).lines() {
        let value: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        assert_eq!(
            value["type"], "control_request",
            "a model turn was requested"
        );
        let subtype = value["request"]["subtype"].as_str().unwrap();
        writeln!(trace, "{subtype}").unwrap();
        trace.flush().unwrap();
        let id = value["request_id"].as_str().unwrap();
        let reply = |stdout: &mut std::io::StdoutLock, body: &str| {
            writeln!(stdout, "{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\"request_id\":\"{id}\",\"response\":{body}}}}}").unwrap();
            stdout.flush().unwrap();
        };
        match subtype {
            "initialize" => {
                writeln!(
                    stdout,
                    "{{\"type\":\"system\",\"subtype\":\"init\",\"note\":\"PRIVATE CONTENT\"}}"
                )
                .unwrap();
                // A reply to some other request must not advance the query.
                writeln!(stdout, "{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\"request_id\":\"usage\",\"response\":{{\"rate_limits\":{{\"seven_day\":{{\"utilization\":99}}}}}}}}}}").unwrap();
                let provider = if mode == "claude-api-key" {
                    "anthropicApiKey"
                } else {
                    "firstParty"
                };
                reply(
                    &mut stdout,
                    &format!(
                        "{{\"commands\":[\"PRIVATE CONTENT\"],\"account\":{{\"email\":\"PRIVATE EMAIL\",\"organization\":\"PRIVATE ORG\",\"subscriptionType\":\"Claude Max\",\"apiProvider\":\"{provider}\"}}}}"
                    ),
                );
            }
            "get_usage" => {
                assert_eq!(value["request"]["skip_behaviors"], true);
                match mode {
                    "claude-rejected" => {
                        writeln!(stdout, "{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"error\",\"request_id\":\"{id}\",\"error\":\"PRIVATE TOKEN\"}}}}").unwrap();
                        stdout.flush().unwrap();
                    }
                    "claude-unavailable" => reply(
                        &mut stdout,
                        "{\"rate_limits_available\":false,\"rate_limits\":null}",
                    ),
                    "claude-empty" => reply(
                        &mut stdout,
                        "{\"rate_limits_available\":true,\"rate_limits\":{\"five_hour\":null,\"seven_day\":null}}",
                    ),
                    _ => reply(
                        &mut stdout,
                        "{\"session\":{\"secret\":\"PRIVATE TOKEN\"},\"subscription_type\":\"max\",\"rate_limits_available\":true,\"rate_limits\":{\"five_hour\":null,\"seven_day\":{\"utilization\":37,\"resets_at\":\"2033-05-18T03:33:20.5+00:00\",\"locked_reason\":null},\"seven_day_opus\":null,\"limits\":[{\"kind\":\"weekly_scoped\",\"group\":\"weekly\",\"percent\":91,\"resets_at\":\"2033-05-18T03:33:20Z\",\"scope\":{\"model\":{\"id\":null,\"display_name\":\"Synthetic\"},\"surface\":null},\"is_active\":false}],\"model_scoped\":[{\"display_name\":\"Synthetic\",\"utilization\":90},{\"display_name\":\"Second\",\"utilization\":4}],\"extra_usage\":{\"is_enabled\":false,\"monthly_limit\":null,\"daily\":null},\"spend\":{\"enabled\":false}}}",
                    ),
                }
                if mode == "claude-lingers" {
                    // Ignores its closed input: cleanup must still end it.
                    thread::sleep(LINGER);
                }
            }
            _ => panic!("forbidden usage fixture request"),
        }
    }
    // Input closed after a completed query: a normal exit, as Claude Code
    // makes to save its own state.
    // The reading it fetched, as Claude Code saves it, or one from an
    // hour before that it found in the file and answered from.
    let fetched_ms = match mode {
        "claude-fetches" => Some(now_ms()),
        "claude-finds-old" => Some(now_ms() - 60 * 60 * 1000),
        _ => None,
    };
    if let Some(fetched_ms) = fetched_ms {
        let file = root.join(".claude.json");
        let mut saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        saved["cachedUsageUtilization"] = serde_json::json!({
            "accountUuid": saved["oauthAccount"]["accountUuid"].clone(),
            "fetchedAtMs": fetched_ms,
            "utilization": {"seven_day": {"utilization": 61}},
        });
        fs::write(&file, saved.to_string()).unwrap();
    }
    fs::write(root.join("synthetic-exit"), "clean").unwrap();
}

/// Variables a test hands the query's Claude Code: of the sign-in
/// families, in the cases Windows finds them under, and the last of
/// none. The mock records each it receives, in any case.
const SENTINELS: [&str; 9] = [
    "ANTHROPIC_API_KEY",
    "Anthropic_Base_Url",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "CLAUDE_CODE_CUSTOM_OAUTH_URL",
    "CLAUDE_CODE_HOST_OWNED_CONFIG_DIR",
    "ANTHROPIC_PROFILE",
    "TTAM_TEST_UNRELATED_PROXY",
];

/// Keeps a file from being read, its length and write time unchanged, as
/// a writer's lock on Windows does.
struct Unreadable {
    #[cfg(windows)]
    _lock: fs::File,
    #[cfg(unix)]
    path: PathBuf,
}

impl Unreadable {
    fn new(path: &Path) -> Self {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let lock = fs::OpenOptions::new().read(true).share_mode(0).open(path);
            Self {
                _lock: lock.unwrap(),
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
            Self { path: path.into() }
        }
    }
}

#[cfg(unix)]
impl Drop for Unreadable {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
    }
}

const OTHER_ORGANIZATION: &str = "00000000-0000-4000-8000-00000000c0a1";

/// Whether a pass at `at_ms`, that starts what is due, starts a query.
fn asks(service: &mut Live, at_ms: u64, passive: &[AccountReading]) -> bool {
    service.poll_readings(at_ms, Starts::Due, passive)[0]
        .status
        .refreshing
}

/// Answers each request with the next scripted answer, counts the
/// requests, and can hold a request until one of its cancel flags is set.
struct Google {
    answers: std::sync::Mutex<std::collections::VecDeque<Result<Vec<u8>, HttpError>>>,
    asked: Arc<std::sync::atomic::AtomicUsize>,
    hold: bool,
}

impl Transport for Google {
    fn send(&self, _: Request, cancel: Cancel<'_>) -> Result<crate::http::Response, HttpError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if self.hold {
            let began = Instant::now();
            while began.elapsed() < LINGER {
                if cancel.iter().any(|flag| flag.load(Ordering::Relaxed)) {
                    return Err(HttpError::Cancelled);
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        self.answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Err(HttpError::Connection))
            .map(Into::into)
    }
}

/// Two families in the shape Google answered on 2026-11-22.
const SUMMARY: &str = r#"{"groups":[
    {"displayName":"Gemini Models","buckets":[
        {"bucketId":"gemini-5h","window":"5h","resetTime":"2999-01-01T05:00:00Z","remainingFraction":0.75},
        {"bucketId":"gemini-weekly","window":"weekly","resetTime":"2999-01-07T00:00:00Z","remainingFraction":0.5}]},
    {"displayName":"Claude and GPT models","buckets":[
        {"bucketId":"3p-weekly","window":"weekly","remainingFraction":1}]}]}"#;
const VALID: &str = "2999-01-01T00:00:00Z";
const EXPIRED: &str = "2001-01-01T00:00:00Z";

/// A sign-in of an Antigravity profile home, as the CLI writes it.
fn agy_json(token: &str, email: &str, expiry: &str) -> String {
    format!(
        r#"{{"token":{{"access_token":"{token}","refresh_token":"1//synthetic-refresh","expiry":"{expiry}"}},"auth_method":"consumer","id_token_email":"{email}"}}"#
    )
}

/// Save a sign-in in an Antigravity profile home, as the CLI writes it.
fn agy_sign_in(home: &Path, token: &str, email: &str, expiry: &str) {
    fs::write(
        home.join(crate::antigravity_sign_in::TOKEN_FILE),
        agy_json(token, email, expiry),
    )
    .unwrap();
}

/// Answers as `google` does, and as it answers its first request saves
/// `then` over the sign-in at `path`, with the file's size and write
/// time kept: another account signs in after the query read the one
/// before. `hidden`: behind a stamp that does not show the change.
struct ReplacedOnSend {
    path: PathBuf,
    then: std::sync::Mutex<Option<String>>,
    moved: bool,
    hidden: bool,
    google: Google,
}

impl Transport for ReplacedOnSend {
    fn send(
        &self,
        request: Request,
        cancel: Cancel<'_>,
    ) -> Result<crate::http::Response, HttpError> {
        if let Some(then) = self.then.lock().unwrap().take() {
            assert_eq!(fs::metadata(&self.path).unwrap().len(), then.len() as u64);
            if self.hidden {
                crate::account_usage::tests::hide_changes(&self.path);
            }
            crate::sign_in::tests::replace_keeping_time(&self.path, &then, self.moved);
        }
        self.google.send(request, cancel)
    }
}

/// A service for `homes` of Antigravity alone, asking through `google`.
fn agy_service(homes: Vec<Home>, google: impl Transport + 'static) -> Live {
    let mut service = Live::new(LiveUsageService::new(
        None,
        PerProvider::from_fn(|p| {
            if p == Provider::Antigravity {
                homes.clone()
            } else {
                Vec::new()
            }
        }),
        &PerProvider::default(),
    ));
    service.sources[Provider::Antigravity] = Some(Ok(Source::Reader(Reader::Antigravity(
        Arc::new(QuotaReader::with_transport(Box::new(google))),
    ))));
    service
}

fn scripted(
    answers: Vec<Result<Vec<u8>, HttpError>>,
    hold: bool,
) -> (Google, Arc<std::sync::atomic::AtomicUsize>) {
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let google = Google {
        answers: std::sync::Mutex::new(answers.into()),
        asked: asked.clone(),
        hold,
    };
    (google, asked)
}

fn summary() -> Result<Vec<u8>, HttpError> {
    Ok(SUMMARY.as_bytes().to_vec())
}

fn scopes(row: &AccountUsage) -> Vec<(&str, WindowKind, f64)> {
    row.windows
        .iter()
        .map(|w| (w.scope.as_deref().unwrap_or(""), w.kind, w.used_percent))
        .collect()
}

// The renewal of the default home's sign-in by `agy models`, with a test
// binary standing in for `agy` and a file for the Credential Manager.

const AGY_EMAIL: &str = "renewed@example.invalid";

const AGY_RENEWED: &str = "ya29.synthetic-renewed";

/// Stands in for `agy models`: records how it was started, and in mode
/// `agy-renew` saves a renewed sign-in as `agy` would.
fn mock_agy(mode: &str, home: &Path) {
    let mut buffer = [0u8; 16];
    let stdin = match std::io::stdin().read(&mut buffer) {
        Ok(0) => "closed",
        _ => "open",
    };
    let elsewhere: Vec<&str> = AGY_ELSEWHERE
        .iter()
        .copied()
        .filter(|name| std::env::var_os(name).is_some())
        .collect();
    let temp = std::env::current_dir()
        .ok()
        .and_then(|dir| fs::canonicalize(dir).ok())
        == fs::canonicalize(std::env::temp_dir()).ok();
    let run = format!(
        "{} stdin={stdin} marker={} elsewhere={} cwd={}\n",
        std::env::args().next_back().unwrap_or_default(),
        std::env::var(crate::platform::USAGE_QUERY_VARIABLE).unwrap_or_default(),
        elsewhere.join(","),
        if temp { "temp" } else { "other" },
    );
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("synthetic-agy-runs"))
        .unwrap()
        .write_all(run.as_bytes())
        .unwrap();
    if mode == "agy-renew" {
        agy_credential(home, AGY_RENEWED, VALID);
    }
}

/// Save a sign-in of [`AGY_EMAIL`] where a test reads the Credential
/// Manager entry of the default home `home`.
fn agy_credential(home: &Path, token: &str, expiry: &str) {
    fs::write(
        home.join(crate::antigravity_sign_in::tests::CREDENTIAL_MANAGER),
        agy_json(token, AGY_EMAIL, expiry),
    )
    .unwrap();
}

// Cursor: its dashboard service, asked with the user's saved Cursor CLI
// sign-in through a scripted transport. Every value is invented.

/// A service for the default Cursor home of the user home `user`,
/// asking through `cursor`, with the checks of that user's sign-ins.
fn cursor_service(user: &Path, cursor: impl Transport + 'static) -> (Live, Home) {
    let home = home(user, ".cursor");
    let mut homes = PerProvider::<Vec<Home>>::default();
    homes[Provider::Cursor] = vec![home.clone()];
    let mut service = Live::new(LiveUsageService::new(None, homes, &PerProvider::default()));
    service.sign_ins = SignIns::new(Some(user.into()), None);
    service.sources[Provider::Cursor] = Some(Ok(Source::Reader(Reader::Cursor(Arc::new(
        UsageReader::with_transport(Box::new(cursor)),
    )))));
    (service, home)
}

/// Save the Cursor CLI's sign-in of `user` with a token of `subject`,
/// as an older CLI keeps it on every platform.
fn cursor_sign_in(user: &Path, subject: &str, exp: u64) {
    let path = crate::cursor_sign_in::tests::auth_file(user);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let token = crate::cursor_sign_in::tests::token_of(subject, exp);
    fs::write(path, crate::cursor_sign_in::tests::plain(&token)).unwrap();
}

fn period_usage() -> Result<Vec<u8>, HttpError> {
    Ok(crate::cursor_usage::tests::answer(r#""1790000000000""#, r#""1792678400000""#).into_bytes())
}

// Grok: xAI's billing service, asked with the home's saved Grok CLI
// sign-in through a scripted transport. Every value is invented.

/// A service for the Grok home in `user`, asking through `xai`.
fn grok_service(user: &Path, xai: impl Transport + 'static) -> (Live, Home) {
    let home = home(user, ".grok");
    let mut homes = PerProvider::<Vec<Home>>::default();
    homes[Provider::Grok] = vec![home.clone()];
    let mut service = Live::new(LiveUsageService::new(None, homes, &PerProvider::default()));
    service.sources[Provider::Grok] = Some(Ok(Source::Reader(Reader::Grok(Arc::new(
        BillingReader::with_transport(Box::new(xai)),
    )))));
    (service, home)
}

/// Save the Grok CLI's sign-in of `home` for the user `user`, with a
/// token that expires at `expires_at`.
fn grok_sign_in(home: &Home, user: &str, expires_at: &str) {
    use crate::grok_sign_in::tests::{login_of, saved};
    let path = home.path.join(crate::grok_sign_in::AUTH_FILE);
    fs::write(path, saved(&login_of(user, expires_at))).unwrap();
}

fn grok_billing(used: &str) -> Result<Vec<u8>, HttpError> {
    Ok(crate::grok_usage::tests::answer(Some(used), "").into_bytes())
}

fn refused(status: u16, retry_after: Option<u64>) -> Result<Vec<u8>, HttpError> {
    Err(HttpError::Status {
        status,
        retry_after: retry_after.map(Duration::from_secs),
    })
}

/// A wall clock that stands still at a time of its own.
const WALL: u64 = 1_800_000_000_000;

/// A service for the Grok homes `homes`, asking through `xai`.
fn grok_homes_service(homes: &[Home], xai: impl Transport + 'static) -> Live {
    let mut per = PerProvider::<Vec<Home>>::default();
    per[Provider::Grok] = homes.to_vec();
    let mut service = Live::new(LiveUsageService::new(None, per, &PerProvider::default()));
    service.sources[Provider::Grok] = Some(Ok(Source::Reader(Reader::Grok(Arc::new(
        BillingReader::with_transport(Box::new(xai)),
    )))));
    service.jitter = || 0.0;
    service
}

// Claude: its usage service asked with the home's saved sign-in (web
// mode), or Claude Code asked (child mode), never both in one attempt.

/// The time the scripted Claude home is read at.
fn claude_clock() -> u64 {
    crate::claude_usage::tests::ENDS_MS - 3 * 24 * 3_600_000
}

/// Claude Code's answer to a usage query, read at [`claude_clock`].
fn claude_usage_lines(_: Provider, _: &Home) -> Vec<String> {
    vec![
        r#"{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{"account":{"subscriptionType":"Claude Max"}}}}"#.into(),
        r#"{"type":"control_response","response":{"subtype":"success","request_id":"usage","response":{"rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":6}}}}}"#.into(),
    ]
}

/// A Claude home of the user `user`, signed in to `account` in the
/// sign-in and the account file both.
fn claude_home(user: &Path, account: &str) -> Home {
    use crate::claude_sign_in::tests::{ORGANIZATION, account_file, credentials};
    let home = home(user, ".claude-work");
    fs::write(
        home.path.join(".claude.json"),
        account_file(account, ORGANIZATION, false),
    )
    .unwrap();
    fs::write(
        home.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
        credentials(Some(account), 4_000_000_000_000),
    )
    .unwrap();
    home
}

/// `claude_service_on` for `homes`, asked as `queries` say.
fn claude_service_queried(
    user: &Path,
    homes: PerProvider<Vec<Home>>,
    queries: &PerProvider<LiveQuery>,
    anthropic: impl Transport + 'static,
    lines: Lines,
    clock: fn() -> u64,
) -> Live {
    let anthropic: Box<dyn Transport> = Box::new(anthropic);
    let anthropic = std::sync::Mutex::new(Some(anthropic));
    let mut service = LiveUsageService::scripted(
        Some(user.into()),
        homes,
        queries,
        lines,
        clock,
        |provider| match provider {
            Provider::Claude => anthropic.lock().unwrap().take().expect("asked once"),
            _ => Box::new(crate::token_usage::tests::Offline),
        },
    );
    service.jitter = || 0.0;
    service.clock = clock;
    Live {
        service,
        sign_ins: SignIns::new(Some(user.into()), None),
        admission: Admission::Queued,
        wall: clock,
        late: 0,
        moves: None,
        working: None,
    }
}

/// Claude Code as the tests start it: how often it was, and the
/// credentials it saves when it runs, as a renewal does.
#[derive(Clone, Default)]
struct ClaudeCode {
    started: Arc<std::sync::atomic::AtomicUsize>,
    saves: Arc<std::sync::Mutex<Option<String>>>,
    /// It gives no answer.
    fails: Arc<AtomicBool>,
}

impl ClaudeCode {
    fn started(&self) -> usize {
        self.started.load(Ordering::SeqCst)
    }

    fn renews_to(&self, credentials: Option<String>) {
        *self.saves.lock().unwrap() = credentials;
    }

    fn fails(&self, fails: bool) {
        self.fails.store(fails, Ordering::SeqCst);
    }
}

/// A service for the Claude home `home` of `user`, with the usage
/// service and the Claude Code it asks.
fn claude_web(user: &Path, home: &Home) -> (Live, Service, ClaudeCode) {
    claude_web_on(user, home, claude_clock)
}

/// [`claude_web`], on the wall clock `clock`.
fn claude_web_on(user: &Path, home: &Home, clock: fn() -> u64) -> (Live, Service, ClaudeCode) {
    let homes = PerProvider::claude_codex(vec![home.clone()], Vec::new());
    claude_web_queried(user, homes, &PerProvider::default(), clock)
}

/// [`claude_web_on`] for `homes`, asked as `queries` say.
fn claude_web_queried(
    user: &Path,
    homes: PerProvider<Vec<Home>>,
    queries: &PerProvider<LiveQuery>,
    clock: fn() -> u64,
) -> (Live, Service, ClaudeCode) {
    let anthropic = Service::default();
    let code = ClaudeCode::default();
    let lines: Lines = {
        let code = code.clone();
        Arc::new(move |provider, home: &Home| {
            code.started.fetch_add(1, Ordering::SeqCst);
            if let Some(credentials) = code.saves.lock().unwrap().clone() {
                fs::write(
                    home.path.join(crate::claude_sign_in::CREDENTIALS_FILE),
                    credentials,
                )
                .unwrap();
            }
            if code.fails.load(Ordering::SeqCst) {
                return vec!["not an answer".into()];
            }
            claude_usage_lines(provider, home)
        })
    };
    let service = claude_service_queried(user, homes, queries, anthropic.clone(), lines, clock);
    (service, anthropic, code)
}

/// Polls at `at_ms` that start what is due until no query runs, as a
/// view polling every moment would, with the row then.
fn run(service: &mut Live, at_ms: u64, force: bool) -> AccountUsage {
    service.poll(at_ms, force, &[]);
    for _ in 0..8 {
        service.service.settle();
        let row = service.poll(at_ms, false, &[]).remove(0);
        if service.tasks().next().is_none() {
            return row;
        }
    }
    panic!("the queries did not end");
}

// Claude Code's own saved usage answer, which other programs keep fresh,
// and TTAM's own attempts, which go every few minutes.

/// The five-hour share of the answer [`save_answer`] saves, which no
/// answer of the service gives.
pub(crate) const SAVED_SHARE: f64 = 33.0;

/// Claude Code's account file of `home`, of [`ACCOUNT`] in
/// `organization`, with the usage answer it saved for the account
/// `cached` at `fetched_at_ms`, without the resets, as Claude Code saves
/// it. `pad` gives each rewrite a length of its own, so that the passive
/// reader sees it whatever the file system's clock step.
///
/// [`ACCOUNT`]: crate::claude_sign_in::tests::ACCOUNT
fn save_answer(home: &Home, organization: &str, cached: &str, fetched_at_ms: u64, pad: usize) {
    use crate::claude_sign_in::tests::{ACCOUNT, account_file};
    let file = account_file(ACCOUNT, organization, false);
    let path = home.path.join(".claude.json");
    save_answer_in(&path, &file, cached, fetched_at_ms, pad);
}

/// `file`, an account file, with the saved answer [`save_answer`] gives,
/// written to `path`.
pub(crate) fn save_answer_in(
    path: &Path,
    file: &str,
    cached: &str,
    fetched_at_ms: u64,
    pad: usize,
) {
    use crate::claude_usage::tests::answer;
    let answer = answer("null").replace(
        r#""utilization":12.0"#,
        &format!(r#""utilization":{SAVED_SHARE}"#),
    );
    fs::write(
        path,
        format!(
            r#"{},"cachedUsageUtilization":{{"accountUuid":"{cached}","fetchedAtMs":{fetched_at_ms},"utilization":{answer}}},"padding":"{}"}}"#,
            file.strip_suffix('}').unwrap(),
            "x".repeat(pad)
        ),
    )
    .unwrap();
}

/// What a view shows of `home` at `at_ms`, with the passive reading
/// `collector` gives then: a poll that starts what is due, or every
/// query with `force`, then polls until no query runs.
fn watch(
    service: &mut Live,
    collector: &mut crate::account_usage::AccountUsageCollector,
    home: &Home,
    at_ms: u64,
    force: bool,
) -> AccountUsage {
    let starts = if force { Starts::All } else { Starts::Due };
    watch_starting(service, collector, home, at_ms, starts)
}

/// [`watch`], whose first poll starts what `starts` permits.
fn watch_starting(
    service: &mut Live,
    collector: &mut crate::account_usage::AccountUsageCollector,
    home: &Home,
    at_ms: u64,
    mut starts: Starts,
) -> AccountUsage {
    for _ in 0..8 {
        let row = look(service, collector, home, at_ms, starts);
        starts = Starts::Due;
        if service.tasks().next().is_none() {
            return row;
        }
        service.settle();
    }
    panic!("the queries did not end");
}

/// One poll of [`watch`] at `at_ms`, which starts what `starts` permits.
fn look(
    service: &mut Live,
    collector: &mut crate::account_usage::AccountUsageCollector,
    home: &Home,
    at_ms: u64,
    starts: Starts,
) -> AccountUsage {
    let homes = PerProvider::claude_codex(vec![home.clone()], Vec::new());
    let wall = (service.clock)();
    let moment = crate::model::Moment {
        at_ms: wall,
        at: at(at_ms),
    };
    let working = service.working();
    let Live {
        service,
        sign_ins,
        admission,
        ..
    } = &mut *service;
    let passive = collector
        .collect(sign_ins, &homes, &mut Looks::default(), moment)
        .0;
    service
        .poll(
            sign_ins,
            &mut Looks::default(),
            at(at_ms),
            starts,
            *admission,
            &passive,
            &working,
        )
        .remove(0)
        .resolve(wall)
}

/// The row a slot for an Antigravity home shows with `state`.
fn shown(seen: Seen, state: State) -> AccountUsage {
    table_slot(seen, state)
        .show(None, Instant::now(), 1000)
        .resolve(1000)
}

/// A slot for an Antigravity home whose check saw `seen`, with `state`.
fn table_slot(seen: Seen, state: State) -> Slot {
    let home = Home {
        label: "table".into(),
        path: PathBuf::from("synthetic-table-home"),
        origin: crate::model::Origin::Named,
    };
    let mut slot = Slot::new(Provider::Antigravity, home, false, true);
    slot.presence = Presence::There;
    slot.seen = Some(seen);
    slot.state = state;
    // A session works in it throughout.
    slot.active_until = Some(at(0) + Duration::from_secs(60 * 60));
    slot
}

#[cfg(test)]
impl LiveUsageService {
    /// A service that asks `homes` as `queries` say: Claude and Codex
    /// through the lines their executables would write, as `lines` gives
    /// them for a provider and a home, every other provider through the
    /// transport `endpoint` gives it, all at the time `at` gives, and a
    /// refusal waits what the service asks, without jitter.
    pub(crate) fn scripted(
        user_home: Option<PathBuf>,
        homes: PerProvider<Vec<Home>>,
        queries: &PerProvider<LiveQuery>,
        lines: Lines,
        at: fn() -> u64,
        endpoint: impl Fn(Provider) -> Box<dyn crate::http::Transport>,
    ) -> Self {
        let mut service = Self::new(user_home, homes, queries);
        service.clock = at;
        service.jitter = || 0.0;
        if service.claude.is_some() {
            service.claude = Some(Arc::new(
                ClaudeReader::with_transport(endpoint(Provider::Claude)).on_clock(at),
            ));
        }
        for (provider, source) in service.sources.iter_mut() {
            if source.is_some() {
                *source = Some(Ok(
                    match Reader::through(provider, || endpoint(provider), at) {
                        Ok(reader) => Source::Reader(reader),
                        Err(child) => Source::Script {
                            child,
                            lines: Arc::clone(&lines),
                            at,
                        },
                    },
                ));
            }
        }
        service
    }

    /// Wait until every running query has delivered its result, which the
    /// next poll takes, as a poll a while after the queries started would.
    pub(crate) fn settle(&self) {
        let began = Instant::now();
        for task in self.tasks() {
            while !task.worker.is_finished() {
                assert!(
                    began.elapsed() < Duration::from_secs(60),
                    "a usage query worker did not end within a minute"
                );
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// The IDs of the homes that hold a slot, each once, in slot order.
    pub(crate) fn slot_homes(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for slot in &self.slots {
            let id = slot.home.id(slot.provider);
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    /// This service with the queries of Claude and Codex, where it queries
    /// them, run by the synthetic fixture `mode` of the tests below.
    pub(crate) fn mocked(mut self, mode: &str) -> Self {
        for provider in [Provider::Claude, Provider::Codex] {
            if self.sources[provider].is_some() {
                self.sources[provider] = Some(Ok(Source::Child(tests::mock_launcher(mode))));
            }
        }
        self.timeout = Duration::from_secs(4);
        self
    }
}
