use super::*;

#[test]
fn resize_script_keeps_the_selection_visible_and_highlighted() {
    let s = demo();
    let mut state = UiState::new();
    select(&mut state, &s, "Garden planner");
    for (w, h) in [
        (200, 50),
        (120, 30),
        (60, 20),
        (100, 12),
        (24, 8),
        (20, 5),
        (160, 40),
    ] {
        let buf = render(&s, &mut state, w, h);
        let row =
            selected_line(&buf).unwrap_or_else(|| panic!("{w}x{h}: no highlight\n{}", text(&buf)));
        assert!(row.contains("Garden"), "{w}x{h}: highlight on {row}");
        assert!(
            state.offset <= View::build(&s, "", NOW).rows.len(),
            "{w}x{h}: offset"
        );
        // One line holds the row; above it the group line stays.
        if h > 5 {
            let t = text(&buf);
            assert!(t.contains("CODEX · codex-p"), "{w}x{h}: group header\n{t}");
        }
    }
}

/// Once for all the calls since the last snapshot, and none for those that
/// came while it was off.
#[test]
fn the_bell_rings_when_a_session_calls() {
    let mut state = UiState::new();
    for (bell, calls, rings) in [
        (true, 0, 0),
        (true, 1, 1),
        (true, 1, 0),
        (true, 4, 1),
        (false, 5, 0),
        (true, 5, 0),
        (true, 6, 1),
    ] {
        state.bell = bell;
        let mut now = Snapshot::empty();
        now.calls = calls;
        let mut terminal = Vec::new();
        state.ring(&now, &mut terminal).unwrap();
        assert_eq!(terminal, vec![7; rings], "{bell} {calls}");
    }
}

/// `w` goes down the sessions that wait and round again, within the
/// filter, and where none waits down those that failed.
#[test]
fn w_goes_to_the_next_session_that_waits_or_else_failed() {
    let mut s = demo();
    let last = s.agents.iter_mut().find(|a| a.name == "Garden planner");
    last.unwrap().activity = Activity::Waiting;
    let mut state = UiState::new();
    let go = |state: &mut UiState| {
        key(state, &s, KeyCode::Char('w'));
        let line = selected_line(&render(&s, state, 100, 12)).unwrap_or_default();
        assert!(line.contains("◆ "), "{line}");
        line
    };
    for name in ["sdk-docs-6f", "dev-72", "Garden planner", "sdk-docs-6f"] {
        let line = go(&mut state);
        assert!(line.contains(name), "{line}");
    }
    // From a row between two of them.
    select(&mut state, &s, "Release checklist");
    assert!(go(&mut state).contains("Garden planner"));
    state.filter = "sdk".into();
    assert!(go(&mut state).contains("sdk-docs-6f"));
    assert!(go(&mut state).contains("sdk-docs-6f"));

    for agent in &mut s.agents {
        if agent.activity == Activity::Waiting || agent.name == "Release checklist" {
            agent.activity = Activity::Failed;
        }
    }
    let mut state = UiState::new();
    for name in [
        "sdk-docs-6f",
        "dev-72",
        "Release checklist",
        "Garden planner",
    ] {
        key(&mut state, &s, KeyCode::Char('w'));
        let frame = lines(&render(&s, &mut state, 100, 12));
        assert!(frame[11].contains(" w failed "), "{}", frame[11]);
        let selected = frame.iter().find(|line| line.contains('›'));
        assert!(
            selected.is_some_and(|line| line.contains(name)),
            "{frame:#?}"
        );
    }
}

/// While a session waits the footer names `w` in an ordinary window too:
/// the keys for panes and panels go first.
#[test]
fn the_footer_names_w_while_a_session_waits() {
    let s = demo();
    for (w, h, keys) in [
        (68, 20, "/ filter E events ? help"),
        (80, 24, "/ filter E events s settings ? help"),
        (80, 12, "/ filter E events s settings ? help"),
        (
            100,
            24,
            "/ filter p e r h c panes E events s settings ? help",
        ),
        (
            120,
            30,
            "/ filter p e r h c panes E events s settings ? help",
        ),
    ] {
        let footer = lines(&render(&s, &mut UiState::new(), w, h)).pop().unwrap();
        let words: Vec<&str> = footer.split_whitespace().collect();
        let expected = format!("q quit ↑↓ select w waiting {keys} C 2 gaps");
        assert_eq!(words.join(" "), expected, "{w}x{h}");
    }
}

/// No key goes for a `w` that is not there, and none goes again in a
/// wider window.
#[test]
fn w_takes_no_key_off_the_footer_without_showing() {
    let (mut waits, mut none) = (demo(), demo_without_calls());
    for gaps in [0, 1, 2, 10] {
        for s in [&mut waits, &mut none] {
            s.diagnostics = vec![Diagnostic::warning("codex", "A gap."); gaps];
        }
        for (chosen, h) in [(false, 12), (false, 24), (true, 24)] {
            let footer = |s: &Snapshot, w| {
                let mut state = UiState::new();
                if chosen {
                    select(&mut state, s, "Garden planner");
                }
                lines(&render(s, &mut state, w, h)).pop().unwrap()
            };
            let mut shown: Vec<&str> = Vec::new();
            for w in 20..=240 {
                let line = footer(&waits, w);
                if !line.contains("waiting") {
                    assert_eq!(line, footer(&none, w), "{gaps} gaps, {w}x{h}");
                }
                let labels = [
                    "select", "waiting", "filter", "clear", "open", "kill", "panes", "events",
                    "usage", "settings",
                ];
                let now: Vec<_> = labels.into_iter().filter(|l| line.contains(l)).collect();
                let gone = shown.iter().find(|label| !now.contains(label));
                assert_eq!(gone, None, "{gaps} gaps, {w}x{h}: {line}");
                shown = now;
            }
            assert!(shown.contains(&"waiting"));
        }
    }
}

/// Where no session waits, `w` says so in what room there is, for as long
/// as that is so and nothing else takes its place.
#[test]
fn w_says_that_none_waits_only_while_none_does() {
    let mut s = demo();
    // A parent that a filter keeps only for its child is no match.
    let parent = s.agents.iter_mut().find(|a| a.name == "API documentation");
    parent.unwrap().activity = Activity::Waiting;
    let mut state = UiState::new();
    let footer = |state: &mut UiState, s: &Snapshot, width| {
        let last = lines(&render(s, state, width, 12)).pop().unwrap();
        last.trim_end().to_owned()
    };
    state.filter = "Map endpoints".into();
    for (width, says) in [
        (100, "no match is shown waiting or failed"),
        (40, "  no match waiting"),
        (20, "  ◆0"),
    ] {
        key(&mut state, &s, KeyCode::Char('w'));
        let line = footer(&mut state, &s, width);
        assert!(line.ends_with(says), "{line}");
        assert_eq!(state.selected_id, None);
    }
    // Without the filter two wait, and `w` goes to one.
    key(&mut state, &s, KeyCode::Esc);
    assert!(!footer(&mut state, &s, 200).contains("shown waiting"));
    key(&mut state, &s, KeyCode::Char('w'));
    assert!(state.selected_id.is_some());
    assert!(!footer(&mut state, &s, 200).contains("shown waiting"));

    let waits = s.clone();
    for agent in &mut s.agents {
        agent.activity = Activity::Idle;
    }
    key(&mut state, &s, KeyCode::Char('w'));
    let line = footer(&mut state, &s, 100);
    assert!(
        line.ends_with("no session is shown waiting or failed"),
        "{line}"
    );
    // The next pass finds one.
    assert!(!footer(&mut state, &waits, 200).contains("shown waiting"));
    // What another key answers stays when `w` finds one.
    key(&mut state, &s, KeyCode::Char('u'));
    key(&mut state, &waits, KeyCode::Char('w'));
    assert!(footer(&mut state, &waits, 200).contains("live usage is off"));

    // It goes with the dashboard and gives way to another answer.
    for (press, after) in [
        ('E', Some(KeyCode::Esc)),
        ('?', Some(KeyCode::Esc)),
        ('s', Some(KeyCode::Esc)),
        ('/', Some(KeyCode::Enter)),
        ('u', None),
        ('h', None),
    ] {
        key(&mut state, &s, KeyCode::Char('w'));
        assert!(footer(&mut state, &s, 100).contains("shown waiting"));
        key(&mut state, &s, KeyCode::Char(press));
        assert!(!footer(&mut state, &s, 100).contains("waiting"), "{press}");
        if let Some(close) = after {
            key(&mut state, &s, close);
        }
        state.usage_hint = None;
        state.pane_hint = None;
        assert!(!footer(&mut state, &s, 100).contains("waiting"), "{press}");
    }
    // An earlier key that no frame was drawn for yet has no say either:
    // the first selection and a pane turned on, where neither fits.
    for earlier in [KeyCode::Down, KeyCode::Char('c')] {
        for (width, height) in [(100, 24), (100, 12)] {
            let mut state = UiState::new();
            key(&mut state, &s, earlier);
            key(&mut state, &s, KeyCode::Char('w'));
            let footer = lines(&render(&s, &mut state, width, height)).pop().unwrap();
            assert!(footer.contains("shown waiting"), "{earlier:?}: {footer}");
        }
    }
    // The outcome of a process action stays.
    state.message = Some(("synthetic outcome".into(), NOW + 1_000, Role::Yellow));
    key(&mut state, &s, KeyCode::Char('w'));
    let line = footer(&mut state, &s, 100);
    assert!(line.ends_with("synthetic outcome"), "{line}");
    // And the answer does not come late, once the outcome is gone.
    state.message = None;
    assert!(!footer(&mut state, &s, 100).contains("waiting"));
}

/// Between two seconds only the spinners move, so turning them gives the
/// frame that drawing it all again would, also where a dialog or the help
/// covers rows. A whole draw then finds them turned: one that comes a full
/// turn after the last has each spinner as ratatui remembers it.
#[test]
fn turned_spinners_give_the_frame_of_a_whole_draw() {
    use ratatui::backend::TestBackend;
    let s = demo();
    let ctx = ctx(Palette::Dark, false);
    for (w, h) in [(160, 40), (60, 32), (40, 16), (24, 6)] {
        let mut uncovered = 0;
        for open in ["", "row", "kill", "help"] {
            let mut state = kill_state(&s, "ttam-ui");
            match open {
                "" => state = UiState::new(),
                "kill" => {
                    key(&mut state, &s, KeyCode::Char('x'));
                    assert!(state.kill.is_some());
                }
                "help" => state.help = true,
                _ => {}
            }
            state.shown.plan = false;
            state.shown.resources = false;
            state.shown.events = false;
            state.timeline = Some(false);
            let (first, later) = (NOW + 500, NOW + 800);
            let again = first + SPINNER.len() as u64 * 100;
            let mut screen = Terminal::new(TestBackend::new(w, h)).unwrap();
            draw_whole(&mut screen, &s, &mut state, &ctx, first).unwrap();
            turn(screen.backend_mut(), &mut state.spinners, later).unwrap();
            let turned = state.spinners.len();
            let whole = render_with(&s, &mut state, &ctx, w, h, later);
            assert_eq!(screen.backend().buffer(), &whole, "{w}x{h} {open}");
            draw_whole(&mut screen, &s, &mut state, &ctx, again).unwrap();
            let whole = render_with(&s, &mut state, &ctx, w, h, again);
            assert_eq!(screen.backend().buffer(), &whole, "{w}x{h} {open}, again");
            match (w, open) {
                (160, "" | "row") => assert_eq!(turned, 7),
                (60, "row") => uncovered = turned,
                (60, "kill") => assert!(
                    (1..uncovered).contains(&turned),
                    "turned {turned}/{uncovered}"
                ),
                (_, "help") => assert_eq!(turned, 0, "{w}x{h} {open}"),
                _ => {}
            }
        }
    }
}

#[test]
fn scrolling_script_on_thirty_sessions() {
    let s = overflow_at(NOW, 30);
    let mut state = UiState::new();
    render(&s, &mut state, 100, 24);
    key(&mut state, &s, KeyCode::Down);
    assert_eq!(
        state.selected_id.as_deref(),
        Some("claude-overflow-00"),
        "↓ selects the first visible row"
    );
    key(&mut state, &s, KeyCode::End);
    let t = text(&render(&s, &mut state, 100, 24));
    assert!(t.contains("session-29") && t.contains("of 31 ↑"), "{t}");
    assert!(t.contains("▍CLAUDE CODE"), "sticky group header\n{t}");
    key(&mut state, &s, KeyCode::Home);
    let t = text(&render(&s, &mut state, 100, 24));
    assert!(
        t.contains("session-00") && t.contains("1–") && t.contains("↓"),
        "{t}"
    );
    let before = View::build(&s, "", NOW)
        .selected_row(state.selected_id.as_ref())
        .unwrap();
    key(&mut state, &s, KeyCode::PageDown);
    let after = View::build(&s, "", NOW)
        .selected_row(state.selected_id.as_ref())
        .unwrap();
    assert_eq!(after - before, state.viewport - 1, "PgDn moves one page");
    let t = text(&render(&s, &mut state, 100, 24));
    assert!(
        selected_line(&render(&s, &mut state, 100, 24)).is_some(),
        "{t}"
    );
}
