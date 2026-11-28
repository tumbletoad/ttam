//! The one writer of standard output: a bounded queue of lines, a thread
//! that writes and flushes each, and a watch on how long a write takes.

use super::{EndReason, Ending};
use std::io::Write;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

/// How many lines may wait for the writer.
pub(super) const QUEUE_LINES: usize = 8;
/// How often a line waiting for room checks for an end that came from
/// elsewhere: nothing wakes it then while the writer is stuck in a write.
const RECHECK: Duration = Duration::from_millis(50);

enum Item {
    Line(String),
    /// Every line queued before it is written.
    Drained(mpsc::Sender<()>),
}

/// Since when the writer has been writing its current line, if it is.
#[derive(Default)]
struct Writing {
    since: Mutex<Option<Instant>>,
    changed: Condvar,
    /// How often a line waited for room.
    #[cfg(test)]
    waited: std::sync::atomic::AtomicUsize,
}

#[derive(Clone)]
pub(super) struct Output {
    queue: mpsc::SyncSender<Item>,
    writing: Arc<Writing>,
    ending: Ending,
}

impl Output {
    /// Write lines to `out` from now on. A write that takes longer than
    /// `stall` and an output that is closed end the interface.
    pub(super) fn start(out: impl Write + Send + 'static, ending: Ending, stall: Duration) -> Self {
        let (queue, lines) = mpsc::sync_channel(QUEUE_LINES);
        let writing = Arc::new(Writing::default());
        {
            let (ending, writing) = (ending.clone(), writing.clone());
            std::thread::spawn(move || write_lines(out, &lines, &ending, &writing));
        }
        {
            let (ending, writing) = (ending.clone(), writing.clone());
            std::thread::spawn(move || watch(&writing, stall, &ending));
        }
        Self {
            queue,
            writing,
            ending,
        }
    }

    /// Queue one line, waiting for room while the queue is full. A full
    /// queue alone says nothing about the consumer: a burst of refusals
    /// fills it faster than a reader that keeps up can take them. Output
    /// that is not read holds a write, and the stall watch ends that. The
    /// wait also holds back reading the input, so a burst cannot grow
    /// without bound. Nothing is queued once the interface ends.
    pub(super) fn send(&self, line: String) {
        let mut item = Item::Line(line);
        loop {
            if self.ending.ended() {
                return;
            }
            // Holding the lock across the attempt means the writer's notice
            // that it took a line cannot fall between the attempt and the
            // wait.
            let Ok(since) = self.writing.since.lock() else {
                return;
            };
            match self.queue.try_send(item) {
                Ok(()) => return,
                Err(mpsc::TrySendError::Full(back)) => {
                    item = back;
                    #[cfg(test)]
                    self.writing
                        .waited
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = self.writing.changed.wait_timeout(since, RECHECK);
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    drop(since);
                    return self.ending.end(EndReason::OutputClosed);
                }
            }
        }
    }

    /// Wait until the lines already queued are written, at most until
    /// `deadline`: first for room in the queue, then for the writer to reach
    /// the marker behind them.
    pub(super) fn drain(&self, deadline: Instant) {
        let (done, drained) = mpsc::channel();
        let mut item = Item::Drained(done);
        loop {
            let Ok(since) = self.writing.since.lock() else {
                return;
            };
            match self.queue.try_send(item) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(back)) => {
                    item = back;
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return;
                    }
                    let _ = self.writing.changed.wait_timeout(since, left.min(RECHECK));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => return,
            }
        }
        let _ = drained.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
}

fn write_lines(
    mut out: impl Write,
    lines: &mpsc::Receiver<Item>,
    ending: &Ending,
    writing: &Writing,
) {
    let set = |since: Option<Instant>| {
        if let Ok(mut current) = writing.since.lock() {
            *current = since;
            writing.changed.notify_all();
        }
    };
    while let Ok(item) = lines.recv() {
        match item {
            Item::Line(line) => {
                set(Some(Instant::now()));
                let written = out.write_all(line.as_bytes()).and_then(|()| out.flush());
                set(None);
                if written.is_err() {
                    ending.end(EndReason::OutputClosed);
                    return;
                }
            }
            Item::Drained(done) => {
                // Taking it made room for a line that waits.
                set(None);
                let _ = done.send(());
            }
        }
    }
}

/// End the interface when one write takes longer than `stall`. It sleeps
/// while nothing is written.
fn watch(writing: &Writing, stall: Duration, ending: &Ending) {
    let Ok(mut since) = writing.since.lock() else {
        return;
    };
    loop {
        let current = *since;
        since = match current {
            None => match writing.changed.wait(since) {
                Ok(guard) => guard,
                Err(_) => return,
            },
            Some(started) => {
                let left = stall.saturating_sub(started.elapsed());
                if left.is_zero() {
                    // The end waits for the marks, which a line that waits
                    // for room here may come back to.
                    drop(since);
                    return ending.end(EndReason::OutputStalled);
                }
                match writing.changed.wait_timeout(since, left) {
                    Ok((guard, _)) => guard,
                    Err(_) => return,
                }
            }
        };
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::Event;
    use super::*;
    use std::sync::atomic::AtomicBool;

    impl Output {
        /// The write in progress has taken `by` longer than it has: the
        /// stall's deadline, without waiting for it.
        pub(in crate::machine) fn expire(&self, by: Duration) {
            if let Ok(mut since) = self.writing.since.lock()
                && let Some(started) = &mut *since
            {
                *started = started
                    .checked_sub(by)
                    .expect("a clock that goes back that far");
            }
            self.writing.changed.notify_all();
        }

        /// How often a line waited for room so far.
        pub(in crate::machine) fn waited(&self) -> usize {
            self.writing
                .waited
                .load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// A sink that keeps what it is given, or holds every write until
    /// `open` is set, or fails every write.
    #[derive(Clone, Default)]
    pub(in crate::machine) struct Sink {
        pub(in crate::machine) written: Arc<Mutex<Vec<u8>>>,
        open: Option<Arc<AtomicBool>>,
        broken: bool,
    }

    impl Write for Sink {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if self.broken {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            if let Some(open) = &self.open {
                while !open.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            self.written.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn ending() -> (Ending, mpsc::Receiver<Event>) {
        let (events, received) = mpsc::channel();
        (
            Ending::new(Arc::new(AtomicBool::new(false)), events),
            received,
        )
    }

    /// Whether the interface ended within a generous bound.
    fn ends(events: &mpsc::Receiver<Event>, within: Duration) -> bool {
        matches!(events.recv_timeout(within), Ok(Event::End))
    }

    #[test]
    fn lines_are_written_in_order_and_drained_before_the_end() {
        let (ending, events) = ending();
        let sink = Sink::default();
        let output = Output::start(sink.clone(), ending.clone(), Duration::from_secs(10));
        for n in 0..3 {
            output.send(format!("{n}\n"));
        }
        output.drain(Instant::now() + Duration::from_secs(10));
        assert_eq!(&*sink.written.lock().unwrap(), b"0\n1\n2\n");
        ending.end(EndReason::EndRequest);
        output.send("late\n".into());
        output.drain(Instant::now() + Duration::from_secs(10));
        assert_eq!(&*sink.written.lock().unwrap(), b"0\n1\n2\n");
        assert!(ends(&events, Duration::from_secs(1)));
    }

    #[test]
    fn a_closed_output_ends_the_interface() {
        let (ending, events) = ending();
        let sink = Sink {
            broken: true,
            ..Sink::default()
        };
        let output = Output::start(sink, ending.clone(), Duration::from_secs(10));
        output.send("hello\n".into());
        assert!(ends(&events, Duration::from_secs(10)));
        assert!(ending.ended());
    }

    #[test]
    fn a_write_that_stalls_ends_the_interface_and_the_end_never_waits_on_it() {
        let (ending, events) = ending();
        let open = Arc::new(AtomicBool::new(false));
        let sink = Sink {
            open: Some(open.clone()),
            ..Sink::default()
        };
        let output = Output::start(sink, ending.clone(), Duration::from_millis(200));
        let started = Instant::now();
        output.send("held\n".into());
        assert!(ends(&events, Duration::from_secs(10)));
        assert!(started.elapsed() >= Duration::from_millis(200));
        let draining = Instant::now();
        output.drain(Instant::now() + Duration::from_millis(100));
        assert!(draining.elapsed() < Duration::from_secs(5));
        open.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The output is not read for a moment while the queue is full, as a
    /// consumer that is busy when it ends the conversation leaves it.
    #[test]
    fn the_end_waits_for_room_and_writes_every_line_already_queued() {
        let (ending, _events) = ending();
        let open = Arc::new(AtomicBool::new(false));
        let sink = Sink {
            open: Some(open.clone()),
            ..Sink::default()
        };
        let output = Output::start(sink.clone(), ending.clone(), Duration::from_secs(10));
        // One line is held by the writer and QUEUE_LINES fill the queue.
        let expected: String = (0..=QUEUE_LINES).map(|n| format!("{n}\n")).collect();
        for n in 0..=QUEUE_LINES {
            output.send(format!("{n}\n"));
        }
        ending.end(EndReason::EndRequest);
        let opening = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            open.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        output.drain(Instant::now() + Duration::from_secs(10));
        assert_eq!(*sink.written.lock().unwrap(), expected.into_bytes());
        opening.join().unwrap();
    }

    #[test]
    fn a_burst_larger_than_the_queue_is_written_whole_to_an_output_that_is_read() {
        let (ending, events) = ending();
        let sink = Sink::default();
        let output = Output::start(sink.clone(), ending.clone(), Duration::from_secs(10));
        let expected: String = (0..QUEUE_LINES * 50).map(|n| format!("{n}\n")).collect();
        for n in 0..QUEUE_LINES * 50 {
            output.send(format!("{n}\n"));
        }
        let began = Instant::now();
        while sink.written.lock().unwrap().len() < expected.len() {
            assert!(!ending.ended(), "the burst ended the interface");
            assert!(
                began.elapsed() < Duration::from_secs(10),
                "lines are missing"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*sink.written.lock().unwrap(), expected.into_bytes());
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn lines_waiting_for_a_stalled_write_return_at_the_end() {
        let (ending, events) = ending();
        let open = Arc::new(AtomicBool::new(false));
        let sink = Sink {
            open: Some(open.clone()),
            ..Sink::default()
        };
        let output = Output::start(sink, ending.clone(), Duration::from_millis(300));
        let sending = {
            let output = output.clone();
            std::thread::spawn(move || {
                // One line is held by the writer, QUEUE_LINES wait, and the
                // rest wait for room until the stall ends the interface.
                for n in 0..QUEUE_LINES + 4 {
                    output.send(format!("{n}\n"));
                }
            })
        };
        assert!(ends(&events, Duration::from_secs(10)));
        let began = Instant::now();
        while !sending.is_finished() {
            assert!(began.elapsed() < Duration::from_secs(10), "a send hangs");
            std::thread::sleep(Duration::from_millis(5));
        }
        open.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}
