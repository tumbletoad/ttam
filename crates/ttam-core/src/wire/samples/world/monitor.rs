use super::{GROK_SESSION, Machine, NOW, Place, Style, cursor_store, scripted_service, statusline};
use crate::account_usage::AccountUsageCollector;
use crate::collector::{History, hosts, rejected, settle_order, working};
use crate::live_usage::{Admission, LiveUsageService, Starts};
use crate::model::*;
use crate::output::Written;
use crate::platform::{FileOwners, Holders, provider_for_process};
use crate::providers::{
    Sessions,
    antigravity::AntigravityCollector,
    claude::ClaudeCollector,
    codex::CodexCollector,
    cursor::CursorCollector,
    grok::{GrokCollector, fixture as grok_files},
};
use crate::sign_in::SignIns;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

/// What one pass of a monitor shows, and its decisions.
pub(in super::super) struct Pass {
    pub(in super::super) snapshot: Snapshot,
    pub(in super::super) verdicts: Vec<Verdict>,
    /// Whether the pass settles, by the collector's rule.
    pub(in super::super) settling: bool,
    /// Whether it came after a gap.
    gap: bool,
    /// When each row wrote its output, by row ID.
    written: HashMap<String, Written>,
}

/// One TTAM process watching the machine: its readers, its account readers
/// and query service, and the collector's own rules for CPU rates, settling
/// and lifecycle events.
pub(in super::super) struct Monitor {
    claude: ClaudeCollector,
    codex: CodexCollector,
    antigravity: AntigravityCollector,
    cursor: CursorCollector,
    grok: GrokCollector,
    history: History,
    /// Per process: the CPU rates of the passes since its first.
    cpu: HashMap<ProcessKey, VecDeque<f32>>,
    sign_ins: SignIns,
    accounts: AccountUsageCollector,
    /// With usage queries on.
    live: Option<LiveUsageService>,
    /// The steady clock at [`NOW`].
    base: Instant,
    /// When the pass before finished.
    finished: Option<u64>,
}

impl Monitor {
    /// A monitor with usage queries on when `answered` gives the time the
    /// providers answer at.
    pub(in super::super) fn new(machine: &Machine, answered: Option<fn() -> u64>) -> Self {
        Self {
            claude: ClaudeCollector::in_domain(machine.domain()),
            codex: CodexCollector::new(),
            antigravity: AntigravityCollector::new(),
            cursor: CursorCollector::new(),
            grok: GrokCollector::new(),
            history: History::default(),
            cpu: HashMap::new(),
            sign_ins: machine.sign_ins(),
            accounts: AccountUsageCollector::with_cache_home(None),
            live: answered.map(|answered| scripted_service(machine, answered)),
            // Ahead of now, so that the passes before NOW have a moment on
            // the steady clock too.
            base: Instant::now() + Duration::from_secs(86_400),
            finished: None,
        }
    }

    /// `at_ms` on both clocks.
    fn moment(&self, at_ms: u64) -> Moment {
        let at = if at_ms >= NOW {
            self.base + Duration::from_millis(at_ms - NOW)
        } else {
            self.base - Duration::from_millis(NOW - at_ms)
        };
        Moment { at_ms, at }
    }

    /// The pass `generation` that finishes at `captured` after
    /// `collection_ms`, over the machine as its timeline stands when the
    /// pass starts, and that may start the account queries `starts` says.
    /// Every query started before has answered by then. The caller adds the
    /// events ([`Self::events`]).
    pub(in super::super) fn pass(
        &mut self,
        machine: &mut Machine,
        generation: u64,
        captured: u64,
        collection_ms: u64,
        starts: Starts,
    ) -> Pass {
        let began = captured - collection_ms;
        let gap = self.finished.is_some_and(|finished| {
            Duration::from_millis(began.saturating_sub(finished)) > crate::collector::DEFAULT_GAP
        });
        machine.until(began);
        let processes: Vec<ProcessInfo> =
            machine.processes.iter().map(|p| p.info.clone()).collect();
        let (statusline, _) = crate::claude_status::read_directory(
            machine.dir.path(),
            &machine.claude.reader,
            &statusline(machine.dir.path()),
            captured,
        );
        let claude =
            self.claude
                .collect_with(&machine.claude.reader, &processes, &statusline, captured);
        let codex = self
            .codex
            .collect(&machine.codex.reader, &processes, &machine.owners);
        let antigravity = self.antigravity.collect(
            &machine.antigravity.reader,
            &processes,
            &Default::default(),
            &machine.agy_owners,
        );
        // A real pass's two steps, as `Sessions::collect` takes them, with
        // the evidence of the machine's platform.
        let store = cursor_store(&machine.cursor.reader.path);
        let mut ownership =
            self.cursor
                .owners_with(&machine.cursor.reader, &processes, |files, candidates| {
                    FileOwners {
                        answers: files
                            .iter()
                            .map(|file| Holders {
                                owners: [machine.cursor_cli]
                                    .into_iter()
                                    .filter(|key| *file == store && candidates.contains(key))
                                    .collect(),
                                complete: true,
                            })
                            .collect(),
                        ..FileOwners::default()
                    }
                });
        for held in &mut ownership.sessions {
            held.evidence = machine.cursor_evidence;
        }
        let mut cursor =
            self.cursor
                .collect(&machine.cursor.reader, &processes, &ownership.sessions);
        cursor.diagnostics.splice(0..0, ownership.diagnostics);
        let events = grok_files::dir(&machine.grok.reader.path, &machine.project, GROK_SESSION)
            .join("events.jsonl");
        let mut ownership =
            self.grok
                .owners_with(&machine.grok.reader, &processes, |files, candidates| {
                    FileOwners {
                        answers: files
                            .iter()
                            .map(|file| Holders {
                                owners: [machine.grok_cli]
                                    .into_iter()
                                    .filter(|key| *file == events && candidates.contains(key))
                                    .collect(),
                                complete: true,
                            })
                            .collect(),
                        ..FileOwners::default()
                    }
                });
        for held in &mut ownership.sessions {
            held.evidence = machine.grok_evidence;
        }
        let mut grok = self
            .grok
            .collect(&machine.grok.reader, &processes, &ownership.sessions);
        grok.diagnostics.splice(0..0, ownership.diagnostics);
        let incomplete = claude.incomplete
            || codex.incomplete
            || antigravity.incomplete
            || cursor.incomplete
            || grok.incomplete;
        let mut s = Snapshot::empty();
        s.generation = generation;
        s.captured_at_ms = captured;
        s.collection_ms = collection_ms;
        s.host = "synthetic-host".into();
        s.load_average = (!machine.style.windows).then_some([0.42, 0.37, 0.31]);
        s.homes = machine.homes();
        s.diagnostics = machine.absent();
        let mut verdicts = Vec::new();
        let mut moved = HashMap::new();
        let mut written = HashMap::new();
        for (place, mut result) in [
            (&machine.claude, claude),
            (&machine.codex, codex),
            (&machine.antigravity, antigravity),
            (&machine.cursor, cursor),
            (&machine.grok, grok),
        ] {
            for mut agent in result.agents {
                let id = relocate(&mut agent, place, machine.style);
                if let Some(output) = result.output_written.remove(&id) {
                    written.insert(agent.id.clone(), output);
                }
                moved.insert(id, agent.id.clone());
                s.agents.push(agent);
            }
            s.diagnostics.extend(result.diagnostics);
            for mut verdict in result.verdicts {
                verdict.home_id.get_or_insert(place.sample.id.clone());
                verdicts.push(verdict);
            }
        }
        for agent in &mut s.agents {
            if let Some(parent) = &mut agent.parent_id {
                *parent = moved[parent.as_str()].clone();
            }
        }
        for verdict in &mut verdicts {
            if let Some(row) = &mut verdict.row_id {
                *row = moved[row.as_str()].clone();
            }
        }
        self.history.settle(&mut s, &mut verdicts);
        let owners: HashSet<ProcessKey> = s.agents.iter().map(|a| a.owner).collect();
        let decided: HashSet<ProcessKey> = s
            .agents
            .iter()
            .chain(&s.promptless)
            .map(|a| a.owner)
            .collect();
        for process in processes.iter().filter(|p| !decided.contains(&p.key)) {
            verdicts.extend(match provider_for_process(process) {
                Some(Provider::Codex) => {
                    self.codex
                        .unowned(process, &[], &[], &mut crate::homes::Looks::default())
                }
                Some(Provider::Cursor) => {
                    let present = std::slice::from_ref(&machine.cursor.reader);
                    self.cursor.unowned(
                        process,
                        present,
                        present,
                        &mut crate::homes::Looks::default(),
                    )
                }
                Some(Provider::Grok) => {
                    let present = std::slice::from_ref(&machine.grok.reader);
                    self.grok.unowned(
                        process,
                        present,
                        present,
                        &mut crate::homes::Looks::default(),
                    )
                }
                Some(provider) => panic!("every {provider:?} candidate of the machine owns a row"),
                None => rejected(process),
            });
        }
        // A scan knows a process's CPU rate from its second look at it on.
        let scanned: Vec<ProcessInfo> = machine
            .processes
            .iter()
            .map(|p| ProcessInfo {
                cpu_percent: self.cpu.contains_key(&p.info.key).then_some(p.cpu),
                ..p.info.clone()
            })
            .collect();
        for process in scanned.iter().filter(|p| owners.contains(&p.key)) {
            s.owners
                .insert(process.key, crate::platform::owner_process(process));
        }
        crate::kill::list_actions(&mut s, &[]);
        hosts(&mut s, &scanned, &[], &owners, &[], &mut self.cpu, gap);
        settle_order(&mut s);
        let now = self.moment(captured);
        let mut looks = crate::homes::Looks::default();
        let (passive, diagnostics) =
            self.accounts
                .collect(&mut self.sign_ins, &machine.reader_homes(), &mut looks, now);
        s.diagnostics.extend(diagnostics);
        let readings = match &mut self.live {
            Some(live) => {
                live.settle();
                live.poll(
                    &mut self.sign_ins,
                    &mut looks,
                    now.at,
                    starts,
                    Admission::AtOnce,
                    &passive,
                    &working(&s.agents),
                )
            }
            None => passive,
        };
        let places = machine.places();
        s.account_usage = readings
            .iter()
            .map(|reading| {
                let mut account = reading.resolve(captured);
                let place = places
                    .iter()
                    .find(|place| {
                        place.sample.provider == account.provider
                            && place.reader.id(account.provider) == account.home_id
                    })
                    .expect("an account entry of a home of the machine");
                account.home_id = place.sample.id.clone();
                account
            })
            .collect();
        self.finished = Some(captured);
        machine.assert_private(&s, &verdicts);
        Pass {
            snapshot: s,
            verdicts,
            settling: crate::collector::settles(generation, gap, incomplete),
            gap,
            written,
        }
    }

    /// What `pass` says against the passes before, by the collector's own
    /// rule: its events, and when the state of each row began.
    pub(in super::super) fn events(&mut self, pass: &mut Pass) {
        let (held, paused) = Default::default();
        self.history
            .record(&mut pass.snapshot, &pass.written, pass.gap, held, &paused);
    }
}

/// Move `agent` from the home's temporary path to its path in the sample:
/// its home ID and its row ID, which derive from the path by one rule.
/// Returns the row ID the reader gave.
fn relocate(agent: &mut Agent, place: &Place, style: Style) -> String {
    let read = agent.id.clone();
    let base = crate::wire::row_id(&agent.conversation, agent.owner, None);
    let child = read
        .strip_prefix(&base)
        .unwrap_or_else(|| panic!("{read} is no row ID of {base}"))
        .to_owned();
    agent.home_id = place.sample.id.clone();
    agent.conversation.home_id = place.sample.id.clone();
    agent.id = crate::wire::row_id_in(
        style.boot().as_deref(),
        &agent.conversation,
        agent.owner,
        None,
    ) + &child;
    read
}
