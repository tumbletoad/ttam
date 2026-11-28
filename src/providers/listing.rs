//! A directory of session files read in parts, so that a pass reads a
//! bounded number of entries however large the directory grows.

use std::collections::{BTreeSet, HashMap};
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
        keep: impl Fn(&str, Option<u64>) -> Option<String>,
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
            let written = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|at| at.as_millis() as u64);
            if let Some(name) = keep(&name, written) {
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

/// A directory of folders read in parts, as [`Listing`] reads one: a whole
/// read lists the directory and then each folder it found, every folder
/// once, and the next whole read begins only once this one has read every
/// folder.
#[derive(Default)]
pub(super) struct Tree {
    top: Listing,
    /// Folders the whole read under way found and has not read whole yet.
    folders: BTreeSet<String>,
    /// The reads of those folders under way.
    reads: HashMap<String, Listing>,
}

/// What a pass knows of a tree.
pub(super) struct TreeListed {
    /// A whole read came to its end this pass.
    pub ended: bool,
    pub unreadable: bool,
}

impl Tree {
    /// Reads at most `budget` entries of `root` and its folders, which it
    /// takes from `budget`. `folder` tells which entries of `root` are
    /// folders to read, and `keep` gives the name to wait for an entry of
    /// one, by the folder's name, the entry's name and when it was written.
    pub fn read(
        &mut self,
        root: &Path,
        folder: impl Fn(&str) -> bool,
        keep: impl Fn(&str, &str, Option<u64>) -> Option<String>,
        waiting: &mut BTreeSet<String>,
        budget: &mut usize,
    ) -> TreeListed {
        let begun = !self.top.under_way() && self.folders.is_empty();
        let mut unreadable = false;
        if self.top.under_way() || begun {
            let top = self.top.read(
                root,
                |name, _| folder(name).then(|| name.to_owned()),
                &mut self.folders,
                budget,
            );
            unreadable |= top.unreadable;
        }
        for name in self.folders.clone() {
            if *budget == 0 {
                break;
            }
            let listed = self.reads.entry(name.clone()).or_default().read(
                &root.join(&name),
                |entry, written| keep(&name, entry, written),
                waiting,
                budget,
            );
            unreadable |= listed.unreadable;
            if listed.ended {
                self.folders.remove(&name);
                self.reads.remove(&name);
            }
        }
        TreeListed {
            ended: !self.top.under_way() && self.folders.is_empty(),
            unreadable,
        }
    }
}
