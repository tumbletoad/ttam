use super::super::{
    fixtures::*,
    roots::{Root, writer_rank},
    rows::root_agent,
};
use super::*;
use crate::claude_status::StatuslineReading;
use crate::model::{Activity, Home, ProcessInfo, ProviderResult, Verdict, VerdictStatus, now_ms};
use crate::platform::PidDomain;
use serde_json::json;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

#[test]
fn reused_pid_and_missing_parent_never_create_rows() {
    let mut f = Fixture::new();
    f.process.args.clear();
    fs::create_dir_all(f.home.path.join("sessions")).unwrap();
    fs::write(
        f.home.path.join("sessions/55.json"),
        json!({"pid":55,"procStart":899,"sessionId":SESSION,"cwd":"/fixture"}).to_string(),
    )
    .unwrap();
    f.native("orphan", None, 2000, false);
    assert!(f.collect(&mut ClaudeCollector::new()).agents.is_empty());
    assert!(
        ClaudeCollector::new()
            .collect(&f.home, &[])
            .agents
            .is_empty()
    );
}

#[test]
fn shared_conversation_has_one_writer_and_one_set_of_children() {
    let f = Fixture::new();
    fs::write(
        f.project.join(format!("{SESSION}.jsonl")),
        assistant("one", 100),
    )
    .unwrap();
    f.native("child", None, 2000, false);
    fs::write(
        f.session.join("subagents/agent-child.meta.json"),
        json!({"agentType":"reviewer","description":"Check synthetic behavior"}).to_string(),
    )
    .unwrap();
    let mut newest = f.process.clone();
    newest.key.pid += 1;
    newest.key.started += 1;
    newest.started_at_ms = 1500;
    let mut collector = ClaudeCollector::new();
    let window = StatuslineReading {
        session_id: SESSION.into(),
        written_at_ms: 2000,
        context_capacity: Some(200_000),
        windows: Vec::new(),
    };
    let result = collector.collect_with(
        &f.home,
        &[f.process.clone(), newest.clone()],
        &[window],
        now_ms(),
    );
    assert_eq!(result.agents.len(), 3);
    let shared = result
        .agents
        .iter()
        .find(|a| a.owner == f.process.key)
        .unwrap();
    assert_eq!(shared.shared_with, Some(newest.key));
    assert_eq!(shared.usage.input_tokens, None);
    assert_eq!(shared.usage.context_capacity, Some(200_000));
    let writer = format!("likely writer PID {}", newest.key.pid);
    let mut verdicts = result.verdicts.iter();
    let verdict = verdicts.find(|v| v.process == Some(f.process.key)).unwrap();
    assert!(verdict.details[0].ends_with(&writer), "{verdict:?}");
    let writer = result
        .agents
        .iter()
        .find(|a| a.owner == newest.key && a.parent_id.is_none())
        .unwrap();
    assert_eq!(writer.usage.input_tokens, Some(170));
    let child = result
        .agents
        .iter()
        .find(|a| a.parent_id.is_some())
        .unwrap();
    assert_eq!(child.owner, newest.key);
    assert_eq!(child.name, "Check synthetic behavior");
    assert_eq!(child.agent_type.as_deref(), Some("reviewer"));
    fs::write(
        f.session.join("subagents/agent-child.meta.json"),
        json!({"agentType":"reviewer","description":"\u{202e} "}).to_string(),
    )
    .unwrap();
    let result = collector.collect(&f.home, &[f.process.clone(), newest.clone()]);
    assert!(
        result
            .agents
            .iter()
            .any(|a| a.parent_id.is_some() && a.name == "reviewer")
    );
    newest.suspended = true;
    let result = collector.collect(&f.home, &[f.process.clone(), newest.clone()]);
    assert_eq!(result.agents.len(), 3);
    assert_eq!(
        result
            .agents
            .iter()
            .find(|a| a.owner == newest.key)
            .unwrap()
            .shared_with,
        Some(f.process.key)
    );
    // A later writer incarnation cannot adopt an old child's identity.
    newest.suspended = false;
    newest.started_at_ms = 3000;
    let result = collector.collect(&f.home, &[f.process.clone(), newest]);
    assert_eq!(result.agents.len(), 2);
    assert!(result.agents.iter().all(|a| a.parent_id.is_none()));
}

/// Each session of a home gets its part of one read budget, and they take
/// turns at going first. More than 32 are not read.
#[test]
fn the_sessions_of_a_home_share_its_reads_in_turns() {
    let f = Fixture::new();
    let processes: Vec<_> = (1..=33)
        .map(|n| {
            let session = format!("{n:08}-2222-4333-8444-555555555555");
            let process = f.other_writer(&session, n, 0);
            let history = filler(2000, 1024).repeat(64);
            fs::write(f.project.join(format!("{session}.jsonl")), history).unwrap();
            process
        })
        .collect();
    let mut collector = ClaudeCollector::new();
    let passes: Vec<_> = (0..32)
        .map(|_| collector.collect(&f.home, &processes))
        .collect();
    let said = |source: &ProviderResult, text| {
        let mut said = source.diagnostics.iter();
        said.any(|diagnostic| diagnostic.message.contains(text))
    };
    assert!(said(&passes[0], "512 KiB collection read budget exhausted"));
    let mut first = BTreeSet::new();
    for pass in &passes {
        assert_eq!(pass.agents.len(), 32);
        assert!(said(pass, "live root limit reached"));
        let left_out = |v: &&Verdict| v.status == VerdictStatus::Unknown;
        assert_eq!(pass.verdicts.iter().filter(left_out).count(), 1);
        first.insert(&pass.agents[0].id);
    }
    assert_eq!(first.len(), 32);
}

#[test]
fn registry_metadata_names_versions_shell_and_basename_fallback() {
    let f = Fixture::new();
    let mut root = Root {
        registration: Some(
            serde_json::from_value(json!({
                "pid":55,"sessionId":SESSION,"name":"Synthetic review","version":"2.1.0",
                "cwd":"C:/projects/example","status":"shell","statusUpdatedAt":now_ms()
            }))
            .unwrap(),
        ),
        process: f.process.clone(),
        resumed: false,
        session: SESSION.into(),
        evidence: "synthetic".into(),
    };
    let agent = root_agent(&f.home, &root, now_ms());
    assert_eq!(agent.name, "Synthetic review");
    assert_eq!(agent.version.as_deref(), Some("2.1.0"));
    assert_eq!(agent.activity, Activity::Shell);
    assert_eq!((agent.surface, agent.surface_source), (None, None));
    // The entrypoint names the surface, else the kind.
    let reg = root.registration.as_mut().unwrap();
    reg.kind = Some("interactive".into());
    let agent = root_agent(&f.home, &root, now_ms());
    assert_eq!(agent.surface.as_deref(), Some("interactive"));
    assert_eq!(
        agent.surface_source.as_deref(),
        Some(r#"Claude session registration kind "interactive""#)
    );
    root.registration.as_mut().unwrap().entrypoint = Some("t3-code".into());
    let agent = root_agent(&f.home, &root, now_ms());
    assert_eq!(agent.surface.as_deref(), Some("t3-code"));
    assert_eq!(
        agent.surface_source.as_deref(),
        Some(r#"Claude session registration entrypoint "t3-code""#)
    );
    for name in [None, Some(" \u{200e} ".into())] {
        root.registration.as_mut().unwrap().name = name;
        assert_eq!(root_agent(&f.home, &root, now_ms()).name, "example");
    }
    // A verbatim working directory reaches the row without its prefix.
    root.registration.as_mut().unwrap().cwd = Some(r"\\?\C:\Users\u\Projects\thing".into());
    let agent = root_agent(&f.home, &root, now_ms());
    assert_eq!(agent.project.as_deref(), Some(r"C:\Users\u\Projects\thing"));
    assert_eq!(agent.name, "thing");
    root.registration = None;
    assert_eq!(root_agent(&f.home, &root, now_ms()).name, "fixture");
}

#[test]
fn writer_prefers_not_suspended_then_working_then_newest_session_start() {
    let f = Fixture::new();
    let mut older = Root {
        registration: Some(
            serde_json::from_value(
                json!({"pid":55,"sessionId":SESSION,"status":"busy","startedAt":2000}),
            )
            .unwrap(),
        ),
        process: f.process.clone(),
        resumed: false,
        session: SESSION.into(),
        evidence: "synthetic".into(),
    };
    let mut newer = Root {
        registration: Some(
            serde_json::from_value(
                json!({"pid":56,"sessionId":SESSION,"status":"idle","startedAt":3000}),
            )
            .unwrap(),
        ),
        process: f.process.clone(),
        resumed: false,
        session: SESSION.into(),
        evidence: "synthetic".into(),
    };
    assert!(writer_rank(&older) > writer_rank(&newer));
    older.process.suspended = true;
    assert!(writer_rank(&older) < writer_rank(&newer));
    older.process.suspended = false;
    newer.registration.as_mut().unwrap().status = Some("busy".into());
    assert!(writer_rank(&older) < writer_rank(&newer));
    older.registration.as_mut().unwrap().started_at = Some(Scalar::Number(4000));
    assert!(writer_rank(&older) > writer_rank(&newer));
}

#[test]
fn desktop_helpers_are_never_cli_owners_even_with_uuid_arguments() {
    let mut f = Fixture::new();
    f.process.executable = PathBuf::from("C:/Program Files/WindowsApps/Claude/claude.exe");
    assert!(f.collect(&mut ClaudeCollector::new()).agents.is_empty());
    f.process.executable = PathBuf::from("C:/Claude/claude.exe");
    f.process.args.push("--type=renderer".into());
    assert!(f.collect(&mut ClaudeCollector::new()).agents.is_empty());
    assert!(argument_session(&["--resume".into(), "latest".into()]).is_none());
    assert!(
        argument_session(&["--resume".into(), SESSION.into()])
            .unwrap()
            .1
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_registration_requires_exact_native_ticks_and_reports_activity() {
    let mut f = Fixture::new();
    f.process.args.clear();
    fs::create_dir_all(f.home.path.join("sessions")).unwrap();
    fs::write(f.home.path.join("sessions/55.json"), json!({"pid":55,"procStart":900,"sessionId":SESSION,"cwd":"/fixture","status":"busy","statusUpdatedAt":1_500}).to_string()).unwrap();
    let result = f.collect(&mut ClaudeCollector::new());
    assert_eq!(result.agents.len(), 1);
    assert_eq!(result.agents[0].activity, Activity::Working);
    assert_eq!(result.agents[0].activity_since_ms, Some(1_500));
    // The registration's time is not that of the stop.
    f.process.suspended = true;
    let stopped = f.collect(&mut ClaudeCollector::new());
    assert_eq!(stopped.agents[0].activity, Activity::Suspended);
    assert_eq!(stopped.agents[0].activity_since_ms, None);
    f.process.suspended = false;
    f.process.key.started += 1;
    assert!(f.collect(&mut ClaudeCollector::new()).agents.is_empty());
}

#[test]
fn unchanged_bad_registrations_leave_room_to_discover_a_new_child() {
    for (count, bytes) in [(MAX_FILES, 1), (CYCLE_BYTES / MAX_RECORD, MAX_RECORD)] {
        let f = Fixture::new();
        register(&f, json!({"pid":55,"procStart":"900","sessionId":SESSION}));
        let malformed = vec![b'{'; bytes];
        for i in 0..count {
            fs::write(f.home.path.join(format!("sessions/z{i}.json")), &malformed).unwrap();
        }
        let mut collector = ClaudeCollector::new();
        let processes = std::slice::from_ref(&f.process);
        let first = collector.collect_with(&f.home, processes, &[], 2_000);
        assert_eq!(first.agents.len(), 1);
        f.native("arrived", None, 1500, false);
        let result = collector.collect_with(&f.home, processes, &[], 3_000);
        assert!(
            result
                .agents
                .iter()
                .any(|a| a.child_id.as_deref() == Some("arrived")),
            "{count} bad registrations consumed the child's allowance"
        );
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("unknown schema"))
        );
        let bad = result
            .verdicts
            .iter()
            .filter(|v| v.status == VerdictStatus::Unknown && v.reason.contains("invalid JSON"));
        assert_eq!(bad.count(), count);
    }
}

#[test]
fn a_cached_bad_registration_alone_keeps_startup_arguments_in_doubt() {
    let f = Fixture::new();
    let dir = f.home.path.join("sessions");
    register(&f, json!({}));
    fs::write(dir.join("0.json"), "{").unwrap();
    let mut collector = ClaudeCollector::new();
    assert!(f.collect(&mut collector).agents.is_empty());

    // The retry reads the repaired first file. Only the cached failure remains.
    let other = json!({"pid":66,"procStart":"901","sessionId":SESSION});
    fs::write(dir.join("0.json"), other.to_string()).unwrap();
    let partial = f.collect(&mut collector);
    assert!(partial.agents.is_empty());
    assert!(
        partial
            .verdicts
            .iter()
            .any(|v| { v.subject == "registration 55.json" && v.status == VerdictStatus::Unknown })
    );
    assert!(
        partial
            .diagnostics
            .iter()
            .any(|d| d.message.contains("unknown schema"))
    );

    fs::remove_file(dir.join("55.json")).unwrap();
    let complete = f.collect(&mut collector);
    assert_eq!(complete.agents.len(), 1);
    assert_eq!(complete.agents[0].conversation.session_id, SESSION);
}

#[test]
fn repairing_a_bad_registration_replaces_uncertainty_even_with_the_same_stamp() {
    let f = Fixture::new();
    let resumed = "22222222-2222-4222-8222-222222222222";
    let fixed = json!({"pid":55,"procStart":"900","sessionId":resumed}).to_string();
    let dir = f.home.path.join("sessions");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("55.json");
    fs::write(&path, vec![b'{'; fixed.len()]).unwrap();
    fs::write(dir.join("0.json"), "{").unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    let mut collector = ClaudeCollector::new();
    for _ in 0..2 {
        // The bad registration keeps even the startup session uncertain.
        let result = f.collect(&mut collector);
        assert!(result.agents.is_empty());
        assert!(
            result
                .verdicts
                .iter()
                .any(|v| v.subject == "registration 55.json"
                    && v.status == VerdictStatus::Unknown
                    && v.reason.contains("invalid JSON"))
        );
    }

    fs::write(&path, &fixed).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    for _ in 0..2 {
        let result = f.collect(&mut collector);
        if let Some(row) = result.agents.first() {
            assert_eq!(row.conversation.session_id, resumed);
            assert_eq!(result.agents.len(), 1);
            return;
        }
    }
    panic!("the repaired registration was never reconsidered");
}

#[test]
fn a_live_registration_survives_a_cold_scan_with_a_full_byte_budget_of_bad_records() {
    let f = Fixture::new();
    const RESUMED: &str = "22222222-2222-4222-8222-222222222222";
    register(
        &f,
        json!({"pid":55, "procStart":"900", "sessionId":RESUMED}),
    );
    let malformed = vec![b'{'; MAX_RECORD];
    for n in 0..CYCLE_BYTES / MAX_RECORD {
        fs::write(f.home.path.join(format!("sessions/0{n}.json")), &malformed).unwrap();
    }

    let result =
        ClaudeCollector::new().collect_with(&f.home, std::slice::from_ref(&f.process), &[], 2_000);
    assert_eq!(result.agents.len(), 1);
    assert_eq!(result.agents[0].conversation.session_id, RESUMED);
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.message.contains("collection budget exhausted"))
    );
}

#[test]
fn a_live_registration_precedes_unreadable_history_in_the_read_budget() {
    let f = Fixture::new();
    const RESUMED: &str = "22222222-2222-4222-8222-222222222222";
    register(
        &f,
        json!({"pid":55, "procStart":"900", "sessionId":RESUMED}),
    );
    for n in 0..MAX_FILES {
        fs::write(f.home.path.join(format!("sessions/0{n}.json")), "{").unwrap();
    }
    // More live processes than the lookup limit. The directory cannot
    // be scanned completely in either process enumeration order.
    let mut processes = vec![f.process.clone()];
    for n in 0..MAX_FILES {
        let mut other = f.process.clone();
        other.key.pid = 60_000 + n as u32;
        other.args.clear();
        processes.push(other);
    }
    for _ in 0..2 {
        let result = ClaudeCollector::new().collect_with(&f.home, &processes, &[], 2_000);
        let sessions: Vec<_> = result
            .agents
            .iter()
            .map(|agent| agent.conversation.session_id.as_str())
            .collect();
        assert_eq!(sessions, [RESUMED]);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("metadata is incomplete"))
        );
        processes.reverse();
    }
}

#[test]
fn a_live_registration_outside_the_listing_still_needs_its_creation_identity() {
    let mut f = Fixture::new();
    let dir = f.home.path.join("sessions");
    fs::create_dir(&dir).unwrap();
    for n in 0..MAX_ENTRIES + 2 {
        let pid = 10_000 + n;
        fs::write(
            dir.join(format!("{pid}.json")),
            json!({"pid":pid,"procStart":"900","sessionId":SESSION}).to_string(),
        )
        .unwrap();
    }
    // Pick a name beyond the prefix on this filesystem, without relying
    // on creation order or changing the directory after the listing.
    let path = fs::read_dir(&dir)
        .unwrap()
        .nth(MAX_ENTRIES)
        .unwrap()
        .unwrap()
        .path();
    f.process.key.pid = path.file_stem().unwrap().to_str().unwrap().parse().unwrap();
    let mut collector = ClaudeCollector::new();
    let mut collect =
        |f: &Fixture| collector.collect_with(&f.home, std::slice::from_ref(&f.process), &[], 2_000);
    let result = collect(&f);
    assert_eq!(result.agents.len(), 1);
    assert_eq!(result.agents[0].owner, f.process.key);
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.message.contains("directory entry limit"))
    );
    // The name is a read priority, never evidence. The incomplete
    // directory also cannot justify using the startup arguments.
    f.process.key.started += 1;
    assert!(collect(&f).agents.is_empty());
    f.process.key.started -= 1;
    fs::remove_file(path).unwrap();
    assert!(collect(&f).agents.is_empty());
}

#[test]
fn a_session_whose_environment_names_its_home_keeps_progressing_beside_many_unplaced() {
    let f = Fixture::new();
    let copy = Home {
        label: "copy".into(),
        path: f._tmp.path().join("copy"),
        origin: crate::model::Origin::Named,
    };
    let homes = [f.home.clone(), copy.clone()];
    // As many CLIs as a home's per-cycle file limit, their environment
    // unknown and each registered in both homes, so shown in none.
    let mut processes: Vec<ProcessInfo> = (0..MAX_FILES as u32)
        .map(|n| {
            let mut p = f.process.clone();
            p.key.pid = 10_000 + n;
            p.args.clear();
            p.provider_home = None;
            for home in &homes {
                let sessions = home.path.join("sessions");
                fs::create_dir_all(&sessions).unwrap();
                fs::write(
                    sessions.join(format!("{}.json", p.key.pid)),
                    json!({"pid":p.key.pid,"procStart":"900","sessionId":SESSION}).to_string(),
                )
                .unwrap();
            }
            p
        })
        .collect();
    // One more session whose environment names the home. Its
    // registration sorts after theirs, and it has no CLI arguments.
    let mut named = f.process.clone();
    named.args.clear();
    register(
        &f,
        json!({"pid":55,"procStart":"900","sessionId":SESSION,"status":"busy","statusUpdatedAt":now_ms()}),
    );
    processes.push(named);
    let mut collector = ClaudeCollector::new();
    let mut cycles = Vec::new();
    for _ in 0..4 {
        let mut cycle = processes.clone();
        for home in &homes {
            collector.read_registrations(home, &cycle);
        }
        let pass = crate::homes::PassHomes {
            read: homes.to_vec(),
            unknown: Vec::new(),
        };
        let unplaced = collector.place(&pass, &mut cycle);
        let (mut shown, mut unknown, mut limited) = (false, false, false);
        for home in &homes {
            let result = collector.collect(home, &cycle);
            shown |= result
                .agents
                .iter()
                .any(|row| row.owner.pid == 55 && row.child_id.is_none());
            unknown |= result.verdicts.iter().any(|v| {
                v.process.is_some_and(|key| key.pid == 55)
                    && v.status == VerdictStatus::Unknown
                    && v.reason.contains("incomplete")
            });
            limited |= result
                .diagnostics
                .iter()
                .any(|d| d.message.contains("metadata file limit reached"));
        }
        cycles.push((shown, unknown, limited, unplaced.len()));
    }
    // The known home gets its registration even in the limited first
    // pass. Unchanged files cost no reads on the following passes.
    assert_eq!(cycles[0], (true, false, true, MAX_FILES));
    assert_eq!(cycles[1..], [(true, false, false, MAX_FILES); 3]);
}

#[test]
fn a_process_is_shown_only_in_the_home_its_environment_selects() {
    let mut f = Fixture::new();
    register(
        &f,
        json!({"pid":55,"procStart":"900","sessionId":SESSION,"status":"busy","statusUpdatedAt":now_ms()}),
    );
    // Its own home: shown.
    assert_eq!(f.collect(&mut ClaudeCollector::new()).agents.len(), 1);
    // A copy of a home, registration included, is another home: the
    // registration there is refused, and so are the CLI arguments.
    f.process.provider_home = Some(crate::model::ProcessHome::Resolved(
        f._tmp.path().join("other-home"),
    ));
    let result = f.collect(&mut ClaudeCollector::new());
    assert!(result.agents.is_empty());
    assert!(
        result
            .verdicts
            .iter()
            .any(|v| v.status == VerdictStatus::Rejected
                && v.reason.contains("belongs to another home")),
        "{:?}",
        result.verdicts
    );
    // An unknown home: its registration places it, before collection.
    f.process.provider_home = None;
    let place = |f: &Fixture| {
        let mut collector = ClaudeCollector::new();
        let mut processes = [f.process.clone()];
        collector.read_registrations(&f.home, &processes);
        let pass = crate::homes::PassHomes {
            read: vec![f.home.clone()],
            unknown: Vec::new(),
        };
        let unplaced = collector.place(&pass, &mut processes);
        assert!(unplaced.is_empty());
        let result = collector.collect(&f.home, &processes);
        (processes[0].provider_home.clone(), result.agents.len())
    };
    let placed = crate::model::ProcessHome::Resolved(f.home.path.clone());
    assert_eq!(place(&f), (Some(placed), 1));
    // Without one, its arguments alone place it nowhere.
    fs::remove_file(f.home.path.join("sessions/55.json")).unwrap();
    assert_eq!(place(&f), (None, 0));
}

#[test]
fn registration_requires_exact_native_creation_token_on_every_platform() {
    // Windows procStart is the decimal creation FILETIME; Linux uses start
    // ticks. Both are ProcessKey.started, compared exactly. Invented:
    // 2025-12-31T00:00:00Z plus 11 ticks, above 2^53 and odd, so a
    // round trip through f64 would change it.
    const FILETIME: u64 = 134_116_128_000_000_011;
    for proc_start in [json!(FILETIME.to_string()), json!(FILETIME)] {
        let mut f = Fixture::new();
        f.process.args.clear();
        f.process.key.started = FILETIME;
        register(
            &f,
            json!({"pid":55,"procStart":proc_start,"sessionId":SESSION,"status":"busy","statusUpdatedAt":now_ms()}),
        );
        let result = f.collect(&mut ClaudeCollector::new());
        assert_eq!(result.agents.len(), 1, "{proc_start}");
        assert_eq!(result.agents[0].activity, Activity::Working);
        assert_eq!(
            result.agents[0].evidence,
            registration_evidence(&PidDomain::current())
        );
        assert!(
            result
                .verdicts
                .iter()
                .any(|v| v.status == VerdictStatus::Shown
                    && v.row_id.as_deref() == Some(result.agents[0].id.as_str()))
        );
    }
    let mut f = Fixture::new();
    f.process.args.clear();
    f.process.key.started = FILETIME;
    for (proc_start, reason) in [
        (
            json!((FILETIME + 1).to_string()),
            "differs from the process creation identity",
        ),
        (json!(null), "no procStart"),
        (json!("2026-11-13T00:00:00Z"), "no procStart"),
    ] {
        register(
            &f,
            json!({"pid":55,"procStart":proc_start,"sessionId":SESSION}),
        );
        let result = f.collect(&mut ClaudeCollector::new());
        assert!(result.agents.is_empty(), "{proc_start}");
        let rejected = result
            .verdicts
            .iter()
            .find(|v| v.subject == "registration 55.json")
            .unwrap();
        assert_eq!(rejected.status, VerdictStatus::Rejected);
        assert!(rejected.reason.contains(reason), "{}", rejected.reason);
        // The live CLI itself is explained as unknown, with the reason.
        let process = result
            .verdicts
            .iter()
            .find(|v| v.subject == "process")
            .unwrap();
        assert_eq!(process.status, VerdictStatus::Unknown);
        assert!(process.details[0].contains(reason));
    }
}

/// On macOS a registration names its process's start in `ps -o lstart`
/// text, in UTC and to the second, and the native token is
/// microseconds since the epoch.
#[test]
fn a_macos_registration_matches_its_process_start_to_the_second() {
    // Invented: 2026-12-07T01:15:48.250731Z.
    const STARTED: u64 = 1_796_606_148_250_731;
    let mut f = Fixture::new();
    f.process.args.clear();
    f.process.key.started = STARTED;
    let mut collector = ClaudeCollector::in_domain(PidDomain {
        platform: "darwin",
        host: None,
        namespace: None,
    });
    let registration = |proc_start: serde_json::Value| json!({"pid":55,"procStart":proc_start,"pidDomain":"darwin","sessionId":SESSION,"status":"busy","statusUpdatedAt":now_ms()});
    register(&f, registration(json!("Mon Dec  7 01:15:48 2026")));
    let result = f.collect(&mut collector);
    assert_eq!(result.agents.len(), 1);
    assert_eq!(
        result.agents[0].evidence,
        "macOS registration PID and start time to the second"
    );
    for (proc_start, reason) in [
        // A second later, as another process given the PID.
        (json!("Mon Dec  7 01:15:49 2026"), "differs from"),
        // The day before, or in local time an hour off.
        (json!("Sun Dec  6 01:15:48 2026"), "differs from"),
        (json!("Mon Dec  7 02:15:48 2026"), "differs from"),
        // The decimal token is not the form macOS registrations take.
        (json!(STARTED.to_string()), "no procStart"),
        (json!(STARTED), "no procStart"),
        (json!("Mon Dec 7 01:15 2026"), "no procStart"),
        (json!("Mon Dec 32 01:15:48 2026"), "no procStart"),
        (json!("Tue Dec  7 01:15:48 2026"), "no procStart"),
    ] {
        register(&f, registration(proc_start.clone()));
        let result = f.collect(&mut collector);
        assert!(result.agents.is_empty(), "{proc_start}");
        let rejected = result
            .verdicts
            .iter()
            .find(|v| v.subject == "registration 55.json")
            .unwrap();
        assert!(rejected.reason.contains(reason), "{}", rejected.reason);
    }
    // A macOS registration seen on another system is from another one.
    let mut linux = ClaudeCollector::in_domain(PidDomain {
        platform: "linux",
        host: None,
        namespace: None,
    });
    register(&f, registration(json!("Mon Dec  7 01:15:48 2026")));
    assert!(f.collect(&mut linux).agents.is_empty());
}

#[test]
fn current_registration_overrides_immutable_startup_arguments() {
    let f = Fixture::new();
    let switched = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    register(
        &f,
        json!({"pid":55,"procStart":"900","sessionId":switched,"status":"idle","statusUpdatedAt":now_ms()}),
    );
    let result = f.collect(&mut ClaudeCollector::new());
    assert_eq!(result.agents.len(), 1);
    assert_eq!(result.agents[0].conversation.session_id, switched);
}

#[test]
fn pid_domain_from_another_machine_or_os_is_rejected() {
    let mut f = Fixture::new();
    f.process.args.clear();
    let mut collector = ClaudeCollector::new();
    collector.domain = PidDomain {
        platform: "linux",
        host: Some("synthetic-machine".into()),
        namespace: Some("pid:[1]".into()),
    };
    for (domain, shown) in [
        (json!(null), true),
        (json!("linux:synthetic-machine:pid:[1]"), true),
        (json!("linux:other-machine:pid:[1]"), false),
        (json!("win32:synthetic-host"), false),
        (json!(42), false),
    ] {
        register(
            &f,
            json!({"pid":55,"procStart":"900","pidDomain":domain,"sessionId":SESSION}),
        );
        let result = f.collect(&mut collector);
        assert_eq!(result.agents.len(), usize::from(shown), "{domain}");
        if !shown {
            assert!(
                result
                    .verdicts
                    .iter()
                    .any(|v| v.status == VerdictStatus::Rejected && v.reason.contains("pidDomain"))
            );
        }
    }
}

#[test]
fn stale_registrations_and_unidentified_clis_are_explained_not_shown() {
    let mut f = Fixture::new();
    f.process.args.clear();
    fs::create_dir_all(f.home.path.join("sessions")).unwrap();
    // Another boot's registration whose PID is not a live candidate.
    fs::write(
        f.home.path.join("sessions/77.json"),
        json!({"pid":77,"procStart":"12","sessionId":SESSION}).to_string(),
    )
    .unwrap();
    fs::write(f.home.path.join("sessions/bad.json"), "{not json").unwrap();
    let result = f.collect(&mut ClaudeCollector::new());
    assert!(result.agents.is_empty());
    let stale = result
        .verdicts
        .iter()
        .find(|v| v.subject == "registration 77.json")
        .unwrap();
    assert_eq!(stale.status, VerdictStatus::Rejected);
    assert!(stale.reason.contains("stale registration"));
    assert!(
        result
            .verdicts
            .iter()
            .any(|v| v.subject == "registration bad.json"
                && v.status == VerdictStatus::Unknown
                && v.reason.contains("invalid JSON"))
    );
    let process = result
        .verdicts
        .iter()
        .find(|v| v.subject == "process")
        .unwrap();
    assert_eq!(process.status, VerdictStatus::Unknown);
    assert_eq!(process.process, Some(f.process.key));
}

/// Two Claude homes can have the same trouble, so a note names its home and
/// neither stands in for the other.
#[test]
fn a_note_names_the_home_it_is_about() {
    let mut snapshot = crate::model::Snapshot::empty();
    for label in ["claude", "work"] {
        let mut f = Fixture::new();
        f.home.label = label.into();
        register(&f, json!({"pid":"not a number"}));
        let mut result = f.collect(&mut ClaudeCollector::new());
        snapshot.diagnostics.append(&mut result.diagnostics);
    }
    crate::collector::settle_order(&mut snapshot);
    let sources = snapshot.diagnostics.iter().map(|note| note.source.as_str());
    assert_eq!(Vec::from_iter(sources), ["claude:claude", "claude:work"]);
}
