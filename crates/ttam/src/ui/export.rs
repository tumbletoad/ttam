//! Render scripted frames through the production renderer.
//!
//! Used by `examples/render_frames.rs` and the golden-frame tests. Every
//! frame here is drawn by the same `draw` function as the live view.

use super::{
    LiveUsage, Versions, ViewContext,
    dashboard::draw,
    detect::apply_theme,
    settings::{SettingsPage, SettingsSource},
    state::{KeyContext, UiState, minimum},
    theme::{Ground, Palette, Role, Theme},
};
use crate::config::LayoutSettings;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    buffer::Buffer,
    layout::{Rect, Size},
    style::{Color, Modifier},
};
use std::{
    sync::{Arc, OnceLock, atomic::AtomicBool},
    time::Duration,
};
use ttam_core::model::Snapshot;

mod collection;
mod dashboard;
mod dialogs;
mod panes;

/// One scripted interaction step before the final frame.
#[derive(Clone, Debug)]
pub enum Step {
    Key(KeyCode),
    /// Select the first session with this display name.
    Select(&'static str),
    /// Draw an intermediate frame at this size (a resize).
    Frame(u16, u16),
}

#[derive(Clone, Debug)]
pub struct Scenario {
    pub name: String,
    pub snapshot: Snapshot,
    pub palette: Palette,
    pub width: u16,
    pub height: u16,
    pub at_ms: u64,
    pub steps: Vec<Step>,
    pub live_usage: LiveUsage,
    /// The configured panes and layout.
    pub layout: LayoutSettings,
    /// A synthetic file. Only the live event loop services save requests.
    pub settings: SettingsSource,
    /// Included in the committed golden frames.
    pub golden: bool,
    /// The collector's read that stands still.
    pub waiting: Option<ttam_core::watch::Stall>,
}

impl Scenario {
    pub fn new(name: impl Into<String>, snapshot: Snapshot, width: u16, height: u16) -> Self {
        Self {
            name: name.into(),
            snapshot,
            palette: Palette::Dark,
            width,
            height,
            at_ms: ttam_core::demo::FROZEN_NOW_MS,
            steps: vec![],
            live_usage: LiveUsage::default(),
            layout: LayoutSettings::default(),
            settings: SettingsSource::default(),
            golden: true,
            waiting: None,
        }
    }
    fn with(mut self, steps: Vec<Step>) -> Self {
        self.steps = steps;
        self
    }
    /// Rendered for review, not committed as a golden frame.
    fn review(mut self) -> Self {
        self.golden = false;
        self
    }
    fn layout(mut self, layout: LayoutSettings) -> Self {
        self.layout = layout;
        self
    }
    fn palette(mut self, palette: Palette) -> Self {
        self.palette = palette;
        self
    }
    fn settings(mut self, settings: SettingsSource) -> Self {
        self.settings = settings;
        self
    }
}

pub(super) fn context(palette: Palette, live_usage: LiveUsage) -> ViewContext {
    ViewContext {
        theme: Theme::new(palette),
        theme_reason: "export",
        interval: Duration::from_secs(1),
        live_usage,
        home: Some("/home/demo".into()),
        utc_offset_s: 0,
        waiting: None,
        versions: Versions {
            app: "0.9.0 · build 0123456789ab".into(),
            core: "0.9.0 · schema_version 9 · query_version 9".into(),
        },
    }
}

pub(super) fn run_steps(
    scenario: &Scenario,
    state: &mut UiState,
    ctx: &mut ViewContext,
    refresh: &AtomicBool,
) {
    // Live input follows a draw. A script may begin with several
    // keys, so give those keys the initial window to page through.
    let size = Size::new(scenario.width, scenario.height);
    if !minimum(size) {
        state.visible.size = Some(size);
    }
    let mut auto = None;
    for step in &scenario.steps {
        match step {
            Step::Key(code) => {
                let keys = KeyContext {
                    view: ctx,
                    refresh: Some(refresh),
                    at_ms: scenario.at_ms,
                };
                let key = KeyEvent::new(*code, KeyModifiers::NONE);
                state.key(key, &scenario.snapshot, &keys);
                if let Some(theme) = state.settings.theme.take() {
                    apply_theme(ctx, &theme, &mut auto);
                }
            }
            // A selection made a while ago: the frame shows no note
            // about DETAILS. Key steps select as a person does.
            Step::Select(name) => {
                state.selected_id = scenario
                    .snapshot
                    .agents
                    .iter()
                    .find(|a| a.name == *name)
                    .map(|a| a.id.clone());
            }
            Step::Frame(w, h) => {
                let area = Rect::new(0, 0, *w, *h);
                let mut buf = Buffer::empty(area);
                draw(
                    &mut buf,
                    area,
                    &scenario.snapshot,
                    state,
                    ctx,
                    scenario.at_ms,
                );
            }
        }
    }
}

/// Render a scenario's final frame.
pub fn render(scenario: &Scenario) -> Buffer {
    let mut ctx = context(scenario.palette, scenario.live_usage);
    ctx.waiting = scenario.waiting.clone();
    let mut state = UiState::with_layout(scenario.layout.clone());
    state.settings = SettingsPage::new(scenario.settings.clone());
    // Frames look the same on every platform: the Unix kill dialog.
    // Synthetic data has no monitor ancestors among its PIDs.
    state.graceful = true;
    state.lineage = Arc::new(OnceLock::from(vec![]));
    let refresh = AtomicBool::new(false);
    run_steps(scenario, &mut state, &mut ctx, &refresh);
    let area = Rect::new(0, 0, scenario.width, scenario.height);
    let mut buf = Buffer::empty(area);
    draw(
        &mut buf,
        area,
        &scenario.snapshot,
        &mut state,
        &ctx,
        scenario.at_ms,
    );
    buf
}

/// `snapshot` as the first pass of a process, or the pass after a rest,
/// sees it: no CPU rate is known yet.
pub(super) fn without_cpu_rates(mut snapshot: Snapshot) -> Snapshot {
    for resource in &mut snapshot.resources {
        resource.cpu_percent = None;
        resource.cpu_history.clear();
    }
    for helper in &mut snapshot.helpers {
        helper.cpu_percent = None;
        helper.cpu_history.clear();
    }
    snapshot
}

pub(super) fn with_small_resources(mut snapshot: Snapshot) -> Snapshot {
    for resource in &mut snapshot.resources {
        // One process used 10 ms of CPU during a 30 s sample.
        let active = resource.owner.pid == 41230;
        let cpu = if active { 100.0 * 10.0 / 30_000.0 } else { 0.0 };
        resource.cpu_percent = Some(cpu);
        resource.cpu_history = vec![0.0, cpu];
        resource.rss_bytes = if active { 512 } else { 0 };
    }
    for helper in &mut snapshot.helpers {
        helper.cpu_percent = Some(0.0);
        helper.cpu_history = vec![0.0, 0.0];
        helper.rss_bytes = 0;
    }
    snapshot
}

pub(super) fn with_fractional_usage(mut demo: Snapshot) -> Snapshot {
    let windows = &mut demo.account_usage[0].windows;
    windows[0].used_percent = 0.01;
    windows[1].used_percent = 99.99;
    windows[2].used_percent = 99.99;
    windows[2].resets_at_ms = None;
    demo
}

/// The standard review set, frozen at [`ttam_core::demo::FROZEN_NOW_MS`].
pub fn scenarios() -> Vec<Scenario> {
    let now = ttam_core::demo::FROZEN_NOW_MS;
    let demo = ttam_core::demo::snapshot_at(now);
    let mut out = Vec::new();
    dashboard::sizes_and_themes(&mut out, &demo);
    dashboard::providers(&mut out, now);
    dashboard::review_sizes(&mut out, &demo);
    dashboard::plan_limits(&mut out, &demo, now);
    // Exercise the regular session columns even on wide screens.
    let columns = out.len();
    dashboard::columns(&mut out, &demo, now);
    for scenario in &mut out[columns..] {
        if scenario.width >= UiState::TIMELINE_WIDTH {
            scenario.steps.insert(0, Step::Key(KeyCode::Char('t')));
        }
    }
    dashboard::spacing_and_panes(&mut out, &demo);
    dashboard::details_and_events(&mut out, &demo);
    dashboard::context(&mut out, &demo);
    panes::end_and_help(&mut out, &demo);
    panes::history(&mut out, &demo, now);
    panes::account_usage(&mut out, &demo, now);
    panes::projects_and_resources(&mut out, &demo);
    panes::paging(&mut out, &demo);
    panes::filters(&mut out, &demo);
    collection::empty_and_waiting(&mut out, &demo, now);
    collection::overflow_and_resize(&mut out, &demo, now);
    dialogs::settings(&mut out, &demo);
    dialogs::confirmation(&mut out, &demo);
    out
}

/// Plain text, one line per row, exactly `width` cells each.
pub fn text(buf: &Buffer) -> String {
    let area = buf.area;
    let mut out = String::new();
    for y in 0..area.height {
        for x in 0..area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

/// One role letter per cell (uppercase when bold), `·` for blank cells,
/// `.` for the terminal default color. A trailing `  ‹bg›` marks a row
/// with a background fill.
pub fn style_map(buf: &Buffer, palette: Palette) -> String {
    let theme = Theme::new(palette);
    let area = buf.area;
    let mut out = String::new();
    for y in 0..area.height {
        let mut any_bg = false;
        for x in 0..area.width {
            let cell = &buf[(x, y)];
            any_bg |= cell.bg != Color::Reset || cell.modifier.contains(Modifier::REVERSED);
            let letter = if cell.symbol().trim().is_empty() {
                '·'
            } else if cell.fg == Color::Reset {
                '.'
            } else {
                theme.role_of(cell.fg).map_or('?', Role::letter)
            };
            if cell.modifier.contains(Modifier::BOLD) {
                out.extend(letter.to_uppercase());
            } else {
                out.push(letter);
            }
        }
        if any_bg {
            out.push_str("  ‹bg›");
        }
        out.push('\n');
    }
    out
}

/// Share of non-blank cells drawn in accent (non-grey) colors.
pub fn accent_share(buf: &Buffer, palette: Palette) -> f64 {
    let theme = Theme::new(palette);
    let mut total = 0usize;
    let mut accent = 0usize;
    for cell in buf.content() {
        if cell.symbol().trim().is_empty() {
            continue;
        }
        total += 1;
        if theme.role_of(cell.fg).is_some_and(Role::is_accent) {
            accent += 1;
        }
    }
    if total == 0 {
        0.0
    } else {
        accent as f64 / total as f64
    }
}

pub(super) fn ansi_hex(color: Color, dark: bool) -> Option<&'static str> {
    Some(match (color, dark) {
        (Color::Green, true) => "#98c379",
        (Color::Green, false) => "#3a7d36",
        (Color::Yellow, true) => "#e5c07b",
        (Color::Yellow, false) => "#865d00",
        (Color::Red, true) => "#e06c75",
        (Color::Red, false) => "#c8323f",
        (Color::Blue, true) => "#61afef",
        (Color::Blue, false) => "#2f6bc0",
        (Color::Magenta, true) => "#c678dd",
        (Color::Magenta, false) => "#9d2c9e",
        (Color::Cyan, true) => "#56b6c2",
        (Color::Cyan, false) => "#00718f",
        (Color::DarkGray, true) => "#6b6f76",
        (Color::DarkGray, false) => "#8a8a8a",
        // The 256-colour cube is fixed.
        (Color::Indexed(129), _) => "#af00ff",
        _ => return None,
    })
}

/// Symbols outside ASCII, box drawing and block elements may come from a
/// fallback font with another advance width.
fn needs_cell_box(symbol: &str) -> bool {
    symbol.chars().any(|c| {
        !(c.is_ascii() || ('\u{2500}'..='\u{259f}').contains(&c) || matches!(c, '·' | '…'))
    })
}

/// Self-contained HTML with exact cell colors, for screenshots.
pub fn html(buf: &Buffer, palette: Palette, title: &str) -> String {
    use std::fmt::Write as _;
    let theme = Theme::new(palette);
    let bg = format!("#{:06x}", theme.ground_hex(Ground::Page));
    let fg = format!("#{:06x}", theme.hex(Role::Text));
    let dark = palette != Palette::Light;
    let color = |c: Color| -> Option<String> {
        match c {
            Color::Rgb(r, g, b) => Some(format!("#{r:02x}{g:02x}{b:02x}")),
            Color::Reset => None,
            other => ansi_hex(other, dark).map(str::to_owned),
        }
    };
    let mut out = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title><style>html,body{{margin:0;background:{bg};}}pre{{margin:0;padding:12px;font-family:'Fira Code','Cascadia Mono',Consolas,monospace;font-size:14px;line-height:17px;color:{fg};background:{bg};font-variant-ligatures:none;}}i{{display:inline-block;width:1ch;font-style:normal;text-align:center;vertical-align:top}}</style></head><body><pre>"
    );
    let area = buf.area;
    for y in 0..area.height {
        let mut run_style = String::new();
        let mut run = String::new();
        let flush = |out: &mut String, style: &str, run: &str| {
            if run.is_empty() {
                return;
            }
            let escaped = run
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            if style.is_empty() {
                out.push_str(&escaped);
            } else {
                let _ = write!(out, "<span style=\"{style}\">{escaped}</span>");
            }
        };
        for x in 0..area.width {
            let cell = &buf[(x, y)];
            let mut fg_color = color(cell.fg);
            let mut bg_color = color(cell.bg);
            if cell.modifier.contains(Modifier::REVERSED) {
                let f = fg_color.take().unwrap_or_else(|| fg.to_owned());
                let b = bg_color.take().unwrap_or_else(|| bg.to_owned());
                fg_color = Some(b);
                bg_color = Some(f);
            }
            let mut style = String::new();
            if let Some(c) = fg_color {
                let _ = write!(style, "color:{c};");
            }
            if let Some(c) = bg_color {
                let _ = write!(style, "background:{c};");
            }
            if cell.modifier.contains(Modifier::BOLD) {
                style.push_str("font-weight:bold;");
            }
            if cell.modifier.contains(Modifier::ITALIC) {
                style.push_str("font-style:italic;");
            }
            if cell.modifier.contains(Modifier::DIM) {
                style.push_str("opacity:.62;");
            }
            let symbol = cell.symbol();
            if needs_cell_box(symbol) {
                // A terminal keeps its grid even when a glyph comes from a
                // fallback font; pin such glyphs to exactly one cell.
                flush(&mut out, &run_style, &run);
                run.clear();
                let escaped = symbol.replace('&', "&amp;").replace('<', "&lt;");
                let _ = write!(out, "<i style=\"{style}\">{escaped}</i>");
                run_style = style;
                continue;
            }
            if style != run_style {
                flush(&mut out, &run_style, &run);
                run.clear();
                run_style = style;
            }
            run.push_str(symbol);
        }
        flush(&mut out, &run_style, &run);
        out.push('\n');
    }
    out.push_str("</pre></body></html>\n");
    out
}
