use super::*;

#[test]
fn a_chat_opened_in_a_folder_of_a_large_chats_directory_is_found() {
    let f = Fixture::new();
    let chats = f.home.path.join("chats");
    // Folders that hold more entries than a pass reads, beside the
    // directory's own.
    let buckets: Vec<String> = (0..100u32).map(|n| format!("{n:032x}")).collect();
    for bucket in &buckets {
        for n in 0..3 {
            fs::create_dir_all(
                chats
                    .join(bucket)
                    .join(format!("5c0ffee1-0000-4000-8000-{n:012}")),
            )
            .unwrap();
        }
    }
    let cli = cli(&f.home);
    let processes = std::slice::from_ref(&cli);
    let mut collector = CursorCollector::new();
    let (result, _) = f.pass(&mut collector, processes, &[]);
    let note = unasked(&result).expect("a read that spans passes is said");
    assert!(
        note.contains("the chats directory is still being read"),
        "{note}"
    );
    for _ in 0..5 {
        f.pass(&mut collector, processes, &[]);
    }
    // A chat opens in the folder read last.
    a_chat(&f, CHAT);
    fs::rename(
        f.dir(BUCKET, CHAT),
        chats.join(buckets.last().unwrap()).join(CHAT),
    )
    .unwrap();
    until(
        || f.pass(&mut collector, processes, &[(CHAT, cli.key)]).0,
        |result| !result.agents.is_empty(),
    );
}

/// While a pass cannot look at the home, what was found in it is kept:
/// the first pass that reads it again asks about the chat found held
/// before, also in a chats directory a pass does not read whole.
#[test]
fn a_chat_found_before_its_home_could_not_be_looked_at_is_shown_again_at_once() {
    let f = Fixture::new();
    let chats = f.home.path.join("chats");
    let buckets: Vec<String> = (0..100u32).map(|n| format!("{n:032x}")).collect();
    for bucket in &buckets {
        for n in 0..3 {
            a_store(&chats, bucket, &format!("5c0ffee1-0000-4000-8000-{n:012}"));
        }
    }
    a_chat(&f, CHAT);
    fs::rename(
        f.dir(BUCKET, CHAT),
        chats.join(buckets.last().unwrap()).join(CHAT),
    )
    .unwrap();
    let cli = cli(&f.home);
    let processes = std::slice::from_ref(&cli);
    let holds = [(CHAT, cli.key)];
    let mut collector = CursorCollector::new();
    until(
        || f.pass(&mut collector, processes, &holds).0,
        |result| !result.agents.is_empty(),
    );
    let away = crate::homes::PassHomes {
        read: Vec::new(),
        unknown: vec![f.home.clone()],
    };
    for _ in 0..2 {
        let results = collector.collect_homes(&away, processes, &AtomicBool::new(false), |_, _| {
            unreachable!("a home that is not read is not asked about")
        });
        assert!(results.is_empty());
    }
    let (result, _) = f.pass(&mut collector, processes, &holds);
    assert_eq!(result.agents.len(), 1, "{:?}", result.diagnostics);
}

#[test]
fn a_chat_resumed_in_place_is_found_among_the_older_stores() {
    let f = Fixture::new();
    let chats = f.home.path.join("chats");
    // Chats left with a log by forced stops, more than a pass asks about.
    for n in 0..40 {
        a_store(&chats, SECOND, &format!("5c0ffee1-0000-4000-8000-{n:012}"));
    }
    // The one a CLI resumed: its folder did not change since the CLI
    // started, as SQLite opens the log a forced stop left in place.
    a_chat(&f, CHAT);
    let cli = ProcessInfo {
        started_at_ms: crate::model::now_ms() + 60_000,
        ..cli(&f.home)
    };
    let processes = std::slice::from_ref(&cli);
    let mut collector = CursorCollector::new();
    until(
        || f.pass(&mut collector, processes, &[(CHAT, cli.key)]).0,
        |result| !result.agents.is_empty(),
    );
}

#[test]
fn under_load_a_chat_opened_now_and_one_resumed_in_place_are_found() {
    let f = Fixture::new();
    let chats = f.home.path.join("chats");
    let hour_ago = crate::model::now_ms() - 3_600_000;
    // More fresh stores than a pass asks about, a share of the
    // questions kept for older stores, and nine stores held already.
    let fresh = if ASKED_PER_PASS < 64 {
        100
    } else {
        MAX_ENTRIES - 16
    };
    let older = 3 * (ASKED_PER_PASS / 4) + 5;
    for n in 0..fresh {
        a_store(
            &chats,
            &"1".repeat(32),
            &format!("5c0ffee1-0000-4000-8000-{n:012}"),
        );
    }
    let held: Vec<String> = (0..9)
        .map(|n| format!("5c0ffee2-0000-4000-8000-{n:012}"))
        .collect();
    for id in &held {
        a_chat(&f, id);
    }
    for n in 0..older {
        let dir = a_store(&chats, SECOND, &format!("5c0ffee3-0000-4000-8000-{n:012}"));
        set_folder_written(&dir, hour_ago - 3_600_000);
    }
    a_chat(&f, OLD);
    fs::rename(f.dir(BUCKET, OLD), chats.join(SECOND).join(OLD)).unwrap();
    set_folder_written(&chats.join(SECOND).join(OLD), hour_ago - 3_600_000);
    let started = |pid| ProcessInfo {
        started_at_ms: hour_ago,
        ..ProcessInfo {
            key: ProcessKey {
                pid,
                started: u64::from(pid) * 10,
            },
            ..cli(&f.home)
        }
    };
    // One CLI holds the nine, and one shows no chat, so the older stores
    // are asked about too.
    let (a, b) = (started(4100), started(4200));
    let processes = [a.clone(), b.clone()];
    let mut holds: Vec<(&str, ProcessKey)> = held.iter().map(|id| (id.as_str(), a.key)).collect();
    let collector = RefCell::new(CursorCollector::new());
    let pass =
        |holds: &[(&str, ProcessKey)]| f.pass(&mut collector.borrow_mut(), &processes, holds).0;
    until(|| pass(&holds), |result| result.agents.len() == held.len());
    // A chat opens now, in the folder of the fresh ones.
    a_chat(&f, CHAT);
    fs::rename(f.dir(BUCKET, CHAT), chats.join("1".repeat(32)).join(CHAT)).unwrap();
    holds.push((CHAT, a.key));
    until(|| pass(&holds), |result| result.agents.len() > held.len());
    // The other CLI resumes a chat whose folder did not change.
    holds.push((OLD, b.key));
    until(
        || pass(&holds),
        |result| result.agents.iter().any(|row| row.owner == b.key),
    );
}

#[test]
fn a_resumed_chat_beyond_the_older_stores_a_read_keeps_is_found() {
    let f = Fixture::new();
    let chats = f.home.path.join("chats");
    // More older stores with a log than a whole read keeps, and the one
    // a CLI resumed sorts after all of them.
    let older = MAX_ENTRIES + ASKED_PER_PASS.min(64);
    for n in 0..older {
        a_store(&chats, SECOND, &format!("5c0ffee1-0000-4000-8000-{n:012}"));
    }
    a_chat(&f, CHAT);
    let last = chats.join("f".repeat(32));
    fs::create_dir_all(&last).unwrap();
    fs::rename(f.dir(BUCKET, CHAT), last.join(CHAT)).unwrap();
    let cli = ProcessInfo {
        started_at_ms: crate::model::now_ms() + 60_000,
        ..cli(&f.home)
    };
    let processes = std::slice::from_ref(&cli);
    let mut collector = CursorCollector::new();
    until(
        || f.pass(&mut collector, processes, &[(CHAT, cli.key)]).0,
        |result| !result.agents.is_empty(),
    );
}

#[test]
fn the_coverage_note_counts_each_store_a_pass_left_unasked_once() {
    let f = Fixture::new();
    let chats = f.home.path.join("chats");
    let hour_ago = crate::model::now_ms() - 3_600_000;
    // More held older stores than a pass asks about first, so some of
    // them wait their turn with the others, beside recent stores and
    // older ones that none holds.
    let rotated = ASKED_PER_PASS - (ASKED_PER_PASS / 4).max(1);
    let first = rotated - (rotated / 4).max(1);
    let recent: BTreeSet<PathBuf> = (0..20)
        .map(|n| {
            a_store(
                &chats,
                &"1".repeat(32),
                &format!("5c0ffee1-0000-4000-8000-{n:012}"),
            )
            .join("store.db")
        })
        .collect();
    let held: Vec<String> = (0..first + 2)
        .map(|n| format!("5c0ffee2-0000-4000-8000-{n:012}"))
        .collect();
    let older: BTreeSet<PathBuf> = held
        .iter()
        .cloned()
        .chain((0..10).map(|n| format!("5c0ffee3-0000-4000-8000-{n:012}")))
        .map(|id| {
            let dir = a_store(&chats, SECOND, &id);
            set_folder_written(&dir, hour_ago - 3_600_000);
            dir.join("store.db")
        })
        .collect();
    let started = |pid| ProcessInfo {
        started_at_ms: hour_ago,
        ..ProcessInfo {
            key: ProcessKey {
                pid,
                started: u64::from(pid) * 10,
            },
            ..cli(&f.home)
        }
    };
    // One CLI resumed the held ones, and one shows no chat, so the older
    // stores are asked about.
    let (a, b) = (started(4100), started(4200));
    let processes = [a.clone(), b];
    let holds: Vec<(&str, ProcessKey)> = held.iter().map(|id| (id.as_str(), a.key)).collect();
    let all: BTreeSet<PathBuf> = recent.union(&older).cloned().collect();
    let held_stores: BTreeSet<PathBuf> = holds
        .iter()
        .map(|(id, _)| chats.join(SECOND).join(id).join("store.db"))
        .collect();
    let mut collector = CursorCollector::new();
    let mut shown = 0;
    // What waits: the stores not asked about yet, and the held ones,
    // which are asked about again every pass.
    let mut unanswered = all.clone();
    let mut found = BTreeSet::new();
    for _ in 0..8 {
        let (result, asked) = f.pass(&mut collector, &processes, &holds);
        shown = shown.max(result.agents.len());
        let asked: BTreeSet<PathBuf> = asked.into_iter().collect();
        claims_nothing(&result);
        let left = unanswered
            .union(&found)
            .filter(|s| !asked.contains(*s))
            .count();
        unanswered.retain(|s| !asked.contains(s));
        found.extend(asked.intersection(&held_stores).cloned());
        let Some(note) = unasked(&result) else {
            assert_eq!(left, 0, "{:?}", result.diagnostics);
            continue;
        };
        assert!(
            note.contains(&format!("{left} chat stores wait to be asked about;")),
            "{note}"
        );
        assert!(
            note.contains(&format!(
                "this pass asked about {}, and a pass asks about at most {ASKED_PER_PASS}",
                asked.len()
            )),
            "{note}"
        );
    }
    // The held ones were found, more of them than a pass asks first.
    assert_eq!(shown, held.len().min(MAX_SESSIONS));
}

#[test]
fn older_stores_are_asked_about_while_a_cli_shows_no_chat_and_wait_only_beyond_a_pass() {
    let f = Fixture::new();
    let chats = f.home.path.join("chats");
    let hour_ago = crate::model::now_ms() - 3_600_000;
    a_chat(&f, CHAT);
    // More older stores than a quarter of a pass, and fewer than a pass
    // leaves beside the current one.
    let older = (ASKED_PER_PASS / 4).max(1) + 1;
    assert!(older < ASKED_PER_PASS);
    for n in 0..older {
        let dir = a_store(&chats, SECOND, &format!("5c0ffee3-0000-4000-8000-{n:012}"));
        set_folder_written(&dir, hour_ago - 3_600_000);
    }
    let started = |pid| ProcessInfo {
        started_at_ms: hour_ago,
        ..ProcessInfo {
            key: ProcessKey {
                pid,
                started: u64::from(pid) * 10,
            },
            ..cli(&f.home)
        }
    };
    let (a, b) = (started(4100), started(4200));
    let holds = [(CHAT, a.key)];
    // The CLI shows its chat: the older stores are not asked about, and
    // no note says that any waits.
    let mut collector = CursorCollector::new();
    let one = std::slice::from_ref(&a);
    f.pass(&mut collector, one, &holds);
    let (result, asked) = f.pass(&mut collector, one, &holds);
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(unasked(&result), None);
    // A second CLI before its first prompt: the pass that sees it asks
    // about the current store and every older one, and no note stands.
    let both = [a.clone(), b];
    let (result, asked) = f.pass(&mut collector, &both, &holds);
    assert_eq!(asked.len(), 1 + older, "{asked:?}");
    assert_eq!(unasked(&result), None, "{:?}", result.diagnostics);
    for _ in 0..3 {
        let (result, _) = f.pass(&mut collector, &both, &holds);
        assert_eq!(unasked(&result), None, "{:?}", result.diagnostics);
    }
}

#[test]
fn a_lone_older_store_keeps_one_question_from_the_changed_stores() {
    let f = Fixture::new();
    let chats = f.home.path.join("chats");
    let hour_ago = crate::model::now_ms() - 3_600_000;
    // More changed stores than a pass less its quarter, and with the one
    // older store no more than a pass asks about.
    let changed = ASKED_PER_PASS - ASKED_PER_PASS / 4 + 1;
    assert!(changed < ASKED_PER_PASS);
    for n in 0..changed {
        a_store(&chats, SECOND, &format!("5c0ffee3-0000-4000-8000-{n:012}"));
    }
    let dir = a_store(&chats, SECOND, "5c0ffee3-0000-4000-9000-000000000000");
    set_folder_written(&dir, hour_ago - 3_600_000);
    let cli = ProcessInfo {
        started_at_ms: hour_ago,
        ..cli(&f.home)
    };
    let processes = std::slice::from_ref(&cli);
    let (result, asked) = f.pass(&mut CursorCollector::new(), processes, &[]);
    assert_eq!(asked.len(), changed + 1, "{asked:?}");
    assert_eq!(unasked(&result), None, "{:?}", result.diagnostics);
}
