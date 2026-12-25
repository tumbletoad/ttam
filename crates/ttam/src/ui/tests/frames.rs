use super::*;

#[test]
fn golden_frames_match() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/frames");
    let bless = std::env::var_os("TTAM_BLESS").is_some();
    let mut failures = Vec::new();
    for scenario in export::scenarios().into_iter().filter(|s| s.golden) {
        let buf = export::render(&scenario);
        for (ext, actual) in [
            ("txt", export::text(&buf)),
            ("styles", export::style_map(&buf, scenario.palette)),
        ] {
            let path = dir.join(format!("{}.{ext}", scenario.name));
            if bless {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(&path, &actual).unwrap();
                continue;
            }
            match std::fs::read_to_string(&path) {
                Ok(expected) if expected.replace('\r', "") == actual => {}
                Ok(_) => failures.push(format!("{} differs", path.display())),
                Err(_) => failures.push(format!("{} is missing", path.display())),
            }
        }
    }
    assert!(
        failures.is_empty(),
        "golden frames changed; review with `cargo run --example render_frames` and refresh with TTAM_BLESS=1 cargo test golden:\n{}",
        failures.join("\n")
    );
}

#[test]
fn automatic_timeline_yields_to_session_columns_until_the_user_chooses() {
    let s = demo();
    let mut state = UiState::new();
    for width in [80, 100, 120, 160, 179, 180, 208, 100] {
        let buf = render(&s, &mut state, width, 40);
        let columns = header(&buf);
        assert!(
            columns.contains("MODEL") && columns.contains("CONTEXT"),
            "{width}: {columns}"
        );
        assert_eq!(columns.contains("60m"), width >= 180, "{width}: {columns}");
    }
    for (enabled, widths) in [(true, [100, 200, 80]), (false, [80, 200, 100])] {
        key(&mut state, &s, KeyCode::Char('t'));
        for w in widths {
            let frame = render(&s, &mut state, w, 30);
            assert_eq!(header(&frame).contains("60m"), enabled, "{}", text(&frame));
        }
    }
}

#[test]
fn model_effort_uses_spare_cells_without_costing_a_column() {
    let mut s = demo();
    for agent in &mut s.agents {
        agent.model = Some("gpt-6.3-astra".into());
        agent.effort = Some("persistent".into());
    }
    let mut short = s.clone();
    for agent in &mut short.agents {
        agent.effort = Some("xhigh".into());
    }
    for width in [80, 100, 120, 160, 180, 200, 240, 320] {
        let frame = render(&s, &mut UiState::new(), width, 40);
        let baseline = render(&short, &mut UiState::new(), width, 40);
        let table = text(&frame);
        assert_eq!(
            header(&frame).split_whitespace().collect::<Vec<_>>(),
            header(&baseline).split_whitespace().collect::<Vec<_>>(),
            "{width}"
        );
        assert!(
            table.contains("gpt-6.3-astra·pers.") || table.contains("gpt-6.3-astra·persistent"),
            "{width}: {table}"
        );
        if width == 80 {
            assert!(table.contains("gpt-6.3-astra·pers."), "{table}");
        }
        if width == 320 {
            assert!(table.contains("gpt-6.3-astra·persistent"), "{table}");
        }
    }
}

#[test]
fn default_table_keeps_model_and_context_on_a_laptop_and_skips_empty_history() {
    let frame = text(&render(&demo(), &mut UiState::new(), 100, 24));
    let header = frame.lines().find(|line| line.contains("STATE")).unwrap();
    assert!(
        header.contains("MODEL") && header.contains("CONTEXT") && !header.contains("60m"),
        "{frame}"
    );
    let mut empty = demo();
    empty.agents.clear();
    let frame = text(&render(&empty, &mut UiState::new(), 200, 40));
    assert!(
        frame.contains("╭ AGENTS") && !frame.contains("WORKED"),
        "{frame}"
    );
}

/// The picture leaves a few rows out.
#[test]
fn the_readme_shows_the_dashboard_as_it_is() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../README.md");
    let readme = std::fs::read_to_string(path).unwrap();
    let picture = readme.lines().skip_while(|line| *line != "```text").skip(1);
    let picture: Vec<&str> = picture.take_while(|line| *line != "```").collect();
    assert!(!picture.is_empty(), "README.md has no picture");
    let frame = text(&render(&demo(), &mut UiState::new(), 100, 30));
    let mut drawn = frame.lines().map(str::trim_end);
    for line in picture {
        assert!(
            drawn.any(|other| other == line),
            "README.md shows a line that TTAM does not draw, or not there:\n{line}\n{frame}"
        );
    }
}

#[test]
fn every_scenario_frame_keeps_layout_invariants() {
    for scenario in export::scenarios() {
        let buf = export::render(&scenario);
        if scenario.name.contains("kill") {
            // The dialog covers parts of the cards under it.
            assert_kill_frame(&buf, &scenario.name);
            continue;
        }
        let main = !scenario.name.contains("usage")
            && !scenario.name.contains("details")
            && !scenario.name.contains("help")
            && !scenario.name.contains("settings");
        assert_invariants(&buf, &scenario.name, main);
    }
}

#[test]
fn tiny_and_odd_sizes_never_panic_and_stay_in_bounds() {
    let snapshots = [demo(), Snapshot::empty(), overflow_at(NOW, 30)];
    for snapshot in &snapshots {
        for w in [0u16, 1, 2, 5, 10, 19, 20, 24, 39, 40, 41, 60, 80, 100, 120] {
            for h in [0u16, 1, 2, 3, 4, 5, 8, 11, 12, 13, 20, 24] {
                for steps in [
                    vec![],
                    vec![KeyCode::Char('?')],
                    vec![KeyCode::Char('E')],
                    vec![KeyCode::Char('U')],
                    vec![KeyCode::Char('t')],
                    vec![KeyCode::Char('C')],
                    vec![KeyCode::Down],
                    vec![KeyCode::Down, KeyCode::Enter],
                    // Every pane at once, and none but the table.
                    vec![KeyCode::Down, KeyCode::Char('h'), KeyCode::Char('c')],
                    vec![KeyCode::Char('p'), KeyCode::Char('e')],
                    vec![KeyCode::Char('s')],
                    vec![KeyCode::Char('s'), KeyCode::End, KeyCode::Up],
                    vec![KeyCode::Char('s'), KeyCode::Char('?')],
                ] {
                    let mut state = UiState::new();
                    for code in steps {
                        key(&mut state, snapshot, code);
                    }
                    let buf = render(snapshot, &mut state, w, h);
                    if w > 0 && h > 0 {
                        assert_complete_cards(&buf, &format!("{w}x{h}"));
                    }
                }
            }
        }
    }
}

#[test]
fn frame_matrix_meets_the_audit_row_and_column_targets() {
    let s = claude_and_codex();
    let frame = |w, h| {
        let mut state = UiState::without_timeline();
        if h <= 30 {
            state.shown.plan = false;
            state.shown.events = false;
            state.shown.resources = false;
        }
        render(&s, &mut state, w, h)
    };

    let f = frame(200, 50);
    let t = text(&f);
    assert_eq!(visible_names(&f), 14, "200x50\n{t}");
    for col in [
        "STATE", "SURFACE", "AGENT", "LAST", "CONTEXT", "MODEL", "CPU", "PROJECT", "MEM", "UP",
        "PID",
    ] {
        assert!(header(&f).contains(col), "200x50 lacks {col}\n{t}");
    }
    for part in ["PLAN", "EVENTS", "load 1.34", "08:30:00"] {
        assert!(t.contains(part), "200x50 lacks {part}\n{t}");
    }
    // HELPERS and COVERAGE are hidden by default.
    for part in ["HELPERS", "COVERAGE"] {
        assert!(!t.contains(part), "200x50 shows {part}\n{t}");
    }

    let f = frame(160, 40);
    let t = text(&f);
    assert_eq!(visible_names(&f), 14, "160x40\n{t}");
    // SURFACE outranks UP, MEM and PID, which the default spacing leaves
    // no room for.
    for col in [
        "STATE", "SURFACE", "AGENT", "LAST", "CONTEXT", "MODEL", "PROJECT", "CPU",
    ] {
        assert!(header(&f).contains(col), "160x40 lacks {col}\n{t}");
    }
    for part in ["Edit", "━", "PLAN", "EVENTS"] {
        assert!(t.contains(part), "160x40 lacks {part}\n{t}");
    }

    let f = frame(120, 30);
    let t = text(&f);
    assert_eq!(visible_names(&f), 14, "120x30\n{t}");
    for col in ["STATE", "AGENT", "LAST", "CONTEXT", "MODEL"] {
        assert!(header(&f).contains(col), "120x30 lacks {col}\n{t}");
    }
    // PLAN does not fit: each group line carries its account's week.
    for usage in ["week  36%", "week  71%", "✗ week 100%"] {
        assert!(t.contains(usage), "120x30 group lines lack {usage}\n{t}");
    }

    let f = frame(100, 24);
    let t = text(&f);
    assert_eq!(visible_names(&f), 14, "100x24\n{t}");
    for part in ["LAST", "CONTEXT", "Edit", "MODEL", "week  36%"] {
        assert!(t.contains(part), "100x24 lacks {part}\n{t}");
    }

    let f = frame(80, 24);
    let t = text(&f);
    assert_eq!(visible_names(&f), 14, "80x24\n{t}");
    for part in ["MODEL", "646k", "65%", "week  36%"] {
        assert!(t.contains(part), "80x24 lacks {part}\n{t}");
    }

    let f = frame(60, 20);
    let t = text(&f);
    let table_lines = lines(&f)
        .iter()
        .skip(4)
        .take_while(|line| !line.contains('╰'))
        .count();
    assert!(table_lines >= 12, "60x20 shows {table_lines} lines\n{t}");
    assert!(t.contains("of 17 ↓"), "60x20 scroll indicator\n{t}");
    assert!(header(&f).contains("LAST"), "60x20\n{t}");

    let f = frame(40, 12);
    let t = text(&f);
    assert!(session_rows(&f).len() >= 7, "40x12\n{t}");
    assert!(t.contains("of 17 ↓") && t.contains("work 5"), "40x12\n{t}");
    assert!(!t.contains('╭'), "40x12 is a borderless table\n{t}");

    let f = frame(24, 8);
    let t = text(&f);
    assert!(
        session_rows(&f).len() >= 3 && t.contains("of 17 ↓"),
        "24x8\n{t}"
    );

    for (w, h) in [(20, 5), (10, 3), (1, 1), (0, 0)] {
        let f = frame(w, h);
        assert_invariants(&f, &format!("{w}x{h}"), true);
    }
}

#[test]
fn tree_connectors_reach_grandchildren_at_every_width() {
    let s = demo();
    for (w, h, grandchild) in [
        (200, 50, "│  └─ scout"),
        (120, 30, "   └─ scout"),
        (60, 20, "   └─ scan"),
        (40, 12, "   └─ scan"),
    ] {
        let mut state = UiState::without_timeline();
        state.shown.resources = false;
        let t = text(&render(&s, &mut state, w, h));
        let found = t.contains(grandchild) || t.contains(&grandchild.replace("│", " "));
        assert!(found, "{w}x{h} lacks a depth-2 connector\n{t}");
        assert!(t.contains("├") && t.contains("└"), "{w}x{h}\n{t}");
    }
}

/// The cell at the first occurrence of `needle` on the first line that
/// contains `row`. The demo fixture has no wide characters.
fn cell_at<'b>(buf: &'b Buffer, row: &str, needle: &str) -> &'b ratatui::buffer::Cell {
    let all = lines(buf);
    let y = all
        .iter()
        .position(|l| l.contains(row))
        .unwrap_or_else(|| panic!("no line with {row}\n{}", text(buf)));
    let line = &all[y];
    let byte = line
        .find(needle)
        .unwrap_or_else(|| panic!("no {needle} on {line}"));
    let x = line[..byte].chars().count() as u16;
    &buf[(x, y as u16)]
}

#[test]
fn colors_mark_values_by_their_role() {
    let s = demo();
    let theme = Theme::new(Palette::Dark);
    let buf = render(&s, &mut UiState::without_timeline(), 200, 50);
    let role = |row: &str, needle: &str| theme.role_of(cell_at(&buf, row, needle).fg);
    // Session table.
    assert_eq!(role("ttam-ui", "opus-5.5"), Some(Role::Accent), "model");
    assert_eq!(role("ttam-ui", "+12k"), Some(Role::Green), "output");
    assert_eq!(role("ttam-ui", "━"), Some(Role::Green), "18% meter");
    assert_eq!(role("646k", "━"), Some(Role::Yellow), "65%");
    assert_eq!(role("Release checklist", "━"), Some(Role::Red), "93% meter");
    assert_eq!(role("ttam-ui", "182k"), Some(Role::Text), "tokens");
    assert_eq!(role("ttam-ui", "18%"), Some(Role::Dim), "percent");
    assert_eq!(role("Garden planner", "╌"), Some(Role::Track), "no window");
    assert_eq!(role("Garden planner", "?"), Some(Role::Shade), "unknown %");
    assert_eq!(
        role("ttam-ui", "▄"),
        Some(Role::Provider(Provider::Claude)),
        "Claude CPU"
    );
    assert_eq!(
        role("API documentation", "▂"),
        Some(Role::Provider(Provider::Codex)),
        "Codex CPU"
    );
    assert_eq!(
        role("Port the tile cache", "▂"),
        Some(Role::Provider(Provider::Antigravity)),
        "Antigravity CPU"
    );
    assert_eq!(
        role("Port the tile cache", "╌"),
        Some(Role::Track),
        "no window"
    );
    assert_eq!(role("ttam-ui", "23.4"), Some(Role::Text), "CPU %");
    assert_eq!(role("ttam-ui", "Edit"), Some(Role::Purple), "running tool");
    assert_eq!(
        role("Debug Bluetooth", "shell"),
        Some(Role::Subtle),
        "idle tool"
    );
    assert_eq!(role("ttam-ui", "3s"), Some(Role::Green), "fresh activity");
    assert_eq!(
        role("Garden planner", "~/Projects"),
        Some(Role::Soft),
        "project"
    );
    assert_eq!(role("ttam-ui", "412M"), Some(Role::Soft), "memory");
    assert_eq!(role("ttam-ui", "41230"), Some(Role::Faint), "PID");
    assert_eq!(role("ttam-ui", "1h12"), Some(Role::Subtle), "uptime");
    assert_eq!(
        role("Explore", "Explore"),
        Some(Role::Provider(Provider::Claude)),
        "child type"
    );
    assert_eq!(role("notes", "notes"), Some(Role::Dim), "suspended name");
    let name = cell_at(&buf, "ttam-ui", "ttam-ui");
    assert_eq!(theme.role_of(name.fg), Some(Role::Bright), "agent name");
    assert!(name.modifier.contains(Modifier::BOLD), "agent name weight");
    let description = cell_at(&buf, "Explore", "Audit");
    assert!(!description.modifier.contains(Modifier::BOLD), "subagent");
    assert_eq!(role("646k", "▁"), Some(Role::Track), "idle CPU");
    // Summary bar: dim labels, colored values, a divider before resources.
    assert_eq!(role("agents 12", "working"), Some(Role::Dim));
    assert_eq!(role("agents 12", "7    waiting"), Some(Role::Green));
    assert_eq!(role("agents 12", "2    shell"), Some(Role::Yellow));
    assert_eq!(role("agents 12", "│"), Some(Role::Track));
    assert_eq!(role("agents 12", "38.6%"), Some(Role::Text));
    assert_eq!(role("agents 12", "◆"), Some(Role::Accent));
    // Usage and events.
    assert_eq!(
        role("Max 20x", "Claude Code"),
        Some(Role::Provider(Provider::Claude))
    );
    assert_eq!(role("100%", "━━━━━━━━━━ 100%"), Some(Role::Red), "100%");
    assert_eq!(role("Draft the tile format", "▼"), Some(Role::Red), "ended");
    assert_eq!(
        role("4m  ▲  Claude", "Claude"),
        Some(Role::Provider(Provider::Claude))
    );
    assert_eq!(
        role("Draft the tile format", "Antigravity"),
        Some(Role::Provider(Provider::Antigravity))
    );

    // Color marks values, but greys still dominate.
    let share = export::accent_share(
        &render(&s, &mut UiState::without_timeline(), 160, 40),
        Palette::Dark,
    );
    assert!((0.15..=0.40).contains(&share), "color share {share:.3}");
}

#[test]
fn ansi_keeps_claude_red_on_the_group_and_plan_only() {
    let s = demo();
    let buf = render_with(
        &s,
        &mut UiState::without_timeline(),
        &ctx(Palette::Ansi, false),
        200,
        50,
        NOW,
    );
    for (row, needle, what) in [
        ("CLAUDE CODE", "▍", "group bar"),
        ("CLAUDE CODE", "CLAUDE", "group label"),
        ("Max 20x", "Claude Code", "plan name"),
        ("Release checklist", "━", "93% meter"),
    ] {
        assert_eq!(cell_at(&buf, row, needle).fg, Color::Red, "{what}");
    }
    // Details that are not errors recede to Subtle (default, dim).
    for (row, needle, what) in [
        ("ttam-ui", "▄", "Claude sparkline"),
        ("API documentation", "▂", "Codex sparkline"),
        ("Explore", "Explore", "subagent type"),
        ("4m  ▲  Claude", "Claude", "event provider"),
    ] {
        let cell = cell_at(&buf, row, needle);
        assert_eq!(cell.fg, Color::Reset, "{what}");
        assert!(cell.modifier.contains(Modifier::DIM), "{what}");
    }
    assert_eq!(cell_at(&buf, "646k", "▁").fg, Color::DarkGray, "idle CPU");
}

/// `Map endpoints` is the one subagent of `API documentation`, and both
/// work.
#[test]
fn a_long_silence_of_a_working_session_and_its_subagents_stands_out() {
    let theme = Theme::new(Palette::Dark);
    // `call` and `output` are the minutes since those were counted of the
    // session and of its subagent.
    let look = |own: u64, child: Option<u64>, activity: Activity, [call, output]: [u64; 2]| {
        let mut s = demo();
        for agent in &mut s.agents {
            let minutes = match agent.name.as_str() {
                "API documentation" => {
                    agent.activity = activity;
                    Some(own)
                }
                "Map endpoints" => child,
                _ => continue,
            };
            agent.last_activity_ms = minutes.map(|m| NOW - m * 60_000);
            let counted = &mut agent.usage;
            (counted.context_observed_at_ms, counted.observed_at_ms) = match agent.parent_id {
                None => (Some(NOW - call * 60_000), None),
                Some(_) => (None, Some(NOW - output * 60_000)),
            };
        }
        let mut state = UiState::new();
        let buf = render(&s, &mut state, 160, 40);
        let role = |row: &str, age: String| theme.role_of(cell_at(&buf, row, &age).fg);
        let table = (
            role("API documentation", format!("{own}m")).unwrap(),
            child.map(|m| role("explorer · Map", format!("{m}m")).unwrap()),
        );
        state.filter = "documentation".into();
        key(&mut state, &s, KeyCode::Home);
        key(&mut state, &s, KeyCode::Enter);
        let details = render(&s, &mut state, 160, 40);
        let said = theme.role_of(cell_at(&details, &format!("{own}m ago"), "ago").fg);
        let expected = if table.0 == Role::Orange {
            Role::Orange
        } else {
            Role::Text
        };
        assert_eq!(said, Some(expected), "DETAILS, {own}m {child:?}");
        table
    };
    use Activity::{Idle, Working};
    let (subtle, text, orange) = (Role::Subtle, Role::Text, Role::Orange);
    for (own, child, activity, counted, expected) in [
        (16, Some(17), Working, [18, 19], (orange, Some(orange))),
        // A session that waits for a busy subagent is not silent.
        (16, Some(2), Working, [18, 19], (subtle, Some(text))),
        (2, Some(17), Working, [18, 19], (text, Some(orange))),
        (16, Some(17), Idle, [18, 19], (subtle, Some(orange))),
        // Nor one whose subagent may have done something.
        (16, None, Working, [18, 19], (subtle, None)),
        // A model call or output says that it goes on, and nothing of
        // what it did.
        (16, Some(17), Working, [1, 19], (subtle, Some(orange))),
        (16, Some(17), Working, [18, 1], (subtle, Some(subtle))),
    ] {
        let said = look(own, child, activity, counted);
        assert_eq!(said, expected, "{own}m {child:?} {counted:?}");
    }
}

#[test]
fn help_keys_are_bold_and_states_show_their_colors() {
    let s = demo();
    let theme = Theme::new(Palette::Dark);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('?'));
    let buf = render(&s, &mut state, 100, 60);
    let pgup = cell_at(&buf, "move one page", "PgUp");
    assert_eq!(theme.role_of(pgup.fg), Some(Role::Bright));
    assert!(pgup.modifier.contains(Modifier::BOLD), "key weight");
    for (line, word, role) in [
        ("a turn in progress", "working", Role::Green),
        ("waiting for you", "waiting", Role::Yellow),
        ("shell command you started", "shell", Role::Accent),
        ("loaded and idle", "idle", Role::Dim),
        ("process stopped", "suspended", Role::Purple),
        ("silent for 15 min", "quiet", Role::Orange),
        ("no trustworthy", "unknown", Role::Shade),
    ] {
        let cell = cell_at(&buf, line, word);
        assert_eq!(theme.role_of(cell.fg), Some(role), "{word}");
    }
}

/// The WCAG contrast ratio of two colours.
fn contrast(a: u32, b: u32) -> f64 {
    let luminance = |hex: u32| {
        let channel = |shift: u32| {
            let v = f64::from((hex >> shift) & 0xff) / 255.0;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

#[test]
fn light_roles_keep_their_contrast_and_orange_is_not_claude() {
    let t = Theme::new(Palette::Light);
    let on_page = |hex| contrast(t.ground_hex(Ground::Page), hex);
    for role in [
        Role::Bright,
        Role::Text,
        Role::Soft,
        Role::Subtle,
        Role::Dim,
        Role::Faint,
    ] {
        let ratio = on_page(t.hex(role));
        assert!(ratio >= 4.3, "{role:?} {ratio:.2}");
    }
    for role in roles().filter(|role| role.is_accent()) {
        let ratio = on_page(t.hex(role));
        assert!(ratio >= 4.8, "{role:?} {ratio:.2}");
    }
    let distance = |a: u32, b: u32| {
        [16, 8, 0]
            .iter()
            .map(|&s| {
                let d = f64::from((a >> s) & 0xff) - f64::from((b >> s) & 0xff);
                d * d
            })
            .sum::<f64>()
            .sqrt()
    };
    let apart = distance(t.hex(Role::Orange), t.hex(Role::Provider(Provider::Claude)));
    assert!(
        apart >= 45.0,
        "light orange and Claude are {apart:.0} apart"
    );
}

#[test]
fn every_provider_hue_stands_apart_from_every_other_accent() {
    // CIE L*a*b* from sRGB, D65.
    fn lab(hex: u32) -> [f64; 3] {
        let linear = |shift: u32| {
            let v = f64::from((hex >> shift) & 0xff) / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        let (r, g, b) = (linear(16), linear(8), linear(0));
        let x = (0.4124 * r + 0.3576 * g + 0.1805 * b) / 0.95047;
        let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        let z = (0.0193 * r + 0.1192 * g + 0.9505 * b) / 1.08883;
        let f = |t: f64| {
            if t > 0.008856 {
                t.cbrt()
            } else {
                7.787 * t + 16.0 / 116.0
            }
        };
        [
            116.0 * f(y) - 16.0,
            500.0 * (f(x) - f(y)),
            200.0 * (f(y) - f(z)),
        ]
    }
    let distance = |a: u32, b: u32| {
        let (a, b) = (lab(a), lab(b));
        (0..3).map(|i| (a[i] - b[i]).powi(2)).sum::<f64>().sqrt()
    };
    for palette in [Palette::Dark, Palette::Light] {
        let t = Theme::new(palette);
        for provider in Provider::ALL {
            let own = Role::Provider(provider);
            for other in roles().filter(|r| r.is_accent() && *r != own) {
                let apart = distance(t.hex(own), t.hex(other));
                // Claude's orange and the red of errors are the closest
                // pair, at 16.5 on light.
                assert!(apart >= 16.0, "{palette:?} {own:?} {other:?} {apart:.1}");
            }
        }
        // Every provider after the first two keeps clear of every other
        // hue.
        for later in Provider::ALL.into_iter().skip(2).map(Role::Provider) {
            for other in roles().filter(|r| r.is_accent() && *r != later) {
                let apart = distance(t.hex(later), t.hex(other));
                assert!(apart >= 30.0, "{palette:?} {later:?} {other:?} {apart:.1}");
            }
        }
        // With the terminal's own colors, as the review frames paint
        // them, the providers keep clearly apart from each other.
        let ansi = Theme::new(Palette::Ansi);
        let hex = |provider: Provider| {
            let color = ansi.color(Role::Provider(provider)).expect("a color");
            let hex = export::ansi_hex(color, palette == Palette::Dark).expect("a hex");
            hex_value(hex)
        };
        for a in Provider::ALL {
            for b in Provider::ALL.into_iter().filter(|&b| b != a) {
                let apart = distance(hex(a), hex(b));
                assert!(apart >= 50.0, "ANSI {palette:?} {a:?} {b:?} {apart:.1}");
            }
        }
    }
}

#[test]
fn every_role_has_its_own_style_letter() {
    let letters: Vec<char> = roles().map(Role::letter).collect();
    let unique: std::collections::HashSet<_> = letters.iter().collect();
    assert_eq!(unique.len(), letters.len(), "{letters:?}");
}

/// The custom properties of the web theme's dark and its light block.
fn web_theme_blocks(css: &str) -> [(Palette, HashMap<String, String>); 2] {
    let declarations = |block: &str| {
        let mut found = HashMap::new();
        for line in block.lines() {
            let Some((name, value)) = line
                .trim()
                .strip_suffix(';')
                .and_then(|l| l.split_once(": "))
            else {
                continue;
            };
            if name.starts_with("--") {
                let earlier = found.insert(name.to_owned(), value.to_owned());
                assert!(earlier.is_none(), "{name} twice");
            }
        }
        found
    };
    let (dark, light) = css
        .split_once("@media (prefers-color-scheme: light) {")
        .expect("a light block");
    let dark = &dark[dark.find(":root {").expect("a dark block")..];
    let light = &light[light.find(":root {").expect("a light :root")..];
    let close = |block: &str| block[..block.find('}').unwrap()].to_owned();
    [
        (Palette::Dark, declarations(&close(dark))),
        (Palette::Light, declarations(&close(light))),
    ]
}

fn hex_value(value: &str) -> u32 {
    let digits = value.strip_prefix('#').filter(|d| d.len() == 6);
    u32::from_str_radix(digits.unwrap_or_else(|| panic!("{value}")), 16).unwrap()
}

/// The colour a property of one theme block resolves to.
fn resolved(declared: &HashMap<String, String>, property: &str) -> Option<u32> {
    let value = declared.get(property)?;
    match value.strip_prefix("var(").and_then(|v| v.strip_suffix(')')) {
        Some(target) => resolved(declared, target),
        None => Some(hex_value(value)),
    }
}

#[test]
fn web_theme_has_a_text_colour_for_every_role_the_terminal_writes_text_in() {
    let css = web_theme_css();
    let blocks = web_theme_blocks(&css);
    let theme = Theme::new(Palette::Dark);
    // Box drawing and block elements are the terminal's lines, bars and
    // tracks. Every other glyph is text.
    let is_line = |symbol: &str| {
        symbol
            .chars()
            .all(|c| c.is_whitespace() || ('\u{2500}'..='\u{259f}').contains(&c))
    };
    let mut written = Vec::new();
    for (width, height) in [(200, 50), (120, 30), (80, 24)] {
        let buf = render(&demo(), &mut UiState::new(), width, height);
        for cell in buf.content() {
            if !is_line(cell.symbol())
                && let Some(role) = theme.role_of(cell.fg)
                && !written.contains(&role)
            {
                written.push(role);
            }
        }
    }
    assert!(written.contains(&Role::Faint), "the PIDs: {written:?}");
    assert!(
        written.contains(&Role::Shade),
        "the placeholders: {written:?}"
    );
    for role in written {
        let property = format!("--fg-{}", role.page_name());
        for (palette, declared) in &blocks {
            let text = resolved(declared, &property)
                .unwrap_or_else(|| panic!("{palette:?} has no {property}"));
            let ratio = contrast(text, Theme::new(*palette).ground_hex(Ground::Page));
            assert!(ratio >= 4.5, "{palette:?} {property}: {ratio:.2}");
        }
    }
}

#[test]
fn web_theme_gives_every_role_and_provider_the_terminal_colour() {
    let css = web_theme_css();
    let blocks = web_theme_blocks(&css);
    for (palette, declared) in &blocks {
        let theme = Theme::new(*palette);
        assert_eq!(
            declared.get("--bg-page").map(|v| hex_value(v)),
            Some(theme.ground_hex(Ground::Page)),
            "{palette:?}"
        );
        for role in roles() {
            let Some(Color::Rgb(r, g, b)) = theme.color(role) else {
                panic!("{palette:?} {role:?} is not truecolor");
            };
            let drawn = u32::from_be_bytes([0, r, g, b]);
            let property = role.page_property();
            assert_eq!(
                declared.get(&property).map(|v| hex_value(v)),
                Some(drawn),
                "{palette:?} {property}"
            );
        }
    }
    // An element with a provider's id takes that provider's own colour.
    for provider in Provider::ALL {
        let selector = format!("[data-provider=\"{}\"] {{", provider.id());
        let rule = &css[css.find(&selector).unwrap_or_else(|| panic!("{css}"))..];
        let property = rule
            .split_once("--provider: var(")
            .and_then(|(_, rest)| rest.split_once(");"))
            .map(|(name, _)| name)
            .unwrap_or_else(|| panic!("{rule}"));
        for (palette, declared) in &blocks {
            let colour = &provider.spec().colour;
            let expected = if *palette == Palette::Light {
                colour.light
            } else {
                colour.dark
            };
            assert_eq!(
                declared.get(property).map(|v| hex_value(v)),
                Some(expected),
                "{palette:?} {provider:?}"
            );
        }
    }
}

#[test]
fn web_theme_has_no_colour_outside_the_role_table() {
    let css = web_theme_css();
    let blocks = web_theme_blocks(&css);
    let mut table = HashSet::new();
    for palette in [Palette::Dark, Palette::Light] {
        let theme = Theme::new(palette);
        table.insert(theme.ground_hex(Ground::Page));
        table.extend(roles().map(|role| theme.hex(role)));
    }
    let mut values = 0;
    for line in css.lines() {
        let Some((name, value)) = line
            .trim()
            .strip_suffix(';')
            .and_then(|l| l.split_once(": "))
        else {
            assert!(
                line.trim().is_empty()
                    || line.trim_end().ends_with('{')
                    || line.trim() == "}"
                    || line.starts_with("/*")
                    || line.trim_end().ends_with("*/"),
                "{line}"
            );
            continue;
        };
        values += 1;
        match (
            name.trim(),
            value.strip_prefix("var(").and_then(|v| v.strip_suffix(')')),
        ) {
            ("color-scheme", _) => assert!(["dark", "light"].contains(&value), "{line}"),
            (_, Some(property)) => assert!(
                blocks.iter().all(|(_, d)| d.contains_key(property)),
                "{line}"
            ),
            _ => assert!(table.contains(&hex_value(value)), "{line}"),
        }
    }
    assert!(values > 2 * roles().count(), "{css}");
    assert_eq!(css, web_theme_css(), "the same text every time");
}

#[test]
fn web_theme_text_and_marks_reach_their_contrast_on_every_page_background() {
    let css = web_theme_css();
    for (palette, declared) in web_theme_blocks(&css) {
        let grounds: Vec<(&String, u32)> = declared
            .iter()
            .filter(|(name, _)| name.starts_with("--bg-"))
            .map(|(name, value)| (name, hex_value(value)))
            .collect();
        assert!(!grounds.is_empty(), "{palette:?}");
        for name in declared.keys() {
            let bound = if name.starts_with("--fg-") {
                4.5
            } else if name.starts_with("--mark-") {
                3.0
            } else {
                continue;
            };
            let colour = resolved(&declared, name).unwrap_or_else(|| panic!("{name}"));
            for (ground, fill) in &grounds {
                let ratio = contrast(colour, *fill);
                assert!(
                    ratio >= bound,
                    "{palette:?} {name} on {ground}: {ratio:.2} under {bound}"
                );
            }
        }
    }
}

#[test]
fn the_table_gives_up_width_in_shrink_order() {
    let mut no_tool = demo();
    no_tool.agents.iter_mut().for_each(|a| a.last_tool = None);
    let mut bare = demo();
    bare.agents.iter_mut().for_each(|a| {
        a.model = None;
        a.project = None;
        a.usage.context_tokens = None;
        a.shared_with = None;
    });
    for snapshot in [
        demo(),
        ttam_core::demo::wide_at(NOW),
        overflow_at(NOW, 30),
        no_tool,
        bare,
    ] {
        let view = View::build(&snapshot, "", NOW);
        for spacing in 0..=2 {
            let plan_at = |inner| plan_columns(&view, &ctx(Palette::Dark, false), inner, spacing);
            // The visible parts in the order they can give way.
            // A narrower table can only remove a prefix of this list.
            let visible = |plan: &ColumnPlan| {
                let has = |col| plan.width(col) > 0;
                [
                    ("PID", has(Col::Pid)),
                    ("UP", has(Col::Up)),
                    ("MEM", has(Col::Mem)),
                    ("SURFACE", has(Col::Surface)),
                    ("PROJECT", has(Col::Project)),
                    ("CPU", has(Col::Cpu)),
                    ("output delta", plan.ctx.delta),
                    ("context meter", plan.ctx.meter),
                    ("last tool", plan.tool),
                    ("MODEL", has(Col::Model)),
                    ("CONTEXT", has(Col::Context)),
                    ("state word", plan.state != StateMode::Mark),
                    ("LAST", has(Col::Last)),
                ]
                .into_iter()
                .filter_map(|(part, shown)| shown.then_some(part))
                .collect::<Vec<_>>()
            };
            let mut before = visible(&plan_at(400));
            for inner in (0..400).rev() {
                let plan = plan_at(inner);
                for col in [Col::State, Col::Agent] {
                    assert!(plan.width(col) > 0, "{col:?} at {inner}");
                }
                let after = visible(&plan);
                assert!(
                    before.ends_with(&after),
                    "width {inner}, spacing {spacing}: {before:?} -> {after:?}"
                );
                before = after;
            }
            assert!(before.is_empty(), "spacing {spacing}: {before:?}");
        }
    }
}

#[test]
fn visible_columns_always_follow_the_requested_order() {
    let order = [
        "STATE", "SURFACE", "AGENT", "PROJECT", "MODEL", "CONTEXT", "LAST", "UP", "CPU", "MEM",
        "PID",
    ];
    for snapshot in [demo(), overflow_at(NOW, 30)] {
        let view = View::build(&snapshot, "", NOW);
        for inner in 0..=300 {
            let plan = plan_columns(&view, &ctx(Palette::Dark, false), inner, 0);
            let ranks: Vec<usize> = plan
                .cols
                .iter()
                .map(|(c, _)| COLUMN_ORDER.iter().position(|o| o == c).unwrap())
                .collect();
            assert!(ranks.windows(2).all(|w| w[0] < w[1]), "{inner}: {ranks:?}");
        }
        for w in 41..=240 {
            let buf = render(&snapshot, &mut UiState::without_timeline(), w, 40);
            let ranks: Vec<usize> = header(&buf)
                .split_whitespace()
                .filter_map(|word| order.iter().position(|o| *o == word))
                .collect();
            assert!(
                ranks.windows(2).all(|w| w[0] < w[1]),
                "{w} columns: {}",
                header(&buf)
            );
        }
    }
    let wide = header(&render(&demo(), &mut UiState::without_timeline(), 200, 50));
    let words: Vec<&str> = wide
        .split_whitespace()
        .filter(|w| order.contains(w))
        .collect();
    assert_eq!(words, order, "{wide}");
    assert!(wide.contains("LAST ACTIVITY"), "{wide}");
}

#[test]
fn surface_has_its_own_column_and_leaves_the_agent_cell() {
    let s = demo();
    let buf = render(&s, &mut UiState::without_timeline(), 200, 50);
    let all = lines(&buf);
    let row = |name: &str| {
        all.iter()
            .find(|l| l.contains(name))
            .unwrap_or_else(|| panic!("no {name}\n{}", text(&buf)))
            .clone()
    };
    let columns = header(&buf);
    let start = |line: &str, needle: &str| line.find(needle).map(|b| line[..b].chars().count());
    // The surface sits in its column, before the name, never after it.
    for (name, surface) in [
        ("ttam-ui", "T3 Code"),
        ("sdk-docs-6f", "SDK"),
        ("Garden planner", "CLI"),
        ("Old migration plan", "app-server"),
        ("API documentation", "T3 Code"),
        ("Fix the flaky upload test", "CLI"),
        ("Port the tile cache to Rust", "T3 Code"),
    ] {
        let line = row(name);
        assert_eq!(start(&line, surface), start(&columns, "SURFACE"), "{line}");
        assert!(start(&line, surface) < start(&line, name), "{line}");
        assert!(
            !line[line.find(name).unwrap()..].contains(surface),
            "{line}"
        );
    }
    // Children repeat no surface: the explorer runs where its parent does.
    let explorer = row("explorer · Map endpoints");
    assert!(!explorer.contains("T3 Code"), "{explorer}");
    let reviewer = row("Reviewer · Review the cache");
    assert!(!reviewer.contains("T3 Code"), "{reviewer}");
    // Its width is that of the longest value shown, "app-server".
    assert_eq!(
        start(&columns, "AGENT").unwrap() - start(&columns, "SURFACE").unwrap(),
        10 + GAP + usize::from(LayoutSettings::default().spacing),
        "{columns}"
    );
    // DETAILS names the surface and its evidence.
    let mut state = UiState::without_timeline();
    state.selected_id = Some("codex-work-api".into());
    let details = text(&render(&s, &mut state, 200, 58));
    assert!(
        details.contains(r#"surface   T3 Code · Codex thread row originator "T3 Code""#),
        "{details}"
    );

    // A child with its own surface shows it.
    let mut own = demo();
    own.agents
        .iter_mut()
        .find(|a| a.id == "codex-work-api-explorer")
        .unwrap()
        .surface = Some("exec".into());
    let line = lines(&render(&own, &mut UiState::without_timeline(), 200, 50))
        .into_iter()
        .find(|l| l.contains("explorer · Map endpoints"))
        .unwrap();
    assert!(line.contains("exec"), "{line}");

    // Without any surface the column is gone, and unknown roots show —.
    let mut none = demo();
    for agent in &mut none.agents {
        agent.surface = None;
    }
    let buf = render(&none, &mut UiState::without_timeline(), 200, 50);
    assert!(!header(&buf).contains("SURF"), "{}", text(&buf));
    let mut one = demo();
    for agent in &mut one.agents {
        if agent.id != "claude-ttam-ui" {
            agent.surface = None;
        }
    }
    let buf = render(&one, &mut UiState::without_timeline(), 200, 50);
    assert!(header(&buf).contains("SURFACE"), "{}", text(&buf));
    let notes = lines(&buf)
        .into_iter()
        .find(|l| l.contains(" notes "))
        .unwrap();
    let columns = header(&buf);
    assert_eq!(
        notes.find('—').map(|b| notes[..b].chars().count()),
        columns
            .find("SURFACE")
            .map(|b| columns[..b].chars().count()),
        "{notes}"
    );

    // Short values only: the column takes the short header.
    let mut short = demo();
    for agent in &mut short.agents {
        agent.surface = agent.surface.take().map(|_| "cli".into());
    }
    let columns = header(&render(&short, &mut UiState::without_timeline(), 200, 50));
    assert!(
        columns.contains("SURF ") && !columns.contains("SURFACE"),
        "{columns}"
    );
}

#[test]
fn surface_is_dropped_after_pid_up_and_mem_and_before_project_and_agent() {
    let c = ctx(Palette::Dark, false);
    for snapshot in [demo(), ttam_core::demo::wide_at(NOW)] {
        let view = View::build(&snapshot, "", NOW);
        let mut seen_without = false;
        for inner in (40..=320).rev() {
            let plan = plan_columns(&view, &c, inner, 0);
            let has = |col| plan.cols.iter().any(|(c, _)| *c == col);
            if has(Col::Mem) || has(Col::Up) || has(Col::Pid) {
                assert!(has(Col::Surface), "{inner}: {:?}", plan.cols);
            }
            if has(Col::Surface) {
                // PROJECT goes after SURFACE, and until both are gone
                // AGENT gives no more than what STATE's time takes.
                assert!(
                    has(Col::Project) && plan.width(Col::Agent) >= 20,
                    "{inner}: {:?}",
                    plan.cols
                );
            } else {
                seen_without = true;
            }
        }
        assert!(seen_without, "narrow tables drop SURFACE");
        // SURFACE shows at 160 columns, where UP and PID are gone.
        let plan = plan_columns(&view, &c, 156, 0);
        assert!(plan.cols.iter().any(|(c, _)| *c == Col::Surface));
    }
}

/// STATE's time costs no column its place, also with short tool names or
/// none. MODEL can share a narrow table with a 16-cell name. Other
/// columns wait for 22 cells, or beside UP and PID up to 28.
#[test]
fn a_states_time_takes_no_column_away() {
    let s = demo();
    let mut no_tools = s.clone();
    for agent in &mut no_tools.agents {
        agent.last_tool = None;
    }
    let c = ctx(Palette::Dark, false);
    let filters = ["", "codex", "ttam-ui", "antigravity"].map(|filter| (&s, filter));
    for (s, filter) in filters.into_iter().chain([(&no_tools, "")]) {
        let view = View::build(s, filter, NOW);
        let mut narrower = plan_columns(&view, &c, 60, 1);
        let mut came = 0;
        for inner in 61..=330 {
            let plan = plan_columns(&view, &c, inner, 1);
            for &(col, _) in &plan.cols {
                if narrower.width(col) > 0 {
                    continue;
                }
                came += 1;
                let names = plan.width(Col::Agent) + plan.state.time();
                let most = if matches!(col, Col::Up | Col::Pid) {
                    28
                } else {
                    22
                };
                assert!(
                    plan.state.time() > 0
                        && (if col == Col::Model { 16 } else { 22 }..=most).contains(&names),
                    "{filter:?} {col:?} at {inner}: {:?}",
                    plan.cols
                );
            }
            narrower = plan;
        }
        assert_eq!(came, 7, "{filter:?}: every optional column comes");
    }
}

#[test]
fn once_names_the_surface() {
    let s = demo();
    let once = format_once(&s);
    let line = once.lines().find(|l| l.contains("ttam-ui")).unwrap();
    assert!(line.contains("surface T3 Code"), "{line}");
    let explorer = once.lines().find(|l| l.contains("Map endpoints")).unwrap();
    assert!(!explorer.contains("surface"), "{explorer}");
}

#[test]
fn summary_bar_keeps_generous_gaps_and_degrades_in_order() {
    // Without extra spacing, where the gaps narrow before items go.
    // `spacing_widens_every_column_gap_and_the_top_bar` covers +1 and +2.
    let s = demo();
    let zero = LayoutSettings {
        spacing: 0,
        ..LayoutSettings::default()
    };
    let first = |w, h| lines(&render_layout(&s, zero.clone(), &[], w, h)).remove(0);
    let widest = first(220, 50);
    assert!(
        widest.starts_with(
            "  ◆ Agent Monitor   agents 12   working 7   waiting 2   shell 1   failed 1   idle 3   suspended 1"
        ),
        "{widest}"
    );
    let wide = first(200, 50);
    assert!(
        wide.starts_with(
            "  ◆   agents 12   working 7   waiting 2   shell 1   failed 1   idle 3   suspended 1"
        ),
        "{wide}"
    );
    assert!(
        wide.contains("subagents 5   │   cpu 38.6%   mem 2.5G   load 1.34 2.31 6.54"),
        "{wide}"
    );
    assert!(wide.ends_with("demo-host   ● 08:30:00  "), "{wide}");
    // The brand goes first, then the host and load; the gaps narrow before
    // any count or the machine's CPU is dropped.
    let mid = first(160, 40);
    assert!(!mid.contains("demo-host") && !mid.contains("load"), "{mid}");
    assert!(mid.contains("  │  cpu 38.6%  mem 2.5G"), "{mid}");
    let narrow = first(120, 30);
    assert!(
        !narrow.contains("Agent Monitor") && narrow.contains("  │  cpu 38.6%"),
        "{narrow}"
    );
    assert!(
        !narrow.contains("quiet") && !narrow.contains("unknown"),
        "{narrow}"
    );
    for w in 20..=240u16 {
        let line = first(w, 30);
        assert_eq!(tw(&line), w as usize);
        assert!(line.contains('●'), "{w}: {line}");
        assert!(line.contains(" 12"), "{w}: {line}");
        let either = |a: &str, b: &str| line.contains(a) || line.contains(b);
        assert!(
            either("working 7", "work 7") && either("waiting 2", "wait 2"),
            "{w}: {line}"
        );
        assert!(!line.contains('…'), "{w}: cut instead of dropped: {line}");
        // The name is the first thing to go, before the host and load.
        assert!(
            !line.contains("Agent Monitor")
                || (line.contains("demo-host") && line.contains("load")),
            "{w}: {line}"
        );
    }
    assert_eq!(first(20, 5), " 12 work 7 wait 2 ● ");
}

#[test]
fn narrow_summary_bars_keep_long_counts_whole() {
    let s = crowded();
    let c = View::build(&s, "", NOW).counts();
    assert_eq!((c.agents, c.working, c.waiting), (123, 45, 12));
    for w in 20..=240u16 {
        for palette in [Palette::Dark, Palette::Mono] {
            let buf = render_with(&s, &mut UiState::new(), &ctx(palette, false), w, 30, NOW);
            let line = lines(&buf).remove(0);
            let words: Vec<&str> = line.split_whitespace().collect();
            let has = |forms: &[&str]| forms.iter().any(|f| words.contains(f));
            assert_eq!(tw(&line), w as usize);
            assert!(!line.contains('…'), "{w}: cut instead of dropped: {line}");
            assert!(line.contains('●'), "{w}: status dot: {line}");
            assert!(has(&["123"]), "{w}: agents: {line}");
            assert!(has(&["45", "⠹45"]), "{w}: working: {line}");
            assert!(has(&["12", "◆12"]), "{w}: waiting: {line}");
        }
    }
    let first = |w| lines(&render(&s, &mut UiState::new(), w, 30)).remove(0);
    let words = |w| {
        first(w)
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(words(24), ["123", "work", "45", "wait", "12", "●"]);
    assert_eq!(words(20), ["123", "⠹45", "◆12", "●"]);
}

#[test]
fn open_lists_keep_the_agents_range_and_filter_beside_the_chart() {
    let s = demo();
    for key_code in ['E', 'W'] {
        let mut state = UiState::new();
        state.timeline = Some(true);
        key(&mut state, &s, KeyCode::Char(key_code));
        for w in [80, 100, 120] {
            let frame = text(&render(&s, &mut state, w, 24));
            let (agents, _) = frame.split_once("STATE").unwrap();
            assert!(
                agents.contains("of 21 ↓") && agents.contains("peak"),
                "{frame}"
            );
        }
        state.filter = "codex".into();
        let frame = text(&render(&s, &mut state, 100, 24));
        let (agents, _) = frame.split_once("STATE").unwrap();
        assert!(agents.contains("codex"), "{frame}");
    }
}

#[test]
fn shortcuts_fit_beside_the_chart_when_the_legend_fills_up() {
    let s = demo();
    let mut state = UiState::new();
    state.timeline = Some(true);
    for w in 80..=160 {
        let frame = text(&render(&s, &mut state, w, 24));
        assert!(
            frame.contains("t hide timeline") || frame.contains("t timeline"),
            "{frame}"
        );
        assert!(frame.contains("W pauses"), "{frame}");
    }
    state.timeline = Some(false);
    let frame = text(&render(&s, &mut state, 160, 60));
    for hint in ["t timeline", "W pauses", "P projects"] {
        assert!(frame.contains(hint), "{frame}");
    }
}

#[test]
fn dashboard_hints_only_occupy_free_space_inside_the_panes() {
    let s = demo();
    let mut state = UiState::new();
    for c in "hc".chars() {
        key(&mut state, &s, KeyCode::Char(c));
    }
    for (w, h) in [(42, 13), (80, 24), (120, 40), (208, 78)] {
        let frame = render(&s, &mut state, w, h);
        assert_complete_cards(&frame, "pane hints");
        for line in lines(&frame) {
            for part in line.split('╰').skip(1) {
                let rule = part.split_once('╯').unwrap().0;
                assert!(rule.chars().all(|c| matches!(c, '─' | '┴')), "{line}");
            }
            for part in line.split('╭').skip(1) {
                let title = part
                    .split_once('╮')
                    .unwrap()
                    .0
                    .trim_matches(['─', ' ', '┬', '┴']);
                assert!(
                    [
                        "PLAN",
                        "AGENTS",
                        "RESOURCES",
                        "EVENTS",
                        "HELPERS",
                        "COVERAGE"
                    ]
                    .contains(&title),
                    "{line}"
                );
            }
        }
    }
    let frame = text(&render(&s, &mut state, 208, 78));
    for hint in ["t hide timeline", "W pauses", "R open", "C all notes"] {
        assert!(frame.contains(hint), "{frame}");
        key(&mut state, &s, KeyCode::Char('/'));
        assert!(!text(&render(&s, &mut state, 208, 78)).contains(hint));
        key(&mut state, &s, KeyCode::Esc);
    }
}

#[test]
fn footer_names_the_scroll_keys_only_where_a_page_goes_on() {
    let s = demo_without_calls();
    for (page, code) in [
        ("help", KeyCode::Char('?')),
        ("usage", KeyCode::Char('U')),
        ("coverage", KeyCode::Char('C')),
        ("details", KeyCode::Enter),
    ] {
        for (height, goes_on) in [(150, false), (10, true)] {
            let mut state = UiState::new();
            state.selected_id = Some(s.agents[0].id.clone());
            key(&mut state, &s, code);
            let frame = lines(&render(&s, &mut state, 160, height));
            let footer = frame.last().unwrap();
            assert_eq!(
                footer.contains("scroll"),
                goes_on,
                "{page} {height}: {footer}"
            );
            if page != "help" {
                assert_eq!(
                    footer.contains("page"),
                    goes_on,
                    "{page} {height}: {footer}"
                );
            }
        }
    }
}

#[test]
fn footer_turns_plain_before_it_drops_a_key() {
    let s = demo_without_calls();
    let squeeze = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
    let all = "q quit ↑↓ select / filter p e r h c panes E events ? help C 2 gaps";
    let with_settings = all.replace("? help", "s settings ? help");
    // Plain bold keys keep every key that caps would lose. The pane keys
    // go first, the settings key stays down to 80 columns.
    for (w, h, expected) in [
        (90, 24, with_settings.as_str()),
        (
            80,
            24,
            "q quit ↑↓ select / filter E events s settings ? help C 2 gaps",
        ),
        (60, 20, "q quit ↑↓ select / filter E events ? help C 2 gaps"),
        (40, 12, "q quit ↑↓ select ? help C 2 gaps"),
    ] {
        let buf = render(&s, &mut UiState::new(), w, h);
        let footer = lines(&buf).pop().unwrap();
        assert_eq!(squeeze(&footer), expected, "{w}x{h}");
        let key = cell_at(&buf, &footer, "q quit");
        assert_eq!(key.bg, Color::Reset, "{w}x{h}: plain key");
        assert!(key.modifier.contains(Modifier::BOLD), "{w}x{h}: bold key");
        if w >= 60 {
            assert!(footer.starts_with("  q quit"), "{w}x{h}: inset {footer}");
        }
    }
    // Caps stay wherever they keep every key, and come back once a key
    // has to go anyway. The way to all events stays longer than the pane
    // keys.
    for (w, h, expected) in [
        (100, 24, with_settings.as_str()),
        (
            83,
            24,
            "q quit ↑↓ select / filter E events s settings ? help C 2 gaps",
        ),
    ] {
        let buf = render(&s, &mut UiState::new(), w, h);
        let footer = lines(&buf).pop().unwrap();
        assert_eq!(squeeze(&footer), expected, "{w}x{h}");
        assert!(
            footer.starts_with(' ') && footer.trim_start().starts_with("q  quit"),
            "{w}x{h}: inset {footer}"
        );
    }
    for (w, h) in [(120, 30), (83, 24), (24, 8), (20, 5)] {
        let buf = render(&s, &mut UiState::new(), w, h);
        let footer = lines(&buf).pop().unwrap();
        let key = cell_at(&buf, &footer, "q");
        assert_eq!(
            Some(key.bg),
            Theme::new(Palette::Dark).keycap_bg(),
            "{w}x{h}: {footer}"
        );
    }
    // With a filter (one more key) the footer turns plain and keeps every
    // key.
    let mut state = UiState::new();
    state.filter = "gpt".into();
    let footer = lines(&render(&s, &mut state, 100, 24)).pop().unwrap();
    assert!(footer.starts_with("  q quit"), "{footer}");
    assert!(
        footer.contains("Esc clear") && footer.contains("E events") && footer.contains("C 2 gaps"),
        "{footer}"
    );
}

#[test]
fn coverage_hint_leads_to_the_reader_and_disappears_on_entry() {
    let s = demo();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('c'));
    let t = text(&render(&s, &mut state, 40, 12));
    assert!(t.contains("C for all notes"), "{t}");
    key(&mut state, &s, KeyCode::Char('C'));
    let t = text(&render(&s, &mut state, 40, 12));
    assert!(
        t.contains("╭ COVERAGE") && t.contains("2 gaps") && !t.contains("C for all notes"),
        "{t}"
    );
    let t = text(&render(&s, &mut state, 100, 24));
    assert!(
        t.contains("STATE") && t.contains("╭ COVERAGE") && t.contains("2 gaps"),
        "{t}"
    );
    // The footer names no key there that would not open the notes.
    assert!(!t.contains("C 2"), "{t}");
    key(&mut state, &s, KeyCode::Char('C'));
    let t = text(&render(&s, &mut state, 200, 52));
    assert!(t.contains("STATE") && t.contains("C all notes"), "{t}");
    assert!(t.contains("C 2 coverage gaps"), "{t}");
}

#[test]
fn pane_and_usage_hints_never_displace_a_process_warning() {
    let s = demo();
    let mut state = kill_state(&s, "API documentation");
    key(&mut state, &s, KeyCode::Char('x'));
    for c in ['c', 'C', 'u'] {
        key(&mut state, &s, KeyCode::Char(c));
        let t = text(&render(&s, &mut state, 100, 24));
        assert!(t.contains("cannot kill: Codex app server"), "{t}");
    }
}

#[test]
fn coverage_reader_wraps_the_whole_source_and_message_and_puts_gaps_first() {
    let mut s = demo();
    s.diagnostics = vec![Diagnostic::info("codex:codex-work", "Another note.")];
    s.diagnostics.push(Diagnostic::warning(
        "a-source-longer-than-the-line-東京",
        "An unverified owner.\nDo not act.",
    ));
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('C'));
    let t = text(&render(&s, &mut state, 40, 12));
    assert!(t.contains("╭ COVERAGE") && t.contains("1 gap ·"), "{t}");
    let joined = t.replace(['│', ' ', '\n'], "");
    assert!(joined.contains("a-source-longer-than-the-line-東京"), "{t}");
    assert!(joined.contains("Anunverifiedowner.Donotact."), "{t}");
    assert!(
        t.find("◐ gap").unwrap() < t.find("○ info · codex-work").unwrap(),
        "{t}"
    );
}

#[test]
fn coverage_reader_reaches_the_last_note_and_follows_a_shrinking_list() {
    let mut s = demo();
    s.diagnostics = (1..=12)
        .map(|n| Diagnostic::info("codex:codex-work", format!("Note number {n}.")))
        .collect();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('C'));
    key(&mut state, &s, KeyCode::End);
    let t = text(&render(&s, &mut state, 40, 12));
    assert!(
        t.contains("Note number 12.") && !t.contains("Note number 1."),
        "{t}"
    );
    s.diagnostics.clear();
    let t = text(&render(&s, &mut state, 40, 12));
    assert!(
        t.contains("No coverage notes.") && !t.contains("Note number"),
        "{t}"
    );
}

#[test]
fn coverage_names_a_home_s_source_as_the_views_name_the_home() {
    let mut s = demo();
    s.diagnostics = vec![
        Diagnostic::info(
            "antigravity:antigravity-cli",
            "Synthetic default home note.",
        ),
        Diagnostic::info("codex:codex-work", "Synthetic named home note."),
        Diagnostic::info("collector", "Synthetic collector note."),
    ];
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('c'));
    let frame = text(&render(&s, &mut state, 200, 52));
    for line in [
        "○ Antigravity  Synthetic default home note.",
        "○ codex-work  Synthetic named home note.",
        "○ collector  Synthetic collector note.",
    ] {
        assert!(frame.contains(line), "{line}\n{frame}");
    }
    let once = format_once(&s);
    assert!(
        once.contains("info · Antigravity: Synthetic default home note."),
        "{once}"
    );
}

/// Every pair of `--home` labels that could read alike, each on its own
/// home beside the default one, or one of them on the default home: no
/// two rows of a provider share a name, and only the
/// default home may be named after the product alone.
#[test]
fn no_two_homes_of_a_provider_share_a_name() {
    let tmp = tempfile::tempdir().unwrap();
    for provider in Provider::ALL.into_iter().filter(|p| p.spec().takes_homes()) {
        let root = tmp.path().join(provider.id());
        let user = root.join("user");
        let default = ttam_core::homes::default_home(provider, &user);
        std::fs::create_dir_all(&default).unwrap();
        let default = std::fs::canonicalize(&default).unwrap();
        let (one, two) = (root.join("one"), root.join("two"));
        for dir in [&one, &two] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let (id, label) = (provider.id(), provider.label());
        let mut labels: Vec<String> = ["default", "Default", "work", "Work", "2", "code"]
            .map(String::from)
            .into();
        labels.extend([id.to_owned(), id.to_uppercase(), label.to_owned()]);
        labels.extend(
            provider
                .spec()
                .default_aliases
                .iter()
                .map(|a| a.to_string()),
        );
        for head in [id, label] {
            for sep in ["-", "_"] {
                for rest in ["work", "Work", "2", "default", id] {
                    labels.push(format!("{head}{sep}{rest}"));
                }
            }
        }
        let mut accepted = 0;
        for a in &labels {
            for b in &labels {
                for first in [&one, &default] {
                    let Ok(homes) = ttam_core::settings::homes_given(
                        provider,
                        &user,
                        &[(a, first.as_path()), (b, two.as_path())],
                    ) else {
                        continue;
                    };
                    accepted += 1;
                    let rows: Vec<AccountUsage> = homes
                        .iter()
                        .map(|home| ttam_core::account_usage::capped(provider, home).row)
                        .collect();
                    let full: Vec<String> = rows.iter().map(account_name).collect();
                    let case = format!("{a} and {b}: {full:?}");
                    let mut seen: Vec<String> =
                        full.iter().map(|name| name.to_lowercase()).collect();
                    seen.sort();
                    seen.dedup();
                    assert_eq!(seen.len(), full.len(), "{provider:?} {case}");
                    for (home, name) in homes.iter().zip(&full) {
                        if name == provider.spec().product {
                            assert_eq!(home.path, default, "{provider:?} {case}");
                        }
                    }
                }
            }
        }
        // The usual pairs are still taken.
        assert!(accepted > labels.len(), "{provider:?}: {accepted}");
    }
}

#[test]
fn bottom_cards_reach_the_footer() {
    let s = demo();
    for (w, h) in [(200, 50), (160, 40), (120, 30)] {
        let all = lines(&render(&s, &mut UiState::new(), w, h));
        let footer = all.len() - 1;
        assert!(
            all[footer - 1].contains('╰'),
            "{w}x{h}: blank line above the footer\n{}",
            all.join("\n")
        );
    }
    // With no matches the events card fills its extra lines with events.
    let mut state = UiState::new();
    state.shown.resources = false;
    state.filter = "zz".into();
    let t = text(&render(&s, &mut state, 100, 30));
    assert!(event_lines(&t) > EVENTS_DEFAULT, "{t}");
}

#[test]
fn events_show_fewer_events_before_they_are_dropped() {
    // Three Claude homes and a Codex home make PLAN two blocks tall.
    let mut s = demo();
    let claude = s.account_usage[0].clone();
    let codex = s.account_usage[2].clone();
    s.account_usage = ["claude-a", "claude-b", "claude-c"]
        .into_iter()
        .map(|profile| AccountUsage {
            home_id: profile.into(),
            profile: profile.into(),
            same_account: None,
            ..claude.clone()
        })
        .chain([codex])
        .collect();
    for (w, h) in [(160, 43), (120, 43)] {
        let t = text(&render(&s, &mut UiState::new(), w, h));
        let all: Vec<&str> = t.lines().collect();
        assert!(
            (1..EVENTS_DEFAULT).contains(&event_lines(&t)),
            "{w}x{h}\n{t}"
        );
        assert!(
            all[all.len() - 2].contains('╰'),
            "{w}x{h}: blank line above the footer\n{t}"
        );
    }
}

/// A short table gives up the usage's parts in one order on every
/// group line alike, and then shows none: the subagents, the long cue,
/// the state's word, the reset, the label's length, the session count.
#[test]
fn short_group_lines_give_up_the_usage_in_order() {
    let mut s = demo();
    // No shared host, a cached Claude reading and a second Claude home of
    // the same account.
    s.agents.retain(|a| a.profile != "codex-work");
    s.account_usage[0].status.live = false;
    let mut second = s.account_usage[0].clone();
    second.profile = "claude-2".into();
    second.home_id = "claude-0000000000000002".into();
    s.account_usage[0].same_account = Some(s.account_usage[0].home_id.clone());
    second.same_account = s.account_usage[0].same_account.clone();
    s.account_usage.insert(1, second);
    let mut seen = Vec::new();
    for width in (40..=200).rev() {
        let claude = group_line(&s, width, "CLAUDE CODE");
        let agy = group_line(&s, width, "ANTIGRAVITY");
        let parts = [
            claude.contains("3 subagents"),
            claude.contains("also claude-2"),
            claude.contains("○ cached"),
            claude.contains("2d18h"),
            agy.contains("week · Gemini"),
            claude.contains("5 sessions"),
            claude.contains("week  36%"),
        ];
        // A part stays only while every part after it does. Without
        // usage the headings are whole again.
        assert!(
            !parts[6] || parts.windows(2).all(|pair| !pair[0] || pair[1]),
            "{width}: {parts:?}\n{claude}\n{agy}"
        );
        let gone = if parts[6] {
            parts.iter().filter(|&&kept| !kept).count()
        } else {
            7
        };
        if !seen.contains(&gone) {
            seen.push(gone);
        }
        if gone == 1 {
            assert!(claude.contains("5 sessions "), "{claude}");
        }
        if gone == 2 {
            assert!(claude.ends_with("  +1"), "{claude}");
        }
        if gone == 5 {
            assert!(
                agy.contains("wk·Gemi…  30%") || agy.contains("wk·Gemini  30%"),
                "{agy}"
            );
        }
    }
    seen.sort_unstable();
    assert_eq!(seen, [0, 1, 2, 3, 4, 5, 6, 7]);
    // At 60 columns, where PLAN has no room, every group line on
    // screen shows its usage, also a shared host's.
    let mut state = UiState::without_timeline();
    state.shown.resources = false;
    state.shown.events = false;
    let frame = lines(&render(&demo(), &mut state, 60, 20));
    let groups: Vec<&String> = frame.iter().filter(|l| l.contains('▍')).collect();
    assert!(groups.len() > 1, "{}", frame.join("\n"));
    for line in groups {
        assert!(line.contains('%'), "{}", frame.join("\n"));
    }
}

/// A wider window takes no usage from a group line and no label from a
/// shared host's, whose line gives way before the others do. What a line
/// shows is asked for.
#[test]
fn a_group_line_keeps_its_usage_in_a_wider_window() {
    let s = demo();
    for timeline in [false, true] {
        let mut first = [None; 7];
        for width in 30..=130 {
            let mut state = UiState::new();
            state.timeline = Some(timeline);
            state.shown = crate::config::Panes {
                plan: false,
                resources: false,
                events: false,
                ..state.shown
            };
            let frame = lines(&render(&s, &mut state, width, 32));
            let shows = |group: &str, what: &str| {
                let line = frame.iter().find(|l| l.contains('▍') && l.contains(group));
                line.is_some_and(|line| line.contains(what))
            };
            let now = [
                shows("CLAUDE", "36%"),
                shows("-personal", "✗ week 100%"),
                shows("ANTIGRAVITY", "30%"),
                shows("codex-work", "71%"),
                shows("codex-work", "host 7700"),
                // What the sessions wrote together in the hour.
                shows("CLAUDE", "19k"),
                shows("codex-work", "8.7k"),
            ];
            for (first, now) in first.iter_mut().zip(now) {
                *first = first.or(now.then_some(width));
                assert_eq!(now, first.is_some(), "{width}\n{}", frame.join("\n"));
            }
            assert_eq!(state.usage_drawn, now[..4].contains(&true), "{width}");
        }
        let totals = timeline.then_some(125);
        assert_eq!(first[..5], [51, 51, 51, 53, 93].map(Some));
        assert_eq!(first[5..], [totals; 2]);
    }
}

/// The totals of the hour cost no group line a thing, whatever the length
/// of its name, and stay in every wider window. A second shared host has
/// its label below the first one's.
#[test]
fn a_groups_totals_take_nothing_from_its_line() {
    let from = [
        ("codex-work", true),
        ("codex-customer-portal-eu", true),
        ("codex-production-and-integration-east-development", true),
        ("codex-production-and-integration-east-development", false),
    ]
    .map(|(name, usage)| {
        let mut s = ttam_core::demo::wide_at(NOW);
        let work = s.agents.iter_mut().filter(|a| a.profile == "codex-work");
        work.for_each(|agent| agent.profile = name.into());
        let accounts = &mut s.account_usage;
        accounts.retain(|account| usage || account.profile != "codex-work");
        let mut first = None;
        for width in 110..=260 {
            let mut state = UiState::new();
            state.timeline = Some(true);
            state.filter = "codex".into();
            let frame = lines(&render(&s, &mut state, width, 40));
            let title = format!("CODEX · {}", &name[..10]);
            let group = frame.iter().find(|line| line.contains(&title)).unwrap();
            let totals = group.trim_end_matches([' ', '│']).ends_with('k');
            first = first.or(totals.then_some(width));
            let ends = frame
                .iter()
                .skip_while(|line| !line.contains("STATE"))
                .take_while(|line| !line.contains('╰'))
                .filter_map(|line| {
                    let (_, label) = line.split_once(" host ")?;
                    let label = label.split("  ").next()?.trim_end_matches([' ', '│']);
                    Some(end_col(line, label))
                });
            let ends: Vec<_> = ends.collect();
            let frame = frame.join("\n");
            assert_eq!(totals, first.is_some(), "{width}\n{frame}");
            let below = matches!(ends[..], [one, two] if one == two);
            assert!(below || !totals, "{width}: {ends:?}\n{frame}");
        }
        first.unwrap()
    });
    assert_eq!(from, [118, 129, 154, 129]);
}

/// Nor do they cut a long name, or take the usage after it.
#[test]
fn a_groups_totals_leave_a_long_name_whole() {
    let name = format!("codex-{}", ["integration"; 7].join("-"));
    for usage in [true, false] {
        let mut s = ttam_core::demo::wide_at(NOW);
        s.account_usage.retain(|_| usage);
        for agent in &mut s.agents {
            if agent.profile == "codex-personal" {
                agent.profile = name.clone();
            }
        }
        let shown = (110..=180).filter(|&width| {
            let mut state = UiState::new();
            state.timeline = Some(true);
            state.filter = "garden".into();
            let frame = lines(&render(&s, &mut state, width, 30));
            let line = frame.iter().find(|line| line.contains("CODEX · codex-"));
            let line = line.unwrap();
            let totals = line.contains(" 10m ");
            let whole = line.contains(&name) && (!usage || line.contains("100% 5d"));
            assert!(!totals || whole, "{width}: {line}");
            totals
        });
        assert!((1..70).contains(&shown.count()));
    }
}

/// The usage stands beside a shared host's label, which keeps its place
/// or goes.
#[test]
fn a_shared_host_keeps_its_label_beside_the_usage() {
    let s = demo();
    let without = {
        let mut state = UiState::without_timeline();
        state.shown.plan = false;
        let mut s = s.clone();
        s.account_usage.clear();
        lines(&render(&s, &mut state, 100, 60))
            .into_iter()
            .find(|l| l.contains("▍CODEX · codex-work"))
            .unwrap()
    };
    let with = group_line(&s, 100, "CODEX · codex-work");
    assert!(with.contains("week  71%"), "{with}");
    assert_eq!(
        with.find("host 7700 · 3 threads")
            .map(|x| with[..x].chars().count() + 2),
        without
            .find("host 7700 · 3 threads")
            .map(|x| without[..x].chars().count()),
        "{with}\n{without}"
    );
    // Where it does not fit beside the usage with whole labels and
    // session counts, and the table has none of the host's columns, the
    // label goes, and every line keeps its reset.
    let host = group_line(&s, 90, "CODEX · codex-work");
    assert!(
        host.contains("week  71% 4d") && !host.contains("host"),
        "{host}"
    );
    let agy = group_line(&s, 90, "ANTIGRAVITY");
    assert!(agy.contains("week · Gemini  30% 6d "), "{agy}");
    assert!(group_line(&s, 90, "CLAUDE CODE").contains("week  36% 2d18h"));
    let agy = group_line(&s, 100, "ANTIGRAVITY");
    assert!(agy.contains("week · Gemini  30%"), "{agy}");
}

/// PLAN gives up the rules between its blocks before it goes, and the
/// group lines carry the usage with it and without it.
#[test]
fn plan_gives_up_its_band_rules_first_and_then_its_place() {
    let s = demo();
    let mut shown = Vec::new();
    for h in 24..=70u16 {
        let t = text(&render(&s, &mut UiState::new(), 120, h));
        let plan = t.contains("╭ PLAN");
        let rule = t.lines().any(|l| l.trim().starts_with('├'));
        let claude = t.lines().find(|l| l.contains("▍CLAUDE CODE")).unwrap();
        assert!(claude.contains("week  36%"), "{h}\n{t}");
        if plan {
            shown.push(rule);
        }
    }
    assert_eq!(shown.first(), Some(&false), "{shown:?}");
    assert_eq!(shown.last(), Some(&true), "{shown:?}");
}

/// The group lines carry the usage beside PLAN and the USAGE panel.
#[test]
fn the_group_lines_carry_the_usage_beside_plan_and_the_usage_panel() {
    let s = demo();
    let t = text(&render(&s, &mut UiState::new(), 200, 50));
    assert!(t.contains("╭ PLAN"), "{t}");
    let claude = t.lines().find(|l| l.contains("▍CLAUDE CODE")).unwrap();
    assert!(claude.contains("week  36% 2d18h  ● 0m"), "{t}");
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    let t = text(&render(&s, &mut state, 200, 50));
    assert!(t.contains("USAGE"), "{t}");
    let claude = t.lines().find(|l| l.contains("▍CLAUDE CODE")).unwrap();
    assert!(claude.contains("week  36% 2d18h  ● 0m"), "{t}");
}

/// A short window shows the same table without a border, and its
/// group lines carry the usage where it fits.
#[test]
fn a_short_table_carries_the_usage_where_it_fits() {
    let s = demo();
    let wide = text(&render(&s, &mut UiState::new(), 120, 12));
    assert!(wide.contains("STATE") && !wide.contains('╭'), "{wide}");
    let claude = wide.lines().find(|l| l.contains("▍CLAUDE CODE")).unwrap();
    assert!(claude.contains("week  36% 2d18h  ● 0m"), "{claude}");
    let narrow = text(&render(&s, &mut UiState::new(), 40, 12));
    assert!(!narrow.contains('%'), "{narrow}");
}

/// Two homes of one account each show the account's figures and name
/// the other.
#[test]
fn two_groups_of_one_account_show_the_same_usage() {
    let mut s = demo();
    let id = s.account_usage[1].home_id.clone();
    for account in &mut s.account_usage[1..3] {
        account.same_account = Some(id.clone());
    }
    let work = group_line(&s, 200, "CODEX · codex-work");
    let personal = group_line(&s, 200, "CODEX · codex-personal");
    let usage = |line: &str| line[line.find("week").unwrap()..].to_owned();
    // codex-personal was read last.
    assert!(
        usage(&work).starts_with("week 100% 5d15h  ● 1m  also codex-personal"),
        "{work}"
    );
    assert!(
        usage(&personal).starts_with("week 100% 5d15h  ● 1m  also codex-work"),
        "{personal}"
    );
}

#[test]
fn spare_height_puts_a_blank_line_under_the_summary() {
    let s = demo();
    for (w, h, gap) in [
        (200, 50, true),
        (160, 40, false),
        (120, 30, false),
        (80, 24, false),
    ] {
        let all = lines(&render(&s, &mut UiState::new(), w, h));
        let first = all.iter().position(|l| l.contains('╭')).unwrap();
        assert_eq!(
            first,
            if gap { 2 } else { 1 },
            "{w}x{h}\n{}",
            all.join("\n")
        );
        assert_eq!(all[1].trim().is_empty(), gap, "{w}x{h}: {}", all[1]);
    }
}

#[test]
fn output_stays_visible_when_filtering_to_agents_without_capacity() {
    let s = demo();
    let mut state = UiState::without_timeline();
    for ch in "/Antigravity".chars() {
        key(&mut state, &s, KeyCode::Char(ch));
    }
    key(&mut state, &s, KeyCode::Enter);
    for width in [140, 100] {
        let frame = text(&render(&s, &mut state, width, 46));
        let line = frame.lines().find(|l| l.contains("Fix the flaky")).unwrap();
        assert!(line.contains("58k    ? +2.6k"), "{line}");
    }
}

#[test]
fn output_since_open_does_not_depend_on_the_current_context() {
    for mixed in [false, true] {
        for used in [None, Some(80_000)] {
            let mut s = demo();
            if !mixed {
                s.agents.retain(|a| a.id == "codex-personal-garden");
            }
            let row = s
                .agents
                .iter_mut()
                .find(|a| a.id == "codex-personal-garden")
                .unwrap();
            row.usage = ttam_core::model::Usage {
                context_tokens: used,
                output_since_start: Some(725),
                stored_total_tokens: Some(9_000_000),
                ..Default::default()
            };
            let screen = text(&render(&s, &mut UiState::new(), 200, 46));
            let line = screen
                .lines()
                .find(|l| l.contains("Garden planner"))
                .unwrap();
            assert!(line.contains("+725"), "{line}");
            assert!(
                line.contains(if used.is_some() { "80k    ?" } else { "—" }),
                "{line}"
            );
            assert!(!line.contains("9.00M"), "{line}");
            assert!(format_once(&s).contains("+725 out"));
        }
    }
}

#[test]
fn output_deltas_keep_their_unit_in_the_context_column() {
    let mut s = demo();
    for (out, expected) in [
        (999_499, "+999k"),
        (999_500, "+1.0M"),
        (1_000_000, "+1.0M"),
        (12_000_000, "+12M"),
        (100_000_000, "+100M"),
        (1_000_000_000, "+1.0G"),
    ] {
        s.agents[0].usage.output_since_start = Some(out);
        let screen = text(&render(&s, &mut UiState::new(), 200, 50));
        let line = screen.lines().find(|l| l.contains("ttam-ui")).unwrap();
        assert!(line.contains(expected), "{out}: {line}");
    }
}

#[test]
fn a_large_context_cannot_cut_the_unit_off_the_output() {
    let mut s = demo();
    let usage = &mut s.agents[0].usage;
    usage.context_tokens = Some(1_000_000_000_000);
    usage.context_capacity = Some(1_000_000);
    usage.output_since_start = Some(9_007_199_254_740_991);
    let screen = text(&render(&s, &mut UiState::new(), 200, 50));
    let line = screen.lines().find(|l| l.contains("ttam-ui")).unwrap();
    assert!(line.contains("1.0T  >9× +9.0P"), "{line}");
}

#[test]
fn a_delta_alongside_an_unknown_window_keeps_the_complete_writer_pid() {
    let mut s = demo();
    s.agents.retain(|a| a.id.starts_with("claude-dev-72"));
    for a in &mut s.agents {
        a.usage.context_capacity = None;
        if let Some(writer) = &mut a.shared_with {
            writer.pid = 12_345_678;
        } else {
            a.owner.pid = 12_345_678;
            a.usage.output_since_start = Some(12_000_000);
        }
    }
    let screen = text(&render(&s, &mut UiState::new(), 180, 40));
    assert!(screen.contains("646k    ? +12M"), "{screen}");
    assert!(screen.contains("↳ 12345678"), "{screen}");
}

#[test]
fn context_cells_use_fixed_slots() {
    let t = text(&render(&demo(), &mut UiState::new(), 200, 50));
    let row = |name: &str| t.lines().find(|l| l.contains(name)).unwrap().to_owned();
    // bar(5) tokens(5) percent(4) +output
    assert!(
        row("ttam-ui").contains("━━━━━  182k  18% +12k "),
        "{}",
        row("ttam-ui")
    );
    assert!(
        row("scout").contains("━━━━━   18k   9% +900 "),
        "{}",
        row("scout")
    );
    assert!(
        row("notes").contains("━━━━━   12k   6%   "),
        "{}",
        row("notes")
    );
    assert!(
        row("Garden planner").contains("╌╌╌╌╌   80k    ?"),
        "{}",
        row("Garden planner")
    );
    assert!(
        row("Old migration").contains("     —"),
        "{}",
        row("Old migration")
    );
}

#[test]
fn details_show_where_the_context_window_came_from() {
    let s = demo();
    for (name, expected) in [
        (
            "Debug Bluetooth pairing",
            "400k · Codex token_count.info.model_context_window",
        ),
        ("ttam-ui", "1.00M · statusline cache context_window_size"),
        ("dev-72", "1.00M · documented model table: claude-opus-5-5"),
        (
            "Garden planner",
            "unknown · no measured or documented capacity",
        ),
    ] {
        let mut state = UiState::new();
        select(&mut state, &s, name);
        key(&mut state, &s, KeyCode::Enter);
        let t = text(&render(&s, &mut state, 120, 50));
        let line = t
            .lines()
            .find(|l| l.trim_start_matches([' ', '│']).starts_with("window "))
            .unwrap_or_else(|| panic!("{name}: no window line\n{t}"));
        assert!(line.contains(expected), "{name}: {line}");
    }
}

#[test]
fn footer_keys_are_caps_in_truecolor_and_bold_otherwise() {
    let s = demo_without_calls();
    for palette in [Palette::Dark, Palette::Light, Palette::Ansi, Palette::Mono] {
        let theme = Theme::new(palette);
        let buf = render_with(&s, &mut UiState::new(), &ctx(palette, false), 120, 30, NOW);
        let footer = lines(&buf).pop().unwrap();
        let key = cell_at(&buf, &footer, "q");
        let label = cell_at(&buf, &footer, "quit");
        match theme.keycap_bg() {
            Some(bg) => {
                assert_eq!(key.bg, bg, "{palette:?} key cap");
                assert!(footer.starts_with("   q  quit"), "{palette:?} {footer}");
            }
            None => {
                assert!(key.modifier.contains(Modifier::BOLD), "{palette:?} key");
                assert!(footer.starts_with("  q quit"), "{palette:?} {footer}");
            }
        }
        assert_eq!(label.bg, Color::Reset, "{palette:?} label");
    }
}
