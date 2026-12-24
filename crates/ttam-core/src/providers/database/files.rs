//! The file calls of a read, which open what the provider wrote and change
//! nothing.

use std::fs::File;
use std::io;
use std::path::Path;

/// Which file a handle reads. A part replaced between the read and its
/// check is a change, also where the bytes read again agree.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Identity(u64, u128);

pub(super) fn identity(file: &File) -> io::Result<Identity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        Ok(Identity(metadata.dev(), u128::from(metadata.ino())))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
        };
        let mut id = FILE_ID_INFO::default();
        // SAFETY: the handle is open, and `id` is a valid out pointer of the
        // size given for its class.
        let found = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&raw mut id).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        } != 0;
        if !found {
            return Err(io::Error::last_os_error());
        }
        Ok(Identity(
            id.VolumeSerialNumber,
            u128::from_le_bytes(id.FileId.Identifier),
        ))
    }
}

/// The file at `path` opened for reading, `None` when it does not exist.
pub(super) fn open_existing(path: &Path) -> io::Result<Option<File>> {
    existing(File::open(path))
}

/// [`open_existing`] for the file's attributes alone, all a stamp reads. On
/// Windows an open for reading costs more: stamps through such opens made a
/// read against a writer that commits without pause a third slower.
pub(super) fn open_attributes(path: &Path) -> io::Result<Option<File>> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_READ_ATTRIBUTES: u32 = 0x80;
        existing(
            std::fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .open(path),
        )
    }
    #[cfg(not(windows))]
    open_existing(path)
}

fn existing(opened: io::Result<File>) -> io::Result<Option<File>> {
    match opened {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Fills `buf` from `offset` as far as the file reaches; the count read.
pub(super) fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        let at = offset + done as u64;
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(file, &mut buf[done..], at);
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(file, &mut buf[done..], at);
        match read {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(done)
}
