//! Sessions found by the file their process holds open, for a provider that
//! keeps a folder per session in a directory of folders,
//! `<root>/<folder>/<id>/`: the Cursor CLI and the Grok CLI. Each pass asks
//! again about the files found held, and finds new sessions by the folders
//! that changed. A session resumed in place changes no folder, so every
//! folder is read again when a candidate process appears, when one stops
//! showing a session, and after [`REDISCOVER_AFTER`] passes with nothing
//! left to ask about.

use super::listing::{Kept, MAX_ENTRIES, Tree, TreeListed};
use super::{is_uuid, shows};
use crate::homes::{Looks, PassHomes, listed};
use crate::model::{
    Agent, Conversation, Diagnostic, Home, Missed, ProcessInfo, ProcessKey, Provider,
    ProviderResult, Verdict, VerdictStatus, clean_text,
};
use crate::platform::{FileOwners, Rotation};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Files asked about per home and pass. Windows asks the kernel once per
/// file, at 15 to 20 ms each; Linux reads each candidate process's
/// descriptors once, whatever the number of files.
pub(super) const ASKED_PER_PASS: usize = if cfg!(windows) { 16 } else { MAX_ENTRIES };
/// How much earlier than its process's start a folder it changed may say it
/// was written: the coarsest file time resolution, two seconds, and more.
const WRITE_SLACK_MS: u64 = 5_000;
/// Passes with nothing left to ask about between two rediscoveries.
pub(super) const REDISCOVER_AFTER: usize = 10;
pub(super) const MAX_SESSIONS: usize = 64;
/// The most of a session's JSON file, or of a record like one, that is read.
pub(super) const MAX_META: u64 = 64 * 1024;
pub(super) const MAX_TEXT: usize = 128;

/// Where a provider keeps its sessions and what its notes call them.
pub struct Layout {
    pub provider: Provider,
    /// The directory of folders in the home, `sessions` or `chats`.
    pub dir: &'static str,
    /// Which entries of that directory are folders of sessions.
    pub folder: fn(&str) -> bool,
    /// The file a session's process holds open.
    pub held: &'static str,
    /// The file without which a session's folder is not asked about.
    pub sign: &'static str,
    /// What the notes call a session and its held file.
    pub session: &'static str,
    pub file: &'static str,
    /// The evidence of a holder.
    pub evidence: &'static str,
    /// What `explain` says of a row about the sessions a pass can miss.
    pub limit: &'static str,
}

impl Layout {
    /// The source of the notes on `home`.
    fn source(&self, home: &Home) -> String {
        format!("{}:{}", self.provider.id(), home.label)
    }

    /// The note on files whose holder was not found but may have been missed.
    fn missed(&self, found: &FileOwners) -> Option<String> {
        let open = found.answers.iter().filter(|a| a.held().is_none()).count();
        if open == 0 {
            return None;
        }
        let s = |n: usize| if n == 1 { "" } else { "s" };
        let mut why = Vec::new();
        // A question per file on Windows, a read of `/proc` or of a
        // file's status on Linux: either is a read.
        if found.failed > 0 {
            why.push(format!(
                "{} failed read{}{}",
                found.failed,
                s(found.failed),
                found
                    .failure
                    .as_deref()
                    .map(|why| format!(" ({why})"))
                    .unwrap_or_default()
            ));
        }
        if found.unverified > 0 {
            why.push(format!(
                "{} holder identit{} could not be read",
                found.unverified,
                if found.unverified == 1 { "y" } else { "ies" }
            ));
        }
        if found.limited {
            why.push("a bounded read reached its limit".to_owned());
        }
        if why.is_empty() {
            why.push("a process the scan could not read may hold one".to_owned());
        }
        Some(format!(
            "No holder was found for {open} {} {}{}, and one may have been missed: {}. A {} may not be shown.",
            self.provider.label(),
            self.file,
            s(open),
            why.join(", "),
            self.session
        ))
    }

    /// The note on folders that could not be read.
    fn unreadable(&self) -> String {
        format!(
            "The {} {} directory, or a folder in it, could not be read, so a {} in it may not be shown.",
            self.provider.label(),
            self.dir,
            self.session
        )
    }

    /// The note on what is left for later passes: folders to read, unless
    /// the read `ended`, and files that wait while this pass asked about
    /// `asked`.
    fn unfinished(&self, ended: bool, waiting: usize, asked: usize) -> Option<String> {
        let mut parts = Vec::new();
        if !ended {
            parts.push(format!("the {} directory is still being read", self.dir));
        }
        if waiting > 0 {
            parts.push(format!("{waiting} {}s wait to be asked about", self.file));
            parts.push(format!(
                "this pass asked about {asked}, and a pass asks about at most {ASKED_PER_PASS}"
            ));
        }
        (!parts.is_empty()).then(|| {
            format!(
                "A {} {} may not be shown yet: {}.",
                self.provider.label(),
                self.session,
                parts.join("; ")
            )
        })
    }
}

/// A session an ownership pass found held.
#[derive(Debug, Clone)]
pub struct Held {
    /// The session's ID, the name of its folder.
    pub id: String,
    /// The session's folder, `<root>/<folder>/<id>`.
    pub dir: PathBuf,
    /// The processes found holding its file, each with its creation
    /// identity read again.
    pub holders: Vec<ProcessKey>,
    pub evidence: &'static str,
}

/// What an ownership pass found in a home.
#[derive(Debug, Default)]
pub struct Ownership {
    pub sessions: Vec<Held>,
    pub diagnostics: Vec<Diagnostic>,
}

/// A provider that [`HeldCollector`] reads.
pub trait HeldProvider: Default + Send {
    const LAYOUT: Layout;

    /// Find in `sessions` those of `home` that the provider's `processes`
    /// run, with `ask` telling which candidates hold the files.
    fn find(
        sessions: &mut Sessions,
        home: &Home,
        source: &str,
        processes: &[&ProcessInfo],
        ask: impl FnOnce(&[PathBuf], &[ProcessKey]) -> FileOwners,
    ) -> Ownership;

    /// Fill in the rows of a home from what the sessions' folders say.
    fn read(rows: &mut [Row<'_>], source: &str, out: &mut ProviderResult);

    /// The decision on a process that owns no row and holds no session TTAM
    /// found. `elsewhere` says of one whose sessions are in no home the pass
    /// collected where they are: `that keeps its sessions in …`.
    fn unowned(process: &ProcessInfo, elsewhere: Option<&str>) -> (VerdictStatus, String);
}

/// The rows of a provider's live sessions.
#[derive(Default)]
pub struct HeldCollector<P> {
    homes: HashMap<PathBuf, Sessions>,
    provider: PhantomData<P>,
}

impl<P: HeldProvider> HeldCollector<P> {
    pub fn new() -> Self {
        Self::default()
    }

    /// The rows of the homes the pass reads, with `ask` telling which
    /// candidates hold the files. A home that could not be looked at keeps
    /// what was found in it, so a session found held is asked about first
    /// again once the home is read.
    pub(super) fn collect_homes(
        &mut self,
        homes: &PassHomes,
        processes: &[ProcessInfo],
        stop: &AtomicBool,
        mut ask: impl FnMut(&[PathBuf], &[ProcessKey]) -> FileOwners,
    ) -> Vec<(String, ProviderResult)> {
        self.homes.retain(|path, _| {
            homes
                .read
                .iter()
                .chain(&homes.unknown)
                .any(|home| &home.path == path)
        });
        // What `unowned` reads is this pass's, also of a home the pass stops
        // before or does not read.
        for state in self.homes.values_mut() {
            state.holders.clear();
        }
        let provider = P::LAYOUT.provider;
        let mut results = Vec::with_capacity(homes.read.len());
        for home in &homes.read {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let subject = crate::watch::Subject::Home(provider, &home.label);
            let Some(result) = crate::watch::reading(subject, || {
                let ownership = self.owners_with(home, processes, &mut ask);
                if stop.load(Ordering::Relaxed) {
                    return None;
                }
                let mut result = self.collect(home, processes, &ownership.sessions);
                result.diagnostics.splice(0..0, ownership.diagnostics);
                Some(result)
            }) else {
                break;
            };
            results.push((home.id(provider), result));
        }
        results
    }

    /// The processes that run the home's sessions, by the file each holds
    /// open.
    pub(crate) fn owners_with(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        ask: impl FnOnce(&[PathBuf], &[ProcessKey]) -> FileOwners,
    ) -> Ownership {
        let own: Vec<&ProcessInfo> = processes
            .iter()
            .filter(|p| crate::platform::provider_for_process(p) == Some(P::LAYOUT.provider))
            .collect();
        let sessions = self.homes.entry(home.path.clone()).or_default();
        P::find(sessions, home, &P::LAYOUT.source(home), &own, ask)
    }

    /// The rows of the home's live sessions, each shown through the first
    /// live process that holds its file.
    pub(crate) fn collect(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        held: &[Held],
    ) -> ProviderResult {
        let Layout {
            provider,
            session: kind,
            file,
            limit,
            ..
        } = P::LAYOUT;
        let mut out = ProviderResult::default();
        let source = P::LAYOUT.source(home);
        let home_id = home.id(provider);
        let live: HashMap<ProcessKey, &ProcessInfo> =
            processes.iter().map(|p| (p.key, p)).collect();
        let too_many = format!("live {kind} limit ({MAX_SESSIONS}) reached; not collected");
        let another = format!("another process holds the same {file}");
        let mut rows: Vec<Row> = Vec::new();
        let mut left_out = false;
        for session in held {
            let first = session
                .holders
                .iter()
                .copied()
                .find(|k| live.contains_key(k));
            let limited = first.is_some() && rows.len() == MAX_SESSIONS;
            left_out |= limited;
            for &holder in &session.holders {
                let (status, reason) = match live.get(&holder) {
                    None => (
                        VerdictStatus::Rejected,
                        "owner no longer matches a live process creation identity",
                    ),
                    Some(_) if limited => (VerdictStatus::Unknown, too_many.as_str()),
                    Some(_) if Some(holder) != first => (VerdictStatus::Rejected, another.as_str()),
                    Some(process) => {
                        rows.push(Row::new(provider, home, &home_id, session, process));
                        continue;
                    }
                };
                out.verdict(
                    Verdict::new(provider, "session owner", status, reason)
                        .process(holder)
                        .session(session.id.clone())
                        .detail(session.evidence),
                );
            }
        }
        if left_out {
            out.diagnostics.push(Diagnostic::warning(
                &source,
                format!(
                    "More than {MAX_SESSIONS} live {} {kind}s; the others are not shown.",
                    provider.label()
                ),
            ));
        }
        self.homes.entry(home.path.clone()).or_default().holders = held
            .iter()
            .flat_map(|session| session.holders.iter().copied())
            .collect();
        P::read(&mut rows, &source, &mut out);
        for Row { session, agent, .. } in rows {
            let verdict = Verdict::new(
                provider,
                "session owner",
                VerdictStatus::Shown,
                "exact live process ownership",
            )
            .process(agent.owner)
            .session(session.id.clone())
            .detail(session.evidence)
            .detail(format!("activity: {}", agent.activity_source))
            .detail(limit)
            .row(agent.id.clone());
            out.verdict(crate::explain::row_details(verdict, &agent));
            out.agents.push(agent);
        }
        out
    }
}

impl<P: HeldProvider> super::Sessions for HeldCollector<P> {
    fn collect(
        &mut self,
        homes: &PassHomes,
        processes: &mut [ProcessInfo],
        missed: &Missed,
        stop: &AtomicBool,
    ) -> Vec<(String, ProviderResult)> {
        self.collect_homes(homes, processes, stop, |files, candidates| {
            crate::platform::file_owners(files, candidates, missed, stop)
        })
    }

    fn unowned(
        &self,
        process: &ProcessInfo,
        all: &[Home],
        present: &[Home],
        looks: &mut Looks,
    ) -> Option<Verdict> {
        // A holder without a row has a decision on the session it holds.
        if self
            .homes
            .values()
            .any(|s| s.holders.contains(&process.key))
        {
            return None;
        }
        let not_read = super::home_not_read(process, all, looks);
        let elsewhere = process.home().filter(|path| !listed(present, path));
        let elsewhere = elsewhere.map(|path| match not_read {
            Some(home) => format!("that keeps its {}s {home}", P::LAYOUT.session),
            None => format!(
                "that keeps its {}s in {}, which is not collected",
                P::LAYOUT.session,
                crate::wire::display_path(path)
            ),
        });
        let (status, reason) = P::unowned(process, elsewhere.as_deref());
        let verdict = Verdict::new(P::LAYOUT.provider, "process", status, reason);
        Some(verdict.process(process.key))
    }

    fn forget(&mut self, home: &Path) {
        self.homes.remove(home);
    }
}

/// A live session, the process it is shown through and its row.
pub struct Row<'a> {
    pub session: &'a Held,
    pub process: &'a ProcessInfo,
    pub agent: Agent,
}

impl<'a> Row<'a> {
    /// The row as the process alone tells it.
    fn new(
        provider: Provider,
        home: &Home,
        home_id: &str,
        session: &'a Held,
        process: &'a ProcessInfo,
    ) -> Self {
        let conversation = Conversation::new(provider, home_id, session.id.as_str());
        let agent = Agent {
            profile: home.label.clone(),
            evidence: session.evidence.into(),
            ..Agent::session(conversation, process.key)
        };
        Self {
            session,
            process,
            agent,
        }
    }

    /// Give the row the folder and the title its session records. One
    /// without a title goes by its folder, else by its ID. The path stays
    /// whole, as the read of its file is bounded and a display cuts it.
    pub fn named(&mut self, folder: Option<&str>, title: Option<&str>) {
        let folder = folder.map(|path| clean_text(path.trim()));
        self.agent.project = folder
            .filter(|path| !path.is_empty())
            .map(|path| crate::wire::strip_verbatim(&path));
        let last = |path: &str| {
            let mut parts = path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']);
            parts.next().and_then(name)
        };
        self.agent.name = title
            .and_then(name)
            .or_else(|| self.agent.project.as_deref().and_then(last))
            .unwrap_or_else(|| self.session.id.clone());
    }
}

/// Whether the process runs in `home` as far as it says.
pub(super) fn runs_in(process: &ProcessInfo, home: &Home) -> bool {
    let path = process.home();
    path.is_some_and(|path| listed(std::slice::from_ref(home), path))
}

/// A text of a provider's record, cut to what a row shows.
pub(super) fn text(value: &str) -> Option<String> {
    let value = clean_text(value);
    let value: String = value.trim().chars().take(MAX_TEXT).collect();
    (!value.is_empty()).then_some(value)
}

/// A [`text`] that names a row or says what kind it is, so a line has to show
/// something of it.
pub(super) fn name(value: &str) -> Option<String> {
    text(value).filter(|name| shows(name))
}

/// `None` when the file is missing, larger than [`MAX_META`] or not
/// understood.
pub(super) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    // The reads of the session before this one answered.
    crate::watch::progress();
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_META + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_META {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// What a collector keeps of a home between passes.
#[derive(Default)]
pub struct Sessions {
    tree: Tree,
    /// The sessions a read kept, as `<folder>/<id>`, that no question
    /// answered for yet, at most [`MAX_ENTRIES`].
    waiting: BTreeSet<String>,
    /// The order the files are asked about in.
    rotation: Rotation,
    /// The last pass found a session held by every expected candidate, so
    /// the older sessions are not asked about.
    all_found: bool,
    /// The candidates of the last pass.
    candidates: HashSet<ProcessKey>,
    /// Passes with nothing left to ask about since the last rediscovery.
    quiet: usize,
    /// The live processes this pass found holding a session.
    holders: HashSet<ProcessKey>,
}

/// Whether a session folder holds its sign, from a look for it: `None` when
/// the folder could not be read, which tells nothing of the sign.
fn has_sign(found: std::io::Result<fs::Metadata>) -> Option<bool> {
    match found {
        Ok(meta) => Some(meta.is_file()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Some(false)
        }
        Err(_) => None,
    }
}

fn session_dir(root: &Path, name: &str) -> PathBuf {
    let (folder, id) = name.split_once('/').unwrap_or(("", name));
    root.join(folder).join(id)
}

impl Sessions {
    /// The sessions in `home` that `candidates` hold, with `ask` telling
    /// which candidates hold the files. A session whose folder did not
    /// change since the earliest candidate started is looked for only while
    /// an `expected` candidate shows none (one found held stays in the
    /// rotation), so history does not fill the question.
    pub fn find(
        &mut self,
        layout: &Layout,
        home: &Path,
        source: &str,
        candidates: &[&ProcessInfo],
        expected: impl Fn(&ProcessInfo) -> bool,
        ask: impl FnOnce(&[PathBuf], &[ProcessKey]) -> FileOwners,
    ) -> Ownership {
        let root = &home.join(layout.dir);
        let listed = self.look(layout, root, candidates);
        let names: BTreeSet<String> = self
            .waiting
            .iter()
            .cloned()
            .chain(self.rotation.first().map(str::to_owned))
            .collect();
        let names: Vec<String> = names.into_iter().collect();
        let (chosen, _) = self.rotation.choose(&names, ASKED_PER_PASS);
        let asking: Vec<&String> = chosen.iter().map(|&n| &names[n]).collect();
        let asked: Vec<PathBuf> = asking
            .iter()
            .map(|name| session_dir(root, name).join(layout.held))
            .collect();
        let keys: Vec<ProcessKey> = candidates.iter().map(|p| p.key).collect();
        let found = ask(&asked, &keys);
        self.rotation.found(
            asking
                .iter()
                .zip(&found.answers)
                .map(|(name, answer)| (name.as_str(), answer.held())),
        );
        let mut sessions = Vec::new();
        for (name, answer) in asking.iter().zip(&found.answers) {
            if answer.held().is_some() {
                self.waiting.remove(*name);
            }
            if !answer.owners.is_empty() {
                sessions.push(Held {
                    id: name.rsplit('/').next().unwrap_or_default().to_owned(),
                    dir: session_dir(root, name),
                    holders: answer.owners.clone(),
                    evidence: layout.evidence,
                });
            }
        }
        if listed.ended && self.waiting.is_empty() {
            self.quiet += 1;
        }
        let all_found = candidates
            .iter()
            .all(|p| !expected(p) || sessions.iter().any(|held| held.holders.contains(&p.key)));
        // A process that let its session go may have resumed another.
        if self.all_found && !all_found {
            self.rediscover();
        }
        self.all_found = all_found;
        let notes = [
            layout.missed(&found),
            listed.unreadable.then(|| layout.unreadable()),
            layout.unfinished(listed.ended, names.len() - asking.len(), asking.len()),
        ];
        Ownership {
            sessions,
            diagnostics: notes
                .into_iter()
                .flatten()
                .map(|note| Diagnostic::warning(source, note))
                .collect(),
        }
    }

    /// Read every folder again.
    fn rediscover(&mut self) {
        self.tree.rediscover();
        self.quiet = 0;
    }

    /// Read the folders under `root` that changed, or all of them when it is
    /// time, for sessions that `candidates` may hold.
    fn look(&mut self, layout: &Layout, root: &Path, candidates: &[&ProcessInfo]) -> TreeListed {
        let arrived = candidates.iter().any(|p| !self.candidates.contains(&p.key));
        self.candidates = candidates.iter().map(|p| p.key).collect();
        // A process that appeared may have resumed an older session.
        let looking = !self.all_found || arrived;
        if arrived || self.quiet >= REDISCOVER_AFTER {
            self.rediscover();
        }
        let since = candidates
            .iter()
            .map(|p| p.started_at_ms)
            .filter(|&at| at > 0)
            .min()
            .map(|at| at.saturating_sub(WRITE_SLACK_MS));
        let fresh = |written: Option<u64>| match (since, written) {
            (Some(since), Some(written)) => written >= since,
            _ => true,
        };
        let mut budget = MAX_ENTRIES;
        self.tree.read(
            root,
            layout.folder,
            |folder, id, written, changed_after| {
                // A folder read for a change keeps the entries written since
                // its time before. One with that very time was there before,
                // and a change within one tick of the clock leaves the
                // folder's time as it was: the next rediscovery finds it.
                let new = match (changed_after, written) {
                    (Some(after), Some(written)) => written > after,
                    _ => true,
                };
                if !is_uuid(id) || !new || !(looking || fresh(written)) {
                    return Kept::Not;
                }
                match has_sign(fs::symlink_metadata(
                    root.join(folder).join(id).join(layout.sign),
                )) {
                    Some(true) => Kept::Name(format!("{folder}/{id}")),
                    Some(false) => Kept::Not,
                    None => Kept::Unreadable,
                }
            },
            &mut self.waiting,
            &mut budget,
        )
    }
}

#[cfg(test)]
pub(super) mod fixture {
    use super::*;
    use crate::platform::Holders;
    use std::cell::RefCell;

    /// A pass over `home` in which each session of `holds` is held by its
    /// process, and the files it asked about. `complete` tells whether each
    /// question answered for every candidate.
    pub(crate) fn pass<P: HeldProvider>(
        collector: &mut HeldCollector<P>,
        home: &Home,
        processes: &[ProcessInfo],
        holds: &[(&str, ProcessKey)],
        complete: bool,
    ) -> (ProviderResult, Vec<PathBuf>) {
        let asked = RefCell::new(Vec::new());
        let sessions = home.path.join(P::LAYOUT.dir);
        let homes = PassHomes {
            read: vec![home.clone()],
            unknown: Vec::new(),
        };
        let stop = AtomicBool::new(false);
        let mut results = collector.collect_homes(&homes, processes, &stop, |files, candidates| {
            asked.borrow_mut().extend_from_slice(files);
            let owners = |file: &PathBuf| {
                let held = holds.iter().filter(|(id, key)| {
                    candidates.contains(key)
                        && file.starts_with(&sessions)
                        && file.parent().unwrap().ends_with(id)
                });
                held.map(|(_, key)| *key).collect()
            };
            FileOwners {
                answers: files
                    .iter()
                    .map(|file| Holders {
                        owners: owners(file),
                        complete,
                    })
                    .collect(),
                ..FileOwners::default()
            }
        });
        let (_, result) = results.pop().expect("the home's result");
        (result, asked.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_of_which_a_line_shows_nothing_is_none() {
        assert_eq!(name(" \u{200e}\n\u{202e} "), None);
        assert_eq!(name(" \u{200e}a\nb ").as_deref(), Some("\u{200e}a b"));
        // It is still the newest model or tool, so none before it shows.
        assert_eq!(text(" \u{202e} ").as_deref(), Some("\u{202e}"));
    }

    #[test]
    fn a_sign_that_could_not_be_looked_for_is_not_taken_for_an_absent_one() {
        use std::io::{Error, ErrorKind};
        assert_eq!(has_sign(Err(Error::from(ErrorKind::NotFound))), Some(false));
        assert_eq!(
            has_sign(Err(Error::from(ErrorKind::NotADirectory))),
            Some(false)
        );
        assert_eq!(
            has_sign(Err(Error::from(ErrorKind::PermissionDenied))),
            None
        );
    }

    #[test]
    fn the_note_on_a_missed_holder_says_why() {
        let layout = <crate::providers::grok::Grok as HeldProvider>::LAYOUT;
        let found = |failed, failure: Option<&str>, unverified, limited| FileOwners {
            answers: vec![crate::platform::Holders::default()],
            failed,
            failure: failure.map(str::to_owned),
            unverified,
            limited,
        };
        for (found, why) in [
            (found(1, None, 0, false), "1 failed read"),
            (
                found(2, Some("access denied"), 0, true),
                "2 failed reads (access denied), a bounded read reached its limit",
            ),
            (
                found(0, None, 1, false),
                "1 holder identity could not be read",
            ),
            (
                found(0, None, 2, false),
                "2 holder identities could not be read",
            ),
            (
                found(0, None, 0, false),
                "a process the scan could not read may hold one",
            ),
        ] {
            let note = layout.missed(&found).unwrap();
            assert!(note.contains(&format!("missed: {why}. ")), "{note}");
        }
    }

    #[test]
    fn a_file_over_the_limit_is_not_read_as_what_stands_within_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signals.json");
        let whole = "{}".to_owned() + &" ".repeat(MAX_META as usize - 2);
        fs::write(&path, &whole).unwrap();
        assert!(read_json::<serde_json::Value>(&path).is_some());
        fs::write(&path, whole + " ").unwrap();
        assert!(read_json::<serde_json::Value>(&path).is_none());
    }
}
