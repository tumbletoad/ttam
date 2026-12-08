//! The passes of `ttam web`, shared by every page. A page asks again one
//! interval after the pass of its last answer began, so the pages that are
//! open converge on one phase; a pass runs only when a page asks, and every
//! request that comes while it runs gets its snapshot. A pass that has not
//! begun is dropped once no request waits for it, since a pass can start
//! account queries; one that has begun finishes and becomes the newest.

use super::respond::Refusal;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use ttam_core::machine::lines;
use ttam_core::model::{Snapshot, UsageMode};

/// How often a request that waits for a pass looks whether it stands still.
const LOOK: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug)]
pub(crate) struct Pace {
    pub(crate) interval: Duration,
    /// The longest a request waits for a pass: the age at which the page
    /// calls a snapshot stale.
    pub(crate) wait: Duration,
}

impl Pace {
    /// A request this soon after the newest pass began gets that pass: a
    /// page's timer that fires a little early still joins the others.
    fn fresh(self) -> Duration {
        self.interval * 9 / 10
    }
}

/// What one pass gives: its snapshot, and the line written from it once for
/// every request it answers.
#[derive(Debug)]
pub(crate) struct Collected {
    line: Arc<str>,
    snapshot: Snapshot,
    settling: bool,
}

impl Collected {
    pub(crate) fn new(snapshot: Snapshot, settling: bool, usage: UsageMode) -> Self {
        Self {
            line: lines::snapshot(None, settling, usage, &snapshot).into(),
            snapshot,
            settling,
        }
    }
}

/// A finished pass. Only the hub makes one, so its line is always written
/// from its snapshot.
#[derive(Debug)]
pub(crate) struct Published {
    number: u64,
    began: Instant,
    pub(crate) line: Arc<str>,
    pub(crate) snapshot: Snapshot,
    /// Whether the collector marked the pass as settling.
    pub(crate) settling: bool,
}

impl Published {
    fn reading(&self) -> Reading {
        Reading {
            line: Arc::clone(&self.line),
            began: self.began,
        }
    }
}

/// A finished pass as a reader gets it: its line, and when it began for the
/// next ask. Never its snapshot, so readers that are slow to take their
/// answer keep no snapshot alive.
#[derive(Debug)]
pub(crate) struct Reading {
    pub(crate) line: Arc<str>,
    began: Instant,
}

/// The pass asked for and not finished. A pass asked for runs also when
/// every request that waited for it has gone: at most one pass more.
#[derive(Debug)]
enum Pass {
    /// Not begun.
    Asked {
        number: u64,
    },
    Running {
        number: u64,
        began: Instant,
    },
}

#[derive(Debug, Default)]
struct State {
    current: Option<Pass>,
    newest: Option<Arc<Published>>,
    /// The passes asked for so far.
    asked: u64,
    stopped: bool,
}

/// What a request gets when it asks.
#[derive(Debug)]
enum Asked {
    Now(Result<Reading, Refusal>),
    /// Pass `number` once it finishes, or at `until` what there is then.
    Wait {
        number: u64,
        until: Instant,
    },
}

impl State {
    fn ask(&mut self, now: Instant, pace: Pace) -> Asked {
        if self.stopped {
            return Asked::Now(Err(Refusal::ShuttingDown));
        }
        let until = now + pace.wait;
        if let Some(Pass::Asked { number } | Pass::Running { number, .. }) = self.current {
            return Asked::Wait { number, until };
        }
        if let Some(newest) = &self.newest
            && now.saturating_duration_since(newest.began) < pace.fresh()
        {
            return Asked::Now(Ok(newest.reading()));
        }
        Asked::Wait {
            number: self.ask_pass(),
            until,
        }
    }

    /// Ask for the next pass, while none is asked for or running.
    fn ask_pass(&mut self) -> u64 {
        self.asked += 1;
        self.current = Some(Pass::Asked { number: self.asked });
        self.asked
    }

    /// What a request that waits for pass `number` until `until` gets at
    /// `now`, or `None` while it waits on. A pass that finished answers its
    /// own requests also when a later one has started by the time they
    /// look. While what the passes read stands still, `still`, it gets what
    /// there is at once.
    fn waited(
        &self,
        number: u64,
        until: Instant,
        now: Instant,
        still: bool,
    ) -> Option<Result<Reading, Refusal>> {
        let answer = match self.newest.as_deref() {
            _ if self.stopped => Err(Refusal::ShuttingDown),
            Some(newest) if newest.number >= number => Ok(newest.reading()),
            newest if now >= until || still => {
                newest.map(Published::reading).ok_or(Refusal::Starting)
            }
            _ => return None,
        };
        Some(answer)
    }

    /// Whether the pass thread takes a pass asked for, which begins `now`.
    fn take(&mut self, now: Instant) -> bool {
        match self.current {
            Some(Pass::Asked { number }) if !self.stopped => {
                self.current = Some(Pass::Running { number, began: now });
                true
            }
            _ => false,
        }
    }

    /// What a request that needs a pass begun at or after `since` gets at
    /// `now`, or `None` while it waits on. While it waits it asks for a
    /// pass when none is asked for or running; a running pass may have
    /// begun too early, so it asks again once that one ends. Past `until`
    /// it refuses whatever has come, since a waiter can get the lock late.
    fn after(
        &mut self,
        since: Instant,
        until: Instant,
        now: Instant,
    ) -> Option<Result<Arc<Published>, Refusal>> {
        match &self.newest {
            _ if self.stopped => Some(Err(Refusal::ShuttingDown)),
            _ if now >= until => Some(Err(Refusal::Starting)),
            Some(newest) if newest.began >= since => Some(Ok(Arc::clone(newest))),
            _ => {
                if self.current.is_none() {
                    self.ask_pass();
                }
                None
            }
        }
    }

    /// The pass taken has ended, with what it collected unless stop cut it
    /// short. Gives the publication it replaces, for the caller to drop
    /// once it has let go of the lock.
    fn finish(&mut self, collected: Option<Collected>) -> Option<Arc<Published>> {
        let (Some(Pass::Running { number, began }), Some(collected)) =
            (self.current.take(), collected)
        else {
            return None;
        };
        let Collected {
            line,
            snapshot,
            settling,
        } = collected;
        self.newest.replace(Arc::new(Published {
            number,
            began,
            line,
            snapshot,
            settling,
        }))
    }
}

pub(crate) struct Hub {
    pace: Pace,
    state: Mutex<State>,
    /// A pass asked for, a pass finished, or stop.
    changed: Condvar,
}

impl Hub {
    pub(crate) fn new(pace: Pace) -> Self {
        Self {
            pace,
            state: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The snapshot for one request, after a wait of at most the pace's,
    /// or what there is once `still` says that what the passes read, or the
    /// collector being built, stands still: that asks for no other pass.
    pub(crate) fn snapshot(&self, still: impl Fn() -> bool) -> Result<Reading, Refusal> {
        let mut state = self.lock();
        let (number, until) = match state.ask(Instant::now(), self.pace) {
            Asked::Now(answer) => return answer,
            Asked::Wait { number, until } => (number, until),
        };
        self.changed.notify_all();
        loop {
            let now = Instant::now();
            if let Some(answer) = state.waited(number, until, now, still()) {
                return answer;
            }
            // Only a request that waits looks, so a server nobody asks
            // spends nothing.
            let wait = until.saturating_duration_since(now).min(LOOK);
            state = match self.changed.wait_timeout(state, wait) {
                Ok((state, _)) => state,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
    }

    /// The first pass that begins at or after `since`, after a wait of at
    /// most the pace's. Unlike [`Self::snapshot`] it never answers with an
    /// earlier pass: past the wait it refuses with `starting`.
    pub(crate) fn after(&self, since: Instant) -> Result<Arc<Published>, Refusal> {
        let until = Instant::now() + self.pace.wait;
        let mut state = self.lock();
        loop {
            let now = Instant::now();
            let asked = state.asked;
            if let Some(answer) = state.after(since, until, now) {
                return answer;
            }
            if state.asked != asked {
                self.changed.notify_all();
            }
            let wait = until.saturating_duration_since(now);
            state = match self.changed.wait_timeout(state, wait) {
                Ok((state, _)) => state,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
    }

    /// The newest finished pass, without asking for one.
    pub(crate) fn newest(&self) -> Option<Arc<Published>> {
        self.lock().newest.clone()
    }

    /// Publish `collected` as a pass that began now, as the pass thread
    /// does. Only while no pass is asked for or running.
    #[cfg(test)]
    pub(crate) fn publish(&self, collected: Collected) {
        let mut state = self.lock();
        assert!(state.current.is_none(), "a pass is asked for or running");
        state.asked += 1;
        state.current = Some(Pass::Running {
            number: state.asked,
            began: Instant::now(),
        });
        let replaced = state.finish(Some(collected));
        drop(state);
        self.changed.notify_all();
        drop(replaced);
    }

    /// How long from `now` until the page that got `pass` asks again.
    pub(crate) fn next(&self, pass: &Reading, now: Instant) -> Duration {
        (pass.began + self.pace.interval).saturating_duration_since(now)
    }

    /// Every request waiting and every later one gets `shutting_down`, and
    /// [`Self::serve`] returns once its pass, if any, has ended.
    pub(crate) fn stop(&self) {
        self.lock().stopped = true;
        self.changed.notify_all();
    }

    /// Run each pass asked for by `pass`, which owns the source, until stop.
    /// `pass` gives nothing for a pass that stop cut short.
    pub(crate) fn serve(&self, mut pass: impl FnMut() -> Option<Collected>) {
        loop {
            {
                let mut state = self.lock();
                while !state.take(Instant::now()) {
                    if state.stopped {
                        return;
                    }
                    state = self
                        .changed
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            }
            let collected = pass();
            let replaced = self.lock().finish(collected);
            self.changed.notify_all();
            drop(replaced);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    const SECOND: Duration = Duration::from_secs(1);

    fn pace(interval: Duration) -> Pace {
        Pace {
            interval,
            wait: Duration::from_millis(crate::ui::stale_after(interval)),
        }
    }

    /// A test's own steady clock, in milliseconds from its start.
    struct Clock(Instant);

    impl Clock {
        fn new() -> Self {
            Self(Instant::now())
        }

        fn at(&self, ms: u64) -> Instant {
            self.0 + Duration::from_millis(ms)
        }
    }

    fn waits(asked: Asked) -> (u64, Instant) {
        match asked {
            Asked::Wait { number, until } => (number, until),
            Asked::Now(answer) => panic!("answered at once: {answer:?}"),
        }
    }

    fn now(asked: Asked) -> Result<Reading, Refusal> {
        match asked {
            Asked::Now(answer) => answer,
            Asked::Wait { number, .. } => panic!("waits for pass {number}"),
        }
    }

    /// A pass's result, named by its snapshot's host.
    fn collected(name: &str) -> Collected {
        let mut snapshot = Snapshot::empty();
        snapshot.host = name.to_owned();
        Collected::new(snapshot, false, UsageMode::Cached)
    }

    /// The next of the passes `passes` counts, named by its number.
    fn numbered(passes: &AtomicU64) -> Collected {
        collected(&(passes.fetch_add(1, Ordering::SeqCst) + 1).to_string())
    }

    /// The pass thread takes the pass asked for at `began`; it ends with a
    /// snapshot that names it.
    fn run(state: &mut State, began: Instant, line: &str) {
        assert!(state.take(began), "a pass was asked for");
        state.finish(Some(collected(line)));
    }

    /// The host of the snapshot a line was written from.
    fn host(line: &str) -> String {
        let line: serde_json::Value = serde_json::from_str(line).unwrap();
        line["snapshot"]["host"].as_str().unwrap().to_owned()
    }

    fn line(answer: Option<Result<Reading, Refusal>>) -> String {
        host(&answer.expect("answered").expect("a snapshot").line)
    }

    /// While what the passes read stands still, a request that waits gets
    /// what there is at once, before the first pass and after it, and asks
    /// for no other pass.
    #[test]
    fn a_request_gets_what_there_is_while_the_pass_stands_still() {
        let (t, pace) = (Clock::new(), pace(SECOND));
        let mut state = State::default();
        let (first, until) = waits(state.ask(t.at(0), pace));
        assert!(state.take(t.at(0)));
        assert!(state.waited(first, until, t.at(10), false).is_none());
        assert!(matches!(
            state.waited(first, until, t.at(10), true),
            Some(Err(Refusal::Starting))
        ));
        state.finish(Some(collected("1")));
        let (second, until) = waits(state.ask(t.at(5000), pace));
        assert!(state.take(t.at(5000)));
        assert!(state.waited(second, until, t.at(5010), false).is_none());
        assert_eq!(line(state.waited(second, until, t.at(5010), true)), "1");
        // A later request joins the pass that stands still.
        let (third, until) = waits(state.ask(t.at(5020), pace));
        assert_eq!(third, second);
        assert_eq!(line(state.waited(third, until, t.at(5020), true)), "1");
        assert_eq!(state.asked, 2, "no other pass");
    }

    #[test]
    fn requests_during_a_pass_share_it() {
        let (t, pace) = (Clock::new(), pace(SECOND));
        let mut state = State::default();
        let mut waiting = vec![waits(state.ask(t.at(0), pace))];
        assert!(state.take(t.at(0)));
        for ms in [100, 200, 300, 400] {
            waiting.push(waits(state.ask(t.at(ms), pace)));
        }
        assert!(!state.take(t.at(400)), "no second pass");
        state.finish(Some(collected("1")));
        for (number, until) in waiting {
            assert_eq!(line(state.waited(number, until, t.at(450), false)), "1");
        }
    }

    #[test]
    fn a_request_soon_after_a_pass_gets_it_and_asks_again_with_the_others() {
        let (t, pace) = (Clock::new(), pace(SECOND));
        let mut state = State::default();
        waits(state.ask(t.at(0), pace));
        run(&mut state, t.at(0), "1");
        let pass = now(state.ask(t.at(500), pace)).unwrap();
        assert_eq!(host(&pass.line), "1");
        let hub = Hub::new(pace);
        assert_eq!(hub.next(&pass, t.at(500)), SECOND / 2);
        assert_eq!(hub.next(&pass, t.at(1200)), Duration::ZERO);
        let (number, _) = waits(state.ask(t.at(950), pace));
        assert_eq!(number, 2, "a new pass at 0.95 intervals");
    }

    #[test]
    fn past_the_wait_a_request_gets_the_newest_or_starting() {
        let (t, pace) = (Clock::new(), pace(SECOND));
        let mut state = State::default();
        let (number, until) = waits(state.ask(t.at(0), pace));
        assert_eq!(until, t.at(3000));
        assert!(state.waited(number, until, t.at(2999), false).is_none());
        assert_eq!(
            state
                .waited(number, until, until, false)
                .unwrap()
                .unwrap_err(),
            Refusal::Starting
        );
        let (number, until) = waits(state.ask(t.at(3500), pace));
        run(&mut state, t.at(3500), "1");
        assert_eq!(line(state.waited(number, until, t.at(3600), false)), "1");
        let (number, until) = waits(state.ask(t.at(5000), pace));
        assert!(state.take(t.at(5000)));
        assert!(state.waited(number, until, t.at(7999), false).is_none());
        assert_eq!(
            line(state.waited(number, until, t.at(8000), false)),
            "1",
            "stale"
        );
    }

    /// Requests that ask while a pass is asked for wait for it, and once
    /// they have all gone it still runs, once.
    #[test]
    fn a_pass_asked_for_runs_once_after_its_requests_have_gone() {
        let (t, pace) = (Clock::new(), pace(SECOND));
        let mut state = State::default();
        let first = waits(state.ask(t.at(0), pace));
        let second = waits(state.ask(t.at(1000), pace));
        assert_eq!(first.0, second.0, "one pass asked for");
        assert!(state.waited(first.0, first.1, first.1, false).is_some());
        assert!(state.waited(second.0, second.1, second.1, false).is_some());
        assert!(state.take(t.at(4500)), "the pass asked for runs");
        assert!(!state.take(t.at(4500)), "once");
        state.finish(Some(collected("1")));
        assert_eq!(host(&now(state.ask(t.at(4600), pace)).unwrap().line), "1");
    }

    #[test]
    fn a_pass_begun_finishes_and_is_the_newest_after_its_requests_have_gone() {
        let (t, pace) = (Clock::new(), pace(SECOND));
        let mut state = State::default();
        let (number, until) = waits(state.ask(t.at(0), pace));
        assert!(state.take(t.at(2500)));
        assert!(state.waited(number, until, until, false).is_some());
        state.finish(Some(collected("1")));
        assert_eq!(host(&now(state.ask(t.at(3200), pace)).unwrap().line), "1");
    }

    #[test]
    fn a_long_pass_answers_its_own_requests_after_the_next_has_begun() {
        let (t, pace) = (Clock::new(), pace(SECOND));
        let mut state = State::default();
        let first = waits(state.ask(t.at(0), pace));
        assert!(state.take(t.at(0)));
        let joined = waits(state.ask(t.at(950), pace));
        state.finish(Some(collected("1")));
        let later = waits(state.ask(t.at(1500), pace));
        assert_eq!(later.0, 2);
        assert!(state.take(t.at(1500)));
        for (number, until) in [first, joined] {
            assert_eq!(line(state.waited(number, until, t.at(1501), false)), "1");
        }
        assert!(state.waited(later.0, later.1, t.at(1501), false).is_none());
    }

    /// The passes that start in a minute of pages that each ask at the due
    /// time of their last answer plus `late`, the first at 0 and the others
    /// `offsets` later, while a pass takes `took`.
    fn passes_in_a_minute(
        interval: Duration,
        late: Duration,
        took: Duration,
        offsets: &[Duration],
    ) -> u64 {
        let (t, pace) = (Clock::new(), pace(interval));
        let hub = Hub::new(pace);
        let ms = |d: Duration| d.as_millis() as u64;
        let mut state = State::default();
        // When each page asks next, and the requests that wait.
        let mut asks: BTreeMap<(u64, usize), ()> = [Duration::ZERO]
            .iter()
            .chain(offsets)
            .enumerate()
            .map(|(page, &offset)| ((ms(offset), page), ()))
            .collect();
        let mut waiting: Vec<(usize, u64, Instant)> = Vec::new();
        let mut running: Option<u64> = None;
        let mut started = 0;
        let answered = |page: usize, at: u64, pass: &Reading, asks: &mut BTreeMap<_, _>| {
            let due = at + ms(hub.next(pass, t.at(at)));
            asks.insert((due + ms(late), page), ());
        };
        loop {
            let ask = asks.keys().next().copied();
            if let Some(ends) = running
                && ask.is_none_or(|(at, _)| ends <= at)
            {
                state.finish(Some(collected("pass")));
                running = None;
                for (page, number, until) in std::mem::take(&mut waiting) {
                    let pass = state
                        .waited(number, until, t.at(ends), false)
                        .unwrap()
                        .unwrap();
                    answered(page, ends, &pass, &mut asks);
                }
                continue;
            }
            let Some((at, page)) = ask.filter(|&(at, _)| at < 60_000) else {
                return started;
            };
            asks.remove(&(at, page));
            match state.ask(t.at(at), pace) {
                Asked::Now(pass) => answered(page, at, &pass.unwrap(), &mut asks),
                Asked::Wait { number, until } => {
                    if state.take(t.at(at)) {
                        started += 1;
                        running = Some(at + ms(took));
                    }
                    waiting.push((page, number, until));
                }
            }
        }
    }

    #[test]
    fn pages_that_ask_late_or_out_of_phase_cost_one_pass_per_interval() {
        let late = Duration::from_millis(10);
        let took = Duration::from_millis(20);
        for interval in [Duration::from_millis(250), SECOND] {
            let expected = 60_000.0 / (interval + late).as_millis() as f64;
            for offsets in [&[][..], &[interval / 2]] {
                let passes = passes_in_a_minute(interval, late, took, offsets);
                assert!(
                    (passes as f64 - expected).abs() <= 1.0,
                    "{interval:?}, {} pages: {passes} passes, {expected:.1} expected",
                    offsets.len() + 1
                );
            }
        }
    }

    #[test]
    fn no_pass_runs_while_no_page_asks() {
        let hub = Arc::new(Hub::new(pace(Duration::from_millis(50))));
        let passes = Arc::new(AtomicU64::new(0));
        let serving = {
            let (hub, passes) = (Arc::clone(&hub), Arc::clone(&passes));
            std::thread::spawn(move || hub.serve(|| Some(numbered(&passes))))
        };
        assert_eq!(host(&hub.snapshot(|| false).unwrap().line), "1");
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(passes.load(Ordering::SeqCst), 1, "three idle intervals");
        assert_eq!(host(&hub.snapshot(|| false).unwrap().line), "2");
        hub.stop();
        serving.join().unwrap();
        assert_eq!(hub.snapshot(|| false).unwrap_err(), Refusal::ShuttingDown);
    }

    /// A page that asked before the source was ready and gave up at the
    /// wait bound leaves the one pass it asked for, and no more.
    #[test]
    fn a_request_that_gave_up_before_the_source_was_ready_starts_one_pass() {
        let hub = Arc::new(Hub::new(Pace {
            interval: Duration::from_millis(50),
            wait: Duration::from_millis(50),
        }));
        assert_eq!(hub.snapshot(|| false).unwrap_err(), Refusal::Starting);
        let passes = Arc::new(AtomicU64::new(0));
        let serving = {
            let (hub, passes) = (Arc::clone(&hub), Arc::clone(&passes));
            std::thread::spawn(move || hub.serve(|| Some(numbered(&passes))))
        };
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(passes.load(Ordering::SeqCst), 1, "no page asks again");
        hub.stop();
        serving.join().unwrap();
    }

    #[test]
    fn stop_answers_every_waiting_request_at_once() {
        let hub = Arc::new(Hub::new(pace(SECOND)));
        let (release, held) = mpsc::channel::<()>();
        let serving = {
            let hub = Arc::clone(&hub);
            std::thread::spawn(move || {
                hub.serve(|| {
                    let _ = held.recv();
                    None
                })
            })
        };
        let stopped = Arc::new(Mutex::new(None::<Instant>));
        let waiters: Vec<_> = (0..3)
            .map(|_| {
                let (hub, stopped) = (Arc::clone(&hub), Arc::clone(&stopped));
                std::thread::spawn(move || {
                    let answer = hub.snapshot(|| false);
                    let since = stopped
                        .lock()
                        .unwrap()
                        .expect("answered after stop")
                        .elapsed();
                    (answer.unwrap_err(), since)
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(100));
        *stopped.lock().unwrap() = Some(Instant::now());
        hub.stop();
        for waiter in waiters {
            let (refusal, since) = waiter.join().unwrap();
            assert_eq!(refusal, Refusal::ShuttingDown);
            assert!(since < Duration::from_millis(50), "{since:?}");
        }
        release.send(()).unwrap();
        serving.join().unwrap();
    }

    #[test]
    fn the_published_snapshot_is_the_one_its_line_was_written_from() {
        let hub = Arc::new(Hub::new(pace(Duration::from_millis(50))));
        let serving = {
            let hub = Arc::clone(&hub);
            std::thread::spawn(move || {
                hub.serve(|| {
                    let mut snapshot = Snapshot::empty();
                    snapshot.host = "written".to_owned();
                    snapshot.generation = 7;
                    Some(Collected::new(snapshot, true, UsageMode::Live))
                })
            })
        };
        let published = hub.after(Instant::now()).unwrap();
        hub.stop();
        serving.join().unwrap();
        assert_eq!(published.snapshot.host, "written");
        assert!(published.settling);
        let line: serde_json::Value = serde_json::from_str(&published.line).unwrap();
        assert_eq!(line["settling"], true);
        assert_eq!(line["usage"], "live");
        assert_eq!(line["snapshot"]["host"], "written");
        assert_eq!(line["snapshot"]["generation"], 7);
    }

    /// Runs `after` as [`Hub::after`] does, at the times a test gives.
    struct Later {
        since: Instant,
        until: Instant,
    }

    impl Later {
        fn new(since: Instant, pace: Pace) -> Self {
            Self {
                since,
                until: since + pace.wait,
            }
        }

        fn at(&mut self, state: &mut State, now: Instant) -> Option<Result<String, Refusal>> {
            let answer = state.after(self.since, self.until, now)?;
            Some(answer.map(|pass| pass.snapshot.host.clone()))
        }
    }

    #[test]
    fn a_wait_for_a_later_pass_never_answers_with_an_earlier_one() {
        let (t, pace) = (Clock::new(), pace(SECOND));
        let mut state = State::default();
        waits(state.ask(t.at(0), pace));
        run(&mut state, t.at(0), "1");
        let mut later = Later::new(t.at(100), pace);
        assert_eq!(later.at(&mut state, t.at(100)), None, "pass 1 began before");
        assert!(state.take(t.at(100)), "the wait asks for a pass");
        let reader = waits(state.ask(t.at(200), pace));
        assert_eq!(later.at(&mut state, t.at(3099)), None);
        assert_eq!(
            later.at(&mut state, later.until),
            Some(Err(Refusal::Starting)),
            "past the wait the newest is still the earlier pass"
        );
        state.finish(Some(collected("2")));
        assert_eq!(
            line(state.waited(reader.0, reader.1, t.at(3200), false)),
            "2",
            "the pass it asked for, begun, still finishes for the readers"
        );
    }

    #[test]
    fn a_wait_for_a_later_pass_skips_one_that_was_running_and_joins_one_asked_for() {
        let (t, pace) = (Clock::new(), pace(SECOND));
        let mut state = State::default();
        let reader = waits(state.ask(t.at(0), pace));
        assert!(state.take(t.at(50)));
        let mut later = Later::new(t.at(100), pace);
        assert_eq!(later.at(&mut state, t.at(100)), None);
        state.finish(Some(collected("began at 50")));
        assert_eq!(
            line(state.waited(reader.0, reader.1, t.at(400), false)),
            "began at 50"
        );
        assert_eq!(later.at(&mut state, t.at(400)), None, "it asks anew");
        let joined = waits(state.ask(t.at(1000), pace));
        assert!(state.take(t.at(1000)), "one pass for both");
        assert!(!state.take(t.at(1000)));
        state.finish(Some(collected("began at 1000")));
        assert_eq!(
            later.at(&mut state, t.at(1100)),
            Some(Ok("began at 1000".to_owned()))
        );
        assert_eq!(
            line(state.waited(joined.0, joined.1, t.at(1100), false)),
            "began at 1000"
        );
    }

    #[test]
    fn a_wait_for_a_later_pass_that_gives_up_leaves_one_pass_behind() {
        let (t, pace) = (Clock::new(), pace(SECOND));
        let mut state = State::default();
        let mut later = Later::new(t.at(0), pace);
        assert_eq!(later.at(&mut state, t.at(0)), None);
        assert_eq!(
            later.at(&mut state, later.until),
            Some(Err(Refusal::Starting))
        );
        assert!(state.take(t.at(3500)), "the pass it asked for runs");
        assert!(!state.take(t.at(3500)), "once");
    }

    /// A waiter that gets the lock only after its bound has run out refuses,
    /// even when a pass that qualifies finished meanwhile; stop comes first.
    #[test]
    fn a_wait_for_a_later_pass_that_has_run_out_refuses_a_pass_that_came_late() {
        let (t, pace) = (Clock::new(), pace(SECOND));
        let mut state = State::default();
        let mut later = Later::new(t.at(0), pace);
        assert_eq!(later.at(&mut state, t.at(0)), None);
        assert!(state.take(t.at(100)));
        state.finish(Some(collected("began at 100")));
        assert_eq!(
            later.at(&mut state, later.until),
            Some(Err(Refusal::Starting))
        );
        state.stopped = true;
        let mut stopped = Later::new(t.at(0), pace);
        assert_eq!(
            stopped.at(&mut state, t.at(200)),
            Some(Err(Refusal::ShuttingDown))
        );
    }

    /// A reader that holds its answer, as the connection of a slow client
    /// does, keeps no pass alive once a newer one is published: only the
    /// newest pass's snapshot is kept, however slow the readers.
    #[test]
    fn a_reader_holding_its_answer_keeps_no_earlier_pass_alive() {
        let hub = Arc::new(Hub::new(pace(SECOND)));
        let passes = Arc::new(AtomicU64::new(0));
        let serving = {
            let (hub, passes) = (Arc::clone(&hub), Arc::clone(&passes));
            std::thread::spawn(move || hub.serve(|| Some(numbered(&passes))))
        };
        let first = Arc::downgrade(&hub.after(Instant::now()).unwrap());
        let reader = hub.snapshot(|| false).unwrap();
        assert_eq!(host(&reader.line), "1");
        assert_eq!(hub.after(Instant::now()).unwrap().snapshot.host, "2");
        // The pass thread lets go of the pass it replaced after it wakes
        // the waiters, so it ends first.
        hub.stop();
        serving.join().unwrap();
        assert!(first.upgrade().is_none(), "the reader keeps pass 1 alive");
        drop(reader);
    }

    #[test]
    fn a_wait_for_a_later_pass_runs_one_and_meets_stop_at_once() {
        let hub = Arc::new(Hub::new(pace(SECOND)));
        let passes = Arc::new(AtomicU64::new(0));
        let serving = {
            let (hub, passes) = (Arc::clone(&hub), Arc::clone(&passes));
            std::thread::spawn(move || hub.serve(|| Some(numbered(&passes))))
        };
        assert_eq!(host(&hub.snapshot(|| false).unwrap().line), "1");
        let since = Instant::now();
        assert_eq!(hub.after(since).unwrap().snapshot.host, "2");
        assert_eq!(
            host(&hub.snapshot(|| false).unwrap().line),
            "2",
            "readers share it"
        );
        hub.stop();
        serving.join().unwrap();
        let stopped = Instant::now();
        assert_eq!(hub.after(stopped).unwrap_err(), Refusal::ShuttingDown);

        let hub = Arc::new(Hub::new(pace(SECOND)));
        let waiter = {
            let hub = Arc::clone(&hub);
            std::thread::spawn(move || hub.after(Instant::now()))
        };
        std::thread::sleep(Duration::from_millis(100));
        let stopped = Instant::now();
        hub.stop();
        assert_eq!(waiter.join().unwrap().unwrap_err(), Refusal::ShuttingDown);
        assert!(stopped.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn a_wait_for_a_later_pass_with_no_source_refuses_at_its_bound() {
        let wait = Duration::from_millis(150);
        let hub = Hub::new(Pace {
            interval: Duration::from_millis(50),
            wait,
        });
        let began = Instant::now();
        assert_eq!(hub.after(began).unwrap_err(), Refusal::Starting);
        assert!(began.elapsed() >= wait);
    }
}
