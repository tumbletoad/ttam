//! No query process outlives its query or TTAM.

use super::*;

/// A process that exits without waiting for its queries, as the end of
/// `ttam query` does, leaves no query process and no descendant of one:
/// the child test below starts one that starts another, and exits.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn an_exit_that_waits_for_nothing_leaves_no_query_process_or_descendant() {
    let temp = TempDir::new().unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "live_usage::tests::process::exits_with_a_query_process_running",
            "--ignored",
            "--nocapture",
        ])
        .env("TTAM_TEST_EXIT_DIR", temp.path())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    assert_tree_ended(temp.path());
}

/// An exit while another query process is being created ends every
/// query process tree registered before it: the creation holds nothing
/// the exit waits for. The process being created never runs its
/// program, as its parent is gone.
#[cfg(target_os = "linux")]
#[test]
fn an_exit_during_a_creation_ends_every_registered_query_process_tree() {
    let temp = TempDir::new().unwrap();
    for dir in ["registered", "created"] {
        fs::create_dir_all(temp.path().join(dir)).unwrap();
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "live_usage::tests::process::exits_while_a_query_process_is_created",
            "--ignored",
            "--nocapture",
        ])
        .env("TTAM_TEST_EXIT_DIR", temp.path())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    assert_tree_ended(&temp.path().join("registered"));
    let held = fs::read_to_string(temp.path().join("held")).unwrap();
    let (pid, token) = held.split_once(' ').unwrap();
    let (pid, token) = (pid.parse().unwrap(), token.parse().unwrap());
    wait_until("the process being created outlived its parent", || {
        !runs(pid, token)
    });
    assert!(!temp.path().join("created/synthetic-tree").exists());
}

// Run only by the test above.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "exits the process it runs in"]
fn exits_while_a_query_process_is_created() {
    use std::io::Read as _;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let Some(dir) = std::env::var_os("TTAM_TEST_EXIT_DIR").map(PathBuf::from) else {
        return;
    };
    let tree = |home: &Path| {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "live_usage::tests::mock_app_server",
                "--ignored",
                "--nocapture",
            ])
            .env("TTAM_TEST_USAGE_MOCK", "tree")
            .env("TTAM_TEST_USAGE_HOME", home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    };
    let registered = dir.join("registered");
    std::mem::forget(ProcessTree::spawn(&mut tree(&registered)).unwrap());
    wait_until("the tree did not start", || {
        registered.join("synthetic-tree").exists() && registered.join("synthetic-leaf").exists()
    });
    // The second creation says it is under way, then waits before its
    // exec until this process has exited. The wait is bounded, so a
    // failed exit cannot leave it behind.
    let (mut under_way, saying) = std::io::pipe().unwrap();
    let said = saying.as_raw_fd();
    let parent = std::process::id() as libc::pid_t;
    let mut held = tree(&dir.join("created"));
    // SAFETY: only getpid, write, getppid and nanosleep, which are
    // async-signal-safe, run between fork and exec.
    unsafe {
        held.pre_exec(move || {
            let pid = libc::getpid().to_ne_bytes();
            libc::write(said, pid.as_ptr().cast(), pid.len());
            let pause = libc::timespec {
                tv_sec: 0,
                tv_nsec: 5_000_000,
            };
            for _ in 0..HANG.as_millis() / 5 {
                if libc::getppid() != parent {
                    break;
                }
                libc::nanosleep(&pause, std::ptr::null_mut());
            }
            Ok(())
        });
    }
    thread::spawn(move || {
        let _ = ProcessTree::spawn(&mut held);
    });
    let mut pid = [0; size_of::<libc::pid_t>()];
    under_way.read_exact(&mut pid).unwrap();
    let pid = u32::try_from(libc::pid_t::from_ne_bytes(pid)).unwrap();
    let token = crate::platform::creation_token(pid).unwrap().unwrap();
    fs::write(dir.join("held"), format!("{pid} {token}")).unwrap();
    exit(0);
}

/// A panic that ends the process unwinds the thread that holds the
/// collector, and dropping its service ends each query process with its
/// descendants, long before the query's own timeout would.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_panic_that_unwinds_leaves_no_query_process_or_descendant() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "first");
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut service = service(vec![home.clone()], "tree");
        service.timeout = LINGER;
        service.poll(1000, false, &[]);
        wait_until("the tree did not start", || {
            home.path.join("synthetic-tree").exists() && home.path.join("synthetic-leaf").exists()
        });
        panic!("synthetic failure with a query running");
    }));
    assert!(panicked.is_err());
    assert_tree_ended(&home.path);
}

/// A query cancelled by the time it may start, as while its sign-in is
/// read, starts nothing.
#[test]
fn a_query_cancelled_while_it_makes_ready_starts_nothing() {
    let temp = TempDir::new().unwrap();
    let claude = home(temp.path(), "claude");
    let cancel = not_cancelled();
    let result = query(
        &claude,
        &ClaudeConfigDir::Set(claude.path.clone()),
        &mock_launcher("claude-success"),
        HANG,
        &cancel,
        &mut || {
            cancel[0].store(true, Ordering::Relaxed);
            true
        },
    );
    assert!(
        matches!(&result, Err(Unstarted::Failed(why)) if why == CANCELLED),
        "{result:?}"
    );
    assert!(!claude.path.join("synthetic-marker").exists());
}

/// Every TTAM instance tells a usage query from an agent session by the
/// marker in its environment, so the query process carries it, and so
/// does what that process starts.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_query_process_and_its_descendants_carry_the_usage_query_marker() {
    let temp = TempDir::new().unwrap();
    let codex = home(temp.path(), "codex");
    let mut service = service(vec![codex.clone()], "tree");
    service.timeout = LINGER;
    service.poll(1000, false, &[]);
    wait_until("the tree did not start", || {
        codex.path.join("synthetic-tree").exists() && codex.path.join("synthetic-leaf").exists()
    });
    drop(service);
    assert_tree_ended(&codex.path);
    for name in ["synthetic-tree-marker", "synthetic-leaf-marker"] {
        assert_eq!(fs::read_to_string(codex.path.join(name)).unwrap(), "1");
    }
    let claude = home(temp.path(), "claude");
    let result = query(
        &claude,
        &ClaudeConfigDir::Set(claude.path.clone()),
        &mock_launcher("claude-success"),
        HANG,
        &not_cancelled(),
        &mut || true,
    );
    assert!(matches!(result, Ok(Ok(_))), "{result:?}");
    assert_eq!(
        fs::read_to_string(claude.path.join("synthetic-marker")).unwrap(),
        "1"
    );
}

// Run only by the test above.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
#[ignore = "exits the process it runs in"]
fn exits_with_a_query_process_running() {
    let Some(dir) = std::env::var_os("TTAM_TEST_EXIT_DIR").map(PathBuf::from) else {
        return;
    };
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "live_usage::tests::mock_app_server",
            "--ignored",
            "--nocapture",
        ])
        .env("TTAM_TEST_USAGE_MOCK", "tree")
        .env("TTAM_TEST_USAGE_HOME", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let tree = ProcessTree::spawn(&mut command).unwrap();
    wait_until("the tree did not start", || {
        dir.join("synthetic-tree").exists() && dir.join("synthetic-leaf").exists()
    });
    std::mem::forget(tree);
    exit(0);
}

#[test]
fn shutdown_cancels_workers_and_reaps_private_processes_promptly() {
    let temp = TempDir::new().unwrap();
    let homes = vec![home(temp.path(), "first"), home(temp.path(), "second")];
    let mut service = service(homes.clone(), "timeout");
    let asked = Instant::now();
    service.poll(1000, false, &[]);
    wait_until("the query process did not start", || {
        initializing(&homes[0])
    });
    service.shutdown();
    // Neither query answers, so only the cancel ends them before their
    // deadline.
    assert!(asked.elapsed() < HANG);
    assert!(
        service
            .poll(1001, true, &[])
            .iter()
            .all(|r| !r.status.refreshing)
    );
    // The second waited its turn, which never came.
    assert!(!homes[1].path.join("synthetic-calls").exists());
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn successful_query_also_reaps_descendants_holding_pipe_handles() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "first");
    let started = Instant::now();
    let result = query(
        &home,
        &ClaudeConfigDir::Unset,
        &mock_launcher("descendant"),
        HANG,
        &not_cancelled(),
        &mut || true,
    );
    assert!(matches!(result, Ok(Ok(_))), "{result:?}");
    // The descendant holds the pipes for as long as it lingers.
    assert!(started.elapsed() < HANG);
    let descendant = fs::read_to_string(home.path.join("synthetic-descendant")).unwrap();
    let (pid, token) = descendant.split_once(' ').unwrap();
    let (pid, token) = (pid.parse().unwrap(), Some(token.parse().unwrap()));
    // Its group or job was killed. On Linux another parent reaps it
    // soon after.
    wait_until("the descendant outlived its query", || {
        crate::platform::creation_token(pid).unwrap() != token
    });
}
