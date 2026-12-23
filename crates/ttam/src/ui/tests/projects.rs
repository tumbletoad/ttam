use super::*;
use ttam_core::model::{EndedSession, Stretch};

const MIN: u64 = 60_000;

/// The panel's lines, each with its words one space apart.
fn panel(s: &Snapshot, state: &mut UiState, w: u16, h: u16) -> Vec<String> {
    let frame = text(&render(s, state, w, h));
    let (_, panel) = frame.split_once("PROJECTS").expect(&frame);
    let words = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
    panel.lines().map(words).collect()
}

/// A session of the demo by name, its folder, its states since so many minutes
/// ago and its output.
type Placed<'a> = (&'a str, Option<&'a str>, &'a [(Activity, u64)], Option<u64>);

fn stretches(states: &[(Activity, u64)]) -> Vec<Stretch> {
    let stretch = |&(activity, ago)| Stretch {
        activity,
        since_ms: NOW - ago * MIN,
    };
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
        shown[0].starts_with("· 2 projects · worked 47m · waited 5m · wrote 16k in 23m"),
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

/// An hour that TTAM knows nothing of is no idle one, and nobody knows whether
/// sessions without a folder have the same project.
#[test]
fn projects_claim_nothing_of_what_is_not_known() {
    use Activity::*;
    let mut rows = [
        ("ttam-ui", None, &[(Working, 20)][..], Some(1_000)),
        ("API documentation", None, &[(Idle, 60)], Some(1_000)),
    ];
    let mut state = UiState::new();
    key(&mut state, &demo(), KeyCode::Char('P'));
    let shown = panel(&placed(&rows), &mut state, 120, 44);
    assert!(shown[0].starts_with("· worked 20m"), "{shown:?}");
    assert!(shown[2].ends_with("2 no folder recorded │"), "{shown:?}");
    rows[0].1 = Some("/src/working");
    rows[1].1 = Some("/src/idle");
    let unknown = ("Garden planner", None, &[(Unknown, 60)][..], Some(9_000));
    let s = placed(&[rows[0], rows[1], unknown]);
    let shown = panel(&s, &mut state, 120, 44);
    assert!(
        shown[0].starts_with("· 2 projects · worked 20m"),
        "{shown:?}"
    );
    for (row, starts) in shown[2..].iter().zip([
        "│ 20m ━━━━━━━━━━ 100% 1.0k 0 ",
        "│ 0 ━━━━━━━━━━ 0% 1.0k 0 ",
        "│ ? — 9.0k ? ",
    ]) {
        assert!(row.starts_with(starts), "{shown:?}");
    }
}

/// Agent apps spell the drive and the separators of one folder differently.
#[test]
fn projects_know_a_windows_folder_by_each_spelling() {
    let idle: &[(Activity, u64)] = &[(Activity::Idle, 60)];
    let s = placed(&[
        ("ttam-ui", Some(r"C:\src\app"), idle, None),
        ("API documentation", Some("c:/src/app/"), idle, None),
    ]);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('P'));
    let shown = panel(&s, &mut state, 120, 44);
    assert!(shown[0].starts_with("· 1 project ·"), "{shown:?}");
    assert!(shown[2].contains("○ idle 1h 2 "), "{shown:?}");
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
    let home = |agent: &&Agent| agent.home_id != child.home_id;
    child.home_id = demo().agents.iter().find(home).unwrap().home_id.clone();
    s.agents[1] = child;
    let shown = panel(&s, &mut state, 120, 44);
    assert!(
        shown[0].starts_with("· 2 projects · worked 40m"),
        "{shown:?}"
    );
    assert!(shown[2].contains(" 1 /elsewhere"), "{shown:?}");
}

/// What a session did in the hour counts until a pass last saw it, also where
/// its project has no other. One that is back counts as the session it is.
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
        ended(&agent.id, "/src/app", &[(Working, 56)], 55, 0),
    ];
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('P'));
    let shown = panel(&s, &mut state, 120, 44);
    assert!(
        shown[0].starts_with("· 2 projects · worked 42m · waited 4m · wrote 4.5k in 50m"),
        "{shown:?}"
    );
    let rows = [
        "│ 27m ━━━━━━━━━━ 64% 4.0k 4m ○ idle 10m 1 +1 /src/app │",
        "│ 15m ━━━━━━━━━━ 36% 500 0 ▼ ended 12m +2 /src/gone │",
    ];
    assert_eq!(shown[2..4], rows, "{shown:?}");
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
    for _ in 0..2 {
        let shown = panel(&s, &mut state, 120, 44);
        for (row, folder) in shown[2..]
            .iter()
            .zip(["/src/wrote", "/src/waited", "/src/last"])
        {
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
    for other in ["WROTE", "WORKED"] {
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
        let tab = format!("Tab by {other}");
        assert!(frame.iter().any(|line| line.contains(&tab)), "{frame:?}");
        key(&mut state, &s, KeyCode::Tab);
    }
}

#[test]
fn the_projects_key_stays_on_the_border_as_the_window_widens() {
    let s = demo();
    let mut state = UiState::new();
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
