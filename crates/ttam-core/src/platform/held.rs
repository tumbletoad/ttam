//! Session files a process holds open while it runs the session, asked
//! about in turns when a pass may not ask about all of them.

use crate::model::ProcessKey;
use std::collections::{BTreeSet, VecDeque};

/// Which processes hold each file asked about.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FileOwners {
    /// The answer for each file asked, in the order asked. Shorter than the
    /// files when the question was stopped.
    pub answers: Vec<Holders>,
    /// Candidates that may hold a file asked about beside those its answer
    /// lists them for.
    pub partly_read: Vec<ProcessKey>,
    /// Questions or reads that failed, so a file may have an owner that is
    /// not listed.
    pub failed: usize,
    /// Why the last question failed, without a path.
    pub failure: Option<String>,
    /// Holders whose process identity could not be read again.
    pub unverified: usize,
    /// A bounded read reached its limit.
    pub limited: bool,
}

/// The candidates that hold one file, as far as its question could tell.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Holders {
    /// Each with its creation identity read again after it was found.
    pub owners: Vec<ProcessKey>,
    /// Whether every candidate that may hold the file was answered for, so
    /// that a candidate not listed holds it not.
    pub complete: bool,
}

impl Holders {
    /// Every candidate answered for, and none holds the file.
    pub fn none() -> Self {
        Self {
            owners: Vec::new(),
            complete: true,
        }
    }

    /// Whether the file is held: `None` when no holder was found but one
    /// may have been missed.
    pub fn held(&self) -> Option<bool> {
        match (self.owners.is_empty(), self.complete) {
            (false, _) => Some(true),
            (true, true) => Some(false),
            (true, false) => None,
        }
    }
}

/// The order in which a home's session files are asked about when a pass
/// may ask about at most a limited number. The files held at the previous
/// ask come first, up to three quarters of the limit, so a running session
/// stays shown in every pass. The rest of the limit goes to the others, held
/// ones beyond that share among them, in turn: a file that comes up joins
/// the end of the turn and one that was asked goes back to it, so a file
/// waits behind at most the others, also when new ones keep coming and when
/// the held ones alone would fill a pass.
#[derive(Debug, Default)]
pub struct Rotation {
    held: BTreeSet<String>,
    /// Files asked first like held ones, though nothing showed them held,
    /// until a question answers for them.
    preferred: BTreeSet<String>,
    /// Every file, the one asked longest ago, or never, first.
    turn: VecDeque<String>,
}

impl Rotation {
    /// The files to ask about this pass out of `names`, which are sorted,
    /// by position in `names`, and whether that is all of them.
    pub fn choose(&mut self, names: &[String], limit: usize) -> (Vec<usize>, bool) {
        let listed = |name: &String| names.binary_search(name).is_ok();
        self.held.retain(listed);
        self.preferred.retain(listed);
        self.turn.retain(listed);
        let known: BTreeSet<&String> = self.turn.iter().collect();
        let new: Vec<String> = names
            .iter()
            .filter(|name| !known.contains(name))
            .cloned()
            .collect();
        self.turn.extend(new);
        if names.len() <= limit {
            return ((0..names.len()).collect(), true);
        }
        let share = limit.saturating_sub((limit / 4).max(1));
        let first: Vec<usize> = (0..names.len())
            .filter(|&n| self.remembered(&names[n]))
            .take(share)
            .collect();
        let room = limit - first.len();
        let turn: Vec<usize> = self
            .turn
            .iter()
            .map(|name| {
                names
                    .binary_search(name)
                    .expect("every name is in the turn")
            })
            .filter(|n| first.binary_search(n).is_err())
            .take(room)
            .collect();
        let asked: Vec<String> = first
            .iter()
            .chain(&turn)
            .map(|&n| names[n].clone())
            .collect();
        let again: BTreeSet<&str> = asked.iter().map(String::as_str).collect();
        self.turn.retain(|name| !again.contains(name.as_str()));
        self.turn.extend(asked);
        let mut chosen = first;
        chosen.extend(turn);
        chosen.sort_unstable();
        (chosen, false)
    }

    /// Whether `name` is asked first: held, or preferred.
    pub fn remembered(&self, name: &str) -> bool {
        self.held.contains(name) || self.preferred.contains(name)
    }

    /// The names asked first, held or preferred.
    pub fn first(&self) -> impl Iterator<Item = &str> {
        self.held.union(&self.preferred).map(String::as_str)
    }

    /// Ask `name` first until a question answers for it.
    pub fn prefer(&mut self, name: &str) {
        if !self.held.contains(name) {
            self.preferred.insert(name.to_owned());
        }
    }

    /// What the ask found: the files asked about, and whether each was held,
    /// `None` when its question did not tell, which leaves what an earlier
    /// one told.
    pub fn found<'a>(&mut self, asked: impl IntoIterator<Item = (&'a str, Option<bool>)>) {
        for (name, held) in asked {
            match held {
                Some(true) => {
                    self.preferred.remove(name);
                    self.held.insert(name.to_owned());
                }
                Some(false) => {
                    self.preferred.remove(name);
                    self.held.remove(name);
                }
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Passes of a home with `names`, of which `live` are held, asking at
    /// most `limit`: which files each pass asked.
    fn passes(names: &[&str], live: &[&str], limit: usize, count: usize) -> Vec<Vec<String>> {
        let names: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
        let mut rotation = Rotation::default();
        (0..count)
            .map(|_| {
                let (chosen, complete) = rotation.choose(&names, limit);
                assert_eq!(complete, names.len() <= limit);
                let asked: Vec<&str> = chosen.iter().map(|&n| names[n].as_str()).collect();
                rotation.found(asked.iter().map(|name| (*name, Some(live.contains(name)))));
                asked.into_iter().map(str::to_owned).collect()
            })
            .collect()
    }

    #[test]
    fn a_held_file_beyond_the_first_batch_is_found_and_then_asked_every_pass() {
        let asked = passes(&["a", "b", "c", "d", "e"], &["d"], 2, 5);
        assert_eq!(asked[0], ["a", "b"]);
        assert_eq!(asked[1], ["c", "d"]);
        // Found: asked first from now on, the others in turn.
        for pass in &asked[2..] {
            assert!(pass.contains(&"d".to_owned()), "{asked:?}");
            assert_eq!(pass.len(), 2);
        }
        assert_eq!(asked[2], ["d", "e"]);
        assert_eq!(asked[3], ["a", "d"]);
    }

    #[test]
    fn every_file_is_asked_when_they_fit() {
        let asked = passes(&["a", "b"], &[], 2, 2);
        assert_eq!(asked, [["a", "b"], ["a", "b"]]);
    }

    #[test]
    fn held_files_that_fill_a_pass_still_leave_room_for_a_new_one() {
        let names: Vec<String> = ["a", "b", "c", "d", "e"].map(String::from).to_vec();
        let mut rotation = Rotation::default();
        rotation.found([("a", Some(true)), ("b", Some(true)), ("c", Some(true))]);
        // "e" is the new session: asked within a few passes, and so are the
        // held files beyond the pass's share.
        let mut asked = HashSet::new();
        for _ in 0..4 {
            let (chosen, complete) = rotation.choose(&names, 3);
            assert!(!complete);
            assert!(chosen.len() <= 3);
            asked.extend(chosen.iter().map(|&n| names[n].clone()));
            rotation.found(chosen.iter().map(|&n| {
                let name = names[n].as_str();
                (name, Some(name != "d"))
            }));
        }
        assert!(asked.contains("e"), "{asked:?}");
        assert!(asked.contains("c"), "{asked:?}");
    }

    #[test]
    fn a_failed_question_keeps_a_held_file_first() {
        let names: Vec<String> = ["a", "b", "c", "d"].map(String::from).to_vec();
        let mut rotation = Rotation::default();
        rotation.found([("d", Some(true))]);
        rotation.found([("d", None)]);
        let (chosen, _) = rotation.choose(&names, 2);
        assert!(chosen.contains(&3), "{chosen:?}");
    }

    #[test]
    fn a_file_no_longer_held_goes_back_into_the_rotation() {
        let names: Vec<String> = ["a", "b", "c"].map(String::from).to_vec();
        let mut rotation = Rotation::default();
        rotation.found([("c", Some(true))]);
        let (chosen, _) = rotation.choose(&names, 2);
        assert_eq!(chosen, [0, 2]);
        rotation.found([("a", Some(false)), ("c", Some(false))]);
        // The rotation goes on after "a".
        let (chosen, _) = rotation.choose(&names, 2);
        assert_eq!(chosen, [1, 2]);
    }
}
