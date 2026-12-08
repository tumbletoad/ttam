//! `ttam web`: a browser view on 127.0.0.1, guarded by a per-run token, whose
//! page can end a session after confirmation. It runs in the foreground until
//! Ctrl-C, and a pass runs only when an open page asks for one.
//!
//! The end is the machine interface's: a signal sets the stop flag, which
//! stops the pass in progress and wakes the thread that exits the process
//! within a quarter second. Before that, the waiting requests are answered
//! `shutting_down`, the accept loop is woken to leave, and the pass thread
//! drops the collector. Windows keeps its default Ctrl-C, which ends the
//! process and, with it, the job its account queries run in.

mod act;
mod assets;
mod gate;
mod head;
mod hub;
mod peer;
mod respond;
mod server;
mod setup;

use crate::config::Config;
use hub::{Collected, Hub, Pace};
use std::convert::Infallible;
use std::io::{self, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::{Arc, OnceLock, atomic::AtomicBool, mpsc};
use std::time::{Duration, Instant};
use ttam_core::live_usage::Admission;
use ttam_core::machine::{self, Ending, Event};
use ttam_core::model::UsageMode;
use ttam_core::watch::Watch;

/// How long the end waits to connect to its own port, which wakes the
/// accept loop.
const WAKE: Duration = Duration::from_millis(100);

/// Serve the page on a port of the system's choosing until the end. With
/// `demo`, `config` is the demo's, every pass is the demo snapshot and the
/// page ends nothing.
pub fn run(config: Config, demo: bool) -> io::Result<Infallible> {
    #[cfg(windows)]
    if !demo && let Some(why) = refuse_elevated(ttam_core::platform::elevated()) {
        return Err(io::Error::other(why));
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let address = listener.local_addr()?;
    let mut owners = peer::Owners::new();
    server::check_start(&listener, &mut owners)?;
    let mut random = [[0; 32]; 2];
    getrandom::fill(random.as_flattened_mut())
        .map_err(|error| io::Error::other(format!("no random token: {error}")))?;
    let [token, run] = random;
    let token = gate::Token::from_random(token);
    // The link carries the mark's fingerprint, never the mark, which only
    // answers to the token carry: what the page takes it from, and what that
    // guards, is in docs/design.md ("The web view").
    let run = String::from_utf8(gate::hex(run).to_vec()).expect("hex digits are ASCII");
    let fingerprint = ring::digest::digest(&ring::digest::SHA256, run.as_bytes());
    let fingerprint = gate::hex(
        fingerprint
            .as_ref()
            .try_into()
            .expect("SHA-256 gives 32 bytes"),
    );
    let fingerprint = std::str::from_utf8(&fingerprint).expect("hex digits are ASCII");
    let link = format!(
        "http://{address}/#token={}&run={fingerprint}",
        token.as_str()
    );
    let stop = Arc::new(AtomicBool::new(false));
    let (events, received) = mpsc::channel();
    let (ending, exit) = Ending::exiting(Arc::clone(&stop), events);
    machine::watch_signals(&ending)?;
    let (alive, settled) = mpsc::channel::<Infallible>();
    exit.start("ttam", move |deadline| {
        let _ = settled.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    });
    let pace = Pace {
        interval: config.settings.interval,
        wait: Duration::from_millis(crate::ui::stale_after(config.settings.interval)),
    };
    let hub = Arc::new(Hub::new(pace));
    let site = gate::Site::new(address.port(), token);
    let setup = setup::answer(&config, demo);
    let lineage = if demo {
        Arc::new(OnceLock::from(Vec::new()))
    } else {
        crate::confirm::read_lineage(crate::confirm::spawn, ttam_core::platform::monitor_lineage)
    };
    let desk = act::Desk::new(
        Arc::clone(&hub),
        lineage,
        Arc::clone(&stop),
        demo,
        act::Seams::default(),
    );
    let watch = Watch::new();
    let server = Arc::new(server::Server::new(
        site,
        Arc::clone(&hub),
        setup,
        run,
        desk,
        Arc::clone(&stop),
        Arc::clone(&watch),
    ));
    let accepting = {
        let alive = alive.clone();
        machine::spawn("ttam-web-accept", &ending, move || {
            server.accept(listener, alive, &mut owners);
        })?
    };
    let mut serving = None;
    if demo {
        serving = Some(serve(&hub, &ending, &watch, demo_passes())?);
    } else {
        // A rest that makes the page call a snapshot stale is a gap.
        machine::build(
            config.settings,
            Admission::Queued,
            &ending,
            pace.wait,
            &watch,
        )?;
    }
    let mut out = io::stdout().lock();
    writeln!(out, "TTAM web: {link}")?;
    writeln!(out, "This page can end sessions. Keep the link private.")?;
    writeln!(out, "Ctrl-C stops it.")?;
    out.flush()?;
    drop(out);
    while let Ok(event) = received.recv() {
        match event {
            Event::Ready(collector) => {
                serving = Some(serve(
                    &hub,
                    &ending,
                    &watch,
                    collector_passes(*collector, ending.clone()),
                )?);
            }
            Event::End => break,
            Event::Get(_) => {}
        }
    }
    hub.stop();
    let _ = TcpStream::connect_timeout(&address, WAKE);
    let _ = accepting.join();
    if let Some(serving) = serving {
        let _ = serving.join();
    }
    drop(alive);
    machine::wait_for_exit()
}

/// Why the run may not start, given whether this process is elevated, if
/// that is known. On Windows an elevated and an unelevated process run as
/// one user, and the owner check tells only users apart: the stop would run
/// with the server's rights for any program of the user that holds the link.
#[cfg(any(windows, test))]
fn refuse_elevated(elevated: Option<bool>) -> Option<&'static str> {
    match elevated {
        Some(false) => None,
        Some(true) => Some(
            "web does not run elevated: through the page, any program of yours that holds the \
             link, elevated or not, could end elevated agents. Run it from a terminal that is \
             not elevated",
        ),
        None => Some(
            "web cannot tell whether it runs elevated, so it does not start: through the page, \
             any program of yours that holds the link could end elevated agents. Run it from a \
             terminal that is not elevated",
        ),
    }
}

/// The thread that runs the passes `pass` makes, which owns the source,
/// with what they read watched by `watch`.
fn serve(
    hub: &Arc<Hub>,
    ending: &Ending,
    watch: &Arc<Watch>,
    mut pass: impl FnMut() -> Option<Collected> + Send + 'static,
) -> io::Result<std::thread::JoinHandle<()>> {
    let (hub, watch) = (Arc::clone(hub), Arc::clone(watch));
    machine::spawn("ttam-web-pass", ending, move || {
        let _watched = watch.install();
        hub.serve(&mut pass);
    })
}

/// The demo snapshot, its generation counted from the demo's own.
fn demo_passes() -> impl FnMut() -> Option<Collected> {
    let mut generation = None;
    move || {
        let mut snapshot = ttam_core::demo::snapshot();
        let next = generation.map_or(snapshot.generation, |last: u64| last + 1);
        generation = Some(next);
        snapshot.generation = next;
        Some(Collected::new(snapshot, false, UsageMode::Cached))
    }
}

/// The collector's passes, with live usage as in the terminal view. A pass
/// that the end cut short gives nothing.
fn collector_passes(
    mut collector: ttam_core::collector::Collector,
    ending: Ending,
) -> impl FnMut() -> Option<Collected> {
    let usage = if collector.queries_usage() {
        UsageMode::Live
    } else {
        UsageMode::Cached
    };
    move || {
        let snapshot = collector.collect_with(usage);
        (!ending.ended()).then(|| Collected::new(snapshot, collector.settling(), usage))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use respond::Refusal;

    #[test]
    fn a_pass_that_panics_ends_the_run_and_its_waiters_read_shutting_down() {
        let (events, received) = mpsc::channel();
        let ending = Ending::new(Arc::new(AtomicBool::new(false)), events);
        let hub = Arc::new(Hub::new(Pace {
            interval: Duration::from_millis(100),
            wait: Duration::from_secs(30),
        }));
        let serving = serve(&hub, &ending, &Watch::new(), || {
            panic!("synthetic failure in a pass")
        })
        .unwrap();
        let waiter = {
            let hub = Arc::clone(&hub);
            std::thread::spawn(move || hub.snapshot(|| false))
        };
        let ended = received.recv_timeout(Duration::from_secs(10));
        assert!(matches!(ended, Ok(Event::End)), "the run did not end");
        assert!(ending.ended());
        // What the run does at its end.
        hub.stop();
        assert_eq!(waiter.join().unwrap().unwrap_err(), Refusal::ShuttingDown);
        assert!(serving.join().is_err());
    }

    #[test]
    fn web_runs_only_where_the_process_is_known_not_to_be_elevated() {
        assert_eq!(refuse_elevated(Some(false)), None);
        let elevated = refuse_elevated(Some(true)).unwrap();
        assert!(elevated.contains("does not run elevated"), "{elevated}");
        let unknown = refuse_elevated(None).unwrap();
        assert!(unknown.contains("cannot tell"), "{unknown}");
        for why in [elevated, unknown] {
            assert!(why.contains("terminal that is not elevated"), "{why}");
            assert!(!why.contains("  "), "one space between words: {why}");
        }
    }
}
