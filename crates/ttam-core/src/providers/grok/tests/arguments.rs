use super::*;

#[test]
fn the_arguments_tell_the_cli_from_the_acp_server_and_commands() {
    for (args, expected) in [
        (&["grok"][..], Mode::Cli),
        (&["grok", "-m", "grok-build"], Mode::Cli),
        (
            &["grok", "-p", "say hi", "--output-format", "json"],
            Mode::Cli,
        ),
        (&["grok", "--resume", SESSION], Mode::Cli),
        // The most recent session, one by its title, and options after either.
        (&["grok", "--resume"], Mode::Cli),
        (&["grok", "-r", "-m", "grok-build"], Mode::Cli),
        (&["grok", "-r", "tidy"], Mode::Cli),
        (&["grok", "-w", "feature", "fix the test"], Mode::Cli),
        (&["grok", "fix the test"], Mode::Cli),
        (&["grok", "Why", "does", "it", "fail"], Mode::Cli),
        (&["grok", "--agent", "reviewer"], Mode::Cli),
        (&["grok", "--mode", "plan"], Mode::Cli),
        (&["grok", "-w", "--", "tidy"], Mode::Cli),
        (
            &["grok", "--leader-socket", "/work/x", "agent", "stdio"],
            Mode::Acp,
        ),
        (
            &["grok", "--header", "Name: value", "agent", "stdio"],
            Mode::Acp,
        ),
        (
            &[
                "grok",
                "--append-system-prompt",
                "Be brief.",
                "agent",
                "stdio",
            ],
            Mode::Acp,
        ),
        // An option in neither list: text after it is a prompt or its value.
        (&["grok", "--always-approve", "fix the test"], Mode::Cli),
        (&["grok", "--always-approve", "agent", "stdio"], Mode::Acp),
        (
            &["grok", "--later", "Some value", "agent", "stdio"],
            Mode::Unclear,
        ),
        (&["grok", "--model=agent"], Mode::Cli),
        (&["grok", "agent", "stdio"], Mode::Acp),
        (
            &["grok.exe", "agent", "stdio", "--always-approve"],
            Mode::Acp,
        ),
        (&["grok", "--model", "x", "agent", "stdio"], Mode::Acp),
        // As T3 Code starts it.
        (
            &["grok.EXE", "agent", "--always-approve", "stdio"],
            Mode::Acp,
        ),
        (&["grok", "--cwd", "/work/project"], Mode::Cli),
        (
            &["grok", "--sandbox", "workspace", "--prompt-file", "fix"],
            Mode::Cli,
        ),
        (&["grok", "-p", "say", "hi"], Mode::Cli),
        (&["grok", "say", "-p", "hi"], Mode::Cli),
        (&["grok", "say", "--print", "hi"], Mode::Cli),
        (&["grok", "--cwd"], Mode::Unclear),
        (&["grok", "agent", "headless"], Mode::Unclear),
        (&["grok", "models"], Mode::Unclear),
        (&["grok", "-m"], Mode::Unclear),
    ] {
        assert_eq!(
            mode(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>()),
            expected,
            "{args:?}"
        );
    }
    assert_eq!(mode(&[]), Mode::Unknown);
}

#[test]
fn an_agent_executable_is_grok_s_only_in_its_own_bin_folder() {
    for (path, grok) in [
        ("/home/someone/.grok/bin/grok", true),
        ("/usr/local/bin/grok", true),
        (r"C:\Users\someone\.grok\bin\grok.exe", true),
        (r"C:\Users\someone\.grok\bin\agent.exe", true),
        ("/home/someone/.grok/bin/agent", true),
        // The Cursor CLI installs an `agent` too.
        ("/home/someone/.local/bin/agent", false),
        (
            r"C:\Users\someone\AppData\Local\cursor-agent\agent.exe",
            false,
        ),
        ("/home/someone/.grok/agent", false),
    ] {
        let path = PathBuf::from(path);
        assert_eq!(is_executable(&path), grok, "{path:?}");
        let process = ProcessInfo {
            executable: path.clone(),
            ..process(1, &["agent", "stdio"])
        };
        assert_eq!(
            crate::platform::provider_for_process(&process) == Some(Provider::Grok),
            grok,
            "{path:?}"
        );
    }
}

#[test]
fn an_acp_session_is_named_after_the_program_that_started_its_server() {
    let f = Fixture::new();
    f.session(SESSION, None, None);
    let server = ProcessInfo {
        launcher: Some("T3 Code (Beta).exe".into()),
        ..process(4200, &["grok", "agent", "stdio"])
    };
    let (result, _) = f.pass(
        &mut GrokCollector::new(),
        std::slice::from_ref(&server),
        &[(SESSION, server.key)],
    );
    let row = &result.agents[0];
    assert_eq!(row.surface.as_deref(), Some("t3-code"));
    let unknown = process(4300, &["grok", "agent", "stdio"]);
    let (result, _) = f.pass(
        &mut GrokCollector::new(),
        std::slice::from_ref(&unknown),
        &[(SESSION, unknown.key)],
    );
    assert_eq!(result.agents[0].surface.as_deref(), Some("acp"));
}
