use super::*;
use ttam_core::model::{AccountOutput, SessionOutput};

fn usage_fixture() -> Snapshot {
    let mut s = demo();
    let base = s.account_usage[1].clone();
    let mut no_reading = base.clone();
    no_reading.profile = "codex-empty".into();
    no_reading.observed_at_ms = None;
    no_reading.windows.clear();
    let mut failed = base.clone();
    failed.profile = "codex-failed".into();
    failed.status = AccountStatus {
        error: Some("timeout".into()),
        ..AccountStatus::default()
    };
    s.account_usage.push(no_reading);
    s.account_usage.push(failed);
    s
}

/// Plain output shows usage as of when its windows were chosen, which
/// can be after the scan began: a window that reset in between is over.
#[test]
fn once_output_shows_usage_as_of_when_its_windows_were_chosen() {
    let mut s = Snapshot::empty();
    s.generation = 1;
    s.captured_at_ms = NOW - 4000;
    s.usage_at_ms = Some(NOW);
    let mut account = demo().account_usage[0].clone();
    account.observed_at_ms = Some(NOW - 10_000);
    account.windows = vec![UsageWindow {
        scope: None,
        kind: WindowKind::Session,
        label: None,
        used_percent: 90.0,
        window_minutes: Some(300),
        resets_at_ms: Some(NOW - 2000),
        limited: None,
        observed_at_ms: NOW - 10_000,
        earlier: None,
    }];
    s.account_usage = vec![account];
    let text = format_once(&s);
    assert!(text.contains(" · 5h – reset"), "{text}");
    assert!(!text.contains("90%"), "{text}");
}

/// Nothing to show names no cause that TTAM did not check: live usage can be
/// on, and with no session there is no process to measure.
#[test]
fn a_report_with_nothing_to_show_names_no_cause() {
    let mut s = demo();
    s.account_usage.clear();
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    for live in [true, false] {
        let ctx = ctx(Palette::Dark, live);
        let t = text(&render_with(&s, &mut state, &ctx, 100, 30, NOW));
        assert!(t.contains("No usage readings.   "), "{t}");
    }
    let once = format_once(&s);
    assert!(once.contains("\nUsage:\n  no readings\n"), "{once}");
    s.resources.clear();
    assert!(format_once(&s).contains("\nresources: not measured\n"));
    s.agents.clear();
    let once = format_once(&s);
    assert!(!once.contains("not measured"), "{once}");
}

#[test]
fn usage_blocks_cover_every_status_and_hide_expired_windows() {
    let s = usage_fixture();
    let buf = plan_buffer(&s, 160);
    let t = text(&buf);
    for part in [
        "● 0m",
        "○ cached 3h00",
        "– reset",
        "│ ✗ week ",
        "— not read",
        "! failed · cached 3h00",
    ] {
        assert!(t.contains(part), "PLAN lacks {part}\n{t}");
    }
    assert!(
        !t.contains("88%"),
        "an expired window shows no percentage\n{t}"
    );
    // The group line and plain output never show the expired percentage
    // either.
    let work = group_line(&s, 100, "CODEX · codex-work");
    assert!(
        work.contains("week  71%") && !work.contains("88%"),
        "{work}"
    );
    let once = format_once(&s);
    assert!(
        once.contains(" · 5h – reset · ") && !once.contains("88%"),
        "{once}"
    );
    // Cached is never styled as live: its mark is muted, not green.
    let theme = Theme::new(Palette::Dark);
    let y = lines(&buf)
        .iter()
        .position(|l| l.contains("○ cached 3h00"))
        .unwrap() as u16;
    let x = (0..buf.area.width)
        .rev()
        .find(|&x| buf[(x, y)].symbol() == "○")
        .unwrap();
    assert_eq!(theme.role_of(buf[(x, y)].fg), Some(Role::Dim));
}

#[test]
fn antigravity_accounts_show_their_families_and_the_expired_sign_in() {
    let s = ttam_core::demo::with_providers_at(NOW);
    // Every window belongs to a model family: no account-wide period.
    let live = usage_block(&s, "Antigravity  —");
    assert!(
        live.contains("\nGemini Models\n  5h      40.0% used") && !live.contains("\n5h "),
        "{live}"
    );
    let expired = "\nnote      Sign-in expired: start Antigravity.";
    for (name, state) in [
        ("work", "⊘ expired · cached 40m\nGemini Models\n"),
        ("new", "⊘ expired\nsource "),
    ] {
        let block = usage_block(&s, &format!("Antigravity · {name}  —\nstatus    {state}"));
        assert!(block.contains(expired), "{block}");
    }
    let unnamed = usage_block(&s, "Antigravity · team  —\nstatus    ⊘ no account\n");
    assert!(
        unnamed.contains("\nnote      The Antigravity sign-in names no account"),
        "{unnamed}"
    );
    // Each block says its state, and each family's line its period.
    let card = plan_pane(&s, 240).join("\n");
    assert!(card.contains("⊘ expired 40m"), "{card}");
    assert!(card.contains("⊘ expired "), "{card}");
    assert!(card.contains("⊘ no account"), "{card}");
    for family in ["5h · Gemini ", "week · Claude ", "week · Argon "] {
        assert!(card.contains(family), "{family}\n{card}");
    }
}

#[test]
fn fractional_usage_stays_distinct_from_empty_and_full_in_the_terminal() {
    let s = export::with_fractional_usage(demo());
    for width in [60, 120] {
        let group = group_line(&s, width, "CLAUDE CODE");
        assert!(group.contains("week >99%"), "{group}");
    }
    let plan = plan_pane(&s, 120).join("\n");
    assert!(plan.contains("<1%") && plan.contains(">99%"), "{plan}");
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    let details = text(&render(&s, &mut state, 120, 40));
    assert!(details.contains("<0.1% used"), "{details}");
    assert_eq!(details.matches(">99.9% used").count(), 2, "{details}");
}

#[test]
fn fractional_usage_in_both_reports_matches_the_live_view() {
    let s = export::with_fractional_usage(demo());
    let usage = usage_text(&s, NOW);
    assert!(usage.contains("5h        <0.1% used"), "{usage}");
    assert_eq!(usage.matches(">99.9% used").count(), 2, "{usage}");
    let once = format_once(&s);
    assert!(once.contains(" · 5h <1% "), "{once}");
    assert_eq!(once.matches(" >99% ").count(), 2, "{once}");
}

/// `--once` sums each account up, and `ttam usage` has the rest.
#[test]
fn once_sums_each_account_up() {
    let once = format_once(&demo());
    let usage = once.split("\n\n").find(|part| part.starts_with("Usage"));
    assert_eq!(
        usage.unwrap(),
        "Usage, with the time to each reset (`ttam usage` says more):\n  \
         Claude Code  Max 20x · ● live · 5h 6% 2h26 · week 36% 2d18h\n    \
         week Fable 58% 2d18h · resets 2 4d6h · extra 12%\n  \
         codex-work  Business · ○ cached 3h00 · 5h – reset · week 71% 4d, out in 1d1h\n  \
         codex-personal  Plus · ● live · 5h — · ✗ week 100% 5d15h · credits 1,200\n  \
         Antigravity · ● live · 5h Gemini 40% 3h10, out in 2h04 · 5h Claude 0%\n    \
         week Gemini 30% 6d, out in 2d7h · week Claude 0% · week Argon 0%"
    );
    let all = format_once(&ttam_core::demo::with_providers_at(NOW));
    let usage = all.split("\n\n").find(|part| part.starts_with("Usage"));
    assert!(usage.unwrap().lines().all(|line| tw(line) <= 80), "{all}");
    // The homes of one account go on in the next line too.
    let mut s = demo();
    let mut account = s.account_usage.swap_remove(1);
    account.same_account = Some("one".into());
    s.account_usage = ["research", "private", "terminal", "office", "backup"]
        .map(|name| AccountUsage {
            profile: format!("codex-{name}"),
            ..account.clone()
        })
        .into();
    assert!(
        format_once(&s).contains(
            "\n  codex-research + codex-private + codex-terminal + codex-office\n    \
             + codex-backup  Business · ○ cached 3h00 · 5h – reset\n    \
             week 71% 4d, out in 1d1h\n"
        ),
        "{}",
        format_once(&s)
    );
}

/// `--once` counts the sessions, says what they, a group's shared host and
/// each helper use, and gives each list a title of its own.
#[test]
fn once_lists_shared_hosts_events_helpers_and_notes() {
    let once = format_once(&demo());
    let counts = "TTAM · demo-host\n12 agents · 7 working · 2 waiting · 1 shell · 1 failed · 3 idle · 1 suspended · 1 quiet · 1 unknown · 5 subagents (3 reported)\n";
    assert!(once.starts_with(counts), "{once}");
    for part in [
        "\ncpu 38.6% · mem 2.5G · 10 hosting processes, each counted once · load 1.34 2.31 6.54\n",
        "\n\nCODEX · codex-work · 4 sessions · 1 subagent · host 7700 · cpu 1.2% · mem 340M · 3 threads\n",
        "\n\nEvents (newest first):\n    3m ago ▲ Antigravity · gemini-4-flash · Review the cache eviction started\n",
        "\n\nHelpers (not counted as agents):\n  Codex app server · VS Code · no loaded threads · pid 7802 · cpu 0.0% · mem 260M\n",
        "\n\nCoverage:\n  ",
        "\n  info · demo: Synthetic data. No agent files or processes were read.\n",
    ] {
        assert!(once.contains(part), "{part:?} is not in\n{once}");
    }
}

/// Without a session `--once` says so, and before the first collection that
/// there has been none. One process is no plural.
#[test]
fn once_says_why_it_lists_no_session() {
    let mut s = Snapshot::empty();
    for (generation, why) in [
        (0, "Waiting for the first collection.".to_owned()),
        (1, no_sessions()),
    ] {
        s.generation = generation;
        let once = format_once(&s);
        let part =
            format!("\nscan 0 ms · generation {generation}\n\n{why}\n\nUsage:\n  no readings\n\n");
        assert!(once.contains(&part), "{once}");
    }
    let mut s = demo();
    s.resources.truncate(1);
    let once = format_once(&s);
    assert!(once.contains(" · 1 hosting process, each"), "{once}");
}

#[test]
fn an_account_without_a_reading_says_why_in_the_details() {
    let s = ttam_core::demo::with_providers_at(NOW);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    let t = text(&render(&s, &mut state, 160, 120));
    let new = t.find("Antigravity · new").unwrap_or_else(|| panic!("{t}"));
    assert!(
        t[new..].contains("Sign-in expired: start Antigravity. Any Antigravity launch"),
        "{t}"
    );
    let team = t
        .find("Antigravity · team")
        .unwrap_or_else(|| panic!("{t}"));
    assert!(
        t[team..].contains("The Antigravity sign-in names no account"),
        "{t}"
    );
}

#[test]
fn a_cursor_account_shows_its_plans_month_and_its_two_parts() {
    let s = ttam_core::demo::with_providers_at(NOW);
    let block = usage_block(&s, "Cursor CLI  ");
    for part in [
        "\nmonth     34.0% used",
        "\nAuto and Composer\n  month   52.0% used",
        "\nOther models\n  month   9.0% used",
    ] {
        assert!(block.contains(part), "{part}\n{block}");
    }
    let card = plan_pane(&s, 240).join("\n");
    for part in ["  month ", "  month · Auto ", "  month · Other ", "34% 19d"] {
        assert!(card.contains(part), "{part}\n{card}");
    }
    // The details say what each share is of.
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    let t = text(&render(&s, &mut state, 160, 120));
    assert!(t.contains("a share of its own allowance"), "{t}");
}

#[test]
fn a_label_two_providers_share_names_its_provider_in_plain_text() {
    let mut s = demo();
    let mut claude = s.account_usage[0].clone();
    claude.profile = "work".into();
    claude.home_id = "claude-0000000000000002".into();
    s.account_usage.insert(1, claude);
    s.account_usage[2].profile = "work".into();
    assert_eq!(
        usage_heads(&s),
        [
            "Claude Code  Max 20x",
            "Claude · work  Max 20x",
            "Codex · work  Business",
            "codex-personal  Plus",
            "Antigravity  —",
        ]
    );
}

#[test]
fn two_claude_accounts_are_named_apart_wherever_accounts_are_listed() {
    let mut s = demo();
    let mut second = s.account_usage[0].clone();
    second.profile = "claude-2".into();
    second.home_id = "claude-0000000000000002".into();
    s.account_usage.insert(1, second);
    assert_eq!(
        usage_heads(&s),
        [
            "Claude Code  Max 20x",
            "claude-2  Max 20x",
            "codex-work  Business",
            "codex-personal  Plus",
            "Antigravity  —",
        ]
    );
    let card = plan_pane(&s, 200);
    assert!(card[1].contains("│ ▍Claude Code "), "{}", card.join("\n"));
    assert!(card[1].contains("│ ▍claude-2 "), "{}", card.join("\n"));
}

/// The block of `ttam usage` whose first line begins with `head`.
fn usage_block(s: &Snapshot, head: &str) -> String {
    let usage = usage_text(s, NOW);
    let block = usage.split("\n\n").find(|block| block.starts_with(head));
    block.unwrap_or_else(|| panic!("{head}\n{usage}")).into()
}

/// The first line of each block.
fn usage_heads(s: &Snapshot) -> Vec<String> {
    let usage = usage_text(s, NOW);
    let heads = usage.split("\n\n").filter_map(|block| block.lines().next());
    heads.map(str::to_owned).collect()
}

/// PLAN alone at width `w`, with the rules between its blocks.
fn plan_buffer(s: &Snapshot, w: u16) -> Buffer {
    let accounts = accounts(&s.account_usage, &s.homes);
    let t = Theme::new(Palette::Dark);
    let pane = blocks::PlanPane::of(&accounts, w.saturating_sub(4).into(), NOW, t);
    let area = Rect::new(0, 0, w, pane.height(true) as u16);
    let mut buf = Buffer::empty(area);
    pane.draw(&mut buf, area, true, Line::default(), t);
    buf
}

fn plan_pane(s: &Snapshot, w: u16) -> Vec<String> {
    lines(&plan_buffer(s, w))
}

/// The head of the PLAN block `name` begins in `t`, up to its edge.
fn block_head(t: &str, name: &str) -> String {
    let (_, rest) = t.lines().find_map(|l| l.split_once(name)).unwrap();
    rest.split('│').next().unwrap().trim_end().to_owned()
}

#[test]
fn reopening_plan_fits_the_latest_reason_to_the_current_width() {
    let mut s = demo();
    s.account_usage.truncate(2);
    let mut state = UiState::new();
    let wide = text(&render(&s, &mut state, 120, 40));
    assert!(wide.contains("╭ PLAN"), "{wide}");
    key(&mut state, &s, KeyCode::Char('p'));

    let reason = "The account cannot be checked right now.";
    let entry = &mut s.account_usage[1];
    entry.observed_at_ms = None;
    entry.windows.clear();
    entry.status = AccountStatus {
        error: Some(reason.into()),
        ..AccountStatus::default()
    };
    let hidden = text(&render(&s, &mut state, 41, 40));
    assert!(!hidden.contains("╭ PLAN"), "{hidden}");

    key(&mut state, &s, KeyCode::Char('p'));
    let narrow = text(&render(&s, &mut state, 41, 40));
    assert!(narrow.contains("The account cannot be checked"), "{narrow}");
    assert!(narrow.contains("right now."), "{narrow}");
    assert!(!narrow.contains(reason), "{narrow}");
    let wide = text(&render(&s, &mut state, 120, 40));
    assert!(wide.contains(reason), "{wide}");
}

#[test]
fn details_and_plain_output_carry_scoped_windows() {
    let s = demo();
    let usage = usage_text(&s, NOW);
    assert!(
        usage.contains("\nFable\n  week    58.0% used, 61% of the time passed · resets in 2d18h")
            && !usage.contains("binding"),
        "{usage}"
    );
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    let t = text(&render(&s, &mut state, 100, 40));
    assert!(
        t.contains("│ Fable   ")
            && t.contains("  week    58.0% used, 61% of the time passed · resets in 2d18h"),
        "{t}"
    );
    // What the last hour used, and the rate a forecast goes by.
    let t = text(&render(&s, &mut state, 200, 80));
    let line = t
        .lines()
        .find(|l| l.contains("40.0% used, +26.0% in 54m, 37% of"));
    let said = " · at its rate over 54m runs out in 2h04 (";
    assert!(line.is_some_and(|l| l.contains(said)), "{t}");
    // A scoped window that blocks is marked on its line, and plain
    // output says why.
    let mut s = demo();
    s.account_usage[0].windows[2].limited = Some("synthetic_lock".into());
    let card = plan_pane(&s, 200).join("\n");
    assert!(card.contains("│ ✗ week · Fable "), "{card}");
    assert!(usage_text(&s, NOW).contains("\n            limited: synthetic lock\n"));
    // Not once that window has reset.
    s.account_usage[0].windows[2].resets_at_ms = Some(NOW - 1);
    let usage = usage_text(&s, NOW);
    assert!(!usage.contains("limited: synthetic"), "{usage}");
}

/// Rounding makes what the last hour used read as neither nothing nor all
/// of a limit.
#[test]
fn a_small_use_of_the_last_hour_is_some_and_a_large_one_not_all() {
    for (used, earlier, said) in [
        (0.01, 0.0, "<0.1% used, under 0.1%"),
        (20.0, 20.0, "20.0% used, +0.0%"),
        (20.01, 20.0, "20.0% used, under 0.1%"),
        (20.06, 20.0, "20.1% used, +0.1%"),
        (99.94, 0.0, "99.9% used, +99.9%"),
        (99.99, 0.0, ">99.9% used, over 99.9%"),
        (100.0, 0.0, "100.0% used, +100.0%"),
        // What floating point adds is no use.
        (0.1 + 0.2, 0.3, "0.3% used, +0.0%"),
    ] {
        let mut s = demo();
        let window = &mut s.account_usage[0].windows[0];
        window.used_percent = used;
        window.earlier = Some(ttam_core::model::EarlierShare {
            used_percent: earlier,
            observed_at_ms: window.observed_at_ms - 30 * 60_000,
        });
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('U'));
        let t = text(&render(&s, &mut state, 100, 40));
        assert!(t.contains(&format!("{said} in 30m")), "{used}: {t}");
    }
}

/// Rounding makes no running limit's time read as none or all of it.
#[test]
fn a_running_limit_has_some_of_its_time_behind_it_and_some_left() {
    const WEEK: u64 = 10_080 * 60_000;
    // Half a percent of the week, where the rounding turns.
    const HALF: u64 = WEEK / 200;
    for (left, said) in [
        (WEEK, "under 1%"),
        (WEEK - HALF, "under 1%"),
        (WEEK - HALF - 1, "1%"),
        (HALF + 1, "99%"),
        (HALF, "over 99%"),
        (60_000, "over 99%"),
    ] {
        let mut s = demo();
        let week = &mut s.account_usage[0].windows[1];
        week.observed_at_ms = NOW;
        week.resets_at_ms = Some(NOW + left);
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('U'));
        let t = text(&render(&s, &mut state, 100, 40));
        let line = format!("36.0% used, {said} of the time passed · resets in");
        assert!(t.contains(&line), "{left}: {t}");
    }
}

#[test]
fn a_newer_account_limit_stays_after_an_older_window_resets() {
    const MIN: u64 = 60_000;
    // The account record names a period but contains no windows.
    // Only a separate, older status line supplied that window.
    for (minutes, reason, label) in [
        (10_080, "weekly_limit", "weekly limit"),
        (300, "five_hour", "5h limit"),
    ] {
        let mut s = demo();
        let mut account = s.account_usage.remove(0);
        account.windows.clear();
        account.observed_at_ms = Some(NOW - MIN);
        account.status.limited = Some(reason.into());
        let mut reading = ttam_core::model::AccountReading::new(account);
        let old = NOW - 30 * MIN;
        let window = ttam_core::demo::window(None, 40.0, minutes, Some(NOW - 10 * MIN), old);
        reading.observe(old, [window]);
        s.account_usage = vec![reading.resolve(NOW)];
        assert_eq!(s.account_usage[0].status.limited.as_deref(), Some(reason));
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('U'));
        let details = text(&render(&s, &mut state, 120, 40));
        assert!(
            details
                .lines()
                .any(|line| line.contains("account") && line.contains(&format!("✗ {label}"))),
            "{details}"
        );
        assert!(!details.contains(" · limited:"), "{details}");
    }
}

// The provider can give the same reason for the account and for
// one of its windows. Only the latter ends at the reset.
fn policy_reading(also_account: bool) -> ttam_core::model::AccountReading {
    let read = NOW - 30 * 60_000;
    let mut account = demo().account_usage.remove(0);
    account.windows.clear();
    account.observed_at_ms = Some(read);
    let mut window = ttam_core::demo::window(None, 100.0, 300, Some(NOW), read);
    window.limited = Some("organization_policy".into());
    if also_account {
        account.status.limited.clone_from(&window.limited);
    }
    let mut reading = ttam_core::model::AccountReading::new(account);
    reading.observe(read, [window]);
    reading
}

#[test]
fn a_note_hidden_by_a_shared_host_cannot_switch_on_usage_queries() {
    let mut s = demo();
    let host = s
        .account_usage
        .iter_mut()
        .find(|r| r.profile == "codex-work")
        .unwrap();
    host.status.limited = Some("organization_policy".into());
    let mut state = UiState::new();
    state.shown.plan = false;
    let frame = text(&render(&s, &mut state, 50, 40));
    assert!(frame.contains("▍CODEX · codex-work"), "{frame}");
    assert!(!frame.contains("✗ account"), "{frame}");
    assert!(!state.usage_drawn, "{frame}");
}

#[test]
fn a_group_line_keeps_usage_when_a_policy_and_five_hours_are_both_reached() {
    let mut s = claude_and_codex();
    let claude = &mut s.account_usage[0];
    claude.status.limited = Some("organization_policy".into());
    claude.windows[0].limited = Some("five_hour_limit".into());
    let mut state = UiState::new();
    state.shown.plan = false;
    for width in [58, 45] {
        if width == 45 {
            s.agents.retain(|a| a.provider == Provider::Claude);
            s.account_usage.retain(|a| a.provider == Provider::Claude);
        }
        let frame = text(&render(&s, &mut state, width, 40));
        let groups: Vec<_> = frame.lines().filter(|line| line.contains('▍')).collect();
        assert!(state.usage_drawn, "{width}: {groups:?}");
        assert!(
            groups
                .iter()
                .any(|line| line.contains("36%") && line.contains("✗ account +1")),
            "{width}: {groups:?}"
        );
        if width == 58 {
            assert!(
                groups
                    .iter()
                    .any(|line| line.contains("✗ week") && line.contains("100%")),
                "{groups:?}"
            );
        }
    }
}

#[test]
fn a_group_line_keeps_a_model_family_as_other_limits_narrow_the_label() {
    let mut s = demo();
    let claude = &mut s.account_usage[0];
    claude.status.limited = Some("organization_policy".into());
    claude.windows[2].limited = Some("weekly_limit".into());
    for width in [60, 65, 66] {
        let line = group_line(&s, width, "ANTIGRAVITY");
        assert!(line.contains("wk·Gem") && line.contains("30%"), "{line}");
    }
}

#[test]
fn a_reached_week_keeps_a_separate_policy_at_the_narrowest_group_width() {
    let mut s = claude_and_codex();
    let claude = &mut s.account_usage[0];
    claude.status.limited = Some("organization_policy".into());
    claude.windows[1].limited.clone_from(&claude.status.limited);
    let mut state = UiState::new();
    state.shown.plan = false;
    for (width, warning) in [(55, "✗ account"), (49, "✗acct"), (55, "✗ account")] {
        let frame = text(&render(&s, &mut state, width, 40));
        let line = frame.lines().find(|line| line.contains("▍CLAUDE")).unwrap();
        assert!(
            line.contains("✗ week") && line.contains("36%") && line.contains(warning),
            "{line}"
        );
        assert!(state.usage_drawn, "{line}");
    }
}

#[test]
fn a_policy_beside_a_shared_host_keeps_the_host_and_the_usage() {
    let mut s = demo();
    let host = &mut s.account_usage[1];
    host.status.limited = Some("organization_policy".into());
    host.windows[0].limited = Some("five_hour_limit".into());
    host.windows[0].resets_at_ms = Some(NOW + 60_000);
    for width in [102, 106] {
        let line = group_line(&s, width, "CODEX · codex-work");
        assert!(
            line.contains("✗ account +1") && line.contains("71%") && line.contains("host 7700"),
            "{line}"
        );
    }
}

#[test]
fn a_group_line_keeps_the_account_restriction_beside_a_reached_scope() {
    let mut s = demo();
    let mut reading = policy_reading(true);
    let read = NOW - 30 * 60_000;
    let week = ttam_core::demo::window(None, 40.0, 10_080, Some(NOW + 60_000), read);
    let mut scoped = week.clone();
    scoped.scope = Some("Fable".into());
    scoped.limited = Some("weekly_limit".into());
    reading.observe(read, [week, scoped]);
    // The five-hour limit has reset. Only Fable and the account remain.
    s.account_usage = vec![reading.resolve(NOW)];
    let mut state = UiState::new();
    state.shown.plan = false;
    // A resize can take the last usage line away, then bring it back.
    for width in [200, 100, 60, 50, 60] {
        let frame = text(&render(&s, &mut state, width, 40));
        let line = frame.lines().find(|l| l.contains("▍CLAUDE CODE")).unwrap();
        let shown = line.contains("✗ account +1");
        assert_eq!(shown, width >= 60, "{width}: {line}");
        assert_eq!(state.usage_drawn, shown, "{width}: {line}");
    }
}

#[test]
fn plain_reports_drop_only_the_window_limit_when_its_window_expires() {
    let mut s = Snapshot::empty();
    s.captured_at_ms = NOW;
    for also_account in [false, true] {
        let reading = policy_reading(also_account);
        for at in [NOW - 1, NOW, NOW + 1] {
            s.usage_at_ms = Some(at);
            s.account_usage = vec![reading.resolve(at)];
            let limited = also_account || at < NOW;
            assert_eq!(s.account_usage[0].status.limited.is_some(), limited);
            let usage = usage_text(&s, at);
            assert_eq!(usage.contains("✗ organization policy"), limited, "{usage}");
            assert_eq!(
                usage.contains("account   ✗ organization policy"),
                also_account,
                "account {also_account}, time {at}\n{usage}"
            );
            let once = format_once(&s);
            let account = once.contains("✗ account organization policy");
            assert_eq!(account, also_account, "{once}");
            assert_eq!(once.contains("✗ 5h "), at < NOW, "{once}");
        }
    }
}

#[test]
fn plain_reports_name_a_second_active_limit_even_after_the_first_resets() {
    let mut reading = policy_reading(false);
    let read = NOW - 30 * 60_000;
    let mut week = ttam_core::demo::window(None, 100.0, 10_080, Some(NOW + 60_000), read);
    week.limited = Some("weekly_limit".into());
    reading.observe(read, [week]);
    let mut s = Snapshot::empty();
    s.captured_at_ms = NOW;
    for at in [NOW - 1, NOW] {
        s.usage_at_ms = Some(at);
        s.account_usage = vec![reading.resolve(at)];
        let usage = usage_text(&s, at);
        assert!(usage.contains("✗ weekly limit"), "{usage}");
        assert_eq!(usage.contains("✗ organization policy"), at < NOW, "{usage}");
    }
}

#[test]
fn a_view_held_across_reset_keeps_only_the_independent_account_policy() {
    let mut s = demo();
    s.usage_at_ms = Some(NOW - 1);
    for also_account in [false, true] {
        s.account_usage = vec![policy_reading(also_account).resolve(NOW - 1)];
        assert_eq!(
            s.account_usage[0].status.limited.as_deref(),
            Some("organization_policy")
        );
        let plan = plan_pane(&s, 120).join("\n");
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('U'));
        let details = text(&render(&s, &mut state, 120, 40));
        for view in [plan, details] {
            assert_eq!(view.contains("organization policy"), also_account, "{view}");
            if also_account {
                assert!(
                    view.lines().any(
                        |line| line.contains("organization policy") && line.contains("account")
                    ),
                    "{view}"
                );
            }
        }
    }
}

#[test]
fn a_future_agent_timestamp_cannot_expire_another_accounts_limit() {
    let mut s = demo();
    s.account_usage.truncate(1);
    let account = &mut s.account_usage[0];
    let reset = NOW + 10 * 60_000;
    account.windows[0].resets_at_ms = Some(reset);
    account.windows[0].limited = Some("synthetic_lock".into());
    account.status.limited = account.windows[0].limited.clone();
    account.status.limit_from_window = true;
    let codex = s
        .agents
        .iter_mut()
        .find(|a| a.provider == Provider::Codex)
        .unwrap();
    codex.last_activity_ms = Some(reset + 60_000);

    for at in [None, Some(NOW), Some(reset - 1)] {
        s.usage_at_ms = at;
        let text = format_once(&s);
        assert!(text.contains(" · ✗ 5h "), "{at:?}\n{text}");
    }
    s.usage_at_ms = Some(reset);
    assert!(!format_once(&s).contains(" · ✗ 5h "));
}

#[test]
fn usage_details_explain_an_expired_window_without_a_reset_time() {
    let mut s = demo();
    s.account_usage.truncate(1);
    let window = &mut s.account_usage[0].windows[0];
    window.resets_at_ms = None;
    window.window_minutes = Some(300);
    window.observed_at_ms = NOW - 300 * 60_000;
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    let t = text(&render(&s, &mut state, 160, 40));
    assert!(
        t.contains("reset since the reading · reset time unknown") && !t.contains(" 6.0% used"),
        "{t}"
    );
}

#[test]
fn usage_details_keep_the_age_of_an_older_reached_limit() {
    let mut s = demo();
    let window = &mut s.account_usage[0].windows[2];
    window.observed_at_ms = NOW - 3 * 3_600_000;
    window.limited = Some("synthetic_lock".into());
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    let t = text(&render(&s, &mut state, 200, 50));
    assert!(
        t.lines()
            .any(|line| line.contains("limited: synthetic lock") && line.contains("read 3h00 ago")),
        "{t}"
    );
}

#[test]
fn scoped_windows_older_than_the_reading_show_their_own_age() {
    let mut s = demo();
    // Read 3h before the status line windows.
    s.account_usage[0].windows[2].observed_at_ms = NOW - 3 * 3_600_000;
    let card = plan_pane(&s, 200).join("\n");
    assert!(card.contains("│ ○ week · Fable "), "{card}");
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    let t = text(&render(&s, &mut state, 160, 40));
    assert!(
        t.contains("58.0% used, 59% of the time passed · resets in 2d18h (2026-11-14 02:30 UTC) · read 3h00 ago"),
        "{t}"
    );
    // Five minutes before the reading it is older; under that it is the
    // same reading.
    let read = s.account_usage[0].observed_at_ms.unwrap();
    s.account_usage[0].windows[2].observed_at_ms = read - 300_000;
    assert!(plan_pane(&s, 200).join("\n").contains("○ week · Fable"));
    let older = ", before the account's reading";
    assert!(usage_text(&s, NOW).contains(older));
    s.account_usage[0].windows[2].observed_at_ms = read - 299_000;
    assert!(!plan_pane(&s, 200).join("\n").contains("○ week · Fable"));
    assert!(!usage_text(&s, NOW).contains(older));
}

#[test]
fn other_periods_have_their_own_lines_and_a_long_scope_reads_by_one_word() {
    // A window of kind other is headed by its label, else its length.
    let mut s = demo();
    let other = |label: Option<&str>, minutes| UsageWindow {
        kind: WindowKind::Other,
        label: label.map(str::to_owned),
        window_minutes: minutes,
        ..s.account_usage[1].windows[0].clone()
    };
    let (quota, daily) = (other(Some("Quota"), None), other(None, Some(1440)));
    s.account_usage[1].windows.extend([quota, daily]);
    let card = plan_pane(&s, 240).join("\n");
    for line in ["│   week ", "│   1d ", "│   Quota "] {
        assert!(card.contains(line), "{line}\n{card}");
    }
    let usage = usage_text(&s, NOW);
    assert!(
        usage.contains("\nQuota     ") && usage.contains("\n1d        "),
        "{usage}"
    );
    // A long scope reads by its first word on each of its lines.
    let mut s = demo();
    s.account_usage[0].windows[2].scope = Some("Synthetic model with a long name".into());
    let mut five = s.account_usage[0].windows[2].clone();
    five.kind = WindowKind::Session;
    five.window_minutes = Some(300);
    s.account_usage[0].windows.push(five);
    let card = plan_pane(&s, 120).join("\n");
    for label in ["│   5h · Synthetic ", "│   week · Synthetic "] {
        assert!(card.contains(label), "{label}\n{card}");
    }
}

/// The demo's account of `provider`, read live a second before NOW with
/// `windows` alone.
fn read_with(
    provider: Provider,
    windows: &[(Option<&str>, f64, u64, Option<u64>)],
) -> AccountUsage {
    let at = NOW - 1_000;
    let mut account = demo()
        .account_usage
        .into_iter()
        .find(|a| a.provider == provider)
        .unwrap();
    account.windows = windows
        .iter()
        .map(|&(scope, used, minutes, resets)| {
            ttam_core::demo::window(scope, used, minutes, resets, at)
        })
        .collect();
    account.observed_at_ms = Some(at);
    account.status = AccountStatus {
        live: true,
        ..AccountStatus::default()
    };
    account
}

#[test]
fn an_account_of_scoped_families_names_every_scope_and_shows_no_account_wide_figure() {
    const HOUR: u64 = 3_600_000;
    // Google's quota summary of three families, each with a five-hour
    // and a weekly bucket; the third family's are untouched.
    let families = read_with(
        Provider::Antigravity,
        &[
            (Some("Gemini Models"), 25.0, 300, Some(NOW + 3 * HOUR)),
            (Some("Gemini Models"), 50.0, 10_080, Some(NOW + 96 * HOUR)),
            (Some("Claude and GPT models"), 81.25, 300, Some(NOW + HOUR)),
            (
                Some("Claude and GPT models"),
                31.25,
                10_080,
                Some(NOW + 120 * HOUR),
            ),
            (Some("Gemini Argon"), 0.0, 300, None),
            (Some("Gemini Argon"), 0.0, 10_080, None),
        ],
    );
    let mut s = demo();
    s.account_usage = vec![families];
    let all = plan_pane(&s, 160);
    let card = all.join("\n");
    // No line is account-wide: each family names itself on each line,
    // the later of two `Gemini` families by its last word.
    // Antigravity's quota summary names no plan.
    assert!(all[1].contains("│ ▍Antigravity "), "{card}");
    assert!(!all[1].contains('—'), "{card}");
    assert_eq!(all.len(), 2 + 1 + 6, "{card}");
    for (label, share) in [
        ("5h · Gemini", "25%"),
        ("week · Gemini", "50%"),
        ("5h · Claude", "81%"),
        ("week · Claude", "31%"),
        ("5h · Argon", "0%"),
        ("week · Argon", "0%"),
    ] {
        let line = all
            .iter()
            .find(|l| l.contains(&format!("  {label} ")))
            .unwrap_or_else(|| panic!("{label}\n{card}"));
        assert!(line.contains(share), "{line}");
    }
    // Untouched windows have no reset time and show none.
    let argon = all.iter().find(|l| l.contains("5h · Argon")).unwrap();
    assert!(
        argon.trim_end_matches(['│', ' ']).ends_with("0%"),
        "{argon}"
    );
    // The details name each scope once, above its periods.
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    let details = text(&render(&s, &mut state, 120, 40));
    assert_eq!(details.matches("│ Gemini Models ").count(), 1, "{details}");
    assert!(
        !details.contains("5h        ") && !details.contains("week      "),
        "{details}"
    );
}

#[test]
fn two_other_periods_of_one_name_are_told_apart_by_their_length() {
    let mut s = demo();
    let quota = |minutes, used| UsageWindow {
        kind: WindowKind::Other,
        label: Some("Quota".into()),
        window_minutes: Some(minutes),
        used_percent: used,
        ..s.account_usage[0].windows[2].clone()
    };
    let (day, two_days) = (quota(1440, 34.0), quota(2880, 78.0));
    s.account_usage[0].windows.extend([day, two_days]);
    let all = plan_pane(&s, 150);
    let card = all.join("\n");
    for (label, share) in [("Quota 1d · Fable", "34%"), ("Quota 2d · Fable", "78%")] {
        let line = all.iter().find(|l| l.contains(label)).unwrap();
        assert!(line.contains(share), "{card}");
    }
    // Too long for the label column, they stand above their figures.
    let usage = usage_text(&s, NOW);
    for lines in [
        "\n  Quota 1d\n          34.0% used",
        "\n  Quota 2d\n          78.0% used",
    ] {
        assert!(usage.contains(lines), "{lines}\n{usage}");
    }
}

/// As many homes as each provider collects: `--once` and the usage
/// details list every row, the last provider's too.
#[test]
fn once_and_usage_details_list_every_account() {
    let mut s = demo();
    let row = |provider: Provider, label: String| {
        let path = std::path::PathBuf::from(format!("/synthetic/{label}"));
        ttam_core::account_usage::capped(
            provider,
            &ttam_core::model::Home {
                label,
                path,
                origin: ttam_core::model::Origin::Named,
            },
        )
        .row
    };
    s.account_usage = (1..=16)
        .map(|n| row(Provider::Claude, format!("claude-{n}")))
        .chain((1..=16).map(|n| row(Provider::Codex, format!("codex-{n}"))))
        .chain([row(Provider::Antigravity, "last".into())])
        .collect();
    let last = "Antigravity · last";
    let once = format_once(&s);
    assert!(once.contains(last), "{once}");
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    let details = text(&render(&s, &mut state, 120, 400));
    assert!(details.contains(last), "{details}");
}

/// A gap is never among what is left out for a note that is only good to know.
#[test]
fn once_counts_the_coverage_notes_and_helpers_it_leaves_out() {
    use ttam_core::model::Diagnostic;
    let mut s = demo();
    s.diagnostics = (1..=39)
        .map(|n| Diagnostic::info(format!("source-{n}"), "Synthetic note."))
        .collect();
    s.diagnostics.push(Diagnostic::warning("late", "A gap."));
    let helper = s.helpers[0].clone();
    s.helpers = vec![helper; 35];
    let once = format_once(&s);
    assert!(
        once.contains("\nCoverage:\n  gap · late: A gap.\n"),
        "{once}"
    );
    assert!(once.contains("source-31:"), "{once}");
    assert!(!once.contains("source-32:"), "{once}");
    assert!(once.contains("  … 8 more coverage notes"), "{once}");
    assert!(once.contains("  … 3 more helpers"), "{once}");
    s.diagnostics.truncate(32);
    s.helpers.truncate(32);
    assert!(!format_once(&s).contains(" more "), "{once}");
}

/// Rows come in provider order, so a cut would drop the last provider
/// first: PLAN lists every account.
#[test]
fn plan_lists_every_account() {
    let row = |provider: Provider, label: String| {
        let path = std::path::PathBuf::from(format!("/synthetic/{label}"));
        ttam_core::account_usage::capped(
            provider,
            &ttam_core::model::Home {
                label,
                path,
                origin: ttam_core::model::Origin::Named,
            },
        )
        .row
    };
    let rows = |each: usize| -> Vec<AccountUsage> {
        (1..=each)
            .map(|n| row(Provider::Claude, format!("c{n}")))
            .chain((1..=each).map(|n| row(Provider::Codex, format!("x{n}"))))
            .chain([row(Provider::Antigravity, "last".into())])
            .collect()
    };
    let mut s = demo();
    s.account_usage = rows(4);
    let card = plan_pane(&s, 200).join("\n");
    assert!(card.contains("Antigravity · last"), "{card}");
}

#[test]
fn usage_details_give_a_long_period_its_own_line() {
    let mut s = demo();
    let quota = |minutes, used| UsageWindow {
        kind: WindowKind::Other,
        label: Some("Quota".into()),
        window_minutes: Some(minutes),
        used_percent: used,
        ..s.account_usage[0].windows[2].clone()
    };
    let (day, two_days) = (quota(1440, 34.0), quota(2880, 78.0));
    s.account_usage[0].windows.extend([day, two_days]);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    let details = lines(&render(&s, &mut state, 120, 70));
    for (period, figure) in [
        ("│   Quota 1d ", "34.0% used"),
        ("│   Quota 2d ", "78.0% used"),
    ] {
        let at = details
            .iter()
            .position(|l| l.contains(period))
            .unwrap_or_else(|| panic!("{}", details.join("\n")));
        assert!(details[at + 1].contains(figure), "{}", details.join("\n"));
    }
}

/// `U` gives a shared account once, by both names, with the state of
/// the home read last and each home's own state, time and source; a
/// refusal says when TTAM may ask again. No row says a binding limit.
#[test]
fn usage_details_give_a_shared_account_once_with_each_home() {
    let mut s = demo();
    let id = s.account_usage[1].home_id.clone();
    for row in &mut s.account_usage[1..3] {
        row.same_account = Some(id.clone());
    }
    let claude = &mut s.account_usage[0];
    claude.status.live = false;
    claude.status.error = Some("Synthetic service turned the request away.".into());
    claude.status.retry_at_ms = Some(NOW + 125_000);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    let mut all = String::new();
    for _ in 0..4 {
        all.push_str(&text(&render(&s, &mut state, 160, 40)));
        key(&mut state, &s, KeyCode::PageDown);
    }
    let retry = absolute_utc(NOW + 125_000);
    for part in [
        "status    ! refused · cached 0m",
        &format!(
            "error     Synthetic service turned the request away. TTAM may ask again from {retry}, in 2m."
        ),
        "codex-work + codex-personal  Plus",
        "status    ● live · ✗ weekly limit",
        "homes     codex-work · ○ cached · read 3h00 ago",
        "          codex-personal · ● live · read 1m ago",
    ] {
        assert!(all.contains(part), "{part}\n{all}");
    }
    assert!(!all.contains("binding"), "{all}");
    // PLAN has one block for the account, by both names.
    let card = plan_pane(&s, 200).join("\n");
    assert_eq!(card.matches("codex-work").count(), 1, "{card}");
    assert!(card.contains("▍codex-work + codex-personal "), "{card}");
}

/// A hold says when TTAM may ask again in `U`, beside a live reading
/// and without an error text too. A home that could not be looked at says
/// why.
#[test]
fn a_hold_without_an_error_and_an_unseen_home_say_what_they_know() {
    let mut s = demo();
    s.account_usage[0].status.retry_at_ms = Some(NOW + 125_000);
    let panel = |s: &Snapshot| {
        let mut state = UiState::new();
        key(&mut state, s, KeyCode::Char('U'));
        text(&render(s, &mut state, 160, 40))
    };
    let retry = absolute_utc(NOW + 125_000);
    let again = format!("retry     TTAM may ask again from {retry}, in 2m.");
    // Beside a live reading too: it says from when `u` asks.
    let all = panel(&s);
    assert!(all.contains("status    ● live"), "{all}");
    assert!(all.contains(&again), "{again}\n{all}");
    s.account_usage[0].status.live = false;
    s.account_usage[0].status.error = None;
    let all = panel(&s);
    assert!(all.contains("status    ! refused · cached 0m"), "{all}");
    assert!(all.contains(&again), "{again}\n{all}");
    let usage = usage_text(&s, NOW);
    let retry = "\nretry     TTAM may ask again from Nov 11 08:32, in 2m.\n";
    assert!(usage.contains(retry), "{usage}");
    // Nothing of a wait that is over.
    let later = usage_text(&s, NOW + 125_000);
    assert!(!later.contains("retry"), "{later}");
    let id = s.account_usage[0].home_id.clone();
    s.account_usage[0].status.retry_at_ms = None;
    s.account_usage[0].status.error = Some("Synthetic home did not answer.".into());
    s.homes.iter_mut().find(|h| h.id == id).unwrap().present = None;
    let block = usage_block(&s, "Claude Code  ");
    for line in [
        "\nstatus    ! unseen",
        "\nerror     Synthetic home did not answer.\n",
    ] {
        assert!(block.contains(line), "{line}\n{block}");
    }
}

#[test]
fn usage_details_name_the_period_of_each_scoped_window() {
    let mut s = demo();
    let mut five = s.account_usage[0].windows[2].clone();
    five.kind = WindowKind::Session;
    five.window_minutes = Some(300);
    five.used_percent = 20.0;
    s.account_usage[0].windows.push(five);
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('U'));
    let details = lines(&render(&s, &mut state, 120, 40));
    let fable = details
        .iter()
        .position(|l| l.contains("│ Fable "))
        .unwrap_or_else(|| panic!("{}", details.join("\n")));
    // The scope heads its windows, each labelled by its period.
    assert!(
        details[fable + 1].contains("│   week    58.0% used"),
        "{}",
        details.join("\n")
    );
    assert!(
        details[fable + 2].contains("│   5h      20.0% used"),
        "{}",
        details.join("\n")
    );
}

/// The resets say what is known and since when, apart from the usage:
/// a count that may have dropped is not shown as current, a failure
/// keeps the count read before, and without a count nothing reads as
/// zero.
#[test]
fn usage_resets_say_what_is_known_and_since_when() {
    use ttam_core::model::{ResetCredits, Resets};
    let stamp = |at: u64| absolute_utc(at);
    let mut s = demo();
    let account = &mut s.account_usage[0];
    let reading = Resets {
        available: 2,
        next_expires_at_ms: Some(NOW + 4 * 86_400_000),
        observed_at_ms: NOW - 40_000,
    };
    let text = |account: &AccountUsage| resets_text(account, NOW, &stamp);
    let with = |resets: ResetCredits| AccountUsage {
        reset_credits: Some(resets),
        ..account.clone()
    };
    let current = with(ResetCredits {
        reading: Some(reading),
        ..ResetCredits::default()
    });
    assert_eq!(
        text(&current).unwrap(),
        format!(
            "2 available · next expires in 4d ({}) · read 40s ago",
            stamp(NOW + 4 * 86_400_000)
        )
    );
    let ended = with(ResetCredits {
        reading: Some(Resets {
            next_expires_at_ms: Some(NOW - 1),
            ..reading
        }),
        ..ResetCredits::default()
    });
    assert_eq!(
        text(&ended).unwrap(),
        "2 available when read · one has expired since · read 40s ago"
    );
    assert!(plan::ResetsCell::of(&ended, NOW).is_none());
    let failed = with(ResetCredits {
        reading: Some(reading),
        error: Some("Claude's usage service could not be reached.".into()),
        unavailable: None,
    });
    assert!(
        text(&failed).unwrap().ends_with(
            "read 40s ago · refresh failed: Claude's usage service could not be reached."
        ),
        "{:?}",
        text(&failed)
    );
    assert!(plan::ResetsCell::of(&failed, NOW).unwrap().kept);
    let outside = with(ResetCredits {
        unavailable: Some(ttam_core::claude_usage::NOT_ELIGIBLE.into()),
        ..ResetCredits::default()
    });
    assert_eq!(
        text(&outside).as_deref(),
        Some(ttam_core::claude_usage::NOT_ELIGIBLE)
    );
    assert!(plan::ResetsCell::of(&outside, NOW).is_none());
    let unknown = with(ResetCredits {
        error: Some("synthetic failure".into()),
        ..ResetCredits::default()
    });
    assert_eq!(
        text(&unknown).as_deref(),
        Some("unknown: synthetic failure")
    );
    account.reset_credits = None;
    assert_eq!(text(account), None);
    // An account outside the programme has no resets item.
    let mut s = demo();
    s.account_usage[1].reset_credits = outside.reset_credits.clone();
    let card = plan_pane(&s, 200).join("\n");
    assert_eq!(card.matches("resets ").count(), 1, "{card}");
    assert!(card.contains("resets 2 · 4d6h"), "{card}");
}

#[test]
fn a_month_line_shows_only_with_a_monthly_window() {
    assert!(!plan_pane(&demo(), 200).join("\n").contains("month"));
    // A Codex home on the Free plan, whose one window is a month with no
    // boundaries.
    let mut free = read_with(Provider::Codex, &[(None, 12.0, 0, None)]);
    free.windows[0].kind = WindowKind::Monthly;
    free.windows[0].window_minutes = None;
    (free.home_id, free.profile, free.plan) =
        ("codex-free".into(), "free".into(), Some("free".into()));
    let free = &free;
    let mut s = demo();
    s.account_usage.push(free.clone());
    // Its block has the month alone: no five-hour or weekly line, and
    // the month without boundaries shows its share and nothing invented.
    let t = Theme::new(Palette::Dark);
    let block = blocks::Block::of(&accounts(std::slice::from_ref(free), &[])[0], NOW, t);
    let periods: Vec<&str> = block.limits.iter().map(|l| l.label.as_str()).collect();
    assert_eq!(periods, ["month"]);
    let card = plan_pane(&s, 200).join("\n");
    let month = card.lines().find(|l| l.contains("  month ")).unwrap();
    assert!(month.contains(" 12%  "), "{card}");
    let block = usage_block(&s, "Codex · free  Free");
    assert!(
        block.contains("\nmonth     12.0% used · reset time unknown\n") && !block.contains("week"),
        "{block}"
    );
}

#[test]
fn credits_and_extra_items_are_colored() {
    let s = demo();
    let theme = Theme::new(Palette::Dark);
    let buf = plan_buffer(&s, 200);
    let all = lines(&buf);
    let role_at = |part: &str| {
        let y = all.iter().position(|l| l.contains(part)).unwrap();
        let x = all[y][..all[y].find(part).unwrap()].chars().count();
        theme.role_of(buf[(x as u16, y as u16)].fg)
    };
    assert_eq!(role_at("1,200"), Some(Role::Green));
    assert_eq!(role_at("credits "), Some(Role::Dim));
    assert_eq!(role_at("12% "), Some(Role::Green));
    assert_eq!(blocks::extra_role("95%"), Role::Red);
    assert_eq!(blocks::extra_role("off"), Role::Shade);
}

#[test]
fn usage_refresh_key_is_non_blocking_and_explains_when_disabled() {
    let mut s = demo();
    let refresh = AtomicBool::new(false);
    let mut state = UiState::new();
    let live = KeyContext {
        view: &export::context(Palette::Dark, all_live()),
        refresh: Some(&refresh),
        at_ms: NOW,
    };
    state.key(press(KeyCode::Char('u')), &s, &live);
    assert!(refresh.load(Ordering::Acquire), "u sets the refresh flag");
    let t = text(&render_with(
        &s,
        &mut state,
        &ctx(Palette::Dark, true),
        160,
        40,
        NOW,
    ));
    // The footer says so at once; a row waits for its own query.
    assert!(t.contains("◌ live usage refresh requested"), "{t}");
    assert_eq!(t.matches('◌').count(), 1, "{t}");
    // The collector answers with a new reading.
    s.generation += 1;
    s.account_usage[1].observed_at_ms = Some(NOW - 1_000);
    s.account_usage[1].status.live = true;
    state.reconcile(&s, NOW);
    let t = text(&render_with(
        &s,
        &mut state,
        &ctx(Palette::Dark, true),
        160,
        40,
        NOW,
    ));
    assert!(block_head(&t, "▍codex-work").ends_with("● 0m"), "{t}");
    assert!(!t.contains("◌ ●"), "{t}");
    // Disabled: explain how to turn it back on, set nothing.
    let off = AtomicBool::new(false);
    let mut state = UiState::new();
    let keys = KeyContext {
        view: &export::context(Palette::Dark, LiveUsage::default()),
        refresh: Some(&off),
        at_ms: NOW,
    };
    state.key(press(KeyCode::Char('u')), &s, &keys);
    assert!(!off.load(Ordering::Acquire));
    let t = text(&render(&s, &mut state, 160, 40));
    assert!(t.contains("remove --no-live-usage"), "{t}");
    // U opens usage details with absolute reset times and sources.
    key(&mut state, &s, KeyCode::Char('U'));
    let mut all = String::new();
    for _ in 0..4 {
        all.push_str(&text(&render(&s, &mut state, 120, 40)));
        key(&mut state, &s, KeyCode::PageDown);
    }
    assert!(
        all.contains("UTC") && all.contains("cached Codex rollout rate_limits"),
        "{all}"
    );
}

/// `u` is acknowledged in the footer at once, and each row keeps what it
/// holds until its own query runs: a home the service turned away keeps
/// its refusal, and one that waits its turn keeps its reading.
#[test]
fn u_leaves_each_row_with_what_it_holds_until_its_own_query_runs() {
    let mut s = demo();
    s.account_usage[0].status.error = Some("Synthetic service turned the request away.".into());
    s.account_usage[0].status.retry_at_ms = Some(NOW + 60_000);
    s.account_usage[0].status.live = false;
    s.account_usage[1].observed_at_ms = Some(NOW - 1_000);
    s.account_usage[1].status.live = true;
    s.account_usage[2].status.refreshing = true;
    let flag = AtomicBool::new(false);
    let mut state = UiState::new();
    let keys = KeyContext {
        view: &export::context(Palette::Dark, all_live()),
        refresh: Some(&flag),
        at_ms: NOW,
    };
    state.key(press(KeyCode::Char('u')), &s, &keys);
    assert!(flag.load(Ordering::Acquire));
    let ctx = export::context(Palette::Dark, all_live());
    let t = text(&render_with(&s, &mut state, &ctx, 240, 50, NOW));
    assert!(t.contains("◌ live usage refresh requested"), "{t}");
    assert!(t.contains("! refused · cached 0m"), "{t}");
    assert!(block_head(&t, "▍codex-work").ends_with("● 0m"), "{t}");
    // Its block and its group line.
    assert_eq!(t.matches("◌ ● 1m").count(), 2, "{t}");
}

#[test]
fn a_provider_switched_off_is_never_shown_as_queried() {
    let s = demo();
    let codex_off = LiveUsage {
        on: true,
        off: PerProvider::from_fn(|p| (p == Provider::Codex).then_some(Off::Usage)),
        ..LiveUsage::default()
    };
    let refreshing = |live: LiveUsage| {
        let flag = AtomicBool::new(false);
        let mut state = UiState::new();
        let keys = KeyContext {
            view: &export::context(Palette::Dark, live),
            refresh: Some(&flag),
            at_ms: NOW,
        };
        state.key(press(KeyCode::Char('u')), &s, &keys);
        let ctx = export::context(Palette::Dark, live);
        let t = text(&render_with(&s, &mut state, &ctx, 160, 40, NOW));
        (flag.load(Ordering::Acquire), t)
    };
    let (asked, t) = refreshing(all_live());
    assert!(asked && t.contains("◌ live usage refresh requested"), "{t}");
    let (asked, t) = refreshing(codex_off);
    assert!(asked && t.contains("◌ live usage refresh requested"), "{t}");
    // The usage details and the help name who is queried and who is not.
    let mut state = UiState::new();
    let ctx = export::context(Palette::Dark, codex_off);
    let keys = KeyContext {
        view: &export::context(Palette::Dark, codex_off),
        refresh: None,
        at_ms: NOW,
    };
    state.key(press(KeyCode::Char('U')), &s, &keys);
    let mut all = String::new();
    for _ in 0..6 {
        all.push_str(&text(&render_with(&s, &mut state, &ctx, 240, 40, NOW)));
        state.key(press(KeyCode::PageDown), &s, &keys);
    }
    let asked = ttam_core::providers::joined_where(|p| p != Provider::Codex, |s| s.label, "and");
    assert!(
        all.contains(&format!(
            "on: u asks the collector for private {asked} account queries (no model calls); Codex is off: usage = false in [codex]"
        )),
        "{all}"
    );
    let help: String = help_entries(&ctx)
        .into_iter()
        .filter_map(|entry| match entry {
            HelpEntry::Pair("u", text) => Some(text),
            _ => None,
        })
        .collect();
    assert!(
        help.ends_with("; Codex is off: usage = false in [codex]"),
        "{help}"
    );
    // Every provider switched off: nothing to refresh, and the keys that
    // turn it back on.
    let none = LiveUsage {
        on: true,
        off: PerProvider::from_fn(|_| Some(Off::Usage)),
        ..LiveUsage::default()
    };
    let (asked, t) = refreshing(none);
    assert!(!asked);
    assert!(!t.contains("refresh usage") && !t.contains("◌"), "{t}");
    assert!(
        t.contains(&format!(
            "live usage is off · remove usage = false from {}",
            every_table("and")
        )),
        "{t}"
    );
}

/// Every provider's table, as a sentence: `[claude], [codex] or [grok]`.
fn every_table(conjunction: &str) -> String {
    let tables: Vec<String> = Provider::ALL
        .into_iter()
        .map(|p| format!("[{}]", p.id()))
        .collect();
    ttam_core::providers::sentence(&tables, conjunction)
}

#[test]
fn with_every_switch_off_u_names_the_master_and_a_provider() {
    let s = demo();
    let flag = AtomicBool::new(false);
    let mut state = UiState::new();
    let keys = KeyContext {
        view: &export::context(
            Palette::Dark,
            LiveUsage {
                on: false,
                off: PerProvider::from_fn(|_| Some(Off::Usage)),
                ..LiveUsage::default()
            },
        ),
        refresh: Some(&flag),
        at_ms: NOW,
    };
    state.key(press(KeyCode::Char('u')), &s, &keys);
    assert!(!flag.load(Ordering::Acquire));
    let t = text(&render(&s, &mut state, 200, 40));
    assert!(
        t.contains(&format!(
            "live usage is off · remove --no-live-usage or [usage] live = false, and usage = false from {}",
            every_table("or")
        )),
        "{t}"
    );
}

/// A provider that no kind of route left on asks names the switch that
/// keeps it off: the one for every provider, or the one in Claude's
/// table, each once in how to turn queries back on.
#[test]
fn a_provider_off_by_its_routes_names_the_switch_that_is_set() {
    let of = |change: fn(&mut ttam_core::settings::Settings)| {
        let mut settings = ttam_core::demo::config(Duration::from_secs(1));
        settings.live_usage = Some(true);
        change(&mut settings);
        LiveUsage::of(&crate::config::Config::unsaved(settings), false)
    };
    let requests = of(|s| s.no_requests());
    assert!(requests.queried(Provider::Claude) && !requests.queried(Provider::Grok));
    assert_eq!(
        requests.off_note(),
        "; Antigravity, Cursor and Grok are off: --no-usage-requests or [usage] requests = false"
    );
    let programs = of(|s| {
        s.no_programs();
        s.queries[Provider::Claude].requests = false;
    });
    assert_eq!(
        programs.off_note(),
        "; Claude is off: requests = false in [claude] and --no-usage-programs or [usage] programs = false; Codex is off: --no-usage-programs or [usage] programs = false"
    );
    let neither = of(|s| {
        s.no_requests();
        s.no_programs();
    });
    assert!(!neither.any());
    assert_eq!(
        neither.off_hint(),
        "remove --no-usage-requests or [usage] requests = false, and --no-usage-programs or [usage] programs = false"
    );
}

/// An age over a day shows whole in UP, LAST ACTIVITY and EVENTS, and the
/// ages of a column stand right-aligned on one edge.
#[test]
fn an_age_over_a_day_shows_whole() {
    const HOUR: u64 = 3_600_000;
    let mut s = demo();
    let row = |s: &Snapshot, name: &str| s.agents.iter().position(|a| a.name == name).unwrap();
    let notes = row(&s, "notes");
    s.agents[notes].last_activity_ms = Some(NOW - 35 * HOUR);
    s.events.truncate(6);
    s.events[0].at_ms = NOW - 36 * HOUR;
    s.events.sort_by_key(|e| std::cmp::Reverse(e.at_ms));
    let t = text(&render(&s, &mut UiState::without_timeline(), 200, 50));
    let line = |name: &str| {
        t.lines()
            .find(|l| l.contains(&format!(" {name} ")))
            .unwrap()
            .to_owned()
    };
    let column = |l: &str, part: &str| l.find(part).map(|byte| l[..byte].chars().count());
    // dev-72 is up 1d12h; notes was last active 1d11h ago.
    assert!(line("dev-72").contains(" 1d12h "), "{t}");
    assert!(line("notes").contains(" 1d11h  Write "), "{t}");
    assert_eq!(
        column(&line("ttam-ui"), "  Edit "),
        column(&line("notes"), "  Write "),
        "{t}"
    );
    let mut state = UiState::without_timeline();
    key(&mut state, &s, KeyCode::Char('E'));
    let t = text(&render(&s, &mut state, 100, 30));
    let marks: Vec<usize> = t
        .lines()
        .filter(|l| l.starts_with(" │"))
        .filter_map(|l| {
            ["  ▲  ", "  ▼  ", "  ◆  "]
                .iter()
                .find_map(|m| column(l, m))
        })
        .collect();
    assert!(
        marks.len() > 1 && marks.iter().all(|&m| m == marks[0]),
        "{t}"
    );
    assert!(t.contains(" 1d12h  ▲ "), "{t}");
}

/// The collector asks for account usage only while the last frame drew
/// some: nobody sees the answer otherwise.
#[test]
fn a_frame_says_whether_it_drew_account_usage() {
    let s = demo();
    let drawn = |keys: &[KeyCode], w: u16, h: u16| {
        let mut state = UiState::new();
        for &code in keys {
            key(&mut state, &s, code);
        }
        render(&s, &mut state, w, h);
        state.usage_drawn
    };
    let p = KeyCode::Char('p');
    // Without sessions there is no group line, so only PLAN shows usage.
    let mut accounts_only = demo();
    accounts_only.agents.clear();
    let mut state = UiState::new();
    render(&accounts_only, &mut state, 160, 40);
    assert!(state.usage_drawn, "PLAN");
    assert!(drawn(&[p], 160, 40), "a group line with usage");
    assert!(
        !drawn(&[p], 50, 40),
        "PLAN hidden, no group line with usage"
    );
    assert!(drawn(&[KeyCode::Char('U')], 40, 12), "USAGE alone");
    assert!(!drawn(&[KeyCode::Char('s')], 160, 40), "the settings page");
    assert!(!drawn(&[KeyCode::Char('?')], 160, 40), "help over the view");
    assert!(!drawn(&[], 19, 40), "below the minimum size");
    // The first pass asks as if its usage were shown.
    let mut state = UiState::new();
    render(&Snapshot::empty(), &mut state, 160, 40);
    assert!(state.usage_drawn, "before the first collection");
}

/// The homes of an account are one, a session that ended is named as such,
/// and the most that wrote least are only counted.
#[test]
fn usage_details_say_which_sessions_wrote_on_an_account() {
    const MIN: u64 = 60_000;
    let mut s = demo();
    s.account_usage.truncate(4);
    for (entry, same) in s.account_usage.iter_mut().zip([true, true, false, false]) {
        entry.same_account = same.then(|| "shared".into());
    }
    s.agents.truncate(3);
    for (agent, name) in s.agents.iter_mut().zip(["lead", "b", "a"]) {
        agent.name = name.into();
    }
    s.ended_sessions.truncate(2);
    for (one, name) in s
        .ended_sessions
        .iter_mut()
        .zip(["Rename the settings of the sign-in", "c"])
    {
        one.name = name.into();
    }
    let open = s.agents.iter().map(|agent| agent.id.clone());
    let ended = s.ended_sessions.iter().map(|one| one.row_id.clone());
    let rows: Vec<_> = open.chain(ended).collect();
    let output = |minutes: u64, wrote: &[(usize, u64)]| {
        let sessions: Vec<_> = wrote
            .iter()
            .map(|&(row, tokens)| SessionOutput {
                row_id: rows[row].clone(),
                output_last_hour: tokens,
            })
            .collect();
        Some(AccountOutput {
            output_last_hour: wrote.iter().map(|(_, tokens)| tokens).sum(),
            output_counted_since_ms: NOW - minutes * MIN,
            sessions,
        })
    };
    let mut wrote = |outputs: [Option<AccountOutput>; 4]| {
        for (entry, output) in s.account_usage.iter_mut().zip(outputs) {
            entry.output = output;
        }
        let accounts = accounts(&s.account_usage, &s.homes);
        let said = accounts.iter().map(|account| writers(account, &s));
        said.collect::<Vec<_>>()
    };
    assert_eq!(
        wrote([
            output(200, &[(3, 1_400), (2, 3)]),
            output(23, &[(0, 600), (1, 3)]),
            output(23, &[(0, 450)]),
            None,
        ]),
        [
            Some(
                "2.0k tokens in 1h · Rename the settings of… (ended) 70% · lead 30% · a <1% · b <1%"
                    .into()
            ),
            Some("450 tokens in 23m · lead 100%".into()),
            None,
        ]
    );
    assert_eq!(
        wrote([
            output(60, &[(3, 1_400), (4, 300), (2, 3)]),
            output(1, &[(0, 600), (1, 3)]),
            output(1, &[]),
            None,
        ]),
        [
            Some(
                "2.3k tokens in 1h · Rename the settings of… (ended) 61% · lead 26% \
                 · c (ended) 13% · 2 others <1%"
                    .into()
            ),
            Some("0 tokens in 1m".into()),
            None,
        ]
    );
}
