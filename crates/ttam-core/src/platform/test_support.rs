use super::*;

thread_local! {
    /// A scan on this thread sees no process, so that a whole command
    /// in a test reads none of the machine's agents.
    pub static NO_PROCESSES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// What the ignored test a sleeper runs does: a test binary that starts
/// sleepers has one that calls this.
pub fn sleep_as_child() {
    if std::env::var_os("TTAM_TEST_SLEEPER").is_some() {
        println!("sleeping");
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

/// A child this test spawns itself: the test binary re-run as a sleeper,
/// and the folder of the link it runs through, if any. Tests only ever
/// end processes made this way.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub struct Sleeper(
    pub(crate) std::process::Child,
    pub(crate) Option<tempfile::TempDir>,
);

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl Sleeper {
    /// The core's own sleeper.
    #[cfg(test)]
    pub(crate) const CHILD: &str = "platform::tests::sleeper_child";

    #[cfg(test)]
    pub(crate) fn start() -> Self {
        Self::with(&[])
    }

    /// One with these variables, and without the test's own homes.
    #[cfg(test)]
    pub(crate) fn with(env: &[(String, std::ffi::OsString)]) -> Self {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .envs(env.iter().map(|(k, v)| (k, v)));
        Self::run(command, None, Self::CHILD)
    }

    /// A sleeper that reads as a Claude CLI: the test binary run as
    /// `claude`. macOS names a program by whichever of its hard links
    /// any process looked up last, so there it is a copy. Elsewhere it
    /// is a hard link: Linux cannot run a copy that a test forking
    /// meanwhile holds open for writing. `child` is the ignored test of
    /// this binary that calls [`sleep_as_child`].
    pub fn claude(child: &str) -> Self {
        let near = std::env::current_exe().unwrap();
        let dir = tempfile::tempdir_in(near.parent().unwrap()).unwrap();
        let claude = dir.path().join(if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        });
        if cfg!(target_os = "macos") {
            std::fs::copy(&near, &claude).unwrap();
        } else {
            std::fs::hard_link(&near, &claude).unwrap();
        }
        Self::run(std::process::Command::new(claude), Some(dir), child)
    }

    /// `command` run as the sleeper, once it said it sleeps: on Linux
    /// `spawn` can return before the new program's arguments and
    /// environment are set up.
    fn run(
        mut command: std::process::Command,
        dir: Option<tempfile::TempDir>,
        child: &str,
    ) -> Self {
        use std::io::BufRead;
        let child = command
            .args([
                "--exact",
                child,
                "--ignored",
                "--test-threads=1",
                "--nocapture",
            ])
            .env("TTAM_TEST_SLEEPER", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // Dropped, also when the child never answers, it ends the child.
        let mut sleeper = Self(child, dir);
        let stdout = std::io::BufReader::new(sleeper.0.stdout.take().unwrap());
        let mut lines = stdout.lines();
        // libtest writes the test's name on the same line first.
        while !lines.next().unwrap().unwrap().ends_with("sleeping") {}
        sleeper
    }

    /// A child that keeps one core busy, once it has begun.
    #[cfg(test)]
    pub(crate) fn spinning() -> Self {
        use std::io::BufRead;
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "platform::tests::spinner_child",
                "--ignored",
                "--test-threads=1",
                "--nocapture",
            ])
            .env("TTAM_TEST_SPINNER", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut spinner = Self(child, None);
        let stdout = std::io::BufReader::new(spinner.0.stdout.take().unwrap());
        let mut lines = stdout.lines();
        // libtest writes the test's name on the same line first.
        while !lines.next().unwrap().unwrap().ends_with("spinning") {}
        spinner
    }

    /// The child's PID and native creation token.
    pub fn key(&self) -> ProcessKey {
        let pid = self.0.id();
        ProcessKey {
            pid,
            started: creation_token(pid).unwrap().expect("sleeper is running"),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn running(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }

    /// Wait for the exit and check that it came from outside: the
    /// sleeper never exits on its own within the test.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn assert_ended_by_us(&mut self) {
        let status = self.0.wait().unwrap();
        #[cfg(windows)]
        assert_eq!(status.code(), Some(1), "{status:?}");
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl Drop for Sleeper {
    fn drop(&mut self) {
        // Our own child only, through its std handle.
        let _ = self.0.kill();
        let _ = self.0.wait();
        // The link's folder goes once no process runs from it, which
        // Windows requires.
        drop(self.1.take());
    }
}
