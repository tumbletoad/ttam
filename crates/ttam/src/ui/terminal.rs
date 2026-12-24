//! The terminal while the live view has it: raw mode and the alternate screen,
//! given back on every way out, and the thread that reads the keys.

#[cfg(windows)]
use super::title;
#[cfg(any(windows, test))]
use super::{is_stale, view::Shown};
use anyhow::{Context as _, Result};
use crossterm::{
    cursor::{Hide, Show},
    event::{self, Event},
    execute,
    terminal::{
        ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    },
};
use std::{
    io::{self, Write},
    panic::{self, PanicHookInfo},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};
#[cfg(any(windows, test))]
use ttam_core::model::Agent;
use ttam_core::model::Snapshot;

type PanicHook = Box<dyn Fn(&PanicHookInfo<'_>) + Send + Sync + 'static>;

pub(super) struct TerminalGuard {
    raw: bool,
    alternate: bool,
    /// Dropped after the terminal is given back, so the messages it kept
    /// reach the normal screen.
    panics: Option<PanicGuard>,
}

impl TerminalGuard {
    pub(super) fn enter() -> Result<Self> {
        let mut guard = Self {
            raw: false,
            alternate: false,
            panics: None,
        };
        enable_raw_mode().context("could not enable terminal raw mode")?;
        guard.raw = true;
        // Mark first: an I/O error may occur after only part of this command.
        guard.alternate = true;
        // Cleared here rather than by ratatui's clear, which asks the
        // terminal for the cursor position and waits for the answer.
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            crossterm::terminal::Clear(ClearType::All),
            Hide
        )
        .context("could not enter terminal screen")?;
        guard.panics = Some(PanicGuard::install(restore_terminal));
        Ok(guard)
    }
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    #[cfg(windows)]
    title::give_back();
    let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.raw {
            let _ = disable_raw_mode();
        }
        #[cfg(windows)]
        title::give_back();
        if self.alternate {
            let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
        }
    }
}

/// Panic messages of other threads kept while the view owns the terminal.
pub(super) const KEPT_PANICS: usize = 8;

/// The panic hook while the live view owns the terminal. A panic of the
/// thread that installed it, which draws the view, gives the terminal back
/// before the earlier hook reports it. A panic of any other thread, a
/// worker's, leaves the terminal to the view, which goes on drawing: its
/// message is kept and printed once the guard goes, after the terminal is
/// given back, since a message written over the view would stay on screen
/// among its cells.
pub(super) struct PanicGuard {
    previous: Option<Arc<PanicHook>>,
    kept: Arc<Mutex<KeptPanics>>,
}

#[derive(Default)]
pub(super) struct KeptPanics {
    messages: Vec<String>,
    /// Panics beyond [`KEPT_PANICS`], whose messages are not kept.
    omitted: usize,
}

impl KeptPanics {
    pub(super) fn keep(&mut self, message: String) {
        if self.messages.len() < KEPT_PANICS {
            self.messages.push(message);
        } else {
            self.omitted += 1;
        }
    }

    /// What is printed once the terminal is given back.
    pub(super) fn lines(self) -> Vec<String> {
        let mut lines = self.messages;
        if self.omitted > 0 {
            lines.push(format!(
                "{} more panic messages of other threads were not kept",
                self.omitted
            ));
        }
        lines
    }
}

impl PanicGuard {
    pub(super) fn install(restore: fn()) -> Self {
        let owner = std::thread::current().id();
        let previous = Arc::new(panic::take_hook());
        let chained = previous.clone();
        let kept = Arc::new(Mutex::new(KeptPanics::default()));
        let keep = kept.clone();
        panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            if thread.id() == owner {
                restore();
                chained(info);
                return;
            }
            let mut message = format!("thread '{}' {info}", thread.name().unwrap_or("<unnamed>"));
            let backtrace = std::backtrace::Backtrace::capture();
            if backtrace.status() == std::backtrace::BacktraceStatus::Captured {
                message.push_str(&format!("\nstack backtrace:\n{backtrace}"));
            }
            let mut kept = keep.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            kept.keep(message);
        }));
        Self {
            previous: Some(previous),
            kept,
        }
    }

    pub(super) fn take_kept(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .kept
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
        .lines()
    }
}

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            // run() catches the event-loop unwind before dropping this guard.
            if !std::thread::panicking() {
                drop(panic::take_hook());
                match Arc::try_unwrap(previous) {
                    Ok(hook) => panic::set_hook(hook),
                    Err(hook) => panic::set_hook(Box::new(move |info| hook(info))),
                }
            }
        }
        let mut stderr = io::stderr().lock();
        for message in self.take_kept() {
            let _ = writeln!(stderr, "{message}");
        }
    }
}

pub(super) fn snapshot_version(snapshot: &Snapshot) -> (u64, u64) {
    (snapshot.generation, snapshot.captured_at_ms)
}

/// Terminal input, read on a thread of its own. Once the terminal is gone,
/// crossterm's read (0.29.0) sees end of file and reads again for ever, so
/// the view never waits inside it: it ends on the stop flag or on a draw that
/// fails, and the process takes the spinning thread with it. A blocked read
/// keeps crossterm's reader, so nothing on the view's thread asks the
/// terminal a question through crossterm; the background query reads
/// standard input itself, bounded, before this starts.
pub(super) struct Input {
    pub(super) ask: Sender<()>,
    pub(super) events: Receiver<io::Result<(Event, Instant)>>,
    pub(super) asked: bool,
}

impl Input {
    pub(super) fn start() -> Result<Self> {
        let (ask, asks) = mpsc::channel();
        let (send, events) = mpsc::channel();
        std::thread::Builder::new()
            .name("ttam-input".into())
            .spawn(move || {
                // One read per request: after the key that ends the view
                // nothing reads, and what the user types next reaches the
                // shell.
                for () in asks {
                    // A key already waiting in the channel must not age into
                    // a confirmation while a frame is being written.
                    let event = event::read().map(|event| (event, Instant::now()));
                    let failed = event.is_err();
                    if send.send(event).is_err() || failed {
                        break;
                    }
                }
            })
            .context("could not start reading terminal input")?;
        Ok(Self {
            ask,
            events,
            asked: false,
        })
    }

    /// The next event within `timeout`, if one came.
    pub(super) fn next(&mut self, timeout: Duration) -> Result<Option<(Event, Instant)>> {
        let stopped = || anyhow::anyhow!("terminal input stopped");
        if !self.asked {
            self.ask.send(()).map_err(|_| stopped())?;
            self.asked = true;
        }
        match self.events.recv_timeout(timeout) {
            Ok(event) => {
                self.asked = false;
                Ok(Some(event?))
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(stopped()),
        }
    }
}

/// The terminal's title: how many sessions wait for you, failed and work, as
/// the top bar counts them, before the name, which a narrow tab cuts. Counts
/// from a stale snapshot say so first.
#[cfg(any(windows, test))]
pub(super) fn title_text(snapshot: &Snapshot, at_ms: u64, interval: Duration) -> String {
    let mut text = String::new();
    if is_stale(snapshot, at_ms, interval) {
        text += "stale · ";
    }
    for state in [Shown::Waiting, Shown::Failed, Shown::Working] {
        let of_state = |agent: &&Agent| Shown::of(agent, at_ms) == state;
        let count = snapshot.agents.iter().filter(of_state).count();
        if count > 0 {
            text += &format!("{count} {} · ", state.label());
        }
    }
    text + "TTAM"
}
