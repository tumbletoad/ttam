//! A directory of session files read in parts, so that a pass reads a
//! bounded number of entries however large the directory grows.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

/// Entries a listing reads per pass, and names it keeps waiting at most.
#[cfg(not(test))]
pub(super) const MAX_ENTRIES: usize = 4096;
/// Small enough that a test fills more than a pass.
#[cfg(test)]
pub(super) const MAX_ENTRIES: usize = 256;

/// A directory read in parts, the read going on where the pass before
/// stopped. The name its `keep` gives an entry waits to be asked about, and
/// the read waits while [`MAX_ENTRIES`] names wait, so it never keeps more
/// than it can ask about: every entry of a directory of any size is read,
/// and every name kept is asked about, within a bounded number of passes.
#[derive(Default)]
pub(super) struct Listing {
    /// The read under way, open across passes while the directory has more
    /// entries than a pass reads or the names wait.
    reading: Option<fs::ReadDir>,
    /// Passes the read under way took so far.
    passes: usize,
    /// Passes the last whole read took.
    took: Option<usize>,
}

/// An entry of a directory, as a listing reads it.
pub(super) struct Entry<'a> {
    pub name: &'a str,
    /// When it was last written, in Unix ms.
    pub written: Option<u64>,
    /// A directory, or a link that may lead to one.
    pub folder: bool,
}

/// What a pass knows of a directory.
pub(super) struct Listed {
    /// This pass read the directory whole.
    pub whole: bool,
    /// The read that was under way came to its end this pass.
    pub ended: bool,
    /// Passes a whole read takes, once one finished.
    pub took: Option<usize>,
    pub unreadable: bool,
}

impl Listing {
    /// A read is under way, to go on in the next pass.
    pub fn under_way(&self) -> bool {
        self.reading.is_some()
    }

    /// Reads at most `budget` entries, which it takes from `budget`.
    pub fn read(
        &mut self,
        path: &Path,
        mut keep: impl FnMut(&Entry) -> Option<String>,
        waiting: &mut BTreeSet<String>,
        budget: &mut usize,
    ) -> Listed {
        let begun = self.reading.is_none();
        let mut unreadable = false;
        if begun {
            match fs::read_dir(path) {
                Ok(entries) => {
                    self.reading = Some(entries);
                    self.passes = 0;
                }
                Err(error) => {
                    let missing = error.kind() == std::io::ErrorKind::NotFound;
                    if missing {
                        self.took = Some(1);
                    }
                    return Listed {
                        whole: missing,
                        ended: true,
                        took: self.took,
                        unreadable: !missing,
                    };
                }
            }
        }
        self.passes += 1;
        let entries = self.reading.as_mut().expect("a read is under way");
        let mut ended = false;
        // An entry gives at most one name, so a read that stops while the
        // names fill the room leaves none out.
        while *budget > 0 && waiting.len() < MAX_ENTRIES {
            let Some(entry) = entries.next() else {
                ended = true;
                break;
            };
            *budget -= 1;
            crate::watch::progress();
            let Ok(entry) = entry else {
                unreadable = true;
                continue;
            };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let written = written(entry.metadata());
            let folder = entry
                .file_type()
                .is_ok_and(|kind| kind.is_dir() || kind.is_symlink());
            if let Some(name) = keep(&Entry {
                name: &name,
                written,
                folder,
            }) {
                waiting.insert(name);
            }
        }
        if ended {
            self.reading = None;
            self.took = Some(self.passes);
        }
        Listed {
            whole: begun && ended,
            ended,
            took: self.took,
            unreadable,
        }
    }
}

/// When a file was last written, in Unix ms.
fn written(meta: std::io::Result<fs::Metadata>) -> Option<u64> {
    meta.and_then(|m| m.modified())
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|at| at.as_millis() as u64)
}

/// What a tree's `keep` makes of an entry of one of its folders.
pub(super) enum Kept {
    /// A name to wait to be asked about.
    Name(String),
    Not,
    /// It could not be looked at, so its folder is read again.
    Unreadable,
}

/// A directory of folders read in parts, as [`Listing`] reads one. Every
/// pass lists the directory and reads each folder written since it was last
/// read whole, for the entries written since, or every folder whole after
/// [`Tree::rediscover`]. A new entry is a write of its folder, so it is read
/// in the pass that lists the change; an entry that changes in place is read
/// only by a rediscovery.
#[derive(Default)]
pub(super) struct Tree {
    top: Listing,
    /// Folders to read whole.
    folders: BTreeSet<String>,
    /// What is known of each of those.
    due: HashMap<String, Due>,
    /// The reads of those folders under way.
    reads: HashMap<String, Listing>,
    /// When each folder last read whole was written before that read.
    known: HashMap<String, Option<u64>>,
    /// The folders the listing under way saw.
    seen: HashSet<String>,
    /// The next listing reads every folder.
    rediscover: bool,
    /// The listing under way reads every folder.
    everything: bool,
}

/// A folder to read whole.
#[derive(Clone, Copy)]
struct Due {
    /// When it was written as the listing that found it saw it, before its
    /// read began.
    written: Option<u64>,
    /// When it was written before its last whole read: an entry written
    /// since is new. `None` when every entry is to be read.
    since: Option<u64>,
}

/// What a pass knows of a tree.
pub(super) struct TreeListed {
    /// Every read under way came to its end this pass.
    pub ended: bool,
    pub unreadable: bool,
}

impl Tree {
    /// Has the next listing read every folder whole, changed or not.
    pub fn rediscover(&mut self) {
        self.rediscover = true;
    }

    /// Reads at most `budget` entries of `root` and its folders, which it
    /// takes from `budget`. `folder` tells which folders of `root` to read,
    /// and `keep` what to make of an entry of one, by the folder's name, the
    /// entry's name, when it was written and, when only a change of the
    /// folder is read, when the folder was written before.
    pub fn read(
        &mut self,
        root: &Path,
        folder: impl Fn(&str) -> bool,
        keep: impl Fn(&str, &str, Option<u64>, Option<u64>) -> Kept,
        waiting: &mut BTreeSet<String>,
        budget: &mut usize,
    ) -> TreeListed {
        if !self.top.under_way() {
            self.everything = std::mem::take(&mut self.rediscover);
            self.seen.clear();
        }
        let (known, seen, due, everything) =
            (&self.known, &mut self.seen, &mut self.due, self.everything);
        let top = self.top.read(
            root,
            |entry| {
                if !entry.folder || !folder(entry.name) {
                    return None;
                }
                seen.insert(entry.name.to_owned());
                // NTFS leaves a folder's time in its parent's listing as it
                // was before entries were added to it; its own is current.
                let now = written(fs::metadata(root.join(entry.name)));
                let before = known.get(entry.name).copied();
                // A missing time tells no change, so such a folder is read.
                let changed = everything || now.is_none() || before != Some(now);
                changed.then(|| {
                    let since = if everything { None } else { before.flatten() };
                    // A change during the read leaves the time before it,
                    // so the next listing reads the folder again.
                    due.entry(entry.name.to_owned())
                        .and_modify(|due| due.since = due.since.min(since))
                        .or_insert(Due {
                            written: now,
                            since,
                        });
                    entry.name.to_owned()
                })
            },
            &mut self.folders,
            budget,
        );
        let mut unreadable = top.unreadable;
        if top.ended {
            self.known.retain(|name, _| self.seen.contains(name));
        }
        for name in self.folders.clone() {
            if *budget == 0 {
                break;
            }
            let mut failed = false;
            let since = self.due.get(&name).and_then(|due| due.since);
            let listed = self.reads.entry(name.clone()).or_default().read(
                &root.join(&name),
                |entry| match keep(&name, entry.name, entry.written, since) {
                    Kept::Name(kept) => Some(kept),
                    Kept::Not => None,
                    Kept::Unreadable => {
                        failed = true;
                        None
                    }
                },
                waiting,
                budget,
            );
            failed |= listed.unreadable;
            unreadable |= failed;
            if listed.ended {
                self.folders.remove(&name);
                self.reads.remove(&name);
                let written = self.due.remove(&name).and_then(|due| due.written);
                if failed {
                    self.known.remove(&name);
                } else {
                    self.known.insert(name, written);
                }
            } else if failed && let Some(due) = self.due.get_mut(&name) {
                // Read again once this read ends.
                due.written = None;
            }
        }
        TreeListed {
            ended: !self.top.under_way() && self.folders.is_empty(),
            unreadable,
        }
    }
}
