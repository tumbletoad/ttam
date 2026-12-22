//! The open files of candidate processes, read in one bounded walk: which
//! of them hold a file asked about, and which Codex sessions they prove
//! live. Each system lists a process's open files its own way; the walk,
//! its limits and what it proves are the same on each.

use super::{FileOwners, Holders, provider_for_process, rollout_session, writer_session};
use crate::model::{
    Diagnostic, Home, Missed, OwnershipResult, ProcessInfo, ProcessKey, Provider, SessionOwner,
};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

const MAX_CANDIDATES: usize = 512;
#[cfg(not(test))]
pub(super) const MAX_FDS_PER_PROCESS: usize = 8_192;
#[cfg(not(test))]
const MAX_TOTAL_FDS: usize = 32_768;
/// Small enough that a test reaches them, and room for what a test holds.
#[cfg(test)]
pub(super) const MAX_FDS_PER_PROCESS: usize = 128;
#[cfg(test)]
pub(super) const MAX_TOTAL_FDS: usize = 256;
const MAX_OWNERS: usize = 4_096;

/// A file a process holds open, as the walk over its descriptors sees it.
pub(super) trait OpenFile {
    /// The path the system names the open file by.
    fn path(&self) -> io::Result<PathBuf>;
    /// The open file's device and inode, wherever the process sees it: a
    /// process in another mount namespace, such as a container, can hold
    /// its own file at the same path text.
    fn identity(&self) -> io::Result<(u64, u64)>;
    /// Whether [`Self::identity`] reaches the open file's file system,
    /// which can hang, as a hard-mounted NFS share or a stuck FUSE daemon
    /// does, while [`Self::path`] does not.
    const IDENTITY_MAY_HANG: bool;
}

/// The device and inode of the file `path` names now.
pub(super) fn file_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

/// What [`open_targets`] found: each matching file's match and the process
/// that holds it, once per pair.
pub(super) struct Targets<T> {
    pub found: Vec<(T, ProcessKey)>,
    /// The candidates whose open files were not all read.
    pub partly_read: Vec<ProcessKey>,
    pub inaccessible: usize,
    pub limited: bool,
}

/// The open files of `candidates` that `matches` takes. `open_files` lists
/// a process's open files, at most [`MAX_FDS_PER_PROCESS`] and one more,
/// and `NotFound` for a process or a file that is gone. A candidate counts
/// only when its identity is the same before and after its files are read,
/// so a process that exited or whose PID was reused meanwhile contributes
/// nothing.
pub(super) fn open_targets<F, I, T>(
    candidates: &[ProcessKey],
    mut identity: impl FnMut(u32) -> io::Result<Option<u64>>,
    mut open_files: impl FnMut(u32) -> io::Result<I>,
    mut matches: impl FnMut(&F) -> io::Result<Option<T>>,
) -> Targets<T>
where
    I: Iterator<Item = io::Result<F>>,
    T: Clone + Eq + std::hash::Hash,
{
    let mut targets = Targets {
        found: Vec::new(),
        partly_read: Vec::new(),
        inaccessible: 0,
        limited: candidates.len() > MAX_CANDIDATES,
    };
    let mut total_fds = 0;
    let mut seen = HashSet::new();
    // Whether each candidate was read whole. One that is gone holds nothing.
    let mut read = vec![false; candidates.len()];
    let walked = &candidates[..candidates.len().min(MAX_CANDIDATES)];
    for (index, key) in walked.iter().enumerate() {
        // One mark spans every process: each read that answered moves it.
        crate::watch::progress();
        match identity(key.pid) {
            Ok(Some(token)) if token == key.started => {}
            Err(_) => {
                targets.inaccessible += 1;
                continue;
            }
            _ => {
                read[index] = true;
                continue;
            }
        }
        let files = match open_files(key.pid) {
            Ok(files) => files,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                read[index] = true;
                continue;
            }
            Err(_) => {
                targets.inaccessible += 1;
                continue;
            }
        };
        let mut found = Vec::new();
        let mut whole = true;
        for (n, file) in files.take(MAX_FDS_PER_PROCESS + 1).enumerate() {
            if n == MAX_FDS_PER_PROCESS
                || total_fds >= MAX_TOTAL_FDS
                || seen.len() + found.len() >= MAX_OWNERS
            {
                targets.limited = true;
                whole = false;
                break;
            }
            total_fds += 1;
            crate::watch::progress();
            match file.and_then(|file| matches(&file)) {
                Ok(item) => found.extend(item),
                // Closed meanwhile.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => {
                    targets.inaccessible += 1;
                    whole = false;
                }
            }
        }
        match identity(key.pid) {
            Ok(Some(token)) if token == key.started => {
                read[index] = whole;
                for item in found {
                    if seen.insert((item.clone(), *key)) {
                        targets.found.push((item, *key));
                    }
                }
            }
            Err(_) => targets.inaccessible += 1,
            _ => read[index] = true,
        }
        if total_fds >= MAX_TOTAL_FDS || seen.len() >= MAX_OWNERS {
            // The candidates after this one were not read.
            targets.limited |= index + 1 < walked.len();
            break;
        }
    }
    targets.partly_read = (candidates.iter().zip(read))
        .filter(|(_, read)| !read)
        .map(|(key, _)| *key)
        .collect();
    targets
}

/// Which of `candidates` hold each of `files` open, walked with `identity`
/// and `open_files` as [`open_targets`] takes them. A file is held by the
/// open files that are that file, by device and inode, which `stat` reads
/// for a path. Where that lookup may hang, only an open file whose path
/// ends in the name of a file asked about is looked up, so a file held
/// through a link of another name is not found there.
pub(super) fn file_owners<F: OpenFile, I: Iterator<Item = io::Result<F>>>(
    files: &[PathBuf],
    candidates: &[ProcessKey],
    missed: &Missed,
    mut stat: impl FnMut(&Path) -> io::Result<(u64, u64)>,
    identity: impl FnMut(u32) -> io::Result<Option<u64>>,
    open_files: impl FnMut(u32) -> io::Result<I>,
) -> FileOwners {
    if files.is_empty() {
        return FileOwners::default();
    }
    let mut index: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
    let mut unread = vec![false; files.len()];
    for (n, file) in files.iter().enumerate() {
        // Each file asked about is a look that answered, on a share that
        // may take its time with each.
        crate::watch::progress();
        match stat(file) {
            Ok(id) => index.entry(id).or_default().push(n),
            // A file that does not exist is held by none.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => unread[n] = true,
        }
    }
    let names: HashSet<&std::ffi::OsStr> = files.iter().filter_map(|f| f.file_name()).collect();
    let targets = open_targets(candidates, identity, open_files, |file: &F| {
        if F::IDENTITY_MAY_HANG
            && !file
                .path()?
                .file_name()
                .is_some_and(|name| names.contains(name))
        {
            return Ok(None);
        }
        Ok(index.get(&file.identity()?).cloned())
    });
    let mut owners = vec![Vec::new(); files.len()];
    for (held, key) in targets.found {
        for file in held {
            owners[file].push(key);
        }
    }
    for list in &mut owners {
        list.sort_unstable();
    }
    // One walk answers every file, so an unreadable process, or one the
    // scan missed, leaves each answer possibly short rather than any one of
    // them failed.
    let complete = targets.inaccessible == 0 && !targets.limited && !missed.any();
    let unread_files = unread.iter().filter(|unread| **unread).count();
    let failed = targets.inaccessible + unread_files;
    FileOwners {
        partly_read: if unread_files > 0 {
            candidates.to_vec()
        } else {
            targets.partly_read
        },
        answers: owners
            .into_iter()
            .zip(unread)
            .map(|(owners, unread)| Holders {
                owners,
                complete: complete && !unread,
            })
            .collect(),
        failed,
        failure: (failed > 0).then(|| "an open-file or file status read was inaccessible".into()),
        unverified: 0,
        limited: targets.limited,
    }
}

/// The Codex sessions whose writer lock or rollout a Codex process of
/// `processes` holds open, walked with `identity` and `open_files` as
/// [`open_targets`] takes them. `evidence` names the proof of a writer
/// lock and of a rollout on this system.
pub(super) fn codex_owners<F: OpenFile, I: Iterator<Item = io::Result<F>>>(
    home: &Home,
    processes: &[ProcessInfo],
    evidence: (&'static str, &'static str),
    identity: impl FnMut(u32) -> io::Result<Option<u64>>,
    open_files: impl FnMut(u32) -> io::Result<I>,
) -> OwnershipResult {
    let mut result = OwnershipResult::default();
    let candidates: Vec<ProcessKey> = processes
        .iter()
        .filter(|process| provider_for_process(process) == Some(Provider::Codex))
        .map(|process| process.key)
        .collect();
    let home_path = match std::fs::canonicalize(&home.path) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return result,
        Err(_) => {
            result.partly_read = candidates;
            result.diagnostics.push(Diagnostic::warning(
                "codex ownership",
                "Configured Codex home could not be resolved for ownership matching.",
            ));
            return result;
        }
    };
    let targets = open_targets(&candidates, identity, open_files, |file: &F| {
        let target = file.path()?;
        let Some(resource) = session_resource(&home_path, &target) else {
            return Ok(None);
        };
        // The path text is the one the process sees: in another mount
        // namespace it can name another file than here.
        Ok((file.identity()? == file_identity(&target)?).then_some(resource))
    });
    // A process holds its writer lock and its rollout alike: one owner, with
    // the rollout path in whichever order the descriptors came.
    let mut held: HashMap<(String, ProcessKey), Option<PathBuf>> = HashMap::new();
    for ((session_id, rollout_path), owner) in targets.found {
        let path = held.entry((session_id, owner)).or_default();
        if path.is_none() {
            *path = rollout_path;
        }
    }
    let (writer, rollout) = evidence;
    for ((session_id, owner), rollout_path) in held {
        result.owners.push(SessionOwner {
            session_id,
            owner,
            evidence: if rollout_path.is_some() {
                rollout
            } else {
                writer
            }
            .into(),
            rollout_path,
        });
    }
    result.partly_read = targets.partly_read;
    if targets.inaccessible > 0 {
        result.diagnostics.push(Diagnostic::warning(
            "codex ownership",
            format!(
                "{} ownership reads of open files were inaccessible; coverage is incomplete.",
                targets.inaccessible
            ),
        ));
    }
    if targets.limited {
        result.diagnostics.push(Diagnostic::warning(
            "codex ownership",
            "The bounded scan of open files reached a safety limit; ownership coverage is incomplete.",
        ));
    }
    result
        .owners
        .sort_by(|a, b| (&a.session_id, a.owner).cmp(&(&b.session_id, b.owner)));
    result
}

fn session_resource(home: &Path, target: &Path) -> Option<(String, Option<PathBuf>)> {
    // A process holds sockets, pipes and deleted files too. Only an exact,
    // absolute resource under this configured home can identify a session.
    let relative = target.strip_prefix(home).ok()?;
    if relative
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return None;
    }
    if let Some(session) = writer_session(target)
        && relative.parent()? == Path::new("thread-writer-locks")
    {
        return Some((session, None));
    }
    if relative.starts_with("sessions") || relative.starts_with("archived_sessions") {
        return rollout_session(target).map(|session| (session, Some(target.to_path_buf())));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An open file no walk reaches.
    struct Unread;

    impl OpenFile for Unread {
        fn path(&self) -> io::Result<PathBuf> {
            unreachable!("no open file is read")
        }
        fn identity(&self) -> io::Result<(u64, u64)> {
            unreachable!("no open file is read")
        }
        const IDENTITY_MAY_HANG: bool = false;
    }

    struct Fake(&'static str);

    impl OpenFile for Fake {
        fn path(&self) -> io::Result<PathBuf> {
            Ok(self.0.into())
        }
        fn identity(&self) -> io::Result<(u64, u64)> {
            unreachable!("the path tells")
        }
        const IDENTITY_MAY_HANG: bool = false;
    }

    /// A process that was not read whole may hold more than was found, also
    /// beside a file it was found to hold. One that is gone holds nothing,
    /// and a file closed meanwhile is held no more.
    #[test]
    fn a_process_is_read_whole_or_named_as_partly_read() {
        const LOCK: &str = "/home/thread.lock";
        let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
        let gone = || io::Error::from(io::ErrorKind::NotFound);
        let key = |pid| ProcessKey { pid, started: 99 };
        let candidates: Vec<_> = (1..=7).map(key).collect();
        let mut looks = HashMap::new();
        let targets = open_targets(
            &candidates,
            |pid| {
                let look = looks.entry(pid).or_insert(0);
                *look += 1;
                match (pid, *look) {
                    (5, 2) => Err(denied()),
                    (6, 2) => Ok(None),
                    _ => Ok(Some(99)),
                }
            },
            |pid| match pid {
                3 => Err(denied()),
                4 => Err(gone()),
                2 => Ok(vec![Ok(Fake(LOCK)), Err(denied())].into_iter()),
                7 => Ok(vec![Err(gone()), Ok(Fake("/other"))].into_iter()),
                _ => Ok(vec![Ok(Fake(LOCK))].into_iter()),
            },
            |file| Ok((file.path()? == Path::new(LOCK)).then_some(())),
        );
        let owners: Vec<_> = targets.found.iter().map(|(_, key)| key.pid).collect();
        assert_eq!(owners, [1, 2]);
        assert_eq!(targets.partly_read, [2, 3, 5].map(key));
    }

    /// Before a process opened its first session there is nothing to ask
    /// about, and no candidate's files are read.
    #[test]
    fn no_question_walks_no_process() {
        let key = ProcessKey {
            pid: 42,
            started: 99,
        };
        let found = file_owners(
            &[],
            &[key],
            &Missed::default(),
            |_| unreachable!("no file to look at"),
            |_| unreachable!("no process to check"),
            |_| -> io::Result<std::iter::Empty<io::Result<Unread>>> {
                unreachable!("no process to walk")
            },
        );
        assert_eq!(found, FileOwners::default());
    }

    #[test]
    fn resource_matching_is_scoped_to_the_configured_home() {
        let id = "019a72ab-1234-7abc-9def-0123456789ab";
        let home = Path::new("/home/test/.codex");
        let writer = PathBuf::from(format!("/home/test/.codex/thread-writer-locks/{id}.lock"));
        assert_eq!(session_resource(home, &writer), Some((id.into(), None)));
        let rollout = PathBuf::from(format!(
            "/home/test/.codex/sessions/2026/11/11/rollout-2026-11-11T12-00-00-{id}.jsonl"
        ));
        assert_eq!(
            session_resource(home, &rollout),
            Some((id.into(), Some(rollout.clone())))
        );
        for wrong in [
            format!("/home/test/.codex-other/thread-writer-locks/{id}.lock"),
            format!("/home/test/.codex/other/rollout-2026-{id}.jsonl"),
            format!("/home/test/.codex/thread-writer-locks/{id}.lock (deleted)"),
            "/home/test/.codex/thread-writer-locks/.coordination.lock".into(),
            format!("/home/test/.codex/../thread-writer-locks/{id}.lock"),
        ] {
            assert_eq!(session_resource(home, Path::new(&wrong)), None);
        }
    }
}
