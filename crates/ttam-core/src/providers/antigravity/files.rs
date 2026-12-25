//! Which agy process holds which conversation file of a home open: a
//! conversation's database while agy has it loaded, and the CLI's presence
//! lock for as long as the CLI runs it.

use super::{Mode, conversation_id, mode};
use crate::model::{
    Diagnostic, Home, OwnershipResult, ProcessInfo, ProcessKey, Provider, SessionOwner,
};
use crate::platform::{FileOwners, Holders, Rotation};
use crate::providers::listing::{Listed, Listing, MAX_ENTRIES};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// Conversation databases asked about per home and pass. Windows asks the
/// kernel once per file, at 15 to 20 ms each; Linux reads each candidate
/// process's descriptors once, whatever the number of files.
pub(super) const ASKED_PER_PASS: usize = if cfg!(windows) { 16 } else { MAX_ENTRIES };
/// How much earlier than its process's start a file it wrote may say it
/// was written: the coarsest file time resolution, two seconds, and more.
const WRITE_SLACK_MS: u64 = 5_000;

/// What the passes over a home learned of its conversation files, each by its
/// name: `<id>.db` or `<id>.lock`.
#[derive(Default)]
pub(super) struct Files {
    /// The order they are asked about in.
    rotation: Rotation,
    /// The holders of each file the last answer for it showed held, and
    /// whether that answer was complete.
    holders: HashMap<String, Holders>,
    /// The `conversations` directory: its read so far.
    conversations: Listing,
    /// The `presence` directory: its read so far.
    presence: Listing,
    /// The files the listings found that were not asked about yet, at most
    /// [`MAX_ENTRIES`].
    waiting: BTreeSet<String>,
    /// The last pass could not tell which of them every agy process holds.
    pub(super) unverified: bool,
}

/// What a pass asked, and the answers.
struct Asked {
    /// The files it could ask about.
    names: Vec<String>,
    /// Those it asked about, by position in `names`.
    chosen: Vec<usize>,
    /// These are all of them.
    all: bool,
    found: FileOwners,
}

/// A conversation and a process that holds a file of it.
struct Held {
    id: String,
    process: ProcessKey,
    /// The process holds the database, not only the lock.
    database: bool,
}

impl Files {
    /// The processes that run the home's conversations, by the files they
    /// hold open, with `ask` telling which candidates hold the files.
    pub(super) fn owners(
        &mut self,
        home: &Home,
        processes: &[ProcessInfo],
        ask: impl FnOnce(&[PathBuf], &[ProcessKey]) -> FileOwners,
    ) -> OwnershipResult {
        let agy: Vec<&ProcessInfo> = processes
            .iter()
            .filter(|p| crate::platform::provider_for_process(p) == Some(Provider::Antigravity))
            .collect();
        if agy.is_empty() {
            return OwnershipResult::default();
        }
        let candidates: Vec<ProcessKey> = agy.iter().map(|p| p.key).collect();
        let listed = self.list(&home.path, &agy);
        let names = self.names();
        let (chosen, all) = self.rotation.choose(&names, ASKED_PER_PASS);
        let files: Vec<PathBuf> = chosen
            .iter()
            .map(|&n| home.path.join(directory(&names[n])).join(&names[n]))
            .collect();
        let asked = Asked {
            found: ask(&files, &candidates),
            names,
            chosen,
            all,
        };
        self.learn(&asked);
        let held = asked.held();
        self.prefer_locks(&asked, &held, &agy);
        self.unverified = !(asked.all
            && asked.answered()
            && listed.iter().all(|read| read.whole && !read.unreadable));
        OwnershipResult {
            diagnostics: self.notes(home, &agy, &asked, &held, &listed),
            owners: held.into_iter().map(SessionOwner::from).collect(),
            ..OwnershipResult::default()
        }
    }

    /// Read on in the two directories of `home` for files to ask about. A
    /// database is asked about only with its `-wal` or `-shm` beside it,
    /// which a clean exit removes, so history does not fill the question.
    fn list(&mut self, home: &Path, agy: &[&ProcessInfo]) -> [Listed; 2] {
        // A file last written before every running agy process started is
        // none of theirs, unless one of them reopened it: such a file is
        // asked about once its conversation was found by another.
        let since = agy
            .iter()
            .map(|p| p.started_at_ms)
            .filter(|&at| at > 0)
            .min()
            .map(|at| at.saturating_sub(WRITE_SLACK_MS));
        let fresh = |written: Option<u64>| match (since, written) {
            (Some(since), Some(written)) => written >= since,
            _ => true,
        };
        let databases = self.conversations.read(
            &home.join(CONVERSATIONS),
            |entry| {
                let id = entry
                    .name
                    .strip_suffix(".db-wal")
                    .or_else(|| entry.name.strip_suffix(".db-shm"))?;
                (conversation_id(id) && fresh(entry.written)).then(|| format!("{id}.db"))
            },
            &mut self.waiting,
            &mut MAX_ENTRIES.clone(),
        );
        let locks = self.presence.read(
            &home.join(PRESENCE),
            |entry| {
                let id = entry.name.strip_suffix(".lock")?;
                (conversation_id(id) && fresh(entry.written)).then(|| entry.name.to_owned())
            },
            &mut self.waiting,
            &mut MAX_ENTRIES.clone(),
        );
        [databases, locks]
    }

    /// The files to ask about, sorted: those that wait, and those the last
    /// answer showed held.
    fn names(&mut self) -> Vec<String> {
        let mut names: BTreeSet<String> = self
            .waiting
            .iter()
            .cloned()
            .chain(self.rotation.first().map(str::to_owned))
            .collect();
        let holders = &mut self.holders;
        holders.retain(|name, _| names.contains(name));
        // A conversation whose lock a question showed held by the process
        // that held its database is asked about by its lock alone, so it
        // takes one place in a pass. A lock another process holds does not
        // tell whether the database is still held, nor do holders of either
        // that a question may have missed.
        names.retain(|name| {
            name.strip_suffix(".db").is_none_or(|id| {
                let (Some(lock), Some(database)) =
                    (holders.get(&format!("{id}.lock")), holders.get(name))
                else {
                    return true;
                };
                !(lock.complete && database.complete && lock.owners == database.owners)
            })
        });
        self.waiting.retain(|name| names.contains(name));
        names.into_iter().collect()
    }

    /// Keep what the answers say.
    fn learn(&mut self, asked: &Asked) {
        self.rotation
            .found(asked.answers().map(|(name, answer)| (name, answer.held())));
        for (name, answer) in asked.answers() {
            match answer.held() {
                Some(true) => {
                    let mut answer = answer.clone();
                    answer.owners.sort_unstable();
                    self.holders.insert(name.to_owned(), answer);
                }
                Some(false) => {
                    self.holders.remove(name);
                }
                None => {
                    self.doubt(name);
                    continue;
                }
            }
            self.waiting.remove(name);
        }
        // A question that was stopped before it came to a file is no answer
        // either.
        for name in asked.unanswered() {
            self.doubt(name);
        }
    }

    /// What an earlier answer proved of the file may no longer hold.
    fn doubt(&mut self, name: &str) {
        if let Some(earlier) = self.holders.get_mut(name) {
            earlier.complete = false;
        }
    }

    /// A CLI's conversation found by its database is asked about by its lock
    /// as well, which the CLI holds until it exits, so its row stays while agy
    /// lets the database go. The lock stands in for the database only once a
    /// question showed it held: a lock left by a forced stop is held by none.
    fn prefer_locks(&mut self, asked: &Asked, held: &[Held], agy: &[&ProcessInfo]) {
        for Held { id, process, .. } in held {
            let lock = format!("{id}.lock");
            let cli = agy
                .iter()
                .any(|p| p.key == *process && mode(&p.args) == Mode::Cli);
            if cli && !asked.chosen.iter().any(|&n| asked.names[n] == lock) {
                self.rotation.prefer(&lock);
            }
        }
    }

    /// What the pass could not tell of the home.
    fn notes(
        &self,
        home: &Home,
        agy: &[&ProcessInfo],
        asked: &Asked,
        held: &[Held],
        listed: &[Listed; 2],
    ) -> Vec<Diagnostic> {
        let source = home.source(Provider::Antigravity);
        let mut notes = Vec::new();
        let found = &asked.found;
        // A holder found shows its row, but an answer that may miss another
        // tells nothing of the others.
        let unverified = asked.unverified();
        if unverified > 0 {
            notes.push(Diagnostic::warning(
                &source,
                format!(
                    "Ownership of {unverified} conversation files could not be verified: {} questions failed{}, {} holder identities could not be read{}. A session they hold may be missing, so coverage is incomplete.",
                    found.failed,
                    found
                        .failure
                        .as_deref()
                        .map(|why| format!(" ({why})"))
                        .unwrap_or_default(),
                    found.unverified,
                    if found.limited {
                        " and a bounded read reached its limit"
                    } else {
                        ""
                    },
                ),
            ));
        }
        if listed.iter().any(|read| read.unreadable) {
            notes.push(Diagnostic::warning(
                &source,
                "The conversations or presence directory could not be read; coverage is incomplete.",
            ));
        }
        // How long a whole read takes depends on what the directories hold
        // by then, so only a file already waiting has a bound: it waits
        // behind at most the others in the turn, of which a pass asks about
        // at least a quarter of its questions.
        if !asked.all || !listed.iter().all(|read| read.whole) {
            let each = (ASKED_PER_PASS / 4).max(1);
            let [databases, locks] = listed;
            let read = match databases.took.zip(locks.took) {
                Some((a, b)) => format!("the last whole read of them took {} passes", a.max(b)),
                None => "the first whole read of them is under way".into(),
            };
            let queue = if self.waiting.is_empty() {
                String::new()
            } else {
                format!(
                    " {} files wait, of which a pass asks about {each} or more, so each of them is asked about within {} passes.",
                    self.waiting.len(),
                    asked.names.len().div_ceil(each)
                )
            };
            notes.push(Diagnostic::warning(
                &source,
                format!(
                    "Not every conversation file was asked about this pass: the conversations and presence directories are read {MAX_ENTRIES} entries a pass, and {read}.{queue} A conversation opened meanwhile is asked about once a read of its directory reaches it, so coverage is incomplete."
                ),
            ));
        }
        if !asked.all {
            return notes;
        }
        // This home's session processes that may run a conversation not
        // shown, as of a pass that asked about all of them: a server that
        // runs its sessions itself may serve more than it holds open, while
        // a worker or a CLI runs one.
        let count = |counted: fn(Mode, bool) -> bool| {
            agy.iter()
                .filter(|p| {
                    p.home()
                        .is_some_and(|path| crate::homes::listed(std::slice::from_ref(home), path))
                        && counted(mode(&p.args), held.iter().any(|held| held.process == p.key))
                })
                .count()
        };
        let plural = |n: usize| if n == 1 { ("", "s") } else { ("es", "") };
        let servers = count(|mode, holds| match mode {
            Mode::AcpServer { per_session: false } => true,
            Mode::AcpWorker => !holds,
            _ => false,
        });
        if servers > 0 {
            let (es, _) = plural(servers);
            notes.push(Diagnostic::info(
                &source,
                format!(
                    "Idle sessions of {servers} agy acp process{es} are not shown: agy lets an idle conversation go after about 30 seconds, and an ACP session leaves nothing else that ties it to its process."
                ),
            ));
        }
        let clis = count(|mode, holds| mode == Mode::Cli && !holds);
        if clis > 0 && asked.answered() {
            let (es, s) = plural(clis);
            notes.push(Diagnostic::info(
                &source,
                format!(
                    "{clis} agy CLI process{es} hold{s} none of the conversation files asked about. Such a CLI may have no conversation yet, or may run one it resumed before TTAM started and left idle since, which is found once agy opens it again."
                ),
            ));
        }
        notes
    }
}

impl Asked {
    /// The files asked about that got an answer, with it.
    fn answers(&self) -> impl Iterator<Item = (&str, &Holders)> {
        let names = self.chosen.iter().map(|&n| self.names[n].as_str());
        names.zip(&self.found.answers)
    }

    /// The files asked about that the question did not come to.
    fn unanswered(&self) -> impl Iterator<Item = &str> {
        let missed = self.chosen.iter().skip(self.found.answers.len());
        missed.map(|&n| self.names[n].as_str())
    }

    /// The answers that may miss a holder.
    fn unverified(&self) -> usize {
        let answers = self.found.answers.iter();
        answers.filter(|answer| !answer.complete).count()
    }

    /// Every file asked about got a whole answer.
    fn answered(&self) -> bool {
        self.unanswered().next().is_none() && self.unverified() == 0
    }

    /// Each conversation with each process that holds its files.
    fn held(&self) -> Vec<Held> {
        let mut held: Vec<Held> = Vec::new();
        for (name, answer) in self.answers() {
            let (id, kind) = name.split_once('.').unwrap_or((name, ""));
            let database = kind == "db";
            for &process in &answer.owners {
                let known = held.iter_mut().find(|h| h.id == id && h.process == process);
                match known {
                    Some(held) => held.database |= database,
                    None => held.push(Held {
                        id: id.to_owned(),
                        process,
                        database,
                    }),
                }
            }
        }
        held
    }
}

impl From<Held> for SessionOwner {
    fn from(held: Held) -> Self {
        Self {
            session_id: held.id,
            owner: held.process,
            evidence: if held.database {
                crate::platform::ANTIGRAVITY_OWNER
            } else {
                crate::platform::ANTIGRAVITY_LOCK_OWNER
            }
            .into(),
            rollout_path: None,
        }
    }
}

const CONVERSATIONS: &str = "conversations";
const PRESENCE: &str = "presence";

/// The directory of a home that keeps the file `name`.
fn directory(name: &str) -> &'static str {
    if name.ends_with(".lock") {
        PRESENCE
    } else {
        CONVERSATIONS
    }
}

#[cfg(test)]
mod tests;
