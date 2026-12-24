use super::*;
use std::ffi::OsString;

#[test]
fn the_arguments_tell_the_cli_from_its_worker_its_acp_server_and_its_commands() {
    for (words, expected) in [
        (&[][..], Mode::Cli),
        (&["-p", "say hi"], Mode::Cli),
        (&["--model", "auto", "fix the failing test"], Mode::Cli),
        // The value of an option is no subcommand.
        (&["--model", "status"], Mode::Cli),
        (&["--resume", CHAT], Mode::Cli),
        (&["--resume", "--force"], Mode::Cli),
        (&["-w", "feature", "--print", "go on"], Mode::Cli),
        (&["--", "status"], Mode::Cli),
        (&["-w", "--", "status"], Mode::Cli),
        (&["agent", "fix it"], Mode::Cli),
        (&["ls"], Mode::Cli),
        (&["resume"], Mode::Cli),
        (&["worker-server"], Mode::Worker),
        (&["acp"], Mode::Acp),
        // A subcommand, or a one-word prompt.
        (&["status"], Mode::Unclear),
        (&["-p", "summarize"], Mode::Unclear),
        (&["about", "--format", "json"], Mode::Unclear),
        (&["--workspace=/work/x", "create-chat"], Mode::Unclear),
        // A value option without its value is not understood.
        (&["--model"], Mode::Unclear),
    ] {
        assert_eq!(mode(&args(words)), expected, "{words:?}");
    }
    // Windows gives no arguments for a process whose command line it
    // cannot read, and a list the scan cut may hide a subcommand.
    assert_eq!(mode(&[]), Mode::Unknown);
    let mut cut = args(&[]);
    cut.resize(crate::platform::MAX_ARGUMENTS, "--force".into());
    assert_eq!(mode(&cut), Mode::Unknown);
}

#[test]
fn a_node_runtime_is_the_cursor_cli_by_its_installed_script() {
    let classified = |executable: &str, script: &str| {
        let process = ProcessInfo {
            executable: executable.into(),
            args: vec!["node".into(), script.into()],
            ..process(1, &[])
        };
        crate::platform::provider_for_process(&process)
    };
    for (executable, script) in [
        (
            r"C:\Users\someone\AppData\Local\cursor-agent\versions\2026.11.22-e9042b2\node.exe",
            r"C:\Users\someone\AppData\Local\cursor-agent\versions\2026.11.22-e9042b2\index.js",
        ),
        (
            "/home/someone/.local/share/cursor-agent/versions/2026.11.19-f005e9d/node",
            "/home/someone/.local/share/cursor-agent/versions/2026.11.19-f005e9d/index.js",
        ),
        (
            "/usr/bin/node",
            "/opt/cursor-agent/versions/2026.11.22-08-40-04-e9042b2/index.js",
        ),
    ] {
        assert_eq!(
            classified(executable, script),
            Some(Provider::Cursor),
            "{script}"
        );
    }
    for script in [
        "/opt/cursor-agent/versions/latest/index.js",
        "/opt/cursor-agent/index.js",
        "/opt/cursor-agent/versions/2026.11.22-e9042b2/pdf-worker.js",
        "/opt/other-agent/versions/2026.11.22-e9042b2/index.js",
        "/opt/cursor-agent/versions/2026.11.22-e9042b2x/index.js",
    ] {
        assert_eq!(classified("/usr/bin/node", script), None, "{script}");
    }
}

#[test]
fn only_the_cli_with_a_chat_counts_as_the_agent_s_own_process() {
    use crate::model::ProcessRole;
    for (words, label, role) in [
        (&[][..], "Cursor CLI", ProcessRole::Cli(Provider::Cursor)),
        (
            &["worker-server"],
            "Cursor worker server",
            ProcessRole::Host,
        ),
        (&["acp"], "Cursor ACP server", ProcessRole::Host),
        (&["status"], "Cursor CLI or command", ProcessRole::Unknown),
    ] {
        let owner = crate::platform::owner_process(&process(1, words));
        assert_eq!(
            (owner.label.as_str(), owner.role),
            (label, role),
            "{words:?}"
        );
    }
    let unread = ProcessInfo {
        args: vec![],
        ..process(1, &[])
    };
    // Its script is not known either, so it is no Cursor process.
    assert_eq!(crate::platform::provider_for_process(&unread), None);
}

#[test]
fn the_config_directory_follows_the_cli_s_variables() {
    let os = |s: &str| OsString::from(s);
    assert_eq!(config_dir(None, None), None);
    assert_eq!(config_dir(Some(&os("")), Some(&os(""))), None);
    assert_eq!(
        config_dir(Some(&os("/srv/cursor")), Some(&os("/x"))),
        Some(os("/srv/cursor"))
    );
    assert_eq!(
        config_dir(None, Some(&os("/home/someone/.config"))),
        Some(
            Path::new("/home/someone/.config")
                .join("cursor")
                .into_os_string()
        )
    );
}
