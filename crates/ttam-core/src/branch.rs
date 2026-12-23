//! The Git branch that the folder of each session has checked out, and the
//! repository that a worktree is of, read from the repository's own files. No
//! `git` is started.

use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::{ErrorKind, Read as _},
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, Sender, channel},
    time::Duration,
};

use crate::{
    account_usage::open_regular,
    model::{Agent, now_ms},
    wire::display_path,
};

/// How old an answer grows before the folders are read again.
const FRESH_MS: u64 = 10_000;
/// How old an answer grows before it is shown no more.
const STALE_MS: u64 = 30_000;
/// How long a pass waits for an answer. Local folders take far less.
pub(crate) const WAIT: Duration = Duration::from_millis(200);
/// Longer than a path or the name of a branch.
const LINE_MAX: u64 = 8 * 1024;

/// What Git says of a folder: [`Agent::branch`] and [`Agent::worktree_of`].
#[derive(Clone, Debug, Default, PartialEq)]
struct Checkout {
    branch: Option<String>,
    worktree_of: Option<String>,
}

/// The checkout of each folder.
#[derive(Default)]
struct Found {
    /// When the reader began with the first of them.
    read_ms: u64,
    checkouts: HashMap<String, Checkout>,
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
    /// Set the checkout of each of a pass's `agents`, waiting for an answer
    /// for at most `wait`.
    pub(crate) fn set(&mut self, agents: &mut [Agent], wait: Duration) {
        let folders = agents.iter().filter_map(|agent| agent.project.as_ref());
        let folders: BTreeSet<_> = folders.collect();
        self.take(Duration::ZERO);
        let known = |folder: &&String| self.found.checkouts.contains_key(*folder);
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
            let checkout = folder.and_then(|folder| self.found.checkouts.get(folder));
            let checkout = checkout.cloned().unwrap_or_default();
            agent.branch = checkout.branch;
            agent.worktree_of = checkout.worktree_of;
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
            let checkouts = folders.into_iter().map(|folder| {
                let checkout = checkout_of(Path::new(&folder));
                (folder, checkout.unwrap_or_default())
            });
            let checkouts = checkouts.collect();
            if answer.send(Found { read_ms, checkouts }).is_err() {
                break;
            }
        }
    };
    let thread = std::thread::Builder::new().name("ttam-branches".into());
    thread.spawn(read).ok().map(|_| (ask, answers))
}

/// The checkout that `folder` is in, where Git itself looks for it. `None`
/// outside a repository and where the folder is gone or cannot be looked at.
fn checkout_of(folder: &Path) -> Option<Checkout> {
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
        git = fs::canonicalize(git).ok()?;
    }
    let head = first_line(&git.join("HEAD"))?;
    // On no branch it is a commit. A repository that keeps its refs in another
    // format has `.invalid` stand in for the name.
    let name = head.strip_prefix("ref: refs/heads/");
    let branch = name.filter(|name| !name.is_empty() && *name != ".invalid");
    let main = main_checkout(&git).zip(folder.strip_prefix(top).ok());
    let worktree_of =
        main.map(|(main, below)| main.components().chain(below.components()).collect());
    Some(Checkout {
        branch: branch.map(str::to_owned),
        worktree_of: worktree_of.map(|path: PathBuf| display_path(&path)),
    })
}

/// The folder whose `.git` has a worktree's own folder `git`, which Git makes
/// as `.git/worktrees/<name>`.
fn main_checkout(git: &Path) -> Option<&Path> {
    let worktrees = git.parent()?;
    let of = worktrees.parent()?;
    let made = worktrees.ends_with("worktrees") && of.ends_with(".git");
    of.parent().filter(|_| made)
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

    fn branch_of(folder: &Path) -> Option<String> {
        checkout_of(folder)?.branch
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

        // A submodule names the folder that has its files from its own.
        write(&main.join(".git/modules/part/HEAD"), "ref: refs/heads/v2\n");
        write(&main.join("part/.git"), "gitdir: ../.git/modules/part\n");
        assert_eq!(branch_of(&main.join("part")).as_deref(), Some("v2"));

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
        assert_eq!(branch_of(Path::new("main")), None);
    }

    #[test]
    fn a_worktree_names_the_same_folder_of_its_repository() {
        let temp = tempfile::tempdir().unwrap();
        // As a session has it: without a link, and on Windows not verbatim.
        let root = fs::canonicalize(temp.path()).unwrap();
        let root = PathBuf::from(display_path(&root));
        let main = root.join("main");
        let of = |folder: &Path| checkout_of(folder).and_then(|found| found.worktree_of);
        // A worktree with its files in `git`, which its own `.git` calls `named`.
        let tree = |folder: &Path, git: &Path, named: &str| {
            write(&git.join("HEAD"), "ref: refs/heads/fix\n");
            write(&folder.join(".git"), &format!("gitdir: {named}\n"));
        };
        let same = Some(display_path(&main));
        write(&main.join(".git/HEAD"), "ref: refs/heads/main\n");
        assert_eq!(of(&main), None);

        // Git writes the full path, with `/` also on Windows, or on request
        // the path from the worktree.
        let git = main.join(".git/worktrees/full");
        let full = root.join("trees/full");
        tree(&full, &git, &git.display().to_string().replace('\\', "/"));
        let near = main.join(".near/tree");
        let git = main.join(".git/worktrees/near");
        tree(&near, &git, "../../.git/worktrees/near");
        for folder in [&full, &near] {
            assert_eq!(of(folder), same);
            assert_eq!(branch_of(folder).as_deref(), Some("fix"));
        }
        fs::create_dir(full.join("src")).unwrap();
        assert_eq!(of(&full.join("src")), Some(display_path(&main.join("src"))));
        // Also on no branch.
        write(
            &git.join("HEAD"),
            "0123456789012345678901234567890123456789\n",
        );
        assert_eq!((of(&near), branch_of(&near)), (same.clone(), None));

        // A link belongs to the repository it leads to.
        #[cfg(unix)]
        {
            let link = main.join("link");
            std::os::unix::fs::symlink(&full, &link).unwrap();
            assert_eq!((of(&link), branch_of(&link)), (same, Some("fix".into())));
        }

        // Only a checkout is named: not a repository without one, nor the
        // folder in which a repository has a submodule's files. A submodule
        // is no worktree.
        for (at, git) in [
            ("bare", "api.git/worktrees/tree"),
            ("part", "main/.git/modules/part/worktrees/tree"),
            ("main/part", "main/.git/modules/part"),
        ] {
            let (folder, git) = (root.join(at), root.join(git));
            tree(&folder, &git, &git.display().to_string());
            assert_eq!(of(&folder), None, "{at}");
            assert_eq!(branch_of(&folder).as_deref(), Some("fix"));
        }

        // Removed from the repository, the folder is no worktree of it.
        fs::remove_dir_all(main.join(".git/worktrees/full")).unwrap();
        assert_eq!(checkout_of(&full), None);
    }

    const EARLIER: &str = "of an earlier pass";

    fn row(folder: Option<&Path>) -> Agent {
        let mut agent = crate::demo::snapshot().agents.remove(0);
        agent.branch = Some(EARLIER.into());
        agent.worktree_of = Some(EARLIER.into());
        agent.project = folder.map(|folder| folder.display().to_string());
        agent
    }

    fn set(branches: &mut Branches, folders: &[&Path], wait: Duration) -> Vec<Option<String>> {
        let mut rows: Vec<_> = folders.iter().map(|f| row(Some(f))).collect();
        rows.push(row(None));
        branches.set(&mut rows, wait);
        assert!(
            rows.iter()
                .all(|row| row.worktree_of.as_deref() != Some(EARLIER))
        );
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
        let checkout = Checkout {
            branch: Some("main".into()),
            worktree_of: Some("/synthetic/main".into()),
        };
        let found = |age_ms| Found {
            read_ms: now_ms() - age_ms,
            checkouts: [("/synthetic/slow".into(), checkout.clone())].into(),
        };
        answer.send(found(0)).unwrap();
        let shown = set(&mut branches, &[folder], Duration::ZERO);
        assert_eq!(shown, [Some("main".into())]);
        let mut rows = [row(Some(folder))];
        branches.set(&mut rows, Duration::ZERO);
        assert_eq!(rows[0].worktree_of, checkout.worktree_of);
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
