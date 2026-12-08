//! Sessions found by the file their process holds open, for a provider that
//! keeps a folder per session in a directory of folders,
//! `<root>/<folder>/<id>/`: the Cursor CLI and the Grok CLI. Each pass asks
//! again about the files found held, and finds new sessions by the folders
//! that changed. A session resumed in place changes no folder, so every
//! folder is read again when a candidate process appears, when one stops
//! showing a session, and after [`REDISCOVER_AFTER`] passes with nothing
//! left to ask about.

use super::is_uuid;
use super::listing::{Kept, MAX_ENTRIES, Tree};
use crate::model::{Diagnostic, ProcessInfo, ProcessKey};
use crate::platform::{FileOwners, Rotation};
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Files asked about per home and pass. Windows asks the kernel once per
/// file, at 15 to 20 ms each; Linux reads each candidate process's
/// descriptors once, whatever the number of files.
pub(super) const ASKED_PER_PASS: usize = if cfg!(windows) { 16 } else { MAX_ENTRIES };
/// How much earlier than its process's start a folder it changed may say it
/// was written: the coarsest file time resolution, two seconds, and more.
const WRITE_SLACK_MS: u64 = 5_000;
/// Passes with nothing left to ask about between two rediscoveries.
pub(super) const REDISCOVER_AFTER: usize = 10;

/// Where a provider keeps its sessions and what its notes call them.
pub(super) struct Layout {
    /// The provider, as the notes name it.
    pub provider: &'static str,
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

/// What a collector keeps of a home between passes.
#[derive(Default)]
pub(super) struct Sessions {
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
    pub holders: HashSet<ProcessKey>,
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
    /// The sessions under `root` that `candidates` hold, with `ask` telling
    /// which candidates hold the files. A session whose folder did not
    /// change since the earliest candidate started is looked for only while
    /// an `expected` candidate shows none (one found held stays in the
    /// rotation), so history does not fill the question.
    pub fn find(
        &mut self,
        layout: &Layout,
        root: &Path,
        source: &str,
        candidates: &[&ProcessInfo],
        expected: impl Fn(&ProcessInfo) -> bool,
        ask: impl FnOnce(&[PathBuf], &[ProcessKey]) -> FileOwners,
    ) -> Ownership {
        let mut result = Ownership::default();
        let keys: Vec<ProcessKey> = candidates.iter().map(|p| p.key).collect();
        let arrived = keys.iter().any(|key| !self.candidates.contains(key));
        // A process that appeared may have resumed an older session.
        let looking = !self.all_found || arrived;
        if arrived || self.quiet >= REDISCOVER_AFTER {
            self.tree.rediscover();
            self.quiet = 0;
        }
        self.candidates = keys.iter().copied().collect();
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
        let listed = self.tree.read(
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
        );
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
        let found = ask(&asked, &keys);
        self.rotation.found(
            asking
                .iter()
                .zip(&found.answers)
                .map(|(name, answer)| (name.as_str(), answer.held())),
        );
        for (name, answer) in asking.iter().zip(&found.answers) {
            if answer.held().is_some() {
                self.waiting.remove(*name);
            }
            if !answer.owners.is_empty() {
                result.sessions.push(Held {
                    id: name.rsplit('/').next().unwrap_or_default().to_owned(),
                    dir: session_dir(root, name),
                    holders: answer.owners.clone(),
                    evidence: layout.evidence,
                });
            }
        }
        let Layout {
            provider,
            dir,
            session,
            file,
            ..
        } = layout;
        let s = |n: usize| if n == 1 { "" } else { "s" };
        let open = found.answers.iter().filter(|a| a.held().is_none()).count();
        if open > 0 {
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
            result.diagnostics.push(Diagnostic::warning(
                source,
                format!(
                    "No holder was found for {open} {provider} {file}{}, and one may have been missed: {}. A {session} may not be shown.",
                    s(open),
                    why.join(", ")
                ),
            ));
        }
        if listed.unreadable {
            result.diagnostics.push(Diagnostic::warning(
                source,
                format!(
                    "The {provider} {dir} directory, or a folder in it, could not be read, so a {session} in it may not be shown."
                ),
            ));
        }
        let waiting = names.len() - asking.len();
        if !listed.ended || waiting > 0 {
            let mut parts = Vec::new();
            if !listed.ended {
                parts.push(format!("the {dir} directory is still being read"));
            }
            if waiting > 0 {
                parts.push(format!("{waiting} {file}s wait to be asked about"));
                parts.push(format!(
                    "this pass asked about {}, and a pass asks about at most {ASKED_PER_PASS}",
                    asking.len()
                ));
            }
            result.diagnostics.push(Diagnostic::warning(
                source,
                format!(
                    "A {provider} {session} may not be shown yet: {}.",
                    parts.join("; ")
                ),
            ));
        }
        if listed.ended && self.waiting.is_empty() {
            self.quiet += 1;
        }
        let all_found = candidates.iter().all(|p| {
            !expected(p)
                || result
                    .sessions
                    .iter()
                    .any(|held| held.holders.contains(&p.key))
        });
        // A process that let its session go may have resumed another.
        if self.all_found && !all_found {
            self.tree.rediscover();
            self.quiet = 0;
        }
        self.all_found = all_found;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
