//! Committed JSON samples in tests/fixtures/json/: the demo snapshot,
//! synthetic Linux and Windows snapshots that cover every identity case, a
//! synthetic explain report, a synthetic usage report and two recorded
//! conversations with `ttam query`. Every Claude, Codex, Antigravity and
//! Cursor row of the synthetic samples, every decision on them, and every account entry
//! but that of the provider no reader knows, is what TTAM's own
//! readers and account query service make of an invented machine
//! ([`world`]). The tests check that the files equal the current
//! serialization and validate against schemas/. Refresh them with
//! `TTAM_BLESS=1 cargo test json_samples`.
//!
//! Consumers can replay these files as fixtures, for example in a fake
//! `ttam` for their own tests.

mod world;

use super::schema_check::{EXPLAIN, LINES, SNAPSHOT, Schemas, USAGE, unsafe_integers};
use crate::explain::ExplainReport;
use crate::live_usage::Starts;
use crate::model::*;
use crate::usage::UsageReport;
use crate::wire::{SCHEMA_VERSION, boot_namespace_of, home_id_in_style, row_id_in};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::LazyLock;
use world::{Machine, Monitor, Pass};

const NOW: u64 = crate::demo::FROZEN_NOW_MS;
const MIN: u64 = 60_000;
const HOUR: u64 = 60 * MIN;
const DAY: u64 = 24 * HOUR;
const SESSION: &str = "11111111-2222-4333-8444-555555555555";
const THREADS: [&str; 3] = [
    "019a0000-0000-7000-8000-000000000001",
    "019a0000-0000-7000-8000-000000000002",
    "019a0000-0000-7000-8000-000000000003",
];

/// Paths, creation tokens, home IDs and row IDs in one platform's style.
#[derive(Clone, Copy)]
struct Style {
    windows: bool,
}

/// An invented Linux boot ID for the synthetic Linux sample.
const SYNTHETIC_BOOT_ID: &str = "cccccccc-3333-4333-8333-333333333333";

impl Style {
    /// Linux row IDs name the boot; a Windows FILETIME is absolute.
    fn boot(&self) -> Option<String> {
        (!self.windows).then(|| boot_namespace_of(SYNTHETIC_BOOT_ID))
    }
    fn path(&self, rel: &str) -> String {
        if self.windows {
            format!("C:\\Users\\synthetic\\{}", rel.replace('/', "\\"))
        } else {
            format!("/home/synthetic/{rel}")
        }
    }
    /// Linux start ticks, or a Windows creation FILETIME (beyond 2^53).
    fn key(&self, pid: u32, n: u64) -> ProcessKey {
        let base = if self.windows {
            134_388_558_000_000_000
        } else {
            98_765_000
        };
        ProcessKey {
            pid,
            started: base + n,
        }
    }
    fn home(&self, provider: Provider, label: &str, rel: &str, present: bool) -> HomeInfo {
        let path = self.path(rel);
        HomeInfo {
            id: home_id_in_style(provider, &path, self.windows),
            provider,
            label: label.into(),
            path,
            present: Some(present),
        }
    }
}

/// When the passes of the monitor that the standalone samples show finished,
/// and how long each took: every 30 seconds from 90 seconds before [`NOW`].
const STANDALONE: [(u64, u64); 4] = [
    (NOW - 90_000, 36),
    (NOW - 60_000, 33),
    (NOW - 30_000, 35),
    (NOW, 31),
];

/// The last pass of a monitor without usage queries on the invented
/// machine, in one platform's style, as `ttam stream --interval 30` shows
/// it in its fourth line. It has every identity case: a Claude session with
/// a subagent, a nested subagent and a workflow member; a second process
/// sharing that conversation; a Codex app server hosting a thread, its
/// spawned child thread and an unrelated thread; a configured home that is
/// missing; an Antigravity home with a conversation in an ACP server; and a
/// Cursor and a Grok home. The usage of the last three is read only by a
/// query. A subagent ended and the workflow member started during the passes
/// before.
fn record_standalone(windows: bool) -> Pass {
    let mut machine = Machine::new(windows);
    let mut monitor = Monitor::new(&machine, None);
    let mut last = None;
    for (index, &(captured, took)) in STANDALONE.iter().enumerate() {
        let generation = index as u64 + 1;
        let mut pass = monitor.pass(&mut machine, generation, captured, took, Starts::Nothing);
        monitor.events(&mut pass);
        last = Some(pass);
    }
    last.unwrap()
}

// Recording a run creates a private database and provider files. Share
// only the finished readings, after the temporary machine has gone away.
static LINUX: LazyLock<Pass> = LazyLock::new(|| record_standalone(false));
static WINDOWS: LazyLock<Pass> = LazyLock::new(|| record_standalone(true));

fn synthetic_snapshot(windows: bool) -> &'static Snapshot {
    if windows {
        &WINDOWS.snapshot
    } else {
        &LINUX.snapshot
    }
}

/// An explain report on the Windows-style standalone pass: the readers'
/// decisions and the collector's on the processes that own no row.
fn synthetic_explain() -> ExplainReport {
    crate::explain::report(&WINDOWS.snapshot, &WINDOWS.verdicts, None)
}

/// `ttam usage --json` on the Linux-style machine with more accounts: live
/// Claude and Codex readings, a Codex account at its weekly limit, the
/// missing home without a reading, an Antigravity account of three scoped
/// families, a Claude home whose own settings hand Claude Code a gateway, a
/// Codex account with only a monthly window, an Antigravity
/// home whose sign-in expired before any reading, one whose sign-in names
/// no account, a Cursor account with its share of the billing cycle and
/// that share's two parts, and a Grok account with the one weekly window of
/// a free account.
static ACCOUNT_USAGE: LazyLock<UsageReport> =
    LazyLock::new(|| Machine::new(false).with_more_accounts().usage_report());

/// When each pass of the synthetic `ttam query` run finished, after NOW,
/// and how long it took. The run starts as the standalone samples' monitor
/// makes its last pass, so its first pass finishes at NOW too. The fourth
/// request waits while the third is served, so pass 4 begins a millisecond
/// after pass 3 finished.
const PASSES: [(u64, u64); 4] = [(0, 512), (1_487, 486), (3_075, 474), (3_567, 491)];
/// The pass of the conversation with usage queries off: it starts when the
/// first pass of the other starts, begins to wait for one home 310 ms
/// later, and ends after 6,240 ms.
const STOOD_STILL: (u64, u64) = (310, 6_240);
const STOOD_STILL_PASS: (u64, u64) = (STOOD_STILL.1 - PASSES[0].1, STOOD_STILL.1);

/// When the providers answer the queries that pass 2 started.
fn queried_at() -> u64 {
    NOW + 2_400
}

/// The provider of the invented session that the recorded conversation
/// with usage on shows in its last snapshot: an ID that no real provider
/// has. A consumer treats the provider as an open set.
const UNKNOWN_PROVIDER: &str = "example";
/// The home of that session.
const UNKNOWN_HOME: &str = "example-5a3c0f9e21d47b68";

static QUERIED: LazyLock<Vec<Pass>> = LazyLock::new(|| conversation_passes(true, &PASSES, true));
static CACHED: LazyLock<Vec<Pass>> =
    LazyLock::new(|| conversation_passes(false, &[STOOD_STILL_PASS], false));

/// The passes of one synthetic run of `ttam query` on the Linux-style
/// machine, by a ttam that queries usage when `queried`, `count` passes
/// long. Between passes 1 and 2 a second workflow member starts, and
/// between passes 2 and 3 the root makes a request. Pass 2 permits live
/// usage, so with `queried` each account whose home is there is refreshing
/// in it and read live from pass 3, while the missing home is not asked.
/// With `unknown`, a session of [`UNKNOWN_PROVIDER`] starts before pass 4.
fn conversation_passes(queried: bool, timings: &[(u64, u64)], unknown: bool) -> Vec<Pass> {
    let mut machine = Machine::new(false);
    let answered: fn() -> u64 = queried_at;
    let mut monitor = Monitor::new(&machine, queried.then_some(answered));
    let mut passes = Vec::new();
    for (index, &(after, collection_ms)) in timings.iter().enumerate() {
        let generation = index as u64 + 1;
        let starts = if generation == 2 {
            Starts::Due
        } else {
            Starts::Nothing
        };
        let mut pass = monitor.pass(&mut machine, generation, NOW + after, collection_ms, starts);
        if unknown && generation == 4 {
            add_unknown_provider(&mut pass.snapshot);
        }
        monitor.events(&mut pass);
        passes.push(pass);
    }
    passes
}

/// Add to `s` a home, a session row, its process and an account of the
/// provider [`UNKNOWN_PROVIDER`], all typed as Claude's until
/// [`name_unknown_provider`] renames them in the line. The session started
/// after the pass before read the processes, so its process has no CPU rate
/// yet.
fn add_unknown_provider(s: &mut Snapshot) {
    let home = unknown_home();
    let row = unknown_row();
    s.resources.push(ResourceUsage {
        owner: row.owner,
        cpu_percent: None,
        rss_bytes: 96 * 1024 * 1024,
        cpu_history: Vec::new(),
    });
    s.agents.push(row);
    let at = NOW - 3 * MIN;
    s.account_usage.push(AccountUsage {
        provider: home.provider,
        home_id: home.id.clone(),
        profile: home.label.clone(),
        same_account: None,
        plan: Some("team".into()),
        windows: vec![crate::demo::window(
            None,
            12.0,
            300,
            Some(NOW + 3 * HOUR),
            at,
        )],
        observed_at_ms: Some(at),
        source: "cached synthetic usage reading".into(),
        note: None,
        status: AccountStatus::default(),
        reset_credits: None,
        output: None,
        sign_in: None,
    });
    s.homes.push(home);
}

fn unknown_home() -> HomeInfo {
    HomeInfo {
        id: UNKNOWN_HOME.into(),
        ..Style { windows: false }.home(Provider::Claude, UNKNOWN_PROVIDER, ".example", true)
    }
}

/// The session of [`UNKNOWN_PROVIDER`], built by hand: no reader of TTAM
/// reads such a provider, and the row is there to show a consumer one that
/// it does not know.
fn unknown_row() -> Agent {
    let style = Style { windows: false };
    let home = unknown_home();
    let owner = style.key(5150, 55);
    let conversation = Conversation::new(
        home.provider,
        home.id.clone(),
        "33333333-4444-4555-8666-777777777777",
    );
    Agent {
        id: row_id_in(style.boot().as_deref(), &conversation, owner, None),
        parent_id: None,
        kind: RowKind::Session,
        provider: home.provider,
        home_id: home.id.clone(),
        profile: home.label.clone(),
        conversation,
        child_id: None,
        liveness: Liveness::Confirmed,
        actions: &[],
        name: "synthetic-project".into(),
        owner,
        shared_with: None,
        activity: Activity::Idle,
        activity_source: "synthetic activity".into(),
        failure: None,
        error_id: None,
        waiting_for: None,
        activity_since_ms: Some(NOW + 3_000),
        timeline: Vec::new(),
        evidence: "synthetic evidence".into(),
        project: Some(style.path("worktrees/synthetic-worktree")),
        branch: Some("feature/synthetic".into()),
        worktree_of: Some(style.path("projects/synthetic-project")),
        surface: None,
        surface_source: None,
        model: Some("example-model-1".into()),
        effort: None,
        version: None,
        agent_type: None,
        last_activity_ms: Some(NOW + 3_000),
        last_tool: None,
        started_at_ms: Some(NOW + 2_900),
        usage: Usage::default(),
        notes: vec![],
        prompt: crate::model::Prompt::Seen,
    }
}

/// `line`, the line of a snapshot that [`add_unknown_provider`] added to,
/// with the provider of what that added renamed to [`UNKNOWN_PROVIDER`].
/// The typed model carries only the providers ttam reads, so a provider it
/// does not know can only be put into the line itself.
fn name_unknown_provider(line: String) -> String {
    let rename = |line: String, from: String, to: String, count: usize| {
        assert_eq!(line.matches(&from).count(), count, "{from}");
        line.replace(&from, &to)
    };
    let row = unknown_row().id;
    // The row, its conversation and the account; the home; the event that
    // the row was first observed.
    let line = rename(
        line,
        format!(r#""provider":"claude","home_id":"{UNKNOWN_HOME}""#),
        format!(r#""provider":"{UNKNOWN_PROVIDER}","home_id":"{UNKNOWN_HOME}""#),
        3,
    );
    let line = rename(
        line,
        format!(r#""id":"{UNKNOWN_HOME}","provider":"claude""#),
        format!(r#""id":"{UNKNOWN_HOME}","provider":"{UNKNOWN_PROVIDER}""#),
        1,
    );
    rename(
        line,
        format!(r#""provider":"claude","label":"synthetic-project","row_id":"{row}""#),
        format!(r#""provider":"{UNKNOWN_PROVIDER}","label":"synthetic-project","row_id":"{row}""#),
        1,
    )
}

/// One record of a recorded conversation with `ttam query`.
enum Turn {
    /// A line ttam writes on its standard output, without its line end.
    Ttam(String),
    /// A line the consumer writes on ttam's standard input.
    Consumer(&'static str),
    /// The consumer closes ttam's standard input.
    CloseInput,
    /// ttam exits with this code, having written nothing more.
    Exit(i32),
}

impl Turn {
    fn record(&self) -> String {
        let text = |text: &str| serde_json::to_string(text).unwrap();
        match self {
            Self::Ttam(line) => format!(r#"{{"from":"ttam","line":{}}}"#, text(line)),
            Self::Consumer(line) => format!(r#"{{"from":"consumer","line":{}}}"#, text(line)),
            Self::CloseInput => r#"{"from":"consumer","close":"input"}"#.into(),
            Self::Exit(code) => format!(r#"{{"from":"ttam","exit":{code}}}"#),
        }
    }
}

/// The two recorded conversations, each as a file of records: one ttam
/// with usage queries on, one whose configuration has them off. Consumers
/// replay them in their own test doubles.
fn conversations() -> Vec<(&'static str, Vec<Turn>)> {
    use crate::machine::lines::{self, ErrorCode, Received, Refusal, Request};
    let ttam = |line: String| Turn::Ttam(line.trim_end().to_owned());
    let id = |request: &str| match lines::parse(request.as_bytes()) {
        Received::Request(Request::Get(get)) => get.id,
        other => panic!("{request} is no get: {other:?}"),
    };
    let line = |request: &str, pass: &Pass, usage: UsageMode| {
        lines::snapshot(Some(id(request)), pass.settling, usage, &pass.snapshot)
    };
    let answer = |request: &str, pass: &Pass, usage: UsageMode| ttam(line(request, pass, usage));
    let on = &QUERIED;
    let off = &CACHED;
    let refused = |request: &str| match lines::parse(request.as_bytes()) {
        Received::Refused(refusal) => ttam(lines::error(refusal)),
        other => panic!("{request} is not refused: {other:?}"),
    };
    let hello = || ttam(lines::hello_of(Some("0123456789ab")));
    const GET_1: &str = r#"{"id":1,"type":"get","usage":"cached"}"#;
    const GET_2: &str = r#"{"id":2,"type":"get","usage":"live"}"#;
    const GET_3: &str = r#"{"id":3,"type":"get"}"#;
    const GET_4: &str = r#"{"id":4,"type":"get"}"#;
    const GET_5: &str = r#"{"id":5,"type":"get"}"#;
    const NOPE: &str = r#"{"id":6,"type":"nope"}"#;
    const NO_ID: &str = r#"{"type":"get"}"#;
    const NOT_JSON: &str = "not json";
    const END: &str = r#"{"type":"end"}"#;
    let usage_on = vec![
        hello(),
        Turn::Consumer(GET_1),
        answer(GET_1, &on[0], UsageMode::Cached),
        Turn::Consumer(GET_2),
        answer(GET_2, &on[1], UsageMode::Live),
        Turn::Consumer(GET_3),
        Turn::Consumer(GET_4),
        Turn::Consumer(GET_5),
        ttam(lines::error(Refusal {
            id: Some(id(GET_5)),
            code: ErrorCode::Busy,
        })),
        answer(GET_3, &on[2], UsageMode::Cached),
        ttam(name_unknown_provider(line(
            GET_4,
            &on[3],
            UsageMode::Cached,
        ))),
        Turn::Consumer(NOPE),
        refused(NOPE),
        Turn::Consumer(NO_ID),
        refused(NO_ID),
        Turn::Consumer(NOT_JSON),
        refused(NOT_JSON),
        Turn::Consumer(END),
        Turn::Exit(0),
    ];
    const LIVE_1: &str = r#"{"id":1,"type":"get","usage":"live"}"#;
    let stall = crate::watch::Stall::told(
        "codex:codex",
        off[0].snapshot.captured_at_ms - STOOD_STILL.1 + STOOD_STILL.0,
    );
    let usage_off = vec![
        hello(),
        Turn::Consumer(LIVE_1),
        ttam(lines::waiting(Some(id(LIVE_1)), &stall)),
        answer(LIVE_1, &off[0], UsageMode::Cached),
        Turn::CloseInput,
        Turn::Exit(0),
    ];
    vec![
        ("query-usage-on.jsonl", usage_on),
        ("query-usage-off.jsonl", usage_off),
    ]
}

/// Each sample as `ttam` prints it: pretty JSON in field order, then a
/// newline.
fn samples() -> Vec<(&'static str, &'static str, String)> {
    fn text(value: impl serde::Serialize) -> String {
        serde_json::to_string_pretty(&value).unwrap() + "\n"
    }
    vec![
        (
            "snapshot-demo.json",
            SNAPSHOT,
            text(crate::demo::snapshot_at(NOW)),
        ),
        (
            "snapshot-synthetic-linux.json",
            SNAPSHOT,
            text(synthetic_snapshot(false)),
        ),
        (
            "snapshot-synthetic-windows.json",
            SNAPSHOT,
            text(synthetic_snapshot(true)),
        ),
        ("explain-synthetic.json", EXPLAIN, text(synthetic_explain())),
        ("usage-synthetic.json", USAGE, text(&*ACCOUNT_USAGE)),
    ]
}

/// Identity invariants every snapshot keeps; see docs/json-schema.md. With
/// `queried`, usage queries were on.
pub(crate) fn assert_identity_rules(s: &Snapshot, queried: bool) {
    let rows: HashMap<&str, &Agent> = s.agents.iter().map(|a| (a.id.as_str(), a)).collect();
    assert_eq!(rows.len(), s.agents.len(), "row IDs are unique");
    let homes: HashSet<&str> = s.homes.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(homes.len(), s.homes.len(), "home IDs are unique");
    for a in &s.agents {
        assert_eq!(a.provider, a.conversation.provider, "{}", a.id);
        assert_eq!(a.home_id, a.conversation.home_id, "{}", a.id);
        assert!(
            homes.contains(a.home_id.as_str()),
            "{}: unlisted home",
            a.id
        );
        assert_eq!(a.kind == RowKind::Session, a.child_id.is_none(), "{}", a.id);
        let parent = a.parent_id.as_deref().map(|p| rows[p]);
        if a.child_id.is_some() {
            let parent = parent.expect("a child row has a parent row");
            assert_eq!(a.conversation, parent.conversation, "{}", a.id);
            assert_eq!(a.owner, parent.owner, "{}", a.id);
        }
    }
    assert_account_entries(&s.homes, &s.account_usage, queried);
}

/// The program gives one account entry to every home whose usage it reads,
/// also a home that is missing or beyond the bound of homes it reads: a
/// home of a provider that has a passive reader, and with usage queries on
/// every home. A provider without a passive reader keeps no usage cache, so
/// without queries its homes have none.
fn assert_account_entries(homes: &[HomeInfo], accounts: &[AccountUsage], queried: bool) {
    let mut read = 0;
    for home in homes {
        let entries = accounts
            .iter()
            .filter(|account| account.provider == home.provider && account.home_id == home.id)
            .count();
        let expected = usize::from(queried || crate::account_usage::reads_passively(home.provider));
        assert_eq!(entries, expected, "{}: account entries", home.label);
        read += entries;
    }
    assert_eq!(accounts.len(), read, "an account entry of no home");
}

#[test]
fn json_samples_match_the_committed_files_and_validate() {
    let schemas = Schemas::load();
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/json");
    let bless = std::env::var_os("TTAM_BLESS").is_some();
    let mut changed = Vec::new();
    for (name, schema, text) in samples() {
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        schemas.assert_valid(schema, None, &value);
        let mut unsafe_found = Vec::new();
        unsafe_integers(&value, name, &mut unsafe_found);
        assert!(unsafe_found.is_empty(), "{unsafe_found:?}");
        let path = dir.join(name);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
            if bless {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(&path, &text).unwrap();
            } else {
                changed.push(name);
            }
        }
    }
    assert!(
        changed.is_empty(),
        "JSON samples changed: {changed:?}; review and refresh with TTAM_BLESS=1 cargo test json_samples"
    );
}

/// The strict violations of a recorded line, read with
/// [`UNKNOWN_PROVIDER`] as a provider ttam knows: strict mode closes the
/// provider, which the published schema keeps open.
fn strict_errors(schemas: &Schemas, line: &serde_json::Value) -> Vec<String> {
    fn known(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(fields) => {
                for (key, field) in fields {
                    if key == "provider" && *field == UNKNOWN_PROVIDER {
                        *field = serde_json::json!("claude");
                    }
                    known(field);
                }
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(known),
            _ => {}
        }
    }
    let mut line = line.clone();
    known(&mut line);
    schemas.errors(LINES, None, &line)
}

#[test]
fn json_samples_include_the_query_conversations() {
    use crate::machine::lines::{self, Received};
    let schemas = Schemas::load();
    let published = Schemas::published();
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/json");
    let bless = std::env::var_os("TTAM_BLESS").is_some();
    let mut changed = Vec::new();
    for (name, turns) in conversations() {
        let mut text = String::new();
        for turn in &turns {
            match turn {
                Turn::Ttam(line) => {
                    let value: serde_json::Value = serde_json::from_str(line).unwrap();
                    published.assert_valid(LINES, None, &value);
                    let errors = strict_errors(&schemas, &value);
                    assert!(errors.is_empty(), "{name}: {errors:?}");
                    let mut unsafe_found = Vec::new();
                    unsafe_integers(&value, name, &mut unsafe_found);
                    assert!(unsafe_found.is_empty(), "{unsafe_found:?}");
                }
                Turn::Consumer(line) => {
                    assert_ne!(lines::parse(line.as_bytes()), Received::Blank, "{line}");
                }
                Turn::CloseInput | Turn::Exit(_) => {}
            }
            text.push_str(&turn.record());
            text.push('\n');
        }
        assert!(matches!(turns.first(), Some(Turn::Ttam(_))), "hello first");
        assert!(matches!(turns.last(), Some(Turn::Exit(0))), "a clean end");
        let path = dir.join(name);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
            if bless {
                std::fs::write(&path, &text).unwrap();
            } else {
                changed.push(name);
            }
        }
    }
    assert!(
        changed.is_empty(),
        "query conversations changed: {changed:?}; review and refresh with TTAM_BLESS=1 cargo test json_samples"
    );
}

/// A consumer computes ages against `captured_at_ms`, so no moment a
/// recorded pass observed lies after it.
#[test]
fn the_recorded_passes_observed_nothing_after_they_finished() {
    const OBSERVED: [&str; 7] = [
        "activity_since_ms",
        "at_ms",
        "last_activity_ms",
        "observed_at_ms",
        "context_observed_at_ms",
        "since_ms",
        "started_at_ms",
    ];
    fn later(value: &serde_json::Value, captured: u64, path: &str, found: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(fields) => {
                for (key, field) in fields {
                    let path = format!("{path}.{key}");
                    if OBSERVED.contains(&key.as_str())
                        && field.as_u64().is_some_and(|at| at > captured)
                    {
                        found.push(path.clone());
                    }
                    later(field, captured, &path, found);
                }
            }
            serde_json::Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    later(item, captured, &format!("{path}[{index}]"), found);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    for (name, turns) in conversations() {
        for turn in &turns {
            let Turn::Ttam(line) = turn else { continue };
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            if value["type"] != "snapshot" {
                continue;
            }
            let snapshot = &value["snapshot"];
            let captured = snapshot["captured_at_ms"].as_u64().unwrap();
            later(
                snapshot,
                captured,
                &format!("{name} {}", value["id"]),
                &mut found,
            );
        }
    }
    assert!(found.is_empty(), "later than captured_at_ms: {found:?}");
}

/// The conversation shows a consumer how a state that no provider dates gets
/// its time: from the pass that saw it begin, and from then on.
#[test]
fn the_recorded_passes_carry_the_time_a_state_began() {
    let passes = conversation_passes(true, &PASSES, false);
    let began = NOW + PASSES[1].0;
    for (name, activity) in [
        ("Port the parser", Activity::Idle),
        ("Run the tests", Activity::Working),
    ] {
        for pass in &passes[1..] {
            let agents = &pass.snapshot.agents;
            let agent = agents.iter().find(|a| a.name == name).unwrap();
            let state = (agent.activity, agent.activity_since_ms);
            assert_eq!(state, (activity, Some(began)), "{name}");
        }
    }
}

#[test]
fn the_lines_schema_accepts_a_session_and_an_account_of_a_provider_ttam_does_not_know() {
    let (name, turns) = &conversations()[0];
    let lines: Vec<serde_json::Value> = turns
        .iter()
        .filter_map(|turn| match turn {
            Turn::Ttam(line) if line.contains(UNKNOWN_PROVIDER) => {
                Some(serde_json::from_str(line).unwrap())
            }
            _ => None,
        })
        .collect();
    assert_eq!(lines.len(), 1, "{name}");
    let line = &lines[0];
    let snapshot = &line["snapshot"];
    let of_unknown = |list: &str| {
        snapshot[list]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["provider"] == UNKNOWN_PROVIDER)
            .count()
    };
    assert_eq!(
        (
            of_unknown("homes"),
            of_unknown("agents"),
            of_unknown("account_usage")
        ),
        (1, 1, 1)
    );
    Schemas::published().assert_valid(LINES, None, line);
    // Strict mode closes the provider, and finds nothing else in the line.
    let strict = Schemas::load();
    assert!(!strict.errors(LINES, None, line).is_empty());
    assert_eq!(strict_errors(&strict, line), Vec::<String>::new());
}

#[test]
fn the_lines_schema_rejects_drift() {
    let schemas = Schemas::load();
    let (_, turns) = &conversations()[0];
    let line = |index: usize| match &turns[index] {
        Turn::Ttam(line) => serde_json::from_str::<serde_json::Value>(line).unwrap(),
        _ => panic!("turn {index} is no ttam line"),
    };
    let (hello, answer, busy) = (line(0), line(2), line(8));
    type Edit = fn(&mut serde_json::Value);
    let broken: Vec<(&str, serde_json::Value, Edit)> = vec![
        ("another query version", hello.clone(), |v| {
            v["query_version"] = serde_json::json!(3)
        }),
        ("a hello without build", hello, |v| {
            v.as_object_mut().unwrap().remove("build");
        }),
        ("a string ID", answer.clone(), |v| {
            v["id"] = serde_json::json!("1")
        }),
        ("a snapshot without settling", answer.clone(), |v| {
            v.as_object_mut().unwrap().remove("settling");
        }),
        ("an unknown usage mode", answer.clone(), |v| {
            v["usage"] = serde_json::json!("sometimes")
        }),
        ("a snapshot of another schema version", answer, |v| {
            v["snapshot"]["schema_version"] = serde_json::json!(3)
        }),
        ("an unknown error code", busy.clone(), |v| {
            v["code"] = serde_json::json!("full")
        }),
        ("an unknown line type", busy, |v| {
            v["type"] = serde_json::json!("state")
        }),
    ];
    for (what, mut value, edit) in broken {
        assert!(schemas.errors(LINES, None, &value).is_empty(), "{what}");
        edit(&mut value);
        assert!(
            !schemas.errors(LINES, None, &value).is_empty(),
            "accepted {what}"
        );
    }
}

#[test]
fn json_samples_keep_the_identity_rules() {
    for (snapshot, queried) in [
        (&crate::demo::snapshot_at(NOW), true),
        (synthetic_snapshot(false), false),
        (synthetic_snapshot(true), false),
    ]
    .into_iter()
    .chain(QUERIED.iter().map(|p| (&p.snapshot, true)))
    .chain(CACHED.iter().map(|p| (&p.snapshot, false)))
    {
        assert_identity_rules(snapshot, queried);
        assert_eq!(snapshot.schema_version, SCHEMA_VERSION);
    }
    let usage = &ACCOUNT_USAGE;
    let homes: HashSet<_> = usage.homes.iter().map(|h| &h.id).collect();
    assert_eq!(homes.len(), usage.homes.len(), "home IDs are unique");
    assert_account_entries(&usage.homes, &usage.account_usage, true);
    assert!(!usage.complete());
}

#[test]
fn synthetic_samples_cover_every_identity_case() {
    for windows in [false, true] {
        let s = synthetic_snapshot(windows);
        let kinds: HashSet<_> = s.agents.iter().map(|a| a.kind).collect();
        assert_eq!(kinds.len(), 3);
        let of = |provider| -> Vec<&Agent> {
            s.agents.iter().filter(|a| a.provider == provider).collect()
        };
        let (claude, codex, antigravity) = (
            of(Provider::Claude),
            of(Provider::Codex),
            of(Provider::Antigravity),
        );
        // Children: distinct row IDs, the root's conversation.
        let root = claude[0];
        let children: Vec<_> = s.agents.iter().filter(|a| a.child_id.is_some()).collect();
        assert_eq!(children.len(), 3);
        for child in &children {
            assert_ne!(child.id, root.id);
            assert_eq!(child.conversation, root.conversation);
        }
        // The shared process has its own row in the same conversation.
        assert_eq!(claude[4].conversation, root.conversation);
        assert_ne!(claude[4].owner, root.owner);
        // A spawned Codex thread is its own conversation, linked by row ID.
        let (thread, spawned) = (codex[0], codex[1]);
        assert_ne!(spawned.conversation, thread.conversation);
        assert_eq!(spawned.parent_id.as_deref(), Some(thread.id.as_str()));
        assert_eq!(spawned.owner, thread.owner);
        assert_eq!(root.owner.started > crate::wire::MAX_SAFE_INTEGER, windows);
        // An Antigravity conversation in an ACP server, which a host started:
        // only Windows proves which.
        assert_eq!(antigravity.len(), 1);
        let surface = if windows { "t3-code" } else { "acp" };
        assert_eq!(antigravity[0].surface.as_deref(), Some(surface));
        assert_eq!(antigravity[0].kind, RowKind::Session);
    }
}

#[test]
fn schemas_require_every_field_and_strict_checks_reject_drift() {
    let schemas = Schemas::load();
    schemas.assert_every_property_required();
    let valid = serde_json::to_value(synthetic_snapshot(true)).unwrap();
    assert!(schemas.errors(SNAPSHOT, None, &valid).is_empty());
    type Edit = fn(&mut serde_json::Value);
    let broken: Vec<(&str, Edit)> = vec![
        ("numeric creation token", |v| {
            v["agents"][0]["owner"]["started"] = serde_json::json!(98_765_011_u64)
        }),
        ("unsafe integer", |v| {
            v["agents"][0]["usage"]["input_tokens"] = serde_json::json!(1_u64 << 53)
        }),
        ("undocumented field", |v| {
            v["agents"][0]["undocumented"] = serde_json::json!([])
        }),
        ("unknown action", |v| {
            v["agents"][0]["actions"] = serde_json::json!(["invented"])
        }),
        ("missing actions", |v| {
            v["agents"][0].as_object_mut().unwrap().remove("actions");
        }),
        ("missing field", |v| {
            v["agents"][0].as_object_mut().unwrap().remove("child_id");
        }),
        ("unknown enum value", |v| {
            v["agents"][0]["kind"] = serde_json::json!("team_member")
        }),
        ("wrong version", |v| {
            v["schema_version"] = serde_json::json!(1)
        }),
        ("non-canonical decimal", |v| {
            v["agents"][0]["owner"]["started"] = serde_json::json!("0123")
        }),
    ];
    for (what, edit) in broken {
        let mut value = valid.clone();
        edit(&mut value);
        assert!(
            !schemas.errors(SNAPSHOT, None, &value).is_empty(),
            "accepted a document with a {what}"
        );
    }
}

#[test]
fn decimal_strings_match_exactly_the_u64_domain() {
    let schemas = Schemas::load();
    let max = u64::MAX.to_string();
    let mut cases: Vec<(String, bool)> = [
        ("0", true),
        ("1", true),
        ("9007199254740993", true),
        ("10000000000000000000", true),
        ("18446744073709551615", true),
        ("18446744073709551616", false),
        ("18446744073709551620", false),
        ("99999999999999999999", false),
        ("100000000000000000000", false),
        ("", false),
        ("00", false),
        ("01", false),
        ("1\n", false),
        ("\n1", false),
        ("18446744073709551615\n", false),
        (" 1", false),
        ("+1", false),
        ("-1", false),
        ("1.0", false),
        ("\u{ff11}", false),
    ]
    .into_iter()
    .map(|(text, ok)| (text.to_owned(), ok))
    .collect();
    // One above (rejected) and one below (accepted) at every digit of the
    // maximum.
    for (i, digit) in max.bytes().enumerate() {
        let rest = max.len() - i - 1;
        let d = digit - b'0';
        if d < 9 {
            cases.push((format!("{}{}{}", &max[..i], d + 1, "0".repeat(rest)), false));
        }
        if d > 0 && !(i == 0 && d == 1) {
            cases.push((format!("{}{}{}", &max[..i], d - 1, "9".repeat(rest)), true));
        }
    }
    for (text, ok) in cases {
        let key = serde_json::json!({"pid": 1, "started": text});
        let valid = schemas
            .errors(SNAPSHOT, Some("ProcessKey"), &key)
            .is_empty();
        assert_eq!(valid, ok, "{text:?}");
    }
}

#[test]
fn no_integer_in_the_output_exceeds_the_javascript_safe_range() {
    // Saturate every integer the model can hold; the output must stay safe.
    let mut s = synthetic_snapshot(true).clone();
    s.captured_at_ms = u64::MAX;
    s.generation = u64::MAX;
    s.collection_ms = u64::MAX;
    for a in &mut s.agents {
        a.owner.started = u64::MAX;
        a.last_activity_ms = Some(u64::MAX);
        a.started_at_ms = Some(u64::MAX);
        let u = &mut a.usage;
        for field in [
            &mut u.input_tokens,
            &mut u.output_tokens,
            &mut u.cache_read_tokens,
            &mut u.cache_write_tokens,
            &mut u.context_tokens,
            &mut u.context_capacity,
            &mut u.stored_total_tokens,
            &mut u.observed_at_ms,
            &mut u.context_observed_at_ms,
            &mut u.output_since_start,
            &mut u.output_last_hour,
            &mut u.output_counted_since_ms,
        ] {
            *field = Some(u64::MAX);
        }
    }
    for r in &mut s.resources {
        r.rss_bytes = u64::MAX;
    }
    for h in &mut s.helpers {
        h.rss_bytes = u64::MAX;
    }
    for e in &mut s.events {
        e.at_ms = u64::MAX;
    }
    for usage in &mut s.account_usage {
        usage.observed_at_ms = Some(u64::MAX);
        usage.output = Some(AccountOutput {
            output_last_hour: u64::MAX,
            output_counted_since_ms: u64::MAX,
            sessions: vec![SessionOutput {
                row_id: "session".into(),
                output_last_hour: u64::MAX,
            }],
        });
        for window in &mut usage.windows {
            window.window_minutes = Some(u64::MAX);
            window.resets_at_ms = Some(u64::MAX);
            window.observed_at_ms = u64::MAX;
        }
    }
    let value = serde_json::to_value(&s).unwrap();
    let mut found = Vec::new();
    unsafe_integers(&value, "$", &mut found);
    assert!(found.is_empty(), "{found:?}");
    Schemas::load().assert_valid(SNAPSHOT, None, &value);
    // Optional values beyond the safe range become unknown, required ones
    // saturate, and identities keep every digit as strings.
    assert_eq!(
        value["agents"][0]["usage"]["input_tokens"],
        serde_json::Value::Null
    );
    assert_eq!(
        value["generation"],
        serde_json::json!(crate::wire::MAX_SAFE_INTEGER)
    );
    assert_eq!(
        value["agents"][0]["owner"]["started"],
        "18446744073709551615"
    );
}
