use super::super::tests::{CODEX_KEY, codex_kill_check, process};
use super::*;

#[test]
fn kill_counts_only_plain_codex_cli_modes_as_the_cli() {
    for args in [
        &["codex"][..],
        &["codex", "exec", "fix the tests"],
        &["codex", "-m", "synthetic-model", "resume", "--last"],
        &["codex", "e", "task"],
        &["codex", "fork"],
        &["codex", "Fix the failing test"],
        &["codex", "./notes.md"],
        &["codex", "--enable", "some-feature", "Fix the failing test"],
        &["codex", "--remote", "ws://127.0.0.1:1", "resume", "--last"],
    ] {
        assert_eq!(
            owner_process(&process("codex", args)),
            OwnerProcess::cli(Provider::Codex),
            "{args:?}"
        );
    }
    for args in [
        &["codex", "mcp-server"][..],
        &["codex", "proto"],
        &["codex", "-c", "x=1", "some-future-host"],
        &["codex", "--enable", "shell_snapshot", "mcp-server"],
    ] {
        assert_eq!(
            owner_process(&process("codex", args)),
            OwnerProcess::host("Codex process in a server or tool mode"),
            "{args:?}"
        );
    }
    for args in [
        &["codex", "app-server"][..],
        &["codex", "--yolo", "app-server"],
        &["codex", "--enable", "shell_snapshot", "app-server"],
    ] {
        assert_eq!(
            owner_process(&process("codex", args)),
            OwnerProcess::host("Codex app server"),
            "{args:?}"
        );
    }
    let claude = process("claude", &["claude"]);
    assert_eq!(owner_process(&claude), OwnerProcess::cli(Provider::Claude));
}

#[test]
fn recognizes_native_clis_and_infrastructure_only_as_candidates() {
    let cli = process("/usr/bin/codex", &["codex", "app-server"]);
    assert_eq!(provider_for_process(&cli), Some(Provider::Codex));
    assert_eq!(process_label(&cli), "Codex app server");
    assert_eq!(
        process_label(&process("codex", &["codex", "exec", "app-server"])),
        "Codex CLI"
    );
    assert_eq!(
        process_label(&process(
            "codex",
            &["codex", "-C", "/project", "exec-server"]
        )),
        "Codex exec server"
    );
    let helper = process("C:\\tools\\code-mode-host.exe", &["code-mode-host.exe"]);
    assert_eq!(provider_for_process(&helper), Some(Provider::Codex));
    assert_eq!(process_label(&helper), "Codex code mode host");
    assert_eq!(
        provider_for_process(&process("/home/test/.local/bin/claude", &["claude"])),
        Some(Provider::Claude)
    );
    assert_eq!(
        provider_for_process(&process(
            "/home/test/.local/share/claude/versions/2.1.322",
            &["claude"]
        )),
        Some(Provider::Claude)
    );
    assert_eq!(
        provider_for_process(&process(
            "/home/test/.local/share/claude/versions/unrelated",
            &["claude"]
        )),
        None
    );
    assert_eq!(
        provider_for_process(&process("/usr/bin/my-codex-wrapper", &["codex"])),
        None
    );
}

#[test]
fn prefilter_keeps_supported_runtimes_and_truncated_infrastructure_names() {
    for name in [
        "codex",
        "CODEX.EXE",
        "claude",
        "Claude.exe",
        "node",
        "node.exe",
        "nodejs",
        "bun.exe",
        "codex-app-server",
        "codex-app-serve",
        "codex-exec-server.exe",
        "codex-exec-serv",
        "code-mode-host",
        "code-mode-host.exe",
        "2.1.322",
        "2.1.322.exe",
    ] {
        assert!(
            plausible_provider_name(name),
            "missed supported candidate {name}"
        );
    }
}

#[test]
fn prefilter_excludes_unrelated_protected_processes_and_substring_matches() {
    for name in [
        "System",
        "Registry",
        "smss.exe",
        "csrss.exe",
        "svchost.exe",
        "lsass.exe",
        "MsMpEng.exe",
        "chrome.exe",
        "python",
        "powershell.exe",
        "my-codex-wrapper",
        "claude-backup",
        "node-helper.exe",
        "release-2.1.322",
        "2..322",
        "2.1.beta",
        "2.1",
    ] {
        assert!(
            !plausible_provider_name(name),
            "unexpected candidate {name}"
        );
    }
}

#[test]
fn t3_code_processes_are_read_and_never_a_provider() {
    for name in [
        "T3 Code (Beta).exe",
        "T3 Code.exe",
        "t3code",
        "t3-code",
        "T3 Code",
    ] {
        assert!(t3_code_name(name), "{name}");
    }
    for name in ["t3", "T3 Codex.exe", "my-t3code-helper", "code.exe"] {
        assert!(!t3_code_name(name), "{name}");
    }
    let server = process(
        "C:/Programs/T3 Code/T3 Code (Beta).exe",
        &["T3 Code (Beta).exe"],
    );
    assert!(is_t3_code(&server));
    assert_eq!(provider_for_process(&server), None);
}

#[test]
fn prefilter_never_establishes_provider_or_session_identity() {
    // Version-named and runtime processes require a second, stricter
    // executable/script classification before any ownership discovery.
    for (name, executable, args) in [
        ("2.1.322", "/unrelated/versions/2.1.322", vec!["2.1.322"]),
        ("node", "/usr/bin/node", vec!["node", "unrelated.js"]),
        (
            "Claude.exe",
            "C:/Users/test/AppData/Local/AnthropicClaude/claude.exe",
            vec!["claude"],
        ),
    ] {
        assert!(plausible_provider_name(name));
        assert_eq!(provider_for_process(&process(executable, &args)), None);
    }
}

#[test]
fn excludes_electron_desktop_and_arbitrary_provider_arguments() {
    for executable in [
        "C:\\Users\\test\\AppData\\Local\\AnthropicClaude\\claude.exe",
        "C:\\Users\\test\\AppData\\Local\\Programs\\Claude\\claude.exe",
        "/Applications/Claude.app/Contents/MacOS/Claude",
    ] {
        assert_eq!(
            provider_for_process(&process(executable, &["claude"])),
            None
        );
    }
    assert_eq!(
        provider_for_process(&process("claude.exe", &["claude", "--type=renderer"])),
        None
    );
    assert_eq!(
        provider_for_process(&process("python", &["python", "codex", "app-server"])),
        None
    );
    assert_eq!(
        provider_for_process(&process(
            "node",
            &["node", "unrelated.js", "/x/@openai/codex/bin/codex.js"]
        )),
        None
    );
    assert_eq!(
        provider_for_process(&process(
            "node",
            &["node", "-e", "/x/@openai/codex/bin/codex.js"]
        )),
        None
    );
}

#[test]
fn recognizes_only_known_node_provider_entrypoints() {
    assert_eq!(
        provider_for_process(&process(
            "node",
            &["node", "/x/@openai/codex/bin/codex.js", "app-server"]
        )),
        Some(Provider::Codex)
    );
    assert_eq!(
        provider_for_process(&process(
            "node.exe",
            &[
                "node",
                "--require",
                "loader.js",
                "C:\\x\\@anthropic-ai\\claude-code\\cli.js"
            ]
        )),
        Some(Provider::Claude)
    );
    assert_eq!(
        provider_for_process(&process(
            "electron",
            &["electron", "/x/@anthropic-ai/claude-code/cli.js"]
        )),
        None
    );
}

#[test]
fn renamed_self_updated_windows_cli_stays_a_claude_candidate() {
    // Kernel image name after Claude Code's self-update rename (synthetic
    // values in the observed shape); the loader path keeps claude.exe.
    assert!(plausible_provider_name("claude.exe.old.1794000000000.4242"));
    assert!(plausible_provider_name("CLAUDE.EXE.OLD.1794000000000.4242"));
    for name in [
        "claude.exe.old",
        "claude.exe.old.1794000000000",
        "claude.exe.old.17940x.4242",
        "claude.exe.old.1.2.3",
        "claude.exe.bak.1794000000000.4242",
    ] {
        assert!(!plausible_provider_name(name), "{name}");
    }
    let loader = process("C:\\Users\\test\\.local\\bin\\claude.EXE", &["claude"]);
    assert_eq!(provider_for_process(&loader), Some(Provider::Claude));
    let renamed = process(
        "C:\\Users\\test\\.local\\bin\\claude.exe.old.1794000000000.4242",
        &["claude"],
    );
    assert_eq!(provider_for_process(&renamed), Some(Provider::Claude));
    let desktop = process(
        "C:\\Users\\test\\AppData\\Local\\AnthropicClaude\\claude.exe.old.1.2",
        &["claude"],
    );
    assert_eq!(provider_for_process(&desktop), None);
    assert!(rejected_candidate(&desktop).is_some());
    assert!(rejected_candidate(&renamed).is_none());
}

fn check_codex_args(args: &[&str]) -> Result<crate::kill::Target, crate::kill::Refusal> {
    let words = args.iter().map(std::ffi::OsString::from).collect();
    codex_kill_check(CODEX_KEY, Ok((CODEX_KEY.started, words))).1
}

#[test]
fn a_codex_flag_cannot_consume_the_command_that_follows_it() {
    for flag in [
        "--yolo",
        "--dangerously-bypass-approvals-and-sandbox",
        "--no-alt-screen",
        "--search",
        "--oss",
        "--worktree",
        "--not-so-yolo",
    ] {
        let args = ["codex", flag, "exec", "--color", "never", "fix the tests"];
        assert!(check_codex_args(&args).is_ok(), "{args:?}");
    }
    for args in [
        &["codex", "--yolo", "exec", "fix"][..],
        &[
            "codex",
            "--yolo",
            "exec",
            "--color",
            "auto",
            "--json",
            "fix the tests",
        ],
        &["codex", "--yolo", "exec", "-o", "out", "fix the tests"],
        &["codex", "--yolo", "resume", "--last", "continue"],
        &["codex", "--yolo", "fork", "--last", "continue"],
        &["codex", "-mexample", "exec", "app-server"],
    ] {
        assert!(check_codex_args(args).is_ok(), "{args:?}");
    }
}

#[test]
fn image_arguments_can_include_the_name_of_a_codex_command() {
    for option in ["--image", "-i", "--new-option"] {
        let args = ["codex", option, "one.png", "exec", "--yolo", "app-server"];
        assert!(check_codex_args(&args).is_err(), "{args:?}");
        let args = [
            "codex",
            option,
            "a.png",
            "b.png",
            "e",
            "-m",
            "m",
            "app-server",
        ];
        assert!(check_codex_args(&args).is_err(), "{args:?}");
        // An intervening flag ends the list. This time app-server is the prompt.
        let args = [
            "codex",
            option,
            "a.png",
            "b.png",
            "--search",
            "exec",
            "app-server",
        ];
        assert!(check_codex_args(&args).is_ok(), "{args:?}");
    }
}

#[test]
fn a_possible_codex_option_value_cannot_certify_a_cli_process() {
    for word in ["exec", "e", "resume", "fork"] {
        for server in ["app-server", "mcp-server", "some-future-host"] {
            let result = check_codex_args(&["codex", "--new-option", word, server]);
            assert!(
                matches!(result, Err(crate::kill::Refusal::Unverified(..))),
                "{word} before {server}: {result:?}"
            );
        }
    }
    assert!(check_codex_args(&["codex", "-z", "exec", "--profile", "work", "app-server"]).is_err());
    assert!(check_codex_args(&["codex", "--opt", "e", "--another", "fork", "daemon"]).is_err());
    assert!(check_codex_args(&["codex", "--opt", "exec", "--yolo", "app-server"]).is_err());
    // A prompt can itself be the name of a server.
    for args in [
        &["codex", "exec", "app-server"][..],
        &["codex", "--profile", "exec", "resume", "app-server"],
        &["codex", "--new-option=value", "exec", "app-server"],
        &["codex", "--image=one.png", "exec", "app-server"],
        &["codex", "--new-flag", "exec", "fix the tests"],
        &["codex", "--new-flag", "exec", "--", "app-server"],
    ] {
        assert!(check_codex_args(args).is_ok(), "{args:?}");
    }
}

#[test]
fn an_ambiguous_codex_process_is_neither_a_known_cli_nor_a_known_helper() {
    use crate::model::VerdictStatus;
    use crate::providers::codex::unowned;

    for args in [
        &["codex", "--new-option", "exec", "daemon"][..],
        &["codex", "--new-option", "daemon", "app-server"],
        // These server words might still be inside a list of values.
        &["codex", "--some-future-option", "Some_Value", "mcp-server"],
        &["codex", "-i", "one.png", "two.png", "mcp-server"],
    ] {
        let candidate = process("codex", args);
        assert_eq!(owner_process(&candidate).role, ProcessRole::Unknown);
        assert!(check_codex_args(args).is_err(), "{args:?}");
        assert_eq!(process_label(&candidate), "Codex process");
        let verdict = unowned(&candidate, None);
        assert_eq!(verdict.status, VerdictStatus::Unknown);
        assert!(!verdict.reason.contains("daemon"));
    }
    let helper = process("codex", &["codex", "daemon"]);
    assert_eq!(unowned(&helper, None).status, VerdictStatus::Rejected);
}
