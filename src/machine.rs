//! The machine interface: `ttam query`, which answers a consumer's requests
//! for snapshots over standard input and output, and `ttam stream`, which
//! prints the same lines at an interval and reads nothing. Both are passive:
//! no action ever runs from them.
//!
//! The two share their lines ([`lines`]), the one writer of standard output
//! ([`output::Output`]) and the end: whatever ends them sets the stop flag of
//! the collector, so the pass in progress stops at its next check, and wakes
//! the thread that exits the process within [`END`]. `ttam web` shares the
//! lines and the end.

pub mod lines;
mod output;
mod query;
mod stream;

pub use query::run as query;
pub use stream::run as stream;

use crate::collector::Collector;
use crate::live_usage::Admission;
use crate::settings::Settings;
use crate::watch::Watch;
use lines::Get;
use std::io::Write;
use std::sync::{
    Arc, Mutex, OnceLock, PoisonError,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long a line may take to be written before the output counts as not
/// read.
const OUTPUT_STALL: Duration = Duration::from_secs(10);
/// How long the process may last after the end: the lines already queued
/// are written within it, or the output counts as not read.
const END: Duration = Duration::from_millis(250);

/// Why the machine interface ends. Every end but a panic exits with code 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndReason {
    /// The consumer closed standard input.
    InputClosed,
    /// The consumer sent `end`.
    EndRequest,
    /// Standard input could not be read.
    InputFailed,
    /// Standard output was closed.
    OutputClosed,
    /// A line could not be written within [`OUTPUT_STALL`].
    OutputStalled,
    /// SIGINT, SIGTERM or SIGHUP.
    Signal,
    /// A thread of the run panicked, and standard error has its message.
    Panic,
}

impl EndReason {
    /// Why the end was not the consumer's own, for standard error.
    fn diagnostic(self) -> Option<&'static str> {
        match self {
            Self::InputClosed | Self::EndRequest | Self::Signal | Self::Panic => None,
            Self::InputFailed => Some("standard input could not be read; ending"),
            Self::OutputClosed => Some("standard output was closed; ending"),
            Self::OutputStalled => Some("standard output took no line for 10 seconds; ending"),
        }
    }

    /// The exit code: a panic's is the one a panic of the main thread gives.
    fn code(self) -> i32 {
        match self {
            Self::Panic => 101,
            _ => 0,
        }
    }
}

/// What the loop that serves waits on.
pub(crate) enum Event {
    Get(Get),
    /// The collector, built apart from that loop.
    Ready(Box<Collector>),
    End,
}

/// Build the collector, whose live passes admit usage queries as
/// `admission` says, on its own thread and hand it over as an event.
/// Building can take seconds, for example while a virus scanner checks a
/// provider executable that live usage resolves, and an end must not wait
/// for it: a collector being built has started no process.
pub(crate) fn build(
    settings: Settings,
    admission: Admission,
    ending: &Ending,
    gap: Duration,
    watch: &Arc<Watch>,
) -> std::io::Result<()> {
    let (stop, events) = (Arc::clone(&ending.stop), ending.events.clone());
    let watch = Arc::clone(watch);
    spawn("ttam-build", ending, move || {
        // The passes read only once the collector is handed over, so what
        // they read and what building it reads are one watch.
        let _watched = watch.install();
        let collector = Collector::with_stop(settings, admission, stop, gap);
        let _ = events.send(Event::Ready(Box::new(collector)));
    })
    .map(drop)
}

/// Write a `waiting` line on `output` for each stall of the passes `watch`
/// watches, before the pass reads on, until the end. `request` is the ID
/// of the request the pass in progress answers.
fn tell_waiting(
    watch: &Arc<Watch>,
    output: &output::Output,
    ending: &Ending,
    request: Arc<Mutex<Option<lines::RequestId>>>,
) -> std::io::Result<()> {
    // The end closes the watch, which ends the thread's wait.
    let _ = ending.watch.set(Arc::clone(watch));
    if ending.ended() {
        watch.close();
    }
    let (watch, output) = (Arc::clone(watch), output.clone());
    spawn("ttam-waiting", ending, move || {
        crate::watch::tell_stalls(&watch, |stall| {
            let id = *request.lock().unwrap_or_else(PoisonError::into_inner);
            output.send(lines::waiting(id, stall));
        });
    })
    .map(drop)
}

/// Start a thread whose panic ends the run with the code of a panic: the
/// run waits for what the thread would have sent or done, and would wait
/// on for good.
pub(crate) fn spawn(
    name: &str,
    ending: &Ending,
    work: impl FnOnce() + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    struct EndsOnPanic(Ending);
    impl Drop for EndsOnPanic {
        fn drop(&mut self) {
            if std::thread::panicking() {
                self.0.end(EndReason::Panic);
            }
        }
    }
    let guard = EndsOnPanic(ending.clone());
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _guard = guard;
            work();
        })
}

/// Ends the machine interface from any thread, at once.
#[derive(Clone)]
pub(crate) struct Ending {
    /// The collector's stop flag.
    stop: Arc<AtomicBool>,
    events: mpsc::Sender<Event>,
    /// Wakes the thread that exits the process, with the reason.
    exit: Option<mpsc::Sender<EndReason>>,
    /// The watch whose stalls are told as `waiting` lines, closed at the
    /// end.
    watch: Arc<OnceLock<Arc<Watch>>>,
}

impl Ending {
    pub(crate) fn new(stop: Arc<AtomicBool>, events: mpsc::Sender<Event>) -> Self {
        Self {
            stop,
            events,
            exit: None,
            watch: Arc::default(),
        }
    }

    /// An ending that exits the process within [`END`] of the end, from a
    /// thread of its own, whatever the pass in progress is doing: one
    /// ownership question cannot be interrupted, and on a loaded Windows
    /// machine one took over two seconds. Nothing a pass holds needs
    /// cleaning up but the account query processes, which
    /// [`crate::live_usage::exit`] ends.
    pub(crate) fn exiting(stop: Arc<AtomicBool>, events: mpsc::Sender<Event>) -> (Self, Exit) {
        let (exit, ended) = mpsc::channel();
        let ending = Self {
            exit: Some(exit),
            ..Self::new(stop, events)
        };
        (ending, Exit(ended))
    }

    pub(crate) fn end(&self, reason: EndReason) {
        let first = !self.stop.swap(true, Ordering::SeqCst);
        let _ = self.events.send(Event::End);
        if let Some(watch) = self.watch.get() {
            watch.close();
        }
        if first && let Some(exit) = &self.exit {
            let _ = exit.send(reason);
        }
    }

    pub(crate) fn ended(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

/// The thread that exits the process, before it is started.
pub(crate) struct Exit(mpsc::Receiver<EndReason>);

impl Exit {
    /// Exit once the end comes, after `settle` and the diagnostic, each
    /// given until [`END`] after the end. `settle` gets that deadline and
    /// returns once what the end still writes is written.
    pub(crate) fn start(self, settle: impl FnOnce(Instant) + Send + 'static) {
        std::thread::spawn(move || {
            let Ok(reason) = self.0.recv() else {
                return;
            };
            let deadline = Instant::now() + END;
            // Apart, so that a standard error nobody reads cannot hold the
            // exit.
            let diagnosed = reason.diagnostic().map(|message| {
                let (done, diagnosed) = mpsc::channel();
                std::thread::spawn(move || {
                    let _ = writeln!(std::io::stderr(), "ttam: {message}");
                    let _ = done.send(());
                });
                diagnosed
            });
            settle(deadline);
            if let Some(diagnosed) = diagnosed {
                let _ = diagnosed.recv_timeout(deadline.saturating_duration_since(Instant::now()));
            }
            crate::live_usage::exit(reason.code())
        });
    }
}

/// Wait for the exit thread, which ends the process within [`END`] of the
/// end: the loop that serves returns only after an end.
pub(crate) fn wait_for_exit() -> ! {
    loop {
        std::thread::park();
    }
}

/// On Unix, SIGINT, SIGTERM and SIGHUP end the interface as the end of input
/// does. Windows has no such signals for a process without a console. Done
/// before `hello`, so a consumer that has read it can rely on a clean end.
pub(crate) fn watch_signals(ending: &Ending) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
        let unwatched = |error: std::io::Error| {
            std::io::Error::new(
                error.kind(),
                format!("SIGINT, SIGTERM and SIGHUP could not be watched: {error}"),
            )
        };
        let mut signals =
            signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP]).map_err(unwatched)?;
        let ending = ending.clone();
        std::thread::Builder::new()
            .name("ttam-signals".into())
            .spawn(move || {
                if signals.forever().next().is_some() {
                    ending.end(EndReason::Signal);
                }
            })
            .map_err(unwatched)?;
    }
    #[cfg(not(unix))]
    let _ = ending;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ending, what it sends the loop that serves, and the reason it
    /// hands the thread that would exit.
    fn ending() -> (Ending, mpsc::Receiver<Event>, mpsc::Receiver<EndReason>) {
        let (events, received) = mpsc::channel();
        let (exit, reason) = mpsc::channel();
        let ending = Ending {
            exit: Some(exit),
            ..Ending::new(Arc::new(AtomicBool::new(false)), events)
        };
        (ending, received, reason)
    }

    #[test]
    fn a_thread_of_the_run_that_panics_ends_it_with_the_code_of_a_panic() {
        let (ending, received, reason) = ending();
        let thread = spawn("ttam-test", &ending, || panic!("synthetic failure")).unwrap();
        assert!(thread.join().is_err());
        assert!(matches!(received.try_recv(), Ok(Event::End)));
        assert_eq!(reason.try_recv().unwrap().code(), 101);
        assert!(ending.ended());
    }

    #[test]
    fn a_thread_of_the_run_that_returns_ends_nothing() {
        let (ending, received, reason) = ending();
        spawn("ttam-test", &ending, || {}).unwrap().join().unwrap();
        assert!(received.try_recv().is_err());
        assert!(reason.try_recv().is_err());
        assert!(!ending.ended());
    }
}
