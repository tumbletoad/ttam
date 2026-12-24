use super::super::AntigravityCollector;
use super::super::databases::STEP_DONE;
use super::super::tests::{Fixture, QUIET, ROOT, args, process};
use super::*;
use crate::model::{Activity, Missed};
use crate::platform::tests::Holder;
use std::collections::HashSet;
use std::fs::{self, File};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// A holder as the scan gives an `agy` CLI.
fn agy(holder: &Holder) -> ProcessInfo {
    let key = holder.key();
    ProcessInfo {
        key,
        executable: "C:\\tools\\agy.exe".into(),
        ..process(key.pid, &["agy"], None)
    }
}

#[test]
fn a_cli_that_let_its_database_go_is_found_by_its_presence_lock() {
    let f = Fixture::new();
    let home = Home {
        label: f.home.label.clone(),
        path: fs::canonicalize(&f.home.path).unwrap(),
        origin: crate::model::Origin::Named,
    };
    // agy closed the idle conversation's database, which removed its
    // -wal and -shm, and keeps the lock open.
    f.conversation(QUIET, Some(("CASCADE_RUN_STATUS_IDLE", false, "", "")));
    f.step(QUIET, 0, 15, STEP_DONE);
    let presence = home.path.join("presence");
    fs::create_dir_all(&presence).unwrap();
    let lock = presence.join(format!("{QUIET}.lock"));
    fs::write(&lock, b"").unwrap();
    // A lock that no process holds any more, as a clean exit leaves it.
    fs::write(presence.join(format!("{ROOT}.lock")), b"").unwrap();
    let holder = Holder::start(&[&lock]);
    let cli = agy(&holder);
    let mut collector = AntigravityCollector::new();
    let owners = collector.owners(
        &home,
        std::slice::from_ref(&cli),
        &Missed::default(),
        &AtomicBool::new(false),
    );
    assert_eq!(owners.owners.len(), 1, "{:?}", owners.diagnostics);
    assert_eq!(owners.owners[0].session_id, QUIET);
    assert_eq!(
        owners.owners[0].evidence,
        crate::platform::ANTIGRAVITY_LOCK_OWNER
    );
    let result = collector.collect(
        &home,
        std::slice::from_ref(&cli),
        &Missed::default(),
        &owners.owners,
    );
    assert_eq!(result.agents.len(), 1);
    assert_eq!(result.agents[0].activity, Activity::Idle);
    // Reading the closed database created nothing beside it.
    let conversations = home.path.join("conversations");
    assert!(!conversations.join(format!("{QUIET}.db-wal")).exists());
    assert!(!conversations.join(format!("{QUIET}.db-shm")).exists());

    // A process that started after the lock was written reopened it,
    // as a resumed conversation does: found while it is remembered...
    let mut resumed = cli.clone();
    resumed.provider_home = Some(crate::model::ProcessHome::Resolved(home.path.clone()));
    resumed.started_at_ms = crate::model::now_ms() + 60_000;
    let stop = AtomicBool::new(false);
    let again = collector.owners(
        &home,
        std::slice::from_ref(&resumed),
        &Missed::default(),
        &stop,
    );
    assert_eq!(again.owners.len(), 1);
    // ...and not asked about by a monitor that never saw it, which says
    // so.
    let fresh = AntigravityCollector::new().owners(&home, &[resumed], &Missed::default(), &stop);
    assert!(fresh.owners.is_empty());
    assert!(
        fresh
            .diagnostics
            .iter()
            .any(|d| d.message.contains("1 agy CLI process holds none")),
        "{:?}",
        fresh.diagnostics
    );
}

/// An empty file at `path`, last written `ago` before now.
fn written(path: &Path, ago: Duration) {
    let file = File::create(path).unwrap();
    file.set_modified(std::time::SystemTime::now() - ago)
        .unwrap();
}

/// The kernel's answers when `holds` names the process that holds each
/// held file, and every other file is held by none; each file asked is
/// recorded in `asked`.
fn kernel<'a>(
    holds: &'a [(&'a Path, ProcessKey)],
    asked: &'a std::cell::RefCell<Vec<PathBuf>>,
) -> impl FnOnce(&[PathBuf], &[ProcessKey]) -> crate::platform::FileOwners + 'a {
    move |files, _| {
        asked.borrow_mut().extend_from_slice(files);
        crate::platform::FileOwners {
            answers: files
                .iter()
                .map(|file| crate::platform::Holders {
                    owners: holds
                        .iter()
                        .filter(|(held, _)| held == file)
                        .map(|(_, key)| *key)
                        .collect(),
                    complete: true,
                })
                .collect(),
            ..Default::default()
        }
    }
}

#[test]
fn a_conversation_held_by_both_its_files_is_one_session_of_its_database() {
    let f = Fixture::new();
    let database = f.home.path.join("conversations").join(format!("{ROOT}.db"));
    fs::write(&database, b"").unwrap();
    fs::write(database.with_extension("db-wal"), b"").unwrap();
    let presence = f.home.path.join("presence");
    fs::create_dir_all(&presence).unwrap();
    let lock = presence.join(format!("{ROOT}.lock"));
    fs::write(&lock, b"").unwrap();
    let cli = process(5000, &["agy"], None);
    let holds = [(database.as_path(), cli.key), (lock.as_path(), cli.key)];
    let owners = AntigravityCollector::new()
        .owners_with(&f.home, &[cli], kernel(&holds, &Default::default()))
        .owners;
    assert_eq!(owners.len(), 1, "{owners:?}");
    assert_eq!(owners[0].evidence, crate::platform::ANTIGRAVITY_OWNER);
}

#[test]
fn a_directory_that_cannot_be_read_leaves_its_conversations_unknown() {
    let f = Fixture::new();
    fs::write(f.home.path.join("presence"), b"").unwrap();
    let cli = process(5000, &["agy"], None);
    let mut collector = AntigravityCollector::new();
    let found = collector.owners_with(
        &f.home,
        std::slice::from_ref(&cli),
        kernel(&[], &Default::default()),
    );
    let notes: Vec<&str> = found.diagnostics.iter().map(|d| &*d.message).collect();
    assert!(
        notes
            .iter()
            .any(|n| n.contains("presence directory could not be read")),
        "{notes:?}"
    );
    assert!(collector.homes[&f.home.path].files.unverified);
}

#[test]
fn a_leftover_lock_does_not_hide_the_database_that_is_held() {
    let f = Fixture::new();
    let conversations = f.home.path.join("conversations");
    let presence = f.home.path.join("presence");
    fs::create_dir_all(&presence).unwrap();
    let database = conversations.join(format!("{ROOT}.db"));
    fs::write(&database, b"").unwrap();
    fs::write(conversations.join(format!("{ROOT}.db-wal")), b"").unwrap();
    // A forced stop of a CLI left this conversation's lock.
    fs::write(presence.join(format!("{ROOT}.lock")), b"").unwrap();
    let cli = process(5000, &["agy"], None);
    let processes = std::slice::from_ref(&cli);
    let holds = [(database.as_path(), cli.key)];
    let mut collector = AntigravityCollector::new();
    let shown: Vec<usize> = (0..4)
        .map(|_| {
            let asked = Default::default();
            collector
                .owners_with(&f.home, processes, kernel(&holds, &asked))
                .owners
                .len()
        })
        .collect();
    assert_eq!(shown, [1, 1, 1, 1]);
}

#[test]
fn a_resumed_conversation_stays_found_by_its_older_lock_once_its_database_goes() {
    let f = Fixture::new();
    let database = f.home.path.join("conversations").join(format!("{ROOT}.db"));
    let wal = database.with_extension("db-wal");
    fs::write(&database, b"").unwrap();
    fs::write(&wal, b"").unwrap();
    let presence = f.home.path.join("presence");
    fs::create_dir_all(&presence).unwrap();
    // Opened again by the process, which wrote nothing to it.
    let lock = presence.join(format!("{ROOT}.lock"));
    written(&lock, Duration::from_secs(3_600));
    let mut cli = process(5000, &["agy"], None);
    cli.started_at_ms = crate::model::now_ms();
    let processes = std::slice::from_ref(&cli);
    let mut collector = AntigravityCollector::new();
    let asked = Default::default();
    let both = [(database.as_path(), cli.key), (lock.as_path(), cli.key)];
    let loaded = collector.owners_with(&f.home, processes, kernel(&both, &asked));
    assert_eq!(loaded.owners.len(), 1);
    assert_eq!(*asked.borrow(), [database]);
    fs::remove_file(&wal).unwrap();
    let holds = [(lock.as_path(), cli.key)];
    let idle = collector.owners_with(&f.home, processes, kernel(&holds, &Default::default()));
    assert_eq!(idle.owners.len(), 1, "{:?}", idle.diagnostics);
    assert_eq!(
        idle.owners[0].evidence,
        crate::platform::ANTIGRAVITY_LOCK_OWNER
    );
}

#[test]
fn a_lock_held_by_another_process_does_not_stand_in_for_the_database() {
    let f = Fixture::new();
    let conversations = f.home.path.join("conversations");
    let presence = f.home.path.join("presence");
    fs::create_dir_all(&presence).unwrap();
    let database = conversations.join(format!("{ROOT}.db"));
    fs::write(&database, b"").unwrap();
    fs::write(conversations.join(format!("{ROOT}.db-wal")), b"").unwrap();
    let lock = presence.join(format!("{ROOT}.lock"));
    fs::write(&lock, b"").unwrap();
    let loads = process(5000, &["agy"], None);
    let locks = process(5001, &["agy"], None);
    let processes = [loads.clone(), locks.clone()];
    let holds = [(database.as_path(), loads.key), (lock.as_path(), locks.key)];
    let mut collector = AntigravityCollector::new();
    for pass in 0..4 {
        let asked = Default::default();
        let owners = collector
            .owners_with(&f.home, &processes, kernel(&holds, &asked))
            .owners;
        assert!(
            owners
                .iter()
                .any(|o| o.owner == loads.key && o.evidence == crate::platform::ANTIGRAVITY_OWNER),
            "pass {pass}: {owners:?}"
        );
    }
}

#[test]
fn a_lock_stands_in_for_its_database_only_while_its_last_answer_was_whole() {
    for stopped in [false, true] {
        let f = Fixture::new();
        let conversations = f.home.path.join("conversations");
        let presence = f.home.path.join("presence");
        fs::create_dir_all(&presence).unwrap();
        let database = conversations.join(format!("{ROOT}.db"));
        fs::write(&database, b"").unwrap();
        fs::write(conversations.join(format!("{ROOT}.db-wal")), b"").unwrap();
        let lock = presence.join(format!("{ROOT}.lock"));
        fs::write(&lock, b"").unwrap();
        let cli = process(5200, &["agy"], None);
        let other = process(5201, &["agy"], None);
        let processes = [cli.clone(), other.clone()];
        let mut collector = AntigravityCollector::new();
        // The CLI holds both: from then on its lock stands in for its
        // database.
        let both = [(database.as_path(), cli.key), (lock.as_path(), cli.key)];
        let mut asked = Default::default();
        for _ in 0..3 {
            asked = Default::default();
            collector.owners_with(&f.home, &processes, kernel(&both, &asked));
        }
        assert!(!asked.borrow().contains(&database), "{:?}", asked.borrow());
        // A question about the lock that got no answer, or was stopped before
        // it came to it.
        collector.owners_with(&f.home, &processes, |files, _| {
            crate::platform::FileOwners {
                answers: vec![
                    crate::platform::Holders::default();
                    if stopped { 0 } else { files.len() }
                ],
                failed: files.len(),
                ..Default::default()
            }
        });
        assert!(collector.homes[&f.home.path].files.unverified);
        // Another process holds the database now, which the earlier answer
        // about the lock cannot tell.
        let moved = [(database.as_path(), other.key), (lock.as_path(), cli.key)];
        let asked = Default::default();
        let owners = collector
            .owners_with(&f.home, &processes, kernel(&moved, &asked))
            .owners;
        assert!(asked.borrow().contains(&database), "{:?}", asked.borrow());
        assert!(owners.iter().any(|o| o.owner == other.key), "{owners:?}");
    }
}

#[test]
fn an_unanswered_question_is_not_taken_for_nobody_holding_the_file() {
    let f = Fixture::new();
    let conversations = f.home.path.join("conversations");
    let database = conversations.join(format!("{ROOT}.db"));
    fs::write(&database, b"").unwrap();
    fs::write(conversations.join(format!("{ROOT}.db-wal")), b"").unwrap();
    let mut cli = process(5100, &["agy"], None);
    cli.provider_home = Some(crate::model::ProcessHome::Resolved(f.home.path.clone()));
    let mut collector = AntigravityCollector::new();
    let asked = Default::default();
    let holds = [(database.as_path(), cli.key)];
    let first = collector.owners_with(&f.home, std::slice::from_ref(&cli), kernel(&holds, &asked));
    assert_eq!(first.owners.len(), 1);
    // The holder's identity could not be read again after the question.
    let unanswered = collector.owners_with(&f.home, std::slice::from_ref(&cli), |files, _| {
        crate::platform::FileOwners {
            answers: vec![crate::platform::Holders::default(); files.len()],
            unverified: 1,
            ..Default::default()
        }
    });
    assert!(unanswered.owners.is_empty());
    let notes: Vec<&str> = unanswered
        .diagnostics
        .iter()
        .map(|d| d.message.as_str())
        .collect();
    assert!(!notes.iter().any(|n| n.contains("holds none")), "{notes:?}");
    assert!(
        notes.iter().any(|n| n.contains("could not be verified")),
        "{notes:?}"
    );
    // Nor does explain say that the CLI holds none.
    let present = std::slice::from_ref(&f.home);
    let reason = crate::providers::Sessions::unowned(
        &collector,
        &cli,
        present,
        present,
        &mut crate::homes::Looks::default(),
    )
    .unwrap()
    .reason;
    assert!(!reason.contains("without an open"), "{reason}");
    assert!(reason.contains("could not be verified"), "{reason}");
    // Still asked as a held file, also once its -wal is older than
    // every agy process.
    cli.started_at_ms = crate::model::now_ms() + 60_000;
    let asked = Default::default();
    let again = collector.owners_with(&f.home, std::slice::from_ref(&cli), kernel(&holds, &asked));
    assert!(asked.borrow().contains(&database), "{:?}", asked.borrow());
    assert_eq!(again.owners.len(), 1);
    // A pass that answered for every file may say that a CLI holds none.
    let asked = Default::default();
    collector.owners_with(&f.home, std::slice::from_ref(&cli), kernel(&[], &asked));
    let reason = crate::providers::Sessions::unowned(
        &collector,
        &cli,
        present,
        present,
        &mut crate::homes::Looks::default(),
    )
    .unwrap()
    .reason;
    assert!(reason.contains("without an open"), "{reason}");
}

/// [`kernel`] whose every answer may miss a holder.
fn partial_kernel<'a>(
    holds: &'a [(&'a Path, ProcessKey)],
    asked: &'a std::cell::RefCell<Vec<PathBuf>>,
) -> impl FnOnce(&[PathBuf], &[ProcessKey]) -> crate::platform::FileOwners + 'a {
    move |files, candidates| {
        let mut found = kernel(holds, asked)(files, candidates);
        for answer in &mut found.answers {
            answer.complete = false;
        }
        found.unverified = 1;
        found
    }
}

#[test]
fn a_holder_set_that_may_miss_a_holder_is_not_taken_for_all_of_them() {
    let f = Fixture::new();
    let conversations = f.home.path.join("conversations");
    let presence = f.home.path.join("presence");
    fs::create_dir_all(&presence).unwrap();
    let database = conversations.join(format!("{ROOT}.db"));
    fs::write(&database, b"").unwrap();
    fs::write(conversations.join(format!("{ROOT}.db-wal")), b"").unwrap();
    let lock = presence.join(format!("{ROOT}.lock"));
    fs::write(&lock, b"").unwrap();
    let mut cli = process(5400, &["agy"], None);
    cli.provider_home = Some(crate::model::ProcessHome::Resolved(f.home.path.clone()));
    let mut other = process(5401, &["agy"], None);
    other.provider_home = Some(crate::model::ProcessHome::Resolved(f.home.path.clone()));
    let processes = [cli.clone(), other.clone()];
    let holds = [(database.as_path(), cli.key), (lock.as_path(), cli.key)];
    let mut collector = AntigravityCollector::new();
    // The holder found is shown, and the pass says that another may hide.
    for pass in 0..3 {
        let asked = Default::default();
        let found = collector.owners_with(&f.home, &processes, partial_kernel(&holds, &asked));
        assert!(
            asked.borrow().contains(&database),
            "pass {pass}: two lists that may miss a holder stand in for the database"
        );
        assert!(found.owners.iter().all(|o| o.owner == cli.key));
        assert!(!found.owners.is_empty());
        assert!(
            found
                .diagnostics
                .iter()
                .any(|d| d.message.contains("could not be verified")),
            "pass {pass}: {:?}",
            found.diagnostics
        );
        let present = std::slice::from_ref(&f.home);
        let reason = crate::providers::Sessions::unowned(
            &collector,
            &other,
            present,
            present,
            &mut crate::homes::Looks::default(),
        )
        .unwrap()
        .reason;
        assert!(reason.contains("could not be verified"), "{reason}");
    }
}

#[test]
fn a_live_conversation_listed_after_a_pass_of_entries_is_found() {
    let f = Fixture::new();
    let conversations = f.home.path.join("conversations");
    // Leftovers of forced stops long ago, more than a pass reads, sort
    // before the live conversation.
    let leftovers = MAX_ENTRIES * 2;
    for n in 0..leftovers {
        written(
            &conversations.join(format!("00000000-0000-4000-8000-{n:012}.db-wal")),
            Duration::from_secs(3_600),
        );
    }
    let live = "ffffffff-0000-4000-8000-000000000001";
    let database = conversations.join(format!("{live}.db"));
    fs::write(&database, b"").unwrap();
    fs::write(conversations.join(format!("{live}.db-wal")), b"").unwrap();
    let mut cli = process(5200, &["agy"], None);
    cli.started_at_ms = crate::model::now_ms() - 60_000;
    let holds = [(database.as_path(), cli.key)];
    let mut collector = AntigravityCollector::new();
    let bound = 2 * (leftovers + 2).div_ceil(MAX_ENTRIES);
    let found = (0..bound).any(|_| {
        let asked = Default::default();
        !collector
            .owners_with(&f.home, std::slice::from_ref(&cli), kernel(&holds, &asked))
            .owners
            .is_empty()
    });
    assert!(found, "not found within {bound} passes");
}

#[test]
fn every_conversation_file_is_asked_about_when_more_qualify_than_a_pass_keeps() {
    let f = Fixture::new();
    let conversations = f.home.path.join("conversations");
    // Conversations begun since the agy process started, more than a
    // pass keeps, sorting before the live one.
    let others = 2 * MAX_ENTRIES;
    for n in 0..others {
        let name = format!("00000000-0000-4000-8000-{n:012}.db-wal");
        fs::write(conversations.join(name), b"").unwrap();
    }
    let live = "ffffffff-0000-4000-8000-000000000001";
    let database = conversations.join(format!("{live}.db"));
    fs::write(&database, b"").unwrap();
    fs::write(conversations.join(format!("{live}.db-wal")), b"").unwrap();
    let mut cli = process(5500, &["agy"], None);
    cli.started_at_ms = crate::model::now_ms() - 60_000;
    let holds = [(database.as_path(), cli.key)];
    let mut collector = AntigravityCollector::new();
    // The listing comes round to a file within the passes its entries
    // and the files waiting before it take, and a waiting file is asked
    // about within the passes those before it take.
    let entries = others + 2;
    let asked_per_pass = (ASKED_PER_PASS / 4).max(1);
    let bound = 2 * (entries.div_ceil(MAX_ENTRIES) + entries.div_ceil(asked_per_pass))
        + MAX_ENTRIES.div_ceil(asked_per_pass);
    let (mut found, mut noted) = (false, false);
    for _ in 0..bound {
        let asked = Default::default();
        let result =
            collector.owners_with(&f.home, std::slice::from_ref(&cli), kernel(&holds, &asked));
        noted |= result.diagnostics.iter().any(|d| {
            d.message
                .contains("Not every conversation file was asked about")
        });
        found |= !result.owners.is_empty();
    }
    assert!(found, "not found within {bound} passes");
    assert!(noted, "no coverage note says that coverage is incomplete");
}

#[test]
fn the_coverage_note_promises_only_what_holds_for_a_folder_that_grows() {
    let f = Fixture::new();
    let conversations = f.home.path.join("conversations");
    let add = |from: usize, to: usize| {
        for n in from..to {
            let name = format!("00000000-0000-4000-8000-{n:012}.db-wal");
            fs::write(conversations.join(name), b"").unwrap();
        }
    };
    let mut cli = process(5600, &["agy"], None);
    cli.started_at_ms = crate::model::now_ms() - 60_000;
    let mut collector = AntigravityCollector::new();
    // A folder a whole read of which takes two passes, which then grows
    // tenfold.
    add(0, MAX_ENTRIES + 1);
    let mut asked_in: Vec<HashSet<PathBuf>> = Vec::new();
    let mut promises: Vec<(usize, usize, Vec<String>)> = Vec::new();
    let mut observed = false;
    for pass in 0..400 {
        if pass == 6 {
            add(MAX_ENTRIES + 1, 10 * MAX_ENTRIES);
        }
        let asked = Default::default();
        let result =
            collector.owners_with(&f.home, std::slice::from_ref(&cli), kernel(&[], &asked));
        asked_in.push(asked.into_inner().into_iter().collect());
        for note in result.diagnostics.iter().map(|d| d.message.as_str()) {
            observed |= note.contains("the last whole read of them took");
            let Some(promise) = note.split("asked about within ").nth(1) else {
                continue;
            };
            let bound: usize = promise.split(' ').next().unwrap().parse().unwrap();
            let waiting = collector.homes[&f.home.path]
                .files
                .waiting
                .iter()
                .cloned()
                .collect();
            promises.push((pass, bound, waiting));
        }
    }
    assert!(observed, "no note says what a whole read took");
    if ASKED_PER_PASS < MAX_ENTRIES {
        assert!(promises.len() > 10, "{} promises", promises.len());
    }
    for (pass, bound, waiting) in promises {
        for name in waiting {
            let file = conversations.join(&name);
            let kept = asked_in
                .iter()
                .skip(pass + 1)
                .take(bound)
                .any(|asked| asked.contains(&file));
            let unchecked = pass + bound >= asked_in.len();
            assert!(
                kept || unchecked,
                "{name}, waiting after pass {pass}, not asked within {bound} passes"
            );
        }
    }
}

/// Elsewhere a pass asks about as many files as it lists.
#[cfg(windows)]
#[test]
fn a_pass_that_left_files_for_a_later_one_does_not_know_all_that_is_held() {
    let f = Fixture::new();
    let conversations = f.home.path.join("conversations");
    for n in 0..=ASKED_PER_PASS {
        let name = format!("00000000-0000-4000-8000-{n:012}.db-wal");
        fs::write(conversations.join(name), b"").unwrap();
    }
    // A server's idle sessions and a CLI without a conversation are only told
    // after a pass that asked about all.
    let mut processes = [
        process(4400, &["agy", "acp"], Some((92, "zed"))),
        process(5000, &["agy"], None),
    ];
    for process in &mut processes {
        process.provider_home = Some(crate::model::ProcessHome::Resolved(f.home.path.clone()));
    }
    let mut collector = AntigravityCollector::new();
    let asked = Default::default();
    let found = collector.owners_with(&f.home, &processes, kernel(&[], &asked));
    assert_eq!(asked.borrow().len(), ASKED_PER_PASS);
    assert!(collector.homes[&f.home.path].files.unverified);
    let notes: Vec<&str> = found.diagnostics.iter().map(|d| &*d.message).collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].starts_with("Not every conversation file was asked about"));
}

#[test]
fn an_acp_server_that_holds_no_conversation_is_a_coverage_note() {
    let f = Fixture::new();
    let mut server = process(4400, &["agy", "acp"], Some((92, "zed")));
    server.provider_home = Some(crate::model::ProcessHome::Resolved(f.home.path.clone()));
    let mut collector = AntigravityCollector::new();
    let owners = collector.owners(
        &f.home,
        &[server],
        &Missed::default(),
        &AtomicBool::new(false),
    );
    assert!(owners.owners.is_empty());
    assert!(
        owners
            .diagnostics
            .iter()
            .any(|d| d.message.contains("agy acp process are not shown")),
        "{:?}",
        owners.diagnostics
    );
}

#[test]
fn an_acp_server_that_holds_a_conversation_may_still_hide_idle_ones() {
    let f = Fixture::new();
    let home = Home {
        label: f.home.label.clone(),
        path: fs::canonicalize(&f.home.path).unwrap(),
        origin: crate::model::Origin::Named,
    };
    let conversations = home.path.join("conversations");
    let database = conversations.join(format!("{ROOT}.db"));
    fs::write(&database, b"").unwrap();
    fs::write(conversations.join(format!("{ROOT}.db-wal")), b"").unwrap();
    let holder = Holder::start(&[&database]);
    let server = ProcessInfo {
        args: args(&["agy", "acp"]),
        provider_home: Some(crate::model::ProcessHome::Resolved(home.path.clone())),
        ..agy(&holder)
    };
    let owners = AntigravityCollector::new().owners(
        &home,
        &[server],
        &Missed::default(),
        &AtomicBool::new(false),
    );
    assert_eq!(owners.owners.len(), 1, "{:?}", owners.diagnostics);
    assert!(
        owners.diagnostics.iter().any(|d| d
            .message
            .contains("Idle sessions of 1 agy acp process are not shown")),
        "{:?}",
        owners.diagnostics
    );
}

#[test]
fn every_loaded_cli_conversation_stays_shown_when_its_files_overfill_a_pass() {
    let f = Fixture::new();
    let home = Home {
        label: f.home.label.clone(),
        path: fs::canonicalize(&f.home.path).unwrap(),
        origin: crate::model::Origin::Named,
    };
    let conversations = home.path.join("conversations");
    let presence = home.path.join("presence");
    fs::create_dir_all(&presence).unwrap();
    let id = |n: usize| format!("00000000-0000-4000-8000-{n:012}");
    // A database with its -wal and a lock each: more files than a pass
    // asks about, but fewer conversations.
    let count = ASKED_PER_PASS.min(40) * 5 / 8;
    let mut files = Vec::new();
    for n in 0..count {
        let database = conversations.join(format!("{}.db", id(n)));
        fs::write(&database, b"").unwrap();
        fs::write(conversations.join(format!("{}.db-wal", id(n))), b"").unwrap();
        let lock = presence.join(format!("{}.lock", id(n)));
        fs::write(&lock, b"").unwrap();
        files.extend([database, lock]);
    }
    let files: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    let holder = Holder::start(&files);
    let processes = [agy(&holder)];
    let mut collector = AntigravityCollector::new();
    let stop = AtomicBool::new(false);
    let shown: Vec<usize> = (0..4)
        .map(|_| {
            collector
                .owners(&home, &processes, &Missed::default(), &stop)
                .owners
                .len()
        })
        .collect();
    assert!(shown[1..].iter().all(|&n| n == count), "{count}: {shown:?}");
}

#[test]
fn a_held_database_beyond_the_first_batch_is_found_and_stays_found() {
    let f = Fixture::new();
    let home = Home {
        label: f.home.label.clone(),
        path: fs::canonicalize(&f.home.path).unwrap(),
        origin: crate::model::Origin::Named,
    };
    let conversations = home.path.join("conversations");
    let id = |n: usize| format!("00000000-0000-4000-8000-{n:012}");
    // Leftovers of forced stops sort before the live conversation, and
    // a database without its -wal is never asked about.
    let count = ASKED_PER_PASS.min(40) + 4;
    for n in 0..count {
        fs::write(conversations.join(format!("{}.db", id(n))), b"").unwrap();
        fs::write(conversations.join(format!("{}.db-wal", id(n))), b"").unwrap();
    }
    let live = conversations.join(format!("{}.db", id(count - 1)));
    let closed = conversations.join(format!("{}.db", id(count)));
    fs::write(&closed, b"").unwrap();
    let holder = Holder::start(&[&live]);
    let other = Holder::start(&[&closed]);
    let processes = [agy(&holder), agy(&other)];
    let mut collector = AntigravityCollector::new();
    let stop = AtomicBool::new(false);
    let found: Vec<bool> = (0..4)
        .map(|_| {
            let owners = collector.owners(&home, &processes, &Missed::default(), &stop);
            assert!(
                owners
                    .owners
                    .iter()
                    .all(|o| o.session_id == id(count - 1) && o.owner == processes[0].key)
            );
            !owners.owners.is_empty()
        })
        .collect();
    let first = found.iter().position(|found| *found).expect("found at all");
    assert!(first < count.div_ceil(ASKED_PER_PASS), "{found:?}");
    assert!(found[first..].iter().all(|found| *found), "{found:?}");
}
