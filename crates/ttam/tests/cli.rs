use std::process::Command;

use ttam_core::wire::schema_check;

/// `ttam` isolated in `tmp`.
fn ttam(tmp: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ttam"));
    ttam_core::test_support::isolated(&mut command, tmp);
    command
}

/// `ttam` with `args`, isolated in a folder of its own.
fn run(args: &[&str]) -> std::process::Output {
    let tmp = tempfile::tempdir().unwrap();
    ttam(tmp.path()).args(args).output().unwrap()
}
#[test]
fn demo_json_is_a_versioned_snapshot_without_live_data() {
    let output = run(&["--demo", "--json"]);
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema_version"], ttam_core::wire::SCHEMA_VERSION);
    assert_eq!(value["host"], "demo-host");
    let schemas = schema_check::Schemas::load();
    schemas.assert_valid(schema_check::SNAPSHOT, None, &value);
    let mut unsafe_found = Vec::new();
    schema_check::unsafe_integers(&value, "$", &mut unsafe_found);
    assert!(unsafe_found.is_empty(), "{unsafe_found:?}");
    let agents = value["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 17);
    let actions = |id: &str| &agents.iter().find(|row| row["row_id"] == id).unwrap()["actions"];
    for id in ["claude-ttam-ui", "codex-personal-garden", "agy-uploader"] {
        assert_eq!(actions(id), &serde_json::json!(["end"]), "{id}");
    }
    for id in [
        "claude-ttam-ui-explore",
        "codex-work-api",
        "codex-work-api-explorer",
        "agy-atlas",
        "agy-atlas-reviewer",
    ] {
        assert_eq!(actions(id), &serde_json::json!([]), "{id}");
    }
    assert_eq!(value["homes"].as_array().unwrap().len(), 4);
    assert!(agents.iter().all(|a| a["owner"]["started"].is_string()));
    assert!(
        agents
            .iter()
            .filter(|a| a["liveness"] == "confirmed")
            .count()
            > 0
    );
    assert!(agents.iter().any(|a| a["liveness"] == "reported"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains('\u{1b}'));
}
/// `doctor --json` prints the snapshot, as `--json` does, for either order.
#[test]
fn demo_doctor_json_is_the_snapshot() {
    for args in [
        &["--demo", "doctor", "--json"][..],
        &["--demo", "--json", "doctor"],
    ] {
        let output = run(args);
        assert!(output.status.success(), "{args:?}");
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            value["schema_version"],
            ttam_core::wire::SCHEMA_VERSION,
            "{args:?}"
        );
        schema_check::Schemas::load().assert_valid(schema_check::SNAPSHOT, None, &value);
    }
}
#[test]
fn demo_plain_has_honest_unknown_context_and_brand() {
    let output = run(&["--demo", "--once"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("TTAM"));
    assert!(text.contains("reported"));
    assert!(!text.contains('\u{1b}'));
}
/// An interval the arguments do not allow is an argument error, exit code 2,
/// in every mode that takes one, whether it is no number or out of range.
#[test]
fn an_interval_out_of_range_or_not_a_number_is_an_argument_error() {
    let tmp = tempfile::tempdir().unwrap();
    for args in [
        &["stream", "--interval", "0"][..],
        &["stream", "--interval", "oops"],
        &["stream", "--interval", "60.5"],
        &["--once", "--interval", "0.1"],
        &["--json", "--interval", "inf"],
        &["--demo", "--once", "--interval", "NaN"],
        &["-i", "0", "usage", "--cached"],
        &["explain", "--interval=-1"],
    ] {
        let output = isolated(tmp.path(), args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("--interval"), "{args:?}: {stderr}");
    }
}

#[test]
fn missing_explicit_config_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let result = run(&[
        "--once",
        "--config",
        tmp.path().join("missing.toml").to_str().unwrap(),
    ]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("configuration"));
}
#[test]
fn kill_is_the_one_documented_control() {
    let output = run(&["--help"]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("The one agent control is ending a session's process"));
    assert!(!text.contains("No agent controls"));
    let help = run(&["kill", "--help"]);
    assert!(help.status.success());
    let text = String::from_utf8(help.stdout).unwrap();
    for needle in [
        "--force",
        "--yes",
        "Kill? [y/N]",
        "Windows has",
        "creation time",
    ] {
        assert!(text.contains(needle), "{needle}\n{text}");
    }
}

/// A synthetic configuration with empty homes in `tmp`, to run isolated in
/// it. Tests that pass `--yes` use only IDs that could not name a session
/// even if one were seen: a PID of a child the test spawned (a number is
/// only ever a PID) or a word that is not a hex prefix.
fn empty_homes(tmp: &std::path::Path) -> Vec<String> {
    let config = tmp.join("config.toml");
    std::fs::write(&config, "").unwrap();
    std::fs::create_dir_all(tmp.join("claude")).unwrap();
    std::fs::create_dir_all(tmp.join("codex")).unwrap();
    vec![
        "--config".into(),
        config.to_str().unwrap().into(),
        "--home".into(),
        format!("claude:synthetic={}", tmp.join("claude").display()),
        "--home".into(),
        format!("codex:synthetic={}", tmp.join("codex").display()),
    ]
}

#[test]
fn kill_refuses_without_a_terminal_or_with_demo_data_before_collecting() {
    // `output()` gives the child no terminal on stdin.
    let tmp = tempfile::tempdir().unwrap();
    let mut args = empty_homes(tmp.path());
    args.extend(["kill".into(), "no-such-agent".into()]);
    let output = ttam(tmp.path()).args(&args).output().unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("not a terminal") && error.contains("--yes"),
        "{error}"
    );
    assert!(error.contains("Nothing was killed"));
    for args in [
        &["--demo", "kill", "claude-ttam-ui"][..],
        &["--demo", "kill", "claude-ttam-ui", "--yes"][..],
    ] {
        let output = run(args);
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("--demo") && error.contains("Nothing was killed"),
            "{error}"
        );
    }
    // Synthetic homes and an ID that is neither a PID nor a hex prefix, so
    // even a regressed guard could not resolve a real session.
    let mut args = empty_homes(tmp.path());
    args.extend(["--json", "kill", "no-such-agent", "--yes"].map(String::from));
    let output = ttam(tmp.path()).args(&args).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no output mode"));
}

#[test]
fn kill_refuses_a_pid_that_is_not_a_detected_agent() {
    // A harmless sleeper this test starts itself. A number resolves only to
    // rows owned by that PID, and the sleeper is not an agent, so kill must
    // refuse it. Nothing else can be addressed by this ID.
    let mut sleeper = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "sleeper_child", "--ignored", "--test-threads=1"])
        .env("TTAM_TEST_SLEEPER", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = sleeper.id().to_string();
    let tmp = tempfile::tempdir().unwrap();
    let mut args = empty_homes(tmp.path());
    args.extend(["kill".into(), pid.clone(), "--yes".into()]);
    let output = ttam(tmp.path()).args(&args).output().unwrap();
    let running = sleeper.try_wait().unwrap().is_none();
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains(&format!(
            "pid {pid} is not a detected {} agent",
            ttam_core::providers::joined(|spec| spec.product, "or")
        )),
        "{error}"
    );
    assert!(running, "the refused sleeper must still run");
}

// Re-executed only by the test above. Not a real test.
#[test]
#[ignore = "synthetic child process for the kill refusal test"]
fn sleeper_child() {
    if std::env::var_os("TTAM_TEST_SLEEPER").is_some() {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}
#[test]
fn explain_is_documented_passive_and_refuses_demo_data() {
    let help = run(&["explain", "--help"]);
    assert!(help.status.success());
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(text.contains("shown, rejected or unknown"));
    assert!(text.contains("Passive"));
    let demo = run(&["--demo", "explain"]);
    assert!(!demo.status.success());
    assert!(String::from_utf8_lossy(&demo.stderr).contains("explain needs live observation"));
}

/// `ttam` with `args` and a synthetic configuration, isolated in `tmp`.
fn isolated(tmp: &std::path::Path, args: &[&str]) -> std::process::Output {
    let config = tmp.join("config.toml");
    if !config.exists() {
        std::fs::write(&config, "").unwrap();
    }
    ttam(tmp)
        .arg("--config")
        .arg(&config)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn usage_prints_a_block_per_account_and_a_versioned_report() {
    let output = run(&["--demo", "usage"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    let blocks: Vec<&str> = text.split("\n\n").collect();
    assert_eq!(blocks.len(), 4, "{text}");
    assert!(blocks[0].starts_with("Claude Code  Max 20x\nstatus    ● live\n5h        6.0% used, "));
    assert!(blocks[2].contains("✗ weekly limit"), "{text}");
    assert!(!text.contains('\u{1b}'));
    // Flags work before and after the subcommand.
    for args in [
        &["--demo", "--json", "usage"][..],
        &["usage", "--demo", "--json"],
    ] {
        let output = run(args);
        assert!(output.status.success());
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        schema_check::Schemas::load().assert_valid(schema_check::USAGE, None, &value);
        let accounts = value["account_usage"].as_array().unwrap();
        assert_eq!(accounts.len(), 4);
        // The report has no sessions that a session's part could name.
        assert!(accounts.iter().all(|account| account["output"].is_null()));
        assert_eq!(value["homes"].as_array().unwrap().len(), 4);
    }
}

#[test]
fn usage_queries_live_by_default_and_cached_starts_no_query() {
    let tmp = tempfile::tempdir().unwrap();
    let codex = tmp.path().join("codex-synthetic");
    std::fs::create_dir_all(&codex).unwrap();
    // Missing executables: a live query reports them, a passive read does not
    // try. Either way no provider process can start.
    let missing = tmp.path().join("missing-codex");
    let home = format!("codex:synthetic={}", codex.display());
    let codex_binary = format!("codex={}", missing.display());
    let claude_binary = format!("claude={}", missing.display());
    let usage = |extra: &[&str]| {
        let mut args = vec![
            "--home",
            home.as_str(),
            "--binary",
            codex_binary.as_str(),
            "--binary",
            claude_binary.as_str(),
            "--json",
            "usage",
        ];
        args.extend(extra);
        let output = isolated(tmp.path(), &args);
        // No reading for the synthetic home: exit code 3, and still a report.
        assert_eq!(output.status.code(), Some(3), "{extra:?}");
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        schema_check::Schemas::load().assert_valid(schema_check::USAGE, None, &value);
        let home_id = value["homes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["label"] == "synthetic")
            .expect("the configured home is listed")["id"]
            .clone();
        let account = value["account_usage"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["home_id"] == home_id)
            .expect("the configured home has an account entry")
            .clone();
        assert!(account["observed_at_ms"].is_null());
        account["status"]["error"].clone()
    };
    assert!(usage(&[]).is_string(), "a live query was attempted");
    assert!(usage(&["--cached"]).is_null());
    assert!(usage(&["--no-live-usage"]).is_null());
    std::fs::write(tmp.path().join("config.toml"), "[usage]\nlive = false\n").unwrap();
    assert!(usage(&[]).is_null(), "[usage] live = false is respected");
    std::fs::write(tmp.path().join("config.toml"), "[codex]\nusage = false\n").unwrap();
    assert!(usage(&[]).is_null(), "[codex] usage = false is respected");
    assert!(
        usage(&["--live-usage"]).is_null(),
        "--live-usage does not override a provider switched off"
    );
    std::fs::write(tmp.path().join("config.toml"), "").unwrap();

    let text = isolated(tmp.path(), &["--home", home.as_str(), "usage", "--cached"]);
    assert_eq!(text.status.code(), Some(3));
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(
        text.contains("synthetic  —\nstatus    — not read\n"),
        "{text}"
    );

    for (args, error) in [
        (&["usage", "--cached", "--live-usage"][..], "--cached"),
        (&["usage", "--once"], "--once"),
    ] {
        let output = isolated(tmp.path(), args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains(error));
    }
    let help = run(&["usage", "--help"]);
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(
        help.contains("--cached") && help.contains("Exits with 3"),
        "{help}"
    );
    // How each provider is asked, and which keep no cache, follow the list.
    let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
    let named = |keep: fn(ttam_core::model::Provider) -> bool| {
        ttam_core::providers::joined_where(keep, |spec| spec.label, "and")
    };
    let by_executable =
        named(|p| p.spec().executable.is_some() && p != ttam_core::model::Provider::Claude);
    let asked_itself = named(|p| p.spec().executable.is_none());
    let uncached = named(|p| !ttam_core::account_usage::reads_passively(p));
    for sentence in [
        "Claude accounts are queried live by Claude's usage service with the saved sign-in".into(),
        format!("{by_executable} accounts are queried by the provider's own executable"),
        format!("{asked_itself} accounts are queried by one request to"),
        format!("{uncached} keep no cache"),
    ] {
        assert!(
            flat.contains(&sentence),
            "{sentence}
{help}"
        );
    }
}

#[test]
fn options_before_and_after_the_subcommand_count_as_one_command_line() {
    let tmp = tempfile::tempdir().unwrap();
    let claude = format!("claude:before={}", tmp.path().join("a").display());
    let codex = format!("codex:after={}", tmp.path().join("b").display());
    let output = isolated(
        tmp.path(),
        &[
            "--home", &claude, "usage", "--cached", "--json", "--home", &codex,
        ],
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let labels: Vec<&str> = value["homes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["label"].as_str())
        .collect();
    assert!(
        labels.contains(&"before") && labels.contains(&"after"),
        "{labels:?}"
    );
    for (args, error) in [
        (
            &[
                "--binary",
                "codex=/opt/a",
                "usage",
                "--cached",
                "--binary",
                "codex=/opt/b",
            ][..],
            "--binary names codex more than once",
        ),
        (
            &["-i", "2", "usage", "--cached", "-i", "3"],
            "'--interval <INTERVAL>' cannot be used multiple times",
        ),
        (
            &["--live-usage", "usage", "--no-live-usage"],
            "'--live-usage' cannot be used with '--no-live-usage'",
        ),
        (
            &["--once", "explain", "--json"],
            "'--json' cannot be used with '--once'",
        ),
    ] {
        let output = isolated(tmp.path(), args);
        assert!(!output.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(error), "{args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn provider_options_name_the_provider_and_an_unknown_key_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    for (args, error) in [
        (
            vec!["--home", "nope:work=/srv/x"],
            "unknown provider \"nope\" in --home",
        ),
        (
            vec!["--binary", "nope=/opt/x"],
            "unknown provider \"nope\" in --binary",
        ),
        (vec!["--home", "work=/srv/x"], "use --home ID:LABEL=PATH"),
        (vec!["--binary", "/opt/x"], "use --binary ID=PATH"),
        (
            vec!["--binary", "codex=/opt/a", "--binary", "codex=/opt/b"],
            "--binary names codex more than once",
        ),
    ] {
        let mut args = args;
        args.extend(["--json", "usage", "--cached"]);
        let output = isolated(tmp.path(), &args);
        assert!(!output.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(error), "{args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
    // An unknown key in the file is refused by name.
    std::fs::write(
        tmp.path().join("config.toml"),
        "[usage]\nclaude_binary = '/opt/claude'\n",
    )
    .unwrap();
    let output = isolated(tmp.path(), &["--json", "usage", "--cached"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown field `claude_binary`"), "{stderr}");
    std::fs::write(tmp.path().join("config.toml"), "").unwrap();
    // A home given on the command line is listed under its provider.
    let probe = format!("claude:probe={}", tmp.path().join("synthetic").display());
    let output = isolated(
        tmp.path(),
        &["--home", &probe, "--json", "usage", "--cached"],
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let homes = value["homes"].as_array().unwrap();
    assert!(
        homes
            .iter()
            .any(|h| h["provider"] == "claude" && h["label"] == "probe" && h["present"] == false),
        "{homes:?}"
    );
}

/// Raw mode leaves Ctrl+Break to Windows, which ends a program that does not
/// handle it. The view runs in a console without a window, which a child of
/// this test has to itself, and it alone gets the key.
#[cfg(windows)]
#[test]
fn ctrl_break_ends_the_view_and_gives_the_terminal_back() {
    use std::fs::File;
    use std::os::windows::{io::AsRawHandle, process::CommandExt};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent, GetConsoleMode, GetConsoleProcessList,
        GetConsoleScreenBufferInfo, GetConsoleTitleW,
    };
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};

    const OWN_CONSOLE: &str = "TTAM_TEST_OWN_CONSOLE";
    // SAFETY: the list has room for the one entry it is said to have.
    let sharing = unsafe { GetConsoleProcessList(&mut 0, 1) };
    if sharing != 1 {
        assert!(
            std::env::var_os(OWN_CONSOLE).is_none(),
            "{sharing} processes in what should be the test's own console"
        );
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ctrl_break_ends_the_view_and_gives_the_terminal_back",
            ])
            .env(OWN_CONSOLE, "1")
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && said.contains("1 passed"),
            "{said}"
        );
        return;
    }

    let console = |name: &str| File::options().read(true).write(true).open(name).unwrap();
    // The input mode, which raw mode changes, the height of the screen
    // buffer, which the alternate screen changes, and the title.
    let state = || {
        let (keys, screen) = (console("CONIN$"), console("CONOUT$"));
        let (mut mode, mut buffer) = Default::default();
        let mut title = [0; 1024];
        // SAFETY: the handles are open, and all three are writable.
        let read = unsafe {
            GetConsoleMode(keys.as_raw_handle(), &mut mode) != 0
                && GetConsoleScreenBufferInfo(screen.as_raw_handle(), &mut buffer) != 0
                && GetConsoleTitleW(title.as_mut_ptr(), title.len() as u32) != 0
        };
        assert!(read, "{}", std::io::Error::last_os_error());
        let end = title.iter().position(|&unit| unit == 0).unwrap();
        let title = String::from_utf16_lossy(&title[..end]);
        (mode, buffer.dwSize.Y, title)
    };
    let before = state();
    let tmp = tempfile::tempdir().unwrap();
    let mut view = ttam(tmp.path())
        .arg("--demo")
        .stdin(console("CONIN$"))
        .stdout(console("CONOUT$"))
        .creation_flags(CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    // The title comes after raw mode and the alternate screen. The height says
    // nothing here: a console's buffer can be as high as its window.
    let drawn = |(mode, _, title): &(u32, i16, String)| *mode != before.0 && *title != before.2;
    while !drawn(&state()) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    let during = state();
    // SAFETY: the event reaches the view's own process group only.
    let pressed = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, view.id()) };
    let ended = loop {
        match view.try_wait().unwrap() {
            None if Instant::now() < until => std::thread::sleep(Duration::from_millis(10)),
            None => {
                view.kill().unwrap();
                break None;
            }
            ended => break ended,
        }
    };
    assert!(drawn(&during), "before {before:?}, during {during:?}");
    assert_ne!(pressed, 0, "the key was not sent");
    assert!(ended.is_some_and(|status| status.success()), "{ended:?}");
    assert_eq!(state(), before);
}
