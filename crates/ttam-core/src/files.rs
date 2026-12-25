//! The files that others write: opened, and stamped for a later look to
//! compare. [`open_regular`] refuses a path that is a link itself, not one
//! with a link on the way. [`handle_stamp`] stamps the file that was opened,
//! also where a link led to it.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub(crate) path: PathBuf,
    pub(crate) length: u64,
    pub(crate) modified: Option<SystemTime>,
    /// Empty in a [`regular_stamp`].
    native: Native,
}

impl std::fmt::Debug for Stamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Stamp")
    }
}

/// What the platform records of a file and a user cannot set back: which
/// file it is, and when its content or metadata last changed. A file moved
/// over another is another file, and a rewrite in place moves the change
/// time, also when the size and the write time are kept. The change time
/// has the platform clock's step, so a rewrite in place within the step of
/// the change before it looks the same. Each part is empty where the file
/// system does not give it, without taking the other with it.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Native {
    /// The device and the file's number on it.
    file: Option<(u64, u128)>,
    changed: Option<(i64, i64)>,
}

impl Stamp {
    /// The write time and the change time, for a test that measures them.
    #[cfg(test)]
    pub(crate) fn times(&self) -> (Option<SystemTime>, Option<(i64, i64)>) {
        (self.modified, self.native.changed)
    }
}

pub(crate) fn same_path(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        crate::wire::path_key(left) == crate::wire::path_key(right)
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

pub(crate) fn regular_stamp(path: &Path) -> Option<Stamp> {
    stamped(path).map(|(stamp, _)| stamp)
}

/// The stamp that tells a check whether a saved sign-in changed:
/// [`regular_stamp`] with the file's [`Native`] record, so that a
/// replacement that keeps the size and the write time is seen too.
pub(crate) fn native_stamp(path: &Path) -> Option<Stamp> {
    #[cfg(test)]
    if let Some(stamp) = tests::hidden_stamp(path) {
        return stamp;
    }
    let (mut stamp, metadata) = stamped(path)?;
    stamp.native = native(path, &metadata);
    Some(stamp)
}

fn stamped(path: &Path) -> Option<(Stamp, fs::Metadata)> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    let stamp = Stamp {
        path: path.into(),
        length: metadata.len(),
        modified: metadata.modified().ok(),
        native: Native::default(),
    };
    Some((stamp, metadata))
}

/// The stamp of `file`, opened at `path`, read through its handle: the file
/// a reader reads, also where `path` is a link. An error where the platform
/// does not give every part of it.
pub(crate) fn handle_stamp(path: &Path, file: &File) -> std::io::Result<Stamp> {
    #[cfg(test)]
    if let Some(stamp) = tests::hidden_stamp(path) {
        return stamp.ok_or_else(|| std::io::Error::other("a stamp a test hid"));
    }
    let metadata = file.metadata()?;
    #[cfg(unix)]
    let native = native(path, &metadata);
    #[cfg(windows)]
    let native = native_of(file);
    if native.file.is_none() || native.changed.is_none() {
        return Err(std::io::Error::other("no file number or change time"));
    }
    Ok(Stamp {
        path: path.into(),
        length: metadata.len(),
        modified: Some(metadata.modified()?),
        native,
    })
}

#[cfg(unix)]
fn native(_: &Path, metadata: &fs::Metadata) -> Native {
    use std::os::unix::fs::MetadataExt;
    Native {
        file: Some((metadata.dev(), u128::from(metadata.ino()))),
        changed: Some((metadata.ctime(), metadata.ctime_nsec())),
    }
}

/// Read from a handle opened for its attributes alone, which a writer's
/// lock does not refuse and which does not keep the file from being
/// replaced.
#[cfg(windows)]
fn native(path: &Path, _: &fs::Metadata) -> Native {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_or_else(|_| Native::default(), |file| native_of(&file))
}

#[cfg(windows)]
fn native_of(file: &File) -> Native {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FILE_ID_INFO, FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx,
    };
    let mut id = FILE_ID_INFO::default();
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: the handle is open for the calls, and each buffer is a valid
    // out pointer of the size given for its class.
    let (has_id, has_basic) = unsafe {
        (
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&raw mut id).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            ) != 0,
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                (&raw mut basic).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            ) != 0,
        )
    };
    Native {
        file: has_id.then(|| {
            (
                id.VolumeSerialNumber,
                u128::from_le_bytes(id.FileId.Identifier),
            )
        }),
        changed: has_basic.then_some((basic.ChangeTime, 0)),
    }
}

pub(crate) fn open_regular(path: &Path) -> std::io::Result<Option<File>> {
    if regular_stamp(path).is_none() {
        return Ok(None);
    }
    #[cfg(test)]
    tests::before_open(path);
    // The path can be replaced by a link between the check and the open: the
    // last component is never followed, and the handle opened is checked.
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Ok(None);
    }
    crate::watch::progress();
    Ok(Some(file))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Read;
    use tempfile::TempDir;

    /// The stamps [`hide_changes`] holds, by path.
    static HIDDEN: std::sync::Mutex<Vec<(PathBuf, Option<Stamp>)>> =
        std::sync::Mutex::new(Vec::new());

    /// From now on the stamp of `path` stays what it is now, as a
    /// stamp does that cannot show a change: a rewrite in place within one
    /// step of the system clock, or a keyring entry whose size and write
    /// time are kept.
    pub(crate) fn hide_changes(path: &Path) {
        if hidden_stamp(path).is_none() {
            let stamp = native_stamp(path);
            HIDDEN.lock().unwrap().push((path.into(), stamp));
        }
    }

    /// The stamp of `path` shows its changes again.
    pub(crate) fn show_changes(path: &Path) {
        HIDDEN.lock().unwrap().retain(|(hidden, _)| hidden != path);
    }

    pub(super) fn hidden_stamp(path: &Path) -> Option<Option<Stamp>> {
        let hidden = HIDDEN.lock().unwrap();
        hidden
            .iter()
            .find(|(hidden, _)| hidden == path)
            .map(|(_, stamp)| stamp.clone())
    }

    pub(crate) type Hook = Option<Box<dyn Fn(&Path)>>;

    thread_local! {
        /// Run between [`open_regular`]'s check of a path and its open, on
        /// the test's own thread.
        static BEFORE_OPEN: std::cell::RefCell<Hook> = const { std::cell::RefCell::new(None) };
    }

    /// Run `hook` before each open of a file on this thread, until another
    /// one, or none, is set.
    pub(crate) fn set_before_open(hook: Hook) {
        BEFORE_OPEN.with(|before| *before.borrow_mut() = hook);
    }

    static OPENED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

    /// How many times `path` was opened, on any thread, since the test
    /// binary started.
    pub(crate) fn opens_of(path: &Path) -> usize {
        OPENED.lock().unwrap().iter().filter(|p| *p == path).count()
    }

    pub(super) fn before_open(path: &Path) {
        OPENED.lock().unwrap().push(path.into());
        BEFORE_OPEN.with(|hook| {
            if let Some(hook) = &*hook.borrow() {
                hook(path);
            }
        });
    }

    /// Link `link` to the file `target`, or say why this platform would not
    /// let a test do it.
    fn link_file(target: &Path, link: &Path) -> Result<(), String> {
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(target, link);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(target, link);
        linked.map_err(|error| format!("cannot create a file link here: {error}"))
    }

    #[test]
    fn a_file_replaced_by_a_link_after_its_check_is_not_read() {
        let dir = TempDir::new().unwrap();
        let ours = dir.path().join("ours.json");
        let theirs = dir.path().join("theirs.json");
        fs::write(&ours, "ours").unwrap();
        fs::write(&theirs, "theirs").unwrap();
        if let Err(why) = link_file(&theirs, &dir.path().join("probe")) {
            println!("skipped: {why}");
            return;
        }
        let target = theirs.clone();
        BEFORE_OPEN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |path: &Path| {
                fs::remove_file(path).unwrap();
                link_file(&target, path).unwrap();
            }))
        });
        let opened = open_regular(&ours);
        BEFORE_OPEN.with(|hook| hook.borrow_mut().take());
        let mut read = String::new();
        if let Ok(Some(mut file)) = opened {
            file.read_to_string(&mut read).unwrap();
        }
        assert!(read.is_empty(), "{read}");
        assert_eq!(fs::read_to_string(&ours).unwrap(), "theirs");
    }

    #[cfg(unix)]
    #[test]
    fn fifo_and_symlink_sources_are_rejected_without_opening() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = TempDir::new().unwrap();
        let fifo = tmp.path().join("blocked.json");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid temporary path and ordinary user-only FIFO permissions.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(open_regular(&fifo).unwrap().is_none());
        let regular = tmp.path().join("regular.json");
        fs::write(&regular, "{}").unwrap();
        let link = tmp.path().join("link.json");
        std::os::unix::fs::symlink(&regular, &link).unwrap();
        assert!(open_regular(&link).unwrap().is_none());
    }
}
