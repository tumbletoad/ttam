//! What keeps a test from reaching anything real: a program started for a
//! test collects only homes in its fixture, and inherits nothing of the
//! developer's environment. Only a `test-support` build has it.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// The folder a test build is bounded to: when it is set, no home outside
/// it is listed.
pub const HOMES: &str = "TTAM_TEST_HOMES";

/// What a program needs of the system to start and run, on Windows. A
/// path to search is not among them, so no provider program is found by
/// name.
const KEPT: &[&str] = &["SystemRoot", "SystemDrive", "windir"];

/// `command` isolated in `fixture`, an existing folder the test made: the
/// user's folders and the temporary folder are in it, its homes are the
/// only ones collected, and nothing else of the environment is inherited.
/// A test that needs a variable, such as a path to find `node` on, sets it
/// after this.
pub fn isolated<'a>(command: &'a mut Command, fixture: &Path) -> &'a mut Command {
    let temporary = fixture.join("tmp");
    std::fs::create_dir_all(&temporary).expect("a temporary folder in the fixture");
    command.env_clear();
    for name in KEPT {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .env("HOME", fixture)
        .env("USERPROFILE", fixture)
        .env("TMPDIR", &temporary)
        .env("TMP", &temporary)
        .env("TEMP", &temporary)
        .env(HOMES, fixture)
}

/// The folder this build is bounded to by [`HOMES`], if any.
fn bound() -> Option<&'static Path> {
    static BOUND: OnceLock<Option<PathBuf>> = OnceLock::new();
    BOUND
        .get_or_init(|| std::env::var_os(HOMES).map(|dir| resolved(Path::new(&dir))))
        .as_deref()
}

/// Whether this build is bounded by [`HOMES`]. A bounded build reads no
/// secret store of the system, the macOS keychain or the Windows
/// Credential Manager: no folder bounds them.
pub(crate) fn bounded() -> bool {
    bound().is_some()
}

/// Whether `path` may be listed as a home: in a build bounded by [`HOMES`],
/// only beneath that folder.
pub(crate) fn admitted(path: &Path) -> bool {
    bound().is_none_or(|bound| {
        let bound = crate::wire::home_key(bound);
        resolved(path)
            .ancestors()
            .any(|dir| crate::wire::home_key(dir) == bound)
    })
}

/// What the ignored test `name` of this binary does in a child process
/// bounded by [`HOMES`] to `fixture`. Only the systems with a secret store
/// that a folder does not bound have such a test.
#[cfg(all(test, any(target_os = "macos", windows)))]
pub(crate) fn bounded_child(name: &str, fixture: &Path) -> std::process::Output {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--ignored", "--test-threads=1"])
        .env(HOMES, fixture)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    output
}

/// `path` with its longest existing beginning resolved, so a home that does
/// not exist yet compares with the folder it will be made in.
fn resolved(path: &Path) -> PathBuf {
    for dir in path.ancestors() {
        if let Ok(real) = std::fs::canonicalize(dir) {
            return real.join(path.strip_prefix(dir).unwrap_or(Path::new("")));
        }
    }
    path.to_path_buf()
}
