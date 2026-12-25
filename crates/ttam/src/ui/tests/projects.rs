use super::*;
use ttam_core::model::{EndedSession, Stretch};

const MIN: u64 = 60_000;

fn panel(s: &Snapshot, state: &mut UiState, w: u16, h: u16) -> Vec<String> {
    shown(s, state, w, h, "PROJECTS")
}

fn sessions(s: &Snapshot, state: &mut UiState) -> Vec<String> {
    shown(s, state, 120, 44, "SESSIONS")
}

/// The panel's lines, each with its words one space apart.
fn shown(s: &Snapshot, state: &mut UiState, w: u16, h: u16, title: &str) -> Vec<String> {
    let frame = text(&render(s, state, w, h));
    let (_, panel) = frame.split_once(title).expect(&frame);
    let words = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut lines = panel.lines();
    let first = lines.next().unwrap();
    let heading = if first.contains('╮') {
        lines.next().unwrap().trim_matches([' ', '│'])
    } else {
        first.trim_start_matches(" · ")
    };
    std::iter::once(words(heading))
        .chain(lines.map(words))
        .collect()
}

/// A session of the demo by name, its folder, its states since so many minutes
/// ago and its output.
type Placed<'a> = (&'a str, Option<&'a str>, &'a [(Activity, u64)], Option<u64>);

fn stretches(states: &[(Activity, u64)]) -> Vec<Stretch> {
    let stretch = |&(activity, ago)| Stretch::new(activity, NOW - ago * MIN);
    states.iter().map(stretch).collect()
}

fn placed(rows: &[Placed<'_>]) -> Snapshot {
    let mut s = demo();
    s.ended_sessions.clear();
    s.agents
        .retain(|agent| rows.iter().any(|row| row.0 == agent.name));
    for (name, folder, states, wrote) in rows {
        let agent = s.agents.iter_mut().find(|agent| agent.name == *name);
        let agent = agent.expect(name);
        agent.project = folder.map(Into::into);
        (agent.worktree_of, agent.branch) = (None, None);
        agent.timeline = stretches(states);
        let (activity, ago) = *states.last().unwrap();
        (agent.activity, agent.activity_since_ms) = (activity, Some(NOW - ago * MIN));
        agent.usage.output_last_hour = *wrote;
        agent.usage.output_counted_since_ms = wrote.map(|_| NOW - 23 * MIN);
    }
    s
}

#[test]
fn projects_add_up_sessions_of_every_app_and_worktrees_by_their_repository() {
    use Activity::*;
    let mut s = placed(&[
        (
            "ttam-ui",
            Some("/w/one"),
            &[(Working, 40), (Waiting, 5)],
            Some(3_000),
        ),
        (
            "API documentation",
            Some("/src/app"),
            &[(Working, 20), (Idle, 10)],
            Some(1_000),
        ),
        (
            "Garden planner",
            Some("/src/other"),
            &[(Working, 50), (Idle, 48)],
            Some(12_000),
        ),
        ("notes", None, &[(Idle, 60)], None),
    ]);
    // A detached worktree has no branch to tell it from the others.
    let one = s.agents.iter_mut().find(|agent| agent.name == "ttam-ui");
    one.unwrap().worktree_of = Some("/src/app".into());
    let mut state = UiState::new();
    // Every session counts, also where a filter hides it.
    state.filter = "garden".into();
    let before = text(&render(&s, &mut state, 120, 44));
    key(&mut state, &s, KeyCode::Char('P'));
    let shown = panel(&s, &mut state, 120, 44);
    assert!(
        shown[0].starts_with("2 projects · worked 47m · waited 5m · wrote 16k in 23m"),
        "{shown:?}"
    );
    let rows = [
        "│ 45m ━━━━━━━━━━ 96% 4.0k 5m ◆ waiting 5m 2 /src/app │",
        "│ 2m ━━━━━━━━━━ 4% 12k 0 ○ idle 48m 1 /src/other │",
        "│ 0 ━━━━━━━━━━ 0% — 0 ○ idle 1h 1 no folder recorded │",
    ];
    assert_eq!(
        shown[1],
        "│ WORKED↓ WORK SHARE WROTE WAITED AGENTS SESSIONS PROJECT │"
    );
    assert_eq!(shown[2..5], rows, "{shown:?}");
    key(&mut state, &s, KeyCode::Tab);
    let shown = panel(&s, &mut state, 120, 44);
    assert!(
        shown[2].contains("12k ━━━━━━━━━━ 75%") && shown[2].contains("/src/other"),
        "{shown:?}"
    );
    assert!(shown[4].contains("0 — — 0 ○ idle 1h"), "{shown:?}");
    key(&mut state, &s, KeyCode::Char('P'));
    assert_eq!(text(&render(&s, &mut state, 120, 44)), before);
}

#[test]
fn projects_rank_waits_across_sessions_even_after_work_resumes() {
    use Activity::*;
    let mut s = placed(&[
        (
            "ttam-ui",
            Some("/w/one"),
            &[(Waiting, 12), (Working, 4)],
            Some(1_000),
        ),
        (
            "API documentation",
            Some("/src/app"),
            &[(Waiting, 11), (Idle, 4)],
            Some(2_000),
        ),
        (
            "Garden planner",
            Some("/src/other"),
            &[(Waiting, 10)],
            Some(9_000),
        ),
        ("notes", None, &[(Idle, 60)], None),
    ]);
    let one = s.agents.iter_mut().find(|agent| agent.name == "ttam-ui");
    one.unwrap().worktree_of = Some("/src/app".into());
    let mut state = UiState::new();
    state.filter = "garden".into();
    key(&mut state, &s, KeyCode::Char('P'));
    key(&mut state, &s, KeyCode::BackTab);
    let waited = panel(&s, &mut state, 120, 44);
    assert!(waited[1].contains("WAITED↓ WAIT SHARE"), "{waited:?}");
    assert!(
        waited[2].contains("15m ━━━━━━━━━━ 60%") && waited[2].ends_with("2 /src/app │"),
        "{waited:?}"
    );
    assert!(
        waited[3].contains("10m ━━━━━━━━━━ 40%") && waited[3].ends_with("1 /src/other │"),
        "{waited:?}"
    );
    assert!(waited[4].contains("0 ━━━━━━━━━━ 0%"), "{waited:?}");
    let narrow = panel(&s, &mut state, 33, 12);
    assert_eq!(narrow[1], "│ WORKED WAITED↓ PROJECT │");
    assert_eq!(narrow[2], "│ 4m 15m /src/app │");

    // Terminals can report Shift+Tab as BackTab or a modified Tab.
    let keys = KeyContext {
        view: &export::context(Palette::Dark, LiveUsage::default()),
        refresh: None,
        at_ms: NOW,
    };
    state.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT), &s, &keys);
    let wrote = panel(&s, &mut state, 120, 44);
    assert!(
        wrote[1].contains("WROTE↓") && wrote[2].contains("/src/other"),
        "{wrote:?}"
    );
    key(&mut state, &s, KeyCode::Tab);
    assert_eq!(panel(&s, &mut state, 120, 44), waited);
    key(&mut state, &s, KeyCode::Tab);
    let worked = panel(&s, &mut state, 120, 44);
    assert!(worked[1].contains("WORKED↓"), "{worked:?}");
}

#[test]
fn projects_distinguish_brief_waits_from_zero_and_keep_the_whole_hour() {
    let mut s = placed(&[("ttam-ui", Some("/a"), &[(Activity::Waiting, 1)], None)]);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('P'));
    key(&mut state, &s, KeyCode::BackTab);
    for (ms, elapsed) in [
        (0, "0"),
        (1, "<1s"),
        (999, "<1s"),
        (1_000, "1s"),
        (60_999, "1m"),
        (3_599_999, "59m59s"),
        (3_600_000, "1h00"),
    ] {
        s.agents[0].timeline[0].since_ms = NOW - ms;
        s.agents[0].activity_since_ms = Some(NOW - ms);
        let shown = panel(&s, &mut state, 120, 44);
        assert!(
            shown[0].contains(&format!("· waited {elapsed} ·")),
            "{shown:?}"
        );
        let share = if ms == 0 {
            "—"
        } else {
            "━━━━━━━━━━ 100%"
        };
        assert!(
            shown[2].contains(&format!(" {elapsed} {share} ")),
            "{shown:?}"
        );
        assert_eq!(panel(&s, &mut state, 20, 5)[2], format!("{elapsed} /a"));
    }
}

#[test]
fn the_project_heading_keeps_the_output_when_seconds_do_not_fit() {
    use Activity::{Waiting, Working};
    let mut s = placed(&[(
        "ttam-ui",
        Some("/aa"),
        &[(Working, 58), (Waiting, 29)],
        Some(9_500),
    )]);
    let agent = &mut s.agents[0];
    agent.timeline[0].since_ms -= 20_000;
    agent.timeline[1].since_ms -= 14_000;
    agent.activity_since_ms = Some(agent.timeline[1].since_ms);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('P'));
    for (width, times) in [
        (77, "worked 29m · waited 29m"),
        (78, "worked 29m06s · waited 29m14s"),
    ] {
        let heading = &panel(&s, &mut state, width, 20)[0];
        let expected = format!("{times} · wrote 9.5k in 23m");
        assert!(heading.contains(&expected), "{width} {heading}");
    }
}

#[test]
fn projects_show_seconds_in_the_wait_that_puts_a_folder_first() {
    let mut s = placed(&[
        ("ttam-ui", Some("/a"), &[(Activity::Waiting, 15)], None),
        ("notes", Some("/b"), &[(Activity::Waiting, 15)], None),
    ]);
    for agent in &mut s.agents {
        agent.timeline[0].since_ms -= if agent.name == "notes" { 59_000 } else { 1_000 };
        agent.activity_since_ms = Some(agent.timeline[0].since_ms);
    }
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('P'));
    key(&mut state, &s, KeyCode::BackTab);
    let shown = panel(&s, &mut state, 20, 6);
    assert_eq!(&shown[2..4], ["15m59s /b", "15m01s /a"]);
    key(&mut state, &s, KeyCode::Home);
    key(&mut state, &s, KeyCode::Enter);
    let picked = sessions(&s, &mut state);
    assert!(picked[0].contains("waited 15m59s"), "{picked:?}");
    assert!(picked[2].contains("15m59s"), "{picked:?}");
}

#[test]
fn projects_sort_by_wait_even_when_the_rounded_times_match() {
    use Activity::*;
    let mut s = placed(&[
        ("ttam-ui", Some("/a"), &[(Waiting, 5)], Some(9_000)),
        ("notes", Some("/b"), &[(Waiting, 5)], None),
    ]);
    let longer = s.agents.iter_mut().find(|a| a.name == "notes").unwrap();
    longer.timeline[0].since_ms -= 1;
    longer.activity_since_ms = Some(longer.timeline[0].since_ms);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('P'));
    assert!(panel(&s, &mut state, 20, 5)[2].ends_with("/a"));
    key(&mut state, &s, KeyCode::End);
    assert!(panel(&s, &mut state, 20, 5)[2].ends_with("/b"));
    key(&mut state, &s, KeyCode::BackTab);
    let shown = panel(&s, &mut state, 20, 5);
    assert_eq!(shown[1], "WAITED↓ PROJECT");
    assert!(shown[0].contains("1/2"), "{shown:?}");
    assert_eq!(shown[2], "› 5m /b");
}

/// An hour that TTAM knows nothing of is no idle one, and nobody knows whether
/// sessions without a folder have the same project.
#[test]
fn projects_claim_nothing_of_what_is_not_known() {
    use Activity::*;
    let mut rows = [
        ("ttam-ui", None, &[(Working, 20)][..], Some(1_000)),
        ("API documentation", None, &[(Idle, 60)], Some(2_000)),
    ];
    let mut state = UiState::new();
    key(&mut state, &demo(), KeyCode::Char('P'));
    let shown = panel(&placed(&rows), &mut state, 120, 44);
    assert!(shown[0].starts_with("worked 20m"), "{shown:?}");
    assert!(shown[2].ends_with("2 no folder recorded │"), "{shown:?}");
    rows[0].1 = Some("/src/working");
    rows[1].1 = Some("/src/idle");
    let unknown = ("Garden planner", None, &[(Unknown, 60)][..], Some(9_000));
    let s = placed(&[rows[0], rows[1], unknown]);
    let shown = panel(&s, &mut state, 120, 44);
    assert!(shown[0].starts_with("2 projects · worked 20m"), "{shown:?}");
    for (row, starts) in shown[2..].iter().zip([
        "│ 20m ━━━━━━━━━━ 100% 1.0k 0 ",
        "│ 0 ━━━━━━━━━━ 0% 2.0k 0 ",
        "│ ? — 9.0k ? ",
    ]) {
        assert!(row.starts_with(starts), "{shown:?}");
    }
    key(&mut state, &s, KeyCode::BackTab);
    let shown = panel(&s, &mut state, 120, 44);
    assert!(shown[2].starts_with("│ 20m 1.0k 0 — "), "{shown:?}");
    assert!(shown[3].starts_with("│ 0 2.0k 0 — "), "{shown:?}");
    assert!(shown[4].starts_with("│ ? 9.0k ? — "), "{shown:?}");

    // With a positive total only a measured zero may claim a zero share.
    rows[0].2 = &[(Waiting, 5)];
    let s = placed(&[rows[0], rows[1], unknown]);
    let shown = panel(&s, &mut state, 120, 44);
    assert!(
        shown[3].starts_with("│ 0 2.0k 0 ━━━━━━━━━━ 0% "),
        "{shown:?}"
    );
    assert!(shown[4].starts_with("│ ? 9.0k ? — "), "{shown:?}");
}

/// Agent apps spell the drive and the separators of one folder differently.
#[test]
fn projects_know_a_windows_folder_by_each_spelling() {
    let idle: &[(Activity, u64)] = &[(Activity::Idle, 60)];
    let mut s = placed(&[
        ("ttam-ui", Some(r"C:\src\app"), idle, None),
        ("API documentation", Some("c:/src/app/"), idle, Some(100)),
    ]);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('P'));
    let shown = panel(&s, &mut state, 120, 44);
    assert!(shown[0].starts_with("1 project ·"), "{shown:?}");
    assert!(shown[2].contains("○ idle 1h 2 "), "{shown:?}");
    let app = s
        .agents
        .iter_mut()
        .find(|agent| agent.name == "ttam-ui")
        .unwrap();
    app.timeline = stretches(&[(Activity::Working, 6), (Activity::Idle, 5)]);
    app.activity_since_ms = Some(NOW - 5 * MIN);
    key(&mut state, &s, KeyCode::Down);
    key(&mut state, &s, KeyCode::Enter);
    let work = sessions(&s, &mut state);
    assert!(work[2].ends_with("ttam-ui │"), "{work:?}");
    key(&mut state, &s, KeyCode::Tab);
    let output = sessions(&s, &mut state);
    assert!(output[2].ends_with("API documentation │"), "{output:?}");
    assert_eq!(output[0], work[0]);
}

/// A subagent belongs to its session's project, wherever it works itself. Its
/// state counts there, and its time does not. One in another home has a row of
/// its own in AGENTS and TIMELINE, so here it is a session.
#[test]
fn projects_count_a_subagent_with_its_session() {
    use Activity::*;
    let mut s = placed(&[(
        "ttam-ui",
        Some("/src/app"),
        &[(Working, 30), (Idle, 10)],
        Some(3_000),
    )]);
    let mut child = s.agents[0].clone();
    child.parent_id = Some(child.id.clone());
    child.id.push_str("-child");
    child.project = Some("/elsewhere".into());
    child.activity = Working;
    child.activity_since_ms = Some(NOW - 9 * MIN);
    s.agents.push(child.clone());
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('P'));
    let shown = panel(&s, &mut state, 120, 44);
    assert_eq!(
        shown[2],
        "│ 20m ━━━━━━━━━━ 100% 3.0k 0 ⠹ working 9m 1 /src/app │"
    );
    assert!(!shown.iter().any(|line| line.contains("elsewhere")));
    key(&mut state, &s, KeyCode::Down);
    key(&mut state, &s, KeyCode::Enter);
    let detail = sessions(&s, &mut state);
    assert!(
        detail[2].contains("20m ━━━━━━━━━━ 100% 3.0k 0 ⠹ working 9m")
            && detail[2].ends_with("ttam-ui │"),
        "{detail:?}"
    );
    assert_eq!(
        detail.iter().filter(|row| row.contains("ttam-ui")).count(),
        1
    );
    key(&mut state, &s, KeyCode::Esc);
    let home = |agent: &&Agent| agent.home_id != child.home_id;
    child.home_id = demo().agents.iter().find(home).unwrap().home_id.clone();
    s.agents[1] = child;
    let shown = panel(&s, &mut state, 120, 44);
    assert!(shown[0].starts_with("2 projects · worked 40m"), "{shown:?}");
    assert!(shown[2].contains(" 1 /elsewhere"), "{shown:?}");
}

/// What a session did in the hour counts until a pass last saw it, also where
/// its project has no other.
#[test]
fn projects_keep_the_sessions_that_ended_in_the_hour() {
    use Activity::*;
    let states: &[(Activity, u64)] = &[(Working, 20), (Idle, 10)];
    let mut s = placed(&[("ttam-ui", Some("/src/app"), states, Some(3_000))]);
    let agent = s.agents[0].clone();
    let ended = |id: &str, folder: &str, states: &[_], last, wrote| EndedSession {
        row_id: id.into(),
        provider: agent.provider,
        home_id: agent.home_id.clone(),
        name: id.into(),
        project: Some("/worktree".into()),
        worktree_of: Some(folder.into()),
        last_seen_ms: NOW - last * MIN,
        timeline: stretches(states),
        output_last_hour: Some(wrote),
        output_counted_since_ms: Some(NOW - 50 * MIN),
    };
    s.ended_sessions = vec![
        ended("one", "/src/gone", &[(Working, 70), (Idle, 45)], 12, 500),
        ended("two", "/src/gone", &[(Idle, 45)], 14, 0),
        ended(
            "three",
            "/src/app",
            &[(Working, 50), (Waiting, 34)],
            30,
            1_000,
        ),
    ];
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('P'));
    let shown = panel(&s, &mut state, 120, 44);
    assert!(
        shown[0].starts_with("2 projects · worked 41m · waited 4m · wrote 4.5k in 50m"),
        "{shown:?}"
    );
    let rows = [
        "│ 26m ━━━━━━━━━━ 63% 4.0k 4m ○ idle 10m 1 +1 /src/app │",
        "│ 15m ━━━━━━━━━━ 37% 500 0 ▼ ended 12m +2 /src/gone │",
    ];
    assert_eq!(shown[2..4], rows, "{shown:?}");
    key(&mut state, &s, KeyCode::Down);
    key(&mut state, &s, KeyCode::Enter);
    let rows = sessions(&s, &mut state);
    assert!(
        rows[0].starts_with("/src/app · worked 26m · waited 4m · wrote 4.0k in 50m"),
        "{rows:?}"
    );
    assert!(rows[1].contains("AGENTS PROVIDER SESSION"), "{rows:?}");
    assert!(
        rows[2].contains("16m ━━━━━━━━━━ 62% 1.0k 4m ▼ ended 30m") && rows[2].ends_with("three │"),
        "{rows:?}"
    );
    assert!(
        rows[3].contains("10m ━━━━━━━━━━ 38% 3.0k 0 ○ idle 10m") && rows[3].ends_with("ttam-ui │"),
        "{rows:?}"
    );
    key(&mut state, &s, KeyCode::Tab);
    let wrote = sessions(&s, &mut state);
    assert!(
        wrote[2].contains("3.0k ━━━━━━━━━━ 75%") && wrote[3].contains("1.0k ━━━━━━━━━━ 25%"),
        "{wrote:?}"
    );
    key(&mut state, &s, KeyCode::Tab);
    let waited = sessions(&s, &mut state);
    assert!(
        waited[2].contains("4m ━━━━━━━━━━ 100%") && waited[2].ends_with("three │"),
        "{waited:?}"
    );
    key(&mut state, &s, KeyCode::Esc);
    let back = panel(&s, &mut state, 120, 44);
    assert!(
        back[1].contains("WAITED↓") && back[2].contains('›') && back[2].contains("/src/app"),
        "{back:?}"
    );
    key(&mut state, &s, KeyCode::End);
    key(&mut state, &s, KeyCode::Enter);
    let gone = sessions(&s, &mut state);
    assert!(gone[0].starts_with("/src/gone · worked 15m"), "{gone:?}");
    assert!(
        gone[2].contains("▼ ended 12m") && gone[3].contains("▼ ended 14m"),
        "{gone:?}"
    );
}

#[test]
fn projects_keep_the_chosen_folder_when_the_order_changes_and_drop_it_when_it_leaves() {
    use Activity::*;
    use KeyCode::*;
    let a = (
        "ttam-ui",
        Some(r"C:\src\app"),
        &[(Working, 15)][..],
        Some(1_000),
    );
    let b = (
        "API documentation",
        Some("/other"),
        &[(Waiting, 10)][..],
        Some(2_000),
    );
    let c = (
        "Garden planner",
        Some("/elsewhere"),
        &[(Working, 45)][..],
        Some(3_000),
    );
    let s = placed(&[a, b]);
    let mut state = UiState::new();
    state.filter = "documentation".into();
    for code in [Char('P'), Down] {
        key(&mut state, &s, code);
    }
    let a = (a.0, Some("c:/src/app/"), a.2, a.3);
    let more = placed(&[a, b, c]);
    let folders = panel(&more, &mut state, 120, 44);
    assert!(
        folders[3].contains('›') && folders[3].contains("src/app"),
        "{folders:?}"
    );
    key(&mut state, &more, Enter);
    let detail = sessions(&more, &mut state);
    assert!(detail[2].ends_with("ttam-ui │"), "{detail:?}");
    assert!(
        !detail
            .iter()
            .any(|line| line.contains("Garden") || line.contains("documentation"))
    );
    key(&mut state, &more, Esc);
    assert_eq!(panel(&more, &mut state, 120, 44), folders);

    // The row is gone by the time Enter arrives. No other folder gets its place.
    let fewer = placed(&[b, c]);
    key(&mut state, &fewer, Enter);
    let shown = panel(&fewer, &mut state, 120, 44);
    assert!(
        !shown
            .iter()
            .any(|row| row.contains('›') || row.contains("Enter sessions"))
    );
    key(&mut state, &fewer, Down);
    key(&mut state, &fewer, Enter);
    assert!(sessions(&fewer, &mut state)[2].ends_with("Garden planner │"));
    let shown = panel(&s, &mut state, 120, 44);
    assert!(!shown.iter().any(|row| row.contains('›')));
    assert_eq!(state.filter, "documentation");
}

#[test]
fn projects_keep_both_picks_across_sorts_and_select_the_live_session() {
    use Activity::*;
    use KeyCode::*;
    let s = placed(&[
        ("ttam-ui", Some("/src/app"), &[(Working, 20)], Some(100)),
        ("notes", Some("/src/app"), &[(Working, 10)], Some(500)),
        ("API documentation", Some("/docs"), &[(Idle, 30)], Some(900)),
    ]);
    let mut state = UiState::new();
    for code in [Char('P'), Down, Tab] {
        key(&mut state, &s, code);
    }
    let outline = panel(&s, &mut state, 120, 44);
    assert!(
        outline[3].contains('›') && outline[3].ends_with("/src/app │"),
        "{outline:?}"
    );
    key(&mut state, &s, Enter);
    key(&mut state, &s, Down);
    key(&mut state, &s, BackTab);
    let list = sessions(&s, &mut state);
    assert!(
        list[3].contains('›') && list[3].ends_with("notes │"),
        "{list:?}"
    );
    assert!(list.last().unwrap().contains("Enter agent"), "{list:?}");
    key(&mut state, &s, Enter);
    let notes = s.agents.iter().find(|a| a.name == "notes").unwrap();
    assert_eq!(state.selected_id.as_ref(), Some(&notes.id));
    assert_eq!(state.panel, Panel::None);
    key(&mut state, &s, Enter);
    assert_eq!(state.panel, Panel::Details);
}

#[test]
fn projects_only_jump_to_a_session_still_in_the_folder_and_in_the_filter() {
    use Activity::*;
    use KeyCode::*;
    let s = placed(&[
        ("ttam-ui", Some("/src/app"), &[(Working, 20)], Some(100)),
        ("notes", Some("/src/app"), &[(Working, 10)], Some(500)),
    ]);
    let mut state = UiState::new();
    state.filter = "notes".into();
    for code in [Char('P'), Down, Enter, Enter, Down, Enter] {
        key(&mut state, &s, code);
    }
    let list = sessions(&s, &mut state);
    assert!(
        list[2].contains('›') && list[2].ends_with("ttam-ui │"),
        "{list:?}"
    );
    assert!(!list.last().unwrap().contains("Enter"), "{list:?}");
    assert_eq!(state.filter, "notes");
    state.filter.clear();
    let mut moved = s.clone();
    moved
        .agents
        .iter_mut()
        .find(|a| a.name == "ttam-ui")
        .unwrap()
        .project = Some("/other".into());
    key(&mut state, &moved, Enter);
    let list = sessions(&moved, &mut state);
    assert!(
        list[2].ends_with("notes │") && !list[2].contains('›'),
        "{list:?}"
    );
    key(&mut state, &moved, Enter);
    assert_eq!(sessions(&moved, &mut state), list);
}

#[test]
fn projects_open_the_group_without_a_folder_and_leave_the_agents_view_alone() {
    use Activity::*;
    use KeyCode::*;
    let s = placed(&[
        ("ttam-ui", Some("/src/app"), &[(Working, 20)], Some(1_000)),
        ("notes", None, &[(Idle, 60)], None),
    ]);
    let mut state = UiState::new();
    state.filter = "ttam".into();
    let before = text(&render(&s, &mut state, 120, 44));
    for code in [Char('P'), End, Enter] {
        key(&mut state, &s, code);
    }
    let shown = sessions(&s, &mut state);
    assert!(
        shown[0].starts_with("no folder recorded · worked 0"),
        "{shown:?}"
    );
    assert!(
        shown[2].contains("0 — — 0 ○ idle 1h") && shown[2].ends_with("notes │"),
        "{shown:?}"
    );
    key(&mut state, &s, Char('P'));
    assert_eq!(text(&render(&s, &mut state, 120, 44)), before);
    key(&mut state, &s, Char('P'));
    let shown = panel(&s, &mut state, 120, 44);
    assert!(!shown.iter().any(|row| row.contains('›')));
}

#[test]
fn projects_keep_the_pick_and_the_way_in_and_out_on_one_line() {
    use KeyCode::*;
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, Char('P'));
    let _ = render(&s, &mut state, 20, 5);
    key(&mut state, &s, Down);
    let shown = panel(&s, &mut state, 20, 5);
    assert!(shown[2].starts_with("› 53m"), "{shown:?}");
    assert!(shown[3].contains("Enter open"), "{shown:?}");
    key(&mut state, &s, Enter);
    let wider = text(&render(&s, &mut state, 40, 12));
    assert!(wider.contains("atlas · Tab"), "{wider}");
    let first = text(&render(&s, &mut state, 20, 5));
    assert!(
        first.contains("atlas 1/2") && first.contains("38m") && first.contains("Esc back"),
        "{first}"
    );
    key(&mut state, &s, End);
    let last = text(&render(&s, &mut state, 20, 5));
    assert!(last.contains("2/2") && last.contains("15m ended"), "{last}");
    assert!(!last.contains("Enter"), "{last}");
    key(&mut state, &s, Enter);
    assert_eq!(text(&render(&s, &mut state, 20, 5)), last);
    key(&mut state, &s, Esc);
    assert_eq!(panel(&s, &mut state, 20, 5), shown);
}

#[test]
fn projects_with_equal_sums_go_on_by_the_next_one() {
    use Activity::*;
    let worked: &[(Activity, u64)] = &[(Working, 20), (Idle, 10)];
    let waited: &[(Activity, u64)] = &[(Working, 20), (Waiting, 10), (Idle, 5)];
    let s = placed(&[
        ("ttam-ui", Some("/src/last"), worked, Some(1_000)),
        ("notes", Some("/src/wrote"), worked, Some(2_000)),
        ("Garden planner", Some("/src/waited"), waited, Some(1_000)),
    ]);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('P'));
    let by_output = ["/src/wrote", "/src/waited", "/src/last"];
    let by_wait = ["/src/waited", "/src/wrote", "/src/last"];
    for expected in [by_output, by_output, by_wait] {
        let shown = panel(&s, &mut state, 120, 44);
        for (row, folder) in shown[2..].iter().zip(expected) {
            assert!(row.contains(folder), "{shown:?}");
        }
        key(&mut state, &s, KeyCode::Tab);
    }
}

#[test]
fn projects_gain_columns_as_the_window_widens() {
    let working: &[(Activity, u64)] = &[(Activity::Working, 20)];
    let s = placed(&[("ttam-ui", Some("/src/ab/cd/ef/gh"), working, Some(1_000))]);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('P'));
    for (other, previous) in [
        ("WROTE", "WAITED"),
        ("WAITED", "WORKED"),
        ("WORKED", "WROTE"),
    ] {
        let mut before = 0;
        for w in 20..=160 {
            let shown = panel(&s, &mut state, w, 44);
            let sums = shown[0].contains("· worked 20m · waited 0");
            let tab = format!("Tab {other}");
            assert!(sums || shown[0].contains(&tab), "{w}: {}", shown[0]);
            let heads: HashSet<&str> = shown[1].split(' ').collect();
            assert!(
                heads.contains("PROJECT") && heads.len() >= before,
                "{w}: {heads:?}"
            );
            before = heads.len();
            // The end of the folder is its name, and the row has room for it.
            let row = shown[2].trim_end_matches(" │");
            assert!(row.ends_with("gh"), "{w}: {row}");
        }
        assert_eq!(before, 9);
        let frame = panel(&s, &mut state, 160, 44);
        let hints = format!("Tab by {other} Shift+Tab by {previous}");
        assert!(frame.iter().any(|line| line.contains(&hints)), "{frame:?}");
        key(&mut state, &s, KeyCode::Tab);
    }
}

#[test]
fn the_projects_key_fits_beside_the_other_shortcuts() {
    let s = demo();
    let mut state = UiState::without_timeline();
    for timeline in [false, true] {
        for height in [12, 24] {
            let mut widths = 60..=200;
            let mut named = |w| text(&render(&s, &mut state, w, height)).contains("P projects");
            let first = widths.find(|&w| named(w));
            assert!(first.is_some() || timeline, "{height}");
            for w in widths {
                assert!(named(w) || first.is_none(), "{w}x{height}");
            }
        }
        key(&mut state, &s, KeyCode::Char('t'));
    }
}

#[test]
fn projects_say_when_there_is_no_session() {
    let mut s = placed(&[]);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('P'));
    assert!(panel(&s, &mut state, 60, 20)[1].contains("No sessions to show"));
    s.generation = 0;
    assert!(panel(&s, &mut state, 60, 20)[1].contains("Collecting…"));
}
