//! Ending a session from the page, in two requests. An offer resolves a
//! row as the live view's `x` does and answers with the terminal's facts
//! and a single-use ticket. A confirm spends the ticket, waits for a pass
//! that began after it arrived, checks that what the person was shown still
//! holds, and ends the process as `ttam kill` does.
//!
//! The ticket is a secret that only an earlier answer of this run carried,
//! so no single request can end a process, and the one action slot keeps
//! two confirms from acting at once.

use super::gate::{self, Token};
use super::hub::{Hub, Published};
use super::respond::Refusal;
use crate::confirm;
use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant};
use ttam_core::kill::{self, Target};
use ttam_core::model::now_ms;
use ttam_core::platform::{GRACEFUL_STOP, Stop, TerminateReport};

/// How long after its offer a ticket can be spent.
const TICKET_LIFE: Duration = Duration::from_secs(60);
/// The most tickets open at once.
const MAX_TICKETS: usize = 8;
/// The most lines for the terminal that wait while standard error blocks.
const REPORT_LINES: usize = 16;

/// A pass the collector marked as settling may lack rows that end with the
/// process.
const SETTLING: kill::Refusal = kill::Refusal::Unverified(
    "this monitor's newest snapshot may be incomplete, so what else would end with the process is not known yet",
    "snapshot still settling",
);

/// The body of an offer.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EndAsk {
    row_id: String,
    owner: Owner,
    force: bool,
}

/// A row's owner as the snapshot names it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    pid: u32,
    started: String,
}

/// The body of a confirm.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EndConfirm {
    ticket: String,
}

/// What a confirm of this offer would end, in the terminal's words.
#[derive(Debug, Serialize)]
pub(crate) struct EndOffer {
    pub(crate) ticket: String,
    pub(crate) facts: Vec<(&'static str, String)>,
    pub(crate) forced: bool,
    pub(crate) demo: bool,
}

/// Why the row cannot be ended, in the terminal's words: in brief, and in
/// full.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct EndRefused {
    pub(crate) refused: String,
    pub(crate) reason: String,
}

impl From<&kill::Refusal> for EndRefused {
    fn from(refusal: &kill::Refusal) -> Self {
        Self {
            refused: refusal.brief(),
            reason: refusal.to_string(),
        }
    }
}

/// What a confirm did, in the terminal's words.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct EndOutcome {
    pub(crate) ok: bool,
    pub(crate) brief: String,
    pub(crate) text: String,
}

/// The answer to an offer, either way.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum Offered {
    Offer(EndOffer),
    Refused(EndRefused),
}

/// Ends a process: [`kill::execute`].
pub(crate) type Act = Box<dyn Fn(&Target, Stop) -> TerminateReport + Send + Sync>;

/// Writes one line for the person at the terminal, and may block.
pub(crate) type Say = Box<dyn Fn(&str) + Send + Sync>;

/// What the handler does to the world, which tests replace.
pub(crate) struct Seams {
    pub(crate) act: Act,
    /// Writes one line for the person at the terminal: standard error.
    pub(crate) say: Say,
    /// The clock of a ticket's life.
    pub(crate) now: Box<dyn Fn() -> Instant + Send + Sync>,
}

impl Default for Seams {
    fn default() -> Self {
        Self {
            act: Box::new(kill::execute),
            say: Box::new(|line| {
                let _ = writeln!(io::stderr(), "{line}");
            }),
            now: Box::new(Instant::now),
        }
    }
}

/// An offer not yet spent: what the person was shown.
struct Ticket {
    secret: Token,
    issued: Instant,
    target: Target,
    stop: Stop,
}

#[derive(Default)]
struct Held {
    /// Oldest first.
    tickets: Vec<Ticket>,
    /// The one action slot.
    acting: bool,
}

/// The offers and confirms of one run.
pub(crate) struct Desk {
    hub: Arc<Hub>,
    lineage: Arc<OnceLock<Vec<u32>>>,
    stop: Arc<AtomicBool>,
    demo: bool,
    act: Act,
    now: Box<dyn Fn() -> Instant + Send + Sync>,
    /// The lines for the terminal, which a thread of their own writes.
    report: mpsc::SyncSender<String>,
    held: Mutex<Held>,
}

impl Desk {
    pub(crate) fn new(
        hub: Arc<Hub>,
        lineage: Arc<OnceLock<Vec<u32>>>,
        stop: Arc<AtomicBool>,
        demo: bool,
        seams: Seams,
    ) -> Self {
        let Seams { act, say, now } = seams;
        let (report, lines) = mpsc::sync_channel::<String>(REPORT_LINES);
        // Without the thread its queue has no reader, and every line is
        // dropped.
        let _ = std::thread::Builder::new()
            .name("ttam-web-report".into())
            .spawn(move || {
                for line in lines {
                    say(&line);
                }
            });
        Self {
            hub,
            lineage,
            stop,
            demo,
            act,
            now,
            report,
            held: Mutex::default(),
        }
    }

    /// An offer to end the row the body names, resolved on the newest pass.
    pub(crate) fn offer(&self, body: &[u8]) -> Result<Offered, Refusal> {
        let ask: EndAsk = gate::json(body)?;
        if self.stop.load(Ordering::SeqCst) {
            return Err(Refusal::ShuttingDown);
        }
        let newest = self.hub.newest().ok_or(Refusal::Starting)?;
        let target = match self.resolve(&newest, &ask.row_id) {
            Ok(target) => target,
            Err(refusal) => return Ok(Offered::Refused((&refusal).into())),
        };
        // The row ID holds the process's identity, so the page names
        // another process only when it holds another row than this one.
        let process = target.process;
        if ask.owner.pid != process.pid || ask.owner.started != process.started.to_string() {
            return Err(Refusal::Changed);
        }
        let mut random = [0; 32];
        getrandom::fill(&mut random).map_err(|_| Refusal::Ticket)?;
        let secret = Token::from_random(random);
        let asked = if ask.force {
            Stop::Forced
        } else {
            Stop::Graceful
        };
        let stop = confirm::stop(asked, GRACEFUL_STOP);
        let offer = EndOffer {
            ticket: secret.as_str().into(),
            facts: confirm::facts(&target, stop, GRACEFUL_STOP, now_ms()),
            forced: stop == Stop::Forced,
            demo: self.demo,
        };
        let ticket = Ticket {
            secret,
            issued: (self.now)(),
            target,
            stop,
        };
        let mut held = self.lock();
        held.tickets
            .retain(|t| t.target.row_id != ticket.target.row_id);
        if held.tickets.len() >= MAX_TICKETS {
            held.tickets.remove(0);
        }
        held.tickets.push(ticket);
        Ok(Offered::Offer(offer))
    }

    /// A confirm of an offer, by its ticket: it acts only on a pass that
    /// began after it arrived, which must show what the offer showed.
    pub(crate) fn confirm(&self, body: &[u8]) -> Result<EndOutcome, Refusal> {
        let arrived = Instant::now();
        let confirm: EndConfirm = gate::json(body)?;
        let (ticket, _slot) = self.spend(confirm.ticket.as_bytes())?;
        let fresh = self.hub.after(arrived)?;
        let now = self
            .resolve(&fresh, &ticket.target.row_id)
            .map_err(|_| Refusal::Changed)?;
        // The start time only dates the uptime, which moves anyway; the
        // process's identity is compared whole.
        let undated = |target: &Target| Target {
            started_at_ms: None,
            ..target.clone()
        };
        if undated(&now) != undated(&ticket.target) {
            return Err(Refusal::Changed);
        }
        self.live(&ticket)?;
        let outcome = if self.demo {
            EndOutcome {
                ok: false,
                brief: confirm::DEMO_OUTCOME.into(),
                text: confirm::DEMO_OUTCOME.into(),
            }
        } else {
            let report = (self.act)(&now, ticket.stop);
            let (text, ok) = confirm::outcome_text(&now, ticket.stop, &report);
            EndOutcome {
                ok,
                brief: confirm::outcome_brief(&now, ticket.stop, &report),
                text,
            }
        };
        // Standard error can block, as a pipe that nobody reads does, and the
        // line must hold neither this answer nor the action slot. A line that
        // finds the queue full, or no thread to write it, is dropped: the
        // page has the outcome.
        let line = format!("ttam web: {}", outcome.brief);
        let _ = self.report.try_send(line.trim_end().to_owned());
        Ok(outcome)
    }

    /// The row on `pass` as the terminal resolves it. A settling pass may
    /// lack rows that end with the process, and without the lineage the
    /// process may be this monitor or its ancestor.
    fn resolve(&self, pass: &Published, row_id: &str) -> Result<Target, kill::Refusal> {
        let lineage = self.lineage.get().ok_or(confirm::NO_LINEAGE)?;
        if pass.settling {
            return Err(SETTLING);
        }
        kill::check_row(&pass.snapshot, row_id, lineage)
    }

    /// Under one lock: the ticket `presented` names, taken out so that no
    /// other confirm can spend it, and the action slot, before any wait.
    fn spend(&self, presented: &[u8]) -> Result<(Ticket, Slot<'_>), Refusal> {
        let mut held = self.lock();
        let at = held
            .tickets
            .iter()
            .position(|ticket| ticket.secret.is(presented))
            .ok_or(Refusal::Ticket)?;
        let ticket = held.tickets.remove(at);
        if self.expired(&ticket) {
            return Err(Refusal::Ticket);
        }
        if held.acting {
            return Err(Refusal::Busy);
        }
        held.acting = true;
        Ok((ticket, Slot(self)))
    }

    /// Whether the ticket may still act, after the wait.
    fn live(&self, ticket: &Ticket) -> Result<(), Refusal> {
        if self.expired(ticket) {
            Err(Refusal::Ticket)
        } else if self.stop.load(Ordering::SeqCst) {
            Err(Refusal::ShuttingDown)
        } else {
            Ok(())
        }
    }

    fn expired(&self, ticket: &Ticket) -> bool {
        (self.now)().saturating_duration_since(ticket.issued) >= TICKET_LIFE
    }

    fn lock(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The action slot, held from the spent ticket to the answer, and given
/// back on every way out, a panic included.
struct Slot<'a>(&'a Desk);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.lock().acting = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::hub::{Collected, Pace};
    use crate::web::respond;
    use serde_json::{Value, json};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use ttam_core::model::{
        Agent, Conversation, Liveness, OwnerProcess, ProcessKey, Provider, RowKind, Snapshot,
        UsageMode,
    };
    use ttam_core::platform::Termination;
    use ttam_core::wire::schema_check::{Schemas, WEB_API};

    fn key(pid: u32) -> ProcessKey {
        ProcessKey {
            pid,
            started: 134_000_000_000_000_000 + u64::from(pid),
        }
    }

    /// A Claude row of `kind` owned by `owner`, with no start time, so its
    /// facts do not move with the clock.
    fn row(id: &str, kind: RowKind, parent: Option<&str>, owner: ProcessKey) -> Agent {
        Agent {
            id: id.into(),
            parent_id: parent.map(str::to_owned),
            kind,
            provider: Provider::Claude,
            home_id: "claude-home".into(),
            profile: "claude".into(),
            conversation: Conversation::new(Provider::Claude, "claude-home", format!("s-{id}")),
            child_id: None,
            liveness: Liveness::Confirmed,
            name: format!("name {id}"),
            owner,
            shared_with: None,
            activity: ttam_core::model::Activity::Idle,
            activity_source: "synthetic".into(),
            activity_since_ms: None,
            timeline: Vec::new(),
            evidence: "synthetic".into(),
            project: Some("/synthetic/project".into()),
            surface: None,
            surface_source: None,
            model: None,
            effort: None,
            version: None,
            agent_type: None,
            last_activity_ms: None,
            last_tool: None,
            started_at_ms: None,
            usage: ttam_core::model::Usage::default(),
            notes: vec![],
            prompt: ttam_core::model::Prompt::Seen,
        }
    }

    /// One session per ID, each in a Claude CLI process of its own: 100,
    /// 101 and on, in order.
    fn sessions<S: AsRef<str>>(ids: &[S]) -> Snapshot {
        let mut snapshot = Snapshot::empty();
        for (pid, id) in (100..).zip(ids) {
            snapshot
                .agents
                .push(row(id.as_ref(), RowKind::Session, None, key(pid)));
        }
        label(snapshot)
    }

    /// Every row's process labelled as its provider's CLI.
    fn label(mut snapshot: Snapshot) -> Snapshot {
        for agent in &snapshot.agents {
            snapshot
                .owners
                .insert(agent.owner, OwnerProcess::cli(agent.provider));
        }
        snapshot
    }

    fn collected(snapshot: Snapshot) -> Collected {
        Collected::new(snapshot, false, UsageMode::Cached)
    }

    type Pass = Box<dyn FnOnce() -> Collected + Send>;

    struct Options {
        /// How long a confirm waits for its pass.
        wait: Duration,
        settling: bool,
        lineage: Option<Vec<u32>>,
        demo: bool,
        act: Act,
        /// Writes a line for the terminal in place of the recorder.
        say: Option<Say>,
    }

    impl Default for Options {
        fn default() -> Self {
            Self {
                wait: Duration::from_secs(60),
                settling: false,
                lineage: Some(vec![1, 2]),
                demo: false,
                act: Box::new(|_, _| TerminateReport {
                    outcome: Termination::Ended,
                    method: "synthetic",
                }),
                say: None,
            }
        }
    }

    /// A desk on a hub whose newest pass is a given snapshot, with a pass
    /// thread that runs each pass a test sends once a request asks for one.
    struct Rig {
        desk: Desk,
        hub: Arc<Hub>,
        stop: Arc<AtomicBool>,
        acted: Arc<AtomicUsize>,
        /// The lines written for the terminal, as they come, and those read.
        said: Mutex<(mpsc::Receiver<String>, Vec<String>)>,
        clock: Arc<Mutex<Instant>>,
        passes: Option<mpsc::Sender<Pass>>,
        serving: Option<JoinHandle<()>>,
        schemas: Schemas,
    }

    impl Rig {
        fn new(snapshot: Snapshot) -> Self {
            Self::with(snapshot, Options::default())
        }

        fn with(snapshot: Snapshot, options: Options) -> Self {
            let hub = Arc::new(Hub::new(Pace {
                interval: Duration::from_secs(1),
                wait: options.wait,
            }));
            hub.publish(Collected::new(
                snapshot,
                options.settling,
                UsageMode::Cached,
            ));
            let (passes, next) = mpsc::channel::<Pass>();
            let serving = {
                let hub = Arc::clone(&hub);
                std::thread::spawn(move || hub.serve(|| next.recv().ok().map(|pass| pass())))
            };
            let stop = Arc::new(AtomicBool::new(false));
            let acted = Arc::new(AtomicUsize::new(0));
            let (writes, said) = mpsc::channel();
            let clock = Arc::new(Mutex::new(Instant::now()));
            let seams = Seams {
                act: {
                    let (acted, act) = (Arc::clone(&acted), options.act);
                    Box::new(move |target, stop| {
                        acted.fetch_add(1, Ordering::SeqCst);
                        act(target, stop)
                    })
                },
                say: options.say.unwrap_or_else(|| {
                    Box::new(move |line| {
                        let _ = writes.send(line.to_owned());
                    })
                }),
                now: {
                    let clock = Arc::clone(&clock);
                    Box::new(move || *clock.lock().unwrap())
                },
            };
            let lineage = Arc::new(OnceLock::new());
            if let Some(read) = options.lineage {
                lineage.set(read).unwrap();
            }
            let desk = Desk::new(
                Arc::clone(&hub),
                lineage,
                Arc::clone(&stop),
                options.demo,
                seams,
            );
            Self {
                desk,
                hub,
                stop,
                acted,
                said: Mutex::new((said, Vec::new())),
                clock,
                passes: Some(passes),
                serving: Some(serving),
                schemas: Schemas::load(),
            }
        }

        /// The next pass a request asks for runs `pass`.
        fn next(&self, pass: impl FnOnce() -> Collected + Send + 'static) {
            self.passes.as_ref().unwrap().send(Box::new(pass)).unwrap();
        }

        /// The next pass a request asks for gives `snapshot`.
        fn then(&self, snapshot: Snapshot) {
            self.next(move || collected(snapshot));
        }

        fn advance(&self, by: Duration) {
            *self.clock.lock().unwrap() += by;
        }

        fn acted(&self) -> usize {
            self.acted.load(Ordering::SeqCst)
        }

        /// The lines written for the terminal so far.
        fn said(&self) -> Vec<String> {
            let mut said = self.said.lock().unwrap();
            let (writes, lines) = &mut *said;
            lines.extend(writes.try_iter());
            lines.clone()
        }

        /// The first `count` lines written for the terminal, which a thread
        /// of their own writes, once they are, and any written by then.
        fn said_at_least(&self, count: usize) -> Vec<String> {
            let mut said = self.said.lock().unwrap();
            let (writes, lines) = &mut *said;
            while lines.len() < count {
                let line = writes
                    .recv_timeout(Duration::from_secs(30))
                    .expect("a line for the terminal");
                lines.push(line);
            }
            lines.extend(writes.try_iter());
            lines.clone()
        }

        fn valid(&self, def: &str, value: &Value) {
            self.schemas.assert_valid(WEB_API, Some(def), value);
        }

        /// A refusal's body is one the page knows.
        fn refused<T>(&self, answer: Result<T, Refusal>) -> Result<T, Refusal> {
            if let Err(refusal) = &answer {
                let answer =
                    respond::respond(&respond::Answer::Refused(*refusal), None, None, true);
                let body = respond::tests::read(&answer).body;
                self.valid("Refusal", &Value::from(String::from_utf8(body).unwrap()));
            }
            answer
        }

        /// An offer, with every answer checked against the page's schema.
        fn ask(&self, body: &Value) -> Result<Offered, Refusal> {
            let answer = self.refused(self.desk.offer(body.to_string().as_bytes()));
            match &answer {
                Ok(Offered::Offer(offer)) => {
                    self.valid("EndOffer", &serde_json::to_value(offer).unwrap());
                }
                Ok(Offered::Refused(refused)) => {
                    self.valid("EndRefused", &serde_json::to_value(refused).unwrap());
                }
                Err(_) => {}
            }
            answer
        }

        /// The page's offer for `row` owned by `owner`.
        fn offer(&self, row: &str, owner: ProcessKey, force: bool) -> Result<Offered, Refusal> {
            let body = json!({
                "row_id": row,
                "owner": owner,
                "force": force,
            });
            self.valid("EndAsk", &body);
            self.ask(&body)
        }

        /// The ticket of a graceful offer for `row`, owned as the newest
        /// pass says.
        fn ticket(&self, row: &str) -> String {
            let owner = self
                .hub
                .newest()
                .unwrap()
                .snapshot
                .agents
                .iter()
                .find(|agent| agent.id == row)
                .unwrap()
                .owner;
            match self.offer(row, owner, false) {
                Ok(Offered::Offer(offer)) => offer.ticket,
                other => panic!("no offer for {row}: {other:?}"),
            }
        }

        fn confirm(&self, ticket: &str) -> Result<EndOutcome, Refusal> {
            let body = json!({ "ticket": ticket });
            self.valid("EndConfirm", &body);
            let answer = self.refused(self.desk.confirm(body.to_string().as_bytes()));
            if let Ok(outcome) = &answer {
                self.valid("EndOutcome", &serde_json::to_value(outcome).unwrap());
            }
            answer
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            self.hub.stop();
            drop(self.passes.take());
            if let Some(serving) = self.serving.take() {
                let _ = serving.join();
            }
        }
    }

    fn offered(answer: Result<Offered, Refusal>) -> EndOffer {
        match answer {
            Ok(Offered::Offer(offer)) => offer,
            other => panic!("not offered: {other:?}"),
        }
    }

    fn declined(answer: Result<Offered, Refusal>) -> EndRefused {
        match answer {
            Ok(Offered::Refused(refused)) => refused,
            other => panic!("not refused: {other:?}"),
        }
    }

    #[test]
    fn an_offer_gives_the_terminals_facts_and_a_fresh_ticket() {
        let snapshot = sessions(&["a"]);
        let target = kill::check_row(&snapshot, "a", &[]).unwrap();
        let rig = Rig::new(snapshot);
        for force in [false, true] {
            let offer = offered(rig.offer("a", key(100), force));
            let stop = confirm::stop(
                if force { Stop::Forced } else { Stop::Graceful },
                GRACEFUL_STOP,
            );
            assert_eq!(offer.facts, confirm::facts(&target, stop, GRACEFUL_STOP, 0));
            assert_eq!(offer.forced, stop == Stop::Forced);
            assert!(!offer.demo);
            assert!(
                offer.ticket.len() == 64
                    && offer
                        .ticket
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "{}",
                offer.ticket
            );
        }
        assert_ne!(rig.ticket("a"), rig.ticket("a"));
        assert_eq!(rig.acted(), 0);
    }

    #[test]
    fn an_offer_answers_a_row_that_cannot_be_ended_with_the_terminals_refusal() {
        let mut snapshot = sessions(&["a"]);
        snapshot
            .agents
            .push(row("a-sub", RowKind::Subagent, Some("a"), key(100)));
        let rig = Rig::new(snapshot.clone());
        for id in ["a-sub", "gone"] {
            let refusal = kill::check_row(&snapshot, id, &[]).unwrap_err();
            assert_eq!(
                declined(rig.offer(id, key(100), false)),
                EndRefused::from(&refusal),
                "{id}"
            );
        }
        assert_eq!(
            declined(rig.offer("a-sub", key(100), false)).refused,
            "subagent of name a, end that instead"
        );
    }

    /// No provider is special on the page: a Cursor chat gets the terminal's
    /// refusal, in its words, and no ticket.
    #[test]
    fn an_offer_for_a_cursor_chat_is_the_terminals_refusal() {
        let mut snapshot = Snapshot::empty();
        let mut chat = row("c", RowKind::Session, None, key(100));
        chat.provider = ttam_core::model::Provider::Cursor;
        snapshot.agents.push(chat);
        let rig = Rig::new(label(snapshot));
        let refused = declined(rig.offer("c", key(100), false));
        assert_eq!(refused, EndRefused::from(&kill::CURSOR));
        assert_eq!(refused.refused, "a Cursor CLI may hold other chats");
    }

    #[test]
    fn an_offer_on_a_settling_pass_is_refused() {
        let rig = Rig::with(
            sessions(&["a"]),
            Options {
                settling: true,
                ..Options::default()
            },
        );
        let refused = declined(rig.offer("a", key(100), false));
        assert!(refused.reason.contains("not known yet"), "{refused:?}");
    }

    #[test]
    fn an_offer_without_the_monitors_lineage_is_refused() {
        let rig = Rig::with(
            sessions(&["a"]),
            Options {
                lineage: None,
                ..Options::default()
            },
        );
        assert_eq!(
            declined(rig.offer("a", key(100), false)),
            EndRefused::from(&confirm::NO_LINEAGE)
        );
    }

    #[test]
    fn an_offer_for_the_monitor_or_its_ancestor_is_refused() {
        let rig = Rig::with(
            sessions(&["a"]),
            Options {
                lineage: Some(vec![100]),
                ..Options::default()
            },
        );
        assert_eq!(
            declined(rig.offer("a", key(100), false)),
            EndRefused::from(&kill::Refusal::Monitor(100))
        );
    }

    #[test]
    fn an_offer_that_names_another_process_than_the_rows_is_refused() {
        let rig = Rig::new(sessions(&["a", "b"]));
        let reused = ProcessKey {
            started: key(100).started + 1,
            ..key(100)
        };
        let another = ProcessKey {
            pid: 101,
            ..key(100)
        };
        for owner in [another, reused] {
            assert_eq!(
                rig.offer("a", owner, false).unwrap_err(),
                Refusal::Changed,
                "{owner:?}"
            );
        }
        let canonical = json!({
            "row_id": "a",
            "owner": {"pid": 100, "started": format!("0{}", key(100).started)},
            "force": false,
        });
        assert_eq!(rig.ask(&canonical).unwrap_err(), Refusal::Changed);
        let unknown = json!({
            "row_id": "a",
            "owner": key(100),
            "force": false,
            "pid": 100,
        });
        assert_eq!(rig.ask(&unknown).unwrap_err(), Refusal::Body);
    }

    #[test]
    fn a_ticket_is_spent_once() {
        let rig = Rig::new(sessions(&["a"]));
        let ticket = rig.ticket("a");
        rig.then(sessions(&["a"]));
        let outcome = rig.confirm(&ticket).unwrap();
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.brief, "ended pid 100 (name a)");
        assert_eq!(outcome.text, "Ended pid 100 (Claude · name a).");
        assert_eq!(rig.confirm(&ticket).unwrap_err(), Refusal::Ticket);
        assert_eq!(rig.confirm(&"0".repeat(64)).unwrap_err(), Refusal::Ticket);
        assert_eq!(rig.acted(), 1);
    }

    /// The first answer of two confirms sent at once is the refusal, since
    /// the other cannot act before the test lets its pass finish.
    fn two_at_once(rig: &Rig, tickets: [&str; 2], refusal: Refusal) {
        let (done, answers) = mpsc::channel();
        std::thread::scope(|scope| {
            for ticket in tickets {
                let done = done.clone();
                scope.spawn(move || done.send(rig.confirm(ticket)).unwrap());
            }
            assert_eq!(answers.recv().unwrap().unwrap_err(), refusal);
            rig.then(sessions(&["a", "b"]));
            assert!(answers.recv().unwrap().unwrap().ok);
        });
        // A confirm spends its ticket whatever its answer.
        for ticket in tickets {
            assert_eq!(rig.confirm(ticket).unwrap_err(), Refusal::Ticket);
        }
        assert_eq!(rig.acted(), 1);
    }

    #[test]
    fn two_confirms_at_once_with_one_ticket_act_once() {
        let rig = Rig::new(sessions(&["a", "b"]));
        let ticket = rig.ticket("a");
        two_at_once(&rig, [&ticket, &ticket], Refusal::Ticket);
    }

    #[test]
    fn two_confirms_at_once_with_two_tickets_act_once() {
        let rig = Rig::new(sessions(&["a", "b"]));
        let (a, b) = (rig.ticket("a"), rig.ticket("b"));
        two_at_once(&rig, [&a, &b], Refusal::Busy);
    }

    #[test]
    fn a_confirm_whose_wait_runs_out_acts_on_nothing_and_frees_the_slot() {
        let rig = Rig::with(
            sessions(&["a", "b"]),
            Options {
                wait: Duration::ZERO,
                ..Options::default()
            },
        );
        let (a, b) = (rig.ticket("a"), rig.ticket("b"));
        assert_eq!(rig.confirm(&a).unwrap_err(), Refusal::Starting);
        assert_eq!(rig.confirm(&b).unwrap_err(), Refusal::Starting, "not busy");
        assert_eq!(rig.acted(), 0);
        assert!(rig.said().is_empty());
    }

    #[test]
    fn a_confirm_that_meets_a_shutdown_acts_on_nothing_and_frees_the_slot() {
        let rig = Rig::new(sessions(&["a", "b", "c"]));
        let (a, b, c) = (rig.ticket("a"), rig.ticket("b"), rig.ticket("c"));
        // Stop comes while the pass runs: the wait ends, the action does not
        // start.
        let stop = Arc::clone(&rig.stop);
        rig.next(move || {
            stop.store(true, Ordering::SeqCst);
            collected(sessions(&["a", "b", "c"]))
        });
        assert_eq!(rig.confirm(&a).unwrap_err(), Refusal::ShuttingDown);
        rig.hub.stop();
        assert_eq!(
            rig.confirm(&b).unwrap_err(),
            Refusal::ShuttingDown,
            "not busy"
        );
        assert_eq!(rig.confirm(&c).unwrap_err(), Refusal::ShuttingDown);
        assert_eq!(rig.acted(), 0);
    }

    #[test]
    fn a_ticket_past_its_life_is_refused() {
        let rig = Rig::new(sessions(&["a"]));
        let ticket = rig.ticket("a");
        rig.advance(TICKET_LIFE - Duration::from_millis(1));
        rig.then(sessions(&["a"]));
        assert!(rig.confirm(&ticket).unwrap().ok, "just in time");

        let ticket = rig.ticket("a");
        rig.advance(TICKET_LIFE);
        assert_eq!(rig.confirm(&ticket).unwrap_err(), Refusal::Ticket);

        // Its life can run out while the confirm waits for its pass.
        let ticket = rig.ticket("a");
        let clock = Arc::clone(&rig.clock);
        rig.next(move || {
            *clock.lock().unwrap() += TICKET_LIFE;
            collected(sessions(&["a"]))
        });
        assert_eq!(rig.confirm(&ticket).unwrap_err(), Refusal::Ticket);
        assert_eq!(rig.acted(), 1);
    }

    #[test]
    fn at_most_eight_tickets_are_open_and_the_oldest_goes_first() {
        let ids: Vec<String> = (0..9).map(|i| format!("r{i}")).collect();
        let rig = Rig::new(sessions(&ids));
        let tickets: Vec<String> = ids.iter().map(|id| rig.ticket(id)).collect();
        assert_eq!(rig.confirm(&tickets[0]).unwrap_err(), Refusal::Ticket);
        for ticket in [&tickets[1], &tickets[8]] {
            rig.then(sessions(&ids));
            assert!(rig.confirm(ticket).unwrap().ok);
        }
    }

    #[test]
    fn a_new_offer_for_a_row_replaces_its_ticket_and_no_other() {
        let ids: Vec<String> = (0..8).map(|i| format!("r{i}")).collect();
        let rig = Rig::new(sessions(&ids));
        let tickets: Vec<String> = ids.iter().map(|id| rig.ticket(id)).collect();
        let again = rig.ticket("r3");
        assert_eq!(rig.confirm(&tickets[3]).unwrap_err(), Refusal::Ticket);
        for ticket in [&tickets[0], &again] {
            rig.then(sessions(&ids));
            assert!(rig.confirm(ticket).unwrap().ok);
        }
        assert_eq!(rig.acted(), 2);
    }

    /// A confirm whose fresh pass shows `fresh` refuses with `changed`,
    /// acts on nothing and says nothing.
    fn changed(fresh: Snapshot, settling: bool) {
        let rig = Rig::new(sessions(&["a"]));
        let ticket = rig.ticket("a");
        rig.next(move || Collected::new(fresh, settling, UsageMode::Cached));
        assert_eq!(rig.confirm(&ticket).unwrap_err(), Refusal::Changed);
        assert_eq!(rig.acted(), 0);
        assert!(rig.said().is_empty());
    }

    #[test]
    fn a_fresh_pass_that_keeps_the_process_but_ends_more_refuses() {
        let mut fresh = sessions(&["a"]);
        fresh
            .agents
            .push(row("a-sub", RowKind::Subagent, Some("a"), key(100)));
        changed(fresh, false);
    }

    #[test]
    fn a_fresh_pass_on_which_the_row_is_gone_or_refused_refuses() {
        changed(sessions(&["b"]), false);
        let mut unchecked = sessions(&["a"]);
        unchecked.unchecked_parents.insert("a".into());
        changed(unchecked, false);
        let mut other = sessions(&["a"]);
        other.agents[0].owner.started += 1;
        changed(label(other), false);
        changed(sessions(&["a"]), true);
    }

    #[test]
    fn a_fresh_pass_with_other_facts_refuses_and_one_with_a_later_uptime_does_not() {
        let mut renamed = sessions(&["a"]);
        renamed.agents[0].name = "renamed".into();
        changed(renamed, false);

        let rig = Rig::new(sessions(&["a"]));
        let ticket = rig.ticket("a");
        let mut dated = sessions(&["a"]);
        dated.agents[0].started_at_ms = Some(1_794_385_800_000);
        rig.then(dated);
        assert!(rig.confirm(&ticket).unwrap().ok);
    }

    /// The dialog writes a bidirectional control out as `<U+202E>`, so both
    /// names show alike: the comparison still tells them apart.
    #[test]
    fn a_fresh_pass_with_a_name_that_only_shows_alike_refuses() {
        for (before, after) in [("a\u{202E}b", "a<U+202E>b"), ("a<U+202E>b", "a\u{202E}b")] {
            let named = |name: &str| {
                let mut snapshot = sessions(&["a"]);
                snapshot.agents[0].name = name.into();
                snapshot
            };
            let rig = Rig::new(named(before));
            let ticket = rig.ticket("a");
            rig.then(named(after));
            assert_eq!(
                rig.confirm(&ticket).unwrap_err(),
                Refusal::Changed,
                "{after:?}"
            );
            assert_eq!(rig.acted(), 0);
        }
    }

    #[test]
    fn the_demo_executes_nothing_and_says_so() {
        let demo = ttam_core::demo::snapshot();
        let row = demo
            .agents
            .iter()
            .find(|agent| kill::check_row(&demo, &agent.id, &[]).is_ok())
            .expect("the demo has a row the terminal can end")
            .clone();
        let rig = Rig::with(
            demo,
            Options {
                demo: true,
                lineage: Some(Vec::new()),
                ..Options::default()
            },
        );
        let offer = offered(rig.offer(&row.id, row.owner, false));
        assert!(offer.demo);
        rig.then(ttam_core::demo::snapshot());
        assert_eq!(
            rig.confirm(&offer.ticket).unwrap(),
            EndOutcome {
                ok: false,
                brief: confirm::DEMO_OUTCOME.into(),
                text: confirm::DEMO_OUTCOME.into(),
            }
        );
        assert_eq!(rig.acted(), 0);
        assert_eq!(
            rig.said_at_least(1),
            [format!("ttam web: {}", confirm::DEMO_OUTCOME)]
        );
    }

    #[test]
    fn each_confirmed_action_says_one_clean_line_on_standard_error() {
        let rig = Rig::with(
            sessions(&["a"]),
            Options {
                act: Box::new(|_, _| TerminateReport {
                    outcome: Termination::Failed("access\r\ndenied\u{1b}[2J".into()),
                    method: "synthetic",
                }),
                ..Options::default()
            },
        );
        let ticket = rig.ticket("a");
        rig.then(sessions(&["a"]));
        let outcome = rig.confirm(&ticket).unwrap();
        assert!(!outcome.ok);
        assert!(outcome.brief.starts_with("could not end pid 100"));
        let said = rig.said_at_least(1);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].starts_with("ttam web: could not end pid 100: access"));
        assert!(!said[0].contains(char::is_control), "{said:?}");
        assert_eq!(rig.confirm(&ticket).unwrap_err(), Refusal::Ticket);
        assert_eq!(rig.said().len(), 1, "a refusal says nothing");
    }

    /// Standard error can be a pipe that nobody reads, where every write
    /// blocks: the line about an action holds neither its answer nor the
    /// action slot.
    #[test]
    fn a_blocked_standard_error_holds_neither_the_answer_nor_the_slot() {
        let ids: Vec<String> = (0..40).map(|i| format!("r{i}")).collect();
        let (release, blocked) = mpsc::channel::<()>();
        let blocked = Mutex::new(blocked);
        let rig = Rig::with(
            sessions(&ids),
            Options {
                say: Some(Box::new(move |_| {
                    let _ = blocked.lock().unwrap().recv();
                })),
                ..Options::default()
            },
        );
        let (answered, answers) = mpsc::channel();
        std::thread::scope(|scope| {
            // Unblocks standard error when the test ends, also by a panic.
            let _release = release;
            scope.spawn(|| {
                for id in &ids {
                    let ticket = rig.ticket(id);
                    rig.then(sessions(&ids));
                    if answered.send(rig.confirm(&ticket)).is_err() {
                        return;
                    }
                }
            });
            for id in &ids {
                let answer = answers
                    .recv_timeout(Duration::from_secs(30))
                    .unwrap_or_else(|_| panic!("no answer for {id}: standard error held it"));
                assert!(answer.unwrap().ok, "{id}");
            }
        });
        assert_eq!(rig.acted(), ids.len());
    }

    #[test]
    fn the_executor_gets_the_stop_that_was_offered() {
        for force in [false, true] {
            let stops = Arc::new(Mutex::new(Vec::new()));
            let rig = Rig::with(
                sessions(&["a"]),
                Options {
                    act: {
                        let stops = Arc::clone(&stops);
                        Box::new(move |_, stop| {
                            stops.lock().unwrap().push(stop);
                            TerminateReport {
                                outcome: Termination::Ended,
                                method: "synthetic",
                            }
                        })
                    },
                    ..Options::default()
                },
            );
            let offer = offered(rig.offer("a", key(100), force));
            let asked = if force { Stop::Forced } else { Stop::Graceful };
            let shown = confirm::stop(asked, ttam_core::platform::GRACEFUL_STOP);
            assert_eq!(offer.forced, shown == Stop::Forced, "force {force}");
            rig.then(sessions(&["a"]));
            assert!(rig.confirm(&offer.ticket).unwrap().ok);
            assert_eq!(*stops.lock().unwrap(), [shown], "force {force}");
        }
    }

    #[test]
    fn a_panic_in_the_executor_frees_the_slot() {
        let rig = Rig::with(
            sessions(&["a", "b"]),
            Options {
                act: Box::new(|_, _| panic!("synthetic failure in the executor")),
                ..Options::default()
            },
        );
        let (a, b) = (rig.ticket("a"), rig.ticket("b"));
        for ticket in [&a, &b] {
            rig.then(sessions(&["a", "b"]));
            assert!(catch_unwind(AssertUnwindSafe(|| rig.confirm(ticket))).is_err());
        }
        assert_eq!(rig.acted(), 2, "the second confirm was not busy");
    }

    /// The only test that ends a process: a sleeper it started itself, under
    /// a name that reads as a Claude CLI when kill reads it again.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_confirmed_offer_ends_the_process_it_named_and_its_ticket_with_it() {
        use ttam_core::platform::test_support::Sleeper;
        let mut sleeper = Sleeper::claude("web::act::tests::sleeper_child");
        let owner = sleeper.key();
        let mut snapshot = Snapshot::empty();
        snapshot
            .agents
            .push(row("sleeper", RowKind::Session, None, owner));
        let snapshot = label(snapshot);
        let rig = Rig::with(
            snapshot.clone(),
            Options {
                lineage: Some(ttam_core::platform::monitor_lineage().expect("the process tree")),
                act: Seams::default().act,
                ..Options::default()
            },
        );
        let ticket = rig.ticket("sleeper");
        assert!(sleeper.running());
        rig.then(snapshot);
        let outcome = rig.confirm(&ticket).unwrap();
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(
            outcome.brief,
            format!("ended pid {} (name sleeper)", owner.pid)
        );
        sleeper.assert_ended_by_us();
        assert_eq!(rig.confirm(&ticket).unwrap_err(), Refusal::Ticket);
        assert_eq!(rig.acted(), 1);
        assert_eq!(
            rig.said_at_least(1),
            [format!("ttam web: {}", outcome.brief)]
        );
    }

    // Re-executed only by the sleeper above. Not a real test.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    #[ignore = "synthetic child process for the termination test"]
    fn sleeper_child() {
        ttam_core::platform::test_support::sleep_as_child();
    }
}
