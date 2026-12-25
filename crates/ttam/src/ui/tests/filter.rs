use super::*;

#[test]
fn paging_a_filtered_tree_shows_every_matching_child_in_both_directions() {
    let s = matching_children();
    for (width, height) in [(40, 12), (60, 18), (100, 24)] {
        for (start, page, last) in [
            (KeyCode::Home, KeyCode::PageDown, 23),
            (KeyCode::End, KeyCode::PageUp, 1),
        ] {
            let mut state = UiState::new();
            state.filter = "hit-".into();
            state.searching = start == KeyCode::End;
            let mut unseen: Vec<_> = (0..12).map(|i| format!("hit-{i:02}")).collect();
            key(&mut state, &s, start);
            for _ in 0..12 {
                let frame = render(&s, &mut state, width, height);
                let visible = text(&frame);
                assert!(
                    selected_line(&frame).is_some_and(|l| l.contains("hit-")),
                    "{visible}"
                );
                unseen.retain(|label| !visible.contains(label.as_str()));
                if state.selected_id.as_ref() == Some(&s.agents[last].id) {
                    break;
                }
                key(&mut state, &s, page);
            }
            assert!(
                unseen.is_empty(),
                "{page:?} at {width}x{height} skipped {unseen:?}"
            );
            assert_eq!(state.selected_id.as_ref(), Some(&s.agents[last].id));
        }
    }
}

#[test]
fn a_kept_filter_uses_the_short_prefix_to_fit_its_parent_count_and_hint() {
    let s = demo();
    let mut state = UiState::new();
    state.filter = "Map endpoints".into();
    let narrow = text(&render(&s, &mut state, 40, 12));
    assert!(
        narrow.contains("\"Map endpoints\" · 1/17 + 1 parent"),
        "{narrow}"
    );
    let wider = text(&render(&s, &mut state, 60, 18));
    assert!(wider.contains("1 of 17 + 1 parent · Esc clears"), "{wider}");
}

#[test]
fn clearing_the_selection_also_clears_the_details_hint() {
    let s = demo();
    let mut state = UiState::new();
    for cancelled_by_filter in [false, true] {
        key(&mut state, &s, KeyCode::Down);
        assert!(text(&render(&s, &mut state, 100, 24)).contains("DETAILS does not fit"));
        if cancelled_by_filter {
            for c in "/Map endpoints".chars() {
                key(&mut state, &s, KeyCode::Char(c));
            }
            key(&mut state, &s, KeyCode::Enter);
        } else {
            key(&mut state, &s, KeyCode::Esc);
        }
        let t = text(&render(&s, &mut state, 100, 24));
        assert!(
            state.selected_id.is_none() && !t.contains("DETAILS does not fit"),
            "{t}"
        );
    }
}

#[test]
fn filter_words_match_one_agent_across_visible_and_recorded_labels() {
    let s = demo();
    let hits = |filter: &str| {
        let mut state = UiState::new();
        state.filter = filter.into();
        session_rows(&render(&s, &mut state, 150, 42)).join("\n")
    };
    let found = hits("   t3  CODE   working  api  edit ");
    assert!(
        found.contains("API documentation") && !found.contains("Map endpoints"),
        "{found}"
    );
    assert_eq!(found, hits("fileChange  T3-code  working api"));
    // Edit belongs to the parent, not the explorer below it.
    assert!(hits("edit endpoints").is_empty());
    assert_eq!(hits("  "), hits(""));
}

#[test]
fn a_child_matches_its_own_surface_even_when_the_table_omits_a_repeated_tag() {
    let mut s = demo();
    for agent in &mut s.agents {
        match agent.id.as_str() {
            "codex-work-api" => agent.surface = Some("terminal".into()),
            "codex-work-api-explorer" => agent.surface = Some("tui".into()),
            _ => {}
        }
    }
    for filter in ["endpoints cli", "endpoints tui"] {
        let mut state = UiState::without_timeline();
        state.filter = filter.into();
        key(&mut state, &s, KeyCode::Home);
        let buf = render(&s, &mut state, 180, 40);
        let child = selected_line(&buf).unwrap();
        assert!(
            child.contains("Map endpoints") && !child.contains("CLI"),
            "{child}"
        );
        let parent = lines(&buf)
            .into_iter()
            .find(|row| row.contains("API documentation"))
            .unwrap();
        assert!(parent.contains("CLI"), "{parent}");
    }
    assert_eq!(View::build(&s, "endpoints terminal", NOW).match_count(), 0);
}

#[test]
fn a_matching_parent_and_child_are_both_selectable() {
    let s = demo();
    let mut state = UiState::without_timeline();
    state.filter = "codex working".into();
    for (code, name) in [
        (KeyCode::Home, "API documentation"),
        (KeyCode::End, "Map endpoints"),
    ] {
        key(&mut state, &s, code);
        let buf = render(&s, &mut state, 160, 36);
        let t = text(&buf);
        assert!(t.contains("2 of 17 · Esc clears"), "{t}");
        assert!(selected_line(&buf).unwrap().contains(name), "{t}");
    }
}

#[test]
fn a_quiet_row_leaves_a_working_filter_between_collections() {
    let mut s = demo();
    let child = s
        .agents
        .iter_mut()
        .find(|a| a.name == "Map endpoints")
        .unwrap();
    child.liveness = Liveness::Reported;
    child.last_activity_ms = Some(NOW);
    let mut state = UiState::new();
    state.filter = "working endpoints".into();
    key(&mut state, &s, KeyCode::Home);
    key(&mut state, &s, KeyCode::Enter);
    assert!(text(&render(&s, &mut state, 100, 24)).contains("Map endpoints"));
    let buf = render_with(
        &s,
        &mut state,
        &ctx(Palette::Dark, false),
        100,
        24,
        NOW + QUIET_AFTER_MS,
    );
    let t = text(&buf);
    assert!(
        state.selected_id.is_none() && t.contains("No sessions match"),
        "{t}"
    );
}

#[test]
fn narrow_filter_titles_keep_the_cursor_and_count() {
    let s = demo();
    let mut state = UiState::new();
    for ch in "/map codex".chars() {
        key(&mut state, &s, KeyCode::Char(ch));
    }
    key(&mut state, &s, KeyCode::Enter);
    let t = text(&render(&s, &mut state, 40, 12));
    assert!(t.contains("\"map codex\" · 1/17 + 1 parent"), "{t}");
    for ch in "/ 画像のないテスト end".chars() {
        key(&mut state, &s, KeyCode::Char(ch));
    }
    let t = text(&render(&s, &mut state, 24, 8));
    assert!(t.contains("end▏ · 0/17") && t.contains("No matches"), "{t}");
}

#[test]
fn enter_leaves_no_filter_of_nothing_that_is_drawn() {
    let s = demo();
    let mut state = UiState::new();
    let without = text(&render(&s, &mut state, 100, 24));
    for ch in "/ \u{200e} \u{202e}".chars() {
        key(&mut state, &s, KeyCode::Char(ch));
    }
    key(&mut state, &s, KeyCode::Enter);
    assert_eq!(text(&render(&s, &mut state, 100, 24)), without);
}

/// Before the next frame too, or Enter twice would open its DETAILS.
#[test]
fn typing_a_filter_lets_go_of_a_session_that_it_leaves_out() {
    let s = demo();
    let mut state = UiState::new();
    select(&mut state, &s, "Garden planner");
    for c in "/gar".chars() {
        key(&mut state, &s, KeyCode::Char(c));
        assert!(state.selected_id.is_some(), "{c}");
    }
    key(&mut state, &s, KeyCode::Char('x'));
    assert_eq!(state.selected_id, None);
}

#[test]
fn backspace_erases_one_displayed_character_at_a_time_in_the_filter() {
    let s = demo();
    let mut state = UiState::new();
    for c in "/map🇳🇱e\u{301}".chars() {
        key(&mut state, &s, KeyCode::Char(c));
    }
    key(&mut state, &s, KeyCode::Backspace);
    assert_eq!(state.filter, "map🇳🇱");

    let keys = KeyContext {
        view: &ctx(Palette::Dark, false),
        refresh: None,
        at_ms: NOW,
    };
    let erase = |kind| KeyEvent::new_with_kind(KeyCode::Backspace, KeyModifiers::NONE, kind);
    let held = erase(KeyEventKind::Repeat);
    state.key(held, &s, &keys);
    assert_eq!(state.filter, "map");
    state.key(erase(KeyEventKind::Release), &s, &keys);
    assert!(text(&render(&s, &mut state, 80, 24)).contains("map▏"));
    for _ in 0..3 {
        state.key(held, &s, &keys);
    }
    assert!(state.filter.is_empty());
    assert_eq!(state.key(held, &s, &keys), InputResult::Ignored);
}

#[test]
fn a_filter_has_at_most_256_characters() {
    let s = demo();
    let mut state = UiState::new();
    for c in std::iter::once('/').chain(std::iter::repeat_n('é', 300)) {
        key(&mut state, &s, KeyCode::Char(c));
    }
    assert_eq!(state.filter.chars().count(), 256);
}

/// The `r` of the settings page resets a setting in the file, and the `x` of
/// the dashboard offers to end a session: Ctrl+R and Ctrl+X do neither. Ctrl-C
/// quits, also as the `C` that Windows reports while Caps Lock is on. Windows
/// reports AltGr as Ctrl and Alt: it types a character as if it were not held,
/// but a letter only where text is typed.
#[test]
fn a_letter_with_ctrl_or_alt_is_no_key_in_any_part() {
    let s = demo();
    let keys = KeyContext {
        view: &ctx(Palette::Dark, false),
        refresh: None,
        at_ms: NOW,
    };
    let (ctrl, alt) = (KeyModifiers::CONTROL, KeyModifiers::ALT);
    for part in [None, Some('/'), Some('s'), Some('?'), Some('U'), Some('E')] {
        let open = |state: &mut UiState| {
            if let Some(part) = part {
                key(state, &s, KeyCode::Char(part));
            }
        };
        let mut state = UiState::new();
        select(&mut state, &s, "Debug Bluetooth pairing");
        open(&mut state);
        let text = part == Some('/');
        for c in ' '..='~' {
            for held in [ctrl, alt, ctrl | alt] {
                let what = format!("{part:?} {held:?} {c}");
                let pressed = KeyEvent::new(KeyCode::Char(c), held);
                if held == ctrl | alt && (text || !c.is_ascii_alphabetic()) {
                    let (mut with, mut without) = (UiState::new(), UiState::new());
                    open(&mut with);
                    open(&mut without);
                    let result = with.key(pressed, &s, &keys);
                    assert_eq!(result, key(&mut without, &s, KeyCode::Char(c)), "{what}");
                    assert!(!text || with.filter == c.to_string(), "{what}");
                } else if held == ctrl && matches!(c, 'c' | 'C') {
                    assert_eq!(state.key(pressed, &s, &keys), InputResult::Quit, "{what}");
                } else {
                    let result = state.key(pressed, &s, &keys);
                    assert_eq!(result, InputResult::Ignored, "{what}");
                }
            }
        }
    }
    // Many terminals copy with it.
    let copy = KeyEvent::new(KeyCode::Char('C'), ctrl | KeyModifiers::SHIFT);
    let result = UiState::new().key(copy, &s, &keys);
    assert_eq!(result, InputResult::Ignored);
}

#[test]
fn an_arrow_with_ctrl_still_moves() {
    let s = demo();
    let keys = KeyContext {
        view: &ctx(Palette::Dark, false),
        refresh: None,
        at_ms: NOW,
    };
    let mut state = UiState::new();
    select(&mut state, &s, "Debug Bluetooth pairing");
    let before = state.selected_id.clone();
    state.key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL),
        &s,
        &keys,
    );
    assert_ne!(state.selected_id, before);
}

#[test]
fn filtering_counts_and_selects_only_matches_while_showing_their_parents() {
    let mut s = demo();
    let mut state = UiState::new();
    select(&mut state, &s, "API documentation");
    for ch in "/Map endpoints".chars() {
        key(&mut state, &s, KeyCode::Char(ch));
    }
    let buf = render(&s, &mut state, 100, 24);
    let t = text(&buf);
    assert!(
        t.contains("1 of 17 + 1 parent") && t.contains("API documentation"),
        "{t}"
    );
    assert!(
        state.selected_id.is_none() && selected_line(&buf).is_none(),
        "{t}"
    );
    for code in [
        KeyCode::Down,
        KeyCode::Enter,
        KeyCode::Home,
        KeyCode::Up,
        KeyCode::End,
    ] {
        key(&mut state, &s, code);
        let buf = render(&s, &mut state, 100, 24);
        assert!(
            state.selected_id.as_deref() == Some("codex-work-api-explorer")
                && selected_line(&buf).unwrap().contains("Map endpoints"),
            "{code:?}\n{}",
            text(&buf)
        );
    }
    let child = s
        .agents
        .iter_mut()
        .find(|a| a.name == "Map endpoints")
        .unwrap();
    child.name = "Renamed".into();
    state.reconcile(&s, NOW);
    let buf = render(&s, &mut state, 100, 24);
    assert!(selected_line(&buf).is_none() && session_rows(&buf).is_empty());
}

#[test]
fn filter_script_keeps_ancestors_and_escape_clears_without_quitting() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('/'));
    for c in "gpt".chars() {
        key(&mut state, &s, KeyCode::Char(c));
    }
    key(&mut state, &s, KeyCode::Enter);
    let t = text(&render(&s, &mut state, 100, 40));
    assert!(t.contains("filter \"gpt\" · 6 of 17"), "{t}");
    assert!(
        t.split_once("STATE")
            .unwrap()
            .1
            .split('╰')
            .next()
            .is_some_and(|table| table.contains("Garden planner") && !table.contains("ttam-ui")),
        "{t}"
    );
    // A child match keeps its parent.
    state.filter = "Map endpoints".into();
    let t = text(&render(&s, &mut state, 100, 40));
    assert!(
        t.contains("API documentation") && t.contains("└─ Map endpoints"),
        "{t}"
    );
    assert_eq!(key(&mut state, &s, KeyCode::Esc), InputResult::Changed);
    assert!(state.filter.is_empty());
    let t = text(&render(&s, &mut state, 100, 40));
    assert!(t.contains("ttam-ui"), "{t}");
}
