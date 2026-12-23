//! The view as a user meets it: frames, keys and what a row says.

use super::detect::{colorfgbg_is_dark, has_da1_reply, parse_osc11};
use super::export::{self, Scenario, Step};
use super::help::{HelpEntry, help_entries};
use super::plan::{
    WindowState, absolute_utc, account_name, credit_balance, format_usage_with, resets_text,
    window_state,
};
use super::session::session_short;
use super::table::cell;
use super::terminal::{KEPT_PANICS, KeptPanics, PanicGuard};
use super::text::surface_tag;
use super::theme::roles;
use super::*;
use std::path::PathBuf;
use ttam_core::demo::{FROZEN_NOW_MS as NOW, overflow_at, snapshot_at};
use ttam_core::model::{AccountStatus, Credits, Event as LifecycleEvent, Helper, Usage};

mod details;
mod filter;
mod formats;
mod frames;
mod keys;
mod kill;
mod lists;
mod meaning;
mod panes;
mod projects;
mod resources;
mod usage;

const NAMES: [&str; 17] = [
    "ttam-ui",
    "Audit ren",
    "scan fix",
    "general-pur",
    "dev-72",
    "sdk-docs-6f",
    "notes",
    "dev-72",
    "Garden planner",
    "API documentation",
    "Map endp",
    "Debug Bluetooth",
    "Release checklist",
    "Old migration",
    "Fix the flaky",
    "Port the tile",
    "Reviewer",
];

fn demo() -> Snapshot {
    snapshot_at(NOW)
}

/// The demo with no session that waits, so its footer does not name `w`.
fn demo_without_waits() -> Snapshot {
    let mut s = demo();
    for agent in &mut s.agents {
        if agent.activity == Activity::Waiting {
            agent.activity = Activity::Idle;
        }
    }
    s
}

/// The demo without its Antigravity sessions, account and home: for
/// layouts whose sizes are set by the amount of Claude and Codex content.
fn claude_and_codex() -> Snapshot {
    let mut s = demo();
    let agy = Provider::Antigravity;
    let owners: HashSet<ProcessKey> = s
        .agents
        .iter()
        .filter(|a| a.provider == agy)
        .map(|a| a.owner)
        .collect();
    s.agents.retain(|a| a.provider != agy);
    s.resources.retain(|r| !owners.contains(&r.owner));
    s.account_usage.retain(|a| a.provider != agy);
    s.homes.retain(|h| h.provider != agy);
    s.events.retain(|e| e.provider != Some(agy));
    s.diagnostics
        .retain(|d| !d.source.starts_with("antigravity:"));
    s
}

/// Every provider queried live.
fn all_live() -> LiveUsage {
    LiveUsage {
        on: true,
        ..LiveUsage::default()
    }
}

fn ctx(palette: Palette, live: bool) -> ViewContext {
    export::context(
        palette,
        if live {
            all_live()
        } else {
            LiveUsage::default()
        },
    )
}

fn render_with(
    snapshot: &Snapshot,
    state: &mut UiState,
    ctx: &ViewContext,
    w: u16,
    h: u16,
    at: u64,
) -> Buffer {
    let area = Rect::new(0, 0, w, h);
    let mut buf = Buffer::empty(area);
    draw(&mut buf, area, snapshot, state, ctx, at);
    state.presented(Instant::now());
    buf
}

fn render(snapshot: &Snapshot, state: &mut UiState, w: u16, h: u16) -> Buffer {
    render_with(snapshot, state, &ctx(Palette::Dark, false), w, h, NOW)
}

fn text(buf: &Buffer) -> String {
    export::text(buf)
}

fn lines(buf: &Buffer) -> Vec<String> {
    text(buf).lines().map(str::to_owned).collect()
}

/// The group line of `title` at `width` with PLAN hidden, inside the
/// table's border.
fn group_line(s: &Snapshot, width: u16, title: &str) -> String {
    let mut state = UiState::new();
    state.shown.plan = false;
    let all = lines(&render(s, &mut state, width, 60));
    let line = all
        .iter()
        .find(|l| l.contains(&format!("▍{title} ")))
        .unwrap_or_else(|| {
            panic!(
                "no {title}
{}",
                all.join(
                    "
"
                )
            )
        });
    line.trim_end()
        .trim_end_matches('│')
        .trim_start()
        .trim_start_matches('│')
        .trim_end()
        .to_owned()
}

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn key(state: &mut UiState, snapshot: &Snapshot, code: KeyCode) -> InputResult {
    let keys = KeyContext {
        view: &export::context(Palette::Dark, LiveUsage::default()),
        refresh: None,
        at_ms: NOW,
    };
    state.key(press(code), snapshot, &keys)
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

fn select(state: &mut UiState, snapshot: &Snapshot, name: &str) {
    state.selected_id = snapshot
        .agents
        .iter()
        .find(|a| a.name == name)
        .map(|a| a.id.clone());
    assert!(state.selected_id.is_some(), "no session named {name}");
}

/// Lines that are session rows: they start with a state glyph.
fn session_rows(buf: &Buffer) -> Vec<String> {
    let all = lines(buf);
    let last = all.len().saturating_sub(1);
    all.into_iter()
        .enumerate()
        .filter(|(index, _)| *index > 0 && *index < last)
        .map(|(_, line)| line)
        .filter(|line| {
            let rest = line.trim_start_matches([' ', '│', '›']);
            rest.chars()
                .next()
                .is_some_and(|c| SPINNER.iter().any(|s| s.starts_with(c)) || "◆❯○‖…?".contains(c))
                && !rest.starts_with("◆ Agent Monitor")
        })
        .collect()
}

fn visible_names(buf: &Buffer) -> usize {
    let rows = session_rows(buf);
    let mut found = 0;
    let mut used = vec![false; rows.len()];
    for name in NAMES {
        if let Some(index) = rows
            .iter()
            .enumerate()
            .position(|(i, row)| !used[i] && row.contains(name))
        {
            used[index] = true;
            found += 1;
        }
    }
    found
}

/// Every rounded card has all four corners and unbroken sides, which a
/// rule inside it may join.
fn assert_complete_cards(buf: &Buffer, label: &str) {
    let area = buf.area;
    let sym = |x: u16, y: u16| buf[(x, y)].symbol().to_owned();
    for y in 0..area.height {
        for x in 0..area.width {
            if sym(x, y) != "╭" {
                continue;
            }
            let right = (x + 1..area.width)
                .find(|&rx| sym(rx, y) == "╮")
                .unwrap_or_else(|| panic!("{label}: ╭ at {x},{y} has no ╮\n{}", text(buf)));
            let bottom = (y + 1..area.height)
                .find(|&by| sym(x, by) == "╰")
                .unwrap_or_else(|| panic!("{label}: ╭ at {x},{y} has no ╰\n{}", text(buf)));
            assert_eq!(
                sym(right, bottom),
                "╯",
                "{label}: card at {x},{y} lacks ╯\n{}",
                text(buf)
            );
            for by in y + 1..bottom {
                assert!(
                    ["│", "├"].contains(&sym(x, by).as_str()),
                    "{label}: left side broken at {x},{by}\n{}",
                    text(buf)
                );
                assert!(
                    ["│", "┤"].contains(&sym(right, by).as_str()),
                    "{label}: right side broken at {right},{by}\n{}",
                    text(buf)
                );
            }
        }
    }
    for y in 0..area.height {
        for x in 0..area.width {
            if sym(x, y) == "╰" {
                assert!(
                    (0..y).any(|ty| sym(x, ty) == "╭"),
                    "{label}: ╰ at {x},{y} without a top\n{}",
                    text(buf)
                );
            }
        }
    }
}

fn assert_invariants(buf: &Buffer, label: &str, main_view: bool) {
    let area = buf.area;
    let all = lines(buf);
    assert_eq!(all.len(), area.height as usize, "{label}: line count");
    for line in &all {
        assert_eq!(tw(line), area.width as usize, "{label}: line width: {line}");
    }
    if area.width >= 20 && area.height >= 4 {
        // The ◆ goes last of all on narrow bars; the status dot (or the
        // collecting marker) always stays.
        assert!(
            ['◆', '●', '◌'].iter().any(|&c| all[0].contains(c)),
            "{label}: summary\n{}",
            text(buf)
        );
        assert!(
            all[all.len() - 1].contains("q"),
            "{label}: footer\n{}",
            text(buf)
        );
    }
    assert_complete_cards(buf, label);
    if main_view {
        let body = text(buf);
        assert!(!body.contains("UTC"), "{label}: absolute time in main view");
        assert!(!body.contains("/home/"), "{label}: unshortened path");
        assert!(
            !body
                .split(|c: char| !c.is_ascii_digit())
                .any(|digits| digits.len() >= 12),
            "{label}: raw epoch number"
        );
    }
}

fn header(buf: &Buffer) -> String {
    lines(buf)
        .into_iter()
        .find(|line| line.contains("STATE") || line.contains("AGENT"))
        .unwrap_or_default()
}

/// 123 agents, 45 working and 12 waiting: counts the bar must never cut.
fn crowded() -> Snapshot {
    let mut s = overflow_at(NOW, 123);
    for (index, agent) in s.agents.iter_mut().enumerate() {
        agent.activity = match index {
            0..45 => Activity::Working,
            45..57 => Activity::Waiting,
            _ => Activity::Idle,
        };
        agent.last_activity_ms = Some(NOW - 1_000);
    }
    s
}

/// How many event lines a frame shows: a card line that starts with an
/// age and has an event mark.
fn event_lines(frame: &str) -> usize {
    frame
        .lines()
        .filter_map(|l| l.split('│').nth(1))
        .map(str::trim_start)
        .filter(|cell| {
            cell.starts_with(|c: char| c.is_ascii_digit())
                && ["  ▲  ", "  ◆  ", "  ▼  "].iter().any(|m| cell.contains(m))
        })
        .count()
}

fn selected_line(buf: &Buffer) -> Option<String> {
    let area = buf.area;
    (0..area.height).find_map(|y| {
        // Footer keycaps also have a background. Require the selection marker.
        if !(0..area.width).any(|x| buf[(x, y)].symbol() == "›") {
            return None;
        }
        let any = (0..area.width).any(|x| {
            let cell = &buf[(x, y)];
            cell.bg != Color::Reset || cell.modifier.contains(Modifier::REVERSED)
        });
        any.then(|| lines(buf)[y as usize].clone())
    })
}

fn matching_children() -> Snapshot {
    let mut s = overflow_at(NOW, 24);
    for (i, [parent, child]) in s.agents.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        child.parent_id = Some(parent.id.clone());
        child.name = format!("hit-{i:02}");
    }
    s
}

/// The column just after the first occurrence of `needle` in `line`.
fn end_col(line: &str, needle: &str) -> usize {
    let byte = line
        .find(needle)
        .unwrap_or_else(|| panic!("no {needle} in {line}"));
    line[..byte].chars().count() + needle.chars().count()
}

fn kill_state(s: &Snapshot, name: &str) -> UiState {
    let mut state = UiState::new();
    state.graceful = true;
    state.lineage = Arc::new(OnceLock::from(vec![]));
    select(&mut state, s, name);
    state
}

fn event(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> KeyEvent {
    KeyEvent::new_with_kind(code, modifiers, kind)
}

fn send_at(state: &mut UiState, s: &Snapshot, key: KeyEvent, at: Instant) -> InputResult {
    let keys = KeyContext {
        view: &export::context(Palette::Dark, LiveUsage::default()),
        refresh: None,
        at_ms: NOW,
    };
    state.received_key(key, s, &keys, at)
}

fn send(state: &mut UiState, s: &Snapshot, key: KeyEvent) -> InputResult {
    send_at(state, s, key, Instant::now())
}

/// The dialog is one complete card that fits the frame.
fn assert_kill_frame(buf: &Buffer, label: &str) {
    let all = lines(buf);
    assert_eq!(all.len(), buf.area.height as usize, "{label}");
    for line in &all {
        assert_eq!(tw(line), buf.area.width as usize, "{label}: {line}");
    }
    // The footer always names the keys. The dialog may leave them out.
    let footer = all.last().unwrap();
    assert!(
        footer.contains("kill") && footer.contains("cancel"),
        "{label}: {footer}"
    );
    let (top, row) = all
        .iter()
        .enumerate()
        .find(|(_, line)| line.contains("╭ KILL "))
        .unwrap_or_else(|| panic!("{label}: no dialog\n{}", text(buf)));
    let chars: Vec<char> = row.chars().collect();
    let left = row[..row.find("╭ KILL ").unwrap()].chars().count();
    let right = left + chars[left..].iter().position(|&c| c == '╮').unwrap();
    let bottom = (top + 1..all.len())
        .find(|&y| all[y].chars().nth(left) == Some('╰'))
        .unwrap_or_else(|| panic!("{label}: open dialog\n{}", text(buf)));
    let frame = text(buf);
    assert_eq!(
        all[bottom].chars().nth(right),
        Some('╯'),
        "{label}\n{frame}"
    );
    for line in &all[top + 1..bottom] {
        assert_eq!(line.chars().nth(left), Some('│'), "{label}\n{frame}");
        assert_eq!(line.chars().nth(right), Some('│'), "{label}\n{frame}");
    }
    let dialog = all[top..=bottom].join("\n");
    for fact in ["Agent", "Provider", "Project", "PID", "Also ends", "Stop"] {
        assert!(dialog.contains(fact), "{label}: {fact}\n{dialog}");
    }
}

/// What `ttam usage` prints of the accounts at `at`, in UTC.
fn usage_text(s: &Snapshot, at: u64) -> String {
    format_usage_with(&s.account_usage, &s.homes, at, &|_| 0)
}

/// Column and line of the first occurrence of `needle`.
fn find(buf: &Buffer, needle: &str) -> Option<(usize, usize)> {
    lines(buf).iter().enumerate().find_map(|(y, line)| {
        line.find(needle)
            .map(|byte| (line[..byte].chars().count(), y))
    })
}

fn render_layout(
    snapshot: &Snapshot,
    layout: LayoutSettings,
    keys: &[KeyCode],
    w: u16,
    h: u16,
) -> Buffer {
    let mut state = UiState::with_layout(layout);
    for &code in keys {
        key(&mut state, snapshot, code);
    }
    render(snapshot, &mut state, w, h)
}
