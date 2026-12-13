//! `ttam-core` as an app that embeds it starts it: by path, with arguments
//! only, beside whatever the user's folders hold.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use ttam_core::test_support::isolated;

/// `ttam-core` with `args`, isolated in `tmp`.
fn core(tmp: &Path, args: &[OsString]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ttam-core"));
    isolated(&mut command, tmp).args(args);
    command
}

fn args(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

/// The lines `command` writes for `requests`, sent at once, after which
/// its input closes, and its exit code.
fn conversation(command: &mut Command, requests: &[&str]) -> (Vec<serde_json::Value>, Option<i32>) {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut input = child.stdin.take().unwrap();
    let mut lines = Vec::new();
    // Each request is answered before the input closes: a close may end
    // the run before the pass of a request still waiting.
    for request in std::iter::once(None).chain(requests.iter().map(Some)) {
        if let Some(request) = request {
            writeln!(input, "{request}").unwrap();
            input.flush().unwrap();
        }
        let mut line = String::new();
        assert!(output.read_line(&mut line).unwrap() > 0, "ended early");
        lines.push(serde_json::from_str(&line).unwrap());
    }
    drop(input);
    let status = child.wait().unwrap();
    (lines, status.code())
}

/// The usage a `get` asking for live usage is answered with.
fn usage_applied(tmp: &Path, given: &[&str]) -> String {
    let mut all = args(&["query"]);
    all.extend(args(given));
    let (lines, code) = conversation(
        &mut core(tmp, &all),
        &[r#"{"id":1,"type":"get","usage":"live"}"#],
    );
    assert_eq!(code, Some(0), "{given:?}");
    lines[1]["usage"].as_str().unwrap().to_owned()
}

fn run(tmp: &Path, given: &[&str]) -> Output {
    core(tmp, &args(given))
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn version_and_help_print_and_exit_with_code_0() {
    let tmp = tempfile::tempdir().unwrap();
    for flag in ["--version", "-V"] {
        let output = run(tmp.path(), &[flag]);
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("ttam-core {}\n", env!("CARGO_PKG_VERSION"))
        );
    }
    let output = run(tmp.path(), &["query", "--help"]);
    assert_eq!(output.status.code(), Some(0));
    let help = String::from_utf8(output.stdout).unwrap();
    for option in [
        "--home",
        "--binary",
        "--live-usage",
        "--keychain",
        "--no-usage",
        "--no-usage-requests",
        "--no-usage-programs",
    ] {
        assert!(help.contains(option), "{option}");
    }
    // The IDs the help names for `--home` and `--binary` are those taken.
    let section = |from: &str, to: &str| {
        let start = help.find(from).unwrap();
        help[start..start + help[start..].find(to).unwrap()].to_owned()
    };
    let (homes, binaries) = (
        section("--home ID", "--binary"),
        section("--binary ID", "--live-usage"),
    );
    let named = |text: &str, id: &str| {
        text.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word == id)
    };
    for id in ["claude", "codex", "antigravity", "cursor", "grok"] {
        let path = tmp.path().join(id);
        for (option, value, listed) in [
            (
                "--home",
                format!("{id}:a={}", path.display()),
                named(&homes, id),
            ),
            (
                "--binary",
                format!("{id}={}", path.display()),
                named(&binaries, id),
            ),
        ] {
            let taken = run(tmp.path(), &["query", option, &value]).status.code() == Some(0);
            assert_eq!(taken, listed, "{option} {id}");
        }
    }
}

/// Every argument is taken, before or after the command. With the input
/// closed no pass runs, so `--keychain` reads nothing here.
#[test]
fn the_arguments_are_taken_on_either_side_of_the_command() {
    let tmp = tempfile::tempdir().unwrap();
    let home = format!("codex:a={}", tmp.path().join("a").display());
    let binary = format!("codex={}", tmp.path().join("codex").display());
    for given in [
        &[
            "query",
            "--keychain",
            "--live-usage",
            "--no-usage",
            "grok",
            "--no-usage-requests",
        ][..],
        &[
            "--home",
            &home,
            "--binary",
            &binary,
            "query",
            "--no-usage",
            "codex",
            "--no-usage-programs",
        ],
    ] {
        let output = run(tmp.path(), given);
        assert_eq!(output.status.code(), Some(0), "{given:?}");
        let hello: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(hello["type"], "hello", "{given:?}");
    }
}

/// An argument that is not understood: one line on standard error, exit
/// code 2 and no hello. What `ttam` takes beside these, a settings file
/// among them, is not understood here.
#[test]
fn an_argument_not_understood_exits_with_code_2_and_one_line() {
    let tmp = tempfile::tempdir().unwrap();
    let home = |label: &str| format!("codex:{label}={}", tmp.path().join(label).display());
    let mut many = vec!["query".to_owned()];
    for index in 0..33 {
        many.extend(["--home".to_owned(), home(&format!("h{index}"))]);
    }
    for given in [
        vec![],
        vec!["stream".to_owned()],
        vec!["query".into(), "query".into()],
        vec!["query".into(), "--config".into(), "config.toml".into()],
        vec!["query".into(), "--once".into()],
        vec!["query".into(), "-x".into()],
        vec!["query".into(), "--live-usage=yes".into()],
        vec!["query".into(), "--help=yes".into()],
        vec!["--version=yes".into()],
        vec!["query".into(), "--home".into()],
        vec!["query".into(), "--home".into(), "/srv/claude".into()],
        vec!["query".into(), "--binary".into(), "cursor=/opt/x".into()],
        vec!["query".into(), "--no-usage".into(), "nope".into()],
        vec!["query".into(), "--no-usage-requests=yes".into()],
        vec![
            "query".into(),
            "--binary".into(),
            "codex=/a".into(),
            "--binary".into(),
            "codex=/b".into(),
        ],
        vec![
            "query".into(),
            "--home".into(),
            home("a"),
            "--home".into(),
            home("a"),
        ],
        many,
    ] {
        let given: Vec<&str> = given.iter().map(String::as_str).collect();
        let output = run(tmp.path(), &given);
        let shown = &given[..given.len().min(5)];
        assert_eq!(output.status.code(), Some(2), "{shown:?}");
        assert!(output.stdout.is_empty(), "{shown:?}: no hello");
        let error = String::from_utf8(output.stderr).unwrap();
        assert_eq!(error.lines().count(), 1, "{shown:?}: {error}");
    }
}

/// `--live-usage` lets a request ask the providers; `--no-usage` takes a
/// provider out of that, `--no-usage-requests` and `--no-usage-programs` a
/// kind of route, and with every provider or both kinds out nothing is
/// asked.
#[test]
fn live_usage_is_asked_only_with_the_flag_and_a_provider_not_taken_out() {
    let tmp = tempfile::tempdir().unwrap();
    let ids = ["claude", "codex", "antigravity", "cursor", "grok"];
    assert_eq!(
        ttam_core::providers::joined(|spec| spec.id, "and"),
        "claude, codex, antigravity, cursor and grok"
    );
    let mut all_out = vec!["--live-usage"];
    for id in ids {
        all_out.extend(["--no-usage", id]);
    }
    let missing = format!("claude={}", tmp.path().join("missing").display());
    for (given, usage) in [
        (&[][..], "cached"),
        (&["--live-usage", "--binary", &missing], "live"),
        (&all_out[..all_out.len() - 2], "live"),
        (&all_out, "cached"),
        (&["--live-usage", "--no-usage-programs"], "live"),
        (
            &["--live-usage", "--no-usage-requests", "--no-usage-programs"],
            "cached",
        ),
    ] {
        assert_eq!(usage_applied(tmp.path(), given), usage, "{given:?}");
    }
}

/// A home given lists with its label, also when its path is not UTF-8.
#[test]
fn a_home_given_is_listed_also_with_a_path_that_is_not_utf8() {
    let tmp = tempfile::tempdir().unwrap();
    let mut odd = OsString::from("codex:odd=");
    odd.push(tmp.path().join(not_utf8("home-")));
    let given = vec![
        "query".into(),
        "--home".into(),
        odd,
        "--home".into(),
        format!("claude:work={}", tmp.path().join("work").display()).into(),
    ];
    let (lines, code) = conversation(&mut core(tmp.path(), &given), &[r#"{"id":1,"type":"get"}"#]);
    assert_eq!(code, Some(0));
    let mut homes: Vec<(String, String)> = lines[1]["snapshot"]["homes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|home| {
            let field = |name: &str| home[name].as_str().unwrap().to_owned();
            (field("provider"), field("label"))
        })
        .collect();
    homes.sort();
    assert_eq!(
        homes,
        [
            ("claude".to_owned(), "work".to_owned()),
            ("codex".to_owned(), "odd".to_owned())
        ]
    );
}

/// `prefix` and a code unit no UTF-8 string holds.
fn not_utf8(prefix: &str) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let mut bytes = prefix.as_bytes().to_vec();
        bytes.push(0xff);
        OsString::from_vec(bytes)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        let mut wide: Vec<u16> = prefix.encode_utf16().collect();
        wide.push(0xd800);
        OsString::from_wide(&wide)
    }
}

/// Every file and folder beneath `dir`, with each file's content.
fn contents(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut left = vec![dir.to_path_buf()];
    while let Some(next) = left.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let key = path.strip_prefix(dir).unwrap().to_path_buf();
            if path.is_dir() {
                left.push(path);
                found.insert(key, None);
            } else {
                found.insert(key, Some(std::fs::read(&path).unwrap()));
            }
        }
    }
    found
}

/// With the user's folders and the temporary folder in a folder of its own,
/// whose settings file `ttam` would refuse, `ttam-core` with no argument
/// answers, ends cleanly and leaves that folder as it was.
#[test]
fn the_core_reads_no_settings_file_and_writes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut command = Command::new(env!("CARGO_BIN_EXE_ttam-core"));
    isolated(&mut command, root).arg("query");
    std::fs::create_dir_all(root.join(".ttam")).unwrap();
    std::fs::write(root.join(".ttam/config.toml"), "[usage\nlive = maybe\n").unwrap();
    for (variable, folder) in [
        ("XDG_CONFIG_HOME", ".config"),
        ("XDG_CACHE_HOME", ".cache"),
        ("XDG_DATA_HOME", ".local/share"),
        ("XDG_STATE_HOME", ".local/state"),
        ("APPDATA", "AppData/Roaming"),
        ("LOCALAPPDATA", "AppData/Local"),
    ] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
        command.env(variable, root.join(folder));
    }
    let before = contents(root);
    let (lines, code) = conversation(&mut command, &[r#"{"id":1,"type":"get"}"#]);
    assert_eq!(code, Some(0));
    assert_eq!(lines[0]["type"], "hello");
    assert_eq!(
        (lines[1]["type"].as_str(), lines[1]["id"].as_i64()),
        (Some("snapshot"), Some(1))
    );
    assert_eq!(contents(root), before);
}

/// With nothing turned on, a Claude home whose own settings hand Claude Code
/// another sign-in says so and shows no account, the setting's value appears
/// nowhere, and the home stays as it was.
#[test]
fn a_claude_home_its_own_settings_override_is_said_with_nothing_turned_on() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join(".claude.json"),
        r#"{"oauthAccount":{"accountUuid":"11111111-2222-4333-8444-555555555555","organizationUuid":"22222222-3333-4444-8555-666666666666","organizationRateLimitTier":"default_claude_max_20x"}}"#,
    )
    .unwrap();
    let given = args(&[
        "query",
        "--home",
        &format!("claude:work={}", home.display()),
    ]);
    let account = || {
        let (lines, code) =
            conversation(&mut core(tmp.path(), &given), &[r#"{"id":1,"type":"get"}"#]);
        assert_eq!(code, Some(0));
        assert!(
            !lines
                .iter()
                .any(|line| line.to_string().contains("PRIVATE")),
            "{lines:?}"
        );
        lines[1]["snapshot"]["account_usage"][0].clone()
    };
    let before = account();
    assert!(before["plan"].is_string(), "{before}");
    assert!(before["status"]["unusable_sign_in"].is_null(), "{before}");
    std::fs::write(
        home.join("settings.json"),
        r#"{"env":{"ANTHROPIC_BASE_URL":"https://PRIVATE.invalid","ANTHROPIC_AUTH_TOKEN":"PRIVATE"}}"#,
    )
    .unwrap();
    let files = contents(&home);
    let after = account();
    let status = &after["status"];
    assert_eq!(status["unusable_sign_in"], "overridden_by_settings");
    assert!(
        status["unavailable"]
            .as_str()
            .unwrap()
            .contains("ANTHROPIC_AUTH_TOKEN"),
        "{after}"
    );
    assert!(after["plan"].is_null() && after["observed_at_ms"].is_null());
    assert_eq!(after["windows"], serde_json::json!([]));
    assert_eq!(contents(&home), files);
}

/// An end that is not the consumer's own is said on standard error under
/// the program's own name.
#[test]
fn an_output_closed_is_said_under_its_own_name() {
    let tmp = tempfile::tempdir().unwrap();
    let mut child = core(tmp.path(), &args(&["query"]))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut hello = String::new();
    output.read_line(&mut hello).unwrap();
    drop(output);
    let mut input = child.stdin.take().unwrap();
    writeln!(input, r#"{{"id":1,"type":"get"}}"#).unwrap();
    input.flush().unwrap();
    let ended = child.wait_with_output().unwrap();
    drop(input);
    assert_eq!(ended.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(ended.stderr).unwrap(),
        "ttam-core: standard output was closed; ending\n"
    );
}
