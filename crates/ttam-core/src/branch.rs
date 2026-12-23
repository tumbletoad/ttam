//! The Git branch that the folder of each session has checked out, read from
//! the repository's own files. No `git` is started.

use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::{ErrorKind, Read as _},
    path::Path,
    sync::mpsc::{Receiver, Sender, channel},
    time::Duration,
};

use crate::{
    account_usage::open_regular,
    model::{Agent, now_ms},
};

/// How old an answer grows before the folders are read again.
const FRESH_MS: u64 = 10_000;
/// How old an answer grows before it is shown no more.
const STALE_MS: u64 = 30_000;
/// How long a pass waits for an answer. Local folders take far less.
pub(crate) const WAIT: Duration = Duration::from_millis(200);
/// Longer than a path or the name of a branch.
const LINE_MAX: u64 = 8 * 1024;

/// The branch of each folder, or none.
#[derive(Default)]
struct Found {
    /// When the reader began with the first of them.
    read_ms: u64,
    branches: HashMap<String, Option<String>>,
}

impl Found {
    /// By the wall clock, which also counts the time a machine sleeps. After
    /// it went back nothing is that new.
    fn is_newer_than(&self, most_ms: u64) -> bool {
        let age = now_ms().checked_sub(self.read_ms);
        age.is_some_and(|age| age < most_ms)
    }
}

/// Reads the folders on a thread of its own. They can be anywhere, also on a
/// drive that does not answer, and then only that thread waits for it.
#[derive(Default)]
pub(crate) struct Branches {
    reader: Option<(Sender<Vec<String>>, Receiver<Found>)>,
    /// Whether the reader still has to answer.
    asked: bool,
    found: Found,
}

impl Branches {
    /// Set the branch of each of a pass's `agents`, waiting for an answer for
    /// at most `wait`.
    pub(crate) fn set(&mut self, agents: &mut [Agent], wait: Duration) {
        let folders = agents.iter().filter_map(|agent| agent.project.as_ref());
        let folders: BTreeSet<_> = folders.collect();
        self.take(Duration::ZERO);
        let known = |folder: &&String| self.found.branches.contains_key(*folder);
        let fresh = self.found.is_newer_than(FRESH_MS) && folders.iter().all(known);
        if !fresh && !self.asked && !folders.is_empty() {
            self.reader = self.reader.take().or_else(reader);
            let folders = folders.into_iter().cloned().collect();
            let asks = self.reader.as_ref().map(|(ask, _)| ask.send(folders));
            self.asked = matches!(asks, Some(Ok(())));
            self.take(wait);
        }
        let shown = self.found.is_newer_than(STALE_MS);
        for agent in agents {
            let folder = agent.project.as_ref().filter(|_| shown);
            let branch = folder.and_then(|folder| self.found.branches.get(folder));
            agent.branch = branch.cloned().flatten();
        }
    }

    fn take(&mut self, wait: Duration) {
        if self.asked
            && let Some((_, answers)) = &self.reader
            && let Ok(found) = answers.recv_timeout(wait)
        {
            self.asked = false;
            self.found = found;
        }
    }
}

fn reader() -> Option<(Sender<Vec<String>>, Receiver<Found>)> {
    let (ask, asked) = channel::<Vec<String>>();
    let (answer, answers) = channel();
    let read = move || {
        for folders in asked {
            let read_ms = now_ms();
            let branches = folders.into_iter().map(|folder| {
                let branch = branch_of(Path::new(&folder));
                (folder, branch)
            });
            let branches = branches.collect();
            if answer.send(Found { read_ms, branches }).is_err() {
                break;
            }
        }
    };
    let thread = std::thread::Builder::new().name("ttam-branches".into());
    thread.spawn(read).ok().map(|_| (ask, answers))
}

/// The branch checked out in `folder`, where Git itself looks for it. `None`
/// outside a repository, on no branch, where the folder is gone or cannot be
/// looked at, and where the repository keeps its refs in another format and
/// has `.invalid` stand in for the name.
fn branch_of(folder: &Path) -> Option<String> {
    // Git goes up from where a link leads to. A folder that is gone, as a
    // worktree that was moved, says nothing of the repository around it.
    let folder = folder.is_absolute().then(|| fs::canonicalize(folder));
    let folder = folder?.ok()?;
    let mut looks = folder
        .ancestors()
        .map(|top| (top, fs::metadata(top.join(".git"))));
    let (top, git) = looks.find(|(_, git)| {
        let missing = git.as_ref().err().map(std::io::Error::kind);
        missing != Some(ErrorKind::NotFound)
    })?;
    let is_folder = git.ok()?.is_dir();
    let mut git = top.join(".git");
    if !is_folder {
        // In a worktree or a submodule it is a file that names the folder.
        let line = first_line(&git)?;
        let named = line.strip_prefix("gitdir: ")?;
        git = top.join(Some(named).filter(|named| !named.is_empty())?);
    }
    let head = first_line(&git.join("HEAD"))?;
    let name = head.strip_prefix("ref: refs/heads/")?;
    (!name.is_empty() && name != ".invalid").then(|| name.to_owned())
}

/// Git replaces `HEAD` by a rename, which on Windows can fail while the file
/// is open. It then tries again for some 70 ms, and this takes far less.
fn first_line(path: &Path) -> Option<String> {
    let mut text = String::new();
    let file = open_regular(path).ok()??;
    file.take(LINE_MAX).read_to_string(&mut text).ok()?;
    text.lines().next().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn a_folder_has_the_branch_that_its_repository_checked_out() {
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        let head = main.join(".git/HEAD");
        write(&head, "ref: refs/heads/feature/tiles\n");
        fs::create_dir_all(main.join("src/deep")).unwrap();
        for folder in [main.clone(), main.join("src/deep")] {
            assert_eq!(branch_of(&folder).as_deref(), Some("feature/tiles"));
        }
        assert_eq!(branch_of(&main.join("gone")), None);

        // A worktree names its folder in full, a submodule from its own.
        let tree = temp.path().join("tree");
        let of_tree = main.join(".git/worktrees/tree");
        write(&of_tree.join("HEAD"), "ref: refs/heads/fix\n");
        write(
            &tree.join(".git"),
            &format!("gitdir: {}\n", of_tree.display()),
        );
        assert_eq!(branch_of(&tree).as_deref(), Some("fix"));
        write(&main.join(".git/modules/part/HEAD"), "ref: refs/heads/v2\n");
        write(&main.join("part/.git"), "gitdir: ../.git/modules/part\n");
        assert_eq!(branch_of(&main.join("part")).as_deref(), Some("v2"));

        // A link belongs to the repository it leads to.
        #[cfg(unix)]
        {
            let link = main.join("link");
            std::os::unix::fs::symlink(&tree, &link).unwrap();
            assert_eq!(branch_of(&link).as_deref(), Some("fix"));
        }
        // Not the repository around it.
        let broken = main.join("broken");
        write(&broken.join(".git"), "gitdir: \n");
        write(&broken.join("HEAD"), "ref: refs/heads/of-a-file\n");
        assert_eq!(branch_of(&broken), None);

        // On no branch, in another format, and in a broken repository.
        for text in [
            "0123456789012345678901234567890123456789\n",
            "ref: refs/heads/.invalid\n",
            "ref: refs/heads/",
            "",
        ] {
            write(&head, text);
            assert_eq!(branch_of(&main), None, "{text:?}");
        }
        fs::remove_dir_all(&of_tree).unwrap();
        assert_eq!(branch_of(&tree), None);
        assert_eq!(branch_of(Path::new("main")), None);
    }

    fn row(folder: Option<&Path>) -> Agent {
        let mut agent = crate::demo::snapshot().agents.remove(0);
        agent.branch = Some("of an earlier pass".into());
        agent.project = folder.map(|folder| folder.display().to_string());
        agent
    }

    fn set(branches: &mut Branches, folders: &[&Path], wait: Duration) -> Vec<Option<String>> {
        let mut rows: Vec<_> = folders.iter().map(|f| row(Some(f))).collect();
        rows.push(row(None));
        branches.set(&mut rows, wait);
        assert_eq!(rows.pop().unwrap().branch, None);
        rows.into_iter().map(|row| row.branch).collect()
    }

    /// A pass does not wait long for a folder that does not answer, shows no
    /// branch for it, and takes the answer when it comes.
    #[test]
    fn a_folder_that_does_not_answer_holds_up_no_pass() {
        let (ask, asked) = channel();
        let (answer, answers) = channel();
        let mut branches = Branches {
            reader: Some((ask, answers)),
            ..Branches::default()
        };
        let folder = Path::new("/synthetic/slow");
        for _ in 0..3 {
            assert_eq!(set(&mut branches, &[folder], Duration::ZERO), [None]);
        }
        // It was asked once.
        assert_eq!(asked.try_iter().count(), 1);
        let found = |age_ms| Found {
            read_ms: now_ms() - age_ms,
            branches: [("/synthetic/slow".into(), Some("main".into()))].into(),
        };
        answer.send(found(0)).unwrap();
        let shown = set(&mut branches, &[folder], Duration::ZERO);
        assert_eq!(shown, [Some("main".into())]);
        assert_eq!(asked.try_iter().count(), 0);
        // An answer is as old as what it read, however late it is taken.
        for (age_ms, shown) in [(15_000, Some("main".into())), (STALE_MS, None)] {
            branches.asked = true;
            answer.send(found(age_ms)).unwrap();
            assert_eq!(set(&mut branches, &[folder], Duration::ZERO), [shown]);
            assert_eq!(asked.try_iter().count(), 1, "it is asked again");
        }
    }

    #[test]
    fn a_pass_shows_the_branches_of_its_folders() {
        let temp = tempfile::tempdir().unwrap();
        let folder = |name: &str| {
            let folder = temp.path().join(name);
            let head = format!("ref: refs/heads/{name}\n");
            write(&folder.join(".git/HEAD"), &head);
            folder
        };
        let mut branches = Branches::default();
        let mut set = |folders: &[&Path]| set(&mut branches, folders, Duration::from_secs(60));
        let one = folder("one");
        assert_eq!(set(&[&one]), [Some("one".into())]);
        // A folder that is new is read at once, and the others with it.
        write(&one.join(".git/HEAD"), "ref: refs/heads/next\n");
        let two = folder("two");
        assert_eq!(
            set(&[&one, &two, &one]),
            [Some("next".into()), Some("two".into()), Some("next".into())]
        );
    }
}
