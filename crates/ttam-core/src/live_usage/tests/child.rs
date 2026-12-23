//! The query of a provider's program: what it is sent, how it fails and how the
//! program is found.

use super::*;

#[test]
fn claude_query_sends_only_control_requests_and_lets_the_cli_exit() {
    let temp = TempDir::new().unwrap();
    let custom = home(temp.path(), "custom");
    let mut service = service(vec![custom.clone()], "claude-success");
    service.poll(1000, false, &[]);
    let row = settle(&mut service, 1000, &[]).remove(0);
    assert_eq!(row.provider, Provider::Claude);
    assert_eq!(row.home_id, custom.id(Provider::Claude));
    // The absent five-hour window stays unknown. It is not 0%.
    assert!(row.own(WindowKind::Session).is_none());
    let week = row.own(WindowKind::Weekly).unwrap();
    assert_eq!(
        (week.used_percent, week.window_minutes, week.resets_at_ms),
        (37.0, Some(10080), Some(2_000_000_000_500))
    );
    assert_eq!(row.plan.as_deref(), Some("Claude Max"));
    assert_eq!(
        row.status.extra_usage.as_deref(),
        Some("extra usage disabled")
    );
    // `limits` names the period; `model_scoped` adds what it lacks.
    let scoped: Vec<_> = row
        .scoped()
        .iter()
        .map(|w| (w.scope.as_deref(), w.kind, w.used_percent, w.window_minutes))
        .collect();
    assert_eq!(
        scoped,
        [
            (Some("Synthetic"), WindowKind::Weekly, 91.0, Some(10_080)),
            (Some("Second"), WindowKind::Weekly, 4.0, None)
        ]
    );
    assert_eq!(row.scoped()[0].resets_at_ms, Some(2_000_000_000_000));
    assert!(row.status.live && row.status.error.is_none() && row.observed_at_ms.is_some());
    // Live windows are read at the query time.
    assert!(
        row.windows
            .iter()
            .all(|w| Some(w.observed_at_ms) == row.observed_at_ms)
    );
    assert!(row.source.contains("Claude Code usage query"));
    assert!(!serde_json::to_string(&row).unwrap().contains("PRIVATE"));
    assert_eq!(
        fs::read_to_string(custom.path.join("synthetic-calls")).unwrap(),
        "initialize\nget_usage\n"
    );
    assert_eq!(
        fs::read_to_string(custom.path.join("synthetic-exit")).unwrap(),
        "clean"
    );
    // A custom home is selected explicitly. The default home is not, since
    // that would move Claude Code's account file.
    assert_eq!(
        PathBuf::from(fs::read_to_string(custom.path.join("synthetic-config-dir")).unwrap()),
        custom.path
    );
    let default = home(temp.path(), ".claude");
    let result = query(
        &default,
        &ClaudeConfigDir::Unset,
        &mock_launcher("claude-success"),
        HANG,
        &not_cancelled(),
        &mut || true,
    );
    assert!(matches!(result, Ok(Ok(_))), "{result:?}");
    assert_eq!(
        fs::read_to_string(default.path.join("synthetic-config-dir")).unwrap(),
        "unset"
    );
}

/// A variable under which Claude Code may use another sign-in, or keep
/// its sign-in or account file elsewhere, would make the query answer
/// for that sign-in, shown as the home's. Every other variable, such as
/// a proxy, still reaches it.
#[test]
fn a_claude_query_receives_no_variable_that_gives_claude_code_another_sign_in() {
    let temp = TempDir::new().unwrap();
    let custom = home(temp.path(), "custom");
    let mut launcher = mock_launcher("claude-success");
    let mut sent: Vec<&str> = SENTINELS.to_vec();
    // Elsewhere two cases of one name are two variables.
    if cfg!(unix) {
        sent.push("anthropic_api_key");
    }
    launcher.inherit = sent
        .iter()
        .map(|name| (name.into(), "synthetic".into()))
        .collect();
    let result = query(
        &custom,
        &ClaudeConfigDir::Set(custom.path.clone()),
        &launcher,
        HANG,
        &not_cancelled(),
        &mut || true,
    );
    assert!(matches!(result, Ok(Ok(_))), "{result:?}");
    let received = fs::read_to_string(custom.path.join("synthetic-received")).unwrap();
    let received: Vec<&str> = received.lines().collect();
    assert_eq!(received, ["TTAM_TEST_UNRELATED_PROXY"]);
}

#[test]
fn claude_failures_are_explicit_sanitized_and_never_wait_out_the_grace() {
    for (mode, expected) in [
        ("claude-rejected", "rejected the usage query"),
        ("claude-empty", "no valid usage windows"),
    ] {
        let temp = TempDir::new().unwrap();
        let mut service = service(vec![home(temp.path(), "first")], mode);
        service.poll(1000, false, &[]);
        let rows = settle(&mut service, 1000, &[]);
        let error = rows[0].status.error.as_deref().unwrap();
        assert!(error.contains(expected), "mode {mode}: {error}");
        assert!(!error.contains("PRIVATE"));
        assert!(rows[0].observed_at_ms.is_none() && rows[0].status.unavailable.is_none());
    }
    // A child that ignores its closed input is killed after the grace.
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "first");
    let started = Instant::now();
    let result = query(
        &home,
        &ClaudeConfigDir::Set(home.path.clone()),
        &mock_launcher("claude-lingers"),
        HANG,
        &not_cancelled(),
        &mut || true,
    );
    assert!(matches!(result, Ok(Ok(_))), "{result:?}");
    // It would linger far longer: cleanup ended it.
    assert!((CLAUDE_EXIT_GRACE..HANG).contains(&started.elapsed()));
    assert!(!home.path.join("synthetic-exit").exists());
}

#[test]
fn errors_timeout_and_output_limits_are_bounded_and_sanitized() {
    for (mode, expected) in [
        ("error", "code -32001"),
        ("timeout", "deadline"),
        ("huge", "line limit"),
        ("stderr", "read limit"),
        ("truncated", "closed"),
    ] {
        let temp = TempDir::new().unwrap();
        let mut service = service(vec![home(temp.path(), "first")], mode);
        // Only the timeout case needs a short deadline. The others must
        // finish before it, even on a loaded machine.
        if mode == "timeout" {
            service.timeout = Duration::from_millis(250);
        }
        service.poll(1000, false, &[]);
        let rows = settle(&mut service, 1000, &[]);
        let error = rows[0].status.error.as_deref().unwrap();
        assert!(error.contains(expected), "mode {mode}: {error}");
        assert!(!error.contains("PRIVATE"));
        assert!(rows[0].observed_at_ms.is_none());
    }
}

/// A home that goes after the pass saw it there starts no provider
/// program, though Claude Code would start in a directory of its own and
/// the missing sign-in reads as signed out: the attempt fails, and
/// nothing makes the home again.
#[test]
fn a_home_gone_after_the_pass_looked_at_it_starts_no_provider_program() {
    let temp = TempDir::new().unwrap();
    let home = home(temp.path(), "moved");
    let away = temp.path().join("away");
    let Live {
        mut service,
        mut sign_ins,
        ..
    } = service(vec![home.clone()], "claude-success");
    let mut looks = Looks::default();
    assert_eq!(looks.presence(&home.path), Presence::There);
    fs::rename(&home.path, &away).unwrap();
    let mut poll = |service: &mut LiveUsageService| {
        service
            .poll(
                &mut sign_ins,
                &mut looks,
                at(1000),
                Starts::All,
                Admission::Queued,
                &[],
                &Working::new(),
            )
            .remove(0)
    };
    poll(&mut service);
    service.settle();
    let row = poll(&mut service);
    assert_eq!(row.row.status.error.as_deref(), Some(HOME_NOT_THERE));
    assert!(!home.path.exists());
    assert!(!away.join("synthetic-calls").exists());
    service.shutdown();
}

#[cfg(windows)]
#[test]
fn npm_cmd_resolves_native_executable_without_a_shell() {
    let temp = TempDir::new().unwrap();
    let shim = temp.path().join("codex.cmd");
    fs::write(&shim, "DO NOT EXECUTE").unwrap();
    let binary = temp.path().join("node_modules/@openai/codex/node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc/bin/codex.exe");
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    fs::write(&binary, "synthetic, never executed").unwrap();
    let launcher = resolve_launcher(Executable::Codex, Some(&shim), None).unwrap();
    assert_eq!(launcher.program, fs::canonicalize(binary).unwrap());
    assert_eq!(
        launcher.args,
        ["app-server", "--listen", "stdio://"].map(OsString::from)
    );
}

#[cfg(windows)]
#[test]
fn claude_resolves_its_npm_native_binary_or_the_native_install_directory() {
    let temp = TempDir::new().unwrap();
    let shim = temp.path().join("claude.cmd");
    fs::write(&shim, "DO NOT EXECUTE").unwrap();
    assert!(resolve_launcher(Executable::Claude, Some(&shim), None).is_err());
    let binary = temp
        .path()
        .join("node_modules/@anthropic-ai/claude-code/bin/claude.exe");
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    fs::write(&binary, "synthetic, never executed").unwrap();
    let launcher = resolve_launcher(Executable::Claude, Some(&shim), None).unwrap();
    assert_eq!(launcher.program, fs::canonicalize(binary).unwrap());
    assert!(launcher.args.iter().all(|arg| arg != "--bare"));
    assert_eq!(launcher.args[0], "--print");
    let native = temp.path().join(".local/bin/claude.exe");
    fs::create_dir_all(native.parent().unwrap()).unwrap();
    fs::write(&native, "synthetic, never executed").unwrap();
    assert_eq!(
        resolve_candidate(Some(Executable::Claude), &native),
        fs::canonicalize(&native).ok()
    );
}
