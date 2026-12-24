use super::*;

/// Which session a process holds is known only while its home is read.
#[test]
fn a_process_gets_a_decision_again_once_its_home_is_not_read() {
    let f = Fixture::new();
    f.session(SESSION, None, None);
    let cli = f.cli();
    let processes = std::slice::from_ref(&cli);
    let mut collector = GrokCollector::new();
    let decided = |collector: &GrokCollector| {
        let looks = &mut crate::homes::Looks::default();
        crate::providers::Sessions::unowned(collector, &cli, &[], &[], looks).is_some()
    };
    let _ = f.pass(&mut collector, processes, &[(SESSION, cli.key)]);
    assert!(!decided(&collector));
    let homes = crate::homes::PassHomes {
        read: Vec::new(),
        unknown: vec![f.home.clone()],
    };
    let stop = AtomicBool::new(false);
    collector.collect_homes(&homes, processes, &stop, |_, _| unreachable!());
    assert!(decided(&collector));
}

#[test]
fn an_older_session_is_asked_about_only_while_a_process_shows_none() {
    let f = Fixture::new();
    f.session(SESSION, None, None);
    let late = ProcessInfo {
        started_at_ms: crate::model::now_ms() + 60_000,
        ..f.cli()
    };
    let mut collector = GrokCollector::new();
    let (result, asked) = f.pass(&mut collector, std::slice::from_ref(&late), &[]);
    assert_eq!(asked.len(), 1);
    assert!(result.agents.is_empty());
    let verdict = crate::providers::Sessions::unowned(
        &collector,
        &late,
        std::slice::from_ref(&f.home),
        std::slice::from_ref(&f.home),
        &mut crate::homes::Looks::default(),
    )
    .unwrap();
    assert_eq!(verdict.reason, format!("Grok CLI: {NOT_FOUND}"));
    // It resumes the session, found when the older ones are looked at
    // again.
    let found = (0..=REDISCOVER_AFTER).any(|_| {
        let (result, _) = f.pass(
            &mut collector,
            std::slice::from_ref(&late),
            &[(SESSION, late.key)],
        );
        result.agents.len() == 1
    });
    assert!(found);
    // Once every process shows one, an older session it does not hold
    // waits.
    f.session(OTHER, None, None);
    let mut fresh = GrokCollector::new();
    let _ = f.pass(
        &mut fresh,
        std::slice::from_ref(&late),
        &[(SESSION, late.key)],
    );
    let (_, asked) = f.pass(
        &mut fresh,
        std::slice::from_ref(&late),
        &[(SESSION, late.key)],
    );
    assert_eq!(asked, [f.dir(SESSION).join("events.jsonl")]);
}

/// Where a process is no longer found to hold its session, every folder is read
/// again for another one that it holds.
#[test]
fn a_process_that_lets_its_session_go_is_looked_for_in_the_older_ones() {
    let f = Fixture::new();
    f.session(SESSION, None, None);
    f.session(OTHER, None, None);
    let late = ProcessInfo {
        started_at_ms: crate::model::now_ms() + 60_000,
        ..f.cli()
    };
    let one = std::slice::from_ref(&late);
    let mut collector = GrokCollector::new();
    let mut shown = |id: &str| {
        let (result, _) = f.pass(&mut collector, one, &[(id, late.key)]);
        result.agents.len()
    };
    assert_eq!([SESSION, OTHER, OTHER].map(&mut shown), [1, 0, 1]);
}

#[test]
fn an_idle_home_asks_about_new_sessions_and_looks_at_the_older_ones_again_now_and_then() {
    let f = Fixture::new();
    let older = [SESSION, OTHER];
    for id in older {
        f.session(id, None, None);
    }
    // A TUI at its trust prompt holds no session.
    let tui = f.cli();
    let mut collector = GrokCollector::new();
    let pass = |collector: &mut GrokCollector, processes: &[ProcessInfo]| {
        let (_, asked) = f.pass(collector, processes, &[]);
        let mut asked: Vec<String> = asked
            .iter()
            .map(|file| {
                file.parent()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        asked.sort();
        asked
    };
    let one = std::slice::from_ref(&tui);
    assert_eq!(pass(&mut collector, one), older);
    // A new session is asked about in the pass that sees its folder
    // change, and one from before that folder's last change is not
    // asked about again. (The last one before may be, as a listing on
    // Windows tells a folder's time at its creation or a later write.)
    const NEW: &str = "01a20000-0000-7000-8000-000000000003";
    // NTFS dates a folder by a clock that moves in ticks of up to 16 ms,
    // and a change within the tick of the one before leaves no trace.
    std::thread::sleep(std::time::Duration::from_millis(50));
    f.session(NEW, None, None);
    let asked = pass(&mut collector, one);
    assert!(
        asked.contains(&NEW.to_owned()) && !asked.contains(&SESSION.to_owned()),
        "{asked:?}"
    );
    assert_eq!(pass(&mut collector, one), Vec::<String>::new());
    // They are looked at again within a bounded number of passes.
    let again = (0..REDISCOVER_AFTER)
        .map(|_| pass(&mut collector, one))
        .find(|asked| !asked.is_empty());
    assert_eq!(again, Some(vec![SESSION.into(), OTHER.into(), NEW.into()]));
    // And at once when another Grok process starts.
    pass(&mut collector, one);
    let both = [tui.clone(), process(4200, &["grok"])];
    assert_eq!(pass(&mut collector, &both).len(), 3);
}

#[test]
fn a_session_in_the_folder_of_a_long_working_directory_is_found() {
    let f = Fixture::new();
    // Grok names the folder of a working directory whose encoded name
    // would pass 255 bytes by a slug and a hash, with a `.cwd` file.
    let dir = f
        .home
        .path
        .join("sessions")
        .join("synthetic-long-project-0a1b2c3d")
        .join(SESSION);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.parent().unwrap().join(".cwd"), CWD).unwrap();
    summary(&dir, SESSION, CWD, MODEL, Some("Long"), TS);
    events(&dir, &start());
    let cli = f.cli();
    let (result, _) = f.pass(
        &mut GrokCollector::new(),
        std::slice::from_ref(&cli),
        &[(SESSION, cli.key)],
    );
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    assert_eq!(result.agents.len(), 1);
    assert_eq!(result.agents[0].name, "Long");
}
