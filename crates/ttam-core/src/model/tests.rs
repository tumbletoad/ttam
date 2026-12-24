use super::*;

const AT: u64 = 1_000_000_000;
const HOUR: u64 = 3_600_000;

#[test]
fn lines_hide_direction_controls_but_keep_their_neighbors() {
    let controls = "\u{61c}\u{200e}\u{200f}\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}";
    let left = "نص\u{200d}λ";
    let right = "\u{2060}日";
    let value = format!("{left}{controls}{right}");
    assert_eq!(clean_text(&value), value);
    assert_eq!(line_text(&value), format!("{left}{right}"));
}

#[test]
fn labels_and_lines_put_a_space_in_place_of_each_control_or_line_break() {
    for (input, shown) in [
        ("!foo bar~", "!foo bar~"),
        ("F\u{1f}G", "F G"),
        ("F\u{7f}G", "F G"),
        ("A\0B\tC\nD\rE\u{1b}F\u{7f}G", "A B C D E F G"),
        ("A\u{80}B\u{85}C\u{9f}D\u{2028}E\u{2029}F", "A B C D E F"),
    ] {
        assert_eq!(clean_text(input), shown);
        assert_eq!(line_text(input), shown);
    }
}

fn window(scope: Option<&str>, kind: WindowKind, used: f64) -> UsageWindow {
    UsageWindow {
        scope: scope.map(Into::into),
        kind,
        label: None,
        used_percent: used,
        window_minutes: None,
        resets_at_ms: None,
        limited: None,
        observed_at_ms: 0,
        earlier: None,
    }
}

fn reset(window: UsageWindow, at: u64) -> UsageWindow {
    UsageWindow {
        resets_at_ms: Some(at),
        ..window
    }
}

fn row() -> AccountUsage {
    AccountUsage {
        provider: Provider::Claude,
        home_id: "claude-0000000000000001".into(),
        profile: "synthetic".into(),
        same_account: None,
        plan: None,
        windows: Vec::new(),
        observed_at_ms: Some(AT - HOUR),
        source: "synthetic".into(),
        note: None,
        status: AccountStatus::default(),
        reset_credits: None,
        output: None,
        sign_in: None,
    }
}

/// What a reading of `records`, taken in this order, shows at `at_ms`.
fn shown(records: &[(u64, Vec<UsageWindow>)], at_ms: u64) -> AccountUsage {
    let mut reading = AccountReading::new(row());
    for (at, windows) in records {
        reading.observe(*at, windows.clone());
    }
    reading.resolve(at_ms)
}

fn used(row: &AccountUsage) -> Vec<(Option<&str>, WindowKind, f64, u64)> {
    let windows = row.windows.iter();
    windows
        .map(|w| (w.scope.as_deref(), w.kind, w.used_percent, w.observed_at_ms))
        .collect()
}

#[test]
fn each_limit_shows_its_newest_report_whatever_order_it_was_read_in() {
    use WindowKind::*;
    // A usage answer, an older status line file with a higher share and
    // a newer one with a lower share, which reports no weekly window.
    let answer = (
        AT - HOUR,
        vec![
            reset(window(None, Session, 60.0), AT + HOUR),
            reset(window(None, Weekly, 40.0), AT + 24 * HOUR),
            window(Some("Opus"), Weekly, 5.0),
        ],
    );
    let older = (AT - 2 * HOUR, vec![window(None, Session, 95.0)]);
    let newer = (AT - 60_000, vec![window(None, Session, 22.0)]);
    let expected = [
        (None, Session, 22.0, AT - 60_000),
        (None, Weekly, 40.0, AT - HOUR),
        (Some("Opus"), Weekly, 5.0, AT - HOUR),
    ];
    for records in [
        [answer.clone(), older.clone(), newer.clone()],
        [newer.clone(), older.clone(), answer.clone()],
        [older, newer, answer],
    ] {
        let row = shown(&records, AT);
        assert_eq!(used(&row), expected);
        // The row has the time of its oldest account-wide window.
        assert_eq!(row.observed_at_ms, Some(AT - HOUR));
    }
    // Of two reports of one time, the one read last.
    let tie = |used| (AT, vec![window(None, Session, used)]);
    assert_eq!(
        shown(&[tie(70.0), tie(30.0)], AT).windows[0].used_percent,
        30.0
    );
    assert_eq!(
        shown(&[tie(30.0), tie(70.0)], AT).windows[0].used_percent,
        70.0
    );
}

#[test]
fn a_scope_spelled_another_way_is_the_same_limit_and_a_scoped_one_stays_scoped() {
    use WindowKind::*;
    let row = shown(
        &[
            (AT - HOUR, vec![window(Some("Synthetic"), Weekly, 40.0)]),
            (AT - 60_000, vec![window(Some("synthetic"), Weekly, 10.0)]),
            (AT - 30_000, vec![window(None, Weekly, 80.0)]),
        ],
        AT,
    );
    assert_eq!(
        used(&row),
        [
            (None, Weekly, 80.0, AT - 30_000),
            (Some("synthetic"), Weekly, 10.0, AT - 60_000),
        ]
    );
}

#[test]
fn a_reached_limit_holds_while_its_window_runs() {
    let reached = UsageWindow {
        limited: Some("synthetic_lock".into()),
        ..reset(window(None, WindowKind::Session, 100.0), AT + HOUR)
    };
    let records = [(AT - 60_000, vec![reached])];
    let running = shown(&records, AT);
    assert_eq!(running.status.limited.as_deref(), Some("synthetic_lock"));
    assert!(running.status.limit_from_window);
    assert_eq!(
        running.windows[0].limited.as_deref(),
        Some("synthetic_lock")
    );
    let ended = shown(&records, AT + HOUR);
    assert_eq!(ended.status.limited, None);
    assert!(!ended.status.limit_from_window);
    assert_eq!(ended.windows[0].used_percent, 100.0);
    // A newer report without a reason keeps the mark while its share is
    // no lower, and a lower share is a new window: the mark goes.
    let newer = |used| {
        let records = [
            records[0].clone(),
            (AT - 30_000, vec![window(None, WindowKind::Session, used)]),
        ];
        shown(&records, AT).status.limited
    };
    assert_eq!(newer(100.0).as_deref(), Some("synthetic_lock"));
    assert_eq!(newer(3.0), None);
}

#[test]
fn a_newer_report_of_the_same_window_keeps_its_reason_and_reset() {
    use WindowKind::Session;
    let noon = AT + HOUR;
    let earlier = (
        AT - HOUR,
        vec![UsageWindow {
            limited: Some("synthetic_lock".into()),
            window_minutes: Some(300),
            ..reset(window(None, Session, 100.0), noon)
        }],
    );
    let newer = |at, used| {
        let window = UsageWindow {
            window_minutes: Some(300),
            ..window(None, Session, used)
        };
        [earlier.clone(), (at, vec![window])]
    };
    // Reached with a reset at noon, then a report a minute before noon at
    // the same share that gives neither: reached until noon, not after.
    let same = newer(noon - 60_000, 100.0);
    assert_eq!(
        shown(&same, noon - 1).status.limited.as_deref(),
        Some("synthetic_lock")
    );
    assert_eq!(shown(&same, noon).status.limited, None);
    assert_eq!(shown(&same, noon).windows[0].resets_at_ms, Some(noon));
    // A lower share is a new window: the newer report replaces it whole.
    let lower = shown(&newer(noon - 60_000, 3.0), noon - 1);
    assert_eq!(lower.status.limited, None);
    assert_eq!(lower.windows[0].resets_at_ms, None);
    // A report read after the reset has passed is a new window, also at
    // a higher share.
    let earlier = (
        AT - HOUR,
        vec![UsageWindow {
            limited: Some("synthetic_lock".into()),
            ..reset(window(None, Session, 40.0), noon)
        }],
    );
    let after = [earlier, (noon + 60_000, vec![window(None, Session, 60.0)])];
    let row = shown(&after, noon + 120_000);
    assert_eq!(row.status.limited, None);
    assert_eq!(row.windows[0].limited, None);
    assert_eq!(row.windows[0].resets_at_ms, None);
    assert_eq!(row.windows[0].used_percent, 60.0);
}

#[test]
fn a_newer_share_cannot_inherit_a_lock_after_the_full_window_length() {
    let five = |used| UsageWindow {
        window_minutes: Some(300),
        ..window(None, WindowKind::Session, used)
    };
    let mut locked = five(40.0);
    locked.limited = Some("synthetic_lock".into());
    let end = AT + 5 * HOUR;
    for at in [end - 1, end, end + HOUR] {
        let reports = [(AT, vec![locked.clone()]), (at, vec![five(60.0)])];
        let row = shown(&reports, at);
        assert_eq!(row.windows[0].used_percent, 60.0);
        assert_eq!(row.windows[0].limited.is_some(), at < end, "{at}");
        assert_eq!(row.status.limited.is_some(), at < end, "{at}");
        assert_eq!(row.status.limit_from_window, at < end, "{at}");
    }
}

#[test]
fn a_record_that_repeats_a_limit_reports_one_window_with_the_higher_share() {
    let first = window(Some("Synthetic"), WindowKind::Weekly, 31.0);
    let repeat = UsageWindow {
        limited: Some("weekly_limit".into()),
        window_minutes: Some(10_080),
        ..reset(
            window(Some("synthetic"), WindowKind::Weekly, 30.0),
            AT + HOUR,
        )
    };
    let row = shown(&[(AT, vec![first, repeat])], AT);
    assert_eq!(row.windows.len(), 1);
    let window = &row.windows[0];
    assert_eq!(window.scope.as_deref(), Some("Synthetic"));
    assert_eq!(window.used_percent, 31.0);
    assert_eq!(window.resets_at_ms, Some(AT + HOUR));
    assert_eq!(window.window_minutes, Some(10_080));
    assert_eq!(window.limited.as_deref(), Some("weekly_limit"));
}

#[test]
fn account_wide_limits_come_first_and_the_limits_are_capped() {
    let scoped = (0..WINDOWS_MAX).map(|n| {
        let scope = format!("model {n}");
        window(Some(&scope), WindowKind::Weekly, 1.0)
    });
    let row = shown(
        &[
            (AT - 1000, scoped.collect()),
            (AT, vec![window(None, WindowKind::Session, 3.0)]),
        ],
        AT,
    );
    assert_eq!(row.windows.len(), WINDOWS_MAX);
    assert_eq!(row.windows[0].scope, None);
    assert_eq!(row.windows[1].scope.as_deref(), Some("model 0"));
}
