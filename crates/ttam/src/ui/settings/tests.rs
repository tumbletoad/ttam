use super::draw::path_parts;
use super::*;
use crate::config::{ConfigOrigin, LayoutSettings, Pane};
use crate::ui::{
    LiveUsage,
    dashboard::draw,
    detect::{Detected, apply_theme},
    export,
    help::help_lines,
    state::{KeyContext, Panel},
    text::tw,
    theme::{Palette, Theme},
};
use KeyCode::*;
use crossterm::event::KeyEventKind;
use ratatui::{buffer::Buffer, layout::Rect};
use std::{
    fs, io,
    time::{Duration, Instant},
};
use ttam_core::model::{Provider, Snapshot};

fn press_with(state: &mut UiState, code: KeyCode, modifiers: KeyModifiers) -> InputResult {
    press_at(state, KeyEvent::new(code, modifiers), Instant::now())
}

fn press_at(state: &mut UiState, key: KeyEvent, read: Instant) -> InputResult {
    let keys = KeyContext {
        view: &export::context(Palette::Dark, LiveUsage::default()),
        refresh: None,
        at_ms: ttam_core::demo::FROZEN_NOW_MS,
    };
    let snapshot = ttam_core::demo::snapshot_at(keys.at_ms);
    state.received_key(key, &snapshot, &keys, read)
}

fn press(state: &mut UiState, code: KeyCode) -> InputResult {
    press_with(state, code, KeyModifiers::NONE)
}

fn typed(state: &mut UiState, text: &str) {
    for c in text.chars() {
        press(state, Char(c));
    }
}

fn state_with(source: SettingsSource) -> UiState {
    let mut state = UiState::new();
    state.settings = SettingsPage::new(source);
    state
}

/// The demo: nothing is saved.
fn opened() -> UiState {
    let mut state = state_with(SettingsSource::default());
    assert_eq!(press(&mut state, Char('s')), InputResult::Changed);
    assert!(state.settings.open);
    state
}

fn select(state: &mut UiState, key: &str) {
    state.settings.selected = DEFS.iter().position(|def| def.key == key).unwrap();
}

fn status(state: &UiState) -> String {
    state
        .settings
        .status
        .as_ref()
        .map(|notice| notice.details().0.to_owned())
        .unwrap_or_default()
}

fn render(state: &mut UiState, w: u16, h: u16) -> String {
    export::text(&frame(state, w, h))
}

fn frame(state: &mut UiState, w: u16, h: u16) -> Buffer {
    let ctx = export::context(Palette::Dark, LiveUsage::default());
    let area = Rect::new(0, 0, w, h);
    let mut buf = Buffer::empty(area);
    let snapshot = ttam_core::demo::snapshot_at(ttam_core::demo::FROZEN_NOW_MS);
    draw(
        &mut buf,
        area,
        &snapshot,
        state,
        &ctx,
        ttam_core::demo::FROZEN_NOW_MS,
    );
    state.presented(Instant::now());
    buf
}

#[test]
fn s_opens_the_page_and_s_esc_and_help_behave() {
    let mut state = opened();
    assert_eq!(press(&mut state, Char('s')), InputResult::Changed);
    assert!(!state.settings.open);
    press(&mut state, Char('s'));
    press(&mut state, Esc);
    assert!(!state.settings.open);

    // Help opens over the page and any key returns to it.
    press(&mut state, Char('s'));
    press(&mut state, Char('?'));
    assert!(state.help && state.settings.open);
    press(&mut state, Char('x'));
    assert!(!state.help && state.settings.open);
    assert_eq!(press(&mut state, Char('q')), InputResult::Quit);
    assert_eq!(
        press_with(&mut state, Char('c'), KeyModifiers::CONTROL),
        InputResult::Quit
    );

    // While typing a filter, s is a letter.
    let mut state = state_with(SettingsSource::default());
    press(&mut state, Char('/'));
    press(&mut state, Char('s'));
    assert!(!state.settings.open);
    assert_eq!(state.filter, "s");
}

#[test]
fn arrows_and_j_k_select_a_setting() {
    let mut state = opened();
    assert_eq!(state.settings.selected, 0);
    press(&mut state, Down);
    press(&mut state, Char('j'));
    assert_eq!(state.settings.selected, 2);
    press(&mut state, Char('k'));
    press(&mut state, Up);
    press(&mut state, Up);
    assert_eq!(state.settings.selected, 0);
    press(&mut state, End);
    assert_eq!(state.settings.selected, DEFS.len() - 1);
    press(&mut state, Down);
    assert_eq!(state.settings.selected, DEFS.len() - 1);
    press(&mut state, Home);
    press(&mut state, PageDown);
    assert_eq!(state.settings.selected, 5);
    assert_eq!(press(&mut state, Char('x')), InputResult::Ignored);
}

#[test]
fn enter_toggles_booleans_and_cycles_choices() {
    let mut state = opened();
    select(&mut state, "panes.helpers");
    press(&mut state, Enter);
    assert!(state.layout.panes.helpers);
    assert!(state.shown.helpers, "a new default shows the pane now");
    assert!(status(&state).contains("The demo saves nothing"));
    press(&mut state, Char(' '));
    assert!(!state.layout.panes.helpers && !state.shown.helpers);

    select(&mut state, "bell");
    press(&mut state, Enter);
    assert!(state.bell, "it applies at once");

    select(&mut state, "layout.stack_helpers_coverage");
    press(&mut state, Enter);
    assert!(!state.layout.stack_helpers_coverage);

    // Spacing is a choice of +0, +1 and +2 that applies at once. +1 is
    // the default: only the other two carry the marker.
    select(&mut state, "layout.spacing");
    assert_eq!(state.layout.spacing, 1);
    assert!(render(&mut state, 120, 40).contains("next: +2"));
    for spacing in [2, 0, 1] {
        press(&mut state, Enter);
        assert_eq!(state.layout.spacing, spacing);
        let page = render(&mut state, 120, 40);
        let row = page
            .lines()
            .find(|line| line.contains("› ") && line.contains("layout.spacing"))
            .unwrap_or_else(|| panic!("{page}"));
        assert!(row.contains(&format!("+{spacing}")), "{page}");
        assert_eq!(row.contains('●'), spacing != 1, "{page}");
        if spacing != 1 {
            assert!(page.contains("default: +1"), "{page}");
        }
    }
    assert!(state.settings.text.contains("spacing = 1"));
    press(&mut state, Char('r'));
    assert!(!state.settings.text.contains("spacing"));

    select(&mut state, "theme");
    for theme in ["dark", "light", "ansi", "auto"] {
        press(&mut state, Enter);
        assert_eq!(state.settings.theme.take().as_deref(), Some(theme));
    }

    select(&mut state, "usage.live");
    for live in [Some(true), Some(false), None] {
        press(&mut state, Enter);
        assert_eq!(state.settings.values.live_usage, live);
    }
    press(&mut state, Enter);
    let page = render(&mut state, 120, 40);
    assert!(page.contains("restart to apply"), "{page}");
    // Restarting is what applies it: the session keeps its usage setting.
    assert!(status(&state).contains("next start"));
}

#[test]
fn numbers_are_typed_stepped_and_checked() {
    let mut state = opened();
    select(&mut state, "layout.two_columns_width");
    press(&mut state, Enter);
    assert_eq!(state.settings.edit, Edit::Number("110".into()));
    for _ in 0..3 {
        press(&mut state, Backspace);
    }
    // Letters are not typed, and q quits only outside a text field.
    typed(&mut state, "1a6x0");
    assert_eq!(state.settings.edit, Edit::Number("160".into()));
    press(&mut state, Enter);
    assert_eq!(state.settings.edit, Edit::None);
    assert_eq!(state.layout.two_columns_width, 160);

    press(&mut state, Right);
    press(&mut state, Char('+'));
    assert_eq!(state.layout.two_columns_width, 180);
    press(&mut state, Left);
    press(&mut state, Char('-'));
    assert_eq!(state.layout.two_columns_width, 160);

    // An invalid value shows the loader's error and changes nothing.
    press(&mut state, Enter);
    for _ in 0..3 {
        press(&mut state, Backspace);
    }
    typed(&mut state, "300");
    press(&mut state, Enter);
    assert!(
        status(&state).contains("layout.two_columns_width (300) must not be larger"),
        "{}",
        status(&state)
    );
    assert_eq!(state.settings.edit, Edit::Number("300".into()));
    assert_eq!(state.layout.two_columns_width, 160);
    let page = render(&mut state, 80, 24);
    assert!(page.contains("must not be larger"), "{page}");
    // Esc cancels the edit, a second Esc closes the page.
    press(&mut state, Esc);
    assert_eq!(state.settings.edit, Edit::None);
    assert!(state.settings.open);
    assert_eq!(state.layout.two_columns_width, 160);

    press(&mut state, Enter);
    for _ in 0..3 {
        press(&mut state, Backspace);
    }
    press(&mut state, Enter);
    assert!(status(&state).contains("needs a whole number"));
    press(&mut state, Esc);

    // Steps stay in range.
    select(&mut state, "layout.three_columns_width");
    press(&mut state, Enter);
    for _ in 0..3 {
        press(&mut state, Backspace);
    }
    typed(&mut state, "1000");
    press(&mut state, Enter);
    press(&mut state, Right);
    assert_eq!(state.layout.three_columns_width, 1000);

    // The interval takes fractions and applies at the next start.
    select(&mut state, "interval_seconds");
    press(&mut state, Enter);
    let Edit::Number(buffer) = state.settings.edit.clone() else {
        panic!("number edit");
    };
    assert_eq!(
        buffer,
        ttam_core::settings::default_interval_seconds().to_string()
    );
    for _ in 0..buffer.len() {
        press(&mut state, Backspace);
    }
    typed(&mut state, "0.5");
    press(&mut state, Enter);
    assert_eq!(state.settings.values.interval_seconds, Some(0.5));
    press(&mut state, Left);
    assert_eq!(state.settings.values.interval_seconds, Some(0.25));
    press(&mut state, Left);
    assert_eq!(state.settings.values.interval_seconds, Some(0.25));
    assert!(status(&state).contains("next start"));
    press(&mut state, Esc);
    assert!(!state.settings.open);
}

#[test]
fn a_typed_digit_replaces_the_number_and_the_keys_name_the_range() {
    let mut state = opened();
    select(&mut state, "layout.two_columns_width");
    press(&mut state, Enter);
    assert!(render(&mut state, 80, 24).contains("replace, 40 to 1000"));
    typed(&mut state, "17");
    assert_eq!(state.settings.edit, Edit::Number("17".into()));
    assert!(render(&mut state, 80, 24).contains("type, 40 to 1000"));
    press(&mut state, Char('0'));
    press(&mut state, Enter);
    assert_eq!(state.layout.two_columns_width, 170);
    // Backspace first edits the value instead.
    press(&mut state, Enter);
    press(&mut state, Backspace);
    press(&mut state, Char('5'));
    assert_eq!(state.settings.edit, Edit::Number("175".into()));
}

#[test]
fn altgr_characters_are_typed_and_backspace_repeats_in_editors() {
    let mut state = opened();
    select(&mut state, "claude.binary");
    press(&mut state, Enter);
    // Windows reports AltGr as Ctrl+Alt.
    let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
    for c in ['~', '\\', '@', 'C'] {
        press_with(&mut state, Char(c), altgr);
    }
    typed(&mut state, "x");
    assert_eq!(state.settings.edit, Edit::Path("~\\@Cx".into()));
    let keys = KeyContext {
        view: &export::context(Palette::Dark, LiveUsage::default()),
        refresh: None,
        at_ms: ttam_core::demo::FROZEN_NOW_MS,
    };
    let held = KeyEvent::new_with_kind(Backspace, KeyModifiers::NONE, KeyEventKind::Repeat);
    for _ in 0..2 {
        state.key(held, &Snapshot::empty(), &keys);
    }
    assert_eq!(state.settings.edit, Edit::Path("~\\@".into()));
}

#[test]
fn a_file_that_fails_the_checks_shows_why_and_changes_nothing() {
    // The loader accepts this file when --interval overrides the interval.
    let text = "theme = 'light'\ninterval_seconds = 100\n";
    let mut state = state_with(SettingsSource {
        file: ConfigFile {
            origin: ConfigOrigin::Default,
            text: text.into(),
        },
        save_path: Some(PathBuf::from("/synthetic/.ttam/config.toml")),
        exists: true,
    });
    press(&mut state, Char('s'));
    let page = render(&mut state, 120, 40);
    assert!(page.contains("does not pass the checks"), "{page}");
    assert!(page.contains("interval must be"), "{page}");
    let theme = page.lines().find(|line| line.contains("› ")).unwrap();
    assert!(
        theme.contains("theme") && theme.contains("unknown"),
        "{page}"
    );
    press(&mut state, Enter);
    press(&mut state, Char('r'));
    assert!(
        status(&state).contains("fixed by hand"),
        "{}",
        status(&state)
    );
    for key in ["theme", "usage.keychain"] {
        select(&mut state, key);
        let short = render(&mut state, 20, 5);
        assert!(short.contains("fix the file"), "{short}");
    }
    assert_eq!(state.settings.theme, None);
    assert_eq!(state.settings.text, text);
    assert!(state.settings.open && !state.settings.editing());
}

#[test]
fn a_reordered_list_keeps_its_cursor_in_view_in_a_short_body() {
    for (w, h) in [(60, 14), (60, 12)] {
        let mut state = opened();
        select(&mut state, "layout.priority");
        press(&mut state, Enter);
        press(&mut state, End);
        let page = render(&mut state, w, h);
        assert!(
            page.lines()
                .any(|line| line.contains("› 7") && line.contains("coverage")),
            "{w}x{h}\n{page}"
        );
    }
}

#[test]
fn a_long_path_loses_its_middle_and_keeps_the_file_name() {
    let path = format!("/synthetic/{}/.ttam/config.toml", "deep/".repeat(40));
    for max in [1, 2, 3, 6] {
        let parts = path_parts(&path, 30, max);
        assert_eq!(parts.len(), max);
        assert!(parts.iter().all(|part| tw(part) <= 30), "{parts:?}");
        let joined = parts.concat();
        assert!(joined.starts_with("/synth"), "{joined}");
        assert!(joined.contains('…'), "{joined}");
        assert!(joined.ends_with("/.ttam/config.toml"), "{joined}");
    }
    assert_eq!(
        path_parts("/home/demo/config.toml", 30, 1),
        ["/home/demo/config.toml"]
    );
}

#[test]
fn a_cluster_wider_than_the_field_does_not_hide_the_rest_of_a_path() {
    let path = format!("/demo/ {}क /tail", "क्".repeat(16));
    let mut state = opened();
    select(&mut state, "claude.binary");
    press(&mut state, Enter);
    typed(&mut state, &path);
    for h in [5, 9, 12, 20] {
        let page = render(&mut state, 20, h);
        let (_, after) = page.split_once("/tail").expect("path ending");
        assert!(page.contains('…'), "{page}");
        assert!(after.trim_start().starts_with('▏'), "{page}");
    }
    assert_eq!(state.settings.edit, Edit::Path(path.clone()));
    let mut file = file_page(std::path::Path::new(&path));
    let page = render(&mut file, 20, 20);
    assert!(page.contains("/tail"), "{page}");
    let mut homes = opened();
    homes.settings.values.homes[Provider::Claude].push(("work".into(), path.into()));
    select(&mut homes, "claude.homes");
    let page = render(&mut homes, 20, 20);
    assert!(page.contains('…') && page.contains("/tail"), "{page}");
}

#[test]
fn a_list_of_homes_wraps_between_paths_that_fit_on_a_line() {
    let mut state = opened();
    let paths = [
        ("work", "/home/demo/.claude-work"),
        ("research", "/home/demo/.claude-research"),
        ("spare", "/srv/agents/claude-spare"),
    ];
    for (name, path) in paths {
        state.settings.values.homes[Provider::Claude].push((name.into(), path.into()));
    }
    select(&mut state, "claude.homes");
    for width in [60, 80] {
        let page = render(&mut state, width, 16);
        for (_, path) in paths {
            assert!(page.contains(path), "{page}");
        }
    }
}

#[test]
fn homes_keep_spaces_in_wrapped_paths() {
    let mut state = opened();
    state.settings.values.homes[Provider::Claude].push((
        "work".into(),
        "/srv/one  two/a long folder  name/claude-home".into(),
    ));
    select(&mut state, "claude.homes");
    for width in [40, 60] {
        let page = render(&mut state, width, 24);
        assert!(page.contains("work = /srv/one  two"), "{page}");
        assert!(page.contains("folder  name"), "{page}");
    }
}

#[test]
fn a_path_in_progress_gets_the_file_line_when_that_makes_it_fit() {
    let mut state = opened();
    select(&mut state, "claude.binary");
    press(&mut state, Enter);
    let path = format!("/opt/{}tail", "a".repeat(85));
    typed(&mut state, &path);
    let page = render(&mut state, 94, 8);
    assert!(page.contains("/opt/") && page.contains("tail▏"), "{page}");
    assert!(
        !page.contains('…') && page.contains("Enter accept"),
        "{page}"
    );
}

#[test]
fn the_file_line_preserves_spaces_and_cleans_controls_before_wrapping() {
    let path = std::path::Path::new("one  two/bi\u{200e}n\tfile.toml");
    let mut state = file_page(path);
    let page = render(&mut state, 60, 16);
    assert!(page.contains("one  two/bin file.toml"), "{page}");
    assert_eq!(state.settings.source.save_path.as_deref(), Some(path));
}

#[test]
fn wide_characters_at_line_breaks_do_not_cost_the_end_of_a_path() {
    let path = format!("{}版/x", "資料".repeat(12));
    let parts = path_parts(&path, 15, 3);
    assert!(parts.len() <= 3 && parts.iter().all(|part| tw(part) <= 15));
    assert!(parts.concat().ends_with("版/x"), "{parts:?}");
}

#[test]
fn a_short_page_keeps_the_path_key_and_the_end_being_edited() {
    let mut state = opened();
    select(&mut state, "claude.binary");
    press(&mut state, Enter);
    let path = format!("/opt/{}one  two/too", "資料/".repeat(26));
    typed(&mut state, &path);
    press(&mut state, Char('l'));
    for (w, h) in [(20, 5), (24, 7), (40, 8), (41, 9), (61, 8)] {
        let page = render(&mut state, w, h);
        assert!(page.contains("claude.binary"), "{page}");
        assert!(page.contains('…') && page.contains("/tool▏"), "{page}");
        let below = page.split("/tool▏").nth(1).unwrap();
        assert!(!below.contains('資'), "{page}");
    }
    let hints = render(&mut state, 40, 7);
    assert!(hints.contains("Backspace"), "{hints}");
    press(&mut state, Backspace);
    let small = render(&mut state, 40, 8);
    assert!(small.contains("one  two/too▏"), "{small}");
    let large = render(&mut state, 200, 30);
    assert!(large.contains("/opt/") && large.contains("one  two/too▏"));
    assert_eq!(large.matches('資').count(), 26);
    assert_eq!(state.settings.edit, Edit::Path(path));
}

#[test]
fn a_wrapped_path_keeps_the_spaces_in_its_name() {
    let mut state = opened();
    select(&mut state, "claude.binary");
    press(&mut state, Enter);
    typed(&mut state, "/opt/test  data/bin/tool");
    let page = render(&mut state, 40, 12);
    assert!(page.contains("/opt/test  data/bin/tool▏"), "{page}");
}

#[test]
fn lists_are_reordered_in_place() {
    let mut state = opened();
    select(&mut state, "layout.order");
    press(&mut state, Enter);
    press(&mut state, Down);
    press(&mut state, Char('K'));
    let Edit::List { items, cursor } = state.settings.edit.clone() else {
        panic!("list edit");
    };
    assert_eq!(items[..2], ["agents", "plan"]);
    assert_eq!(cursor, 0);
    // Nothing moves above the top.
    press(&mut state, Char('K'));
    press_with(&mut state, Down, KeyModifiers::SHIFT);
    press(&mut state, Char('J'));
    press(&mut state, Up);
    press(&mut state, Char('j'));
    let page = render(&mut state, 80, 24);
    assert!(page.contains("reordering"), "{page}");
    press(&mut state, Enter);
    assert_eq!(state.settings.edit, Edit::None);
    assert_eq!(
        state.layout.order.map(Pane::name),
        [
            "plan",
            "details",
            "agents",
            "events",
            "resources",
            "helpers",
            "coverage"
        ]
    );

    // Esc leaves the list as it was.
    select(&mut state, "layout.priority");
    press(&mut state, Enter);
    press_with(&mut state, Down, KeyModifiers::SHIFT);
    press(&mut state, Esc);
    assert_eq!(state.layout.priority, LayoutSettings::default().priority);
    assert!(state.settings.open);
}

#[test]
fn navigation_letters_in_a_path_do_not_repeat() {
    let mut state = opened();
    select(&mut state, "claude.binary");
    press(&mut state, Enter);
    for c in ['j', 'k', 'w'] {
        press(&mut state, Char(c));
        let held = KeyEvent::new_with_kind(Char(c), KeyModifiers::NONE, KeyEventKind::Repeat);
        let result = press_at(&mut state, held, Instant::now());
        assert_eq!(result, InputResult::Ignored);
    }
    assert_eq!(state.settings.edit, Edit::Path("jkw".into()));
}

#[test]
fn backspace_in_a_path_keeps_the_previous_character_whole() {
    let mut state = opened();
    select(&mut state, "claude.binary");
    press(&mut state, Enter);
    typed(&mut state, "/cafe\u{301}/👩🏾‍💻");
    press(&mut state, Backspace);
    assert_eq!(state.settings.edit, Edit::Path("/cafe\u{301}/".into()));
    press(&mut state, Backspace);
    press(&mut state, Backspace);
    assert_eq!(state.settings.edit, Edit::Path("/caf".into()));
}

#[test]
fn paths_are_typed_and_empty_unsets() {
    let mut state = opened();
    select(&mut state, "claude.binary");
    press(&mut state, Enter);
    assert_eq!(state.settings.edit, Edit::Path(String::new()));
    typed(&mut state, "/opt/q/claude");
    assert!(state.settings.typing());
    press(&mut state, Enter);
    assert_eq!(
        state.settings.values.queries[Provider::Claude]
            .binary
            .as_deref(),
        Some(std::path::Path::new("/opt/q/claude"))
    );
    press(&mut state, Enter);
    for _ in 0.."/opt/q/claude".len() {
        press(&mut state, Backspace);
    }
    press(&mut state, Enter);
    assert_eq!(state.settings.values.queries[Provider::Claude].binary, None);
    // Esc cancels typing.
    press(&mut state, Enter);
    typed(&mut state, "x");
    press(&mut state, Esc);
    assert_eq!(state.settings.values.queries[Provider::Claude].binary, None);
}

#[test]
fn r_and_delete_reset_and_homes_are_read_only() {
    let mut state = opened();
    select(&mut state, "panes.helpers");
    press(&mut state, Enter);
    press(&mut state, Char('r'));
    assert!(!state.layout.panes.helpers);
    assert!(status(&state).contains("reset to its default"));
    select(&mut state, "layout.two_columns_width");
    press(&mut state, Right);
    press(&mut state, Delete);
    assert_eq!(state.layout.two_columns_width, 110);
    assert_eq!(state.settings.text, "[panes]\n\n[layout]\n");

    // The homes to add are tables of labels, edited by hand.
    for provider in Provider::ALL.into_iter().filter(|p| p.spec().takes_homes()) {
        let key = format!("{}.homes", provider.id());
        select(&mut state, &key);
        let before = state.settings.text.clone();
        press(&mut state, Char('r'));
        assert!(status(&state).contains("by hand"), "{key}");
        press(&mut state, Enter);
        assert!(status(&state).contains("by hand"), "{key}");
        assert_eq!(state.settings.text, before);
    }
}

#[test]
fn each_provider_has_its_usage_binary_and_homes_in_its_own_section() {
    let text = "[codex]\nhomes = { shared = \"/srv/synthetic/codex-shared\" }\n";
    let mut state = state_with(SettingsSource {
        file: ConfigFile {
            origin: ConfigOrigin::Default,
            text: text.into(),
        },
        save_path: None,
        exists: true,
    });
    press(&mut state, Char('s'));
    for provider in Provider::ALL {
        let spec = provider.spec();
        let keys: Vec<&str> = DEFS
            .iter()
            .filter(|def| def.section == spec.title)
            .map(|def| def.key.as_str())
            .collect();
        let id = spec.id;
        // A provider asked without an executable has no binary to name,
        // and one with one home no homes to add.
        let expected: Vec<String> = [
            Some("usage"),
            (provider == Provider::Claude).then_some("requests"),
            (provider == Provider::Claude).then_some("programs"),
            spec.executable.map(|_| "binary"),
            spec.takes_homes().then_some("homes"),
        ]
        .into_iter()
        .flatten()
        .map(|key| format!("{id}.{key}"))
        .collect();
        assert_eq!(keys, expected);
        // Each key is shown under the provider's heading, after the
        // previous provider's keys.
        select(&mut state, keys.last().unwrap());
        let page = render(&mut state, 120, 40);
        let heading = page
            .lines()
            .position(|line| line.contains(&format!("│ {} ", spec.title)))
            .unwrap_or_else(|| panic!("{page}"));
        for key in &keys {
            let row = page
                .lines()
                .position(|line| line.contains(&format!(" {key} ")))
                .unwrap_or_else(|| panic!("{key}\n{page}"));
            assert!(row > heading, "{key}\n{page}");
        }
    }
    let page = render(&mut state, 120, 40);
    assert!(
        page.contains("shared = /srv/synthetic/codex-shared"),
        "{page}"
    );

    // usage is on unless switched off, and a change applies at the
    // next start.
    select(&mut state, "codex.usage");
    assert!(state.settings.values.queries[Provider::Codex].enabled);
    press(&mut state, Enter);
    assert!(!state.settings.values.queries[Provider::Codex].enabled);
    assert!(
        state.settings.text.contains("usage = false"),
        "{}",
        state.settings.text
    );
    assert!(status(&state).contains("next start"), "{}", status(&state));
    let page = render(&mut state, 120, 40);
    assert!(page.contains("restart to apply"), "{page}");
    press(&mut state, Char('r'));
    assert_eq!(state.settings.text, text);
}

fn file_page(path: &std::path::Path) -> UiState {
    let mut state = state_with(SettingsSource {
        save_path: Some(path.to_owned()),
        ..SettingsSource::default()
    });
    press(&mut state, Char('s'));
    state
}

#[test]
fn hidden_controls_cannot_change_a_setting_or_schedule_a_save() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    let mut state = file_page(&path);
    select(&mut state, "panes.helpers");
    render(&mut state, 80, 24);
    state.resized();
    assert_eq!(press(&mut state, Enter), InputResult::Ignored);
    render(&mut state, 19, 24);
    state.resized();
    assert_eq!(press(&mut state, Char(' ')), InputResult::Ignored);
    assert!(!state.settings.saving());

    render(&mut state, 80, 24);
    let queued = Instant::now() - Duration::from_secs(1);
    let enter = KeyEvent::new(Enter, KeyModifiers::NONE);
    assert_eq!(press_at(&mut state, enter, queued), InputResult::Ignored);
    assert!(!state.settings.saving());
    select(&mut state, "claude.binary");
    press(&mut state, Enter);
    typed(&mut state, "draft");
    let hidden = render(&mut state, 80, 4);
    assert!(
        hidden.contains("Esc cancel") && !hidden.contains("quit"),
        "{hidden}"
    );
    for code in [Char('q'), Backspace, Enter] {
        assert_eq!(press(&mut state, code), InputResult::Ignored);
    }
    assert!(!state.settings.saving() && !path.exists());
    assert!(render(&mut state, 80, 24).contains("draft"));
    assert_eq!(press_at(&mut state, enter, queued), InputResult::Ignored);
    assert!(!state.settings.saving());
    press(&mut state, Enter);
    assert!(state.settings.saving());
    render(&mut state, 0, 0);
    assert_eq!(press(&mut state, Char('q')), InputResult::Changed);
    assert!(render(&mut state, 19, 24).contains("q quit now"));
    assert_eq!(press(&mut state, Char('q')), InputResult::Quit);
}

#[test]
fn a_save_request_leaves_disk_and_the_live_view_unchanged_until_serviced() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    let mut state = file_page(&path);
    select(&mut state, "panes.helpers");
    press(&mut state, Enter);
    assert!(!path.exists(), "the input handler wrote the file");
    assert!(!state.shown.shown(Pane::Helpers));
    for (w, h) in [(20, 5), (40, 12), (120, 40)] {
        let frame = render(&mut state, w, h);
        assert!(frame.contains("Saving"), "{frame}");
    }
    press(&mut state, Esc);
    let dashboard = render(&mut state, 120, 40);
    assert!(
        dashboard.contains("Saving") && !dashboard.contains("SETTINGS"),
        "{dashboard}"
    );
    press(&mut state, Down);
    assert!(state.selected_id.is_some());
    press(&mut state, Char('s'));
    assert!(render(&mut state, 120, 40).contains("Saving"));
}

#[test]
fn a_save_request_does_not_leave_the_user_waiting_to_quit() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = file_page(&tmp.path().join("config.toml"));
    press(&mut state, Enter);
    assert_eq!(press(&mut state, Char('q')), InputResult::Changed);
    let pending = render(&mut state, 80, 24);
    assert!(pending.contains("quit now"), "{pending}");
    assert_eq!(press(&mut state, Char('q')), InputResult::Quit);
}

fn run_worker(_name: &str, work: Box<dyn FnOnce() + Send>) -> io::Result<()> {
    std::thread::spawn(work).join().unwrap();
    Ok(())
}

fn finish_save(state: &mut UiState) -> InputResult {
    state.settings.start_save(run_worker);
    state.poll_save(ttam_core::demo::FROZEN_NOW_MS)
}

#[test]
fn the_next_edit_uses_a_save_that_completed_while_waiting_for_input() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    let mut state = file_page(&path);
    select(&mut state, "panes.helpers");
    press(&mut state, Enter);
    state.settings.start_save(run_worker);
    assert_eq!(press(&mut state, Enter), InputResult::Changed);
    assert_eq!(finish_save(&mut state), InputResult::Changed);
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        "[panes]\nhelpers = false\n"
    );
    assert!(!state.shown.shown(Pane::Helpers));
}

#[test]
fn a_failed_save_never_redirects_a_key_to_the_restored_editor() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("blocked");
    fs::write(&file, "").unwrap();
    let mut state = file_page(&file.join("config.toml"));
    select(&mut state, "interval_seconds");
    press(&mut state, Enter);
    typed(&mut state, "2.5");
    press(&mut state, Enter);
    press(&mut state, Down);
    state.settings.start_save(run_worker);
    assert_eq!(press(&mut state, Enter), InputResult::Changed);
    assert!(!state.settings.saving());
    assert_eq!(state.settings.edit, Edit::Number("2.5".into()));
    assert!(status(&state).contains("Not saved"));
}

#[test]
fn short_pages_keep_the_choice_and_the_keys_that_change_it() {
    let mut state = opened();
    assert!(render(&mut state, 60, 20).contains("SETTINGS · demo, not saved"));
    assert!(render(&mut state, 24, 12).contains("SETTINGS · demo ─"));
    for (w, h) in [(20, 5), (24, 7), (40, 6), (40, 7)] {
        let frame = render(&mut state, w, h);
        assert!(frame.contains("theme") && frame.contains("auto"), "{frame}");
        assert!(frame.contains("Enter next: dark"), "{frame}");
    }
    press(&mut state, Down);
    press(&mut state, Enter);
    typed(&mut state, "2.5");
    for (w, h) in [(20, 6), (24, 7), (40, 6), (40, 7)] {
        let frame = render(&mut state, w, h);
        assert!(
            frame.contains("2.5▏") && frame.contains("0-9 . type"),
            "{frame}"
        );
    }
}

/// From top to bottom: the path, the note on the file, the list, a rule, how the
/// last change went and the keys. A page without room for all of the selected
/// setting drops the note first, then the path's extra lines and the rule. The
/// message, which its frame names then, and the second line of keys stay until
/// the list is down to three lines, also where the selected setting has more.
#[test]
fn a_shorter_page_gives_up_the_least_needed_lines_first() {
    let path = format!("/synthetic/{}config.toml", "deep/".repeat(40));
    for key in ["panes.helpers", "bell"] {
        let mut state = file_page(std::path::Path::new(&path));
        select(&mut state, key);
        state.settings.status = Some(Notice::Error("The disk is full.".into()));
        let (mut given_up, mut whole) = (Vec::new(), 0);
        for h in (9..=40).rev() {
            let page = render(&mut state, 34, h);
            let at = |text: &str| page.lines().position(|line| line.contains(text));
            let rule = page.lines().position(|line| {
                let line = line.trim();
                let inner = line
                    .strip_prefix("│ ")
                    .and_then(|line| line.strip_suffix(" │"));
                inner.is_some_and(|line| line.chars().all(|c| c == '─'))
            });
            let (top, end) = (at("File  ").unwrap(), at("config.toml").unwrap());
            let (note, told) = (at("Not created yet"), at("The disk is full."));
            let (keys, more) = (at("Enter toggle"), at("↑↓ select"));
            let order = [Some(top), Some(end), note, at("› "), rule, told, keys, more];
            assert!(order.iter().flatten().is_sorted(), "{h}\n{page}");
            assert!(at("› ").is_some() && keys.is_some(), "{h}\n{page}");
            assert_eq!(page.contains("Not saved"), told.is_none(), "{h}\n{page}");
            assert!(told.is_some() || keys.unwrap() - end <= 4, "{h}\n{page}");
            let selected = page.lines().skip_while(|line| !line.contains("› "));
            let about = selected.skip(1).take_while(|line| {
                let text = line.strip_prefix("│       ");
                text.is_some_and(|text| !text.starts_with(' '))
            });
            let about = about.count();
            whole = whole.max(about);
            assert!(note.is_none() || about == whole, "{h}\n{page}");
            given_up.push((
                note.is_some(),
                end - top + 1,
                rule.is_some(),
                told.is_some(),
                more.is_some(),
            ));
        }
        given_up.dedup();
        let all = [
            (true, 3, true, true, true),
            (false, 3, true, true, true),
            (false, 2, true, true, true),
            (false, 1, true, true, true),
            (false, 1, false, true, true),
            (false, 1, false, false, true),
            (false, 1, false, false, false),
        ];
        assert_eq!(given_up, all, "{key}");
    }
}

#[test]
fn a_long_message_is_cut_in_red_after_three_lines() {
    let mut state = opened();
    let text = "synthetic words ".repeat(30);
    state.settings.status = Some(Notice::Info(text, Role::Yellow));
    let buf = frame(&mut state, 60, 30);
    let page = export::text(&buf);
    let theme = Theme::new(Palette::Dark);
    let lines = page.lines().enumerate();
    let told: Vec<_> = lines
        .filter(|(_, line)| line.contains("synthetic"))
        .map(|(y, line)| (line.contains('…'), Some(buf[(3, y as u16)].fg)))
        .collect();
    let [yellow, red] = [Role::Yellow, Role::Red].map(|role| theme.s(role).fg);
    assert_eq!(
        told,
        [(false, yellow), (false, yellow), (true, red)],
        "{page}"
    );
}

/// On the way through the list and back, the selected setting is in view and
/// marked. In a taller window the list's end moves down with the frame.
#[test]
fn the_list_follows_the_selection() {
    let mut state = opened();
    let top = render(&mut state, 80, 24);
    assert!(top.contains(" ↓"), "{top}");
    let selected = Theme::new(Palette::Dark).selected().bg;
    for code in [Down, Up] {
        for _ in 1..DEFS.len() {
            press(&mut state, code);
            let buf = frame(&mut state, 80, 24);
            let page = export::text(&buf);
            let lines: Vec<&str> = page.lines().collect();
            let marked = (0..24).filter(|&y| Some(buf[(3, y)].bg) == selected);
            let marked: Vec<_> = marked.map(usize::from).collect();
            assert!(
                matches!(marked[..], [y] if lines[y].contains("› ")),
                "{page}"
            );
        }
    }
    press(&mut state, End);
    render(&mut state, 80, 24);
    let page = render(&mut state, 80, 60);
    let blank = page
        .lines()
        .filter(|line| line.trim_matches(['│', ' ']).is_empty());
    let sections = DEFS.chunk_by(|a, b| a.section == b.section).count();
    assert!(blank.count() <= sections, "{page}");
}

/// Drawn again without a key, the list has not moved. It begins at a setting,
/// never within one, also where the window got wider or narrower.
#[test]
fn the_list_stands_still_between_two_keys() {
    let drawn = |state: &mut UiState, w, h| {
        let page = render(state, w, h);
        assert_eq!(page, render(state, w, h));
        let list = page.split("Demo: ").nth(1).unwrap();
        let blank = |line: &&str| line.trim_matches(['│', ' ']).is_empty();
        let mut list = list.lines().skip_while(|line| !blank(line));
        let first = list.find(|line| !blank(line)).unwrap();
        assert!(!first.starts_with(" │       "), "{page}");
    };
    for (w, h) in [(80, 24), (60, 20), (120, 32)] {
        let mut state = opened();
        for code in [Down, Up] {
            for _ in 1..DEFS.len() {
                press(&mut state, code);
                drawn(&mut state, w, h);
            }
        }
        for _ in 0..3 {
            press(&mut state, Down);
        }
        for width in [w, w + 40] {
            drawn(&mut state, width, h);
        }
        press(&mut state, End);
        for narrower in (w - 20..=w).rev() {
            drawn(&mut state, narrower, h);
        }
    }
}

#[test]
fn a_wrapped_setting_keeps_its_action_and_escape_at_five_rows() {
    let mut state = opened();
    for (field, action) in [
        ("theme", "Enter next"),
        ("interval_seconds", "Enter type"),
        ("layout.priority", "Enter reorder"),
        ("codex.binary", "Enter edit"),
        ("codex.homes", "edit"),
    ] {
        select(&mut state, field);
        for width in [20, 24, 27, 40] {
            let frame = render(&mut state, width, 5);
            let footer = frame.lines().last().unwrap().trim_end();
            assert!(frame.contains(action), "{field}\n{frame}");
            assert!(footer.contains("Esc") && !footer.ends_with('…'), "{frame}");
        }
    }
    select(&mut state, "interval_seconds");
    press(&mut state, Enter);
    typed(&mut state, "2.5");
    let frame = render(&mut state, 20, 5);
    assert!(
        frame.contains("2.5▏") && frame.contains("Enter accept"),
        "{frame}"
    );
    press(&mut state, Esc);
    assert!(render(&mut state, 20, 5).contains("Enter type"));
}

#[test]
fn a_short_page_keeps_the_field_and_the_save_outcome_visible() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = file_page(&tmp.path().join("config.toml"));
    select(&mut state, "interval_seconds");
    press(&mut state, Enter);
    typed(&mut state, "2.5");
    press(&mut state, Enter);
    for key in ["usage.keychain", "interval_seconds"] {
        select(&mut state, key);
        let pending = render(&mut state, 20, 5);
        assert!(
            pending.contains(key) && pending.contains("Saving"),
            "{pending}"
        );
        assert!(!pending.contains("Enter"), "{pending}");
    }
    state
        .settings
        .start_save(|_, _| Err(io::Error::other("no threads")));
    assert_eq!(state.poll_save(0), InputResult::Changed);
    let failed = render(&mut state, 20, 5);
    assert!(
        failed.contains("Not saved") && failed.contains("2.5▏"),
        "{failed}"
    );
    press(&mut state, Enter);
    assert_eq!(finish_save(&mut state), InputResult::Changed);
    let saved = render(&mut state, 20, 5);
    assert!(saved.contains("Saved") && saved.contains("2.5"), "{saved}");
}

#[test]
fn a_slow_save_keeps_navigation_live_and_applies_just_the_original_edit() {
    // Hold the worker at its first instruction, without timing the test.
    thread_local! {
        static WORK: std::cell::RefCell<Option<Box<dyn FnOnce() + Send>>> = const { std::cell::RefCell::new(None) };
    }
    fn hold(_name: &str, work: Box<dyn FnOnce() + Send>) -> io::Result<()> {
        assert!(WORK.replace(Some(work)).is_none());
        Ok(())
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    let mut state = file_page(&path);
    select(&mut state, "panes.helpers");
    press(&mut state, Enter);
    state.settings.start_save(hold);
    assert_eq!(state.poll_save(0), InputResult::Ignored);
    press(&mut state, Down);
    assert_eq!(DEFS[state.settings.selected].key, "panes.coverage");
    for key in [Enter, Char('r'), Right] {
        assert_eq!(press(&mut state, key), InputResult::Ignored);
        state.settings.start_save(hold);
    }
    assert!(!state.shown.shown(Pane::Helpers));
    press(&mut state, Esc);
    press(&mut state, Down);
    let id = state.selected_id.clone();
    assert!(id.is_some());
    let pending = render(&mut state, 120, 40);
    assert!(pending.contains("Saving panes.helpers"), "{pending}");
    let small = render(&mut state, 20, 5);
    let footer = small
        .lines()
        .last()
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>();
    assert_eq!(footer, ["q", "quit", "Saving"], "{small}");
    assert_eq!(state.poll_save(0), InputResult::Ignored);
    assert!(!path.exists());

    std::thread::spawn(WORK.take().unwrap()).join().unwrap();
    assert_eq!(
        state.poll_save(ttam_core::demo::FROZEN_NOW_MS),
        InputResult::Changed
    );
    assert!(state.shown.shown(Pane::Helpers));
    assert_eq!(state.selected_id, id);
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        "[panes]\nhelpers = true\n"
    );
    assert!(render(&mut state, 120, 40).contains("Saved"));
    assert!(render(&mut state, 20, 5).contains("Saved"));
    assert_eq!(state.poll_save(0), InputResult::Ignored);
}

#[test]
fn quit_after_a_save_waits_for_success_and_a_failure_keeps_the_draft() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    let mut state = file_page(&path);
    select(&mut state, "interval_seconds");
    press(&mut state, Enter);
    typed(&mut state, "2.5");
    press(&mut state, Enter);
    press(&mut state, Down);
    assert_eq!(press(&mut state, Char('q')), InputResult::Changed);
    fs::write(&path, "theme = [").unwrap();
    assert_eq!(finish_save(&mut state), InputResult::Changed);
    assert_eq!(state.settings.edit, Edit::Number("2.5".into()));
    assert_eq!(DEFS[state.settings.selected].key, "interval_seconds");
    assert!(status(&state).contains("Not saved"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "theme = [");

    fs::write(&path, "").unwrap();
    press(&mut state, Enter);
    assert_eq!(press(&mut state, Char('q')), InputResult::Changed);
    assert_eq!(finish_save(&mut state), InputResult::Quit);
    assert!(
        fs::read_to_string(path)
            .unwrap()
            .contains("interval_seconds = 2.5")
    );
}

#[test]
fn a_background_failure_reports_on_the_dashboard_and_keeps_paths_on_the_page() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = file_page(&tmp.path().join("config.toml"));
    select(&mut state, "interval_seconds");
    press(&mut state, Enter);
    typed(&mut state, "2.5");
    press(&mut state, Enter);
    press(&mut state, Esc);
    state
        .settings
        .start_save(|_, _| Err(io::Error::other("failure in /private-dir/config.toml")));
    // A failure remains on return to the dashboard, even if a
    // longer-lived view or another message was covering it.
    assert_eq!(state.poll_save(0), InputResult::Changed);
    press(&mut state, Char('/'));
    let search = render(&mut state, 120, 40);
    assert!(
        search.contains("Esc") && !search.contains("Not saved"),
        "{search}"
    );
    press(&mut state, Esc);
    let frame = render(&mut state, 120, 40);
    assert!(
        frame.contains("Not saved") && !frame.contains("private-dir"),
        "{frame}"
    );
    assert!(render(&mut state, 20, 5).contains("Not saved"));
    press(&mut state, Char('s'));
    assert_eq!(state.settings.edit, Edit::Number("2.5".into()));
    assert!(status(&state).contains("private-dir"));
}

#[test]
fn a_failed_save_only_names_the_settings_key_where_it_works() {
    let tmp = tempfile::tempdir().unwrap();
    for path in [
        vec![Char('E')],
        vec![Char('U')],
        vec![Char('C')],
        vec![Down, Enter],
        vec![Char('?')],
        vec![Char('E'), Char('?')],
        vec![Down, Enter, Char('?')],
    ] {
        let mut state = file_page(&tmp.path().join("config.toml"));
        select(&mut state, "interval_seconds");
        press(&mut state, Enter);
        typed(&mut state, "2.5");
        press(&mut state, Enter);
        press(&mut state, Esc);
        for code in path {
            press(&mut state, code);
        }
        assert!(state.panel != Panel::None || state.help);
        state
            .settings
            .start_save(|_, _| Err(io::Error::other("private-dir")));
        assert_eq!(state.poll_save(0), InputResult::Changed);
        let frame = render(&mut state, 100, 24);
        let footer = frame.lines().last().unwrap();
        assert!(
            footer.contains("Not saved") && !footer.contains("Press s"),
            "{footer}"
        );
        assert!(!frame.contains("private-dir"));
        if state.help {
            assert_eq!(press(&mut state, Esc), InputResult::Changed);
        }
        if state.panel != Panel::None {
            assert_eq!(press(&mut state, Esc), InputResult::Changed);
        }
        // Closing both overlays before the next draw can also leave
        // a note that the details pane did not fit.
        let frame = render(&mut state, 100, 24);
        assert!(frame.contains("Not saved. Press s"), "{frame}");
        assert_eq!(press(&mut state, Char('s')), InputResult::Changed);
        assert!(state.settings.open && status(&state).contains("private-dir"));
        assert_eq!(state.settings.edit, Edit::Number("2.5".into()));
    }
}

#[test]
fn a_narrow_panel_keeps_the_save_result_and_a_way_back() {
    let tmp = tempfile::tempdir().unwrap();
    for overlay in ['E', '?'] {
        let mut state = file_page(&tmp.path().join("config.toml"));
        press(&mut state, Enter);
        press(&mut state, Esc);
        press(&mut state, Char(overlay));
        let check = |state: &mut UiState, label: &str| {
            for width in [20, 24, 32, 38] {
                let frame = render(state, width, 5);
                let footer = frame.lines().last().unwrap();
                assert!(footer.contains(label), "{footer}");
                assert!(
                    footer.contains("Esc") || footer.contains("close"),
                    "{footer}"
                );
            }
        };
        check(&mut state, "Saving");
        state
            .settings
            .start_save(|_, _| Err(io::Error::other("no threads")));
        assert_eq!(state.poll_save(0), InputResult::Changed);
        check(&mut state, "Not saved");
        press(&mut state, Esc);
        assert!(state.panel == Panel::None && !state.help);
    }
}

#[test]
fn a_failed_deferred_quit_reveals_the_save_error_from_another_panel() {
    let tmp = tempfile::tempdir().unwrap();
    for keys in ["?", "E", "U?", "C", "uE?"] {
        let mut state = file_page(&tmp.path().join("config.toml"));
        press(&mut state, Enter);
        press(&mut state, Esc);
        for key in keys.chars() {
            press(&mut state, Char(key));
        }
        assert!(state.help || state.panel != Panel::None);
        assert_eq!(press(&mut state, Char('q')), InputResult::Changed);
        state
            .settings
            .start_save(|_, _| Err(io::Error::other("no threads")));
        assert_eq!(state.poll_save(0), InputResult::Changed);
        let frame = render(&mut state, 120, 40);
        assert!(
            frame.contains("Not saved. Press s") && !frame.contains("no threads"),
            "{frame}"
        );
        assert!(render(&mut state, 20, 5).contains("Not saved"));
        press(&mut state, Char('s'));
        assert!(state.settings.open && status(&state).contains("no threads"));
    }
}

#[test]
fn a_lost_write_result_does_not_claim_success_or_quit() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = file_page(&tmp.path().join("config.toml"));
    select(&mut state, "panes.helpers");
    press(&mut state, Enter);
    press(&mut state, Esc);
    press(&mut state, Char('q'));
    state.settings.start_save(|_, _| Ok(()));
    assert_eq!(
        state.poll_save(ttam_core::demo::FROZEN_NOW_MS),
        InputResult::Changed
    );
    let dashboard = render(&mut state, 120, 40);
    assert!(dashboard.contains("Save unconfirmed"), "{dashboard}");
    assert!(render(&mut state, 20, 5).contains("Check file"));
    assert!(!state.shown.shown(Pane::Helpers));
    press(&mut state, Char('s'));
    assert!(status(&state).contains("Check the file"));
    assert!(render(&mut state, 20, 5).contains("Check file"));
}

#[test]
fn a_save_result_stays_visible_over_a_usage_notice() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = file_page(&tmp.path().join("config.toml"));
    press(&mut state, Enter);
    press(&mut state, Esc);
    press(&mut state, Char('u'));
    assert_eq!(finish_save(&mut state), InputResult::Changed);
    for (w, h) in [(20, 5), (100, 24)] {
        let frame = render(&mut state, w, h);
        assert!(frame.contains("Saved"), "{frame}");
    }
    let frame = render(&mut state, 100, 24);
    assert!(
        frame.contains("Saved: theme") && !frame.contains("live usage is off"),
        "{frame}"
    );
    press(&mut state, Char('u'));
    let frame = render(&mut state, 100, 24);
    assert!(
        frame.contains("Saved") && frame.contains("live usage is off"),
        "{frame}"
    );
}

#[test]
fn a_process_result_keeps_its_space_beside_a_failing_save() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = file_page(&tmp.path().join("config.toml"));
    let now = ttam_core::demo::FROZEN_NOW_MS;
    press(&mut state, Enter);
    press(&mut state, Esc);
    press(&mut state, Char('q'));
    let warning = "could not end pid 1001";
    state.kill_finished((warning.into(), false), now);
    let frame = render(&mut state, 60, 12);
    assert!(
        frame.contains(warning) && frame.contains("Saving"),
        "{frame}"
    );
    state
        .settings
        .start_save(|_, _| Err(io::Error::other("no threads")));
    assert_eq!(state.poll_save(now), InputResult::Changed);
    let frame = render(&mut state, 60, 12);
    assert!(
        frame.contains(warning) && frame.contains("Not saved"),
        "{frame}"
    );
    assert!(render(&mut state, 32, 12).contains(warning));
}

#[test]
fn opening_settings_keeps_a_new_success_but_not_an_expired_one() {
    let tmp = tempfile::tempdir().unwrap();
    for elapsed in [4_999, 5_000] {
        let mut state = file_page(&tmp.path().join("config.toml"));
        press(&mut state, Enter);
        press(&mut state, Esc);
        state.settings.start_save(run_worker);
        state.poll_save(ttam_core::demo::FROZEN_NOW_MS - elapsed);
        press(&mut state, Char('s'));
        let frame = render(&mut state, 120, 40);
        assert_eq!(frame.contains("Saved:"), elapsed < 5_000, "{frame}");
    }
}

#[test]
fn help_over_settings_explains_why_quit_would_interrupt_a_save() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = file_page(&tmp.path().join("config.toml"));
    press(&mut state, Enter);
    press(&mut state, Char('?'));
    assert_eq!(press(&mut state, Char('q')), InputResult::Changed);
    for (w, h) in [(20, 5), (80, 24)] {
        let frame = render(&mut state, w, h);
        let footer = frame.lines().last().unwrap();
        assert!(
            footer.contains("quit now") && footer.contains("Saving"),
            "{frame}"
        );
    }
}

#[test]
fn ignored_input_does_not_cancel_a_deferred_quit() {
    let tmp = tempfile::tempdir().unwrap();
    for (close, ignored) in [(false, Enter), (true, Char('z'))] {
        let mut state = file_page(&tmp.path().join("config.toml"));
        press(&mut state, Enter);
        if close {
            press(&mut state, Esc);
        }
        assert_eq!(press(&mut state, Char('q')), InputResult::Changed);
        assert_eq!(press(&mut state, ignored), InputResult::Ignored);
        assert_eq!(finish_save(&mut state), InputResult::Quit);
    }
}

#[test]
fn returning_to_the_monitor_cancels_the_queued_quit() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = file_page(&tmp.path().join("config.toml"));
    press(&mut state, Enter);
    press(&mut state, Char('q'));
    press(&mut state, Esc);
    press(&mut state, Char('/'));
    press(&mut state, Char('q'));
    assert_eq!(state.filter, "q");
    assert_eq!(finish_save(&mut state), InputResult::Changed);
}

#[test]
fn a_save_that_cannot_start_allows_retry_and_keeps_the_live_theme() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    let mut state = file_page(&path);
    press(&mut state, Enter);
    state
        .settings
        .start_save(|_, _| Err(io::Error::other("no threads")));
    assert_eq!(state.poll_save(0), InputResult::Changed);
    assert!(status(&state).contains("no threads"));
    assert!(state.settings.theme.is_none());
    assert!(!path.exists());
    press(&mut state, Enter);
    assert_eq!(finish_save(&mut state), InputResult::Changed);
    assert_eq!(state.settings.theme.as_deref(), Some("dark"));
}

#[test]
fn changes_are_saved_at_once_and_a_failed_save_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("home").join(".ttam").join("config.toml");
    let mut state = state_with(SettingsSource {
        file: ConfigFile::default(),
        save_path: Some(path.clone()),
        exists: false,
    });
    press(&mut state, Char('s'));
    let page = render(&mut state, 120, 40);
    assert!(page.contains("Not created yet"), "{page}");
    assert!(page.contains("config.toml"), "{page}");

    // The first change creates the directory and the file.
    select(&mut state, "panes.helpers");
    press(&mut state, Enter);
    assert_eq!(finish_save(&mut state), InputResult::Changed);
    assert!(status(&state).starts_with("✓ Saved"), "{}", status(&state));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "[panes]\nhelpers = true\n"
    );
    assert!(state.settings.exists);

    // A file edited by hand meanwhile keeps the hand edit, and the page
    // shows the file as saved.
    let by_hand = "# by hand\n[panes]\nhelpers = true\nevents = false\n";
    fs::write(&path, by_hand).unwrap();
    select(&mut state, "layout.two_columns_width");
    press(&mut state, Right);
    assert_eq!(finish_save(&mut state), InputResult::Changed);
    assert!(status(&state).starts_with("✓ Saved"), "{}", status(&state));
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with(by_hand), "{text}");
    assert!(text.contains("two_columns_width = 120"), "{text}");
    assert_eq!(state.settings.text, text);
    assert!(!state.settings.values.layout.panes.events);

    // A file that no longer parses is not written, and nothing changes.
    let broken = "theme = [\n";
    fs::write(&path, broken).unwrap();
    select(&mut state, "panes.plan");
    press(&mut state, Enter);
    assert_eq!(finish_save(&mut state), InputResult::Changed);
    assert!(state.layout.panes.plan);
    assert!(state.settings.values.layout.panes.plan);
    assert!(status(&state).contains("Not saved"), "{}", status(&state));
    assert_eq!(fs::read_to_string(&path).unwrap(), broken);
    let page = render(&mut state, 80, 24);
    assert!(page.contains("Not saved"), "{page}");

    // A restart-only setting says so once saved.
    fs::write(&path, "").unwrap();
    select(&mut state, "usage.live");
    press(&mut state, Enter);
    assert_eq!(finish_save(&mut state), InputResult::Changed);
    assert!(status(&state).contains("applies at the next start"));

    // A save error gives its cause before the long path.
    let blocker = tmp.path().join("blocker");
    fs::write(&blocker, "").unwrap();
    let deep = blocker
        .join("x".repeat(80))
        .join(".ttam")
        .join("config.toml");
    let mut state = state_with(SettingsSource {
        file: ConfigFile::default(),
        save_path: Some(deep),
        exists: false,
    });
    press(&mut state, Char('s'));
    select(&mut state, "panes.helpers");
    press(&mut state, Enter);
    assert_eq!(finish_save(&mut state), InputResult::Changed);
    let text = status(&state);
    let cause = text.find("os error").expect("the cause");
    // Windows fails creating the directory, Linux already reading the file.
    let context = text.find("(Cannot").expect("the context");
    assert!(cause < context, "{text}");
    let page = render(&mut state, 80, 24);
    assert!(page.contains("os error"), "{page}");
}

#[test]
fn saving_keeps_the_file_comments() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    let text = "# synthetic\ntheme = 'light' # mine\n\n[layout]\n# wide\ntwo_columns_width = 170\n";
    fs::write(&path, text).unwrap();
    let mut state = state_with(SettingsSource {
        file: ConfigFile {
            origin: ConfigOrigin::Explicit,
            text: text.into(),
        },
        save_path: Some(path.clone()),
        exists: true,
    });
    press(&mut state, Char('s'));
    assert!(render(&mut state, 80, 24).contains("Given with --config"));
    select(&mut state, "theme");
    press(&mut state, Enter);
    assert_eq!(finish_save(&mut state), InputResult::Changed);
    assert_eq!(state.settings.theme.as_deref(), Some("ansi"));
    select(&mut state, "layout.two_columns_width");
    press(&mut state, Right);
    assert_eq!(finish_save(&mut state), InputResult::Changed);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "# synthetic\ntheme = \"ansi\" # mine\n\n[layout]\n# wide\ntwo_columns_width = 180\n"
    );
}

#[test]
fn theme_and_layout_apply_to_the_running_view() {
    let mono = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
    let mut ctx = export::context(Palette::Dark, LiveUsage::default());
    let mut auto = Some(Detected {
        palette: Palette::Dark,
        reason: "start",
    });
    for (theme, palette) in [
        ("light", Palette::Light),
        ("ansi", Palette::Ansi),
        ("auto", Palette::Dark),
        ("dark", Palette::Dark),
    ] {
        apply_theme(&mut ctx, theme, &mut auto);
        // auto reuses the start's detection, which already saw NO_COLOR.
        let expected = if mono && theme != "auto" {
            Palette::Mono
        } else {
            palette
        };
        assert_eq!(ctx.theme.palette, expected, "{theme}");
    }
    apply_theme(&mut ctx, "auto", &mut auto);
    assert_eq!(ctx.theme_reason, "start");

    // EVENTS moved to the top shows above the session table at once.
    let mut state = opened();
    select(&mut state, "layout.order");
    press(&mut state, Enter);
    press(&mut state, End);
    for _ in 0..3 {
        press(&mut state, Up);
    }
    for _ in 0..3 {
        press(&mut state, Char('K'));
    }
    press(&mut state, Enter);
    assert_eq!(state.layout.order[0], Pane::Events);
    press(&mut state, Esc);
    let page = render(&mut state, 120, 40);
    let row = |needle: &str| page.lines().position(|line| line.contains(needle));
    assert!(row("EVENTS") < row("STATE"), "{page}");

    // A pane turned off by default leaves the view at once.
    press(&mut state, Char('s'));
    select(&mut state, "panes.events");
    press(&mut state, Enter);
    press(&mut state, Esc);
    let page = render(&mut state, 120, 40);
    assert!(!page.contains("EVENTS"), "{page}");
}

/// A setting that is written reads as what it was changed to, and no other
/// changes. A choice goes round all of its values, each as Enter names it.
#[test]
fn every_setting_reads_what_it_writes() {
    let defaults = FileSettings::default();
    let off = DEFS
        .iter()
        .filter(|def| def.value(&defaults) == SettingValue::Bool(false));
    let off: Vec<&str> = off.map(|def| def.key.as_str()).collect();
    assert_eq!(off, ["bell", "panes.helpers", "panes.coverage"]);
    for def in DEFS
        .iter()
        .filter(|def| !matches!(def.kind, Kind::ReadOnly))
    {
        let (mut text, mut before) = (String::new(), FileSettings::default());
        let steps = match def.kind {
            Kind::Choice(choices, _) => choices.len(),
            _ => 1,
        };
        for _ in 0..steps {
            let (shown, written) = if let Some((label, written)) = def.next_choice(&before) {
                (SettingValue::Text(label.into()), written)
            } else {
                let next = match (def.kind, def.value(&before)) {
                    (Kind::Bool, SettingValue::Bool(on)) => SettingValue::Bool(!on),
                    (Kind::Number { step, whole, .. }, _) => {
                        let next = def.number(&before) + step;
                        if whole {
                            SettingValue::Integer(next as i64)
                        } else {
                            SettingValue::Float(next)
                        }
                    }
                    (Kind::List, SettingValue::List(mut panes)) => {
                        panes.reverse();
                        SettingValue::List(panes)
                    }
                    (Kind::Path, _) => SettingValue::Text("/synthetic/agent".into()),
                    (kind, value) => panic!("{}: {kind:?} {value:?}", def.key),
                };
                (next.clone(), Some(next))
            };
            let (edited, after) =
                crate::config::edit_config_text(&text, &def.key, written.as_ref()).unwrap();
            let changed: Vec<&str> = DEFS
                .iter()
                .filter(|other| other.value(&before) != other.value(&after))
                .map(|other| other.key.as_str())
                .collect();
            assert_eq!(changed, [def.key.as_str()]);
            assert_eq!(def.value(&after), shown, "{}", def.key);
            (text, before) = (edited, after);
        }
    }
}

#[test]
fn every_setting_and_mode_renders_at_review_sizes() {
    let tmp = tempfile::tempdir().unwrap();
    let source = SettingsSource {
        file: ConfigFile::default(),
        save_path: Some(tmp.path().join("config.toml")),
        exists: false,
    };
    for (w, h) in [(60, 20), (80, 24), (120, 40)] {
        for (index, def) in DEFS.iter().enumerate() {
            let mut state = state_with(source.clone());
            press(&mut state, Char('s'));
            state.settings.selected = index;
            let page = render(&mut state, w, h);
            for line in page.lines() {
                assert_eq!(tw(line), w as usize, "{w}x{h} {}\n{page}", def.key);
            }
            assert!(
                page.contains(def.key.as_str()),
                "{w}x{h} {}\n{page}",
                def.key
            );
            assert!(page.contains("SETTINGS"), "{page}");
            assert!(page.contains("File  "), "{page}");
            // Start each kind of edit and check its row stays in view.
            press(&mut state, Enter);
            let page = render(&mut state, w, h);
            assert!(
                page.contains(def.key.as_str()),
                "{w}x{h} {} editing\n{page}",
                def.key
            );
            match def.kind {
                Kind::Number { .. } | Kind::Path => assert!(page.contains('▏'), "{page}"),
                Kind::List => assert!(page.contains("› 1"), "{page}"),
                _ => {}
            }
        }
    }
    // Short and narrow bodies never panic and keep every line in bounds.
    for (w, h) in [(20, 4), (24, 6), (30, 8), (40, 12), (60, 10)] {
        let mut state = state_with(source.clone());
        press(&mut state, Char('s'));
        press(&mut state, End);
        let page = render(&mut state, w, h);
        assert_eq!(page.lines().count(), h as usize);
    }
}

#[test]
fn footer_and_help_name_the_settings_key() {
    let mut state = state_with(SettingsSource::default());
    let page = render(&mut state, 160, 40);
    let footer = page.lines().last().unwrap().to_owned();
    assert!(footer.contains("s  settings"), "{footer}");
    let help: String = help_lines(&export::context(Palette::Dark, LiveUsage::default()), 70)
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(help.contains("settings"), "{help}");
    press(&mut state, Char('s'));
    let page = render(&mut state, 80, 24);
    let footer = page.lines().last().unwrap().to_owned();
    assert!(footer.contains("close"), "{footer}");
}
