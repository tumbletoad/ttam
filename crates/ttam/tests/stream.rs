//! `ttam stream`, and `ttam query` as far as the app adds to it: the
//! conversation itself is proved on `ttam-core` (crates/ttam-core/tests).

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ttam_core::test_support::isolated;
use ttam_core::wire::schema_check;

/// Generous: several test suites share the machine.
const WAIT: Duration = Duration::from_secs(60);

/// `ttam`, isolated in `tmp`, with the settings file `config` and provider
/// executables that do not exist, so no account query process can start.
fn ttam(tmp: &Path, config: &str) -> Command {
    let path = tmp.join("config.toml");
    std::fs::write(&path, config).unwrap();
    let missing = tmp.join("missing-provider");
    let mut command = Command::new(env!("CARGO_BIN_EXE_ttam"));
    isolated(&mut command, tmp)
        .arg("--config")
        .arg(&path)
        .arg("--binary")
        .arg(format!("claude={}", missing.display()))
        .arg("--binary")
        .arg(format!("codex={}", missing.display()));
    command
}

/// A running `ttam stream` and the lines it wrote.
struct Ttam {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl Ttam {
    fn start(tmp: &Path, config: &str, args: &[&str]) -> Self {
        let mut command = ttam(tmp, config);
        let mut child = command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let output = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else { return };
                if sender.send(line).is_err() {
                    return;
                }
            }
        });
        Self { child, lines }
    }

    fn line(&self) -> serde_json::Value {
        let line = self
            .lines
            .recv_timeout(WAIT)
            .expect("ttam writes a line in time");
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("not JSON: {line:.200}"))
    }
}

impl Drop for Ttam {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn query_starts_with_an_earlier_pane_order_and_leaves_the_file_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let config = "[layout]\norder = ['events','agents','plan','details','helpers','coverage']\npriority = ['agents','plan','events','details','coverage','helpers']\n";
    let output = ttam(tmp.path(), config)
        .arg("query")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let hello: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(hello["type"], "hello");
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("config.toml")).unwrap(),
        config
    );
}

/// A health check of `ttam query`: the conversation is the core's, proved
/// on `ttam-core`.
#[test]
fn query_says_hello_first_and_alone_when_the_input_is_already_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let mut command = ttam(tmp.path(), "");
    let began = Instant::now();
    let output = command
        .arg("query")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .unwrap();
    let took = began.elapsed();
    assert_eq!(output.status.code(), Some(0));
    let text = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "{text}");
    let hello: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    schema_check::Schemas::load().assert_valid(schema_check::LINES, None, &hello);
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["schema_version"], ttam_core::wire::SCHEMA_VERSION);
    assert_eq!(
        hello["query_version"],
        ttam_core::machine::lines::QUERY_VERSION
    );
    eprintln!(
        "hello with a closed input: exit after {} ms",
        took.as_millis()
    );
}

/// The app's settings reach `ttam query`: with `[usage] live = false` a
/// request for live usage is answered from what the providers cached, where
/// without it the request would be answered live.
#[test]
fn query_follows_the_settings_file() {
    use std::io::Write;
    for (config, usage) in [("", "live"), ("[usage]\nlive = false\n", "cached")] {
        let tmp = tempfile::tempdir().unwrap();
        let mut child = ttam(tmp.path(), config)
            .arg("query")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut input = child.stdin.take().unwrap();
        let mut line = || {
            let mut text = String::new();
            output.read_line(&mut text).unwrap();
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        };
        assert_eq!(line()["type"], "hello");
        writeln!(input, r#"{{"id":1,"type":"get","usage":"live"}}"#).unwrap();
        input.flush().unwrap();
        assert_eq!(line()["usage"], usage, "{config:?}");
        drop(input);
        assert_eq!(child.wait().unwrap().code(), Some(0));
    }
}

/// The signal handlers are in place before `hello`: a consumer that ends
/// `ttam stream` with SIGTERM as soon as it reads `hello` gets a clean end.
#[cfg(unix)]
#[test]
fn sigterm_right_after_hello_ends_stream_with_code_0() {
    let rounds: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(|| {
                for _ in 0..25 {
                    let tmp = tempfile::tempdir().unwrap();
                    let mut command = ttam(tmp.path(), "");
                    let mut child = command
                        .arg("stream")
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                        .unwrap();
                    let mut output = BufReader::new(child.stdout.take().unwrap());
                    let mut hello = String::new();
                    output.read_line(&mut hello).unwrap();
                    assert!(hello.contains(r#""type":"hello""#), "{hello}");
                    // SAFETY: kill takes a PID and a signal number.
                    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
                    let status = child.wait().unwrap();
                    assert_eq!(status.code(), Some(0), "{status}");
                    drop(output);
                }
            })
        })
        .collect();
    for round in rounds {
        round.join().unwrap();
    }
}

#[test]
fn arguments_the_machine_commands_do_not_take_exit_with_code_2() {
    let tmp = tempfile::tempdir().unwrap();
    for args in [
        &["query", "--json"][..],
        &["query", "--once"],
        &["query", "--demo"],
        &["query", "--interval", "2"],
        &["--plain", "stream"],
        &["stream", "--frobnicate"],
        &["frobnicate"],
    ] {
        let output = ttam(tmp.path(), "")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}: no hello");
    }
    // What the command line alone refuses: a provider's executable named
    // twice (the isolation names Codex's), a home label given twice, and
    // more homes of one provider than are read.
    let home = |label: &str| format!("codex:{label}={}", tmp.path().join(label).display());
    let mut many = vec!["query".to_owned()];
    for index in 0..33 {
        many.extend(["--home".to_owned(), home(&format!("h{index}"))]);
    }
    for args in [
        vec!["query".to_owned(), "--binary".into(), "codex=/b".into()],
        vec![
            "stream".to_owned(),
            "--home".into(),
            home("a"),
            "--home".into(),
            home("a"),
        ],
        many,
    ] {
        let output = ttam(tmp.path(), "")
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let shown = args.iter().take(5).collect::<Vec<_>>();
        assert_eq!(output.status.code(), Some(2), "{shown:?}");
        assert!(output.stdout.is_empty(), "{shown:?}: no hello");
    }
}

/// Stream starts account queries only when the person asked for them: with
/// `--live-usage`, or `[usage] live = true` that `--no-live-usage` does not
/// override. A configuration that says nothing never makes it query.
#[test]
fn stream_queries_usage_only_when_the_flag_or_the_configuration_asks() {
    const ON: &str = "[usage]\nlive = true\n";
    const OFF: &str = "[usage]\nlive = false\n";
    for (config, flag, usage) in [
        ("", None, "cached"),
        ("", Some("--live-usage"), "live"),
        (ON, None, "live"),
        (ON, Some("--no-live-usage"), "cached"),
        (OFF, None, "cached"),
        (OFF, Some("--live-usage"), "live"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let mut args = vec!["stream", "--interval", "0.25"];
        args.extend(flag);
        let ttam = Ttam::start(tmp.path(), config, &args);
        assert_eq!(ttam.line()["type"], "hello");
        let line = ttam.line();
        assert_eq!(line["type"], "snapshot");
        assert_eq!(line["usage"], usage, "{config:?} {flag:?}");
    }
}

#[test]
fn stream_writes_hello_then_a_snapshot_per_interval_and_ends_with_its_output() {
    let tmp = tempfile::tempdir().unwrap();
    let schemas = schema_check::Schemas::load();
    let mut command = ttam(tmp.path(), "");
    // It reads nothing, so a closed input changes nothing.
    let mut child = command
        .args(["stream", "--interval", "0.25"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut line = || {
        let mut text = String::new();
        assert!(
            output.read_line(&mut text).unwrap() > 0,
            "stream ended early"
        );
        serde_json::from_str::<serde_json::Value>(&text).unwrap()
    };
    assert_eq!(line()["type"], "hello");
    let mut generations = Vec::new();
    for _ in 0..3 {
        let line = line();
        schemas.assert_valid(schema_check::LINES, None, &line);
        assert_eq!(line["type"], "snapshot");
        assert!(line["id"].is_null());
        // Live usage only when asked.
        assert_eq!(line["usage"], "cached");
        generations.push(line["snapshot"]["generation"].as_u64().unwrap());
    }
    assert_eq!(generations, [1, 2, 3]);
    // Closing its output ends it, cleanly.
    drop(output);
    let began = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if began.elapsed() > WAIT {
            let _ = child.kill();
            panic!("stream did not end");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(0));
    eprintln!(
        "stream ended {} ms after its output closed",
        began.elapsed().as_millis()
    );
}
