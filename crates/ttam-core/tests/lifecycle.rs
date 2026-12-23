//! `ttam-core query` ends with its parent: when the parent is killed hard, and
//! when it stops reading, each at rest, during a pass and with an account
//! query in flight, under a Rust parent and, where `node` is on the path, a
//! Node parent. ttam and the account query processes it started must be
//! gone. Beside these, the cases that need its stand-in provider program:
//! the default starts none, and no home outside the test's fixture is listed
//! or asked.
//!
//! The harness is this file's own: the same executable is also the parent
//! process, the fake provider executable that never answers, and a fake
//! Codex process, chosen by `TTAM_TEST_ROLE`. Every process it waits for
//! was started by it or by the ttam it started.

use std::io::{BufRead, BufReader, Write};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};
use ttam_core::test_support::isolated;

/// A case that needs no parent.
type Check = fn() -> Result<String, String>;

const ROLE: &str = "TTAM_TEST_ROLE";
/// The directory where each fake provider process leaves its PID.
const HELPERS: &str = "TTAM_TEST_HELPERS";
/// The ttam command line a parent runs, as JSON.
const COMMAND: &str = "TTAM_TEST_COMMAND";

/// How long ttam may take to end after its input closed, also because its
/// parent was killed. The target is a second; this bound leaves room for a
/// loaded machine, and each case that kills a parent prints what it took.
const ENDED_BOUND: Duration = Duration::from_secs(10);
/// A parent that stops reading is noticed when the output fills: at the
/// latest after the 10 second stall.
const STOPPED_BOUND: Duration = Duration::from_secs(40);
const WAIT: Duration = Duration::from_secs(120);

fn main() {
    match std::env::var(ROLE).as_deref() {
        Ok("parent") => return parent(),
        Ok("provider") => return provider(),
        Ok("sleeper") => return std::thread::sleep(Duration::from_secs(300)),
        _ => {}
    }
    let filters: Vec<String> = std::env::args()
        .skip(1)
        .filter(|arg| !arg.starts_with('-'))
        .collect();
    let asked_for = |name: &str| filters.is_empty() || filters.iter().any(|f| name.contains(f));
    let node = node();
    if node.is_none() {
        println!("lifecycle: node is not on the path; the Node parent cases are skipped");
    }
    let mut cases = Vec::new();
    for parent in [Parent::Rust, Parent::Node] {
        if parent == Parent::Node && node.is_none() {
            continue;
        }
        for end in [End::Killed, End::StopsReading] {
            for state in [State::Rest, State::Pass, State::InFlight] {
                cases.push(Case { parent, end, state });
            }
        }
    }
    cases.retain(|case| asked_for(&case.name()));
    // Together: most of their time is ttam's 10 second stall.
    let mut passed: Vec<bool> = std::thread::scope(|scope| {
        let node = node.as_deref();
        let running: Vec<_> = cases
            .iter()
            .map(|case| scope.spawn(move || check(&case.name(), || case.run(node))))
            .collect();
        running
            .into_iter()
            .map(|case| case.join().unwrap())
            .collect()
    });
    let others: [(&str, Check); 2] = [
        ("default-starts-no-provider", the_default_starts_no_provider),
        ("outside-homes-stay-out", homes_outside_the_fixture_stay_out),
    ];
    for (name, case) in others.into_iter().filter(|(name, _)| asked_for(name)) {
        passed.push(check(name, case));
    }
    let failed = passed.iter().filter(|passed| !**passed).count();
    println!("lifecycle: {} cases, {failed} failed", passed.len());
    if failed > 0 {
        std::process::exit(1);
    }
}

/// Whether `case` passed, after a line that says so and what it noted.
fn check(name: &str, case: impl FnOnce() -> Result<String, String>) -> bool {
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(case));
    let said = match &outcome {
        Ok(Ok(notes)) if notes.is_empty() => "ok".into(),
        Ok(Ok(notes)) => format!("ok: {notes}"),
        Ok(Err(error)) => format!("FAILED: {error}"),
        Err(_) => "FAILED: panicked".into(),
    };
    println!("lifecycle {name} ... {said}");
    matches!(outcome, Ok(Ok(_)))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Parent {
    Rust,
    Node,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum End {
    Killed,
    StopsReading,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Rest,
    Pass,
    InFlight,
}

struct Case {
    parent: Parent,
    end: End,
    state: State,
}

/// A running parent and the lines it reports.
struct Running {
    child: Child,
    input: ChildStdin,
    reports: mpsc::Receiver<String>,
}

impl Running {
    fn command(&mut self, command: &str) {
        writeln!(self.input, "{command}").unwrap();
        self.input.flush().unwrap();
    }

    /// The next report that starts with `prefix`, skipping others.
    fn report(&self, prefix: &str) -> Result<String, String> {
        let began = Instant::now();
        while let Some(left) = WAIT.checked_sub(began.elapsed()) {
            match self.reports.recv_timeout(left) {
                Ok(report) if report.starts_with(prefix) => return Ok(report),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        Err(format!("no report {prefix:?} from the parent"))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Case {
    fn name(&self) -> String {
        format!("{:?}-{:?}-{:?}", self.parent, self.end, self.state).to_lowercase()
    }

    fn run(&self, node: Option<&Path>) -> Result<String, String> {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let helpers = root.join("helpers");
        std::fs::create_dir_all(&helpers).unwrap();
        let claude = root.join("claude-fake");
        let codex = root.join("codex-fake");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::create_dir_all(&codex).unwrap();
        let this = std::env::current_exe().unwrap();
        let missing = root.join("missing-provider");
        let claude_binary = if self.state == State::InFlight {
            &this
        } else {
            &missing
        };
        // On Windows every writer lock of a Codex home is asked about while
        // a Codex process runs, which makes a long pass. Linux reads /proc,
        // so its pass stays short.
        let _codex =
            (self.state == State::Pass && cfg!(windows)).then(|| fake_codex(root, &codex, &this));
        let command = serde_json::json!([
            env!("CARGO_BIN_EXE_ttam-core"),
            "query",
            "--live-usage",
            "--home",
            format!("claude:fake={}", claude.display()),
            "--home",
            format!("codex:fake={}", codex.display()),
            "--binary",
            format!("claude={}", claude_binary.display()),
            "--binary",
            format!("codex={}", missing.display()),
        ]);
        let mut parent = match self.parent {
            Parent::Rust => Command::new(&this),
            Parent::Node => {
                let script = root.join("parent.js");
                std::fs::write(&script, NODE_PARENT).unwrap();
                let mut command = Command::new(node.unwrap());
                command.arg(script);
                command
            }
        };
        let mut child = isolated(&mut parent, root)
            .env(ROLE, "parent")
            .env(HELPERS, &helpers)
            .env(COMMAND, command.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (sender, reports) = mpsc::channel();
        let output = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    return;
                }
            }
        });
        let mut parent = Running {
            input: child.stdin.take().unwrap(),
            child,
            reports,
        };
        let pid: u32 = parent.report("ttam ")?[5..].parse().unwrap();
        let ttam = Watch::new(pid).ok_or("ttam's process could not be watched")?;
        parent.report("line hello")?;
        let mut notes = Vec::new();
        let mut watched_helpers = Vec::new();
        match self.state {
            State::Rest => {
                parent.command(r#"send {"id":1,"type":"get"}"#);
                parent.report("line snapshot 1 ")?;
            }
            State::Pass => {
                parent.command(r#"send {"id":1,"type":"get"}"#);
                let answer = parent.report("line snapshot 1 ")?;
                notes.push(format!(
                    "a pass takes {} ms",
                    answer.rsplit(' ').next().unwrap()
                ));
                parent.command(r#"send {"id":2,"type":"get"}"#);
                parent.report("sent")?;
            }
            State::InFlight => {
                parent.command(r#"send {"id":1,"type":"get","usage":"live"}"#);
                parent.report("line snapshot 1 ")?;
                watched_helpers = helpers_started(&helpers)?;
                notes.push(format!(
                    "{} account queries in flight",
                    watched_helpers.len()
                ));
            }
        }
        let began = Instant::now();
        let bound = match self.end {
            End::Killed => {
                let _ = parent.child.kill();
                ENDED_BOUND
            }
            End::StopsReading => {
                parent.command("stop-reading");
                STOPPED_BOUND
            }
        };
        if !ttam.gone_within(bound) {
            return Err(format!(
                "ttam still runs {} s after the end",
                bound.as_secs()
            ));
        }
        notes.insert(
            0,
            format!("ttam gone after {} ms", began.elapsed().as_millis()),
        );
        for helper in &watched_helpers {
            if !helper.gone_within(bound.saturating_sub(began.elapsed())) {
                return Err("an account query process outlived ttam".into());
            }
        }
        if !watched_helpers.is_empty() {
            notes.push(format!(
                "their processes gone after {} ms",
                began.elapsed().as_millis()
            ));
        }
        if self.end == End::StopsReading {
            let exit = parent.report("exit ")?;
            if exit != "exit 0" {
                return Err(format!("ttam ended with {exit}"));
            }
        }
        Ok(notes.join(", "))
    }
}

/// `ttam-core query` with `args`, isolated in `root` and given the
/// `variables`, that the stand-in provider program serves, asked for live
/// usage `gets` times, each after the answer before: the answers, how many
/// stand-in processes started, and how it ended at the close of its input.
fn asked(
    root: &Path,
    args: &[String],
    variables: &[(&str, &Path)],
    gets: usize,
) -> Result<(Vec<serde_json::Value>, usize, std::process::ExitStatus), String> {
    let helpers = root.join("helpers");
    std::fs::create_dir_all(&helpers).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_ttam-core"));
    isolated(&mut command, root)
        .arg("query")
        .args(args)
        .env(ROLE, "provider")
        .env(HELPERS, &helpers)
        .envs(variables.iter().copied());
    let mut core = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = core.stdin.take().unwrap();
    let mut output = BufReader::new(core.stdout.take().unwrap());
    let mut answers = Vec::new();
    for id in 0..=gets {
        if id > 0 {
            writeln!(input, r#"{{"id":{id},"type":"get","usage":"live"}}"#).unwrap();
            input.flush().unwrap();
        }
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        answers.extend(serde_json::from_str::<serde_json::Value>(&line).ok());
    }
    // The grace the in-flight cases give a query to show up.
    std::thread::sleep(Duration::from_millis(500));
    let started = std::fs::read_dir(&helpers).unwrap().count();
    let ended = Watch::new(core.id()).unwrap();
    drop(input);
    let late = !ended.gone_within(ENDED_BOUND);
    if late {
        let _ = core.kill();
    }
    let status = core.wait().unwrap();
    if late {
        let bound = ENDED_BOUND.as_secs();
        return Err(format!(
            "ttam-core still runs {bound} s after its input closed"
        ));
    }
    if answers.len() != gets + 1 {
        return Err(format!("{} lines for {gets} requests", answers.len()));
    }
    answers.remove(0);
    Ok((answers, started, status))
}

/// Without `--live-usage` a request for live usage is answered from what
/// the providers cached, and the stand-in provider program, which the
/// in-flight cases see started, is never started.
fn the_default_starts_no_provider() -> Result<String, String> {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (claude, codex) = (root.join("claude-fake"), root.join("codex-fake"));
    for dir in [&claude, &codex] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let this = std::env::current_exe().unwrap();
    let args = [
        "--home".into(),
        format!("claude:fake={}", claude.display()),
        "--home".into(),
        format!("codex:fake={}", codex.display()),
        "--binary".into(),
        format!("claude={}", this.display()),
        "--binary".into(),
        format!("codex={}", this.display()),
    ];
    let (answers, started, status) = asked(root, &args, &[], 1)?;
    let answer = &answers[0];
    if answer["type"] != "snapshot" || answer["usage"] != "cached" {
        return Err(format!(
            "answered {} with usage {}",
            answer["type"], answer["usage"]
        ));
    }
    if started > 0 {
        return Err(format!("{started} provider processes started"));
    }
    if status.code() != Some(0) {
        return Err(format!("ttam-core ended with {status}"));
    }
    Ok(String::new())
}

/// Homes outside the fixture, named by a provider's variable, by `--home`
/// and by a running provider process, are not listed, and with live usage
/// on no stand-in provider program starts for them. A home in the fixture
/// is.
fn homes_outside_the_fixture_stay_out() -> Result<String, String> {
    let (fixture, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let root = fixture.path();
    let home = |dir: &Path, name: &str| {
        let home = dir.join(name);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("auth.json"), r#"{"synthetic":true}"#).unwrap();
        home
    };
    let (grok, claude, codex) = (
        home(outside.path(), ".grok"),
        home(outside.path(), ".claude"),
        home(outside.path(), ".codex"),
    );
    let inside = home(root, "grok-inside");
    let this = std::env::current_exe().unwrap();
    let _running = fake_codex(root, &codex, &this);
    // Its environment is read once it runs.
    std::thread::sleep(Duration::from_millis(300));
    let args = [
        "--live-usage".into(),
        "--home".into(),
        format!("claude:outside={}", claude.display()),
        "--home".into(),
        format!("grok:inside={}", inside.display()),
        "--binary".into(),
        format!("claude={}", this.display()),
        "--binary".into(),
        format!("codex={}", this.display()),
    ];
    let (answers, started, status) = asked(root, &args, &[("GROK_HOME", &grok)], 2)?;
    let bound = std::fs::canonicalize(root).unwrap();
    let (mut listed, mut out) = (Vec::new(), Vec::new());
    for answer in &answers {
        for home in answer["snapshot"]["homes"]
            .as_array()
            .ok_or("no snapshot")?
        {
            // The snapshot shows a path without the prefix Windows gives a
            // resolved one, so both sides are resolved before they compare.
            let path = PathBuf::from(home["path"].as_str().unwrap());
            let path = std::fs::canonicalize(&path).unwrap_or(path);
            let label = format!(
                "{}:{}",
                home["provider"].as_str().unwrap(),
                home["label"].as_str().unwrap()
            );
            if path.starts_with(&bound) {
                listed.push(label);
            } else if !out.contains(&label) {
                out.push(label);
            }
        }
    }
    if !out.is_empty() {
        return Err(format!(
            "listed homes outside the fixture: {}",
            out.join(", ")
        ));
    }
    if !listed.iter().any(|label| label == "grok:inside") {
        return Err("the home in the fixture is not listed".into());
    }
    if started > 0 {
        return Err(format!("{started} provider processes started"));
    }
    if status.code() != Some(0) {
        return Err(format!("ttam-core ended with {status}"));
    }
    Ok(String::new())
}

/// A process named like Codex, so Windows asks about every writer lock of
/// `home`: enough of them for a pass of about a second on an idle machine.
/// Each question takes longer the more processes run.
fn fake_codex(root: &Path, home: &Path, this: &Path) -> Sleeper {
    let locks = home.join("thread-writer-locks");
    std::fs::create_dir_all(&locks).unwrap();
    for n in 0..64 {
        std::fs::write(
            locks.join(format!("00000000-0000-4000-8000-{n:012}.lock")),
            "",
        )
        .unwrap();
    }
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let codex = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    std::fs::copy(this, &codex).unwrap();
    Sleeper(
        Command::new(codex)
            .env(ROLE, "sleeper")
            .env("CODEX_HOME", home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}

struct Sleeper(Child);

impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The account query processes ttam started, each watched from the moment
/// its PID file appears, while it still runs: it never exits by itself.
fn helpers_started(dir: &Path) -> Result<Vec<Watch>, String> {
    let began = Instant::now();
    let mut watched = Vec::new();
    let mut seen = std::collections::HashSet::new();
    while began.elapsed() < WAIT {
        for entry in std::fs::read_dir(dir).unwrap().map_while(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if seen.insert(name.clone())
                && let Some(watch) = name.parse().ok().and_then(Watch::new)
            {
                watched.push(watch);
            }
        }
        // The fake home's query starts in the pass that answered; give
        // every other found home's query the same moment to show up.
        if !watched.is_empty() {
            std::thread::sleep(Duration::from_millis(500));
            for entry in std::fs::read_dir(dir).unwrap().map_while(Result::ok) {
                let name = entry.file_name().to_string_lossy().into_owned();
                if seen.insert(name.clone())
                    && let Some(watch) = name.parse().ok().and_then(Watch::new)
                {
                    watched.push(watch);
                }
            }
            return Ok(watched);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err("no account query process started".into())
}

/// The parent: runs the ttam command line of [`COMMAND`] with three pipes,
/// reports its PID, each line it writes and its exit, and takes commands on
/// standard input: `send LINE` and `stop-reading`, after which it reads
/// nothing more and asks 10,000 times at once: no pipe holds the answers, so
/// the output is full at any speed of the machine.
fn parent() {
    let command: Vec<String> = serde_json::from_str(&std::env::var(COMMAND).unwrap()).unwrap();
    let mut ttam = Command::new(&command[0])
        .args(&command[1..])
        .env(ROLE, "provider")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let say = |text: String| {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{text}");
        let _ = out.flush();
    };
    say(format!("ttam {}", ttam.id()));
    let stop_reading = Arc::new(AtomicBool::new(false));
    let output = ttam.stdout.take().unwrap();
    {
        let stop_reading = stop_reading.clone();
        std::thread::spawn(move || {
            let mut output = BufReader::new(output);
            loop {
                while stop_reading.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_secs(1));
                }
                let mut line = String::new();
                if output.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let value: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
                say(format!(
                    "line {} {} {}",
                    value["type"].as_str().unwrap_or("?"),
                    value["id"],
                    value["snapshot"]["collection_ms"]
                ));
            }
        });
    }
    let input = Arc::new(std::sync::Mutex::new(ttam.stdin.take().unwrap()));
    std::thread::spawn(move || {
        let status = ttam.wait().unwrap();
        say(format!("exit {}", status.code().unwrap_or(-1)));
    });
    for command in std::io::stdin().lock().lines().map_while(Result::ok) {
        if let Some(line) = command.strip_prefix("send ") {
            let mut input = input.lock().unwrap();
            let _ = writeln!(input, "{line}").and_then(|()| input.flush());
            say("sent".into());
        } else if command == "stop-reading" {
            stop_reading.store(true, Ordering::SeqCst);
            let input = input.clone();
            std::thread::spawn(move || {
                let asks: String = (1_000..11_000)
                    .map(|id| format!("{{\"id\":{id},\"type\":\"get\"}}\n"))
                    .collect();
                let _ = input.lock().unwrap().write_all(asks.as_bytes());
            });
            say("stopped".into());
        }
    }
    std::thread::sleep(Duration::from_secs(300));
}

/// The Node parent: the same protocol as [`parent`].
const NODE_PARENT: &str = r#"
const { spawn } = require('child_process');
const readline = require('readline');
const [program, ...args] = JSON.parse(process.env.TTAM_TEST_COMMAND);
const say = (text) => process.stdout.write(text + '\n');
const ttam = spawn(program, args, {
  stdio: ['pipe', 'pipe', 'ignore'],
  env: { ...process.env, TTAM_TEST_ROLE: 'provider' },
  windowsHide: true,
});
ttam.stdin.on('error', () => {});
say('ttam ' + ttam.pid);
const lines = readline.createInterface({ input: ttam.stdout });
lines.on('line', (line) => {
  let value = {};
  try { value = JSON.parse(line); } catch (_) {}
  const ms = value.snapshot ? value.snapshot.collection_ms : null;
  say(`line ${value.type} ${value.id} ${ms}`);
});
ttam.on('exit', (code) => say('exit ' + code));
readline.createInterface({ input: process.stdin }).on('line', (command) => {
  if (command.startsWith('send ')) {
    ttam.stdin.write(command.slice(5) + '\n');
    say('sent');
  } else if (command === 'stop-reading') {
    lines.pause();
    ttam.stdout.pause();
    let asks = '';
    for (let id = 1000; id < 11000; id += 1) asks += `{"id":${id},"type":"get"}\n`;
    ttam.stdin.write(asks);
    say('stopped');
  }
});
"#;

/// The fake provider executable: it leaves its PID, reads its input and
/// never answers, also after its input closes. Only a kill ends it.
fn provider() {
    if let Some(dir) = std::env::var_os(HELPERS) {
        let _ = std::fs::write(PathBuf::from(dir).join(std::process::id().to_string()), "");
    }
    let mut sink = Vec::new();
    let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut sink);
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn node() -> Option<PathBuf> {
    let name = if cfg!(windows) { "node.exe" } else { "node" };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

/// A process watched from a handle opened while it ran, so a reused PID
/// cannot pass for it.
#[cfg(windows)]
struct Watch(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Watch {
    fn new(pid: u32) -> Option<Self> {
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
        // SAFETY: OpenProcess takes a value PID and returns an owned handle
        // or null.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        (!handle.is_null()).then_some(Self(handle))
    }

    fn gone_within(&self, limit: Duration) -> bool {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        let ms = u32::try_from(limit.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: the handle is owned and open.
        unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
    }
}

#[cfg(windows)]
impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and closed once.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

#[cfg(unix)]
struct Watch(std::os::fd::OwnedFd);

#[cfg(unix)]
impl Watch {
    /// A descriptor that becomes readable when `pid` exits.
    #[cfg(target_os = "linux")]
    fn new(pid: u32) -> Option<Self> {
        use std::os::fd::FromRawFd;
        // SAFETY: pidfd_open takes a PID and flags and returns a new
        // descriptor or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        // SAFETY: a non-negative result is a descriptor this process owns.
        (fd >= 0).then(|| Self(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) }))
    }

    /// A kqueue that becomes readable when `pid` exits.
    #[cfg(target_os = "macos")]
    fn new(pid: u32) -> Option<Self> {
        use std::os::fd::{AsRawFd, FromRawFd};
        // SAFETY: kqueue takes no arguments and returns a new descriptor or
        // -1.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return None;
        }
        // SAFETY: a non-negative result is a descriptor this process owns.
        let watch = Self(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
        let change = libc::kevent {
            ident: pid as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one valid change and no event list for the duration of
        // the call. Registering fails when no process holds `pid`.
        let added = unsafe {
            libc::kevent(
                watch.0.as_raw_fd(),
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        (added == 0).then_some(watch)
    }

    fn gone_within(&self, limit: Duration) -> bool {
        use std::os::fd::AsRawFd;
        let mut poll = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = i32::try_from(limit.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: one valid pollfd for the duration of the call.
        unsafe { libc::poll(&mut poll, 1, ms) > 0 }
    }
}
