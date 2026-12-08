//! `ttam stream`: the lines of `ttam query` at an interval, one snapshot per
//! pass, reading nothing.

use super::lines;
use super::output::Output;
use super::{Ending, Event, OUTPUT_STALL};
use crate::collector::{Collector, DEFAULT_GAP};
use crate::live_usage::Admission;
use crate::model::UsageMode;
use crate::settings::Settings;
use crate::watch::Watch;
use std::convert::Infallible;
use std::io;
use std::sync::{Arc, atomic::AtomicBool, mpsc};
use std::time::{Duration, Instant};

/// Write a snapshot line per pass, the passes starting at least
/// `settings.interval` apart, until the output is not read or closed. A late
/// pass is not made up for.
pub fn run(settings: Settings) -> io::Result<Infallible> {
    let interval = settings.interval;
    let stop = Arc::new(AtomicBool::new(false));
    let (events, received) = mpsc::channel();
    let (ending, exit) = Ending::exiting(stop, events);
    super::watch_signals(&ending)?;
    let output = Output::start(io::stdout(), ending.clone(), OUTPUT_STALL);
    let queued = output.clone();
    exit.start("ttam", move |deadline| queued.drain(deadline));
    output.send(lines::hello());
    let watch = Watch::new();
    super::tell_waiting(&watch, &output, &ending, Arc::default())?;
    // A consumer's next pass may come a minute later, or never, so a
    // queue of usage queries would hardly move.
    super::build(settings, Admission::AtOnce, &ending, DEFAULT_GAP, &watch)?;
    let mut collector: Box<Collector> = match received.recv() {
        Ok(Event::Ready(collector)) => collector,
        _ => super::wait_for_exit(),
    };
    let usage = if collector.queries_usage() {
        UsageMode::Live
    } else {
        UsageMode::Cached
    };
    let _watched = watch.install();
    let pass = || {
        let snapshot = collector.collect_with(usage);
        lines::snapshot(None, collector.settling(), usage, &snapshot)
    };
    serve(pass, &output, &ending, &received, interval);
    super::wait_for_exit()
}

/// Write the line of each pass `pass` makes, the passes starting at least
/// `interval` apart, until the end.
fn serve(
    mut pass: impl FnMut() -> String,
    output: &Output,
    ending: &Ending,
    received: &mpsc::Receiver<Event>,
    interval: Duration,
) {
    while !ending.ended() {
        let began = Instant::now();
        let line = pass();
        if ending.ended() {
            break;
        }
        output.send(line);
        let rest = (began + interval).saturating_duration_since(Instant::now());
        // Only an end arrives here: nothing else sends once the collector
        // is ready.
        if !matches!(
            received.recv_timeout(rest),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::output::tests::Sink;
    use super::*;
    use crate::model::{Provider, Snapshot, now_ms};
    use crate::watch::test_support::stands_still_in;
    use crate::watch::{STILL, Subject, collecting, reading};

    /// A pass that stands still on one read gets one `waiting` line, written
    /// before its snapshot line, which names the read, or, for a step with
    /// no mark of its own, what the pass read before it.
    #[test]
    fn a_pass_that_stands_still_writes_one_waiting_line_then_its_snapshot() {
        for unnamed in [false, true] {
            pass_that_stands_still(unnamed);
        }
    }

    fn pass_that_stands_still(unnamed: bool) {
        let (events, received) = mpsc::channel();
        let ending = Ending::new(Arc::new(AtomicBool::new(false)), events);
        let sink = Sink::default();
        let output = Output::start(sink.clone(), ending.clone(), OUTPUT_STALL);
        let watch = Watch::new();
        super::super::tell_waiting(&watch, &output, &ending, Arc::default()).unwrap();
        let hold = watch.hold("codex:spare");
        // The step after the read, which answers once opened.
        let (open, step) = mpsc::channel::<()>();
        let serving = {
            let (watch, ending) = (Arc::clone(&watch), ending.clone());
            std::thread::spawn(move || {
                let _watched = watch.install();
                let pass = || {
                    collecting(|| {
                        reading(Subject::Home(Provider::Codex, "spare"), || {});
                        if unnamed {
                            let _ = step.recv();
                        }
                        lines::snapshot(None, false, UsageMode::Cached, &Snapshot::empty())
                    })
                };
                serve(pass, &output, &ending, &received, Duration::from_secs(3600));
            })
        };
        let lines = || -> Vec<serde_json::Value> {
            String::from_utf8(sink.written.lock().unwrap().clone())
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };
        let until = |count: usize| {
            crate::watch::test_support::until(&format!("{:?}", lines()), || lines().len() >= count);
        };
        let waited = if unnamed {
            hold.release();
            stands_still_in(&watch, "a step after codex:spare", STILL);
            "a step after codex:spare"
        } else {
            hold.entered();
            watch.expire(STILL);
            "codex:spare"
        };
        until(1);
        hold.release();
        drop(open);
        until(2);
        ending.end(super::super::EndReason::EndRequest);
        serving.join().unwrap();
        let lines = lines();
        let types: Vec<_> = lines.iter().map(|line| line["type"].clone()).collect();
        assert_eq!(types, ["waiting", "snapshot"]);
        assert_eq!(lines[0]["id"], serde_json::Value::Null);
        assert_eq!(lines[0]["subject"], waited);
        let since = lines[0]["since_ms"].as_u64().unwrap();
        assert!(since <= now_ms() - STILL.as_millis() as u64, "{since}");
    }
}
