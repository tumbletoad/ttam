//! TTAM's passive terminal view.
//!
//! The collector worker owns all provider I/O. This module only formats a
//! [`Snapshot`]. The interactive loop, the review exports in [`export`] and the
//! golden-frame tests all draw through the same `draw` function.

use crate::config::{LayoutSettings, Pane, Panes};
use anyhow::{Context as _, Result};
use crossterm::{
    cursor::{Hide, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{
        ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    },
};
use ratatui::{
    Terminal,
    backend::{Backend, CrosstermBackend},
    buffer::{Buffer, Cell, CellWidth},
    layout::{Rect, Size},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Widget},
};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    io::{self, IsTerminal, Write},
    panic::{self, AssertUnwindSafe, PanicHookInfo},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};
use ttam_core::collector::LatestSnapshot;
use ttam_core::model::{
    AccountUsage, Activity, Agent, Diagnostic, EventKind, Liveness, PerProvider, Period,
    ProcessKey, Provider, ResourceUsage, Severity, Snapshot, Unusable, UsageWindow, WindowKind,
    now_ms, same_scope,
};
use ttam_core::platform::Stop;
use unicode_segmentation::UnicodeSegmentation;

mod blocks;
mod cards;
mod columns;
mod dashboard;
mod details;
mod detect;
pub mod export;
mod footer;
mod help;
mod kill;
mod panels;
mod pauses;
mod plain;
mod plan;
mod project;
mod projects;
mod resources;
mod session;
mod settings;
mod state;
mod summary;
mod table;
mod terminal;
#[cfg(test)]
mod tests;
mod text;
mod theme;
mod timeline;
#[cfg(windows)]
mod title;
mod tree;
mod view;
#[cfg(test)]
mod web_cells;
use cards::{
    coverage_detail_lines, coverage_label, coverage_title, draw_coverage_card, draw_events_card,
    draw_helpers_card, event_lines, event_segs, interval_text, sorted_events,
};
#[cfg(test)]
use columns::COLUMN_ORDER;
use columns::{Col, ColumnPlan, CtxMode, StateMode, ctx_width, plan_columns};
use dashboard::{
    bottom_note, card_block, card_inner, card_title, compact_layout, draw, key_note, noted,
    panel_body,
};
use detect::{Detected, apply_theme, detect_palette, local_offset_seconds};
use footer::draw_footer;
pub(crate) use help::Legend;
use help::draw_help;
use kill::{draw_kill, kill_layout};
use panels::{
    ScrollTitle, draw_panel, draw_scroll_panel, panel_area, panel_rects, panel_table_width,
    scroll_area,
};
pub use plain::format_once;
use plain::{lasted, state_text};
pub use plan::format_usage;
use plan::{Form, GroupUsage, accounts, source_name, usage_detail_lines};
use session::{
    DetailsCard, LABEL_W, Section, detail_sections, field, header_rows, panel_split, wrapped_field,
};
use settings::SettingsPage;
pub use settings::SettingsSource;
use state::{
    Exposure, InputResult, KeyContext, KillDialog, Panel, PanelScroll, Scroll, UiState, minimum,
    page_step, pane_title,
};
use summary::{bar_margin, draw_summary, short_status};
use table::{
    Window, agent_name_text, cpu_role, draw_table, empty_track, meter, meter_in, model_text,
    scroll_note, severity, table_tokens,
};
#[cfg(any(windows, test))]
use terminal::title_text;
use terminal::{Input, TerminalGuard, snapshot_version};
pub(crate) use text::age;
use text::{
    AGE_MIN, Align, ContextForm, Seg, Spinner, age_cells, bytes, clean, clock, context_counts,
    context_details, context_share, cpu_text, cut_middle, cut_path, draw_whole, fit, group_title,
    grouped_digits, no_sessions, out_tokens, percent, plural, project_of, put, put_line,
    scaled_sparkline, seg, short_effort, short_model, short_path, sparkline, spinner,
    spinner_phase, state_age, surface_label, surface_text, take_width, take_width_end, tokens,
    tool_label, total_cpu, truncate, turn, tw, whole_percent, width_of, wrap, wrap_words,
};
pub use theme::Palette;
pub(crate) use theme::web_theme_css;
use theme::{Ground, Role, Theme};
use tree::{AgentRow, tree_prefix};
use view::{GroupRow, Host, Owned, Row, Shown, View, matches_filter, matching_agent};

const FRAME_TIME: Duration = Duration::from_millis(100);
/// The product's name, in plain output and the help title.
const PRODUCT_NAME: &str = "TTAM";
/// The live view's own name, in its top bar.
const APP_TITLE: &str = "Agent Monitor";
/// A reported subagent silent this long displays as quiet, and the last
/// activity of a verified working one stands out. Display only.
pub(crate) const QUIET_AFTER_MS: u64 = 15 * 60 * 1000;
const EVENTS_DEFAULT: usize = 5;
const EVENTS_MAX: usize = 30;
const HELPERS_MAX: usize = 8;
const COVERAGE_MAX: usize = 6;
const GAP: usize = 2;
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPARK: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

pub struct UiOptions {
    pub interval: Duration,
    pub plain: bool,
    pub layout: LayoutSettings,
    pub theme: String,
    /// Ring the terminal's bell when a session starts to wait.
    pub bell: bool,
    pub live_usage: LiveUsage,
    pub refresh_usage: Arc<AtomicBool>,
    /// Whether the last frame drew account usage. While it did not, the
    /// collector starts no query that is due: nobody could see the answer.
    pub usage_drawn: Arc<AtomicBool>,
    /// The configuration file, for the settings page.
    pub settings: SettingsSource,
    /// Synthetic data: the kill dialog opens, and confirming does nothing.
    pub demo: bool,
    /// What the collector reads now.
    pub watch: Arc<ttam_core::watch::Watch>,
}

/// Whose account usage the collector queries live.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LiveUsage {
    /// The master switch: `[usage] live`, `--live-usage` and `--no-live-usage`.
    pub on: bool,
    /// What keeps each provider from being asked while `on`, if anything.
    pub off: PerProvider<Option<Off>>,
    /// TTAM's own requests are off for every provider: `--no-usage-requests`
    /// or `[usage] requests = false`.
    pub no_requests: bool,
    /// Provider programs are off for every provider: `--no-usage-programs` or
    /// `[usage] programs = false`.
    pub no_programs: bool,
    /// The demo, which has no account to ask, whatever is turned on.
    pub demo: bool,
}

/// What keeps a provider from being asked for its usage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Off {
    /// `usage = false` in its table.
    Usage,
    /// Every kind of route that asks it is off.
    Routes,
}

impl LiveUsage {
    pub fn of(config: &crate::config::Config, demo: bool) -> Self {
        let settings = &config.settings;
        Self {
            on: settings.live_usage == Some(true),
            off: PerProvider::from_fn(|p| {
                let query = &settings.queries[p];
                if !query.enabled {
                    Some(Off::Usage)
                } else if !query.asks(p) {
                    Some(Off::Routes)
                } else {
                    None
                }
            }),
            no_requests: !settings.requests,
            no_programs: !settings.programs,
            demo,
        }
    }

    fn queried(self, provider: Provider) -> bool {
        self.on && self.off[provider].is_none()
    }

    fn any(self) -> bool {
        Provider::ALL.into_iter().any(|p| self.queried(p))
    }

    /// The providers with `usage = false` in their table, and those words
    /// with `preposition` before the tables and `conjunction` between them:
    /// `usage = false in [claude] and [codex]`.
    fn usage_off(self, preposition: &str, conjunction: &str) -> Option<(Vec<Provider>, String)> {
        let off: Vec<Provider> = Provider::ALL
            .into_iter()
            .filter(|&p| self.off[p] == Some(Off::Usage))
            .collect();
        let names: Vec<String> = off.iter().map(|p| format!("[{}]", p.id())).collect();
        let tables = ttam_core::providers::sentence(&names, conjunction);
        (!off.is_empty()).then(|| (off, format!("usage = false {preposition} {tables}")))
    }

    /// The providers that no kind of route left on asks.
    fn routes_off(self) -> impl Iterator<Item = Provider> {
        Provider::ALL
            .into_iter()
            .filter(move |&p| self.off[p] == Some(Off::Routes))
    }

    /// The switch that turns off each kind of route that asks `provider`,
    /// with `preposition` before its table: the one for every provider, or
    /// the one in its own table.
    fn switches(self, provider: Provider, preposition: &str) -> Vec<String> {
        let alone = |requests, programs| {
            ttam_core::settings::LiveQuery {
                requests,
                programs,
                ..Default::default()
            }
            .asks(provider)
        };
        let kind = |key: &str, everywhere: bool| match everywhere {
            true => format!("--no-usage-{key} or [usage] {key} = false"),
            false => format!("{key} = false {preposition} [{}]", provider.id()),
        };
        let mut switches = Vec::new();
        if alone(true, false) {
            switches.push(kind("requests", self.no_requests));
        }
        if alone(false, true) {
            switches.push(kind("programs", self.no_programs));
        }
        switches
    }

    /// How to turn queries on while none runs, or that the demo never asks.
    fn off_hint(self) -> String {
        if self.demo {
            return "the demo has no account to ask".into();
        }
        let master = "remove --no-live-usage or [usage] live = false";
        let removed = |conjunction| {
            let mut removed: Vec<String> = self
                .usage_off("from", conjunction)
                .map(|(_, words)| words)
                .into_iter()
                .collect();
            for provider in self.routes_off() {
                for switch in self.switches(provider, "from") {
                    if !removed.contains(&switch) {
                        removed.push(switch);
                    }
                }
            }
            removed.join(", and ")
        };
        let every = Provider::ALL.into_iter().all(|p| self.off[p].is_some());
        match (self.on, every) {
            (false, false) => master.into(),
            (false, true) => format!("{master}, and {}", removed("or")),
            (true, _) => format!("remove {}", removed("and")),
        }
    }

    /// Whether live usage is on, whose account it asks for in the view's
    /// words `asks`, and what turns off the rest.
    fn said(self, asks: &str) -> String {
        if !self.any() {
            return format!("off: {}", self.off_hint());
        }
        let queried: Vec<&str> = Provider::ALL
            .into_iter()
            .filter(|&p| self.queried(p))
            .map(Provider::label)
            .collect();
        format!(
            "on: {asks}private {} account queries (no model calls){}",
            ttam_core::providers::sentence(&queried, "and"),
            self.off_note()
        )
    }

    /// [`Self::said`] of a view that asks on its own.
    pub(crate) fn page_text(self) -> String {
        self.said("")
    }

    /// The providers not asked while another is, and what keeps each from
    /// it: `; Codex is off: usage = false in [codex]`.
    fn off_note(self) -> String {
        if !self.any() {
            return String::new();
        }
        let mut reasons: Vec<(Vec<Provider>, String)> =
            self.usage_off("in", "and").into_iter().collect();
        for provider in self.routes_off() {
            let why = self.switches(provider, "in").join(" and ");
            match reasons.iter_mut().find(|(_, words)| *words == why) {
                Some((off, _)) => off.push(provider),
                None => reasons.push((vec![provider], why)),
            }
        }
        reasons
            .into_iter()
            .map(|(off, why)| {
                let names: Vec<&str> = off.iter().map(|p| p.label()).collect();
                format!(
                    "; {} {} off: {why}",
                    ttam_core::providers::sentence(&names, "and"),
                    if off.len() == 1 { "is" } else { "are" },
                )
            })
            .collect()
    }
}

/// Run until `q`, Ctrl-C, or the caller's stop flag. Never launch a terminal.
pub fn run(shared: Arc<LatestSnapshot>, stop: Arc<AtomicBool>, options: UiOptions) -> Result<()> {
    let _stop_on_exit = StopOnExit(stop.clone());
    if options.plain || !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        return run_plain(&shared, &stop, options.interval, &options.watch);
    }

    let guard = TerminalGuard::enter()?;
    // Catch inside the guard's lifetime so its previous panic hook can be restored
    // outside an unwind, including when this library's caller catches our panic.
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
        // Raw mode is on, so a bounded background query cannot echo.
        let detected = detect_palette(&options.theme, true);
        let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        let result = event_loop(&mut terminal, &shared, &stop, &options, detected);
        // Once the terminal is gone this fails, and ratatui's drop reports
        // that with eprintln!, which panics when standard error is that
        // terminal. Forgetting it leaks its buffers once; the guard shows the
        // cursor of a terminal that is still there.
        if terminal.show_cursor().is_err() {
            std::mem::forget(terminal);
        }
        result
    }));
    drop(guard);
    match outcome {
        Ok(result) => result,
        Err(payload) => panic::resume_unwind(payload),
    }
}

struct StopOnExit(Arc<AtomicBool>);
impl Drop for StopOnExit {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn run_plain(
    shared: &LatestSnapshot,
    stop: &AtomicBool,
    interval: Duration,
    watch: &ttam_core::watch::Watch,
) -> Result<()> {
    let mut previous = None;
    let mut stale_reported = false;
    let mut waiting_reported: Option<ttam_core::watch::Stall> = None;
    while !stop.load(Ordering::Acquire) {
        let current = shared.current()?;
        let version = snapshot_version(&current);
        if previous != Some(version) {
            let mut out = io::stdout().lock();
            if previous.is_some() {
                writeln!(out)?;
            }
            write!(out, "{}", format_once(&current))?;
            out.flush()?;
            previous = Some(version);
            stale_reported = false;
        }
        if !stale_reported && is_stale(&current, now_ms(), interval) {
            writeln!(io::stdout().lock(), "STALE · collector snapshot is delayed")?;
            stale_reported = true;
        }
        if let Some(stall) = watch.still(ttam_core::watch::STILL)
            && !waiting_reported
                .as_ref()
                .is_some_and(|said| said.same(&stall))
        {
            writeln!(io::stdout().lock(), "{}", waiting(&stall, now_ms()))?;
            waiting_reported = Some(stall);
        }
        std::thread::sleep(FRAME_TIME);
    }
    Ok(())
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    shared: &LatestSnapshot,
    stop: &AtomicBool,
    options: &UiOptions,
    detected: Detected,
) -> Result<()> {
    let mut ctx = ViewContext {
        theme: Theme::new(detected.palette),
        theme_reason: detected.reason,
        interval: options.interval,
        live_usage: options.live_usage,
        home: ttam_core::settings::user_home()
            .ok()
            .map(|path| path.to_string_lossy().into_owned()),
        utc_offset_s: local_offset_seconds(now_ms()),
        waiting: None,
        versions: Versions::running(),
    };
    let mut state = UiState::with_layout(options.layout.clone());
    state.settings = SettingsPage::new(options.settings.clone());
    state.demo = options.demo;
    state.bell = options.bell;
    state.lineage = monitor_lineage(options.demo, crate::confirm::spawn);
    // Confirmed kills run on their own thread and report here.
    let (kill_done, kill_results) = std::sync::mpsc::channel::<(String, bool)>();
    // The start's automatic detection, reused when the settings page picks
    // auto again.
    let mut auto = (options.theme == "auto").then_some(detected);
    let mut current = shared.current()?;
    state.ring(&current, &mut io::stdout())?;
    state.reconcile(&current, now_ms());
    let mut dirty = true;
    let mut last_frame = Instant::now()
        .checked_sub(FRAME_TIME)
        .unwrap_or_else(Instant::now);
    let mut last_turn = last_frame;
    let mut last_read = last_frame;
    let mut last_second = 0;
    let mut last_offset = now_ms();
    let mut input = Input::start()?;
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        // A confirmation can arrive between frames. Use the latest published
        // pass for it even if the next screen refresh is not due.
        if state.kill_request.is_some() || now.duration_since(last_read) >= FRAME_TIME {
            let fresh = shared.current()?;
            if snapshot_version(&fresh) != snapshot_version(&current) {
                state.ring(&fresh, &mut io::stdout())?;
                current = fresh;
                state.reconcile(&current, now_ms());
                dirty = true;
            }
            last_read = now;
        }
        let waiting = options.watch.still(ttam_core::watch::STILL);
        let changed = match (&waiting, &ctx.waiting) {
            (Some(now), Some(shown)) => !now.same(shown),
            (now, shown) => now.is_some() != shown.is_some(),
        };
        if changed {
            ctx.waiting = waiting;
            dirty = true;
        }
        if let Ok(result) = kill_results.try_recv() {
            state.kill_finished(result, now_ms());
            dirty = true;
        }
        if state.start_kill_request(
            &current,
            crate::confirm::spawn,
            ttam_core::kill::execute,
            &kill_done,
            now_ms(),
        ) {
            dirty = true;
        }
        let wall = now_ms();
        if wall / 1000 != last_second {
            // Clock, ages, countdowns and the stale counter move each second.
            last_second = wall / 1000;
            dirty = true;
            #[cfg(windows)]
            title::show(title_text(&current, wall, options.interval));
        }
        if wall.saturating_sub(last_offset) >= 60_000 {
            ctx.utc_offset_s = local_offset_seconds(wall);
            last_offset = wall;
        }
        if dirty && last_frame.elapsed() >= FRAME_TIME {
            draw_whole(terminal, &current, &mut state, &ctx, wall)?;
            options
                .usage_drawn
                .store(state.usage_drawn, Ordering::Release);
            dirty = false;
            last_frame = Instant::now();
            last_turn = last_frame;
        } else if last_turn.elapsed() >= FRAME_TIME {
            turn(terminal.backend_mut(), &mut state.spinners, wall)?;
            last_turn = Instant::now();
        }
        let last = if dirty { last_frame } else { last_turn };
        let timeout = FRAME_TIME.saturating_sub(last.elapsed());
        if let Some(event) = input.next(timeout)? {
            let keys = KeyContext {
                view: &ctx,
                refresh: Some(&options.refresh_usage),
                at_ms: now_ms(),
            };
            match state.terminal_event(terminal, event, &current, &keys)? {
                InputResult::Quit => return Ok(()),
                InputResult::Changed => dirty = true,
                InputResult::Ignored => {}
            }
        }
        // A failed save can reopen an editor. Finish handling the key
        // intended for the old page before replacing it.
        match state.poll_save(now_ms()) {
            InputResult::Quit => return Ok(()),
            InputResult::Changed => dirty = true,
            InputResult::Ignored => {}
        }
        state.settings.start_save(crate::confirm::spawn);
        if let Some(theme) = state.settings.theme.take() {
            apply_theme(&mut ctx, &theme, &mut auto);
        }
    }
    Ok(())
}

/// This monitor's ancestors, which `x` never offers to end: none in the
/// demo, and otherwise read best effort off the UI thread.
fn monitor_lineage(demo: bool, spawn: crate::confirm::Spawn) -> Arc<OnceLock<Vec<u32>>> {
    if demo {
        Arc::new(OnceLock::from(Vec::new()))
    } else {
        crate::confirm::read_lineage(spawn, ttam_core::platform::monitor_lineage)
    }
}

/// Start a confirmed kill on a thread of its own, since the platform waits
/// for the exit, with `done` told its brief and whether the process
/// stopped. A kill whose thread cannot start ends nothing, and the error
/// says so. A kill whose thread panics tells `done` that its outcome is
/// not known, so the view does not wait for it for the rest of the run.
fn start_kill(
    spawn: crate::confirm::Spawn,
    act: fn(&ttam_core::kill::Target, Stop) -> ttam_core::platform::TerminateReport,
    dialog: KillDialog,
    done: std::sync::mpsc::Sender<(String, bool)>,
) -> std::result::Result<(), String> {
    struct Told(Option<std::sync::mpsc::Sender<(String, bool)>>);
    impl Drop for Told {
        fn drop(&mut self) {
            if let Some(done) = self.0.take() {
                let _ = done.send((crate::confirm::OUTCOME_UNKNOWN.into(), false));
            }
        }
    }
    spawn(
        "ttam-kill",
        Box::new(move || {
            let mut told = Told(Some(done));
            let report = act(&dialog.target, dialog.stop);
            let (_, ok) = crate::confirm::outcome_text(&dialog.target, dialog.stop, &report);
            let brief = crate::confirm::outcome_brief(&dialog.target, dialog.stop, &report);
            if let Some(done) = told.0.take() {
                let _ = done.send((brief, ok));
            }
        }),
    )
    .map_err(|_| crate::confirm::NOT_STARTED.to_owned())
}

fn is_stale(snapshot: &Snapshot, at_ms: u64, interval: Duration) -> bool {
    snapshot.generation > 0 && at_ms.saturating_sub(snapshot.captured_at_ms) > stale_after(interval)
}

/// What the pass waits for at `at_ms`, as the view says it.
fn waiting(stall: &ttam_core::watch::Stall, at_ms: u64) -> String {
    clean(&stall.waiting(at_ms))
}

pub(crate) fn stale_after(interval: Duration) -> u64 {
    Duration::from_secs(3)
        .max(interval.saturating_mul(3))
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

struct ViewContext {
    theme: Theme,
    theme_reason: &'static str,
    interval: Duration,
    live_usage: LiveUsage,
    home: Option<String>,
    utc_offset_s: i32,
    /// The collector's read that stands still.
    waiting: Option<ttam_core::watch::Stall>,
    versions: Versions,
}

/// What HELP names as running, so a frame can fix it.
struct Versions {
    /// The app's version and the commit it was built from.
    app: String,
    /// TTAM Core's version and its contract versions, named as its hello
    /// names them.
    core: String,
}

impl Versions {
    fn running() -> Self {
        use ttam_core::machine::lines::{BUILD, QUERY_VERSION, VERSION};
        let app = env!("CARGO_PKG_VERSION");
        Self {
            app: match BUILD {
                Some(build) => format!("{app} · build {build}"),
                None => app.to_owned(),
            },
            core: format!(
                "{VERSION} · schema_version {} · query_version {QUERY_VERSION}",
                ttam_core::wire::SCHEMA_VERSION
            ),
        }
    }
}
