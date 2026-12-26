use super::*;

fn resources_text(s: &Snapshot, state: &mut UiState, w: u16, h: u16) -> String {
    let t = text(&render(s, state, w, h));
    t.split_once("RESOURCES")
        .unwrap_or_else(|| panic!("{t}"))
        .1
        .to_owned()
}

#[test]
fn resources_share_a_row_then_open_a_dedicated_view() {
    use KeyCode::*;
    let s = demo();
    let mut state = UiState::new();
    state.timeline = Some(true);
    for (width, height) in [(120, 30), (120, 40), (160, 40), (240, 60)] {
        let normal = render(&s, &mut state, width, height);
        let frame = text(&normal);
        let start = find(&normal, "╭ RESOURCES").expect(&frame);
        let (x, y) = find(&normal, "╭ EVENTS").expect(&frame);
        assert_eq!(y, start.1);
        assert!(usize::from(width) - start.0 > start.0 - x, "{frame}");
        assert!(frame.contains("R open"), "{frame}");
        for label in ["MEM SHARE", "RECENT CPU", "PEAK CPU"] {
            assert!(frame.contains(label), "{frame}");
        }
        assert!(
            frame.contains("t hide timeline") || frame.contains("t timeline"),
            "{frame}"
        );
        let axis = find(&normal, "60m").expect(&frame);
        let peak = (axis.0..find(&normal, " now ").unwrap().0 + 4).any(|x| {
            (1..=2).all(|offset| normal[(x as u16, (axis.1 - offset) as u16)].symbol() == "█")
        });
        assert!(peak, "{frame}");
        key(&mut state, &s, Char('R'));
        key(&mut state, &s, Tab);
        let sorted = render(&s, &mut state, width, height);
        let expanded = find(&sorted, "╭ RESOURCES").unwrap();
        assert!(expanded.0 <= x && expanded.1 < start.1);
        assert!(find(&sorted, "╭ AGENTS").is_none());
        assert!(find(&sorted, "╭ EVENTS").is_none());
        if height >= 40 {
            assert!(!text(&sorted).contains("of 15"), "{}", text(&sorted));
        }
        assert!(text(&sorted).contains("CPU SHARE"));
        key(&mut state, &s, Esc);
        assert_eq!(render(&s, &mut state, width, height), normal);
    }
    key(&mut state, &s, Char('t'));
    let plain = text(&render(&s, &mut state, 160, 40));
    assert!(
        !plain.contains("WAITED") && plain.contains("RECENT CPU"),
        "{plain}"
    );
}

#[test]
fn cpu_spikes_do_not_reorder_equal_memory_on_either_resource_screen() {
    let mut s = demo();
    s.helpers[0].rss_bytes = s.resources[0].rss_bytes;
    let mut state = UiState::new();
    for full in [false, true] {
        if full {
            key(&mut state, &s, KeyCode::Char('R'));
        }
        let mut positions = |cpu| {
            s.helpers[0].cpu_percent = Some(cpu);
            s.helpers[0].cpu_history.push(cpu);
            let panel = resources_text(&s, &mut state, 220, 56);
            assert!(panel.contains("MEM↓"), "{panel}");
            ["7802", "41230"].map(|pid| panel.lines().position(|l| l.contains(pid)).expect(&panel))
        };
        let before = positions(0.0);
        assert!(before[0] < before[1]);
        assert_eq!(before, positions(80.0));
    }
}

#[test]
fn resource_text_sits_on_the_graph_baseline_above_the_separator() {
    let mut s = demo();
    s.resources.truncate(1);
    s.agents.retain(|a| a.owner == s.resources[0].owner);
    s.helpers.truncate(1);
    let mut state = UiState::new();
    for full in [false, true] {
        if full {
            key(&mut state, &s, KeyCode::Char('R'));
        }
        let panel = resources_text(&s, &mut state, 200, 50);
        let rows: Vec<_> = panel.lines().collect();
        let host = rows
            .iter()
            .position(|line| line.contains("41230"))
            .expect(&panel);
        assert!(rows[host - 1].contains('█'), "{panel}");
        assert!(
            rows[host].contains('█') && rows[host + 1].contains("────"),
            "{panel}"
        );
    }
}

#[test]
fn helpers_alone_show_recent_cpu_and_peak() {
    let mut s = demo();
    s.agents.clear();
    s.resources.clear();
    s.helpers.truncate(1);
    s.helpers[0].cpu_history = vec![90.0, 0.0];
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('R'));
    let panel = resources_text(&s, &mut state, 120, 25);
    assert!(
        panel.contains("RECENT CPU") && panel.contains("90.0%") && panel.contains('█'),
        "{panel}"
    );
    assert!(!panel.contains("AGENTS"), "{panel}");
}

#[test]
fn enter_selects_a_lone_agent_directly_unless_filtered_out() {
    use KeyCode::*;
    let mut s = demo();
    let agent = s.agents.iter().find(|a| a.owner.pid == 3812).unwrap();
    s.resources.retain(|r| r.owner == agent.owner);
    s.helpers.clear();
    for filter in ["", "no such name"] {
        let mut state = UiState::new();
        state.filter = filter.into();
        for code in [Char('R'), Home, Enter] {
            key(&mut state, &s, code);
        }
        assert!(!state.resources.inside());
        if filter.is_empty() {
            assert_eq!(state.panel, Panel::None);
            assert_eq!(state.selected_id.as_ref(), Some(&agent.id));
        } else {
            assert!(state.panel.resource_order().is_some());
        }
    }
}

#[test]
fn resources_page_by_process_and_restore_the_hidden_pane_setting() {
    use KeyCode::*;
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, Char('r'));
    key(&mut state, &s, Char('R'));
    let first = resources_text(&s, &mut state, 100, 13);
    assert!(first.contains("1–7 of 15"), "{first}");
    key(&mut state, &s, PageDown);
    let next = resources_text(&s, &mut state, 100, 13);
    assert!(next.contains("7–13 of 15"), "{next}");
    key(&mut state, &s, Esc);
    assert!(!text(&render(&s, &mut state, 160, 40)).contains("╭ RESOURCES"));
}

#[test]
fn dashboard_shows_the_largest_hosts_even_when_agents_are_filtered() {
    use KeyCode::*;
    let s = demo();
    let mut state = UiState::new();
    state.filter = "Garden planner".into();
    let card = resources_text(&s, &mut state, 128, 42);
    let mut lines = card.lines();
    let header = lines.find(|line| line.contains("MEM↓")).unwrap();
    assert!(
        header.contains("CPU") && header.contains("MEM↓") && header.contains("PROCESS"),
        "{card}"
    );
    let first = lines.next().unwrap();
    assert!(
        first.contains("23.4%") && first.contains("41230") && first.contains("ttam-ui"),
        "{card}"
    );
    assert_eq!(card.matches("3 threads").count(), 1, "{card}");
    key(&mut state, &s, Char('r'));
    assert!(!text(&render(&s, &mut state, 128, 42)).contains("╭ RESOURCES"));
    key(&mut state, &s, Char('R'));
    assert!(resources_text(&s, &mut state, 128, 42).contains("PEAK CPU"));
    key(&mut state, &s, Tab);
    assert!(resources_text(&s, &mut state, 128, 42).contains("CPU↓"));
}

#[test]
fn dedicated_resources_use_spare_lines_for_host_members_and_taller_graphs() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('R'));
    let buf = render(&s, &mut state, 160, 84);
    let frame = text(&buf);
    let (_, host) = find(&buf, "3 threads").expect(&frame);
    let rendered = lines(&buf);
    assert!(
        rendered[host + 1].contains("shell") && rendered[host + 1].contains("Release checklist"),
        "{frame}"
    );
    assert!(rendered[host + 2].contains("Old migration plan"), "{frame}");
    assert!(
        rendered[host + 3].contains("Debug Bluetooth pairing"),
        "{frame}"
    );
    assert_eq!(frame.matches("340M").count(), 1, "{frame}");
    let (x, y) = find(&buf, "RECENT CPU").unwrap();
    assert!(
        (x - 2..x + 10)
            .any(|x| (1..=4).all(|offset| buf[(x as u16, (y + offset) as u16)].symbol() == "█")),
        "{frame}"
    );
}

#[test]
fn resources_show_the_agents_behind_a_shared_host_and_follow_their_identity() {
    use KeyCode::*;
    let mut s = demo();
    let mut state = UiState::new();
    select(&mut state, &s, "Garden planner");
    for code in [Char('R'), Tab, Home, Down, Down, Down, Down] {
        key(&mut state, &s, code);
    }
    let before = resources_text(&s, &mut state, 120, 44);
    assert!(
        before
            .lines()
            .any(|line| line.contains('›') && line.contains("3 threads")),
        "{before}"
    );
    key(&mut state, &s, Tab);
    let sorted = resources_text(&s, &mut state, 120, 44);
    assert!(
        sorted.contains("MEM↓")
            && sorted
                .lines()
                .any(|line| line.contains('›') && line.contains("3 threads")),
        "{sorted}"
    );
    key(&mut state, &s, BackTab);
    // Both the host and the session change rank between keys.
    s.resources
        .iter_mut()
        .find(|r| r.owner.pid == 7700)
        .unwrap()
        .cpu_percent = Some(99.0);
    key(&mut state, &s, Enter);
    // Tab sorts the processes, not the sessions of one.
    assert_eq!(key(&mut state, &s, Tab), InputResult::Ignored);
    let list = text(&render(&s, &mut state, 100, 24));
    let host = list.split_once("HOST 7700").unwrap().1;
    assert!(host.contains("CPU 99.0% · MEM 340M"), "{host}");
    assert_eq!(host.matches("340M").count(), 1);
    assert!(
        host.contains("Release checklist")
            && host.contains("Old migration plan")
            && host.contains("Debug Bluetooth pairing")
            && !host.contains("API documentation"),
        "{host}"
    );
    key(&mut state, &s, Down);
    s.agents
        .iter_mut()
        .find(|a| a.name == "Debug Bluetooth pairing")
        .unwrap()
        .activity = Activity::Waiting;
    let changed = text(&render(&s, &mut state, 100, 24));
    let host = changed.split_once("HOST 7700").unwrap().1;
    assert!(
        host.find("Debug Bluetooth pairing").unwrap() < host.find("Release checklist").unwrap(),
        "{host}"
    );
    assert!(
        host.lines()
            .any(|line| line.contains('›') && line.contains("Release checklist")),
        "{host}"
    );
    key(&mut state, &s, Enter);
    assert_eq!(state.panel, Panel::None);
    assert_eq!(state.selected_id.as_deref(), Some("codex-work-release"));
    key(&mut state, &s, Enter);
    assert_eq!(state.panel, Panel::Details);
}

#[test]
fn the_host_names_each_request_but_the_whole_process_only_says_waiting() {
    use ttam_core::model::WaitingFor::{Approval, Dialog, Question};
    let mut s = demo();
    let mut members = s.agents.iter_mut().filter(|a| a.owner.pid == 41230);
    for request in [Some(Approval), Some(Question), Some(Dialog), None] {
        let a = members.next().unwrap();
        a.activity = Activity::Waiting;
        a.activity_since_ms = Some(NOW - 60_000);
        a.waiting_for = request;
    }
    let mut state = UiState::new();
    state.shown.events = false;
    state.shown.plan = false;
    key(&mut state, &s, KeyCode::Char('R'));
    let processes = resources_text(&s, &mut state, 160, 40);
    assert!(
        processes
            .lines()
            .any(|l| l.contains("41230") && l.contains("◆ waiting")),
        "{processes}"
    );
    key(&mut state, &s, KeyCode::Home);
    key(&mut state, &s, KeyCode::Enter);
    for w in [24, 100] {
        let list = text(&render(&s, &mut state, w, 42));
        let (_, host) = list.split_once("HOST 41230").expect(&list);
        for word in ["approve", "answer", "dialog", "waiting"] {
            let line = host
                .lines()
                .find(|line| line.contains(&format!("◆ {word}")))
                .expect(host);
            assert!(w < 100 || line.contains("1m"), "{line}");
        }
    }
}

#[test]
fn resources_only_jump_to_a_matching_agent_still_on_the_process() {
    use KeyCode::*;
    let mut s = demo();
    let mut state = UiState::new();
    state.filter = "scan fixtures".into();
    for code in [Char('R'), Enter, Down, Enter, Enter] {
        key(&mut state, &s, code);
    }
    let list = text(&render(&s, &mut state, 120, 44));
    let host = list.split_once("HOST 41230").unwrap().1;
    assert!(host.contains("1 match · CPU 23.4% · MEM 412M"), "{host}");
    for name in [
        "ttam-ui",
        "Check resize behaviour",
        "Audit renderer parity",
        "scan fixtures",
    ] {
        assert!(host.contains(name), "{host}");
    }
    key(&mut state, &s, Down);
    let parent = text(&render(&s, &mut state, 120, 44));
    assert!(
        !parent.lines().last().unwrap().contains("Enter"),
        "{parent}"
    );
    key(&mut state, &s, Enter);
    assert_eq!(text(&render(&s, &mut state, 120, 44)), parent);
    key(&mut state, &s, Down);
    let selected = text(&render(&s, &mut state, 120, 44));
    assert!(
        selected
            .lines()
            .last()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .windows(2)
            .any(|pair| pair == ["Enter", "agent"]),
        "{selected}"
    );
    let other = s.agents.iter().find(|a| a.name == "notes").unwrap().owner;
    let scout = s
        .agents
        .iter_mut()
        .find(|a| a.name == "scan fixtures")
        .unwrap();
    let owner = std::mem::replace(&mut scout.owner, other);
    key(&mut state, &s, Enter);
    let moved = text(&render(&s, &mut state, 120, 44));
    assert!(
        !moved.split_once("HOST 41230").unwrap().1.contains('›'),
        "{moved}"
    );
    s.agents
        .iter_mut()
        .find(|a| a.name == "scan fixtures")
        .unwrap()
        .owner = owner;
    key(&mut state, &s, Enter);
    assert!(state.resources.inside());
    key(&mut state, &s, Down);
    key(&mut state, &s, Down);
    key(&mut state, &s, Enter);
    assert_eq!(state.panel, Panel::None);
    assert_eq!(state.filter, "scan fixtures");
    assert_eq!(state.selected_id.as_deref(), Some("claude-ttam-ui-scout"));
}

#[test]
fn resources_leave_helpers_alone_and_drop_a_host_when_its_pid_is_reused() {
    use KeyCode::*;
    let mut s = demo();
    let mut state = UiState::new();
    s.helpers[0].cpu_percent = Some(200.0);
    for code in [Char('R'), Tab, Home, Enter] {
        key(&mut state, &s, code);
    }
    let helper = resources_text(&s, &mut state, 100, 24);
    assert!(
        !helper.contains("Enter")
            && helper
                .lines()
                .any(|line| line.contains('›') && line.contains("helper")),
        "{helper}"
    );
    key(&mut state, &s, Down);
    key(&mut state, &s, Enter);
    key(&mut state, &s, Down);
    assert!(text(&render(&s, &mut state, 100, 24)).contains("HOST 41230"));
    for owner in s
        .resources
        .iter_mut()
        .map(|r| &mut r.owner)
        .chain(s.agents.iter_mut().map(|a| &mut a.owner))
    {
        if owner.pid == 41230 {
            owner.started += 1;
        }
    }
    key(&mut state, &s, Enter);
    let lost = resources_text(&s, &mut state, 100, 24);
    assert!(!lost.contains('›') && !lost.contains("Enter"), "{lost}");
    key(&mut state, &s, Enter);
    assert_eq!(resources_text(&s, &mut state, 100, 24), lost);
}

#[test]
fn resources_can_enter_and_leave_a_host_in_one_row() {
    use KeyCode::*;
    let s = demo();
    let mut state = UiState::new();
    select(&mut state, &s, "Garden planner");
    key(&mut state, &s, Char('R'));
    let _ = render(&s, &mut state, 20, 5);
    key(&mut state, &s, Home);
    let before = resources_text(&s, &mut state, 20, 5);
    assert!(before.contains("Enter open"), "{before}");
    key(&mut state, &s, Enter);
    key(&mut state, &s, End);
    let last = text(&render(&s, &mut state, 20, 5));
    assert!(
        last.contains("HOST 41230") && last.contains("4/4") && last.contains("Enter agent"),
        "{last}"
    );
    key(&mut state, &s, Esc);
    assert_eq!(resources_text(&s, &mut state, 20, 5), before);
    key(&mut state, &s, Esc);
    assert_eq!(state.panel, Panel::None);
    assert_eq!(state.selected_id.as_deref(), Some("codex-personal-garden"));
}

#[test]
fn resources_rank_each_process_once_and_keep_the_dashboard_selection() {
    let mut s = demo();
    s.helpers[0].cpu_percent = Some(125.0);
    let mut state = UiState::new();
    select(&mut state, &s, "Garden planner");
    state.filter = "garden".into();
    let original = text(&render(&s, &mut state, 120, 44));
    key(&mut state, &s, KeyCode::Char('R'));
    key(&mut state, &s, KeyCode::Tab);
    let panel = resources_text(&s, &mut state, 120, 44);
    assert!(
        panel.contains("10 hosts") && panel.contains("5 helpers"),
        "{panel}"
    );
    assert_eq!(panel.matches("7700").count(), 1, "{panel}");
    assert!(
        panel
            .lines()
            .any(|l| l.contains("7700") && l.contains("3 threads") && l.contains("340M")),
        "{panel}"
    );
    let at = |t: &str, pid: &str| {
        t.find(pid)
            .unwrap_or_else(|| panic!("missing {pid} in {t}"))
    };
    assert!(at(&panel, "7802") < at(&panel, "41230"), "{panel}");
    assert!(
        panel
            .lines()
            .any(|l| l.contains("7802") && l.contains("helper") && l.contains("125%")),
        "{panel}"
    );
    assert!(
        panel
            .lines()
            .any(|l| l.contains("41230") && l.contains("23.4%") && l.contains("40.0%")),
        "{panel}"
    );
    key(&mut state, &s, KeyCode::Tab);
    let mem = resources_text(&s, &mut state, 120, 44);
    assert!(at(&mem, "41230") < at(&mem, "7802"), "{mem}");
    assert_eq!(
        key(&mut state, &s, KeyCode::Char('x')),
        InputResult::Ignored
    );
    key(&mut state, &s, KeyCode::Char('R'));
    assert_eq!(text(&render(&s, &mut state, 120, 44)), original);
}

/// A host says what the agents it has now do together, and is idle only
/// where each of them is. What the long idle ones hold is added up.
#[test]
fn resources_say_what_each_hosts_agents_do() {
    const HOUR: u64 = 3_600_000;
    let mut s = demo();
    let panel = |s: &Snapshot| {
        let mut state = UiState::new();
        state.shown.events = false;
        state.shown.plan = false;
        key(&mut state, s, KeyCode::Char('R'));
        resources_text(s, &mut state, 140, 54)
    };
    let shows = |s: &Snapshot, hosts: &[(&str, &str)], idle: &str| {
        let panel = panel(s);
        for (pid, said) in hosts {
            let line = panel.lines().find(|line| line.contains(pid));
            let (_, rest) = line.unwrap().split_once(pid).unwrap();
            let words: Vec<_> = rest.split_whitespace().take(3).collect();
            assert_eq!(words.join(" "), *said, "{panel}");
        }
        let sum = format!("· agents idle over 1h: {idle}");
        assert!(panel.contains(&sum), "{panel}");
    };
    let hosts = [
        ("3812 ", "○ idle 12h"),
        // It works itself, and so do two of its subagents.
        ("41230 ", "⠹ working 26m"),
        ("5120 ", "‖ suspended Claude"),
        // Three threads: an unknown, an idle and a busy one.
        ("7700 ", "❯ shell 3m"),
        ("7802 ", "Codex helper ·"),
    ];
    shows(&s, &hosts, "1 host, 380M");

    let threads = |s: &mut Snapshot, states: [(Activity, Option<u64>); 3]| {
        let hosted = s.agents.iter_mut().filter(|a| a.owner.pid == 7700);
        for (agent, (activity, ago)) in hosted.zip(states) {
            agent.activity = activity;
            agent.activity_since_ms = ago.map(|ago| NOW - ago);
            agent.started_at_ms = Some(NOW - 24 * HOUR);
        }
    };
    let idle = |ago: Option<u64>| (Activity::Idle, ago);
    let long = idle(Some(5 * HOUR));
    // One that waits for you shows, whatever the others do.
    let waits = (Activity::Waiting, Some(60_000));
    threads(&mut s, [long, waits, (Activity::Working, Some(HOUR))]);
    shows(&s, &[("7700 ", "◆ waiting 1m")], "1 host, 380M");
    threads(&mut s, [long, idle(Some(HOUR)), idle(Some(9 * HOUR))]);
    shows(&s, &[("7700 ", "○ idle 1h")], "2 hosts, 720M");
    threads(&mut s, [long, idle(Some(HOUR - 1)), long]);
    shows(&s, &[("7700 ", "○ idle 59m")], "1 host, 380M");
    // One that failed is not hidden by those that finished.
    threads(&mut s, [long, (Activity::Failed, Some(60_000)), long]);
    shows(&s, &[("7700 ", "✗ failed 1m")], "1 host, 380M");
    // Any of them can have gone idle just now.
    threads(&mut s, [long, idle(None), long]);
    shows(&s, &[("7700 ", "○ idle Codex")], "1 host, 380M");
    // It was resumed here a minute ago, long after its last turn.
    threads(&mut s, [long; 3]);
    s.agents.iter_mut().for_each(|agent| {
        if agent.owner.pid == 7700 {
            agent.started_at_ms = Some(NOW - 60_000);
        }
    });
    shows(&s, &[("7700 ", "○ idle 1m")], "1 host, 380M");
    threads(&mut s, [(Activity::Waiting, Some(2_400 * HOUR)); 3]);
    s.agents
        .iter_mut()
        .for_each(|agent| agent.started_at_ms = None);
    shows(&s, &[("7700 ", "◆ waiting 100d")], "1 host, 380M");
}

#[test]
fn resources_keep_totals_in_snapshot_order_for_both_sorts() {
    let mut s = demo();
    for (i, host) in s.resources.iter_mut().enumerate() {
        host.cpu_percent = Some([3.1, 3.1, 1.55].get(i).copied().unwrap_or(0.0));
        host.rss_bytes = (i as u64 + 1) << 20;
    }
    for helper in &mut s.helpers {
        helper.cpu_percent = Some(0.0);
        helper.rss_bytes = 0;
    }
    // Adding these rates in reverse order would round 7.75 down to 7.7.
    assert!(format_once(&s).contains("cpu 7.8% · mem 55M"));
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('R'));
    for heading in ["MEM↓", "CPU↓", "MEM↓"] {
        let panel = resources_text(&s, &mut state, 120, 44);
        assert!(
            panel.contains(heading) && panel.contains("CPU 7.8% · MEM 55M"),
            "{panel}"
        );
        key(&mut state, &s, KeyCode::Tab);
    }
}

#[test]
fn resources_show_the_share_next_to_the_ranked_metric() {
    let s = demo();
    let mut state = UiState::new();
    state.shown.events = false;
    state.shown.plan = false;
    key(&mut state, &s, KeyCode::Char('R'));
    for (sort, value, share) in [("MEM↓", "412M", "13%"), ("CPU↓", "23.4%", "61%")] {
        let panel = resources_text(&s, &mut state, 40, 12);
        let tokens = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
        let header = panel.lines().find(|line| line.contains(sort)).unwrap();
        let process = panel.lines().find(|line| line.contains("41230")).unwrap();
        assert!(
            tokens(header).contains(&format!("{sort} SHARE")),
            "{header}"
        );
        assert!(
            tokens(process).contains(&format!("{value} {share}")),
            "{process}"
        );
        key(&mut state, &s, KeyCode::Tab);
    }
}

#[test]
fn resources_leave_space_inside_the_frame_as_it_appears() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('R'));
    for width in [24, 25, 26, 39, 40, 41] {
        let panel = resources_text(&s, &mut state, width, 9);
        let rows = panel.lines().filter(|l| l.trim().starts_with('│'));
        assert_eq!(rows.clone().count(), 5);
        for row in rows {
            let row = row.trim();
            assert!(
                row.starts_with("│ ") && row.ends_with(" │"),
                "{width}: {row}"
            );
        }
    }
}

#[test]
fn resources_keep_columns_as_the_table_widens() {
    let mut wide = demo();
    wide.helpers[0].owner.pid = 111_112;
    for s in [&demo(), &wide] {
        let mut state = UiState::new();
        key(&mut state, s, KeyCode::Char('R'));
        key(&mut state, s, KeyCode::Tab);
        let names = [
            "MEM",
            "PID",
            "SHARE",
            "PEAK CPU",
            "RECENT CPU",
            "PROVIDER",
            "PROCESS",
            "AGENTS",
            "CPU SHARE",
        ];
        let mut visible = HashSet::new();
        let mut last_mem = 0;
        for width in 20..=120 {
            let panel = resources_text(s, &mut state, width, 12);
            let heading = panel.lines().find(|line| line.contains("CPU↓")).unwrap();
            let mem = tw(heading.split_once("MEM").unwrap().0);
            assert!(mem >= last_mem, "MEM moved left at {width}: {heading}");
            last_mem = mem;
            for name in names {
                if heading.contains(name) {
                    visible.insert(name);
                } else {
                    assert!(
                        !visible.contains(&name),
                        "lost {name} at {width}: {heading}"
                    );
                }
            }
        }
        assert_eq!(visible.len(), names.len());
    }
}

#[test]
fn resources_beside_agents_tell_long_names_apart_at_every_width() {
    let mut s = demo();
    let names = ["migration-rollout-EU", "migration-rollout-US"];
    for (pid, name) in [41230, 3812].into_iter().zip(names) {
        let session = s.agents.iter_mut().find(|agent| agent.owner.pid == pid);
        session.unwrap().name = name.into();
    }
    let mut state = UiState::new();
    state.shown.events = false;
    state.shown.plan = false;
    key(&mut state, &s, KeyCode::Char('R'));
    let shows = |width| {
        let panel = resources_text(&s, &mut state, width, 54);
        let agents = panel.contains(" AGENTS ");
        assert!(
            !agents || names.iter().all(|name| panel.contains(name)),
            "{panel}"
        );
        agents
    };
    assert_eq!((80..=140).map(shows).last(), Some(true));
}

#[test]
fn resources_keep_counts_and_totals_across_the_border_transition() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('R'));
    for height in [5, 6, 7] {
        let counts = resources_text(&s, &mut state, 48, height);
        assert!(
            counts.contains("10 hosts") && counts.contains("5 helpers"),
            "{counts}"
        );
        let totals = resources_text(&s, &mut state, 60, height);
        assert!(
            totals.contains("CPU 38.6%") && totals.contains("MEM 3.1G"),
            "{totals}"
        );
    }
    let wide = text(&render(&s, &mut state, 180, 44));
    assert!(wide.lines().next().unwrap().contains("mem 2.5G"), "{wide}");
    assert!(
        wide.lines()
            .any(|line| line.contains("10 hosts + 5 helpers") && line.contains("MEM 3.1G")),
        "{wide}"
    );
}

#[test]
fn resources_keep_totals_beside_a_three_digit_page() {
    let s = overflow_at(NOW, 95);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('R'));
    key(&mut state, &s, KeyCode::End);
    for width in 65..=70 {
        let panel = resources_text(&s, &mut state, width, 5);
        let title = panel.lines().next().unwrap();
        assert!(
            title.contains("CPU ") && title.contains("MEM ") && title.contains("100/100"),
            "{title}"
        );
    }
}

#[test]
fn resources_keep_columns_when_a_taller_window_adds_a_border() {
    let mut s = demo();
    s.resources[0].cpu_percent = Some(125.0);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('R'));
    for width in [24, 29, 34, 39, 40, 41, 46, 60, 75, 80, 90] {
        let mut header = |height| {
            resources_text(&s, &mut state, width, height)
                .lines()
                .find(|line| line.contains("MEM↓"))
                .unwrap()
                .trim_matches([' ', '│'])
                .to_owned()
        };
        assert_eq!(header(6), header(7), "{width} columns");
    }
}

#[test]
fn resources_distinguish_a_trace_from_zero_in_totals_shares_and_peaks() {
    let s = export::with_small_resources(demo());
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('R'));
    key(&mut state, &s, KeyCode::Tab);
    let cpu = resources_text(&s, &mut state, 120, 44);
    assert!(cpu.contains("CPU <0.1% · MEM <1K"), "{cpu}");
    let host = cpu.lines().find(|line| line.contains("41230")).unwrap();
    assert_eq!(host.matches("<0.1%").count(), 2, "{host}");
    assert!(host.contains("100%") && host.contains("<1K"), "{host}");
    let idle = cpu.lines().find(|line| line.contains("3812")).unwrap();
    assert!(idle.contains("0.0%") && idle.contains("0M"), "{idle}");
    let compact = resources_text(&s, &mut state, 20, 5);
    assert!(
        compact.contains("<0.1%") && compact.contains("<1K"),
        "{compact}"
    );
    key(&mut state, &s, KeyCode::Tab);
    let mem = resources_text(&s, &mut state, 120, 44);
    assert!(
        mem.lines()
            .any(|line| line.contains("41230") && line.contains("<1K") && line.contains("100%")),
        "{mem}"
    );
    let report = format_once(&s);
    assert!(
        report.contains("<0.1%") && report.contains("<1K"),
        "{report}"
    );
}

#[test]
fn resources_keep_missing_cpu_distinct_from_zero_after_refresh() {
    let mut s = demo();
    let mut state = UiState::new();
    state.shown.events = false;
    state.shown.plan = false;
    key(&mut state, &s, KeyCode::Char('R'));
    key(&mut state, &s, KeyCode::Tab);
    let before = resources_text(&s, &mut state, 120, 54);
    assert!(before.find("41230").unwrap() < before.find("3812").unwrap());
    assert!(
        before.contains("CPU SHARE") && before.contains("CPU 38.6%"),
        "{before}"
    );
    assert!(
        before
            .lines()
            .any(|l| l.contains("41230") && l.contains("61%")),
        "{before}"
    );
    s.resources[0].cpu_percent = None;
    s.resources[0].cpu_history.clear();
    state.reconcile(&s, NOW);
    let after = resources_text(&s, &mut state, 120, 54);
    assert!(after.contains("CPU —"), "{after}");
    let columns = before
        .lines()
        .find(|line| line.contains("CPU SHARE"))
        .unwrap();
    assert!(after.lines().any(|line| line == columns), "{after}");
    let first = resources_text(&export::without_cpu_rates(demo()), &mut state, 120, 54);
    assert!(first.lines().any(|line| line == columns), "{first}");
    assert!(
        after.find("41230").unwrap() > after.find("3812").unwrap(),
        "{after}"
    );
    assert!(
        after
            .lines()
            .any(|l| l.contains("41230") && l.contains('—') && !l.contains("0.0%")),
        "{after}"
    );
    assert!(
        after
            .lines()
            .any(|l| l.contains("3812") && l.contains("0.0%") && l.contains('—')),
        "{after}"
    );
    s.agents.clear();
    s.resources.clear();
    s.helpers.clear();
    state.reconcile(&s, NOW);
    let empty = resources_text(&s, &mut state, 60, 16);
    assert!(empty.contains("No processes"), "{empty}");
}

#[test]
fn resources_share_counts_helpers_and_peak_uses_only_recent_known_rates() {
    let mut s = demo();
    s.resources[0].cpu_history.insert(0, 900.0);
    for r in &mut s.resources {
        r.cpu_percent = Some(0.0);
    }
    let mut state = UiState::new();
    state.shown.events = false;
    state.shown.plan = false;
    key(&mut state, &s, KeyCode::Char('R'));
    key(&mut state, &s, KeyCode::Tab);
    let idle = resources_text(&s, &mut state, 120, 44);
    assert!(
        idle.contains("CPU 0.0%")
            && idle.contains("CPU SHARE")
            && idle
                .lines()
                .any(|l| l.contains("41230") && l.contains('—') && !l.contains(" 0%")),
        "{idle}"
    );
    assert!(!idle.contains("900%") && idle.contains("40.0%"), "{idle}");

    s.resources[0].cpu_percent = Some(0.2);
    s.helpers[0].cpu_percent = Some(125.0);
    let busy = resources_text(&s, &mut state, 120, 44);
    assert!(busy.contains("CPU 125%"), "{busy}");
    assert!(
        busy.lines()
            .any(|l| l.contains("7802") && l.contains(">99%")),
        "{busy}"
    );
    assert!(
        busy.lines()
            .any(|l| l.contains("41230") && l.contains("<1%")),
        "{busy}"
    );
    key(&mut state, &s, KeyCode::Tab);
    let mem = resources_text(&s, &mut state, 120, 44);
    assert!(mem.contains("MEM SHARE"), "{mem}");
    assert!(
        mem.lines()
            .any(|l| l.contains("41230") && l.contains("13%")),
        "{mem}"
    );
}

#[test]
fn resources_keep_headings_and_the_picked_process_visible_when_sorting() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('R'));
    key(&mut state, &s, KeyCode::Tab);
    let panel = resources_text(&s, &mut state, 60, 9);
    assert!(
        panel.contains("CPU") && panel.contains("MEM") && panel.contains("41230"),
        "{panel}"
    );
    key(&mut state, &s, KeyCode::End);
    let bottom = resources_text(&s, &mut state, 60, 9);
    assert!(
        bottom.contains("CPU") && bottom.contains("MEM") && !bottom.contains("41230"),
        "{bottom}"
    );
    key(&mut state, &s, KeyCode::Tab);
    let by_mem = resources_text(&s, &mut state, 60, 9);
    for panel in [&bottom, &by_mem] {
        assert!(
            panel
                .lines()
                .any(|line| line.contains('›') && line.contains("7690")),
            "{panel}"
        );
    }
    key(&mut state, &s, KeyCode::Home);
    let top = resources_text(&s, &mut state, 60, 9);
    assert!(top.contains("41230") && top.contains("412M"), "{top}");
    key(&mut state, &s, KeyCode::Esc);
    assert_eq!(state.panel, Panel::None);
}

#[test]
fn resources_page_over_processes_without_counting_the_header() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('R'));
    key(&mut state, &s, KeyCode::Tab);
    let page = |state: &mut UiState, range: &str| {
        let view = resources_text(&s, state, 40, 10);
        assert!(view.contains(range) && view.contains("PROCESS"), "{view}");
        view
    };
    let first = page(&mut state, "1–4 of 15");
    key(&mut state, &s, KeyCode::PageDown);
    let second = page(&mut state, "4–7 of 15");
    assert!(first.contains("5520") && second.contains("5520"));
    key(&mut state, &s, KeyCode::PageUp);
    let back = page(&mut state, "1–4 of 15");
    assert!(back.contains('›'), "{back}");
    // The returned page now has a pick and its Enter hint.
    assert!(back.lines().last().unwrap().contains("Enter agents"));
    let rows = |panel: &str| panel.trim_end().rsplit_once('\n').unwrap().0.to_owned();
    assert_eq!(rows(&back.replace('›', " ")), rows(&first));
    key(&mut state, &s, KeyCode::End);
    key(&mut state, &s, KeyCode::Tab);
    let last = page(&mut state, "12–15 of 15");
    assert!(last.contains("MEM↓"), "{last}");
    key(&mut state, &s, KeyCode::Home);
    let by_mem = page(&mut state, "1–4 of 15");
    assert!(by_mem.contains("MEM↓"), "{by_mem}");
    key(&mut state, &s, KeyCode::End);
    let last = resources_text(&s, &mut state, 20, 5);
    assert!(last.contains("Tab") && last.contains("15/15"), "{last}");
}

#[test]
fn shared_host_numbers_appear_once_and_totals_sum_owners() {
    let s = demo();
    let t = text(&render(&s, &mut UiState::without_timeline(), 200, 50));
    let t = t.split("╭ RESOURCES").next().unwrap();
    assert_eq!(t.matches("340M").count(), 1, "host memory once\n{t}");
    assert_eq!(
        t.matches("↳ 7700").count(),
        3,
        "hosted threads point at their host\n{t}"
    );
    assert!(t.contains("host · 3 threads"), "{t}");
    assert_eq!(
        t.matches("412M").count(),
        1,
        "in-process children repeat nothing\n{t}"
    );
    // An agy acp server's session and its subagent share its process.
    assert_eq!(t.matches("270M").count(), 1, "server memory once\n{t}");
    assert!(t.contains("cpu 38.6%") && t.contains("mem 2.5G"), "{t}");
    let cpu: f32 = s.resources.iter().filter_map(|r| r.cpu_percent).sum();
    assert!((cpu - 38.6).abs() < 0.05);
}

#[test]
fn an_unknown_cpu_rate_is_shown_as_unknown_never_as_zero() {
    let s = export::without_cpu_rates(demo());
    let once = format_once(&s);
    assert!(once.contains("cpu — · mem"), "{once}");
    assert!(!once.contains("cpu 0.0%"), "{once}");
    let mut state = UiState::new();
    let frame = text(&render(&s, &mut state, 160, 40));
    assert!(frame.contains("cpu —"), "{frame}");
    assert!(!frame.contains(" 0.0"), "{frame}");
    // One process without a rate leaves the total unknown.
    let mut one = demo();
    one.resources[0].cpu_percent = None;
    let frame = text(&render(&one, &mut UiState::new(), 160, 40));
    assert!(frame.contains("cpu —"), "{frame}");
}

#[test]
fn separate_child_process_resources_are_visible_once() {
    let mut s = demo();
    let child = s
        .agents
        .iter()
        .position(|a| a.provider == Provider::Codex && a.parent_id.is_some())
        .unwrap();
    let owner = ProcessKey {
        pid: 9999,
        started: 1234,
    };
    s.agents[child].owner = owner;
    s.resources.push(ResourceUsage {
        owner,
        cpu_percent: Some(12.0),
        rss_bytes: 181 * 1024 * 1024,
        cpu_history: vec![12.0],
    });
    assert!(matches!(
        View::build(&s, "", NOW).owned(child),
        Owned::Own(Some(_))
    ));
    let t = text(&render(&s, &mut UiState::without_timeline(), 200, 50));
    let t = t.split("╭ RESOURCES").next().unwrap();
    assert_eq!(t.matches("181M").count(), 1, "{t}");
    assert!(!t.contains("↳ 9999"), "{t}");
    assert!(format_once(&s).contains("181M"));

    let mut sibling = s.agents[child].clone();
    sibling.id = "other-child-on-9999".into();
    sibling.name = "Other child".into();
    s.agents.push(sibling);
    assert!(matches!(View::build(&s, "", NOW).owned(child), Owned::Hosted(p) if p == owner));
    let t = text(&render(&s, &mut UiState::without_timeline(), 200, 50));
    let t = t.split("╭ RESOURCES").next().unwrap();
    assert_eq!(t.matches("181M").count(), 1, "{t}");
    assert_eq!(t.matches("↳ 9999").count(), 2, "{t}");
    // Its own host line, under the group's first host.
    assert!(
        t.contains("host · 2 threads") && t.contains("181M    9999"),
        "{t}"
    );
    assert_eq!(format_once(&s).matches("181M").count(), 1);
}
