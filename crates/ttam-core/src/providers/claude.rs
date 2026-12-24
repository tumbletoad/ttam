//! Passive Claude Code discovery. Metadata is evidence only when tied to a live
//! process incarnation. Only selected metadata is decoded; message/result
//! payloads are skipped. Credentials and hooks are never accessed.
use super::is_uuid as uuid;
use crate::claude_status::StatuslineReading;
use crate::explain::{OUTPUT_DETAIL, row_details};
use crate::model::{
    Activity, Agent, Conversation, Diagnostic, Home, ProcessInfo, ProcessKey, Prompt, Provider,
    ProviderResult, RowKind, TurnFailure, Usage, Verdict, VerdictStatus, WaitingFor, now_ms,
};
use crate::output::Written;
use crate::platform::PidDomain;
use serde::{
    Deserialize,
    de::{IgnoredAny, SeqAccess, Visitor},
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const CYCLE_BYTES: usize = 512 * 1024;
const MAX_RECORD: usize = 64 * 1024;
const MAX_ENTRIES: usize = 512;
const MAX_FILES: usize = 128;
const MAX_MESSAGES: usize = 4096;
const MAX_JOURNAL_KEYS: usize = 1024;
const MAX_DEPTH: usize = 16;
// Transcript history is sampled, never replayed before current observations.
// A child's original header is separate from its recent activity sample.
const RECENT_BYTES: usize = 48 * 1024;
const STREAM_READ_BYTES: usize = 64 * 1024;
/// The longest line that a stream keeps to decode. A call that writes a file
/// carries all of it. Workflow journal `result` lines carry each member's
/// structured result (observed up to 88 KiB on 2026-11-14), and a journal
/// supports a claim only when every line was decoded.
const MAX_LINE: usize = 1024 * 1024;
/// A journal must be read to its end before it supports any claim, so it may
/// read more per cycle than a transcript's recent sample.
const JOURNAL_READ_BYTES: usize = 256 * 1024;
const STARTUP_BYTES: usize = 16 * 1024 * 1024;
#[cfg(not(test))]
const STARTUP_TIME: Duration = Duration::from_millis(100);
/// Tests exercise the deadline with explicit budgets. A loaded test machine
/// must not turn the wall-clock limit into random deferrals elsewhere.
#[cfg(test)]
const STARTUP_TIME: Duration = Duration::from_secs(30);
const HEADER_RECORDS: usize = 64;
// Bounded backwards search for the newest assistant usage or compaction
// boundary behind a recent sample, on startup or after a burst.
const BOOTSTRAP_SEARCH_BYTES: u64 = 4 * 1024 * 1024;
const BOOTSTRAP_CHUNK: usize = 64 * 1024;
/// Parsed metadata kept for reuse while a file's length and mtime are
/// unchanged.
const MAX_PARSED: usize = 4096;
/// Discovery state (directory snapshots, possibly live children, parsed
/// metadata) is kept this many cycles after it was last used, so a windowed
/// listing does not evict what earlier windows learned.
const DISCOVERY_KEEP: u64 = 32;
const MAX_ACTIVE: usize = 512;
/// A child listing selects at least this many entries per cycle, even when
/// the shared entry allowance is spent, so its pass always advances.
const MIN_LISTING_STEP: usize = 16;
/// Entries one directory snapshot reads at most; later entries in directory
/// order are never reached.
const MAX_LISTING: usize = 16_384;
/// Directory entries that child-listing snapshots may traverse per cycle. A
/// snapshot starts only when a whole `MAX_LISTING` read still fits.
const MAX_TRAVERSE: usize = 4 * MAX_LISTING;
/// A running child whose transcript has no record this long is shown with
/// unknown activity: it may be paused or blocked on a long tool call.
const CHILD_QUIET_MS: u64 = 15 * 60 * 1000;
/// Clock and timestamp-resolution slack for the mtime exclusion rule.
const MTIME_SLACK_MS: u64 = 2_000;
/// A child started inside the interval that holds the parent's creation
/// instant may belong to a process that exited in the same second.
const START_UNCERTAIN: &str = "child run started within the uncertainty of the live parent process's start time (about one second on Linux); a same-second restart cannot be ruled out, so liveness is unknown";
const NOT_READ_BUDGET: &str = "not read: collection read budget exhausted this cycle";
const NOT_READ_FILES: &str = "not read: metadata file allowance spent (128 shared per cycle)";
/// Claude Code 2.1.323 (observed 2026-11-14) writes a workflow run's summary
/// only when the run ends, so a running run has only its journal and member
/// files. Journal records carry no timestamps.
const UNSUMMARIZED_EVIDENCE: &str = "workflow run without a summary yet: unmatched journal (key, agentId) start, member transcript identity and a first record no older than the live parent process";
type WriterRank = (bool, bool, u64, u64, u32);

/// The evidence a registration gives in the process domain `domain`. Its
/// `procStart` is the decimal native creation token that `ProcessKey.started`
/// also holds: Linux start ticks, or on Windows the process creation FILETIME
/// (qualified 2026-11-13 against GetProcessTimes on live Claude Code
/// 2.1.322/2.1.323 processes: all equal, as decimal strings). On macOS it
/// names the start to the second ([`registered_start`]).
fn registration_evidence(domain: &PidDomain) -> &'static str {
    match domain.platform {
        "linux" => "Linux registration PID and exact start ticks",
        "win32" => "Windows registration PID and exact creation FILETIME",
        "darwin" => "macOS registration PID and start time to the second",
        _ => "registration PID and exact native creation identity",
    }
}

/// The start a registration's `procStart` names and the same of a process
/// whose native creation token is `token`, in the terms of the platform the
/// registration's `pidDomain` names. Claude Code 2.1.337 on macOS 27 writes
/// `ps -o lstart` text in UTC, to the second (`Mon Dec  7 01:15:48 2026`,
/// observed 2026-12-07), and the token there is microseconds since the
/// epoch. Elsewhere, and without a domain, it is the token itself.
fn registered_start(proc_start: &Scalar, platform: Option<&str>, token: u64) -> Option<(u64, u64)> {
    match platform {
        Some("darwin") => {
            let Scalar::Text(text) = proc_start else {
                return None;
            };
            Some((lstart_seconds(text)?, token / 1_000_000))
        }
        _ => Some((proc_start.number()?, token)),
    }
}

/// Unix seconds of a UTC time written as `ps -o lstart` writes it.
fn lstart_seconds(text: &str) -> Option<u64> {
    let [weekday, month, day, clock, year] = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .try_into()
        .ok()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|name| *name == month)?;
    let date = time::Date::from_calendar_date(
        year.parse().ok()?,
        time::Month::try_from(u8::try_from(month + 1).ok()?).ok()?,
        day.parse().ok()?,
    )
    .ok()?;
    let [hour, minute, second] = clock
        .split(':')
        .map(|part| part.parse().ok())
        .collect::<Option<Vec<u8>>>()?
        .try_into()
        .ok()?;
    let time = time::Time::from_hms(hour, minute, second).ok()?;
    if !date.weekday().to_string().starts_with(weekday) || weekday.len() != 3 {
        return None;
    }
    u64::try_from(date.with_time(time).assume_utc().unix_timestamp()).ok()
}

/// Why [`ClaudeCollector::place`] left a process without a home.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unplaced {
    /// This many homes register it.
    Several(usize),
    /// A home's registration pass was incomplete this cycle, so the
    /// registrations seen do not settle its home.
    Incomplete,
    /// A listed home that could not be looked at this cycle may register it
    /// too, so the registrations seen do not settle its home.
    HomeNotLookedAt,
}

/// What a home's registration pass read this cycle, and its allowance and
/// findings so far.
#[derive(Default)]
struct Pass {
    budget: Budget,
    out: ProviderResult,
    /// Registrations in native filename order.
    read: Vec<(OsString, Registration)>,
    /// Whether `read` is every registration of the home: the listing was
    /// whole and each file could be read. An incomplete pass proves nothing
    /// by absence, so placement and the startup-argument fallback consult it.
    complete: bool,
}

#[derive(Default)]
struct RegistrationCache {
    /// Only complete reads. None means malformed, never evidence of absence.
    files: HashMap<PathBuf, (Stamp, Option<Registration>)>,
    retry: usize,
}

impl RegistrationCache {
    /// Recheck one malformed file in turn, even if a repair kept its stamp.
    fn retry_one(&mut self, paths: &[PathBuf]) {
        if self.files.values().all(|(_, reg)| reg.is_some()) {
            return;
        }
        let start = self.retry.min(paths.len());
        let mut order = (start..paths.len()).chain(0..start);
        if let Some(i) = order.find(|&i| matches!(self.files.get(&paths[i]), Some((_, None)))) {
            self.files.remove(&paths[i]);
            self.retry = i + 1;
        }
    }
}

#[derive(Default)]
pub struct ClaudeCollector {
    streams: HashMap<PathBuf, Stream>,
    /// Processes [`ClaudeCollector::place`] left without a home this cycle,
    /// and why: no home shows them, and [`Sessions::unowned`] records the
    /// one decision.
    unplaced: HashMap<ProcessKey, Unplaced>,
    /// Per home: this cycle's registration pass, read before the homes are
    /// reconciled and continued by the home's collection.
    passes: HashMap<PathBuf, Pass>,
    /// Per home, so even a busy home cannot keep another from advancing.
    registration_cache: HashMap<PathBuf, RegistrationCache>,
    /// Per unplaced process: stale registrations of its PID, as details for
    /// the collector's one decision on it.
    stale: HashMap<ProcessKey, Vec<String>>,
    generation: u64,
    /// How many passes each home has had, and the count of the home being
    /// collected: what rotates its roots and their children. `generation`
    /// counts every home's collections, so with two homes it would give one
    /// of them only odd numbers and the same root would always go first.
    turns: HashMap<PathBuf, u64>,
    turn: u64,
    /// The wall clock this cycle reads registrations and transcripts against.
    now: u64,
    startup: StartupBudget,
    domain: PidDomain,
    /// Parsed metadata by path: the file's length and mtime when it was read,
    /// the parse, and the last cycle it was used in. An unchanged file is
    /// never read again; the cache never creates or keeps a live row.
    parsed: HashMap<PathBuf, (Stamp, Parsed, u64)>,
    /// Last admitted rows per home. A parse cache eviction cannot end one.
    rows: HashMap<PathBuf, HashMap<String, Observation>>,
    /// Child transcript header results by path, kept apart from streams so
    /// an evicted stream can reuse a checked identity or a permanent skip.
    headers: HashMap<PathBuf, HeaderMemo>,
    /// Child discovery state per directory.
    listings: HashMap<PathBuf, Listing>,
    /// Directory entries traversed by child-listing snapshots this cycle.
    traversed: usize,
    /// Workflow run directories and native child metadata files that last
    /// held a possible live child, with the cycle they were last confirmed
    /// in. They are rechecked every cycle whatever the listing window covers.
    /// Discovery only: every admission is re-evaluated from the files.
    active: HashMap<PathBuf, u64>,
    /// How far each root transcript was read for a first prompt.
    prompt_scans: HashMap<PathBuf, PromptScan>,
}

type Stamp = (u64, std::time::SystemTime);

#[derive(Clone)]
enum Parsed {
    /// Finished native child or terminal workflow summary: history.
    Terminal,
    Native(NativeMeta),
    Summary(Workflow),
}

/// A child transcript's original-header result. A new stream checks these
/// observations against the open file just as a retained stream would.
struct HeaderMemo {
    file: FileIdentity,
    len: u64,
    modified: Option<std::time::SystemTime>,
    outcome: HeaderOutcome,
    seen: u64,
}

enum HeaderOutcome {
    Found {
        at: u64,
        session: Option<String>,
        agent: Option<String>,
        parent: Option<String>,
        tail: ConsumedTail,
    },
    /// Can never yield identity until the file is replaced.
    Never,
    /// Short or partly written at this length: probed again once it grows.
    ShortAt(u64),
}

/// One child directory's discovery state.
#[derive(Default)]
struct Listing {
    /// Sorted candidate names from the last read of at most `MAX_LISTING` entries.
    names: Vec<OsString>,
    /// The directory's mtime at that read.
    stamp: Option<std::time::SystemTime>,
    loaded: bool,
    /// The directory had more than `MAX_LISTING` entries at that read.
    overflow: bool,
    /// The last entry selected in the current pass; `None` at a pass start.
    after: Option<OsString>,
    seen: u64,
}

/// A child directory's snapshot, pending its share of this pass.
struct ChildDirectory<'a> {
    path: &'a Path,
    state: Listing,
    fresh: bool,
}

impl ChildDirectory<'_> {
    fn start(&self) -> usize {
        self.state.after.as_ref().map_or(0, |after| {
            self.state.names.partition_point(|name| name <= after)
        })
    }

    fn remaining(&self) -> usize {
        self.state.names.len() - self.start()
    }
}

fn native_id(name: &OsStr) -> Option<&str> {
    name.to_str()?
        .strip_prefix("agent-")?
        .strip_suffix(".meta.json")
        .filter(|id| safe_id(id))
}

fn run_name(name: &OsStr) -> bool {
    name.to_str().is_some_and(safe_id)
}

/// One row's share of a transcript stream's output count. Streams follow the
/// transcript, so a new row for the same conversation (a restarted process,
/// another writer) would otherwise inherit output it never produced.
#[derive(Clone, Copy)]
pub(crate) struct RowOutput {
    /// The stream count when this row's current stream segment began.
    base: u64,
    last: u64,
    /// Output counted in earlier stream segments of this row.
    carried: u64,
}

impl RowOutput {
    /// The row's share after its stream counted `total`, and its output
    /// since it was first observed: none at its first observation.
    pub(crate) fn observe(previous: Option<Self>, total: u64) -> (Self, u64) {
        let mut row = previous.unwrap_or(Self {
            base: total,
            last: total,
            carried: 0,
        });
        // A re-created stream counts from zero again.
        if total < row.last {
            row.carried += row.last - row.base;
            row.base = 0;
        }
        row.last = total;
        (row, row.carried + (total - row.base))
    }
}

struct Observation {
    parent: Option<String>,
    output: Option<RowOutput>,
}

/// During a read gap the stream alone can vouch for the output baseline.
/// A rewrite, replacement or eviction discards it.
struct ChildOutput {
    id: String,
    saved: Option<RowOutput>,
}

impl ClaudeCollector {
    pub fn new() -> Self {
        Self::in_domain(PidDomain::current())
    }

    /// A collector for the processes of `domain`, which may be another
    /// machine's: synthetic data reads as on either platform.
    pub(crate) fn in_domain(domain: PidDomain) -> Self {
        Self {
            domain,
            ..Self::default()
        }
    }

    /// The registration pass of `home` for this cycle: its `sessions/`
    /// registrations within the home's allowance, reusing unchanged files.
    /// Collection continues with the same allowance. Run for every home
    /// before [`Self::place`].
    pub fn read_registrations(&mut self, home: &Home, processes: &[ProcessInfo]) {
        let pass = self.registration_pass(home, processes);
        self.passes.insert(home.path.clone(), pass);
    }

    fn registration_pass(&mut self, home: &Home, processes: &[ProcessInfo]) -> Pass {
        let mut pass = Pass::default();
        let paths = registration_paths(home, processes, &mut pass);
        let cache = self
            .registration_cache
            .entry(home.path.clone())
            .or_default();
        cache.retry_one(&paths);
        let mut previous = std::mem::take(&mut cache.files);
        for path in paths {
            let name = path.file_name().unwrap_or_default().to_owned();
            let stamp = file_stamp(&path);
            let record = match previous.remove(&path) {
                Some((old, parsed)) if Some(old) == stamp => Ok(parsed),
                _ => metadata_bytes(&path, &mut pass.budget, &mut pass.out)
                    .map(|bytes| serde_json::from_slice(&bytes).ok()),
            };
            let result = record.and_then(|parsed| {
                if let Some(stamp) = stamp {
                    cache.files.insert(path, (stamp, parsed.clone()));
                }
                parsed.ok_or_else(|| malformed_metadata(&mut pass.out))
            });
            match result {
                Ok(reg) => pass.read.push((name, reg)),
                Err(reason) => {
                    pass.complete = false;
                    pass.out.verdict(Verdict::new(
                        Provider::Claude,
                        registration_subject(&name),
                        VerdictStatus::Unknown,
                        format!("registration not usable: {reason}"),
                    ));
                }
            }
        }
        // Read priority must not change the order of the evidence.
        pass.read.sort_by(|a, b| a.0.cmp(&b.0));
        pass
    }

    /// Give each Claude Code CLI one home for this cycle, from what the
    /// homes' registration passes read: one process incarnation belongs to
    /// exactly one home. A process whose environment named its home keeps
    /// it. Otherwise the homes with a registration of this incarnation (PID
    /// and creation identity), whatever its session, decide: one such home
    /// becomes its home, and with several it is shown in none. Absence proves
    /// something only when every listed home that may hold a registration was
    /// read completely: otherwise, also while a home could not be looked at,
    /// a process with fewer than two registering homes stays unknown this
    /// cycle. Returns the processes left without a home and why.
    pub fn place(
        &mut self,
        homes: &crate::homes::PassHomes,
        processes: &mut [ProcessInfo],
    ) -> HashMap<ProcessKey, Unplaced> {
        self.stale.clear();
        let homes_read = &homes.read;
        let complete = homes_read.iter().all(|home| {
            self.passes
                .get(&home.path)
                .is_some_and(|pass| pass.complete)
        });
        let mut unplaced = HashMap::new();
        for process in processes
            .iter_mut()
            .filter(|p| coding_cli(p) && p.provider_home.is_none() && p.key.started != 0)
        {
            let registering: Vec<&Home> = homes_read
                .iter()
                .filter(|home| {
                    self.passes.get(&home.path).is_some_and(|pass| {
                        pass.read.iter().any(|(_, reg)| {
                            reg.pid == process.key.pid
                                && match_registration(reg, Some(process), &self.domain).is_ok()
                        })
                    })
                })
                .collect();
            match registering.as_slice() {
                [] | [_] if !homes.unknown.is_empty() => {
                    unplaced.insert(process.key, Unplaced::HomeNotLookedAt);
                }
                [] if complete => {}
                [home] if complete => {
                    process.provider_home =
                        Some(crate::model::ProcessHome::Resolved(home.path.clone()));
                }
                [] | [_] => {
                    unplaced.insert(process.key, Unplaced::Incomplete);
                }
                many => {
                    unplaced.insert(process.key, Unplaced::Several(many.len()));
                }
            }
        }
        self.unplaced = unplaced.clone();
        unplaced
    }

    /// Stale registrations of an unplaced process's PID, for the details of
    /// the one decision on it. Complete once every home was collected.
    pub fn stale_registrations(&self, key: ProcessKey) -> &[String] {
        self.stale.get(&key).map_or(&[], Vec::as_slice)
    }

    /// The one decision on a Claude Code CLI that owns no row and that no
    /// collected home decided on.
    fn unowned_decision(
        &self,
        process: &ProcessInfo,
        listed: &[Home],
        present: &[Home],
        looks: &mut crate::homes::Looks,
    ) -> Option<Verdict> {
        let unplaced = self.unplaced.get(&process.key);
        if unplaced.is_none()
            && process
                .home()
                .is_some_and(|home| crate::homes::listed(present, home))
        {
            return None;
        }
        let reason = match (unplaced, process.home()) {
            (Some(Unplaced::Several(homes)), _) => format!(
                "live Claude Code CLI that {homes} homes register, while its environment does not say which it uses; shown in none"
            ),
            (Some(Unplaced::Incomplete), _) => "live Claude Code CLI whose environment does not say its home, while the registration evidence is incomplete this cycle: a home's registration pass did not read every registration".into(),
            (Some(Unplaced::HomeNotLookedAt), _) => "live Claude Code CLI whose environment does not say its home, while a listed home that could register it could not be looked at this cycle".into(),
            (None, Some(_)) => match crate::providers::home_not_read(process, listed, looks) {
                Some(home) => format!("live Claude Code CLI {home}"),
                None => "live Claude Code CLI in a home that is not collected".into(),
            },
            (None, None) => "live Claude Code CLI whose home is unknown: its environment could not be read, and no session registration in a collected home names it".into(),
        };
        let verdict = Verdict::new(Provider::Claude, "process", VerdictStatus::Unknown, reason)
            .process(process.key);
        Some(
            self.stale_registrations(process.key)
                .iter()
                .fold(verdict, |verdict, stale| verdict.detail(stale.clone())),
        )
    }

    pub fn collect(&mut self, home: &Home, processes: &[ProcessInfo]) -> ProviderResult {
        let now = now_ms();
        let (statusline, mut diagnostics) = crate::settings::user_home()
            .map(|user_home| crate::claude_status::read_cache(&user_home, home, now))
            .unwrap_or_default();
        let mut out = self.collect_with(home, processes, &statusline, now);
        out.diagnostics.append(&mut diagnostics);
        out
    }

    /// Collection with explicit statusline observations, at `now`, the
    /// wall clock in milliseconds (tests give both).
    pub fn collect_with(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        statusline: &[StatuslineReading],
        now: u64,
    ) -> ProviderResult {
        self.generation = self.generation.wrapping_add(1);
        let turn = self.turns.entry(home.path.clone()).or_default();
        *turn = turn.wrapping_add(1);
        self.turn = *turn;
        self.now = now;
        let generation = self.generation;
        self.startup = StartupBudget::default();
        self.traversed = 0;
        // This cycle's registration pass, read before the homes were
        // reconciled; a home collected on its own reads it now.
        let pass = match self.passes.remove(&home.path) {
            Some(pass) => pass,
            None => self.registration_pass(home, processes),
        };
        let Pass {
            mut budget,
            mut out,
            read,
            complete,
        } = pass;
        let mut roots: HashMap<(String, ProcessKey), Root> = HashMap::new();
        let mut rejected: HashMap<u32, String> = HashMap::new();
        let by_pid: HashMap<_, _> = processes.iter().map(|p| (p.key.pid, p)).collect();
        for (name, reg) in read {
            let process = by_pid.get(&reg.pid).copied();
            match match_registration(&reg, process, &self.domain) {
                // The collector records the one decision on such a process.
                Ok(p) if self.unplaced.contains_key(&p.key) => {}
                // One process incarnation belongs to one home. A copy of a home
                // can hold another home's registration.
                Ok(p) if p.provider_home.is_some() && !uses_home(p, home) => {
                    let mut verdict = Verdict::new(
                        Provider::Claude,
                        registration_subject(&name),
                        VerdictStatus::Rejected,
                        "registration names a process that belongs to another home",
                    )
                    .process(p.key)
                    .detail(format!("registered PID {}", reg.pid));
                    if uuid(&reg.session_id) {
                        verdict = verdict.session(reg.session_id.clone());
                    }
                    out.verdict(verdict);
                }
                Ok(p) => {
                    roots.insert(
                        (reg.session_id.clone(), p.key),
                        Root {
                            registration: Some(reg),
                            process: p.clone(),
                            resumed: false,
                            session: String::new(),
                            evidence: registration_evidence(&self.domain).into(),
                        },
                    );
                }
                Err(mismatch) => {
                    let subject = registration_subject(&name);
                    if let Some(message) = mismatch.diagnostic() {
                        warn(&mut out, message);
                    }
                    let reason = mismatch.reason();
                    // A stale registration of an unplaced process's PID is a
                    // detail of the one decision on that process.
                    if let Some(p) = process.filter(|p| self.unplaced.contains_key(&p.key)) {
                        self.stale
                            .entry(p.key)
                            .or_default()
                            .push(format!("{subject} in home {:?}: {reason}", home.label));
                        continue;
                    }
                    rejected.insert(reg.pid, reason.clone());
                    let mut verdict =
                        Verdict::new(Provider::Claude, subject, mismatch.status(), reason)
                            .detail(format!("registered PID {}", reg.pid));
                    if uuid(&reg.session_id) {
                        verdict = verdict.session(reg.session_id.clone());
                    }
                    if let Some(p) = process {
                        verdict = verdict.process(p.key);
                    }
                    out.verdict(verdict);
                }
            }
        }
        let registered: HashSet<_> = roots.keys().map(|(_, key)| *key).collect();
        for p in processes
            .iter()
            .filter(|p| coding_cli(p) && uses_home(p, home))
        {
            // Registrations track in-process session switches; startup args do not.
            if registered.contains(&p.key) {
                continue;
            }
            if p.key.started == 0 {
                warn(
                    &mut out,
                    "process creation identity is unavailable; owner omitted",
                );
                out.verdict(
                    Verdict::new(
                        Provider::Claude,
                        "process",
                        VerdictStatus::Unknown,
                        "live Claude Code CLI whose creation identity is unavailable; owner omitted",
                    )
                    .process(p.key),
                );
                continue;
            }
            // Its registration may be one this pass did not read, naming a
            // later session than its startup arguments.
            if !complete {
                out.verdict(
                    Verdict::new(
                        Provider::Claude,
                        "process",
                        VerdictStatus::Unknown,
                        "live Claude Code CLI without a registration read this cycle, while the home's registration pass was incomplete; its startup arguments are not used",
                    )
                    .process(p.key),
                );
                continue;
            }
            if let Some((session, resumed)) = argument_session(&p.args) {
                let entry = roots
                    .entry((session.clone(), p.key))
                    .or_insert_with(|| Root {
                        registration: None,
                        process: p.clone(),
                        resumed,
                        session: session.clone(),
                        evidence: if resumed {
                            "live CLI --resume UUID (shared conversation may be ambiguous)"
                        } else {
                            "live CLI --session-id UUID"
                        }
                        .into(),
                    });
                entry.resumed |= resumed;
            } else {
                let mut verdict = Verdict::new(
                    Provider::Claude,
                    "process",
                    VerdictStatus::Unknown,
                    "live Claude Code CLI without session evidence: no accepted registration and no single --session-id/--resume UUID argument",
                )
                .process(p.key);
                if let Some(reason) = rejected.get(&p.key.pid) {
                    verdict =
                        verdict.detail(format!("its registration was not accepted: {reason}"));
                }
                out.verdict(verdict);
            }
        }
        let mut roots: Vec<_> = roots.into_iter().collect();
        roots.sort_by(|a, b| a.0.cmp(&b.0));
        if roots.len() > 32 {
            warn(&mut out, "live root limit reached; coverage is partial");
            for ((session, key), _) in roots.drain(32..) {
                out.verdict(
                    Verdict::new(
                        Provider::Claude,
                        "session",
                        VerdictStatus::Unknown,
                        "live root limit (32) reached; this session was not collected",
                    )
                    .process(key)
                    .session(session),
                );
            }
        }
        // A conversation can be open in several live CLIs. Account for its
        // transcript exactly once, preferring the process most likely writing.
        let mut writers: HashMap<String, (ProcessKey, WriterRank)> = HashMap::new();
        for ((session, _), root) in &roots {
            let rank = writer_rank(root);
            let writer = writers
                .entry(session.clone())
                .or_insert((root.process.key, rank));
            if rank > writer.1 {
                *writer = (root.process.key, rank);
            }
        }
        // Each pass starts at another root, so no root's children always
        // come last for stream slots and metadata reads.
        if !roots.is_empty() {
            let start = (self.turn % roots.len() as u64) as usize;
            roots.rotate_left(start);
        }
        // Discover the work before reserving any reads. A writer with no
        // children or only cached metadata needs no share of the file limit.
        let mut projects = None;
        let mut pending = Vec::with_capacity(roots.len());
        let mut writers_left = writers.len();
        for ((session, _), mut root) in roots {
            root.session = session;
            let plan = (writers[&root.session].0 == root.process.key).then(|| {
                let entry_cap =
                    budget.entries + MAX_ENTRIES.saturating_sub(budget.entries) / writers_left;
                writers_left -= 1;
                self.plan_writer(home, &root, entry_cap, &mut projects, &mut budget, &mut out)
            });
            pending.push((root, plan));
        }
        let plans = pending.iter_mut().filter_map(|(_, plan)| plan.as_mut());
        WriterPlan::share_reads(plans, &mut budget);
        let mut writers_left = writers.len();
        let mut unresolved = Vec::new();
        for (root, plan) in pending {
            let mut agent = root_agent(home, &root, self.now);
            let root_id = agent.id.clone();
            let measured = statusline
                .iter()
                .filter(|r| r.session_id == root.session && r.context_capacity.is_some())
                .max_by_key(|r| r.written_at_ms)
                .and_then(|r| r.context_capacity);
            let verdict = Verdict::new(
                Provider::Claude,
                "session",
                VerdictStatus::Shown,
                root.evidence.clone(),
            )
            .process(root.process.key)
            .session(root.session.clone())
            .row(root_id.clone());
            let writer = writers[&root.session].0;
            // Evidence of a prompt that costs no read: a turn of its
            // registration.
            let keeps_transcript = !root
                .process
                .args
                .iter()
                .any(|arg| arg == "--no-session-persistence");
            let registration = match &root.registration {
                Some(registration) => turn_shown(registration, keeps_transcript),
                None => Err("registration: none found"),
            };
            let Some(plan) = plan else {
                agent.prompt = match registration {
                    Ok(()) => Prompt::Seen,
                    Err(registration) => Prompt::NotSeen(vec![
                        registration.into(),
                        // The writer's own decision says what its lookup
                        // found: a prompt it shows makes this one a row too.
                        format!(
                            "transcript: lookup left to PID {}, which shares the conversation",
                            writer.pid
                        ),
                    ]),
                };
                agent.shared_with = Some(writer);
                agent.notes.push(format!(
                    "Conversation transcript accounted to likely writer PID {}.",
                    writer.pid
                ));
                apply_capacity(&mut agent, measured);
                out.verdict(verdict.detail(format!(
                    "shared conversation; transcript accounted to likely writer PID {}",
                    writer.pid
                )));
                out.agents.push(agent);
                continue;
            };
            let allowance = budget.remaining / writers_left;
            writers_left -= 1;
            let mut root_budget = budget.part(allowance);
            root_budget.files_left += plan.reads;
            let transcript = plan.transcript;
            let mut candidates = Vec::new();
            // Read after child discovery and the row's own read, which need
            // the bytes more.
            let mut prompt = |this: &mut Self, budget: &mut Budget, out: &mut ProviderResult| {
                let Err(registration) = registration else {
                    return Prompt::Seen;
                };
                match this.transcript_prompt(
                    &home.path,
                    &root.session,
                    transcript.as_deref(),
                    &mut projects,
                    budget,
                    out,
                ) {
                    Ok(()) => Prompt::Seen,
                    Err(mut why) => {
                        why.insert(0, registration.into());
                        Prompt::NotSeen(why)
                    }
                }
            };
            if let Some(path) = &transcript {
                // Child ownership/status sources are processed before heavy
                // root logs, while reserving a fair recent root observation.
                let root_log_reserve = (root_budget.remaining / 3).min(RECENT_BYTES);
                root_budget.remaining -= root_log_reserve;
                self.children(
                    home,
                    &root,
                    plan.children,
                    &mut root_budget,
                    &mut out,
                    &mut candidates,
                );
                root_budget.remaining += root_log_reserve;
                let data = self.scan(
                    path,
                    StreamKind::RootTranscript,
                    generation,
                    &mut root_budget,
                    &mut out,
                );
                // A reply the row's reader found settles it before the scan
                // from the start, which a long first prompt keeps for passes.
                agent.prompt = if data.replied {
                    Prompt::Seen
                } else {
                    prompt(self, &mut root_budget, &mut out)
                };
                apply_transcript(&mut agent, &data, &mut out);
                // What is still to be read can hold the next message.
                if agent.activity == Activity::Idle
                    && data.complete
                    && let Some(failure) = data.failure
                {
                    agent.activity = Activity::Failed;
                    agent
                        .activity_source
                        .push_str("; the newest message is an API error");
                    agent.failure = Some(failure.kind);
                    // A dialog that you open and close gives `idle` a later date.
                    agent.activity_since_ms = failure.at;
                }
                apply_capacity(&mut agent, measured);
            } else {
                agent.prompt = prompt(self, &mut root_budget, &mut out);
                agent
                    .notes
                    .push("transcript not found within bounded project discovery".into());
                apply_capacity(&mut agent, measured);
            }
            // The stale status of a helper's registration hides no activity.
            if agent.prompt == Prompt::Seen
                && agent
                    .notes
                    .iter()
                    .any(|n| n.starts_with("registration status is stale"))
            {
                warn(
                    &mut out,
                    "registration activity status is stale or has no understood timestamp",
                );
            }
            out.verdict(row_details(verdict, &agent));
            out.agents.push(agent);
            // Resolve explicit nesting only through live candidates. Unknown or
            // terminal parents never silently turn into root children. Parent
            // keys are fixed before admission, so the order candidates were
            // found in cannot change the hierarchy.
            let parents: Vec<Option<Option<ChildKey>>> = candidates
                .iter()
                .map(|c| {
                    c.parent
                        .as_deref()
                        .map(|parent| parent_key(&candidates, &c.key.0, parent))
                })
                .collect();
            let mut admitted: HashMap<ChildKey, (String, u64)> = HashMap::new();
            for _ in 0..MAX_DEPTH {
                let mut changed = false;
                for (candidate, parent_key) in candidates.iter_mut().zip(&parents) {
                    if candidate.agent.is_none() {
                        continue;
                    }
                    let parent = match parent_key {
                        None => Some((root_id.clone(), root.process.started_at_ms)),
                        Some(None) => None,
                        Some(Some(key)) => admitted.get(key).cloned(),
                    };
                    if let Some((parent_id, parent_started)) = parent {
                        if candidate.started < parent_started {
                            continue;
                        }
                        let mut child = candidate.agent.take().expect("checked above");
                        child.parent_id = Some(parent_id);
                        admitted
                            .insert(candidate.key.clone(), (child.id.clone(), candidate.started));
                        out.verdict(row_details(
                            Verdict::new(
                                Provider::Claude,
                                candidate.subject,
                                VerdictStatus::Shown,
                                child.evidence.clone(),
                            )
                            .process(root.process.key)
                            .session(root.session.clone())
                            .row(child.id.clone()),
                            &child,
                        ));
                        out.agents.push(child);
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
            if candidates.iter().any(|c| c.agent.is_some()) {
                warn(
                    &mut out,
                    "child hierarchy has a missing, stale, cyclic or too-deep parent; children omitted",
                );
                for candidate in &candidates {
                    let Some(child) = &candidate.agent else {
                        continue;
                    };
                    unresolved.push(child.id.clone());
                    out.verdict(
                        Verdict::new(
                            Provider::Claude,
                            candidate.subject,
                            VerdictStatus::Rejected,
                            "parent is missing, not live, started later, cyclic or too deep",
                        )
                        .process(root.process.key)
                        .session(root.session.clone())
                        .detail(format!("child {}", candidate.label())),
                    );
                }
            }
            budget.settle(allowance, root_budget);
        }
        // This home's streams that this cycle did not use are dropped.
        // Other homes' streams were used by their own collections.
        self.streams
            .retain(|path, s| s.generation == generation || !path.starts_with(&home.path));
        let recent = |seen: u64| generation.wrapping_sub(seen) < DISCOVERY_KEEP;
        self.parsed.retain(|_, (_, _, seen)| recent(*seen));
        self.headers.retain(|_, memo| recent(memo.seen));
        self.listings.retain(|_, listing| recent(listing.seen));
        self.active.retain(|_, seen| recent(*seen));
        self.prompt_scans.retain(|_, scan| recent(scan.seen));
        self.observe_rows(home, unresolved, &mut out);
        // Verdict details were written before the per-row normalization above.
        let since: HashMap<&str, u64> = out
            .agents
            .iter()
            .filter_map(|a| Some((a.id.as_str(), a.usage.output_since_start?)))
            .collect();
        for verdict in &mut out.verdicts {
            let Some(value) = verdict.row_id.as_deref().and_then(|id| since.get(id)) else {
                continue;
            };
            for detail in &mut verdict.details {
                if detail.starts_with(OUTPUT_DETAIL) {
                    *detail = format!("{OUTPUT_DETAIL}{value} tokens");
                }
            }
        }
        if budget.remaining == 0 {
            warn(
                &mut out,
                "512 KiB collection read budget exhausted; coverage is partial",
            );
        }
        out.incomplete = budget.remaining == 0 || !complete;
        out
    }

    /// Load a bounded directory snapshot. Entries come from a sorted
    /// snapshot of the directory, and a name cursor carries each pass across
    /// cycles, so resuming never re-reads the directory prefix.
    ///
    /// The directory is read again only when it has no snapshot, its mtime
    /// changed, or a pass starts, and only when a whole `MAX_LISTING` read
    /// still fits `MAX_TRAVERSE` this cycle; otherwise the previous snapshot
    /// serves. Charge every entry to traversal before filtering by name.
    /// The two directories share their selection allowance once we know
    /// how much each of them can use.
    fn listing<'a>(
        &mut self,
        path: &'a Path,
        eligible: fn(&OsStr) -> bool,
        out: &mut ProviderResult,
    ) -> ChildDirectory<'a> {
        let empty = |fresh| ChildDirectory {
            path,
            state: Listing::default(),
            fresh,
        };
        let stamp = match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => meta.modified().ok(),
            Ok(_) => {
                self.listings.remove(path);
                return empty(true);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.listings.remove(path);
                return empty(true);
            }
            Err(_) => {
                warn(out, "metadata directory is unreadable; coverage is partial");
                return empty(false);
            }
        };
        let mut state = self.listings.remove(path).unwrap_or_default();
        state.seen = self.generation;
        let refresh =
            !state.loaded || stamp.is_none() || state.stamp != stamp || state.after.is_none();
        let mut fresh = state.loaded && !refresh;
        if refresh && self.traversed + MAX_LISTING <= MAX_TRAVERSE {
            match fs::read_dir(path) {
                Ok(iter) => {
                    let mut names = Vec::new();
                    // Every traversed entry counts, symlinks and unreadable
                    // entries included, and none is fetched past the limit.
                    let (items, limited) = bounded(iter, MAX_LISTING);
                    self.traversed += items.len();
                    state.overflow = limited;
                    for item in items {
                        match item {
                            Ok(item) => {
                                let name = item.file_name();
                                if eligible(&name)
                                    && item.file_type().is_ok_and(|t| !t.is_symlink())
                                {
                                    names.push(name);
                                }
                            }
                            Err(_) => warn(out, "directory entry unreadable; coverage is partial"),
                        }
                    }
                    names.sort();
                    state.names = names;
                    state.stamp = stamp;
                    state.loaded = true;
                    fresh = true;
                    if state.overflow {
                        warn(
                            out,
                            "directory may have more entries than one snapshot reads (16,384); later entries are not reached",
                        );
                    }
                }
                Err(_) => warn(out, "metadata directory is unreadable; coverage is partial"),
            }
        } else if refresh {
            warn(
                out,
                "directory snapshot deferred by the per-cycle traversal limit; coverage is partial",
            );
        }
        ChildDirectory { path, state, fresh }
    }

    fn window(
        &mut self,
        directory: ChildDirectory<'_>,
        share: usize,
        budget: &mut Budget,
        out: &mut ProviderResult,
    ) -> (Vec<PathBuf>, bool) {
        let start = directory.start();
        let ChildDirectory {
            path,
            mut state,
            fresh,
        } = directory;
        if !state.loaded {
            return (vec![], fresh);
        }
        let allowed = share
            .min(MAX_ENTRIES.saturating_sub(budget.entries))
            .max(MIN_LISTING_STEP);
        let end = (start + allowed).min(state.names.len());
        let window: Vec<PathBuf> = state.names[start..end]
            .iter()
            .map(|name| path.join(name))
            .collect();
        budget.entries += window.len();
        let pass_end = end == state.names.len();
        state.after = if pass_end {
            None
        } else {
            state.names.get(end - 1).cloned()
        };
        let complete = fresh && start == 0 && pass_end && !state.overflow;
        if !pass_end {
            warn(out, "directory entry limit reached; coverage is partial");
        }
        self.listings.insert(path.to_owned(), state);
        (window, complete)
    }

    /// Recheck this workflow run directory or native child metadata file
    /// every cycle until it ends.
    fn track(&mut self, path: PathBuf, out: &mut ProviderResult) {
        if self.active.len() < MAX_ACTIVE || self.active.contains_key(&path) {
            self.active.insert(path, self.generation);
        } else {
            warn(
                out,
                "possibly live child limit reached; such children are found only by the listing window",
            );
        }
    }

    /// Tracked children directly inside `dir` together with this cycle's
    /// window, in name order.
    fn discovery_order(&self, dir: &Path, listed: Vec<PathBuf>) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self
            .active
            .keys()
            .filter(|path| path.parent() == Some(dir))
            .cloned()
            .chain(listed)
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }

    /// The previous parse of `path` while its length and mtime are unchanged.
    fn cached(&mut self, path: &Path, stamp: Option<Stamp>) -> Option<Parsed> {
        let generation = self.generation;
        match self.parsed.get_mut(path) {
            Some((old, parsed, seen)) if Some(*old) == stamp => {
                *seen = generation;
                Some(parsed.clone())
            }
            Some(_) => {
                self.parsed.remove(path);
                None
            }
            None => None,
        }
    }

    fn remember(&mut self, path: PathBuf, stamp: Option<Stamp>, parsed: Parsed) {
        if let Some(stamp) = stamp
            && (self.parsed.len() < MAX_PARSED || self.parsed.contains_key(&path))
        {
            self.parsed.insert(path, (stamp, parsed, self.generation));
        }
    }

    /// Reads `path` within `budget` with its kept stream. When all 128 kept
    /// streams were used this cycle, the file is read with a stream that is
    /// not kept: from its recent end, like a stream read the first time.
    fn scan(
        &mut self,
        path: &Path,
        kind: StreamKind,
        generation: u64,
        budget: &mut Budget,
        out: &mut ProviderResult,
    ) -> StreamData {
        if !self.streams.contains_key(path) && self.streams.len() >= MAX_FILES {
            // Make room from a stream this cycle has not used yet, so streams
            // that earlier cycles keep alive cannot lock new paths out.
            // A root transcript may also take a child's slot that was used
            // this cycle (its data is already returned): at most 32 roots
            // share the 128 slots, so a root row always keeps its stream.
            let root_log = matches!(kind, StreamKind::RootTranscript);
            // Only a journal evicts a journal: a journal supports a claim
            // only once read to its end, while a transcript is sampled again.
            let journal = matches!(kind, StreamKind::Journal);
            let victim = self
                .streams
                .iter()
                .filter(|(_, s)| match s.kind {
                    // No stream evicts a root transcript: at most 32 roots,
                    // so at least 96 slots always hold other streams.
                    StreamKind::RootTranscript => false,
                    StreamKind::Journal if !journal && !root_log => false,
                    _ => root_log || s.generation != generation,
                })
                .min_by(|a, b| {
                    (a.1.generation == generation, a.1.generation, a.0).cmp(&(
                        b.1.generation == generation,
                        b.1.generation,
                        b.0,
                    ))
                })
                .map(|(p, _)| p.clone());
            match victim {
                Some(victim) => {
                    self.streams.remove(&victim);
                }
                None => warn(
                    out,
                    "stream limit reached this cycle; further transcripts are read from their recent end",
                ),
            }
        }
        let mut unkept = None;
        let stream = if self.streams.len() < MAX_FILES || self.streams.contains_key(path) {
            self.streams
                .entry(path.to_owned())
                .or_insert_with(|| Stream::new(kind))
        } else {
            unkept.insert(Stream::new(kind))
        };
        stream.generation = generation;
        if stream.told.is_some_and(|told| told != generation) {
            stream.told = None;
            stream.output_written = Written::default();
        }
        // A retained stream owns its result. Take the backup out before
        // every scan so a reset or failed recheck cannot resurrect it.
        if matches!(kind, StreamKind::Transcript)
            && let Some(memo) = self.headers.remove(path)
            && stream.identity.is_none()
        {
            stream.restore_header(memo);
        }
        let allowance = budget.remaining.min(kind.limit());
        let mut stream_budget = budget.part(allowance);
        stream.update_scoped(path, &mut stream_budget, &mut self.startup, out);
        budget.remaining -= allowance - stream_budget.remaining;
        if matches!(kind, StreamKind::Transcript)
            && self.headers.len() < MAX_PARSED
            && let Some(memo) = stream.header(generation)
        {
            self.headers.insert(path.to_owned(), memo);
        }
        let mut data = stream.data();
        if data.output_written.is_some() {
            stream.told = Some(generation);
        }
        // A stream that is not kept begins anew each time, so it tells nothing.
        if unkept.is_some() {
            data.output_written = None;
        }
        data
    }

    /// Carry counts between consecutive appearances of a row. Across a
    /// gap, only the matching stream has a baseline. Save it when the
    /// row is admitted, before an interruption can replace the stream.
    fn observe_rows(&mut self, home: &Home, unresolved: Vec<String>, out: &mut ProviderResult) {
        let mut previous = self.rows.remove(&home.path).unwrap_or_default();
        hold_interrupted_children(&previous, unresolved, out);
        for stream in self.streams.values() {
            if stream.generation == self.generation
                && let Some(child) = &stream.child_output
                && let Some(row) = previous.get_mut(&child.id)
                && row.output.is_none()
            {
                row.output = child.saved;
            }
        }
        let mut rows = HashMap::new();
        for agent in &mut out.agents {
            let before = previous.get(&agent.id).and_then(|row| row.output);
            let output = match agent.usage.output_since_start {
                Some(total) => {
                    let (row, since) = RowOutput::observe(before, total);
                    agent.usage.output_since_start = Some(since);
                    Some(row)
                }
                None => before,
            };
            if output.is_some() {
                rows.insert(
                    agent.id.clone(),
                    Observation {
                        output,
                        parent: agent.parent_id.clone(),
                    },
                );
            }
        }
        for stream in self.streams.values_mut() {
            if stream.generation == self.generation
                && let Some(child) = &mut stream.child_output
                && !out.unread_rows.contains(&child.id)
            {
                child.saved = rows.get(&child.id).and_then(|row| row.output);
            }
        }
        for id in &out.unread_rows {
            if let Some((id, mut row)) = previous.remove_entry(id) {
                row.output = None;
                rows.insert(id, row);
            }
        }
        self.rows.insert(home.path.clone(), rows);
    }

    fn bind_child_output(&mut self, path: &Path, agent: &Agent) {
        if let Some(stream) = self.streams.get_mut(path)
            && stream
                .child_output
                .as_ref()
                .is_none_or(|row| row.id != agent.id)
        {
            stream.child_output = Some(ChildOutput {
                id: agent.id.clone(),
                saved: None,
            });
        }
    }

    fn native_metadata(
        &mut self,
        root: &Root,
        unit: NativeUnit,
        budget: &mut Budget,
        tally: &mut Tally,
        out: &mut ProviderResult,
    ) -> Option<NativeChild> {
        let NativeUnit {
            path,
            id,
            stamp,
            meta: cached,
            tracked,
        } = unit;
        let meta = match cached {
            Some(meta) => meta,
            None => match read_metadata::<NativeMeta>(&path, budget, out) {
                Ok(meta) => meta,
                Err(reason) => {
                    if tracked {
                        self.track(path, out);
                    } else if matches!(reason, NOT_READ_BUDGET | NOT_READ_FILES) {
                        // Keep explain's limited space for individual decisions.
                        *tally.native_deferred.entry(reason).or_default() += 1;
                        return None;
                    }
                    out.verdict(native_verdict(
                        root,
                        &id,
                        VerdictStatus::Unknown,
                        &format!("child metadata not usable: {reason}"),
                    ));
                    return None;
                }
            },
        };
        if meta.finished == Some(true) {
            self.remember(path, stamp, Parsed::Terminal);
            tally.native_finished += 1;
            return None;
        }
        self.remember(path.clone(), stamp, Parsed::Native(meta.clone()));
        if meta.agent_id.as_deref().is_some_and(|v| v != id)
            || meta
                .session_id
                .as_deref()
                .is_some_and(|v| v != root.session)
        {
            warn(out, "native child metadata identity mismatch");
            out.verdict(native_verdict(
                root,
                &id,
                VerdictStatus::Rejected,
                "child metadata names another agent or session",
            ));
            return None;
        }
        Some(NativeChild { path, id, meta })
    }

    fn native_child(
        &mut self,
        home: &Home,
        root: &Root,
        child: NativeChild,
        budget: &mut Budget,
        out: &mut ProviderResult,
    ) -> Option<Candidate> {
        let transcript = child.transcript();
        let NativeChild { path, id, meta } = child;
        let id = id.as_str();
        let generation = self.generation;
        let data = self.scan(&transcript, StreamKind::Transcript, generation, budget, out);
        // The first identity-bearing transcript record is the run-start
        // evidence. The metadata mtime only affects read order.
        let Some(started) = data.first_at.filter(|_| {
            data.session.as_deref() == Some(&root.session) && data.agent_id.as_deref() == Some(id)
        }) else {
            if data.interrupted {
                out.unread_rows.insert(root.child_id(home, id));
            }
            // A deferred header may verify on a later cycle.
            self.track(path, out);
            warn(
                out,
                "native child has no verified transcript run start; candidate omitted",
            );
            out.verdict(native_verdict(root, id,
                VerdictStatus::Unknown,
                "unfinished child has no verified transcript run start (identity header missing, mismatched or deferred)",
            ));
            return None;
        };
        if started < root.process.started_by_ms() {
            warn(
                out,
                "unfinished native candidate predates live parent incarnation; resumed-run liveness is unknown",
            );
            out.verdict(native_verdict(root, id,
                VerdictStatus::Unknown,
                if started < root.process.started_at_ms {
                    "unfinished child run started before the live parent process; resumed-run liveness is unknown"
                } else {
                    START_UNCERTAIN
                },
            ));
            return None;
        }
        let parent = meta.parent_agent_id.or(data.parent_agent_id.clone());
        let mut agent = child_agent(
            home,
            root,
            RowKind::Subagent,
            id,
            id,
            started,
            "native child transcript identity and current-incarnation run start",
        );
        self.bind_child_output(&transcript, &agent);
        agent.agent_type = meta.agent_type;
        agent.name = meta
            .description
            .filter(|s| !s.trim().is_empty())
            .or_else(|| agent.agent_type.clone())
            .unwrap_or_else(|| format!("Agent {id}"));
        agent.model = meta.model;
        agent.effort = meta.effort;
        apply_transcript(&mut agent, &data, out);
        apply_capacity(&mut agent, None);
        (agent.activity, agent.activity_source) = if root.process.suspended {
            (
                Activity::Suspended,
                "unfinished native child; parent process suspended".into(),
            )
        } else {
            transcript_activity(&mut agent, data.last_at, self.now)
        };
        self.track(path, out);
        Some(Candidate {
            subject: "native child",
            key: (None, id.into()),
            parent,
            started,
            agent: Some(agent),
        })
    }

    fn plan_writer(
        &mut self,
        home: &Home,
        root: &Root,
        entry_cap: usize,
        projects: &mut Option<Projects>,
        budget: &mut Budget,
        out: &mut ProviderResult,
    ) -> WriterPlan {
        let cwd = root
            .registration
            .as_ref()
            .and_then(|r| r.cwd.as_deref())
            .map(Path::new)
            .or(root.process.cwd.as_deref());
        let transcript = locate_transcript(&home.path, &root.session, cwd, projects, budget, out);
        let mut children = Children::default();
        if let Some(project) = transcript.as_deref().and_then(Path::parent) {
            if root.process.started_at_ms == 0 {
                warn(
                    out,
                    "parent process start timestamp is unknown; child incarnation coverage unavailable",
                );
            } else {
                let session_dir = project.join(&root.session);
                children = self.discover(root, &session_dir, entry_cap, budget, out);
            }
        }
        let reads = children.unread.len() + children.live.iter().filter(|u| u.needs_read()).count();
        WriterPlan {
            transcript,
            children,
            reads,
        }
    }

    /// One unit per native child and workflow run, classified with file
    /// status and the parse cache only. The two directories share entry slots.
    fn discover(
        &mut self,
        root: &Root,
        session_dir: &Path,
        entry_cap: usize,
        budget: &mut Budget,
        out: &mut ProviderResult,
    ) -> Children {
        let subagents = session_dir.join("subagents");
        let runs_dir = subagents.join("workflows");
        let summaries_dir = session_dir.join("workflows");
        let files = self.listing(&subagents, |name| native_id(name).is_some(), out);
        let directories = self.listing(&runs_dir, run_name, out);
        let available = entry_cap.saturating_sub(budget.entries);
        // Keep half for workflows while they need it. Otherwise a directory
        // full of native children can use the space they would leave idle.
        let share = (available / 2).max(available.saturating_sub(directories.remaining()));
        let (listed, natives_complete) = self.window(files, share, budget, out);
        let natives = self.discovery_order(&subagents, listed);
        let share = entry_cap.saturating_sub(budget.entries);
        let (listed, runs_complete) = self.window(directories, share, budget, out);
        let runs = self.discovery_order(&runs_dir, listed);
        if !natives_complete {
            warn(
                out,
                "native subagent discovery is partial this cycle; running subagents may be missing until later cycles reach them",
            );
            out.verdict(
                Verdict::new(
                    Provider::Claude,
                    "native children",
                    VerdictStatus::Unknown,
                    "native child discovery is partial this cycle: the directory entry share cut the listing; later cycles continue where it stopped, and children already known to be possibly live are rechecked every cycle",
                )
                .process(root.process.key)
                .session(root.session.clone()),
            );
        }
        if !runs_complete {
            warn(
                out,
                "workflow run discovery is partial this cycle; running workflow members may be missing until later cycles reach them",
            );
            out.verdict(runs_verdict(
                root,
                VerdictStatus::Unknown,
                "workflow run discovery is partial this cycle: the shared directory entry limit cut the run directory listing; later cycles continue where it stopped, and runs already known to be possibly live are rechecked every cycle".into(),
            ));
        }
        let mut tally = Tally::default();
        let (mut live, mut unread) = (Vec::new(), Vec::new());
        for path in natives {
            let Some(id) = path.file_name().and_then(native_id).map(str::to_owned) else {
                continue;
            };
            // Tracked again only while the child may be live.
            let tracked = self.active.remove(&path).is_some();
            let stamp = file_stamp(&path);
            let meta = match self.cached(&path, stamp) {
                Some(Parsed::Terminal) => {
                    tally.native_finished += 1;
                    continue;
                }
                Some(Parsed::Native(meta)) => Some(meta),
                _ => None,
            };
            let unread_meta = meta.is_none() && !tracked;
            let unit = Unit::Native(NativeUnit {
                path,
                id,
                stamp,
                meta,
                tracked,
            });
            if unread_meta {
                unread.push(unit);
            } else {
                live.push(unit);
            }
        }
        for dir in runs {
            let Some(run) = dir.file_name().and_then(|s| s.to_str()).map(str::to_owned) else {
                continue;
            };
            let tracked = self.active.remove(&dir).is_some();
            if !safe_id(&run) || !dir.is_dir() {
                continue;
            }
            let summary = summaries_dir.join(format!("{run}.json"));
            match fs::symlink_metadata(&summary) {
                Ok(_) => {
                    let stamp = file_stamp(&summary);
                    // A summary records its run's start, so one last written
                    // before the live parent started cannot hold a current
                    // run. Skipped unread; this can only omit members.
                    if written_before(stamp, root.process.started_at_ms) {
                        tally.earlier_summaries += 1;
                        continue;
                    }
                    let parsed = match self.cached(&summary, stamp) {
                        Some(Parsed::Terminal) => {
                            tally.finished += 1;
                            continue;
                        }
                        Some(Parsed::Summary(parsed)) => Some(parsed),
                        _ => None,
                    };
                    let unread_summary = parsed.is_none() && !tracked;
                    let unit = Unit::Run(RunUnit {
                        run,
                        dir,
                        summary,
                        stamp,
                        parsed,
                        tracked,
                        has_summary: true,
                    });
                    if unread_summary {
                        unread.push(unit);
                    } else {
                        live.push(unit);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Every member start is a journal append, so a journal
                    // last written before the parent started holds none.
                    let journal = file_stamp(&dir.join("journal.jsonl"));
                    if written_before(journal, root.process.started_at_ms) {
                        tally.earlier_unsummarized += 1;
                        continue;
                    }
                    live.push(Unit::Run(RunUnit {
                        run,
                        dir,
                        summary,
                        stamp: None,
                        parsed: None,
                        tracked,
                        has_summary: false,
                    }));
                }
                Err(_) => {
                    if tracked {
                        self.track(dir.clone(), out);
                    }
                    out.verdict(
                        Verdict::new(
                            Provider::Claude,
                            "workflow run",
                            VerdictStatus::Unknown,
                            "whether this run has a summary could not be checked",
                        )
                        .process(root.process.key)
                        .session(root.session.clone())
                        .detail(format!("run {run}")),
                    );
                }
            }
        }
        Children {
            live,
            unread,
            tally,
        }
    }

    /// Once a log needs reading, leave room for a full read of the largest
    /// kind in this batch, up to half its initial bytes. A small journal
    /// can still lead to many member transcripts. Finished records take no
    /// share.
    fn readers(
        &mut self,
        root: &Root,
        units: &mut VecDeque<Unit>,
        budget: &mut Budget,
        tally: &mut Tally,
        out: &mut ProviderResult,
    ) -> Readers {
        let limit = budget.remaining / 2;
        let mut reserve = 0;
        let mut readers = Readers::default();
        while let Some(unit) = units.pop_front_if(|unit| {
            readers.is_empty() || unit.read_len() <= budget.remaining.saturating_sub(reserve)
        }) {
            match unit {
                Unit::Native(child) => {
                    if let Some(child) = self.native_metadata(root, child, budget, tally, out) {
                        readers.native.push(child);
                        reserve = reserve.max(StreamKind::Transcript.limit()).min(limit);
                    }
                }
                Unit::Run(run) => {
                    if let Some(run) = self.run_metadata(root, run, budget, tally, out) {
                        readers.runs.push(run);
                        reserve = reserve.max(StreamKind::Journal.limit()).min(limit);
                    }
                }
            }
        }
        readers
    }

    /// For scheduling only. The reader checks the file and cursor again.
    /// On later passes a cached cursor can tell us what it didn't finish
    /// without another metadata lookup on every file.
    fn backlog(&self, path: &Path) -> u64 {
        // A journal can first open a transcript on any pass. Without a
        // cursor, don't mistake a file we haven't read for an empty one.
        let Some(stream) = self.streams.get(path) else {
            return fs::symlink_metadata(path).map_or(0, |m| m.len());
        };
        stream
            .previous_len
            .saturating_sub(stream.offset)
            .saturating_add(stream.tail.bytes.len() as u64)
    }

    fn request<'a>(&self, log: ChildLog<'a>) -> (ReadPlan, ChildLog<'a>) {
        let bytes = self.backlog(&log.path());
        (
            ReadPlan::transcript(bytes, StreamKind::Transcript.limit()),
            log,
        )
    }

    /// A journal's size says nothing about the number or size of the logs
    /// it opens. Learn every member in the batch before reading any log.
    fn transcripts<'a>(
        &mut self,
        root: &Root,
        readers: &'a mut Readers,
        budget: &mut Budget,
        tally: &mut Tally,
        out: &mut ProviderResult,
    ) -> Vec<(ReadPlan, ChildLog<'a>)> {
        let mut logs: Vec<_> = readers
            .native
            .drain(..)
            .map(|child| self.request(ChildLog::Native(child)))
            .collect();
        let first = self.turn == 1;
        let count = readers.runs.len();
        let mut runs: Vec<_> = readers
            .runs
            .iter()
            .map(|run| {
                let bytes = if count > 1 || !logs.is_empty() {
                    self.backlog(&run.journal())
                } else {
                    0
                };
                (bytes, run)
            })
            .collect();
        if first {
            runs.sort_by_key(|(bytes, _)| *bytes);
        }
        let half = budget.remaining / 2;
        for (i, (bytes, run)) in runs.into_iter().enumerate() {
            // Reserve against the original batch. Repeatedly halving what
            // remains can leave even a small transcript without its last line.
            let reserve = if first {
                opening_reserve(&logs, half)
            } else {
                // A cached cursor can't predict how much has been appended.
                logs.len()
                    .saturating_mul(StreamKind::Transcript.limit())
                    .min(budget.remaining / 2)
            };
            let available = budget.remaining.saturating_sub(reserve);
            let equal = available / (count - i);
            // A partial journal verifies no one. Finish one that fits
            // without borrowing from the active transcripts.
            let given = if bytes <= available.min(StreamKind::Journal.limit()) as u64 {
                (bytes as usize).max(equal)
            } else {
                equal
            };
            let mut part = budget.part(given);
            let members = self.open_members(root, run, &mut part, tally, out);
            budget.settle(given, part);
            logs.extend(
                members
                    .into_iter()
                    .map(|member| self.request(ChildLog::Member(member))),
            );
        }
        logs
    }

    /// Check possibly live children first. Once we have observations, protect
    /// half the bytes for new metadata. Each group rotates between scans.
    fn children(
        &mut self,
        home: &Home,
        root: &Root,
        children: Children,
        budget: &mut Budget,
        out: &mut ProviderResult,
        candidates: &mut Vec<Candidate>,
    ) {
        let Children {
            mut live,
            mut unread,
            mut tally,
        } = children;
        for units in [&mut live, &mut unread] {
            if !units.is_empty() {
                let start = (self.turn % units.len() as u64) as usize;
                units.rotate_left(start);
            }
        }
        let first = self.turn == 1;
        if first {
            // Learn which files are competing before dividing opening
            // bytes. On later scans keep the two rotating groups separate.
            if unread.len() > budget.files_left {
                unread.sort_by_key(|unit| std::cmp::Reverse(unit.stamp().map(|(_, time)| time)));
            }
            live.append(&mut unread);
        }
        let live_bytes = (!unread.is_empty()).then_some(budget.remaining / 2);
        for (units, cap) in [(live, live_bytes), (unread, None)] {
            if units.is_empty() {
                continue;
            }
            let bytes = cap.unwrap_or(budget.remaining);
            let mut group = budget.part(bytes);
            let mut units = VecDeque::from(units);
            while !units.is_empty() {
                let mut readers = self.readers(root, &mut units, &mut group, &mut tally, out);
                let pending = units
                    .iter()
                    .filter(|unit| unit.needs_read())
                    .take(group.files_left)
                    .map(Unit::read_len)
                    .sum();
                let requests = self.transcripts(root, &mut readers, &mut group, &mut tally, out);
                share_logs(requests, first, &mut group, pending, |log, share| {
                    let child = match log {
                        ChildLog::Native(child) => self.native_child(home, root, child, share, out),
                        ChildLog::Member(member) => self
                            .member(home, root, member, share, out)
                            .filter(|c| !candidates.iter().any(|other| other.key == c.key)),
                    };
                    if let Some(child) = child {
                        candidates.push(child);
                    }
                });
            }
            budget.settle(bytes, group);
        }
        let mut native = |status, reason: String| {
            out.verdict(
                Verdict::new(Provider::Claude, "native children", status, reason)
                    .process(root.process.key)
                    .session(root.session.clone()),
            );
        };
        if tally.native_finished > 0 {
            native(
                VerdictStatus::Rejected,
                format!(
                    "{} finished native child runs are history, not live agents",
                    tally.native_finished
                ),
            );
        }
        for (reason, count) in tally.native_deferred {
            let noun = if count == 1 { "record" } else { "records" };
            native(
                VerdictStatus::Unknown,
                format!("{count} native child {noun} {reason}"),
            );
        }
        let mut aggregate = |count: usize, status: VerdictStatus, reason: String| {
            if count > 0 {
                out.verdict(runs_verdict(root, status, reason));
            }
        };
        aggregate(
            tally.finished,
            VerdictStatus::Rejected,
            format!(
                "{} terminal workflow runs are history, not live agents",
                tally.finished
            ),
        );
        aggregate(
            tally.earlier_summaries,
            VerdictStatus::Rejected,
            format!(
                "{} workflow summaries were last written before the live parent process started: history of an earlier process incarnation, not read",
                tally.earlier_summaries
            ),
        );
        aggregate(
            tally.deferred,
            VerdictStatus::Unknown,
            format!(
                "{} workflow summaries not read this cycle (read budget or metadata file limit); possibly live runs were evaluated first, and the live view reads and caches terminal history over later cycles",
                tally.deferred
            ),
        );
        aggregate(
            tally.earlier_unsummarized,
            VerdictStatus::Rejected,
            format!(
                "{} workflow runs without a summary were last written before the live parent process started: an earlier process incarnation ran them and has exited",
                tally.earlier_unsummarized
            ),
        );
        aggregate(
            tally.settled,
            VerdictStatus::Rejected,
            format!(
                "{} workflow runs without a summary have no started member without a result (between agents or ending); no live members",
                tally.settled
            ),
        );
    }

    fn run_metadata(
        &mut self,
        root: &Root,
        unit: RunUnit,
        budget: &mut Budget,
        tally: &mut Tally,
        out: &mut ProviderResult,
    ) -> Option<WorkflowRun> {
        let RunUnit {
            run,
            dir,
            summary: summary_path,
            stamp,
            parsed,
            tracked,
            has_summary,
        } = unit;
        let summary = if has_summary {
            let summary = match parsed {
                Some(summary) => summary,
                None => match read_metadata::<Workflow>(&summary_path, budget, out) {
                    Ok(summary) => summary,
                    Err(reason) => {
                        // A possibly live run stays possibly live.
                        if tracked {
                            self.track(dir, out);
                        }
                        if reason == NOT_READ_BUDGET || reason == NOT_READ_FILES {
                            tally.deferred += 1;
                        } else {
                            out.verdict(run_verdict(
                                root,
                                &run,
                                has_summary,
                                VerdictStatus::Unknown,
                                &format!("workflow summary not usable: {reason}"),
                            ));
                        }
                        return None;
                    }
                },
            };
            if terminal(&summary.status) {
                self.remember(summary_path, stamp, Parsed::Terminal);
                tally.finished += 1;
                return None;
            }
            self.remember(
                summary_path.clone(),
                stamp,
                Parsed::Summary(summary.clone()),
            );
            if !matches!(
                summary.status.as_str(),
                "running" | "active" | "started" | "in_progress"
            ) {
                warn(out, "unrecognized workflow status; members omitted");
                out.verdict(run_verdict(
                    root,
                    &run,
                    has_summary,
                    VerdictStatus::Unknown,
                    "unrecognized workflow status; members omitted",
                ));
                return None;
            }
            if summary
                .start_time
                .as_ref()
                .and_then(Scalar::timestamp)
                .is_none_or(|s| s < root.process.started_by_ms())
            {
                warn(
                    out,
                    "workflow run start is missing or predates current parent; member liveness is unknown",
                );
                out.verdict(run_verdict(root, &run, has_summary,
                    VerdictStatus::Unknown,
                    "workflow run start is missing, predates the live parent process or falls within the uncertainty of its start time",
                ));
                return None;
            }
            if !safe_id(&summary.run_id) || summary.run_id != run {
                warn(out, "workflow summary run identity mismatch");
                out.verdict(run_verdict(
                    root,
                    &run,
                    has_summary,
                    VerdictStatus::Rejected,
                    "workflow summary run ID does not match its file name",
                ));
                return None;
            }
            Some(summary)
        } else {
            None
        };
        Some(WorkflowRun {
            run,
            dir,
            summary_path,
            summary,
        })
    }

    /// A complete journal must still have a start without a matching result.
    fn open_members<'a>(
        &mut self,
        root: &Root,
        unit: &'a WorkflowRun,
        budget: &mut Budget,
        tally: &mut Tally,
        out: &mut ProviderResult,
    ) -> Vec<Member<'a>> {
        let WorkflowRun {
            run,
            dir,
            summary_path,
            summary,
        } = unit;
        // Possibly live: rechecked every cycle until it ends.
        self.track(dir.clone(), out);
        let journal = self.scan(
            &unit.journal(),
            StreamKind::Journal,
            self.generation,
            budget,
            out,
        );
        if !journal.complete || journal.invalid {
            warn(
                out,
                "workflow journal unreadable, truncated, invalid or not caught up; no live member claims",
            );
            out.verdict(run_verdict(
                root,
                run,
                summary.is_some(),
                VerdictStatus::Unknown,
                "workflow journal is missing, unreadable, truncated, invalid or not caught up",
            ));
            return Vec::new();
        }
        if journal.open.is_empty() {
            if summary.is_none() {
                tally.settled += 1;
            }
            return Vec::new();
        }
        // A run without a summary may have ended while its journal was read.
        if summary.is_none() && absent(summary_path) != Some(true) {
            return Vec::new();
        }
        let mut members: Vec<_> = journal
            .open
            .into_iter()
            .filter_map(|((_, id), event)| Member::open(unit, id, event))
            .collect();
        members.sort_by(|a, b| a.id.cmp(&b.id));
        members
    }

    /// One member verified by a complete journal and its original header.
    fn member(
        &mut self,
        home: &Home,
        root: &Root,
        member: Member<'_>,
        budget: &mut Budget,
        out: &mut ProviderResult,
    ) -> Option<Candidate> {
        let transcript = member.transcript();
        let Member {
            run,
            id,
            label,
            progress,
            reported_start,
        } = member;
        let (run, summary) = (run.run.as_str(), run.summary.as_ref());
        let verdict = |status: VerdictStatus, reason: &str| {
            Verdict::new(Provider::Claude, "workflow member", status, reason)
                .process(root.process.key)
                .session(root.session.clone())
                .detail(if summary.is_some() {
                    format!("member {run}/{id}")
                } else {
                    format!("member {run}/{id} (run has no summary)")
                })
        };
        let data = self.scan(
            &transcript,
            StreamKind::Transcript,
            self.generation,
            budget,
            out,
        );
        let header = data.first_at.filter(|_| {
            data.session.as_deref() == Some(&root.session) && data.agent_id.as_deref() == Some(&id)
        });
        let Some(header_start) = header else {
            if data.interrupted {
                out.unread_rows
                    .insert(root.child_id(home, &format!("{run}/{id}")));
            }
            warn(
                out,
                "workflow member transcript identity is unverified; member omitted",
            );
            out.verdict(verdict(
                VerdictStatus::Unknown,
                "member transcript identity is unverified (header missing, mismatched or deferred)",
            ));
            return None;
        };
        let started = match reported_start {
            Some(start) => start,
            None => {
                if header_start < root.process.started_at_ms {
                    // The workflow engine runs inside the Claude process:
                    // the incarnation that started this member has exited.
                    out.verdict(verdict(
                        VerdictStatus::Rejected,
                        "run has no summary and this member started before the live parent process: an earlier process incarnation ran it and has exited",
                    ));
                    return None;
                }
                if header_start < root.process.started_by_ms() {
                    out.verdict(verdict(VerdictStatus::Unknown, START_UNCERTAIN));
                    return None;
                }
                header_start
            }
        };
        // Member IDs are unique within a run; the run keeps rows of two
        // concurrent runs apart.
        let mut agent = child_agent(
            home,
            root,
            RowKind::WorkflowAgent,
            &id,
            &format!("{run}/{id}"),
            started,
            if summary.is_some() {
                "current workflow summary and unmatched journal (key, agentId) started event"
            } else {
                UNSUMMARIZED_EVIDENCE
            },
        );
        self.bind_child_output(&transcript, &agent);
        agent.name = label.unwrap_or_else(|| format!("Workflow agent {id}"));
        if let Some(summary) = summary {
            agent.model = progress
                .and_then(|p| p.model.clone())
                .or_else(|| summary.default_model.clone());
        }
        apply_transcript(&mut agent, &data, out);
        apply_capacity(&mut agent, None);
        (agent.activity, agent.activity_source) = if root.process.suspended {
            (
                Activity::Suspended,
                "persisted unmatched workflow journal start; parent process suspended".into(),
            )
        } else if summary.is_some() {
            (
                Activity::Working,
                "persisted unmatched workflow journal start".into(),
            )
        } else {
            transcript_activity(&mut agent, data.last_at, self.now)
        };
        if summary.is_none() {
            agent.notes.push(
                "Workflow run has no summary yet; Claude Code writes it when the run ends.".into(),
            );
        }
        Some(Candidate {
            subject: "workflow member",
            key: (Some(run.to_owned()), id),
            parent: data.parent_agent_id,
            started,
            agent: Some(agent),
        })
    }
}

/// Follow only links admitted before the read gap. A child must still
/// have an open lifecycle this pass. Its own read or a parent's read
/// must be pending, with a chain leading back to the same live writer.
fn hold_interrupted_children(
    previous: &HashMap<String, Observation>,
    unresolved: Vec<String>,
    out: &mut ProviderResult,
) {
    if out.unread_rows.is_empty() {
        return;
    }
    let live: HashSet<_> = out
        .agents
        .iter()
        .filter(|a| a.shared_with.is_none())
        .map(|a| a.id.as_str())
        .collect();
    let mut pending = Vec::new();
    let mut children: HashMap<&str, Vec<String>> = HashMap::new();
    let interrupted = std::mem::take(&mut out.unread_rows);
    for id in interrupted.iter().chain(&unresolved) {
        let Some(parent) = previous.get(id).and_then(|row| row.parent.as_deref()) else {
            continue;
        };
        if live.contains(parent) {
            if interrupted.contains(id) {
                pending.push(id.clone());
            }
        } else {
            children.entry(parent).or_default().push(id.clone());
        }
    }
    while let Some(id) = pending.pop() {
        if let Some(descendants) = children.remove(id.as_str()) {
            pending.extend(descendants);
        }
        out.unread_rows.insert(id);
    }
}

/// The metadata has ruled out history. A transcript or journal must still
/// verify each candidate before a row can be shown.
#[derive(Default)]
struct Readers {
    native: Vec<NativeChild>,
    runs: Vec<WorkflowRun>,
}

impl Readers {
    fn is_empty(&self) -> bool {
        self.native.is_empty() && self.runs.is_empty()
    }
}

enum ChildLog<'a> {
    Native(NativeChild),
    Member(Member<'a>),
}

struct Member<'a> {
    run: &'a WorkflowRun,
    id: String,
    label: Option<String>,
    progress: Option<&'a Progress>,
    reported_start: Option<u64>,
}

impl<'a> Member<'a> {
    /// A summary can close a member before its journal has a result.
    /// Drop it before looking up or reserving bytes for its transcript.
    fn open(run: &'a WorkflowRun, id: String, event: StartEvent) -> Option<Self> {
        if !safe_id(&id) {
            return None;
        }
        let summary = run.summary.as_ref();
        // With a summary, the member's start comes from its progress item.
        let progress = summary.and_then(|s| {
            s.progress
                .iter()
                .find(|p| p.agent_id.as_deref() == Some(id.as_str()))
        });
        if progress.is_some_and(|p| terminal(&p.state)) {
            return None;
        }
        let summary_start = summary.and_then(|s| s.start_time.as_ref().and_then(Scalar::timestamp));
        let reported_start = summary_start.map(|start| {
            progress
                .and_then(|p| p.started_at.as_ref())
                .and_then(Scalar::timestamp)
                .or(event.at)
                .unwrap_or(start)
        });
        if let (Some(start), Some(member_start)) = (summary_start, reported_start)
            && member_start < start
        {
            return None;
        }
        Some(Self {
            run,
            id,
            label: event.label,
            progress,
            reported_start,
        })
    }

    fn transcript(&self) -> PathBuf {
        self.run.dir.join(format!("agent-{}.jsonl", self.id))
    }
}

impl ChildLog<'_> {
    fn path(&self) -> PathBuf {
        match self {
            Self::Native(child) => child.transcript(),
            Self::Member(member) => member.transcript(),
        }
    }
}

/// Hold each short file's requested bytes up to its share of the
/// batch. Longer logs accept a shorter sample, so hold back just
/// enough to verify a cursor when there is room.
fn opening_reserve(logs: &[(ReadPlan, ChildLog<'_>)], half: usize) -> usize {
    let share = half.checked_div(logs.len()).unwrap_or_default();
    logs.iter()
        .map(|(plan, _)| match *plan {
            ReadPlan::Forward(bytes) => bytes.min(share),
            ReadPlan::Recent(_) => share.min(ConsumedTail::KEEP),
        })
        .sum()
}

/// The first scan can finish short files before sampling the tails.
/// Later scans have cursors and keep the rotating order.
fn share_logs<'a>(
    mut logs: Vec<(ReadPlan, ChildLog<'a>)>,
    first: bool,
    budget: &mut Budget,
    pending_metadata: usize,
    mut read: impl FnMut(ChildLog<'a>, &mut Budget),
) {
    if logs.is_empty() {
        return;
    }
    let count = logs.len();
    if first {
        logs.sort_by_key(|(plan, _)| *plan);
    }
    let fits = || {
        logs.iter().fold(pending_metadata, |total, (plan, _)| {
            total.saturating_add(plan.bytes())
        }) <= budget.remaining
    };
    let half = budget.remaining / 2;
    // Keep room for later candidates, without reserving more than the
    // pending metadata actually needs when all known reads fit.
    let reserve = if pending_metadata == 0 {
        0
    } else if first && fits() {
        pending_metadata.min(half)
    } else {
        half
    };
    // Before giving a file more than an equal share, leave enough to
    // recheck the last bytes of each remaining file, if they fit.
    let floor = ((budget.remaining - reserve) / count).min(ConsumedTail::KEEP);
    for (i, (plan, log)) in logs.into_iter().enumerate() {
        let available = budget.remaining - reserve;
        let equal = available / (count - i);
        let given = match plan {
            ReadPlan::Forward(bytes) if bytes <= available - floor * (count - i - 1) => {
                bytes.max(equal)
            }
            _ => equal,
        };
        let mut share = budget.part(given);
        read(log, &mut share);
        budget.settle(given, share);
    }
}

struct NativeChild {
    path: PathBuf,
    id: String,
    meta: NativeMeta,
}

impl NativeChild {
    fn transcript(&self) -> PathBuf {
        self.path.with_file_name(format!("agent-{}.jsonl", self.id))
    }
}

struct WorkflowRun {
    run: String,
    dir: PathBuf,
    summary_path: PathBuf,
    summary: Option<Workflow>,
}

impl WorkflowRun {
    fn journal(&self) -> PathBuf {
        self.dir.join("journal.jsonl")
    }
}

fn native_verdict(root: &Root, id: &str, status: VerdictStatus, reason: &str) -> Verdict {
    Verdict::new(Provider::Claude, "native child", status, reason)
        .process(root.process.key)
        .session(root.session.clone())
        .detail(format!("child {id}"))
}

fn run_verdict(
    root: &Root,
    run: &str,
    has_summary: bool,
    status: VerdictStatus,
    reason: &str,
) -> Verdict {
    Verdict::new(Provider::Claude, "workflow run", status, reason)
        .process(root.process.key)
        .session(root.session.clone())
        .detail(if has_summary {
            format!("summary {run}.json")
        } else {
            format!("run {run} (no summary)")
        })
}

struct WriterPlan {
    transcript: Option<PathBuf>,
    children: Children,
    reads: usize,
}

impl WriterPlan {
    /// Reserve each writer's share in order of increasing demand. A small
    /// request leaves all its unused slots for the larger ones, even if it
    /// comes last in the scan. Reads refused before opening also carry over.
    fn share_reads<'a>(plans: impl Iterator<Item = &'a mut Self>, budget: &mut Budget) {
        let mut plans: Vec<_> = plans.collect();
        plans.sort_by_key(|plan| plan.reads);
        let count = plans.len();
        for (i, plan) in plans.into_iter().enumerate() {
            plan.reads = plan.reads.min(budget.files_left / (count - i));
            budget.files_left -= plan.reads;
        }
    }
}

#[derive(Default)]
struct Children {
    live: Vec<Unit>,
    unread: Vec<Unit>,
    tally: Tally,
}

/// A child directory entry's unit of work for this cycle.
enum Unit {
    Native(NativeUnit),
    Run(RunUnit),
}

impl Unit {
    fn stamp(&self) -> Option<Stamp> {
        match self {
            Self::Native(n) => n.stamp,
            Self::Run(r) => r.stamp,
        }
    }

    fn needs_read(&self) -> bool {
        match self {
            Self::Native(n) => n.meta.is_none(),
            Self::Run(r) => r.has_summary && r.parsed.is_none(),
        }
    }

    /// Only for scheduling. The read checks the actual length again.
    fn read_len(&self) -> usize {
        if self.needs_read() {
            self.stamp()
                .map_or(MAX_RECORD, |(len, _)| len.min(MAX_RECORD as u64) as usize)
        } else {
            0
        }
    }
}

/// One native child as classified for this cycle.
struct NativeUnit {
    /// `agent-<id>.meta.json`.
    path: PathBuf,
    id: String,
    stamp: Option<Stamp>,
    /// The cached parse of unfinished metadata.
    meta: Option<NativeMeta>,
    /// The child was possibly live last cycle.
    tracked: bool,
}

/// One workflow run as classified for this cycle.
struct RunUnit {
    run: String,
    dir: PathBuf,
    /// `workflows/<run>.json`, present or not.
    summary: PathBuf,
    stamp: Option<Stamp>,
    /// The cached parse of a nonterminal summary.
    parsed: Option<Workflow>,
    /// The run was possibly live last cycle.
    tracked: bool,
    has_summary: bool,
}

/// Aggregate child decisions for `explain`.
#[derive(Default)]
struct Tally {
    native_finished: usize,
    native_deferred: BTreeMap<&'static str, usize>,
    finished: usize,
    earlier_summaries: usize,
    deferred: usize,
    earlier_unsummarized: usize,
    settled: usize,
}

/// An aggregate decision about a root's workflow runs.
fn runs_verdict(root: &Root, status: VerdictStatus, reason: String) -> Verdict {
    Verdict::new(Provider::Claude, "workflow runs", status, reason)
        .process(root.process.key)
        .session(root.session.clone())
}

/// Why a registration was not accepted as a root's identity.
enum Mismatch {
    NoProcess,
    NotClaude,
    NoCreationIdentity,
    InvalidSession,
    NoProcStart,
    ProcStart { registered: u64, actual: u64 },
    Domain(&'static str),
}

impl Mismatch {
    fn status(&self) -> VerdictStatus {
        match self {
            Self::NoCreationIdentity => VerdictStatus::Unknown,
            _ => VerdictStatus::Rejected,
        }
    }
    fn reason(&self) -> String {
        match self {
            Self::NoProcess => "no live Claude Code session candidate has this PID (stale registration, PID reused by an unrelated process, or a usage query of TTAM's)".into(),
            Self::NotClaude => "the PID belongs to a process that is not a Claude Code CLI (PID reuse or desktop helper)".into(),
            Self::NoCreationIdentity => "process creation identity is unavailable".into(),
            Self::InvalidSession => "registration has an invalid session UUID".into(),
            Self::NoProcStart => "registration has no procStart in its platform's form, so its process identity cannot be verified".into(),
            Self::ProcStart { registered, actual } => format!(
                "registration procStart {registered} differs from the process creation identity {actual} (PID reused or stale registration)"
            ),
            Self::Domain(component) => format!("registration pidDomain is from {component}"),
        }
    }
    fn diagnostic(&self) -> Option<&'static str> {
        match self {
            Self::NoProcess | Self::NotClaude => None,
            Self::NoCreationIdentity => {
                Some("process creation identity is unavailable; owner omitted")
            }
            Self::InvalidSession => Some("registration has an invalid session UUID"),
            Self::NoProcStart | Self::ProcStart { .. } => {
                Some("registration process creation identity does not match")
            }
            Self::Domain(_) => {
                Some("registration pidDomain is from another machine, host or PID namespace")
            }
        }
    }
}

/// Exact identity only: live Claude CLI PID, the same decimal native creation
/// token, and a matching (or absent) process domain.
fn match_registration<'a>(
    reg: &Registration,
    process: Option<&'a ProcessInfo>,
    domain: &PidDomain,
) -> Result<&'a ProcessInfo, Mismatch> {
    let p = process.ok_or(Mismatch::NoProcess)?;
    if !coding_cli(p) {
        return Err(Mismatch::NotClaude);
    }
    if p.key.started == 0 {
        return Err(Mismatch::NoCreationIdentity);
    }
    if !uuid(&reg.session_id) {
        return Err(Mismatch::InvalidSession);
    }
    let pid_domain = match &reg.pid_domain {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err(Mismatch::Domain("an unrecognized pidDomain format")),
    };
    domain.check(pid_domain).map_err(Mismatch::Domain)?;
    let platform = pid_domain.map(|domain| domain.split(':').next().unwrap_or(domain));
    let (registered, actual) = reg
        .proc_start
        .as_ref()
        .and_then(|start| registered_start(start, platform, p.key.started))
        .ok_or(Mismatch::NoProcStart)?;
    if registered != actual {
        return Err(Mismatch::ProcStart { registered, actual });
    }
    Ok(p)
}

/// Capacity from the session's statusline measurement, else the documented
/// model table. Never above the observed context; source is always recorded.
fn apply_capacity(agent: &mut Agent, measured: Option<u64>) {
    let candidate = measured
        .filter(|c| *c > 0)
        .map(|c| {
            (
                c,
                "statusline cache context_window_size for this session".to_owned(),
            )
        })
        .or_else(|| {
            agent
                .model
                .as_deref()
                .and_then(crate::claude_models::documented_window)
        });
    agent.usage.context_capacity = None;
    agent.usage.context_capacity_source = None;
    let Some((capacity, source)) = candidate else {
        return;
    };
    if agent.usage.context_tokens.is_some_and(|t| t > capacity) {
        agent.notes.push(format!(
            "observed context exceeds the window from {source}; capacity unknown"
        ));
        return;
    }
    agent.usage.context_capacity = Some(capacity);
    agent.usage.context_capacity_source = Some(source);
}

struct Root {
    registration: Option<Registration>,
    process: ProcessInfo,
    resumed: bool,
    session: String,
    evidence: String,
}

impl Root {
    fn conversation(&self, home: &Home) -> Conversation {
        Conversation::new(
            Provider::Claude,
            home.id(Provider::Claude),
            self.session.clone(),
        )
    }

    fn child_id(&self, home: &Home, segment: &str) -> String {
        crate::wire::row_id(&self.conversation(home), self.process.key, Some(segment))
    }
}

/// A child's identity among one root's children: its workflow run (`None`
/// for a native subagent) and its agent ID. Agent IDs can repeat across
/// workflow runs.
type ChildKey = (Option<String>, String);

struct Candidate {
    subject: &'static str,
    key: ChildKey,
    /// The provider's parent agent ID, if any.
    parent: Option<String>,
    started: u64,
    agent: Option<Agent>,
}

impl Candidate {
    fn label(&self) -> String {
        match &self.key {
            (Some(run), id) => format!("{run}/{id}"),
            (None, id) => id.clone(),
        }
    }
}

/// Which candidate a child's parent agent ID names: a member of the child's
/// own workflow run first, then a native subagent. A native subagent may name
/// a workflow member only when exactly one run has that agent ID. `None`
/// when no candidate matches or the match would be a guess between runs.
fn parent_key(candidates: &[Candidate], run: &Option<String>, parent: &str) -> Option<ChildKey> {
    let exists = |key: &ChildKey| candidates.iter().any(|c| &c.key == key);
    let own = (run.clone(), parent.to_owned());
    if exists(&own) {
        return Some(own);
    }
    let native = (None, parent.to_owned());
    if exists(&native) {
        return Some(native);
    }
    if run.is_some() {
        return None;
    }
    let mut members = candidates
        .iter()
        .filter(|c| c.key.0.is_some() && c.key.1 == parent);
    match (members.next(), members.next()) {
        (Some(only), None) => Some(only.key.clone()),
        _ => None,
    }
}

fn writer_rank(root: &Root) -> WriterRank {
    let registration = root.registration.as_ref();
    (
        !root.process.suspended,
        matches!(
            registration.and_then(|r| r.status.as_deref()),
            Some("busy" | "working" | "running")
        ),
        registration
            .and_then(|r| r.started_at.as_ref())
            .and_then(Scalar::timestamp)
            .unwrap_or(root.process.started_at_ms)
            .max(root.process.started_at_ms),
        root.process.key.started,
        root.process.key.pid,
    )
}

/// What a waiting session's registration says it is blocked on.
fn asked(waiting_for: &serde_json::Value) -> Option<WaitingFor> {
    Some(match waiting_for.as_str()? {
        "permission prompt" | "sandbox request" => WaitingFor::Approval,
        "input needed" => WaitingFor::Question,
        "dialog open" => WaitingFor::Dialog,
        _ => return None,
    })
}

fn root_agent(home: &Home, root: &Root, now: u64) -> Agent {
    let mut agent = session_agent(home, root, root.process.started_at_ms, &root.evidence);
    if let Some(reg) = &root.registration {
        agent.name = reg
            .name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| project_name(agent.project.as_deref()));
        agent.version = reg.version.clone();
        agent.activity = match reg.status.as_deref() {
            Some("busy" | "working" | "running") => Activity::Working,
            Some("idle" | "ready") => Activity::Idle,
            Some("waiting" | "waiting_for_input" | "needs_input") => Activity::Waiting,
            Some("shell") => Activity::Shell,
            _ => Activity::Unknown,
        };
        if agent.activity == Activity::Waiting {
            agent.waiting_for = reg.waiting_for.as_ref().and_then(asked);
        }
        agent.activity_source = "persisted session registration status".into();
        (agent.surface, agent.surface_source) = claude_surface(reg).unzip();
        agent.last_activity_ms = reg.status_updated_at.as_ref().and_then(Scalar::timestamp);
        agent.activity_since_ms = agent
            .last_activity_ms
            .filter(|_| agent.activity != Activity::Unknown);
        if let Some(started) = reg.started_at.as_ref().and_then(Scalar::timestamp) {
            agent.started_at_ms = Some(started.max(root.process.started_at_ms));
        }
        if agent
            .last_activity_ms
            .is_none_or(|t| now.saturating_sub(t) > 300_000)
        {
            agent.notes.push("registration status is stale or has no understood timestamp; it is not generation telemetry".into());
        }
    }
    if root.registration.is_none() {
        agent.name = project_name(agent.project.as_deref());
    }
    if root.process.suspended {
        agent.activity = Activity::Suspended;
        agent.waiting_for = None;
        agent.activity_since_ms = None;
    }
    if root.resumed {
        agent.notes.push(
            "--resume links a shared conversation; concurrent owners may be ambiguous".into(),
        );
    }
    agent
}

/// A Claude session's surface and the evidence that named it: the
/// registration's `entrypoint`, which Claude Code takes from the program
/// that started it (T3 Code writes `t3-code`), else its `kind`.
fn claude_surface(reg: &Registration) -> Option<(String, String)> {
    [("entrypoint", &reg.entrypoint), ("kind", &reg.kind)]
        .into_iter()
        .find_map(|(field, value)| {
            let value: String = crate::model::clean_text(value.as_deref()?.trim())
                .chars()
                .take(64)
                .collect();
            let source = format!("Claude session registration {field} {value:?}");
            (!value.is_empty()).then_some((value, source))
        })
}

fn project_name(project: Option<&str>) -> String {
    project
        .and_then(|s| s.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next())
        .filter(|s| !s.is_empty())
        .unwrap_or("Claude Code")
        .to_owned()
}

/// The root's own row: its conversation hosted by its verified process.
fn session_agent(home: &Home, root: &Root, started: u64, evidence: &str) -> Agent {
    let conversation = root.conversation(home);
    Agent {
        liveness: crate::model::Liveness::Confirmed,
        actions: &[],
        id: crate::wire::row_id(&conversation, root.process.key, None),
        parent_id: None,
        kind: RowKind::Session,
        provider: Provider::Claude,
        home_id: conversation.home_id.clone(),
        profile: home.label.clone(),
        conversation,
        child_id: None,
        name: "Claude Code".into(),
        owner: root.process.key,
        activity: if root.process.suspended {
            Activity::Suspended
        } else {
            Activity::Unknown
        },
        activity_source: "unknown".into(),
        failure: None,
        error_id: None,
        waiting_for: None,
        activity_since_ms: None,
        timeline: Vec::new(),
        evidence: evidence.into(),
        project: root
            .registration
            .as_ref()
            .and_then(|r| r.cwd.as_deref())
            .map(crate::wire::strip_verbatim)
            .or_else(|| root.process.cwd.as_deref().map(crate::wire::display_path)),
        branch: None,
        worktree_of: None,
        surface: None,
        surface_source: None,
        model: None,
        effort: None,
        version: None,
        agent_type: None,
        shared_with: None,
        last_activity_ms: None,
        last_tool: None,
        started_at_ms: Some(started),
        usage: Usage::default(),
        notes: vec![],
        prompt: Prompt::Seen,
    }
}

/// A child agent inside the root's conversation, hosted by the root process.
/// `segment` keeps its row ID unique among the root's children: the agent ID,
/// or `run/agent` for a workflow member.
fn child_agent(
    home: &Home,
    root: &Root,
    kind: RowKind,
    child_id: &str,
    segment: &str,
    started: u64,
    evidence: &str,
) -> Agent {
    let mut agent = session_agent(home, root, started, evidence);
    agent.id = crate::wire::row_id(&agent.conversation, root.process.key, Some(segment));
    agent.kind = kind;
    agent.child_id = Some(child_id.into());
    agent.liveness = crate::model::Liveness::Reported;
    agent.name = format!("Agent {child_id}");
    agent.notes.push("The parent process is verified alive. This child's lifecycle is provider-reported; individual liveness is not independently verified.".into());
    agent
}

/// The activity of a reported child that has not ended: working while its
/// transcript keeps getting records. A child has no idle state; it runs until
/// it ends.
fn transcript_activity(agent: &mut Agent, last_at: Option<u64>, now: u64) -> (Activity, String) {
    match last_at {
        // No transcript record observed: missing data is not activity.
        None => (
            Activity::Unknown,
            "no child transcript record observed yet".into(),
        ),
        Some(t) if now.saturating_sub(t) > CHILD_QUIET_MS => {
            agent.notes.push("No transcript record for over 15 minutes: the child may be paused or blocked on a long tool call.".into());
            (
                Activity::Unknown,
                "child transcript has no record for over 15 minutes".into(),
            )
        }
        Some(_) => (
            Activity::Working,
            "unfinished child with a recent transcript record".into(),
        ),
    }
}

fn apply_transcript(agent: &mut Agent, data: &StreamData, out: &mut ProviderResult) {
    agent.usage = data.usage.clone();
    let written = data.output_written.clone();
    out.output_written
        .extend(written.map(|written| (agent.id.clone(), written)));
    if data.model.is_some() {
        agent.model = data.model.clone();
    }
    if data.effort.is_some() {
        agent.effort = data.effort.clone();
    }
    agent.last_tool = data.last_tool.clone();
    if let Some(t) = data.last_at {
        agent.last_activity_ms = Some(agent.last_activity_ms.unwrap_or(0).max(t));
    }
    if data.history_omitted {
        agent.notes.push("recent transcript sample; older request usage was not replayed and totals cover observed messages only".into());
    }
    if !data.complete || data.invalid {
        agent.notes.push("transcript usage coverage is partial (bounded, oversized, incomplete or invalid records)".into());
    }
}

impl crate::providers::Sessions for ClaudeCollector {
    fn collect(
        &mut self,
        homes: &crate::homes::PassHomes,
        processes: &mut [ProcessInfo],
        _: &crate::model::Missed,
        _: &std::sync::atomic::AtomicBool,
    ) -> Vec<(String, ProviderResult)> {
        // Every home's registrations first, then one home per process, then
        // each home's rows.
        fn subject(home: &Home) -> crate::watch::Subject<'_> {
            crate::watch::Subject::Home(Provider::Claude, &home.label)
        }
        for home in &homes.read {
            crate::watch::reading(subject(home), || self.read_registrations(home, processes));
        }
        self.place(homes, processes);
        homes
            .read
            .iter()
            .map(|home| {
                let rows = crate::watch::reading(subject(home), || self.collect(home, processes));
                (home.id(Provider::Claude), rows)
            })
            .collect()
    }

    fn unowned(
        &self,
        process: &ProcessInfo,
        listed: &[Home],
        present: &[Home],
        looks: &mut crate::homes::Looks,
    ) -> Option<Verdict> {
        self.unowned_decision(process, listed, present, looks)
    }

    fn withheld(&self) -> Vec<ProcessKey> {
        self.unplaced
            .iter()
            .filter_map(|(key, why)| match why {
                Unplaced::HomeNotLookedAt | Unplaced::Incomplete => Some(*key),
                Unplaced::Several(_) => None,
            })
            .collect()
    }

    // What is kept per file, such as parses, stream progress and prompt
    // scans, is not keyed by home: it ages out in the collections of the
    // homes that stay.
    fn forget(&mut self, home: &Path) {
        self.passes.remove(home);
        self.registration_cache.remove(home);
        self.rows.remove(home);
    }
}

fn coding_cli(p: &ProcessInfo) -> bool {
    crate::platform::provider_for_process(p) == Some(Provider::Claude)
}

/// Whether a process uses `home`. Both are resolved paths once they exist
/// (see [`crate::homes::settle`]); a process whose home is unknown, and that
/// [`ClaudeCollector::place`] could not place, uses none.
fn uses_home(p: &ProcessInfo, home: &Home) -> bool {
    p.home()
        .is_some_and(|path| crate::wire::home_key(path) == crate::wire::home_key(&home.path))
}

fn argument_session(args: &[String]) -> Option<(String, bool)> {
    let mut found: Option<(String, bool)> = None;
    for (i, arg) in args.iter().enumerate() {
        for (flag, resumed) in [("--session-id", false), ("--resume", true)] {
            let value = if arg == flag {
                args.get(i + 1).map(String::as_str)
            } else {
                arg.strip_prefix(&format!("{flag}="))
            };
            if let Some(value) = value.filter(|s| uuid(s)) {
                match &mut found {
                    Some((old, was_resumed)) if old == value => *was_resumed |= resumed,
                    Some(_) => return None,
                    None => found = Some((value.into(), resumed)),
                }
            }
        }
    }
    found
}

fn safe_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
fn terminal(s: &str) -> bool {
    matches!(
        s,
        "completed"
            | "killed"
            | "failed"
            | "cancelled"
            | "canceled"
            | "finished"
            | "done"
            | "error"
    )
}

/// Whether a registration shows a turn of the session it names now, else
/// what it shows. Claude Code 2.1.330 writes `idle` as the process starts,
/// with `statusUpdatedAt` a few ms before `startedAt`, `busy` when a prompt
/// arrives and `idle` with a later update at the end of a turn. It keeps the
/// status when `/clear` gives the process another session, and writes it
/// again with a fresh time when a dialog opens or closes, so a later `idle`
/// shows a turn only for a process that keeps no transcript
/// (docs/design.md).
fn turn_shown(reg: &Registration, keeps_transcript: bool) -> Result<(), &'static str> {
    let at = |value: &Option<Scalar>| value.as_ref().and_then(Scalar::timestamp);
    let later = matches!(
        (at(&reg.started_at), at(&reg.status_updated_at)),
        (Some(started), Some(updated)) if updated > started
    );
    match reg.status.as_deref() {
        Some("busy") => Ok(()),
        Some("idle") if later && !keeps_transcript => Ok(()),
        Some("idle") if later => {
            Err("registration: shows no turn (a later idle shows one only without a transcript)")
        }
        _ => Err("registration: shows no turn"),
    }
}

/// The most of a transcript read for a first prompt per cycle.
const PROMPT_READ_BYTES: usize = STREAM_READ_BYTES;
/// The longest record kept while it is read across cycles, which bounds the
/// memory a scan holds. A longer one is passed over unread.
const MAX_PROMPT_RECORD: usize = 1024 * 1024;

/// How far a transcript was read for a record that only a turn writes.
struct PromptScan {
    identity: FileIdentity,
    /// The bytes before it were read.
    offset: u64,
    /// The start of a record that the bytes read do not end.
    partial: Vec<u8>,
    /// The rest of a record too long to keep is passed over.
    skipping: bool,
    found: bool,
    /// The last cycle the transcript was looked at.
    seen: u64,
}

impl PromptScan {
    fn new(identity: FileIdentity) -> Self {
        Self {
            identity,
            offset: 0,
            partial: Vec::new(),
            skipping: false,
            found: false,
            seen: 0,
        }
    }

    /// Take in the bytes that follow `offset`.
    fn advance(&mut self, bytes: &[u8]) {
        #[derive(Deserialize)]
        struct Kind {
            #[serde(rename = "type")]
            kind: String,
            message: Option<Message>,
            #[serde(rename = "isApiErrorMessage")]
            api_error: Option<bool>,
            #[serde(rename = "isSidechain")]
            sidechain: Option<bool>,
        }
        #[derive(Deserialize)]
        struct Message {
            model: Option<String>,
        }
        // Claude Code 2.1.330 writes a `user` record also for meta lines,
        // local commands, tool results and compaction summaries, so only a
        // request to the model, its reply or the error that came instead of
        // one shows a turn. An `api-request` is written as a main or
        // subagent request starts, where recording is on; another reply
        // whose model is a placeholder such as `<synthetic>` came from no
        // request.
        let turn = |record: Kind| match record.kind.as_str() {
            "api-request" => true,
            "assistant" if record.api_error == Some(true) => record.sidechain != Some(true),
            "assistant" => record
                .message
                .and_then(|m| m.model)
                .is_some_and(|model| !model.starts_with('<')),
            _ => false,
        };
        self.offset += bytes.len() as u64;
        let mut rest = bytes;
        while let Some(end) = rest.iter().position(|&b| b == b'\n') {
            let line = &rest[..end];
            rest = &rest[end + 1..];
            if std::mem::take(&mut self.skipping)
                || self.partial.len() + line.len() > MAX_PROMPT_RECORD
            {
                self.partial = Vec::new();
                continue;
            }
            self.partial.extend_from_slice(line);
            let record = std::mem::take(&mut self.partial);
            if serde_json::from_slice::<Kind>(&record).is_ok_and(turn) {
                self.found = true;
                return;
            }
        }
        if self.skipping {
            return;
        }
        if self.partial.len() + rest.len() > MAX_PROMPT_RECORD {
            self.partial = Vec::new();
            self.skipping = true;
        } else {
            self.partial.extend_from_slice(rest);
        }
    }
}

impl ClaudeCollector {
    /// Whether a transcript of `session` shows a turn (docs/design.md):
    /// `transcript`, the one the row reads, first, then any other in the
    /// home's project folders. Otherwise a line per transcript on what it
    /// showed or why it was not read.
    fn transcript_prompt(
        &mut self,
        home: &Path,
        session: &str,
        transcript: Option<&Path>,
        projects: &mut Option<Projects>,
        budget: &mut Budget,
        out: &mut ProviderResult,
    ) -> Result<(), Vec<String>> {
        let mut why = Vec::new();
        if let Some(path) = transcript {
            match self.prompt_in(path, budget) {
                Ok(()) => return Ok(()),
                Err(e) => why.push(format!("transcript: {e}")),
            }
        }
        let file = format!("{session}.jsonl");
        let (folders, complete) =
            projects.get_or_insert_with(|| listing(&home.join("projects"), budget, out));
        let complete = *complete;
        let others: Vec<PathBuf> = folders
            .iter()
            .map(|folder| folder.join(&file))
            .filter(|path| Some(path.as_path()) != transcript && path.is_file())
            .collect();
        for path in others {
            match self.prompt_in(&path, budget) {
                Ok(()) => return Ok(()),
                Err(e) => why.push(format!("another transcript: {e}")),
            }
        }
        if !complete {
            let which = if why.is_empty() {
                "transcript"
            } else {
                "another transcript"
            };
            why.push(format!(
                "{which}: not read (the home's project folders could not all be listed)"
            ));
        } else if why.is_empty() {
            why.push("transcript: none found".into());
        }
        Err(why)
    }

    /// Whether the transcript at `path` shows a turn. Each cycle
    /// reads on from where the last one stopped, so an unchanged transcript
    /// costs no read, and none once one was found. Claude Code appends to a
    /// transcript, so one that shrank or was replaced is read from its start.
    fn prompt_in(&mut self, path: &Path, budget: &mut Budget) -> Result<(), &'static str> {
        const UNREADABLE: &str = "not read (it could not be opened or read)";
        let mut file = open_regular(path).map_err(|_| UNREADABLE)?;
        let meta = file.metadata().map_err(|_| UNREADABLE)?;
        let (identity, len) = (file_identity(&meta), meta.len());
        let scan = self
            .prompt_scans
            .entry(path.to_owned())
            .or_insert_with(|| PromptScan::new(identity));
        if scan.identity != identity || len < scan.offset {
            *scan = PromptScan::new(identity);
        }
        scan.seen = self.generation;
        let want = len
            .saturating_sub(scan.offset)
            .min(PROMPT_READ_BYTES.min(budget.remaining) as u64);
        if !scan.found && want > 0 {
            let mut bytes = Vec::new();
            file.seek(SeekFrom::Start(scan.offset))
                .and_then(|_| (&mut file).take(want).read_to_end(&mut bytes))
                .map_err(|_| UNREADABLE)?;
            budget.remaining -= bytes.len();
            scan.advance(&bytes);
        }
        if scan.found {
            Ok(())
        } else if scan.offset < len {
            Err("not read to its end yet (the rest is left for a later pass)")
        } else {
            Err("shows no request to the model or reply from it")
        }
    }
}

/// A root's transcript: in the project folder its working directory names,
/// else in the one of the home's project folders that holds it, which are
/// listed once per cycle into `projects`.
fn locate_transcript(
    home: &Path,
    session: &str,
    cwd: Option<&Path>,
    projects: &mut Option<Projects>,
    budget: &mut Budget,
    out: &mut ProviderResult,
) -> Option<PathBuf> {
    if let Some(cwd) = cwd {
        let encoded: String = cwd
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let preferred = home
            .join("projects")
            .join(encoded)
            .join(format!("{session}.jsonl"));
        if preferred.is_file() {
            return Some(preferred);
        }
    }
    let mut found = None;
    let (folders, _) = projects.get_or_insert_with(|| listing(&home.join("projects"), budget, out));
    for path in folders.iter() {
        let candidate = path.join(format!("{session}.jsonl"));
        if candidate.is_file() {
            if found.is_some() {
                warn(
                    out,
                    "session transcript occurs in multiple projects; ambiguous fallback omitted",
                );
                return None;
            }
            found = Some(candidate);
        }
    }
    found
}

/// A home's project folders and whether the listing holds all of them.
type Projects = (Vec<PathBuf>, bool);

struct Budget {
    remaining: usize,
    entries: usize,
    files_left: usize,
}

impl Budget {
    /// A part with `bytes` of the remaining bytes; the entry and metadata
    /// counters pass through.
    fn part(&self, bytes: usize) -> Budget {
        Budget {
            remaining: bytes.min(self.remaining),
            entries: self.entries,
            files_left: self.files_left,
        }
    }
    /// Takes back a part that was given `given` bytes.
    fn settle(&mut self, given: usize, part: Budget) {
        self.remaining -= given.min(self.remaining) - part.remaining.min(given);
        self.entries = part.entries;
        self.files_left = part.files_left;
    }
}

/// Recovering context from older transcript records must not prevent
/// verification of another session's children. Each allowance covers
/// all streams in the home for this pass.
#[derive(Default)]
struct StartupBudget {
    headers: Allowance,
    history: Allowance,
}

struct Allowance {
    remaining: usize,
    time: Duration,
}

impl Default for Allowance {
    fn default() -> Self {
        Self {
            remaining: STARTUP_BYTES,
            time: STARTUP_TIME,
        }
    }
}

impl Allowance {
    /// Charge only the time spent on this kind of read, including decoding.
    /// Two deadlines set at the start of the pass would expire together.
    fn spend<T>(&mut self, work: impl FnOnce(&mut TimedRead) -> T) -> T {
        let start = Instant::now();
        let mut read = TimedRead {
            remaining: self.remaining,
            deadline: start + self.time,
        };
        let result = work(&mut read);
        self.time = self.time.saturating_sub(start.elapsed());
        self.remaining = read.remaining;
        result
    }
}

struct TimedRead {
    remaining: usize,
    deadline: Instant,
}

impl TimedRead {
    fn exhausted(&self) -> bool {
        self.remaining == 0 || Instant::now() >= self.deadline
    }
}

struct HeaderReader<'a> {
    file: &'a mut File,
    budget: &'a mut TimedRead,
    bytes: usize,
    deferred: bool,
}
impl Read for HeaderReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.budget.exhausted() {
            self.deferred = true;
            return Err(std::io::Error::other(
                "bounded Claude identity probe deferred",
            ));
        }
        let take = buffer.len().min(self.budget.remaining);
        let bytes = self.file.read(&mut buffer[..take])?;
        self.budget.remaining -= bytes;
        self.bytes += bytes;
        Ok(bytes)
    }
}
impl Default for Budget {
    fn default() -> Self {
        Self {
            remaining: CYCLE_BYTES,
            entries: 0,
            files_left: MAX_FILES,
        }
    }
}

fn warn(out: &mut ProviderResult, message: &str) {
    if out.diagnostics.len() < 64 && !out.diagnostics.iter().any(|d| d.message == message) {
        out.diagnostics.push(Diagnostic::warning("claude", message));
    }
}

fn registration_subject(name: &OsStr) -> String {
    format!("registration {}", name.to_string_lossy())
}

/// Claude writes `sessions/<pid>.json`. Use that name only to schedule reads:
/// the contents still have to match the live process and its creation time.
fn registration_paths(home: &Home, processes: &[ProcessInfo], pass: &mut Pass) -> Vec<PathBuf> {
    let dir = home.path.join("sessions");
    let (mut paths, complete) = listing(&dir, &mut pass.budget, &mut pass.out);
    pass.complete = complete;
    paths.retain(|path| path.extension().is_some_and(|ext| ext == "json"));
    let limited = pass.budget.entries == MAX_ENTRIES;
    // No scheduling work when even the largest records would all fit.
    if !limited && paths.len() <= MAX_FILES.min(CYCLE_BYTES / MAX_RECORD) {
        return paths;
    }
    // Keep the first names independently of process enumeration order.
    let mut wanted = BTreeSet::new();
    for p in processes {
        if p.key.started != 0 && coding_cli(p) && uses_home(p, home) {
            wanted.insert(dir.join(format!("{}.json", p.key.pid)));
            if wanted.len() > MAX_FILES {
                wanted.pop_last();
            }
        }
    }
    let (mut first, rest): (Vec<_>, Vec<_>) =
        paths.into_iter().partition(|path| wanted.remove(path));
    if limited {
        // Look up at most MAX_FILES exact names outside the prefix, without
        // extending the listing or treating it as proof of absence.
        first.extend(
            wanted
                .into_iter()
                .filter(|path| fs::symlink_metadata(path).is_ok_and(|m| m.is_file())),
        );
        first.sort_unstable();
    }
    first.extend(rest);
    first.truncate(MAX_ENTRIES);
    first
}

/// A directory's entries in name order, and whether that is all of them: not
/// when the directory is unreadable, an entry is unreadable or the entry
/// limit cut the listing short. A missing directory is complete and empty.
fn listing(path: &Path, budget: &mut Budget, out: &mut ProviderResult) -> (Vec<PathBuf>, bool) {
    let iter = match fs::read_dir(path) {
        Ok(iter) => iter,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (vec![], true),
        Err(_) => {
            warn(out, "metadata directory is unreadable; coverage is partial");
            return (vec![], false);
        }
    };
    let mut paths = Vec::new();
    let (items, limited) = bounded(iter, MAX_ENTRIES.saturating_sub(budget.entries));
    budget.entries += items.len();
    let mut complete = !limited;
    if limited {
        warn(
            out,
            "directory entry limit reached; coverage may be partial",
        );
    }
    for item in items {
        match item {
            Ok(item) => match followed(item.file_type().map(|t| t.is_symlink())) {
                Some(true) => paths.push(item.path()),
                Some(false) => {}
                None => {
                    complete = false;
                    warn(out, "directory entry unreadable; coverage is partial");
                }
            },
            Err(_) => {
                complete = false;
                warn(out, "directory entry unreadable; coverage is partial");
            }
        }
    }
    paths.sort();
    (paths, complete)
}

/// Whether a listed entry is read, from whether it is a symlink: links are
/// skipped, so no directory link is traversed into an unrelated tree. `None`
/// when its type is unknown: the entry may be anything, so the listing is
/// not complete.
fn followed(symlink: std::io::Result<bool>) -> Option<bool> {
    symlink.ok().map(|symlink| !symlink)
}

/// At most `limit` items, never advancing `iter` past the limit, so every
/// fetched directory entry is charged. `true` when the limit stopped it
/// (more entries may remain).
fn bounded<I: Iterator>(mut iter: I, limit: usize) -> (Vec<I::Item>, bool) {
    let mut items = Vec::new();
    while items.len() < limit {
        match iter.next() {
            Some(item) => {
                // Each entry is a read that answered.
                crate::watch::progress();
                items.push(item);
            }
            None => return (items, false),
        }
    }
    (items, true)
}

fn open_regular(path: &Path) -> std::io::Result<File> {
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file");
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(invalid());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(invalid());
    }
    crate::watch::progress();
    Ok(file)
}

/// Bounded metadata read. Err is a short reason for explain; the matching
/// coverage diagnostic is recorded once per cycle.
fn read_metadata<T: for<'de> Deserialize<'de>>(
    path: &Path,
    budget: &mut Budget,
    out: &mut ProviderResult,
) -> Result<T, &'static str> {
    let bytes = metadata_bytes(path, budget, out)?;
    serde_json::from_slice(&bytes).map_err(|_| malformed_metadata(out))
}

fn malformed_metadata(out: &mut ProviderResult) -> &'static str {
    warn(out, "metadata is incomplete or has an unknown schema");
    "invalid JSON or an unknown schema"
}

fn metadata_bytes(
    path: &Path,
    budget: &mut Budget,
    out: &mut ProviderResult,
) -> Result<Vec<u8>, &'static str> {
    let fail = |out: &mut ProviderResult, diagnostic: &str, reason: &'static str| {
        warn(out, diagnostic);
        Err(reason)
    };
    if budget.files_left == 0 {
        return fail(
            out,
            "metadata file limit reached; coverage is partial",
            NOT_READ_FILES,
        );
    }
    let Ok(mut file) = open_regular(path) else {
        return fail(
            out,
            "metadata file unreadable",
            "unreadable or not a regular file",
        );
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return fail(out, "metadata file unreadable", "unreadable metadata");
    };
    if len > MAX_RECORD as u64 {
        return fail(
            out,
            "metadata is oversized or collection budget exhausted; metadata omitted",
            "larger than the 64 KiB metadata limit",
        );
    }
    if len as usize > budget.remaining {
        return fail(
            out,
            "metadata is oversized or collection budget exhausted; metadata omitted",
            NOT_READ_BUDGET,
        );
    }
    // Only a read counts toward the per-cycle file limit: a file refused for
    // its size or the byte budget costs an open and a status call, nothing
    // more. Read exactly the length seen before reading (at most 64 KiB,
    // within the budget), then check the length again: a file that changed
    // meanwhile is reported, never read past its first length.
    budget.files_left -= 1;
    let mut bytes = Vec::with_capacity(len as usize);
    let result = file.by_ref().take(len).read_to_end(&mut bytes);
    budget.remaining = budget.remaining.saturating_sub(bytes.len());
    let changed = file.metadata().map_or(true, |m| m.len() != len);
    if result.is_err() || bytes.len() as u64 != len || changed {
        return fail(
            out,
            "metadata changed during read or is unreadable",
            "changed during read or unreadable",
        );
    }
    Ok(bytes)
}

/// Unchanged terminal history (finished child metadata, terminal workflow
/// summaries) is not re-read every cycle. A rewrite changes length or mtime
/// and is read again; the cache never creates or keeps a live row.
fn file_stamp(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let meta = fs::symlink_metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// Exclusion only: a file last written before the live parent process started
/// cannot describe a run that this process started or is still running. An
/// mtime never admits a row; a missing or unreadable mtime is not "before".
fn written_before(stamp: Option<(u64, std::time::SystemTime)>, started_ms: u64) -> bool {
    stamp
        .and_then(|(_, modified)| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|m| u64::try_from(m.as_millis()).ok())
        .is_some_and(|m| m.saturating_add(MTIME_SLACK_MS) < started_ms)
}

/// `Some(true)` when the file does not exist, `Some(false)` when it does, and
/// `None` when its presence cannot be checked.
fn absent(path: &Path) -> Option<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Some(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(true),
        Err(_) => None,
    }
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum Scalar {
    Number(u64),
    Text(String),
}
impl Scalar {
    fn number(&self) -> Option<u64> {
        match self {
            Self::Number(n) => Some(*n),
            Self::Text(s) => s.parse().ok(),
        }
    }
    fn timestamp(&self) -> Option<u64> {
        if let Some(number) = self.number() {
            return Some(number);
        }
        let Self::Text(s) = self else {
            return None;
        };
        OffsetDateTime::parse(s, &Rfc3339)
            .ok()
            .and_then(|t| u64::try_from(t.unix_timestamp_nanos() / 1_000_000).ok())
    }
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Registration {
    pid: u32,
    session_id: String,
    proc_start: Option<Scalar>,
    #[serde(default)]
    pid_domain: Option<serde_json::Value>,
    cwd: Option<String>,
    name: Option<String>,
    version: Option<String>,
    kind: Option<String>,
    entrypoint: Option<String>,
    status: Option<String>,
    #[serde(default)]
    waiting_for: Option<serde_json::Value>,
    started_at: Option<Scalar>,
    status_updated_at: Option<Scalar>,
}
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NativeMeta {
    finished: Option<bool>,
    agent_id: Option<String>,
    session_id: Option<String>,
    parent_agent_id: Option<String>,
    agent_type: Option<String>,
    description: Option<String>,
    model: Option<String>,
    effort: Option<String>,
}
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Workflow {
    run_id: String,
    status: String,
    start_time: Option<Scalar>,
    default_model: Option<String>,
    #[serde(default, rename = "workflowProgress")]
    progress: Vec<Progress>,
}
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
// Progress mixes `workflow_phase` items ({index, title, type}) with
// `workflow_agent` items that carry agentId (observed 2026-11-13, Claude Code
// 2.1.32x). Only agent items describe members; phase items are skipped.
struct Progress {
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    state: String,
    started_at: Option<Scalar>,
    model: Option<String>,
}

#[derive(Clone, Copy)]
enum StreamKind {
    RootTranscript,
    Transcript,
    Journal,
}

impl StreamKind {
    fn limit(self) -> usize {
        match self {
            Self::Journal => JOURNAL_READ_BYTES,
            _ => STREAM_READ_BYTES,
        }
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum ReadPlan {
    Forward(usize),
    Recent(usize),
}

impl ReadPlan {
    /// Scheduling and the actual read must choose the same window. A
    /// transcript longer than one record can cost *less* than a short one.
    /// Keep a record and its newline in order even when only part of it
    /// fits this pass. Journals never enter this choice.
    fn transcript(backlog: u64, available: usize) -> Self {
        if backlog <= available.max(MAX_RECORD + 1) as u64 {
            Self::Forward(backlog.min(available as u64) as usize)
        } else {
            Self::Recent(available.min(RECENT_BYTES))
        }
    }

    fn bytes(self) -> usize {
        match self {
            Self::Forward(n) | Self::Recent(n) => n,
        }
    }
}

#[derive(Clone, Default)]
struct StreamData {
    /// A later pass may be able to check the original identity.
    interrupted: bool,
    usage: Usage,
    /// What is new in `usage.output_since_start`, if the stream was read to
    /// its end.
    output_written: Option<Written>,
    model: Option<String>,
    /// A reply of the model to this session was read, or the error that came
    /// instead of one: the session had a turn, also where its model is no
    /// longer current.
    replied: bool,
    effort: Option<String>,
    last_tool: Option<String>,
    /// The newest message of the session itself that was read is this error,
    /// which ended its turn.
    failure: Option<Failure>,
    model_at: Option<u64>,
    tool_at: Option<u64>,
    first_at: Option<u64>,
    last_at: Option<u64>,
    session: Option<String>,
    agent_id: Option<String>,
    parent_agent_id: Option<String>,
    open: HashMap<(String, String), StartEvent>,
    complete: bool,
    invalid: bool,
    history_omitted: bool,
}
#[derive(Clone)]
struct StartEvent {
    label: Option<String>,
    at: Option<u64>,
}

/// Eviction loses the parser's position but must not lose the check for
/// an in-place rewrite. Keep the end of the checked bytes with the bytes.
#[derive(Clone, Default)]
struct ConsumedTail {
    end: u64,
    bytes: Vec<u8>,
}

impl ConsumedTail {
    const KEEP: usize = 128;

    fn can_check(&self, len: u64, remaining: usize) -> bool {
        self.bytes.len() == len.min(Self::KEEP as u64) as usize && self.bytes.len() <= remaining
    }

    fn matches(&self, file: &mut File) -> std::io::Result<bool> {
        let mut check = [0; Self::KEEP];
        let sample = &mut check[..self.bytes.len()];
        file.seek(SeekFrom::Start(self.end - sample.len() as u64))?;
        file.read_exact(sample)?;
        Ok(sample == self.bytes)
    }

    fn extend(&mut self, start: u64, chunk: &[u8]) {
        if self.end != start || chunk.len() >= Self::KEEP {
            self.bytes.clear();
        }
        self.end = start + chunk.len() as u64;
        self.bytes
            .extend_from_slice(&chunk[chunk.len().saturating_sub(Self::KEEP)..]);
        if self.bytes.len() > Self::KEEP {
            self.bytes.drain(..self.bytes.len() - Self::KEEP);
        }
    }
}

struct Stream {
    kind: StreamKind,
    generation: u64,
    identity: Option<FileIdentity>,
    offset: u64,
    modified: Option<std::time::SystemTime>,
    previous_len: u64,
    partial: Vec<u8>,
    skipping: bool,
    tail: ConsumedTail,
    state: StreamData,
    /// The newest calls by ID, and the sum of those before them.
    messages: HashMap<String, MessageUsage>,
    forgotten: Counts,
    /// When the newest call or compaction so far was, or the newest record of
    /// the first reading. A call with a new ID that is no newer is a copy: a
    /// compaction writes calls again after its boundary, with their old times
    /// and perhaps other IDs.
    newest_at: Option<u64>,
    baseline_end: Option<u64>,
    output_since_start: u64,
    /// What of it was counted since the pass that last told it.
    output_written: Written,
    /// The pass that told `output_written`, to every row that shows this
    /// stream.
    told: Option<u64>,
    /// Withhold identity and activity until the original header and
    /// consumed bytes both agree with this stream's last observation.
    recheck: bool,
    child_output: Option<ChildOutput>,
    message_order: u64,
    identity_unknown_len: Option<u64>,
    /// The original header can never yield identity: 64 complete records
    /// without it, or more than the whole header allowance. Appends do not
    /// change that, so the file is not probed again until it is replaced.
    identity_unknown: bool,
    /// Newest compaction boundary in the observed range.
    compaction: Option<Reading>,
    /// Newest usage or boundary found before a skipped history range.
    bootstrap: Option<Reading>,
    /// Pending bootstrap search: the offset where history was skipped.
    bootstrap_from: Option<u64>,
    /// First unverified line. Another burst before the retry must not
    /// strand the first skipped interval outside the search.
    skip_covers: u64,
    /// The order of readings the pending search finds: after every reading
    /// taken before the skip, before every reading in the recent sample.
    search_order: u64,
    /// File order of the record that supplied the current model.
    model_order: u64,
    /// The newest readings taken before a skip whose skipped history may
    /// hold newer ones. While a marked reading is still the newest, that
    /// value is unknown.
    marks: Marks,
    /// `marks` before the pending skip: restored once its search has
    /// examined everything the skip passed over.
    marks_before_skip: Marks,
    /// Skipping the record cut by the last history skip.
    jump_skip: bool,
}

/// Where a reading stands: its timestamp, then its file order. The newest
/// reading, the largest key, is the current one.
type Key = (u64, u64);

fn reading_key(at: Option<u64>, order: u64) -> Key {
    (at.unwrap_or(0), order)
}

/// The newest context and model readings taken before a skip.
#[derive(Clone, Copy, Default)]
struct Marks {
    context: Option<Key>,
    model: Option<Key>,
}

/// What a bootstrap search has found so far. Nothing of it counts until the
/// search completes.
#[derive(Default)]
struct Staged {
    /// Newest context reading by timestamp, then file order.
    context: Option<(Key, Reading)>,
    /// Newest model reading by timestamp, then file order.
    model: Option<StagedModel>,
}

struct StagedModel {
    key: Key,
    model: String,
    effort: Option<String>,
    at: Option<u64>,
}

/// One context-occupancy observation. Ordered by timestamp, then file order.
#[derive(Clone)]
struct Reading {
    tokens: u64,
    at: Option<u64>,
    order: u64,
    source: &'static str,
}

pub(crate) const CONTEXT_ASSISTANT: &str =
    "newest deduplicated assistant call: input + cache read + cache creation + output";
const CONTEXT_COMPACTION: &str =
    "compact boundary postTokens (Claude Code's post-compaction count)";
const CONTEXT_BOOTSTRAP_ASSISTANT: &str = "newest assistant call before the recent sample (bounded bootstrap search): input + cache read + cache creation + output";
const CONTEXT_BOOTSTRAP_COMPACTION: &str =
    "compact boundary postTokens before the recent sample (bounded bootstrap search)";

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity(u64, u64);
fn file_identity(meta: &Metadata) -> FileIdentity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileIdentity(meta.dev(), meta.ino())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        FileIdentity(meta.creation_time(), 0)
    }
}

impl Stream {
    fn new(kind: StreamKind) -> Self {
        Self {
            kind,
            generation: 0,
            identity: None,
            offset: 0,
            modified: None,
            previous_len: 0,
            partial: vec![],
            skipping: false,
            tail: ConsumedTail::default(),
            state: StreamData::default(),
            messages: HashMap::new(),
            forgotten: Counts::default(),
            newest_at: None,
            baseline_end: None,
            output_since_start: 0,
            output_written: Written::default(),
            told: None,
            recheck: false,
            child_output: None,
            message_order: 0,
            identity_unknown_len: None,
            identity_unknown: false,
            compaction: None,
            bootstrap: None,
            bootstrap_from: None,
            skip_covers: 0,
            search_order: 0,
            model_order: 0,
            marks: Marks::default(),
            marks_before_skip: Marks::default(),
            jump_skip: false,
        }
    }
    /// This child transcript's header result; a deferred probe has none.
    fn header(&self, generation: u64) -> Option<HeaderMemo> {
        if self.recheck {
            return None;
        }
        let outcome = if let Some(at) = self.state.first_at {
            HeaderOutcome::Found {
                at,
                session: self.state.session.clone(),
                agent: self.state.agent_id.clone(),
                parent: self.state.parent_agent_id.clone(),
                tail: self.tail.clone(),
            }
        } else if self.identity_unknown {
            HeaderOutcome::Never
        } else {
            HeaderOutcome::ShortAt(self.identity_unknown_len?)
        };
        Some(HeaderMemo {
            file: self.identity?,
            len: self.previous_len,
            modified: self.modified,
            outcome,
            seen: generation,
        })
    }
    fn restore_header(&mut self, memo: HeaderMemo) {
        self.identity = Some(memo.file);
        self.previous_len = memo.len;
        self.modified = memo.modified;
        match memo.outcome {
            HeaderOutcome::Found {
                at,
                session,
                agent,
                parent,
                tail,
            } => {
                self.tail = tail;
                self.state.first_at = Some(at);
                self.state.session = session;
                self.state.agent_id = agent;
                self.state.parent_agent_id = parent;
            }
            HeaderOutcome::Never => self.identity_unknown = true,
            HeaderOutcome::ShortAt(len) => self.identity_unknown_len = Some(len),
        }
    }

    fn read_failed(&mut self) {
        // An interrupted rewrite can leave the file identity unchanged
        // and the new length larger. Recheck before admitting a child.
        if self.state.first_at.is_some() {
            self.recheck = true;
            return;
        }
        if matches!(self.kind, StreamKind::Transcript) && !self.identity_unknown {
            self.reset();
        }
        self.state.invalid = true;
    }

    fn reset(&mut self) {
        self.recheck = false;
        self.child_output = None;
        self.offset = 0;
        self.partial.clear();
        self.skipping = false;
        self.tail = ConsumedTail::default();
        self.state = StreamData::default();
        self.messages.clear();
        self.forgotten = Counts::default();
        self.newest_at = None;
        self.baseline_end = None;
        self.message_order = 0;
        self.identity_unknown_len = None;
        self.identity_unknown = false;
        self.compaction = None;
        self.bootstrap = None;
        self.bootstrap_from = None;
        self.skip_covers = 0;
        self.search_order = 0;
        self.model_order = 0;
        self.marks = Marks::default();
        self.marks_before_skip = Marks::default();
        self.jump_skip = false;
    }
    /// History from `covers` (a line start: records before it were complete)
    /// to `start` was skipped. The newest context and model readings so far
    /// are marked, root and child alike: a newer one may hide in the
    /// skipped history. While a marked
    /// reading is still the newest, that value is unknown. A newer reading
    /// from the recent sample or from the completed search behind the skip
    /// counts as usual; the marks are lifted once that search has examined
    /// every record from `covers`. Marks of an earlier skip whose search has
    /// not done so stay.
    fn skip_history(&mut self, covers: u64, start: u64) {
        if self.bootstrap_from.is_none() {
            self.marks_before_skip = self.marks;
            self.skip_covers = covers;
        }
        let context = self.newest_context().map(|r| reading_key(r.at, r.order));
        self.marks.context = self.marks.context.max(context);
        self.marks.model = self.marks.model.max(self.model_key());
        // Readings the search finds lie between those taken before the skip
        // and those in the recent sample.
        self.message_order = self.message_order.saturating_add(1);
        self.search_order = self.message_order;
        self.bootstrap_from = Some(start);
        self.state.failure = None;
    }

    /// A record that is not read can be the session's next message.
    fn record_lost(&mut self) {
        self.state.invalid = true;
        self.state.failure = None;
    }

    /// A replay can fill the entire sample with older calls. Only a
    /// boundary in the sample itself makes an earlier boundary irrelevant.
    fn sampled_boundary(&self) -> bool {
        self.compaction
            .as_ref()
            .is_some_and(|reading| reading.order > self.search_order)
    }

    fn model_key(&self) -> Option<Key> {
        self.state
            .model
            .as_ref()
            .map(|_| reading_key(self.state.model_at, self.model_order))
    }

    /// The model is known and newer than every marked model reading.
    fn model_current(&self) -> bool {
        self.model_key()
            .is_some_and(|key| self.marks.model.is_none_or(|mark| key > mark))
    }

    /// Takes a model reading if it is newer than the current one. The effort
    /// comes from the same record as its model, never from an older one.
    fn offer_model(&mut self, model: String, effort: Option<String>, at: Option<u64>, order: u64) {
        self.state.replied = true;
        if self
            .model_key()
            .is_some_and(|current| reading_key(at, order) <= current)
        {
            return;
        }
        self.state.model = Some(model);
        self.state.effort = effort;
        self.state.model_at = at;
        self.model_order = order;
    }

    /// Keeps the newer of the held reading and one found behind the sample.
    fn offer_context(&mut self, reading: Reading) {
        self.newest_at = self.newest_at.max(reading.at);
        let newer = self.bootstrap.as_ref().is_none_or(|held| {
            reading_key(reading.at, reading.order) > reading_key(held.at, held.order)
        });
        if newer {
            self.bootstrap = Some(reading);
        }
    }

    /// The newest context reading: the latest deduplicated call, a
    /// compaction boundary, or a reading found behind the sample.
    fn newest_context(&self) -> Option<Reading> {
        let latest = self
            .messages
            .values()
            .max_by_key(|m| reading_key(m.at, m.order))
            .and_then(|m| {
                m.counts.total().map(|tokens| Reading {
                    tokens,
                    at: m.at,
                    order: m.order,
                    source: CONTEXT_ASSISTANT,
                })
            });
        [latest, self.compaction.clone(), self.bootstrap.clone()]
            .into_iter()
            .flatten()
            .max_by_key(|r| reading_key(r.at, r.order))
    }

    /// The newest context reading, unless it is no newer than a marked one:
    /// then context is unknown.
    fn current_context(&self) -> Option<Reading> {
        self.newest_context().filter(|r| {
            self.marks
                .context
                .is_none_or(|mark| reading_key(r.at, r.order) > mark)
        })
    }
    /// A short activity share need not cost the child its identity. Charge
    /// the cursor check to the header allowance in that case, and let the
    /// activity reader continue from this position on a later pass.
    fn check_cursor(
        &mut self,
        file: &mut File,
        budget: &mut Budget,
        headers: &mut Allowance,
        out: &mut ProviderResult,
    ) -> bool {
        let needed = self.tail.bytes.len();
        if needed == 0 {
            return true;
        }
        let checked = if budget.remaining >= needed {
            budget.remaining -= needed;
            self.tail.matches(file)
        } else if self.recheck {
            let Some(result) = headers.spend(|read| {
                if read.exhausted() || read.remaining < needed {
                    return None;
                }
                read.remaining -= needed;
                Some(self.tail.matches(file))
            }) else {
                warn(
                    out,
                    "child transcript check deferred by the identity budget",
                );
                return false;
            };
            result
        } else {
            return false;
        };
        match checked {
            Ok(true) => {}
            Err(_) if matches!(self.kind, StreamKind::Transcript) => {
                self.read_failed();
                warn(out, "child transcript check failed; coverage is partial");
                return false;
            }
            _ => {
                self.reset();
                warn(out, "stream consumed bytes changed; parser restarted");
            }
        }
        true
    }

    #[cfg(test)]
    fn update(&mut self, path: &Path, budget: &mut Budget, out: &mut ProviderResult) {
        self.update_scoped(path, budget, &mut StartupBudget::default(), out);
    }
    fn update_scoped(
        &mut self,
        path: &Path,
        budget: &mut Budget,
        startup: &mut StartupBudget,
        out: &mut ProviderResult,
    ) {
        self.state.complete = false;
        let Ok(mut file) = open_regular(path) else {
            self.read_failed();
            warn(out, "stream unreadable; coverage is partial");
            return;
        };
        let Ok(meta) = file.metadata() else {
            self.read_failed();
            return;
        };
        let identity = file_identity(&meta);
        let modified = meta.modified().ok();
        let replaced = self.identity.as_ref().is_some_and(|i| *i != identity)
            || meta.len() < self.offset
            || (matches!(self.kind, StreamKind::Transcript) && meta.len() < self.previous_len)
            || (meta.len() == self.previous_len
                && self.modified.is_some()
                && self.modified != modified);
        if replaced {
            self.reset();
            warn(out, "stream shrank or was replaced; parser restarted");
        } else if self.state.first_at.is_some()
            && !self.tail.can_check(self.previous_len, budget.remaining)
        {
            // A tiny share may have sampled just the opening brace. Verify
            // the original record without advancing the activity baseline.
            self.recheck = true;
        }
        self.identity = Some(identity);
        self.modified = modified;
        let unfinished_child = matches!(self.kind, StreamKind::Transcript)
            && (self.offset < self.previous_len || !self.partial.is_empty());
        self.previous_len = meta.len();
        let defer_activity = self.tail.bytes.len() > budget.remaining;
        if !self.check_cursor(&mut file, budget, &mut startup.headers, out) {
            return;
        }
        if matches!(self.kind, StreamKind::Transcript)
            && (self.state.first_at.is_none() || self.recheck)
        {
            startup
                .headers
                .spend(|budget| self.probe_identity(&mut file, meta.len(), budget, out));
            if self.recheck {
                return;
            }
        }
        // The entire first observed file is baseline, even when a partial
        // record or bounded read postpones decoding it until another poll.
        let baseline_end = *self.baseline_end.get_or_insert_with(|| {
            // The calls it holds count nothing. Where a reader had this file
            // before, some of them can be new.
            self.output_written.skip();
            meta.len()
        });
        if defer_activity {
            if self.offset < meta.len() {
                warn(out, "child transcript activity deferred by the read budget");
            }
            return;
        }
        let len = meta.len();
        if !matches!(self.kind, StreamKind::Journal) {
            let share = budget.remaining;
            let opening = matches!(self.kind, StreamKind::Transcript) && self.offset < baseline_end;
            // Keep the first sample tied to the original length. Even the
            // first nonzero share can arrive after another write.
            if opening && share > 0 {
                self.jump_recent(&mut file, baseline_end, share.max(RECENT_BYTES), out);
            }
            let burst = matches!(
                ReadPlan::transcript(len.saturating_sub(self.offset), share),
                ReadPlan::Recent(_)
            );
            // Resume in order before skipping. A new tool can immediately
            // precede a large result. With no burst, only the part of the
            // opening sample beyond the child's share needs extra bytes.
            let through = if burst
                && (self.offset >= baseline_end || (opening && len > baseline_end && share > 0))
            {
                len
            } else if opening && share > 0 && self.state.history_omitted {
                baseline_end.saturating_sub(share as u64)
            } else {
                self.offset
            };
            if self.offset < through {
                startup.history.spend(|read| {
                    let until = Some(read.deadline);
                    self.read_lines(&mut file, through, &mut read.remaining, until, out);
                });
            }
            // Do not skip over a call while resuming a short read, even
            // if a large result followed it. If the backlog exceeds
            // even the largest line, prefer recent activity.
            if !unfinished_child || len.saturating_sub(self.offset) > MAX_LINE as u64 {
                self.jump_recent(&mut file, len, share, out);
            }
        }
        self.read_lines(&mut file, len, &mut budget.remaining, None, out);
        // The first reading reads only the end of a long file, so a copy can
        // be of a call that it did not read. All its records are older.
        if self.offset <= baseline_end {
            self.newest_at = self.newest_at.max(self.state.last_at);
        }
        self.state.complete =
            self.offset == meta.len() && self.partial.is_empty() && !self.skipping;
        if !self.state.complete {
            warn(
                out,
                "stream has incomplete writes or bounded backlog; coverage is partial",
            );
        }
        // Once the cut record has ended, an unfinished final write does not
        // prevent us from checking the complete calls before it.
        if self.offset == meta.len()
            && !self.jump_skip
            && (!matches!(self.kind, StreamKind::Transcript) || self.state.first_at.is_some())
            && let Some(from) = self.bootstrap_from
            && startup
                .history
                .spend(|budget| self.bootstrap_search(&mut file, from, budget, out))
        {
            self.bootstrap_from = None;
        }
    }

    /// Takes in what follows the last byte read, up to `len`, as far as
    /// `remaining` bytes and the time go.
    fn read_lines(
        &mut self,
        file: &mut File,
        len: u64,
        remaining: &mut usize,
        until: Option<Instant>,
        out: &mut ProviderResult,
    ) {
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            self.read_failed();
            return;
        }
        let mut buffer = [0_u8; 8192];
        let spent =
            |remaining| remaining == 0 || until.is_some_and(|until| Instant::now() >= until);
        while !spent(*remaining) && self.offset < len {
            let take = buffer
                .len()
                .min(*remaining)
                .min((len - self.offset) as usize);
            let n = match file.read(&mut buffer[..take]) {
                Ok(0) | Err(_) => {
                    self.read_failed();
                    warn(out, "stream read failed");
                    break;
                }
                Ok(n) => n,
            };
            *remaining -= n;
            let chunk_start = self.offset;
            self.offset += n as u64;
            for (index, &byte) in buffer[..n].iter().enumerate() {
                if byte == b'\n' {
                    let newline = chunk_start + index as u64;
                    let record_start = newline - self.partial.len() as u64;
                    if self.skipping && self.jump_skip {
                        // The cut fell inside this record. Let the backwards
                        // search read it whole instead of losing it.
                        if self.bootstrap_from.is_some() {
                            self.bootstrap_from = Some(newline + 1);
                        }
                        self.jump_skip = false;
                    } else if !self.skipping && !self.partial.is_empty() {
                        let line = std::mem::take(&mut self.partial);
                        let is_new = self.baseline_end.is_some_and(|end| record_start >= end);
                        self.record(&line, is_new, out);
                    }
                    // A single buffer can finish the initial sample and
                    // then contain a copy of an earlier call. Carry the
                    // latest date across before reading the next record.
                    if self
                        .baseline_end
                        .is_some_and(|end| record_start < end && newline + 1 >= end)
                    {
                        self.newest_at = self.newest_at.max(self.state.last_at);
                    }
                    self.partial.clear();
                    self.skipping = false;
                } else if !self.skipping {
                    if self.partial.len() < MAX_LINE {
                        self.partial.push(byte);
                    } else {
                        self.partial.clear();
                        self.skipping = true;
                        self.record_lost();
                        warn(out, "oversized stream record skipped; coverage is partial");
                    }
                }
            }
            self.tail.extend(chunk_start, &buffer[..n]);
        }
    }

    /// Bounded backwards search from `before` for the current context and the
    /// model. Each is the newest reading by timestamp, then file order:
    /// preserved history re-appended after a compaction keeps its old
    /// timestamps, so the physically last call is not necessarily current. The
    /// search for context ends at the first compaction boundary, because
    /// everything before a boundary is older than it; the search for a model
    /// ends at one newer than the marked model. What it finds counts only
    /// once it completes. An interrupted or deferred search retries from
    /// the start on the next cycle.
    fn bootstrap_search(
        &mut self,
        file: &mut (impl Read + Seek),
        before: u64,
        budget: &mut TimedRead,
        out: &mut ProviderResult,
    ) -> bool {
        let mut need_model = !self.model_current();
        let has_context = self.current_context().is_some();
        let mut found_context = has_context && self.sampled_boundary();
        if found_context && !need_model {
            return true;
        }
        let mut floor = before.saturating_sub(BOOTSTRAP_SEARCH_BYTES);
        // A complete sample only needs a marker check, not older calls.
        // Share the history deadline, but reserve the decoder's byte budget
        // for samples missing a reading. Otherwise four ordinary long logs
        // can leave every later session without context in a one-shot.
        let boundary_only = !need_model && has_context;
        let mut check;
        let budget = if boundary_only {
            // Include the newline before the first skipped record.
            floor = floor.max(self.skip_covers.saturating_sub(1));
            check = TimedRead {
                remaining: BOOTSTRAP_SEARCH_BYTES as usize,
                deadline: budget.deadline,
            };
            &mut check
        } else {
            budget
        };
        let mut staged = Staged::default();
        // File order while reading backwards: larger is later in the file.
        let mut seq = u64::MAX;
        let mut end = before;
        // The start of the oldest line examined: every record from here to
        // `before` has been examined.
        let mut examined = before;
        let mut carry: Vec<u8> = Vec::new();
        // The newest piece of the next chunk continues an oversized record.
        let mut drop_last = false;
        let mut buffer = vec![0_u8; BOOTSTRAP_CHUNK];
        while end > floor && (!found_context || need_model) {
            if budget.exhausted() {
                warn(
                    out,
                    "bootstrap context search deferred by the history budget. Context or model may remain unknown",
                );
                // What it found is dropped: an unfinished search exports
                // nothing.
                return false;
            }
            let take = ((end - floor) as usize)
                .min(BOOTSTRAP_CHUNK)
                .min(budget.remaining);
            let start = end - take as u64;
            // A short read can consume most of a chunk before read_exact
            // reports an error without saying how many bytes it read.
            budget.remaining -= take;
            if file.seek(SeekFrom::Start(start)).is_err()
                || file.read_exact(&mut buffer[..take]).is_err()
            {
                warn(out, "bootstrap context search interrupted by a read error");
                return false;
            }
            let mut data = Vec::with_capacity(take + carry.len());
            data.extend_from_slice(&buffer[..take]);
            data.extend_from_slice(&carry);
            // Each line with the offset where it starts.
            let mut next = start;
            let mut lines: Vec<(u64, &[u8])> = data
                .split(|b| *b == b'\n')
                .map(|line| {
                    let line_start = next;
                    next += line.len() as u64 + 1;
                    (line_start, line)
                })
                .collect();
            if drop_last {
                let oversized = lines.pop().map_or(start, |(line_start, _)| line_start);
                if lines.is_empty() {
                    carry.clear();
                    end = start;
                    continue;
                }
                // The oversized record starts here; it is skipped, as in order.
                examined = oversized;
                drop_last = false;
            }
            let fragment: &[u8] = if start > 0 { lines.remove(0).1 } else { &[] };
            for &(line_start, line) in lines.iter().rev() {
                examined = line_start;
                seq = seq.saturating_sub(1);
                if line.is_empty() || line.len() > MAX_RECORD {
                    continue;
                }
                if let Some(record) = TranscriptRecord::bootstrap(line, boundary_only) {
                    self.bootstrap_record(
                        record,
                        seq,
                        &mut found_context,
                        &mut staged,
                        &mut need_model,
                    );
                }
                if found_context && !need_model {
                    break;
                }
            }
            carry = fragment.to_vec();
            if carry.len() > MAX_RECORD {
                carry.clear();
                drop_last = true;
            }
            end = start;
        }
        if let Some((_, reading)) = staged.context {
            self.offer_context(reading);
        }
        if let Some(found) = staged.model {
            self.offer_model(found.model, found.effort, found.at, self.search_order);
        }
        // Nothing newer can hide in skipped history once every record of it
        // has been examined: the marks set at the skip are lifted. Otherwise
        // they stay, and a marked reading that is still the newest stays
        // unknown.
        if examined <= self.skip_covers {
            self.marks = self.marks_before_skip;
        }
        if !has_context && self.current_context().is_none() {
            warn(
                out,
                "no current reading within the bounded 4 MiB bootstrap search. Context unknown until the next call",
            );
        }
        true
    }

    /// `found_context` turns true only at a compaction boundary: the search
    /// for context goes on past calls, which may be re-appended history.
    /// `need_model` turns false at a model newer than the marked one.
    fn bootstrap_record(
        &self,
        record: TranscriptRecord,
        seq: u64,
        found_context: &mut bool,
        staged: &mut Staged,
        need_model: &mut bool,
    ) {
        let offer = |best: &mut Option<(Key, Reading)>, reading: Reading| {
            let key = (reading.at.unwrap_or(0), seq);
            if best.as_ref().is_none_or(|(old, _)| key > *old) {
                *best = Some((key, reading));
            }
        };
        if record.unrelated(self.kind) {
            return;
        }
        let at = record.timestamp.as_ref().and_then(Scalar::timestamp);
        if let Some(post) = record.compaction_tokens() {
            if !*found_context {
                offer(
                    &mut staged.context,
                    Reading {
                        tokens: post,
                        at,
                        order: self.search_order,
                        source: CONTEXT_BOOTSTRAP_COMPACTION,
                    },
                );
                *found_context = true;
            }
            return;
        }
        if record.kind != "assistant" {
            return;
        }
        let Some(message) = record.message else {
            return;
        };
        if let Some(model) = message.model {
            let key = (at.unwrap_or(0), seq);
            if staged.model.as_ref().is_none_or(|old| key > old.key) {
                staged.model = Some(StagedModel {
                    key,
                    model,
                    effort: message.effort.or(record.effort),
                    at,
                });
            }
            if self
                .marks
                .model
                .is_none_or(|mark| reading_key(at, self.search_order) > mark)
            {
                *need_model = false;
            }
        }
        if !*found_context && let Some(tokens) = message.usage.as_ref().and_then(Counts::total) {
            offer(
                &mut staged.context,
                Reading {
                    tokens,
                    at,
                    order: self.search_order,
                    source: CONTEXT_BOOTSTRAP_ASSISTANT,
                },
            );
        }
    }
    fn probe_identity(
        &mut self,
        file: &mut File,
        len: u64,
        budget: &mut TimedRead,
        out: &mut ProviderResult,
    ) {
        const DEFERRED: &str = "child original-header probe deferred by the 16 MiB/100 ms identity budget. Identity remains unknown";
        const UNREAD: &str = "child original-header read failed. Identity remains unknown";
        if self.identity_unknown || self.identity_unknown_len == Some(len) {
            return;
        }
        if budget.exhausted() {
            warn(out, DEFERRED);
            return;
        }
        if file.seek(SeekFrom::Start(0)).is_err() {
            warn(out, UNREAD);
            return;
        }
        let mut reader = BufReader::with_capacity(
            8192,
            HeaderReader {
                file,
                budget,
                bytes: 0,
                deferred: false,
            },
        );
        let mut found = None;
        let mut failure = None;
        let mut complete_records = 0;
        {
            // Deserialize only typed metadata. Serde's IgnoredAny skips content
            // strings/arrays directly from the reader, with no payload Vec or
            // String. Fields after a multi-MiB content value are supported.
            let mut records =
                serde_json::Deserializer::from_reader(&mut reader).into_iter::<IdentityRecord>();
            for _ in 0..HEADER_RECORDS {
                match records.next() {
                    Some(Ok(record)) => {
                        complete_records += 1;
                        if let Some(at) = record.timestamp.as_ref().and_then(Scalar::timestamp)
                            && record.session_id.is_some()
                            && record.agent_id.is_some()
                        {
                            found = Some((
                                at,
                                record.session_id,
                                record.agent_id,
                                record.parent_agent_id,
                            ));
                            break;
                        }
                    }
                    Some(Err(error)) => {
                        failure = Some(error.classify());
                        break;
                    }
                    None => break,
                }
            }
        }
        let read = reader.get_ref().bytes;
        let deferred = reader.get_ref().deferred;
        drop(reader);
        if let Some((at, session, agent, parent)) = found {
            if self.recheck
                && (self.state.first_at != Some(at)
                    || self.state.session != session
                    || self.state.agent_id != agent
                    || self.state.parent_agent_id != parent)
            {
                self.reset();
                warn(out, "child transcript identity changed; parser restarted");
            }
            self.recheck = false;
            self.state.first_at = Some(at);
            self.state.session = session;
            self.state.agent_id = agent;
            self.state.parent_agent_id = parent;
        } else if deferred {
            // A single >16 MiB original header cannot become a permanent I/O
            // tax, also not while the file grows. Smaller deferred probes
            // retry on a later cycle.
            if read >= STARTUP_BYTES {
                if self.recheck {
                    self.reset();
                }
                self.identity_unknown = true;
            }
            warn(out, DEFERRED);
        } else if failure == Some(serde_json::error::Category::Io) {
            // A lock can clear without changing a single byte. This
            // failure says nothing about the header at this length.
            warn(out, UNREAD);
        } else {
            // 64 complete records without identity stay so; a short or
            // partly written header is probed again once the file grows.
            if self.recheck {
                self.reset();
            }
            if complete_records >= HEADER_RECORDS {
                self.identity_unknown = true;
            } else {
                self.identity_unknown_len = Some(len);
            }
            warn(
                out,
                if failure.is_some() {
                    "child original-header JSON/schema is invalid; identity remains unknown"
                } else {
                    "child original header has no identity within 64 records; identity remains unknown"
                },
            );
        }
    }
    /// Marks the gap from the start of the first incomplete record.
    fn jump_recent(
        &mut self,
        file: &mut File,
        len: u64,
        available: usize,
        out: &mut ProviderResult,
    ) {
        let ReadPlan::Recent(span) =
            ReadPlan::transcript(len.saturating_sub(self.offset), available)
        else {
            return;
        };
        if span == 0 {
            return;
        }
        let start = len.saturating_sub(span as u64);
        if start <= self.offset {
            return;
        }
        let covers = if self.skipping {
            self.offset
        } else {
            self.offset.saturating_sub(self.partial.len() as u64)
        };
        self.output_written.skip();
        self.skip_history(covers, start);
        self.offset = start;
        self.partial.clear();
        // This may be the middle of a content string. Discard through the
        // next newline without decoding or retaining the skipped bytes.
        self.skipping = true;
        self.jump_skip = true;
        self.tail = ConsumedTail::default();
        self.state.history_omitted = true;
        if file.seek(SeekFrom::Start(start)).is_err() {
            self.state.invalid = true;
        }
        warn(
            out,
            "transcript history/burst omitted; recent bounded sample only",
        );
    }
    /// Keeps only the sum of the oldest call. Records repeat a call at once,
    /// or after a compaction, which makes it a copy.
    fn forget_oldest(&mut self) {
        let oldest = self.messages.iter().min_by_key(|(_, call)| call.order);
        let oldest = oldest.map(|(id, _)| id.clone());
        if let Some(call) = oldest.and_then(|id| self.messages.remove(&id)) {
            self.forgotten.add(&call.counts);
        }
    }

    fn record(&mut self, line: &[u8], after_baseline: bool, out: &mut ProviderResult) {
        match self.kind {
            StreamKind::RootTranscript | StreamKind::Transcript => {
                let record = match serde_json::from_slice::<TranscriptRecord>(line) {
                    Ok(record) => record,
                    Err(_) => {
                        self.record_lost();
                        warn(out, "transcript record schema/JSON is invalid");
                        return;
                    }
                };
                if let Some(t) = record.timestamp.as_ref().and_then(Scalar::timestamp) {
                    self.state.last_at = Some(self.state.last_at.unwrap_or(0).max(t));
                }
                let at = record.timestamp.as_ref().and_then(Scalar::timestamp);
                if record.of_a_turn() {
                    self.state.failure = record.failure().map(|kind| Failure { kind, at });
                    self.state.replied |= self.state.failure.is_some();
                }
                if record.unrelated(self.kind) {
                    return;
                }
                // A compaction replaces the conversation: the newest assistant
                // call before it no longer describes the current context.
                if let Some(post) = record.compaction_tokens() {
                    self.newest_at = self.newest_at.max(at);
                    self.message_order = self.message_order.saturating_add(1);
                    self.compaction = Some(Reading {
                        tokens: post,
                        at,
                        order: self.message_order,
                        source: CONTEXT_COMPACTION,
                    });
                    return;
                }
                if record.kind != "assistant" {
                    return;
                }
                let Some(message) = record.message else {
                    return;
                };
                // Each call takes its place in file order. Its model counts only
                // if newer than the current one, as for every other source.
                self.message_order = self.message_order.saturating_add(1);
                let order = self.message_order;
                if let Some(model) = message.model {
                    self.offer_model(model, message.effort.or(record.effort), at, order);
                }
                if message.content.last_tool.is_some()
                    && self.state.tool_at.is_none_or(|old| at.unwrap_or(0) >= old)
                {
                    self.state.last_tool = message.content.last_tool;
                    self.state.tool_at = at;
                }
                let (Some(id), Some(counts)) = (message.id, message.usage) else {
                    return;
                };
                let copy = at.is_some() && at <= self.newest_at;
                if self.messages.len() >= MAX_MESSAGES && !self.messages.contains_key(&id) {
                    // The sum of the forgotten calls can have it already.
                    if copy {
                        return;
                    }
                    self.forget_oldest();
                }
                // Streaming may repeat one message ID (including all 16 content
                // blocks). Each counter contributes its per-ID maximum once.
                let old = self.messages.entry(id).or_insert_with(|| MessageUsage {
                    counts: Counts::default(),
                    at,
                    order,
                    copy,
                });
                self.newest_at = self.newest_at.max(at);
                let before = old.counts.output.unwrap_or(0);
                old.counts.merge(counts);
                old.at = old.at.max(at);
                if after_baseline && !old.copy {
                    let new = old.counts.output.unwrap_or(0).saturating_sub(before);
                    self.output_since_start = self.output_since_start.saturating_add(new);
                    self.output_written.add(at, new);
                }
                self.state.usage.observed_at_ms = self.state.usage.observed_at_ms.max(at);
            }
            StreamKind::Journal => {
                let record = match serde_json::from_slice::<JournalRecord>(line) {
                    Ok(record) => record,
                    Err(_) => {
                        self.state.invalid = true;
                        warn(out, "workflow journal JSON/schema is invalid");
                        return;
                    }
                };
                if matches!(record.kind.as_str(), "started" | "result") {
                    let (Some(key), Some(id)) = (record.key, record.agent_id) else {
                        self.state.invalid = true;
                        warn(out, "workflow journal event lacks exact key and agentId");
                        return;
                    };
                    if record.kind == "result" {
                        self.state.open.remove(&(key, id));
                    } else if self.state.open.len() < MAX_JOURNAL_KEYS
                        || self.state.open.contains_key(&(key.clone(), id.clone()))
                    {
                        self.state.open.insert(
                            (key, id),
                            StartEvent {
                                label: record.label,
                                at: record.timestamp.as_ref().and_then(Scalar::timestamp),
                            },
                        );
                    } else {
                        self.state.invalid = true;
                        warn(out, "workflow journal open-event limit exceeded");
                    }
                } else if record.kind != "launched" {
                    self.state.invalid = true;
                    warn(out, "workflow journal event type is unknown");
                }
            }
        }
    }
    fn data(&self) -> StreamData {
        if self.recheck {
            return StreamData {
                interrupted: true,
                ..StreamData::default()
            };
        }
        let mut data = self.state.clone();
        data.interrupted = matches!(self.kind, StreamKind::Transcript)
            && self.state.first_at.is_none()
            && !self.identity_unknown
            && self.identity_unknown_len != Some(self.previous_len);
        if !self.messages.is_empty() {
            let mut sum = self.forgotten.clone();
            for value in self.messages.values() {
                sum.add(&value.counts);
            }
            data.usage.input_tokens = sum.input.map(|n| {
                n.saturating_add(sum.read.unwrap_or(0))
                    .saturating_add(sum.write.unwrap_or(0))
            });
            data.usage.output_tokens = sum.output;
            data.usage.cache_read_tokens = sum.read;
            data.usage.cache_write_tokens = sum.write;
            data.usage.source = Some(
                if data.history_omitted {
                    "recent transcript observed-message request totals; older history omitted"
                } else {
                    "transcript per-message deduplicated request totals"
                }
                .into(),
            );
        }
        if (self.bootstrap_from.is_none() || self.sampled_boundary())
            && let Some(reading) = self.current_context()
        {
            data.usage.context_tokens = Some(reading.tokens);
            data.usage.context_observed_at_ms = reading.at;
            data.usage.context_source = Some(reading.source.into());
        }
        if !self.model_current() {
            data.model = None;
            data.effort = None;
            data.model_at = None;
        }
        if !matches!(self.kind, StreamKind::Journal) {
            data.usage.output_since_start = Some(self.output_since_start);
            let told = self.state.complete && !data.interrupted;
            data.output_written = told.then(|| self.output_written.clone());
        }
        data
    }
}

// Original child headers may contain multi-MiB private payloads. In this path,
// even content-block inspection is unnecessary: serde skips the whole message
// with IgnoredAny rather than decoding strings into a scratch buffer.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdentityRecord {
    session_id: Option<String>,
    agent_id: Option<String>,
    parent_agent_id: Option<String>,
    timestamp: Option<Scalar>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TranscriptRecord {
    #[serde(rename = "type", default)]
    kind: String,
    subtype: Option<String>,
    timestamp: Option<Scalar>,
    message: Option<Message>,
    effort: Option<String>,
    #[serde(rename = "isApiErrorMessage")]
    api_error: Option<bool>,
    error: Option<serde_json::Value>,
    api_error_params: Option<serde_json::Value>,
    #[serde(rename = "isSidechain")]
    sidechain: Option<bool>,
    #[serde(rename = "isMeta")]
    meta: Option<bool>,
    compact_metadata: Option<CompactMetadata>,
}
// Only the post-compaction count is decoded; summaries and lists are skipped.
#[derive(Deserialize)]
struct CompactMetadata {
    #[serde(rename = "postTokens")]
    post_tokens: Option<serde_json::Value>,
}
impl TranscriptRecord {
    fn unrelated(&self, stream: StreamKind) -> bool {
        self.synthetic()
            || (matches!(stream, StreamKind::RootTranscript) && self.sidechain == Some(true))
    }

    fn bootstrap(line: &[u8], boundary_only: bool) -> Option<Self> {
        let line = std::str::from_utf8(line).ok()?;
        if !line.contains("compact_boundary") && (boundary_only || !line.contains("\"assistant\""))
        {
            return None;
        }
        let record: Self = serde_json::from_str(line).ok()?;
        (!boundary_only || record.kind == "system").then_some(record)
    }

    fn compaction_tokens(&self) -> Option<u64> {
        if self.kind != "system" || self.subtype.as_deref() != Some("compact_boundary") {
            return None;
        }
        self.compact_metadata
            .as_ref()?
            .post_tokens
            .as_ref()?
            .as_u64()
    }
    /// Whether it is a message of the session's own turns. Claude Code also
    /// writes `user` records for commands it runs itself, one of them on its
    /// own after a limit of the plan, and `assistant` ones that answer no
    /// request.
    fn of_a_turn(&self) -> bool {
        let command = || self.message.as_ref().is_some_and(|m| m.content.command);
        self.sidechain != Some(true)
            && match self.kind.as_str() {
                "user" => self.meta != Some(true) && !command(),
                "assistant" => self.api_error == Some(true) || !self.synthetic(),
                _ => false,
            }
    }

    /// The error that this record says ended a turn.
    fn failure(&self) -> Option<TurnFailure> {
        if self.api_error != Some(true) {
            return None;
        }
        let of_plan = |params: &serde_json::Value| params["rate_limit_info"].is_object();
        Some(match self.error.as_ref().and_then(|error| error.as_str()) {
            Some("rate_limit") if self.api_error_params.as_ref().is_some_and(of_plan) => {
                TurnFailure::UsageLimit
            }
            Some("billing_error") => TurnFailure::UsageLimit,
            Some("rate_limit") => TurnFailure::RateLimit,
            Some("server_error") => TurnFailure::ServerError,
            Some("authentication_failed" | "oauth_org_not_allowed") => TurnFailure::SignIn,
            _ => TurnFailure::Other,
        })
    }

    /// Claude Code's API-error placeholder messages carry a `<synthetic>`
    /// model and all-zero usage (observed 2026-11-13).
    fn synthetic(&self) -> bool {
        self.api_error == Some(true)
            || self
                .message
                .as_ref()
                .and_then(|m| m.model.as_deref())
                .is_some_and(|m| m.starts_with('<'))
    }
}

#[derive(Deserialize)]
struct Message {
    id: Option<String>,
    model: Option<String>,
    usage: Option<Counts>,
    effort: Option<String>,
    #[serde(default)]
    content: ToolContent,
}

// Message content is a string or content-block array. Decode only tool names
// and whether a string is a command's; text, tool input and results are
// skipped by serde without retained values.
#[derive(Default)]
struct ToolContent {
    last_tool: Option<String>,
    /// A command that Claude Code or its shell runs, or the output of one.
    command: bool,
}
impl<'de> Deserialize<'de> for ToolContent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Tools;
        impl<'de> Visitor<'de> for Tools {
            type Value = ToolContent;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("message content string or content block array")
            }
            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Self::Value, E> {
                Ok(ToolContent {
                    command: ["<command-name>", "<local-command-", "<bash-"]
                        .iter()
                        .any(|tag| text.starts_with(tag)),
                    ..ToolContent::default()
                })
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(ToolContent::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                #[derive(Deserialize)]
                struct Block {
                    #[serde(rename = "type", default)]
                    kind: String,
                    name: Option<String>,
                }
                let mut last_tool = None;
                while let Some(block) = seq.next_element::<Block>()? {
                    if block.kind == "tool_use" {
                        last_tool = block.name.filter(|s| !s.is_empty());
                    }
                }
                Ok(ToolContent {
                    last_tool,
                    ..ToolContent::default()
                })
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let _ = IgnoredAny::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(ToolContent::default())
            }
        }
        deserializer.deserialize_any(Tools)
    }
}

/// An error that ended a turn, and when it was recorded.
#[derive(Clone, Copy)]
struct Failure {
    kind: TurnFailure,
    at: Option<u64>,
}

struct MessageUsage {
    counts: Counts,
    at: Option<u64>,
    order: u64,
    /// Its output was counted under another ID, or before the first read.
    copy: bool,
}
#[derive(Clone, Default, Deserialize)]
struct Counts {
    #[serde(default, rename = "input_tokens")]
    input: Option<u64>,
    #[serde(default, rename = "output_tokens")]
    output: Option<u64>,
    #[serde(default, rename = "cache_read_input_tokens")]
    read: Option<u64>,
    #[serde(default, rename = "cache_creation_input_tokens")]
    write: Option<u64>,
}
impl Counts {
    fn total(&self) -> Option<u64> {
        if self.input.is_none()
            && self.output.is_none()
            && self.read.is_none()
            && self.write.is_none()
        {
            return None;
        }
        Some(
            self.input
                .unwrap_or(0)
                .saturating_add(self.read.unwrap_or(0))
                .saturating_add(self.write.unwrap_or(0))
                .saturating_add(self.output.unwrap_or(0)),
        )
    }
    fn merge(&mut self, other: Self) {
        self.input = self.input.max(other.input);
        self.output = self.output.max(other.output);
        self.read = self.read.max(other.read);
        self.write = self.write.max(other.write);
    }
    fn add(&mut self, other: &Self) {
        fn add(a: Option<u64>, b: Option<u64>) -> Option<u64> {
            match (a, b) {
                (None, None) => None,
                (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
            }
        }
        self.input = add(self.input, other.input);
        self.output = add(self.output, other.output);
        self.read = add(self.read, other.read);
        self.write = add(self.write, other.write);
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JournalRecord {
    #[serde(rename = "type")]
    kind: String,
    key: Option<String>,
    agent_id: Option<String>,
    label: Option<String>,
    timestamp: Option<Scalar>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use tempfile::TempDir;

    const SESSION: &str = "11111111-2222-4333-8444-555555555555";
    /// Tests of byte allowances and header results, not of the deadline: a
    /// loaded machine must not turn the wall-clock limit into a deferral.
    const BYTE_TEST_DEADLINE: Duration = Duration::from_secs(300);
    struct Fixture {
        _tmp: TempDir,
        home: Home,
        process: ProcessInfo,
        project: PathBuf,
        session: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let home = Home {
                label: "synthetic".into(),
                path: tmp.path().join(".claude"),
                origin: crate::model::Origin::Named,
            };
            let project = home.path.join("projects").join("-fixture");
            let session = project.join(SESSION);
            fs::create_dir_all(&session).unwrap();
            fs::write(project.join(format!("{SESSION}.jsonl")), "").unwrap();
            let process = ProcessInfo {
                key: ProcessKey {
                    pid: 55,
                    started: 900,
                },
                parent_pid: None,
                launcher: None,
                executable: PathBuf::from("/tools/claude"),
                args: vec!["--session-id".into(), SESSION.into()],
                cwd: Some(PathBuf::from("/fixture")),
                started_at_ms: 1000,
                start_uncertainty_ms: 0,
                cpu_percent: None,
                rss_bytes: 10,
                suspended: false,
                provider_home: Some(crate::model::ProcessHome::Resolved(home.path.clone())),
            };
            Self {
                _tmp: tmp,
                home,
                process,
                project,
                session,
            }
        }
        fn collect(&self, collector: &mut ClaudeCollector) -> ProviderResult {
            collector.collect(&self.home, std::slice::from_ref(&self.process))
        }
        fn native(&self, id: &str, parent: Option<&str>, start: u64, finished: bool) {
            let dir = self.session.join("subagents");
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join(format!("agent-{id}.meta.json")),
                json!({"parentAgentId":parent,"finished":finished,"agentType":"synthetic"})
                    .to_string(),
            )
            .unwrap();
            fs::write(dir.join(format!("agent-{id}.jsonl")), format!("{}\n", json!({"type":"user","sessionId":SESSION,"agentId":id,"parentAgentId":parent,"timestamp":start,"message":{"content":"synthetic ignored text"}}))).unwrap();
        }
        fn date_metadata(&self, id: &str, seconds: u64) {
            fs::File::options()
                .write(true)
                .open(self.session.join(format!("subagents/agent-{id}.meta.json")))
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
        }
        fn other_writer(&self, session: &str, offset: u32, finished: usize) -> ProcessInfo {
            let dir = self.project.join(session).join("subagents");
            fs::create_dir_all(&dir).unwrap();
            fs::write(self.project.join(format!("{session}.jsonl")), "").unwrap();
            for n in 0..finished {
                fs::write(
                    dir.join(format!("agent-{n:03}.meta.json")),
                    r#"{"finished":true}"#,
                )
                .unwrap();
            }
            let mut other = self.process.clone();
            other.key.pid += offset;
            other.key.started += u64::from(offset);
            other.args[1] = session.into();
            other
        }
        fn workflow(&self, status: &str, journal: &str) -> PathBuf {
            let dir = self.session.join("workflows");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("run-one.json"), json!({"runId":"run-one","status":status,"startTime":1500,"workflowProgress":[{"agentId":"child","state":"running","startedAt":1600}]}).to_string()).unwrap();
            let members = self.session.join("subagents/workflows/run-one");
            fs::create_dir_all(&members).unwrap();
            fs::write(members.join("journal.jsonl"), journal).unwrap();
            fs::write(
                members.join("agent-child.jsonl"),
                format!(
                    "{}\n",
                    json!({"type":"user","sessionId":SESSION,"agentId":"child","timestamp":1600})
                ),
            )
            .unwrap();
            members.join("journal.jsonl")
        }
        fn run_after_result(
            &self,
            name: &str,
            padding: usize,
            members: &[(&str, u64, u64)],
        ) -> PathBuf {
            let mut journal = format!(
                "{LAUNCHED}{}{}",
                started("done"),
                result("done").replace("ignored", &"x".repeat(padding))
            );
            for (id, _, _) in members {
                journal.push_str(&started(id));
            }
            self.unsummarized(name, &journal, members)
        }

        /// A run in the layout Claude Code 2.1.323 keeps while it runs: a
        /// journal and member files under `subagents/workflows/<run>/`, and no
        /// summary. Each member is (agent ID, first record, newest record).
        fn unsummarized(&self, run: &str, journal: &str, members: &[(&str, u64, u64)]) -> PathBuf {
            let dir = self.session.join("subagents/workflows").join(run);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("journal.jsonl"), journal).unwrap();
            for (id, first, last) in members {
                fs::write(
                    dir.join(format!("agent-{id}.meta.json")),
                    json!({"agentType":"synthetic","description":"synthetic","isBuiltIn":true,
                        "model":"opus","requestNonInteractive":true,"requestShape":"foreground",
                        "spawnDepth":1,"workflowPhase":"Synthetic"})
                    .to_string(),
                )
                .unwrap();
                fs::write(
                    dir.join(format!("agent-{id}.jsonl")),
                    format!(
                        "{}\n{}\n",
                        json!({"type":"user","isSidechain":true,"sessionId":SESSION,"agentId":id,
                            "timestamp":first,"message":{"role":"user","content":"synthetic ignored"}}),
                        json!({"type":"assistant","isSidechain":true,"sessionId":SESSION,"agentId":id,
                            "timestamp":last,"message":{"id":format!("msg-{id}"),"model":"claude-opus-5-5",
                            "content":[{"type":"tool_use","name":"Read","input":{}}],
                            "usage":{"input_tokens":100,"cache_read_input_tokens":1000,
                                "cache_creation_input_tokens":200,"output_tokens":50}}})
                    ),
                )
                .unwrap();
            }
            dir.join("journal.jsonl")
        }
    }

    const LAUNCHED: &str = "{\"type\":\"launched\"}\n";
    /// Journal records carry no timestamps (observed 2.1.323).
    fn started(id: &str) -> String {
        format!(
            "{}\n",
            json!({"type":"started","key":format!("v2:{id}"),"agentId":id,
                "label":format!("Synthetic {id}"),"phase":"Synthetic"})
        )
    }
    fn result(id: &str) -> String {
        format!(
            "{}\n",
            json!({"type":"result","key":format!("v2:{id}"),"agentId":id,"result":"ignored","toolsUsed":1})
        )
    }

    #[test]
    fn reused_pid_and_missing_parent_never_create_rows() {
        let mut f = Fixture::new();
        f.process.args.clear();
        fs::create_dir_all(f.home.path.join("sessions")).unwrap();
        fs::write(
            f.home.path.join("sessions/55.json"),
            json!({"pid":55,"procStart":899,"sessionId":SESSION,"cwd":"/fixture"}).to_string(),
        )
        .unwrap();
        f.native("orphan", None, 2000, false);
        assert!(f.collect(&mut ClaudeCollector::new()).agents.is_empty());
        assert!(
            ClaudeCollector::new()
                .collect(&f.home, &[])
                .agents
                .is_empty()
        );
    }

    #[test]
    fn child_rows_have_own_row_ids_the_root_conversation_and_stable_ids() {
        let f = Fixture::new();
        f.native("parent", None, 2000, false);
        f.native("nested", Some("parent"), 2100, false);
        f.workflow(
            "running",
            "{\"type\":\"started\",\"key\":\"one\",\"agentId\":\"child\"}\n",
        );
        let mut collector = ClaudeCollector::new();
        let first = f.collect(&mut collector);
        assert_eq!(first.agents.len(), 4, "{:#?}", first.verdicts);
        let root = first.agents.iter().find(|a| a.child_id.is_none()).unwrap();
        let by_child = |id: &str| {
            first
                .agents
                .iter()
                .find(|a| a.child_id.as_deref() == Some(id))
                .unwrap()
        };
        let (parent, nested, member) = (by_child("parent"), by_child("nested"), by_child("child"));
        let home_id = f.home.id(Provider::Claude);
        assert_eq!(root.kind, RowKind::Session);
        assert_eq!(
            root.conversation,
            Conversation::new(Provider::Claude, home_id.clone(), SESSION)
        );
        assert_eq!(parent.kind, RowKind::Subagent);
        assert_eq!(nested.kind, RowKind::Subagent);
        assert_eq!(member.kind, RowKind::WorkflowAgent);
        assert_eq!(parent.parent_id.as_deref(), Some(root.id.as_str()));
        assert_eq!(nested.parent_id.as_deref(), Some(parent.id.as_str()));
        assert_eq!(member.parent_id.as_deref(), Some(root.id.as_str()));
        let ids: HashSet<_> = first.agents.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids.len(), 4);
        for agent in &first.agents {
            // Children join through the root's conversation, not their own.
            assert_eq!(agent.conversation, root.conversation);
            assert_eq!(agent.home_id, home_id);
            assert_eq!(agent.owner, f.process.key);
            assert!(!agent.id.contains(&*f.home.path.to_string_lossy()));
        }
        let second = f.collect(&mut collector);
        let again: HashSet<_> = second.agents.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(again, ids, "row IDs are stable across collections");
        let schemas = crate::wire::schema_check::Schemas::load();
        for agent in &first.agents {
            let value = serde_json::to_value(agent).unwrap();
            schemas.assert_valid(crate::wire::schema_check::SNAPSHOT, Some("Agent"), &value);
            assert_eq!(value["owner"]["started"], "900");
        }
        for verdict in &first.verdicts {
            let value = serde_json::to_value(verdict).unwrap();
            schemas.assert_valid(crate::wire::schema_check::EXPLAIN, Some("Verdict"), &value);
        }
        // A restarted process is a new row, even for the same conversation.
        let mut restarted = f.process.clone();
        restarted.key.started += 1;
        let result = ClaudeCollector::new().collect(&f.home, &[restarted]);
        let root_again = result.agents.iter().find(|a| a.child_id.is_none()).unwrap();
        assert_eq!(root_again.conversation, root.conversation);
        assert_ne!(root_again.id, root.id);
    }

    #[test]
    fn workflow_runs_that_reuse_agent_ids_keep_their_own_hierarchy() {
        let f = Fixture::new();
        let workflows = f.session.join("workflows");
        fs::create_dir_all(&workflows).unwrap();
        for run in ["run-one", "run-two"] {
            fs::write(
                workflows.join(format!("{run}.json")),
                json!({"runId":run,"status":"running","startTime":1500,"workflowProgress":[
                    {"agentId":"child","state":"running","startedAt":1600},
                    {"agentId":"nested","state":"running","startedAt":1700}]})
                .to_string(),
            )
            .unwrap();
            let members = f.session.join("subagents/workflows").join(run);
            fs::create_dir_all(&members).unwrap();
            // The nested member starts first in the journal: admission order
            // must not decide its parent.
            fs::write(
                members.join("journal.jsonl"),
                "{\"type\":\"started\",\"key\":\"b\",\"agentId\":\"nested\"}\n\
                 {\"type\":\"started\",\"key\":\"a\",\"agentId\":\"child\"}\n",
            )
            .unwrap();
            for (id, parent, at) in [("child", None, 1600), ("nested", Some("child"), 1700)] {
                fs::write(
                    members.join(format!("agent-{id}.jsonl")),
                    format!(
                        "{}\n",
                        json!({"type":"user","sessionId":SESSION,"agentId":id,"parentAgentId":parent,"timestamp":at})
                    ),
                )
                .unwrap();
            }
        }
        // A native subagent that names the repeated ID cannot guess a run.
        f.native("native", Some("child"), 1800, false);
        let result = f.collect(&mut ClaudeCollector::new());
        let members: Vec<_> = result
            .agents
            .iter()
            .filter(|a| a.kind == RowKind::WorkflowAgent)
            .collect();
        assert_eq!(members.len(), 4, "{:#?}", result.verdicts);
        let ids: HashSet<_> = members.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids.len(), 4);
        let root = result.agents.iter().find(|a| a.child_id.is_none()).unwrap();
        for run in ["run-one", "run-two"] {
            let member = |id: &str| {
                members
                    .iter()
                    .find(|a| a.id.ends_with(&format!(":{run}/{id}")))
                    .unwrap_or_else(|| panic!("{run}/{id} missing"))
            };
            let (child, nested) = (member("child"), member("nested"));
            assert_eq!(child.parent_id.as_deref(), Some(root.id.as_str()));
            assert_eq!(
                nested.parent_id.as_deref(),
                Some(child.id.as_str()),
                "{run}"
            );
            assert_eq!(nested.child_id.as_deref(), Some("nested"));
        }
        assert!(
            result
                .agents
                .iter()
                .all(|a| a.child_id.as_deref() != Some("native"))
        );
        assert!(
            result
                .verdicts
                .iter()
                .any(|v| v.status == VerdictStatus::Rejected
                    && v.details.iter().any(|d| d == "child native"))
        );
    }

    #[test]
    fn a_native_subagent_may_name_a_member_of_exactly_one_run() {
        let candidate = |run: Option<&str>, id: &str| Candidate {
            subject: "synthetic",
            key: (run.map(str::to_owned), id.to_owned()),
            parent: None,
            started: 0,
            agent: None,
        };
        let one = [candidate(Some("run-one"), "child")];
        assert_eq!(
            parent_key(&one, &None, "child"),
            Some((Some("run-one".into()), "child".into()))
        );
        let two = [
            candidate(Some("run-one"), "child"),
            candidate(Some("run-two"), "child"),
        ];
        assert_eq!(parent_key(&two, &None, "child"), None);
        // A member never resolves into another run.
        assert_eq!(parent_key(&one, &Some("run-two".into()), "child"), None);
        let native = [
            candidate(None, "child"),
            candidate(Some("run-one"), "child"),
        ];
        assert_eq!(
            parent_key(&native, &Some("run-two".into()), "child"),
            Some((None, "child".into()))
        );
        assert_eq!(
            parent_key(&native, &Some("run-one".into()), "child"),
            Some((Some("run-one".into()), "child".into()))
        );
    }

    #[test]
    fn native_completion_resumed_parent_and_actual_nested_hierarchy() {
        let mut f = Fixture::new();
        f.native("parent", None, 2000, false);
        fs::write(
            f.session.join("subagents/agent-parent.meta.json"),
            "{\"agentType\":\"synthetic\"}",
        )
        .unwrap();
        f.native("nested", Some("parent"), 2100, false);
        f.native("orphan", Some("missing"), 2100, false);
        f.native("finished", None, 2000, true);
        let mut collector = ClaudeCollector::new();
        let result = f.collect(&mut collector);
        assert_eq!(result.agents.len(), 3);
        let parent = result
            .agents
            .iter()
            .find(|a| a.id.ends_with(":parent"))
            .unwrap();
        let nested = result
            .agents
            .iter()
            .find(|a| a.id.ends_with(":nested"))
            .unwrap();
        assert_eq!(nested.parent_id.as_deref(), Some(parent.id.as_str()));
        f.native("parent", None, 2000, true);
        assert_eq!(f.collect(&mut collector).agents.len(), 1);
        f.native("parent", None, 2000, false);
        f.process.key.started += 1;
        f.process.started_at_ms = 3000;
        let result = f.collect(&mut collector);
        assert_eq!(result.agents.len(), 1);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("resumed-run liveness is unknown"))
        );
    }

    #[test]
    fn an_unfinished_native_child_works_while_its_transcript_grows() {
        // Background subagents, as T3 Code starts them, keep `finished`
        // unset while they run and write their transcript as they work.
        let f = Fixture::new();
        let now = now_ms();
        f.native("busy", None, 2000, false);
        f.native("silent", None, 2000, false);
        let busy = f.session.join("subagents/agent-busy.jsonl");
        let mut transcript = fs::read_to_string(&busy).unwrap();
        transcript.push_str(&format!("{}
", json!({"type":"user","sessionId":SESSION,"agentId":"busy","timestamp":now,"message":{"content":"synthetic"}})));
        fs::write(&busy, transcript).unwrap();
        let result = f.collect(&mut ClaudeCollector::new());
        let activity = |id: &str| {
            result
                .agents
                .iter()
                .find(|a| a.child_id.as_deref() == Some(id))
                .map(|a| a.activity)
        };
        assert_eq!(activity("busy"), Some(Activity::Working));
        assert_eq!(activity("silent"), Some(Activity::Unknown));
    }

    #[test]
    fn native_finished_parent_does_not_promote_nested_child() {
        let f = Fixture::new();
        f.native("parent", None, 2000, true);
        f.native("nested", Some("parent"), 2100, false);
        assert_eq!(f.collect(&mut ClaudeCollector::new()).agents.len(), 1);
    }

    #[test]
    fn version_named_native_cli_uses_the_shared_classifier() {
        let mut f = Fixture::new();
        f.process.executable =
            PathBuf::from("/home/synthetic/.local/share/claude/versions/2.1.322");
        let result = f.collect(&mut ClaudeCollector::new());
        assert_eq!(result.agents.len(), 1);
        assert_eq!(result.agents[0].liveness, crate::model::Liveness::Confirmed);
    }

    #[test]
    fn suspended_workflow_is_reported_without_inventing_working_children() {
        let mut f = Fixture::new();
        f.process.suspended = true;
        f.workflow(
            "running",
            "{\"type\":\"started\",\"key\":\"one\",\"agentId\":\"child\"}\n",
        );
        let result = f.collect(&mut ClaudeCollector::new());
        assert_eq!(result.agents.len(), 2);
        assert!(
            result
                .agents
                .iter()
                .all(|a| a.activity == Activity::Suspended)
        );
        assert_eq!(
            result
                .agents
                .iter()
                .filter(|a| a.liveness == crate::model::Liveness::Confirmed)
                .count(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn fifo_and_symlink_sources_are_rejected_without_opening() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("blocked.json");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid temporary path and ordinary user-only FIFO permissions.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(open_regular(&fifo).is_err());
        let regular = tmp.path().join("regular.json");
        fs::write(&regular, "{}").unwrap();
        let link = tmp.path().join("link.json");
        std::os::unix::fs::symlink(&regular, &link).unwrap();
        assert!(open_regular(&link).is_err());
    }

    #[test]
    fn workflow_exact_key_pair_and_terminal_summary_override() {
        let f = Fixture::new();
        let started = "{\"type\":\"started\",\"key\":\"one\",\"agentId\":\"child\"}\n";
        let mut collector = ClaudeCollector::new();
        f.workflow("running", started);
        assert_eq!(f.collect(&mut collector).agents.len(), 2);
        f.workflow("running", &format!("{started}{{\"type\":\"result\",\"key\":\"other\",\"agentId\":\"child\",\"result\":{{\"ignored\":true}}}}\n"));
        assert_eq!(f.collect(&mut collector).agents.len(), 2);
        f.workflow(
            "running",
            &format!("{started}{{\"type\":\"result\",\"key\":\"one\",\"agentId\":\"child\"}}\n"),
        );
        assert_eq!(f.collect(&mut collector).agents.len(), 1);
        for status in ["completed", "killed", "failed"] {
            f.workflow(status, started);
            assert_eq!(f.collect(&mut collector).agents.len(), 1);
        }
    }

    #[test]
    fn workflow_progress_phase_items_do_not_hide_running_members() {
        let f = Fixture::new();
        f.workflow(
            "running",
            "{\"type\":\"launched\"}
{\"type\":\"started\",\"key\":\"v2:one\",\"agentId\":\"child\",\"label\":\"Synthetic member\"}
",
        );
        fs::write(
            f.session.join("workflows/run-one.json"),
            json!({"runId":"run-one","status":"running","startTime":1500,"defaultModel":"claude-haiku-5-5",
                "workflowProgress":[
                    {"type":"workflow_phase","index":0,"title":"Synthetic phase"},
                    {"type":"workflow_agent","index":1,"agentId":"child","state":"running","startedAt":1600,"model":"claude-opus-5-5"}
                ]})
            .to_string(),
        )
        .unwrap();
        let result = f.collect(&mut ClaudeCollector::new());
        assert_eq!(result.agents.len(), 2, "{:#?}", result.verdicts);
        let member = result
            .agents
            .iter()
            .find(|a| a.parent_id.is_some())
            .unwrap();
        assert_eq!(member.name, "Synthetic member");
        assert_eq!(member.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(member.usage.context_capacity, Some(1_000_000));
        assert!(
            result
                .verdicts
                .iter()
                .any(|v| v.subject == "workflow member" && v.status == VerdictStatus::Shown)
        );
    }

    #[test]
    fn unchanged_terminal_history_is_not_reread_and_rewrites_are() {
        let f = Fixture::new();
        let started = "{\"type\":\"started\",\"key\":\"one\",\"agentId\":\"child\"}
";
        let summary = f.session.join("workflows/run-one.json");
        let mut collector = ClaudeCollector::new();
        f.workflow("completed", started);
        assert_eq!(f.collect(&mut collector).agents.len(), 1);
        assert!(matches!(
            collector.parsed.get(&summary),
            Some((_, Parsed::Terminal, _))
        ));
        // Same length and mtime: the cached terminal state is used without a
        // read, so even unreadable bytes are not parsed.
        let modified = fs::metadata(&summary).unwrap().modified().unwrap();
        let len = fs::metadata(&summary).unwrap().len() as usize;
        fs::write(&summary, "x".repeat(len)).unwrap();
        fs::File::options()
            .write(true)
            .open(&summary)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let result = f.collect(&mut collector);
        assert_eq!(result.agents.len(), 1);
        assert!(
            result
                .verdicts
                .iter()
                .any(|v| v.subject == "workflow runs" && v.reason.starts_with("1 terminal"))
        );
        assert!(
            !result
                .verdicts
                .iter()
                .any(|v| v.reason.contains("invalid JSON"))
        );
        // A resumed run rewrites the summary and is read again.
        f.workflow("running", started);
        assert_eq!(f.collect(&mut collector).agents.len(), 2);
        assert!(matches!(
            collector.parsed.get(&summary),
            Some((_, Parsed::Summary(_), _))
        ));
    }

    #[test]
    fn workflow_unknown_partial_and_old_incarnation_have_no_live_claims() {
        let mut f = Fixture::new();
        let mut collector = ClaudeCollector::new();
        let started = "{\"type\":\"started\",\"key\":\"one\",\"agentId\":\"child\"}\n";
        for journal in [
            format!("{started}{{\"type\":\"result\""),
            format!("{started}{{\"type\":\"unknown\"}}\n"),
            format!("{started}not-json\n"),
        ] {
            f.workflow("running", &journal);
            let result = f.collect(&mut collector);
            assert_eq!(result.agents.len(), 1);
            assert!(!result.diagnostics.is_empty());
        }
        f.workflow("running", started);
        f.process.started_at_ms = 3000;
        assert_eq!(f.collect(&mut collector).agents.len(), 1);
    }

    #[test]
    fn running_run_without_a_summary_shows_its_member_under_the_session() {
        // Observed on Claude Code 2.1.323: a running run has only a journal
        // (`launched`, `started`) and member files. The summary is written
        // when the run ends, so the summary rule alone never showed it.
        let f = Fixture::new();
        let now = now_ms();
        f.unsummarized(
            "wf_live-001",
            &format!("{LAUNCHED}{}", started("child")),
            &[("child", 1600, now)],
        );
        let result = f.collect(&mut ClaudeCollector::new());
        assert_eq!(result.agents.len(), 2, "{:#?}", result.verdicts);
        let root = result
            .agents
            .iter()
            .find(|a| a.parent_id.is_none())
            .unwrap();
        let member = result
            .agents
            .iter()
            .find(|a| a.parent_id.is_some())
            .unwrap();
        assert_eq!(member.kind, RowKind::WorkflowAgent);
        assert_eq!(member.parent_id.as_deref(), Some(root.id.as_str()));
        assert_eq!(member.conversation, root.conversation);
        assert_eq!(member.child_id.as_deref(), Some("child"));
        assert!(member.id.ends_with(":wf_live-001/child"), "{}", member.id);
        assert_eq!(member.name, "Synthetic child");
        assert_eq!(member.evidence, UNSUMMARIZED_EVIDENCE);
        assert_eq!(member.liveness, crate::model::Liveness::Reported);
        assert_eq!(member.activity, Activity::Working);
        assert_eq!(member.started_at_ms, Some(1600));
        // Model and context come from the member transcript, as for native
        // children.
        assert_eq!(member.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(member.usage.context_tokens, Some(1350));
        assert_eq!(member.usage.context_capacity, Some(1_000_000));
        assert_eq!(member.last_tool.as_deref(), Some("Read"));
        let shown = result
            .verdicts
            .iter()
            .find(|v| v.subject == "workflow member" && v.status == VerdictStatus::Shown)
            .unwrap();
        assert_eq!(shown.reason, UNSUMMARIZED_EVIDENCE);
        assert_eq!(shown.row_id.as_deref(), Some(member.id.as_str()));
        assert!(shown.details.iter().any(|d| d.contains("no summary yet")));
    }

    #[test]
    fn unsummarized_run_stops_showing_when_it_completes_or_is_killed() {
        let f = Fixture::new();
        let now = now_ms();
        let open = format!("{LAUNCHED}{}{}", started("one"), started("two"));
        let journal = f.unsummarized(
            "wf_multi-001",
            &open,
            &[("one", 1600, now), ("two", 1700, now)],
        );
        let mut collector = ClaudeCollector::new();
        assert_eq!(f.collect(&mut collector).agents.len(), 3);
        // A member's result ends that member only.
        fs::write(&journal, format!("{open}{}", result("one"))).unwrap();
        let result_one = f.collect(&mut collector);
        assert_eq!(result_one.agents.len(), 2);
        assert!(
            result_one
                .agents
                .iter()
                .any(|a| a.child_id.as_deref() == Some("two"))
        );
        // All results but no summary yet (the instant before Claude Code
        // writes it, or between agents): no live members.
        fs::write(
            &journal,
            format!("{open}{}{}", result("one"), result("two")),
        )
        .unwrap();
        let settled = f.collect(&mut collector);
        assert_eq!(settled.agents.len(), 1);
        assert!(settled.verdicts.iter().any(|v| {
            v.subject == "workflow runs"
                && v.reason
                    .starts_with("1 workflow runs without a summary have no started member")
        }));
        // A completed summary, and a killed one that leaves unmatched starts
        // and members in state `progress` (both observed), end the run.
        fs::write(&journal, &open).unwrap();
        let summaries = f.session.join("workflows");
        fs::create_dir_all(&summaries).unwrap();
        for status in ["completed", "killed", "failed"] {
            fs::write(
                summaries.join("wf_multi-001.json"),
                json!({"runId":"wf_multi-001","status":status,"startTime":1500,"workflowProgress":[
                    {"type":"workflow_agent","agentId":"one","state":"done"},
                    {"type":"workflow_agent","agentId":"two","state":"progress"}]})
                .to_string(),
            )
            .unwrap();
            let ended = f.collect(&mut collector);
            assert_eq!(ended.agents.len(), 1, "{status}");
            assert!(
                !ended
                    .verdicts
                    .iter()
                    .any(|v| v.details.iter().any(|d| d.contains("no summary"))),
                "{status}"
            );
        }
    }

    #[test]
    fn unsummarized_runs_of_an_earlier_incarnation_are_not_resurrected() {
        let mut f = Fixture::new();
        let now = now_ms();
        // A member that started before the live parent process (observed:
        // runs abandoned when an earlier process exited, never summarized).
        f.unsummarized(
            "wf_old-001",
            &format!("{LAUNCHED}{}", started("old")),
            &[("old", 500, 900)],
        );
        f.unsummarized(
            "wf_live-001",
            &format!("{LAUNCHED}{}", started("live")),
            &[("live", 1600, now)],
        );
        let mut collector = ClaudeCollector::new();
        let result = f.collect(&mut collector);
        assert_eq!(result.agents.len(), 2, "{:#?}", result.verdicts);
        assert!(
            result
                .agents
                .iter()
                .all(|a| a.child_id.as_deref() != Some("old"))
        );
        assert!(
            result
                .verdicts
                .iter()
                .any(|v| v.status == VerdictStatus::Rejected
                    && v.subject == "workflow member"
                    && v.reason.contains("earlier process incarnation")
                    && v.details.iter().any(|d| d.contains("wf_old-001/old")))
        );
        // The session resumed in a new process: neither run comes back.
        f.process.key.started += 1;
        f.process.started_at_ms = 3000;
        let resumed = f.collect(&mut collector);
        assert_eq!(resumed.agents.len(), 1, "{:#?}", resumed.verdicts);
        // Journals last written before the live process started are history
        // and are not read at all: these bytes would be invalid.
        let journal = f
            .session
            .join("subagents/workflows/wf_old-001/journal.jsonl");
        fs::write(&journal, "not-json\n").unwrap();
        f.process.started_at_ms = now_ms() + 600_000;
        let skipped = f.collect(&mut collector);
        assert_eq!(skipped.agents.len(), 1);
        assert!(skipped.verdicts.iter().any(|v| {
            v.subject == "workflow runs"
                && v.status == VerdictStatus::Rejected
                && v.reason
                    .starts_with("2 workflow runs without a summary were last written before")
        }));
        assert!(
            !skipped
                .diagnostics
                .iter()
                .any(|d| d.message.contains("journal JSON/schema is invalid"))
        );
    }

    #[test]
    fn same_second_restart_never_adopts_the_previous_process_members() {
        // The previous process started children 100 and 50 ms before its
        // replacement was created, in the same wall-clock second. sysinfo
        // exposes only that second, which admitted them.
        let second = 1_794_000_000_000;
        let created = second + 900;
        let boot_s = 1_793_990_000;
        let windows = crate::platform::filetime_window_ms(
            crate::platform::FILETIME_UNIX_EPOCH + created * 10_000 + 5_000,
        )
        .unwrap();
        let linux = crate::platform::start_ticks_window_ms(
            (created / 1_000 - boot_s) * 100 + 90,
            boot_s,
            100,
        )
        .unwrap();
        assert_eq!(windows.0, created);
        assert_eq!(linux.0, created);
        let now = now_ms();
        for (platform, (earliest, latest)) in [("windows", windows), ("linux", linux)] {
            let mut f = Fixture::new();
            f.process.started_at_ms = earliest;
            f.process.start_uncertainty_ms = latest - earliest;
            f.unsummarized(
                "wf_prev-001",
                &format!("{LAUNCHED}{}", started("prev")),
                &[("prev", second + 800, now)],
            );
            f.native("prev-native", None, second + 850, false);
            f.unsummarized(
                "wf_next-001",
                &format!("{LAUNCHED}{}", started("next")),
                &[("next", latest + 50, now)],
            );
            // Inside the interval that holds the creation instant: the same
            // millisecond on Windows, about a second on Linux.
            f.unsummarized(
                "wf_edge-001",
                &format!("{LAUNCHED}{}", started("edge")),
                &[("edge", earliest, now)],
            );
            let result = f.collect(&mut ClaudeCollector::new());
            let children: Vec<_> = result
                .agents
                .iter()
                .filter_map(|a| a.child_id.as_deref())
                .collect();
            assert_eq!(children, ["next"], "{platform}: {:#?}", result.verdicts);
            let verdict = |status: VerdictStatus, member: &str| {
                result
                    .verdicts
                    .iter()
                    .any(|v| v.status == status && v.details.iter().any(|d| d.contains(member)))
            };
            assert!(
                verdict(VerdictStatus::Rejected, "wf_prev-001/prev"),
                "{platform}"
            );
            assert!(
                verdict(VerdictStatus::Unknown, "child prev-native"),
                "{platform}"
            );
            assert!(
                result
                    .verdicts
                    .iter()
                    .any(|v| v.status == VerdictStatus::Unknown
                        && v.reason == START_UNCERTAIN
                        && v.details.iter().any(|d| d.contains("wf_edge-001/edge"))),
                "{platform}"
            );
        }
    }

    #[test]
    fn running_run_past_the_directory_entry_limit_is_found_and_kept() {
        // More run directories than one cycle may list. The running run sorts
        // last (NTFS lists by name), so a listing cut at the same place every
        // cycle never reached it.
        let f = Fixture::new();
        let summaries = f.session.join("workflows");
        fs::create_dir_all(&summaries).unwrap();
        for n in 0..MAX_ENTRIES + 100 {
            let run = format!("wf_done-{n:04}");
            fs::create_dir_all(f.session.join("subagents/workflows").join(&run)).unwrap();
            fs::write(
                summaries.join(format!("{run}.json")),
                json!({"runId":run,"status":"completed","startTime":1500}).to_string(),
            )
            .unwrap();
        }
        f.unsummarized(
            "wf_zzz-live",
            &format!("{LAUNCHED}{}", started("live")),
            &[("live", 1600, now_ms())],
        );
        let shown = |result: &ProviderResult| {
            result
                .agents
                .iter()
                .any(|a| a.child_id.as_deref() == Some("live"))
        };
        let mut collector = ClaudeCollector::new();
        let first = f.collect(&mut collector);
        assert!(first.verdicts.iter().any(|v| v.subject == "workflow runs"
            && v.status == VerdictStatus::Unknown
            && v.reason.starts_with("workflow run discovery is partial")));
        // A one-shot snapshot says it is not a complete census.
        assert!(
            first
                .diagnostics
                .iter()
                .any(|d| d.message.starts_with("workflow run discovery is partial"))
        );
        let mut found = shown(&first);
        for _ in 0..2 {
            if found {
                break;
            }
            found = shown(&f.collect(&mut collector));
        }
        assert!(
            found,
            "the cursor reaches every run directory within a bounded number of cycles"
        );
        // Once found it is rechecked every cycle, whatever the window lists.
        for _ in 0..4 {
            let result = f.collect(&mut collector);
            assert!(shown(&result), "{:#?}", result.verdicts);
        }
        // Ending the run releases it.
        let journal = f
            .session
            .join("subagents/workflows/wf_zzz-live/journal.jsonl");
        fs::write(
            &journal,
            format!("{LAUNCHED}{}{}", started("live"), result("live")),
        )
        .unwrap();
        assert!(!shown(&f.collect(&mut collector)));
    }

    #[test]
    fn cold_discovery_tries_recent_children_but_checks_their_start() {
        let f = Fixture::new();
        let dir = f.session.join("subagents");
        for n in 0..300 {
            let id = format!("done-{n:03}");
            f.native(&id, None, 1500, true);
            f.date_metadata(&id, 1_700_000_000);
        }
        for (id, start, modified) in [
            ("z-old", 1600, 1_700_000_000),
            ("z-recent", 1900, 1_700_000_060),
            ("z-stale", 500, 1_700_000_120),
        ] {
            f.native(id, None, start, false);
            if id == "z-recent" {
                fs::write(
                    dir.join("agent-z-recent.meta.json"),
                    json!({"finished":false, "description":"x".repeat(3000)}).to_string(),
                )
                .unwrap();
            }
            f.date_metadata(id, modified);
        }
        let mut collector = ClaudeCollector::new();
        for pass in 1..=4 {
            let result = f.collect(&mut collector);
            let visible = |id: &str| {
                result
                    .agents
                    .iter()
                    .any(|a| a.child_id.as_deref() == Some(id))
            };
            assert!(visible("z-recent"), "missing recent child on pass {pass}");
            assert!(
                !visible("z-stale"),
                "the newest file describes a previous run"
            );
            if pass == 1 {
                assert!(result.verdicts.iter().any(|v| {
                    v.status == VerdictStatus::Unknown
                        && v.reason.contains("started before the live parent")
                        && v.details.iter().any(|d| d == "child z-stale")
                }));
                let deferred: Vec<_> = result
                    .verdicts
                    .iter()
                    .filter(|v| v.reason.contains(NOT_READ_FILES))
                    .collect();
                assert_eq!(deferred.len(), 1);
                assert_eq!(deferred[0].status, VerdictStatus::Unknown);
                assert!(deferred[0].reason.starts_with("175 native child records"));
            }
            if pass == 4 {
                assert!(
                    visible("z-old"),
                    "later passes still reach old, current children"
                );
            }
        }
    }

    #[test]
    fn a_newer_child_can_still_read_its_whole_metadata() {
        let f = Fixture::new();
        let dir = f.session.join("subagents");
        let same = 1_700_000_000;
        for n in 0..=MAX_FILES {
            let id = format!("k{n:03}");
            f.native(&id, None, 2000, n != 100);
            if n == 100 {
                fs::write(
                    dir.join("agent-k100.meta.json"),
                    json!({"finished":false, "description":"x".repeat(3900)}).to_string(),
                )
                .unwrap();
            }
            f.date_metadata(&id, same);
        }
        for time in [same, same + 1] {
            f.date_metadata("k100", time);
            let result = f.collect(&mut ClaudeCollector::new());
            assert!(
                result
                    .agents
                    .iter()
                    .any(|a| a.child_id.as_deref() == Some("k100"))
            );
        }
    }

    #[test]
    fn finished_siblings_take_no_share_of_a_live_childs_transcript_or_journal() {
        let f = Fixture::new();
        let same = 1_700_000_000;
        let now = 1_700_000_000_000;
        for i in 0..MAX_FILES {
            let id = format!("k{i:04}");
            f.native(&id, None, now - 20_000, !(1..=7).contains(&i));
            f.date_metadata(&id, same);
        }
        // The two newest records need much more than an equal share.
        // Both fit comfortably after the seven short transcripts.
        f.native("k0100x", None, now - 20 * 60_000, false);
        f.date_metadata("k0100x", same + 2);
        let path = f.session.join("subagents/agent-k0100x.jsonl");
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(
            file,
            "{}",
            json!({"type":"user","sessionId":SESSION,"agentId":"k0100x","timestamp":now-1000,
                "message":{"content":"x".repeat(63_000)}})
        )
        .unwrap();
        drop(file);
        // A running summary needs its journal through the last unmatched
        // start, even with a large result from an earlier member.
        let done = result("done").replace("ignored", &"x".repeat(88_000));
        f.workflow(
            "running",
            &format!("{LAUNCHED}{}{done}{}", started("done"), started("child")),
        );
        fs::File::options()
            .write(true)
            .open(f.session.join("workflows/run-one.json"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(same + 1))
            .unwrap();
        let result = ClaudeCollector::new().collect_with(&f.home, &[f.process], &[], now);
        assert_eq!(result.agents.len(), 10);
        assert!(
            result
                .verdicts
                .iter()
                .any(|v| v.reason.starts_with("119 finished native"))
        );
        let child = result
            .agents
            .iter()
            .find(|a| a.child_id.as_deref() == Some("k0100x"))
            .unwrap();
        assert_eq!(child.last_activity_ms, Some(now - 1000));
        assert_eq!(child.activity, Activity::Working);
        assert!(
            result
                .agents
                .iter()
                .any(|a| a.kind == RowKind::WorkflowAgent)
        );
    }

    #[test]
    fn one_workflow_cannot_spend_anothers_share_on_its_members() {
        let now = 1_700_000_000_000;
        let old = now - 20 * 60_000;
        // A small journal opens eight large logs, a larger one four small
        // logs. Four runs of the same size need to share their samples too.
        let uneven = [(100, 8, true), (88_000, 4, false)];
        let even = [(6_000, 4, true); 4];
        for runs in [uneven.as_slice(), even.as_slice()] {
            let f = Fixture::new();
            let mut expected = 0;
            for (i, &(padding, count, large)) in runs.iter().enumerate() {
                let name = format!("run-{i}");
                let ids: Vec<_> = (0..count).map(|j| format!("m{i}-{j}")).collect();
                let members: Vec<_> = ids.iter().map(|id| (id.as_str(), old, old)).collect();
                let journal = f.run_after_result(&name, padding, &members);
                for id in ids {
                    let path = journal.parent().unwrap().join(format!("agent-{id}.jsonl"));
                    if large {
                        append(&path, &filler(old, 60_000));
                        append(&path, &filler(old, 56_000));
                    }
                    append(&path, &filler(now - 1000, if large { 4000 } else { 1000 }));
                    expected += 1;
                }
            }
            let result = ClaudeCollector::new().collect_with(&f.home, &[f.process], &[], now);
            let children = result
                .agents
                .iter()
                .filter(|a| a.kind == RowKind::WorkflowAgent);
            assert_eq!(children.clone().count(), expected);
            for child in children {
                assert_eq!(child.last_activity_ms, Some(now - 1000), "{}", child.id);
                assert_eq!(child.activity, Activity::Working, "{}", child.id);
            }
        }
    }

    #[test]
    fn completed_members_do_not_take_a_share_of_the_remaining_logs() {
        let now = 1_700_000_000_000;
        let old = now - 20 * 60_000;
        let f = Fixture::new();
        // The summary already says which starts no longer need a log.
        let ids: Vec<_> = (0..109).map(|i| format!("g{i:03}")).collect();
        let members: Vec<_> = ids.iter().map(|id| (id.as_str(), old, old)).collect();
        let path = f.run_after_result("run-sum", 100, &members);
        let dir = f.session.join("workflows");
        fs::create_dir_all(&dir).unwrap();
        let mut progress = Vec::new();
        for (i, id) in ids.iter().enumerate() {
            let log = path.parent().unwrap().join(format!("agent-{id}.jsonl"));
            let state = if i < 9 {
                append(&log, &filler(now - 1000, 50_000));
                "running"
            } else {
                append(&log, &filler(old, 60_000));
                "completed"
            };
            progress.push(json!({"agentId":id,"startedAt":old,"state":state}));
        }
        let summary = json!({"runId":"run-sum","status":"running","startTime":old,"workflowProgress":progress});
        fs::write(dir.join("run-sum.json"), summary.to_string()).unwrap();
        let result = ClaudeCollector::new().collect_with(&f.home, &[f.process], &[], now);
        let members = result
            .agents
            .iter()
            .filter(|a| a.kind == RowKind::WorkflowAgent);
        assert_eq!(members.clone().count(), 9);
        for agent in members {
            assert_eq!(agent.last_activity_ms, Some(now - 1000), "{}", agent.id);
        }
    }

    #[test]
    fn newly_opened_logs_get_their_turn_alongside_cached_logs() {
        let f = Fixture::new();
        let now = 1_700_000_000_000;
        let old = now - 20 * 60_000;
        // The two journals and eight logs fit across two passes. On the
        // second pass some logs have no cursor and some need only a recheck.
        for run in ["run-a", "run-b"] {
            let ids: Vec<_> = (0..4).map(|i| format!("{run}-{i}")).collect();
            let members: Vec<_> = ids.iter().map(|id| (id.as_str(), old, old)).collect();
            let journal = f.run_after_result(run, 210_000, &members);
            for id in ids {
                let path = journal.parent().unwrap().join(format!("agent-{id}.jsonl"));
                append(&path, &filler(old, 59_000));
                append(&path, &filler(now - 1000, 1000));
            }
        }
        let mut collector = ClaudeCollector::new();
        collector.collect_with(&f.home, std::slice::from_ref(&f.process), &[], now);
        let result = collector.collect_with(&f.home, &[f.process], &[], now + 1000);
        let members = result
            .agents
            .iter()
            .filter(|a| a.kind == RowKind::WorkflowAgent);
        assert_eq!(members.clone().count(), 8);
        for agent in members {
            assert_eq!(agent.last_activity_ms, Some(now - 1000));
            assert_eq!(agent.activity, Activity::Working);
        }
    }

    fn four_finished_results(bytes: usize) -> String {
        let mut journal = String::new();
        for id in ["a", "b", "c", "d"] {
            journal.push_str(&started(id));
            journal.push_str(&result(id).replace("ignored", &"x".repeat(bytes)));
        }
        journal
    }

    #[test]
    fn finished_workflows_leave_room_for_the_active_transcripts() {
        let now = 1_700_000_000_000;
        let old = now - 20 * 60_000;
        // Either journal fits. Spending the full allowance on both would
        // leave current work unread, even after an earlier quiet scan.
        let results = four_finished_results(58_750);
        for (size, warm) in [(4000, false), (20_000, false), (20_000, true)] {
            let f = Fixture::new();
            let logs = (0..8)
                .map(|i| {
                    let id = format!("k{i:04}");
                    f.native(&id, None, old, false);
                    f.session.join(format!("subagents/agent-{id}.jsonl"))
                })
                .collect::<Vec<_>>();
            let journals = ["run-a", "run-b"].map(|run| f.unsummarized(run, LAUNCHED, &[]));
            let mut collector = ClaudeCollector::new();
            let procs = &[f.process];
            if warm {
                collector.collect_with(&f.home, procs, &[], now - 5000);
            }
            for journal in journals {
                append(&journal, &results);
            }
            for log in logs {
                append(&log, &filler(now - 1000, size));
            }
            let result = collector.collect_with(&f.home, procs, &[], now);
            let children = result.agents.iter().filter(|a| a.child_id.is_some());
            assert_eq!(children.clone().count(), 8);
            for child in children {
                assert_eq!(
                    child.last_activity_ms,
                    Some(now - 1000),
                    "{size} warm={warm}"
                );
                assert_eq!(child.activity, Activity::Working);
            }
        }
    }

    /// Either two workflow journals or eight shorter transcripts leave only a
    /// small part of the ordinary read allowance for the last, long transcript.
    fn busy_log(now: u64, workflows: bool) -> (Fixture, PathBuf) {
        let old = now - 20 * 60_000;
        let f = Fixture::new();
        if workflows {
            let journal = format!("{LAUNCHED}{}", four_finished_results(60_000));
            for run in ["run-a", "run-b"] {
                f.unsummarized(run, &journal, &[]);
            }
        } else {
            for i in 0..8 {
                let id = format!("k{i:04}");
                f.native(&id, None, old, false);
                let path = f.session.join(format!("subagents/agent-{id}.jsonl"));
                append(&path, &filler(now - 1000, 59_035));
            }
        }
        f.native("k0008", None, old, false);
        let log = f.session.join("subagents/agent-k0008.jsonl");
        append(&log, &filler(old, 60_000));
        append(&log, &filler(old, 56_000));
        (f, log)
    }

    fn last_child(f: &Fixture, collector: &mut ClaudeCollector, at: u64) -> Agent {
        collector
            .collect_with(&f.home, std::slice::from_ref(&f.process), &[], at)
            .agents
            .into_iter()
            .find(|a| a.child_id.as_deref() == Some("k0008"))
            .expect("last child")
    }

    #[test]
    fn a_busy_first_scan_still_finds_the_childs_last_tool_before_an_undated_attachment() {
        let now = 1_700_000_000_000;
        for (workflows, attachment) in [(true, 0), (true, 160), (false, 0), (false, 1200)] {
            let (f, log) = busy_log(now, workflows);
            append(&log, &tool_call("call", now - 1000, "Read"));
            if attachment > 0 {
                let note =
                    json!({"type":"attachment","attachment":{"content":"x".repeat(attachment)}});
                append(&log, &format!("{note}\n"));
            }
            let mut collector = ClaudeCollector::new();
            for at in [now, now + 1000] {
                let child = last_child(&f, &mut collector, at);
                assert_eq!(child.last_activity_ms, Some(now - 1000));
                assert_eq!(child.activity, Activity::Working);
                assert_eq!(child.last_tool.as_deref(), Some("Read"));
            }
        }
    }

    #[test]
    fn a_busy_first_scan_keeps_a_partial_tool_and_the_call_before_a_partial_attachment() {
        let now = 1_700_000_000_000;
        let mut write: serde_json::Value =
            serde_json::from_str(&tool_call("call", now - 1000, "Write")).unwrap();
        write["message"]["content"][0]["input"] = json!({"comment":"x".repeat(4096)});
        let attachment = json!({"type":"attachment","attachment":{"content":"x".repeat(4096)}});
        let read = format!("{}{attachment}\n", tool_call("call", now - 1000, "Read"));
        for (record, split, tool) in [
            (format!("{write}\n"), 3000, "Write"),
            (read.clone(), read.len() - 1, "Read"),
        ] {
            for workflows in [false, true] {
                let (f, log) = busy_log(now, workflows);
                let mut collector = ClaudeCollector::new();
                append(&log, &record[..split]);
                let _ = last_child(&f, &mut collector, now);
                append(&log, &record[split..]);
                for at in [now + 1000, now + 2000] {
                    let child = last_child(&f, &mut collector, at);
                    assert_eq!(child.last_activity_ms, Some(now - 1000));
                    assert_eq!(child.activity, Activity::Working);
                    assert_eq!(child.last_tool.as_deref(), Some(tool));
                    assert_eq!(child.usage.output_since_start, Some(0));
                }
            }
        }
    }

    #[test]
    fn a_busy_first_scan_only_counts_growth_of_an_existing_call() {
        let now = 1_700_000_000_000;
        for workflows in [false, true] {
            for repeat in [now - 1000, now] {
                let (f, log) = busy_log(now, workflows);
                let mut collector = ClaudeCollector::new();
                let mut at = now;
                for (id, stamp, output, expected) in [
                    ("call", now - 1000, 10, 0),
                    ("call", repeat, 10, 0),
                    ("call", repeat, 25, 15),
                    ("call", repeat, 25, 15),
                    ("new", now + 3000, 10, 25),
                ] {
                    let mut msg: serde_json::Value =
                        serde_json::from_str(&tool_call(id, stamp, "Read")).unwrap();
                    msg["message"]["usage"]["output_tokens"] = json!(output);
                    append(&log, &format!("{msg}\n"));
                    let child = last_child(&f, &mut collector, at);
                    assert_eq!(child.usage.output_since_start, Some(expected), "at {at}");
                    at += 1000;
                }
            }
        }
    }

    #[test]
    fn full_records_and_tail_samples_fit_together_on_the_first_scan() {
        let now = 1_700_000_000_000;
        let old = now - 20 * 60_000;
        // Eight tail samples and one shorter file read in full fit together.
        // So do four tails, a large journal and its member's whole file.
        for (native, members, padding, finished, second_run) in [
            (9, 0, 0, 0, false),
            (0, 9, 0, 0, false),
            // The smaller journal opens nine members. It needs the
            // spare bytes left by a run with just one short member.
            (0, 9, 0, 0, true),
            (8, 1, 0, 0, false),
            (4, 1, 192_000, 0, false),
            // The workflow and 50 large metadata records need two batches.
            (0, 4, 0, 50, false),
        ] {
            let f = Fixture::new();
            let dir = f.session.join("subagents");
            if members > 0 {
                let ids: Vec<_> = (0..members).map(|i| format!("k{i:04}")).collect();
                let entries: Vec<_> = ids.iter().map(|id| (id.as_str(), old, old)).collect();
                f.run_after_result("run-one", padding, &entries);
            }
            if second_run {
                f.run_after_result("run-two", 6_000, &[("short", old, now - 1000)]);
            }
            for i in 0..finished {
                fs::write(
                    dir.join(format!("agent-z{i:04}.meta.json")),
                    json!({"finished":true,"padding":"z".repeat(5000)}).to_string(),
                )
                .unwrap();
            }
            for i in 0..native + members {
                let id = format!("k{i:04}");
                let path = if i < members {
                    dir.join("workflows/run-one")
                } else {
                    f.native(&id, None, old, false);
                    dir.clone()
                };
                let path = path.join(format!("agent-{id}.jsonl"));
                append(&path, &filler(old, 60_000));
                if i > 0 {
                    append(&path, &filler(old, 56_000));
                }
                append(&path, &filler(now - 1000, 3000));
            }
            let result = ClaudeCollector::new().collect_with(&f.home, &[f.process], &[], now);
            let children = result.agents.iter().filter(|a| a.child_id.is_some());
            let expected = native + members + usize::from(second_run);
            assert_eq!(children.clone().count(), expected);
            for child in children {
                assert_eq!(
                    child.last_activity_ms,
                    Some(now - 1000),
                    "{native} + {members}"
                );
                assert_eq!(child.activity, Activity::Working);
            }
        }
    }

    #[test]
    fn opening_native_tails_leave_room_for_the_journal_and_its_members() {
        let now = 1_700_000_000_000;
        let old = now - 20 * 60_000;
        // The journal may be larger than the space left by full tail
        // samples. Even a small journal can open many member transcripts.
        for (writers, native, padding, members, summarized, pass) in [
            (1, 8, 88_000, 16, false, 1),
            (1, 8, 88_000, 16, true, 1),
            (2, 4, 10_000, 3, false, 1),
            (1, 8, 240_000, 3, false, 2),
        ] {
            let f = Fixture::new();
            let mut procs = vec![f.process.clone()];
            if writers == 2 {
                procs.push(f.other_writer("00000000-2222-4333-8444-555555555555", 1, 0));
            }
            for i in 0..native {
                let id = format!("n{i}");
                f.native(&id, None, old, false);
                let path = f.session.join(format!("subagents/agent-{id}.jsonl"));
                append(&path, &filler(old, 60_000));
                append(&path, &filler(old, 56_000));
                append(&path, &filler(now - 1000, 4000));
            }
            let ids: Vec<_> = (0..members).map(|i| format!("m{i}")).collect();
            let entries: Vec<_> = ids.iter().map(|id| (id.as_str(), old, old)).collect();
            let path = f.run_after_result("run-one", padding, &entries);
            if summarized {
                let dir = f.session.join("workflows");
                fs::create_dir_all(&dir).unwrap();
                fs::write(
                    dir.join("run-one.json"),
                    json!({"runId":"run-one","status":"running","startTime":old}).to_string(),
                )
                .unwrap();
            }
            for id in ids {
                let log = path.parent().unwrap().join(format!("agent-{id}.jsonl"));
                if members == 3 {
                    append(&log, &filler(old, 19_000));
                }
                append(&log, &filler(now - 1000, 1000));
            }
            let mut collector = ClaudeCollector::new();
            if pass == 2 {
                collector.collect_with(&f.home, &procs, &[], now);
            }
            let result = collector.collect_with(&f.home, &procs, &[], now + (pass - 1) * 1000);
            let fresh = result
                .agents
                .iter()
                .filter(|a| a.child_id.is_some() && a.last_activity_ms == Some(now - 1000))
                .count();
            assert_eq!(
                fresh,
                native + members,
                "{writers} writers, {padding} padding"
            );
        }
    }

    #[test]
    fn medium_records_fit_once_the_small_siblings_return_their_spare_bytes() {
        let f = Fixture::new();
        let now = 1_700_000_000_000;
        let old = now - 20 * 60_000;
        // There is room for both medium transcripts, even the one
        // after the large ones, but not for all of their siblings.
        for i in 0..19 {
            let id = format!("k{i:04}");
            f.native(&id, None, old, false);
            let path = f.session.join(format!("subagents/agent-{id}.jsonl"));
            let bytes = match i {
                1 | 10 => 44_000,
                11.. => 100,
                _ => 55_000,
            };
            append(&path, &filler(now - 1000, bytes));
        }
        let result = ClaudeCollector::new().collect_with(&f.home, &[f.process], &[], now);
        for id in ["k0001", "k0010"] {
            let medium = result
                .agents
                .iter()
                .find(|a| a.child_id.as_deref() == Some(id))
                .unwrap();
            assert_eq!(medium.last_activity_ms, Some(now - 1000), "{id}");
        }
    }

    #[test]
    fn finishing_short_logs_leaves_a_sample_for_the_last_child() {
        // Finishing all eight short transcripts would leave the last
        // child just 65 bytes or none at all.
        for (first, other) in [(59_058, 59_058), (59_067, 59_066)] {
            let f = Fixture::new();
            let now = 1_700_000_000_000;
            let old = now - 20 * 60_000;
            for i in 0..9 {
                let id = format!("k{i:04}");
                f.native(&id, None, old, false);
                let path = f.session.join(format!("subagents/agent-{id}.jsonl"));
                if i < 8 {
                    append(
                        &path,
                        &filler(now - 1000, if i == 0 { first } else { other }),
                    );
                } else {
                    append(&path, &filler(old, 60_000));
                    append(&path, &filler(old, 56_000));
                    append(&path, &filler(now - 1000, 640));
                    let note = json!({"type":"attachment","attachment":{"content":"x".repeat(75)}});
                    append(&path, &format!("{note}\n"));
                }
            }
            let result = ClaudeCollector::new().collect_with(&f.home, &[f.process], &[], now);
            let last = result
                .agents
                .iter()
                .find(|a| a.child_id.as_deref() == Some("k0008"))
                .unwrap();
            assert_eq!(last.last_activity_ms, Some(now - 1000));
            assert_eq!(last.activity, Activity::Working);
        }
    }

    #[test]
    fn a_journal_too_long_to_finish_yields_to_one_that_fits() {
        let f = Fixture::new();
        let now = 1_700_000_000_000;
        let old = now - 20 * 60_000;
        // A journal can never take a tail sample. Two exceed the per-file
        // limit, but the smaller one can finish on the first scan.
        for (run, id, padding) in [
            ("run-a", "small", 190_000),
            ("run-b", "large", 300_000),
            ("run-c", "larger", 300_000),
        ] {
            f.run_after_result(run, padding, &[(id, old, now - 1000)]);
        }
        let mut collector = ClaudeCollector::new();
        let result = collector.collect_with(&f.home, std::slice::from_ref(&f.process), &[], now);
        let small = result
            .agents
            .iter()
            .find(|a| a.child_id.as_deref() == Some("small"))
            .unwrap();
        assert_eq!(small.last_activity_ms, Some(now - 1000));
        assert_eq!(small.activity, Activity::Working);
        let result = collector.collect_with(&f.home, &[f.process], &[], now + 1000);
        assert_eq!(
            result
                .agents
                .iter()
                .filter(|a| a.kind == RowKind::WorkflowAgent)
                .count(),
            3
        );
    }

    #[test]
    fn busy_children_share_the_first_pass_with_later_metadata() {
        let now = 1_700_000_000_000;
        for (writers, total, active, padding, records, size) in [
            // Long logs compete with the metadata of the last child.
            (2, 13, &[0, 5, 9][..], 12_000, 30, 4_000),
            // Two records fit together if the next large metadata read waits.
            (4, 4, &[1][..], 20_000, 1, 16_000),
            // The one remaining metadata read costs less than half the batch.
            (1, 35, &[1][..], 12_000, 1, 45_000),
        ] {
            let f = Fixture::new();
            // The busy session is the first writer on this pass.
            let mut processes = vec![f.process.clone()];
            for i in 1..writers {
                let prefix = if i == 1 { 0 } else { i };
                let key = format!("{prefix}0000000-2222-4333-8444-555555555555");
                processes.push(f.other_writer(&key, i, 0));
            }
            let dir = f.session.join("subagents");
            for i in 0..total {
                let id = format!("k{i:04}");
                let finished = !active.contains(&i);
                f.native(&id, None, now - 20 * 60_000, finished);
                fs::write(
                    dir.join(format!("agent-{id}.meta.json")),
                    json!({"finished":finished,"padding":"x".repeat(padding)}).to_string(),
                )
                .unwrap();
                if !finished {
                    let mut file = fs::OpenOptions::new()
                        .append(true)
                        .open(dir.join(format!("agent-{id}.jsonl")))
                        .unwrap();
                    let line = json!({"type":"user","sessionId":SESSION,"agentId":id,
                        "timestamp":now-1000,"message":{"content":"x".repeat(size)}});
                    for _ in 0..records {
                        writeln!(file, "{line}").unwrap();
                    }
                }
            }
            let result = ClaudeCollector::new().collect_with(&f.home, &processes, &[], now);
            let children: Vec<_> = result
                .agents
                .iter()
                .filter(|a| a.child_id.is_some())
                .collect();
            assert_eq!(children.len(), active.len());
            for child in children {
                assert_eq!(child.last_activity_ms, Some(now - 1000));
                assert_eq!(child.activity, Activity::Working);
            }
        }
    }

    #[test]
    fn a_changed_child_keeps_its_read_when_another_writer_is_busy() {
        let f = Fixture::new();
        f.native("current", None, 2000, false);
        let mut collector = ClaudeCollector::new();
        let first = f.collect(&mut collector);
        assert_eq!(first.agents.len(), 2);
        let path = f.session.join("subagents/agent-current.meta.json");
        fs::write(path, r#"{"finished":false,"description":"Updated"}"#).unwrap();
        let busy = f.other_writer("01000000-2222-4333-8444-555555555555", 1, MAX_FILES);
        let result = collector.collect(&f.home, &[f.process, busy]);
        assert!(result.agents.iter().any(|a| a.name == "Updated"));
    }

    #[test]
    fn newer_metadata_that_keeps_changing_cannot_starve_older_children() {
        let f = Fixture::new();
        let dir = f.session.join("subagents");
        f.native("z-old", None, 2000, false);
        f.date_metadata("z-old", 1_700_000_000);
        let mut collector = ClaudeCollector::new();
        for pass in 1..=2 {
            for n in 0..MAX_FILES {
                let id = format!("k{n:03}");
                fs::write(
                    dir.join(format!("agent-{id}.meta.json")),
                    r#"{"finished":true}"#,
                )
                .unwrap();
                f.date_metadata(&id, 1_700_000_000 + 10 * pass);
            }
            let result = f.collect(&mut collector);
            let visible = result
                .agents
                .iter()
                .any(|a| a.child_id.as_deref() == Some("z-old"));
            assert_eq!(visible, pass == 2);
        }
    }

    #[test]
    fn a_writer_without_children_reserves_no_metadata_reads() {
        let f = Fixture::new();
        for n in 0..MAX_FILES {
            let id = format!("k{n:03}");
            f.native(&id, None, 2000, n != 21);
            f.date_metadata(&id, 1_700_000_005);
        }
        // The current child is the oldest. All the files fit in one pass.
        f.date_metadata("k021", 1_700_000_000);
        let idle = f.other_writer("00000000-2222-4333-8444-555555555555", 1, 0);
        let mut processes = vec![f.process.clone(), idle];
        let visible = |result: &ProviderResult| {
            result
                .agents
                .iter()
                .any(|a| a.child_id.as_deref() == Some("k021"))
        };
        let result = ClaudeCollector::new().collect(&f.home, &processes);
        assert!(visible(&result));
        assert!(
            !result
                .verdicts
                .iter()
                .any(|v| v.reason.contains(NOT_READ_FILES))
        );
        // Two busy writers now have 64 reads each. The new one goes first.
        // With 50 more recent siblings, the current child still fits.
        processes.push(f.other_writer("01000000-2222-4333-8444-555555555555", 2, MAX_FILES));
        for n in 51..MAX_FILES {
            f.date_metadata(&format!("k{n:03}"), 1_699_999_995);
        }
        assert!(visible(
            &ClaudeCollector::new().collect(&f.home, &processes)
        ));
    }

    #[test]
    fn child_metadata_reads_leave_room_for_other_sessions() {
        let f = Fixture::new();
        f.native("current", None, 2000, false);
        // This conversation is scanned first on the cold pass. It could
        // spend the whole metadata allowance on terminal children.
        let busy = f.other_writer("22222222-2222-4333-8444-555555555555", 1, MAX_FILES);
        let mut collector = ClaudeCollector::new();
        let result = collector.collect(&f.home, &[f.process.clone(), busy]);
        assert!(
            result
                .agents
                .iter()
                .any(|a| a.child_id.as_deref() == Some("current"))
        );
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("metadata file limit"))
        );
    }

    #[test]
    fn native_history_cannot_starve_workflow_discovery() {
        // Even counting just the metadata files, native children alone
        // exceed the whole entry allowance. Workflows still need a turn.
        let f = Fixture::new();
        for n in 0..MAX_ENTRIES {
            f.native(&format!("done{n:03}"), None, 1500, true);
        }
        // Sorts after every finished child (NTFS lists by name).
        f.native("zzzlive", None, 1700, false);
        let summaries = f.session.join("workflows");
        fs::create_dir_all(&summaries).unwrap();
        for n in 0..50 {
            let run = format!("wf_done-{n:03}");
            fs::create_dir_all(f.session.join("subagents/workflows").join(&run)).unwrap();
            fs::write(
                summaries.join(format!("{run}.json")),
                json!({"runId":run,"status":"completed","startTime":1500}).to_string(),
            )
            .unwrap();
        }
        f.unsummarized(
            "wf_zzz-live",
            &format!("{LAUNCHED}{}", started("member")),
            &[("member", 1600, now_ms())],
        );
        let shown = |result: &ProviderResult, id: &str| {
            result
                .agents
                .iter()
                .any(|a| a.child_id.as_deref() == Some(id))
        };
        let mut collector = ClaudeCollector::new();
        let first = f.collect(&mut collector);
        assert!(
            shown(&first, "member"),
            "workflow discovery keeps its share: {:#?}",
            first.verdicts
        );
        assert!(first.diagnostics.iter().any(|d| {
            d.message
                .starts_with("native subagent discovery is partial")
        }));
        let mut native_found = shown(&first, "zzzlive");
        for _ in 0..4 {
            if native_found {
                break;
            }
            native_found = shown(&f.collect(&mut collector), "zzzlive");
        }
        assert!(native_found, "the native cursor reaches every child");
        for _ in 0..4 {
            let result = f.collect(&mut collector);
            assert!(shown(&result, "member") && shown(&result, "zzzlive"));
        }
    }

    #[test]
    fn large_journal_results_do_not_hide_running_members() {
        // Observed: a running multi-agent run's journal held an 88 KiB
        // `result` line for a finished member. Over the 64 KiB transcript
        // record limit it made the whole journal invalid, hiding the run's
        // running members.
        let f = Fixture::new();
        let big = json!({"type":"result","key":"v2:done","agentId":"done",
            "result":{"summary":"x".repeat(100 * 1024)},"toolsUsed":3});
        f.unsummarized(
            "wf_big-001",
            &format!("{LAUNCHED}{}{big}\n{}", started("done"), started("live")),
            &[("done", 1600, 1700), ("live", 1800, now_ms())],
        );
        let result = f.collect(&mut ClaudeCollector::new());
        let children: Vec<_> = result
            .agents
            .iter()
            .filter_map(|a| a.child_id.as_deref())
            .collect();
        assert_eq!(children, ["live"], "{:#?}", result.verdicts);
        assert!(
            !result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("oversized stream record"))
        );
        // A record over the journal limit still makes the journal unusable.
        let huge = json!({"type":"result","key":"v2:done","agentId":"done",
            "result":"x".repeat(MAX_LINE)});
        f.unsummarized(
            "wf_big-001",
            &format!("{LAUNCHED}{}{huge}\n{}", started("done"), started("live")),
            &[],
        );
        let mut collector = ClaudeCollector::new();
        let mut last = f.collect(&mut collector);
        for _ in 0..8 {
            last = f.collect(&mut collector);
        }
        assert_eq!(last.agents.len(), 1, "{:#?}", last.verdicts);
    }

    #[test]
    fn large_unchanged_child_metadata_cannot_starve_new_children() {
        // Eight unfinished children with 60,000-byte metadata. Rereading
        // seven tracked ones every cycle would use enough of the child budget
        // that the eighth never fits. Unchanged metadata costs no bytes.
        let f = Fixture::new();
        let ids: Vec<String> = (0..8).map(|n| format!("big{n}")).collect();
        for id in &ids {
            f.native(id, None, 2000, false);
            fs::write(
                f.session.join(format!("subagents/agent-{id}.meta.json")),
                json!({"agentType":"synthetic","padding":"x".repeat(60_000)}).to_string(),
            )
            .unwrap();
        }
        let shown = |r: &ProviderResult| {
            ids.iter()
                .filter(|id| r.agents.iter().any(|a| a.child_id.as_deref() == Some(id)))
                .count()
        };
        let mut collector = ClaudeCollector::new();
        let first = f.collect(&mut collector);
        assert!(
            first
                .verdicts
                .iter()
                .any(|v| v.reason.contains(NOT_READ_BUDGET)),
            "the first cycle cannot read all eight"
        );
        // Seven fit in one pass if unused transcript bytes go back to discovery.
        assert_eq!(shown(&first), 7);
        let mut all_at = None;
        for cycle in 2..=4 {
            if shown(&f.collect(&mut collector)) == 8 {
                all_at = Some(cycle);
                break;
            }
        }
        assert!(all_at.is_some(), "every child is read within a few cycles");
        for _ in 0..4 {
            let result = f.collect(&mut collector);
            assert_eq!(shown(&result), 8, "{:#?}", result.verdicts);
            assert!(
                !result
                    .verdicts
                    .iter()
                    .any(|v| v.reason.contains(NOT_READ_BUDGET))
            );
        }
    }

    #[test]
    fn busy_native_transcripts_cannot_starve_workflow_journals() {
        // Eight active native children append 60 KB each per cycle, more
        // than the whole child budget. A running run's 100 KiB journal must
        // still be read: each kind may use at most half when it goes first.
        let f = Fixture::new();
        let ids: Vec<String> = (0..8).map(|n| format!("busy{n}")).collect();
        for id in &ids {
            f.native(id, None, 2000, false);
        }
        let big = json!({"type":"result","key":"v2:done","agentId":"done",
            "result":{"summary":"x".repeat(100 * 1024)},"toolsUsed":3});
        f.unsummarized(
            "wf_live-001",
            &format!("{LAUNCHED}{}{big}\n{}", started("done"), started("live")),
            &[("done", 1600, 1700), ("live", 1800, now_ms())],
        );
        let append = |cycle: u64| {
            for id in &ids {
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(f.session.join(format!("subagents/agent-{id}.jsonl")))
                    .unwrap();
                writeln!(
                    file,
                    "{}",
                    json!({"type":"user","timestamp":3000 + cycle,"message":{"content":"x".repeat(60_000)}})
                )
                .unwrap();
            }
        };
        let mut collector = ClaudeCollector::new();
        let mut found = false;
        for cycle in 0..4 {
            append(cycle);
            let result = f.collect(&mut collector);
            if result
                .agents
                .iter()
                .any(|a| a.child_id.as_deref() == Some("live"))
            {
                found = true;
                break;
            }
        }
        assert!(found, "the workflow journal gets its share of the bytes");
    }

    #[test]
    fn listing_resumes_from_a_snapshot_without_replaying_the_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("children");
        fs::create_dir_all(&dir).unwrap();
        for n in 0..100 {
            fs::write(dir.join(format!("f{n:03}")), "").unwrap();
        }
        let mut collector = ClaudeCollector::new();
        let mut out = ProviderResult::default();
        // The shared allowance is spent: each cycle selects the floor of 16.
        let spent = || Budget {
            remaining: 0,
            entries: MAX_ENTRIES,
            files_left: MAX_FILES,
        };
        let list = |collector: &mut ClaudeCollector, path: &Path, out: &mut ProviderResult| {
            let directory = collector.listing(path, run_name, out);
            collector.window(directory, 0, &mut spent(), out)
        };
        let (first, complete) = list(&mut collector, &dir, &mut out);
        assert_eq!(first.len(), MIN_LISTING_STEP);
        assert!(!complete);
        assert_eq!(collector.traversed, 100);
        let mut seen = first;
        for _ in 0..6 {
            seen.extend(list(&mut collector, &dir, &mut out).0);
        }
        assert_eq!(
            collector.traversed, 100,
            "resuming never re-reads the directory"
        );
        let expected: Vec<PathBuf> = (0..100).map(|n| dir.join(format!("f{n:03}"))).collect();
        assert_eq!(
            seen, expected,
            "one pass selects every entry once, in order"
        );
        // The next pass starts from a fresh snapshot.
        list(&mut collector, &dir, &mut out);
        assert_eq!(collector.traversed, 200);
        // A full snapshot must fit the per-cycle traversal limit; otherwise
        // the previous snapshot serves and a new directory waits.
        collector.traversed = MAX_TRAVERSE - MAX_LISTING + 1;
        let (window, _) = list(&mut collector, &dir, &mut out);
        assert_eq!(window.len(), MIN_LISTING_STEP);
        let other = tmp.path().join("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("x"), "").unwrap();
        let (waiting, complete) = list(&mut collector, &other, &mut out);
        assert!(waiting.is_empty() && !complete);
        assert_eq!(collector.traversed, MAX_TRAVERSE - MAX_LISTING + 1);
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.message.contains("per-cycle traversal limit"))
        );
        collector.traversed = 0;
        let (later, complete) = list(&mut collector, &other, &mut out);
        assert_eq!(later.len(), 1);
        assert!(complete);
    }

    #[test]
    fn streams_kept_from_earlier_cycles_cannot_lock_out_new_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("new.jsonl");
        fs::write(&path, "").unwrap();
        let mut collector = ClaudeCollector::new();
        for n in 0..MAX_FILES {
            let mut stream = Stream::new(StreamKind::Transcript);
            stream.generation = 1;
            collector
                .streams
                .insert(tmp.path().join(format!("old{n}.jsonl")), stream);
        }
        let mut out = ProviderResult::default();
        let mut budget = Budget::default();
        // A stream not yet used this cycle makes room.
        collector.scan(&path, StreamKind::Transcript, 2, &mut budget, &mut out);
        assert!(collector.streams.contains_key(&path));
        assert_eq!(collector.streams.len(), MAX_FILES);
        // Once every stream was used this cycle, the next path is read
        // without keeping a stream.
        for stream in collector.streams.values_mut() {
            stream.generation = 2;
        }
        let late = tmp.path().join("late.jsonl");
        fs::write(
            &late,
            format!(
                "{}
",
                json!({"type":"user","timestamp":1})
            ),
        )
        .unwrap();
        let data = collector.scan(&late, StreamKind::Transcript, 2, &mut budget, &mut out);
        assert_eq!(data.last_at, Some(1));
        assert!(!collector.streams.contains_key(&late));
        assert_eq!(collector.streams.len(), MAX_FILES);
    }

    #[test]
    fn journals_cannot_take_every_stream_slot_from_members() {
        // 130 running runs: one journal and one member each, more than the
        // 128 stream slots. Runs are units (journal, then members), and a
        // file that finds no slot is read without keeping a stream.
        let f = Fixture::new();
        let now = now_ms();
        let runs: Vec<String> = (0..130).map(|n| format!("wf_run-{n:03}")).collect();
        for run in &runs {
            let id = format!("m{}", &run[7..]);
            f.unsummarized(
                run,
                &format!("{LAUNCHED}{}", started(&id)),
                &[(&id, 1600, now)],
            );
        }
        let mut seen = HashSet::new();
        let mut collector = ClaudeCollector::new();
        let mut cycles = 0;
        while seen.len() < runs.len() && cycles < 4 {
            let result = f.collect(&mut collector);
            seen.extend(
                result
                    .agents
                    .iter()
                    .filter(|a| a.kind == RowKind::WorkflowAgent)
                    .filter_map(|a| a.child_id.clone()),
            );
            cycles += 1;
        }
        assert_eq!(seen.len(), runs.len(), "after {cycles} cycles");
    }

    #[test]
    fn stream_slots_rotate_across_roots_and_kinds() {
        // Two roots whose children together need far more than 128 stream
        // slots: 70 running workflow runs (journal and member each) in one,
        // 100 running native children in the other. A root or kind that could
        // not be served goes first next cycle, so every child is reached.
        let f = Fixture::new();
        let now = now_ms();
        for n in 0..70 {
            let id = format!("m{n:03}");
            f.unsummarized(
                &format!("wf_run-{n:03}"),
                &format!("{LAUNCHED}{}", started(&id)),
                &[(&id, 1600, now)],
            );
        }
        const SECOND: &str = "22222222-2222-4333-8444-555555555555";
        fs::write(f.project.join(format!("{SECOND}.jsonl")), "").unwrap();
        let native = f.project.join(SECOND).join("subagents");
        fs::create_dir_all(&native).unwrap();
        for n in 0..100 {
            let id = format!("n{n:03}");
            fs::write(
                native.join(format!("agent-{id}.meta.json")),
                json!({"agentType":"synthetic"}).to_string(),
            )
            .unwrap();
            fs::write(
                native.join(format!("agent-{id}.jsonl")),
                format!(
                    "{}\n",
                    json!({"type":"user","sessionId":SECOND,"agentId":id,"timestamp":2000})
                ),
            )
            .unwrap();
        }
        let mut second = f.process.clone();
        second.key.pid += 1;
        second.key.started += 1;
        second.args[1] = SECOND.into();
        let mut collector = ClaudeCollector::new();
        let mut seen = HashSet::new();
        let mut cycles = 0;
        while seen.len() < 170 && cycles < 8 {
            let result = collector.collect(&f.home, &[f.process.clone(), second.clone()]);
            seen.extend(result.agents.iter().filter_map(|a| a.child_id.clone()));
            cycles += 1;
        }
        assert_eq!(seen.len(), 170, "after {cycles} cycles");
    }

    #[test]
    fn evicted_journals_keep_their_progress_across_roots() {
        // 10 roots, 2 running runs each, 8 members per run, static 100 KiB
        // journals. Each journal needs several cycles of its share, and with
        // 190 streams wanted per cycle its stream is evicted between reads.
        // Dropping the journal's offset with the stream left members hidden
        // for good; parked progress lets every member show.
        let f = Fixture::new();
        let now = now_ms();
        let mut processes = Vec::new();
        for r in 0..10u32 {
            let session = format!("{:08x}-2222-4333-8444-555555555555", 0x30 + r);
            fs::write(f.project.join(format!("{session}.jsonl")), "").unwrap();
            for run in 0..2 {
                let dir = f
                    .project
                    .join(&session)
                    .join(format!("subagents/workflows/wf_r{r}-{run}"));
                fs::create_dir_all(&dir).unwrap();
                let mut journal = String::from(LAUNCHED);
                for m in 0..8 {
                    let id = format!("m{r}x{run}x{m}");
                    journal.push_str(&format!(
                        "{}\n",
                        json!({"type":"started","key":format!("v2:{id}"),"agentId":id,
                            "label":"x".repeat(12_900),"phase":"Synthetic"})
                    ));
                    fs::write(
                        dir.join(format!("agent-{id}.jsonl")),
                        format!(
                            "{}\n{}\n",
                            json!({"type":"user","sessionId":session,"agentId":id,"timestamp":1600}),
                            json!({"type":"user","sessionId":session,"agentId":id,"timestamp":now})
                        ),
                    )
                    .unwrap();
                }
                assert!(journal.len() > 100 * 1024);
                fs::write(dir.join("journal.jsonl"), journal).unwrap();
            }
            let mut process = f.process.clone();
            process.key.pid = 100 + r;
            process.key.started = 2000 + u64::from(r);
            process.args = vec!["--session-id".into(), session];
            processes.push(process);
        }
        let mut collector = ClaudeCollector::new();
        let mut seen = HashSet::new();
        let mut cycles = 0;
        // Stated bound: every member within 30 cycles.
        while seen.len() < 160 && cycles < 30 {
            let result = collector.collect(&f.home, &processes);
            seen.extend(
                result
                    .agents
                    .iter()
                    .filter(|a| a.kind == RowKind::WorkflowAgent)
                    .filter_map(|a| a.child_id.clone()),
            );
            cycles += 1;
        }
        assert_eq!(seen.len(), 160, "after {cycles} cycles");
    }

    #[test]
    fn large_journal_records_complete_across_evictions() {
        // The observed live case: an 88 KiB `result` line for a finished
        // member, here in every run of 10 roots with 2 runs and 8 busy
        // members each. A run's share per cycle is far below 88 KiB, and
        // stream pressure evicts journals between reads. Discarding the
        // partly read record at every eviction kept the journals unread.
        let f = Fixture::new();
        let mut processes = Vec::new();
        let mut transcripts = Vec::new();
        for r in 0..10u32 {
            let session = format!("{:08x}-2222-4333-8444-555555555555", 0x50 + r);
            fs::write(f.project.join(format!("{session}.jsonl")), "").unwrap();
            for run in 0..2 {
                let dir = f
                    .project
                    .join(&session)
                    .join(format!("subagents/workflows/wf_r{r}-{run}"));
                fs::create_dir_all(&dir).unwrap();
                let big = json!({"type":"result","key":"v2:done","agentId":"done",
                    "result":{"summary":"x".repeat(88 * 1024)},"toolsUsed":3});
                let mut journal = format!("{LAUNCHED}{}{big}\n", started("done"));
                for m in 0..8 {
                    let id = format!("m{r}x{run}x{m}");
                    journal.push_str(&started(&id));
                    let transcript = dir.join(format!("agent-{id}.jsonl"));
                    fs::write(
                        &transcript,
                        format!(
                            "{}\n",
                            json!({"type":"user","sessionId":session,"agentId":id,"timestamp":1600})
                        ),
                    )
                    .unwrap();
                    transcripts.push(transcript);
                }
                fs::write(dir.join("journal.jsonl"), journal).unwrap();
            }
            let mut process = f.process.clone();
            process.key.pid = 200 + r;
            process.key.started = 3000 + u64::from(r);
            process.args = vec!["--session-id".into(), session];
            processes.push(process);
        }
        let mut collector = ClaudeCollector::new();
        let mut seen = HashSet::new();
        let mut cycles = 0;
        // Stated bound: every member within 40 cycles.
        while seen.len() < 160 && cycles < 40 {
            // Members are busy: half of the transcripts grow each cycle, in
            // turn, so every one changes every other cycle.
            for transcript in transcripts.iter().skip(cycles % 2).step_by(2) {
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(transcript)
                    .unwrap();
                writeln!(
                    file,
                    "{}",
                    json!({"type":"user","timestamp":now_ms(),"message":{"content":"x".repeat(200)}})
                )
                .unwrap();
            }
            let result = collector.collect(&f.home, &processes);
            seen.extend(
                result
                    .agents
                    .iter()
                    .filter(|a| a.kind == RowKind::WorkflowAgent)
                    .filter_map(|a| a.child_id.clone()),
            );
            cycles += 1;
        }
        assert_eq!(seen.len(), 160, "after {cycles} cycles");
    }

    /// A member transcript observed once, then evicted: returns the collector
    /// with the header result and last observation kept.
    fn observed_then_evicted(path: &Path, first: &str) -> ClaudeCollector {
        fs::write(
            path,
            format!(
                "{}\n{first}",
                json!({"type":"user","sessionId":SESSION,"agentId":"child","timestamp":1500})
            ),
        )
        .unwrap();
        let mut collector = ClaudeCollector::new();
        let mut out = ProviderResult::default();
        collector.scan(
            path,
            StreamKind::Transcript,
            1,
            &mut Budget::default(),
            &mut out,
        );
        collector.streams.remove(path);
        collector
    }

    fn append(path: &Path, text: &str) {
        fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    /// A share too small to read the burst in order, so the recent sample
    /// skips history.
    fn small_share() -> Budget {
        Budget {
            remaining: 64 * 1024,
            entries: 0,
            files_left: MAX_FILES,
        }
    }

    #[test]
    fn an_evicted_member_recovers_a_compaction_behind_a_burst() {
        // The member's context was observed, its stream evicted, and then a
        // compaction boundary followed by 96 KiB of attachments was written.
        // The carried context must not stay displayed as current.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("agent-child.jsonl");
        let mut collector = observed_then_evicted(&path, &assistant("first", 100));
        append(&path, &boundary(3000, 777));
        append(&path, &filler(3100, 96 * 1024));
        let mut out = ProviderResult::default();
        let data = collector.scan(
            &path,
            StreamKind::Transcript,
            2,
            &mut small_share(),
            &mut out,
        );
        assert!(data.history_omitted, "the recent sample skipped history");
        assert_eq!(data.usage.context_tokens, Some(777));
        assert!(data.usage.context_source.unwrap().contains("compact"));
        // Deferred recovery leaves context unknown, never the old value.
        let mut collector = observed_then_evicted(&path, &assistant("first", 100));
        append(&path, &boundary(3000, 777));
        append(&path, &filler(3100, 96 * 1024));
        collector.startup = history_budget(0);
        let deferred = collector.scan(
            &path,
            StreamKind::Transcript,
            2,
            &mut small_share(),
            &mut out,
        );
        assert_eq!(deferred.usage.context_tokens, None);
        collector.startup = StartupBudget::default();
        let recovered = collector.scan(
            &path,
            StreamKind::Transcript,
            3,
            &mut small_share(),
            &mut out,
        );
        assert_eq!(recovered.usage.context_tokens, Some(777));
    }

    #[test]
    fn a_large_gap_starts_fresh_and_recovers_context_and_model() {
        // Observed with no assistant call yet, evicted, then a call and a
        // 96 KiB burst: more than one in-order read, so the stream starts
        // fresh and finds both behind its recent sample.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("agent-child.jsonl");
        let mut collector = observed_then_evicted(&path, &filler(1600, 60 * 1024));
        append(&path, &assistant("later", 300));
        append(&path, &filler(3100, 96 * 1024));
        let mut out = ProviderResult::default();
        let data = collector.scan(
            &path,
            StreamKind::Transcript,
            2,
            &mut small_share(),
            &mut out,
        );
        assert!(data.history_omitted);
        assert_eq!(data.usage.context_tokens, Some(380));
        assert_eq!(data.model.as_deref(), Some("synthetic-model"));
    }

    #[test]
    fn an_evicted_transcript_that_fits_one_read_is_read_whole_without_searching() {
        // Observed without context or model, evicted, then a call is
        // appended. The whole file fits one in-order read, so the new stream
        // reads the call itself: no search at all.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("agent-child.jsonl");
        let mut collector = observed_then_evicted(&path, &filler(1600, 60 * 1024));
        append(&path, &assistant("later", 300));
        collector.startup = StartupBudget::default();
        let mut out = ProviderResult::default();
        let data = collector.scan(
            &path,
            StreamKind::Transcript,
            2,
            &mut small_share(),
            &mut out,
        );
        assert_eq!(data.usage.context_tokens, Some(380));
        assert_eq!(data.model.as_deref(), Some("synthetic-model"));
        assert_eq!(collector.startup.bytes_read(), 0, "nothing searched");
    }

    #[test]
    fn consecutive_deferrals_never_show_the_old_context_or_model() {
        // A large gap whose recovery is deferred twice: context and model stay
        // unknown, never the previous observation's. The new history changes
        // the model, and recovery then shows the new one.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("agent-child.jsonl");
        let old_call = format!(
            "{}
",
            json!({"type":"assistant","timestamp":1800,"message":{"id":"old","model":"claude-opus-5-5",
                "content":[],"usage":{"input_tokens":1,"output_tokens":1}}})
        );
        let mut collector = observed_then_evicted(&path, &old_call);
        append(&path, &assistant("later", 300));
        append(&path, &filler(3100, 96 * 1024));
        let mut out = ProviderResult::default();
        for generation in [2, 3] {
            collector.startup = history_budget(0);
            let deferred = collector.scan(
                &path,
                StreamKind::Transcript,
                generation,
                &mut small_share(),
                &mut out,
            );
            assert_eq!(deferred.usage.context_tokens, None, "cycle {generation}");
            assert_eq!(deferred.model, None, "cycle {generation}");
        }
        collector.startup = StartupBudget::default();
        let recovered = collector.scan(
            &path,
            StreamKind::Transcript,
            4,
            &mut small_share(),
            &mut out,
        );
        assert_eq!(recovered.usage.context_tokens, Some(380));
        assert_eq!(recovered.model.as_deref(), Some("synthetic-model"));
    }

    /// A call record whose context is `input + 1`; ids of 4 characters and
    /// 3-digit inputs keep records of equal length.
    fn sized_call(id: &str, input: u64, at: u64) -> String {
        format!(
            "{}\n",
            json!({"type":"assistant","timestamp":at,"message":{"id":id,"model":"synthetic-model",
                "content":[],"usage":{"input_tokens":input,"output_tokens":1}}})
        )
    }

    fn header_line() -> String {
        format!(
            "{}\n",
            json!({"type":"user","sessionId":SESSION,"agentId":"child","timestamp":1500})
        )
    }

    #[test]
    fn a_transcript_rewritten_while_evicted_is_read_fresh() {
        // The member was observed (context 101), its stream evicted, and the
        // file then truncated and rewritten in place. The old readings must
        // never come back, whatever the new length.
        let rewrites = [
            (
                "equal length",
                sized_call("bbbb", 200, 2001),
                Some(201),
                false,
            ),
            (
                "equal length, old mtime",
                sized_call("bbbb", 200, 2001),
                Some(201),
                true,
            ),
            (
                "longer",
                format!(
                    "{}{}",
                    sized_call("cccc", 300, 2002),
                    sized_call("dddd", 400, 2003)
                ),
                Some(401),
                false,
            ),
            ("shorter", String::new(), None, false),
        ];
        for (case, body, context, keep_mtime) in rewrites {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("agent-child.jsonl");
            let mut collector = observed_then_evicted(&path, &sized_call("aaaa", 100, 2000));
            let observed = fs::metadata(&path).unwrap().modified().unwrap();
            fs::write(&path, format!("{}{body}", header_line())).unwrap();
            if keep_mtime {
                // Same length and mtime: only the bytes before the resume
                // point show the rewrite.
                fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(observed)
                    .unwrap();
            }
            let mut out = ProviderResult::default();
            let data = collector.scan(
                &path,
                StreamKind::Transcript,
                2,
                &mut Budget::default(),
                &mut out,
            );
            assert_eq!(data.usage.context_tokens, context, "{case}");
        }
    }

    fn history_budget(bytes: usize) -> StartupBudget {
        let mut budget = roomy_startup();
        budget.history.remaining = bytes;
        budget
    }

    impl StartupBudget {
        fn bytes_read(&self) -> usize {
            (STARTUP_BYTES - self.headers.remaining) + (STARTUP_BYTES - self.history.remaining)
        }
    }

    /// A pass in which the home's allowance is spent, so the stream skips to
    /// the end of a burst, and the next, which searches what it skipped.
    fn skip(stream: &mut Stream, path: &Path) {
        for mut startup in [history_budget(0), roomy_startup()] {
            let out = &mut ProviderResult::default();
            stream.update_scoped(path, &mut small_share(), &mut startup, out);
        }
        assert!(stream.bootstrap_from.is_none(), "the search completed");
    }

    #[test]
    fn a_skip_never_exports_readings_taken_before_it_while_its_search_waits() {
        // A stream that was never evicted, for members and roots alike: its
        // observed context must not stay current across a skipped compaction
        // while the search behind the skip is deferred.
        for kind in [StreamKind::Transcript, StreamKind::RootTranscript] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("transcript.jsonl");
            fs::write(
                &path,
                format!("{}{}", header_line(), sized_call("aaaa", 100, 2000)),
            )
            .unwrap();
            let mut stream = Stream::new(kind);
            let mut out = ProviderResult::default();
            stream.update(&path, &mut Budget::default(), &mut out);
            assert_eq!(stream.data().usage.context_tokens, Some(101));
            append(&path, &boundary(3000, 777));
            append(&path, &filler(3100, 96 * 1024));
            stream.update_scoped(&path, &mut small_share(), &mut history_budget(0), &mut out);
            let pending = stream.data();
            assert!(pending.history_omitted);
            assert_eq!(pending.usage.context_tokens, None);
            assert_eq!(pending.model, None);
            stream.update_scoped(
                &path,
                &mut small_share(),
                &mut StartupBudget::default(),
                &mut out,
            );
            let recovered = stream.data();
            assert_eq!(recovered.usage.context_tokens, Some(777));
            assert_eq!(recovered.model.as_deref(), Some("synthetic-model"));
        }
    }

    fn roomy_startup() -> StartupBudget {
        let mut budget = StartupBudget::default();
        budget.headers.time = BYTE_TEST_DEADLINE;
        budget.history.time = BYTE_TEST_DEADLINE;
        budget
    }

    #[test]
    fn an_older_replayed_model_never_replaces_a_newer_observed_one() {
        // The model observed at 4000 is newer than a call replayed with its
        // old timestamp (2000) after a skipped compaction, whether the replay
        // keeps the call's ID or not. Whichever source supplies a reading,
        // the newest wins, for roots and members alike, and the effort comes
        // with its model.
        let with_effort = |line: String, effort: &str| {
            let mut value: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
            value["effort"] = json!(effort);
            format!(
                "{value}
"
            )
        };
        for kind in [StreamKind::Transcript, StreamKind::RootTranscript] {
            for replayed_id in ["erly", "copy"] {
                let tmp = tempfile::tempdir().unwrap();
                let path = tmp.path().join("transcript.jsonl");
                fs::write(
                    &path,
                    format!(
                        "{}{}{}",
                        header_line(),
                        with_effort(call("erly", 2000, "older-model", 100), "low"),
                        with_effort(call("seen", 4000, "newer-model", 150), "high")
                    ),
                )
                .unwrap();
                let mut stream = Stream::new(kind);
                let mut out = ProviderResult::default();
                stream.update(&path, &mut Budget::default(), &mut out);
                assert_eq!(stream.data().model.as_deref(), Some("newer-model"));
                append(&path, &boundary(5000, 777));
                append(&path, &filler(5100, 96 * 1024));
                append(
                    &path,
                    &with_effort(call(replayed_id, 2000, "older-model", 100), "low"),
                );
                skip(&mut stream, &path);
                let data = stream.data();
                assert!(data.history_omitted);
                assert_eq!(data.usage.context_tokens, Some(777), "{replayed_id}");
                assert_eq!(data.model.as_deref(), Some("newer-model"), "{replayed_id}");
                assert_eq!(data.effort.as_deref(), Some("high"), "{replayed_id}");
            }
        }
    }

    #[test]
    fn an_unfinished_search_never_exports_the_model_it_found() {
        // The search behind a skip finds a replayed older model (1000) early,
        // then runs out of allowance before reaching the newest one (4000).
        // Nothing it found counts until it completes; then the newest wins.
        for kind in [StreamKind::Transcript, StreamKind::RootTranscript] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("transcript.jsonl");
            fs::write(
                &path,
                format!(
                    "{}{}",
                    header_line(),
                    call("aaaa", 2000, "first-model", 100)
                ),
            )
            .unwrap();
            let mut stream = Stream::new(kind);
            let mut out = ProviderResult::default();
            stream.update(&path, &mut Budget::default(), &mut out);
            assert_eq!(stream.data().model.as_deref(), Some("first-model"));
            let mut burst = vec![call("newr", 4000, "newest-model", 300)];
            burst.extend((0..4).map(|i| filler(4100 + i, 60 * 1024)));
            burst.push(call("rply", 1000, "replayed-model", 50));
            burst.extend((0..2).map(|i| filler(4200 + i, 60 * 1024)));
            append(&path, &burst.concat());
            // Enough for the two chunks that reach the replayed call, not
            // for the newest one.
            let mut short = history_budget(160 * 1024);
            stream.update_scoped(&path, &mut small_share(), &mut short, &mut out);
            assert!(stream.bootstrap_from.is_some(), "the search was deferred");
            assert_eq!(short.history.remaining, 0);
            let pending = stream.data();
            assert_eq!(pending.model, None);
            assert_eq!(pending.effort, None);
            assert_eq!(pending.usage.context_tokens, None);
            skip(&mut stream, &path);
            let done = stream.data();
            assert_eq!(done.model.as_deref(), Some("newest-model"));
            assert_eq!(done.usage.context_tokens, Some(1410));
        }
    }

    #[test]
    fn a_record_partly_read_before_a_skip_is_examined_before_marks_lift() {
        // A newer call was half written when the stream last read. It then
        // completed and just over 4 MiB followed, so the search's 4 MiB floor
        // falls inside that call, which is never examined. The context and
        // model taken before the skip must not come back.
        for kind in [StreamKind::Transcript, StreamKind::RootTranscript] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("transcript.jsonl");
            let prefix = format!(
                "{}{}",
                header_line(),
                call("aaaa", 2000, "first-model", 100)
            );
            let newer = format!(
                "{}\n",
                json!({"type":"assistant","timestamp":3000,"_pad":"x".repeat(2048),
                    "message":{"id":"bbbb","model":"second-model","content":[],
                    "usage":{"input_tokens":200,"output_tokens":1}}})
            );
            let half = newer.len() / 2;
            fs::write(&path, format!("{prefix}{}", &newer[..half])).unwrap();
            let mut stream = Stream::new(kind);
            let mut out = ProviderResult::default();
            stream.update(&path, &mut Budget::default(), &mut out);
            assert_eq!(stream.data().usage.context_tokens, Some(1210));
            // Lay out the rest so that the floor, 4 MiB before the end, falls
            // a quarter of the way into the call.
            let last = filler(9000, 60 * 1024);
            let size = filler(5000, 60 * 1024).len();
            let overhead = filler(5000, 0).len();
            let mut left = BOOTSTRAP_SEARCH_BYTES as usize + half / 2 - newer.len() - last.len();
            let mut middle = Vec::new();
            while left >= 2 * size {
                middle.push(filler(5000 + middle.len() as u64, 60 * 1024));
                left -= size;
            }
            let first = left / 2;
            middle.push(filler(5000 + middle.len() as u64, first - overhead));
            middle.push(filler(5000 + middle.len() as u64, left - first - overhead));
            append(
                &path,
                &format!("{}{}{last}", &newer[half..], middle.concat()),
            );
            let record_start = prefix.len() as u64;
            let floor = fs::metadata(&path).unwrap().len() - BOOTSTRAP_SEARCH_BYTES;
            assert!(
                record_start < floor && floor <= record_start + half as u64,
                "layout"
            );
            skip(&mut stream, &path);
            let data = stream.data();
            assert!(data.history_omitted);
            assert_eq!(data.usage.context_tokens, None);
            assert_eq!(data.model, None);
        }
    }

    #[test]
    fn a_search_that_falls_short_never_exports_a_reading_older_than_a_marked_one() {
        // The recent sample holds only a call replayed with its old timestamp
        // (2000), and the search behind the skip ends 4 MiB back without
        // reaching where the skip began. The observed reading (4000) is
        // newer, but newer ones may hide in what was never read: context and
        // model are unknown rather than the replayed, older ones.
        for kind in [StreamKind::Transcript, StreamKind::RootTranscript] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("transcript.jsonl");
            fs::write(
                &path,
                format!(
                    "{}{}",
                    header_line(),
                    call("seen", 4000, "newer-model", 100)
                ),
            )
            .unwrap();
            let mut stream = Stream::new(kind);
            let mut out = ProviderResult::default();
            stream.update(&path, &mut Budget::default(), &mut out);
            let mut burst: Vec<String> = (0..72).map(|i| filler(5000 + i, 60 * 1024)).collect();
            burst.push(call("olde", 2000, "older-model", 200));
            append(&path, &burst.concat());
            skip(&mut stream, &path);
            let data = stream.data();
            assert!(data.history_omitted);
            assert_eq!(data.usage.context_tokens, None);
            assert_eq!(data.model, None);
        }
    }

    #[test]
    fn a_member_without_a_kept_stream_is_sampled_again() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("agent-child.jsonl");
        let mut collector = observed_then_evicted(&path, &assistant("first", 100));
        let fill = |collector: &mut ClaudeCollector, generation: u64| {
            for n in 0..MAX_FILES {
                let mut stream = Stream::new(StreamKind::Transcript);
                stream.generation = generation;
                collector
                    .streams
                    .insert(tmp.path().join(format!("busy{n}")), stream);
            }
        };
        let mut out = ProviderResult::default();
        fill(&mut collector, 2);
        let same = collector.scan(
            &path,
            StreamKind::Transcript,
            2,
            &mut Budget::default(),
            &mut out,
        );
        assert_eq!(same.usage.context_tokens, Some(180));
        // Grown since: the new sample shows the newer call.
        append(&path, &assistant("later", 300));
        collector.streams.clear();
        fill(&mut collector, 3);
        let grown = collector.scan(
            &path,
            StreamKind::Transcript,
            3,
            &mut Budget::default(),
            &mut out,
        );
        assert_eq!(grown.first_at, Some(1500));
        assert_eq!(grown.usage.context_tokens, Some(380));
        assert!(!collector.streams.contains_key(&path));
    }

    #[test]
    fn children_never_evict_a_root_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        let mut collector = ClaudeCollector::new();
        // Sorts before every child, so a by-name tiebreak would pick it.
        let root = tmp.path().join("a-root.jsonl");
        let mut stream = Stream::new(StreamKind::RootTranscript);
        stream.generation = 1;
        collector.streams.insert(root.clone(), stream);
        for n in 1..MAX_FILES {
            let mut stream = Stream::new(StreamKind::Transcript);
            stream.generation = 1;
            collector
                .streams
                .insert(tmp.path().join(format!("child{n}.jsonl")), stream);
        }
        let child = tmp.path().join("new.jsonl");
        fs::write(&child, "").unwrap();
        let mut out = ProviderResult::default();
        collector.scan(
            &child,
            StreamKind::Transcript,
            2,
            &mut Budget::default(),
            &mut out,
        );
        assert!(collector.streams.contains_key(&root));
        assert!(collector.streams.contains_key(&child));
    }

    #[test]
    fn deferred_summaries_are_read_over_later_cycles() {
        // More summaries than one cycle can read: the deferred ones are one
        // aggregate decision, and later cycles read them all.
        let f = Fixture::new();
        let summaries = f.session.join("workflows");
        fs::create_dir_all(&summaries).unwrap();
        for n in 0..240 {
            let run = format!("wf_done-{n:03}");
            fs::create_dir_all(f.session.join("subagents/workflows").join(&run)).unwrap();
            fs::write(
                summaries.join(format!("{run}.json")),
                json!({"runId":run,"status":"completed","startTime":1500,
                    "script":"x".repeat(8 * 1024)})
                .to_string(),
            )
            .unwrap();
        }
        let mut collector = ClaudeCollector::new();
        let result = f.collect(&mut collector);
        assert!(
            result
                .verdicts
                .iter()
                .any(|v| v.subject == "workflow runs" && v.reason.contains("not read this cycle")),
            "some summaries are deferred"
        );
        // They are all read over the following cycles.
        let mut cycles = 1;
        let mut last = result;
        while last
            .verdicts
            .iter()
            .any(|v| v.reason.contains("not read this cycle"))
            && cycles < 12
        {
            last = f.collect(&mut collector);
            cycles += 1;
        }
        assert!(
            last.verdicts
                .iter()
                .any(|v| v.reason.starts_with("240 terminal workflow runs")),
            "after {cycles} cycles: {:#?}",
            last.verdicts
        );
    }

    #[test]
    fn a_member_without_a_new_observation_is_not_called_working() {
        // A member whose transcript has been quiet for over 15 minutes shows
        // unknown activity. Under stream pressure its last observation is
        // reused; without one, activity stays unknown rather than working.
        let f = Fixture::new();
        f.unsummarized(
            "wf_quiet-001",
            &format!("{LAUNCHED}{}", started("quiet")),
            &[("quiet", 1600, 1700)],
        );
        let mut collector = ClaudeCollector::new();
        let member = |r: &ProviderResult| {
            r.agents
                .iter()
                .find(|a| a.child_id.as_deref() == Some("quiet"))
                .map(|a| a.activity)
        };
        assert_eq!(member(&f.collect(&mut collector)), Some(Activity::Unknown));
        // Every stream slot is taken this cycle: the member keeps its header
        // and its last observation, so it stays quiet, not working.
        collector.streams.clear();
        let next = collector.generation + 1;
        for n in 0..MAX_FILES {
            let mut stream = Stream::new(StreamKind::Transcript);
            stream.generation = next;
            collector
                .streams
                .insert(f.session.join(format!("busy{n}")), stream);
        }
        let journal = f
            .session
            .join("subagents/workflows/wf_quiet-001/journal.jsonl");
        let mut parked = Stream::new(StreamKind::Journal);
        parked.generation = next;
        collector.streams.remove(&f.session.join("busy0"));
        collector.streams.insert(journal, parked);
        let pressured = f.collect(&mut collector);
        assert_eq!(
            member(&pressured),
            Some(Activity::Unknown),
            "{:#?}",
            pressured.verdicts
        );
    }

    #[test]
    fn metadata_reads_charge_exactly_the_file_length() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("meta.json");
        let body = format!("{{\"padding\":\"{}\"}}", "x".repeat(MAX_RECORD - 14));
        assert_eq!(body.len(), MAX_RECORD);
        fs::write(&path, &body).unwrap();
        let mut budget = Budget::default();
        let mut out = ProviderResult::default();
        assert!(read_metadata::<serde_json::Value>(&path, &mut budget, &mut out).is_ok());
        assert_eq!(CYCLE_BYTES - budget.remaining, MAX_RECORD);
    }

    #[test]
    fn busy_newer_summary_run_cannot_starve_an_older_live_run() {
        // Two nonterminal summaries. The newer run's eight members append
        // 60 KB each per cycle. Newest-first order would give it every byte,
        // so the older run's 100 KiB journal would never be read. Each run has
        // an equal share.
        let f = Fixture::new();
        let summaries = f.session.join("workflows");
        fs::create_dir_all(&summaries).unwrap();
        let busy: Vec<String> = (0..8).map(|n| format!("busy{n}")).collect();
        let write_summary = |run: &str, ids: &[&str]| {
            let progress: Vec<_> = ids
                .iter()
                .map(|id| json!({"type":"workflow_agent","agentId":id,"state":"running","startedAt":1600}))
                .collect();
            fs::write(
                summaries.join(format!("{run}.json")),
                json!({"runId":run,"status":"running","startTime":1500,"workflowProgress":progress})
                    .to_string(),
            )
            .unwrap();
        };
        let big = json!({"type":"result","key":"v2:done","agentId":"done",
            "result":{"summary":"x".repeat(100 * 1024)},"toolsUsed":3});
        f.unsummarized(
            "wf_old-001",
            &format!("{LAUNCHED}{}{big}\n{}", started("done"), started("older")),
            &[("done", 1600, 1700), ("older", 1600, now_ms())],
        );
        write_summary("wf_old-001", &["done", "older"]);
        let journal: String = busy.iter().map(|id| started(id)).collect();
        let members: Vec<(&str, u64, u64)> = busy
            .iter()
            .map(|id| (id.as_str(), 1600, now_ms()))
            .collect();
        f.unsummarized("wf_new-001", &format!("{LAUNCHED}{journal}"), &members);
        let busy_refs: Vec<&str> = busy.iter().map(String::as_str).collect();
        let mut collector = ClaudeCollector::new();
        let mut found = false;
        for cycle in 0..3 {
            // The newer run is busy and its summary is rewritten every cycle.
            write_summary("wf_new-001", &busy_refs);
            for id in &busy {
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(
                        f.session
                            .join(format!("subagents/workflows/wf_new-001/agent-{id}.jsonl")),
                    )
                    .unwrap();
                writeln!(
                    file,
                    "{}",
                    json!({"type":"user","timestamp":3000 + cycle,"message":{"content":"x".repeat(60_000)}})
                )
                .unwrap();
            }
            let result = f.collect(&mut collector);
            if result
                .agents
                .iter()
                .any(|a| a.child_id.as_deref() == Some("older"))
            {
                found = true;
                break;
            }
        }
        assert!(found, "the older live run gets its share");
    }

    #[test]
    fn header_results_survive_stream_eviction() {
        let tmp = tempfile::tempdir().unwrap();
        // 64 complete records without identity: can never yield it.
        let never = tmp.path().join("never.jsonl");
        let lines: String = (0..HEADER_RECORDS)
            .map(|n| format!("{}\n", json!({"type":"user","timestamp":n})))
            .collect();
        fs::write(&never, &lines).unwrap();
        let known = tmp.path().join("known.jsonl");
        fs::write(
            &known,
            format!(
                "{}\n",
                json!({"type":"user","sessionId":SESSION,"agentId":"known","timestamp":2000})
            ),
        )
        .unwrap();
        let mut collector = ClaudeCollector::new();
        let mut out = ProviderResult::default();
        for path in [&never, &known] {
            collector.startup = roomy_startup();
            collector.scan(
                path,
                StreamKind::Transcript,
                1,
                &mut Budget::default(),
                &mut out,
            );
            assert!(
                collector.startup.headers.remaining < STARTUP_BYTES,
                "first probe reads"
            );
        }
        // Eviction drops the streams but not what their headers showed.
        collector.streams.clear();
        for (path, identity) in [(&never, None), (&known, Some(2000))] {
            collector.startup = roomy_startup();
            let data = collector.scan(
                path,
                StreamKind::Transcript,
                2,
                &mut Budget::default(),
                &mut out,
            );
            assert_eq!(collector.startup.bytes_read(), 0, "no second probe");
            assert_eq!(data.first_at, identity);
        }
        // With every slot used this cycle, a read without a kept stream
        // still starts from the header result.
        collector.streams.clear();
        for n in 0..MAX_FILES {
            let mut stream = Stream::new(StreamKind::Transcript);
            stream.generation = 3;
            collector
                .streams
                .insert(tmp.path().join(format!("busy{n}")), stream);
        }
        let data = collector.scan(
            &known,
            StreamKind::Transcript,
            3,
            &mut Budget::default(),
            &mut out,
        );
        assert_eq!(data.first_at, Some(2000));
        collector.startup = roomy_startup();
        let data = collector.scan(
            &never,
            StreamKind::Transcript,
            3,
            &mut Budget::default(),
            &mut out,
        );
        assert_eq!(data.first_at, None);
        assert_eq!(
            collector.startup.bytes_read(),
            0,
            "no probe without a kept stream either"
        );
        // A replaced (shrunk) file is probed again.
        collector.streams.clear();
        fs::write(&never, "").unwrap();
        collector.startup = roomy_startup();
        collector.scan(
            &never,
            StreamKind::Transcript,
            4,
            &mut Budget::default(),
            &mut out,
        );
        assert!(!matches!(
            collector.headers.get(&never).map(|m| &m.outcome),
            Some(HeaderOutcome::Never)
        ));
    }

    #[test]
    fn bounded_iteration_never_fetches_past_its_limit() {
        let calls = std::cell::Cell::new(0);
        let counted = || (0..5).inspect(|_| calls.set(calls.get() + 1));
        let (items, limited) = bounded(counted(), 3);
        assert_eq!((items.len(), limited, calls.get()), (3, true, 3));
        calls.set(0);
        let (items, limited) = bounded(counted(), 8);
        assert_eq!((items.len(), limited, calls.get()), (5, false, 5));
        // Ordinary listings charge exactly what they traverse.
        let tmp = tempfile::tempdir().unwrap();
        for n in 0..5 {
            fs::write(tmp.path().join(format!("f{n}")), "").unwrap();
        }
        let mut budget = Budget {
            remaining: 0,
            entries: MAX_ENTRIES - 2,
            files_left: MAX_FILES,
        };
        let mut out = ProviderResult::default();
        assert_eq!(listing(tmp.path(), &mut budget, &mut out).0.len(), 2);
        assert_eq!(budget.entries, MAX_ENTRIES);
    }

    #[test]
    fn a_deferred_context_search_does_not_hide_the_next_workflow_member() {
        let f = Fixture::new();
        let other = f.project.join("other.jsonl");
        fs::write(&other, filler(2100, 60 * 1024).repeat(2)).unwrap();
        let journal = f.workflow("running", &started("child"));
        let root = Root {
            process: f.process.clone(),
            registration: None,
            resumed: false,
            session: SESSION.into(),
            evidence: "synthetic".into(),
        };
        let mut expired = roomy_startup();
        expired.history.time = Duration::ZERO;
        for startup in [history_budget(8192), expired] {
            let mut collector = ClaudeCollector::new();
            collector.startup = startup;
            collector.generation = 1;
            let mut out = ProviderResult::default();
            collector.scan(
                &other,
                StreamKind::RootTranscript,
                1,
                &mut small_share(),
                &mut out,
            );
            assert!(
                out.diagnostics
                    .iter()
                    .any(|d| d.message.contains("bootstrap context search deferred"))
            );
            let run = WorkflowRun {
                run: "run-one".into(),
                dir: journal.parent().unwrap().into(),
                summary_path: f.session.join("workflows/run-one.json"),
                summary: None,
            };
            let member = collector.member(
                &f.home,
                &root,
                Member::open(
                    &run,
                    "child".into(),
                    StartEvent {
                        label: None,
                        at: None,
                    },
                )
                .unwrap(),
                &mut small_share(),
                &mut out,
            );
            assert!(member.is_some(), "{:?}", out.diagnostics);
        }
    }

    #[test]
    fn rechecking_identity_with_a_tiny_share_preserves_activity_and_new_output() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("child.jsonl");
        for remaining in [0, 1, 127, 128] {
            let mut reader = ClaudeCollector::new();
            let mut scan = |generation, remaining| {
                reader.scan(
                    &path,
                    StreamKind::Transcript,
                    generation,
                    &mut Budget {
                        remaining,
                        ..Budget::default()
                    },
                    &mut ProviderResult::default(),
                )
            };
            fs::write(&path, header_line() + &assistant("first", 100)).unwrap();
            let first = scan(1, CYCLE_BYTES);
            assert_eq!(first.usage.output_since_start, Some(0));
            append(&path, &assistant("second", 200));
            let small = scan(2, remaining);
            assert_eq!(small.agent_id.as_deref(), Some("child"));
            assert_eq!(small.model.as_deref(), Some("synthetic-model"));
            assert_eq!(small.usage.context_tokens, first.usage.context_tokens);
            assert_eq!(small.last_at, first.last_at);
            assert_eq!(scan(3, CYCLE_BYTES).usage.output_since_start, Some(10));
            append(&path, &assistant("third", 300));
            assert_eq!(scan(4, CYCLE_BYTES).usage.output_since_start, Some(20));
        }
    }

    fn nested_pair(f: &Fixture, workflow: bool) -> [PathBuf; 2] {
        let parent = if workflow {
            let journal = started("child") + &started("nested");
            f.unsummarized("run", &journal, &[("child", 1600, 1700)])
                .with_file_name("agent-child.jsonl")
        } else {
            f.native("child", None, 1600, false);
            f.native("nested", Some("child"), 1700, false);
            f.session.join("subagents/agent-child.jsonl")
        };
        let nested = parent.with_file_name("agent-nested.jsonl");
        if workflow {
            let header = json!({"type":"user","sessionId":SESSION,"agentId":"nested",
                                "parentAgentId":"child","timestamp":1700});
            fs::write(&nested, format!("{header}\n")).unwrap();
        }
        [parent, nested]
    }

    #[test]
    fn nested_child_keeps_its_output_while_its_parent_is_unreadable() {
        for workflow in [false, true] {
            let f = Fixture::new();
            let [parent, nested] = nested_pair(&f, workflow);
            let mut reader = ClaudeCollector::new();
            let mut check = |expected| {
                let pass = f.collect(&mut reader);
                for id in ["child", "nested"] {
                    let output = pass
                        .agents
                        .iter()
                        .find(|a| a.child_id.as_deref() == Some(id))
                        .map(|a| a.usage.output_since_start.unwrap());
                    assert_eq!(output, expected, "{workflow} {id}");
                }
            };
            for path in [&parent, &nested] {
                append(path, &assistant("first", 100));
            }
            check(Some(0));
            for path in [&parent, &nested] {
                append(path, &assistant("second", 200));
            }
            check(Some(10));
            let parked = parent.with_extension("parked");
            fs::rename(&parent, &parked).unwrap();
            append(&nested, &assistant("third", 300));
            check(None);
            check(None);
            fs::rename(&parked, &parent).unwrap();
            append(&parent, &assistant("third", 300));
            check(Some(20));
            for path in [&parent, &nested] {
                append(path, &assistant("fourth", 400));
            }
            check(Some(30));
        }
    }

    #[test]
    fn a_child_read_gap_survives_eviction_but_a_replaced_stream_loses_its_baseline() {
        for evict in [false, true] {
            let f = Fixture::new();
            let [parent, nested] = nested_pair(&f, false);
            let mut reader = ClaudeCollector::new();
            let first = f.collect(&mut reader);
            let ids: HashSet<_> = first
                .agents
                .iter()
                .filter(|a| a.child_id.is_some())
                .map(|a| a.id.clone())
                .collect();
            assert_eq!(ids.len(), 2);
            let output = |pass: ProviderResult| {
                pass.agents
                    .iter()
                    .find(|a| a.child_id.as_deref() == Some("nested"))
                    .and_then(|a| a.usage.output_since_start)
            };
            append(&nested, &assistant("first", 100));
            assert_eq!(output(f.collect(&mut reader)), Some(10));
            let parked = parent.with_extension("parked");
            fs::rename(&parent, &parked).unwrap();
            if evict {
                reader.streams.clear();
            } else {
                // Same row ID, but a new header and a shorter file during the gap.
                f.native("nested", Some("child"), 1800, false);
            }
            for _ in 0..2 {
                let gap = f.collect(&mut reader);
                assert_eq!(gap.agents.len(), 1);
                assert_eq!(gap.unread_rows, ids);
                if evict {
                    reader.streams.clear();
                }
            }
            fs::rename(&parked, &parent).unwrap();
            assert_eq!(output(f.collect(&mut reader)), Some(0));
            append(&nested, &assistant("next", 200));
            assert_eq!(output(f.collect(&mut reader)), Some(10));
        }
    }

    #[test]
    fn interrupted_child_output_resumes_only_for_the_same_child_and_process() {
        for workflow in [false, true] {
            for change in ["none", "process", "header", "consumed bytes"] {
                let mut f = Fixture::new();
                let path = if workflow {
                    f.workflow("running", &started("child"))
                        .with_file_name("agent-child.jsonl")
                } else {
                    f.native("child", None, 1500, false);
                    f.session.join("subagents/agent-child.jsonl")
                };
                let mut reader = ClaudeCollector::new();
                let mut output = |f: &Fixture| {
                    f.collect(&mut reader)
                        .agents
                        .iter()
                        .find(|a| a.child_id.as_deref() == Some("child"))
                        .and_then(|a| a.usage.output_since_start)
                };
                append(&path, &assistant("first", 100));
                assert_eq!(output(&f), Some(0));
                append(&path, &assistant("second", 200));
                assert_eq!(output(&f), Some(10));
                append(&path, &assistant("third", 300));
                let parked = path.with_extension("parked");
                fs::rename(&path, &parked).unwrap();
                assert_eq!(output(&f), None);
                assert_eq!(output(&f), None);
                match change {
                    "process" => f.process.key.started += 1,
                    "header" => {
                        let stamp = if workflow { "1600" } else { "1500" };
                        let text = fs::read_to_string(&parked).unwrap();
                        fs::write(&parked, text.replacen(stamp, "1700", 1)).unwrap();
                    }
                    "consumed bytes" => {
                        let text = fs::read_to_string(&parked).unwrap();
                        let updated = text.replace("input_tokens\":200", "input_tokens\":201");
                        assert_ne!(text, updated);
                        fs::write(&parked, updated).unwrap();
                    }
                    _ => {}
                }
                fs::rename(&parked, &path).unwrap();
                let expected = if change == "none" { 20 } else { 0 };
                assert_eq!(output(&f), Some(expected), "workflow={workflow} {change}");
                assert_eq!(output(&f), Some(expected));
                append(&path, &assistant("fourth", 400));
                assert_eq!(output(&f), Some(expected + 10));
            }
        }
    }

    #[test]
    fn a_rewrite_with_a_matching_tail_after_a_failed_read_rechecks_the_child_id() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("child.jsonl");
        let parked = tmp.path().join("parked");
        let before = header_line() + &filler(2200, 256);
        fs::write(&path, &before).unwrap();
        let mut reader = ClaudeCollector::new();
        let mut scan = |generation| {
            reader.scan(
                &path,
                StreamKind::Transcript,
                generation,
                &mut Budget::default(),
                &mut ProviderResult::default(),
            )
        };
        assert_eq!(scan(1).agent_id.as_deref(), Some("child"));
        fs::rename(&path, &parked).unwrap();
        assert_eq!(scan(2).first_at, None);
        // Same file, increased length, last 128 previously consumed bytes intact.
        fs::write(
            &parked,
            before.replace("child", "other") + &filler(2300, 128),
        )
        .unwrap();
        fs::rename(parked, &path).unwrap();
        assert_eq!(scan(3).agent_id.as_deref(), Some("other"));
    }

    #[test]
    fn a_changed_original_record_is_checked_even_after_stream_eviction() {
        for evict in [false, true] {
            for (grew, first, next) in [
                (false, CYCLE_BYTES, CYCLE_BYTES),
                (false, CYCLE_BYTES, 0),
                (true, CYCLE_BYTES, CYCLE_BYTES),
                (true, CYCLE_BYTES, 0),
                (true, 1, CYCLE_BYTES),
            ] {
                let tmp = tempfile::tempdir().unwrap();
                let path = tmp.path().join("child.jsonl");
                let scan = |reader: &mut ClaudeCollector, generation, remaining| {
                    reader.scan(
                        &path,
                        StreamKind::Transcript,
                        generation,
                        &mut Budget {
                            remaining,
                            ..Budget::default()
                        },
                        &mut ProviderResult::default(),
                    )
                };
                let mut reader = ClaudeCollector::new();
                fs::write(&path, header_line()).unwrap();
                assert_eq!(
                    scan(&mut reader, 1, first).agent_id.as_deref(),
                    Some("child")
                );
                if evict {
                    reader.streams.clear();
                }
                let observed = fs::metadata(&path).unwrap().modified().unwrap();
                let mut new = header_line().replace("child", "other");
                if grew {
                    new.push_str(&filler(2300, 128));
                }
                fs::write(&path, new).unwrap();
                fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(observed)
                    .unwrap();
                assert_eq!(
                    scan(&mut reader, 2, next).agent_id.as_deref(),
                    Some("other"),
                    "evict={evict} grew={grew} first={first} next={next}"
                );
            }
        }
    }

    #[test]
    fn a_deferred_header_recheck_cannot_restore_an_identity_from_before_a_rewrite() {
        for initially_valid in [false, true] {
            let f = Fixture::new();
            let journal = f.workflow("running", &started("child"));
            let path = journal.with_file_name("agent-child.jsonl");
            let header = |valid| {
                if valid {
                    header_line()
                } else {
                    header_line().replace("child", "other")
                }
            };
            let visible = |reader: &mut ClaudeCollector| {
                f.collect(reader)
                    .agents
                    .iter()
                    .any(|a| a.kind == RowKind::WorkflowAgent)
            };
            let mut reader = ClaudeCollector::new();
            fs::write(&path, header(initially_valid)).unwrap();
            assert_eq!(visible(&mut reader), initially_valid);
            fs::write(&path, header(!initially_valid) + &filler(2300, 128)).unwrap();

            // The changed tail invalidates the first scan. No allowance
            // remains to learn the replacement identity on this pass.
            reader.startup.headers.remaining = 0;
            let data = reader.scan(
                &path,
                StreamKind::Transcript,
                2,
                &mut Budget::default(),
                &mut ProviderResult::default(),
            );
            assert!(data.first_at.is_none());
            let expected = visible(&mut ClaudeCollector::new());
            assert_ne!(expected, initially_valid);
            for _ in 0..2 {
                assert_eq!(visible(&mut reader), expected);
            }
        }
    }

    #[test]
    fn a_failed_header_read_retries_without_waiting_for_more_bytes() {
        let f = Fixture::new();
        let journal = f.workflow("running", &started("child"));
        let path = journal.with_file_name("agent-child.jsonl");
        let mut stream = Stream::new(StreamKind::Transcript);
        let mut out = ProviderResult::default();
        // A write-only handle gives a read error on every platform.
        let mut denied = fs::OpenOptions::new().write(true).open(&path).unwrap();
        let len = denied.metadata().unwrap().len();
        roomy_startup().headers.spend(|budget| {
            stream.probe_identity(&mut denied, len, budget, &mut out);
        });
        assert!(stream.data().first_at.is_none());
        drop(denied);

        stream.update(
            &path,
            &mut Budget::default(),
            &mut ProviderResult::default(),
        );
        let data = stream.data();
        assert_eq!(data.first_at, Some(1600));
        assert_eq!(data.session.as_deref(), Some(SESSION));
        assert_eq!(data.agent_id.as_deref(), Some("child"));
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.message.contains("header read failed"))
        );
    }

    #[test]
    fn deferred_workflow_member_header_is_a_coverage_diagnostic() {
        // Two 8.5 MiB original headers exceed the shared 16 MiB startup
        // allowance: one member waits for the next cycle, and the snapshot
        // says so instead of implying a complete census.
        let f = Fixture::new();
        let dir = f.session.join("subagents/workflows/wf_big-001");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("journal.jsonl"),
            format!("{LAUNCHED}{}{}", started("big1"), started("big2")),
        )
        .unwrap();
        for id in ["big1", "big2"] {
            huge_first_record(
                &dir.join(format!("agent-{id}.jsonl")),
                17 * 512 * 1024,
                id,
                2000,
            );
        }
        let mut collector = ClaudeCollector::new();
        let first = f.collect(&mut collector);
        let members = |r: &ProviderResult| {
            r.agents
                .iter()
                .filter(|a| a.kind == RowKind::WorkflowAgent)
                .count()
        };
        assert_eq!(members(&first), 1, "{:#?}", first.verdicts);
        for expected in [
            "child original-header probe deferred",
            "workflow member transcript identity is unverified; member omitted",
        ] {
            assert!(
                first
                    .diagnostics
                    .iter()
                    .any(|d| d.message.starts_with(expected)),
                "{expected}: {:#?}",
                first.diagnostics
            );
        }
        assert_eq!(members(&f.collect(&mut collector)), 2);
    }

    #[test]
    fn summaries_written_before_the_parent_started_are_history_without_a_read() {
        let mut f = Fixture::new();
        let started_line = "{\"type\":\"started\",\"key\":\"one\",\"agentId\":\"child\"}\n";
        f.workflow("running", started_line);
        fs::write(f.session.join("workflows/run-one.json"), "not-json").unwrap();
        f.process.started_at_ms = now_ms() + 600_000;
        let result = f.collect(&mut ClaudeCollector::new());
        assert_eq!(result.agents.len(), 1);
        assert!(result.verdicts.iter().any(|v| {
            v.subject == "workflow runs"
                && v.reason
                    .starts_with("1 workflow summaries were last written before")
        }));
        assert!(
            !result
                .verdicts
                .iter()
                .any(|v| v.reason.contains("invalid JSON"))
        );
    }

    #[test]
    fn quiet_or_suspended_unsummarized_members_do_not_claim_work() {
        let mut f = Fixture::new();
        // The newest member record is far older than 15 minutes.
        f.unsummarized(
            "wf_quiet-001",
            &format!("{LAUNCHED}{}", started("quiet")),
            &[("quiet", 1600, 1700)],
        );
        let result = f.collect(&mut ClaudeCollector::new());
        assert_eq!(result.agents.len(), 2);
        let member = result
            .agents
            .iter()
            .find(|a| a.parent_id.is_some())
            .unwrap();
        assert_eq!(member.activity, Activity::Unknown);
        assert!(member.notes.iter().any(|n| n.contains("paused")));
        f.process.suspended = true;
        let suspended = f.collect(&mut ClaudeCollector::new());
        assert!(
            suspended
                .agents
                .iter()
                .all(|a| a.activity == Activity::Suspended)
        );
    }

    #[test]
    fn running_runs_are_not_starved_by_large_terminal_history() {
        // Observed: a session with 60+ finished summaries (each 7-70 KiB)
        // exhausted a one-shot read budget before any running run.
        let f = Fixture::new();
        let summaries = f.session.join("workflows");
        fs::create_dir_all(summaries.join("scripts")).unwrap();
        for n in 0..70 {
            let run = format!("wf_done-{n:03}");
            fs::write(
                summaries.join(format!("{run}.json")),
                json!({"runId":run,"script":"x".repeat(20 * 1024),"status":"completed",
                    "startTime":1500,"workflowProgress":[
                        {"type":"workflow_agent","agentId":"a","state":"done"}]})
                .to_string(),
            )
            .unwrap();
            let dir = f.session.join("subagents/workflows").join(&run);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("journal.jsonl"),
                format!("{LAUNCHED}{}{}", started("a"), result("a")),
            )
            .unwrap();
        }
        let now = now_ms();
        f.unsummarized(
            "wf_live-001",
            &format!("{LAUNCHED}{}", started("child")),
            &[("child", 1600, now)],
        );
        let mut collector = ClaudeCollector::new();
        let first = f.collect(&mut collector);
        let member = first
            .agents
            .iter()
            .find(|a| a.kind == RowKind::WorkflowAgent)
            .unwrap_or_else(|| panic!("{:#?}", first.verdicts));
        assert_eq!(member.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(member.usage.context_tokens, Some(1350));
        // Deferred history is one aggregate decision, not one per summary.
        assert!(
            !first
                .verdicts
                .iter()
                .any(|v| v.subject == "workflow run" && v.reason.contains("budget"))
        );
        assert_eq!(
            first
                .verdicts
                .iter()
                .filter(|v| v.subject == "workflow runs" && v.status == VerdictStatus::Unknown)
                .count(),
            1
        );
        // Later cycles read the rest once and then keep it as cached history.
        let mut last = first;
        for _ in 0..8 {
            last = f.collect(&mut collector);
            if !last.verdicts.iter().any(|v| v.reason.contains("not read")) {
                break;
            }
        }
        assert_eq!(last.agents.len(), 2);
        assert!(last.verdicts.iter().any(|v| {
            v.subject == "workflow runs"
                && v.reason
                    .starts_with("70 terminal workflow runs are history")
        }));
        assert!(
            !last.verdicts.iter().any(|v| v.reason.contains("not read")),
            "{:#?}",
            last.verdicts
        );
    }

    /// A call, a millisecond after the one before it in the test: no two of a
    /// session are of the same moment.
    fn assistant(id: &str, input: u64) -> String {
        thread_local!(static AT: std::cell::Cell<u64> = const { std::cell::Cell::new(2000) });
        let at = AT.with(|at| at.replace(at.get() + 1));
        format!(
            "{}\n",
            json!({"type":"assistant","timestamp":at,"message":{"id":id,"model":"synthetic-model","content":[{"type":"text","text":"ignored"}],"usage":{"input_tokens":input,"cache_read_input_tokens":20,"cache_creation_input_tokens":50,"output_tokens":10}}})
        )
    }

    /// What a row wrote in the hour before the last of `passes`, and in all
    /// since the first. Each has its minute and what was appended before it.
    fn wrote(passes: &[(u64, String)]) -> (Option<u64>, Option<u64>) {
        let f = Fixture::new();
        let path = transcript(&f, &[]);
        let mut collector = ClaudeCollector::new();
        let mut row = crate::output::Output::default();
        let mut since_start = None;
        for (minute, lines) in passes {
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(lines.as_bytes()).unwrap();
            let result = f.collect(&mut collector);
            let written = result.output_written.get(&result.agents[0].id);
            row.read(written, minute * 60_000);
            since_start = result.agents[0].usage.output_since_start;
        }
        (row.is_counted().then(|| row.hour(0).tokens), since_start)
    }

    fn call_at(id: &str, minute: u64) -> String {
        call(id, minute * 60_000, "synthetic-model", 10)
    }

    /// A record dates the output it reports, however late a pass reads it.
    /// One without a time was written since the reading before. Half a record
    /// is no reading.
    #[test]
    fn a_record_dates_the_output_it_reports() {
        let new = call_at("new", 190);
        let undated = new.replace("\"timestamp\":11400000,", "");
        assert_ne!(new, undated);
        let half = |line: &str| line[..40].to_owned();
        for (passes, tokens) in [
            (vec![], None),
            (vec![(191, String::new())], Some(0)),
            (vec![(191, call_at("late", 110) + &new)], Some(10)),
            (vec![(190, String::new()), (191, undated)], Some(10)),
            (vec![(191, half(&new))], None),
            (vec![(191, half(&new)), (192, new[40..].into())], Some(10)),
        ] {
            let passes = [vec![(100, call_at("first", 10))], passes].concat();
            assert_eq!(wrote(&passes).0, tokens, "{passes:?}");
        }
    }

    /// A compaction writes old calls again after the newest one, under the
    /// same ID or another. However many they are, that takes nothing from the
    /// newest, whether or not a pass read it before.
    #[test]
    fn a_compaction_leaves_the_newest_output_in_its_minute() {
        let new = call_at("new", 400);
        for (calls, name, one_minute) in [
            (1, "a", None),
            (1, "b", None),
            (256, "a", None),
            (256, "b", None),
            // Too many for the first read, and in the hour before it.
            (55, "a", Some(390)),
            (55, "b", Some(390)),
        ] {
            let old = |name: &str| -> String {
                let call = |n| call_at(&format!("{name} {n}"), one_minute.unwrap_or(n));
                (1..=calls).map(call).collect()
            };
            let first = (399, old("a") + &filler(398 * 60_000, 52 * 1024));
            let compacted = boundary(401 * 60_000, 9_000) + &old(name) + &new;
            let ten = (Some(10), Some(10));
            let once = [first.clone(), (402, new.clone() + &compacted)];
            assert_eq!(wrote(&once), ten, "{calls} {name}");
            let twice = [first.clone(), (400, new.clone()), (402, compacted)];
            assert_eq!(wrote(&twice), ten, "{calls} {name}");
            // No call came before it that TTAM read.
            let alone = [first, (402, boundary(401 * 60_000, 9_000) + &old(name))];
            assert_eq!(wrote(&alone), (Some(0), Some(0)), "{calls} {name}");
        }
    }

    /// A call counts once, also where a compaction writes it again under
    /// another ID, whether or not a pass read it before, and where so much
    /// came at once that no pass read the compaction's boundary.
    #[test]
    fn a_copy_under_another_id_counts_nothing() {
        let first = (399, call_at("first", 398));
        let two = |a, b| call_at(a, 400) + &call_at(b, 401);
        for burst in [0, CYCLE_BYTES] {
            let burst: String = (0..burst / (40 * 1024) + 1)
                .map(|_| filler(402 * 60_000, burst.min(40 * 1024)))
                .collect();
            let copies = boundary(402 * 60_000, 9_000) + &burst + &two("c", "d");
            let new = call_at("new", 403);
            for (passes, tokens) in [
                (vec![(401, two("a", "b")), (403, copies.clone())], 20),
                (vec![(401, two("a", "b")), (403, copies.clone() + &new)], 30),
                (
                    vec![
                        (401, two("a", "b")),
                        (402, copies.clone()),
                        (403, copies.clone() + &new),
                    ],
                    30,
                ),
                (vec![(403, two("a", "b") + &copies + &new)], 30),
            ] {
                let passes = [vec![first.clone()], passes].concat();
                let said = wrote(&passes);
                assert_eq!(said, (Some(tokens), Some(tokens)), "{}", burst.len());
            }
        }
        // Nor where TTAM skips the calls, or the compaction's boundary.
        let long = filler(401 * 60_000, 40 * 1024).repeat(2);
        let boundary = boundary(402 * 60_000, 9_000);
        for (read, skipped, counted) in [
            (String::new(), two("a", "b") + &long + &boundary, 0),
            (two("a", "b"), boundary + &long, 20),
        ] {
            for (new, tokens) in [(String::new(), 0), (call_at("new", 403), 10)] {
                let tmp = tempfile::tempdir().unwrap();
                let path = tmp.path().join("transcript.jsonl");
                fs::write(&path, &first.1).unwrap();
                let mut stream = Stream::new(StreamKind::RootTranscript);
                for lines in [&read, ""] {
                    let out = &mut ProviderResult::default();
                    stream.update(&path, &mut Budget::default(), out);
                    append(&path, lines);
                }
                stream.output_written = Written::default();
                append(&path, &(skipped.clone() + &two("c", "d") + &new));
                skip(&mut stream, &path);
                let data = stream.data();
                assert_eq!(data.usage.output_since_start, Some(counted + tokens));
                // And nobody knows how much was in it.
                let hour = data.output_written.unwrap().hour(403 * 60_000);
                assert_eq!(hour, (tokens, Some(0)));
            }
        }
    }

    /// Nor does anybody know what came before a stream that begins anew.
    #[test]
    fn a_transcript_read_anew_begins_the_hour_anew() {
        let f = Fixture::new();
        let path = transcript(&f, &[call_at("first", 398)]);
        let mut collector = ClaudeCollector::new();
        let mut row = crate::output::Output::default();
        let mut pass = |collector: &mut ClaudeCollector, minute: u64, call| {
            append(&path, &call_at(call, minute));
            let result = f.collect(collector);
            let at = minute * 60_000;
            row.read(result.output_written.get(&result.agents[0].id), at);
            let from = crate::output::hour_from([&row].into_iter(), at);
            (row.hour(from.unwrap_or(0)).tokens, from)
        };
        assert_eq!(pass(&mut collector, 400, "a"), (0, None));
        assert_eq!(pass(&mut collector, 401, "b"), (10, None));
        collector.streams.clear();
        let anew = Some(403 * 60_000);
        assert_eq!(pass(&mut collector, 403, "c"), (0, anew));
        assert_eq!(pass(&mut collector, 404, "d"), (10, anew));
    }

    /// Two processes that show one session never count a call twice between
    /// them. A call before the second reading of a process may count for none.
    #[test]
    fn a_session_in_two_processes_counts_no_call_twice() {
        let f = Fixture::new();
        let path = transcript(&f, &[]);
        let mut collector = ClaudeCollector::new();
        let mut rows: HashMap<String, crate::output::Output> = HashMap::new();
        let open = ["a", "a", "ab", "ab", "b", "b", "", "a", "a"];
        let told = open.iter().zip(1..).map(|(open, minute)| {
            append(&path, &call_at(&format!("call {minute}"), minute));
            let process = |pid: char| {
                let mut process = f.process.clone();
                process.key.pid = pid.into();
                process
            };
            let processes: Vec<_> = open.chars().map(process).collect();
            let result = collector.collect(&f.home, &processes);
            assert_eq!(result.agents.len(), processes.len());
            for agent in result.agents {
                let written = result.output_written.get(&agent.id);
                rows.entry(agent.id)
                    .or_default()
                    .read(written, minute * 60_000);
            }
            rows.values().map(|row| row.hour(0).tokens).sum::<u64>() / 10
        });
        assert_eq!(told.collect::<Vec<_>>(), [0, 1, 1, 2, 3, 4, 4, 4, 5]);
    }

    /// However many calls a session makes while TTAM runs, each counts, and
    /// once, also one that another began before its last record, and the
    /// oldest that a compaction writes again.
    #[test]
    fn a_call_counts_after_thousands_of_others() {
        let calls = MAX_MESSAGES as u64 + 10;
        let whole = |n: u64| call(&n.to_string(), 400 * 60_000 + n, "synthetic-model", 10);
        let part = |n| whole(n).replace("\"output_tokens\":10", "\"output_tokens\":4");
        let rest = (0..calls).map(|n| part(n + 1) + &whole(n));
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("transcript.jsonl");
        let mut stream = Stream::new(StreamKind::RootTranscript);
        let mut update = |lines: String| {
            append(&path, &lines);
            let out = &mut ProviderResult::default();
            stream.update(&path, &mut Budget::default(), out);
            assert!(stream.messages.len() <= MAX_MESSAGES);
            stream.data().usage
        };
        let output = |usage: &Usage| (usage.output_since_start, usage.output_tokens);
        fs::write(&path, "").unwrap();
        assert_eq!(output(&update(call_at("first", 398))), (Some(0), Some(10)));
        let all = update(part(0) + &rest.collect::<String>());
        let tokens = 10 * calls + 4;
        assert_eq!(output(&all), (Some(tokens), Some(10 + tokens)));
        let again: String = (1..4).map(whole).collect();
        let compacted = update(boundary(500 * 60_000, 9_000) + &again);
        let totals = |usage: &Usage| {
            [
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_tokens,
                usage.cache_write_tokens,
            ]
        };
        assert_eq!(totals(&compacted), totals(&all));
        assert_eq!(output(&compacted), output(&all));
        let next = update(call_at("next", 501));
        assert_eq!(output(&next), (Some(tokens + 10), Some(20 + tokens)));
    }

    /// A tool can return more between two passes than a stream's share of
    /// one, and a call can write as much.
    #[test]
    fn a_large_result_hides_no_call() {
        let first = (399, call_at("first", 398));
        let result = |kib: usize| filler(400 * 60_000, kib * 1024);
        for between in [
            result(80),
            result(900),
            // Longer than any line that TTAM keeps.
            result(3000),
            result(20).repeat(100),
        ] {
            let added = call_at("a", 400) + &between + &call_at("b", 401);
            let said = wrote(&[first.clone(), (402, added)]);
            assert_eq!(said, (Some(20), Some(20)), "{}", between.len());
        }
        let write = call_at("a", 400).replace("ignored", &"x".repeat(200 * 1024));
        let said = wrote(&[first, (402, write + &call_at("b", 401))]);
        assert_eq!(said, (Some(20), Some(20)));
    }

    /// Nor does a copy of a call that the first reading did not read, for the
    /// length of what came after it.
    #[test]
    fn a_copy_of_a_call_before_the_first_reading_counts_nothing() {
        let at = |second: u64| 400 * 60_000 + second * 1000;
        let line = |id: &str, second| call(id, at(second), "synthetic-model", 10);
        let long = |second| filler(at(second), 40 * 1024).repeat(2);
        let calls = line("a", 1) + &line("b", 2);
        let compaction = boundary(at(4), 9_000);
        for start in [
            calls.clone() + &long(3),
            calls.clone() + &compaction + &long(5),
            // Further back than it looks.
            calls.clone() + &long(3).repeat(55),
            // Only the compaction, which it looks back for, is newer.
            calls.clone() + &compaction + &long(1),
        ] {
            for id in ["b", "c"] {
                let copy = line(id, 2);
                let new = line("new", 7);
                for (added, tokens) in [(copy.clone(), 0), (copy + &new, 10)] {
                    let said = wrote(&[(400, start.clone()), (400, added)]);
                    assert_eq!(said, (Some(tokens), Some(tokens)), "{id}: {start:.400}");
                }
            }
        }
    }

    #[test]
    fn output_since_start_belongs_to_the_row_not_the_transcript_stream() {
        let mut f = Fixture::new();
        let path = f.project.join(format!("{SESSION}.jsonl"));
        fs::write(&path, assistant("first", 100)).unwrap();
        let mut collector = ClaudeCollector::new();
        assert_eq!(
            f.collect(&mut collector).agents[0].usage.output_since_start,
            Some(0)
        );
        let append = |id: &str| {
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(assistant(id, 100).as_bytes()).unwrap();
        };
        append("second");
        let first = f.collect(&mut collector);
        assert_eq!(first.agents[0].usage.output_since_start, Some(10));
        // The same conversation in a restarted process is a new row: it
        // starts at zero although the transcript stream continues.
        f.process.key.started += 1;
        append("third");
        let restarted = f.collect(&mut collector);
        assert_ne!(restarted.agents[0].id, first.agents[0].id);
        assert_eq!(restarted.agents[0].usage.output_since_start, Some(0));
        // Explain reports the same per-row value as the snapshot.
        let verdict = restarted
            .verdicts
            .iter()
            .find(|v| v.row_id.as_deref() == Some(restarted.agents[0].id.as_str()))
            .unwrap();
        assert!(
            verdict
                .details
                .iter()
                .any(|d| d == "output since start 0 tokens"),
            "{:?}",
            verdict.details
        );
        append("fourth");
        assert_eq!(
            f.collect(&mut collector).agents[0].usage.output_since_start,
            Some(10)
        );
    }

    #[test]
    fn another_homes_collection_keeps_this_homes_streams() {
        let f = Fixture::new();
        let path = f.project.join(format!("{SESSION}.jsonl"));
        fs::write(&path, assistant("first", 100)).unwrap();
        let other = Home {
            label: "other".into(),
            path: f.home.path.with_file_name(".claude-other"),
            origin: crate::model::Origin::Named,
        };
        fs::create_dir_all(&other.path).unwrap();
        let mut collector = ClaudeCollector::new();
        f.collect(&mut collector);
        collector.collect(&other, &[]);
        append(&path, &assistant("second", 100));
        assert_eq!(
            f.collect(&mut collector).agents[0].usage.output_since_start,
            Some(10)
        );
    }

    /// A home's roots and children rotate by its own passes: another home's
    /// collection between them takes no turn, so no root goes first always.
    #[test]
    fn a_homes_turn_advances_by_its_own_passes() {
        let f = Fixture::new();
        let other = Home {
            label: "other".into(),
            path: f.home.path.with_file_name(".claude-other"),
            origin: crate::model::Origin::Named,
        };
        fs::create_dir_all(&other.path).unwrap();
        let mut collector = ClaudeCollector::new();
        let mut turns = Vec::new();
        for _ in 0..3 {
            f.collect(&mut collector);
            turns.push(collector.turn);
            collector.collect(&other, &[]);
        }
        assert_eq!(turns, [1, 2, 3]);
    }

    #[test]
    fn row_output_carries_over_a_recreated_stream() {
        let (row, since) = RowOutput::observe(None, 40);
        assert_eq!(since, 0);
        let (row, since) = RowOutput::observe(Some(row), 55);
        assert_eq!(since, 15);
        // The stream was dropped and re-created, counting from zero.
        let (row, since) = RowOutput::observe(Some(row), 0);
        assert_eq!(since, 15);
        let (_, since) = RowOutput::observe(Some(row), 7);
        assert_eq!(since, 22);
    }

    #[test]
    fn repeated_assistant_blocks_use_latest_call_context_not_cumulative_totals() {
        let f = Fixture::new();
        fs::write(
            f.project.join(format!("{SESSION}.jsonl")),
            assistant("message-one", 100).repeat(16),
        )
        .unwrap();
        // Cumulative snapshots are not added to request totals.
        fs::write(
            f.session.join("cost-state.json"),
            "{\"totalInputTokens\":999999}",
        )
        .unwrap();
        let result = f.collect(&mut ClaudeCollector::new());
        let usage = &result.agents[0].usage;
        assert_eq!(usage.input_tokens, Some(170));
        assert_eq!(usage.output_tokens, Some(10));
        assert_eq!(usage.cache_read_tokens, Some(20));
        assert_eq!(usage.cache_write_tokens, Some(50));
        assert_eq!(usage.context_tokens, Some(180));
        assert_eq!(usage.context_observed_at_ms, Some(2000));
        assert_eq!(usage.context_capacity, None);
        assert_eq!(usage.output_since_start, Some(0));
    }

    #[test]
    fn newest_call_and_positive_output_deltas_exclude_history_and_duplicate_blocks() {
        let f = Fixture::new();
        let path = f.project.join(format!("{SESSION}.jsonl"));
        fs::write(&path, assistant("first", 100).repeat(16)).unwrap();
        let mut collector = ClaudeCollector::new();
        let baseline = f.collect(&mut collector);
        assert_eq!(baseline.agents[0].usage.output_since_start, Some(0));
        let mut updated: serde_json::Value =
            serde_json::from_str(&assistant("first", 100)).unwrap();
        updated["message"]["usage"]["output_tokens"] = json!(25);
        let mut newest: serde_json::Value = serde_json::from_str(&assistant("newest", 3)).unwrap();
        newest["timestamp"] = json!(3000);
        newest["message"]["model"] = json!("synthetic[1m]");
        newest["message"]["effort"] = json!("high");
        newest["message"]["content"] = json!([
            {"type":"text","text":"private text must be discarded"},
            {"type":"tool_use","name":"mcp__synthetic__check","input":{"secret":"private tool input"}}
        ]);
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "{updated}\n{updated}\n{newest}\n{newest}").unwrap();
        // A late duplicate of an older call must not replace fresh occupancy.
        file.write_all(assistant("first", 100).as_bytes()).unwrap();
        let result = f.collect(&mut collector);
        let root = &result.agents[0];
        assert_eq!(root.usage.input_tokens, Some(243));
        assert_eq!(root.usage.output_tokens, Some(35));
        assert_eq!(root.usage.context_tokens, Some(83));
        assert_eq!(root.usage.context_observed_at_ms, Some(3000));
        assert_eq!(root.usage.context_capacity, Some(1_000_000));
        assert_eq!(root.usage.output_since_start, Some(25));
        assert_eq!(root.effort.as_deref(), Some("high"));
        assert_eq!(root.model.as_deref(), Some("synthetic[1m]"));
        assert_eq!(root.last_tool.as_deref(), Some("mcp__synthetic__check"));
        let exported = serde_json::to_string(root).unwrap();
        assert!(!exported.contains("private text"));
        assert!(!exported.contains("private tool input"));
        assert_eq!(
            f.collect(&mut collector).agents[0].usage.output_since_start,
            Some(25)
        );
    }

    #[test]
    fn first_poll_partial_record_is_baseline_when_completed_later() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("partial.jsonl");
        fs::write(&path, assistant("old", 4).trim_end()).unwrap();
        let mut stream = Stream::new(StreamKind::RootTranscript);
        let mut out = ProviderResult::default();
        stream.update(&path, &mut Budget::default(), &mut out);
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file).unwrap();
        file.write_all(assistant("new", 5).as_bytes()).unwrap();
        stream.update(&path, &mut Budget::default(), &mut out);
        assert_eq!(stream.data().usage.output_since_start, Some(10));
        assert_eq!(stream.data().usage.output_tokens, Some(20));
    }

    #[test]
    fn shared_conversation_has_one_writer_and_one_set_of_children() {
        let f = Fixture::new();
        fs::write(
            f.project.join(format!("{SESSION}.jsonl")),
            assistant("one", 100),
        )
        .unwrap();
        f.native("child", None, 2000, false);
        fs::write(
            f.session.join("subagents/agent-child.meta.json"),
            json!({"agentType":"reviewer","description":"Check synthetic behavior"}).to_string(),
        )
        .unwrap();
        let mut newest = f.process.clone();
        newest.key.pid += 1;
        newest.key.started += 1;
        newest.started_at_ms = 1500;
        let mut collector = ClaudeCollector::new();
        let result = collector.collect(&f.home, &[f.process.clone(), newest.clone()]);
        assert_eq!(result.agents.len(), 3);
        let shared = result
            .agents
            .iter()
            .find(|a| a.owner == f.process.key)
            .unwrap();
        assert_eq!(shared.shared_with, Some(newest.key));
        assert_eq!(shared.usage.input_tokens, None);
        let writer = result
            .agents
            .iter()
            .find(|a| a.owner == newest.key && a.parent_id.is_none())
            .unwrap();
        assert_eq!(writer.usage.input_tokens, Some(170));
        let child = result
            .agents
            .iter()
            .find(|a| a.parent_id.is_some())
            .unwrap();
        assert_eq!(child.owner, newest.key);
        assert_eq!(child.name, "Check synthetic behavior");
        assert_eq!(child.agent_type.as_deref(), Some("reviewer"));
        newest.suspended = true;
        let result = collector.collect(&f.home, &[f.process.clone(), newest.clone()]);
        assert_eq!(result.agents.len(), 3);
        assert_eq!(
            result
                .agents
                .iter()
                .find(|a| a.owner == newest.key)
                .unwrap()
                .shared_with,
            Some(f.process.key)
        );
        // A later writer incarnation cannot adopt an old child's identity.
        newest.suspended = false;
        newest.started_at_ms = 3000;
        let result = collector.collect(&f.home, &[f.process.clone(), newest]);
        assert_eq!(result.agents.len(), 2);
        assert!(result.agents.iter().all(|a| a.parent_id.is_none()));
    }

    #[test]
    fn registry_metadata_names_versions_shell_and_basename_fallback() {
        let f = Fixture::new();
        let mut root = Root {
            registration: Some(
                serde_json::from_value(json!({
                    "pid":55,"sessionId":SESSION,"name":"Synthetic review","version":"2.1.0",
                    "cwd":"C:/projects/example","status":"shell","statusUpdatedAt":now_ms()
                }))
                .unwrap(),
            ),
            process: f.process.clone(),
            resumed: false,
            session: SESSION.into(),
            evidence: "synthetic".into(),
        };
        let agent = root_agent(&f.home, &root, now_ms());
        assert_eq!(agent.name, "Synthetic review");
        assert_eq!(agent.version.as_deref(), Some("2.1.0"));
        assert_eq!(agent.activity, Activity::Shell);
        assert_eq!((agent.surface, agent.surface_source), (None, None));
        // The entrypoint names the surface, else the kind.
        let reg = root.registration.as_mut().unwrap();
        reg.kind = Some("interactive".into());
        let agent = root_agent(&f.home, &root, now_ms());
        assert_eq!(agent.surface.as_deref(), Some("interactive"));
        assert_eq!(
            agent.surface_source.as_deref(),
            Some(r#"Claude session registration kind "interactive""#)
        );
        root.registration.as_mut().unwrap().entrypoint = Some("t3-code".into());
        let agent = root_agent(&f.home, &root, now_ms());
        assert_eq!(agent.surface.as_deref(), Some("t3-code"));
        assert_eq!(
            agent.surface_source.as_deref(),
            Some(r#"Claude session registration entrypoint "t3-code""#)
        );
        root.registration.as_mut().unwrap().name = None;
        assert_eq!(root_agent(&f.home, &root, now_ms()).name, "example");
        // A verbatim working directory reaches the row without its prefix.
        root.registration.as_mut().unwrap().cwd = Some(r"\\?\C:\Users\u\Projects\thing".into());
        let agent = root_agent(&f.home, &root, now_ms());
        assert_eq!(agent.project.as_deref(), Some(r"C:\Users\u\Projects\thing"));
        assert_eq!(agent.name, "thing");
        root.registration = None;
        assert_eq!(root_agent(&f.home, &root, now_ms()).name, "fixture");
    }

    #[test]
    fn writer_prefers_not_suspended_then_working_then_newest_session_start() {
        let f = Fixture::new();
        let mut older = Root {
            registration: Some(
                serde_json::from_value(
                    json!({"pid":55,"sessionId":SESSION,"status":"busy","startedAt":2000}),
                )
                .unwrap(),
            ),
            process: f.process.clone(),
            resumed: false,
            session: SESSION.into(),
            evidence: "synthetic".into(),
        };
        let mut newer = Root {
            registration: Some(
                serde_json::from_value(
                    json!({"pid":56,"sessionId":SESSION,"status":"idle","startedAt":3000}),
                )
                .unwrap(),
            ),
            process: f.process.clone(),
            resumed: false,
            session: SESSION.into(),
            evidence: "synthetic".into(),
        };
        assert!(writer_rank(&older) > writer_rank(&newer));
        older.process.suspended = true;
        assert!(writer_rank(&older) < writer_rank(&newer));
        older.process.suspended = false;
        newer.registration.as_mut().unwrap().status = Some("busy".into());
        assert!(writer_rank(&older) < writer_rank(&newer));
        older.registration.as_mut().unwrap().started_at = Some(Scalar::Number(4000));
        assert!(writer_rank(&older) > writer_rank(&newer));
    }

    #[test]
    fn a_cut_record_after_the_opening_does_not_hide_new_output() {
        let f = Fixture::new();
        f.native("small", None, 2000, false);
        let path = f.session.join("subagents/agent-small.jsonl");
        let mut stream = Stream::new(StreamKind::Transcript);
        let mut out = ProviderResult::default();
        stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);

        // A later attachment can have a newer date than the model call
        // that is still arriving. It cannot date the opening history.
        append(&path, &filler(3000, 60_000));
        append(&path, &filler(3000, 10_000));
        append(&path, &filler(6000, 4000));
        let mut startup = roomy_startup();
        startup.history.remaining = 0;
        let mut budget = Budget {
            remaining: 512,
            ..Budget::default()
        };
        stream.update_scoped(&path, &mut budget, &mut startup, &mut out);
        stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
        append(&path, &call("new", 5000, "test-model", 100));
        stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
        assert_eq!(stream.data().usage.output_since_start, Some(10));
    }

    #[test]
    fn a_small_first_read_can_defer_the_date_without_counting_a_copy() {
        for suffix in ["", "{\"type\":\"custom-title\",\"customTitle\":\"demo\"}\n"] {
            let f = Fixture::new();
            f.native("small", None, 2000, false);
            let path = f.session.join("subagents/agent-small.jsonl");
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            write!(
                file,
                "{}{}{suffix}",
                filler(3000, 70_000),
                filler(6000, 4000)
            )
            .unwrap();
            drop(file);
            let mut stream = Stream::new(StreamKind::Transcript);
            let mut out = ProviderResult::default();
            let mut startup = roomy_startup();
            startup.history.remaining = 0;
            let mut budget = Budget {
                remaining: 512,
                ..Budget::default()
            };
            stream.update_scoped(&path, &mut budget, &mut startup, &mut out);
            assert_ne!(stream.data().last_at, Some(6000));
            stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
            assert_eq!(stream.data().last_at, Some(6000));
            assert_eq!(stream.data().first_at, Some(2000));
            // A re-appended call from before that date is still history.
            append(&path, &call("copy", 5000, "test-model", 100));
            append(&path, &call("new", 7000, "test-model", 100));
            stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
            assert_eq!(stream.data().usage.output_since_start, Some(10));
        }
    }

    #[test]
    fn child_tools_stay_inside_the_opening_sample_window_even_after_compaction() {
        for (tail, expected) in [(43_000, Some("Read")), (53_000, None)] {
            let f = Fixture::new();
            f.native("small", None, 2000, false);
            let path = f.session.join("subagents/agent-small.jsonl");
            append(&path, &filler(3000, 60_000));
            append(&path, &tool_call("first", 5000, "Read"));
            let note = json!({"type":"attachment","attachment":{"content":"x".repeat(tail)}});
            append(&path, &format!("{note}\n"));
            append(&path, &boundary(6000, 200));
            append(&path, &call("final", 7000, "synthetic", 300));

            let mut stream = Stream::new(StreamKind::Transcript);
            let mut out = ProviderResult::default();
            let mut budget = Budget {
                remaining: 640,
                ..Budget::default()
            };
            stream.update_scoped(&path, &mut budget, &mut roomy_startup(), &mut out);
            assert_eq!(stream.data().last_tool.as_deref(), expected, "tail {tail}");
            assert_eq!(stream.data().last_at, Some(7000));
            assert_eq!(stream.data().usage.context_tokens, Some(1410));
        }
    }

    // Append before the first sample has caught up. Its last line can also
    // be split across writes, and the next scan can be short of bytes too.
    fn resume_child(opening: &str, last: &str, update: &str, check: impl Fn(&StreamData)) {
        for (share, history, split, defer_again) in [
            (512, 0, last.len(), false),
            (512, 4096, last.len() / 2, false),
            (0, 0, last.len() / 2, true),
            (512, 0, last.len(), true),
        ] {
            let f = Fixture::new();
            f.native("small", None, 2000, false);
            let path = f.session.join("subagents/agent-small.jsonl");
            append(&path, opening);
            append(&path, &last[..split]);
            let mut stream = Stream::new(StreamKind::Transcript);
            let mut out = ProviderResult::default();
            let mut budget = Budget {
                remaining: share,
                ..Budget::default()
            };
            stream.update_scoped(&path, &mut budget, &mut history_budget(history), &mut out);
            append(&path, &last[split..]);
            append(&path, update);
            if defer_again {
                budget.remaining = 512;
                stream.update_scoped(&path, &mut budget, &mut history_budget(0), &mut out);
            }
            stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
            let child = stream.data();
            check(&child);
            let previous = child.usage.output_since_start.unwrap();
            append(&path, &tool_call("third", 12_000, "Write"));
            stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
            assert_eq!(stream.data().usage.output_since_start, Some(previous + 10));
        }
    }

    #[test]
    fn a_tool_before_a_large_result_survives_a_deferred_first_scan() {
        let opening = filler(3000, 60_000) + &filler(4000, 56_000);
        let last = tool_call("first", 5000, "Read");
        for size in [52_000, 90_000] {
            let result = json!({"type":"attachment","attachment":{"content":"x".repeat(size)}});
            let update = tool_call("second", 10_000, "Edit") + &format!("{result}\n");
            resume_child(&opening, &last, &update, |child| {
                assert_eq!(child.last_tool.as_deref(), Some("Edit"));
                assert_eq!(child.usage.output_since_start, Some(10));
            });
        }
    }

    #[test]
    fn a_result_larger_than_one_read_does_not_hide_a_half_written_call() {
        let f = Fixture::new();
        f.native("small", None, 2000, false);
        let path = f.session.join("subagents/agent-small.jsonl");
        let mut stream = Stream::new(StreamKind::Transcript);
        let mut out = ProviderResult::default();
        stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);

        let call = tool_call("second", 10_000, "Edit");
        let (start, rest) = call.split_at(call.len() / 2);
        append(&path, start);
        stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
        append(&path, rest);
        let result = json!({"type":"attachment","attachment":{"content":"x".repeat(90_000)}});
        append(&path, &format!("{result}\n"));
        stream.update_scoped(&path, &mut small_share(), &mut history_budget(0), &mut out);
        stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
        let child = stream.data();
        assert_eq!(child.last_tool.as_deref(), Some("Edit"));
        assert_eq!(child.usage.output_since_start, Some(10));
    }

    #[test]
    fn a_copy_after_a_deferred_first_scan_is_not_new_output() {
        let call = tool_call("first", 5000, "Read");
        let opening = filler(3000, 60_000) + &call + &filler(6000, 60_000);
        resume_child(&opening, &filler(7000, 140), &call, |child| {
            assert_eq!(child.usage.output_since_start, Some(0));
        });
    }

    #[test]
    fn a_delayed_sample_keeps_tool_order_and_ignores_copied_usage() {
        for (append_at, expected, total) in [
            (None, "Edit", 10),
            (Some(6000), "Write", 10),
            (Some(6001), "Write", 20),
        ] {
            let f = Fixture::new();
            f.native("small", None, 2000, false);
            let path = f.session.join("subagents/agent-small.jsonl");
            append(&path, &filler(3000, 60_000));
            append(&path, &filler(4000, 20_000));
            append(&path, &tool_call("first", 6000, "Read"));
            append(&path, &tool_call("second", 6000, "Edit"));
            let note = json!({"type":"attachment","attachment":{"content":"x".repeat(1200)}});
            append(&path, &format!("{note}\n"));

            let mut stream = Stream::new(StreamKind::Transcript);
            let mut out = ProviderResult::default();
            let mut budget = Budget {
                remaining: 512,
                ..Budget::default()
            };
            stream.update_scoped(&path, &mut budget, &mut history_budget(0), &mut out);
            assert!(stream.data().last_tool.is_none());
            let mut next = small_share();
            if let Some(at) = append_at {
                append(&path, &tool_call("third", at, "Write"));
            } else {
                // The home can stay just as busy on the next scan.
                next.remaining = 512;
            }
            stream.update_scoped(&path, &mut next, &mut roomy_startup(), &mut out);
            assert_eq!(stream.data().last_tool.as_deref(), Some(expected));
            assert_eq!(stream.data().last_at, Some(append_at.unwrap_or(6000)));
            // A new ID no newer than the opening calls can be a copy.
            assert_eq!(stream.data().usage.output_since_start, Some(total - 10));
            append(&path, &call("new", 7000, "synthetic", 100));
            stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
            assert_eq!(stream.data().usage.output_since_start, Some(total));
        }
    }

    #[test]
    fn fresh_large_record_is_not_discarded_as_bootstrap_history() {
        for record_size in [50 * 1024, MAX_RECORD] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("synthetic.jsonl");
            fs::write(&path, assistant("old", 10)).unwrap();
            let mut stream = Stream::new(StreamKind::RootTranscript);
            let mut out = ProviderResult::default();
            stream.update(&path, &mut Budget::default(), &mut out);
            let mut value: serde_json::Value =
                serde_json::from_str(&assistant("fresh", 200)).unwrap();
            value["timestamp"] = json!(6000);
            value["message"]["model"] = json!("fresh-model");
            value["message"]["content"] = json!("");
            let padding = record_size - serde_json::to_vec(&value).unwrap().len();
            value["message"]["content"] = json!("x".repeat(padding));
            let record = serde_json::to_vec(&value).unwrap();
            assert_eq!(record.len(), record_size);
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(&record).unwrap();
            file.write_all(b"\n").unwrap();
            for _ in 0..2 {
                let mut budget = Budget {
                    remaining: STREAM_READ_BYTES,
                    ..Budget::default()
                };
                stream.update(&path, &mut budget, &mut out);
            }
            assert!(stream.state.complete);
            assert!(!stream.state.history_omitted);
            assert_eq!(stream.state.last_at, Some(6000));
            assert_eq!(stream.state.model.as_deref(), Some("fresh-model"));
            assert_eq!(stream.data().usage.input_tokens, Some(350));
        }
    }

    #[test]
    fn stream_incremental_partial_shrink_and_replacement_recover() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("synthetic.jsonl");
        let mut stream = Stream::new(StreamKind::Transcript);
        let mut out = ProviderResult::default();
        let record = assistant("a", 10);
        fs::write(&path, record.trim_end()).unwrap();
        stream.update(&path, &mut Budget::default(), &mut out);
        assert!(!stream.data().complete);
        assert_eq!(stream.data().usage.input_tokens, None);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        stream.update(&path, &mut Budget::default(), &mut out);
        assert_eq!(stream.data().usage.input_tokens, Some(80));
        let mut budget = Budget::default();
        stream.update(&path, &mut budget, &mut out);
        assert!(
            CYCLE_BYTES - budget.remaining <= 128,
            "unchanged streams only validate bounded tail bytes"
        );
        fs::write(&path, assistant("b", 1)).unwrap();
        stream.update(&path, &mut Budget::default(), &mut out);
        assert_eq!(stream.data().usage.input_tokens, Some(71));
        let replacement = tmp.path().join("replacement");
        fs::write(&replacement, assistant("c", 300)).unwrap();
        fs::remove_file(&path).unwrap();
        fs::rename(replacement, &path).unwrap();
        stream.update(&path, &mut Budget::default(), &mut out);
        assert_eq!(stream.data().usage.input_tokens, Some(370));
    }

    #[test]
    fn oversized_records_skip_without_huge_buffers_and_recover_recent_metadata_immediately() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("synthetic.jsonl");
        fs::write(
            &path,
            format!(
                "{{\"ignored\":\"{}\"}}\n{}",
                "x".repeat(CYCLE_BYTES + 100),
                assistant("after", 5)
            ),
        )
        .unwrap();
        let mut stream = Stream::new(StreamKind::RootTranscript);
        let mut out = ProviderResult::default();
        let mut budget = Budget::default();
        stream.update(&path, &mut budget, &mut out);
        assert!(CYCLE_BYTES - budget.remaining <= RECENT_BYTES);
        assert!(stream.partial.len() <= MAX_RECORD);
        assert!(stream.data().complete);
        assert_eq!(stream.data().usage.input_tokens, Some(75));
        assert!(stream.data().history_omitted);
        assert!(!stream.data().invalid);
        assert!(stream.partial.len() <= MAX_RECORD);
    }

    fn huge_first_record(path: &Path, bytes: usize, agent: &str, started: u64) {
        let mut file = File::create(path).unwrap();
        file.write_all(
            b"{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"",
        )
        .unwrap();
        let block = [b'x'; 8192];
        let mut remaining = bytes;
        while remaining > 0 {
            let take = remaining.min(block.len());
            file.write_all(&block[..take]).unwrap();
            remaining -= take;
        }
        // All run identity fields deliberately follow the giant ignored value.
        write!(file, "\"}}]}},\"sessionId\":\"{SESSION}\",\"agentId\":\"{agent}\",\"timestamp\":{started}}}\n{}", assistant("fresh-after-huge",5)).unwrap();
    }

    #[test]
    fn huge_first_root_does_not_starve_second_root_or_child_metadata() {
        let f = Fixture::new();
        huge_first_record(
            &f.project.join(format!("{SESSION}.jsonl")),
            17 * 512 * 1024,
            "unused",
            2000,
        );
        f.native("native-child", None, 2000, false);
        f.workflow(
            "running",
            "{\"type\":\"started\",\"key\":\"one\",\"agentId\":\"child\"}\n",
        );
        const SECOND: &str = "22222222-2222-4333-8444-555555555555";
        fs::write(
            f.project.join(format!("{SECOND}.jsonl")),
            assistant("second-fresh", 200),
        )
        .unwrap();
        let mut second = f.process.clone();
        second.key.pid += 1;
        second.key.started += 1;
        second.args[1] = SECOND.into();
        let mut collector = ClaudeCollector::new();
        let result = collector.collect(&f.home, &[f.process.clone(), second]);
        let roots: Vec<_> = result
            .agents
            .iter()
            .filter(|a| a.parent_id.is_none())
            .collect();
        assert_eq!(roots.len(), 2);
        assert_eq!(
            roots
                .iter()
                .find(|a| a.conversation.session_id == SESSION)
                .unwrap()
                .usage
                .input_tokens,
            Some(75)
        );
        assert_eq!(
            roots
                .iter()
                .find(|a| a.conversation.session_id == SECOND)
                .unwrap()
                .usage
                .input_tokens,
            Some(270)
        );
        assert_eq!(
            result.agents.len(),
            4,
            "both native/workflow metadata discovered before the root log"
        );
        assert!(
            !result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("collection read budget exhausted")
                    || d.message.contains("metadata omitted"))
        );
        assert!(
            STARTUP_BYTES - collector.startup.headers.remaining < 1024,
            "only small child identity headers use the identity allowance"
        );
        assert_eq!(collector.startup.history.remaining, STARTUP_BYTES);
    }

    #[test]
    fn eight_and_half_mib_child_header_streams_identity_at_end_without_retaining_content() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("synthetic.jsonl");
        huge_first_record(&path, 17 * 512 * 1024, "huge-child", 2000);
        let mut stream = Stream::new(StreamKind::Transcript);
        let mut out = ProviderResult::default();
        let mut startup = roomy_startup();
        let mut budget = Budget::default();
        let began = Instant::now();
        stream.update_scoped(&path, &mut budget, &mut startup, &mut out);
        assert_eq!(stream.state.session.as_deref(), Some(SESSION));
        assert_eq!(stream.state.agent_id.as_deref(), Some("huge-child"));
        assert_eq!(stream.state.first_at, Some(2000));
        assert_eq!(stream.data().usage.input_tokens, Some(75));
        assert!(STARTUP_BYTES - startup.headers.remaining < 9 * 1024 * 1024);
        assert_eq!(startup.history.remaining, STARTUP_BYTES);
        assert!(CYCLE_BYTES - budget.remaining <= RECENT_BYTES);
        assert!(stream.partial.is_empty());
        assert!(stream.partial.capacity() <= MAX_RECORD);
        assert!(stream.tail.bytes.len() <= 128);
        assert_eq!(stream.messages.len(), 1);
        let mut next_startup = StartupBudget::default();
        stream.update_scoped(&path, &mut Budget::default(), &mut next_startup, &mut out);
        assert_eq!(
            next_startup.bytes_read(),
            0,
            "successful header identity is cached"
        );
        eprintln!(
            "8.5 MiB selective child probe: {:?}, startup bytes={}, steady bytes={}",
            began.elapsed(),
            startup.bytes_read(),
            CYCLE_BYTES - budget.remaining
        );
    }

    #[test]
    fn over_limit_or_deferred_child_identity_never_comes_from_recent_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("synthetic.jsonl");
        huge_first_record(&path, STARTUP_BYTES + 1024, "huge-child", 500);
        writeln!(
            fs::OpenOptions::new().append(true).open(&path).unwrap(),
            "{}",
            json!({"type":"user","sessionId":SESSION,"agentId":"huge-child","timestamp":5000})
        )
        .unwrap();
        let mut stream = Stream::new(StreamKind::Transcript);
        let mut out = ProviderResult::default();
        let mut startup = roomy_startup();
        stream.update_scoped(&path, &mut Budget::default(), &mut startup, &mut out);
        assert_eq!(startup.headers.remaining, 0);
        assert_eq!(stream.state.first_at, None);
        assert_eq!(stream.data().usage.input_tokens, Some(75));
        let mut next_startup = StartupBudget::default();
        stream.update_scoped(&path, &mut Budget::default(), &mut next_startup, &mut out);
        assert_eq!(
            next_startup.bytes_read(),
            0,
            "unchanged over-limit headers cache unknown"
        );
        // Appends cannot shrink the original header: a growing child is not
        // probed again, so it cannot spend every cycle's header allowance.
        writeln!(
            fs::OpenOptions::new().append(true).open(&path).unwrap(),
            "{}",
            json!({"type":"user","sessionId":SESSION,"agentId":"huge-child","timestamp":6000})
        )
        .unwrap();
        let mut grown = StartupBudget::default();
        stream.update_scoped(&path, &mut Budget::default(), &mut grown, &mut out);
        assert_eq!(grown.bytes_read(), 0, "growing over-limit header");
        let mut deferred = Stream::new(StreamKind::Transcript);
        let mut expired = roomy_startup();
        expired.headers.time = Duration::ZERO;
        deferred.update_scoped(&path, &mut Budget::default(), &mut expired, &mut out);
        assert_eq!(expired.bytes_read(), 0);
        assert_eq!(deferred.state.first_at, None);
        assert_eq!(deferred.data().usage.input_tokens, Some(75));
    }

    #[test]
    fn startup_header_budget_is_shared_and_deferred_child_recovers_next_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.jsonl");
        let b = tmp.path().join("b.jsonl");
        for path in [&a, &b] {
            huge_first_record(path, 17 * 512 * 1024, "large-child", 2000);
        }
        let mut first = Stream::new(StreamKind::Transcript);
        let mut second = Stream::new(StreamKind::Transcript);
        let mut out = ProviderResult::default();
        let mut budget = Budget::default();
        let mut startup = roomy_startup();
        first.update_scoped(&a, &mut budget, &mut startup, &mut out);
        second.update_scoped(&b, &mut budget, &mut startup, &mut out);
        assert_eq!(first.state.first_at, Some(2000));
        assert_eq!(second.state.first_at, None);
        assert_eq!(
            startup.headers.remaining, 0,
            "all child streams share one 16 MiB header allowance"
        );
        assert!(CYCLE_BYTES - budget.remaining <= 2 * RECENT_BYTES);
        let mut next = roomy_startup();
        second.update_scoped(&b, &mut Budget::default(), &mut next, &mut out);
        assert_eq!(second.state.first_at, Some(2000));
        let read = next.bytes_read();
        first.update_scoped(&a, &mut Budget::default(), &mut next, &mut out);
        assert_eq!(
            next.bytes_read(),
            read,
            "the successful first child stays cached"
        );
    }

    #[test]
    fn desktop_helpers_are_never_cli_owners_even_with_uuid_arguments() {
        let mut f = Fixture::new();
        f.process.executable = PathBuf::from("C:/Program Files/WindowsApps/Claude/claude.exe");
        assert!(f.collect(&mut ClaudeCollector::new()).agents.is_empty());
        f.process.executable = PathBuf::from("C:/Claude/claude.exe");
        f.process.args.push("--type=renderer".into());
        assert!(f.collect(&mut ClaudeCollector::new()).agents.is_empty());
        assert!(argument_session(&["--resume".into(), "latest".into()]).is_none());
        assert!(
            argument_session(&["--resume".into(), SESSION.into()])
                .unwrap()
                .1
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_registration_requires_exact_native_ticks_and_reports_activity() {
        let mut f = Fixture::new();
        f.process.args.clear();
        fs::create_dir_all(f.home.path.join("sessions")).unwrap();
        fs::write(f.home.path.join("sessions/55.json"), json!({"pid":55,"procStart":900,"sessionId":SESSION,"cwd":"/fixture","status":"busy","statusUpdatedAt":1_500}).to_string()).unwrap();
        let result = f.collect(&mut ClaudeCollector::new());
        assert_eq!(result.agents.len(), 1);
        assert_eq!(result.agents[0].activity, Activity::Working);
        assert_eq!(result.agents[0].activity_since_ms, Some(1_500));
        // The registration's time is not that of the stop.
        f.process.suspended = true;
        let stopped = f.collect(&mut ClaudeCollector::new());
        assert_eq!(stopped.agents[0].activity, Activity::Suspended);
        assert_eq!(stopped.agents[0].activity_since_ms, None);
        f.process.suspended = false;
        f.process.key.started += 1;
        assert!(f.collect(&mut ClaudeCollector::new()).agents.is_empty());
    }

    #[test]
    fn unchanged_bad_registrations_leave_room_to_discover_a_new_child() {
        for (count, bytes) in [(MAX_FILES, 1), (CYCLE_BYTES / MAX_RECORD, MAX_RECORD)] {
            let f = Fixture::new();
            register(&f, json!({"pid":55,"procStart":"900","sessionId":SESSION}));
            let malformed = vec![b'{'; bytes];
            for i in 0..count {
                fs::write(f.home.path.join(format!("sessions/z{i}.json")), &malformed).unwrap();
            }
            let mut collector = ClaudeCollector::new();
            let processes = std::slice::from_ref(&f.process);
            let first = collector.collect_with(&f.home, processes, &[], 2_000);
            assert_eq!(first.agents.len(), 1);
            f.native("arrived", None, 1500, false);
            let result = collector.collect_with(&f.home, processes, &[], 3_000);
            assert!(
                result
                    .agents
                    .iter()
                    .any(|a| a.child_id.as_deref() == Some("arrived")),
                "{count} bad registrations consumed the child's allowance"
            );
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|d| d.message.contains("unknown schema"))
            );
            let bad = result.verdicts.iter().filter(|v| {
                v.status == VerdictStatus::Unknown && v.reason.contains("invalid JSON")
            });
            assert_eq!(bad.count(), count);
        }
    }

    #[test]
    fn a_cached_bad_registration_alone_keeps_startup_arguments_in_doubt() {
        let f = Fixture::new();
        let dir = f.home.path.join("sessions");
        register(&f, json!({}));
        fs::write(dir.join("0.json"), "{").unwrap();
        let mut collector = ClaudeCollector::new();
        assert!(f.collect(&mut collector).agents.is_empty());

        // The retry reads the repaired first file. Only the cached failure remains.
        let other = json!({"pid":66,"procStart":"901","sessionId":SESSION});
        fs::write(dir.join("0.json"), other.to_string()).unwrap();
        let partial = f.collect(&mut collector);
        assert!(partial.agents.is_empty());
        assert!(partial.verdicts.iter().any(|v| {
            v.subject == "registration 55.json" && v.status == VerdictStatus::Unknown
        }));
        assert!(
            partial
                .diagnostics
                .iter()
                .any(|d| d.message.contains("unknown schema"))
        );

        fs::remove_file(dir.join("55.json")).unwrap();
        let complete = f.collect(&mut collector);
        assert_eq!(complete.agents.len(), 1);
        assert_eq!(complete.agents[0].conversation.session_id, SESSION);
    }

    #[test]
    fn repairing_a_bad_registration_replaces_uncertainty_even_with_the_same_stamp() {
        let f = Fixture::new();
        let resumed = "22222222-2222-4222-8222-222222222222";
        let fixed = json!({"pid":55,"procStart":"900","sessionId":resumed}).to_string();
        let dir = f.home.path.join("sessions");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("55.json");
        fs::write(&path, vec![b'{'; fixed.len()]).unwrap();
        fs::write(dir.join("0.json"), "{").unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let mut collector = ClaudeCollector::new();
        for _ in 0..2 {
            // The bad registration keeps even the startup session uncertain.
            let result = f.collect(&mut collector);
            assert!(result.agents.is_empty());
            assert!(
                result
                    .verdicts
                    .iter()
                    .any(|v| v.subject == "registration 55.json"
                        && v.status == VerdictStatus::Unknown
                        && v.reason.contains("invalid JSON"))
            );
        }

        fs::write(&path, &fixed).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        for _ in 0..2 {
            let result = f.collect(&mut collector);
            if let Some(row) = result.agents.first() {
                assert_eq!(row.conversation.session_id, resumed);
                assert_eq!(result.agents.len(), 1);
                return;
            }
        }
        panic!("the repaired registration was never reconsidered");
    }

    #[test]
    fn a_live_registration_survives_a_cold_scan_with_a_full_byte_budget_of_bad_records() {
        let f = Fixture::new();
        const RESUMED: &str = "22222222-2222-4222-8222-222222222222";
        register(
            &f,
            json!({"pid":55, "procStart":"900", "sessionId":RESUMED}),
        );
        let malformed = vec![b'{'; MAX_RECORD];
        for n in 0..CYCLE_BYTES / MAX_RECORD {
            fs::write(f.home.path.join(format!("sessions/0{n}.json")), &malformed).unwrap();
        }

        let result = ClaudeCollector::new().collect_with(
            &f.home,
            std::slice::from_ref(&f.process),
            &[],
            2_000,
        );
        assert_eq!(result.agents.len(), 1);
        assert_eq!(result.agents[0].conversation.session_id, RESUMED);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("collection budget exhausted"))
        );
    }

    #[test]
    fn a_live_registration_precedes_unreadable_history_in_the_read_budget() {
        let f = Fixture::new();
        const RESUMED: &str = "22222222-2222-4222-8222-222222222222";
        register(
            &f,
            json!({"pid":55, "procStart":"900", "sessionId":RESUMED}),
        );
        for n in 0..MAX_FILES {
            fs::write(f.home.path.join(format!("sessions/0{n}.json")), "{").unwrap();
        }
        // More live processes than the lookup limit. The directory cannot
        // be scanned completely in either process enumeration order.
        let mut processes = vec![f.process.clone()];
        for n in 0..MAX_FILES {
            let mut other = f.process.clone();
            other.key.pid = 60_000 + n as u32;
            other.args.clear();
            processes.push(other);
        }
        for _ in 0..2 {
            let result = ClaudeCollector::new().collect_with(&f.home, &processes, &[], 2_000);
            let sessions: Vec<_> = result
                .agents
                .iter()
                .map(|agent| agent.conversation.session_id.as_str())
                .collect();
            assert_eq!(sessions, [RESUMED]);
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|d| d.message.contains("metadata is incomplete"))
            );
            processes.reverse();
        }
    }

    #[test]
    fn a_live_registration_outside_the_listing_still_needs_its_creation_identity() {
        let mut f = Fixture::new();
        let dir = f.home.path.join("sessions");
        fs::create_dir(&dir).unwrap();
        for n in 0..MAX_ENTRIES + 2 {
            let pid = 10_000 + n;
            fs::write(
                dir.join(format!("{pid}.json")),
                json!({"pid":pid,"procStart":"900","sessionId":SESSION}).to_string(),
            )
            .unwrap();
        }
        // Pick a name beyond the prefix on this filesystem, without relying
        // on creation order or changing the directory after the listing.
        let path = fs::read_dir(&dir)
            .unwrap()
            .nth(MAX_ENTRIES)
            .unwrap()
            .unwrap()
            .path();
        f.process.key.pid = path.file_stem().unwrap().to_str().unwrap().parse().unwrap();
        let mut collector = ClaudeCollector::new();
        let mut collect = |f: &Fixture| {
            collector.collect_with(&f.home, std::slice::from_ref(&f.process), &[], 2_000)
        };
        let result = collect(&f);
        assert_eq!(result.agents.len(), 1);
        assert_eq!(result.agents[0].owner, f.process.key);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("directory entry limit"))
        );
        // The name is a read priority, never evidence. The incomplete
        // directory also cannot justify using the startup arguments.
        f.process.key.started += 1;
        assert!(collect(&f).agents.is_empty());
        f.process.key.started -= 1;
        fs::remove_file(path).unwrap();
        assert!(collect(&f).agents.is_empty());
    }

    #[test]
    fn a_session_whose_environment_names_its_home_keeps_progressing_beside_many_unplaced() {
        let f = Fixture::new();
        let copy = Home {
            label: "copy".into(),
            path: f._tmp.path().join("copy"),
            origin: crate::model::Origin::Named,
        };
        let homes = [f.home.clone(), copy.clone()];
        // As many CLIs as a home's per-cycle file limit, their environment
        // unknown and each registered in both homes, so shown in none.
        let mut processes: Vec<ProcessInfo> = (0..MAX_FILES as u32)
            .map(|n| {
                let mut p = f.process.clone();
                p.key.pid = 10_000 + n;
                p.args.clear();
                p.provider_home = None;
                for home in &homes {
                    let sessions = home.path.join("sessions");
                    fs::create_dir_all(&sessions).unwrap();
                    fs::write(
                        sessions.join(format!("{}.json", p.key.pid)),
                        json!({"pid":p.key.pid,"procStart":"900","sessionId":SESSION}).to_string(),
                    )
                    .unwrap();
                }
                p
            })
            .collect();
        // One more session whose environment names the home. Its
        // registration sorts after theirs, and it has no CLI arguments.
        let mut named = f.process.clone();
        named.args.clear();
        register(
            &f,
            json!({"pid":55,"procStart":"900","sessionId":SESSION,"status":"busy","statusUpdatedAt":now_ms()}),
        );
        processes.push(named);
        let mut collector = ClaudeCollector::new();
        let mut cycles = Vec::new();
        for _ in 0..4 {
            let mut cycle = processes.clone();
            for home in &homes {
                collector.read_registrations(home, &cycle);
            }
            let pass = crate::homes::PassHomes {
                read: homes.to_vec(),
                unknown: Vec::new(),
            };
            let unplaced = collector.place(&pass, &mut cycle);
            let (mut shown, mut unknown, mut limited) = (false, false, false);
            for home in &homes {
                let result = collector.collect(home, &cycle);
                shown |= result
                    .agents
                    .iter()
                    .any(|row| row.owner.pid == 55 && row.child_id.is_none());
                unknown |= result.verdicts.iter().any(|v| {
                    v.process.is_some_and(|key| key.pid == 55)
                        && v.status == VerdictStatus::Unknown
                        && v.reason.contains("incomplete")
                });
                limited |= result
                    .diagnostics
                    .iter()
                    .any(|d| d.message.contains("metadata file limit reached"));
            }
            cycles.push((shown, unknown, limited, unplaced.len()));
        }
        // The known home gets its registration even in the limited first
        // pass. Unchanged files cost no reads on the following passes.
        assert_eq!(cycles[0], (true, false, true, MAX_FILES));
        assert_eq!(cycles[1..], [(true, false, false, MAX_FILES); 3]);
    }

    #[test]
    fn a_process_is_shown_only_in_the_home_its_environment_selects() {
        let mut f = Fixture::new();
        register(
            &f,
            json!({"pid":55,"procStart":"900","sessionId":SESSION,"status":"busy","statusUpdatedAt":now_ms()}),
        );
        // Its own home: shown.
        assert_eq!(f.collect(&mut ClaudeCollector::new()).agents.len(), 1);
        // A copy of a home, registration included, is another home: the
        // registration there is refused, and so are the CLI arguments.
        f.process.provider_home = Some(crate::model::ProcessHome::Resolved(
            f._tmp.path().join("other-home"),
        ));
        let result = f.collect(&mut ClaudeCollector::new());
        assert!(result.agents.is_empty());
        assert!(
            result
                .verdicts
                .iter()
                .any(|v| v.status == VerdictStatus::Rejected
                    && v.reason.contains("belongs to another home")),
            "{:?}",
            result.verdicts
        );
        // An unknown home: its registration places it, before collection.
        f.process.provider_home = None;
        let place = |f: &Fixture| {
            let mut collector = ClaudeCollector::new();
            let mut processes = [f.process.clone()];
            collector.read_registrations(&f.home, &processes);
            let pass = crate::homes::PassHomes {
                read: vec![f.home.clone()],
                unknown: Vec::new(),
            };
            let unplaced = collector.place(&pass, &mut processes);
            assert!(unplaced.is_empty());
            let result = collector.collect(&f.home, &processes);
            (processes[0].provider_home.clone(), result.agents.len())
        };
        let placed = crate::model::ProcessHome::Resolved(f.home.path.clone());
        assert_eq!(place(&f), (Some(placed), 1));
        // Without one, its arguments alone place it nowhere.
        fs::remove_file(f.home.path.join("sessions/55.json")).unwrap();
        assert_eq!(place(&f), (None, 0));
    }

    fn register(f: &Fixture, value: serde_json::Value) {
        fs::create_dir_all(f.home.path.join("sessions")).unwrap();
        crate::providers::rewrite(
            &f.home
                .path
                .join(format!("sessions/{}.json", f.process.key.pid)),
            &value.to_string(),
        );
    }

    fn transcript(f: &Fixture, records: &[String]) -> PathBuf {
        let path = f.project.join(format!("{SESSION}.jsonl"));
        fs::write(&path, records.concat()).unwrap();
        path
    }

    fn call(id: &str, at: u64, model: &str, input: u64) -> String {
        format!(
            "{}\n",
            json!({"type":"assistant","timestamp":at,"message":{"id":id,"model":model,
                "content":[{"type":"text","text":"ignored"}],
                "usage":{"input_tokens":input,"cache_read_input_tokens":1000,"cache_creation_input_tokens":100,"output_tokens":10}}})
        )
    }

    fn tool_call(id: &str, at: u64, tool: &str) -> String {
        let mut record: serde_json::Value =
            serde_json::from_str(&call(id, at, "synthetic", 300)).unwrap();
        record["message"]["content"] = json!([{"type":"tool_use","name":tool,"input":{}}]);
        format!("{record}\n")
    }

    fn boundary(at: u64, post: u64) -> String {
        format!(
            "{}\n",
            json!({"type":"system","subtype":"compact_boundary","timestamp":at,"content":"ignored",
                "compactMetadata":{"trigger":"manual","preTokens":999_999,"postTokens":post,"preservedSegment":{"x":"y"}}})
        )
    }

    fn filler(at: u64, bytes: usize) -> String {
        format!(
            "{}\n",
            json!({"type":"attachment","timestamp":at,"attachment":{"content":"x".repeat(bytes)}})
        )
    }

    /// Replays a fixture in the layout `tools/debug/capture.py` writes, built by
    /// hand from invented IDs, sizes, times and usage counts.
    fn replay_fixture(name: &str) -> (ClaudeCollector, Home, ProcessInfo, serde_json::Value) {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/claude")
            .join(name);
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("fixture.json")).unwrap()).unwrap();
        let process = &manifest["process"];
        let info = ProcessInfo {
            key: ProcessKey {
                pid: process["pid"].as_u64().unwrap() as u32,
                started: process["started"].as_u64().unwrap(),
            },
            parent_pid: None,
            launcher: None,
            executable: PathBuf::from(process["executable"].as_str().unwrap()),
            args: process["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap().to_owned())
                .collect(),
            cwd: None,
            started_at_ms: process["started_at_ms"].as_u64().unwrap(),
            start_uncertainty_ms: process["start_uncertainty_ms"].as_u64().unwrap_or(0),
            cpu_percent: None,
            rss_bytes: 1,
            suspended: false,
            provider_home: Some(crate::model::ProcessHome::Resolved(dir.join("claude"))),
        };
        let mut collector = ClaudeCollector::new();
        let domain = &manifest["pid_domain"];
        if domain.is_object() {
            collector.domain = PidDomain {
                platform: if domain["platform"] == "linux" {
                    "linux"
                } else {
                    "win32"
                },
                host: domain["host"].as_str().map(str::to_owned),
                namespace: domain["namespace"].as_str().map(str::to_owned),
            };
        }
        let home = Home {
            label: "synthetic".into(),
            path: dir.join("claude"),
            origin: crate::model::Origin::Named,
        };
        (collector, home, info, manifest)
    }

    #[test]
    fn compacted_sdk_session_shows_post_compaction_context_and_capacity() {
        // After a manual compaction the transcript ends in about 114 KiB of
        // records without a call, so the 48 KiB recent sample holds none. The
        // newest call (60,000 tokens) predates the boundary (postTokens
        // 15,000): the context comes from the boundary, the model from the
        // call, and the capacity from the model table. The boundary lies
        // beyond the first 64 KiB bootstrap chunk, and a record straddles
        // that chunk's start, so the search reads a second chunk through its
        // carry.
        let (mut collector, home, process, manifest) = replay_fixture("compacted-sdk-session");
        assert_eq!(manifest["registration_matched_live_process"], true);
        let result = collector.collect_with(&home, std::slice::from_ref(&process), &[], now_ms());
        assert_eq!(result.agents.len(), 1, "{:#?}", result.verdicts);
        let root = &result.agents[0];
        assert_eq!(root.evidence, registration_evidence(&collector.domain));
        assert_eq!(root.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(root.usage.context_tokens, Some(15_000));
        assert!(
            root.usage
                .context_source
                .as_deref()
                .unwrap()
                .contains("compact boundary postTokens before the recent sample")
        );
        assert_eq!(root.usage.context_capacity, Some(1_000_000));
        assert!(
            root.usage
                .context_capacity_source
                .as_deref()
                .unwrap()
                .contains("claude-opus-5-5")
        );
        assert_eq!(root.usage.output_since_start, Some(0));
        assert!(
            result
                .verdicts
                .iter()
                .any(|v| v.status == VerdictStatus::Shown
                    && v.details.iter().any(|d| d.starts_with("capacity 1000000")))
        );
    }

    #[test]
    fn workflow_runs_show_only_the_running_member() {
        // Claude Code 2.1.323's layout: the running run has no summary yet;
        // finished and killed runs have one; a run may have all results and
        // no summary; an earlier incarnation's run was never summarized.
        let (mut collector, home, process, manifest) = replay_fixture("workflow-runs-2.1.323");
        let result = collector.collect_with(&home, std::slice::from_ref(&process), &[], now_ms());
        let root = result
            .agents
            .iter()
            .find(|a| a.parent_id.is_none())
            .unwrap_or_else(|| panic!("{:#?}", result.verdicts));
        let members: Vec<_> = result
            .agents
            .iter()
            .filter(|a| a.kind == RowKind::WorkflowAgent)
            .collect();
        let expected: Vec<&str> = manifest["expected"]["workflow_agent_rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            result.agents.len(),
            1 + expected.len(),
            "{:#?}",
            result.verdicts
        );
        for (member, segment) in members.iter().zip(&expected) {
            assert!(member.id.ends_with(&format!(":{segment}")), "{}", member.id);
            assert_eq!(member.parent_id.as_deref(), Some(root.id.as_str()));
            assert_eq!(member.evidence, UNSUMMARIZED_EVIDENCE);
            assert_eq!(member.model.as_deref(), Some("claude-opus-5-5"));
            assert_eq!(member.usage.context_tokens, Some(1350));
            // The synthetic records are long past: activity is not claimed.
            assert_eq!(member.activity, Activity::Unknown);
        }
        let has = |subject: &str, status: VerdictStatus, text: &str| {
            result
                .verdicts
                .iter()
                .any(|v| v.subject == subject && v.status == status && v.reason.contains(text))
        };
        assert!(has(
            "workflow runs",
            VerdictStatus::Rejected,
            "2 terminal workflow runs"
        ));
        assert!(has(
            "workflow runs",
            VerdictStatus::Rejected,
            "1 workflow runs without a summary have no started member"
        ));
        assert!(has(
            "workflow member",
            VerdictStatus::Rejected,
            "earlier process incarnation"
        ));
        assert!(
            !result
                .verdicts
                .iter()
                .any(|v| v.status == VerdictStatus::Unknown && v.subject.starts_with("workflow"))
        );
    }

    #[test]
    fn registration_requires_exact_native_creation_token_on_every_platform() {
        // Windows procStart is the decimal creation FILETIME; Linux uses start
        // ticks. Both are ProcessKey.started, compared exactly. Invented:
        // 2025-12-31T00:00:00Z plus 11 ticks, above 2^53 and odd, so a
        // round trip through f64 would change it.
        const FILETIME: u64 = 134_116_128_000_000_011;
        for proc_start in [json!(FILETIME.to_string()), json!(FILETIME)] {
            let mut f = Fixture::new();
            f.process.args.clear();
            f.process.key.started = FILETIME;
            register(
                &f,
                json!({"pid":55,"procStart":proc_start,"sessionId":SESSION,"status":"busy","statusUpdatedAt":now_ms()}),
            );
            let result = f.collect(&mut ClaudeCollector::new());
            assert_eq!(result.agents.len(), 1, "{proc_start}");
            assert_eq!(result.agents[0].activity, Activity::Working);
            assert_eq!(
                result.agents[0].evidence,
                registration_evidence(&PidDomain::current())
            );
            assert!(
                result
                    .verdicts
                    .iter()
                    .any(|v| v.status == VerdictStatus::Shown
                        && v.row_id.as_deref() == Some(result.agents[0].id.as_str()))
            );
        }
        let mut f = Fixture::new();
        f.process.args.clear();
        f.process.key.started = FILETIME;
        for (proc_start, reason) in [
            (
                json!((FILETIME + 1).to_string()),
                "differs from the process creation identity",
            ),
            (json!(null), "no procStart"),
            (json!("2026-11-13T00:00:00Z"), "no procStart"),
        ] {
            register(
                &f,
                json!({"pid":55,"procStart":proc_start,"sessionId":SESSION}),
            );
            let result = f.collect(&mut ClaudeCollector::new());
            assert!(result.agents.is_empty(), "{proc_start}");
            let rejected = result
                .verdicts
                .iter()
                .find(|v| v.subject == "registration 55.json")
                .unwrap();
            assert_eq!(rejected.status, VerdictStatus::Rejected);
            assert!(rejected.reason.contains(reason), "{}", rejected.reason);
            // The live CLI itself is explained as unknown, with the reason.
            let process = result
                .verdicts
                .iter()
                .find(|v| v.subject == "process")
                .unwrap();
            assert_eq!(process.status, VerdictStatus::Unknown);
            assert!(process.details[0].contains(reason));
        }
    }

    /// On macOS a registration names its process's start in `ps -o lstart`
    /// text, in UTC and to the second, and the native token is
    /// microseconds since the epoch.
    #[test]
    fn a_macos_registration_matches_its_process_start_to_the_second() {
        // Invented: 2026-12-07T01:15:48.250731Z.
        const STARTED: u64 = 1_796_606_148_250_731;
        let mut f = Fixture::new();
        f.process.args.clear();
        f.process.key.started = STARTED;
        let mut collector = ClaudeCollector::in_domain(PidDomain {
            platform: "darwin",
            host: None,
            namespace: None,
        });
        let registration = |proc_start: serde_json::Value| json!({"pid":55,"procStart":proc_start,"pidDomain":"darwin","sessionId":SESSION,"status":"busy","statusUpdatedAt":now_ms()});
        register(&f, registration(json!("Mon Dec  7 01:15:48 2026")));
        let result = f.collect(&mut collector);
        assert_eq!(result.agents.len(), 1);
        assert_eq!(
            result.agents[0].evidence,
            "macOS registration PID and start time to the second"
        );
        for (proc_start, reason) in [
            // A second later, as another process given the PID.
            (json!("Mon Dec  7 01:15:49 2026"), "differs from"),
            // The day before, or in local time an hour off.
            (json!("Sun Dec  6 01:15:48 2026"), "differs from"),
            (json!("Mon Dec  7 02:15:48 2026"), "differs from"),
            // The decimal token is not the form macOS registrations take.
            (json!(STARTED.to_string()), "no procStart"),
            (json!(STARTED), "no procStart"),
            (json!("Mon Dec 7 01:15 2026"), "no procStart"),
            (json!("Mon Dec 32 01:15:48 2026"), "no procStart"),
            (json!("Tue Dec  7 01:15:48 2026"), "no procStart"),
        ] {
            register(&f, registration(proc_start.clone()));
            let result = f.collect(&mut collector);
            assert!(result.agents.is_empty(), "{proc_start}");
            let rejected = result
                .verdicts
                .iter()
                .find(|v| v.subject == "registration 55.json")
                .unwrap();
            assert!(rejected.reason.contains(reason), "{}", rejected.reason);
        }
        // A macOS registration seen on another system is from another one.
        let mut linux = ClaudeCollector::in_domain(PidDomain {
            platform: "linux",
            host: None,
            namespace: None,
        });
        register(&f, registration(json!("Mon Dec  7 01:15:48 2026")));
        assert!(f.collect(&mut linux).agents.is_empty());
    }

    #[test]
    fn current_registration_overrides_immutable_startup_arguments() {
        let f = Fixture::new();
        let switched = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        register(
            &f,
            json!({"pid":55,"procStart":"900","sessionId":switched,"status":"idle","statusUpdatedAt":now_ms()}),
        );
        let result = f.collect(&mut ClaudeCollector::new());
        assert_eq!(result.agents.len(), 1);
        assert_eq!(result.agents[0].conversation.session_id, switched);
    }

    /// A prompt, which Claude Code writes as a `user` record.
    const PROMPT: &str =
        "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"synthetic prompt\"}}\n";
    /// The model's reply to a prompt.
    const REPLY: &str = "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-synthetic-1\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"synthetic reply\"}]}}\n";
    /// What Claude Code writes before or without a turn: a title, `user`
    /// records of a meta line, a local command, a tool result and a
    /// compaction summary, and a reply that came from no request.
    const NO_TURN: &str = concat!(
        "{\"type\":\"custom-title\"}\n",
        "{\"type\":\"user\",\"isMeta\":true,\"message\":{\"role\":\"user\",\"content\":\"synthetic\"}}\n",
        "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"<command-name>/synthetic</command-name>\"}}\n",
        "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"<local-command-stdout>synthetic</local-command-stdout>\"}}\n",
        "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"content\":\"synthetic\"}]}}\n",
        "{\"type\":\"user\",\"isCompactSummary\":true,\"message\":{\"role\":\"user\",\"content\":\"synthetic\"}}\n",
        "{\"type\":\"system\",\"subtype\":\"local_command\"}\n",
        "{\"type\":\"assistant\",\"message\":{\"model\":\"<synthetic>\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"synthetic\"}]}}\n",
    );

    /// Whether the pass's row of `session` showed a prompt.
    fn seen(result: &ProviderResult, session: &str) -> bool {
        result
            .agents
            .iter()
            .find(|a| a.kind == RowKind::Session && a.conversation.session_id == session)
            .unwrap_or_else(|| panic!("no row of {session}: {:?}", result.verdicts))
            .prompt
            == Prompt::Seen
    }

    /// Only a turn writes a request to the model, its reply or the error that
    /// came instead: `user` records, another `<synthetic>` reply and the error
    /// of a subagent show no prompt.
    #[test]
    fn a_request_to_the_model_or_its_reply_shows_a_prompt() {
        let f = Fixture::new();
        let path = f.project.join(format!("{SESSION}.jsonl"));
        let mut collector = ClaudeCollector::new();
        assert!(!seen(&f.collect(&mut collector), SESSION));
        fs::write(&path, NO_TURN).unwrap();
        assert!(!seen(&f.collect(&mut collector), SESSION));
        append(&path, PROMPT);
        append(&path, &api_error(json!({"isSidechain":true})));
        assert!(!seen(&f.collect(&mut collector), SESSION));
        append(&path, REPLY);
        assert!(seen(&f.collect(&mut collector), SESSION));
        fs::write(
            &path,
            format!("{NO_TURN}{PROMPT}{{\"type\":\"api-request\",\"sessionId\":\"{SESSION}\"}}\n"),
        )
        .unwrap();
        assert!(seen(&f.collect(&mut ClaudeCollector::new()), SESSION));
    }

    /// Claude Code 2.1.330 shows a turn in a registration with `busy`, or
    /// with `idle` updated after the start. It keeps the status when `/clear`
    /// changes the session, so that late `idle` counts only for a process
    /// that keeps no transcript. A `--resume` shows nothing by itself.
    #[test]
    fn a_registration_shows_a_turn_by_busy_or_without_a_transcript_by_a_late_idle() {
        let mut f = Fixture::new();
        fs::write(f.project.join(format!("{SESSION}.jsonl")), NO_TURN).unwrap();
        let start = now_ms() - 60_000;
        let registration = |status: Option<&str>, updated: u64| {
            let mut registration = json!({"pid":55,"procStart":"900","sessionId":SESSION,
                "cwd":"/fixture","startedAt":start,"statusUpdatedAt":updated});
            if let Some(status) = status {
                registration["status"] = json!(status);
            }
            registration
        };
        let keeps: Vec<String> = vec!["claude".into(), "--session-id".into(), SESSION.into()];
        let mut probe = keeps.clone();
        probe.extend(["--print".into(), "--no-session-persistence".into()]);
        for (args, status, updated, shown) in [
            (&keeps, Some("idle"), start - 6, false),
            (&keeps, None, start + 4_000, false),
            (&keeps, Some("waiting"), start + 4_000, false),
            (&keeps, Some("busy"), start - 2, true),
            (&keeps, Some("idle"), start + 4_000, false),
            (&probe, Some("idle"), start - 6, false),
            (&probe, Some("busy"), start - 2, true),
            (&probe, Some("idle"), start + 4_000, true),
        ] {
            f.process.args = args.clone();
            register(&f, registration(status, updated));
            let result = f.collect(&mut ClaudeCollector::new());
            assert_eq!(
                seen(&result, SESSION),
                shown,
                "{args:?} {status:?} {updated}"
            );
        }
        // A conversation that does not exist, which Claude Code fails to
        // load.
        fs::remove_file(f.project.join(format!("{SESSION}.jsonl"))).unwrap();
        fs::remove_file(f.home.path.join("sessions/55.json")).unwrap();
        f.process.args = vec!["claude".into(), "--resume".into(), SESSION.into()];
        let result = f.collect(&mut ClaudeCollector::new());
        assert!(!seen(&result, SESSION));
        let Prompt::NotSeen(why) = &result.agents[0].prompt else {
            unreachable!()
        };
        assert_eq!(why, &["registration: none found", "transcript: none found"]);
    }

    /// The read that builds the row starts at the transcript's end: a reply
    /// there shows the prompt in that pass, however long the first prompt, and
    /// so does the error that came instead. Another placeholder reply shows
    /// none.
    #[test]
    fn a_reply_the_row_reads_shows_a_prompt_in_its_first_pass() {
        let f = Fixture::new();
        let path = f.project.join(format!("{SESSION}.jsonl"));
        let long = PROMPT.replace("synthetic prompt", &"x".repeat(MAX_PROMPT_RECORD));
        fs::write(&path, format!("{long}{NO_TURN}")).unwrap();
        assert!(!seen(&f.collect(&mut ClaudeCollector::new()), SESSION));
        for answer in [REPLY, &api_error(json!({"error":"server_error"}))] {
            fs::write(&path, format!("{long}{answer}")).unwrap();
            assert!(seen(&f.collect(&mut ClaudeCollector::new()), SESSION));
        }
    }

    /// A session whose first turn failed is no helper, also where the scan
    /// from the start finds the error behind the transcript's recent end.
    #[test]
    fn a_session_whose_first_turn_failed_shows_a_prompt() {
        let f = Fixture::new();
        let error = api_error(json!({"error":"authentication_failed"}));
        let path = transcript(&f, &[PROMPT.into(), error]);
        assert_eq!(
            failure_as(&f, &mut ClaudeCollector::new(), "idle"),
            (Activity::Failed, Some(TurnFailure::SignIn))
        );
        assert!(seen(&f.collect(&mut ClaudeCollector::new()), SESSION));
        append(&path, &filler(3100, 24 * 1024).repeat(3));
        assert!(seen(&f.collect(&mut ClaudeCollector::new()), SESSION));
    }

    /// A listing of the project folders that was cut short shows no
    /// transcript is missing: it says the rest was not read.
    #[test]
    fn an_incomplete_project_listing_is_not_none_found() {
        let f = Fixture::new();
        let projects = f.home.path.join("projects");
        for n in 0..MAX_ENTRIES {
            fs::create_dir(projects.join(format!("-more-{n}"))).unwrap();
        }
        let why = |result: ProviderResult| match &result.agents[0].prompt {
            Prompt::NotSeen(why) => why.clone(),
            Prompt::Seen => panic!("a prompt seen"),
        };
        let unlisted = "not read (the home's project folders could not all be listed)";
        assert_eq!(
            why(f.collect(&mut ClaudeCollector::new())),
            [
                "registration: none found".to_owned(),
                "transcript: shows no request to the model or reply from it".into(),
                format!("another transcript: {unlisted}"),
            ]
        );
        fs::remove_file(f.project.join(format!("{SESSION}.jsonl"))).unwrap();
        assert_eq!(
            why(f.collect(&mut ClaudeCollector::new())),
            [
                "registration: none found".to_owned(),
                format!("transcript: {unlisted}"),
            ]
        );
    }

    /// A registration that shows a turn settles it: no transcript is read
    /// for a prompt.
    #[test]
    fn a_turn_in_the_registration_reads_no_transcript_for_a_prompt() {
        let f = Fixture::new();
        fs::write(f.project.join(format!("{SESSION}.jsonl")), NO_TURN).unwrap();
        let mut collector = ClaudeCollector::new();
        register(
            &f,
            json!({"pid":55,"procStart":"900","sessionId":SESSION,"cwd":"/fixture","status":"busy"}),
        );
        assert!(seen(&f.collect(&mut collector), SESSION));
        assert!(collector.prompt_scans.is_empty());
        register(
            &f,
            json!({"pid":55,"procStart":"900","sessionId":SESSION,"cwd":"/fixture","status":"idle"}),
        );
        assert!(!seen(&f.collect(&mut collector), SESSION));
        assert_eq!(collector.prompt_scans.len(), 1);
    }

    /// Any transcript of the session that shows a turn shows the prompt,
    /// also one in another project folder than the one the row reads. A
    /// session with none says what each transcript showed or why it was not
    /// read.
    #[test]
    fn a_second_transcript_of_the_session_shows_its_prompt() {
        let f = Fixture::new();
        fs::write(f.project.join(format!("{SESSION}.jsonl")), NO_TURN).unwrap();
        let mut collector = ClaudeCollector::new();
        let elsewhere = f.home.path.join("projects").join("-elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        // Longer than one pass reads of a transcript.
        let long = PROMPT.replace("synthetic prompt", &"x".repeat(PROMPT_READ_BYTES));
        fs::write(
            elsewhere.join(format!("{SESSION}.jsonl")),
            format!("{long}{REPLY}"),
        )
        .unwrap();
        let result = f.collect(&mut collector);
        assert_eq!(
            result.agents[0].prompt,
            Prompt::NotSeen(vec![
                "registration: none found".into(),
                "transcript: shows no request to the model or reply from it".into(),
                "another transcript: not read to its end yet (the rest is left for a later pass)"
                    .into(),
            ])
        );
        assert!(seen(&f.collect(&mut collector), SESSION));
    }

    /// One cycle's scan of a transcript for a prompt: whether it showed one
    /// and the bytes it read.
    fn scan(collector: &mut ClaudeCollector, path: &Path) -> (bool, usize) {
        collector.generation += 1;
        let mut budget = Budget::default();
        let shown = collector.prompt_in(path, &mut budget).is_ok();
        (shown, CYCLE_BYTES - budget.remaining)
    }

    /// A first record longer than one cycle reads is read on across cycles
    /// until it shows the turn. A transcript that did not change is not
    /// read again, and one that shrank is read from its start.
    #[test]
    fn a_transcript_is_scanned_once_from_its_start() {
        let f = Fixture::new();
        let path = f.project.join(format!("{SESSION}.jsonl"));
        let mut collector = ClaudeCollector::new();
        assert_eq!(scan(&mut collector, &path), (false, 0));
        let record = REPLY.replace("synthetic reply", &"x".repeat(3 * PROMPT_READ_BYTES));
        fs::write(&path, &record).unwrap();
        let cycles = record.len().div_ceil(PROMPT_READ_BYTES);
        for _ in 1..cycles {
            assert_eq!(scan(&mut collector, &path), (false, PROMPT_READ_BYTES));
        }
        assert!(scan(&mut collector, &path).0);
        assert_eq!(scan(&mut collector, &path), (true, 0));
        fs::write(&path, NO_TURN).unwrap();
        assert_eq!(scan(&mut collector, &path), (false, NO_TURN.len()));
        assert_eq!(scan(&mut collector, &path), (false, 0));
    }

    /// A first prompt too long to keep is passed over, and the reply after
    /// it shows the turn.
    #[test]
    fn a_prompt_too_long_to_keep_is_passed_over_for_its_reply() {
        let f = Fixture::new();
        let path = f.project.join(format!("{SESSION}.jsonl"));
        let long = PROMPT.replace("synthetic prompt", &"x".repeat(MAX_PROMPT_RECORD));
        fs::write(&path, format!("{long}{REPLY}")).unwrap();
        let mut collector = ClaudeCollector::new();
        let cycles = (long.len() + REPLY.len()).div_ceil(PROMPT_READ_BYTES);
        let shown: Vec<bool> = (0..cycles).map(|_| scan(&mut collector, &path).0).collect();
        assert_eq!(shown.iter().filter(|shown| **shown).count(), 1, "{shown:?}");
        assert!(shown[cycles - 1]);
    }

    #[test]
    fn pid_domain_from_another_machine_or_os_is_rejected() {
        let mut f = Fixture::new();
        f.process.args.clear();
        let mut collector = ClaudeCollector::new();
        collector.domain = PidDomain {
            platform: "linux",
            host: Some("synthetic-machine".into()),
            namespace: Some("pid:[1]".into()),
        };
        for (domain, shown) in [
            (json!(null), true),
            (json!("linux:synthetic-machine:pid:[1]"), true),
            (json!("linux:other-machine:pid:[1]"), false),
            (json!("win32:synthetic-host"), false),
            (json!(42), false),
        ] {
            register(
                &f,
                json!({"pid":55,"procStart":"900","pidDomain":domain,"sessionId":SESSION}),
            );
            let result = f.collect(&mut collector);
            assert_eq!(result.agents.len(), usize::from(shown), "{domain}");
            if !shown {
                assert!(
                    result
                        .verdicts
                        .iter()
                        .any(|v| v.status == VerdictStatus::Rejected
                            && v.reason.contains("pidDomain"))
                );
            }
        }
    }

    #[test]
    fn stale_registrations_and_unidentified_clis_are_explained_not_shown() {
        let mut f = Fixture::new();
        f.process.args.clear();
        fs::create_dir_all(f.home.path.join("sessions")).unwrap();
        // Another boot's registration whose PID is not a live candidate.
        fs::write(
            f.home.path.join("sessions/77.json"),
            json!({"pid":77,"procStart":"12","sessionId":SESSION}).to_string(),
        )
        .unwrap();
        fs::write(f.home.path.join("sessions/bad.json"), "{not json").unwrap();
        let result = f.collect(&mut ClaudeCollector::new());
        assert!(result.agents.is_empty());
        let stale = result
            .verdicts
            .iter()
            .find(|v| v.subject == "registration 77.json")
            .unwrap();
        assert_eq!(stale.status, VerdictStatus::Rejected);
        assert!(stale.reason.contains("stale registration"));
        assert!(
            result
                .verdicts
                .iter()
                .any(|v| v.subject == "registration bad.json"
                    && v.status == VerdictStatus::Unknown
                    && v.reason.contains("invalid JSON"))
        );
        let process = result
            .verdicts
            .iter()
            .find(|v| v.subject == "process")
            .unwrap();
        assert_eq!(process.status, VerdictStatus::Unknown);
        assert_eq!(process.process, Some(f.process.key));
    }

    #[test]
    fn compaction_boundary_is_current_context_until_the_next_call() {
        let f = Fixture::new();
        let path = transcript(
            &f,
            &[
                call("before", 2000, "claude-opus-5-5", 58_000),
                boundary(3000, 15_000),
                // Preserved history may be re-appended after the boundary with
                // its original timestamp; it must not become current again.
                call("before", 2000, "claude-opus-5-5", 58_000),
            ],
        );
        let mut collector = ClaudeCollector::new();
        let usage = f.collect(&mut collector).agents[0].usage.clone();
        assert_eq!(usage.context_tokens, Some(15_000));
        assert_eq!(usage.context_observed_at_ms, Some(3000));
        assert!(usage.context_source.unwrap().contains("compact boundary"));
        assert_eq!(usage.context_capacity, Some(1_000_000));
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(call("after", 4000, "claude-opus-5-5", 20_000).as_bytes())
            .unwrap();
        let root = f.collect(&mut collector).agents[0].clone();
        assert_eq!(root.usage.context_tokens, Some(21_110));
        assert!(
            root.usage
                .context_source
                .unwrap()
                .contains("assistant call")
        );
        assert_eq!(root.usage.output_since_start, Some(10));
    }

    #[test]
    fn synthetic_api_error_records_keep_real_model_and_context() {
        let f = Fixture::new();
        let error = format!(
            "{}\n",
            json!({"type":"assistant","timestamp":5000,"isApiErrorMessage":true,
                "message":{"id":"error-one","model":"<synthetic>","content":[{"type":"text","text":"ignored"}],
                "usage":{"input_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":0}}})
        );
        transcript(&f, &[call("real", 2000, "claude-fable-5-2", 40_000), error]);
        let root = f.collect(&mut ClaudeCollector::new()).agents[0].clone();
        assert_eq!(root.model.as_deref(), Some("claude-fable-5-2"));
        assert_eq!(root.usage.context_tokens, Some(41_110));
        assert_eq!(root.usage.input_tokens, Some(41_100));
    }

    fn api_error(fields: serde_json::Value) -> String {
        let mut record = json!({"type":"assistant","timestamp":3000,"isApiErrorMessage":true,
            "message":{"id":"error","model":"<synthetic>","content":[{"type":"text","text":"ignored"}]}});
        let fields = fields.as_object().unwrap().clone();
        record.as_object_mut().unwrap().extend(fields);
        format!("{record}\n")
    }

    /// Registers the session as `status` and reads its row.
    fn failure_as(
        f: &Fixture,
        collector: &mut ClaudeCollector,
        status: &str,
    ) -> (Activity, Option<TurnFailure>) {
        failure_since(f, collector, status, 4000)
    }

    fn failure_since(
        f: &Fixture,
        collector: &mut ClaudeCollector,
        status: &str,
        since_ms: u64,
    ) -> (Activity, Option<TurnFailure>) {
        register(
            f,
            json!({"pid":55,"procStart":"900","sessionId":SESSION,"cwd":"/fixture","status":status,"statusUpdatedAt":since_ms}),
        );
        let agent = f.collect(collector).agents[0].clone();
        let of_error = agent.failure.map(|_| 3000);
        assert_eq!(agent.activity_since_ms, of_error.or(Some(since_ms)));
        (agent.activity, agent.failure)
    }

    #[test]
    fn a_waiting_session_says_what_it_asks_of_you() {
        let mut f = Fixture::new();
        let mut collector = ClaudeCollector::default();
        for (waiting_for, asks) in [
            (json!("permission prompt"), Some(WaitingFor::Approval)),
            (json!("sandbox request"), Some(WaitingFor::Approval)),
            (json!("input needed"), Some(WaitingFor::Question)),
            (json!("dialog open"), Some(WaitingFor::Dialog)),
            (json!("something of a later build"), None),
            (json!({"kind": "permission prompt"}), None),
            (json!(null), None),
        ] {
            for (status, suspended, expected) in [
                ("waiting", false, (Activity::Waiting, asks)),
                ("waiting", true, (Activity::Suspended, None)),
                ("busy", false, (Activity::Working, None)),
            ] {
                register(
                    &f,
                    json!({"pid":55,"procStart":"900","sessionId":SESSION,"cwd":"/fixture","status":status,"waitingFor":waiting_for,"statusUpdatedAt":4000}),
                );
                f.process.suspended = suspended;
                let result = f.collect(&mut collector);
                let agent = &result.agents[0];
                assert_eq!(
                    (agent.activity, agent.waiting_for),
                    expected,
                    "{waiting_for}"
                );
            }
        }
    }

    #[test]
    fn an_idle_session_names_the_error_that_ended_its_last_turn() {
        for (fields, failure) in [
            (
                json!({"error":"rate_limit","apiErrorParams":{"rate_limit_info":{"status":"rejected"}}}),
                TurnFailure::UsageLimit,
            ),
            (json!({"error":"rate_limit"}), TurnFailure::RateLimit),
            (
                json!({"error":"rate_limit","apiErrorParams":{"rate_limit_info":null}}),
                TurnFailure::RateLimit,
            ),
            (json!({"error":"billing_error"}), TurnFailure::UsageLimit),
            (json!({"error":"server_error"}), TurnFailure::ServerError),
            (
                json!({"error":"authentication_failed"}),
                TurnFailure::SignIn,
            ),
            (
                json!({"error":"oauth_org_not_allowed"}),
                TurnFailure::SignIn,
            ),
            (json!({"error":"unknown"}), TurnFailure::Other),
            (
                json!({"error":{"type":"new"},"apiErrorParams":"new"}),
                TurnFailure::Other,
            ),
            (json!({}), TurnFailure::Other),
        ] {
            let f = Fixture::new();
            transcript(
                &f,
                &[call("real", 2000, "claude-opus-5-5", 1), api_error(fields)],
            );
            assert_eq!(
                failure_as(&f, &mut ClaudeCollector::new(), "idle"),
                (Activity::Failed, Some(failure))
            );
        }
    }

    #[test]
    fn an_error_is_the_state_of_an_idle_session_until_its_next_message() {
        let f = Fixture::new();
        let mut collector = ClaudeCollector::new();
        let path = transcript(&f, &[call("real", 2000, "claude-opus-5-5", 1)]);
        let mut then = |record: &str, status: &str| {
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(record.as_bytes()).unwrap();
            failure_as(&f, &mut collector, status)
        };
        let error = api_error(json!({"error":"server_error"}));
        let failed = (Activity::Failed, Some(TurnFailure::ServerError));
        // The error of a subagent leaves the session's own turn as it was.
        let of_subagent = api_error(json!({"error":"server_error","isSidechain":true}));
        assert_eq!(then(&of_subagent, "idle"), (Activity::Idle, None));
        // While the turn goes on, the session works or waits.
        assert_eq!(then(&error, "busy"), (Activity::Working, None));
        assert_eq!(then("", "waiting"), (Activity::Waiting, None));
        assert_eq!(then("", "idle"), failed);
        // What Claude Code itself notes after the turn is no message, nor is a
        // command it runs, such as the menu it opens on a limit of the plan.
        assert_eq!(then(&filler(3100, 10), "idle"), failed);
        for (note, content) in [
            (
                "\"isMeta\":true,",
                "<local-command-caveat>synthetic</local-command-caveat>",
            ),
            ("", "<command-name>/synthetic</command-name>"),
            ("", "<local-command-stdout>synthetic</local-command-stdout>"),
            ("", "<bash-input>synthetic</bash-input>"),
            ("", "<bash-stdout>synthetic</bash-stdout>"),
            ("\"isMeta\":true,", "synthetic"),
        ] {
            let record = format!(
                "{{\"type\":\"user\",{note}\"timestamp\":3150,\"message\":{{\"content\":\"{content}\"}}}}\n"
            );
            assert_eq!(then(&record, "idle"), failed, "{content}");
        }
        assert_eq!(then(&call("own", 3160, "<synthetic>", 0), "idle"), failed);
        let subagent_reply =
            call("child", 3200, "claude-opus-5-5", 1).replacen('{', "{\"isSidechain\":true,", 1);
        assert_eq!(then(&subagent_reply, "idle"), failed);
        let prompt = "{\"type\":\"user\",\"timestamp\":3300,\"message\":{\"content\":\"next\"}}\n";
        assert_eq!(then(prompt, "idle"), (Activity::Idle, None));
        assert_eq!(then(&error, "idle"), failed);
        let reply = call("next", 3400, "claude-opus-5-5", 1);
        assert_eq!(then(&reply, "idle"), (Activity::Idle, None));
    }

    /// A record that is too long, such as a prompt with images, or that TTAM
    /// cannot read may be the next message, so the error is not the newest.
    #[test]
    fn an_error_does_not_come_back_after_a_message_that_is_not_read() {
        let long = format!(
            "{{\"type\":\"user\",\"message\":{{\"content\":\"{}\"}}}}\n",
            "x".repeat(MAX_LINE)
        );
        for next in [long.as_str(), "{\"type\":\"user\",\"message\":7}\n"] {
            let f = Fixture::new();
            let mut collector = ClaudeCollector::new();
            let error = api_error(json!({"error":"server_error"}));
            let path = transcript(&f, &[call("real", 2000, "claude-opus-5-5", 1), error]);
            assert_eq!(
                failure_as(&f, &mut collector, "idle"),
                (Activity::Failed, Some(TurnFailure::ServerError))
            );
            append(&path, next);
            assert_eq!(
                failure_as(&f, &mut collector, "busy"),
                (Activity::Working, None)
            );
            for _ in 0..3 {
                assert_eq!(
                    failure_as(&f, &mut collector, "idle"),
                    (Activity::Idle, None)
                );
            }
        }
    }

    /// A user's record so long that a pass that reads a transcript on from
    /// `read` bytes ends just before its end.
    fn read_in_parts(content: &str, read: usize) -> String {
        let record = |content: &str| {
            format!(
                "{{\"type\":\"user\",\"timestamp\":3300,\"message\":{{\"content\":\"{content}\"}}}}\n"
            )
        };
        let rest = STREAM_READ_BYTES + 1 - read - record(content).len();
        record(&(content.to_owned() + &"x".repeat(rest)))
    }

    #[test]
    fn an_error_is_told_only_from_a_transcript_read_to_its_end() {
        let f = Fixture::new();
        let mut collector = ClaudeCollector::new();
        let error = api_error(json!({"error":"server_error"}));
        let path = transcript(&f, &[call("real", 2000, "claude-opus-5-5", 1), error]);
        let failed = (Activity::Failed, Some(TurnFailure::ServerError));
        assert_eq!(failure_as(&f, &mut collector, "idle"), failed);
        assert_eq!(
            failure_since(&f, &mut collector, "busy", 5000),
            (Activity::Working, None)
        );
        append(&path, &read_in_parts("synthetic", 0));
        let idle = (Activity::Idle, None);
        assert_eq!(failure_since(&f, &mut collector, "idle", 6000), idle);
        append(&path, &call("next", 3400, "claude-opus-5-5", 1));
        assert_eq!(failure_since(&f, &mut collector, "idle", 6000), idle);
        // An error comes back once the output of a command after it is read.
        let error = api_error(json!({"error":"server_error"}));
        append(&path, &error);
        append(&path, &read_in_parts("<bash-stdout>", error.len()));
        assert_eq!(failure_since(&f, &mut collector, "idle", 7000), idle);
        assert_eq!(failure_since(&f, &mut collector, "idle", 7000), failed);
        // The first look at a session does not tell it either.
        let f = Fixture::new();
        let error = api_error(json!({"error":"server_error"}));
        let next = read_in_parts("synthetic", error.len());
        transcript(&f, &[error, next]);
        assert_eq!(failure_as(&f, &mut ClaudeCollector::new(), "idle"), idle);
    }

    /// What a skip leaves unread can hold the next message.
    #[test]
    fn an_error_is_not_the_newest_message_after_a_skip() {
        let f = Fixture::new();
        let path = transcript(&f, &[api_error(json!({"error":"server_error"}))]);
        let mut stream = Stream::new(StreamKind::RootTranscript);
        let mut out = ProviderResult::default();
        stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
        let failure = stream.state.failure.map(|failure| failure.kind);
        assert_eq!(failure, Some(TurnFailure::ServerError));
        append(&path, &filler(3100, 40 * 1024).repeat(3));
        skip(&mut stream, &path);
        assert!(stream.state.failure.is_none());
    }

    #[test]
    fn bootstrap_search_recovers_context_and_model_behind_a_large_recent_tail() {
        // The newest call is followed by more than the 48 KiB recent sample of
        // attachment records, as after a compaction with large attachments.
        for with_boundary in [false, true] {
            let f = Fixture::new();
            let mut records = vec![
                call("old", 1000, "claude-opus-5-5", 1),
                call("newest", 2000, "claude-opus-5-5", 58_890),
            ];
            if with_boundary {
                records.push(boundary(3000, 15_000));
            }
            records.extend((0..4).map(|i| filler(3100 + i, 24 * 1024)));
            transcript(&f, &records);
            let mut collector = ClaudeCollector::new();
            let root = f.collect(&mut collector).agents[0].clone();
            assert_eq!(root.model.as_deref(), Some("claude-opus-5-5"));
            let (tokens, source) = if with_boundary {
                (
                    15_000,
                    "compact boundary postTokens before the recent sample",
                )
            } else {
                (60_000, "newest assistant call before the recent sample")
            };
            assert_eq!(root.usage.context_tokens, Some(tokens));
            assert!(
                root.usage
                    .context_source
                    .as_deref()
                    .unwrap()
                    .contains(source)
            );
            assert_eq!(root.usage.context_capacity, Some(1_000_000));
            assert!(
                root.usage
                    .context_capacity_source
                    .as_deref()
                    .unwrap()
                    .contains("model table")
            );
            // History is not replayed into totals or output deltas.
            assert_eq!(root.usage.input_tokens, None);
            assert_eq!(root.usage.output_since_start, Some(0));
            // The search ran once and is not repeated on the next poll.
            assert!(
                collector
                    .streams
                    .values()
                    .all(|s| s.bootstrap_from.is_none())
            );
        }
    }

    #[test]
    fn compaction_in_a_large_append_replaces_cached_context() {
        // Cached calls from before a large append must not suppress recovery
        // of a compaction boundary that the recent sample skipped.
        let f = Fixture::new();
        let path = transcript(&f, &[call("before", 1000, "claude-opus-5-5", 58_000)]);
        let mut collector = ClaudeCollector::new();
        let root = f.collect(&mut collector).agents[0].clone();
        assert_eq!(root.usage.context_tokens, Some(59_110));
        let mut appended = boundary(3000, 15_000);
        appended.extend((0..4).map(|i| filler(3100 + i, 24 * 1024)));
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(appended.as_bytes()).unwrap();
        let root = f.collect(&mut collector).agents[0].clone();
        assert_eq!(root.usage.context_tokens, Some(15_000));
        assert!(
            root.usage
                .context_source
                .unwrap()
                .contains("compact boundary")
        );
    }

    #[test]
    fn re_appended_call_after_a_live_compaction_does_not_hide_the_boundary() {
        // The boundary arrives in a large append after a cached call, and the
        // recent sample holds that call again as re-appended history.
        let f = Fixture::new();
        let path = transcript(&f, &[call("before", 2000, "claude-opus-5-5", 58_000)]);
        let mut collector = ClaudeCollector::new();
        assert_eq!(
            f.collect(&mut collector).agents[0].usage.context_tokens,
            Some(59_110)
        );
        let mut tail = vec![boundary(3000, 15_000)];
        tail.extend((0..3).map(|i| filler(3100 + i, 24 * 1024)));
        tail.push(call("before", 2000, "claude-opus-5-5", 58_000));
        tail.push(filler(3200, 24 * 1024));
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(tail.concat().as_bytes()).unwrap();
        let root = f.collect(&mut collector).agents[0].clone();
        assert_eq!(root.usage.context_tokens, Some(15_000));
    }

    #[test]
    fn bootstrap_search_reads_the_call_cut_by_the_recent_sample() {
        // The 48 KiB sample starts inside the newest call. It must not fall
        // back to an older call's context.
        let f = Fixture::new();
        let padded = format!(
            "{}\n",
            json!({"type":"assistant","timestamp":2000,"_pad":"x".repeat(20 * 1024),
                "message":{"id":"newest","model":"claude-opus-5-5","content":[],
                "usage":{"input_tokens":58_890,"cache_read_input_tokens":1000,"cache_creation_input_tokens":100,"output_tokens":10}}})
        );
        let records = vec![
            filler(500, 40 * 1024),
            call("old", 1000, "claude-opus-5-5", 1),
            padded,
            filler(3000, 20 * 1024),
            filler(3001, 20 * 1024),
        ];
        transcript(&f, &records);
        let root = f.collect(&mut ClaudeCollector::new()).agents[0].clone();
        assert_eq!(root.usage.context_tokens, Some(60_000));
    }

    #[test]
    fn a_replayed_call_in_a_cold_sample_does_not_hide_compaction() {
        let f = Fixture::new();
        let replay = call("old", 2000, "synthetic-model", 58_000);
        let mut records = vec![replay.clone(), boundary(3000, 15_000)];
        records.extend((0..6).map(|i| filler(2100 + i, 24 * 1024)));
        records.push(replay);
        let path = transcript(&f, &records);
        let mut collector = ClaudeCollector::new();
        let first = f.collect(&mut collector);
        let usage = &first.agents[0].usage;
        assert_eq!(usage.context_tokens, Some(15_000));
        assert_eq!(usage.context_observed_at_ms, Some(3000));
        assert_eq!(usage.output_since_start, Some(0));
        assert_eq!(usage.output_tokens, Some(10));

        append(&path, &call("new", 4000, "synthetic-model", 16_000));
        let second = f.collect(&mut collector);
        let usage = &second.agents[0].usage;
        assert_eq!(usage.context_tokens, Some(17_110));
        assert_eq!(usage.output_since_start, Some(10));
        assert_eq!(usage.output_tokens, Some(20));
    }

    #[test]
    fn a_complete_sample_checks_for_replay_after_the_last_history_byte() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("transcript.jsonl");
        let filler = filler(2100, 40 * 1024).repeat(3);
        let call = sized_call("last", 200, 3000);
        // Another stream took the last decoder byte in this pass.
        let mut startup = history_budget(0);
        let mut out = ProviderResult::default();
        for (marker, expected) in [(String::new(), 201), (boundary(4000, 20), 20)] {
            fs::write(&path, format!("{call}{marker}{filler}{call}")).unwrap();
            let mut stream = Stream::new(StreamKind::RootTranscript);
            stream.update_scoped(&path, &mut small_share(), &mut startup, &mut out);
            assert!(stream.data().history_omitted);
            assert_eq!(stream.data().usage.context_tokens, Some(expected));
        }
    }

    #[test]
    fn a_deferred_cold_search_withholds_replayed_context_until_the_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("transcript.jsonl");
        let replay = sized_call("old", 100, 2000);
        let mut data = vec![header_line(), replay.clone(), boundary(3000, 20)];
        data.extend((0..5).map(|i| filler(2100 + i, 32 * 1024)));
        data.push(replay);
        fs::write(&path, data.concat()).unwrap();

        for kind in [StreamKind::Transcript, StreamKind::RootTranscript] {
            let mut stream = Stream::new(kind);
            let mut out = ProviderResult::default();
            let mut expired = roomy_startup();
            expired.history.time = Duration::ZERO;
            stream.update_scoped(&path, &mut small_share(), &mut expired, &mut out);
            assert_eq!(stream.data().usage.context_tokens, None);
            assert!(
                out.diagnostics
                    .iter()
                    .any(|d| d.message.contains("deferred"))
            );

            stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);
            assert_eq!(stream.data().usage.context_tokens, Some(20));
            let mut again = roomy_startup();
            stream.update_scoped(&path, &mut small_share(), &mut again, &mut out);
            assert_eq!(again.bytes_read(), 0);
            assert_eq!(stream.data().usage.context_tokens, Some(20));
        }
    }

    #[test]
    fn a_replay_check_reads_the_first_skipped_record_but_not_earlier_history() {
        use std::io::{self, Cursor};

        struct Log {
            bytes: Cursor<Vec<u8>>,
            first_allowed: u64,
        }
        impl Seek for Log {
            fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
                self.bytes.seek(pos)
            }
        }
        impl Read for Log {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                assert!(self.bytes.position() >= self.first_allowed);
                self.bytes.read(buf)
            }
        }

        let prior = filler(1000, 40 * 1024);
        let skipped = boundary(3000, 20) + &filler(1500, 24 * 1024).repeat(4);
        let start = prior.len() as u64;
        let before = start + skipped.len() as u64;
        let mut file = Log {
            first_allowed: start - 1, // The separating newline.
            bytes: Cursor::new((prior + &skipped).into_bytes()),
        };
        let mut stream = Stream::new(StreamKind::RootTranscript);
        let mut out = ProviderResult::default();
        stream.skip_history(start, before);
        stream.record(sized_call("old", 100, 2000).as_bytes(), true, &mut out);
        let complete = history_budget(0)
            .history
            .spend(|budget| stream.bootstrap_search(&mut file, before, budget, &mut out));
        assert!(complete);
        assert_eq!(stream.current_context().unwrap().tokens, 20);
    }

    #[test]
    fn another_burst_does_not_move_the_start_of_an_unchecked_gap() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("transcript.jsonl");
        let mut stream = Stream::new(StreamKind::RootTranscript);
        let mut out = ProviderResult::default();
        let prior = filler(1000, 40 * 1024).repeat(16);
        fs::write(&path, prior).unwrap();
        stream.update_scoped(&path, &mut small_share(), &mut roomy_startup(), &mut out);

        append(&path, &boundary(5000, 20));
        append(&path, &filler(1500, 40 * 1024).repeat(3));
        append(&path, &sized_call("one", 100, 2000));
        let mut expired = roomy_startup();
        expired.history.time = Duration::ZERO;
        stream.update_scoped(&path, &mut small_share(), &mut expired, &mut out);
        assert_eq!(stream.data().usage.context_tokens, None);

        append(&path, &filler(2200, 40 * 1024).repeat(3));
        append(&path, &sized_call("two", 200, 3000));
        let mut retry = history_budget(0);
        stream.update_scoped(&path, &mut small_share(), &mut retry, &mut out);
        assert_eq!(stream.data().usage.context_tokens, Some(20));
    }

    #[test]
    fn a_partial_final_write_does_not_hide_the_last_complete_reading() {
        let f = Fixture::new();
        let replay = sized_call("old1", 100, 2000);
        let mut unrelated: serde_json::Value = serde_json::from_str(&boundary(5000, 900)).unwrap();
        unrelated["isSidechain"] = json!(true);
        let records = [
            replay.clone(),
            boundary(3000, 20),
            format!("{unrelated}\n"),
            filler(2200, 40 * 1024),
            filler(2300, 40 * 1024),
            replay,
            "{".to_owned(),
        ];
        let path = transcript(&f, &records);
        let mut collector = ClaudeCollector::new();
        assert_eq!(
            f.collect(&mut collector).agents[0].usage.context_tokens,
            Some(20)
        );
        append(&path, &sized_call("new1", 200, 4000)[1..]);
        assert_eq!(
            f.collect(&mut collector).agents[0].usage.context_tokens,
            Some(201)
        );
    }

    #[test]
    fn bootstrap_search_prefers_a_boundary_over_re_appended_history() {
        // Preserved history re-appended after the boundary keeps its old
        // timestamp; the physically last call is not the current context.
        let f = Fixture::new();
        let mut records = vec![
            call("before", 2000, "claude-opus-5-5", 58_000),
            boundary(3000, 15_000),
            call("before", 2000, "claude-opus-5-5", 58_000),
        ];
        records.extend((0..4).map(|i| filler(3100 + i, 24 * 1024)));
        transcript(&f, &records);
        let root = f.collect(&mut ClaudeCollector::new()).agents[0].clone();
        assert_eq!(root.usage.context_tokens, Some(15_000));
    }

    #[test]
    fn bootstrap_search_skips_oversized_records() {
        let f = Fixture::new();
        let mut records = vec![call("newest", 2000, "claude-haiku-5-5", 9_000)];
        records.push(filler(2500, 3 * MAX_RECORD));
        records.extend((0..3).map(|i| filler(3000 + i, 24 * 1024)));
        transcript(&f, &records);
        let root = f.collect(&mut ClaudeCollector::new()).agents[0].clone();
        assert_eq!(root.usage.context_tokens, Some(10_110));
        assert_eq!(root.model.as_deref(), Some("claude-haiku-5-5"));
    }

    #[test]
    fn bootstrap_search_charges_a_short_read_and_retries_it() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("synthetic.jsonl");
        let record = call("latest", 2000, "synthetic-model", 9_000);
        let mut stream = Stream::new(StreamKind::RootTranscript);
        let mut out = ProviderResult::default();
        let mut search = |startup: &mut StartupBudget| {
            let mut file = File::open(&path).unwrap();
            startup.history.spend(|budget| {
                stream.bootstrap_search(&mut file, record.len() as u64, budget, &mut out)
            })
        };

        // The size came from metadata before the file shrank by one byte.
        fs::write(&path, &record[..record.len() - 1]).unwrap();
        let mut startup = history_budget(record.len());
        assert!(!search(&mut startup));
        assert!(startup.history.remaining <= 1);
        assert_eq!(startup.headers.remaining, STARTUP_BYTES);

        fs::write(&path, &record).unwrap();
        assert!(search(&mut roomy_startup()));
        assert_eq!(stream.data().usage.context_tokens, Some(10_110));
    }

    #[test]
    fn bootstrap_search_is_bounded_deferred_by_the_startup_budget_and_retried() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("synthetic.jsonl");
        let mut records = vec![call("far", 1000, "claude-opus-5-5", 5)];
        records.extend((0..180).map(|i| filler(2000 + i, 24 * 1024)));
        fs::write(&path, records.concat()).unwrap();
        let stream_budget = || Budget {
            remaining: STREAM_READ_BYTES,
            ..Budget::default()
        };
        // Expired deadline: deferred, nothing read, retried next cycle.
        let mut stream = Stream::new(StreamKind::RootTranscript);
        let mut out = ProviderResult::default();
        let mut expired = roomy_startup();
        expired.history.time = Duration::ZERO;
        stream.update_scoped(&path, &mut stream_budget(), &mut expired, &mut out);
        assert_eq!(expired.bytes_read(), 0);
        assert!(stream.bootstrap_from.is_some());
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.message.contains("deferred"))
        );
        // Next cycle: searches at most 4 MiB; the far call stays unknown.
        let mut startup = roomy_startup();
        stream.update_scoped(&path, &mut stream_budget(), &mut startup, &mut out);
        let read = startup.bytes_read();
        assert!(read as u64 <= BOOTSTRAP_SEARCH_BYTES, "{read}");
        assert!(read > 4 * 1024 * 1024 - BOOTSTRAP_CHUNK, "{read}");
        assert_eq!(stream.bootstrap_from, None);
        assert_eq!(stream.data().usage.context_tokens, None);
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.message.contains("bounded 4 MiB bootstrap search"))
        );
        // Unchanged file: no further startup reads.
        let mut again = roomy_startup();
        stream.update_scoped(&path, &mut stream_budget(), &mut again, &mut out);
        assert_eq!(again.bytes_read(), 0);
    }

    #[test]
    fn capacity_prefers_session_statusline_then_documented_table_never_below_context() {
        let f = Fixture::new();
        transcript(&f, &[call("one", 2000, "claude-opus-5-5", 50_000)]);
        let reading = |capacity| StatuslineReading {
            session_id: SESSION.into(),
            written_at_ms: now_ms(),
            context_capacity: capacity,
            windows: Vec::new(),
        };
        let collect = |readings: &[StatuslineReading]| {
            ClaudeCollector::new()
                .collect_with(
                    &f.home,
                    std::slice::from_ref(&f.process),
                    readings,
                    now_ms(),
                )
                .agents[0]
                .clone()
        };
        let measured = collect(&[reading(Some(200_000))]);
        assert_eq!(measured.usage.context_capacity, Some(200_000));
        assert!(
            measured
                .usage
                .context_capacity_source
                .unwrap()
                .contains("statusline")
        );
        let table = collect(&[reading(None)]);
        assert_eq!(table.usage.context_capacity, Some(1_000_000));
        transcript(
            &f,
            &[call("one", 2000, "claude-haiku-4-5-20251001", 250_000)],
        );
        let exceeded = collect(&[]);
        assert_eq!(exceeded.usage.context_tokens, Some(251_110));
        assert_eq!(exceeded.usage.context_capacity, None);
        assert_eq!(exceeded.usage.context_capacity_source, None);
        assert!(
            exceeded
                .notes
                .iter()
                .any(|n| n.contains("exceeds the window"))
        );
        transcript(&f, &[call("one", 2000, "synthetic-model", 5)]);
        assert_eq!(collect(&[]).usage.context_capacity, None);
    }

    #[test]
    fn an_entry_of_unknown_type_is_not_read_and_leaves_the_listing_incomplete() {
        assert_eq!(followed(Ok(false)), Some(true));
        assert_eq!(followed(Ok(true)), Some(false));
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(followed(Err(denied)), None);
    }
}
