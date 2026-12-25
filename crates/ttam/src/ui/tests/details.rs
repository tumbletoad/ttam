use super::*;

#[test]
fn details_browses_the_matching_sessions_in_table_order() {
    let s = matching_children();
    let mut state = UiState::new();
    for ch in "/hit-".chars() {
        key(&mut state, &s, KeyCode::Char(ch));
    }
    for code in [KeyCode::Enter, KeyCode::Home, KeyCode::Enter, KeyCode::Left] {
        key(&mut state, &s, code);
    }
    for i in 0..12 {
        let frame = lines(&render(&s, &mut state, 60, 12));
        assert!(frame[1].contains(&format!("DETAILS · hit-{i:02}")));
        let hint = &frame[10];
        assert!(hint.contains(&format!("match {} of 12", i + 1)), "{hint}");
        assert_eq!(hint.contains('←'), i > 0);
        assert_eq!(hint.contains('→'), i < 11);
        let narrow = lines(&render(&s, &mut state, 24, 7));
        assert_eq!(narrow[5].contains('←'), i > 0);
        assert_eq!(narrow[5].contains('→'), i < 11);
        key(&mut state, &s, KeyCode::Right);
    }
    // No wrap at the end. Esc returns to the last row seen in DETAILS.
    key(&mut state, &s, KeyCode::Left);
    key(&mut state, &s, KeyCode::Esc);
    let frame = render(&s, &mut state, 60, 12);
    assert!(selected_line(&frame).unwrap().contains("hit-10"));
    assert_eq!(state.filter, "hit-");
}

#[test]
fn details_compares_the_same_field_across_wraps_and_missing_values() {
    let mut s = overflow_at(NOW, 3);
    s.agents[0].branch = Some("feature/first".into());
    s.agents[1].branch = None;
    s.agents[2].branch = Some("feature/last".into());
    for session in &mut s.agents {
        session.project = Some("demo".into());
    }
    s.agents[2].evidence = "many words ".repeat(20);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Home);
    key(&mut state, &s, KeyCode::Enter);
    let top = |state: &mut UiState| lines(&render(&s, state, 48, 8))[2].clone();
    for _ in 0..60 {
        if top(&mut state).contains("branch") {
            break;
        }
        key(&mut state, &s, KeyCode::Down);
    }
    assert!(top(&mut state).contains("feature/first"));
    for (code, expected) in [
        (KeyCode::Right, "ACTIVITY"),
        (KeyCode::Right, "feature/last"),
        (KeyCode::Up, "project"),
        (KeyCode::Left, "project"),
        (KeyCode::Home, "IDENTITY"),
        (KeyCode::Left, "IDENTITY"),
    ] {
        key(&mut state, &s, code);
        let line = top(&mut state);
        assert!(line.contains(expected), "{code:?} {line}");
        if expected == "feature/last" {
            // Reflow while comparing, then resume scrolling at this field.
            for w in [28, 80] {
                let frame = lines(&render(&s, &mut state, w, 8));
                assert!(frame[2].contains("branch"), "{}", frame[2]);
            }
        }
    }
    key(&mut state, &s, KeyCode::End);
    assert!(!top(&mut state).contains("IDENTITY"));
    key(&mut state, &s, KeyCode::Esc);
    key(&mut state, &s, KeyCode::Enter);
    assert!(top(&mut state).contains("IDENTITY"));
}

#[test]
fn details_offers_only_available_moves_and_drops_a_lost_match() {
    let mut s = overflow_at(NOW, 3);
    let mut state = UiState::new();
    state.filter = "session-00".into();
    key(&mut state, &s, KeyCode::Home);
    key(&mut state, &s, KeyCode::Enter);
    let one = lines(&render(&s, &mut state, 80, 8));
    assert!(!one[6].contains("match") && !one[6].contains('→'));

    // More sessions now match, then the current one leaves the list.
    for agent in &mut s.agents {
        agent.project = Some("session-00".into());
    }
    // The blank just before ACTIVITY belongs to that heading.
    for _ in 0..40 {
        if lines(&render(&s, &mut state, 80, 8))[3].contains("ACTIVITY") {
            break;
        }
        key(&mut state, &s, KeyCode::Down);
    }
    let right = |kind| event(KeyCode::Right, KeyModifiers::NONE, kind);
    send(&mut state, &s, right(KeyEventKind::Repeat));
    send(&mut state, &s, right(KeyEventKind::Release));
    let next = lines(&render(&s, &mut state, 80, 8));
    assert!(next[1].contains("session-01") && next[2].contains("ACTIVITY"));
    s.agents[1].project = None;
    key(&mut state, &s, KeyCode::Right);
    assert!(state.selected_id.is_none());
    assert_eq!(state.panel, Panel::None);
}

#[test]
fn details_hint_keeps_its_place_as_the_line_range_grows() {
    let mut state = UiState::new();
    let s = overflow_at(NOW, 17);
    state.select(Some(s.agents[2].id.clone()));
    key(&mut state, &s, KeyCode::Enter);
    for w in [24, 25, 27, 38, 39, 40, 42, 44] {
        let hint = |state: &mut UiState, h| {
            let frame = lines(&render(&s, state, w, h));
            let line = &frame[usize::from(h) - 2];
            let (_, rest) = line.split_once('←').expect(line);
            rest.split_once('→').expect(line).0.to_owned()
        };
        assert_eq!(hint(&mut state, 12), hint(&mut state, 24), "{w}");
        for h in [24, 12] {
            render(&s, &mut state, w, h);
            key(&mut state, &s, KeyCode::End);
            let bottom = lines(&render(&s, &mut state, w, h));
            let line = &bottom[usize::from(h) - 2];
            let (_, rest) = line.split_once('→').expect(line);
            assert!(rest.contains(" ─") && rest.contains(" ↑ "), "{line}");
        }
        key(&mut state, &s, KeyCode::Home);
    }
}

#[test]
fn details_resolves_end_in_the_window_where_it_was_pressed() {
    let s = overflow_at(NOW, 2);
    let shrink = |draw_between| {
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Home);
        key(&mut state, &s, KeyCode::Enter);
        render(&s, &mut state, 24, 24);
        key(&mut state, &s, KeyCode::End);
        if draw_between {
            render(&s, &mut state, 24, 24);
        }
        state.resized();
        render(&s, &mut state, 24, 12)
    };
    assert_eq!(shrink(false), shrink(true));
}

#[test]
fn details_scrolls_the_outgoing_session_even_when_keys_arrive_together() {
    use export::Step::{Frame, Key};
    let browse = |draw_between: bool, resize: bool| {
        let mut s = export::Scenario::new("compare", demo(), 100, 12);
        s.steps
            .extend("/codex".chars().map(|ch| Key(KeyCode::Char(ch))));
        s.steps
            .extend([Key(KeyCode::Enter), Key(KeyCode::Home), Key(KeyCode::Enter)]);
        if draw_between {
            s.steps.push(Frame(100, 12));
        }
        s.steps.push(Key(KeyCode::PageDown));
        if draw_between {
            s.steps.push(Frame(100, 12));
        }
        if resize {
            s.steps.push(Frame(40, 12));
        }
        s.steps.push(Key(KeyCode::Right));
        export::render(&s)
    };
    let together = browse(false, false);
    assert_eq!(together, browse(true, false));
    assert_eq!(together, browse(false, true));
    assert_eq!(together, browse(true, true));
    let page = lines(&together);
    assert!(page[1].contains("Debug Bluetooth pairing"));
    assert!(page[2].contains("uptime"), "{}", page[2]);
}

#[test]
fn details_compares_the_last_hour_from_the_bottom_until_you_scroll_up() {
    use KeyCode::*;
    let s = demo();
    for (w, h) in [(20, 5), (40, 12), (100, 24), (100, 70)] {
        let mut state = UiState::new();
        key(&mut state, &s, Home);
        key(&mut state, &s, Enter);
        render(&s, &mut state, w, h);
        key(&mut state, &s, End);
        for _ in 1..s.agents.len() {
            key(&mut state, &s, Right);
            let page = render(&s, &mut state, w, h);
            key(&mut state, &s, End);
            assert_eq!(text(&page), text(&render(&s, &mut state, w, h)), "{w}×{h}");
        }
        state.resized();
        let small = text(&render(&s, &mut state, 40, 12));
        assert!(small.contains("wrote"), "{small}");
        key(&mut state, &s, Home);
        key(&mut state, &s, Left);
        let first = text(&render(&s, &mut state, 40, 12));
        assert!(first.contains("IDENTITY"), "{first}");
    }
}

#[test]
fn details_keeps_the_compared_field_when_a_shorter_page_cannot_move() {
    use KeyCode::*;
    use export::Step::{Frame, Key};
    let compare = |steps: &[export::Step]| {
        // One line above the end on the first page, the same field
        // is at the bottom on the second, where output does not wrap.
        let mut rows = overflow_at(NOW, 2);
        rows.agents[0].usage.output_last_hour = Some(12_000);
        rows.agents[1].usage.output_last_hour = None;
        let mut s = export::Scenario::new("compare", rows, 40, 8);
        s.steps.extend("/session".chars().map(|ch| Key(Char(ch))));
        s.steps.extend([
            Key(Enter),
            Key(Home),
            Key(Enter),
            Key(End),
            Key(Up),
            Key(Right),
            Frame(40, 8),
        ]);
        s.steps.extend_from_slice(steps);
        s.steps.push(Key(Left));
        export::render(&s)
    };
    let original = compare(&[]);
    assert_eq!(compare(&[Key(Down)]), original);
    assert_eq!(compare(&[Key(PageDown), Frame(40, 8)]), original);
    // Moving away and back picks the bottom, as does End.
    let last = compare(&[Key(End)]);
    assert_ne!(last, original);
    assert_eq!(compare(&[Key(Up), Key(Down)]), last);
}

#[test]
fn details_keeps_the_blank_before_a_heading_until_the_next_session() {
    let s = overflow_at(NOW, 2);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Home);
    key(&mut state, &s, KeyCode::Enter);
    for _ in 0..40 {
        let page = render(&s, &mut state, 48, 8);
        if lines(&page)[3].contains("ACTIVITY") {
            assert_eq!(render(&s, &mut state, 48, 8), page);
            key(&mut state, &s, KeyCode::Right);
            assert!(lines(&render(&s, &mut state, 48, 8))[2].contains("ACTIVITY"));
            return;
        }
        key(&mut state, &s, KeyCode::Down);
    }
    panic!("no separator above ACTIVITY");
}

#[test]
fn details_keeps_the_new_field_after_scrolling_and_resizing() {
    let s = demo();
    let mut state = UiState::new();
    state.filter = "codex".into();
    let top = |state: &mut UiState, w| lines(&render(&s, state, w, 8))[2].clone();
    for code in [
        KeyCode::Home,
        KeyCode::Enter,
        KeyCode::PageDown,
        KeyCode::PageDown,
    ] {
        key(&mut state, &s, code);
        render(&s, &mut state, 40, 8);
    }
    // A shared host can take more lines than a PID alone.
    for _ in 0..10 {
        if top(&mut state, 40).contains("version") {
            break;
        }
        key(&mut state, &s, KeyCode::Down);
    }
    assert!(top(&mut state, 40).contains("version"));
    key(&mut state, &s, KeyCode::Right);
    assert!(top(&mut state, 40).contains("version"));
    key(&mut state, &s, KeyCode::Down);
    assert!(top(&mut state, 40).contains("surface"));
    assert!(top(&mut state, 80).contains("surface"));
    key(&mut state, &s, KeyCode::Right);
    assert!(top(&mut state, 80).contains("surface"));
}

#[test]
fn details_tracks_a_wrapped_line_of_the_second_note() {
    let mut s = overflow_at(NOW, 2);
    for agent in &mut s.agents {
        agent.notes = vec![
            "first".into(),
            "second note with many words of context".into(),
            "third".into(),
            "fourth".into(),
            "fifth".into(),
        ];
    }
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Home);
    key(&mut state, &s, KeyCode::Enter);
    let top = |state: &mut UiState, w| lines(&render(&s, state, w, 7))[2].clone();
    for _ in 0..80 {
        if top(&mut state, 32).contains("second") {
            break;
        }
        key(&mut state, &s, KeyCode::Down);
    }
    assert!(top(&mut state, 32).contains("second"));
    key(&mut state, &s, KeyCode::Down);
    let wrapped = top(&mut state, 32);
    assert!(wrapped.contains("words"), "{wrapped}");
    assert!(top(&mut state, 80).contains("second"));
    assert_eq!(top(&mut state, 32), wrapped);
    key(&mut state, &s, KeyCode::Right);
    assert!(top(&mut state, 32).contains("second"));
}

#[test]
fn details_script_shows_identity_activity_and_resources() {
    let s = demo();
    let mut state = UiState::new();
    select(&mut state, &s, "Debug Bluetooth pairing");
    key(&mut state, &s, KeyCode::Enter);
    assert_eq!(state.panel, Panel::Details);
    let mut all = String::new();
    for _ in 0..6 {
        all.push_str(&text(&render(&s, &mut state, 100, 24)));
        key(&mut state, &s, KeyCode::PageDown);
    }
    let session = session_short(
        &s.agents
            .iter()
            .find(|a| a.name == "Debug Bluetooth pairing")
            .unwrap()
            .conversation
            .session_id,
    );
    for part in [
        "7700 · shared by 3 threads · cannot end",
        session.as_str(),
        "0.167.0",
        "surface   CLI",
        "gpt-6.1-sol",
        "xhigh",
        "50k of 400k (12%)",
        "rollout token_count",
        "3h57 ago · shell",
        "uptime    4h10",
        "host 7700 · 1.2% · 340M · counted once for 3 threads",
        "exact process start identity",
        "rollout turn events",
        "Synthetic demo row.",
    ] {
        assert!(all.contains(part), "details lack {part:?}\n{all}");
    }
    // Full screen at 60x20 scrolls, and Esc closes. `d` does nothing.
    key(&mut state, &s, KeyCode::Home);
    let first = text(&render(&s, &mut state, 60, 20));
    assert!(first.contains("of ") && first.contains("↓"), "{first}");
    key(&mut state, &s, KeyCode::Down);
    let second = text(&render(&s, &mut state, 60, 20));
    assert_ne!(first, second, "details scroll");
    assert_eq!(
        key(&mut state, &s, KeyCode::Char('d')),
        InputResult::Ignored
    );
    assert_eq!(state.panel, Panel::Details);
    key(&mut state, &s, KeyCode::Esc);
    assert_eq!(state.panel, Panel::None);
    assert!(state.selected_id.is_some(), "closing keeps the selection");
    // At 160x51 EVENTS outranks DETAILS, so the card is clipped. With
    // EVENTS hidden it fits whole under the table.
    let t = text(&render(&s, &mut state, 160, 51));
    assert!(
        t.contains("DETAILS · Debug Bluetooth pairing")
            && t.contains("Enter: full view ↓")
            && t.contains("EVENTS"),
        "{t}"
    );
    key(&mut state, &s, KeyCode::Char('e'));
    key(&mut state, &s, KeyCode::Char('r'));
    let t = text(&render(&s, &mut state, 160, 51));
    assert!(
        t.contains("DETAILS · Debug Bluetooth pairing")
            && !t.contains("Enter: full view ↓")
            && t.contains("PLAN")
            && !t.contains("EVENTS"),
        "{t}"
    );
    // Esc clears the selection, and DETAILS goes with it.
    assert_eq!(key(&mut state, &s, KeyCode::Esc), InputResult::Changed);
    assert!(state.selected_id.is_none());
    let t = text(&render(&s, &mut state, 160, 55));
    assert!(!t.contains("DETAILS"), "{t}");
    assert_eq!(key(&mut state, &s, KeyCode::Esc), InputResult::Ignored);
    assert_eq!(
        key(&mut state, &s, KeyCode::Char('d')),
        InputResult::Ignored
    );
}
