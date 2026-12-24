use super::test_support::*;
use super::*;

pub(super) fn process(executable: &str, args: &[&str]) -> ProcessInfo {
    ProcessInfo {
        key: ProcessKey {
            pid: 100,
            started: 123,
        },
        parent_pid: None,
        launcher: None,
        executable: PathBuf::from(executable),
        args: args.iter().map(|s| s.to_string()).collect(),
        cwd: None,
        started_at_ms: 0,
        start_uncertainty_ms: 0,
        cpu_percent: None,
        rss_bytes: 0,
        suspended: false,
        provider_home: None,
    }
}

/// The live window for this test process ends at or before now and
/// began no more than an hour ago.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn live_creation_window_holds_this_process_start() {
    let token = creation_token(std::process::id()).unwrap().unwrap();
    #[cfg(target_os = "linux")]
    let boot = linux::boot_clock();
    #[cfg(not(target_os = "linux"))]
    let boot = None;
    let (earliest, uncertainty) = creation_window(token, boot, 0);
    let now = crate::model::now_ms();
    assert!(earliest > 0 && earliest <= now, "{earliest} {now}");
    assert!(now - earliest < 3_600_000);
    assert!(uncertainty <= 1_100, "{uncertainty}");
}

#[test]
fn creation_windows_are_exact_on_windows_and_bounded_on_linux() {
    // Created 900.5 ms into a second: sysinfo exposes only the second.
    let second_ms = 1_794_000_000_000;
    let filetime = FILETIME_UNIX_EPOCH + (second_ms + 900) * 10_000 + 5_000;
    assert_eq!(
        filetime_window_ms(filetime),
        Some((second_ms + 900, second_ms + 901))
    );
    assert_eq!(
        filetime_window_ms(FILETIME_UNIX_EPOCH + second_ms * 10_000),
        Some((second_ms, second_ms))
    );
    assert_eq!(filetime_window_ms(1), None);
    // Linux: boot in whole seconds, 100 ticks per second.
    let boot_s = 1_793_990_000;
    let ticks = 10_000 * 100 + 90; // 10,000.9 s after the boot second
    assert_eq!(
        start_ticks_window_ms(ticks, boot_s, 100),
        Some((second_ms + 900, second_ms + 900 + 1_000 + 10))
    );
    assert_eq!(start_ticks_window_ms(ticks, boot_s, 0), None);
    // macOS: microseconds since the epoch.
    let microseconds = (second_ms + 900) * 1_000 + 500;
    assert_eq!(
        microseconds_window_ms(microseconds),
        (second_ms + 900, second_ms + 901)
    );
    #[cfg(target_os = "macos")]
    assert_eq!(
        creation_window(microseconds, None, 1_794_000_000),
        (second_ms + 900, 1)
    );
    // Without native evidence the whole-second value gets a wide window,
    // and an unknown start stays unknown.
    #[cfg(target_os = "linux")]
    {
        assert_eq!(
            creation_window(ticks, None, 1_794_000_000),
            (second_ms, 3_000)
        );
        assert_eq!(
            creation_window(ticks, Some((boot_s, 100)), 1_794_000_000),
            (second_ms + 900, 1_010)
        );
    }
    #[cfg(windows)]
    assert_eq!(
        creation_window(filetime, None, 1_794_000_000),
        (second_ms + 900, 1)
    );
    assert_eq!(creation_window(1, None, 0), (0, 0));
}

#[cfg(windows)]
#[test]
fn a_process_that_took_over_an_exited_parents_pid_did_not_start_its_child() {
    let child = FILETIME_UNIX_EPOCH + 1_794_000_000_000 * 10_000 + 9_000_000;
    assert!(launched_by(child, Ok(Some(child - 1))));
    // Created half a millisecond after the child, in the same second.
    assert!(!launched_by(child, Ok(Some(child + 5_000))));
    assert!(!launched_by(child, Ok(None)));
    assert!(!launched_by(
        child,
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
    ));
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn the_shell_between_t3_code_and_a_candidate_is_read_and_no_other() {
    // T3 Code > cmd > node > codex; T3 Code > CMD > the shell's own
    // child that is no candidate; explorer > cmd > node; T3 Code > cmd
    // with no child.
    let inventory = Inventory::from(
        [
            (1, None, "T3 Code (Beta).exe"),
            (2, Some(1), "cmd.exe"),
            (3, Some(2), "node.exe"),
            (4, Some(3), "codex.exe"),
            (5, Some(1), "CMD.EXE"),
            (6, Some(5), "explorer.exe"),
            (7, Some(6), "cmd.exe"),
            (8, Some(7), "node.exe"),
            (9, Some(1), "cmd.exe"),
        ]
        .map(|(pid, parent, name)| (pid, listed(name, parent, 0))),
    );
    let shells = t3_code_shells(&inventory);
    assert_eq!(shells, std::collections::HashSet::from([2]));
}

#[test]
fn writer_resources_require_exact_directory_and_uuid() {
    let id = "019a72ab-1234-7abc-9def-0123456789AB";
    assert_eq!(
        writer_session(Path::new(&format!("/home/thread-writer-locks/{id}.lock"))),
        Some(id.to_ascii_lowercase())
    );
    assert_eq!(
        writer_session(Path::new("/home/thread-writer-locks/.coordination.lock")),
        None
    );
    assert_eq!(
        writer_session(Path::new(&format!("/home/other/{id}.lock"))),
        None
    );
    assert_eq!(
        writer_session(Path::new(
            "/home/thread-writer-locks/019a72ab-1234-7abc-9def-0123456789xx.lock"
        )),
        None
    );
}

#[test]
fn rollout_names_have_only_a_final_complete_uuid() {
    let id = "019a72ab-1234-7abc-9def-0123456789ab";
    assert_eq!(
        rollout_session(Path::new(&format!(
            "rollout-2026-01-02T03-04-05-{id}.jsonl"
        ))),
        Some(id.into())
    );
    assert_eq!(
        rollout_session(Path::new(&format!("rollout-{id}.jsonl"))),
        None
    );
    assert_eq!(
        rollout_session(Path::new(&format!("unrelated-{id}.jsonl"))),
        None
    );
    assert_eq!(
        rollout_session(Path::new(&format!("rollout-2026-{id}-extra.jsonl"))),
        None
    );
    assert_eq!(
        rollout_session(Path::new("rollout-éééééééééééééééééééé.jsonl")),
        None
    );
}

#[test]
fn linux_identity_reads_start_and_cpu_ticks_after_parenthesized_comm() {
    // Fields 4 to 13, utime and stime, then fields 16 to 21.
    let stat = |times: &str| {
        format!(
            "42 (a tricky ) command) S {} {times} {} 987654 0 0",
            ["1"; 10].join(" "),
            ["1"; 6].join(" ")
        )
    };
    let fields = stat("25 7");
    assert_eq!(parse_linux_stat(&fields), Some((987654, Some(32))));
    assert_eq!(parse_linux_stat(&stat("x 7")), Some((987654, None)));
    assert_eq!(parse_linux_stat(&fields.replacen(") S ", ") Z ", 1)), None);
    assert_eq!(parse_linux_stat("42 (short) S 1 2"), None);
    assert_eq!(parse_linux_stat("42 (short) S bad"), None);
}

#[test]
fn pid_domain_requires_matching_platform_host_and_namespace() {
    let linux = PidDomain {
        platform: "linux",
        host: Some("aaaa".into()),
        namespace: Some("pid:[4026531836]".into()),
    };
    assert!(linux.check(None).is_ok());
    assert!(linux.check(Some("linux:aaaa:pid:[4026531836]")).is_ok());
    assert!(linux.check(Some("linux:aaaa")).is_ok());
    assert_eq!(
        linux.check(Some("linux:bbbb:pid:[4026531836]")),
        Err("another machine ID")
    );
    assert_eq!(
        linux.check(Some("linux:aaaa:pid:[4026532000]")),
        Err("another PID namespace")
    );
    assert_eq!(
        linux.check(Some("win32:host")),
        Err("another operating system")
    );
    let unknown_host = PidDomain {
        host: None,
        namespace: None,
        ..linux.clone()
    };
    assert!(unknown_host.check(Some("linux:bbbb:pid:[1]")).is_ok());
    let windows = PidDomain {
        platform: "win32",
        host: Some("desktop-one".into()),
        namespace: None,
    };
    assert!(windows.check(Some("win32:DESKTOP-ONE")).is_ok());
    assert!(windows.check(Some("win32:desktop-one.example")).is_ok());
    assert_eq!(windows.check(Some("win32:laptop")), Err("another host"));
    assert!(PidDomain::default().check(Some("linux:aaaa")).is_err());
}

/// `command` started with its input and output piped, once it answered a
/// line: `spawn` can return before the new program's arguments are set up.
#[cfg(unix)]
pub(crate) fn answering(command: &mut std::process::Command) -> std::process::Child {
    use std::io::{BufRead, Write};
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut child = loop {
        let spawned = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn();
        match spawned {
            // A test that forks while another writes a program it runs gives
            // its child that file open for writing until the child execs.
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            spawned => break spawned.unwrap(),
        }
    };
    writeln!(child.stdin.as_mut().unwrap(), "ready").unwrap();
    let mut line = String::new();
    std::io::BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "ready\n");
    child
}

/// A child of this test binary that holds `files` open until it is
/// dropped, as an agent's process holds its session's files.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) struct Holder(std::process::Child);

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl Holder {
    pub(crate) fn start(files: &[&Path]) -> Self {
        use std::io::BufRead;
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "platform::tests::holder_child",
                "--ignored",
                "--test-threads=1",
                "--nocapture",
            ])
            .env("TTAM_TEST_HOLD", std::env::join_paths(files).unwrap())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // Dropped, also when the child never answers, it ends the child.
        let mut holder = Self(child);
        let stdout = std::io::BufReader::new(holder.0.stdout.take().unwrap());
        let mut lines = stdout.lines();
        // libtest writes the test's name on the same line first.
        while !lines.next().unwrap().unwrap().ends_with("holding") {}
        holder
    }

    /// The child's PID and native creation token.
    pub(crate) fn key(&self) -> ProcessKey {
        let pid = self.0.id();
        ProcessKey {
            pid,
            started: creation_token(pid).unwrap().expect("holder is running"),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl Drop for Holder {
    fn drop(&mut self) {
        // Our own child only, through its std handle.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// Re-executed only by `Holder::start`. Not a real test.
#[test]
#[ignore = "synthetic child process for the ownership tests"]
fn holder_child() {
    let Some(files) = std::env::var_os("TTAM_TEST_HOLD") else {
        return;
    };
    let _held: Vec<std::fs::File> = std::env::split_paths(&files)
        .map(|file| std::fs::File::open(file).unwrap())
        .collect();
    println!("holding");
    let _ = std::io::stdin().read_line(&mut String::new());
}

#[cfg(windows)]
#[test]
fn a_partial_writer_scan_cannot_certify_a_process_as_exclusive() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home {
        path: dir.path().into(),
        label: "synthetic".into(),
        origin: crate::model::Origin::Named,
    };
    let locks = dir.path().join("thread-writer-locks");
    std::fs::create_dir(&locks).unwrap();
    let paths = [1, 2].map(|n| {
        let path = locks.join(format!("019a0000-0000-7000-8000-00000000000{n}.lock"));
        std::fs::write(&path, "").unwrap();
        path
    });
    let holder = Holder::start(&[&paths[0], &paths[1]]);
    let mut cli = process("codex.exe", &[]);
    cli.key = holder.key();
    let mut rotation = Rotation::default();
    let mut scan = |limit| {
        windows::codex_owners(
            &home,
            std::slice::from_ref(&cli),
            &Missed::default(),
            &mut rotation,
            &AtomicBool::new(false),
            limit,
        )
    };
    for _ in 0..2 {
        let partial = scan(1);
        assert_eq!(partial.owners.len(), 1);
        assert_eq!(partial.unchecked_owners, [cli.key].into());
    }
    let full = scan(2);
    assert_eq!(full.owners.len(), 2);
    assert!(full.unchecked_owners.is_empty());
}

/// `program` copied to `dir` as `agy`, started with `args`, once it
/// answered a line.
#[cfg(target_os = "linux")]
pub(super) fn agy_like(dir: &Path, program: &str, args: &[&str]) -> std::process::Child {
    let agy = dir.join("agy");
    if !agy.exists() {
        std::fs::copy(program, &agy).unwrap();
    }
    answering(std::process::Command::new(&agy).args(args))
}

#[cfg(target_os = "linux")]
#[test]
fn the_scan_keeps_an_agy_process_s_empty_argument() {
    let near = std::env::current_exe().unwrap();
    let dir = tempfile::tempdir_in(near.parent().unwrap()).unwrap();
    let line = [
        "-c",
        "read x; echo \"$x\"; read y",
        "x",
        "--log-file",
        "",
        "acp",
    ];
    let mut child = agy_like(dir.path(), "/bin/sh", &line);
    let snapshot = Platform::new().scan();
    // Our own child only, through its std handle.
    let _ = child.kill();
    let _ = child.wait();
    let process = snapshot
        .processes
        .iter()
        .find(|p| p.key.pid == child.id())
        .expect("the scan lists the process");
    assert_eq!(process.args[1..], line);
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn an_inventory_that_lists_not_even_this_process_may_have_missed_any() {
    let mut platform = Platform::new();
    let failed = platform.scan_listed(&Inventory::new());
    assert_eq!(failed.missed, Missed::All);
    assert!(failed.processes.is_empty());
    assert!(
        failed
            .diagnostics
            .iter()
            .any(|d| d.message.contains("could not be read")),
        "{:?}",
        failed.diagnostics
    );
    // One that lists this process, and no candidate, misses none.
    let taken = platform.scan_listed(&listing([]));
    assert_eq!(taken.missed, Missed::Pids(Default::default()));
}

/// A listed process. Only Windows' list gives its creation time.
fn listed(name: &str, parent: Option<u32>, _created: u64) -> Listed {
    Listed {
        name: name.into(),
        parent,
        #[cfg(windows)]
        created: _created,
        #[cfg(windows)]
        rss_bytes: 0,
    }
}

/// An inventory of this process and of `keys`, each named as a CLI.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn listing<const N: usize>(keys: [ProcessKey; N]) -> Inventory {
    let own = (std::process::id(), listed("test-binary", None, 0));
    let listed = keys.map(|key| (key.pid, listed("claude", None, key.started)));
    listed.into_iter().chain([own]).collect()
}

/// The list gives a name and a parent for a PID, and another process may
/// hold the PID by the time the scan reads it.
#[cfg(windows)]
#[test]
fn a_process_that_took_a_listed_pid_over_is_missed_and_not_shown() {
    let sleepers = [Sleeper::start(), Sleeper::start()];
    let [stays, earlier] = sleepers.each_ref().map(Sleeper::key);
    let mut inventory = listing([stays, earlier]);
    inventory.get_mut(&earlier.pid).unwrap().created -= 1;
    let snapshot = Platform::new().scan_listed(&inventory);
    let shown: Vec<_> = snapshot.processes.iter().map(|p| p.key).collect();
    assert_eq!(shown, [stays]);
    assert_eq!(snapshot.missed, Missed::Pids([earlier.pid].into()));
}

/// The parent and the creation time are read from fields that the headers
/// call reserved, so they are held to what the documented calls say of the
/// same process.
#[cfg(windows)]
#[test]
fn the_process_list_says_what_the_documented_calls_say() {
    let sleeper = Sleeper::start();
    let inventory = inventory();
    let listed = &inventory[&sleeper.key().pid];
    let exe = std::env::current_exe().unwrap();
    assert_eq!(Some(listed.name.as_ref()), exe.file_name());
    assert_eq!(listed.parent, Some(std::process::id()));
    assert_eq!(listed.created, sleeper.key().started);
    // The header names this field, so a size in the right unit will do.
    let mib = listed.rss_bytes / (1024 * 1024);
    assert!((1..1024).contains(&mib), "{mib} MiB");
}

/// A scan of every process, of which it looks at twelve: this test's own.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
#[ignore = "measures the scan of this machine's processes: run it on the release build"]
fn cost_of_a_scan() {
    const RUNS: usize = 200;
    let sleepers: [Sleeper; 12] = std::array::from_fn(|_| Sleeper::start());
    let own = sleepers.each_ref().map(|sleeper| sleeper.key().pid);
    let mut platform = Platform::new();
    let mut scan = || {
        let mut inventory = inventory();
        let all = inventory.len();
        inventory.retain(|pid, _| own.contains(pid) || *pid == std::process::id());
        for pid in own {
            inventory.get_mut(&pid).unwrap().name = "claude".into();
        }
        let seen = platform.scan_listed(&inventory);
        assert_eq!(seen.processes.len(), own.len());
        all
    };
    let cpu_ms = || {
        let (_, reading) = identity(std::process::id()).unwrap().unwrap();
        reading.unwrap().cpu_ms
    };
    let all = scan();
    let before = cpu_ms();
    let mut times = [(); RUNS].map(|()| {
        let start = Instant::now();
        scan();
        start.elapsed().as_secs_f64() * 1_000.0
    });
    let used = cpu_ms() - before;
    times.sort_unstable_by(f64::total_cmp);
    println!(
        "{all} processes, {RUNS} scans: median {:.1} ms, 90th percentile {:.1} ms, CPU {:.1} ms a scan",
        times[RUNS / 2],
        times[RUNS * 9 / 10],
        used as f64 / RUNS as f64,
    );
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_busy_process_shows_about_one_core_and_an_idle_one_about_none() {
    let idle = Sleeper::start();
    let busy = Sleeper::spinning();
    let keys = [busy.key(), idle.key()];
    let inventory = listing(keys);
    let mut platform = Platform::new();
    let mut rates = || {
        let snapshot = platform.scan_listed(&inventory);
        keys.map(|key| {
            let process = snapshot.processes.iter().find(|p| p.key == key);
            process.expect("the scan lists both children").cpu_percent
        })
    };
    assert_eq!(rates(), [None, None]);
    // One spinning thread uses at most one core, and most of one
    // whenever the machine has one to give. On a loaded machine it gets
    // less for a while, so the test waits for such a second; a rate in
    // another unit, or over all cores, never falls inside.
    let mut seen = Vec::new();
    let found = (0..20).any(|_| {
        std::thread::sleep(Duration::from_secs(1));
        let [busy, idle] = rates().map(|rate| rate.expect("a later scan has a rate"));
        seen.push((busy, idle));
        (50.0..=110.0).contains(&busy) && idle < 5.0
    });
    assert!(found, "busy and idle child, per second: {seen:?}");
    assert!(seen.iter().all(|(busy, _)| *busy <= 110.0), "{seen:?}");
}

/// The arguments a scan keeps for a codex process from `read`, and what
/// kill says of its row.
pub(super) fn codex_kill_check(
    key: ProcessKey,
    read: std::io::Result<(u64, Vec<std::ffi::OsString>)>,
) -> (
    Vec<String>,
    Result<crate::kill::Target, crate::kill::Refusal>,
) {
    let process = ProcessInfo {
        key,
        args: arguments_of(key, read),
        ..process("/synthetic/bin/codex", &[])
    };
    let mut row = crate::kill::test_support::row(
        "codex",
        "abcdef00-0000-4000-8000-00000000000b",
        key.pid,
        None,
        crate::model::RowKind::Session,
    );
    row.provider = Provider::Codex;
    row.owner = key;
    let mut snapshot = crate::model::Snapshot::empty();
    snapshot.agents.push(row);
    snapshot.owners.insert(key, owner_process(&process));
    (
        process.args,
        crate::kill::check_row(&snapshot, "codex", &[]),
    )
}

pub(super) const CODEX_KEY: ProcessKey = ProcessKey {
    pid: 4242,
    started: 133_000_000_000_000_000,
};

#[test]
fn arguments_read_from_another_process_on_the_pid_are_not_known_and_kill_refuses() {
    let key = CODEX_KEY;
    // The arguments a CLI shows, read from a process that held the PID
    // before this one, a server perhaps.
    let cli = || vec![std::ffi::OsString::from("codex")];
    let earlier = key.started - 10_000;
    let (args, own) = codex_kill_check(key, Ok((key.started, cli())));
    assert_eq!(args, ["codex"]);
    assert!(own.is_ok(), "{own:?}");
    for read in [
        Ok((earlier, cli())),
        Err(std::io::Error::other("synthetic: not readable")),
    ] {
        let (args, refused) = codex_kill_check(key, read);
        assert!(args.is_empty(), "{args:?}");
        assert_eq!(refused.unwrap_err().brief(), "process mode not known");
    }
}

/// The working directory decides a relative provider home and the
/// project a row shows.
#[test]
fn a_working_directory_read_from_another_process_on_the_pid_is_not_known() {
    let key = CODEX_KEY;
    let read = |created| Ok((created, PathBuf::from("/synthetic/project")));
    assert_eq!(
        of_process(key, read(key.started)),
        Some(PathBuf::from("/synthetic/project"))
    );
    assert_eq!(of_process(key, read(key.started - 1)), None);
    assert_eq!(
        of_process::<PathBuf>(key, Err(std::io::Error::other("synthetic"))),
        None
    );
}

/// A process can rewrite its command line so that the counted string
/// holds a NUL: a split up to it would take a server for a CLI.
#[cfg(windows)]
#[test]
fn a_command_line_with_a_nul_inside_is_not_known_and_kill_refuses() {
    let key = CODEX_KEY;
    let line: Vec<u16> = "codex\0 app-server".encode_utf16().collect();
    let (args, refused) = codex_kill_check(
        key,
        windows::split_command_line(&line).map(|args| (key.started, args)),
    );
    assert!(args.is_empty(), "{args:?}");
    assert_eq!(refused.unwrap_err().brief(), "process mode not known");
    let whole: Vec<u16> = "codex app-server".encode_utf16().collect();
    let (args, _) = codex_kill_check(
        key,
        windows::split_command_line(&whole).map(|args| (key.started, args)),
    );
    assert_eq!(args, ["codex", "app-server"]);
}

/// The read gives a C runtime's split, an empty argument included.
#[cfg(windows)]
#[test]
fn a_process_s_arguments_and_working_directory_are_read_with_its_creation_time() {
    let extra = ["", "two words", r#"a "quoted" one"#];
    let near = std::env::current_exe().unwrap();
    let dir = tempfile::tempdir_in(near.parent().unwrap()).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "platform::tests::sleeper_child",
            "--ignored",
            "--test-threads=1",
        ])
        .args(extra)
        .current_dir(dir.path())
        .env("TTAM_TEST_SLEEPER", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let started = creation_token(pid).unwrap().expect("sleeper is running");
    let read = windows::arguments(pid);
    let directory = windows::working_directory(pid);
    // Our own child only, through its std handle.
    let _ = child.kill();
    let _ = child.wait();
    let (created, args) = read.unwrap();
    assert_eq!(created, started);
    let args: Vec<_> = args.iter().map(|arg| arg.to_str().unwrap()).collect();
    assert_eq!(
        args[1..],
        [
            "--exact",
            "platform::tests::sleeper_child",
            "--ignored",
            "--test-threads=1",
            "",
            "two words",
            r#"a "quoted" one"#
        ]
    );
    let (created, directory) = directory.unwrap();
    assert_eq!(created, started);
    assert_eq!(
        std::fs::canonicalize(directory).unwrap(),
        std::fs::canonicalize(dir.path()).unwrap()
    );
    // The PID may hold another process by now, never this one.
    assert!(!matches!(windows::arguments(pid), Ok((created, _)) if created == started));
    assert!(!matches!(windows::working_directory(pid), Ok((created, _)) if created == started));
}

// Re-executed only by `Sleeper::spinning`. Not a real test.
#[test]
#[ignore = "synthetic busy child process for the CPU rate test"]
fn spinner_child() {
    if std::env::var_os("TTAM_TEST_SPINNER").is_some() {
        println!("spinning");
        let until = Instant::now() + Duration::from_secs(60);
        while Instant::now() < until {
            std::hint::spin_loop();
        }
    }
}

// Re-executed only by a sleeper. Not a real test.
#[test]
#[ignore = "synthetic child process for the termination tests"]
fn sleeper_child() {
    sleep_as_child();
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn environment_of(
    sleeper: &Sleeper,
    names: &[&str],
) -> std::io::Result<Vec<Option<std::ffi::OsString>>> {
    #[cfg(unix)]
    use unix_backend::environment_variables;
    #[cfg(windows)]
    use windows::environment_variables;
    environment_variables(sleeper.0.id(), names)
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_running_process_environment_gives_exactly_the_named_variables() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("synthetic-codex-home");
    let user = tmp.path().join("synthetic-user");
    // Variables that sort before the wanted ones, so the read crosses
    // several pages first.
    let mut env: Vec<(String, std::ffi::OsString)> = (0..8)
        .map(|n| (format!("AAA_TTAM_FILL_{n}"), "x".repeat(20_000).into()))
        .collect();
    env.push(("codex_home".into(), home.clone().into_os_string()));
    env.push(("HOME".into(), user.clone().into_os_string()));
    env.push(("USERPROFILE".into(), user.clone().into_os_string()));
    let mut sleeper = Sleeper::with(&env);
    // Linux names are case-sensitive, Windows names are not.
    let codex = if cfg!(windows) {
        "CODEX_HOME"
    } else {
        "codex_home"
    };
    let values = environment_of(&sleeper, &[codex, "CLAUDE_CONFIG_DIR", "HOME"]);
    assert_eq!(
        values.ok(),
        Some(vec![
            Some(home.into_os_string()),
            None,
            Some(user.into_os_string())
        ])
    );
    // A process that is gone has no readable environment.
    sleeper.0.kill().unwrap();
    sleeper.0.wait().unwrap();
    assert!(environment_of(&sleeper, &["CODEX_HOME"]).is_err());
}

/// macOS refuses to start a process with an environment this large.
#[cfg(any(target_os = "linux", windows))]
#[test]
fn an_environment_beyond_the_read_limit_is_not_read() {
    // About 1.2 MB on Linux and 2.4 MB of UTF-16 on Windows.
    let env: Vec<(String, std::ffi::OsString)> = (0..40)
        .map(|n| (format!("TTAM_FILL_{n:02}"), "y".repeat(30_000).into()))
        .collect();
    let read = environment_of(&Sleeper::with(&env), &["TTAM_TEST_SLEEPER"]);
    let error = read.expect_err("read beyond the limit").to_string();
    assert!(error.contains("read limit"), "{error}");
}

#[test]
fn a_provider_finds_its_default_home_in_its_own_home_directory() {
    let user = |path: &str| Some(std::ffi::OsString::from(path));
    let profile = || Some(PathBuf::from("C:\\Users\\token-user"));
    let absolute = if cfg!(windows) {
        "C:\\Users\\other"
    } else {
        "/home/other"
    };
    for provider in [Provider::Claude, Provider::Codex] {
        // Linux: HOME, else unknown (the password database is not read).
        assert_eq!(
            default_base(provider, false, user(absolute), || None),
            Some(PathBuf::from(absolute))
        );
        assert_eq!(default_base(provider, false, None, profile), None);
        assert_eq!(
            default_base(provider, false, user("relative"), profile),
            None
        );
    }
    // Windows: Claude Code follows USERPROFILE, else the profile folder.
    assert_eq!(
        default_base(Provider::Claude, true, user(absolute), profile),
        Some(PathBuf::from(absolute))
    );
    assert_eq!(
        default_base(Provider::Claude, true, None, profile),
        profile()
    );
    // Codex takes the profile folder whatever USERPROFILE says.
    assert_eq!(
        default_base(Provider::Codex, true, user(absolute), profile),
        profile()
    );
    assert_eq!(default_base(Provider::Codex, true, None, || None), None);
    // The default home is then in that directory, not in ttam's.
    let base = PathBuf::from(absolute);
    assert_eq!(
        crate::homes::process_home(Provider::Claude, None, None, Some(&base)),
        Some(base.join(".claude"))
    );
    assert_eq!(
        crate::homes::process_home(Provider::Claude, None, None, None),
        None
    );
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_process_home_that_does_not_exist_yet_is_read_again_until_it_does() {
    let tmp = tempfile::tempdir().unwrap();
    // A copy of this test binary under a Codex name, so the scan takes
    // it for Codex, with a home that does not exist yet.
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let exe = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    let home = tmp.path().join("later").join("codex-home");
    let spawn = || {
        std::process::Command::new(&exe)
            .args([
                "--exact",
                "platform::tests::sleeper_child",
                "--ignored",
                "--test-threads=1",
            ])
            .env("TTAM_TEST_SLEEPER", "1")
            .env("CODEX_HOME", &home)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    };
    // A process another test forks while the copy is written holds the
    // copy open for writing until its own exec, and Linux refuses to
    // run a file open for writing.
    let began = std::time::Instant::now();
    let mut child = loop {
        match spawn() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && began.elapsed() < std::time::Duration::from_secs(10) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            spawned => break spawned.unwrap(),
        }
    };
    let pid = child.id();
    let mut platform = Platform::new();
    let home_of = |platform: &mut Platform| {
        let began = std::time::Instant::now();
        loop {
            let found = platform
                .scan()
                .processes
                .into_iter()
                .find(|p| p.key.pid == pid)
                .and_then(|p| p.provider_home);
            if found.is_some() || began.elapsed() > std::time::Duration::from_secs(5) {
                return found;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    let before = home_of(&mut platform);
    // It appears, as a link to a directory elsewhere.
    let real = tmp.path().join("real");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::create_dir_all(home.parent().unwrap()).unwrap();
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&real, &home).is_ok();
    #[cfg(windows)]
    let linked = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&home)
        .arg(&real)
        .stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    let after = home_of(&mut platform);
    let _ = child.kill();
    let _ = child.wait();
    use crate::model::ProcessHome::{Resolved, Spelled};
    assert_eq!(before, Some(Spelled(home)));
    assert!(linked);
    assert_eq!(after, Some(Resolved(std::fs::canonicalize(&real).unwrap())));
}

/// TTAM's own usage query is told by the marker in its environment,
/// never by its name or command line, in whichever TTAM scans it: a
/// Claude Code with the same name and arguments and another value of
/// the variable is an
/// agent candidate.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_process_with_the_usage_query_marker_is_never_an_agent_candidate() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = tmp.path().join(if cfg!(windows) {
        "claude.exe"
    } else {
        "claude"
    });
    std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    let spawn = |marked: bool| {
        let mut command = std::process::Command::new(&exe);
        command
            .args([
                "--exact",
                "platform::tests::sleeper_child",
                "--ignored",
                "--test-threads=1",
            ])
            .env("TTAM_TEST_SLEEPER", "1")
            // Another value of the variable is not TTAM's mark.
            .env(
                USAGE_QUERY_VARIABLE,
                if marked { USAGE_QUERY_MARK } else { "0" },
            )
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // As above: Linux refuses to run a copy that a concurrently
        // forked process still holds open for writing.
        let began = std::time::Instant::now();
        loop {
            match command.spawn() {
                Err(error)
                    if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && began.elapsed() < std::time::Duration::from_secs(10) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                spawned => break spawned.unwrap(),
            }
        }
    };
    let mut query = spawn(true);
    let mut session = spawn(false);
    let (query_pid, session_pid) = (query.id(), session.id());
    let mut platform = Platform::new();
    let began = std::time::Instant::now();
    let scan = loop {
        let scan = platform.scan();
        let seen = |pid| {
            scan.processes
                .iter()
                .chain(&scan.usage_queries)
                .any(|p| p.key.pid == pid)
        };
        // A process whose environment is not readable yet is a
        // candidate until it is.
        let settled =
            seen(session_pid) && scan.usage_queries.iter().any(|p| p.key.pid == query_pid);
        if settled || began.elapsed() > std::time::Duration::from_secs(5) {
            break scan;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    // A later scan keeps what it read.
    let again = platform.scan();
    for child in [&mut query, &mut session] {
        let _ = child.kill();
        let _ = child.wait();
    }
    for scan in [scan, again] {
        let pids = |list: &[ProcessInfo]| -> Vec<u32> {
            list.iter()
                .map(|p| p.key.pid)
                .filter(|pid| [query_pid, session_pid].contains(pid))
                .collect()
        };
        assert_eq!(pids(&scan.usage_queries), [query_pid]);
        assert_eq!(pids(&scan.processes), [session_pid]);
    }
}

/// A reading of `cpu_ms` taken `after_ms` after `start`.
fn cpu_reading(start: Instant, cpu_ms: u64, after_ms: u64) -> Option<CpuReading> {
    Some(CpuReading {
        cpu_ms,
        at: start + Duration::from_millis(after_ms),
    })
}

#[test]
fn the_cpu_rate_is_the_cpu_time_used_over_the_wall_time_between_readings() {
    let start = Instant::now();
    let reading = |cpu_ms, after_ms| cpu_reading(start, cpu_ms, after_ms);
    let first = reading(10_000, 0);
    // 1.5 s of CPU time over 3 s is half a core; 6 s is two cores.
    assert_eq!(cpu_rate(first, reading(11_500, 3_000)).0, Some(50.0));
    assert_eq!(cpu_rate(first, reading(16_000, 3_000)).0, Some(200.0));
    assert_eq!(cpu_rate(first, reading(10_000, 3_000)).0, Some(0.0));
    let later = reading(11_500, 3_000);
    assert_eq!(cpu_rate(first, later).1, later);
}

#[test]
fn a_cpu_rate_without_two_good_readings_is_unknown() {
    let start = Instant::now();
    let reading = |cpu_ms, after_ms| cpu_reading(start, cpu_ms, after_ms);
    let first = reading(10_000, 0);
    assert_eq!(cpu_rate(None, first), (None, first));
    assert_eq!(cpu_rate(None, None), (None, None));
    // No wall time, or too little, keeps the earlier reading, so the
    // next rate covers the whole time since.
    for after_ms in [0, 50] {
        assert_eq!(cpu_rate(first, reading(10_100, after_ms)), (None, first));
    }
    let later = reading(10_000, 3_000);
    assert_eq!(cpu_rate(later, first), (None, later));
}

#[test]
fn a_bad_cpu_reading_is_neither_shown_nor_measured_from() {
    let start = Instant::now();
    let reading = |cpu_ms, after_ms| cpu_reading(start, cpu_ms, after_ms);
    // A lower counter: the good reading stays.
    for bad in [reading(0, 1_000), reading(59_999, 1_000)] {
        let (rate, kept) = cpu_rate(reading(60_000, 0), bad);
        assert_eq!(rate, None);
        // 100 ms of CPU time over the 2 s since the good reading.
        assert_eq!(cpu_rate(kept, reading(60_100, 2_000)).0, Some(5.0));
    }
    // A read that failed starts again: the next reading shows no rate,
    // however long the process went unread, and the one after it does.
    let (rate, kept) = cpu_rate(reading(60_000, 0), None);
    assert_eq!((rate, kept), (None, None));
    let (rate, kept) = cpu_rate(kept, reading(60_100, 3_600_000));
    assert_eq!(rate, None);
    assert_eq!(cpu_rate(kept, reading(60_200, 3_602_000)).0, Some(5.0));
}
