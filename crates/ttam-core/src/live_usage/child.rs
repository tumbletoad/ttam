//! A query through a provider's own program: it is started, spoken to within its
//! bounds and ended with everything it started.

use super::attempt::{Answer, Attempt, ClaudeAttempt, Done};
use super::exchange::{Exchange, Step};
use super::process::ProcessTree;
use super::program::{Executable, Launcher};
use super::route::Turn;
use crate::account_usage::Stamp;
use crate::claude_sign_in::Fingerprint;
use crate::claude_usage::ClaudeReader;
use crate::homes::Presence;
use crate::model::{Home, Provider, Unusable, now_ms};
use crate::sign_in::{Account, ClaudeConfigDir, SignIns};
use crate::watch::{Subject, reading};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

/// Why a Claude usage answer after a switch is not taken.
pub(super) const CACHED_BEFORE: &str = "Claude Code may have answered from a usage reading older than the current sign-in or plan. TTAM will ask again later.";
/// Why a query found its home gone, or not to be looked at, as it was to start.
pub(super) const HOME_NOT_THERE: &str =
    "The home's directory was not there when the account query was to start; nothing was started.";
pub(super) const CANCELLED: &str = "Account refresh was cancelled.";
/// Why a query whose executable could not be started has no answer.
pub(super) const NOT_STARTED: &str = "Unable to start the private account query process.";
/// How long Claude Code gets to exit by itself after its stdin closes, so it
/// can finish writing its own usage cache before the process tree is killed.
pub(super) const CLAUDE_EXIT_GRACE: Duration = Duration::from_secs(3);
pub(super) const STDERR_BYTES: usize = 256 * 1024;
pub(super) const CODEX_OUTPUT: Output = Output {
    line: 64 * 1024,
    stdout: 1024 * 1024,
};
// Claude's initialize reply lists its commands, models and agents on one
// line: about 24 KiB observed with 2.1.325.
const CLAUDE_OUTPUT: Output = Output {
    line: 1024 * 1024,
    stdout: 4 * 1024 * 1024,
};

/// Bounds on a child's stdout: one line, and everything read.
#[derive(Clone, Copy)]
pub(super) struct Output {
    pub(super) line: usize,
    stdout: usize,
}

enum PipeEvent {
    Line(Vec<u8>),
    Failed(&'static str),
    Eof,
}

/// No stderr content is retained. stdout is line- and aggregate-bounded before
/// deserialization, including unsolicited startup logs and notifications.
fn read_pipe(
    mut reader: impl Read,
    stdout: Option<Output>,
    sender: mpsc::SyncSender<PipeEvent>,
    stop: Arc<AtomicBool>,
) {
    let mut buffer = [0_u8; 4096];
    let mut line = Vec::new();
    let mut total = 0_usize;
    let limit = stdout.map_or(STDERR_BYTES, |output| output.stdout);
    let line_limit = stdout.map_or(0, |output| output.line);
    let stdout = stdout.is_some();
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match reader.read(&mut buffer) {
            Ok(0) => {
                if stdout {
                    if !line.is_empty() && sender.send(PipeEvent::Line(line)).is_err() {
                        return;
                    }
                    let _ = sender.send(PipeEvent::Eof);
                }
                return;
            }
            Ok(count) => {
                total += count;
                if total > limit {
                    let _ = sender.send(PipeEvent::Failed(
                        "Account server output exceeded the bounded read limit.",
                    ));
                    return;
                }
                if !stdout {
                    continue;
                }
                for byte in &buffer[..count] {
                    if *byte == b'\n' {
                        if sender
                            .send(PipeEvent::Line(std::mem::take(&mut line)))
                            .is_err()
                        {
                            return;
                        }
                    } else if line.len() >= line_limit {
                        let _ = sender.send(PipeEvent::Failed(
                            "Account server response exceeded the bounded line limit.",
                        ));
                        return;
                    } else {
                        line.push(*byte);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(3))
            }
            Err(_) => {
                let _ = sender.send(PipeEvent::Failed("Account server pipe could not be read."));
                return;
            }
        }
    }
}

/// A query of a home's usage, run by the provider's own executable. Its
/// `ready` is asked last before the executable starts, and nothing starts
/// where it says no.
pub(super) type Run =
    Box<dyn FnOnce(Ready<'_>, crate::http::Cancel<'_>) -> Result<Attempt, Unstarted> + Send>;

pub(super) type Ready<'a> = &'a mut dyn FnMut() -> bool;

/// Why a query started no executable.
#[derive(Debug)]
pub(super) enum Unstarted {
    /// Its `ready` said no.
    NotReady,
    Failed(String),
}

impl Unstarted {
    /// The attempt of a query whose `ready` cannot say no.
    pub(super) fn attempt(self) -> Attempt {
        match self {
            Self::NotReady => Attempt::Failed(NOT_STARTED.into()),
            Self::Failed(error) => Attempt::Failed(error),
        }
    }
}

/// Ask the provider program for usage, rejecting answers it may have
/// cached before `since_ms`. A renewal ignores the answer entirely.
pub(super) fn launcher_query(
    launcher: &Launcher,
    provider: Provider,
    home: &Home,
    since_ms: u64,
    sign_ins: &SignIns,
    timeout: Duration,
    renewal: bool,
) -> Run {
    let home = home.clone();
    let launcher = launcher.clone();
    let config_dir = sign_ins.claude_config_dir(&home);
    // Claude Code may silently reuse a reading from the previous plan or sign-in.
    let switched = (provider == Provider::Claude && since_ms > 0 && !renewal)
        .then(|| sign_ins.claude_account_file(&home));
    Box::new(move |ready: Ready<'_>, cancel: crate::http::Cancel<'_>| {
        let cached_before = || {
            switched.as_ref().is_some_and(|file| {
                file.as_deref()
                    .and_then(|file| crate::account_usage::claude_cache_before(file, since_ms))
                    != Some(false)
            })
        };
        // Looked at before the query starts, since a reading saved while it
        // runs, by it or by another session, hides the one it answered from,
        // and again once it ended, since the file may have held none at the
        // first look and one when Claude Code read it.
        let before = cached_before();
        Ok(
            match query(&home, &config_dir, &launcher, timeout, cancel, ready)? {
                Ok(Answer::Reading(_)) if before || cached_before() => {
                    Attempt::Failed(CACHED_BEFORE.into())
                }
                Ok(answer) => Attempt::Provider(answer),
                Err(error) => Attempt::Failed(error),
            },
        )
    })
}

/// Start Claude Code by `child` only to renew `token`, the token of the
/// account `expected` that the sign-in saved in `place` held, expired or
/// rejected: it renews it when it asks its usage. Its answer is not used.
/// It starts only while a read of the sign-in, the last thing before the
/// start, finds that token of that account. Anything else starts nothing and
/// is handed to a web attempt, which proves another token before it asks
/// with it and shows what the files hold as it does for any read. Not
/// renewed: the sign-in still holds that token once Claude Code ended, or
/// it could not be started.
pub(super) fn renew(
    reader: &ClaudeReader,
    place: &crate::claude_sign_in::Place,
    child: Result<Run, String>,
    offline: bool,
    expected: Account,
    token: Fingerprint,
    cancel: crate::http::Cancel<'_>,
) -> Done {
    let holds = || reader.holds(place, expected, token, cancel);
    let not_renewed = |stamps: crate::claude_sign_in::Stamps| Turn::NotRenewed {
        credentials: stamps.credentials().cloned(),
    };
    let started = match child {
        Ok(child) => child(&mut || holds().is_some(), cancel).map(drop),
        Err(error) => Err(Unstarted::Failed(error)),
    };
    let (failed, turn) = match started {
        Err(Unstarted::NotReady) => (None, Turn::Replaced),
        _ if crate::http::cancelled(cancel) => (None, Turn::Child),
        Err(Unstarted::Failed(error)) => match holds() {
            Some(stamps) => (Some(error), not_renewed(stamps)),
            None => (None, Turn::Replaced),
        },
        Ok(()) => (None, holds().map_or(Turn::Replaced, not_renewed)),
    };
    let (usage, resets) = match (failed, &turn) {
        (Some(error), _) => (Some(Attempt::Failed(error)), None),
        (None, Turn::NotRenewed { .. }) => {
            let reason = if offline {
                crate::claude_usage::NOT_RENEWED_OFFLINE
            } else {
                crate::claude_usage::NOT_RENEWED
            };
            (
                Some(Attempt::Unusable(Unusable::Expired, reason)),
                Some(Attempt::Unusable(Unusable::Expired, reason)),
            )
        }
        _ => (None, None),
    };
    ClaudeAttempt {
        usage,
        resets,
        turn,
    }
    .into()
}

/// The stamp of the credentials file of the Claude home `home`, `Some(None)`
/// where it is absent: `None` where Claude Code may sign in with something
/// else, so there is nothing to compare.
pub(super) fn credentials(sign_ins: &SignIns, home: &Home) -> Option<Option<Stamp>> {
    reading(Subject::SignIn(Provider::Claude, &home.label), || {
        credentials_in(&sign_ins.claude_place(home))
    })
}

/// [`credentials`] of the sign-in saved in `place`.
fn credentials_in(place: &crate::claude_sign_in::Place) -> Option<Option<Stamp>> {
    place
        .look()
        .ok()
        .map(|stamps| stamps.credentials().cloned())
}

/// Start `launcher`'s executable for `home` once `ready` says yes, and read
/// its answer within `timeout`. `Err`: nothing was started.
pub(super) fn query(
    home: &Home,
    claude_config_dir: &ClaudeConfigDir,
    launcher: &Launcher,
    timeout: Duration,
    cancel: crate::http::Cancel<'_>,
    ready: Ready<'_>,
) -> Result<Result<Answer, String>, Unstarted> {
    let started = Instant::now();
    if crate::http::cancelled(cancel) {
        return Err(Unstarted::Failed(CANCELLED.into()));
    }
    let mut command = Command::new(&launcher.program);
    #[cfg(test)]
    command.envs(launcher.inherit.iter().map(|(name, value)| (name, value)));
    command
        .args(&launcher.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Do not accidentally substitute credentials inherited from the monitor's
    // host environment for the identity managed by this home.
    let variable = launcher.child.home_variable();
    let (inherited, output, exchange, exit_grace) = match launcher.child {
        Executable::Codex => {
            command.current_dir(&home.path).env(variable, &home.path);
            (
                &[
                    "OPENAI_API_KEY",
                    "CODEX_API_KEY",
                    "OPENAI_ACCESS_TOKEN",
                    "CODEX_ACCESS_TOKEN",
                    "CHATGPT_ACCESS_TOKEN",
                    "ACCESS_TOKEN",
                ][..],
                CODEX_OUTPUT,
                Exchange::Codex {
                    home,
                    expected: 0,
                    plan: None,
                },
                Duration::ZERO,
            )
        }
        Executable::Claude => {
            // A neutral directory: nothing project-scoped is picked up, and
            // the home itself is not registered as a project.
            command.current_dir(std::env::temp_dir());
            // The account file this reads is the one the sign-in check reads.
            match claude_config_dir {
                ClaudeConfigDir::Unset => command.env_remove(variable),
                ClaudeConfigDir::Set(dir) => command.env(variable, dir),
            };
            command.env("DISABLE_AUTOUPDATER", "1");
            crate::claude_sign_in::without_other_sign_ins(&mut command);
            (
                &[
                    // Markers of an enclosing Claude Code session.
                    "CLAUDECODE",
                    "CLAUDE_CODE_ENTRYPOINT",
                    "CLAUDE_CODE_SSE_PORT",
                ][..],
                CLAUDE_OUTPUT,
                Exchange::Claude {
                    home,
                    usage_sent: false,
                    plan: None,
                },
                CLAUDE_EXIT_GRACE,
            )
        }
    };
    for key in inherited {
        command.env_remove(key);
    }
    command.env(
        crate::platform::USAGE_QUERY_VARIABLE,
        crate::platform::USAGE_QUERY_MARK,
    );
    #[cfg(test)]
    if let Some(mode) = &launcher.mock {
        command
            .env("TTAM_TEST_USAGE_MOCK", mode)
            .env("TTAM_TEST_USAGE_HOME", &home.path);
    }
    // The pass's look decides what is reported. This one exists only so
    // that no provider program runs in a home that is not there at this
    // moment: the provider would make it, and a sign-in missing with it
    // reads as signed out.
    if crate::homes::Looks::default().presence(&home.path) != Presence::There {
        return Err(Unstarted::Failed(HOME_NOT_THERE.into()));
    }
    if !ready() {
        return Err(Unstarted::NotReady);
    }
    // The sign-in may have changed while `ready` looked.
    if crate::http::cancelled(cancel) {
        return Err(Unstarted::Failed(CANCELLED.into()));
    }
    let process =
        ProcessTree::spawn(&mut command).map_err(|_| Unstarted::Failed(NOT_STARTED.into()))?;
    Ok(converse(
        process, exchange, output, exit_grace, started, timeout, cancel,
    ))
}

/// Hold the exchange of the query process `process`, started at `started`,
/// until it answers or `timeout` has passed, then end it.
fn converse(
    mut process: ProcessTree,
    mut exchange: Exchange<'_>,
    output: Output,
    exit_grace: Duration,
    started: Instant,
    timeout: Duration,
    cancel: crate::http::Cancel<'_>,
) -> Result<Answer, String> {
    let mut stdin = process
        .child
        .stdin
        .take()
        .ok_or("Account server stdin is unavailable.")?;
    let stdout = process
        .child
        .stdout
        .take()
        .ok_or("Account server stdout is unavailable.")?;
    let stderr = process
        .child
        .stderr
        .take()
        .ok_or("Account server stderr is unavailable.")?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // An unusual descendant can detach from the process group while still
        // inheriting a pipe. Nonblocking reads let cleanup stop our readers
        // without waiting on, or killing, that now-unattributable process.
        for fd in [stdout.as_raw_fd(), stderr.as_raw_fd()] {
            // SAFETY: these descriptors belong to the live owned pipe handles.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            {
                return Err("Account server pipes could not be bounded.".into());
            }
        }
    }
    let (sender, receiver) = mpsc::sync_channel(32);
    let err_sender = sender.clone();
    let stop_readers = Arc::new(AtomicBool::new(false));
    let out_stop = stop_readers.clone();
    let err_stop = stop_readers.clone();
    let out_worker = thread::spawn(move || read_pipe(stdout, Some(output), sender, out_stop));
    let err_worker = thread::spawn(move || read_pipe(stderr, None, err_sender, err_stop));
    let result = (|| -> Result<Answer, String> {
        let send = |stdin: &mut std::process::ChildStdin, message: &[u8]| {
            stdin
                .write_all(message)
                .and_then(|_| stdin.flush())
                .map_err(|_| "Account server request could not be written.".to_owned())
        };
        send(&mut stdin, exchange.first())?;
        loop {
            if crate::http::cancelled(cancel) {
                return Err(CANCELLED.into());
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err("Account refresh timed out after its bounded deadline.".into());
            }
            match receiver.recv_timeout(remaining.min(Duration::from_millis(25))) {
                Ok(PipeEvent::Line(line)) => match exchange.line(&line, now_ms())? {
                    Step::Skip => {}
                    Step::Send(messages) => {
                        for message in messages {
                            send(&mut stdin, message)?;
                        }
                    }
                    Step::Done(answer) => return Ok(answer),
                },
                Ok(PipeEvent::Failed(error)) => return Err(error.into()),
                Ok(PipeEvent::Eof) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("Account server closed before the account query completed.".into());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    })();
    drop(stdin);
    if matches!(result, Ok(Answer::Reading(_))) {
        // With its input closed Claude Code ends the session and saves its
        // own state. Let it finish that write instead of killing it midway.
        let closed = Instant::now();
        while closed.elapsed() < exit_grace && !crate::http::cancelled(cancel) && !process.exited()
        {
            // Keep draining, so a full pipe cannot hold the exit up.
            if matches!(
                receiver.recv_timeout(Duration::from_millis(10)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ) {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
    process.cleanup();
    stop_readers.store(true, Ordering::Relaxed);
    // Drop the receiver first so a bounded-channel sender cannot block a join.
    drop(receiver);
    let _ = out_worker.join();
    let _ = err_worker.join();
    result
}
