//! `ttam query` and `ttam stream` as a consumer sees them: the real binary,
//! the recorded conversations and the rules of docs/json-schema.md.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ttam_core::wire::schema_check;

/// Generous: several test suites share the machine.
const WAIT: Duration = Duration::from_secs(60);

/// A configuration and user home of its own, and provider executables that
/// do not exist, so no account query process can start. Process discovery
/// skips the homes under the temporary directory, so with the root of the
/// file system as that directory the agents that run on this machine add no
/// home: a pass reads nothing of theirs and costs about the same anywhere.
fn isolated(command: &mut Command, tmp: &Path, config: &str) {
    let path = tmp.join("config.toml");
    std::fs::write(&path, config).unwrap();
    let missing = tmp.join("missing-provider");
    let root = tmp.ancestors().last().unwrap();
    command
        .arg("--config")
        .arg(&path)
        .arg("--binary")
        .arg(format!("claude={}", missing.display()))
        .arg("--binary")
        .arg(format!("codex={}", missing.display()))
        .env("HOME", tmp)
        .env("USERPROFILE", tmp)
        .env("TMPDIR", root)
        .env("TMP", root)
        .env("TEMP", root)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME");
}

/// A running `ttam query` or `ttam stream` and the lines it wrote.
struct Ttam {
    child: Child,
    input: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
}

impl Ttam {
    fn start(tmp: &Path, config: &str, args: &[&str]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ttam"));
        isolated(&mut command, tmp, config);
        let mut child = command
            .args(args)
            .stdin(Stdio::piped())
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
        Self {
            input: child.stdin.take(),
            child,
            lines,
        }
    }

    fn send(&mut self, lines: &[&str]) {
        let mut text = lines.join("\n");
        text.push('\n');
        let input = self.input.as_mut().expect("input is open");
        input.write_all(text.as_bytes()).unwrap();
        input.flush().unwrap();
    }

    fn line(&self) -> serde_json::Value {
        let line = self
            .lines
            .recv_timeout(WAIT)
            .expect("ttam writes a line in time");
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("not JSON: {line:.200}"))
    }

    /// The exit code, and whether a line followed the last one read.
    fn exit(mut self) -> (Option<i32>, Option<String>) {
        drop(self.input.take());
        let began = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                let more = self.lines.recv_timeout(Duration::from_secs(5)).ok();
                return (status.code(), more);
            }
            assert!(began.elapsed() < WAIT, "ttam did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Ttam {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn fixture(name: &str) -> Vec<serde_json::Value> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/json")
        .join(name);
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// What a consumer may rely on in a line: its type, the request it answers,
/// the permission applied, an error's code and the hello's versions.
/// `settling` is compared where the rules fix it: the first pass of a
/// process is always settling.
fn contract(line: &serde_json::Value, first_pass: bool) -> serde_json::Value {
    let mut kept = serde_json::Map::new();
    let fields: &[&str] = match line["type"].as_str() {
        Some("hello") => &["type", "version", "schema_version", "query_version"],
        Some("snapshot") if first_pass => &["type", "id", "usage", "settling"],
        Some("snapshot") => &["type", "id", "usage"],
        _ => &["type", "id", "code"],
    };
    for field in fields {
        kept.insert((*field).into(), line[*field].clone());
    }
    serde_json::Value::Object(kept)
}

/// Replay a recorded conversation against the real program: the consumer's
/// lines are sent as recorded, and each block of ttam lines that follows
/// must be answered, in any order within the block, with what the contract
/// fixes. Every line is checked against the schemas. A `waiting` line comes
/// only from a read that stood still, so neither the recording's nor the
/// program's is compared.
fn replay(name: &str, config: &str) {
    let schemas = schema_check::Schemas::load();
    let tmp = tempfile::tempdir().unwrap();
    let mut ttam = Some(Ttam::start(tmp.path(), config, &["query"]));
    let records = fixture(name);
    let mut index = 0;
    let mut answers = 0;
    while index < records.len() {
        let record = &records[index];
        if record["from"] == "consumer" {
            let mut lines = Vec::new();
            while index < records.len() && records[index]["from"] == "consumer" {
                match records[index]["line"].as_str() {
                    Some(line) => lines.push(line),
                    None => {
                        assert_eq!(records[index]["close"], "input");
                        drop(ttam.as_mut().unwrap().input.take());
                    }
                }
                index += 1;
            }
            if !lines.is_empty() {
                ttam.as_mut().unwrap().send(&lines);
            }
            continue;
        }
        if let Some(code) = record["exit"].as_i64() {
            let (status, more) = ttam.take().unwrap().exit();
            assert_eq!(status, Some(code as i32), "{name}: exit code");
            assert_eq!(more, None, "{name}: a line after the end");
            index += 1;
            continue;
        }
        let mut expected = Vec::new();
        let mut actual = Vec::new();
        while index < records.len()
            && records[index]["from"] == "ttam"
            && records[index]["line"].is_string()
        {
            let recorded: serde_json::Value =
                serde_json::from_str(records[index]["line"].as_str().unwrap()).unwrap();
            if recorded["type"] == "waiting" {
                index += 1;
                continue;
            }
            let line = loop {
                let line = ttam.as_ref().unwrap().line();
                schemas.assert_valid(schema_check::LINES, None, &line);
                if line["type"] != "waiting" {
                    break line;
                }
            };
            let first = recorded["type"] == "snapshot" && answers == 0;
            answers += usize::from(recorded["type"] == "snapshot");
            expected.push(contract(&recorded, first).to_string());
            actual.push(contract(&line, first).to_string());
            index += 1;
        }
        expected.sort();
        actual.sort();
        assert_eq!(actual, expected, "{name}: lines before record {index}");
    }
}

#[test]
fn the_real_program_passes_the_recorded_conversation_with_usage_on() {
    replay("query-usage-on.jsonl", "");
}

#[test]
fn the_real_program_passes_the_recorded_conversation_with_usage_off() {
    replay("query-usage-off.jsonl", "[usage]\nlive = false\n");
}

/// Each recorded conversation is a run one ttam process could make: its
/// answers follow from each other as the collector and the account queries
/// move from pass to pass.
#[test]
fn the_recorded_conversations_are_runs_that_could_have_happened() {
    use serde_json::Value;
    use std::collections::HashMap;
    let mut queried_somewhere = false;
    for name in ["query-usage-on.jsonl", "query-usage-off.jsonl"] {
        let answers: Vec<Value> = fixture(name)
            .iter()
            .filter(|record| record["from"] == "ttam")
            .filter_map(|record| record["line"].as_str())
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|line| line["type"] == "snapshot")
            .collect();
        // Usage queries are on when any pass applied live usage.
        let queries = answers.iter().any(|answer| answer["usage"] == "live");
        queried_somewhere |= queries;
        let rows = |snapshot: &Value| -> HashMap<String, Value> {
            let agents = snapshot["agents"].as_array().unwrap();
            agents
                .iter()
                .map(|row| (row["row_id"].as_str().unwrap().to_owned(), row.clone()))
                .collect()
        };
        let mut previous: Option<&Value> = None;
        let mut output: HashMap<String, u64> = HashMap::new();
        let mut started: HashMap<(Value, Value), u64> = HashMap::new();
        for (index, answer) in answers.iter().enumerate() {
            let at = format!("{name}, answer {}", answer["id"]);
            let snapshot = &answer["snapshot"];
            let captured = snapshot["captured_at_ms"].as_u64().unwrap();
            assert_eq!(snapshot["generation"], index as u64 + 1, "{at}: generation");
            assert!(
                index > 0 || answer["settling"] == true,
                "{at}: a first pass settles"
            );
            // The program gives one account entry to every home whose usage
            // it reads, also a home that is missing or beyond the bound of
            // homes it reads: with usage queries on every home, and without
            // them every home but those of the providers that keep no usage
            // cache.
            let key = |item: &Value, id: &str| format!("{} {}", item["provider"], item[id]);
            let cached = |home: &Value| {
                ttam_core::model::Provider::from_id(home["provider"].as_str().unwrap())
                    .is_none_or(ttam_core::account_usage::reads_passively)
            };
            let mut homes: Vec<String> = snapshot["homes"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|home| queries || cached(home))
                .map(|home| key(home, "id"))
                .collect();
            let mut entries: Vec<String> = snapshot["account_usage"]
                .as_array()
                .unwrap()
                .iter()
                .map(|account| key(account, "home_id"))
                .collect();
            homes.sort();
            entries.sort();
            assert_eq!(entries, homes, "{at}: one account entry per home");
            let current = rows(snapshot);
            for (id, row) in &current {
                let since = row["usage"]["output_since_start"].as_u64();
                match (output.get(id), since) {
                    (None, since) => assert!(
                        since.unwrap_or(0) == 0,
                        "{at}: {id} has output at its first observation"
                    ),
                    (Some(&before), Some(since)) => {
                        assert!(since >= before, "{at}: {id} has less output than before")
                    }
                    (Some(_), None) => panic!("{at}: {id} lost its output count"),
                }
                if let Some(since) = since {
                    output.insert(id.clone(), since);
                }
            }
            let events = snapshot["events"].as_array().unwrap();
            let event = |kind: &str, id: &str, row: &Value| {
                let (name, provider) = (row["name"].to_string(), row["provider"].to_string());
                (kind.to_owned(), id.to_owned(), name, provider)
            };
            let mut expected = Vec::new();
            let mut kept: &[Value] = &[];
            if let Some(previous) = previous {
                let before = rows(&previous["snapshot"]);
                assert!(
                    captured > previous["snapshot"]["captured_at_ms"].as_u64().unwrap(),
                    "{at}: captured_at_ms does not rise"
                );
                for (id, row) in &current {
                    match before.get(id) {
                        None => expected.push(event("started", id, row)),
                        Some(old)
                            if old["activity"] != row["activity"]
                                && matches!(
                                    row["activity"].as_str(),
                                    Some("waiting" | "suspended")
                                ) =>
                        {
                            expected.push(event("state", id, row))
                        }
                        Some(_) => {}
                    }
                }
                for (id, row) in &before {
                    if !current.contains_key(id) {
                        expected.push(event("ended", id, row));
                    }
                }
                kept = previous["snapshot"]["events"].as_array().unwrap();
            }
            // The new events come first, then the earlier ones, at most 30.
            let fresh = expected.len().min(30);
            assert_eq!(events.len(), (fresh + kept.len()).min(30), "{at}: events");
            assert_eq!(
                &events[fresh..],
                &kept[..events.len() - fresh],
                "{at}: earlier events changed"
            );
            let mut made: Vec<_> = events[..fresh]
                .iter()
                .map(|e| {
                    assert_eq!(e["at_ms"], captured, "{at}: an event of another pass");
                    let kind = e["kind"].as_str().unwrap().to_owned();
                    let id = e["row_id"].as_str().unwrap().to_owned();
                    (kind, id, e["label"].to_string(), e["provider"].to_string())
                })
                .collect();
            made.sort();
            expected.sort();
            assert_eq!(
                made, expected,
                "{at}: events are not the pass's transitions"
            );
            let accounts = |snapshot: &Value| -> HashMap<(Value, Value), Value> {
                let accounts = snapshot["account_usage"].as_array().unwrap();
                accounts
                    .iter()
                    .map(|a| ((a["provider"].clone(), a["home_id"].clone()), a.clone()))
                    .collect()
            };
            let before = previous
                .map(|p| accounts(&p["snapshot"]))
                .unwrap_or_default();
            for (key, account) in accounts(snapshot) {
                let status = &account["status"];
                let was = before
                    .get(&key)
                    .is_some_and(|a| a["status"]["refreshing"] == true);
                if status["refreshing"] == true && !was {
                    assert_eq!(
                        answer["usage"], "live",
                        "{at}: a query started in a cached pass"
                    );
                    if let Some(&last) = started.get(&key) {
                        assert!(
                            captured - last >= 60_000,
                            "{at}: {key:?} asked twice in a minute"
                        );
                    }
                    started.insert(key.clone(), captured);
                }
                // A query ends with an error, why the account has no plan
                // usage, a live reading (its own, or the fresh one shown
                // before, beside which a failure is not said), or a reading
                // not seen before, which a consumer may first see once it is
                // no longer fresh.
                if status["refreshing"] == false && was {
                    let observed = &account["observed_at_ms"];
                    let new = !observed.is_null() && *observed != before[&key]["observed_at_ms"];
                    assert!(
                        status["live"] == true
                            || new
                            || !status["error"].is_null()
                            || !status["unavailable"].is_null(),
                        "{at}: {key:?} ended its query with no outcome"
                    );
                    // In this recording every query succeeds, at one time.
                    if name == "query-usage-on.jsonl" {
                        let source = match key.0.as_str().unwrap() {
                            "claude" => "live Claude usage service",
                            "codex" => "live Codex app-server account query",
                            "antigravity" => "live Antigravity quota summary",
                            "cursor" => "live Cursor period usage",
                            "grok" => "live Grok billing",
                            provider => panic!("{at}: a query of {provider}"),
                        };
                        assert_eq!(
                            account["observed_at_ms"], 1_794_385_802_400u64,
                            "{at}: {key:?}"
                        );
                        assert_eq!(account["source"], source, "{at}: {key:?}");
                    }
                }
                // Before TTAM's first query a row is live only from a passive
                // record: Claude Code's saved answer, the status line cache or
                // a Codex rollout.
                let passive = matches!(
                    account["source"].as_str(),
                    Some(
                        "live Claude Code usage cache"
                            | "live Claude statusline cache"
                            | "live Codex rollout rate_limits"
                    )
                );
                if queries && !passive {
                    assert!(
                        status["live"] == false || started.contains_key(&key),
                        "{at}: {key:?} live before its first query"
                    );
                }
                // Live means a reading under five minutes old at the output's
                // clock, for every provider, which says no error.
                if status["live"] == true {
                    let observed = account["observed_at_ms"].as_u64().unwrap();
                    assert!(
                        observed <= captured && captured - observed < 300_000,
                        "{at}: {key:?} live with a reading of {observed}"
                    );
                    assert!(
                        status["error"].is_null(),
                        "{at}: {key:?} live with an error"
                    );
                }
                // A reading's source says whether it is live.
                if !account["observed_at_ms"].is_null() {
                    let prefix = if status["live"] == true {
                        "live "
                    } else {
                        "cached "
                    };
                    assert!(
                        account["source"].as_str().unwrap().starts_with(prefix),
                        "{at}: {key:?} says another source than {prefix:?}"
                    );
                }
            }
            previous = Some(answer);
        }
    }
    assert!(queried_somewhere, "no conversation queries usage");
}

#[test]
fn hello_comes_first_and_alone_when_the_input_is_already_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_ttam"));
    isolated(&mut command, tmp.path(), "");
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

#[test]
fn an_answer_comes_from_a_pass_that_started_after_the_request() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ttam = Ttam::start(tmp.path(), "", &["query"]);
    assert_eq!(ttam.line()["type"], "hello");
    let mut generations = Vec::new();
    for id in 1..=3 {
        let sent = ttam_core::model::now_ms();
        ttam.send(&[&format!(r#"{{"id":{id},"type":"get"}}"#)]);
        let answer = ttam.line();
        assert_eq!(answer["id"], id);
        let snapshot = &answer["snapshot"];
        let finished = snapshot["captured_at_ms"].as_u64().unwrap();
        let took = snapshot["collection_ms"].as_u64().unwrap();
        // The wall clock's resolution, and the gap between the two readings
        // that bracket a pass.
        assert!(
            finished - took + 50 >= sent,
            "pass started {} ms before the request",
            sent - (finished - took)
        );
        generations.push(snapshot["generation"].as_u64().unwrap());
    }
    assert_eq!(generations, [1, 2, 3]);
}

#[test]
fn a_line_over_64_kib_is_too_long_and_skipped_to_its_end() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ttam = Ttam::start(tmp.path(), "", &["query"]);
    assert_eq!(ttam.line()["type"], "hello");
    let long = format!(
        r#"{{"id":1,"type":"get","pad":"{}"}}"#,
        "x".repeat(65 * 1024)
    );
    ttam.send(&[&long, "", r#"{"id":2,"type":"get"}"#]);
    let refused = ttam.line();
    assert_eq!(refused["type"], "error");
    assert_eq!(refused["code"], "too_long");
    assert!(refused["id"].is_null());
    let answer = ttam.line();
    assert_eq!(
        (answer["type"].clone(), answer["id"].clone()),
        ("snapshot".into(), 2.into())
    );
    assert_eq!(ttam.exit(), (Some(0), None));
}

/// The bound is on the request, not on its line end: a request of exactly
/// 64 KiB is read whether `\n` or `\r\n` ends it, and also when `\r` and
/// `\n` arrive apart.
#[test]
fn a_request_of_64_kib_is_read_with_either_line_end() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ttam = Ttam::start(tmp.path(), "", &["query"]);
    assert_eq!(ttam.line()["type"], "hello");
    let request = |id: i64| {
        let head = format!(r#"{{"id":{id},"type":"nope","pad":""#);
        let pad = 64 * 1024 - head.len() - 2;
        format!("{head}{}\"}}", "x".repeat(pad))
    };
    for (id, ends) in [(1, &["\n"][..]), (2, &["\r\n"]), (3, &["\r", "\n"])] {
        let line = request(id);
        assert_eq!(line.len(), 64 * 1024);
        let input = ttam.input.as_mut().unwrap();
        input.write_all(line.as_bytes()).unwrap();
        for end in ends {
            input.write_all(end.as_bytes()).unwrap();
            input.flush().unwrap();
        }
        let answer = ttam.line();
        assert_eq!(
            (answer["code"].clone(), answer["id"].clone()),
            ("unknown_type".into(), id.into()),
            "line end {ends:?}"
        );
    }
    assert_eq!(ttam.exit(), (Some(0), None));
}

/// A writer that puts a byte order mark before its first line, as a .NET
/// `StreamWriter` with `Encoding.UTF8` does, keeps that request's ID. A mark
/// on a later line is not JSON.
#[test]
fn a_byte_order_mark_is_skipped_on_the_first_line_only() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ttam = Ttam::start(tmp.path(), "", &["query"]);
    assert_eq!(ttam.line()["type"], "hello");
    ttam.send(&[
        "\u{feff}{\"id\":1,\"type\":\"nope\"}",
        "\u{feff}{\"id\":2,\"type\":\"nope\"}",
    ]);
    for expected in [
        ("unknown_type", 1.into()),
        ("bad_json", serde_json::Value::Null),
    ] {
        let line = ttam.line();
        assert_eq!(
            (line["code"].as_str().unwrap(), line["id"].clone()),
            expected
        );
    }
    assert_eq!(ttam.exit(), (Some(0), None));
}

/// A consumer that reads every line, but not at the moment it sends a burst
/// whose answers overflow the pipe and the output queue.
#[test]
fn a_burst_of_requests_gets_one_answer_each_from_a_consumer_that_reads() {
    const BAD: usize = 2_000;
    const GETS: i64 = 40;
    let tmp = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_ttam"));
    isolated(&mut command, tmp.path(), "");
    let mut child = command
        .arg("query")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut line = || {
        let mut text = String::new();
        assert!(output.read_line(&mut text).unwrap() > 0, "ttam ended early");
        serde_json::from_str::<serde_json::Value>(&text).unwrap()
    };
    assert_eq!(line()["type"], "hello");
    let mut burst = "not json\n".repeat(BAD);
    for id in 1..=GETS {
        burst.push_str(&format!("{{\"id\":{id},\"type\":\"get\"}}\n"));
    }
    let mut input = child.stdin.take().unwrap();
    // Written apart: the input fills while ttam waits for its output.
    let writer = std::thread::spawn(move || {
        input.write_all(burst.as_bytes()).unwrap();
        input.flush().unwrap();
        input
    });
    // Busy for a moment, as a consumer is, before it reads again.
    std::thread::sleep(Duration::from_millis(500));
    let mut bad_json = 0;
    let mut answered = std::collections::BTreeSet::new();
    while bad_json < BAD || answered.len() < GETS as usize {
        let line = line();
        match (line["type"].as_str(), line["code"].as_str()) {
            (Some("error"), Some("bad_json")) => bad_json += 1,
            (Some("snapshot"), _) | (Some("error"), Some("busy")) => {
                assert!(answered.insert(line["id"].as_i64().unwrap()), "{line}");
            }
            _ => panic!("unexpected line {line}"),
        }
    }
    assert_eq!(answered, (1..=GETS).collect());
    drop(writer.join().unwrap());
    let began = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(began.elapsed() < WAIT, "ttam did not exit");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(0));
}

/// A `ttam query` whose output is read up to its hello and then not at all.
fn unread(tmp: &Path) -> (Child, BufReader<std::process::ChildStdout>) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ttam"));
    isolated(&mut command, tmp, "");
    let mut child = command
        .arg("query")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut hello = String::new();
    output.read_line(&mut hello).unwrap();
    assert!(hello.contains(r#""type":"hello""#), "{hello}");
    (child, output)
}

/// How long `child` takes to exit from now, and its exit code.
fn exits(child: &mut Child) -> (Duration, Option<i32>) {
    let began = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return (began.elapsed(), status.code());
        }
        assert!(began.elapsed() < WAIT, "ttam did not exit");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The end counts from the moment ttam reads it: a few errors that no one
/// reads hold nothing back, so the end after them is read at once.
#[test]
fn an_end_read_with_unread_output_ends_query_within_a_quarter_second() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut child, _output) = unread(tmp.path());
    let mut input = child.stdin.take().unwrap();
    input
        .write_all(b"not json\nnot json\n{\"type\":\"end\"}\n")
        .unwrap();
    input.flush().unwrap();
    let (took, code) = exits(&mut child);
    assert_eq!(code, Some(0));
    // A quarter second, and room for a loaded machine: far from the stall.
    assert!(took < Duration::from_secs(3), "{took:?}");
    eprintln!("an end read: exit after {} ms", took.as_millis());
}

/// One byte over the bound is too long also when it is a `\r` that the end
/// of input follows: a `\r` belongs to a line end only before a `\n`.
#[test]
fn a_return_before_the_end_of_input_counts_against_the_bound() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ttam = Ttam::start(tmp.path(), "", &["query"]);
    assert_eq!(ttam.line()["type"], "hello");
    let mut request = br#"{"id":7,"type":"x"}"#.to_vec();
    request.resize(64 * 1024, b' ');
    request.push(b'\r');
    let input = ttam.input.as_mut().unwrap();
    input.write_all(&request).unwrap();
    drop(ttam.input.take());
    let refused = ttam.line();
    assert_eq!(
        (refused["code"].as_str(), refused["id"].is_null()),
        (Some("too_long"), true),
        "{refused}"
    );
    assert_eq!(ttam.exit(), (Some(0), None));
}

/// While one request is served one more may wait, and a consumer that
/// has the answer to a request has its place back: asking again at once,
/// with one still waiting, is never busy.
#[test]
fn a_consumer_that_asks_again_as_each_answer_arrives_is_never_busy() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ttam = Ttam::start(tmp.path(), "", &["query"]);
    assert_eq!(ttam.line()["type"], "hello");
    ttam.send(&[r#"{"id":1,"type":"get"}"#, r#"{"id":2,"type":"get"}"#]);
    for next in 3..=24 {
        let answer = ttam.line();
        ttam.send(&[&format!(r#"{{"id":{next},"type":"get"}}"#)]);
        assert_eq!(answer["type"], "snapshot", "{answer:.200}");
    }
    for _ in 0..2 {
        assert_eq!(ttam.line()["type"], "snapshot");
    }
    assert_eq!(ttam.exit(), (Some(0), None));
}

/// The signal handlers are in place before `hello`: a consumer that ends
/// ttam with SIGTERM as soon as it reads `hello` gets a clean end.
#[cfg(unix)]
#[test]
fn sigterm_right_after_hello_ends_query_and_stream_with_code_0() {
    let rounds: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(|| {
                for mode in ["query", "stream"] {
                    for _ in 0..25 {
                        let tmp = tempfile::tempdir().unwrap();
                        let mut command = Command::new(env!("CARGO_BIN_EXE_ttam"));
                        isolated(&mut command, tmp.path(), "");
                        let mut child = command
                            .arg(mode)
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
                        assert_eq!(status.code(), Some(0), "{mode}: {status}");
                        drop(output);
                    }
                }
            })
        })
        .collect();
    for round in rounds {
        round.join().unwrap();
    }
}

/// A consumer that stops reading with its standard error closed and its
/// input open: the stalled output ends ttam, although the diagnostic cannot
/// be written. The errors fill the queue and then hold back the reading of
/// the input, so the end behind them is not read: the stall ends ttam, 10
/// seconds after a line could not be written.
#[test]
fn a_stalled_output_ends_query_with_an_end_behind_it_also_when_standard_error_is_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_ttam"));
    isolated(&mut command, tmp.path(), "");
    let mut child = command
        .arg("query")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stderr.take());
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut hello = String::new();
    output.read_line(&mut hello).unwrap();
    assert!(hello.contains(r#""type":"hello""#), "{hello}");
    // More errors than any pipe buffer holds, none of them read, and the end.
    let mut burst = "not json\n".repeat(4_000);
    burst.push_str("{\"type\":\"end\"}\n");
    let mut input = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || {
        let _ = input.write_all(burst.as_bytes());
        let _ = input.flush();
        input
    });
    let (took, code) = exits(&mut child);
    assert_eq!(code, Some(0));
    assert!(took >= Duration::from_secs(9), "the end was read: {took:?}");
    drop(writer.join().unwrap());
    drop(output);
}

#[test]
fn arguments_the_machine_commands_do_not_take_exit_with_code_2() {
    for args in [
        &["query", "--json"][..],
        &["query", "--once"],
        &["query", "--demo"],
        &["query", "--interval", "2"],
        &["--plain", "stream"],
        &["stream", "--frobnicate"],
        &["frobnicate"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_ttam"))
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
    let tmp = tempfile::tempdir().unwrap();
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
        let mut command = Command::new(env!("CARGO_BIN_EXE_ttam"));
        command.args(&args);
        isolated(&mut command, tmp.path(), "");
        let output = command.stdin(Stdio::null()).output().unwrap();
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
    let mut command = Command::new(env!("CARGO_BIN_EXE_ttam"));
    isolated(&mut command, tmp.path(), "");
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
