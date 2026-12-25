use super::*;
use crate::ui::arrange::{CardKind, Room, Slot};
use ratatui::layout::Size;

const HC: [KeyCode; 2] = [KeyCode::Char('h'), KeyCode::Char('c')];

#[test]
fn default_layout_runs_plan_agents_details_events_top_down() {
    let s = demo();
    let mut state = UiState::new();
    select(&mut state, &s, "Garden planner");
    let buf = render(&s, &mut state, 200, 60);
    let y = |needle| {
        find(&buf, needle)
            .unwrap_or_else(|| panic!("no {needle}\n{}", text(&buf)))
            .1
    };
    assert!(y("PLAN") < y("STATE"), "{}", text(&buf));
    assert!(y("STATE") < y("DETAILS · Garden planner"), "{}", text(&buf));
    assert!(
        y("DETAILS · Garden planner") < y("EVENTS"),
        "{}",
        text(&buf)
    );
    assert_eq!(y("EVENTS"), y("╭ RESOURCES"), "{}", text(&buf));
    // The configured order wins.
    let layout = LayoutSettings {
        order: [
            Pane::Events,
            Pane::Agents,
            Pane::Details,
            Pane::Helpers,
            Pane::Coverage,
            Pane::Plan,
            Pane::Resources,
        ],
        ..LayoutSettings::default()
    };
    let buf = render_layout(&s, layout, &[], 200, 50);
    let y = |needle| find(&buf, needle).unwrap().1;
    assert!(
        y("EVENTS") < y("STATE") && y("STATE") < y("PLAN"),
        "{}",
        text(&buf)
    );
    assert_complete_cards(&buf, "custom order");
}

/// The cards above the table, with PLAN between them.
fn cards_first() -> LayoutSettings {
    LayoutSettings {
        order: [
            Pane::Events,
            Pane::Plan,
            Pane::Helpers,
            Pane::Coverage,
            Pane::Agents,
            Pane::Details,
            Pane::Resources,
        ],
        ..LayoutSettings::default()
    }
}

#[test]
fn even_one_extra_line_shows_an_older_event() {
    let s = demo();
    let view = View::build(&s, "", NOW);
    let mut ranges = [None; Pane::ALL.len()];
    ranges[Pane::Events as usize] = Some((3, 3));
    ranges[Pane::Agents as usize] = Some((12, 12));
    // EVENTS has two lines more than its events, and one stands under the
    // summary bar.
    for (left, events, table) in [(0, 3, 12), (1, 4, 12), (2, 5, 12), (3, 6, 12)] {
        let room = Room {
            view: &view,
            layout: &cards_first(),
            size: Size::new(200, 18 + left),
            ranges,
            timeline: false,
        };
        let slots = room.arrange(&room.sizes(), 0).slots;
        let [Slot::Cards(rows), Slot::Agents(height)] = &slots[..] else {
            panic!("{} panes", slots.len());
        };
        assert_eq!(rows[0].columns, [[CardKind::Events(events)]]);
        assert_eq!(*height, table, "{left}");
    }
}

#[test]
fn only_a_table_that_shows_every_row_gets_lines_for_decoration() {
    let s = demo();
    let view = View::build(&s, "", NOW);
    let agents = Pane::Agents as usize;
    let mut ranges = [None; Pane::ALL.len()];
    ranges[agents] = Some((10, 25));
    let room = Room {
        view: &view,
        layout: &cards_first(),
        size: Size::new(200, 40),
        ranges,
        timeline: false,
    };
    for (table, whole) in [(24, false), (25, true)] {
        let mut sizes = [None; Pane::ALL.len()];
        sizes[agents] = Some(table);
        let arranged = room.arrange(&sizes, 0);
        assert_eq!((arranged.header_gap, arranged.gaps), (whole, whole));
    }
}

/// PLAN comes last and splits the cards into lower rows, which leaves a line
/// that the table lacked when it got its size.
#[test]
fn a_line_that_split_cards_leave_shows_one_more_session_of_a_table_that_is_cut() {
    let mut s = demo();
    s.events.truncate(1);
    s.helpers = vec![s.helpers[0].clone(); 7];
    s.diagnostics = vec![Diagnostic::info("synthetic", "A note."); 6];
    s.account_usage = vec![s.account_usage.swap_remove(1)];
    let layout = LayoutSettings {
        priority: [
            Pane::Events,
            Pane::Helpers,
            Pane::Coverage,
            Pane::Agents,
            Pane::Plan,
            Pane::Details,
            Pane::Resources,
        ],
        stack_helpers_coverage: false,
        ..cards_first()
    };
    let frame = text(&render_layout(
        &s,
        layout,
        &[HC[0], HC[1], KeyCode::Char('r'), KeyCode::Char('t')],
        160,
        37,
    ));
    for pane in ["EVENTS", "PLAN", "HELPERS", "COVERAGE"] {
        assert!(frame.contains(pane), "{pane}\n{frame}");
    }
    assert!(frame.contains("1–14 of 21"), "{frame}");
}

#[test]
fn short_bodies_keep_agents_visible_and_admit_other_panes_by_priority() {
    let s = demo();
    let keys = [KeyCode::Down, KeyCode::Char('h'), KeyCode::Char('c')];
    // Priority order, highest first.
    let shown = |buf: &Buffer| {
        let t = text(buf);
        [
            t.contains("STATE"),
            t.contains("╭ RESOURCES"),
            t.contains("╭ PLAN"),
            t.contains("EVENTS"),
            t.contains("DETAILS ·"),
            t.contains("HELPERS"),
            t.contains("╭ COVERAGE"),
        ]
    };
    // The key that hides each pane of `shown`.
    let hide = [
        None,
        Some(KeyCode::Char('r')),
        Some(KeyCode::Char('p')),
        Some(KeyCode::Char('e')),
        Some(KeyCode::Esc),
        Some(KeyCode::Char('h')),
        Some(KeyCode::Char('c')),
    ];
    let mut previous: Option<([bool; 7], bool)> = None;
    for h in (13..=70u16).rev() {
        let buf = render_layout(&s, LayoutSettings::default(), &keys, 200, h);
        let now = shown(&buf);
        let t = text(&buf);
        assert!(now[0], "{h}: the table always stays\n{t}");
        // A pane shown without one it outranks takes none of the room
        // that one needs: with it hidden, the other still does not fit.
        for higher in 0..7 {
            for lower in higher + 1..7 {
                if now[higher] || !now[lower] {
                    continue;
                }
                let mut fewer = keys.to_vec();
                fewer.extend(hide[lower]);
                let without = render_layout(&s, LayoutSettings::default(), &fewer, 200, h);
                assert!(
                    !shown(&without)[higher],
                    "{h}: pane {lower} takes the room of pane {higher}\n{t}"
                );
            }
        }
        // A pane comes back only into room that another one gives up.
        let card = t.contains("╭ PLAN");
        if let Some((previous, previous_card)) = previous {
            let gave_up = (0..7).any(|pane| previous[pane] && !now[pane]);
            for pane in 0..7 {
                assert!(
                    previous[pane] || !now[pane] || gave_up || (previous_card && !card),
                    "{h}: pane {pane} came back\n{t}"
                );
            }
        }
        let rows = t
            .lines()
            .skip_while(|line| !line.contains("STATE"))
            .skip(2)
            .take_while(|line| !line.contains("╰"))
            .count();
        assert!(
            rows >= usize::from(((h - 2) * 2 / 5).min(21)),
            "{h}: too few agents\n{t}"
        );
        assert_complete_cards(&buf, &format!("200x{h}"));
        previous = Some((now, card));
    }
    // Everything at 70 lines, and at 13 a scrolling table whose group
    // lines carry the usage.
    assert_eq!(
        shown(&render_layout(
            &s,
            LayoutSettings::default(),
            &keys,
            200,
            70
        )),
        [true; 7]
    );
    let t = text(&render_layout(
        &s,
        LayoutSettings::default(),
        &keys,
        200,
        13,
    ));
    assert!(
        t.contains("week  36%") && t.contains("of 21") && !t.contains("ACCOUNT"),
        "{t}"
    );
}

#[test]
fn no_frame_leaves_rows_blank_that_a_hidden_pane_would_fit_in() {
    let mixes = [
        ("demo", demo()),
        ("wide", ttam_core::demo::wide_at(NOW)),
        ("providers", ttam_core::demo::with_providers_at(NOW)),
        (
            "33 accounts",
            ttam_core::demo::accounts_at(NOW, ttam_core::demo::many_accounts()),
        ),
        (
            "one account",
            ttam_core::demo::accounts_at(
                NOW,
                PerProvider::from_fn(|p| usize::from(p == Provider::Claude)),
            ),
        ),
        (
            "no accounts",
            ttam_core::demo::accounts_at(NOW, PerProvider::default()),
        ),
    ];
    let panes: [&[KeyCode]; 3] = [&[], &HC, &[KeyCode::Down, KeyCode::Char('h')]];
    let sizes = [
        (80, 24),
        (100, 24),
        (100, 30),
        (120, 30),
        (120, 40),
        (160, 40),
        (200, 50),
        (240, 60),
    ];
    let mut faults = Vec::new();
    for (mix, s) in &mixes {
        for keys in panes {
            for (w, h) in sizes {
                let mut state = UiState::new();
                for &code in keys {
                    key(&mut state, s, code);
                }
                let buf = render(s, &mut state, w, h);
                let t = text(&buf);
                let rows = lines(&buf);
                // A row with nothing between its borders: blank, the gap
                // under the summary bar or between groups, or a card's
                // empty line.
                let blank = rows[1..rows.len() - 1]
                    .iter()
                    .filter(|row| row.chars().all(|c| c == ' ' || c == '│'))
                    .count();
                // The rules between PLAN's blocks are decoration: their
                // rows are free for content too.
                let rules = rows
                    .iter()
                    .filter(|row| row.trim().starts_with('├'))
                    .count();
                let free = blank + rules;
                let placed = state.placed.expect("a dashboard");
                let card = |lines: usize, max: usize| lines.min(max) + usize::from(lines > max);
                // PLAN without the rules between its blocks.
                let accounts = accounts(&s.account_usage, &s.homes);
                let theme = Theme::new(Palette::Dark);
                let inner = usize::from(w).saturating_sub(6);
                let card_rows = blocks::PlanPane::of(&accounts, inner, NOW, theme).height(false);
                // Each hidden pane with its smallest form's rows.
                let hidden = [
                    (
                        Pane::Plan,
                        state.shown.plan && !s.account_usage.is_empty(),
                        card_rows,
                    ),
                    (Pane::Details, state.selected_id.is_some(), 4),
                    (Pane::Events, state.shown.shown(Pane::Events), 3),
                    (
                        Pane::Resources,
                        state.shown.resources && (!s.resources.is_empty() || !s.helpers.is_empty()),
                        4,
                    ),
                    (
                        Pane::Helpers,
                        state.shown.helpers && !s.helpers.is_empty(),
                        card(s.helpers.len(), HELPERS_MAX) + 2,
                    ),
                    (
                        Pane::Coverage,
                        state.shown.shown(Pane::Coverage),
                        1 + card(s.diagnostics.len(), COVERAGE_MAX) + 2,
                    ),
                ];
                let at = format!("{mix} {keys:?} {w}x{h}");
                for (pane, present, smallest) in hidden {
                    if present && !placed[pane as usize] && free >= smallest {
                        faults.push(format!("{at}: {pane:?} fits in {free} free rows\n{t}"));
                    }
                }
            }
        }
    }
    assert!(faults.is_empty(), "{}", faults.join("\n"));
}

#[test]
fn details_follow_the_selection_and_coverage_is_its_own_pane() {
    let s = demo();
    let mut state = UiState::new();
    // Nothing is selected at start, so there is no DETAILS card, also
    // with every pane turned on and room to spare.
    key(&mut state, &s, KeyCode::Char('c'));
    let t = text(&render(&s, &mut state, 200, 70));
    assert!(state.selected_id.is_none(), "nothing selected at start");
    assert!(
        !t.contains("DETAILS") && t.matches("╭ COVERAGE").count() == 1,
        "{t}"
    );
    // Each selection key selects, and DETAILS shows that session.
    for code in [
        KeyCode::Down,
        KeyCode::Char('j'),
        KeyCode::Up,
        KeyCode::Char('k'),
        KeyCode::End,
        KeyCode::Home,
        KeyCode::PageDown,
        KeyCode::PageUp,
    ] {
        state.select(None);
        key(&mut state, &s, code);
        let name = s
            .agents
            .iter()
            .find(|a| Some(&a.id) == state.selected_id.as_ref())
            .map(|a| a.name.clone())
            .unwrap_or_else(|| panic!("{code:?} selects"));
        let t = text(&render(&s, &mut state, 200, 70));
        assert!(
            t.contains(&format!("DETAILS · {name}")) && t.contains("╭ COVERAGE"),
            "{code:?}\n{t}"
        );
    }
    // The reference frames: with a selection DETAILS shows, and Esc
    // brings back the frame without one.
    let find_scenario = |name: &str| {
        export::scenarios()
            .into_iter()
            .find(|scenario| scenario.name == name)
            .unwrap()
    };
    let plain = export::text(&export::render(&find_scenario("dark-200x50")));
    let mut selected = find_scenario("dark-200x50-selected");
    assert!(export::text(&export::render(&selected)).contains("DETAILS · "));
    selected.steps.push(Step::Key(KeyCode::Esc));
    assert_eq!(export::text(&export::render(&selected)), plain);
    // Esc clears the selection and DETAILS goes. COVERAGE stays.
    key(&mut state, &s, KeyCode::Esc);
    let t = text(&render(&s, &mut state, 200, 70));
    assert!(!t.contains("DETAILS") && t.contains("╭ COVERAGE"), "{t}");
    // A selection that ends takes DETAILS with it.
    select(&mut state, &s, "Garden planner");
    let mut gone = s.clone();
    gone.agents.retain(|a| a.name != "Garden planner");
    gone.generation += 1;
    state.reconcile(&gone, NOW);
    let t = text(&render(&gone, &mut state, 200, 70));
    assert!(state.selected_id.is_none() && !t.contains("DETAILS"), "{t}");
}

#[test]
fn escape_clears_the_filter_then_the_selection_and_keeps_other_modes() {
    let s = demo();
    let mut state = UiState::new();
    select(&mut state, &s, "Garden planner");
    state.filter = "garden".into();
    assert_eq!(key(&mut state, &s, KeyCode::Esc), InputResult::Changed);
    assert!(state.filter.is_empty() && state.selected_id.is_some());
    let t = text(&render(&s, &mut state, 160, 40));
    assert!(t.contains("Esc  clear"), "{t}");
    assert_eq!(key(&mut state, &s, KeyCode::Esc), InputResult::Changed);
    assert!(state.selected_id.is_none());
    let t = text(&render(&s, &mut state, 160, 40));
    assert!(!t.contains("Esc"), "{t}");
    assert_eq!(key(&mut state, &s, KeyCode::Esc), InputResult::Ignored);
    // In a full-screen view, help, the settings page and while typing a
    // filter, Esc does what it did and keeps the selection.
    select(&mut state, &s, "Garden planner");
    for open in [
        KeyCode::Enter,
        KeyCode::Char('E'),
        KeyCode::Char('U'),
        KeyCode::Char('?'),
        KeyCode::Char('s'),
        KeyCode::Char('/'),
    ] {
        key(&mut state, &s, open);
        key(&mut state, &s, KeyCode::Esc);
        assert!(
            state.panel == Panel::None && !state.help && !state.settings.open && !state.searching,
            "{open:?}"
        );
        assert!(state.selected_id.is_some(), "{open:?} keeps the selection");
    }
}

#[test]
fn details_that_outrank_the_table_shrink_it_first() {
    let s = demo();
    let layout = LayoutSettings {
        priority: [
            Pane::Details,
            Pane::Agents,
            Pane::Plan,
            Pane::Events,
            Pane::Helpers,
            Pane::Coverage,
            Pane::Resources,
        ],
        ..LayoutSettings::default()
    };
    let mut state = UiState::with_layout(layout);
    select(&mut state, &s, "Debug Bluetooth pairing");
    // Too short for the table's minimum and a details card: the table
    // is always shown, so the card goes.
    let t = text(&render(&s, &mut state, 100, 15));
    assert!(
        !t.contains("DETAILS · Debug Bluetooth pairing") && t.contains("STATE"),
        "{t}"
    );
    // The table gives up rows before the card does, and PLAN, which
    // ranks below the table, goes first.
    let buf = render(&s, &mut state, 100, 24);
    let t = text(&buf);
    assert!(
        t.contains("DETAILS · Debug Bluetooth pairing")
            && t.contains("STATE")
            && !t.contains("usage  ●")
            && visible_names(&buf) < 17,
        "{t}"
    );
    // With room for both, the card sits under the whole table.
    let buf = render(&s, &mut state, 200, 68);
    let t = text(&buf);
    assert!(
        t.contains("DETAILS · Debug Bluetooth pairing") && visible_names(&buf) == 17,
        "{t}"
    );
}

/// In a wide window EVENTS and HELPERS share a row, unless a pane stands
/// between them.
#[test]
fn a_pane_between_two_cards_shrinks_a_line_at_a_time() {
    use Pane::*;
    let s = demo();
    let details = |buf: &Buffer| {
        let rows = lines(buf);
        let card = rows.iter().skip_while(|row| !row.contains("DETAILS ·"));
        card.take_while(|row| !row.contains('╰')).count()
    };
    let check = |order, priority, size: fn(&Buffer) -> usize| {
        let layout = LayoutSettings {
            order,
            priority,
            ..LayoutSettings::default()
        };
        let mut state = UiState::with_layout(layout);
        key(&mut state, &s, KeyCode::Char('h'));
        select(&mut state, &s, "Debug Bluetooth pairing");
        let sizes: Vec<_> = (30..=80)
            .map(|height| size(&render(&s, &mut state, 160, height)))
            .collect();
        // The smallest table shows four sessions, and DETAILS four lines.
        let steps = sizes.windows(2).all(|pair| pair[1] <= 4.max(pair[0] + 1));
        assert!(steps && sizes[0] < sizes[50], "{order:?}: {sizes:?}");
    };
    check(
        [Events, Agents, Helpers, Details, Plan, Coverage, Resources],
        [Events, Helpers, Agents, Details, Plan, Coverage, Resources],
        visible_names,
    );
    check(
        [Agents, Events, Details, Helpers, Plan, Coverage, Resources],
        [Agents, Events, Helpers, Details, Plan, Coverage, Resources],
        details,
    );
}

#[test]
fn resources_share_a_row_with_events_and_leave_the_side_cards_stacked() {
    let s = demo();
    for w in [160, 240] {
        let buf = render_layout(&s, LayoutSettings::default(), &HC, w, 75);
        let (events, y) = find(&buf, "╭ EVENTS").unwrap();
        let (resources, ry) = find(&buf, "╭ RESOURCES").unwrap();
        let (helpers, hy) = find(&buf, "╭ HELPERS").unwrap();
        let (coverage, cy) = find(&buf, "╭ COVERAGE").unwrap();
        assert!(events < resources && y == ry, "{}", text(&buf));
        assert!(helpers == coverage && hy < cy, "{}", text(&buf));
        assert_eq!(hy == y, w == 240, "{}", text(&buf));
        assert_eq!(helpers == resources, w == 160, "{}", text(&buf));
        assert_complete_cards(&buf, "resources beside events");
    }
}

#[test]
fn events_fill_the_left_column_and_keep_names_and_actions_aligned() {
    let mut s = demo();
    s.events = s.events.iter().cycle().take(100).cloned().collect();
    let buf = render_layout(&s, LayoutSettings::default(), &HC, 208, 78);
    let frame = text(&buf);
    let (_, top) = find(&buf, "╭ EVENTS").unwrap();
    let shown = event_lines(&frame);
    assert_eq!(shown, 78 - top - 3, "{frame}");
    assert!(shown > 30 && shown < 100 && frame.contains("E  events"));
    let entries: Vec<_> = frame
        .lines()
        .skip(top + 1)
        .take(shown)
        .map(|line| line.split('│').nth(1).unwrap())
        .collect();
    let entry = |name: &str| *entries.iter().find(|line| line.contains(name)).unwrap();
    let start = |name: &str| {
        let row = entry(name);
        row[..row.find(name).unwrap()].chars().count()
    };
    assert_eq!(start("Review the cache eviction"), start("scan fixtures"));
    assert_eq!(start("scan fixtures"), start("Draft the tile format"));
    let end = |name: &str, verb: &str| {
        let row = entry(name);
        row[..row.find(verb).unwrap() + verb.len()].chars().count()
    };
    assert_eq!(
        end("scan fixtures", "started"),
        end("Draft the tile format", "ended")
    );
    assert_complete_cards(&buf, "tall dashboard");
}

#[test]
fn laptop_widths_favor_complete_event_names_over_padding() {
    for w in [120, 128] {
        let frame = text(&render(&demo(), &mut UiState::new(), w, 30));
        let (_, events) = frame.split_once("╭ EVENTS").unwrap();
        assert!(
            events.contains("Review the cache eviction")
                && events.contains("Release checklist started"),
            "{frame}"
        );
    }
}

#[test]
fn events_and_resources_reach_the_same_bottom_border() {
    let mut s = demo();
    for count in [s.events.len(), 1] {
        s.events.truncate(count);
        for (w, h) in [(240, 60), (208, 78)] {
            let buf = render(&s, &mut UiState::new(), w, h);
            assert_eq!(
                lines(&buf)[h as usize - 2].matches('╰').count(),
                2,
                "{}",
                text(&buf)
            );
        }
    }
}

#[test]
fn the_process_graph_grows_only_after_every_process_fits() {
    let mut s = demo();
    s.resources.truncate(4);
    s.helpers.truncate(3);
    s.diagnostics.truncate(1);
    s.diagnostics[0].message = "A long note that exceeds the right column and should continue on another line when there is room for the rest of the message.".into();
    let buf = render_layout(&s, LayoutSettings::default(), &HC, 208, 90);
    let frame = text(&buf);
    let (x, y) = find(&buf, "RECENT CPU").unwrap();
    assert!(lines(&buf)[y + 1].contains("23.4%"), "{frame}");
    assert!(lines(&buf)[y + 3].contains("──────"), "{frame}");
    // The highest reading fills both lines of the first graph.
    assert!(
        (x - 2..x + 10)
            .any(|x| (1..=2).all(|offset| buf[(x as u16, (y + offset) as u16)].symbol() == "█")),
        "{frame}"
    );
    assert!(
        frame.contains("all 4 hosts + 3 helpers") && frame.contains("message."),
        "{frame}"
    );
    assert_complete_cards(&buf, "expanded graphs");
}

#[test]
fn timeline_preserves_plan_and_shows_overlap_above_an_open_panel() {
    let s = demo();
    let mut state = UiState::new();
    let dashboard = text(&render(&s, &mut state, 160, 40));
    assert!(
        dashboard.contains("╭ PLAN") && dashboard.contains("peak 5"),
        "{dashboard}"
    );
    let compact = text(&render(&s, &mut state, 128, 12));
    assert!(
        compact.lines().nth(2).unwrap().contains("peak 5")
            && compact.lines().nth(3).unwrap().contains("STATE"),
        "{compact}"
    );
    key(&mut state, &s, KeyCode::Char('E'));
    let panel = text(&render(&s, &mut state, 160, 50));
    let chart = panel.lines().find(|line| line.contains("peak 5")).unwrap();
    assert!(
        !chart.contains('─') && panel.find("peak 5") < panel.find("STATE"),
        "{panel}"
    );
}

/// Its sizes are set for the Claude and Codex content.
#[test]
fn helpers_and_coverage_stack_next_to_events_when_there_is_room() {
    let s = claude_and_codex();
    // Enough height: one column, HELPERS over COVERAGE, beside a wider
    // EVENTS card.
    let buf = render_layout(
        &s,
        LayoutSettings::default(),
        &[KeyCode::Char('r'), HC[0], HC[1]],
        200,
        50,
    );
    let t = text(&buf);
    let (events_x, events_y) = find(&buf, "EVENTS").unwrap();
    let (helpers_x, helpers_y) = find(&buf, "HELPERS").unwrap();
    let (coverage_x, coverage_y) = find(&buf, "COVERAGE").unwrap();
    assert_eq!(events_y, helpers_y, "{t}");
    assert_eq!(helpers_x, coverage_x, "{t}");
    assert!(coverage_y > helpers_y, "{t}");
    // EVENTS gets three fifths of the width.
    let events_w = helpers_x - events_x;
    assert!((115..=122).contains(&events_w), "{events_w}\n{t}");
    assert_complete_cards(&buf, "stacked");
    // Next to a single card, and in three columns, EVENTS stays widest.
    let buf = render_layout(
        &s,
        LayoutSettings::default(),
        &[KeyCode::Char('r'), KeyCode::Char('h')],
        200,
        50,
    );
    let events_x = find(&buf, "EVENTS").unwrap().0;
    let helpers_x = find(&buf, "HELPERS").unwrap().0;
    assert!(
        (115..=122).contains(&(helpers_x - events_x)),
        "{}",
        text(&buf)
    );
    let unstacked = LayoutSettings {
        stack_helpers_coverage: false,
        ..LayoutSettings::default()
    };
    let buf = render_layout(&s, unstacked, &[KeyCode::Char('r'), HC[0], HC[1]], 240, 70);
    let x = |needle| find(&buf, needle).unwrap().0;
    let (events_w, helpers_w) = (x("HELPERS") - x("EVENTS"), x("COVERAGE") - x("HELPERS"));
    assert!(events_w > helpers_w + 20, "{}", text(&buf));
    // Without EVENTS, HELPERS sits over COVERAGE across the whole row.
    let keys = [
        KeyCode::Char('r'),
        KeyCode::Char('e'),
        KeyCode::Char('h'),
        KeyCode::Char('c'),
    ];
    let buf = render_layout(&s, LayoutSettings::default(), &keys, 200, 50);
    let t = text(&buf);
    assert_eq!(
        find(&buf, "HELPERS").unwrap().0,
        find(&buf, "COVERAGE").unwrap().0,
        "{t}"
    );
    assert!(
        find(&buf, "COVERAGE").unwrap().1 > find(&buf, "HELPERS").unwrap().1,
        "{t}"
    );
    assert_complete_cards(&buf, "stacked without events");
    // Too short to stack at two columns: COVERAGE goes by priority.
    let buf = render_layout(
        &s,
        LayoutSettings::default(),
        &[KeyCode::Char('r'), HC[0], HC[1]],
        200,
        36,
    );
    let t = text(&buf);
    assert!(t.contains("HELPERS") && !t.contains("╭ COVERAGE"), "{t}");
    assert_eq!(
        find(&buf, "EVENTS").unwrap().1,
        find(&buf, "HELPERS").unwrap().1
    );
    // Three columns keep the stack.
    let buf = render_layout(
        &s,
        LayoutSettings::default(),
        &[KeyCode::Char('r'), HC[0], HC[1]],
        240,
        50,
    );
    let t = text(&buf);
    assert!(
        find(&buf, "COVERAGE").unwrap().1 > find(&buf, "HELPERS").unwrap().1,
        "{t}"
    );
}

#[test]
fn card_columns_start_at_the_configured_widths() {
    let s = demo();
    let unstacked = LayoutSettings {
        stack_helpers_coverage: false,
        ..LayoutSettings::default()
    };
    // (width, EVENTS and HELPERS share a line, HELPERS and COVERAGE do)
    for (w, layout, events_helpers, helpers_coverage) in [
        (109, unstacked.clone(), false, false),
        (110, unstacked.clone(), true, false),
        (239, unstacked.clone(), true, false),
        (240, unstacked.clone(), true, true),
        // Stacking needs two columns.
        (109, LayoutSettings::default(), false, false),
        (110, LayoutSettings::default(), true, false),
        (
            100,
            LayoutSettings {
                two_columns_width: 100,
                three_columns_width: 120,
                stack_helpers_coverage: false,
                ..LayoutSettings::default()
            },
            true,
            false,
        ),
        (
            120,
            LayoutSettings {
                two_columns_width: 100,
                three_columns_width: 120,
                stack_helpers_coverage: false,
                ..LayoutSettings::default()
            },
            true,
            true,
        ),
        (
            99,
            LayoutSettings {
                two_columns_width: 100,
                three_columns_width: 120,
                ..LayoutSettings::default()
            },
            false,
            false,
        ),
    ] {
        let stacked = layout.stack_helpers_coverage;
        let buf = render_layout(&s, layout, &[KeyCode::Char('r'), HC[0], HC[1]], w, 70);
        let t = text(&buf);
        let line = |needle| {
            find(&buf, needle)
                .unwrap_or_else(|| panic!("{w}: no {needle}\n{t}"))
                .1
        };
        let x = |needle| find(&buf, needle).unwrap().0;
        assert_eq!(
            line("EVENTS") == line("HELPERS"),
            events_helpers,
            "{w}\n{t}"
        );
        assert_eq!(
            line("HELPERS") == line("COVERAGE"),
            helpers_coverage,
            "{w}\n{t}"
        );
        if stacked && events_helpers {
            assert_eq!(x("HELPERS"), x("COVERAGE"), "{w}\n{t}");
        }
        assert_complete_cards(&buf, &format!("{w}x70"));
    }
}

#[test]
fn compact_layouts_explain_that_panes_need_room() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('h'));
    let t = text(&render(&s, &mut state, 100, 12));
    assert!(t.contains("HELPERS needs a larger window"), "{t}");
    assert!(!t.contains("p e r h c"), "{t}");
}

#[test]
fn pane_toggles_show_and_hide_each_pane_and_gaps_stay_marked() {
    let mut s = demo();
    let mut state = UiState::new();
    let render_text = |state: &mut UiState, s: &Snapshot| text(&render(s, state, 200, 64));
    // HELPERS and COVERAGE are hidden by default, and the footer still
    // marks the coverage gaps.
    let t = render_text(&mut state, &s);
    assert!(
        t.contains("PLAN")
            && t.contains("EVENTS")
            && !t.contains("HELPERS")
            && !t.contains("COVERAGE")
            && t.contains("C 2 coverage gaps"),
        "{t}"
    );
    key(&mut state, &s, KeyCode::Char('h'));
    let t = render_text(&mut state, &s);
    assert!(
        t.contains("HELPERS") && t.contains("Codex daemon supervisor"),
        "{t}"
    );
    key(&mut state, &s, KeyCode::Char('c'));
    let t = render_text(&mut state, &s);
    assert!(
        t.contains("╭ COVERAGE") && t.contains("2 coverage gaps"),
        "{t}"
    );
    key(&mut state, &s, KeyCode::Char('h'));
    key(&mut state, &s, KeyCode::Char('c'));
    let t = render_text(&mut state, &s);
    assert!(!t.contains("HELPERS") && !t.contains("COVERAGE"), "{t}");
    key(&mut state, &s, KeyCode::Char('p'));
    let t = render_text(&mut state, &s);
    assert!(!t.contains("PLAN") && !t.contains("Max 20x"), "{t}");
    key(&mut state, &s, KeyCode::Char('e'));
    let t = render_text(&mut state, &s);
    assert!(
        !t.contains("EVENTS") && !t.contains("scan fixtures started"),
        "{t}"
    );
    key(&mut state, &s, KeyCode::Char('r'));
    // Only the table is left, and it keeps its place under the bar.
    let all = lines(&render(&s, &mut state, 200, 50));
    assert!(all[5].contains("STATE"), "{}", all.join("\n"));
    key(&mut state, &s, KeyCode::Char('p'));
    key(&mut state, &s, KeyCode::Char('e'));
    let t = render_text(&mut state, &s);
    assert!(t.contains("PLAN") && t.contains("EVENTS"), "{t}");
    // A HELPERS pane with no helpers takes no room, and says why.
    let mut no_helpers = s.clone();
    no_helpers.helpers.clear();
    let mut bare = UiState::new();
    key(&mut bare, &no_helpers, KeyCode::Char('h'));
    let t = text(&render(&no_helpers, &mut bare, 200, 50));
    assert!(
        !t.contains("HELPERS") && t.contains("no helper processes right now"),
        "{t}"
    );
    // Without gaps the COVERAGE card stays when turned on, with no gap
    // count in its title.
    s.diagnostics.retain(|d| d.severity == Severity::Info);
    key(&mut state, &s, KeyCode::Char('c'));
    let t = render_text(&mut state, &s);
    assert!(
        t.contains("╭ COVERAGE ─") && t.contains("Synthetic data") && t.contains("✓ coverage"),
        "{t}"
    );
    // There is no key for DETAILS: it follows the selection.
    assert_eq!(
        key(&mut state, &s, KeyCode::Char('d')),
        InputResult::Ignored
    );
}

#[test]
fn hiding_a_pane_that_is_not_on_screen_says_so() {
    let s = demo();
    let mut state = UiState::new();
    // At 100x16 EVENTS is on but has no room.
    let t = text(&render(&s, &mut state, 100, 16));
    assert!(!t.contains("EVENTS"), "{t}");
    key(&mut state, &s, KeyCode::Char('e'));
    let t = text(&render(&s, &mut state, 100, 16));
    assert!(t.contains("EVENTS hidden"), "{t}");
    // A pane on screen just goes away.
    render(&s, &mut state, 100, 40);
    key(&mut state, &s, KeyCode::Char('p'));
    let t = text(&render(&s, &mut state, 100, 40));
    assert!(!t.contains("PLAN") && !t.contains("hidden"), "{t}");
}

#[test]
fn a_first_selection_says_when_details_do_not_fit() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Down);
    // The collecting frame keeps the check for the first real one.
    let mut collecting = s.clone();
    collecting.generation = 0;
    render(&collecting, &mut state, 100, 24);
    let t = text(&render(&s, &mut state, 100, 24));
    assert!(
        t.contains("DETAILS does not fit at this height · Enter opens the full view"),
        "{t}"
    );
    // Moving on with the selection says nothing again.
    key(&mut state, &s, KeyCode::Down);
    let t = text(&render_with(
        &s,
        &mut state,
        &ctx(Palette::Dark, false),
        100,
        24,
        NOW + 6_000,
    ));
    assert!(!t.contains("does not fit"), "{t}");
    // Where it fits, nothing is said; a short window never says so.
    for (w, h) in [(200, 70), (40, 12)] {
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Down);
        let t = text(&render(&s, &mut state, w, h));
        assert!(
            !t.contains("does not fit") && !t.contains("larger window"),
            "{w}x{h}\n{t}"
        );
    }
}

#[test]
fn the_details_notice_keeps_the_key_to_open_the_session_when_resizing() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Down);
    for width in [100, 80, 60, 41] {
        let frame = text(&render(&s, &mut state, width, 13));
        let footer = frame.lines().last().unwrap();
        assert!(
            footer.contains("DETAILS") && footer.contains("Enter opens") && !footer.contains('…'),
            "{width}: {footer}"
        );
    }
    key(&mut state, &s, KeyCode::Enter);
    let frame = text(&render(&s, &mut state, 41, 13));
    assert!(frame.contains("DETAILS · dev-72"), "{frame}");
}

#[test]
fn the_details_notice_only_offers_enter_while_it_opens_the_session() {
    let s = demo();
    let mut state = UiState::new();
    let footer = |state: &mut UiState, w| lines(&render(&s, state, w, 24)).pop().unwrap();
    key(&mut state, &s, KeyCode::Down);
    assert!(footer(&mut state, 100).contains("Enter opens"));
    key(&mut state, &s, KeyCode::Char('/'));
    let filter = footer(&mut state, 80);
    assert!(
        filter.contains("keep") && !filter.contains("DETAILS"),
        "{filter}"
    );
    key(&mut state, &s, KeyCode::Enter);
    assert!(footer(&mut state, 80).contains("Enter opens"));
    key(&mut state, &s, KeyCode::Char('?'));
    assert!(!footer(&mut state, 100).contains("DETAILS"));
    key(&mut state, &s, KeyCode::Esc);
    assert!(footer(&mut state, 100).contains("Enter opens"));
    assert!(!footer(&mut state, 40).contains("DETAILS"));
}

#[test]
fn the_first_selection_in_a_filter_offers_details_once_enter_can_open_them() {
    let s = demo();
    let mut state = UiState::new();
    let c = ctx(Palette::Dark, false);
    let footer = |state: &mut UiState, at| {
        lines(&render_with(&s, state, &c, 80, 24, at))
            .pop()
            .unwrap()
    };
    key(&mut state, &s, KeyCode::Char('/'));
    key(&mut state, &s, KeyCode::Down);
    assert!(footer(&mut state, NOW).contains("keep"));
    assert!(!footer(&mut state, NOW + 6_000).contains("Enter opens"));
    key(&mut state, &s, KeyCode::Enter);
    assert!(footer(&mut state, NOW + 6_100).contains("Enter opens"));
    assert!(footer(&mut state, NOW + 11_099).contains("Enter opens"));
    assert!(!footer(&mut state, NOW + 11_100).contains("Enter opens"));
}

#[test]
fn narrow_summaries_keep_stale_in_words_and_counts_whole() {
    let s = crowded();
    let context = ctx(Palette::Mono, false);
    for (w, h) in [(20, 5), (24, 7), (36, 12), (45, 28), (80, 20)] {
        let buf = render_with(&s, &mut UiState::new(), &context, w, h, NOW + 9_000);
        let top = lines(&buf).remove(0);
        let has = |part| top.split_whitespace().any(|word| word == part);
        assert!(has("stale") && has("123"), "{w}: {top}");
        assert!(has("45") || has("⠹45"), "{w}: {top}");
        assert!(has("12") || has("◆12"), "{w}: {top}");
        assert!(!top.contains('…'), "{w}: {top}");
    }
}

#[test]
fn a_stalled_read_is_available_in_full_even_during_the_first_collection() {
    let mut context = ctx(Palette::Mono, false);
    let subject = "a step after the saved sign-in of claude:work";
    context.waiting = Some(ttam_core::watch::Stall::told(subject, NOW));
    for s in [&Snapshot::empty(), &demo()] {
        let mut state = UiState::new();
        let show = |state: &mut UiState| render_with(s, state, &context, 20, 5, NOW + 12_000);
        let top = lines(&show(&mut state)).remove(0);
        assert!(top.contains("12s") && top.contains('C'), "{top}");
        if s.generation > 0 {
            assert!(top.contains("12 ⠹7 ◆2"), "{top}");
        }
        key(&mut state, s, KeyCode::Char('C'));
        let mut seen = Vec::new();
        for _ in 0..5 {
            let page = lines(&show(&mut state));
            assert!(!page[0].contains('C'), "{}", page[0]);
            if seen.is_empty() {
                seen.push(page[2].trim().to_owned());
            }
            seen.push(page[3].trim().to_owned());
            key(&mut state, s, KeyCode::Down);
        }
        let joined = seen.join(" ");
        assert!(
            joined.contains(&format!("waiting 12 s for {subject}")),
            "{joined}"
        );
        key(&mut state, s, KeyCode::Home);
        let fresh = render_with(s, &mut state, &ctx(Palette::Mono, false), 20, 8, NOW);
        assert!(!text(&fresh).contains("saved sign-in"));
    }
}

#[test]
fn coverage_distinguishes_the_current_read_from_past_gaps() {
    let s = demo();
    let mut state = UiState::new();
    let mut context = ctx(Palette::Dark, false);
    let subject = "the folder /work/a  b/.codex";
    context.waiting = Some(ttam_core::watch::Stall::told(subject, NOW));
    key(&mut state, &s, KeyCode::Char('C'));
    let frame = render_with(&s, &mut state, &context, 60, 16, NOW + 12_000);
    let panel = text(&frame);
    let (current, notes) = panel.split_once("Last scan").unwrap();
    assert!(
        current.contains("waiting 12 s for the folder /work/a  b/.codex"),
        "{panel}"
    );
    assert!(notes.contains("◐ gap"), "{panel}");
}

#[test]
fn a_taller_window_keeps_the_stalled_source_before_widening_the_margins() {
    let subject = "a".repeat(60);
    let mut context = ctx(Palette::Mono, false);
    context.waiting = Some(ttam_core::watch::Stall::told(&subject, NOW));
    let s = Snapshot::empty();
    for height in [12, 13] {
        let buf = render_with(&s, &mut UiState::new(), &context, 69, height, NOW + 12_000);
        assert!(lines(&buf)[0].contains(&subject));
    }
}

#[test]
fn a_warning_gives_up_nothing_more_when_cards_widen_the_margins() {
    let s = demo();
    let mut context = ctx(Palette::Mono, false);
    context.waiting = Some(ttam_core::watch::Stall::told("codex:spare", NOW));
    for width in 60..=140 {
        let [compact, cards] = [12, 13].map(|height| {
            let mut state = UiState::new();
            let buf = render_with(&s, &mut state, &context, width, height, NOW + 9_000);
            let top = lines(&buf).remove(0);
            top.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });
        assert_eq!(cards, compact, "{width}");
    }
}

#[test]
fn a_short_stall_keeps_the_count_labels_when_the_subject_fits() {
    let s = demo();
    let mut state = UiState::new();
    state.layout.spacing = 2;
    let mut context = ctx(Palette::Mono, false);
    context.waiting = Some(ttam_core::watch::Stall::told("codex:spare", NOW));
    for width in [35, 39, 40, 48] {
        let buf = render_with(&s, &mut state, &context, width, 10, NOW + 9_000);
        let top = lines(&buf).remove(0);
        assert!(
            top.contains("work 7 wait 2") && top.contains("codex:spare"),
            "{width}: {top}"
        );
    }
}

#[test]
fn a_hidden_filter_keeps_its_text_until_it_is_visible_again() {
    let s = demo();
    for (w, h) in [(19, 24), (80, 4)] {
        let mut state = UiState::new();
        for c in "/api".chars() {
            key(&mut state, &s, KeyCode::Char(c));
        }
        let hidden = text(&render(&s, &mut state, w, h));
        assert!(
            hidden.contains("Esc clear") && !hidden.contains("quit"),
            "{hidden}"
        );
        for code in [KeyCode::Char('q'), KeyCode::Backspace, KeyCode::Enter] {
            assert_eq!(key(&mut state, &s, code), InputResult::Ignored);
        }
        assert!(text(&render(&s, &mut state, 80, 24)).contains("api▏"));
        render(&s, &mut state, w, h);
        key(&mut state, &s, KeyCode::Esc);
        assert!(text(&render(&s, &mut state, w, h)).contains("q quit"));
        assert_eq!(key(&mut state, &s, KeyCode::Char('q')), InputResult::Quit);
    }
}

#[test]
fn a_key_read_during_a_resize_cannot_edit_the_restored_filter() {
    let s = demo();
    let ctx = ctx(Palette::Dark, false);
    let q = press(KeyCode::Char('q'));
    for drew_summary in [true, false] {
        let mut state = UiState::new();
        for c in "/api".chars() {
            key(&mut state, &s, KeyCode::Char(c));
        }
        render(&s, &mut state, 80, 24);
        if drew_summary {
            render(&s, &mut state, 19, 4);
        } else {
            // Only the restored size came through.
            state.resized();
        }
        let read = Instant::now();
        assert_eq!(send_at(&mut state, &s, q, read), InputResult::Ignored);

        // The input loop may drain the key only after the next draw.
        let restored = read + Duration::from_secs(1);
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        draw(&mut buf, area, &s, &mut state, &ctx, NOW);
        state.presented(restored);
        assert_eq!(send_at(&mut state, &s, q, read), InputResult::Ignored);
        assert_eq!(state.filter, "api");

        // An ordinary refresh must not discard a valid edit in flight.
        draw(&mut buf, area, &s, &mut state, &ctx, NOW + 100);
        state.presented(restored + Duration::from_millis(100));
        assert_eq!(send_at(&mut state, &s, q, restored), InputResult::Changed);
        assert_eq!(state.filter, "apiq");
    }
}

#[test]
fn the_smallest_view_still_warns_about_last_scan_counts() {
    let s = demo();
    let context = ctx(Palette::Mono, false);
    for (w, h) in [(12, 4), (19, 10), (80, 4), (1, 1)] {
        let buf = render_with(&s, &mut UiState::new(), &context, w, h, NOW + 9_000);
        let top = lines(&buf).remove(0);
        assert!(
            top.contains(if w == 1 { "!" } else { "stale 9s" }),
            "{w}: {top}"
        );
    }
}

#[test]
fn stale_snapshots_turn_the_clock_and_border_red_until_fresh() {
    let s = demo();
    let theme = Theme::new(Palette::Dark);
    let buf = render_with(
        &s,
        &mut UiState::without_timeline(),
        &ctx(Palette::Dark, false),
        120,
        30,
        NOW + 9_000,
    );
    assert!(text(&buf).contains("● stale 9s"), "{}", text(&buf));
    // The table's corner, under PLAN.
    let corner = |buf: &Buffer| {
        let y = lines(buf).iter().position(|l| l.contains("STATE")).unwrap() as u16 - 1;
        assert_eq!(buf[(1, y)].symbol(), "╭");
        theme.role_of(buf[(1, y)].fg)
    };
    assert_eq!(corner(&buf), Some(Role::Red));
    let fresh = render(&s, &mut UiState::without_timeline(), 120, 30);
    assert!(!text(&fresh).contains("stale"));
    assert_eq!(corner(&fresh), Some(Role::Track));
}

#[test]
fn first_collection_empty_and_no_match_states() {
    let mut empty = demo();
    empty.agents.clear();
    empty.resources.clear();
    let mut first = Snapshot::empty();
    first.captured_at_ms = NOW;
    for (w, h) in [(100, 24), (60, 20)] {
        let t = text(&render(&first, &mut UiState::without_timeline(), w, h));
        assert!(t.contains("collecting") && !t.contains('╭'), "{t}");
        let buf = render(&empty, &mut UiState::without_timeline(), w, h);
        let t = text(&buf);
        // The providers' names where they fit.
        let named = no_sessions();
        let expected = if named.chars().count() <= usize::from(w) - 4 {
            named
        } else {
            "No sessions found.".to_owned()
        };
        assert!(t.contains(&expected), "{t}");
        let all = lines(&buf);
        let top = all.iter().position(|l| l.contains("STATE")).unwrap() - 1;
        let bottom = top + all[top..].iter().position(|l| l.contains('╰')).unwrap();
        assert_eq!(bottom - top + 1, 5, "the empty table card is 5 lines\n{t}");
        let mut state = UiState::without_timeline();
        state.filter = "zz".into();
        let t = text(&render(&demo(), &mut state, w, h));
        assert!(t.contains("No sessions match \"zz\""), "{t}");
    }
    let t = text(&render(&empty, &mut UiState::without_timeline(), 36, 10));
    assert!(t.contains("No sessions found.") && !t.contains('╭'), "{t}");
    let mut state = UiState::without_timeline();
    state.filter = "e".into();
    let t = text(&render(&demo(), &mut state, 24, 8));
    assert!(t.contains("filter \"e\""), "{t}");
}

#[test]
fn every_palette_is_legible_and_paints_no_background() {
    let s = demo();
    for palette in [Palette::Dark, Palette::Light, Palette::Ansi, Palette::Mono] {
        let theme = Theme::new(palette);
        let mut state = UiState::new();
        select(&mut state, &s, "Garden planner");
        let buf = render_with(&s, &mut state, &ctx(palette, false), 120, 30, NOW);
        let selected_y = lines(&buf)
            .iter()
            .position(|l| l.contains("Garden planner"))
            .unwrap() as u16;
        let footer_y = buf.area.height - 1;
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let cell = &buf[(x, y)];
                // Footer key caps are the only other fill, in truecolor only.
                let keycap = y == footer_y
                    && theme.keycap_bg().is_some()
                    && cell.bg == theme.keycap_bg().unwrap();
                if y != selected_y && !keycap {
                    assert_eq!(cell.bg, Color::Reset, "{palette:?} background at {x},{y}");
                    assert!(
                        !cell.modifier.contains(Modifier::REVERSED),
                        "{palette:?} reverse at {x},{y}"
                    );
                }
                if palette == Palette::Mono {
                    assert_eq!(cell.fg, Color::Reset, "NO_COLOR paints a color at {x},{y}");
                }
            }
        }
        assert!(
            selected_line(&buf).is_some_and(|line| line.contains("Garden planner")),
            "{palette:?}"
        );
    }
}

#[test]
fn each_panel_closes_with_its_own_key() {
    let s = demo();
    for (open, close) in [
        ('E', 'E'),
        ('W', 'W'),
        ('W', 'E'),
        ('U', 'U'),
        ('C', 'C'),
        ('R', 'R'),
        ('P', 'P'),
    ] {
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char(open));
        assert_ne!(state.panel, Panel::None, "{open}");
        key(&mut state, &s, KeyCode::Char(close));
        assert_eq!(state.panel, Panel::None, "{open} {close}");
    }
}

#[test]
fn key_releases_and_repeats_are_filtered() {
    let s = demo();
    let mut state = UiState::new();
    let keys = KeyContext {
        view: &export::context(Palette::Dark, LiveUsage::default()),
        refresh: None,
        at_ms: NOW,
    };
    let release = KeyEvent {
        kind: KeyEventKind::Release,
        ..press(KeyCode::Char('q'))
    };
    assert_eq!(state.key(release, &s, &keys), InputResult::Ignored);
    let repeat = KeyEvent {
        kind: KeyEventKind::Repeat,
        ..press(KeyCode::Char('e'))
    };
    assert_eq!(state.key(repeat, &s, &keys), InputResult::Ignored);
    let repeat_down = KeyEvent {
        kind: KeyEventKind::Repeat,
        ..press(KeyCode::Down)
    };
    assert_eq!(state.key(repeat_down, &s, &keys), InputResult::Changed);
    let repeat_w = KeyEvent {
        kind: KeyEventKind::Repeat,
        ..press(KeyCode::Char('w'))
    };
    assert_eq!(state.key(repeat_w, &s, &keys), InputResult::Changed);
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(state.key(ctrl_c, &s, &keys), InputResult::Quit);
    assert_eq!(
        state.key(press(KeyCode::Char('q')), &s, &keys),
        InputResult::Quit
    );
    // In the filter it is a letter, which does not repeat.
    key(&mut state, &s, KeyCode::Char('/'));
    assert_eq!(state.key(repeat_w, &s, &keys), InputResult::Ignored);
}
