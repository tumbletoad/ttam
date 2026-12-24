use super::super::test_support::*;
#[cfg(target_os = "linux")]
use super::super::tests::agy_like;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::super::tests::answering;
use super::*;
#[cfg(target_os = "macos")]
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::Duration;

#[cfg(target_os = "linux")]
#[test]
fn kill_reads_an_agy_process_s_arguments_again_before_it_acts() {
    let near = std::env::current_exe().unwrap();
    let dir = tempfile::tempdir_in(near.parent().unwrap()).unwrap();
    let mut cli = agy_like(dir.path(), "/bin/cat", &[]);
    let mut other = agy_like(dir.path(), "/bin/cat", &["-"]);
    let key = |child: &std::process::Child| ProcessKey {
        pid: child.id(),
        started: creation_token(child.id()).unwrap().unwrap(),
    };
    let (cli_key, other_key) = (key(&cli), key(&other));
    assert_eq!(
        refusal_by_arguments_now(cli_key, Provider::Antigravity),
        None
    );
    // A collection took it for the CLI; what it runs now says otherwise.
    let target = crate::kill::Target {
        row_id: "row".into(),
        home_id: "synthetic-home".into(),
        name: "synthetic".into(),
        provider: Provider::Antigravity,
        project: None,
        process: other_key,
        started_at_ms: None,
        ends_with: crate::kill::Ends::default(),
        suspended: false,
    };
    let report = crate::kill::execute(&target, Stop::Graceful);
    assert!(
        matches!(report.outcome, Termination::Refused(why) if why.contains("not the agent's own CLI")),
        "{report:?}"
    );
    assert!(other.try_wait().unwrap().is_none(), "nothing was sent");
    // A test binary is no agy at all.
    let mut sleeper = Sleeper::start();
    assert!(refusal_by_arguments_now(sleeper.key(), Provider::Antigravity).is_some());
    assert!(sleeper.running());
    for child in [&mut cli, &mut other] {
        // Our own children only, through their std handles.
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// A process can rewrite its command line, so one the scan took for the
/// CLI may show a server's arguments by the time kill acts. The test
/// binary, linked as `codex.exe`, runs the sleeper as a Codex CLI (its
/// first word, the test's name, is no subcommand) and, with
/// `app-server` first, as a Codex server.
#[cfg(windows)]
#[test]
fn kill_reads_a_codex_process_s_arguments_again_before_it_acts() {
    let near = std::env::current_exe().unwrap();
    let dir = tempfile::tempdir_in(near.parent().unwrap()).unwrap();
    let codex = dir.path().join("codex.exe");
    std::fs::hard_link(&near, &codex).unwrap();
    let start = |first: &[&str]| {
        std::process::Command::new(&codex)
            .args(first)
            .args([
                "platform::tests::sleeper_child",
                "--exact",
                "--ignored",
                "--test-threads=1",
            ])
            .env("TTAM_TEST_SLEEPER", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut cli = start(&[]);
    let mut server = start(&["app-server"]);
    let key = |child: &std::process::Child| ProcessKey {
        pid: child.id(),
        started: creation_token(child.id()).unwrap().unwrap(),
    };
    let (cli_key, server_key) = (key(&cli), key(&server));
    assert_eq!(refusal_by_arguments_now(cli_key, Provider::Codex), None);
    // A collection took it for the CLI; what it shows now says otherwise.
    let target = crate::kill::Target {
        row_id: "row".into(),
        home_id: "synthetic-home".into(),
        name: "synthetic".into(),
        provider: Provider::Codex,
        project: None,
        process: server_key,
        started_at_ms: None,
        ends_with: crate::kill::Ends::default(),
        suspended: false,
    };
    let report = crate::kill::execute(&target, Stop::Forced);
    assert!(
        matches!(report.outcome, Termination::Refused(why) if why.contains("not the agent's own CLI")),
        "{report:?}"
    );
    assert!(server.try_wait().unwrap().is_none(), "nothing was sent");
    // A test binary under its own name is no codex at all.
    let mut sleeper = Sleeper::start();
    assert!(refusal_by_arguments_now(sleeper.key(), Provider::Codex).is_some());
    assert!(sleeper.running());
    for child in [&mut cli, &mut server] {
        // Our own children only, through their std handles.
        let _ = child.kill();
        let _ = child.wait();
    }
    // The test runner takes exec as the value of --skip. TTAM cannot
    // know whether it names a command or belongs to the option.
    let mut ambiguous = start(&["--skip", "exec", "app-server"]);
    let refusal = refusal_by_arguments_now(key(&ambiguous), Provider::Codex);
    let alive = ambiguous.try_wait().unwrap().is_none();
    let _ = ambiguous.kill();
    let _ = ambiguous.wait();
    assert!(alive && refusal.is_some(), "{refusal:?}");
}

/// Check, then end, as `kill` does.
fn terminate(key: ProcessKey, stop: Stop, wait: std::time::Duration) -> TerminateReport {
    arm(key).map_or_else(|refused| refused, |armed| armed.end(stop, wait))
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn terminate_ends_exactly_the_spawned_child() {
    let mut sleeper = Sleeper::start();
    let key = sleeper.key();
    let report = terminate(key, Stop::Graceful, std::time::Duration::from_secs(10));
    assert_eq!(report.outcome, Termination::Ended, "{report:?}");
    #[cfg(windows)]
    assert_eq!(report.method, "process handle");
    #[cfg(target_os = "linux")]
    assert_eq!(report.method, "pidfd");
    #[cfg(target_os = "macos")]
    assert_eq!(report.method, "audit token");
    sleeper.assert_ended_by_us();
}

/// `script` run by `/bin/sh`, once it echoed the line [`answering`]
/// writes. Its input stays open, so a `read` in it waits until the test
/// writes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn shell(script: &str) -> (std::process::Child, ProcessKey) {
    let child = answering(std::process::Command::new("/bin/sh").args(["-c", script]));
    let key = ProcessKey {
        pid: child.id(),
        started: creation_token(child.id()).unwrap().unwrap(),
    };
    (child, key)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_graceful_stop_the_process_ignores_is_sent_and_a_forced_one_ends_it() {
    use std::os::unix::process::ExitStatusExt;
    let (mut child, key) = shell("trap '' TERM; read x; echo \"$x\"; read y");
    let report = terminate(key, Stop::Graceful, Duration::from_millis(300));
    assert_eq!(report.outcome, Termination::Sent, "{report:?}");
    assert!(child.try_wait().unwrap().is_none());
    let report = terminate(key, Stop::Forced, Duration::from_secs(10));
    assert_eq!(report.outcome, Termination::Ended, "{report:?}");
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_process_that_ends_between_the_check_and_the_action_is_already_gone() {
    let mut sleeper = Sleeper::start();
    let armed = arm(sleeper.key()).unwrap_or_else(|report| panic!("{report:?}"));
    // Our own child, through its std handle, which also reaps it.
    sleeper.0.kill().unwrap();
    sleeper.0.wait().unwrap();
    let report = armed.end(Stop::Forced, Duration::ZERO);
    assert_eq!(report.outcome, Termination::AlreadyGone, "{report:?}");
}

/// An exec keeps the PID and the creation time. On macOS it changes the
/// audit token, so the program started after the check is not signalled.
#[cfg(target_os = "macos")]
#[test]
fn a_program_started_after_the_check_is_not_signalled() {
    use std::io::Write;
    let (mut child, key) = shell("read x; echo \"$x\"; read y; exec /bin/sleep 30");
    let armed = arm(key).unwrap_or_else(|report| panic!("{report:?}"));
    writeln!(child.stdin.as_mut().unwrap(), "go").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while macos::executable(key.pid).unwrap() != Path::new("/bin/sleep") {
        assert!(
            std::time::Instant::now() < deadline,
            "the shell did not exec"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(creation_token(key.pid).unwrap(), Some(key.started));
    let report = armed.end(Stop::Forced, Duration::ZERO);
    let Termination::Failed(why) = &report.outcome else {
        panic!("{report:?}");
    };
    assert!(
        why.contains("another program") && why.contains("Nothing was sent"),
        "{why}"
    );
    std::thread::sleep(Duration::from_millis(100));
    assert!(child.try_wait().unwrap().is_none(), "nothing was sent");
    // Our own child only, through its std handle.
    let _ = child.kill();
    let _ = child.wait();
}

/// A Claude process that runs another program now is no Claude CLI, on
/// the systems where a process can exec.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn kill_reads_a_claude_process_s_executable_again_before_it_acts() {
    let cli = Sleeper::claude(Sleeper::CHILD);
    assert_eq!(refusal_by_arguments_now(cli.key(), Provider::Claude), None);
    // A test binary is no claude at all.
    let mut sleeper = Sleeper::start();
    let target = crate::kill::Target {
        row_id: "row".into(),
        home_id: "synthetic-home".into(),
        name: "synthetic".into(),
        provider: Provider::Claude,
        project: None,
        process: sleeper.key(),
        started_at_ms: None,
        ends_with: crate::kill::Ends::default(),
        suspended: false,
    };
    let report = crate::kill::execute(&target, Stop::Forced);
    assert!(
        matches!(report.outcome, Termination::Refused(why) if why.contains("not the agent's own CLI")),
        "{report:?}"
    );
    std::thread::sleep(Duration::from_millis(100));
    assert!(sleeper.running(), "nothing was sent");
}

/// After the check, a read that finds the PID without the process it
/// names refuses: the handle armed before it is not used.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_read_again_that_cannot_confirm_the_process_refuses() {
    let mut sleeper = Sleeper::start();
    let key = sleeper.key();
    for provider in [Provider::Codex, Provider::Antigravity] {
        let why = refusal_by_arguments_now(
            ProcessKey {
                started: key.started + 1,
                ..key
            },
            provider,
        );
        assert!(
            why.is_some_and(|why| why.contains("not confirmed")),
            "{why:?}"
        );
    }
    assert!(sleeper.running());
}

#[cfg(target_os = "linux")]
#[test]
fn terminate_without_pidfd_sends_nothing_and_says_why() {
    // The spawned sleeper's own key: even a wrong refusal path could only
    // reach this child.
    let mut sleeper = Sleeper::start();
    let key = sleeper.key();
    let Err(report) = linux::arm(key, false) else {
        panic!("armed without a pidfd");
    };
    let Termination::Failed(why) = &report.outcome else {
        panic!("{report:?}");
    };
    assert!(
        why.contains("pidfd") && why.contains("Nothing was sent"),
        "{why}"
    );
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(sleeper.running());
    // A normal host or WSL mounts the /proc of this PID namespace.
    assert!(linux::proc_is_own_namespace());
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn terminate_refuses_a_wrong_creation_token_and_sends_nothing() {
    let mut sleeper = Sleeper::start();
    let key = sleeper.key();
    for started in [key.started + 1, key.started - 1] {
        let report = terminate(
            ProcessKey { started, ..key },
            Stop::Forced,
            std::time::Duration::ZERO,
        );
        assert_eq!(report.outcome, Termination::IdentityChanged);
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(sleeper.running());
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn terminate_reports_a_process_that_already_ended() {
    let mut sleeper = Sleeper::start();
    let key = sleeper.key();
    sleeper.0.kill().unwrap();
    sleeper.0.wait().unwrap();
    // Windows: the std handle keeps the PID from being reused.
    let report = terminate(key, Stop::Forced, std::time::Duration::ZERO);
    assert_eq!(report.outcome, Termination::AlreadyGone, "{report:?}");
}

#[test]
fn terminate_never_signals_reserved_pids_this_monitor_or_its_ancestors() {
    let lineage = monitor_lineage().expect("process tree is readable");
    assert_eq!(lineage[0], std::process::id());
    assert!(lineage.len() >= 2, "the test runner has a parent");
    // Wrong creation tokens throughout: if the guard failed, the
    // identity check would still refuse instead of acting.
    for pid in [0, 1, u32::MAX, i32::MAX as u32 + 1, lineage[0], lineage[1]]
        .into_iter()
        .chain(lineage.iter().copied())
    {
        let report = terminate(
            ProcessKey { pid, started: 1 },
            Stop::Graceful,
            std::time::Duration::ZERO,
        );
        assert!(
            matches!(report.outcome, Termination::Refused(_)),
            "pid {pid}: {report:?}"
        );
    }
    assert_eq!(
        protected(lineage[1], Some(&lineage)),
        Some("an ancestor of this monitor")
    );
    assert_eq!(
        protected(std::process::id(), Some(&lineage)),
        Some("this monitor's own process")
    );
    assert!(protected(lineage[1], None).is_some());
    assert_eq!(protected(4_000_000, Some(&[])), None);
}

/// A refresh that fails lists no process at all, so the inventory says
/// nothing of this monitor's parents.
#[test]
fn an_inventory_without_this_monitor_gives_no_lineage_and_terminate_refuses() {
    let own = 4242;
    assert_eq!(lineage_in(own, |_| None), None);
    assert_eq!(
        protected(17, lineage_in(own, |_| None).as_deref()),
        Some("not checked: this monitor's ancestors could not be read")
    );
    // A parent that is not listed itself ends the lineage there.
    let listed = |pid| match pid {
        4242 => Some(Some(17)),
        17 => Some(Some(5)),
        _ => None,
    };
    assert_eq!(lineage_in(own, listed), Some(vec![4242, 17, 5]));
}
