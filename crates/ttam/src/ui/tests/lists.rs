use super::*;

/// EVENTS names each event's model as MODEL does, in MODEL's colour,
/// when every line fits with it. Otherwise no line names one: a model
/// never costs a name its cells.
#[test]
fn events_name_their_models_when_every_line_fits() {
    let s = demo();
    let open = |w, h| {
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('E'));
        render(&s, &mut state, w, h)
    };
    let wide = open(100, 24);
    let t = text(&wide);
    assert!(
        t.contains("Claude · opus-5.5·high · Check resize behaviour started"),
        "{t}"
    );
    let (x, y) = find(&wide, "opus-5.5·high · Check resize").unwrap();
    let role = Theme::new(Palette::Dark).role_of(wide[(x as u16, y as u16)].fg);
    assert_eq!(role, Some(Role::Accent), "{t}");
    let t = text(&open(60, 20));
    assert!(
        t.contains("Claude · dev-72 started") && !t.contains("opus-5.5"),
        "{t}"
    );
    // At this width only the shorter names still fit with their provider.
    let t = text(&open(35, 20));
    assert!(
        t.contains("Claude · dev-72") && !t.contains("opus-5.5"),
        "{t}"
    );
}

#[test]
fn narrow_events_keep_the_name_and_add_only_whole_actions() {
    let mut s = demo();
    s.events = vec![LifecycleEvent {
        at_ms: NOW - 60_000,
        message: "Observed scan fixtures".into(),
        kind: EventKind::Started,
        provider: Some(Provider::Claude),
        label: "scan fixtures".into(),
        row_id: None,
        model: None,
        effort: None,
    }];
    // Include both edges where a border or outer margin appears.
    for (width, expected) in [
        (20, "scan fixtures"),
        (23, "scan fixtures"),
        (24, "scan fixtures"),
        (31, "scan fixtures"),
        (32, "scan fixtures started"),
        (39, "scan fixtures started"),
        (40, "scan fixtures started"),
        (43, "Claude · scan fixtures started"),
    ] {
        for height in [5, 12] {
            let mut state = UiState::new();
            state.layout.spacing = 2;
            key(&mut state, &s, KeyCode::Char('E'));
            let frame = text(&render(&s, &mut state, width, height));
            let line = frame.lines().find(|line| line.contains('▲')).unwrap();
            let (_, name) = line.split_once('▲').unwrap();
            assert_eq!(
                name.trim().trim_end_matches('│').trim(),
                expected,
                "{frame}"
            );
        }
    }
}

fn waiting_events(names: &[(&str, Provider)]) -> Snapshot {
    let mut s = demo();
    s.events = names
        .iter()
        .map(|&(label, provider)| LifecycleEvent {
            at_ms: NOW - 60_000,
            message: format!("{label}: waiting"),
            kind: EventKind::State,
            provider: Some(provider),
            label: label.into(),
            row_id: None,
            model: None,
            effort: None,
        })
        .collect();
    s
}

fn wait_names(frame: &str) -> HashSet<&str> {
    frame
        .lines()
        .filter(|l| l.contains("1m "))
        .filter_map(|l| l.split_once('◆'))
        .map(|(_, label)| label.trim().trim_end_matches('│').trim())
        .collect()
}

#[test]
fn an_action_cannot_turn_into_another_visible_name() {
    let s = waiting_events(&[
        ("build", Provider::Claude),
        ("build waiting", Provider::Codex),
        ("build waiting waiting", Provider::Cursor),
    ]);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('E'));
    for width in 20..=43 {
        let frame = text(&render(&s, &mut state, width, 10));
        let waits = wait_names(&frame);
        assert_eq!(waits.len(), 3, "{frame}");
        if width == 20 {
            assert!(
                waits.contains("build") && waits.contains("build waiting"),
                "{frame}"
            );
        }
        if width >= 33 {
            assert!(waits.contains("Claude · build waiting"), "{frame}");
        }
    }
}

#[test]
fn shared_names_do_not_hide_the_difference_between_a_name_and_an_action() {
    let mut s = waiting_events(&[
        ("build", Provider::Claude),
        ("build waiting", Provider::Claude),
        ("build waiting", Provider::Codex),
    ]);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('E'));
    for provider in [Some(Provider::Claude), Some(Provider::Cursor), None] {
        s.events[1].provider = provider;
        for width in 20..=45 {
            let frame = text(&render(&s, &mut state, width, 8));
            let names = wait_names(&frame);
            assert_eq!(names.len(), 3, "{frame}");
            if (width == 20 && provider == Some(Provider::Cursor))
                || (width == 32 && provider.is_none())
            {
                assert!(names.contains("build waiting"), "{frame}");
            }
            if width >= 43 {
                assert!(names.contains("Claude · build waiting"), "{frame}");
            }
        }
    }
}

#[test]
fn different_marks_distinguish_an_action_from_a_name() {
    let mut s = waiting_events(&[
        ("build", Provider::Claude),
        ("build started", Provider::Codex),
    ]);
    s.events[0].kind = EventKind::Started;
    s.events[0].message = "build started".into();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('E'));
    let frame = text(&render(&s, &mut state, 20, 8));
    assert!(
        frame.contains("▲ build started") && frame.contains("◆ build started"),
        "{frame}"
    );
}

#[test]
fn events_restore_the_chosen_spacing_before_adding_models() {
    let mut s = waiting_events(&[("scan fixtures", Provider::Claude), ("x", Provider::Codex)]);
    s.events[1].model = Some("m1".into());
    let mut state = UiState::new();
    state.layout.spacing = 2;
    key(&mut state, &s, KeyCode::Char('E'));
    for width in 43..=47 {
        let frame = text(&render(&s, &mut state, width, 10));
        assert!(frame.contains("Claude · scan fixtures waiting"), "{frame}");
        assert_eq!(frame.contains("m1 · x"), width == 47, "{frame}");
    }
}

#[test]
fn matching_event_names_still_identify_the_provider() {
    let mut s = waiting_events(&[
        ("scan fixtures", Provider::Claude),
        ("scan fixtures", Provider::Codex),
        ("scan fixtures", Provider::Cursor),
    ]);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('E'));
    let narrow = text(&render(&s, &mut state, 20, 8));
    for prefix in ["Cl", "Co", "Cu"] {
        assert!(narrow.contains(&format!("◆ {prefix}… · scan")), "{narrow}");
    }
    // The provider stays with a shared name. One more cell buys
    // "waiting" for Codex first, then for Claude and Cursor.
    for width in 41..=43 {
        let frame = text(&render(&s, &mut state, width, 10));
        for (provider, fits) in [("Claude", 43), ("Codex", 42), ("Cursor", 43)] {
            let line = frame.lines().find(|line| line.contains(provider)).unwrap();
            let action = if width >= fits { " waiting" } else { "" };
            assert!(
                line.trim()
                    .trim_end_matches('│')
                    .trim_end()
                    .ends_with(&format!("{provider} · scan fixtures{action}")),
                "{frame}"
            );
        }
    }
    let wider = text(&render(&s, &mut state, 60, 16));
    for provider in ["Claude", "Codex", "Cursor"] {
        assert!(
            wider.contains(&format!("{provider} · scan fixtures waiting")),
            "{wider}"
        );
    }

    // At 20 columns only the start is visible. Keep the providers as
    // the names diverge, even before the whole action fits.
    for (i, event) in s.events.iter_mut().enumerate() {
        event.label = format!("部署 fixtures for {i}");
        event.message = format!("{}: waiting", event.label);
    }
    for width in [20, 32, 38] {
        let frame = text(&render(&s, &mut state, width, 8));
        for prefix in ["Cl", "Co", "Cu"] {
            assert!(frame.contains(&format!("◆ {prefix}")), "{frame}");
        }
    }
}

#[test]
fn events_are_newest_first_labelled_and_expand_to_two_hundred() {
    let mut s = demo();
    // Producer order must not matter.
    s.events.reverse();
    let t = text(&render(&s, &mut UiState::new(), 260, 50));
    let events = t.split_once("╭ EVENTS").unwrap().1;
    let first = events.find("scan fixtures").unwrap();
    let second = events.find("Audit renderer parity").unwrap();
    assert!(first < second, "{t}");
    let scan = events
        .lines()
        .find(|line| line.contains("scan fixtures"))
        .unwrap();
    assert!(
        scan.contains("Claude") && scan.contains("haiku-5.5·low") && scan.contains("started"),
        "{scan}"
    );
    let shown = event_lines(&t);
    assert!(
        t.contains(&format!("EVENTS · {} more", s.events.len() - shown)),
        "{t}"
    );
    let once = format_once(&s);
    assert!(
        once.find("3m ago").unwrap() < once.find("2h18 ago").unwrap(),
        "{once}"
    );
    s.events = (0..210)
        .map(|n| LifecycleEvent {
            at_ms: NOW - n * 60_000,
            message: format!("Observed task-{n:02}"),
            kind: EventKind::Started,
            provider: Some(Provider::Codex),
            label: format!("task-{n:02}"),
            row_id: None,
            model: None,
            effort: None,
        })
        .collect();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('E'));
    let t = text(&render(&s, &mut state, 100, 24));
    assert!(
        t.contains("200 newest first") && t.contains("task-00"),
        "{t}"
    );
    key(&mut state, &s, KeyCode::End);
    let t = text(&render(&s, &mut state, 100, 24));
    assert!(t.contains("task-199") && !t.contains("task-200"), "{t}");
    // e does not close the full view; E does.
    assert_eq!(
        key(&mut state, &s, KeyCode::Char('e')),
        InputResult::Ignored
    );
    key(&mut state, &s, KeyCode::Char('E'));
    assert_eq!(state.panel, Panel::None);
    // Some terminals send Shift+e as e with SHIFT.
    let keys = KeyContext {
        view: &export::context(Palette::Dark, LiveUsage::default()),
        refresh: None,
        at_ms: NOW,
    };
    state.key(
        KeyEvent::new(KeyCode::Char('e'), KeyModifiers::SHIFT),
        &s,
        &keys,
    );
    assert_eq!(state.panel, Panel::Events);
}

#[test]
fn shift_w_opens_pauses_without_a_current_wait() {
    let s = demo();
    let mut state = UiState::new();
    state.filter = "ttam-ui".into();
    let frame = text(&render(&s, &mut state, 80, 24));
    assert!(
        frame.contains("W pauses") && !frame.contains("w waiting"),
        "{frame}"
    );
    let keys = KeyContext {
        view: &export::context(Palette::Dark, LiveUsage::default()),
        refresh: None,
        at_ms: NOW,
    };
    let open = KeyEvent::new(KeyCode::Char('w'), KeyModifiers::SHIFT);
    state.key(open, &s, &keys);
    state.key(
        KeyEvent {
            kind: KeyEventKind::Repeat,
            ..open
        },
        &s,
        &keys,
    );
    let frame = text(&render(&s, &mut state, 80, 24));
    assert!(
        frame.contains("PAUSES") && !frame.contains("W pauses"),
        "{frame}"
    );
    assert!(
        frame.contains("1+ waiting 10m · 2+ at once 0s · peak 1"),
        "{frame}"
    );
    key(&mut state, &s, KeyCode::Tab);
    assert_eq!(state.panel, Panel::Events);
    key(&mut state, &s, KeyCode::Char('W'));
    assert_eq!(state.panel, Panel::Pauses);
    key(&mut state, &s, KeyCode::Char('W'));
    assert_eq!(state.panel, Panel::None);
    assert_eq!(state.filter, "ttam-ui");
}

#[test]
fn pauses_tell_projects_apart_even_when_the_other_session_is_offscreen() {
    use ttam_core::model::Stretch;

    let mut s = demo();
    s.agents.truncate(1);
    let agent = &mut s.agents[0];
    agent.project = Some("/work/team/east/toolkit".into());
    agent.worktree_of = None;
    agent.branch = None;
    agent.timeline = (1..=12)
        .rev()
        .flat_map(|minute| {
            let at = NOW - minute * 60_000;
            [
                Stretch::new(Activity::Waiting, at),
                Stretch::new(Activity::Working, at + 30_000),
            ]
        })
        .collect();
    s.ended_sessions.truncate(1);
    let past = &mut s.ended_sessions[0];
    past.project = Some("/work/team/west/toolkit".into());
    past.last_seen_ms = NOW - 5_000;
    past.timeline = vec![Stretch::new(Activity::Waiting, NOW - 10_000)];

    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('W'));
    let first = text(&render(&s, &mut state, 100, 12));
    assert!(
        first.contains("east/toolkit") && !first.contains("west/toolkit"),
        "{first}"
    );
    key(&mut state, &s, KeyCode::End);
    let last = text(&render(&s, &mut state, 100, 12));
    assert!(
        last.contains("east/toolkit") && last.contains("west/toolkit"),
        "{last}"
    );
}

#[test]
fn ended_pauses_contribute_only_through_the_last_sighting() {
    use Activity::{Failed, Suspended, Waiting, Working};
    use ttam_core::model::Stretch;

    let mut s = demo();
    let ago = |minutes: u64| NOW - minutes * 60_000;
    s.agents.truncate(1);
    let agent = &mut s.agents[0];
    agent.activity = Waiting;
    agent.name = "Current".into();
    agent.timeline = vec![Stretch::new(Waiting, ago(15))];
    s.ended_sessions.truncate(1);
    let past = &mut s.ended_sessions[0];
    past.name = "Past".into();
    past.project = Some("/work/repair".into());
    past.worktree_of = Some("/src/calendar".into());
    past.last_seen_ms = ago(5);
    past.timeline = [
        (70, Waiting),
        (50, Working),
        (48, Failed),
        (44, Working),
        (37, Suspended),
        (35, Working),
        (30, Waiting),
    ]
    .map(|(minutes, activity)| Stretch::new(activity, ago(minutes)))
    .into();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('W'));
    let frame = text(&render(&s, &mut state, 140, 24));
    let panel = frame.split_once("PAUSES").unwrap().1;
    let compact = panel.split_whitespace().collect::<Vec<_>>().join(" ");
    for part in [
        "any session waiting 40m · two or more at once 10m · peak 2",
        "3 waits, 1 failed period, 1 stop",
        "25m ◆ waiting",
        "5m? ▼ Past",
        "10m ◆ waiting",
        "50m ago",
        "4m ✗ failed",
        "44m ago",
        "2m ‖ suspended",
        "35m ago",
        "/work/repair",
    ] {
        assert!(compact.contains(part), "{part} in {frame}");
    }
    let prior = panel
        .lines()
        .filter(|l| l.contains("▼ Past"))
        .collect::<Vec<_>>();
    assert_eq!(prior.len(), 4);
    assert!(
        prior
            .iter()
            .all(|l| l.contains("ended") && l.contains('—') && !l.contains("open"))
    );

    state.filter = "EnDeD Past calendar repair".into();
    let filtered = text(&render(&s, &mut state, 120, 24));
    assert!(
        filtered.contains("any session waiting 35m · two or more at once 0s · peak 1")
            && !filtered.contains("Current"),
        "{filtered}"
    );
    s.agents[0].activity = Suspended;
    s.agents[0].timeline[0].activity = Suspended;
    state.filter = "▼".into();
    let marked = text(&render(&s, &mut state, 120, 24));
    assert!(
        marked.contains("▼ Past") && !marked.contains("Current"),
        "{marked}"
    );
    state.filter.push_str(" absent");
    assert!(text(&render(&s, &mut state, 80, 20)).contains("No matching agents"));
    state.filter.clear();
    s.agents.clear();
    let closed = text(&render(&s, &mut state, 80, 20));
    assert!(
        closed.contains("35m") && closed.contains("▼ Past"),
        "{closed}"
    );
    s.captured_at_ms += 56 * 60_000;
    let expired = text(&render(&s, &mut state, 80, 20));
    assert!(
        !expired.contains("Past") && expired.contains("No agents to show"),
        "{expired}"
    );
}

#[test]
fn a_known_end_and_a_new_wait_at_the_same_instant_do_not_overlap() {
    use Activity::{Waiting, Working};
    use ttam_core::model::Stretch;

    let mut s = demo();
    let at = NOW - 60_000;
    s.agents.truncate(1);
    s.agents[0].activity = Waiting;
    s.agents[0].timeline = vec![Stretch::new(Waiting, at)];
    s.ended_sessions.truncate(1);
    let earlier = &mut s.ended_sessions[0];
    earlier.last_seen_ms = at;
    earlier.timeline = vec![
        Stretch::new(Waiting, at - 60_000),
        Stretch::new(Working, at),
    ];

    let check = |s: &Snapshot, peak| {
        let mut state = UiState::new();
        key(&mut state, s, KeyCode::Char('W'));
        let frame = text(&render(s, &mut state, 160, 24));
        let totals = format!("any session waiting 2m · two or more at once 0s · peak {peak}");
        assert!(frame.contains(&totals), "{frame}");
    };
    check(&s, 1);
    // Without the transition, the last sighting is itself a wait.
    s.ended_sessions[0].timeline.pop();
    check(&s, 2);
}

#[test]
fn the_last_scan_of_an_ended_wait_still_counts_for_the_peak() {
    use Activity::{Waiting, Working};
    use ttam_core::model::Stretch;
    let mut s = demo();
    s.agents.clear();
    let at = NOW - 60_000;
    let wait = Stretch::new(Waiting, at);
    // Two waits seen together, with no known overlap in elapsed time.
    for session in &mut s.ended_sessions {
        session.last_seen_ms = at;
        session.timeline = vec![wait];
    }
    let mut earlier = s.ended_sessions[0].clone();
    earlier.row_id = "earlier".into();
    earlier.timeline = vec![
        Stretch::new(Waiting, at - 60_000),
        Stretch::new(Working, at),
    ];
    s.ended_sessions.push(earlier);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('W'));
    let frame = text(&render(&s, &mut state, 160, 24));
    assert!(
        frame.contains("any session waiting 1m · two or more at once 0s · peak 2")
            && frame.contains("▁▄█ now"),
        "{frame}"
    );
    assert_eq!(frame.matches("1m?").count(), 2);
}

#[test]
fn an_ended_pause_is_readable_but_cannot_select_a_returning_session() {
    use KeyCode::*;
    use ttam_core::model::Stretch;
    let mut s = demo();
    s.agents.truncate(2);
    s.ended_sessions.truncate(1);
    let mut returned = s.agents.pop().unwrap();
    let last = &mut s.ended_sessions[0];
    last.name = "Archive".into();
    last.last_seen_ms = NOW - 60_000;
    last.timeline = vec![Stretch::new(Activity::Waiting, NOW - 600_000)];
    last.row_id.clone_from(&returned.id);
    returned.timeline.clone_from(&last.timeline);
    s.agents[0].timeline = vec![Stretch::new(Activity::Waiting, NOW - 1_000)];
    let mut back = s.clone();
    back.ended_sessions.clear();
    back.agents.push(returned);
    for repaint in [false, true] {
        let mut state = UiState::new();
        for code in [Char('W'), Down, Enter] {
            key(&mut state, &s, code);
        }
        let frame = text(&render(&s, &mut state, 20, 5));
        assert!(
            frame.contains('›') && frame.contains("▼ Arc") && !frame.contains("Enter"),
            "{frame}"
        );
        if repaint {
            assert!(!text(&render(&back, &mut state, 80, 20)).contains('›'));
        }
        key(&mut state, &back, Enter);
        assert_eq!(state.panel, Panel::Pauses);
        assert_eq!(state.selected_id, None);
        for code in [End, Enter] {
            key(&mut state, &back, code);
        }
        assert_eq!(state.selected_id.as_ref(), Some(&s.agents[0].id));
    }
}

#[test]
fn pauses_count_coincident_waits_once_even_when_three_overlap() {
    use Activity::{Unknown, Waiting, Working};
    use ttam_core::model::Stretch;
    let mut s = demo();
    // Minutes before the scan. Touching at 50, then three overlap
    // between 20 and 15. The first wait crosses the edge of the hour.
    let waits: &[&[(u64, Activity)]] = &[
        &[(68, Waiting), (50, Unknown), (20, Waiting), (10, Working)],
        &[(50, Waiting), (40, Working), (24, Waiting), (15, Working)],
        &[(22, Waiting), (13, Working)],
    ];
    for (agent, stretches) in s.agents.iter_mut().zip(waits) {
        agent.name = "coincident".into();
        agent.activity = Working;
        agent.timeline = stretches
            .iter()
            .map(|&(minutes, activity)| Stretch::new(activity, NOW - 60_000 * minutes))
            .collect();
    }
    let mut state = UiState::new();
    state.filter = "coincident".into();
    key(&mut state, &s, KeyCode::Char('W'));
    for (w, h) in [(80, 24), (80, 7), (120, 6)] {
        let frame = text(&render(&s, &mut state, w, h));
        let summary = if w == 80 {
            "1+ waiting 34m · 2+ at once 9m · peak 3"
        } else {
            "any session waiting 34m · two or more at once 9m · peak 3"
        };
        assert!(frame.contains(summary), "{frame}");
        if w == 80 {
            assert!(frame.contains("−1h ▃▃▃▃▃▁▁▁▁▅██▃▁▁ now"), "{frame}");
        }
    }
    let hour = [
        "▃".repeat(20),
        "▁".repeat(16),
        "▃▃▅▅█████▅▅▃▃▃".into(),
        "▁".repeat(10),
    ]
    .concat();
    let frame = text(&render(&s, &mut state, 160, 24));
    assert!(
        frame.contains("peak 3") && frame.contains(&format!("−1h {hour} now")),
        "{frame}"
    );
}

#[test]
fn the_latest_peak_includes_new_questions_without_giving_them_elapsed_time() {
    use Activity::{Suspended, Waiting, Working};
    use ttam_core::model::Stretch;
    let mut s = demo();
    // Two waits touch within the last minute. A third starts at the scan.
    // The suspended session never contributes.
    let events: &[&[(u64, Activity)]] = &[
        &[(60_001, Waiting), (30_000, Working)],
        &[(30_000, Waiting)],
        &[(0, Waiting)],
        &[(180_000, Suspended)],
    ];
    for (agent, stretches) in s.agents.iter_mut().zip(events) {
        agent.name = "boundary".into();
        agent.activity = stretches.last().unwrap().1;
        agent.timeline = stretches
            .iter()
            .map(|&(ago, activity)| Stretch::new(activity, NOW - ago))
            .collect();
    }
    let mut state = UiState::new();
    state.filter = "boundary".into();
    key(&mut state, &s, KeyCode::Char('W'));
    for width in [100, 160] {
        let frame = text(&render(&s, &mut state, width, 18));
        assert!(
            frame.contains("any session waiting 1m · two or more at once 0s · peak 2"),
            "{frame}"
        );
        // The narrow chart takes the peak of a group of minutes.
        let end = if width == 160 {
            "▁▄█ now"
        } else {
            "▁█ now"
        };
        assert!(frame.contains(end), "{frame}");
    }
}

#[test]
fn the_pause_chart_keeps_its_scale_as_times_and_the_peak_change_width() {
    // At 59m59s both times take six cells. At 1h they take two.
    // A one-digit peak must leave room for the second digit too.
    let sample = demo();
    let mut state = UiState::new();
    key(&mut state, &sample, KeyCode::Char('W'));
    let all = sample.agents.len();
    for (waiting, elapsed) in [(9, 3_599_999), (all, 3_599_999), (all, 3_600_000)] {
        let mut s = sample.clone();
        s.agents.truncate(waiting);
        for agent in &mut s.agents {
            agent.activity = Activity::Waiting;
            agent.timeline = vec![ttam_core::model::Stretch::new(
                Activity::Waiting,
                NOW - elapsed,
            )];
        }
        let count = format!("peak {waiting}");
        for (width, bars) in [
            (40, 0),
            (73, 0),
            (74, 12),
            (76, 12),
            (77, 15),
            (80, 15),
            (81, 15),
            (82, 20),
            (91, 20),
            (92, 20),
            (100, 20),
            (110, 30),
            (160, 60),
        ] {
            let frame = text(&render(&s, &mut state, width, 18));
            let summary = frame
                .lines()
                .find(|line| line.contains(&count))
                .expect(&frame);
            let duration = if elapsed == 3_600_000 { "1h" } else { "59m59s" };
            let totals = summary.split("−1h").next().unwrap();
            assert_eq!(totals.matches(duration).count(), 2, "{frame}");
            assert_eq!(summary.matches('█').count(), bars, "{frame}");
            assert_eq!(summary.contains("−1h "), bars > 0, "{frame}");
            assert_eq!(summary.contains(" now"), bars > 0, "{frame}");
        }
    }
}

#[test]
fn pauses_keep_the_dashboard_beside_the_wait_totals() {
    let s = demo();
    let mut state = UiState::without_timeline();
    for (w, h) in [(66, 12), (66, 13), (80, 24)] {
        let frame = text(&render(&s, &mut state, w, h));
        assert!(frame.contains("W pauses"), "{frame}");
    }
    key(&mut state, &s, KeyCode::Char('W'));
    let frame = text(&render(&s, &mut state, 60, 21));
    let (table, pauses) = frame.split_once("PAUSES").expect(&frame);
    assert!(
        table.contains("STATE") && table.contains("ttam-ui"),
        "{frame}"
    );
    assert!(
        pauses.contains("two or more at once 14m") && pauses.contains("Tab events"),
        "{frame}"
    );
}

#[test]
fn a_long_pause_list_keeps_the_whole_screen_when_the_table_would_crowd_it_out() {
    use ttam_core::model::Stretch;
    let mut s = overflow_at(NOW, 20);
    for (activity, label, heading) in [
        (Activity::Suspended, "‖ suspended", 0),
        (Activity::Waiting, "◆ waiting", 1),
    ] {
        for agent in &mut s.agents {
            agent.timeline = vec![
                Stretch::new(activity, NOW - 180_000),
                Stretch::new(Activity::Working, NOW - 1_000),
            ];
        }
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('W'));
        for (height, rows) in [(19, 14), (20, 15)] {
            let frame = text(&render(&s, &mut state, 80, height));
            assert_eq!(frame.matches(label).count(), rows - heading, "{frame}");
        }
    }
}

#[test]
fn a_wide_borderless_timeline_offers_pauses_beside_the_other_keys() {
    let s = demo();
    let mut state = UiState::new();
    // The extra shortcut must not cost the session count or another key.
    for width in [120, 160] {
        let frame = text(&render(&s, &mut state, width, 12));
        for hint in ["last hour", "t hide timeline", "U usage", "R resources"] {
            assert!(frame.contains(hint), "{hint}\n{frame}");
        }
        if width == 160 {
            assert!(frame.contains("W pauses"), "{frame}");
        }
    }
}

#[test]
fn a_timeline_of_only_a_matching_child_still_offers_pauses() {
    let s = demo();
    let mut state = UiState::new();
    state.filter = "scout".into();
    for height in [12, 24] {
        let frame = text(&render(&s, &mut state, 160, height));
        assert!(
            frame.contains("scout") && frame.contains("WAITED"),
            "{frame}"
        );
        assert!(
            !frame.contains("last hour") && frame.contains("W pauses"),
            "{frame}"
        );
    }
}

#[test]
fn pauses_use_the_space_between_the_short_labels_and_the_peak_count() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('W'));
    for width in [26, 28] {
        let frame = text(&render(&s, &mut state, width, 18));
        assert!(frame.contains("waiting 36m · 2+ 14m"), "{frame}");
    }
}

#[test]
fn pauses_keep_both_times_above_the_last_row_of_a_narrow_page() {
    let mut s = demo();
    for agent in &mut s.agents {
        agent.activity = Activity::Waiting;
        agent.timeline = vec![ttam_core::model::Stretch::new(
            Activity::Waiting,
            NOW - 3_599_999,
        )];
    }
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('W'));
    key(&mut state, &s, KeyCode::End);
    for (width, height) in [(20, 6), (24, 7), (40, 12), (80, 24)] {
        let frame = text(&render(&s, &mut state, width, height));
        let summary = frame
            .lines()
            .find(|line| line.contains("2+ ") || line.contains("two or more"))
            .expect(&frame);
        assert_eq!(summary.matches("59m59").count(), 2, "{frame}");
        assert!(frame.contains("TIME") && frame.contains("open"), "{frame}");
        assert!(frame.contains("Tab"), "{frame}");
    }
}

#[test]
fn pause_picker_keeps_the_duration_and_the_way_to_the_session() {
    let mut s = overflow_at(NOW, 1);
    s.agents[0].timeline = vec![ttam_core::model::Stretch::new(
        Activity::Suspended,
        NOW - 3_599_999,
    )];
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('W'));
    key(&mut state, &s, KeyCode::Home);
    let mut arrows = false;
    for w in 20..=42 {
        let frame = lines(&render(&s, &mut state, w, 5));
        let row = &frame[3];
        assert!(
            row.contains("59m59") && row.contains('›') && row.contains("open"),
            "{row}"
        );
        let keys = frame[4].split_whitespace().collect::<Vec<_>>().join(" ");
        for key in ["q", "Esc", "Enter agent"] {
            assert!(keys.contains(key), "{keys}");
        }
        assert!(!arrows || keys.contains("↑↓ pick"), "{keys}");
        arrows = keys.contains("↑↓ pick");
    }
    assert!(arrows);
    key(&mut state, &s, KeyCode::Enter);
    assert_eq!(state.selected_id.as_ref(), Some(&s.agents[0].id));
}

#[test]
fn pause_selection_is_local_until_enter_even_for_a_resumed_session() {
    use KeyCode::*;
    let s = demo();
    let mut state = UiState::new();
    select(&mut state, &s, "notes");
    let before = state.selected_id.clone();
    let resumed = s.agents.iter().find(|a| a.name == "ttam-ui").unwrap();
    for code in [Char('W'), End] {
        key(&mut state, &s, code);
    }
    let last = text(&render(&s, &mut state, 20, 5));
    assert!(
        last.contains("Enter agent") && last.contains("47m ttam-ui"),
        "{last}"
    );
    for code in [Tab, BackTab, Char('?'), Esc] {
        key(&mut state, &s, code);
    }
    assert_eq!(text(&render(&s, &mut state, 20, 5)), last);
    key(&mut state, &s, Esc);
    assert_eq!(state.selected_id, before);
    key(&mut state, &s, Char('W'));
    let first = text(&render(&s, &mut state, 40, 12));
    assert!(first.contains("↑↓ pick") && !first.contains('›'), "{first}");
    key(&mut state, &s, Enter);
    assert_eq!(state.panel, Panel::Pauses);
    assert_eq!(state.selected_id, before);
    for code in [End, Char('k')] {
        key(&mut state, &s, code);
    }
    let page = text(&render(&s, &mut state, 40, 12));
    assert!(
        page.lines()
            .any(|l| l.contains('›') && l.contains("26m ttam-ui")),
        "{page}"
    );
    key(&mut state, &s, Enter);
    assert_eq!(state.panel, Panel::None);
    assert_eq!(state.selected_id.as_ref(), Some(&resumed.id));
    key(&mut state, &s, Enter);
    assert!(text(&render(&s, &mut state, 40, 12)).contains("DETAILS"));
}

#[test]
fn pause_preview_follows_the_demo_through_refresh_resize_and_tab() {
    use KeyCode::*;
    let s = demo();
    let mut state = UiState::new();
    state.demo = true;
    select(&mut state, &s, "notes");
    let before = state.selected_id.clone();
    let target = s.agents.iter().find(|a| a.name == "ttam-ui").unwrap();
    for code in [Char('W'), End] {
        key(&mut state, &s, code);
    }
    let page = text(&render(&s, &mut state, 100, 24));
    let marked: Vec<_> = page.lines().filter(|l| l.contains('›')).collect();
    assert_eq!(marked.len(), 2, "{page}");
    assert!(marked.iter().all(|l| l.contains("ttam-ui")), "{page}");
    key(&mut state, &s, Tab);
    let later = ttam_core::demo::next_at(&s, NOW + 2_500);
    render(&later, &mut state, 20, 5);
    key(&mut state, &later, Tab);
    let small = text(&render(&later, &mut state, 20, 5));
    assert!(
        small.contains("6/6") && small.contains("Enter agent"),
        "{small}"
    );
    assert_eq!(state.selected_id, before);
    let later = ttam_core::demo::next_at(&later, NOW + 5_000);
    key(&mut state, &later, Enter);
    assert_eq!(state.selected_id.as_ref(), Some(&target.id));
}

#[test]
fn pauses_distinguish_the_past_request_from_the_current_one() {
    use ttam_core::model::{Stretch, WaitingFor};
    let mut s = overflow_at(NOW, 1);
    let agent = &mut s.agents[0];
    agent.name = "試料kit".into(); // seven cells
    agent.activity = Activity::Waiting;
    agent.waiting_for = Some(WaitingFor::Question);
    agent.timeline = vec![
        Stretch {
            waiting_for: Some(WaitingFor::Approval),
            ..Stretch::new(Activity::Waiting, NOW - 20 * 60_000)
        },
        Stretch::new(Activity::Working, NOW - 10 * 60_000),
        Stretch {
            waiting_for: agent.waiting_for,
            ..Stretch::new(Activity::Waiting, NOW - 60_000)
        },
    ];

    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('W'));
    for width in [20, 31, 32, 37, 38, 60, 100] {
        let frame = text(&render(&s, &mut state, width, 12));
        let (_, panel) = frame.split_once("PAUSES").expect(&frame);
        let rows: Vec<_> = panel.lines().filter(|l| l.contains("kit")).collect();
        assert_eq!(rows.len(), 2, "{frame}");
        for (row, label) in rows.iter().zip(["◆ approve", "◆ answer"]) {
            assert!(row.replace(' ', "").contains("試料kit"), "{row}");
            assert!(row.contains('◆'), "{row}");
            assert_eq!(row.contains(label), width >= 32, "{row}");
            if width >= 60 {
                let (_, now) = row.split_once("kit").unwrap();
                assert!(now.trim_start().starts_with("answer"), "{row}");
            }
        }
    }
}

#[test]
fn a_pause_label_never_takes_the_last_letter_of_a_name_that_fits() {
    use ttam_core::model::{Stretch, WaitingFor};
    let mut s = overflow_at(NOW, 1);
    let agent = &mut s.agents[0];
    agent.activity = Activity::Waiting;
    agent.waiting_for = Some(WaitingFor::Approval);
    agent.timeline = vec![Stretch {
        waiting_for: agent.waiting_for,
        ..Stretch::new(Activity::Waiting, NOW - 60_000)
    }];

    for (name, filter, heading, fits, last) in [
        ("kit", "", "AGENT", 30, 40),
        ("kit", "kit", "MATCHES", 32, 40),
        ("compiler", "", "AGENT", 33, 40),
        ("longer-title", "", "AGENT", 37, 37),
    ] {
        s.agents[0].name = name.into();
        let mut state = UiState::new();
        state.filter = filter.into();
        key(&mut state, &s, KeyCode::Char('W'));
        for width in fits - 1..=last {
            let frame = text(&render(&s, &mut state, width, 12));
            let (_, panel) = frame.split_once("PAUSES").expect(&frame);
            assert!(panel.contains(heading), "{frame}");
            assert!(
                panel.lines().any(|l| l.contains('◆') && l.contains(name)),
                "{frame}"
            );
            assert_eq!(panel.contains("◆ approve"), width >= fits, "{frame}");
        }
    }
}

#[test]
fn the_picked_wait_keeps_its_place_when_the_request_becomes_known() {
    use ttam_core::model::{Stretch, WaitingFor};
    let mut s = overflow_at(NOW, 1);
    let agent = &mut s.agents[0];
    let id = agent.id.clone();
    agent.activity = Activity::Waiting;
    agent.timeline = vec![Stretch::new(Activity::Waiting, NOW - 60_000)];
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('W'));
    key(&mut state, &s, KeyCode::Down);
    let before = text(&render(&s, &mut state, 100, 24));
    assert!(
        before
            .lines()
            .any(|l| l.contains('›') && l.contains("◆ waiting")),
        "{before}"
    );

    s.agents[0].timeline[0].waiting_for = Some(WaitingFor::Dialog);
    s.agents[0].waiting_for = Some(WaitingFor::Dialog);
    let after = text(&render(&s, &mut state, 100, 24));
    assert!(
        after
            .lines()
            .any(|l| l.contains('›') && l.contains("◆ dialog")),
        "{after}"
    );
    key(&mut state, &s, KeyCode::Enter);
    assert_eq!(state.selected_id, Some(id));
}

#[test]
fn pause_selection_follows_the_recorded_wait_as_the_hour_and_order_change() {
    use Activity::{Waiting, Working};
    use ttam_core::model::Stretch;
    let minute = 60_000;
    let mut s = overflow_at(NOW, 2);
    for agent in &mut s.agents {
        agent.name = "same name".into();
        agent.activity = Waiting;
    }
    let target = s.agents[0].id.clone();
    // Twelve minutes of the older wait are in the hour. The other
    // session's eleven-minute open wait is about to overtake it.
    s.agents[0].timeline = [(70, Waiting), (48, Working), (4, Waiting)]
        .map(|(ago, activity)| Stretch::new(activity, NOW - ago * minute))
        .into();
    s.agents[1].timeline = vec![Stretch::new(Waiting, NOW - 11 * minute)];
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('W'));
    key(&mut state, &s, KeyCode::Down);
    let page = text(&render(&s, &mut state, 20, 5));
    assert!(
        page.contains("12m") && page.contains("48m") && page.contains('›'),
        "{page}"
    );
    s.agents.swap(0, 1);
    s.captured_at_ms += 2 * minute;
    let moved = text(&render(&s, &mut state, 20, 5));
    for part in ["2/3", "10m", "50m", "›"] {
        assert!(moved.contains(part), "{moved}");
    }
    key(&mut state, &s, KeyCode::Enter);
    assert_eq!(state.selected_id, Some(target));
}

#[test]
fn a_replaced_pause_cannot_send_enter_to_another_session_or_wait() {
    use ttam_core::model::Stretch;
    let mut s = overflow_at(NOW, 2);
    for agent in &mut s.agents {
        agent.timeline = vec![Stretch::new(Activity::Waiting, NOW - 1_000)];
        agent.name = "same".into();
    }
    for repaint in [false, true] {
        for change in ["gone", "replaced", "filtered"] {
            let mut state = UiState::new();
            state.filter = "same".into();
            key(&mut state, &s, KeyCode::Char('W'));
            key(&mut state, &s, KeyCode::Home);
            assert!(text(&render(&s, &mut state, 40, 12)).contains("Enter agent"));
            let mut next = s.clone();
            match change {
                "gone" => {
                    next.agents.remove(0);
                }
                "replaced" => next.agents[0].timeline[0].since_ms += 1,
                _ => next.agents[0].name = "outside".into(),
            }
            if repaint {
                let page = text(&render(&next, &mut state, 40, 12));
                assert!(
                    !page.contains('›') && !page.contains("Enter agent"),
                    "{change}: {page}"
                );
            }
            key(&mut state, &next, KeyCode::Enter);
            assert_eq!(state.selected_id, None, "{change} repaint={repaint}");
        }
    }
}

#[test]
fn pause_paging_uses_the_visible_rows_including_before_the_first_panel_draw() {
    use KeyCode::*;
    use ttam_core::model::Stretch;
    let mut s = overflow_at(NOW, 11);
    for (i, agent) in s.agents.iter_mut().enumerate() {
        agent.timeline = vec![Stretch::new(
            Activity::Waiting,
            NOW - (11 - i as u64) * 60_000,
        )];
    }
    for (w, h, last, next) in [(20, 5, 0, 1), (40, 10, 3, 3), (80, 24, 6, 6)] {
        for (step, index) in [(Down, 0), (Up, last), (PageDown, next)] {
            for draw in [false, true] {
                let mut state = UiState::new();
                render(&s, &mut state, w, h);
                for code in [Char('W'), step, Enter] {
                    key(&mut state, &s, code);
                    if draw {
                        render(&s, &mut state, w, h);
                    }
                }
                assert_eq!(
                    state.selected_id.as_ref(),
                    Some(&s.agents[index].id),
                    "{w}×{h} {step:?} draw={draw}"
                );
            }
        }
    }
}

#[test]
fn an_expired_pause_cannot_open_another_sessions_details() {
    use KeyCode::*;
    let s = demo();
    let mut next = s.clone();
    let agent = next
        .agents
        .iter_mut()
        .find(|a| a.name == "ttam-ui")
        .unwrap();
    agent.timeline.clear();
    for (w, h) in [(40, 12), (100, 24)] {
        for redraw in [false, true] {
            let mut state = UiState::new();
            select(&mut state, &s, "notes");
            let previous = state.selected_id.clone();
            key(&mut state, &s, Char('W'));
            key(&mut state, &s, End);
            let page = text(&render(&s, &mut state, w, h));
            assert!(page.lines().any(|l| l.contains('›') && l.contains("47m")));
            if redraw {
                render(&next, &mut state, w, h);
            }
            for _ in 0..2 {
                key(&mut state, &next, Enter);
                assert_eq!(state.panel, Panel::Pauses);
                assert_eq!(state.selected_id, previous);
            }
            key(&mut state, &next, Esc);
            assert_eq!(state.panel, Panel::None);
            assert_eq!(state.selected_id, previous);
        }
    }
}

#[test]
fn leaving_a_pause_preview_keeps_the_scrolled_dashboard_in_place() {
    use KeyCode::*;
    let mut s = overflow_at(NOW, 40);
    for agent in &mut s.agents {
        agent.timeline.clear();
    }
    s.agents[0].timeline = vec![ttam_core::model::Stretch::new(
        Activity::Waiting,
        NOW - 60_000,
    )];
    let back = |pick| {
        let mut state = UiState::new();
        state.selected_id = Some(s.agents[25].id.clone());
        render(&s, &mut state, 100, 24);
        for _ in 0..4 {
            key(&mut state, &s, Up);
        }
        render(&s, &mut state, 100, 24);
        key(&mut state, &s, Char('W'));
        render(&s, &mut state, 100, 24);
        if pick {
            key(&mut state, &s, Home);
            let preview = text(&render(&s, &mut state, 100, 24));
            assert_eq!(preview.matches("session-00").count(), 2);
            render(&s, &mut state, 100, 36);
        }
        key(&mut state, &s, Esc);
        text(&render(&s, &mut state, 100, 24))
    };
    assert_eq!(back(true), back(false));
}

#[test]
fn events_show_individual_pauses_even_after_work_resumes() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('E'));
    let events = text(&render(&s, &mut state, 100, 24));
    assert!(events.contains("Tab pauses"), "{events}");
    key(&mut state, &s, KeyCode::Tab);
    let frame = text(&render(&s, &mut state, 100, 24));
    let (_, pauses) = frame.split_once("PAUSES").expect(&frame);
    assert!(
        pauses.contains("any session waiting 36m · two or more at once 14m"),
        "{frame}"
    );
    let waits: Vec<_> = pauses.lines().filter(|l| l.contains("ttam-ui")).collect();
    assert_eq!(waits.len(), 2, "{frame}");
    for (wait, (end, request)) in waits
        .iter()
        .zip([("26m", "◆ approve"), ("47m", "◆ answer")])
    {
        assert!(wait.contains("5m") && wait.contains(end), "{wait}");
        assert!(wait.contains(request) && wait.contains("working"), "{wait}");
    }
    let stopped = pauses.lines().find(|l| l.contains("notes")).unwrap();
    assert!(
        stopped.contains("1h") && stopped.contains("suspended"),
        "{stopped}"
    );
    let at = |name| pauses.find(name).unwrap();
    assert!(at("notes") < at("dev-72") && at("dev-72") < at("ttam-ui"));
    key(&mut state, &s, KeyCode::BackTab);
    assert!(text(&render(&s, &mut state, 100, 24)).contains("newest first"));
    key(&mut state, &s, KeyCode::Tab);
    key(&mut state, &s, KeyCode::Char('E'));
    assert_eq!(state.panel, Panel::None);
}

#[test]
fn pauses_stop_at_the_snapshot_and_do_not_join_across_unknowns() {
    use ttam_core::model::Stretch;
    let mut s = demo();
    let agent = &mut s.agents[0];
    agent.name = "boundary".into();
    agent.activity = Activity::Waiting;
    agent.timeline = [
        (Activity::Waiting, 68 * 60_000),
        (Activity::Unknown, 56 * 60_000),
        (Activity::Waiting, 133_000),
        (Activity::Working, 4_000),
        (Activity::Suspended, 800),
        (Activity::Waiting, 0),
    ]
    .map(|(activity, age)| Stretch::new(activity, NOW - age))
    .to_vec();
    let mut state = UiState::new();
    state.filter = "boundary".into();
    key(&mut state, &s, KeyCode::Char('E'));
    key(&mut state, &s, KeyCode::Tab);
    let frame = text(&render_with(
        &s,
        &mut state,
        &ctx(Palette::Mono, false),
        100,
        24,
        NOW + 700_000,
    ));
    let (_, panel) = frame.split_once("PAUSES").expect(&frame);
    let (_, body) = panel.split_once('\n').expect(&frame);
    let rows: Vec<_> = body.lines().filter(|l| l.contains("boundary")).collect();
    assert_eq!(rows.len(), 4, "{frame}");
    assert!(
        panel.contains("any session waiting 6m09s · two or more at once 0s"),
        "{frame}"
    );
    assert!(
        rows[0].contains("56m?") && rows[2].contains("0s ago"),
        "{frame}"
    );
    for (row, duration) in rows.iter().zip(["4m", "2m09s", "<1s", "0s"]) {
        assert!(row.contains(duration), "{frame}");
    }
    assert!(
        !rows[2].contains("open") && rows[3].contains("open"),
        "{frame}"
    );
    assert!(
        !panel.contains("sdk-docs") && !panel.contains("notes"),
        "{frame}"
    );
}

/// The picked line of EVENTS, as it reads.
fn picked_event(frame: &str) -> String {
    let panel = frame.split_once("EVENTS").unwrap().1;
    let line = panel.lines().find(|l| l.contains('›')).unwrap_or_default();
    line.split_whitespace()
        .filter(|part| !matches!(*part, "│" | "│›" | "›"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn an_event_leads_to_its_session_while_the_table_has_it() {
    use KeyCode::*;
    let s = demo();
    let mut state = UiState::new();
    select(&mut state, &s, "notes");
    let before = state.selected_id.clone();
    let id = |name| Some(s.agents.iter().find(|a| a.name == name).unwrap().id.clone());
    key(&mut state, &s, Char('E'));
    let list = text(&render(&s, &mut state, 100, 24));
    assert!(list.contains("↑↓  pick"), "{list}");
    assert_eq!(picked_event(&list), "");
    // The newest one is of a subagent. Nothing is selected before Enter.
    key(&mut state, &s, Down);
    let page = text(&render(&s, &mut state, 100, 24));
    assert!(picked_event(&page).ends_with("Review the cache eviction started"));
    assert!(page.contains("Enter  agent"), "{page}");
    assert_eq!(state.selected_id, before);
    // The table above shows the session of the picked event.
    for _ in 0..6 {
        key(&mut state, &s, Down);
    }
    let page = text(&render(&s, &mut state, 100, 24));
    assert!(picked_event(&page).ends_with("sdk-docs-6f waiting"));
    let marked = page.lines().filter(|l| l.contains('›'));
    assert_eq!(marked.filter(|l| l.contains("sdk-docs-6f")).count(), 2);
    // A session that ended leads nowhere.
    key(&mut state, &s, Down);
    let page = text(&render(&s, &mut state, 100, 24));
    assert!(picked_event(&page).ends_with("Lint the workspace ended"));
    assert!(!page.contains("Enter"), "{page}");
    key(&mut state, &s, Enter);
    assert_eq!((state.panel, &state.selected_id), (Panel::Events, &before));
    // Nor does one that the filter leaves out.
    key(&mut state, &s, Up);
    state.filter = "ttam-ui".into();
    assert!(!text(&render(&s, &mut state, 100, 24)).contains("Enter"));
    key(&mut state, &s, Enter);
    assert_eq!(state.panel, Panel::Events);
    state.filter.clear();
    key(&mut state, &s, Enter);
    assert_eq!(state.panel, Panel::None);
    assert_eq!(state.selected_id, id("sdk-docs-6f"));
}

#[test]
fn events_of_one_pass_lead_to_their_own_sessions() {
    use KeyCode::*;
    let mut s = waiting_events(&[("One", Provider::Claude), ("Two", Provider::Claude)]);
    for i in 0..2 {
        s.events[i].row_id = Some(s.agents[i].id.clone());
    }
    let mut state = UiState::new();
    for code in [Char('E'), Down, Down, Enter] {
        key(&mut state, &s, code);
    }
    assert_eq!(state.selected_id.as_ref(), Some(&s.agents[1].id));
}

#[test]
fn an_old_end_leads_to_a_session_that_is_back_in_its_row() {
    use KeyCode::*;
    let mut s = waiting_events(&[("Back", Provider::Claude)]);
    let id = Some(s.agents[0].id.clone());
    s.events[0].kind = EventKind::Ended;
    s.events[0].row_id = id.clone();
    let mut state = UiState::new();
    for code in [Char('E'), Down, Enter] {
        key(&mut state, &s, code);
    }
    assert_eq!((state.panel, state.selected_id), (Panel::None, id));
}

#[test]
fn a_picked_event_stays_picked_as_others_come_in() {
    use KeyCode::*;
    let mut s = waiting_events(&[("Same", Provider::Claude), ("Same", Provider::Claude)]);
    s.events[1].at_ms -= 1_000;
    for event in &mut s.events {
        event.row_id = Some(s.agents[0].id.clone());
    }
    let mut state = UiState::new();
    for code in [Char('E'), Down, Down] {
        key(&mut state, &s, code);
    }
    let place = |s: &Snapshot, state: &mut UiState| {
        let frame = text(&render(s, state, 100, 30));
        let panel = frame.split_once("EVENTS").unwrap().1.to_owned();
        panel.lines().position(|l| l.contains('›'))
    };
    assert_eq!(place(&s, &mut state), Some(2));
    let mut newer = s.events[0].clone();
    newer.at_ms += 30_000;
    s.events.insert(0, newer);
    assert_eq!(place(&s, &mut state), Some(3));
    // Once it has left the list it leads nowhere, whether or not that was drawn.
    let before = state.selected_id.clone();
    key(&mut state, &s, Tab);
    s.events.pop();
    for code in [BackTab, Enter] {
        key(&mut state, &s, code);
    }
    assert_eq!(place(&s, &mut state), None);
    key(&mut state, &s, Enter);
    assert_eq!((state.panel, &state.selected_id), (Panel::Events, &before));

    // The demo dates every event anew at the same age.
    let s = demo();
    let mut state = UiState::new();
    state.demo = true;
    for code in [Char('E'), Down, Down] {
        key(&mut state, &s, code);
    }
    for s in [&s, &ttam_core::demo::next_at(&s, NOW + 2_500)] {
        let frame = text(&render(s, &mut state, 100, 30));
        assert!(picked_event(&frame).ends_with("scan fixtures started"));
    }
}

#[test]
fn event_paging_uses_the_visible_rows_including_before_the_first_draw() {
    use KeyCode::*;
    let mut s = overflow_at(NOW, 30);
    let event = waiting_events(&[("one", Provider::Claude)])
        .events
        .remove(0);
    s.events = (0..30)
        .map(|i| {
            let mut event = event.clone();
            event.at_ms = NOW - (i as u64 + 1) * 60_000;
            event.row_id = Some(s.agents[i].id.clone());
            event
        })
        .collect();
    for (w, h, rows) in [(20, 5, 2), (40, 10, 6), (100, 24, 9)] {
        for (step, index) in [(Down, 0), (Up, rows - 1), (PageDown, rows - 1), (End, 29)] {
            for draw in [false, true] {
                let mut state = UiState::new();
                render(&s, &mut state, w, h);
                for code in [Char('E'), step, Enter] {
                    key(&mut state, &s, code);
                    if draw {
                        render(&s, &mut state, w, h);
                    }
                }
                assert_eq!(
                    state.selected_id.as_ref(),
                    Some(&s.agents[index].id),
                    "{w}×{h} {step:?} draw={draw}"
                );
            }
        }
    }
}

#[test]
fn events_and_pauses_keep_their_own_places_until_closed() {
    let s = demo();
    let mut state = UiState::new();
    let mut act = |code| {
        key(&mut state, &s, code);
        text(&render(&s, &mut state, 20, 5))
    };
    let start = act(KeyCode::Char('E'));
    let end = act(KeyCode::End);
    let first = act(KeyCode::Tab);
    let last = act(KeyCode::End);
    assert!(first.contains("1/6") && first.contains("notes"), "{first}");
    assert!(last.contains("6/6") && last.contains("ttam-ui"), "{last}");
    assert_ne!(start, end);
    assert_eq!(act(KeyCode::Tab), end);
    assert_eq!(act(KeyCode::BackTab), last);
    act(KeyCode::Esc);
    assert_eq!(act(KeyCode::Char('E')), start);
    assert_eq!(act(KeyCode::Tab), first);
}

#[test]
fn filtered_pauses_keep_the_scope_beside_tab_and_the_page() {
    let s = demo();
    let mut state = UiState::new();
    for ch in "/ttam-ui".chars() {
        key(&mut state, &s, KeyCode::Char(ch));
    }
    key(&mut state, &s, KeyCode::Enter);
    key(&mut state, &s, KeyCode::Char('E'));
    key(&mut state, &s, KeyCode::Tab);
    for (width, height) in [(32, 8), (20, 5), (60, 12)] {
        let frame = text(&render(&s, &mut state, width, height));
        let title = frame.lines().find(|l| l.contains("PAUSES")).expect(&frame);
        assert!(
            title.contains("filtered") || title.contains(" /"),
            "{title}"
        );
        assert!(frame.contains("Tab"), "{frame}");
        if width == 20 {
            assert!(title.contains("1/2"), "{title}");
        }
    }
    for width in 26..=34 {
        let frame = text(&render(&s, &mut state, width, 5));
        let title = frame.lines().find(|l| l.contains("PAUSES")).expect(&frame);
        assert!(
            title.contains(" /ttam-ui") && title.contains(" Tab"),
            "{title}"
        );
    }
    key(&mut state, &s, KeyCode::Tab);
    let all = text(&render(&s, &mut state, 32, 8));
    let title = all.lines().find(|l| l.contains("EVENTS")).expect(&all);
    assert!(
        !title.contains("filtered") && !title.contains(" /"),
        "{title}"
    );
}

#[test]
fn filtered_pauses_keep_tab_at_the_last_row_of_a_long_list() {
    let mut s = ttam_core::demo::overflow_at(NOW, 20);
    for agent in &mut s.agents {
        agent.activity = Activity::Working;
        agent.timeline = (0..100)
            .map(|n| {
                ttam_core::model::Stretch::new(
                    if n % 2 == 0 {
                        Activity::Waiting
                    } else {
                        Activity::Working
                    },
                    NOW - (99 - n) * 500,
                )
            })
            .collect();
    }
    let mut state = UiState::new();
    state.filter = "session".into();
    for code in [KeyCode::Char('E'), KeyCode::Tab, KeyCode::End] {
        key(&mut state, &s, code);
    }
    let frame = text(&render(&s, &mut state, 20, 5));
    for label in ["PAUSES", "MATCHES", "Tab", "1000/1000"] {
        assert!(frame.contains(label), "{frame}");
    }
}

#[test]
fn pauses_keep_the_tally_as_the_title_grows() {
    let mut s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('E'));
    key(&mut state, &s, KeyCode::Tab);
    for width in [50, 60, 100] {
        let frame = text(&render(&s, &mut state, width, 12));
        assert!(
            frame.contains("4 waits, 1 failed period, 1 stop"),
            "{frame}"
        );
    }
    s.agents.retain(|a| a.activity != Activity::Failed);
    for width in [31, 37, 38, 40, 42, 60, 100] {
        let frame = text(&render(&s, &mut state, width, 12));
        assert!(frame.contains("4 waits, 1 stop"), "{frame}");
    }
    state.filter = "notes".into();
    let one = text(&render(&s, &mut state, 100, 24));
    let title = one
        .lines()
        .find(|line| line.contains("PAUSES"))
        .expect(&one);
    assert!(title.contains("1 stop") && !title.contains("wait"), "{one}");
    assert!(!one.contains("any session waiting"), "{one}");
}

#[test]
fn events_keep_both_shortcuts_when_the_whole_list_fits() {
    for (count, height) in [(0, 12), (1, 12), (3, 12), (8, 24), (23, 41)] {
        let mut s = demo();
        s.events.truncate(count);
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('E'));
        for width in [24, 26, 27, 28, 32, 35, 36, 37, 40, 60] {
            let frame = text(&render(&s, &mut state, width, height));
            assert!(
                frame.contains("Tab pauses") && frame.contains("E closes"),
                "{frame}"
            );
            if width == 60 {
                assert_eq!(frame.contains("newest first"), count > 1, "{frame}");
            }
        }
    }
}

#[test]
fn events_keep_the_switch_clear_of_counts_and_page_ranges() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('E'));
    for width in 37..=41 {
        let frame = text(&render(&s, &mut state, width, 12));
        let title = frame.lines().find(|l| l.contains("EVENTS")).expect(&frame);
        assert!(title.contains("E closes"), "{frame}");
    }
    for width in [30, 40, 60] {
        for position in [KeyCode::Home, KeyCode::PageDown, KeyCode::End] {
            key(&mut state, &s, position);
            let frame = text(&render(&s, &mut state, width, 8));
            assert!(frame.contains("23 newest first"), "{frame}");
            assert!(
                frame.contains("Tab pauses") && frame.contains("of 23"),
                "{frame}"
            );
            if width >= 40 {
                assert!(frame.contains("E closes"), "{frame}");
            }
        }
    }
    render(&s, &mut state, 42, 5);
    key(&mut state, &s, KeyCode::End);
    let short = text(&render(&s, &mut state, 42, 5));
    let title = short
        .lines()
        .find(|line| line.contains("EVENTS"))
        .expect(&short);
    for label in ["EVENTS 23", "Tab pauses", "E closes", "23/23"] {
        assert!(title.contains(label), "{short}");
    }
}

#[test]
fn filtered_pauses_include_the_matching_child_without_its_context_parent() {
    use ttam_core::model::Stretch;
    let mut s = demo();
    let parent = s.agents[0].id.clone();
    let child = s
        .agents
        .iter_mut()
        .find(|a| a.parent_id.as_ref() == Some(&parent))
        .unwrap();
    child.name = "only-child".into();
    let child_id = child.id.clone();
    child.activity = Activity::Working;
    child.timeline = vec![
        Stretch::new(Activity::Waiting, NOW - 180_000),
        Stretch::new(Activity::Working, NOW - 60_000),
    ];
    let mut state = UiState::new();
    state.filter = "only-child".into();
    key(&mut state, &s, KeyCode::Down);
    let selected = state.selected_id.clone().unwrap();
    key(&mut state, &s, KeyCode::Char('E'));
    key(&mut state, &s, KeyCode::Tab);
    let frame = text(&render(&s, &mut state, 100, 24));
    let (_, panel) = frame.split_once("PAUSES").expect(&frame);
    assert!(panel.contains("1 wait") && !panel.contains("0 stops") && panel.contains("2m"));
    assert!(panel.contains("↳ only-child") && !panel.contains("ttam-ui"));
    assert!(
        panel.contains("any session waiting 2m · two or more at once 0s"),
        "{panel}"
    );
    key(&mut state, &s, KeyCode::Enter);
    assert_eq!(state.panel, Panel::Pauses);
    key(&mut state, &s, KeyCode::Esc);
    assert_eq!(state.panel, Panel::None);
    assert_eq!(state.filter, "only-child");
    assert_eq!(state.selected_id, Some(selected));
    state.select(None);
    for code in [KeyCode::Char('W'), KeyCode::Char('j'), KeyCode::Enter] {
        key(&mut state, &s, code);
    }
    assert_eq!(state.filter, "only-child");
    assert_eq!(state.selected_id, Some(child_id));
}

#[test]
fn paging_keeps_one_line_of_context_in_short_panels() {
    let s = demo();
    for open in [
        KeyCode::Char('?'),
        KeyCode::Char('U'),
        KeyCode::Char('C'),
        KeyCode::Enter,
    ] {
        let mut state = UiState::new();
        select(&mut state, &s, "API documentation");
        key(&mut state, &s, open);
        let top = text(&render(&s, &mut state, 80, 8));
        assert!(top.contains("1–4 of "), "{open:?}\n{top}");
        key(&mut state, &s, KeyCode::PageDown);
        let next = text(&render(&s, &mut state, 80, 8));
        assert!(next.contains("4–7 of "), "{open:?}\n{next}");
        key(&mut state, &s, KeyCode::PageUp);
        assert_eq!(text(&render(&s, &mut state, 80, 8)), top, "{open:?}");
    }
}

#[test]
fn paging_before_the_first_frame_uses_the_opening_height() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    key(&mut state, &s, KeyCode::PageDown);
    let usage = text(&render(&s, &mut state, 80, 10));
    assert!(usage.contains("6–11 of "), "{usage}");
}

#[test]
fn paging_help_leaves_a_panel_at_the_same_position() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    key(&mut state, &s, KeyCode::PageDown);
    let usage = text(&render(&s, &mut state, 80, 10));
    assert!(usage.contains("6–11 of "), "{usage}");
    key(&mut state, &s, KeyCode::Char('?'));
    render(&s, &mut state, 80, 10);
    key(&mut state, &s, KeyCode::PageDown);
    render(&s, &mut state, 80, 10);
    key(&mut state, &s, KeyCode::Esc);
    assert_eq!(text(&render(&s, &mut state, 80, 10)), usage);
    key(&mut state, &s, KeyCode::PageDown);
    let next = text(&render(&s, &mut state, 80, 10));
    assert!(next.contains("11–16 of "), "{next}");
}

#[test]
fn paging_through_a_resize_keeps_the_edge_line_visible() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('?'));
    render(&s, &mut state, 80, 10);
    key(&mut state, &s, KeyCode::PageDown);
    let help = text(&render(&s, &mut state, 80, 20));
    assert!(help.contains("6–21 of "), "{help}");
    key(&mut state, &s, KeyCode::PageDown);
    let help = text(&render(&s, &mut state, 80, 20));
    assert!(help.contains("21–36 of "), "{help}");
    key(&mut state, &s, KeyCode::PageUp);
    let help = text(&render(&s, &mut state, 80, 10));
    assert!(help.contains("16–21 of "), "{help}");
}

#[test]
fn paging_after_help_uses_the_last_range_the_reader_saw() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    let usage = text(&render(&s, &mut state, 80, 14));
    assert!(usage.contains("1–10 of "), "{usage}");
    key(&mut state, &s, KeyCode::Char('?'));
    let help = text(&render(&s, &mut state, 80, 20));
    assert!(help.contains("HELP"), "{help}");
    key(&mut state, &s, KeyCode::Esc);
    key(&mut state, &s, KeyCode::PageDown);
    let next = text(&render(&s, &mut state, 80, 20));
    assert!(next.contains("10–25 of "), "{next}");
}

#[test]
fn paging_without_a_border_shows_the_range_next_to_the_title() {
    let s = demo();
    for (code, title) in [
        ('U', "USAGE"),
        ('C', "COVERAGE"),
        ('E', "EVENTS"),
        ('?', "HELP"),
    ] {
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char(code));
        let top = text(&render(&s, &mut state, 20, 5));
        assert!(top.contains(title) && top.contains("1–2/"), "{top}");
        key(&mut state, &s, KeyCode::PageDown);
        let next = text(&render(&s, &mut state, 20, 5));
        assert!(next.contains(title) && next.contains("2–3/"), "{next}");
    }
}

#[test]
fn paging_keeps_the_session_name_when_the_range_gains_a_digit() {
    let s = demo();
    for (w, name) in [(40, "Debug Bluetooth pairing"), (34, "API documentation")] {
        let mut state = UiState::new();
        select(&mut state, &s, name);
        key(&mut state, &s, KeyCode::Enter);
        let title = |state: &mut UiState| lines(&render(&s, state, w, 6))[1].clone();
        let first = title(&mut state);
        assert!(first.contains(name) && first.contains("1–3/"), "{first}");
        for _ in 0..4 {
            key(&mut state, &s, KeyCode::PageDown);
            let caption = title(&mut state);
            assert!(caption.contains(name), "{caption}");
        }
        let later = title(&mut state);
        assert!(later.contains("11/"), "{later}");
        key(&mut state, &s, KeyCode::End);
        let last = title(&mut state);
        assert!(last.contains(name) && last.contains('/'), "{last}");
        key(&mut state, &s, KeyCode::Home);
        assert_eq!(title(&mut state), first);
    }
}

#[test]
fn paging_narrow_details_keeps_a_name_and_a_position() {
    let mut s = demo();
    for (name, prefix) in [
        ("Debug Bluetooth pairing", "Deb"),
        ("東京で会議を開く", "東"),
    ] {
        s.agents[0].name = name.into();
        let mut state = UiState::new();
        select(&mut state, &s, name);
        key(&mut state, &s, KeyCode::Enter);
        for (code, position) in [
            (KeyCode::Home, "2/"),
            (KeyCode::PageDown, "3/"),
            (KeyCode::End, "/"),
        ] {
            key(&mut state, &s, code);
            let heading = &lines(&render(&s, &mut state, 20, 5))[1];
            assert!(
                heading.contains("DETAILS")
                    && heading.contains(prefix)
                    && heading.contains('…')
                    && heading.contains(position),
                "{heading}"
            );
        }
    }
}

#[test]
fn paging_back_from_end_keeps_fast_keys_in_order() {
    let mut s = demo();
    s.events.truncate(9);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('E'));
    render(&s, &mut state, 80, 8);
    key(&mut state, &s, KeyCode::End);
    key(&mut state, &s, KeyCode::PageUp);
    let t = text(&render(&s, &mut state, 80, 8));
    assert!(t.contains("3–6 of 9"), "{t}");
}

#[test]
fn help_scrolls_to_every_line_and_any_other_key_closes() {
    let s = demo();
    for (w, h) in [(100, 24), (60, 20)] {
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('?'));
        let top = text(&render(&s, &mut state, w, h));
        assert!(top.contains("HELP") && top.contains("KEYS"), "{top}");
        key(&mut state, &s, KeyCode::End);
        let bottom = text(&render(&s, &mut state, w, h));
        let card = bottom.lines().filter(|line| line.contains('│'));
        let words: Vec<_> = card
            .flat_map(|line| line.split_whitespace())
            .filter(|word| *word != "│")
            .collect();
        assert!(
            words.join(" ").ends_with(
                "version 0.9.0 · build 0123456789ab core 0.9.0 · schema_version 9 · query_version 9"
            ),
            "{w}x{h}\n{bottom}"
        );
        let (end, total) = bottom
            .lines()
            .find_map(|line| {
                let (_, rest) = line.split_once('–')?;
                let (end, rest) = rest.split_once(" of ")?;
                Some((end, rest.split_whitespace().next()?))
            })
            .unwrap_or_else(|| panic!("no scroll range\n{bottom}"));
        assert_eq!(end, total, "{w}x{h}\n{bottom}");
        assert_eq!(
            key(&mut state, &s, KeyCode::Char('x')),
            InputResult::Changed
        );
        assert!(!state.help);
        key(&mut state, &s, KeyCode::Char('?'));
        assert_eq!(key(&mut state, &s, KeyCode::Char('q')), InputResult::Quit);
    }
}
