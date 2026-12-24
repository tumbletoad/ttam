#[cfg(test)]
mod tests;

use super::hierarchy::Candidate;
use super::prompt::{Projects, locate_transcript};
use super::read::{
    Budget, MAX_ENTRIES, MAX_PARSED, MAX_RECORD, NOT_READ_BUDGET, NOT_READ_FILES, Stamp, absent,
    bounded, file_stamp, read_metadata, written_before,
};
use super::roots::Root;
use super::rows::{apply_capacity, apply_transcript, child_agent, transcript_activity};
use super::stream::{ConsumedTail, ReadPlan, StartEvent, StreamKind};
use super::{ClaudeCollector, Scalar, safe_id, warn};
use crate::model::{Activity, Home, Provider, ProviderResult, RowKind, Verdict, VerdictStatus};
use crate::providers::shows;
use serde::Deserialize;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

/// Discovery state (directory snapshots, possibly live children, parsed
/// metadata) is kept this many cycles after it was last used, so a windowed
/// listing does not evict what earlier windows learned.
pub(super) const DISCOVERY_KEEP: u64 = 32;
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

/// A child started inside the interval that holds the parent's creation
/// instant may belong to a process that exited in the same second.
const START_UNCERTAIN: &str = "child run started within the uncertainty of the live parent process's start time (about one second on Linux); a same-second restart cannot be ruled out, so liveness is unknown";

/// Claude Code 2.1.323 (observed 2026-11-14) writes a workflow run's summary
/// only when the run ends, so a running run has only its journal and member
/// files. Journal records carry no timestamps.
const UNSUMMARIZED_EVIDENCE: &str = "workflow run without a summary yet: unmatched journal (key, agentId) start, member transcript identity and a first record no older than the live parent process";

#[derive(Clone)]
pub(super) enum Parsed {
    /// Finished native child or terminal workflow summary: history.
    Terminal,
    Native(NativeMeta),
    Summary(Workflow),
}

/// One child directory's discovery state.
#[derive(Default)]
pub(super) struct Listing {
    /// Sorted candidate names from the last read of at most `MAX_LISTING` entries.
    names: Vec<OsString>,
    /// The directory's mtime at that read.
    stamp: Option<std::time::SystemTime>,
    loaded: bool,
    /// The directory had more than `MAX_LISTING` entries at that read.
    overflow: bool,
    /// The last entry selected in the current pass; `None` at a pass start.
    after: Option<OsString>,
    pub(super) seen: u64,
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

impl ClaudeCollector {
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
        // The session's resumed process can send a subagent of an earlier one
        // on, which then writes to its old transcript again.
        let live_since = root.process.started_by_ms();
        let earlier = started < live_since;
        if earlier && data.last_at.is_none_or(|at| at < live_since) {
            // One that an earlier process left at work is nothing missing: a
            // process that sends it on writes to its transcript.
            if data.last_at >= Some(root.process.started_at_ms) {
                warn(
                    out,
                    "A subagent can be missing: it last wrote at about the start of its session's process, so it can be of an earlier one.",
                );
            }
            let reason = if started < root.process.started_at_ms {
                "unfinished child run started before the live parent process, and no record of it since then was read; resumed-run liveness is unknown"
            } else {
                START_UNCERTAIN
            };
            out.verdict(native_verdict(root, id, VerdictStatus::Unknown, reason));
            return None;
        }
        let parent = meta.parent_agent_id.or(data.parent_agent_id.clone());
        let mut agent = child_agent(
            home,
            root,
            RowKind::Subagent,
            id,
            id,
            started.max(root.process.started_at_ms),
            if earlier {
                "native child transcript identity and a record of it since the live parent process started"
            } else {
                "native child transcript identity and current-incarnation run start"
            },
        );
        self.bind_child_output(&transcript, &agent);
        agent.agent_type = meta.agent_type;
        agent.name = [meta.description, agent.agent_type.clone()]
            .into_iter()
            .flatten()
            .find(|s| shows(s))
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

    pub(super) fn plan_writer(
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
        let mut children = Children::default();
        for path in natives {
            if let Some(child) = self.native_unit(path, &mut children.tally) {
                children.add(Unit::Native(child));
            }
        }
        for dir in runs {
            let tally = &mut children.tally;
            if let Some(run) = self.run_unit(root, dir, &summaries_dir, tally, out) {
                children.add(Unit::Run(run));
            }
        }
        children
    }

    /// The child whose metadata file is `path`. `None` where the file is no
    /// child's or the child is known to have finished.
    fn native_unit(&mut self, path: PathBuf, tally: &mut Tally) -> Option<NativeUnit> {
        let id = path.file_name().and_then(native_id)?.to_owned();
        // Tracked again only while the child may be live.
        let tracked = self.active.remove(&path).is_some();
        let stamp = file_stamp(&path);
        let meta = match self.cached(&path, stamp) {
            Some(Parsed::Terminal) => {
                tally.native_finished += 1;
                return None;
            }
            Some(Parsed::Native(meta)) => Some(meta),
            _ => None,
        };
        Some(NativeUnit {
            path,
            id,
            stamp,
            meta,
            tracked,
        })
    }

    /// The workflow run in `dir`. `None` where the folder is no run's, the run
    /// is known to have ended or to have run before the live parent started, or
    /// whether it has a summary could not be checked.
    fn run_unit(
        &mut self,
        root: &Root,
        dir: PathBuf,
        summaries_dir: &Path,
        tally: &mut Tally,
        out: &mut ProviderResult,
    ) -> Option<RunUnit> {
        let run = dir.file_name()?.to_str()?.to_owned();
        let tracked = self.active.remove(&dir).is_some();
        if !safe_id(&run) || !dir.is_dir() {
            return None;
        }
        let summary = summaries_dir.join(format!("{run}.json"));
        let has_summary = match fs::symlink_metadata(&summary) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => {
                if tracked {
                    self.track(dir, out);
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
                return None;
            }
        };
        let (mut stamp, mut parsed) = (None, None);
        if has_summary {
            stamp = file_stamp(&summary);
            // A summary records its run's start, so one last written before
            // the live parent started cannot hold a current run. Skipped
            // unread; this can only omit members.
            if written_before(stamp, root.process.started_at_ms) {
                tally.earlier_summaries += 1;
                return None;
            }
            parsed = match self.cached(&summary, stamp) {
                Some(Parsed::Terminal) => {
                    tally.finished += 1;
                    return None;
                }
                Some(Parsed::Summary(parsed)) => Some(parsed),
                _ => None,
            };
        } else {
            // Every member start is a journal append, so a journal last
            // written before the parent started holds none.
            let journal = file_stamp(&dir.join("journal.jsonl"));
            if written_before(journal, root.process.started_at_ms) {
                tally.earlier_unsummarized += 1;
                return None;
            }
        }
        Some(RunUnit {
            run,
            dir,
            summary,
            stamp,
            parsed,
            tracked,
            has_summary,
        })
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
    pub(super) fn children(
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
        tally.report(root, out);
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
        agent.name = label
            .filter(|s| shows(s))
            .unwrap_or_else(|| format!("Workflow agent {id}"));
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

pub(super) struct WriterPlan {
    pub(super) transcript: Option<PathBuf>,
    pub(super) children: Children,
    pub(super) reads: usize,
}

impl WriterPlan {
    /// Reserve each writer's share in order of increasing demand. A small
    /// request leaves all its unused slots for the larger ones, even if it
    /// comes last in the scan. Reads refused before opening also carry over.
    pub(super) fn share_reads<'a>(plans: impl Iterator<Item = &'a mut Self>, budget: &mut Budget) {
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
pub(super) struct Children {
    live: Vec<Unit>,
    unread: Vec<Unit>,
    tally: Tally,
}

impl Children {
    /// A record still to be read waits behind the children that were possibly
    /// live last cycle and those that need no read.
    fn add(&mut self, unit: Unit) {
        if unit.needs_read() && !unit.tracked() {
            self.unread.push(unit);
        } else {
            self.live.push(unit);
        }
    }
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

    fn tracked(&self) -> bool {
        match self {
            Self::Native(n) => n.tracked,
            Self::Run(r) => r.tracked,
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

impl Tally {
    /// A decision for each count that is not zero.
    fn report(self, root: &Root, out: &mut ProviderResult) {
        let mut native = |status, reason: String| {
            out.verdict(
                Verdict::new(Provider::Claude, "native children", status, reason)
                    .process(root.process.key)
                    .session(root.session.clone()),
            );
        };
        if self.native_finished > 0 {
            native(
                VerdictStatus::Rejected,
                format!(
                    "{} finished native child runs are history, not live agents",
                    self.native_finished
                ),
            );
        }
        for (reason, count) in self.native_deferred {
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
            self.finished,
            VerdictStatus::Rejected,
            format!(
                "{} terminal workflow runs are history, not live agents",
                self.finished
            ),
        );
        aggregate(
            self.earlier_summaries,
            VerdictStatus::Rejected,
            format!(
                "{} workflow summaries were last written before the live parent process started: history of an earlier process incarnation, not read",
                self.earlier_summaries
            ),
        );
        aggregate(
            self.deferred,
            VerdictStatus::Unknown,
            format!(
                "{} workflow summaries not read this cycle (read budget or metadata file limit); possibly live runs were evaluated first, and the live view reads and caches terminal history over later cycles",
                self.deferred
            ),
        );
        aggregate(
            self.earlier_unsummarized,
            VerdictStatus::Rejected,
            format!(
                "{} workflow runs without a summary were last written before the live parent process started: an earlier process incarnation ran them and has exited",
                self.earlier_unsummarized
            ),
        );
        aggregate(
            self.settled,
            VerdictStatus::Rejected,
            format!(
                "{} workflow runs without a summary have no started member without a result (between agents or ending); no live members",
                self.settled
            ),
        );
    }
}

/// An aggregate decision about a root's workflow runs.
fn runs_verdict(root: &Root, status: VerdictStatus, reason: String) -> Verdict {
    Verdict::new(Provider::Claude, "workflow runs", status, reason)
        .process(root.process.key)
        .session(root.session.clone())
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

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct NativeMeta {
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
pub(super) struct Workflow {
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
