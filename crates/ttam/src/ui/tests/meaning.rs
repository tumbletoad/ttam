use super::*;

/// The head of `entry`'s block, 60 cells wide, as an account of its own.
fn head_of(entry: &AccountUsage) -> String {
    let accounts = accounts(std::slice::from_ref(entry), &[]);
    let t = Theme::new(Palette::Dark);
    let head = blocks::Block::of(&accounts[0], NOW, t).head(60, t);
    head.into_iter().map(|s| s.text).collect()
}

#[test]
fn an_account_without_plan_usage_is_calm_until_a_check_fails() {
    let mut s = demo();
    let account = &mut s.account_usage[1];
    account.windows.clear();
    account.observed_at_ms = None;
    account.status = AccountStatus {
        unavailable: Some("Synthetic API key sign-in.".into()),
        ..AccountStatus::default()
    };
    let status = |account: &AccountUsage| head_of(account);
    assert!(status(&s.account_usage[1]).ends_with("  ⊘ no plan usage"));
    assert!(format_once(&s).contains("no plan usage"));
    let t = text(&render(&s, &mut UiState::new(), 200, 50));
    assert!(t.contains("⊘"), "{t}");
    s.account_usage[1].status.error = Some("timeout".into());
    assert!(status(&s.account_usage[1]).ends_with("  ! failed"));
}

#[test]
fn limited_usage_keeps_refresh_and_failure_visible() {
    let mut s = demo();
    let index = s
        .account_usage
        .iter()
        .position(|a| a.status.limited.is_some())
        .unwrap();
    s.account_usage[index].status.error = Some("timeout".into());
    s.account_usage[index].status.live = false;
    let account = &s.account_usage[index];
    let status = head_of(account);
    assert!(status.ends_with("  ! failed · cached 1m"), "{status}");
    let once = format_once(&s);
    let line = " · ! failed · cached 1m · 5h — · ✗ week 100% ";
    assert!(once.contains(line), "{once}");
    let usage = usage_text(&s, NOW);
    assert!(
        usage.contains("! failed · cached 1m · ✗ weekly limit\nerror     timeout\n"),
        "{usage}"
    );
    s.account_usage[index].status.refreshing = true;
    let t = text(&render(&s, &mut UiState::new(), 200, 50));
    assert!(
        t.contains("◌ ! failed · cached 1m") && t.contains("│ ✗ week "),
        "{t}"
    );
}

#[test]
fn context_shares_agree_at_half_points_and_only_read_empty_or_full_when_exact() {
    let mut s = demo();
    s.agents.retain(|a| a.name == "Garden planner");
    for (used, table, full) in [
        (109_000, "54%", "54%"),
        (115_000, "58%", "58%"),
        (0, "0%", "0%"),
        (1, "<1%", "<1%"),
        (1_000, "<1%", "<1%"),
        (1_001, "1%", "1%"),
        (198_999, "99%", "99%"),
        (199_000, ">99%", ">99%"),
        (199_999, ">99%", ">99%"),
        (200_000, "100%", "100%"),
        (200_001, ">1×", ">100%"),
        (201_000, ">1×", ">100%"),
        (201_001, "101%", "101%"),
        (2_000_000, ">9×", "1000%"),
    ] {
        s.agents[0].usage = Usage {
            context_tokens: Some(used),
            context_capacity: Some(200_000),
            output_since_start: Some(725),
            ..Usage::default()
        };
        let mut state = UiState::without_timeline();
        let frame = text(&render(&s, &mut state, 160, 40));
        let row = frame.lines().find(|line| line.contains("Garden")).unwrap();
        assert!(row.contains(&format!(" {table} +725")), "{used}: {row}");
        select(&mut state, &s, "Garden planner");
        key(&mut state, &s, KeyCode::Enter);
        let details = text(&render(&s, &mut state, 120, 40));
        assert!(details.contains(&format!("({full})")), "{used}: {details}");
        let once = format_once(&s);
        assert!(
            once.contains(&format!(" {full} · +725 out")),
            "{used}: {once}"
        );
    }
}

#[test]
fn a_context_share_stays_whole_in_the_selected_session_pane() {
    let mut s = demo();
    s.agents.retain(|a| a.name == "Garden planner");
    for (used, label, share) in [
        (999_999, "999,999", ">99%"),
        (1_000_001, "1,000,001", ">100%"),
    ] {
        s.agents[0].usage = Usage {
            context_tokens: Some(used),
            context_capacity: Some(1_000_000),
            context_source: Some("last request".into()),
            ..Usage::default()
        };
        let mut state = UiState::without_timeline();
        select(&mut state, &s, "Garden planner");
        for width in [41, 78, 118, 160] {
            let frame = text(&render(&s, &mut state, width, 68));
            let context = frame
                .lines()
                .find(|line| line.contains("context "))
                .unwrap();
            assert!(
                (context.contains(label) && context.contains(&format!("({share})")))
                    || context.contains(&format!("{used}/1000000 {share}")),
                "{width}: {context}"
            );
            let window = frame.lines().find(|line| line.contains("window ")).unwrap();
            assert!(window.contains("1,000,000"), "{width}: {window}");
        }
    }
}

#[test]
fn a_context_pair_survives_the_last_visible_line_of_details() {
    let mut s = demo();
    s.agents.retain(|a| a.name == "Garden planner");
    for (used, capacity, share) in [
        (199_999, 200_000, ">99%"),
        (200_001, 200_000, ">100%"),
        (1_234_568, 1_234_567, ">100%"),
    ] {
        s.agents[0].usage = Usage {
            context_tokens: Some(used),
            context_capacity: Some(capacity),
            context_source: Some("last request".into()),
            ..Usage::default()
        };
        let mut state = UiState::without_timeline();
        select(&mut state, &s, "Garden planner");
        state.shown.resources = false;
        // Without PLAN and with it.
        for (width, height, plan) in [(114, 20, false), (118, 31, true), (120, 31, true)] {
            state.shown.plan = plan;
            let frame = text(&render(&s, &mut state, width, height));
            assert!(!frame.contains("window    "), "{frame}");
            let context = frame
                .lines()
                .find(|line| line.contains("context   "))
                .expect(&frame);
            let counts = context.replace(',', "").replace(" of ", "/");
            assert!(
                counts.contains(&format!("{used}/{capacity}")) && context.contains(share),
                "{width}×{height}: {context}"
            );
        }
    }
}

#[test]
fn context_counts_that_look_equal_after_abbreviation_are_distinguished() {
    let mut s = demo();
    s.agents.retain(|a| a.name == "Garden planner");
    for (used, label) in [(199_999, "199,999"), (200_001, "200,001")] {
        s.agents[0].usage.context_tokens = Some(used);
        s.agents[0].usage.context_capacity = Some(200_000);
        let mut state = UiState::new();
        select(&mut state, &s, "Garden planner");
        key(&mut state, &s, KeyCode::Enter);
        let details = text(&render(&s, &mut state, 120, 40));
        assert!(
            details.contains(&format!("{label} of 200,000")),
            "{details}"
        );
        let once = format_once(&s);
        assert!(once.contains(&format!("context {label}/200,000")), "{once}");
    }
}

#[test]
fn context_percent_needs_an_authoritative_window() {
    let mut s = demo();
    let index = s.agents.iter().position(|a| a.name == "notes").unwrap();
    s.agents[index].usage = Usage {
        stored_total_tokens: Some(900_000),
        context_capacity: Some(200_000),
        ..Usage::default()
    };
    let t = text(&render(&s, &mut UiState::new(), 160, 40));
    let row = t.lines().find(|l| l.contains("notes")).unwrap();
    assert!(!row.contains('%') || row.contains("haiku"), "{row}");
    assert!(!row.contains("450%") && !row.contains("900k"), "{row}");
    let garden = t.lines().find(|l| l.contains("Garden planner")).unwrap();
    assert!(garden.contains("80k") && garden.contains('?'), "{garden}");
}

#[test]
fn reported_rows_and_quiet_never_change_verification() {
    let s = demo();
    let view = View::build(&s, "", NOW);
    let counts = view.counts();
    assert_eq!(counts.agents, 12);
    assert_eq!(counts.reported, 3);
    let quiet = s
        .agents
        .iter()
        .position(|a| a.name == "Check resize behaviour")
        .unwrap();
    assert_eq!(view.shown[quiet], Shown::Quiet);
    assert_eq!(s.agents[quiet].liveness, Liveness::Reported);
    assert_eq!(s.agents[quiet].activity, Activity::Working);
    // A verified row never becomes quiet, however long it is silent.
    let idle = s
        .agents
        .iter()
        .position(|a| a.name == "Old migration plan")
        .unwrap();
    assert_eq!(view.shown[idle], Shown::Unknown);
    let once = format_once(&s);
    assert!(
        once.contains("reported") && once.contains("verified"),
        "{once}"
    );
    // Reported state words are softened and italic; verified are not.
    let buf = render(&s, &mut UiState::new(), 160, 40);
    let y = lines(&buf)
        .iter()
        .position(|l| l.contains("Explore"))
        .unwrap() as u16;
    assert!(
        buf[(5, y)].modifier.contains(Modifier::ITALIC),
        "{}",
        lines(&buf)[y as usize]
    );
    let y = lines(&buf)
        .iter()
        .position(|l| l.contains("ttam-ui"))
        .unwrap() as u16;
    assert!(!buf[(5, y)].modifier.contains(Modifier::ITALIC));
}

#[test]
fn hosted_codex_threads_are_never_called_detached() {
    let s = demo();
    for (w, h) in [(200, 50), (80, 24)] {
        let t = text(&render(&s, &mut UiState::new(), w, h));
        assert!(!t.contains("detached"), "{t}");
    }
    assert!(!format_once(&s).contains("detached"));
}

#[test]
fn plain_output_is_escape_free_with_human_ages() {
    let mut s = demo();
    let directs = "\u{61c}\u{200e}\u{200f}\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}";
    let hostile = &format!("synthetic\u{1b}]0;title\u{7}\r\n\t{directs}value");
    let steers = |c: char| c.is_control() || directs.contains(c);
    s.host = hostile.into();
    s.agents[0].name = hostile.into();
    s.agents[0].project = Some(hostile.into());
    s.agents[0].notes = vec![hostile.into()];
    s.diagnostics.push(Diagnostic::warning(hostile, hostile));
    s.helpers.push(Helper {
        owner: s.agents[0].owner,
        label: hostile.into(),
        detail: Some(hostile.into()),
        provider: None,
        cpu_percent: Some(0.0),
        rss_bytes: 0,
    });
    s.account_usage[0].profile = hostile.into();
    s.account_usage[0].status.credits = Some(Credits {
        has_credits: true,
        unlimited: false,
        balance: Some(hostile.into()),
    });
    let once = format_once(&s);
    let lines: String = once.split('\n').collect();
    assert!(!lines.contains(steers), "{lines:?}");
    assert!(
        once.contains("Events (newest first):") && once.contains("1s ago"),
        "{once}"
    );
    assert!(
        !once
            .split(|c: char| !c.is_ascii_digit())
            .any(|d| d.len() >= 12),
        "{once}"
    );
    assert!(
        once.contains("context 182k/1.00M 18%") && once.contains("hosted by pid 7700"),
        "{once}"
    );
    let mut state = UiState::new();
    state.selected_id = Some(s.agents[0].id.clone());
    for (w, h) in [(200, 50), (60, 20), (30, 8)] {
        let buf = render(&s, &mut state, w, h);
        for cell in buf.content() {
            assert!(
                !cell.symbol().contains(steers),
                "control in cell at {w}x{h}"
            );
        }
    }
}

/// Whether there is a text, whether two say the same and which one goes first
/// is told by what a line shows of them.
#[test]
fn characters_that_only_direct_text_change_nothing_that_is_drawn() {
    let mut plain = demo();
    let child = plain.agents.iter_mut().find(|a| a.name == "Map endpoints");
    let child = child.unwrap();
    child.agent_type = Some(child.name.clone());
    let selected = child.id.clone();
    let mut marked = plain.clone();
    let mut count = 0;
    // Each text gets a mark at its own place, and one that was missing is a mark.
    let mut mark = |text: &mut String| {
        let places: Vec<usize> = text.char_indices().map(|(at, _)| at).collect();
        count += 1;
        let at = places.get(count % 5).copied().unwrap_or(text.len());
        text.insert(at, ['\u{200e}', '\u{202e}', '\u{2069}'][count % 3]);
    };
    for agent in &mut marked.agents {
        mark(&mut agent.name);
        agent.name.insert_str(0, "\u{202b} ");
        mark(agent.agent_type.get_or_insert_default());
        mark(agent.effort.get_or_insert_default());
        mark(agent.surface.get_or_insert_default());
        let others = [&mut agent.model, &mut agent.last_tool, &mut agent.branch];
        others.into_iter().flatten().for_each(&mut mark);
    }
    for one in &mut marked.ended_sessions {
        mark(&mut one.name);
        one.name.push_str(" \u{202c}");
    }
    for event in &mut marked.events {
        let name = event.label.clone();
        mark(&mut event.label);
        event.message = event.message.replacen(&name, &event.label, 1);
        mark(event.effort.get_or_insert_default());
    }
    for helper in &mut marked.helpers {
        mark(&mut helper.label);
    }
    assert_eq!(format_once(&marked), format_once(&plain));
    for keys in [
        "",
        "t",
        "W",
        "E",
        "P",
        "R",
        "C",
        "\n",
        "j\n",
        "/endpoints\n",
    ] {
        for (w, h) in [(200, 60), (100, 30), (60, 20)] {
            let [with, without] = [&marked, &plain].map(|s| {
                let mut state = UiState::new();
                state.selected_id = Some(selected.clone());
                for c in keys.chars() {
                    let code = match c {
                        '\n' => KeyCode::Enter,
                        c => KeyCode::Char(c),
                    };
                    key(&mut state, s, code);
                }
                render(s, &mut state, w, h)
            });
            let [marked, plain] = [&with, &without].map(lines);
            let other = marked.iter().zip(&plain).find(|(a, b)| a != b);
            assert_eq!(other, None, "{keys:?} at {w}x{h}");
            assert!(with == without, "the colours of {keys:?} at {w}x{h}");
        }
    }
}

#[test]
fn malformed_parent_cycles_and_vanishing_selection_are_safe() {
    let mut s = demo();
    let a = s.agents[0].id.clone();
    let b = s.agents[1].id.clone();
    s.agents[0].parent_id = Some(b);
    s.agents[1].parent_id = Some(a);
    let t = text(&render(&s, &mut UiState::new(), 120, 55));
    assert!(t.contains("ttam-ui") && t.contains("Audit ren"), "{t}");
    let mut state = UiState::new();
    select(&mut state, &s, "ttam-ui");
    s.agents.clear();
    state.reconcile(&s, NOW);
    assert!(state.selected_id.is_none());
    key(&mut state, &s, KeyCode::Down);
    key(&mut state, &s, KeyCode::End);
    render(&s, &mut state, 120, 30);
    // A deep chain renders without flattening or recursion.
    let mut deep = demo();
    let template = deep.agents[1].clone();
    let mut parent = deep.agents[0].id.clone();
    for n in 0..40 {
        let mut agent = template.clone();
        agent.id = format!("deep-{n}");
        agent.name = format!("level-{n}");
        agent.parent_id = Some(parent.clone());
        parent = agent.id.clone();
        deep.agents.push(agent);
    }
    let t = text(&render(&deep, &mut UiState::without_timeline(), 200, 120));
    assert!(t.contains("…│  └─ ") || t.contains("…   └─ "), "{t}");
}

#[test]
fn a_session_that_names_itself_as_parent_is_still_a_root() {
    let mut s = overflow_at(NOW, 2);
    let roots = format_once(&s);
    s.agents[0].parent_id = Some(s.agents[0].id.clone());
    assert_eq!(format_once(&s), roots);
}

#[test]
fn filtering_a_child_shows_its_parent_only_in_the_same_home() {
    let mut s = overflow_at(NOW, 2);
    s.agents[1].parent_id = Some(s.agents[0].id.clone());
    let mut state = UiState::new();
    state.filter = "session-01".into();
    let together = session_rows(&render(&s, &mut state, 120, 24)).join("\n");
    assert!(together.contains("session-00") && together.contains("└─ session-01"));

    s.agents[1].home_id = "another-home".into();
    let apart = session_rows(&render(&s, &mut state, 120, 24)).join("\n");
    assert!(apart.contains("session-01") && !apart.contains("session-00"));
}

#[test]
fn deep_connectors_show_only_siblings_in_the_filtered_tree() {
    let mut s = overflow_at(NOW, 11);
    for i in 1..10 {
        s.agents[i].parent_id = Some(s.agents[i - 1].id.clone());
    }
    s.agents[10].parent_id = Some(s.agents[7].id.clone());
    assert!(format_once(&s).contains("…│  └─ session-09"));

    let mut state = UiState::new();
    state.shown.events = false;
    state.filter = "session-09".into();
    let page = text(&render(&s, &mut state, 160, 40));
    assert!(page.contains("…   └─ session-09"), "{page}");
    assert!(!page.contains("session-10"));
}

#[test]
fn selection_survives_refresh_and_scroll_offset_stays_put() {
    let mut s = overflow_at(NOW, 30);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::End);
    render(&s, &mut state, 100, 24);
    let offset = state.offset;
    s.generation += 1;
    s.agents[29].activity = Activity::Waiting;
    state.reconcile(&s, NOW);
    let t = text(&render(&s, &mut state, 100, 24));
    assert_eq!(state.offset, offset);
    assert!(t.contains("◆ waiting 30s   session-29"), "{t}");
}

/// The title says who calls you, counted as in the top bar, which keeps
/// the counts of a stale snapshot and says that they are stale.
#[test]
fn the_title_counts_who_waits_who_failed_and_who_works() {
    const SECOND: Duration = Duration::from_secs(1);
    let mut s = demo();
    let now = s.captured_at_ms;
    assert_eq!(
        title_text(&s, now, SECOND),
        "2 waiting · 1 failed · 7 working · TTAM"
    );
    assert_eq!(
        title_text(&s, now + 60_000, SECOND),
        "stale · 2 waiting · 1 failed · 7 working · TTAM"
    );
    for agent in &mut s.agents {
        if matches!(agent.activity, Activity::Waiting | Activity::Failed) {
            agent.activity = Activity::Idle;
        }
    }
    assert_eq!(title_text(&s, now, SECOND), "7 working · TTAM");
    s.agents.clear();
    assert_eq!(title_text(&s, now, SECOND), "TTAM");
    assert_eq!(title_text(&Snapshot::empty(), now, SECOND), "TTAM");
}
