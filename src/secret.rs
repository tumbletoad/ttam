//! A saved sign-in, or an answer that names a person, held in memory that
//! is zeroed when it is dropped.

use crate::account_usage::open_regular;
use std::io::Read;
use std::path::Path;
use zeroize::Zeroize;

/// Bytes that hold a token or an answer that names a person, zeroed when
/// dropped. The buffer is sized before it is filled, so no copy is left
/// behind by a reallocation.
pub(crate) struct Secret {
    buffer: Vec<u8>,
    len: usize,
}

impl Secret {
    fn zeroed(capacity: usize) -> Self {
        Self {
            buffer: vec![0; capacity],
            len: 0,
        }
    }

    /// A copy of memory the platform handed over, which the caller zeroes.
    #[cfg(any(windows, test))]
    pub(crate) fn copy_of(bytes: &[u8]) -> Self {
        let mut secret = Self::zeroed(bytes.len());
        secret.buffer.copy_from_slice(bytes);
        secret.len = bytes.len();
        secret
    }

    /// `encoded` decoded by `engine`. `None` when it is not valid for it.
    pub(crate) fn decoded(engine: &impl base64::Engine, encoded: &[u8]) -> Option<Self> {
        let mut secret = Self::zeroed(base64::decoded_len_estimate(encoded.len()));
        secret.len = engine.decode_slice(encoded, &mut secret.buffer).ok()?;
        Some(secret)
    }

    /// `encoded` read as pairs of hexadecimal digits.
    pub(crate) fn from_hex(encoded: &[u8]) -> Option<Self> {
        fn nibble(digit: u8) -> Option<u8> {
            (digit as char).to_digit(16).map(|value| value as u8)
        }
        if !encoded.len().is_multiple_of(2) {
            return None;
        }
        let mut secret = Self::zeroed(encoded.len() / 2);
        for (byte, pair) in secret.buffer.iter_mut().zip(encoded.as_chunks::<2>().0) {
            *byte = (nibble(pair[0])? << 4) | nibble(pair[1])?;
        }
        secret.len = secret.buffer.len();
        Some(secret)
    }

    /// All of `source`, when it holds at most `max` bytes, else `None`. A
    /// read that fails part way leaves nothing behind: what it read is
    /// zeroed.
    pub(crate) fn read(source: &mut impl Read, max: usize) -> std::io::Result<Option<Self>> {
        // One byte more than the bound tells a source that holds more.
        let mut secret = Self::zeroed(max + 1);
        while secret.len < secret.buffer.len() {
            match source.read(&mut secret.buffer[secret.len..]) {
                Ok(0) => break,
                Ok(read) => secret.len += read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok((secret.len <= max).then_some(secret))
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.buffer[..self.len]
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.buffer.zeroize();
    }
}

/// A file read whole, or why it was not.
pub(crate) enum Raw {
    Found(Secret),
    Missing,
    /// Not a regular file (a link is never followed), or larger than its
    /// bound. Waiting does not change that.
    NotRead,
    /// The open or the read failed, for example while the file was locked.
    Failed,
}

/// The whole file at `path`, when it holds at most `max` bytes.
pub(crate) fn file(path: &Path, max: usize) -> Raw {
    let raw = read(path, max);
    #[cfg(test)]
    tests::record_read(path);
    raw
}

fn read(path: &Path, max: usize) -> Raw {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Raw::Missing,
        Err(_) => return Raw::Failed,
        Ok(metadata) if metadata.file_type().is_file() && metadata.len() <= max as u64 => {}
        Ok(_) => return Raw::NotRead,
    }
    let Ok(Some(mut file)) = open_regular(path) else {
        return Raw::Failed;
    };
    match Secret::read(&mut file, max) {
        Ok(Some(secret)) => Raw::Found(secret),
        // It grew past its bound.
        Ok(None) => Raw::NotRead,
        Err(_) => Raw::Failed,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    static READS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

    pub(super) fn record_read(path: &Path) {
        READS.lock().unwrap().push(path.to_path_buf());
    }

    /// How many times a saved sign-in under `dir` was read, by a check or a
    /// query, since the test binary started. A read is counted once it is
    /// done, so that a test that waits for it may then change the file.
    pub(crate) fn reads_under(dir: &Path) -> usize {
        READS
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.starts_with(dir))
            .count()
    }

    #[test]
    fn a_file_is_read_whole_up_to_its_bound_and_otherwise_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saved");
        assert!(matches!(file(&path, 4), Raw::Missing));
        std::fs::write(&path, "1234").unwrap();
        let Raw::Found(secret) = file(&path, 4) else {
            panic!("not read");
        };
        assert_eq!(secret.bytes(), b"1234");
        std::fs::write(&path, "12345").unwrap();
        assert!(matches!(file(&path, 4), Raw::NotRead));
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(file(&path, 4), Raw::NotRead));
    }

    #[test]
    fn hex_and_base64_decode_or_say_they_do_not() {
        use base64::Engine;
        let engine = base64::engine::general_purpose::STANDARD;
        let encoded = engine.encode("synthetic");
        assert_eq!(
            Secret::decoded(&engine, encoded.as_bytes())
                .unwrap()
                .bytes(),
            b"synthetic"
        );
        assert!(Secret::decoded(&engine, b"not base64!").is_none());
        assert_eq!(Secret::from_hex(b"4a4b").unwrap().bytes(), b"JK");
        assert!(Secret::from_hex(b"abc").is_none());
        assert!(Secret::from_hex(b"zz").is_none());
    }
}
