use super::ClaudeCollector;
use super::read::{Budget, MAX_FILES, STARTUP_BYTES, STREAM_READ_BYTES, StartupBudget};
use super::stream::StreamKind;
use crate::model::{Activity, Home, ProcessInfo, ProcessKey, ProviderResult, TurnFailure};
use crate::platform::PidDomain;
use serde_json::json;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;

pub(super) const SESSION: &str = "11111111-2222-4333-8444-555555555555";

/// Tests of byte allowances and header results, not of the deadline: a
/// loaded machine must not turn the wall-clock limit into a deferral.
pub(super) const BYTE_TEST_DEADLINE: Duration = Duration::from_secs(300);

pub(super) struct Fixture {
    pub(super) _tmp: TempDir,
    pub(super) home: Home,
    pub(super) process: ProcessInfo,
    pub(super) project: PathBuf,
    pub(super) session: PathBuf,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = Home {
            label: "synthetic".into(),
            path: tmp.path().join(".claude"),
            origin: crate::model::Origin::Named,
        };
        let project = home.path.join("projects").join("-fixture");
        let session = project.join(SESSION);
        fs::create_dir_all(&session).unwrap();
        fs::write(project.join(format!("{SESSION}.jsonl")), "").unwrap();
        let process = ProcessInfo {
            cwd: Some(PathBuf::from("/fixture")),
            started_at_ms: 1000,
            rss_bytes: 10,
            provider_home: Some(crate::model::ProcessHome::Resolved(home.path.clone())),
            ..ProcessInfo::new(
                ProcessKey {
                    pid: 55,
                    started: 900,
                },
                "/tools/claude",
                vec!["--session-id".into(), SESSION.into()],
            )
        };
        Self {
            _tmp: tmp,
            home,
            process,
            project,
            session,
        }
    }
    pub(super) fn collect(&self, collector: &mut ClaudeCollector) -> ProviderResult {
        collector.collect(&self.home, std::slice::from_ref(&self.process))
    }
    pub(super) fn native(&self, id: &str, parent: Option<&str>, start: u64, finished: bool) {
        let dir = self.session.join("subagents");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("agent-{id}.meta.json")),
            json!({"parentAgentId":parent,"finished":finished,"agentType":"synthetic"}).to_string(),
        )
        .unwrap();
        fs::write(dir.join(format!("agent-{id}.jsonl")), format!("{}\n", json!({"type":"user","sessionId":SESSION,"agentId":id,"parentAgentId":parent,"timestamp":start,"message":{"content":"synthetic ignored text"}}))).unwrap();
    }
    pub(super) fn date_metadata(&self, id: &str, seconds: u64) {
        fs::File::options()
            .write(true)
            .open(self.session.join(format!("subagents/agent-{id}.meta.json")))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
    }
    pub(super) fn other_writer(&self, session: &str, offset: u32, finished: usize) -> ProcessInfo {
        let dir = self.project.join(session).join("subagents");
        fs::create_dir_all(&dir).unwrap();
        fs::write(self.project.join(format!("{session}.jsonl")), "").unwrap();
        for n in 0..finished {
            fs::write(
                dir.join(format!("agent-{n:03}.meta.json")),
                r#"{"finished":true}"#,
            )
            .unwrap();
        }
        let mut other = self.process.clone();
        other.key.pid += offset;
        other.key.started += u64::from(offset);
        other.args[1] = session.into();
        other
    }
    pub(super) fn workflow(&self, status: &str, journal: &str) -> PathBuf {
        let dir = self.session.join("workflows");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("run-one.json"), json!({"runId":"run-one","status":status,"startTime":1500,"workflowProgress":[{"agentId":"child","state":"running","startedAt":1600}]}).to_string()).unwrap();
        let members = self.session.join("subagents/workflows/run-one");
        fs::create_dir_all(&members).unwrap();
        fs::write(members.join("journal.jsonl"), journal).unwrap();
        fs::write(
            members.join("agent-child.jsonl"),
            format!(
                "{}\n",
                json!({"type":"user","sessionId":SESSION,"agentId":"child","timestamp":1600})
            ),
        )
        .unwrap();
        members.join("journal.jsonl")
    }
    pub(super) fn run_after_result(
        &self,
        name: &str,
        padding: usize,
        members: &[(&str, u64, u64)],
    ) -> PathBuf {
        let mut journal = format!(
            "{LAUNCHED}{}{}",
            started("done"),
            result("done").replace("ignored", &"x".repeat(padding))
        );
        for (id, _, _) in members {
            journal.push_str(&started(id));
        }
        self.unsummarized(name, &journal, members)
    }

    /// A run in the layout Claude Code 2.1.323 keeps while it runs: a
    /// journal and member files under `subagents/workflows/<run>/`, and no
    /// summary. Each member is (agent ID, first record, newest record).
    pub(super) fn unsummarized(
        &self,
        run: &str,
        journal: &str,
        members: &[(&str, u64, u64)],
    ) -> PathBuf {
        let dir = self.session.join("subagents/workflows").join(run);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("journal.jsonl"), journal).unwrap();
        for (id, first, last) in members {
            fs::write(
                dir.join(format!("agent-{id}.meta.json")),
                json!({"agentType":"synthetic","description":"synthetic","isBuiltIn":true,
                        "model":"opus","requestNonInteractive":true,"requestShape":"foreground",
                        "spawnDepth":1,"workflowPhase":"Synthetic"})
                .to_string(),
            )
            .unwrap();
            fs::write(
                    dir.join(format!("agent-{id}.jsonl")),
                    format!(
                        "{}\n{}\n",
                        json!({"type":"user","isSidechain":true,"sessionId":SESSION,"agentId":id,
                            "timestamp":first,"message":{"role":"user","content":"synthetic ignored"}}),
                        json!({"type":"assistant","isSidechain":true,"sessionId":SESSION,"agentId":id,
                            "timestamp":last,"message":{"id":format!("msg-{id}"),"model":"claude-opus-5-5",
                            "content":[{"type":"tool_use","name":"Read","input":{}}],
                            "usage":{"input_tokens":100,"cache_read_input_tokens":1000,
                                "cache_creation_input_tokens":200,"output_tokens":50}}})
                    ),
                )
                .unwrap();
        }
        dir.join("journal.jsonl")
    }
}

pub(super) const LAUNCHED: &str = "{\"type\":\"launched\"}\n";

/// Journal records carry no timestamps (observed 2.1.323).
pub(super) fn started(id: &str) -> String {
    format!(
        "{}\n",
        json!({"type":"started","key":format!("v2:{id}"),"agentId":id,
                "label":format!("Synthetic {id}"),"phase":"Synthetic"})
    )
}

pub(super) fn result(id: &str) -> String {
    format!(
        "{}\n",
        json!({"type":"result","key":format!("v2:{id}"),"agentId":id,"result":"ignored","toolsUsed":1})
    )
}

/// A member transcript observed once, then evicted: returns the collector
/// with the header result and last observation kept.
pub(super) fn observed_then_evicted(path: &Path, first: &str) -> ClaudeCollector {
    fs::write(
        path,
        format!(
            "{}\n{first}",
            json!({"type":"user","sessionId":SESSION,"agentId":"child","timestamp":1500})
        ),
    )
    .unwrap();
    let mut collector = ClaudeCollector::new();
    let mut out = ProviderResult::default();
    collector.scan(
        path,
        StreamKind::Transcript,
        1,
        &mut Budget::default(),
        &mut out,
    );
    collector.streams.remove(path);
    collector
}

/// Records of this module, which name the subagent `child`, as the same of
/// the subagent `id`.
pub(super) fn of(id: &str, records: &str) -> String {
    records.replace(r#""agentId":"child""#, &format!(r#""agentId":"{id}""#))
}

pub(super) fn append(path: &Path, text: &str) {
    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

/// A share too small to read the burst in order, so the recent sample
/// skips history.
pub(super) fn small_share() -> Budget {
    Budget {
        remaining: 64 * 1024,
        entries: 0,
        files_left: MAX_FILES,
    }
}

/// A call record whose context is `input + 1`; ids of 4 characters and
/// 3-digit inputs keep records of equal length.
pub(super) fn sized_call(id: &str, input: u64, at: u64) -> String {
    format!(
        "{}\n",
        json!({"type":"assistant","sessionId":SESSION,"agentId":"child","timestamp":at,"message":{"id":id,"model":"synthetic-model",
                "content":[],"usage":{"input_tokens":input,"output_tokens":1}}})
    )
}

pub(super) fn header_line() -> String {
    format!(
        "{}\n",
        json!({"type":"user","sessionId":SESSION,"agentId":"child","timestamp":1500})
    )
}

pub(super) fn history_budget(bytes: usize) -> StartupBudget {
    let mut budget = roomy_startup();
    budget.history.remaining = bytes;
    budget.children.remaining = bytes;
    budget
}

impl StartupBudget {
    pub(super) fn bytes_read(&self) -> usize {
        [&self.headers, &self.history, &self.children]
            .map(|allowance| STARTUP_BYTES - allowance.remaining)
            .iter()
            .sum()
    }
}

pub(super) fn roomy_startup() -> StartupBudget {
    let mut budget = StartupBudget::default();
    budget.headers.time = BYTE_TEST_DEADLINE;
    budget.history.time = BYTE_TEST_DEADLINE;
    budget.children.time = BYTE_TEST_DEADLINE;
    budget
}

/// A call, a millisecond after the one before it in the test: no two of a
/// session are of the same moment.
pub(super) fn assistant(id: &str, input: u64) -> String {
    thread_local!(static AT: std::cell::Cell<u64> = const { std::cell::Cell::new(2000) });
    let at = AT.with(|at| at.replace(at.get() + 1));
    format!(
        "{}\n",
        json!({"type":"assistant","sessionId":SESSION,"agentId":"child","timestamp":at,"message":{"id":id,"model":"synthetic-model","content":[{"type":"text","text":"ignored"}],"usage":{"input_tokens":input,"cache_read_input_tokens":20,"cache_creation_input_tokens":50,"output_tokens":10}}})
    )
}

/// What a row wrote in the hour before the last of `passes`, and in all
/// since the first. Each has its minute and what was appended before it.
pub(super) fn wrote(passes: &[(u64, String)]) -> (Option<u64>, Option<u64>) {
    let f = Fixture::new();
    let path = transcript(&f, &[]);
    let mut collector = ClaudeCollector::new();
    let mut row = crate::output::Output::default();
    let mut since_start = None;
    for (minute, lines) in passes {
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(lines.as_bytes()).unwrap();
        let result = f.collect(&mut collector);
        let written = result.output_written.get(&result.agents[0].id);
        row.read(written, minute * 60_000);
        since_start = result.agents[0].usage.output_since_start;
    }
    (row.is_counted().then(|| row.hour(0).tokens), since_start)
}

pub(super) fn call_at(id: &str, minute: u64) -> String {
    call(id, minute * 60_000, "synthetic-model", 10)
}

pub(super) fn huge_first_record(path: &Path, bytes: usize, agent: &str, started: u64) {
    let mut file = File::create(path).unwrap();
    file.write_all(b"{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"")
        .unwrap();
    let block = [b'x'; 8192];
    let mut remaining = bytes;
    while remaining > 0 {
        let take = remaining.min(block.len());
        file.write_all(&block[..take]).unwrap();
        remaining -= take;
    }
    // All run identity fields deliberately follow the giant ignored value.
    write!(
        file,
        "\"}}]}},\"sessionId\":\"{SESSION}\",\"agentId\":\"{agent}\",\"timestamp\":{started}}}\n{}",
        assistant("fresh-after-huge", 5).replace(r#""child""#, &format!("\"{agent}\""))
    )
    .unwrap();
}

pub(super) fn register(f: &Fixture, value: serde_json::Value) {
    fs::create_dir_all(f.home.path.join("sessions")).unwrap();
    crate::providers::rewrite(
        &f.home
            .path
            .join(format!("sessions/{}.json", f.process.key.pid)),
        &value.to_string(),
    );
}

pub(super) fn transcript(f: &Fixture, records: &[String]) -> PathBuf {
    let path = f.project.join(format!("{SESSION}.jsonl"));
    fs::write(&path, records.concat()).unwrap();
    path
}

pub(super) fn call(id: &str, at: u64, model: &str, input: u64) -> String {
    format!(
        "{}\n",
        json!({"type":"assistant","sessionId":SESSION,"agentId":"child","timestamp":at,"message":{"id":id,"model":model,
                "content":[{"type":"text","text":"ignored"}],
                "usage":{"input_tokens":input,"cache_read_input_tokens":1000,"cache_creation_input_tokens":100,"output_tokens":10}}})
    )
}

pub(super) fn tool_call(id: &str, at: u64, tool: &str) -> String {
    let mut record: serde_json::Value =
        serde_json::from_str(&call(id, at, "synthetic", 300)).unwrap();
    record["message"]["content"] = json!([{"type":"tool_use","name":tool,"input":{}}]);
    format!("{record}\n")
}

pub(super) fn boundary(at: u64, post: u64) -> String {
    format!(
        "{}\n",
        json!({"type":"system","subtype":"compact_boundary","sessionId":SESSION,"agentId":"child","timestamp":at,"content":"ignored",
                "compactMetadata":{"trigger":"manual","preTokens":999_999,"postTokens":post,"preservedSegment":{"x":"y"}}})
    )
}

pub(super) fn filler(at: u64, bytes: usize) -> String {
    format!(
        "{}\n",
        json!({"type":"attachment","sessionId":SESSION,"agentId":"child","timestamp":at,"attachment":{"content":"x".repeat(bytes)}})
    )
}

/// Replays a fixture in the layout `tools/debug/capture.py` writes, built by
/// hand from invented IDs, sizes, times and usage counts.
pub(super) fn replay_fixture(
    name: &str,
) -> (ClaudeCollector, Home, ProcessInfo, serde_json::Value) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/claude")
        .join(name);
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("fixture.json")).unwrap()).unwrap();
    let process = &manifest["process"];
    let info = ProcessInfo {
        started_at_ms: process["started_at_ms"].as_u64().unwrap(),
        start_uncertainty_ms: process["start_uncertainty_ms"].as_u64().unwrap_or(0),
        rss_bytes: 1,
        provider_home: Some(crate::model::ProcessHome::Resolved(dir.join("claude"))),
        ..ProcessInfo::new(
            ProcessKey {
                pid: process["pid"].as_u64().unwrap() as u32,
                started: process["started"].as_u64().unwrap(),
            },
            process["executable"].as_str().unwrap(),
            process["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap().to_owned())
                .collect(),
        )
    };
    let mut collector = ClaudeCollector::new();
    let domain = &manifest["pid_domain"];
    if domain.is_object() {
        collector.domain = PidDomain {
            platform: if domain["platform"] == "linux" {
                "linux"
            } else {
                "win32"
            },
            host: domain["host"].as_str().map(str::to_owned),
            namespace: domain["namespace"].as_str().map(str::to_owned),
        };
    }
    let home = Home {
        label: "synthetic".into(),
        path: dir.join("claude"),
        origin: crate::model::Origin::Named,
    };
    (collector, home, info, manifest)
}

pub(super) fn api_error(fields: serde_json::Value) -> String {
    let mut record = json!({"type":"assistant","timestamp":3000,"isApiErrorMessage":true,
            "message":{"id":"error","model":"<synthetic>","content":[{"type":"text","text":"ignored"}]}});
    let fields = fields.as_object().unwrap().clone();
    record.as_object_mut().unwrap().extend(fields);
    format!("{record}\n")
}

/// Registers the session as `status` and reads its row.
pub(super) fn failure_as(
    f: &Fixture,
    collector: &mut ClaudeCollector,
    status: &str,
) -> (Activity, Option<TurnFailure>) {
    failure_since(f, collector, status, 4000)
}

pub(super) fn failure_since(
    f: &Fixture,
    collector: &mut ClaudeCollector,
    status: &str,
    since_ms: u64,
) -> (Activity, Option<TurnFailure>) {
    register(
        f,
        json!({"pid":55,"procStart":"900","sessionId":SESSION,"cwd":"/fixture","status":status,"statusUpdatedAt":since_ms}),
    );
    let agent = f.collect(collector).agents[0].clone();
    let of_error = agent.failure.map(|_| 3000);
    assert_eq!(agent.activity_since_ms, of_error.or(Some(since_ms)));
    (agent.activity, agent.failure)
}

/// A user's record so long that a pass that reads a transcript on from
/// `read` bytes ends just before its end.
pub(super) fn read_in_parts(content: &str, read: usize) -> String {
    let record = |content: &str| {
        format!(
            "{{\"type\":\"user\",\"timestamp\":3300,\"message\":{{\"content\":\"{content}\"}}}}\n"
        )
    };
    let rest = STREAM_READ_BYTES + 1 - read - record(content).len();
    record(&(content.to_owned() + &"x".repeat(rest)))
}
