use super::*;
use crate::platform::process_label;
use crate::providers::t3_code::Paused;

#[test]
fn a_slow_view_can_finish_its_pass_and_pick_up_the_latest_without_copying() {
    let shared = LatestSnapshot::new(Snapshot::empty());
    let first = shared.current().unwrap();
    let old = Arc::downgrade(&first);
    for generation in 1..=2 {
        let mut next = Snapshot::empty();
        next.generation = generation;
        shared.publish(next).unwrap();
    }
    assert_eq!(first.generation, 0);
    let latest = shared.current().unwrap();
    assert_eq!(latest.generation, 2);
    assert!(Arc::ptr_eq(&latest, &shared.current().unwrap()));
    drop(first);
    assert!(old.upgrade().is_none());
}

#[test]
fn demo_resources_are_not_multiplied_by_sessions() {
    let s = crate::demo::snapshot();
    let owners: HashSet<_> = s.resources.iter().map(|r| r.owner).collect();
    assert_eq!(owners.len(), s.resources.len());
    assert!(s.resources.len() < s.agents.len());
}
/// A session with no prompt seen.
fn not_seen(id: &str, conversation: &str, pid: u32, parent: Option<&str>) -> Agent {
    Agent {
        prompt: Prompt::NotSeen(vec!["synthetic".into()]),
        ..crate::kill::test_support::row(id, conversation, pid, parent, RowKind::Session)
    }
}

/// A row with a child row in the pass has started a prompt, and so has
/// every row of a conversation that one of its rows shows started.
#[test]
fn a_child_row_or_a_row_of_the_conversation_shows_a_prompt() {
    let mut snapshot = Snapshot::empty();
    snapshot.agents = vec![
        not_seen("a", "shared", 10, None),
        Agent {
            prompt: Prompt::Seen,
            ..not_seen("b", "shared", 11, None)
        },
        not_seen("parent", "parent", 12, None),
        Agent {
            prompt: Prompt::Seen,
            ..not_seen("child", "child", 12, Some("parent"))
        },
        not_seen("c", "alone", 13, None),
    ];
    let mut verdicts = vec![
        Verdict::new(
            Provider::Claude,
            "session",
            VerdictStatus::Shown,
            "shown by",
        )
        .row(String::from("c")),
    ];
    History::default().settle(&mut snapshot, &mut verdicts);
    let ids = |rows: &[Agent]| rows.iter().map(|a| a.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&snapshot.agents), ["a", "b", "parent", "child"]);
    assert_eq!(ids(&snapshot.promptless), ["c"]);
    let decision = &verdicts[0];
    assert_eq!(
        (
            decision.status,
            decision.reason.as_str(),
            decision.row_id.as_deref()
        ),
        (VerdictStatus::Rejected, NO_PROMPT_SEEN, None)
    );
    assert_eq!(decision.details, ["shown by", "synthetic"]);
}

/// A prompt seen stays seen while its session is in the passes on the
/// same process; a session that left a pass is judged by its evidence
/// again when it comes back.
#[test]
fn a_prompt_seen_stays_seen_while_its_session_is_observed() {
    let mut history = History::default();
    let mut pass = |id: &str, prompt: Prompt| {
        let mut snapshot = Snapshot::empty();
        snapshot.agents = vec![Agent {
            prompt,
            ..not_seen(id, id, 10, None)
        }];
        history.settle(&mut snapshot, &mut []);
        history.observe(
            &snapshot.agents,
            1,
            false,
            &Held::default(),
            &Paused::default(),
        );
        (snapshot.agents.len(), snapshot.promptless.len())
    };
    let none = || Prompt::NotSeen(vec!["synthetic".into()]);
    assert_eq!(pass("a", none()), (0, 1));
    assert_eq!(pass("a", Prompt::Seen), (1, 0));
    assert_eq!(pass("a", none()), (1, 0));
    // A `/clear` put another session on the process.
    assert_eq!(pass("b", none()), (0, 1));
    assert_eq!(pass("a", none()), (0, 1));
}

/// An event names its row's model at the time. A row with no model yet,
/// as a session before its first reply, gives its event the first model
/// it reports; an event that names a model keeps it.
#[test]
fn an_event_names_the_first_model_its_row_reports() {
    let mut history = History::default();
    let mut pass = |at_ms: u64, row: Option<Option<&str>>| {
        let agents: Vec<Agent> = row
            .into_iter()
            .map(|model| Agent {
                prompt: Prompt::Seen,
                model: model.map(Into::into),
                effort: model.map(|_| "high".into()),
                ..not_seen("a", "a", 10, None)
            })
            .collect();
        history.observe(&agents, at_ms, false, &Held::default(), &Paused::default());
        history
            .events()
            .into_iter()
            .map(|e| (e.kind, e.model, e.effort))
            .collect::<Vec<_>>()
    };
    let named = |kind, model: &str| (kind, Some(model.to_owned()), Some("high".to_owned()));
    assert_eq!(pass(1, None), []);
    assert_eq!(pass(2, Some(None)), [(EventKind::Started, None, None)]);
    let started = named(EventKind::Started, "claude-opus-5-5");
    assert_eq!(
        pass(3, Some(Some("claude-opus-5-5"))),
        std::slice::from_ref(&started)
    );
    assert_eq!(
        pass(4, Some(Some("claude-sonnet-5-5"))),
        std::slice::from_ref(&started)
    );
    let ended = named(EventKind::Ended, "claude-sonnet-5-5");
    assert_eq!(pass(5, None), [ended, started]);
}

#[test]
fn duplicate_row_ids_keep_the_first_row_with_a_diagnostic() {
    let mut agents = crate::demo::snapshot().agents;
    let unique = agents.len();
    let mut copy = agents[0].clone();
    copy.name = "duplicate".into();
    agents.push(copy);
    let mut diagnostics = vec![];
    unique_rows(&mut agents, &mut diagnostics);
    assert_eq!(agents.len(), unique);
    assert!(agents.iter().all(|a| a.name != "duplicate"));
    assert_eq!(diagnostics.len(), 1);
    unique_rows(&mut agents, &mut diagnostics);
    assert_eq!(diagnostics.len(), 1);
}

/// A process that is gone, or another one with its PID, leaves no row and no
/// decision that its session is shown. A child whose parent went with it
/// stays, and says so.
#[test]
fn a_row_goes_with_its_process_and_its_children_say_so() {
    let pid = std::process::id();
    let started = crate::platform::creation_token(pid).unwrap().unwrap();
    let here = ProcessKey { pid, started };
    let gone = ProcessKey {
        started: started - 1,
        ..here
    };
    let row = |id: &str, owner, parent| Agent {
        owner,
        ..not_seen(id, id, pid, parent)
    };
    let mut snapshot = Snapshot::empty();
    snapshot.agents = vec![
        row("a", here, None),
        row("a", here, None),
        row("b", gone, None),
        row("c", here, Some("b")),
        row("d", here, Some("a")),
    ];
    let shown =
        |key| Verdict::new(Provider::Claude, "session", VerdictStatus::Shown, "by").process(key);
    let mut verdicts = [here, gone].map(shown);
    let owners = verify_owners(&mut snapshot, &mut verdicts);
    assert_eq!(owners, HashSet::from([here]));
    let rows = snapshot
        .agents
        .iter()
        .map(|a| (a.id.as_str(), a.parent_id.as_deref()));
    let rows: Vec<_> = rows.collect();
    assert_eq!(rows, [("a", None), ("c", None), ("d", Some("a"))]);
    assert_eq!(
        snapshot.agents[1].notes,
        ["Parent is not currently observed."]
    );
    assert_eq!(snapshot.unobserved_parents, HashSet::from(["c".to_owned()]));
    let statuses = verdicts.map(|verdict| verdict.status);
    assert_eq!(statuses, [VerdictStatus::Shown, VerdictStatus::Rejected]);
}

/// What a session writes between two passes is in its last hour.
#[test]
fn a_pass_counts_what_a_session_wrote_since_the_one_before() {
    const S: &str = "44444444-4444-4444-8444-444444444444";
    let tmp = tempfile::tempdir().unwrap();
    let home = made_home(tmp.path(), "home");
    let mut collector = Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
    let cli = FakeCli::start(Some(&home));
    cli.register(&home, S);
    let reply = |id: &str, at: u64, tokens: u64| {
        let usage = serde_json::json!({"input_tokens": 1, "output_tokens": tokens});
        let message =
            serde_json::json!({"id": id, "model": "synthetic", "content": [], "usage": usage});
        let record = serde_json::json!({"type": "assistant", "timestamp": at, "message": message});
        format!("{record}\n")
    };
    let first = reply("one", now_ms() - 1000, 100);
    transcript(&home, S, &first);
    // Nothing from before the minute of the first look counts.
    let looked_ms = pass(&mut collector, &[&cli]).captured_at_ms;
    transcript(&home, S, &(first + &reply("two", looked_ms, 7)));
    let snapshot = pass(&mut collector, &[&cli]);
    assert_eq!(snapshot.agents[0].usage.output_last_hour, Some(7));
}

/// Usage is shown as of when its windows were chosen, not when the scan
/// began: a window that reset in between is over.
#[test]
fn usage_is_shown_as_of_when_its_windows_were_chosen() {
    let now = now_ms();
    let mut snapshot = Snapshot::empty();
    snapshot.generation = 1;
    // The scan began four seconds ago. The five-hour window reset two
    // seconds ago, before the windows were chosen.
    snapshot.captured_at_ms = now - 4000;
    let mut reading = AccountReading::new(AccountUsage {
        provider: Provider::Claude,
        home_id: "claude-0000000000000001".into(),
        profile: "synthetic".into(),
        same_account: None,
        plan: None,
        windows: Vec::new(),
        observed_at_ms: Some(now - 10_000),
        source: "synthetic".into(),
        note: None,
        status: AccountStatus::default(),
        reset_credits: None,
        output: None,
        sign_in: None,
    });
    reading.observe(
        now - 10_000,
        [UsageWindow {
            scope: None,
            kind: WindowKind::Session,
            label: None,
            used_percent: 90.0,
            window_minutes: Some(300),
            resets_at_ms: Some(now - 2000),
            limited: None,
            observed_at_ms: now - 10_000,
            earlier: None,
        }],
    );
    show_usage(&mut snapshot, &[reading], &mut Paces::default(), now);
    assert_eq!(snapshot.usage_at_ms, Some(now));
    let row = &snapshot.account_usage[0];
    let five_hours = row.own(WindowKind::Session).unwrap();
    assert_eq!(row.windows.len(), 1);
    assert!(five_hours.current(snapshot.captured_at_ms) && !five_hours.current(now));
}

#[test]
fn home_infos_list_every_home_with_distinct_ids() {
    let tmp = tempfile::tempdir().unwrap();
    let home = |label: &str, dir: &str| Home {
        label: label.into(),
        path: tmp.path().join(dir),
        origin: crate::model::Origin::Named,
    };
    std::fs::create_dir(tmp.path().join(".codex-a")).unwrap();
    let settings = Settings {
        homes: PerProvider::from_fn(|provider| match provider {
            Provider::Claude => vec![home("claude", ".claude")],
            Provider::Codex => vec![home("a", ".codex-a"), home("a", ".codex_a")],
            Provider::Antigravity => vec![home("a", ".codex-a")],
            Provider::Cursor | Provider::Grok => Vec::new(),
        }),
        interval: Duration::from_secs(1),
        diagnostics: vec![],
        live_usage: Some(false),
        keychain: false,
        requests: true,
        programs: true,
        queries: PerProvider::default(),
    };
    let homes = home_infos(&settings.homes, &mut Looks::default());
    assert_eq!(homes.len(), 4);
    assert_eq!(homes[0].provider, Provider::Claude);
    assert_eq!(homes[0].present, Some(false));
    assert_eq!(
        (homes[1].present, homes[2].present),
        (Some(true), Some(false))
    );
    // One directory listed for two providers is two homes.
    assert_eq!(homes[3].provider, Provider::Antigravity);
    assert_eq!(homes[3].present, Some(true));
    let ids: HashSet<_> = homes.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(ids.len(), 4);
    assert_eq!(home_infos(&settings.homes, &mut Looks::default()), homes);
    assert!(
        homes
            .iter()
            .all(|h| std::path::Path::new(&h.path).is_absolute())
    );
}

fn synthetic_settings(claude: Vec<Home>) -> Settings {
    let mut homes = PerProvider::default();
    homes[Provider::Claude] = claude;
    Settings {
        homes,
        interval: Duration::from_secs(1),
        diagnostics: vec![],
        live_usage: Some(false),
        keychain: false,
        requests: true,
        programs: true,
        queries: PerProvider::default(),
    }
}

/// A live process this test started, presented as a Claude Code CLI with
/// the given home. Its real PID and creation identity pass verification.
struct FakeCli(std::process::Child, ProcessInfo);

impl FakeCli {
    fn start(home: Option<&Home>) -> Self {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "platform::tests::sleeper_child",
                "--ignored",
                "--test-threads=1",
            ])
            .env("TTAM_TEST_SLEEPER", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let started = crate::platform::creation_token(pid).unwrap().unwrap();
        let info = ProcessInfo {
            provider_home: home.map(|home| crate::model::ProcessHome::Resolved(home.path.clone())),
            ..ProcessInfo::new(ProcessKey { pid, started }, "/tools/claude", vec![])
        };
        Self(child, info)
    }
    /// Register `session` in a turn.
    fn register(&self, home: &Home, session: &str) {
        self.register_with(
            home,
            session,
            serde_json::json!({"status": "busy", "statusUpdatedAt": now_ms()}),
        );
    }

    /// Register `session` with the given fields besides its identity.
    fn register_with(&self, home: &Home, session: &str, fields: serde_json::Value) {
        let sessions = home.path.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let mut registration = serde_json::json!({
            "pid": self.1.key.pid,
            "procStart": self.1.key.started.to_string(),
            "sessionId": session,
        });
        registration
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        crate::providers::rewrite(
            &sessions.join(format!("{}.json", self.1.key.pid)),
            &registration.to_string(),
        );
    }
}

/// The transcript of a session that has started its first prompt: the
/// model's reply.
fn prompted(home: &Home, session: &str) {
    transcript(
        home,
        session,
        "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-synthetic-1\",\"content\":[]}}\n",
    );
}

/// A transcript of `session` that holds `records`.
fn transcript(home: &Home, session: &str, records: &str) {
    let project = home.path.join("projects").join("-synthetic");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join(format!("{session}.jsonl")), records).unwrap();
}

/// What Claude Code 2.1.330 writes in a transcript without a turn:
/// `user` records of a meta line, a local command and its output, a
/// tool result and a compaction summary, and a reply that came from no
/// request.
const NO_TURN: &str = concat!(
    "{\"type\":\"user\",\"isMeta\":true,\"message\":{\"content\":\"synthetic\"}}\n",
    "{\"type\":\"user\",\"message\":{\"content\":\"<command-name>/synthetic</command-name>\"}}\n",
    "{\"type\":\"user\",\"message\":{\"content\":\"<local-command-stdout>synthetic</local-command-stdout>\"}}\n",
    "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"content\":\"synthetic\"}]}}\n",
    "{\"type\":\"user\",\"isCompactSummary\":true,\"message\":{\"content\":\"synthetic\"}}\n",
    "{\"type\":\"assistant\",\"message\":{\"model\":\"<synthetic>\",\"content\":[]}}\n",
);

impl Drop for FakeCli {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One collection over `processes` with synthetic homes; the rows and
/// decisions about `key`.
fn decisions_about(
    collector: &mut Collector,
    processes: Vec<ProcessInfo>,
    key: ProcessKey,
) -> (Vec<Agent>, Vec<Verdict>) {
    let snapshot = collector.collect_from(
        ProcessSnapshot {
            processes,
            ..ProcessSnapshot::default()
        },
        Instant::now(),
        UsageMode::Live,
    );
    let rows = snapshot
        .agents
        .into_iter()
        .filter(|row| row.owner == key)
        .collect();
    let verdicts = collector
        .verdicts()
        .iter()
        .filter(|v| v.process == Some(key))
        .cloned()
        .collect();
    (rows, verdicts)
}

fn made_home(root: &std::path::Path, label: &str) -> Home {
    let path = root.join(label);
    std::fs::create_dir_all(&path).unwrap();
    Home {
        label: label.into(),
        path: std::fs::canonicalize(&path).unwrap(),
        origin: crate::model::Origin::Named,
    }
}

/// `count` registrations of processes that do not run, named to sort
/// before any real PID's registration.
fn earlier_registrations(home: &Home, count: usize) {
    let sessions = home.path.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    for n in 0..count {
        std::fs::write(
            sessions.join(format!("0{n:05}.json")),
            serde_json::json!({
                "pid": 4_000_000 + n,
                "procStart": "1",
                "sessionId": "77777777-7777-4777-8777-777777777777",
            })
            .to_string(),
        )
        .unwrap();
    }
}

/// Claude Code registers the process of a usage query like a session.
/// It is still no row, no event and no session in any output, only a
/// helper that says what it is, while the same process without the
/// marker would be the registered session.
#[test]
fn a_registered_usage_query_is_a_helper_and_never_a_session() {
    const S: &str = "33333333-3333-4333-8333-333333333333";
    let tmp = tempfile::tempdir().unwrap();
    let home = made_home(tmp.path(), "home");
    let mut collector = Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
    let cli = FakeCli::start(Some(&home));
    cli.register(&home, S);
    let key = cli.1.key;
    let pass = |collector: &mut Collector, processes, usage_queries| {
        collector.collect_from(
            ProcessSnapshot {
                processes,
                usage_queries,
                ..ProcessSnapshot::default()
            },
            Instant::now(),
            UsageMode::Live,
        )
    };
    for _ in 0..2 {
        let snapshot = pass(&mut collector, vec![], vec![cli.1.clone()]);
        assert!(snapshot.agents.is_empty(), "{:?}", snapshot.agents);
        assert!(snapshot.events.is_empty(), "{:?}", snapshot.events);
        assert!(snapshot.owners.is_empty());
        let helpers: Vec<_> = snapshot
            .helpers
            .iter()
            .map(|h| (h.owner, h.label.as_str(), h.provider))
            .collect();
        assert_eq!(helpers, [(key, USAGE_QUERY_LABEL, Some(Provider::Claude))]);
        let decisions: Vec<_> = collector
            .verdicts()
            .iter()
            .filter(|v| v.process == Some(key))
            .map(|v| (v.status, v.reason.as_str()))
            .collect();
        assert_eq!(
            decisions,
            [(
                VerdictStatus::Rejected,
                "marked as a usage query of a TTAM instance (TTAM_USAGE_QUERY=1 in its environment), never an agent session"
            )]
        );
    }
    let snapshot = pass(&mut collector, vec![cli.1.clone()], vec![]);
    let sessions: Vec<_> = snapshot
        .agents
        .iter()
        .map(|row| (row.owner, row.conversation.session_id.as_str()))
        .collect();
    assert_eq!(sessions, [(key, S)]);
}

/// One pass over `processes` with no usage queries.
fn pass(collector: &mut Collector, processes: &[&FakeCli]) -> Snapshot {
    collector.collect_from(
        ProcessSnapshot {
            processes: processes.iter().map(|cli| cli.1.clone()).collect(),
            ..ProcessSnapshot::default()
        },
        Instant::now(),
        UsageMode::Cached,
    )
}

/// The kinds of the events a pass added, given how many there were.
fn new_events(snapshot: &Snapshot, before: &mut usize) -> Vec<EventKind> {
    let added = snapshot.events.len() - *before;
    *before = snapshot.events.len();
    snapshot.events[..added].iter().map(|e| e.kind).collect()
}

/// A session with no prompt seen is a helper that says so: no row, no
/// decision on its process but that one, and no event, whatever its
/// registration shows short of a turn and its transcript short of a
/// request to the model. A probe that lives for a moment leaves nothing
/// else. The first prompt makes the session a row, which
/// is when EVENTS says it started.
#[test]
fn a_session_with_no_prompt_seen_is_a_helper_and_no_event() {
    const S: &str = "44444444-4444-4444-8444-444444444444";
    const PROBE: &str = "55555555-5555-4555-8555-555555555555";
    let tmp = tempfile::tempdir().unwrap();
    let home = made_home(tmp.path(), "home");
    let mut collector = Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
    let (cli, probe) = (FakeCli::start(Some(&home)), FakeCli::start(Some(&home)));
    cli.register_with(&home, S, serde_json::json!({}));
    transcript(&home, S, NO_TURN);
    // Claude Code 2.1.330 gives a process `idle` as it starts.
    let start = now_ms();
    probe.register_with(
        &home,
        PROBE,
        serde_json::json!({"status": "idle", "startedAt": start, "statusUpdatedAt": start - 5}),
    );
    for processes in [&[&cli, &probe][..], &[&cli]] {
        let snapshot = pass(&mut collector, processes);
        assert!(snapshot.agents.is_empty(), "{:?}", snapshot.agents);
        assert!(snapshot.events.is_empty(), "{:?}", snapshot.events);
        let helpers: Vec<_> = snapshot
            .helpers
            .iter()
            .map(|h| (h.owner, h.label.clone(), h.detail.as_deref(), h.provider))
            .collect();
        let expected: Vec<_> = processes
            .iter()
            .map(|p| {
                let label = process_label(&p.1);
                (
                    p.1.key,
                    label,
                    Some("no prompt seen"),
                    Some(Provider::Claude),
                )
            })
            .collect();
        assert_eq!(helpers, expected);
    }
    let decisions: Vec<_> = collector
        .verdicts()
        .iter()
        .filter(|v| v.process == Some(cli.1.key))
        .map(|v| (v.status, v.reason.as_str()))
        .collect();
    assert_eq!(decisions, [(VerdictStatus::Rejected, NO_PROMPT_SEEN)]);
    prompted(&home, S);
    let snapshot = pass(&mut collector, &[&cli]);
    assert!(snapshot.helpers.is_empty(), "{:?}", snapshot.helpers);
    let rows: Vec<_> = snapshot.agents.iter().map(|a| a.id.clone()).collect();
    assert_eq!(rows.len(), 1);
    let events: Vec<_> = snapshot
        .events
        .iter()
        .map(|e| (e.kind, e.row_id.clone()))
        .collect();
    assert_eq!(events, [(EventKind::Started, Some(rows[0].clone()))]);
}

/// Each source of evidence of a Claude prompt makes the session a row on
/// its own, with one `started` event: a reply in its transcript, `busy`
/// in its registration, and for a process that keeps no transcript
/// `idle` updated after its start. A late `idle` of a process that keeps
/// a transcript and a `--resume` of the session are no evidence.
#[test]
fn each_source_of_a_prompt_alone_makes_a_row() {
    const S: &str = "66666666-6666-4666-8666-666666666666";
    let start = now_ms() - 60_000;
    let idle =
        serde_json::json!({"status": "idle", "startedAt": start, "statusUpdatedAt": start - 5});
    let late =
        serde_json::json!({"status": "idle", "startedAt": start, "statusUpdatedAt": start + 4_000});
    let busy = serde_json::json!({"status": "busy"});
    let probe: &[&str] = &["claude", "--print", "--no-session-persistence"];
    let sources: [(&str, &[&str], serde_json::Value, bool, bool); 7] = [
        ("transcript", &["claude"], idle.clone(), true, true),
        ("busy", &["claude"], busy.clone(), false, true),
        ("busy without a transcript", probe, busy, false, true),
        (
            "idle after a turn without a transcript",
            probe,
            late.clone(),
            false,
            true,
        ),
        (
            "idle from the start without a transcript",
            probe,
            idle.clone(),
            false,
            false,
        ),
        ("idle after the start", &["claude"], late, false, false),
        (
            "resume",
            &["claude", "--resume", S],
            idle.clone(),
            false,
            false,
        ),
    ];
    for (source, args, registration, transcript, row) in sources {
        let tmp = tempfile::tempdir().unwrap();
        let home = made_home(tmp.path(), "home");
        let mut collector =
            Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
        let mut cli = FakeCli::start(Some(&home));
        cli.register_with(&home, S, idle.clone());
        let mut events = 0;
        pass(&mut collector, &[]);
        let snapshot = pass(&mut collector, &[&cli]);
        assert!(snapshot.agents.is_empty(), "{source}");
        assert_eq!(new_events(&snapshot, &mut events), [], "{source}");
        cli.1.args = args.iter().map(|a| (*a).to_owned()).collect();
        cli.register_with(&home, S, registration);
        if transcript {
            prompted(&home, S);
        }
        let snapshot = pass(&mut collector, &[&cli]);
        assert_eq!(snapshot.agents.len(), usize::from(row), "{source}");
        let started: &[EventKind] = if row { &[EventKind::Started] } else { &[] };
        assert_eq!(new_events(&snapshot, &mut events), started, "{source}");
    }
}

/// Claude Code 2.1.330 keeps a registration's status when `/clear` gives
/// the process another session. The new session is a helper until its
/// own turn, both for a collector that saw the change and for one that
/// started after it.
#[test]
fn a_status_kept_from_the_session_before_shows_no_prompt() {
    const BEFORE: &str = "99999999-9999-4999-8999-999999999999";
    const AFTER: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let tmp = tempfile::tempdir().unwrap();
    let home = made_home(tmp.path(), "home");
    let mut collector = Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
    let cli = FakeCli::start(Some(&home));
    let start = now_ms() - 60_000;
    let ended =
        serde_json::json!({"status": "idle", "startedAt": start, "statusUpdatedAt": start + 4_000});
    cli.register_with(&home, BEFORE, ended.clone());
    prompted(&home, BEFORE);
    pass(&mut collector, &[]);
    let snapshot = pass(&mut collector, &[&cli]);
    let sessions = |snapshot: &Snapshot| {
        snapshot
            .agents
            .iter()
            .map(|a| a.conversation.session_id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(sessions(&snapshot), [BEFORE]);
    cli.register_with(&home, AFTER, ended);
    transcript(&home, AFTER, NO_TURN);
    let mut fresh = Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
    pass(&mut fresh, &[]);
    for collector in [&mut collector, &mut fresh] {
        let snapshot = pass(collector, &[&cli]);
        assert!(snapshot.agents.is_empty(), "{:?}", snapshot.agents);
        assert_eq!(snapshot.helpers.len(), 1);
    }
    prompted(&home, AFTER);
    for collector in [&mut collector, &mut fresh] {
        assert_eq!(sessions(&pass(collector, &[&cli])), [AFTER]);
    }
}

/// A pass in which no source can be read keeps a row a row and a helper
/// a helper, with no event; a row ends with its process.
#[test]
fn a_pass_that_reads_no_source_changes_no_row_or_helper() {
    const ROW: &str = "77777777-7777-4777-8777-777777777777";
    const HELPER: &str = "88888888-8888-4888-8888-888888888888";
    let tmp = tempfile::tempdir().unwrap();
    let home = made_home(tmp.path(), "home");
    let mut collector = Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
    let (row, helper) = (FakeCli::start(Some(&home)), FakeCli::start(Some(&home)));
    row.register_with(&home, ROW, serde_json::json!({}));
    prompted(&home, ROW);
    helper.register_with(&home, HELPER, serde_json::json!({}));
    let mut events = 0;
    pass(&mut collector, &[]);
    let shown = |snapshot: &Snapshot| {
        (
            snapshot.agents.iter().map(|a| a.owner).collect::<Vec<_>>(),
            snapshot.helpers.iter().map(|h| h.owner).collect::<Vec<_>>(),
        )
    };
    let snapshot = pass(&mut collector, &[&row, &helper]);
    assert_eq!(shown(&snapshot), (vec![row.1.key], vec![helper.1.key]));
    assert_eq!(new_events(&snapshot, &mut events), [EventKind::Started]);
    // Its project folders are gone, so no transcript can be read.
    std::fs::remove_dir_all(home.path.join("projects")).unwrap();
    let snapshot = pass(&mut collector, &[&row, &helper]);
    assert_eq!(shown(&snapshot), (vec![row.1.key], vec![helper.1.key]));
    assert_eq!(new_events(&snapshot, &mut events), []);
    let snapshot = pass(&mut collector, &[&helper]);
    assert_eq!(new_events(&snapshot, &mut events), [EventKind::Ended]);
    let snapshot = pass(&mut collector, &[]);
    assert_eq!(new_events(&snapshot, &mut events), []);
}

/// A registration that cannot be read for a pass neither ends its row nor
/// starts it again, and the row keeps the prompt it showed before.
#[test]
fn a_registration_unreadable_for_a_pass_neither_ends_nor_starts_its_row() {
    const S: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let tmp = tempfile::tempdir().unwrap();
    let home = made_home(tmp.path(), "home");
    let mut collector = Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
    let cli = FakeCli::start(Some(&home));
    cli.register(&home, S);
    transcript(&home, S, NO_TURN);
    let mut events = 0;
    pass(&mut collector, &[]);
    let snapshot = pass(&mut collector, &[&cli]);
    assert_eq!(snapshot.agents.len(), 1);
    assert_eq!(new_events(&snapshot, &mut events), [EventKind::Started]);
    let registration = home
        .path
        .join("sessions")
        .join(format!("{}.json", cli.1.key.pid));
    std::fs::write(&registration, "{").unwrap();
    let snapshot = pass(&mut collector, &[&cli]);
    assert!(snapshot.agents.is_empty(), "{:?}", snapshot.agents);
    assert_eq!(new_events(&snapshot, &mut events), []);
    // No longer in a turn: only the prompt seen before makes it a row.
    cli.register_with(&home, S, serde_json::json!({}));
    let snapshot = pass(&mut collector, &[&cli]);
    assert_eq!(snapshot.agents.len(), 1, "{:?}", snapshot.promptless);
    assert_eq!(new_events(&snapshot, &mut events), []);
    let snapshot = pass(&mut collector, &[]);
    assert_eq!(new_events(&snapshot, &mut events), [EventKind::Ended]);
}

#[test]
fn an_unreadable_registration_in_another_home_does_not_end_a_live_session() {
    const S: &str = "11111111-1111-4111-8111-111111111111";
    let tmp = tempfile::tempdir().unwrap();
    let a = made_home(tmp.path(), "a");
    let b = made_home(tmp.path(), "b");
    let mut collector = Collector::new(
        synthetic_settings(vec![a.clone(), b.clone()]),
        Admission::Queued,
    );
    let cli = FakeCli::start(None);
    cli.register(&a, S);
    transcript(&a, S, NO_TURN);
    let first = pass(&mut collector, &[&cli]);
    assert_eq!(first.agents.len(), 1);
    let id = &first.agents[0].id;

    // The environment does not name a home. While B might also
    // register this process, it cannot be placed even in intact A.
    let sessions = b.path.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let broken = sessions.join("123456.json");
    std::fs::write(&broken, "{").unwrap();
    for _ in 0..2 {
        let held = pass(&mut collector, &[&cli]);
        assert!(held.agents.is_empty());
        assert_eq!(events_of(&held, id), []);
    }

    // Its turn has finished. Only the prompt seen before B failed
    // makes it a row again.
    cli.register_with(&a, S, serde_json::json!({}));
    std::fs::remove_file(&broken).unwrap();
    let back = pass(&mut collector, &[&cli]);
    assert_eq!(back.agents.len(), 1, "{:?}", back.promptless);
    assert_eq!(&back.agents[0].id, id);
    assert_eq!(events_of(&back, id), []);

    // The unreadable file cannot hide the exit of the process.
    std::fs::write(&broken, "{").unwrap();
    assert_eq!(events_of(&pass(&mut collector, &[&cli]), id), []);
    assert_eq!(
        events_of(&pass(&mut collector, &[]), id),
        [EventKind::Ended]
    );
}

#[test]
fn an_unreadable_child_holds_only_its_branch_of_the_event_history() {
    use std::fs;

    const S: &str = "11111111-1111-4111-8111-111111111111";
    let tmp = tempfile::tempdir().unwrap();
    let home = made_home(tmp.path(), "home");
    let mut collector = Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
    let mut cli = FakeCli::start(Some(&home));
    cli.1.started_at_ms = 1000;
    cli.register(&home, S);
    prompted(&home, S);
    let dir = home
        .path
        .join("projects/-synthetic")
        .join(S)
        .join("subagents");
    fs::create_dir_all(&dir).unwrap();
    for (id, parent) in [("one", None), ("two", Some("one")), ("other", None)] {
        let meta = serde_json::json!({"finished":false, "parentAgentId":parent});
        let header = serde_json::json!({"type":"user","sessionId":S,
            "agentId":id,"timestamp":1600,"parentAgentId":parent});
        fs::write(dir.join(format!("agent-{id}.meta.json")), meta.to_string()).unwrap();
        fs::write(dir.join(format!("agent-{id}.jsonl")), format!("{header}\n")).unwrap();
    }
    let first = pass(&mut collector, &[&cli]);
    let id = |child: &str| {
        first
            .agents
            .iter()
            .find(|a| a.child_id.as_deref() == Some(child))
            .unwrap()
            .id
            .as_str()
    };
    let path = dir.join("agent-one.jsonl");
    let parked = dir.join("parked");
    fs::rename(&path, &parked).unwrap();
    fs::write(dir.join("agent-other.meta.json"), r#"{"finished":true}"#).unwrap();
    for _ in 0..2 {
        let held = pass(&mut collector, &[&cli]);
        assert_eq!(held.agents.len(), 1);
        assert_eq!(events_of(&held, id("other")), [EventKind::Ended]);
        assert_eq!(events_of(&held, id("one")), []);
        assert_eq!(events_of(&held, id("two")), []);
    }
    fs::rename(&parked, &path).unwrap();
    let back = pass(&mut collector, &[&cli]);
    assert_eq!(back.agents.len(), 3);
    assert_eq!(events_of(&back, id("one")), []);
    assert_eq!(events_of(&back, id("two")), []);

    fs::rename(&path, &parked).unwrap();
    // A different identity ends the branch even when the nested
    // transcript itself is still unreadable.
    fs::rename(dir.join("agent-two.jsonl"), dir.join("held")).unwrap();
    pass(&mut collector, &[&cli]);
    let changed = fs::read_to_string(parked).unwrap().replace("one", "new");
    fs::write(path, changed).unwrap();
    let gone = pass(&mut collector, &[&cli]);
    assert_eq!(gone.agents.len(), 1);
    assert_eq!(events_of(&gone, id("one")), [EventKind::Ended]);
    assert_eq!(events_of(&gone, id("two")), [EventKind::Ended]);
}

#[test]
fn an_incomplete_registration_pass_places_no_process_by_absence() {
    const S1: &str = "11111111-1111-4111-8111-111111111111";
    const S2: &str = "22222222-2222-4222-8222-222222222222";
    let tmp = tempfile::tempdir().unwrap();
    let (real, copy) = (made_home(tmp.path(), "real"), made_home(tmp.path(), "copy"));
    let mut collector = Collector::new(
        synthetic_settings(vec![real.clone(), copy.clone()]),
        Admission::Queued,
    );
    // Its environment is unknown. The copy registers it as S1; the real
    // home registers it as S2, behind more registrations than two
    // cycles read.
    let cli = FakeCli::start(None);
    earlier_registrations(&real, 2 * 128);
    cli.register(&real, S2);
    cli.register(&copy, S1);
    for cycle in 1..=3 {
        let (rows, verdicts) = decisions_about(&mut collector, vec![cli.1.clone()], cli.1.key);
        assert!(rows.is_empty(), "cycle {cycle}: {rows:?}");
        assert_eq!(verdicts.len(), 1, "cycle {cycle}: {verdicts:?}");
        assert_eq!(verdicts[0].status, VerdictStatus::Unknown);
        let expected = if cycle < 3 { "incomplete" } else { "2 homes" };
        assert!(
            verdicts[0].reason.contains(expected),
            "cycle {cycle}: {verdicts:?}"
        );
        assert_eq!(collector.settling(), cycle < 3, "cycle {cycle}");
    }
}

#[test]
fn startup_arguments_are_not_used_while_the_registration_pass_is_incomplete() {
    const S1: &str = "11111111-1111-4111-8111-111111111111";
    const S2: &str = "22222222-2222-4222-8222-222222222222";
    let tmp = tempfile::tempdir().unwrap();
    let home = made_home(tmp.path(), "home");
    let mut collector = Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
    // Started with S1, since resumed to S2, which its registration names
    // behind more registrations than one cycle reads.
    let mut cli = FakeCli::start(Some(&home));
    cli.1.args = vec!["--session-id".into(), S1.into()];
    earlier_registrations(&home, 128);
    cli.register(&home, S2);
    // A nonstandard name keeps this registration outside the first
    // pass even when the process's usual <pid>.json would go first.
    let sessions = home.path.join("sessions");
    std::fs::rename(
        sessions.join(format!("{}.json", cli.1.key.pid)),
        sessions.join("resumed.json"),
    )
    .unwrap();
    let (rows, verdicts) = decisions_about(&mut collector, vec![cli.1.clone()], cli.1.key);
    assert!(rows.is_empty(), "{rows:?}");
    assert_eq!(verdicts.len(), 1, "{verdicts:?}");
    assert_eq!(verdicts[0].status, VerdictStatus::Unknown);
    assert!(verdicts[0].reason.contains("incomplete"), "{verdicts:?}");
    let (rows, _) = decisions_about(&mut collector, vec![cli.1.clone()], cli.1.key);
    let sessions: Vec<&str> = rows
        .iter()
        .filter(|row| row.child_id.is_none())
        .map(|row| row.conversation.session_id.as_str())
        .collect();
    assert_eq!(sessions, [S2]);
}

#[test]
fn a_missing_home_is_noted_only_while_it_is_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let home = Home {
        label: "later".into(),
        path: tmp.path().join("later"),
        origin: crate::model::Origin::Named,
    };
    let mut collector = Collector::new(synthetic_settings(vec![home.clone()]), Admission::Queued);
    let cycle = |collector: &mut Collector| {
        let snapshot =
            collector.collect_from(ProcessSnapshot::default(), Instant::now(), UsageMode::Live);
        let noted = snapshot
            .diagnostics
            .iter()
            .any(|d| d.source == "claude:later" && d.message.contains("not present"));
        (snapshot.homes[0].present, noted)
    };
    assert_eq!(cycle(&mut collector), (Some(false), true));
    std::fs::create_dir_all(&home.path).unwrap();
    assert_eq!(cycle(&mut collector), (Some(true), false));
    assert_eq!(cycle(&mut collector), (Some(true), false));
}

/// What was written before a home was found signed in to another account is
/// not told of that one, also where the session has ended, and nothing is
/// while nobody can tell the account.
#[test]
fn an_account_has_nothing_of_the_one_before_it() {
    let tmp = tempfile::tempdir().unwrap();
    let share = tmp.path().join("share");
    let away = tmp.path().join("away");
    let home = made_home(&share, "codex");
    let sign_in = |id: &str| {
        let saved = serde_json::json!({ "tokens": { "account_id": id } });
        std::fs::write(home.path.join("auth.json"), saved.to_string()).unwrap();
    };
    sign_in("synthetic-account");
    let mut settings = synthetic_settings(vec![]);
    settings.homes[Provider::Codex] = vec![home.clone()];
    let mut collector = Collector::new(settings, Admission::Queued);
    collector.sign_ins = crate::sign_in::SignIns::new(None, None);
    let read_ms = now_ms() - 600_000;
    for (at_ms, tokens) in [(read_ms, 0), (read_ms + 1_000, 600)] {
        let session = crate::model::RowKind::Session;
        let mut row = crate::kill::test_support::row("session", "session", 30, None, session);
        (row.provider, row.home_id) = (Provider::Codex, home.id(Provider::Codex));
        let mut snapshot = Snapshot::empty();
        (snapshot.captured_at_ms, snapshot.agents) = (at_ms, vec![row]);
        let mut written = crate::output::Written::default();
        written.add(Some(at_ms), tokens);
        collector.history.record(
            &mut snapshot,
            &HashMap::from([("session".into(), written)]),
            false,
            Held::default(),
            &Paused::default(),
        );
    }
    let mut wrote = || {
        let processes = ProcessSnapshot::default();
        let snapshot = collector.collect_from(processes, Instant::now(), UsageMode::Cached);
        let ended = snapshot.ended_sessions[0].output_last_hour;
        let output = snapshot.account_usage[0].output.as_ref();
        (ended, output.map(|output| output.output_last_hour))
    };
    assert_eq!(wrote(), (Some(600), Some(600)));
    std::fs::write(home.path.join("auth.json"), "{").unwrap();
    assert_eq!(wrote(), (Some(600), None));
    sign_in("synthetic-account");
    assert_eq!(wrote(), (Some(600), Some(600)));
    std::fs::rename(&share, &away).unwrap();
    assert_eq!(wrote(), (Some(600), None));
    std::fs::rename(&away, &share).unwrap();
    assert_eq!(wrote(), (Some(600), Some(600)));
    sign_in("another-synthetic-account");
    assert_eq!(wrote(), (Some(600), None));
}

#[test]
fn a_stopped_pass_starts_no_usage_query() {
    let tmp = tempfile::tempdir().unwrap();
    let home = made_home(tmp.path(), "claude");
    let mut settings = synthetic_settings(vec![home]);
    settings.live_usage = Some(true);
    settings.queries[Provider::Claude].binary = Some(tmp.path().join("missing-claude"));
    let mut collector = Collector::new(settings, Admission::Queued);
    collector.sign_ins = crate::sign_in::SignIns::new(None, None);
    let stop = Arc::clone(&collector.stop);
    let mut pass = || {
        let snapshot =
            collector.collect_from(ProcessSnapshot::default(), Instant::now(), UsageMode::Live);
        snapshot
            .account_usage
            .iter()
            .any(|row| row.status.refreshing || row.status.error.is_some())
    };
    stop.store(true, Ordering::Relaxed);
    // A query is due now: it runs, and fails for the missing executable.
    assert!(!pass(), "a stopped pass attempted a usage query");
    stop.store(false, Ordering::Relaxed);
    assert!(pass(), "a pass that runs to its end attempts the query");
}

/// Counts its passes, and decides on every process it is asked about. `stop`
/// ends the collector during each pass.
struct Counted {
    passes: Arc<std::sync::atomic::AtomicUsize>,
    stop: bool,
}

impl Sessions for Counted {
    fn collect(
        &mut self,
        _: &PassHomes,
        _: &mut [ProcessInfo],
        _: &Missed,
        stop: &AtomicBool,
    ) -> Vec<(String, ProviderResult)> {
        self.passes.fetch_add(1, Ordering::Relaxed);
        stop.store(self.stop, Ordering::Relaxed);
        Vec::new()
    }

    fn unowned(&self, p: &ProcessInfo, _: &[Home], _: &[Home], _: &mut Looks) -> Option<Verdict> {
        let verdict = Verdict::new(Provider::Codex, "process", VerdictStatus::Rejected, "by");
        Some(verdict.process(p.key))
    }

    fn forget(&mut self, _: &std::path::Path) {}
}

#[test]
fn a_stopped_pass_reads_no_further_provider_and_decides_on_no_process() {
    let codex = codex_in(None);
    for (stopping, read) in [(Some(Provider::Codex), 2), (None, Provider::ALL.len())] {
        let passes = Arc::default();
        let mut collector = Collector::new(synthetic_settings(Vec::new()), Admission::Queued);
        collector.sessions = PerProvider::from_fn(|provider| {
            Box::new(Counted {
                passes: Arc::clone(&passes),
                stop: stopping == Some(provider),
            }) as Box<dyn Sessions>
        });
        let (_, verdicts) = decisions_about(&mut collector, vec![codex.clone()], codex.key);
        assert_eq!(passes.load(Ordering::Relaxed), read, "{stopping:?}");
        assert_eq!(verdicts.is_empty(), stopping.is_some(), "{verdicts:?}");
    }
}

/// A pass whose read of one home does not answer waits for that home
/// by its name, and reads on once it answers.
#[test]
fn a_pass_held_in_one_home_waits_for_that_home() {
    use crate::watch::{STILL, Watch};
    let tmp = tempfile::tempdir().unwrap();
    let mut settings = synthetic_settings(vec![]);
    settings.homes[Provider::Codex] = vec![made_home(tmp.path(), "spare")];
    let mut collector = Collector::new(settings, Admission::Queued);
    collector.sign_ins = crate::sign_in::SignIns::new(None, None);
    let watch = Watch::new();
    let hold = watch.hold("codex:spare");
    let pass = {
        let watch = Arc::clone(&watch);
        std::thread::spawn(move || {
            let _watched = watch.install();
            collector.collect_from(
                ProcessSnapshot::default(),
                Instant::now(),
                UsageMode::Cached,
            )
        })
    };
    hold.entered();
    watch.expire(STILL);
    assert_eq!(watch.still(STILL).unwrap().subject, "codex:spare");
    hold.release();
    let snapshot = pass.join().unwrap();
    assert!(watch.still(Duration::ZERO).is_none(), "the pass read on");
    assert_eq!(snapshot.homes.len(), 1);
}

#[test]
fn a_one_shot_pass_is_dated_after_the_live_answers_it_shows() {
    let tmp = tempfile::tempdir().unwrap();
    let home = made_home(tmp.path(), "codex");
    crate::live_usage::tests::sign_in(&home.path, "synthetic-a");
    let mut settings = synthetic_settings(vec![]);
    settings.homes[Provider::Codex] = vec![home.clone()];
    settings.live_usage = Some(true);
    let mut collector = Collector::new(settings, Admission::Queued);
    collector.sign_ins = crate::sign_in::SignIns::new(None, None);
    collector.live_usage = collector
        .live_usage
        .take()
        .map(|service| service.mocked(""));
    let snapshot = collector.collect_once();
    let row = snapshot
        .account_usage
        .iter()
        .find(|row| row.home_id == home.id(Provider::Codex))
        .unwrap();
    assert!(row.status.live && !row.status.refreshing, "{row:?}");
    assert!(
        row.observed_at_ms.unwrap() <= snapshot.captured_at_ms,
        "observed at {:?}, captured at {}",
        row.observed_at_ms,
        snapshot.captured_at_ms
    );
    assert_eq!(snapshot.usage_at_ms, Some(snapshot.captured_at_ms));
}

/// Where no query asks Claude, with live usage off or with Claude's
/// usage switched off, a Claude row is live exactly while the time it
/// shows is under five minutes before the pass shows it, of an account
/// TTAM could identify and a sign-in it could read, as where a query
/// asks: a status line reading and Claude Code's saved answer alike,
/// each with the source a query's row gives it.
#[test]
fn a_claude_reading_no_query_asks_for_is_live_while_under_five_minutes_old() {
    use crate::account_usage::{
        AccountUsageCollector, SAVED_SOURCE, STATUSLINE_CACHED, STATUSLINE_SOURCE, UNIDENTIFIED,
    };
    use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, account_file, credentials};
    use crate::claude_sign_in::{CLAUDE_MAX, CREDENTIALS_FILE};
    use crate::live_usage::tests::{SAVED_SHARE, home, save_answer_in};
    const BASE: u64 = 1_900_000_000_000;
    const FRESH: u64 = 5 * 60 * 1000;
    const OTHER: &str = "00000000-0000-4000-8000-00000000c1a1";
    const SAVED_CACHED: &str = "cached Claude usage (.claude.json cachedUsageUtilization)";
    #[derive(Clone, Copy)]
    enum Wrote {
        /// Claude Code's saved answer for an account, fetched then.
        Saved(&'static str, u64),
        /// A status line record of the five hours written then, and one
        /// of the week written at the second time, if any.
        Statusline(u64, Option<u64>),
        /// A status line record of the five hours written then, beside
        /// an account file too large to tell whose account it is.
        Unidentified(u64),
    }
    /// A collector of the default Claude home of a new user, in which
    /// `wrote` was written, with or without a `service` that does not
    /// ask Claude, and the home.
    fn wrote_in(user: &std::path::Path, service: bool, wrote: Wrote) -> (Collector, Home) {
        let default = home(user, ".claude");
        std::fs::write(
            default.path.join(CREDENTIALS_FILE),
            credentials(Some(ACCOUNT), 4_000_000_000_000),
        )
        .unwrap();
        let account = user.join(".claude.json");
        let file = account_file(ACCOUNT, ORGANIZATION, false);
        let record = |name: &str, key: &str, at_ms: u64, share: u32| {
            let resets_at = BASE / 1000 + 4 * 60 * 60;
            let directory = user.join(".cache/ttam/claude-statusline");
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                directory.join(name),
                format!(r#"{{"session_id":"11111111-2222-4333-8444-555555555555","written_at":{at_ms},"rate_limits":{{"{key}":{{"used_percentage":{share},"resets_at":{resets_at}}}}}}}"#),
            )
            .unwrap();
        };
        match wrote {
            Wrote::Saved(cached, at_ms) => save_answer_in(&account, &file, cached, at_ms, 0),
            Wrote::Statusline(at_ms, week) => {
                std::fs::write(&account, &file).unwrap();
                record("session.json", "five_hour", at_ms, 81);
                if let Some(week) = week {
                    record("week.json", "seven_day", week, 40);
                }
            }
            Wrote::Unidentified(at_ms) => {
                std::fs::File::create(&account)
                    .unwrap()
                    .set_len(CLAUDE_MAX as u64 + 1)
                    .unwrap();
                record("session.json", "five_hour", at_ms, 81);
            }
        }
        let mut settings = synthetic_settings(vec![default.clone()]);
        if service {
            settings.live_usage = Some(true);
            settings.queries[Provider::Claude].enabled = false;
        }
        let mut collector = Collector::new(settings, Admission::Queued);
        collector.sign_ins = crate::sign_in::SignIns::new(Some(user.into()), None);
        collector.account_usage = AccountUsageCollector::with_cache_home(None);
        assert_eq!(collector.live_usage.is_some(), service);
        (collector, default)
    }
    /// The Claude row of a pass that began at `began_ms` on the wall
    /// clock and is shown at `shown_ms`.
    fn pass(collector: &mut Collector, began_ms: u64, shown_ms: u64) -> AccountUsage {
        let now = Moment {
            at_ms: began_ms,
            at: Instant::now(),
        };
        let homes = collector.settings.homes.clone();
        let (passive, _) = collector.account_usage.collect(
            &mut collector.sign_ins,
            &homes,
            &mut Looks::default(),
            now,
        );
        let readings = collector.poll_usage(
            passive,
            UsagePass::Live,
            &mut Looks::default(),
            &Working::new(),
        );
        let mut snapshot = Snapshot::empty();
        show_usage(&mut snapshot, &readings, &mut collector.paces, shown_ms);
        snapshot
            .account_usage
            .into_iter()
            .find(|row| row.provider == Provider::Claude)
            .unwrap()
    }
    let session = |row: &AccountUsage| row.own(WindowKind::Session).map(|w| w.used_percent);
    // What was written, when the pass began and when it is shown after
    // BASE, and what the row says then.
    let cases = [
        (
            Wrote::Saved(ACCOUNT, BASE),
            FRESH - 1000,
            FRESH - 1000,
            true,
            SAVED_SOURCE,
        ),
        (
            Wrote::Saved(ACCOUNT, BASE),
            FRESH,
            FRESH,
            false,
            SAVED_CACHED,
        ),
        (
            Wrote::Saved(ACCOUNT, BASE + 60_000),
            0,
            0,
            false,
            SAVED_CACHED,
        ),
        // Fresh when the pass began, not when it is shown.
        (
            Wrote::Saved(ACCOUNT, BASE),
            FRESH - 100,
            FRESH + 100,
            false,
            SAVED_CACHED,
        ),
        (
            Wrote::Statusline(BASE, None),
            FRESH - 1000,
            FRESH - 1000,
            true,
            STATUSLINE_SOURCE,
        ),
        (
            Wrote::Statusline(BASE, None),
            FRESH,
            FRESH,
            false,
            STATUSLINE_CACHED,
        ),
        (
            Wrote::Statusline(BASE + 60_000, None),
            0,
            0,
            false,
            STATUSLINE_CACHED,
        ),
        (
            Wrote::Statusline(BASE, None),
            FRESH - 100,
            FRESH + 100,
            false,
            STATUSLINE_CACHED,
        ),
    ];
    for service in [false, true] {
        for (wrote, began, shown, live, source) in cases {
            let temp = tempfile::tempdir().unwrap();
            let (mut collector, _) = wrote_in(temp.path(), service, wrote);
            let row = pass(&mut collector, BASE + began, BASE + shown);
            let share = match wrote {
                Wrote::Saved(..) => SAVED_SHARE,
                Wrote::Statusline(..) | Wrote::Unidentified(_) => 81.0,
            };
            assert_eq!(
                (row.status.live, row.source.as_str(), session(&row)),
                (live, source, Some(share)),
                "service {service}, {row:?}"
            );
            assert!(row.status.error.is_none(), "{row:?}");
        }
        // A record of the week six minutes old shows its time beside one
        // of the five hours a second old: the row is as old as that.
        let temp = tempfile::tempdir().unwrap();
        let week = BASE - 6 * 60 * 1000;
        let wrote = Wrote::Statusline(BASE - 1000, Some(week));
        let (mut collector, _) = wrote_in(temp.path(), service, wrote);
        let row = pass(&mut collector, BASE, BASE);
        assert_eq!(
            (row.status.live, row.source.as_str(), row.observed_at_ms),
            (false, STATUSLINE_CACHED, Some(week)),
            "service {service}, {row:?}"
        );
        assert_eq!(session(&row), Some(81.0));
        // A later record of that window has the earlier one beside it.
        let temp = tempfile::tempdir().unwrap();
        let wrote = Wrote::Statusline(BASE, None);
        let (mut collector, _) = wrote_in(temp.path(), service, wrote);
        let earlier = |row: AccountUsage| row.own(WindowKind::Session).unwrap().earlier;
        assert_eq!(earlier(pass(&mut collector, BASE, BASE)), None);
        let later = BASE + 20 * 60 * 1000;
        let write_later = |user: &std::path::Path| {
            let file = user.join(".cache/ttam/claude-statusline/session.json");
            let record = std::fs::read_to_string(&file).unwrap();
            let record = record
                .replace(&BASE.to_string(), &later.to_string())
                .replace("81", "90");
            std::fs::write(&file, record).unwrap();
        };
        write_later(temp.path());
        let before = EarlierShare {
            used_percent: 81.0,
            observed_at_ms: BASE,
        };
        assert_eq!(earlier(pass(&mut collector, later, later)), Some(before));
        // Another account's saved answer is not this sign-in's reading.
        let temp = tempfile::tempdir().unwrap();
        let (mut collector, _) = wrote_in(temp.path(), service, Wrote::Saved(OTHER, BASE));
        let row = pass(&mut collector, BASE + 1000, BASE + 1000);
        assert!(!row.status.live && session(&row).is_none(), "{row:?}");
        // A reading of an account TTAM could not identify is shown, not
        // live, and says why.
        let temp = tempfile::tempdir().unwrap();
        let (mut collector, _) = wrote_in(temp.path(), service, Wrote::Unidentified(BASE));
        let row = pass(&mut collector, BASE + 60_000, BASE + 60_000);
        assert_eq!(
            (
                row.status.live,
                row.source.as_str(),
                row.status.error.as_deref()
            ),
            (false, STATUSLINE_CACHED, Some(UNIDENTIFIED)),
            "service {service}, {row:?}"
        );
        assert_eq!(session(&row), Some(81.0));
        // Nor is one beside the next, which may be another account's.
        write_later(temp.path());
        let row = pass(&mut collector, later, later);
        assert_eq!((session(&row), earlier(row)), (Some(90.0), None));
        // A sign-in that cannot be read keeps the reading shown, which is
        // then not live and says why.
        let temp = tempfile::tempdir().unwrap();
        let (mut collector, default) = wrote_in(temp.path(), service, Wrote::Saved(ACCOUNT, BASE));
        assert!(pass(&mut collector, BASE + 1000, BASE + 1000).status.live);
        std::fs::write(temp.path().join(".claude.json"), "{").unwrap();
        collector.sign_ins.forget(Provider::Claude, &default);
        let row = pass(&mut collector, BASE + 2000, BASE + 2000);
        assert!(!row.status.live && row.status.error.is_some(), "{row:?}");
        assert_eq!(
            (row.source.as_str(), session(&row)),
            (SAVED_CACHED, Some(SAVED_SHARE))
        );
    }
}

#[test]
fn actions_use_the_lineage_of_this_pass() {
    const ID: &str = "11111111-0000-4000-8000-000000000001";
    let tmp = tempfile::tempdir().unwrap();
    let home = made_home(tmp.path(), "home");
    let cli = FakeCli::start(Some(&home));
    cli.register(&home, ID);
    let mut collector = Collector::new(synthetic_settings(vec![home]), Admission::Queued);
    let mut offered = |lineage| {
        let snapshot = collector.collect_from(
            ProcessSnapshot {
                processes: vec![cli.1.clone()],
                lineage,
                ..ProcessSnapshot::default()
            },
            Instant::now(),
            UsageMode::Cached,
        );
        assert_eq!(snapshot.agents.len(), 1);
        snapshot.agents[0].actions
    };
    let allowed: &[RowAction] = if crate::platform::ending_supported() {
        &[RowAction::End]
    } else {
        &[]
    };
    assert_eq!(offered(Some(vec![std::process::id()])), allowed);
    assert!(offered(Some(vec![std::process::id(), cli.1.key.pid])).is_empty());
    assert!(offered(None).is_empty());
}

/// A shown row that works makes its home active for the usage queries;
/// a helper, a process without a prompt seen, does not.
#[test]
fn a_working_row_makes_its_home_active_and_a_helper_does_not() {
    const S: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    let tmp = tempfile::tempdir().unwrap();
    let home = made_home(tmp.path(), "home");
    let mut settings = synthetic_settings(vec![home.clone()]);
    settings.live_usage = Some(true);
    settings.queries[Provider::Claude].binary = Some(tmp.path().join("missing-claude"));
    let mut collector = Collector::new(settings, Admission::Queued);
    collector.sign_ins = crate::sign_in::SignIns::new(None, None);
    let cli = FakeCli::start(Some(&home));
    transcript(&home, S, NO_TURN);
    let active = |collector: &mut Collector| {
        let snapshot = collector.collect_from(
            ProcessSnapshot {
                processes: vec![cli.1.clone()],
                ..ProcessSnapshot::default()
            },
            Instant::now(),
            UsageMode::Cached,
        );
        let service = collector.live_usage.as_ref().unwrap();
        (
            snapshot.agents.len(),
            service.told_working(Provider::Claude, &home),
        )
    };
    cli.register_with(&home, S, serde_json::json!({}));
    assert_eq!(active(&mut collector), (0, false), "a helper");
    cli.register(&home, S);
    assert_eq!(active(&mut collector), (1, true), "a working row");
}

#[test]
fn a_cached_pass_starts_no_usage_query() {
    let tmp = tempfile::tempdir().unwrap();
    let home = made_home(tmp.path(), "claude");
    let mut settings = synthetic_settings(vec![home]);
    settings.live_usage = Some(true);
    settings.queries[Provider::Claude].binary = Some(tmp.path().join("missing-claude"));
    let mut collector = Collector::new(settings, Admission::Queued);
    collector.sign_ins = crate::sign_in::SignIns::new(None, None);
    assert!(collector.queries_usage());
    let mut attempted = |usage| {
        let snapshot = collector.collect_from(ProcessSnapshot::default(), Instant::now(), usage);
        snapshot
            .account_usage
            .iter()
            .any(|row| row.status.refreshing || row.status.error.is_some())
    };
    // A query is due now: it runs, and fails for the missing executable.
    assert!(
        !attempted(UsageMode::Cached),
        "a cached pass attempted a query"
    );
    assert!(
        attempted(UsageMode::Live),
        "a live pass attempts the due query"
    );
}

#[test]
fn a_live_pass_starts_no_usage_query_while_no_usage_is_shown_unless_u_asks() {
    let tmp = tempfile::tempdir().unwrap();
    // Whether a live pass attempts the query that is due, which fails for
    // the missing executable.
    let attempted = |shown: bool, u: bool| {
        let home = made_home(tmp.path(), "claude");
        let mut settings = synthetic_settings(vec![home]);
        settings.live_usage = Some(true);
        settings.queries[Provider::Claude].binary = Some(tmp.path().join("missing-claude"));
        let mut collector = Collector::new(settings, Admission::Queued);
        collector.sign_ins = crate::sign_in::SignIns::new(None, None);
        collector.usage_shown.store(shown, Ordering::Release);
        collector.refresh_usage.store(u, Ordering::Release);
        let snapshot =
            collector.collect_from(ProcessSnapshot::default(), Instant::now(), UsageMode::Live);
        snapshot
            .account_usage
            .iter()
            .any(|row| row.status.refreshing || row.status.error.is_some())
    };
    assert!(attempted(true, false), "a shown pass asks what is due");
    assert!(!attempted(false, false), "a pass nobody sees asked");
    assert!(attempted(false, true), "u asks while no usage is shown");
}

#[test]
fn usage_queries_need_live_usage_and_a_provider_queried() {
    let mut settings = synthetic_settings(vec![]);
    assert!(!Collector::new(settings.clone(), Admission::Queued).queries_usage());
    settings.live_usage = Some(true);
    assert!(Collector::new(settings.clone(), Admission::Queued).queries_usage());
    let mut off = settings.clone();
    for provider in Provider::ALL {
        off.queries[provider].enabled = false;
    }
    assert!(!Collector::new(off, Admission::Queued).queries_usage());
    // With either kind of route off, the other still asks some provider;
    // with both off, none is asked.
    let mut off = settings.clone();
    off.no_requests();
    assert!(Collector::new(off.clone(), Admission::Queued).queries_usage());
    off.no_programs();
    assert!(!Collector::new(off, Admission::Queued).queries_usage());
    let mut off = settings;
    off.no_programs();
    assert!(Collector::new(off, Admission::Queued).queries_usage());
}

/// When a pass that begins `rest` after the latest complete pass of
/// `collector` begins, on the steady clock.
fn after(collector: &Collector, rest: Duration) -> Instant {
    collector
        .finished
        .map_or_else(Instant::now, |finished| finished + rest)
}

#[test]
fn cpu_is_unknown_without_a_rate_and_a_gap_starts_its_history_again() {
    const GAP: Duration = Duration::from_secs(5);
    let tmp = tempfile::tempdir().unwrap();
    let home = made_home(tmp.path(), "claude");
    let mut collector = Collector::with_stop(
        synthetic_settings(vec![home.clone()]),
        Admission::Queued,
        Arc::default(),
        GAP,
    );
    let mut cli = FakeCli::start(Some(&home));
    cli.register(&home, "88888888-8888-4888-8888-888888888888");
    let mut pass = |collector: &mut Collector, rest: Duration, cpu: Option<f32>| {
        cli.1.cpu_percent = cpu;
        let snapshot = collector.collect_from(
            ProcessSnapshot {
                processes: vec![cli.1.clone()],
                ..ProcessSnapshot::default()
            },
            after(collector, rest),
            UsageMode::Live,
        );
        let resource = snapshot
            .resources
            .iter()
            .find(|r| r.owner == cli.1.key)
            .expect("the session's process is measured")
            .clone();
        (
            resource.cpu_percent,
            resource.cpu_history,
            collector.settling(),
        )
    };
    let (soon, ms) = (Duration::ZERO, Duration::from_millis(1));
    // The scan knows no rate for a process it sees for the first time.
    assert_eq!(pass(&mut collector, soon, None), (None, vec![], true));
    assert_eq!(
        pass(&mut collector, soon, Some(4.0)),
        (Some(4.0), vec![4.0], false)
    );
    assert_eq!(
        pass(&mut collector, GAP - ms, Some(6.0)),
        (Some(6.0), vec![4.0, 6.0], false)
    );
    // After a gap the scan's rate is the average over all of it.
    assert_eq!(
        pass(&mut collector, GAP + ms, Some(9.0)),
        (None, vec![], true)
    );
    assert_eq!(
        pass(&mut collector, soon, Some(3.0)),
        (Some(3.0), vec![3.0], false)
    );
}

/// Row A, then B in A's place after a rest, then B and a new C soon
/// after. A rest within the gap records B's start and A's end; a gap
/// records neither, and is still what C's start is told against.
#[test]
fn a_pass_after_a_gap_records_no_event_and_is_the_baseline_of_the_next() {
    const GAP: Duration = Duration::from_secs(5);
    let ms = Duration::from_millis(1);
    for (rest, gap) in [(GAP - ms, false), (GAP + ms, true)] {
        let tmp = tempfile::tempdir().unwrap();
        let home = made_home(tmp.path(), "claude");
        let [a, b, c] = [
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
            "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
        ]
        .map(|session| {
            let cli = FakeCli::start(Some(&home));
            cli.register(&home, session);
            cli
        });
        let mut collector = Collector::with_stop(
            synthetic_settings(vec![home.clone()]),
            Admission::Queued,
            Arc::default(),
            GAP,
        );
        // The row of each running process, and every event, newest
        // first, as its kind and row.
        let mut pass = |rest: Duration, running: &[&FakeCli]| {
            let snapshot = collector.collect_from(
                ProcessSnapshot {
                    processes: running.iter().map(|cli| cli.1.clone()).collect(),
                    ..ProcessSnapshot::default()
                },
                after(&collector, rest),
                UsageMode::Live,
            );
            let rows: Vec<String> = running
                .iter()
                .map(|cli| {
                    let row = snapshot.agents.iter().find(|row| row.owner == cli.1.key);
                    row.expect("each running process has its row").id.clone()
                })
                .collect();
            let events: Vec<(EventKind, String)> = snapshot
                .events
                .iter()
                .map(|event| (event.kind, event.row_id.clone().unwrap()))
                .collect();
            (rows, events)
        };
        let (rows, events) = pass(Duration::ZERO, &[&a]);
        assert!(events.is_empty(), "the first pass: {events:?}");
        let row_a = rows[0].clone();
        let (rows, events) = pass(rest, &[&b]);
        let mut expected = if gap {
            vec![]
        } else {
            vec![
                (EventKind::Ended, row_a),
                (EventKind::Started, rows[0].clone()),
            ]
        };
        assert_eq!(events, expected, "after a rest of {rest:?}");
        let (rows, events) = pass(Duration::ZERO, &[&b, &c]);
        expected.insert(0, (EventKind::Started, rows[1].clone()));
        assert_eq!(events, expected, "the pass after a rest of {rest:?}");
    }
}

#[cfg(windows)]
#[test]
fn a_snapshot_is_dated_when_its_pass_finishes() {
    let tmp = tempfile::tempdir().unwrap();
    let home = made_home(tmp.path(), "codex");
    // Every writer lock is asked about, held or not, so these make the
    // pass long enough to tell its start from its end.
    let locks = home.path.join("thread-writer-locks");
    std::fs::create_dir_all(&locks).unwrap();
    for n in 0..64 {
        std::fs::write(
            locks.join(format!("00000000-0000-4000-8000-{n:012}.lock")),
            "",
        )
        .unwrap();
    }
    let mut settings = synthetic_settings(vec![]);
    settings.homes[Provider::Codex] = vec![home];
    let mut collector = Collector::new(settings, Admission::Queued);
    let codex = ProcessInfo::new(
        ProcessKey {
            pid: 4_100_001,
            started: 1,
        },
        "C:\\tools\\codex.exe",
        vec![],
    );
    let before = now_ms();
    let snapshot = collector.collect_from(
        ProcessSnapshot {
            processes: vec![codex],
            ..ProcessSnapshot::default()
        },
        Instant::now(),
        UsageMode::Live,
    );
    let after = now_ms();
    let took = after - before;
    let left = after - snapshot.captured_at_ms;
    // A pass so short that all of it fits in the 20 ms is told by the half.
    assert!(
        left <= 20 && left < took - left,
        "dated {left} ms before the end of a pass of {took} ms"
    );
    assert!(
        took.abs_diff(snapshot.collection_ms) <= 20,
        "a pass of {took} ms is said to take {} ms",
        snapshot.collection_ms
    );
}

#[test]
fn a_found_home_leaves_every_output_once_its_directory_is_gone() {
    let tmp = tempfile::tempdir().unwrap();
    let named = made_home(tmp.path(), "named");
    let found = Home {
        origin: crate::model::Origin::Sibling,
        ..made_home(tmp.path(), "found")
    };
    crate::live_usage::tests::sign_in(&named.path, "synthetic-a");
    crate::live_usage::tests::sign_in(&found.path, "synthetic-b");
    let mut settings = synthetic_settings(vec![]);
    settings.homes[Provider::Codex] = vec![named.clone(), found.clone()];
    settings.live_usage = Some(true);
    let mut collector = Collector::new(settings, Admission::Queued);
    collector.sign_ins = crate::sign_in::SignIns::new(None, None);
    collector.live_usage = collector
        .live_usage
        .take()
        .map(|service| service.mocked(""));
    // No process of this machine is looked at.
    let mut pass = || {
        collector.collect_from(
            ProcessSnapshot::default(),
            Instant::now(),
            UsagePass::Awaited,
        )
    };
    let shown = |snapshot: &Snapshot| {
        let homes: Vec<String> = snapshot.homes.iter().map(|h| h.id.clone()).collect();
        let rows: Vec<String> = snapshot
            .account_usage
            .iter()
            .map(|row| row.home_id.clone())
            .collect();
        (homes, rows)
    };
    let both = vec![named.id(Provider::Codex), found.id(Provider::Codex)];
    let snapshot = pass();
    assert_eq!(shown(&snapshot), (both.clone(), both));
    assert!(snapshot.account_usage.iter().all(|row| row.status.live));
    std::fs::remove_dir_all(&named.path).unwrap();
    std::fs::remove_dir_all(&found.path).unwrap();
    let one = vec![named.id(Provider::Codex)];
    let snapshot = pass();
    assert_eq!(shown(&snapshot), (one.clone(), one));
    assert_eq!(collector.homes()[Provider::Codex], [named]);
    assert!(
        !snapshot
            .diagnostics
            .iter()
            .any(|d| d.source == "codex:found"),
        "{:?}",
        snapshot.diagnostics
    );
}

/// A home made again at the path of one that went is a new home: while its
/// own account cannot be read, it shows no usage of the one before.
#[test]
fn a_home_made_again_shows_no_usage_of_the_one_before() {
    let tmp = tempfile::tempdir().unwrap();
    let found = Home {
        origin: crate::model::Origin::Sibling,
        ..made_home(tmp.path(), "found")
    };
    let mut collector = Collector::new(synthetic_settings(vec![found.clone()]), Admission::Queued);
    collector.sign_ins = crate::sign_in::SignIns::new(None, None);
    let shows_usage = |collector: &mut Collector| {
        let snapshot = collector.collect_from(
            ProcessSnapshot::default(),
            Instant::now(),
            UsagePass::Cached,
        );
        let usage = snapshot.account_usage.first();
        usage.map(|row| !row.windows.is_empty())
    };
    crate::account_usage::tests::claude_fixture(&found.path, "synthetic-current", 12.0);
    assert_eq!(shows_usage(&mut collector), Some(true));
    std::fs::remove_dir_all(&found.path).unwrap();
    assert_eq!(shows_usage(&mut collector), None);
    // A folder in the place of its settings cannot be read as settings.
    std::fs::create_dir_all(found.path.join("settings.json")).unwrap();
    collector.settings.homes[Provider::Claude].push(found);
    assert_eq!(shows_usage(&mut collector), Some(false));
}

/// A folder for a test's homes, and beside it one for a collector's
/// `temp_roots`, beneath which a process alone adds no home: the test
/// does not depend on where the system's temporary folder and the test
/// binary are.
fn homes_beside_temp(tmp: &tempfile::TempDir) -> (std::path::PathBuf, std::path::PathBuf) {
    let temp = tmp.path().join("temp");
    std::fs::create_dir_all(&temp).unwrap();
    (
        tmp.path().join("homes"),
        std::fs::canonicalize(&temp).unwrap(),
    )
}

/// A Codex CLI run by Node that does not run, in `home`, or in a home
/// its environment does not tell with `None`.
fn codex_in(home: Option<&Home>) -> ProcessInfo {
    ProcessInfo {
        provider_home: home.map(|home| crate::model::ProcessHome::Resolved(home.path.clone())),
        ..ProcessInfo::new(
            ProcessKey {
                pid: 4_100_002,
                started: 1,
            },
            "/usr/bin/node",
            vec![
                "node".into(),
                "/usr/lib/node_modules/@openai/codex/bin/codex.js".into(),
            ],
        )
    }
}

/// A home found from a process is listed while a process uses it: in
/// `homes`, the account rows and live usage alike. It goes in the first
/// complete pass in which none uses it. A pass that may have missed a
/// process, could not tell a process's provider, or could not read or
/// resolve one's home, keeps it with its live slot and its sign-in. A
/// home found by its folder and a configured one stay without any
/// process. Used again, the home begins a new sign-in.
#[test]
fn a_home_found_from_a_process_is_listed_while_a_process_uses_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, temp_dir) = homes_beside_temp(&tmp);
    let named = made_home(&root, "named");
    let sibling = Home {
        origin: crate::model::Origin::Sibling,
        ..made_home(&root, "sibling")
    };
    let adopted = made_home(&root, "adopted");
    for (home, account) in [(&named, "a"), (&sibling, "b"), (&adopted, "c")] {
        crate::live_usage::tests::sign_in(&home.path, &format!("synthetic-{account}"));
    }
    let mut settings = synthetic_settings(vec![]);
    settings.homes[Provider::Codex] = vec![named.clone(), sibling.clone()];
    settings.live_usage = Some(true);
    let mut collector = Collector::new(settings, Admission::Queued);
    collector.temp_roots = vec![temp_dir];
    collector.sign_ins = crate::sign_in::SignIns::new(None, None);
    collector.live_usage = collector
        .live_usage
        .take()
        .map(|service| service.mocked(""));
    let pass = |collector: &mut Collector, processes: Vec<ProcessInfo>, missed: Missed| {
        let snapshot = collector.collect_from(
            ProcessSnapshot {
                processes,
                missed,
                ..ProcessSnapshot::default()
            },
            Instant::now(),
            UsagePass::Awaited,
        );
        let homes: Vec<String> = snapshot.homes.iter().map(|h| h.id.clone()).collect();
        let rows: Vec<String> = snapshot
            .account_usage
            .iter()
            .map(|row| row.home_id.clone())
            .collect();
        let slots = collector.live_usage.as_ref().unwrap().slot_homes();
        // A home found from a process starts no Codex for its usage.
        let found = adopted.id(Provider::Codex);
        assert!(
            snapshot
                .account_usage
                .iter()
                .all(|row| { row.status.live == (row.home_id != found) })
        );
        let sign_in = snapshot
            .account_usage
            .iter()
            .find(|row| row.home_id == adopted.id(Provider::Codex))
            .map(|row| row.sign_in);
        ((homes, rows, slots), sign_in)
    };
    let ids = |homes: &[&Home]| {
        let ids: Vec<String> = homes.iter().map(|h| h.id(Provider::Codex)).collect();
        (ids.clone(), ids.clone(), ids)
    };
    let (with, without) = (ids(&[&named, &sibling, &adopted]), ids(&[&named, &sibling]));
    let used = || vec![codex_in(Some(&adopted))];
    let complete = Missed::default;
    let (shown, first) = pass(&mut collector, used(), complete());
    assert_eq!(shown, with);
    assert!(first.flatten().is_some());
    assert_eq!(
        collector.homes()[Provider::Codex][2].origin,
        crate::model::Origin::Process
    );
    let kept = (with.clone(), first);
    let missed = Missed::Pids([4_100_003].into());
    assert_eq!(pass(&mut collector, vec![], missed), kept);
    assert_eq!(pass(&mut collector, vec![], Missed::All), kept);
    // Its command line could not be read this time, so it is not told
    // from any other Node process, and its home is not read.
    let script_unread = ProcessInfo {
        args: vec![],
        provider_home: None,
        ..codex_in(None)
    };
    // It reached its home through a link that is gone since.
    let unresolved = ProcessInfo {
        provider_home: Some(crate::model::ProcessHome::Spelled(root.join("link"))),
        ..codex_in(None)
    };
    for held in [codex_in(None), script_unread, unresolved] {
        assert_eq!(pass(&mut collector, vec![held], complete()), kept);
    }
    assert_eq!(pass(&mut collector, vec![], complete()), (without, None));
    assert_eq!(collector.homes()[Provider::Codex], [named, sibling]);
    let (shown, again) = pass(&mut collector, used(), complete());
    assert_eq!(shown, with);
    assert!(again.flatten().is_some());
    assert_ne!(again, first);
}

/// A short-lived process may name a home in a folder that is deleted
/// with it, which then cannot be looked at. The home is listed while the
/// process runs, stays while a pass cannot prove it unused, and goes,
/// with its account entry, in the first complete pass without the
/// process. A configured home deleted the same way stays.
#[test]
fn a_deleted_home_found_from_a_process_goes_once_no_process_uses_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, temp_dir) = homes_beside_temp(&tmp);
    let adopted = made_home(&root.join("launch"), "codex");
    let named = made_home(&root.join("share"), "named");
    let mut settings = synthetic_settings(vec![]);
    settings.homes[Provider::Codex] = vec![named.clone()];
    let mut collector = Collector::new(settings, Admission::Queued);
    collector.temp_roots = vec![temp_dir];
    collector.sign_ins = crate::sign_in::SignIns::new(None, None);
    let pass = |collector: &mut Collector, processes: Vec<ProcessInfo>, missed: Missed| {
        let snapshot = collector.collect_from(
            ProcessSnapshot {
                processes,
                missed,
                ..ProcessSnapshot::default()
            },
            Instant::now(),
            UsageMode::Cached,
        );
        let homes: Vec<String> = snapshot.homes.iter().map(|h| h.id.clone()).collect();
        let rows: Vec<String> = snapshot
            .account_usage
            .iter()
            .map(|row| row.home_id.clone())
            .collect();
        (homes, rows)
    };
    let ids = |homes: &[&Home]| {
        let ids: Vec<String> = homes.iter().map(|h| h.id(Provider::Codex)).collect();
        (ids.clone(), ids)
    };
    let (both, named_only) = (ids(&[&named, &adopted]), ids(&[&named]));
    let used = || vec![codex_in(Some(&adopted))];
    assert_eq!(pass(&mut collector, used(), Missed::default()), both);
    for home in [&adopted, &named] {
        std::fs::remove_dir_all(home.path.parent().unwrap()).unwrap();
    }
    // Its process runs, or a pass may have missed one.
    assert_eq!(pass(&mut collector, used(), Missed::default()), both);
    assert_eq!(pass(&mut collector, vec![], Missed::All), both);
    let missed = Missed::Pids([4_100_003].into());
    assert_eq!(pass(&mut collector, vec![], missed), both);
    assert_eq!(pass(&mut collector, vec![], Missed::default()), named_only);
    assert_eq!(collector.homes()[Provider::Codex], [named]);
}

/// The rows of a home found from a process end once, in the pass that
/// takes the home out after its process ended, and no row of it stays.
#[test]
fn the_rows_of_a_home_found_from_a_process_end_once_with_it() {
    const S: &str = "66666666-6666-4666-8666-666666666666";
    let tmp = tempfile::tempdir().unwrap();
    let (root, temp_dir) = homes_beside_temp(&tmp);
    let home = made_home(&root, "adopted");
    let mut collector = Collector::new(synthetic_settings(vec![]), Admission::Queued);
    collector.temp_roots = vec![temp_dir];
    let cli = FakeCli::start(Some(&home));
    cli.register(&home, S);
    prompted(&home, S);
    let mut before = 0;
    let snapshot = pass(&mut collector, &[]);
    assert!(snapshot.homes.is_empty(), "{:?}", snapshot.homes);
    let snapshot = pass(&mut collector, &[&cli]);
    assert_eq!(snapshot.agents.len(), 1, "{:?}", snapshot.agents);
    assert_eq!(new_events(&snapshot, &mut before), [EventKind::Started]);
    let row = snapshot.agents[0].id.clone();
    drop(cli);
    for ended in [&[EventKind::Ended][..], &[]] {
        let snapshot = pass(&mut collector, &[]);
        assert!(snapshot.homes.is_empty(), "{:?}", snapshot.homes);
        assert!(snapshot.agents.is_empty(), "{:?}", snapshot.agents);
        assert!(snapshot.promptless.is_empty() && snapshot.helpers.is_empty());
        assert_eq!(new_events(&snapshot, &mut before), ended);
    }
    let ends = |snapshot: &Snapshot| {
        snapshot
            .events
            .iter()
            .filter(|e| e.kind == EventKind::Ended && e.row_id.as_ref() == Some(&row))
            .count()
    };
    assert_eq!(ends(&pass(&mut collector, &[])), 1);
}

/// A home beneath a found home that goes stays listed, since the folder
/// that held it is gone too, and it is a home of its own.
#[test]
fn forgetting_a_home_keeps_what_is_kept_for_a_home_beneath_it() {
    let tmp = tempfile::tempdir().unwrap();
    let accounts = tmp.path().join("accounts");
    let outer = Home {
        origin: crate::model::Origin::Sibling,
        ..made_home(&accounts, "a")
    };
    let inner = Home {
        origin: crate::model::Origin::Sibling,
        ..made_home(&outer.path, "b")
    };
    crate::live_usage::tests::sign_in(&outer.path, "synthetic-a");
    crate::live_usage::tests::sign_in(&inner.path, "synthetic-b");
    let mut settings = synthetic_settings(vec![]);
    settings.homes[Provider::Codex] = vec![outer.clone(), inner.clone()];
    settings.live_usage = Some(true);
    let mut collector = Collector::new(settings, Admission::Queued);
    collector.sign_ins = crate::sign_in::SignIns::new(None, None);
    collector.live_usage = collector
        .live_usage
        .take()
        .map(|service| service.mocked(""));
    let pass = |collector: &mut Collector| {
        let snapshot = collector.collect_from(
            ProcessSnapshot::default(),
            Instant::now(),
            UsagePass::Awaited,
        );
        let row = |home: &Home| {
            let id = home.id(Provider::Codex);
            let row = snapshot.account_usage.iter().find(|row| row.home_id == id);
            row.cloned().unwrap()
        };
        (row(&outer), row(&inner))
    };
    let (outer_before, inner_before) = pass(&mut collector);
    assert!(inner_before.sign_in.is_some() && inner_before.status.live);
    // As a pass forgets the outer home once its directory is gone.
    collector.forget(Provider::Codex, &outer);
    let (outer_after, inner_after) = pass(&mut collector);
    assert_ne!(outer_after.sign_in, outer_before.sign_in);
    assert_eq!(inner_after.sign_in, inner_before.sign_in);
    let json = |row: &AccountUsage| serde_json::to_value(row).unwrap();
    assert_eq!(json(&inner_after), json(&inner_before));
}

#[test]
fn a_process_whose_home_disappeared_gets_one_decision_naming_it() {
    use crate::model::Origin::{Named, Process};
    for (origin, share_gone) in [
        (Named, false),
        (Process, false),
        (Named, true),
        (Process, true),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let share = tmp.path().join("share");
        let gone = Home {
            origin,
            ..made_home(&share, "gone")
        };
        let mut collector =
            Collector::new(synthetic_settings(vec![gone.clone()]), Admission::Queued);
        let cli = FakeCli::start(Some(&gone));
        cli.register(&gone, "44444444-4444-4444-8444-444444444444");
        let (rows, _) = decisions_about(&mut collector, vec![cli.1.clone()], cli.1.key);
        assert_eq!(rows.len(), 1);
        // A folder that holds the home and is gone too reads like a
        // share that stopped answering: whether the home is gone cannot
        // be told, and a found one stays listed.
        let (removed, directory) = if share_gone {
            (&share, "directory could not be looked at")
        } else {
            (&gone.path, "directory is missing")
        };
        std::fs::remove_dir_all(removed).unwrap();
        let (rows, verdicts) = decisions_about(&mut collector, vec![cli.1.clone()], cli.1.key);
        assert!(rows.is_empty());
        assert_eq!(verdicts.len(), 1, "{verdicts:?}");
        assert_eq!(verdicts[0].status, VerdictStatus::Unknown);
        assert!(
            verdicts[0]
                .reason
                .contains(&crate::wire::display_path(&gone.path))
                && verdicts[0].reason.contains(directory),
            "{verdicts:?}"
        );
        let listed = collector.homes()[Provider::Claude].contains(&gone);
        assert_eq!(
            listed,
            origin == Named || share_gone,
            "{origin:?} {share_gone}"
        );
    }
}

#[test]
fn a_suppressed_process_gets_one_decision_also_with_a_stale_registration() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b, c) = (
        made_home(tmp.path(), "a"),
        made_home(tmp.path(), "b"),
        made_home(tmp.path(), "c"),
    );
    let mut collector = Collector::new(
        synthetic_settings(vec![a.clone(), b.clone(), c.clone()]),
        Admission::Queued,
    );
    let cli = FakeCli::start(None);
    cli.register(&a, "55555555-5555-4555-8555-555555555555");
    cli.register(&b, "55555555-5555-4555-8555-555555555555");
    // Home c registers the same PID for an earlier process.
    std::fs::create_dir_all(c.path.join("sessions")).unwrap();
    std::fs::write(
        c.path.join(format!("sessions/{}.json", cli.1.key.pid)),
        serde_json::json!({
            "pid": cli.1.key.pid,
            "procStart": (cli.1.key.started - 1).to_string(),
            "sessionId": "66666666-6666-4666-8666-666666666666",
        })
        .to_string(),
    )
    .unwrap();
    let (rows, verdicts) = decisions_about(&mut collector, vec![cli.1.clone()], cli.1.key);
    assert!(rows.is_empty());
    assert_eq!(verdicts.len(), 1, "{verdicts:?}");
    assert_eq!(verdicts[0].status, VerdictStatus::Unknown);
    assert!(verdicts[0].reason.contains("2 homes"), "{verdicts:?}");
    // The stale registration is a detail of that decision.
    assert!(
        verdicts[0].details.iter().any(|d| d.contains("home \"c\"")),
        "{verdicts:?}"
    );
}

#[test]
fn one_process_belongs_to_one_home_also_after_a_copy_and_a_resume() {
    const S1: &str = "11111111-1111-4111-8111-111111111111";
    const S2: &str = "22222222-2222-4222-8222-222222222222";
    let tmp = tempfile::tempdir().unwrap();
    let home = |label: &str| {
        let path = tmp.path().join(label);
        std::fs::create_dir_all(&path).unwrap();
        Home {
            label: label.into(),
            path: std::fs::canonicalize(&path).unwrap(),
            origin: crate::model::Origin::Named,
        }
    };
    let (a, b) = (home("a"), home("b"));
    let run = |cli: &FakeCli| {
        let mut collector = Collector::new(
            synthetic_settings(vec![a.clone(), b.clone()]),
            Admission::Queued,
        );
        let snapshot = collector.collect_from(
            ProcessSnapshot {
                processes: vec![cli.1.clone()],
                ..ProcessSnapshot::default()
            },
            Instant::now(),
            UsageMode::Live,
        );
        let rows: Vec<(String, String)> = snapshot
            .agents
            .iter()
            .filter(|row| row.owner == cli.1.key)
            .map(|row| (row.home_id.clone(), row.conversation.session_id.clone()))
            .collect();
        let decisions: Vec<Verdict> = collector
            .verdicts()
            .iter()
            .filter(|v| v.process == Some(cli.1.key))
            .cloned()
            .collect();
        (rows, decisions)
    };

    // Home a was copied to b with its registration of S1, then the
    // process resumed S2 in place, which only a records.
    let unknown = FakeCli::start(None);
    unknown.register(&a, S2);
    unknown.register(&b, S1);
    let (rows, decisions) = run(&unknown);
    assert!(rows.is_empty(), "{rows:?}");
    assert_eq!(decisions.len(), 1, "{decisions:?}");
    assert_eq!(decisions[0].status, VerdictStatus::Unknown);
    assert!(decisions[0].reason.contains("2 homes"), "{decisions:?}");

    // Its environment names a: only a's registration counts.
    let known = FakeCli::start(Some(&a));
    known.register(&a, S2);
    known.register(&b, S1);
    let (rows, _) = run(&known);
    assert_eq!(rows, [(a.id(Provider::Claude), S2.to_owned())]);

    // Unknown, and registered in one home only: placed there.
    let single = FakeCli::start(None);
    single.register(&b, S1);
    let (rows, decisions) = run(&single);
    assert_eq!(rows, [(b.id(Provider::Claude), S1.to_owned())]);
    assert!(decisions.iter().all(|v| v.status == VerdictStatus::Shown));
}

#[test]
fn a_configured_home_that_turns_into_a_link_to_the_default_home_is_that_home() {
    const SESSION: &str = "33333333-3333-4333-8333-333333333333";
    let tmp = tempfile::tempdir().unwrap();
    let user = tmp.path().join("user");
    std::fs::create_dir_all(user.join(".claude")).unwrap();
    let user = std::fs::canonicalize(&user).unwrap();
    let default = Home {
        label: "claude".into(),
        path: user.join(".claude"),
        origin: crate::model::Origin::Named,
    };
    // The default home's account file is beside it.
    std::fs::write(
        user.join(".claude.json"),
        r#"{"oauthAccount":{"organizationType":"claude_max","accountUuid":"synthetic"},"cachedUsageUtilization":{"accountUuid":"synthetic","fetchedAtMs":1000000,"utilization":{"five_hour":{"utilization":12.5},"seven_day":{"utilization":42}}}}"#,
    )
    .unwrap();
    // Configured while missing, so it keeps its spelling for now.
    let configured = Home {
        label: "team".into(),
        path: tmp.path().join("accounts").join("team"),
        origin: crate::model::Origin::Named,
    };
    let mut collector = Collector::new(
        synthetic_settings(vec![configured.clone(), default.clone()]),
        Admission::Queued,
    );
    collector.sign_ins = crate::sign_in::SignIns::new(Some(user.clone()), None);
    let cli = FakeCli::start(Some(&default));
    cli.register(&default, SESSION);
    let cycle = |collector: &mut Collector| {
        collector.collect_from(
            ProcessSnapshot {
                processes: vec![cli.1.clone()],
                ..ProcessSnapshot::default()
            },
            Instant::now(),
            UsageMode::Live,
        )
    };
    let first = cycle(&mut collector);
    assert_eq!(first.homes.len(), 2);
    assert_eq!(first.account_usage.len(), 2);

    std::fs::create_dir_all(configured.path.parent().unwrap()).unwrap();
    let linked = {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&default.path, &configured.path).is_ok()
        }
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&configured.path)
                .arg(&default.path)
                .stdout(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        }
    };
    if !linked {
        eprintln!("skipped: directory links are not allowed here");
        return;
    }
    for _ in 0..2 {
        let snapshot = cycle(&mut collector);
        // One home: the default home's path and ID, the configured label.
        let id = default.id(Provider::Claude);
        let homes: Vec<(&str, &str)> = snapshot
            .homes
            .iter()
            .map(|h| (h.label.as_str(), h.id.as_str()))
            .collect();
        assert_eq!(homes, [("team", id.as_str())]);
        assert_eq!(
            collector.homes()[Provider::Claude],
            [Home {
                label: "team".into(),
                path: default.path.clone(),
                origin: crate::model::Origin::Named,
            }]
        );
        // One account entry, with the default account's passive reading.
        assert_eq!(snapshot.account_usage.len(), 1);
        let account = &snapshot.account_usage[0];
        assert_eq!(account.home_id, id);
        assert_eq!(account.observed_at_ms, Some(1_000_000));
        assert_eq!(
            account
                .own(crate::model::WindowKind::Session)
                .unwrap()
                .used_percent,
            12.5
        );
        // The live query treats it as the default home.
        assert!(
            collector
                .sign_ins
                .default_claude_home(&collector.homes()[Provider::Claude][0])
        );
        // Its session is shown there, with no contradictory decision.
        let rows: Vec<&str> = snapshot
            .agents
            .iter()
            .filter(|row| row.owner == cli.1.key)
            .map(|row| row.home_id.as_str())
            .collect();
        assert_eq!(rows, [id.as_str()]);
        assert!(
            collector
                .verdicts()
                .iter()
                .filter(|v| v.process == Some(cli.1.key))
                .all(|v| v.status == VerdictStatus::Shown),
            "{:?}",
            collector.verdicts()
        );
    }
}

/// The events of `snapshot` about `row`, oldest first.
fn events_of(snapshot: &Snapshot, row: &str) -> Vec<EventKind> {
    let mut kinds: Vec<_> = snapshot
        .events
        .iter()
        .filter(|event| event.row_id.as_deref() == Some(row))
        .map(|event| event.kind)
        .collect();
    kinds.reverse();
    kinds
}

/// A home whose directory a pass looked at and saw, saw gone, or could
/// not look at, as a share that stopped answering: there the folder that
/// holds it is missing too. A home that is there and whose sessions
/// cannot be listed is still there.
#[test]
fn a_home_is_present_absent_or_unknown_as_the_pass_looked_at_it() {
    let tmp = tempfile::tempdir().unwrap();
    let there = made_home(tmp.path(), "there");
    let unlisted = made_home(tmp.path(), "unlisted");
    std::fs::write(unlisted.path.join("sessions"), "").unwrap();
    let home = |label: &str, path: std::path::PathBuf| Home {
        label: label.into(),
        path,
        origin: crate::model::Origin::Named,
    };
    let gone = home("gone", tmp.path().join("gone"));
    let unknown = home("unknown", tmp.path().join("share").join("unknown"));
    let homes = vec![there, unlisted, gone, unknown];
    let mut settings = synthetic_settings(homes.clone());
    // Another provider's home of the same label has a note of its own.
    settings.homes[Provider::Codex] = vec![home("unknown", tmp.path().join("share").join("codex"))];
    let mut collector = Collector::new(settings, Admission::Queued);
    let snapshot = collector.collect_from(
        ProcessSnapshot::default(),
        Instant::now(),
        UsageMode::Cached,
    );
    let present: Vec<_> = snapshot.homes.iter().map(|home| home.present).collect();
    assert_eq!(present, [Some(true), Some(true), Some(false), None, None]);
    let noted = |label: &str| {
        snapshot
            .diagnostics
            .iter()
            .filter(|d| d.source == label)
            .map(|d| (d.severity, d.message.as_str()))
            .collect::<Vec<_>>()
    };
    assert_eq!(noted("claude:there"), []);
    assert_eq!(
        noted("claude:gone"),
        [(Severity::Info, "Home directory is not present.")]
    );
    for source in ["claude:unknown", "codex:unknown"] {
        assert_eq!(
            noted(source),
            [(Severity::Warning, crate::homes::NOT_LOOKED_AT)]
        );
    }
    // Its sign-in is not read, so it does not show as signed out.
    let account = snapshot
        .account_usage
        .iter()
        .find(|row| row.home_id == homes[3].id(Provider::Claude))
        .unwrap();
    assert_eq!(account.sign_in, None);
    assert_eq!(
        account.note.as_deref(),
        Some(crate::account_usage::UNKNOWN_HOME)
    );
    let gone = snapshot
        .account_usage
        .iter()
        .find(|row| row.home_id == homes[2].id(Provider::Claude))
        .unwrap();
    assert_eq!(
        gone.note.as_deref(),
        Some(crate::account_usage::MISSING_HOME)
    );
}

/// While a home cannot be looked at, the rows last seen in it are not
/// shown and do not end; once it is read again, a row still there does
/// not start again and one that went ends. Another home's rows are
/// compared as always.
#[test]
fn rows_of_a_home_that_could_not_be_looked_at_neither_end_nor_start_again() {
    const IN_A: &str = "11111111-1111-4111-8111-111111111111";
    const LATER: &str = "22222222-2222-4222-8222-222222222222";
    const STAYS: &str = "33333333-3333-4333-8333-333333333333";
    const GOES: &str = "44444444-4444-4444-8444-444444444444";
    let tmp = tempfile::tempdir().unwrap();
    let a = made_home(tmp.path(), "a");
    let share = tmp.path().join("share");
    let away = tmp.path().join("away");
    let b = made_home(&share, "b");
    let mut collector = Collector::new(
        synthetic_settings(vec![a.clone(), b.clone()]),
        Admission::Queued,
    );
    let in_a = FakeCli::start(Some(&a));
    in_a.register(&a, IN_A);
    let stays = FakeCli::start(Some(&b));
    stays.register(&b, STAYS);
    let goes = FakeCli::start(Some(&b));
    goes.register(&b, GOES);
    let later = FakeCli::start(Some(&a));
    let mut processes = vec![&in_a, &stays, &goes];
    let row = |snapshot: &Snapshot, cli: &FakeCli| {
        snapshot
            .agents
            .iter()
            .find(|row| row.owner == cli.1.key && row.child_id.is_none())
            .map(|row| row.id.clone())
    };
    let first = pass(&mut collector, &processes);
    let (stays_row, goes_row) = (row(&first, &stays).unwrap(), row(&first, &goes).unwrap());
    let in_a_row = row(&first, &in_a).unwrap();
    pass(&mut collector, &processes);

    std::fs::rename(&share, &away).unwrap();
    later.register(&a, LATER);
    processes.push(&later);
    let mut later_row = None;
    for _ in 0..2 {
        let held = pass(&mut collector, &processes);
        assert_eq!(held.homes[1].present, None);
        assert_eq!(row(&held, &stays), None);
        assert_eq!(row(&held, &goes), None);
        assert_eq!(row(&held, &in_a).as_ref(), Some(&in_a_row));
        later_row = row(&held, &later);
        assert!(later_row.is_some());
        assert!(
            held.events.iter().all(|e| e.kind != EventKind::Ended),
            "{:?}",
            held.events
        );
        let shown = crate::wire::display_path(&b.path);
        let home = &held.homes[1];
        assert_eq!(
            (home.provider, home.label.as_str(), home.path.as_str()),
            (Provider::Claude, "b", shown.as_str())
        );
        for cli in [&stays, &goes] {
            let decision = collector
                .verdicts()
                .iter()
                .find(|v| v.process == Some(cli.1.key))
                .unwrap();
            assert_eq!(decision.status, VerdictStatus::Unknown);
            assert!(
                decision
                    .reason
                    .contains(&format!("in home \"b\" ({shown})"))
                    && decision.reason.contains("could not be looked at"),
                "{decision:?}"
            );
        }
    }
    // `goes` ends while its home cannot be looked at.
    let registration = format!("{}.json", goes.1.key.pid);
    std::fs::remove_file(away.join("b").join("sessions").join(registration)).unwrap();
    processes.retain(|cli| cli.1.key != goes.1.key);
    std::fs::rename(&away, &share).unwrap();
    let back = pass(&mut collector, &processes);
    assert_eq!(back.homes[1].present, Some(true));
    assert_eq!(row(&back, &stays).as_ref(), Some(&stays_row));
    assert_eq!(events_of(&back, &stays_row), []);
    assert_eq!(events_of(&back, &goes_row), [EventKind::Ended]);
    assert_eq!(events_of(&back, &in_a_row), []);
    assert_eq!(
        events_of(&back, later_row.as_deref().unwrap()),
        [EventKind::Started]
    );

    // A home established as gone ends its rows.
    std::fs::remove_dir_all(&b.path).unwrap();
    let gone = pass(&mut collector, &processes);
    assert_eq!(gone.homes[1].present, Some(false));
    assert_eq!(events_of(&gone, &stays_row), [EventKind::Ended]);
    assert_eq!(events_of(&gone, &in_a_row), []);
}

/// A process whose environment does not name its home and that only
/// home A registers is placed in A while every listed home is read.
/// While home B cannot be looked at, B could register it too: it is not
/// placed, and its row in A is neither shown nor ended, and does not
/// start again once B is read.
#[test]
fn a_process_is_not_placed_while_a_listed_home_could_not_be_looked_at() {
    const S1: &str = "55555555-5555-4555-8555-555555555555";
    let tmp = tempfile::tempdir().unwrap();
    let a = made_home(tmp.path(), "a");
    let share = tmp.path().join("share");
    let away = tmp.path().join("away");
    let b = made_home(&share, "b");
    let mut collector = Collector::new(
        synthetic_settings(vec![a.clone(), b.clone()]),
        Admission::Queued,
    );
    let cli = FakeCli::start(None);
    cli.register(&a, S1);
    let sessions = |snapshot: &Snapshot| {
        snapshot
            .agents
            .iter()
            .filter(|row| row.owner == cli.1.key && row.child_id.is_none())
            .map(|row| {
                (
                    row.id.clone(),
                    row.home_id.clone(),
                    row.conversation.session_id.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let first = sessions(&pass(&mut collector, &[&cli]));
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(
        (&first[0].1, first[0].2.as_str()),
        (&a.id(Provider::Claude), S1)
    );
    let id = first[0].0.clone();
    pass(&mut collector, &[&cli]);

    std::fs::rename(&share, &away).unwrap();
    for _ in 0..2 {
        let held = pass(&mut collector, &[&cli]);
        assert_eq!(sessions(&held), []);
        assert_eq!(events_of(&held, &id), []);
        let verdicts: Vec<_> = collector
            .verdicts()
            .iter()
            .filter(|v| v.process == Some(cli.1.key))
            .collect();
        assert_eq!(verdicts.len(), 1, "{verdicts:?}");
        assert_eq!(verdicts[0].status, VerdictStatus::Unknown);
        assert!(
            verdicts[0].reason.contains("could not be looked at"),
            "{verdicts:?}"
        );
    }
    std::fs::rename(&away, &share).unwrap();
    let back = pass(&mut collector, &[&cli]);
    assert_eq!(sessions(&back), first);
    assert_eq!(events_of(&back, &id), []);
}

/// A process withheld because home B cannot be looked at does not hold
/// its row in home A once A is known to be gone: the row ends.
#[test]
fn a_withheld_process_does_not_hold_its_row_in_a_home_that_is_gone() {
    const S1: &str = "66666666-6666-4666-8666-666666666666";
    let tmp = tempfile::tempdir().unwrap();
    let a = made_home(tmp.path(), "a");
    let share = tmp.path().join("share");
    let b = made_home(&share, "b");
    let mut collector = Collector::new(
        synthetic_settings(vec![a.clone(), b.clone()]),
        Admission::Queued,
    );
    let cli = FakeCli::start(None);
    cli.register(&a, S1);
    let id = |snapshot: &Snapshot| {
        snapshot
            .agents
            .iter()
            .find(|row| row.owner == cli.1.key && row.child_id.is_none())
            .map(|row| row.id.clone())
    };
    let id = id(&pass(&mut collector, &[&cli])).unwrap();
    pass(&mut collector, &[&cli]);

    std::fs::remove_dir_all(&a.path).unwrap();
    std::fs::rename(&share, tmp.path().join("away")).unwrap();
    let snapshot = pass(&mut collector, &[&cli]);
    let present: Vec<_> = snapshot.homes.iter().map(|home| home.present).collect();
    assert_eq!(present, [Some(false), None]);
    assert_eq!(events_of(&snapshot, &id), [EventKind::Ended]);
}

/// Each provider's decision on a process whose home could not be looked
/// at names that home.
#[test]
fn every_provider_names_the_home_it_could_not_look_at() {
    let tmp = tempfile::tempdir().unwrap();
    let share = tmp.path().join("share");
    let home = |provider: Provider| Home {
        label: format!("{}-share", provider.id()),
        path: share.join(provider.id()),
        origin: crate::model::Origin::Named,
    };
    let mut settings = synthetic_settings(Vec::new());
    let processes: Vec<_> = [
        (Provider::Claude, "/tools/claude", vec!["claude"]),
        (Provider::Codex, "/tools/codex", vec!["codex"]),
        (Provider::Antigravity, "/tools/agy", vec!["agy"]),
        (
            Provider::Cursor,
            "/tools/node",
            vec![
                "node",
                "/opt/cursor-agent/versions/2026.11.19-f005e9d/index.js",
            ],
        ),
        (Provider::Grok, "/tools/grok", vec!["grok"]),
    ]
    .into_iter()
    .enumerate()
    .map(|(n, (provider, executable, args))| {
        settings.homes[provider] = vec![home(provider)];
        ProcessInfo {
            provider_home: Some(crate::model::ProcessHome::Resolved(home(provider).path)),
            ..ProcessInfo::new(
                ProcessKey {
                    pid: 4_100_000 + n as u32,
                    started: 1,
                },
                executable,
                args.into_iter().map(Into::into).collect(),
            )
        }
    })
    .collect();
    let mut collector = Collector::new(settings, Admission::Queued);
    collector.collect_from(
        ProcessSnapshot {
            processes: processes.clone(),
            ..ProcessSnapshot::default()
        },
        Instant::now(),
        UsageMode::Cached,
    );
    for process in &processes {
        let provider = provider_for_process(process).unwrap();
        let decision = collector
            .verdicts()
            .iter()
            .find(|v| v.process == Some(process.key))
            .unwrap_or_else(|| panic!("{provider:?}: {:?}", collector.verdicts()));
        let shown = crate::wire::display_path(&home(provider).path);
        assert_eq!(decision.status, VerdictStatus::Unknown, "{decision:?}");
        assert!(
            decision.reason.contains(&format!(
                "in home \"{}-share\" ({shown}), which is not available: its directory could not be looked at",
                provider.id()
            )),
            "{decision:?}"
        );
    }
}
