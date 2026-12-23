//! The Git branch that the folder of each session has checked out, read from
//! the repository's own files. No `git` is started.

use std::{
    collections::{BTreeSet, HashMap},
    io::Read as _,
    path::Path,
    sync::mpsc::{Receiver, Sender, channel},
    time::{Duration, Instant},
};

use crate::{account_usage::open_regular, model::Agent};

/// How old an answer grows before the folders are read again.
const FRESH: Duration = Duration::from_secs(10);
/// How old an answer grows before it is shown no more.
const STALE: Duration = Duration::from_secs(30);
/// How long a pass waits for an answer. Local folders take far less.
pub(crate) const WAIT: Duration = Duration::from_millis(200);
/// Longer than a path or the name of a branch.
const LINE_MAX: u64 = 8 * 1024;

/// The branch of each folder, or none.
type Found = HashMap<String, Option<String>>;

/// Reads the folders on a thread of its own. They can be anywhere, also on a
/// drive that does not answer, and then only that thread waits for it.
#[derive(Default)]
pub(crate) struct Branches {
    reader: Option<(Sender<Vec<String>>, Receiver<Found>)>,
    /// Whether the reader still has to answer.
    asked: bool,
    found: Found,
    found_at: Option<Instant>,
}

impl Branches {
    /// Set the branch of each of a pass's `agents`, waiting for an answer for
    /// at most `wait`.
    pub(crate) fn set(&mut self, agents: &mut [Agent], wait: Duration) {
        let folders = agents.iter().filter_map(|agent| agent.project.as_ref());
        let folders: BTreeSet<_> = folders.collect();
        self.take(Duration::ZERO);
        let old = |age| self.found_at.is_none_or(|at| at.elapsed() >= age);
        let new = folders.iter().any(|f| !self.found.contains_key(*f));
        if (new || old(FRESH)) && !self.asked && !folders.is_empty() {
            self.reader = self.reader.take().or_else(reader);
            let folders = folders.into_iter().cloned().collect();
            let asks = self.reader.as_ref().map(|(ask, _)| ask.send(folders));
            self.asked = matches!(asks, Some(Ok(())));
            self.take(wait);
        }
        let old = self.found_at.is_none_or(|at| at.elapsed() >= STALE);
        for agent in agents {
            let folder = agent.project.as_ref().filter(|_| !old);
            agent.branch = folder.and_then(|f| self.found.get(f)).cloned().flatten();
        }
    }

    fn take(&mut self, wait: Duration) {
        if self.asked
            && let Some((_, answers)) = &self.reader
            && let Ok(found) = answers.recv_timeout(wait)
        {
            self.asked = false;
            self.found = found;
            self.found_at = Some(Instant::now());
        }
    }
}

fn reader() -> Option<(Sender<Vec<String>>, Receiver<Found>)> {
    let (ask, asked) = channel::<Vec<String>>();
    let (answer, answers) = channel();
    let read = move || {
        for folders in asked {
            let found = folders.into_iter().map(|folder| {
                let branch = branch_of(Path::new(&folder));
                (folder, branch)
            });
            if answer.send(found.collect()).is_err() {
                break;
            }
        }
    };
    let thread = std::thread::Builder::new().name("ttam-branches".into());
    thread.spawn(read).ok().map(|_| (ask, answers))
}

/// The branch checked out in `folder`, where Git itself looks for it. `None`
/// outside a repository, on no branch, and where the repository keeps its
/// refs in another format and has `.invalid` stand in for the name.
fn branch_of(folder: &Path) -> Option<String> {
    let mut folders = folder.ancestors().filter(|folder| folder.is_absolute());
    let top = folders.find(|folder| folder.join(".git").exists())?;
    let mut git = top.join(".git");
    if !git.is_dir() {
        // In a worktree or a submodule it is a file that names the folder.
        git = top.join(first_line(&git)?.strip_prefix("gitdir: ")?);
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
    use std::fs;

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
        for folder in [main.clone(), main.join("src/deep"), main.join("gone")] {
            assert_eq!(branch_of(&folder).as_deref(), Some("feature/tiles"));
        }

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
        let found = [("/synthetic/slow".to_owned(), Some("main".to_owned()))];
        answer.send(found.into()).unwrap();
        let shown = set(&mut branches, &[folder], Duration::ZERO);
        assert_eq!(shown, [Some("main".into())]);
        assert_eq!(asked.try_iter().count(), 0);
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
