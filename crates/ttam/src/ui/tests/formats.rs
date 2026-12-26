use super::*;

#[test]
fn terminal_background_replies_parse() {
    assert_eq!(parse_osc11(b"\x1b]11;rgb:1919/1919/1c1c\x1b\\"), Some(true));
    assert_eq!(parse_osc11(b"\x1b]11;rgb:fafa/fafa/fafa\x07"), Some(false));
    assert_eq!(parse_osc11(b"\x1b]11;rgb:ff/ff/ff\x07"), Some(false));
    assert_eq!(parse_osc11(b"\x1b]11;rgb:zz/ff/ff\x07"), None);
    assert_eq!(parse_osc11(b"\x1b[?62;22c"), None);
    assert!(has_da1_reply(b"\x1b]11;rgb:0/0/0\x07\x1b[?62;22c"));
    assert!(!has_da1_reply(b"\x1b[?62;22"));
    assert_eq!(colorfgbg_is_dark(Some("15;0")), Some(true));
    assert_eq!(colorfgbg_is_dark(Some("0;default;15")), Some(false));
    assert_eq!(colorfgbg_is_dark(Some("default")), None);
    assert_eq!(colorfgbg_is_dark(None), None);
    assert_eq!(
        detect_palette("light", false).palette,
        if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
            Palette::Mono
        } else {
            Palette::Light
        }
    );
}

/// STATE dates a turn, a wait and a command; the words and their times
/// line up. DETAILS and `--once` date the others too, but not quiet, which
/// is TTAM's own.
#[test]
fn a_state_shows_how_long_it_has_lasted() {
    let mut s = demo();
    let since = Some(s.captured_at_ms - 12 * 60_000);
    for a in &mut s.agents {
        (a.activity_since_ms, a.started_at_ms) = (since, since);
        // Not every record says what a session waits for.
        a.waiting_for = a.waiting_for.filter(|asks| *asks != WaitingFor::Question);
    }
    let frame = text(&render(&s, &mut UiState::without_timeline(), 200, 60));
    for cell in [
        "◆ approve 12m ",
        "◆ waiting 12m ",
        " working 12m ",
        "❯ shell   12m ",
    ] {
        assert!(frame.contains(cell), "{cell:?}\n{frame}");
    }
    for word in ["idle", "quiet", "suspended", "unknown"] {
        for line in frame.lines().filter(|line| line.contains(word)) {
            assert!(!line.contains(&format!("{word} 12m")), "{line}");
        }
    }
    let once = format_once(&s);
    assert!(once.contains("idle for 12m"), "{once}");
    assert!(!once.contains("quiet for"), "{once}");
    // A clock set back after the pass does not shorten them.
    let mut state = UiState::without_timeline();
    select(&mut state, &s, "sdk-docs-6f");
    let dark = ctx(Palette::Dark, false);
    let earlier = s.captured_at_ms - 13 * 60_000;
    let frame = text(&render_with(&s, &mut state, &dark, 200, 60, earlier));
    for cell in ["◆ approve 12m ", "waiting for 12m: approve"] {
        assert!(frame.contains(cell), "{cell:?}\n{frame}");
    }
    // One that was resumed a minute ago has done nothing before that here.
    for a in &mut s.agents {
        a.started_at_ms = Some(s.captured_at_ms - 60_000);
    }
    let frame = text(&render(&s, &mut state, 200, 60));
    for cell in ["◆ approve  1m ", "waiting for 1m"] {
        assert!(frame.contains(cell), "{cell:?}\n{frame}");
    }
    assert!(format_once(&s).contains("idle for 1m"));
    for a in &mut s.agents {
        a.activity_since_ms = None;
    }
    let frame = text(&render(&s, &mut UiState::without_timeline(), 200, 60));
    assert!(frame.contains("◆ approve       SDK"), "{frame}");
}

/// A row whose record lies in the future, as after the clock was set back,
/// changes no other row of the report.
#[test]
fn once_reads_every_row_at_the_time_of_its_pass() {
    let mut s = demo();
    let before = format_once(&s);
    s.agents[0].last_activity_ms = Some(s.captured_at_ms + 3_600_000);
    let after = format_once(&s);
    let changed: Vec<_> = before
        .lines()
        .zip(after.lines())
        .filter(|(before, after)| before != after)
        .collect();
    assert_eq!(changed.len(), 1, "{changed:?}");
    assert!(changed[0].1.contains("last 0s ago"), "{changed:?}");
}

#[test]
fn compact_formats() {
    assert_eq!(age(3_000), "3s");
    assert_eq!(age(18 * 60_000), "18m");
    assert_eq!(age(3 * 3_600_000 + 57 * 60_000), "3h57");
    assert_eq!(age(12 * 3_600_000), "12h");
    assert_eq!(age(27 * 3_600_000), "1d3h");
    assert_eq!(age(24 * 3_600_000), "1d");
    assert_eq!(age(40 * 86_400_000), "40d");
    assert_eq!(state_age(59_999), "59s");
    assert_eq!(state_age(3 * 3_600_000 + 57 * 60_000), "3h");
    assert_eq!(state_age(27 * 3_600_000), "1d");
    assert_eq!(tokens(900), "900");
    assert_eq!(tokens(3_100), "3.1k");
    assert_eq!(tokens(64_000), "64k");
    assert_eq!(tokens(1_250_000), "1.25M");
    assert_eq!(out_tokens(12_400), "+12k");
    assert_eq!(bytes(95 * 1024 * 1024), "95M");
    assert_eq!(bytes(1200 * 1024 * 1024), "1.2G");
    assert_eq!(short_model("claude-opus-5-5"), "opus-5.5");
    assert_eq!(short_model("claude-haiku-4-5-20251001"), "haiku-4.5");
    assert_eq!(short_model("claude-opus-5-5[1m]"), "opus-5.5[1m]");
    assert_eq!(short_model("gpt-6.1-sol"), "gpt-6.1-sol");
    assert_eq!(
        tool_label("mcp__playwright__browser_snapshot"),
        "playwright·browser_snapshot"
    );
    assert_eq!(tool_label("commandExecution"), "shell");
    assert_eq!(tool_label("fileChange"), "edit");
    assert_eq!(surface_text(None), None);
    assert_eq!(surface_text(Some("cli")).as_deref(), Some("CLI"));
    assert_eq!(surface_text(Some("t3-code")).as_deref(), Some("T3 Code"));
    assert_eq!(surface_text(Some("sdk-ts")).as_deref(), Some("SDK"));
    assert_eq!(surface_text(Some("vscode")).as_deref(), Some("VS Code"));
    assert_eq!(
        short_path(
            "/home/demo/Dev/Bookstore/docs/sdk/reference",
            Some("/home/demo"),
            20
        ),
        "~/Dev/…/reference"
    );
    assert_eq!(short_path("/home/demo", Some("/home/demo/"), 20), "~");
    assert_eq!(
        short_path("/home/demoX/a", Some("/home/demo"), 40),
        "/home/demoX/a"
    );
    assert_eq!(
        short_path(r"C:\Users\demo\Projects\ttam", Some(r"C:\Users\demo"), 30),
        r"~\Projects\ttam"
    );
    assert_eq!(
        short_path(r"c:\users\demo\Projects\thing", Some(r"C:\Users\demo"), 30),
        r"~\Projects\thing"
    );
    assert_eq!(
        short_path("/home/Demo/thing", Some("/home/demo"), 30),
        "/home/Demo/thing"
    );
    assert_eq!(truncate("Debug Bluetooth pairing", 10), "Debug Blu…");
    assert_eq!(clock(NOW, 0), "08:30:00");
    assert_eq!(clock(NOW, 3600), "09:30:00");
    assert_eq!(clock(NOW, -9 * 3600), "23:30:00");
    assert_eq!(
        fit(vec![seg("abcdef", Style::default())], 4, Align::Left)
            .iter()
            .map(|s| s.content.to_string())
            .collect::<String>(),
        "abc…"
    );
}

#[test]
fn paths_are_cut_in_the_middle_on_separator_boundaries() {
    let cut = |path: &str, width| cut_path(path, width);
    // Unix: the first components, then the last ones, as they fit.
    let unix = "~/Projects/ttam/docs/sdk/reference";
    assert_eq!(cut(unix, 100), unix);
    assert_eq!(cut(unix, 26), "~/Projects/…/sdk/reference");
    assert_eq!(cut(unix, 22), "~/Projects/…/reference");
    assert_eq!(cut(unix, 15), "~/…/reference");
    assert_eq!(
        cut("/srv/data/archive/2026/report", 20),
        "/srv/…/2026/report"
    );
    // A trailing separator names no component.
    assert_eq!(
        cut("/srv/data/archive/2026/report/", 20),
        "/srv/…/2026/report"
    );
    // Windows separators, with and without the home prefix.
    assert_eq!(
        cut(r"C:\Users\demo\Projects\ttam\docs", 20),
        r"C:\Users\…\ttam\docs"
    );
    assert_eq!(
        short_path(
            r"C:\Users\demo\Projects\ttam\docs\sdk",
            Some(r"C:\Users\demo"),
            16
        ),
        r"~\Projects\…\sdk"
    );
    // Mixed separators keep their own.
    assert_eq!(cut(r"~/Projects\ttam/docs\sdk", 16), r"~/Projects\…\sdk");
    assert_eq!(cut(r"~/Projects\ttam/docs\sdk", 14), r"~/…/docs\sdk");
    // No separator cut fits, but the last component does: it stays
    // whole after as much of the first component as fits, with one `…`.
    let worktree = "~/Projects/ttam/.worktrees/feature-wide";
    assert_eq!(cut(worktree, 20), "~/…/feature-wide");
    assert_eq!(cut(worktree, 15), "~…/feature-wide");
    assert_eq!(cut(worktree, 14), "…/feature-wide");
    let windows = r"C:\Users\demo\a-very-long-folder-name";
    assert_eq!(cut(windows, 28), r"C:\…\a-very-long-folder-name");
    assert_eq!(cut(windows, 26), r"C…\a-very-long-folder-name");
    assert_eq!(cut(windows, 25), r"…\a-very-long-folder-name");
    // The last component alone too long: one cut in the middle of the
    // whole path, so its start and its end both stay.
    assert_eq!(
        cut("~/w/feature-0a1b2c3d4e5f6a7b8c9d", 20),
        "~/w/featu…5f6a7b8c9d"
    );
    assert_eq!(
        cut("~/feature-0a1b2c3d4e5f6a7b8c9d", 16),
        "~/featu…6a7b8c9d"
    );
    assert_eq!(
        cut("a-very-long-file-name-without-separators", 11),
        "a-ver…ators"
    );
    // Very small widths stay in bounds and end in the cut.
    for path in [
        unix,
        r"C:\Users\demo\Projects",
        "~/feature-0a1b2c3d4e5f6a7b8c9d",
        "/",
    ] {
        assert_eq!(cut(path, 0), "", "{path}");
        for width in 1..=8 {
            let shown = cut(path, width);
            assert!(tw(&shown) <= width, "{path} at {width}: {shown}");
            assert!(
                shown.matches('…').count() <= 1,
                "{path} at {width}: {shown}"
            );
            assert!(
                shown == path || shown.contains('…'),
                "{path} at {width}: {shown}"
            );
        }
    }
    assert_eq!(cut(unix, 1), "…");
    assert_eq!(cut(unix, 2), "…e");
    // Wide characters count two cells and are never split.
    let wide = "~/プロジェクト/設計/資料/最終版";
    assert_eq!(tw(wide), 31);
    assert_eq!(cut(wide, 31), wide);
    assert_eq!(cut(wide, 24), "~/プロジェクト/…/最終版");
    assert_eq!(cut(wide, 18), "~/…/資料/最終版");
    for width in 0..=31 {
        let shown = cut(wide, width);
        assert!(tw(&shown) <= width, "{width}: {shown}");
    }
    // An odd cell left by a wide character goes to the end.
    let single = "~/設計資料の最終版の最終版";
    assert_eq!(cut(single, 13), "~/設計…最終版");
    assert_eq!(cut(single, 12), "~/設…最終版");
}

/// Cells a string takes when the buffer draws it.
fn drawn_width(text: &str) -> usize {
    let mut buf = Buffer::empty(Rect::new(0, 0, 200, 1));
    usize::from(buf.set_stringn(0, 0, text, usize::MAX, Style::default()).0)
}

#[test]
fn cuts_keep_grapheme_clusters_whole_and_within_the_width() {
    // An emoji presentation sequence (base + U+FE0F) is two cells,
    // although its characters alone sum to one.
    assert_eq!(tw("❤️"), 2);
    assert_eq!(drawn_width("❤️abc"), 5);
    assert_eq!(cut_path("❤️abc", 3), "…bc");
    assert_eq!(cut_middle("❤️abc", 3), "…bc");
    assert_eq!(cut_middle("❤️abc", 4), "…abc");
    assert_eq!(cut_middle("❤️abc❤️", 6), "❤️…c❤️");
    assert_eq!(take_width("❤️abc", 1), (String::new(), 0));
    assert_eq!(take_width("e\u{301}x", 1), ("e\u{301}".to_owned(), 1));
    assert_eq!(take_width_end("ab👩‍💻", 1), (String::new(), 0));
    assert_eq!(truncate("❤️❤️❤️", 4), "❤️…");
    // A short session ID keeps eight cells of whole clusters.
    assert_eq!(session_short("0a1b2c3d-4e5f-6a7b"), "0a1b2c3d…");
    assert_eq!(session_short("❤️❤️❤️❤️❤️❤️❤️"), "❤️❤️❤️❤️…");
    assert_eq!(session_short("👩‍💻👩‍💻👩‍💻"), "👩‍💻👩‍💻👩‍💻");
    let samples = [
        // Emoji presentation sequences.
        "❤️abc",
        "a❤️b❤️c❤️d",
        "~/❤️/☀️☀️/notes",
        // ZWJ sequences.
        "👨‍👩‍👧👨‍👩‍👧abc",
        "~/👩‍💻dev/👨‍👩‍👧/x",
        "ab👩‍💻cd👩‍💻ef",
        // Combining marks.
        "e\u{301}e\u{301}e\u{301}abc",
        "~/cafe\u{301}/re\u{301}sume\u{301}/docs",
        "a\u{300}\u{301}\u{302}bcdefghij",
        // Flags and wide characters.
        "🇳🇱🇳🇱ab/cd",
        "~/設計/資料❤️/最終版",
    ];
    let original = |text: &str| text.graphemes(true).map(str::to_owned).collect::<Vec<_>>();
    for text in samples {
        let parts = original(text);
        type Cut = fn(&str, usize) -> String;
        let cuts: [(&str, Cut); 3] = [
            ("cut_path", cut_path),
            ("cut_middle", cut_middle),
            ("truncate", truncate),
        ];
        for (name, cut) in cuts {
            for width in 0..=12 {
                let shown = cut(text, width);
                let at = format!("{name}({text:?}, {width}) = {shown:?}");
                assert!(tw(&shown) <= width, "tw: {at}");
                assert!(Span::raw(shown.as_str()).width() <= width, "span: {at}");
                assert!(drawn_width(&shown) <= width, "drawn: {at}");
                assert!(shown.matches('…').count() <= 1, "{at}");
                // Every cluster shown is one of the original's, whole.
                for grapheme in shown.graphemes(true).filter(|g| *g != "…") {
                    assert!(parts.iter().any(|p| p == grapheme), "split: {at}");
                }
                if tw(text) <= width {
                    assert_eq!(shown, text, "{at}");
                }
            }
        }
        for width in 0..=12 {
            let spans = fit(vec![seg(text, Style::default())], width, Align::Left);
            let line = Line::from(spans);
            let drawn: usize = line.spans.iter().map(|s| tw(&s.content)).sum();
            assert_eq!(drawn, width, "fit({text:?}, {width})");
            for part in wrap(text, width.max(2)) {
                assert!(
                    tw(&part) <= width.max(2),
                    "wrap({text:?}, {width}): {part:?}"
                );
            }
        }
    }
}

#[test]
fn a_long_word_starts_its_own_line_and_shares_its_last_one() {
    assert_eq!(
        wrap("in ~/設計/e\u{301}x/ab c", 5),
        ["in", "~/設", "計/e\u{301}x", "/ab c"]
    );
    assert_eq!(wrap("x abcdefgh y", 5), ["x", "abcde", "fgh y"]);
}

#[test]
fn credit_balances_are_whole_numbers_with_separators() {
    for (raw, shown) in [
        ("53137.25257", "53,137"),
        ("1200.5", "1201"),
        ("1234", "1234"),
        ("9999.5", "10,000"),
        ("12345", "12,345"),
        ("1234567.49", "1,234,567"),
        ("0.4", "0"),
        ("-0.4", "0"),
        ("-12345.6", "-12,346"),
        ("+7.5", "8"),
        (".5", "1"),
        (" 42 ", "42"),
        ("1e5", "100,000"),
        ("1e15", "1,000,000,000,000,000"),
        ("2.5e16", "25,000,000,000,000,000"),
        ("-1.25E+3", "-1250"),
        ("5e-1", "1"),
        ("4.9e-1", "0"),
        ("1e-5", "0"),
        ("12.5e1", "125"),
        ("123456789012345678901.5", "123,456,789,012,345,678,902"),
        // Not a number: shown as the provider wrote it.
        ("1,200", "1,200"),
        ("n/a", "n/a"),
        ("inf", "inf"),
        ("NaN", "NaN"),
        ("1e", "1e"),
        ("e5", "e5"),
        ("1e+", "1e+"),
        ("1e1001", "1e1001"),
        ("1e-1001", "1e-1001"),
        ("1e-1000", "0"),
        // Exponents at and past the signed integer boundaries.
        ("1e9223372036854775807", "1e9223372036854775807"),
        ("1e-9223372036854775808", "1e-9223372036854775808"),
        ("1e+9223372036854775807", "1e+9223372036854775807"),
        ("1e9223372036854775808", "1e9223372036854775808"),
        ("1e-9223372036854775809", "1e-9223372036854775809"),
        ("-1e-9223372036854775808", "-1e-9223372036854775808"),
        ("1e2147483647", "1e2147483647"),
        ("1e-2147483648", "1e-2147483648"),
        ("1e18446744073709551616", "1e18446744073709551616"),
        ("", ""),
    ] {
        assert_eq!(credit_balance(raw), shown, "{raw:?}");
    }
    // The largest exponent still shifts: 10^1000 has 1001 digits.
    assert_eq!(
        credit_balance("1e1000"),
        format!("10{}", ",000".repeat(333))
    );
    // Every place that shows a balance rounds it. JSON keeps the value.
    let s = ttam_core::demo::wide_at(NOW);
    let account = s
        .account_usage
        .iter()
        .find(|a| a.status.credits.is_some())
        .unwrap();
    assert_eq!(plan::credits_cell(account).as_deref(), Some("53,137"));
    let once = format_once(&s);
    assert!(
        once.contains("credits 53,137") && !once.contains("53137"),
        "{once}"
    );
    let t = text(&render(&s, &mut UiState::new(), 200, 50));
    assert!(t.contains("53,137") && !t.contains("53137"), "{t}");
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    let mut all = String::new();
    for _ in 0..6 {
        all.push_str(&text(&render(&s, &mut state, 100, 24)));
        key(&mut state, &s, KeyCode::PageDown);
    }
    assert!(
        all.contains("credits   53,137") && !all.contains("53137"),
        "{all}"
    );
    let json = serde_json::to_string(&s).unwrap();
    assert!(json.contains("\"53137.25257\""), "{json}");
}

#[test]
fn spare_width_goes_to_names_and_paths_up_to_their_longest_value() {
    let s = ttam_core::demo::wide_at(NOW);
    let c = ctx(Palette::Dark, false);
    let view = View::build(&s, "", NOW);
    let longest = |col: Col| {
        view.rows
            .iter()
            .filter_map(|row| match row {
                Row::Agent(a) => Some(a),
                _ => None,
            })
            .map(|a| {
                let agent = &s.agents[a.index];
                match col {
                    Col::Agent => tw(&tree_prefix(a)) + tw(&agent_name_text(agent, a.depth)),
                    _ => agent
                        .project
                        .as_deref()
                        .filter(|_| a.depth == 0)
                        .map_or(0, |p| tw(&short_path(p, c.home.as_deref(), usize::MAX))),
                }
            })
            .max()
            .unwrap()
    };
    // Wide enough for everything: no cap stops AGENT or PROJECT.
    let plan = plan_columns(&view, &c, 314, 0);
    assert_eq!(plan.width(Col::Agent), longest(Col::Agent));
    // The longest path and the longest path with its branch.
    assert!(plan.width(Col::Project) > longest(Col::Project));
    assert!(plan.width(Col::Agent) > 40 && longest(Col::Project) > 28);
    let t = text(&render(&s, &mut UiState::without_timeline(), 320, 60));
    // The quiet state's glyph is the only `…`.
    for row in session_rows(&render(&s, &mut UiState::without_timeline(), 320, 60)) {
        let glyphs = usize::from(row.contains("… quiet"));
        assert_eq!(row.matches('…').count(), glyphs, "nothing is cut\n{t}");
    }
    // Narrower, while a name or a path is cut, every cell is used.
    // AGENT and PROJECT get the spare cells three parts to two until one
    // has its longest value, and the other gets the rest.
    let (agent_need, project_need) = (longest(Col::Agent) - 28, longest(Col::Project) - 19);
    for inner in [196usize, 205, 229, 250] {
        let plan = plan_columns(&view, &c, inner, 0);
        let used: usize =
            plan.cols.iter().map(|(_, w)| w).sum::<usize>() + plan.gap * (plan.cols.len() - 1);
        assert!(plan.width(Col::Pid) > 0, "{inner}");
        assert_eq!(used, inner, "{inner}: no dead space while cut");
        let agent_add = plan.width(Col::Agent) - 28;
        let project_add = plan.width(Col::Project) - 19;
        if agent_add < agent_need && project_add < project_need {
            assert!(
                (agent_add * 2).abs_diff(project_add * 3) <= 5,
                "{inner}: {agent_add} and {project_add}"
            );
        } else {
            assert!(
                agent_add == agent_need || project_add == project_need,
                "{inner}: {agent_add} and {project_add}"
            );
        }
    }
}

/// Beside paths that fill PROJECT's cells a branch has only those that
/// every other text leaves, at any width.
#[test]
fn a_branch_beside_a_long_path_takes_no_cell_from_another_column() {
    let mut s = ttam_core::demo::wide_at(NOW);
    // Make MODEL compete with the branch for spare cells too.
    s.agents[0].model = Some("local-reviewer-with-a-long-label".into());
    let mut without = s.clone();
    for agent in &mut without.agents {
        agent.branch = None;
    }
    let c = ctx(Palette::Dark, false);
    let mut wider = 0;
    for inner in 60..=330 {
        let plan = |s| plan_columns(&View::build(s, "", NOW), &c, inner, 1);
        let (with, without) = (plan(&s), plan(&without));
        assert_eq!(with.cols.len(), without.cols.len(), "{inner}");
        for ((col, width), (same, before)) in with.cols.iter().zip(&without.cols) {
            assert_eq!(col, same, "{inner}");
            if *col == Col::Project {
                assert!(width >= before, "{inner}");
                wider += usize::from(width > before);
            } else {
                assert_eq!(width, before, "{inner}: {col:?}");
            }
        }
    }
    assert!(wider > 0, "PROJECT grows for a branch");
}

/// A row with a branch has it whole, or its last part, or that in as many
/// cells as tell it. Only beside short paths, once every column that goes
/// before PROJECT has gone, it is a mark until the table is wide enough.
#[test]
fn a_branch_is_told_at_any_width() {
    let c = ctx(Palette::Dark, false);
    let at = |folder: &dyn Fn(usize) -> String| {
        let mut s = demo();
        for (index, agent) in s.agents.iter_mut().enumerate() {
            agent.project = Some(folder(index));
            agent.worktree_of = None;
        }
        s
    };
    let wide = |folder: &dyn Fn(usize) -> String| {
        let mut s = at(folder);
        for agent in s.agents.iter_mut().filter(|a| a.branch.is_some()) {
            agent.branch = Some("task/a日本語文字列".into());
        }
        s
    };
    for s in [
        demo(),
        ttam_core::demo::wide_at(NOW),
        at(&|index| format!("/work/{index}{}", "project-".repeat(8))),
        at(&|index| format!("~/app{index}")),
        at(&|_| "/a".into()),
        wide(&|index| format!("~/文書/プロジェクト{index}")),
        // Its cut texts leave a cell empty that the branch needs.
        wide(&|_| "~/プロジェクト一覧".into()),
    ] {
        let view = View::build(&s, "", NOW);
        let mut told = HashSet::new();
        for (spacing, inner) in (0..=2).flat_map(|s| (20..=360).map(move |w| (s, w))) {
            let plan = plan_columns(&view, &c, inner, spacing);
            let width = plan.width(Col::Project);
            for row in view.rows.iter().filter(|_| width > 0) {
                let Row::Agent(row) = row else { continue };
                let (segs, _) = cell(&view, row, &plan, Col::Project, width, &c, NOW);
                assert!(width_of(&segs) <= width, "{inner} {spacing}: {segs:?}");
                let branch = s.agents[row.index].branch.as_deref();
                let said = segs.get(2).map(|branch| branch.text.as_str());
                let Some(branch) = branch.filter(|_| row.depth == 0) else {
                    assert_eq!(said, None, "{inner} {spacing}");
                    continue;
                };
                let said = said.unwrap_or_default();
                if said == "…" && !told.contains(&(row.index, spacing)) {
                    assert!(
                        plan.width(Col::Surface) == 0 && width < 19,
                        "{inner} {spacing}"
                    );
                    continue;
                }
                told.insert((row.index, spacing));
                let part = said.strip_prefix('…').filter(|end| !end.is_empty());
                let part = part.is_some_and(|end| branch.ends_with(end));
                // A character of two cells can leave the ninth empty.
                let cells = 9 - usize::from(!said.is_ascii() && branch.contains('日'));
                assert!(
                    said == branch || part || tw(said) >= cells,
                    "{inner} {spacing}: {segs:?}"
                );
            }
        }
    }
}

/// Beside short paths PROJECT has the cells its branches use, and no more.
/// It gives them back before it leaves.
#[test]
fn short_paths_leave_room_for_their_branches() {
    let c = ctx(Palette::Dark, false);
    for (branch, cells) in [
        ("main", 10),
        ("fix/pairing", 17),
        ("feature/very-long-prefix/x", 9),
        ("feature/very-long-name", 19),
    ] {
        let mut s = demo();
        for agent in &mut s.agents {
            agent.project = Some("~/app".into());
            agent.worktree_of = None;
            agent.branch = Some(branch.into());
        }
        let view = View::build(&s, "", NOW);
        let least = |col| {
            let mut plans = (0..=330).map(|inner| plan_columns(&view, &c, inner, 1));
            let plan = plans.find(|plan| plan.width(col) > 0).unwrap();
            plan.width(Col::Project)
        };
        let has = [Col::Project, Col::Surface].map(least);
        assert_eq!(has, [7, cells], "{branch}");
    }
}

#[test]
fn a_branch_is_found_and_named_in_text() {
    let s = demo();
    let view = View::build(&s, "docs/openapi", NOW);
    let found = view.selectable().map(|(_, id)| id).collect::<Vec<_>>();
    let on = s
        .agents
        .iter()
        .filter(|a| a.branch.as_deref() == Some("docs/openapi"));
    assert_eq!(found.len(), on.count());
    assert!(!found.is_empty());
    let once = format_once(&s);
    let line = once
        .lines()
        .find(|l| l.contains("API documentation"))
        .unwrap();
    assert!(line.contains("~/Dev/api · branch docs/openapi"), "{line}");
}

/// The folder of a worktree can have any name, which says nothing of the
/// project.
#[test]
fn a_worktree_goes_by_its_repository() {
    let mut s = demo();
    let row = |s: &Snapshot| {
        let drawn = lines(&render(s, &mut UiState::without_timeline(), 280, 50));
        drawn
            .into_iter()
            .find(|line| line.contains("ttam-ui"))
            .unwrap()
    };
    let agent = &s.agents[0];
    assert_eq!(agent.worktree_of.as_deref(), Some("~/Projects/ttam"));
    let folder = agent.project.clone().unwrap();
    let line = row(&s);
    assert!(
        line.contains(" ~/Projects/ttam feature/wide-layout "),
        "{line}"
    );
    let mut state = UiState::without_timeline();
    state.selected_id = Some(agent.id.clone());
    let details = text(&render(&s, &mut state, 200, 70));
    for says in [&folder, "of ~/Projects/ttam"] {
        assert!(details.contains(says), "{details}");
    }
    for named in ["Projects/ttam", &folder] {
        assert!(
            View::build(&s, named, NOW).selectable().count() > 0,
            "{named}"
        );
    }
    assert!(format_once(&s).contains(" · ~/Projects/ttam · branch feature/wide-layout"));
    // RESOURCES fills the screen. PAUSES shares it with AGENTS.
    for open in ['R', 'W'] {
        let mut state = UiState::without_timeline();
        key(&mut state, &s, KeyCode::Char(open));
        let drawn = lines(&render(&s, &mut state, 280, 50));
        let named = drawn.iter().filter(|line| {
            line.contains("ttam-ui") && line.contains(" ~/Projects/ttam feature/wide-layout ")
        });
        assert_eq!(
            named.count(),
            if open == 'R' { 1 } else { 3 },
            "{}",
            drawn.join("\n")
        );
    }
    // Beside another worktree of the repository each has its branch.
    let other = s.agents.iter_mut().find(|a| a.name == "API documentation");
    let other = other.unwrap();
    other.project = Some("~/.t3/worktrees/ttam/t3-81b7d2e4".into());
    other.worktree_of = Some("~/Projects/ttam".into());
    other.branch = Some("fix/row-alignment".into());
    for width in [160, 200] {
        let drawn = lines(&render(&s, &mut UiState::without_timeline(), width, 50));
        for (name, branch) in [("ttam-ui", "wide-layout"), ("API doc", "row-align")] {
            let line = drawn.iter().find(|line| line.contains(name)).unwrap();
            let told = line.contains("ttam ") && line.contains(branch);
            assert!(told, "{line}");
        }
    }
    // On no branch nothing else tells it from the repository's own folder.
    s.agents[0].branch = None;
    let line = row(&s);
    assert!(line.contains(&format!(" {folder} ")), "{line}");
}

/// Where a view says the project, it says of no two sessions the same.
#[test]
fn worktrees_of_a_repository_read_apart_at_every_width() {
    let two = &["worktree-bright-running-fox", "worktree-quiet-river"][..];
    for (repository, branches, other) in [
        ("~/Dev/service", two, None),
        (
            "~/Projects/storefront",
            two,
            Some("~/Projects/storefront/storefront"),
        ),
        (
            "~/Projects/portal",
            &[
                "feature/web/checkout/validation",
                "feature/web/checkout/summary",
                "feature/api/checkout/validation",
                "feature/api/checkout/summary",
            ],
            None,
        ),
    ] {
        let mut s = demo();
        let places = branches.iter().enumerate().map(|(n, branch)| {
            let own = format!("~/.t3/worktrees/5e1f0c2d{n}/shop");
            (own, Some(repository.to_owned()), *branch)
        });
        let places: Vec<_> = places
            .chain(other.map(|other| (other.to_owned(), None, "main")))
            .collect();
        s.agents
            .retain(|a| a.parent_id.is_none() && a.shared_with.is_none());
        s.agents.truncate(places.len());
        for (agent, (own, repository, branch)) in s.agents.iter_mut().zip(places.clone()) {
            agent.name = "runner".into();
            agent.surface = None;
            agent.project = Some(own);
            agent.worktree_of = repository;
            agent.branch = Some(branch.into());
            agent.timeline = vec![ttam_core::model::Stretch::new(
                Activity::Waiting,
                NOW - 60_000,
            )];
        }
        for (open, heading, column, next) in [
            (None, "STATE  ", "PROJECT", Some("MODEL")),
            (Some('W'), "TIME↓", "PROJECT", None),
            (Some('R'), "MEM↓", "PROCESS", None),
        ] {
            let mut state = UiState::without_timeline();
            state.shown.events = false;
            state.shown.plan = false;
            if let Some(open) = open {
                key(&mut state, &s, KeyCode::Char(open));
            }
            let mut told = 0;
            for width in (85..=175).step_by(2) {
                let drawn = lines(&render(&s, &mut state, width, 60));
                let list = drawn.iter().skip_while(|line| !line.contains(heading));
                let list: Vec<_> = list.take_while(|line| !line.contains('╰')).collect();
                let at = |word| {
                    let (before, _) = list.first()?.split_once(word)?;
                    Some(before.chars().count())
                };
                let Some(from) = at(column) else {
                    continue;
                };
                let to = next.and_then(at).unwrap_or(usize::MAX);
                let rows = list.iter().filter(|line| line.contains(" runner "));
                let rows = rows.map(|line| line.chars().take(to).skip(from).collect());
                let rows: Vec<String> = rows.collect();
                assert_eq!(rows.len(), places.len(), "{width}: {rows:#?}");
                // RESOURCES has the project after the name, or not.
                let more = |said: &&String| said.trim_matches([' ', '│']) != "runner";
                let said: HashSet<_> = rows.iter().filter(more).collect();
                if !said.is_empty() {
                    assert_eq!(said.len(), rows.len(), "{width}: {rows:#?}");
                    // AGENTS has room for a short name with its branch.
                    let named = rows.iter().all(|row| row.contains("service"));
                    let short = open.is_none() && repository == "~/Dev/service";
                    assert!(named || !short, "{width}: {rows:#?}");
                    told += 1;
                }
            }
            assert!(told > 10, "{open:?}: {told}");
        }
    }
}

#[test]
fn shared_hosts_sit_in_the_cpu_mem_and_pid_columns() {
    let s = demo();
    let row_of = |all: &[String], needle: &str| {
        all.iter()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("no {needle}\n{}", all.join("\n")))
            .clone()
    };
    // At 200 columns: CPU, MEM and PID end where a session row's do, and
    // the label sits left of the CPU column.
    let all = lines(&render(&s, &mut UiState::without_timeline(), 200, 50));
    let host = row_of(&all, "▍CODEX · codex-work");
    let own = row_of(&all, "API documentation");
    assert_eq!(
        end_col(&host, "1.2"),
        end_col(&own, "6.8"),
        "CPU\n{host}\n{own}"
    );
    assert_eq!(
        end_col(&host, "340M"),
        end_col(&own, "220M"),
        "MEM\n{host}\n{own}"
    );
    assert_eq!(
        end_col(&host, "7700"),
        end_col(&own, "7801"),
        "PID\n{host}\n{own}"
    );
    assert!(
        end_col(&host, "host · 3 threads") < end_col(&own, "1h30") + 2 + 7,
        "{host}"
    );
    let cpu = &host[host.find("host · 3 threads").unwrap()..];
    assert!(!cpu.contains('%'), "no percent sign, like the rows: {host}");
    // Without a PID column the label carries the PID; without CPU, MEM
    // and PID the label alone ends at the table's last column.
    let all = lines(&render(&s, &mut UiState::without_timeline(), 130, 50));
    let host = row_of(&all, "▍CODEX · codex-work");
    let own = row_of(&all, "API documentation");
    assert!(host.contains("host 7700 · 3 threads"), "{host}");
    assert_eq!(end_col(&host, "1.2"), end_col(&own, "6.8"), "{host}\n{own}");
    let all = lines(&render(&s, &mut UiState::without_timeline(), 100, 50));
    let host = row_of(&all, "▍CODEX · codex-work");
    assert!(host.contains("host 7700 · 3 threads"), "{host}");
    assert!(!host.contains("1.2") && !host.contains("340M"), "{host}");
    // A narrow title gives up the thread count before the label.
    let mut long = s.clone();
    for agent in long.agents.iter_mut().filter(|a| a.profile == "codex-work") {
        agent.profile = "codex-work-with-a-rather-long-profile-label-here-too".into();
    }
    let all = lines(&render(&long, &mut UiState::without_timeline(), 130, 60));
    let host = row_of(&all, "▍CODEX · codex-work");
    assert!(
        host.contains("host 7700") && !host.contains("threads"),
        "{host}"
    );

    // A second host in a group gets its own line under the header.
    let wide = ttam_core::demo::wide_at(NOW);
    let view = View::build(&wide, "", NOW);
    let hosts: Vec<u32> = view
        .rows
        .iter()
        .filter_map(|row| match row {
            Row::Host(_, host) => Some(host.pid),
            _ => None,
        })
        .collect();
    assert_eq!(hosts, [7900]);
    assert_eq!(view.agent_rows, 19, "host lines are not sessions");
    let all = lines(&render(&wide, &mut UiState::without_timeline(), 235, 50));
    let first = row_of(&all, "▍CODEX · codex-work");
    let second = row_of(&all, "host · 2 threads");
    assert!(first.contains("host · 3 threads"), "{first}");
    assert_eq!(end_col(&first, "7700"), end_col(&second, "7900"));
    assert_eq!(end_col(&first, "340M"), end_col(&second, "280M"));
    let t = text(&render(&wide, &mut UiState::without_timeline(), 235, 50));
    let t = t.split("╭ RESOURCES").next().unwrap();
    assert_eq!(t.matches("280M").count(), 1, "{t}");
    assert_eq!(t.matches("↳ 7900").count(), 2, "{t}");
    // Without the CPU, MEM and PID columns the label ends at the last
    // column and carries the PID, and a host's own line is never blank.
    for (w, h) in [(80, 24), (100, 30), (100, 40), (110, 40)] {
        let mut state = UiState::without_timeline();
        state.shown.plan = false;
        state.shown.events = false;
        state.shown.resources = false;
        let buf = render(&wide, &mut state, w, h);
        let columns = header(&buf);
        assert!(
            !columns.contains("CPU") && !columns.contains("MEM") && !columns.contains("PID"),
            "{columns}"
        );
        let all = lines(&buf);
        let at = all
            .iter()
            .position(|l| l.contains("▍CODEX · codex-work"))
            .unwrap();
        let line = &all[at];
        assert!(line.contains("71%"), "{w}x{h}: {line}");
        let host = line.contains("host 7700 · 3 threads");
        assert_eq!(host, w > 80, "{w}x{h}: {line}");
        assert!(
            all[at + 1].contains("host 7900 · 2 threads"),
            "{w}x{h}: {}",
            all[at + 1]
        );
    }
    // Selection skips host lines in a short window too.
    let mut state = UiState::without_timeline();
    state.selected_id = Some("codex-work-api".into());
    for _ in 0..20 {
        key(&mut state, &wide, KeyCode::Up);
    }
    let t = text(&render(&wide, &mut state, 40, 12));
    assert!(
        selected_line(&render(&wide, &mut state, 40, 12)).is_some(),
        "{t}"
    );
    // Plain output lists both hosts on the group's line.
    let once = format_once(&wide);
    assert!(
        once.contains("host 7700") && once.contains("host 7900"),
        "{once}"
    );
}

#[test]
fn shared_hosts_alone_still_get_the_mem_and_pid_columns() {
    // Every session in view shares one host: its memory and PID still
    // need the MEM and PID columns, at any spacing.
    let mut s = ttam_core::demo::wide_at(NOW);
    s.agents.retain(|a| a.owner.pid == 7700);
    s.resources.retain(|r| r.owner.pid == 7700);
    assert!(s.agents.len() >= 2);
    let view = View::build(&s, "", NOW);
    assert!(
        s.agents
            .iter()
            .enumerate()
            .all(|(i, _)| !matches!(view.owned(i), Owned::Own(_))),
        "no row owns its process"
    );
    for spacing in 0..=2u8 {
        let layout = LayoutSettings {
            spacing,
            ..LayoutSettings::default()
        };
        let buf = render_layout(&s, layout, &[KeyCode::Char('t')], 235, 50);
        let columns = header(&buf);
        let t = text(&buf);
        for col in ["CPU", "MEM", "PID"] {
            assert!(columns.contains(col), "spacing {spacing}: no {col}\n{t}");
        }
        let all = lines(&buf);
        let host = all
            .iter()
            .find(|l| l.contains("▍CODEX · codex-work"))
            .unwrap_or_else(|| panic!("no host line\n{t}"));
        assert_eq!(end_col(host, "340M"), end_col(&columns, "MEM"), "{t}");
        assert_eq!(end_col(host, "7700"), end_col(&columns, "PID"), "{t}");
    }
}

#[test]
fn agents_keep_the_whole_rate_and_memory_unit_on_each_kind_of_process_line() {
    // A group head, an individual agent and a second host on its own line.
    for pid in [7700, 7801, 7900] {
        let rate = "12500";
        let mut s = ttam_core::demo::wide_at(NOW);
        let resource = s.resources.iter_mut().find(|r| r.owner.pid == pid).unwrap();
        resource.cpu_percent = Some(12500.0);
        resource.rss_bytes = 128 << 30;
        s.resources
            .iter_mut()
            .find(|r| r.owner.pid == 3812)
            .unwrap()
            .cpu_percent = None;
        let buf = render(&s, &mut UiState::without_timeline(), 320, 60);
        let rows = lines(&buf);
        let line = rows
            .iter()
            .find(|line| line.contains("128.0G"))
            .unwrap_or_else(|| panic!("no complete memory value for {pid}"));
        let other = rows.iter().find(|line| line.contains("ttam-ui")).unwrap();
        assert_eq!(
            end_col(line, rate),
            end_col(other, "23.4"),
            "{line}\n{other}"
        );
        let last_bar =
            |s: &str, value: &str| s[..s.find(value).unwrap()].trim_end().chars().count();
        assert_eq!(
            last_bar(line, rate),
            last_bar(other, "23.4"),
            "{line}\n{other}"
        );
        let unknown = rows.iter().find(|line| line.contains("380M")).unwrap();
        assert_eq!(end_col(line, rate), end_col(unknown, "—"), "{unknown}");
        assert_eq!(last_bar(line, rate), last_bar(unknown, "—"), "{unknown}");
        let labels = header(&buf);
        assert_eq!(end_col(line, "128.0G"), end_col(&labels, "MEM"), "{line}");
        assert_eq!(
            end_col(line, &pid.to_string()),
            end_col(&labels, "PID"),
            "{line}"
        );
    }
}

#[test]
fn crossing_one_full_core_does_not_shift_the_columns() {
    let mut s = ttam_core::demo::wide_at(NOW);
    let mut heading = None;
    for (cpu, expected) in [
        (99.9, "99.9"),
        (99.95, "99.9"),
        (99.97, "100"),
        (100.2, "100"),
    ] {
        s.resources
            .iter_mut()
            .find(|r| r.owner.pid == 41230)
            .unwrap()
            .cpu_percent = Some(cpu);
        let buf = render(&s, &mut UiState::without_timeline(), 192, 32);
        let labels = header(&buf);
        let reference = heading.get_or_insert_with(|| labels.clone());
        assert_eq!(&labels, reference, "{cpu}");
        let rows = lines(&buf);
        let line = rows.iter().find(|line| line.contains("ttam-ui")).unwrap();
        assert!(
            line.split_whitespace().any(|cell| cell == expected),
            "{line}"
        );
    }
}

#[test]
fn a_wide_reading_does_not_push_a_column_out_of_agents() {
    let s = ttam_core::demo::wide_at(NOW);
    let mut wide = s.clone();
    let host = wide
        .resources
        .iter_mut()
        .find(|r| r.owner.pid == 7900)
        .unwrap();
    host.cpu_percent = Some(12500.0);
    host.rss_bytes = 128 << 30;
    let before = View::build(&s, "", NOW);
    let after = View::build(&wide, "", NOW);
    let c = ctx(Palette::Dark, false);
    for inner in 80..=220 {
        let old = plan_columns(&before, &c, inner, 1);
        let new = plan_columns(&after, &c, inner, 1);
        assert!(
            old.cols
                .iter()
                .map(|(col, _)| col)
                .eq(new.cols.iter().map(|(col, _)| col)),
            "{inner}: {:?} -> {:?}",
            old.cols,
            new.cols
        );
        assert!(new.end() <= inner);
    }
}

#[test]
fn a_wide_shared_host_pid_sets_the_pid_column_width() {
    // Rows with their own process have short PIDs; the second shared
    // host's PID is wider and must show whole on its host line.
    let mut s = ttam_core::demo::wide_at(NOW);
    let wide = ProcessKey {
        pid: 4_000_000_000,
        started: 1,
    };
    for agent in s.agents.iter_mut().filter(|a| a.owner.pid == 7900) {
        agent.owner = wide;
    }
    for resource in s.resources.iter_mut().filter(|r| r.owner.pid == 7900) {
        resource.owner = wide;
    }
    let view = View::build(&s, "", NOW);
    assert!(
        (0..s.agents.len()).any(|i| matches!(view.owned(i), Owned::Own(_))),
        "independent rows are present"
    );
    let plan = plan_columns(&view, &ctx(Palette::Dark, false), 314, 0);
    assert_eq!(plan.width(Col::Pid), 10);
    let buf = render(&s, &mut UiState::without_timeline(), 320, 60);
    let t = text(&buf);
    assert!(t.contains("4000000000") && !t.contains("4000…"), "{t}");
    let columns = header(&buf);
    let host = lines(&buf)
        .into_iter()
        .find(|l| l.contains("host · 2 threads"))
        .unwrap_or_else(|| panic!("no second host line\n{t}"));
    assert_eq!(
        end_col(&host, "4000000000"),
        end_col(&columns, "PID"),
        "{t}"
    );
}

#[test]
fn spacing_widens_every_column_gap_and_the_top_bar() {
    let s = demo();
    let mut previous: Option<usize> = None;
    let mut plans: Vec<Vec<String>> = Vec::new();
    for spacing in 0..=2u8 {
        let layout = LayoutSettings {
            spacing,
            ..LayoutSettings::default()
        };
        let buf = render_layout(
            &s,
            layout,
            &[KeyCode::Char('t'), KeyCode::Char('h')],
            200,
            50,
        );
        let all = lines(&buf);
        let header = header(&buf);
        let top = all.iter().position(|l| l.contains("╭ PLAN")).unwrap();
        let end = top + all[top..].iter().position(|l| l.contains('╰')).unwrap();
        plans.push(all[top..=end].to_vec());
        let bar = &all[0];
        let events = all
            .iter()
            .find(|l| l.contains("scan fixtures") && l.contains('▲'))
            .unwrap();
        let helper = all
            .iter()
            .find(|l| l.contains("Codex app server") && l.contains("VS Code"))
            .unwrap();
        let extra = usize::from(spacing);
        // STATE is 13 cells: the gap after it is 2 plus the spacing.
        assert_eq!(
            end_col(&header, "SURFACE") - end_col(&header, "STATE"),
            13 - 5 + 2 + extra + 7,
            "{header}"
        );
        assert_eq!(
            end_col(bar, "working") - end_col(bar, "agents 12"),
            3 + extra + 7,
            "{bar}"
        );
        assert!(
            events.contains(&format!("4m{0}▲{0}Claude", " ".repeat(1 + extra))),
            "{events}"
        );
        // HELPERS: the gap between the label and the detail.
        assert!(
            helper.contains(&format!(
                "Codex app server{}VS Code",
                " ".repeat(23 - 16 + 2 + extra)
            )),
            "{helper}"
        );
        let sample = end_col(events, "Claude");
        if let Some(before) = previous {
            assert!(sample > before, "{spacing}: {sample} after {before}");
        }
        previous = Some(sample);
        assert_complete_cards(&buf, &format!("spacing {spacing}"));
        assert_invariants(&buf, &format!("spacing {spacing}"), true);
    }
    // PLAN's blocks stand alike at every spacing.
    assert!(plans.windows(2).all(|two| two[0] == two[1]), "{plans:?}");
    // Extra spacing keeps the top bar's wide gaps where the reference
    // layout narrows them: the bar drops items instead.
    for (w, h) in [(160, 40), (120, 30), (100, 24)] {
        let bars: Vec<String> = (0..=2u8)
            .map(|spacing| {
                let layout = LayoutSettings {
                    spacing,
                    ..LayoutSettings::default()
                };
                lines(&render_layout(&s, layout, &[], w, h)).remove(0)
            })
            .collect();
        for (spacing, bar) in bars.iter().enumerate().skip(1) {
            assert_ne!(bar, &bars[spacing - 1], "{w}x{h} +{spacing}");
            assert_eq!(
                end_col(bar, "working") - end_col(bar, "agents 12"),
                3 + spacing + 7,
                "{w}x{h} +{spacing}: {bar}"
            );
        }
    }
    // DETAILS columns share the card's width at every spacing: the gap
    // grows, the cells that do not divide evenly go to the first
    // columns, and none are left after the last one.
    for (w, spacing) in (198..=200).flat_map(|w| (0..=2u8).map(move |sp| (w, sp))) {
        let layout = LayoutSettings {
            spacing,
            ..LayoutSettings::default()
        };
        let all = lines(&render_layout(&s, layout, &[KeyCode::Down], w, 50));
        let line = all
            .iter()
            .find(|l| l.contains("IDENTITY") && l.contains("RESOURCES"))
            .unwrap_or_else(|| panic!("{w} +{spacing}: no DETAILS"));
        let start = |needle: &str| end_col(line, needle) - needle.chars().count();
        let gap = 3 + usize::from(spacing);
        let end = line.chars().count() - 3;
        let starts = [start("IDENTITY"), start("ACTIVITY"), start("RESOURCES")];
        let widths = [
            starts[1] - starts[0] - gap,
            starts[2] - starts[1] - gap,
            end - starts[2],
        ];
        assert!(
            widths[0] >= widths[1] && widths[1] >= widths[2] && widths[0] - widths[2] <= 1,
            "{w} +{spacing}: {widths:?}\n{line}"
        );
    }
    // Every size keeps its bounds with the widest spacing.
    for (w, h) in [
        (160, 40),
        (120, 30),
        (100, 24),
        (80, 24),
        (60, 20),
        (40, 12),
    ] {
        let layout = LayoutSettings {
            spacing: 2,
            ..LayoutSettings::default()
        };
        let buf = render_layout(&s, layout, &[KeyCode::Down], w, h);
        assert_invariants(&buf, &format!("{w}x{h} spacing 2"), true);
    }
}

#[test]
fn unknown_for_every_row_columns_collapse() {
    let mut s = demo();
    for agent in &mut s.agents {
        agent.model = None;
        agent.usage = Usage::default();
        agent.shared_with = None;
    }
    s.resources.clear();
    let view = View::build(&s, "", NOW);
    let plan = plan_columns(&view, &ctx(Palette::Dark, false), 194, 0);
    let cols: Vec<Col> = plan.cols.iter().map(|(c, _)| *c).collect();
    assert!(
        !cols.contains(&Col::Context) && !cols.contains(&Col::Model),
        "{cols:?}"
    );
    // Hosted threads still point at their host; nothing else is measured.
    assert!(!cols.contains(&Col::Mem), "{cols:?}");
    let t = text(&render(&s, &mut UiState::new(), 200, 50));
    assert!(
        !header(&render(&s, &mut UiState::new(), 200, 50)).contains("CONTEXT"),
        "{t}"
    );
}

/// Each group's title and the names of its rows, in order.
fn groups_of(s: &Snapshot) -> Vec<(String, Vec<String>)> {
    let view = View::build(s, "", NOW);
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for row in &view.rows {
        match row {
            Row::Group(g) => groups.push((group_title(g.provider, &g.profile), Vec::new())),
            Row::Agent(a) => groups
                .last_mut()
                .unwrap()
                .1
                .push(s.agents[a.index].name.clone()),
            _ => {}
        }
    }
    groups
}

fn titles(s: &Snapshot) -> Vec<String> {
    groups_of(s).into_iter().map(|(title, _)| title).collect()
}

/// The demo with its two Codex homes listed the other way round.
fn codex_homes_swapped(s: &mut Snapshot) {
    let codex: Vec<usize> = (0..s.homes.len())
        .filter(|&at| s.homes[at].provider == Provider::Codex)
        .collect();
    s.homes.swap(codex[0], codex[1]);
}

#[test]
fn groups_follow_the_order_of_homes_not_the_labels_alphabet() {
    let mut s = demo();
    let listed = [
        "CLAUDE CODE",
        "CODEX · codex-work",
        "CODEX · codex-personal",
        "ANTIGRAVITY",
    ];
    assert_eq!(titles(&s), listed);
    codex_homes_swapped(&mut s);
    assert_eq!(
        titles(&s),
        [listed[0], listed[2], listed[1], listed[3]],
        "the homes' order, not the rows'"
    );
    // A row whose home is not listed follows its provider's listed
    // homes, though its label comes first in the alphabet.
    let mut unlisted = s
        .agents
        .iter()
        .find(|a| a.name == "Release checklist")
        .unwrap()
        .clone();
    unlisted.id = "unlisted".into();
    unlisted.home_id = "codex-0000000000000009".into();
    unlisted.conversation.home_id = unlisted.home_id.clone();
    unlisted.profile = "a-codex-home".into();
    s.agents.push(unlisted);
    assert_eq!(
        titles(&s),
        [
            listed[0],
            listed[2],
            listed[1],
            "CODEX · a-codex-home",
            listed[3]
        ]
    );
}

#[test]
fn two_homes_under_one_label_stay_two_groups() {
    let mut s = demo();
    let personal = s
        .homes
        .iter()
        .find(|h| h.label == "codex-personal")
        .unwrap()
        .id
        .clone();
    for home in s.homes.iter_mut().filter(|h| h.id == personal) {
        home.label = "codex-work".into();
    }
    for a in s.agents.iter_mut().filter(|a| a.home_id == personal) {
        a.profile = "codex-work".into();
    }
    let codex: Vec<_> = groups_of(&s)
        .into_iter()
        .filter(|(title, _)| title == "CODEX · codex-work")
        .collect();
    assert_eq!(codex.len(), 2, "{codex:?}");
    assert!(
        !codex[0].1.contains(&"Garden planner".to_owned()),
        "{codex:?}"
    );
    assert!(
        codex[0].1.contains(&"Release checklist".to_owned()),
        "{codex:?}"
    );
    assert_eq!(codex[1].1, ["Garden planner"]);
    let t = text(&render(&s, &mut UiState::new(), 200, 50));
    assert!(t.contains("CODEX · codex-work   1 session "), "{t}");
    assert!(t.contains("CODEX · codex-work   4 sessions"), "{t}");
}

#[test]
fn a_selection_survives_a_pass_that_reorders_the_groups() {
    let mut s = demo();
    let mut state = UiState::without_timeline();
    select(&mut state, &s, "Garden planner");
    let chosen = state.selected_id.clone();
    render(&s, &mut state, 200, 50);
    let before = View::build(&s, "", NOW).selected_row(chosen.as_ref());
    codex_homes_swapped(&mut s);
    s.generation += 1;
    state.reconcile(&s, NOW);
    let t = text(&render(&s, &mut state, 60, 20));
    let after = View::build(&s, "", NOW).selected_row(chosen.as_ref());
    assert_eq!(state.selected_id, chosen);
    assert_ne!(before, after, "the groups moved");
    assert!(t.contains("›✗ failed        Garden planner"), "{t}");
}

#[test]
fn a_narrow_table_orders_groups_as_homes_are_listed() {
    let s = demo();
    let t = text(&render(&s, &mut UiState::new(), 40, 40));
    let at = |title: &str| t.find(title).unwrap_or_else(|| panic!("{title}\n{t}"));
    assert!(
        at("▍CODEX · codex-work") < at("▍CODEX · codex-personal"),
        "{t}"
    );
    assert!(at("▍CODEX · codex-personal") < at("▍ANTIGRAVITY"), "{t}");
}

#[test]
fn demo_fixture_matches_the_audit_scope() {
    let s = demo();
    let view = View::build(&s, "", NOW);
    assert_eq!(s.agents.len(), 17);
    assert_eq!(view.groups(), 4);
    // An Antigravity CLI session, one an ACP client started, and its
    // subagent, none with a context window.
    let agy: Vec<&Agent> = s
        .agents
        .iter()
        .filter(|a| a.provider == Provider::Antigravity)
        .collect();
    assert!(agy.iter().any(|a| a.surface.as_deref() == Some("cli")));
    assert!(agy.iter().any(|a| a.surface.as_deref() == Some("t3-code")));
    assert!(agy.iter().any(|a| a.parent_id.is_some()));
    assert!(agy.iter().all(|a| a.usage.context_capacity.is_none()));
    assert!(
        s.diagnostics
            .iter()
            .any(|d| d.source.starts_with("antigravity:") && d.severity == Severity::Info)
    );
    assert!(
        view.rows
            .iter()
            .any(|r| matches!(r, Row::Agent(a) if a.depth == 2))
    );
    let shown: HashSet<_> = view.shown.iter().map(|s| s.label()).collect();
    for state in [
        "working",
        "waiting",
        "shell",
        "idle",
        "suspended",
        "quiet",
        "unknown",
    ] {
        assert!(shown.contains(state), "missing {state}");
    }
    assert!(s.agents.iter().any(|a| a.shared_with.is_some()));
    assert_eq!(
        view.hosts.values().filter(|host| host.threads == 3).count(),
        1
    );
    assert!(
        s.agents
            .iter()
            .any(|a| a.usage.context_tokens.is_some() && a.usage.context_capacity.is_none())
    );
    assert!(s.agents.iter().any(|a| a.usage.context_tokens.is_none()));
    assert_eq!(s.account_usage.len(), 4);
    assert!(s.account_usage.iter().any(|a| a.status.live));
    assert!(
        s.account_usage
            .iter()
            .any(|a| !a.status.live && a.observed_at_ms.is_some())
    );
    assert!(
        s.account_usage
            .iter()
            .any(|a| a.status.limited.is_some() && a.status.credits.is_some())
    );
    assert!(s.account_usage.iter().any(|a| matches!(
        window_state(plan::own(a, WindowKind::Session), NOW),
        WindowState::Reset
    )));
    assert_eq!(s.helpers.len(), 5);
    assert_eq!(
        s.diagnostics
            .iter()
            .filter(|d| d.severity != Severity::Info)
            .count(),
        2
    );
    assert_eq!(s.events.len(), 23);
    assert_eq!(s.host, "demo-host");
    // Scenario exports are frozen: the same input renders the same frame.
    let a = export::render(&Scenario::new("x", demo(), 80, 24));
    let b = export::render(&Scenario::new("x", demo(), 80, 24).clone());
    assert_eq!(export::text(&a), export::text(&b));
    let _ = Step::Frame(1, 1);
}
