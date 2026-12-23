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
mod columns;
mod details;
mod pauses;
mod plan;
mod project;
mod resources;
mod settings;
mod timeline;
#[cfg(windows)]
mod title;
mod tree;
#[cfg(test)]
mod web_cells;
#[cfg(test)]
use columns::COLUMN_ORDER;
use columns::{Col, ColumnPlan, CtxMode, StateMode, ctx_width, plan_columns};
pub use plan::format_usage;
use plan::{Form, GroupUsage, accounts, source_name, usage_detail_lines};
use settings::SettingsPage;
pub use settings::SettingsSource;
use tree::{AgentRow, tree_prefix};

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

// ---------------------------------------------------------------------------
// Terminal lifecycle
// ---------------------------------------------------------------------------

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

type PanicHook = Box<dyn Fn(&PanicHookInfo<'_>) + Send + Sync + 'static>;

struct TerminalGuard {
    raw: bool,
    alternate: bool,
    /// Dropped after the terminal is given back, so the messages it kept
    /// reach the normal screen.
    panics: Option<PanicGuard>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        let mut guard = Self {
            raw: false,
            alternate: false,
            panics: None,
        };
        enable_raw_mode().context("could not enable terminal raw mode")?;
        guard.raw = true;
        // Mark first: an I/O error may occur after only part of this command.
        guard.alternate = true;
        // Cleared here rather than by ratatui's clear, which asks the
        // terminal for the cursor position and waits for the answer.
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            crossterm::terminal::Clear(ClearType::All),
            Hide
        )
        .context("could not enter terminal screen")?;
        guard.panics = Some(PanicGuard::install(restore_terminal));
        Ok(guard)
    }
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    #[cfg(windows)]
    title::give_back();
    let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.raw {
            let _ = disable_raw_mode();
        }
        #[cfg(windows)]
        title::give_back();
        if self.alternate {
            let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
        }
    }
}

/// Panic messages of other threads kept while the view owns the terminal.
const KEPT_PANICS: usize = 8;

/// The panic hook while the live view owns the terminal. A panic of the
/// thread that installed it, which draws the view, gives the terminal back
/// before the earlier hook reports it. A panic of any other thread, a
/// worker's, leaves the terminal to the view, which goes on drawing: its
/// message is kept and printed once the guard goes, after the terminal is
/// given back, since a message written over the view would stay on screen
/// among its cells.
struct PanicGuard {
    previous: Option<Arc<PanicHook>>,
    kept: Arc<Mutex<KeptPanics>>,
}

#[derive(Default)]
struct KeptPanics {
    messages: Vec<String>,
    /// Panics beyond [`KEPT_PANICS`], whose messages are not kept.
    omitted: usize,
}

impl KeptPanics {
    fn keep(&mut self, message: String) {
        if self.messages.len() < KEPT_PANICS {
            self.messages.push(message);
        } else {
            self.omitted += 1;
        }
    }

    /// What is printed once the terminal is given back.
    fn lines(self) -> Vec<String> {
        let mut lines = self.messages;
        if self.omitted > 0 {
            lines.push(format!(
                "{} more panic messages of other threads were not kept",
                self.omitted
            ));
        }
        lines
    }
}

impl PanicGuard {
    fn install(restore: fn()) -> Self {
        let owner = std::thread::current().id();
        let previous = Arc::new(panic::take_hook());
        let chained = previous.clone();
        let kept = Arc::new(Mutex::new(KeptPanics::default()));
        let keep = kept.clone();
        panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            if thread.id() == owner {
                restore();
                chained(info);
                return;
            }
            let mut message = format!("thread '{}' {info}", thread.name().unwrap_or("<unnamed>"));
            let backtrace = std::backtrace::Backtrace::capture();
            if backtrace.status() == std::backtrace::BacktraceStatus::Captured {
                message.push_str(&format!("\nstack backtrace:\n{backtrace}"));
            }
            let mut kept = keep.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            kept.keep(message);
        }));
        Self {
            previous: Some(previous),
            kept,
        }
    }

    fn take_kept(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .kept
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
        .lines()
    }
}

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            // run() catches the event-loop unwind before dropping this guard.
            if !std::thread::panicking() {
                drop(panic::take_hook());
                match Arc::try_unwrap(previous) {
                    Ok(hook) => panic::set_hook(hook),
                    Err(hook) => panic::set_hook(Box::new(move |info| hook(info))),
                }
            }
        }
        let mut stderr = io::stderr().lock();
        for message in self.take_kept() {
            let _ = writeln!(stderr, "{message}");
        }
    }
}

fn snapshot_version(snapshot: &Snapshot) -> (u64, u64) {
    (snapshot.generation, snapshot.captured_at_ms)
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

/// Terminal input, read on a thread of its own. Once the terminal is gone,
/// crossterm's read (0.29.0) sees end of file and reads again for ever, so
/// the view never waits inside it: it ends on the stop flag or on a draw that
/// fails, and the process takes the spinning thread with it. A blocked read
/// keeps crossterm's reader, so nothing on the view's thread asks the
/// terminal a question through crossterm; the background query reads
/// standard input itself, bounded, before this starts.
struct Input {
    ask: Sender<()>,
    events: Receiver<io::Result<(Event, Instant)>>,
    asked: bool,
}

impl Input {
    fn start() -> Result<Self> {
        let (ask, asks) = mpsc::channel();
        let (send, events) = mpsc::channel();
        std::thread::Builder::new()
            .name("ttam-input".into())
            .spawn(move || {
                // One read per request: after the key that ends the view
                // nothing reads, and what the user types next reaches the
                // shell.
                for () in asks {
                    // A key already waiting in the channel must not age into
                    // a confirmation while a frame is being written.
                    let event = event::read().map(|event| (event, Instant::now()));
                    let failed = event.is_err();
                    if send.send(event).is_err() || failed {
                        break;
                    }
                }
            })
            .context("could not start reading terminal input")?;
        Ok(Self {
            ask,
            events,
            asked: false,
        })
    }

    /// The next event within `timeout`, if one came.
    fn next(&mut self, timeout: Duration) -> Result<Option<(Event, Instant)>> {
        let stopped = || anyhow::anyhow!("terminal input stopped");
        if !self.asked {
            self.ask.send(()).map_err(|_| stopped())?;
            self.asked = true;
        }
        match self.events.recv_timeout(timeout) {
            Ok(event) => {
                self.asked = false;
                Ok(Some(event?))
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(stopped()),
        }
    }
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

/// The terminal's title: how many sessions wait for you and work, as the top
/// bar counts them, before the name, which a narrow tab cuts. Counts from a
/// stale snapshot say so first.
#[cfg(any(windows, test))]
fn title_text(snapshot: &Snapshot, at_ms: u64, interval: Duration) -> String {
    let mut text = String::new();
    if is_stale(snapshot, at_ms, interval) {
        text += "stale · ";
    }
    for state in [Shown::Waiting, Shown::Working] {
        let of_state = |agent: &&Agent| Shown::of(agent, at_ms) == state;
        let count = snapshot.agents.iter().filter(of_state).count();
        if count > 0 {
            text += &format!("{count} {} · ", state.label());
        }
    }
    text + "TTAM"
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

// ---------------------------------------------------------------------------
// Palette, theme detection and local time
// ---------------------------------------------------------------------------

/// The color palette, chosen once at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Palette {
    /// Truecolor roles for a dark background.
    Dark,
    /// The same roles, darkened for a light background.
    Light,
    /// The terminal's own 16 colors, and one fixed color of its 256 where a
    /// provider needs a hue they lack.
    Ansi,
    /// `NO_COLOR`: bold, dim, italic and reverse only.
    Mono,
}

impl Palette {
    pub fn name(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::Ansi => "ansi",
            Self::Mono => "no color",
        }
    }
}

/// Text roles. Greys run from `Bright` to `Rule`. The rest carry meaning
/// (state, severity, provider) or mark a kind of value (model, output, CPU).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    /// Names, counts, the clock.
    Bright,
    /// Values: tokens, CPU %, event labels.
    Text,
    /// Projects and memory.
    Soft,
    /// Secondary values: ages, uptime, plan tiers, key labels.
    Subtle,
    /// Labels and headings.
    Dim,
    /// PIDs and footer status.
    Faint,
    /// Placeholders and unknown values.
    Shade,
    /// Empty meter cells, card borders, tree connectors.
    Track,
    /// Header rules.
    Rule,
    /// Models, the shell state, the brand mark.
    Accent,
    /// Working, healthy meters, output deltas.
    Green,
    /// Waiting, meters from 60%.
    Yellow,
    /// Errors, stale data, meters from 90%.
    Red,
    /// Suspended, the running tool.
    Purple,
    /// Quiet subagents.
    Orange,
    /// The provider's own hue, from its spec.
    Provider(Provider),
}

/// Every role, providers last, so a provider hue that matches a semantic
/// colour reads as the semantic role.
fn roles() -> impl Iterator<Item = Role> {
    SEMANTIC_ROLES
        .into_iter()
        .chain(Provider::ALL.map(Role::Provider))
}

const SEMANTIC_ROLES: [Role; 15] = [
    Role::Bright,
    Role::Text,
    Role::Soft,
    Role::Subtle,
    Role::Dim,
    Role::Faint,
    Role::Shade,
    Role::Track,
    Role::Rule,
    Role::Accent,
    Role::Green,
    Role::Yellow,
    Role::Red,
    Role::Purple,
    Role::Orange,
];

impl Role {
    /// Roles outside the neutral greys. Used for the color share check.
    fn is_accent(self) -> bool {
        !matches!(
            self,
            Self::Bright
                | Self::Text
                | Self::Soft
                | Self::Subtle
                | Self::Dim
                | Self::Faint
                | Self::Shade
                | Self::Track
                | Self::Rule
        )
    }
    fn letter(self) -> char {
        match self {
            Self::Bright => 't',
            Self::Text => 'p',
            Self::Soft => 's',
            Self::Subtle => 'd',
            Self::Dim => 'm',
            Self::Faint => 'f',
            Self::Shade => 'h',
            Self::Track => 'k',
            Self::Rule => 'l',
            Self::Accent => 'a',
            Self::Green => 'g',
            Self::Yellow => 'y',
            Self::Red => 'r',
            Self::Purple => 'v',
            Self::Orange => 'o',
            Self::Provider(provider) => provider.spec().colour.letter,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Theme {
    palette: Palette,
}

impl Theme {
    fn new(palette: Palette) -> Self {
        Self { palette }
    }

    /// Light values keep the dark palette's order of contrast on a light
    /// background: every text role up to `Faint` is at least 4.3:1 on
    /// `#fafafa`, every accent at least 4.8:1.
    fn hex(self, role: Role) -> u32 {
        let dark = self.palette != Palette::Light;
        match (role, dark) {
            (Role::Bright, true) => 0xe6e8eb,
            (Role::Bright, false) => 0x1b1f24,
            (Role::Text, true) => 0xd4d7dc,
            (Role::Text, false) => 0x2c3138,
            (Role::Soft, true) => 0xb8bec7,
            (Role::Soft, false) => 0x3e444d,
            (Role::Subtle, true) => 0x9aa1ab,
            (Role::Subtle, false) => 0x525963,
            (Role::Dim, true) => 0x7d848f,
            (Role::Dim, false) => 0x646b76,
            (Role::Faint, true) => 0x737a85,
            (Role::Faint, false) => 0x6f7681,
            (Role::Shade, true) => 0x5c636e,
            (Role::Shade, false) => 0x8d939d,
            (Role::Track, true) => 0x363b44,
            (Role::Track, false) => 0xc5cad1,
            (Role::Rule, true) => 0x2c3038,
            (Role::Rule, false) => 0xdcdfe4,
            (Role::Accent, true) => 0x7aa2f7,
            (Role::Accent, false) => 0x2b62c9,
            (Role::Green, true) => 0x6fcf97,
            (Role::Green, false) => 0x1b7f45,
            (Role::Yellow, true) => 0xe5b84f,
            (Role::Yellow, false) => 0x8f6200,
            (Role::Red, true) => 0xef5350,
            (Role::Red, false) => 0xc62f2b,
            (Role::Purple, true) => 0xc792ea,
            (Role::Purple, false) => 0x8139b5,
            (Role::Orange, true) => 0xd19a66,
            // A desaturated brown, so it never reads as Claude's orange.
            (Role::Orange, false) => 0x8a5a3c,
            (Role::Provider(provider), true) => provider.spec().colour.dark,
            (Role::Provider(provider), false) => provider.spec().colour.light,
        }
    }

    fn rgb(hex: u32) -> Color {
        Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
    }

    /// The ANSI colour `number` as the terminal is sent it: the theme's 16
    /// colours by their own codes, the others from the 256-colour palette.
    fn ansi(number: u8) -> Color {
        const THEME: [Color; 16] = [
            Color::Black,
            Color::Red,
            Color::Green,
            Color::Yellow,
            Color::Blue,
            Color::Magenta,
            Color::Cyan,
            Color::Gray,
            Color::DarkGray,
            Color::LightRed,
            Color::LightGreen,
            Color::LightYellow,
            Color::LightBlue,
            Color::LightMagenta,
            Color::LightCyan,
            Color::White,
        ];
        THEME
            .get(usize::from(number))
            .copied()
            .unwrap_or(Color::Indexed(number))
    }

    fn color(self, role: Role) -> Option<Color> {
        match self.palette {
            Palette::Dark | Palette::Light => Some(Self::rgb(self.hex(role))),
            Palette::Mono => None,
            Palette::Ansi => match role {
                Role::Bright | Role::Text | Role::Soft | Role::Subtle => None,
                Role::Dim | Role::Faint | Role::Shade | Role::Track | Role::Rule => {
                    Some(Color::DarkGray)
                }
                Role::Green => Some(Color::Green),
                Role::Yellow | Role::Orange => Some(Color::Yellow),
                Role::Red => Some(Color::Red),
                Role::Accent => Some(Color::Blue),
                Role::Purple => Some(Color::Magenta),
                Role::Provider(provider) => Some(Self::ansi(provider.spec().colour.ansi)),
            },
        }
    }

    fn s(self, role: Role) -> Style {
        let mut style = Style::default();
        if let Some(color) = self.color(role) {
            style = style.fg(color);
        }
        match (self.palette, role) {
            // Without truecolor greys, weight carries the hierarchy.
            (Palette::Ansi | Palette::Mono, Role::Bright) => style.add_modifier(Modifier::BOLD),
            (Palette::Ansi, Role::Subtle | Role::Shade | Role::Orange) => {
                style.add_modifier(Modifier::DIM)
            }
            (
                Palette::Mono,
                Role::Subtle | Role::Dim | Role::Faint | Role::Shade | Role::Track | Role::Rule,
            ) => style.add_modifier(Modifier::DIM),
            (Palette::Mono, Role::Yellow | Role::Orange | Role::Red) => {
                style.add_modifier(Modifier::BOLD)
            }
            _ => style,
        }
    }

    fn bold(self, role: Role) -> Style {
        self.s(role).add_modifier(Modifier::BOLD)
    }

    /// A reported subagent's state: the same hue, softened and italic.
    fn soft(self, role: Role) -> Style {
        let style = match self.palette {
            Palette::Dark | Palette::Light => Style::default().fg(Self::rgb(blend(
                self.hex(role),
                self.hex(Role::Shade),
                0.45,
            ))),
            Palette::Ansi => self.s(role).add_modifier(Modifier::DIM),
            Palette::Mono => Style::default(),
        };
        style.add_modifier(Modifier::ITALIC)
    }

    fn ground_hex(self, ground: Ground) -> u32 {
        let dark = self.palette != Palette::Light;
        match (ground, dark) {
            (Ground::Page, true) => 0x19191c,
            (Ground::Page, false) => 0xfafafa,
            (Ground::Selected, true) => 0x262c38,
            (Ground::Selected, false) => 0xe3e8f1,
            (Ground::Keycap, true) => 0x30353e,
            (Ground::Keycap, false) => 0xe1e4e9,
        }
    }

    /// A fill the terminal paints. ANSI and mono have none.
    fn ground(self, ground: Ground) -> Option<Color> {
        match self.palette {
            Palette::Dark | Palette::Light => Some(Self::rgb(self.ground_hex(ground))),
            Palette::Ansi | Palette::Mono => None,
        }
    }

    /// The selected row: the only full-width background fill.
    fn selected(self) -> Style {
        match self.ground(Ground::Selected) {
            Some(bg) => Style::default().bg(bg),
            None => Style::default().add_modifier(Modifier::REVERSED),
        }
    }

    /// The background of a footer key cap. ANSI and mono use bold keys instead.
    fn keycap_bg(self) -> Option<Color> {
        self.ground(Ground::Keycap)
    }

    /// A key in the footer: bright text on a small raised cap.
    fn keycap(self) -> Style {
        match self.keycap_bg() {
            Some(bg) => self.s(Role::Bright).bg(bg),
            None => self.bold(Role::Bright),
        }
    }

    fn provider(self, provider: Provider) -> Role {
        Role::Provider(provider)
    }

    /// The provider color on secondary details: subagent types, CPU
    /// sparklines and event providers. ANSI's Claude color is the red of
    /// errors and stale data, so there they recede to `Subtle` and only the
    /// group bar, group label and plan name keep the provider color.
    fn provider_detail(self, provider: Provider) -> Role {
        if self.palette == Palette::Ansi {
            Role::Subtle
        } else {
            self.provider(provider)
        }
    }

    /// Reverse lookup for style maps and the color share.
    fn role_of(self, color: Color) -> Option<Role> {
        roles().find(|&role| {
            self.color(role) == Some(color)
                || (matches!(self.palette, Palette::Dark | Palette::Light)
                    && Some(color)
                        == Some(Self::rgb(blend(
                            self.hex(role),
                            self.hex(Role::Shade),
                            0.45,
                        ))))
        })
    }
}

fn blend(a: u32, b: u32, amount: f32) -> u32 {
    let channel = |shift: u32| {
        let x = ((a >> shift) & 0xff) as f32;
        let y = ((b >> shift) & 0xff) as f32;
        ((x + (y - x) * amount).round() as u32).min(255) << shift
    };
    channel(16) | channel(8) | channel(0)
}

/// Backgrounds of the truecolor palettes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ground {
    /// What the HTML export and the web page draw on. The terminal paints no
    /// background of its own.
    Page,
    Selected,
    Keycap,
}

/// What the web page may draw in a role, named by the prefix of its custom
/// property. Its bounds hold on every page background.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageUse {
    /// Text and marks, at 4.5:1 or more.
    Text,
    /// Marks that carry meaning, never text, at 3:1 or more.
    Mark,
    /// Borders, rules, tracks and connectors only.
    Line,
}

impl PageUse {
    fn prefix(self) -> &'static str {
        match self {
            Self::Text => "fg",
            Self::Mark => "mark",
            Self::Line => "line",
        }
    }
}

impl Role {
    fn page_use(self) -> PageUse {
        match self {
            Self::Faint => PageUse::Mark,
            Self::Shade | Self::Track | Self::Rule => PageUse::Line,
            _ => PageUse::Text,
        }
    }

    /// The role whose colour the page draws this role's text in. The terminal
    /// writes PIDs, placeholders and unknown values in `Faint` and `Shade`,
    /// which fall below 4.5:1 on the page. `Track` and `Rule` draw only lines.
    fn page_text(self) -> Option<Role> {
        match self {
            Self::Faint | Self::Shade => Some(Self::Dim),
            Self::Track | Self::Rule => None,
            _ => Some(self),
        }
    }

    /// The custom property that carries the role in the web page's theme.
    fn page_property(self) -> String {
        format!("--{}-{}", self.page_use().prefix(), self.page_name())
    }

    fn page_name(self) -> String {
        let name = match self {
            Self::Bright => "bright",
            Self::Text => "text",
            Self::Soft => "soft",
            Self::Subtle => "subtle",
            Self::Dim => "dim",
            Self::Faint => "faint",
            Self::Shade => "shade",
            Self::Track => "track",
            Self::Rule => "rule",
            Self::Accent => "accent",
            Self::Green => "green",
            Self::Yellow => "yellow",
            Self::Red => "red",
            Self::Purple => "purple",
            Self::Orange => "orange",
            Self::Provider(provider) => return format!("provider-{}", provider.id()),
        };
        name.to_owned()
    }
}

/// The web page's theme: the terminal's dark and light roles as custom
/// properties, the browser's colour scheme choosing between them, and
/// `--provider` set on every element with a known `data-provider`. Every role
/// the terminal writes text in has a `--fg-<role>`, so the page colours a
/// cell by its terminal role.
///
/// The page has no ANSI or mono palette and no selected-row fill: `Dim` falls
/// below 4.5:1 on the terminal's fill, so the page outlines the selected row.
pub(crate) fn web_theme_css() -> String {
    use std::fmt::Write as _;
    let block = |palette: Palette, indent: &str| {
        let theme = Theme::new(palette);
        let mut out = format!("{indent}color-scheme: {};\n", palette.name());
        let mut line = |property: &str, hex: u32| {
            let _ = writeln!(out, "{indent}{property}: #{hex:06x};");
        };
        line("--bg-page", theme.ground_hex(Ground::Page));
        for role in roles() {
            line(&role.page_property(), theme.hex(role));
        }
        for role in roles().filter(|role| role.page_use() != PageUse::Text) {
            if let Some(text) = role.page_text() {
                let _ = writeln!(
                    out,
                    "{indent}--fg-{}: var({});",
                    role.page_name(),
                    text.page_property()
                );
            }
        }
        out
    };
    let mut css = String::from(
        "/* Generated from the terminal view's roles. --fg-* may colour text,\n   \
         --mark-* only marks, --line-* only lines. */\n",
    );
    let _ = write!(
        css,
        ":root {{\n{}}}\n\n@media (prefers-color-scheme: light) {{\n  :root {{\n{}  }}\n}}\n\n",
        block(Palette::Dark, "  "),
        block(Palette::Light, "    "),
    );
    // A provider this build does not know keeps a neutral colour.
    let _ = writeln!(
        css,
        "[data-provider] {{\n  --provider: var({});\n}}",
        Role::Subtle.page_property()
    );
    for provider in Provider::ALL {
        let _ = writeln!(
            css,
            "\n[data-provider=\"{}\"] {{\n  --provider: var({});\n}}",
            provider.id(),
            Role::Provider(provider).page_property()
        );
    }
    css
}

#[derive(Clone, Copy, Debug)]
struct Detected {
    palette: Palette,
    reason: &'static str,
}

fn detect_palette(requested: &str, probe: bool) -> Detected {
    if std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        return Detected {
            palette: Palette::Mono,
            reason: "NO_COLOR",
        };
    }
    match requested {
        "dark" => Detected {
            palette: Palette::Dark,
            reason: "configured",
        },
        "light" => Detected {
            palette: Palette::Light,
            reason: "configured",
        },
        "ansi" => Detected {
            palette: Palette::Ansi,
            reason: "configured",
        },
        _ => auto_palette(probe),
    }
}

/// Apply a theme the settings page chose. `auto` reuses the detection made at
/// start, or detects again without querying the terminal, so the view never
/// waits for a reply.
fn apply_theme(ctx: &mut ViewContext, theme: &str, auto: &mut Option<Detected>) {
    let detected = if theme == "auto" {
        *auto.get_or_insert_with(|| detect_palette("auto", false))
    } else {
        detect_palette(theme, false)
    };
    ctx.theme = Theme::new(detected.palette);
    ctx.theme_reason = detected.reason;
}

fn auto_palette(probe: bool) -> Detected {
    let truecolor = supports_truecolor();
    let pick = |dark: bool, reason: &'static str| Detected {
        palette: match (truecolor, dark) {
            (false, _) => Palette::Ansi,
            (true, true) => Palette::Dark,
            (true, false) => Palette::Light,
        },
        reason,
    };
    #[cfg(unix)]
    if probe && let Some(dark) = query_background(Duration::from_millis(100)) {
        return pick(dark, "terminal background (OSC 11)");
    }
    #[cfg(not(unix))]
    let _ = probe;
    if let Some(dark) = colorfgbg_is_dark(std::env::var("COLORFGBG").ok().as_deref()) {
        return pick(dark, "COLORFGBG");
    }
    #[cfg(windows)]
    if let Some(light) = windows::apps_use_light_theme() {
        return pick(!light, "Windows app theme");
    }
    Detected {
        palette: Palette::Ansi,
        reason: "background unknown, terminal colors",
    }
}

fn supports_truecolor() -> bool {
    if cfg!(windows) || std::env::var_os("WT_SESSION").is_some() {
        return true;
    }
    let var = |name: &str| std::env::var(name).unwrap_or_default().to_lowercase();
    matches!(var("COLORTERM").as_str(), "truecolor" | "24bit")
        || matches!(
            var("TERM_PROGRAM").as_str(),
            "ghostty" | "wezterm" | "iterm.app" | "vscode" | "tabby" | "hyper"
        )
        || var("TERM").contains("direct")
        || var("TERM").contains("ghostty")
        || var("TERM").contains("kitty")
}

/// `COLORFGBG` is `fg;bg` or `fg;default;bg`. Background 0–6 and 8 are dark.
fn colorfgbg_is_dark(value: Option<&str>) -> Option<bool> {
    let background: u8 = value?.rsplit(';').next()?.trim().parse().ok()?;
    match background {
        0..=6 | 8 => Some(true),
        7 | 9..=15 => Some(false),
        _ => None,
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
/// Parse an OSC 11 reply such as `ESC ] 11 ; rgb:1919/1919/1c1c ESC \`.
fn parse_osc11(bytes: &[u8]) -> Option<bool> {
    let text = String::from_utf8_lossy(bytes);
    let start = text.find("]11;")? + 4;
    let rest = &text[start..];
    let rest = rest
        .strip_prefix("rgba:")
        .or_else(|| rest.strip_prefix("rgb:"))?;
    let end = rest.find(['\u{7}', '\u{1b}'])?;
    let mut channels = rest[..end].split('/').map(|part| {
        let digits = part.len().clamp(1, 4) as u32;
        let value = u32::from_str_radix(part.get(..digits as usize)?, 16).ok()?;
        Some(value as f64 / f64::from(16u32.pow(digits) - 1))
    });
    let (r, g, b) = (channels.next()??, channels.next()??, channels.next()??);
    Some(0.2126 * r + 0.7152 * g + 0.0722 * b < 0.5)
}

#[cfg_attr(not(unix), allow(dead_code))]
/// True once a primary device attributes reply (`ESC [ ? … c`) arrived.
fn has_da1_reply(bytes: &[u8]) -> bool {
    bytes.windows(3).enumerate().any(|(index, window)| {
        window == b"\x1b[?"
            && bytes[index + 3..]
                .iter()
                .find(|byte| !(byte.is_ascii_digit() || **byte == b';'))
                == Some(&b'c')
    })
}

/// Ask the terminal for its background, bounded by `timeout`. A DA1 query sent
/// right after lets terminals without OSC 11 support answer immediately, so no
/// late reply leaks into key input.
#[cfg(unix)]
fn query_background(timeout: Duration) -> Option<bool> {
    let mut out = io::stdout();
    out.write_all(b"\x1b]11;?\x1b\\\x1b[c").ok()?;
    out.flush().ok()?;
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::with_capacity(128);
    let mut result = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let mut poll = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = left.as_millis().clamp(1, 1000) as libc::c_int;
        // SAFETY: one valid pollfd for the duration of the call.
        if unsafe { libc::poll(&mut poll, 1, millis) } <= 0 {
            break;
        }
        let mut chunk = [0u8; 256];
        // SAFETY: the buffer is valid for its full length.
        let read = unsafe { libc::read(0, chunk.as_mut_ptr().cast(), chunk.len()) };
        if read <= 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read as usize]);
        if result.is_none() {
            result = parse_osc11(&bytes);
        }
        if has_da1_reply(&bytes) || bytes.len() > 4096 {
            break;
        }
    }
    result
}

/// The local UTC offset at an instant, in seconds.
fn local_offset_seconds(at_ms: u64) -> i32 {
    #[cfg(unix)]
    {
        let time = (at_ms / 1000) as libc::time_t;
        // SAFETY: zeroed `tm` is a valid output buffer for localtime_r.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        // SAFETY: both pointers are valid for the call.
        if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() {
            return 0;
        }
        tm.tm_gmtoff as i32
    }
    #[cfg(windows)]
    {
        windows::utc_offset_seconds(at_ms).unwrap_or(0)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = at_ms;
        0
    }
}

#[cfg(windows)]
mod windows {
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime([u16; 8]);
    /// 100 ns since 1601: the low half, then the high one.
    #[repr(C)]
    #[derive(Default)]
    struct FileTime([u32; 2]);
    impl FileTime {
        fn new(ticks: u64) -> Self {
            Self([ticks as u32, (ticks >> 32) as u32])
        }
        fn ticks(&self) -> i64 {
            (u64::from(self.0[1]) << 32 | u64::from(self.0[0])) as i64
        }
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FileTimeToSystemTime(file: *const FileTime, system: *mut SystemTime) -> i32;
        fn SystemTimeToTzSpecificLocalTimeEx(
            zone: *const core::ffi::c_void,
            utc: *const SystemTime,
            local: *mut SystemTime,
        ) -> i32;
        fn SystemTimeToFileTime(system: *const SystemTime, file: *mut FileTime) -> i32;
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            key: isize,
            subkey: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut core::ffi::c_void,
            size: *mut u32,
        ) -> i32;
    }

    /// By the rules of the user's time zone in the year of `at_ms`.
    pub fn utc_offset_seconds(at_ms: u64) -> Option<i32> {
        const SECOND: u64 = 10_000_000;
        const EPOCH: u64 = 11_644_473_600 * SECOND;
        let at = FileTime::new((at_ms / 1000).checked_mul(SECOND)?.checked_add(EPOCH)?);
        let (mut utc, mut local) = (SystemTime::default(), SystemTime::default());
        let mut shifted = FileTime::default();
        // SAFETY: the pointers are valid for the calls; no zone means the
        // user's own.
        let converted = unsafe {
            FileTimeToSystemTime(&at, &mut utc) != 0
                && SystemTimeToTzSpecificLocalTimeEx(std::ptr::null(), &utc, &mut local) != 0
                && SystemTimeToFileTime(&local, &mut shifted) != 0
        };
        converted.then(|| ((shifted.ticks() - at.ticks()) / SECOND as i64) as i32)
    }

    /// The per-user Windows app theme, which Windows Terminal can follow.
    pub fn apps_use_light_theme() -> Option<bool> {
        const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
        const RRF_RT_REG_DWORD: u32 = 0x10;
        let key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
            .encode_utf16()
            .collect();
        let value: Vec<u16> = "AppsUseLightTheme\0".encode_utf16().collect();
        let mut data = 0u32;
        let mut size = 4u32;
        // SAFETY: valid NUL-terminated strings and a 4-byte output buffer.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&mut data as *mut u32).cast(),
                &mut size,
            )
        };
        (status == 0).then_some(data != 0)
    }
}

fn clock(at_ms: u64, offset_s: i32) -> String {
    let seconds = ((at_ms / 1000) as i64 + i64::from(offset_s)).rem_euclid(86_400);
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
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

// ---------------------------------------------------------------------------
// Interaction state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Panel {
    #[default]
    None,
    Details,
    Events,
    Pauses,
    Usage,
    Coverage,
    Resources(resources::Order),
}

fn page_step(height: usize) -> usize {
    height.saturating_sub(1).max(1)
}

#[derive(Debug)]
enum Scroll {
    Home,
    End,
    Up,
    Down,
    PageUp,
    PageDown,
}

#[derive(Debug, Default)]
struct PanelScroll {
    start: usize,
    lines_shown: Option<usize>,
    pending: Vec<Scroll>,
}

impl Scroll {
    fn from_key(code: KeyCode) -> Option<Self> {
        Some(match code {
            KeyCode::Up | KeyCode::Char('k') => Scroll::Up,
            KeyCode::Down | KeyCode::Char('j') => Scroll::Down,
            KeyCode::PageUp => Scroll::PageUp,
            KeyCode::PageDown => Scroll::PageDown,
            KeyCode::Home => Scroll::Home,
            KeyCode::End => Scroll::End,
            _ => return None,
        })
    }
}

impl PanelScroll {
    fn key(&mut self, code: KeyCode) -> bool {
        let Some(step) = Scroll::from_key(code) else {
            return false;
        };
        if matches!(step, Scroll::Home | Scroll::End) {
            self.pending.clear();
        }
        // Drop further repeats until a draw, even while the screen is too
        // small for the panel. Home and End always replace the queue.
        if self.pending.len() < 64 {
            self.pending.push(step);
        }
        true
    }

    /// Whether a key picked a new position. Home and End do so even
    /// when the reader is already at that edge of the page.
    fn advance(&mut self, total: usize, height: usize) -> bool {
        let last = total.saturating_sub(height);
        // Keep one line in common across a resize. Page Down starts with
        // the last line the reader saw. Page Up ends with the first.
        let mut previous = self.lines_shown.unwrap_or(height);
        let mut chosen = false;
        for step in self.pending.drain(..) {
            let start = self.start;
            self.start = match step {
                Scroll::Home => 0,
                Scroll::End => last,
                Scroll::Up => start.saturating_sub(1),
                Scroll::Down => start + 1,
                Scroll::PageUp => start.saturating_sub(page_step(height)),
                Scroll::PageDown => start + page_step(previous),
            }
            .min(last);
            chosen |= self.start != start || matches!(step, Scroll::Home | Scroll::End);
            previous = height;
        }
        self.start = self.start.min(last);
        chosen
    }

    fn window(&mut self, total: usize, height: usize) -> Window {
        self.advance(total, height);
        let start = self.start;
        let end = (start + height).min(total);
        self.lines_shown = Some(end - start);
        Window {
            sticky: None,
            start,
            end,
        }
    }
}

#[derive(Debug, Default)]
struct UiState {
    /// The selected session. Nothing is selected at start. The dashboard
    /// shows DETAILS while a session is selected.
    selected_id: Option<String>,
    filter: String,
    searching: bool,
    /// The configured layout. The settings page may replace it at run time.
    layout: LayoutSettings,
    /// Panes shown in this session. The toggle keys change it.
    shown: Panes,
    /// A pane just turned on, or DETAILS after a first selection. The next
    /// frame says so if it does not fit.
    fit_check: Option<Pane>,
    /// A pane that could not be shown, its hint and when to forget it.
    /// A hint never displaces an action's result in the footer.
    pane_hint: Option<(Pane, String, u64)>,
    /// Panes the last frame placed, by `Pane as usize`. None before the
    /// first frame and on screens that do not place panes.
    placed: Option<[bool; 6]>,
    /// Whether the last frame drew account usage: PLAN, a group line with
    /// usage or USAGE. Each place that draws usage sets it.
    usage_drawn: bool,
    /// The spinners that the last frame shows.
    spinners: Vec<Spinner>,
    help: bool,
    help_scroll: PanelScroll,
    panel: Panel,
    panel_scroll: PanelScroll,
    details: details::Reading,
    pauses: pauses::Cursor,
    /// Whether the table shows what its rows did in the last hour.
    timeline: bool,
    /// First visible table row (group rows count).
    offset: usize,
    /// Visible table data lines in the last frame.
    viewport: usize,
    /// Process warnings and outcomes take precedence over other notices.
    message: Option<(String, u64, Role)>,
    /// Until when the dashboard's footer answers `w` with that no session
    /// waits. It goes sooner once one does or another hint takes its place.
    none_waits: Option<u64>,
    usage_hint: Option<(String, u64)>,
    /// The settings page (`s`).
    settings: SettingsPage,
    /// The kill confirmation (`x`), while it is open.
    kill: Option<KillDialog>,
    visible: Visible,
    /// A confirmed kill, for the event loop to run off the UI thread.
    kill_request: Option<KillDialog>,
    /// A started kill has not reported its result yet.
    kill_running: bool,
    /// Synthetic data: confirming a kill does nothing.
    demo: bool,
    /// Ring the terminal's bell when a session starts to wait.
    bell: bool,
    /// That of the last snapshot.
    waits_begun: u64,
    /// This monitor's PID and ancestors. They are never kill targets.
    /// Unset until read, or when the process tree could not be read.
    lineage: Arc<OnceLock<Vec<u32>>>,
    /// Whether the platform can stop a process gracefully.
    graceful: bool,
}

/// A resize can erase the whole frame even when its only notification
/// reports the original dimensions. Invalidate all input cutoffs together.
#[derive(Debug, Default)]
struct Visible {
    size: Option<Size>,
    controls: Option<Exposure>,
    confirmation: Option<Exposure>,
}

/// Present only while visible. The first completed write starts the clock.
#[derive(Debug, Default)]
struct Exposure {
    since: Option<Instant>,
}

fn minimum(size: Size) -> bool {
    size.width < 20 || size.height < 5
}

/// The kill confirmation: the target as resolved and how it would stop.
#[derive(Debug, Clone)]
struct KillDialog {
    target: ttam_core::kill::Target,
    stop: Stop,
}

#[derive(Debug, PartialEq, Eq)]
enum InputResult {
    Ignored,
    Changed,
    Quit,
}

struct KeyContext<'a> {
    view: &'a ViewContext,
    refresh: Option<&'a AtomicBool>,
    at_ms: u64,
}

/// A pane's name as its card title spells it, for messages.
fn pane_title(pane: Pane) -> String {
    pane.name().to_uppercase()
}

impl UiState {
    #[cfg(test)]
    fn new() -> Self {
        Self::with_layout(LayoutSettings::default())
    }

    fn with_layout(layout: LayoutSettings) -> Self {
        Self {
            shown: layout.panes,
            layout,
            visible: Visible {
                controls: Some(Exposure::default()),
                ..Visible::default()
            },
            graceful: ttam_core::platform::GRACEFUL_STOP,
            ..Self::default()
        }
    }

    /// Select a session, or none. A first selection brings DETAILS, so the
    /// next frame says so when it does not fit.
    fn select(&mut self, id: Option<String>) {
        if self.selected_id.is_none() && id.is_some() {
            self.fit_check = Some(Pane::Details);
        } else if id.is_none() {
            self.fit_check.take_if(|pane| *pane == Pane::Details);
            self.pane_hint
                .take_if(|(pane, _, _)| *pane == Pane::Details);
        }
        self.selected_id = id;
    }

    /// Ring the `terminal`'s bell, if it is on, once when a session began to
    /// wait for you between the last snapshot and the new one, `now`.
    fn ring(&mut self, now: &Snapshot, terminal: &mut impl Write) -> io::Result<()> {
        let before = std::mem::replace(&mut self.waits_begun, now.waits_begun);
        if self.bell && now.waits_begun > before {
            terminal.write_all(b"\x07")?;
            terminal.flush()?;
        }
        Ok(())
    }

    /// `x` and `X`: open the confirmation for the selected row, or say why
    /// it cannot be killed.
    fn open_kill(&mut self, snapshot: &Snapshot, stop: Stop, at_ms: u64) {
        let Some(id) = &self.selected_id else {
            self.message = Some((
                "select an agent to kill".into(),
                at_ms + 4_000,
                Role::Subtle,
            ));
            return;
        };
        let Some(lineage) = self.lineage.get() else {
            self.message = Some((
                crate::confirm::cannot(&crate::confirm::NO_LINEAGE.brief()),
                at_ms + 8_000,
                Role::Yellow,
            ));
            return;
        };
        match ttam_core::kill::check_row(snapshot, id, lineage) {
            Ok(target) => {
                let stop = crate::confirm::stop(stop, self.graceful);
                self.kill = Some(KillDialog { target, stop });
                self.visible.confirmation = None;
            }
            Err(refusal) => {
                self.message = Some((
                    crate::confirm::cannot(&refusal.brief()),
                    at_ms + 8_000,
                    Role::Yellow,
                ));
            }
        }
    }

    /// Start the confirmed kill, if one waits, unless another still runs.
    /// Whether the view changed.
    fn start_kill_request(
        &mut self,
        snapshot: &Snapshot,
        spawn: crate::confirm::Spawn,
        act: fn(&ttam_core::kill::Target, Stop) -> ttam_core::platform::TerminateReport,
        done: &std::sync::mpsc::Sender<(String, bool)>,
        at_ms: u64,
    ) -> bool {
        let Some(dialog) = self.kill_request.take() else {
            return false;
        };
        if self.kill_running {
            self.message = Some((crate::confirm::BUSY.into(), at_ms + 5_000, Role::Yellow));
        } else if self.check_kill(&dialog, snapshot, at_ms) {
            match start_kill(spawn, act, dialog, done.clone()) {
                Ok(()) => self.kill_running = true,
                Err(text) => self.message = Some((text, at_ms + 10_000, Role::Red)),
            }
        }
        true
    }

    /// A started kill's brief and whether the process stopped.
    fn kill_finished(&mut self, (brief, ok): (String, bool), at_ms: u64) {
        self.kill_running = false;
        let role = if ok { Role::Green } else { Role::Red };
        self.message = Some((brief, at_ms + 10_000, role));
    }

    /// Every key goes to an open kill dialog. Only `y` confirms, and only
    /// after the dialog has been on screen for [`crate::confirm::DWELL`].
    fn kill_key(
        &mut self,
        dialog: KillDialog,
        key: KeyEvent,
        at_ms: u64,
        received: Instant,
    ) -> InputResult {
        let y = key.code == KeyCode::Char('y')
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let shown = self
            .visible
            .confirmation
            .take()
            .and_then(|frame| frame.since);
        let (text, role) = match shown {
            _ if !y => (crate::confirm::cancelled(None), Role::Subtle),
            None => (
                crate::confirm::cancelled(Some("the dialog was not on screen")),
                Role::Yellow,
            ),
            Some(at) if received.saturating_duration_since(at) < crate::confirm::DWELL => (
                crate::confirm::cancelled(Some("y came too soon after the dialog opened")),
                Role::Yellow,
            ),
            Some(_) if self.demo => (crate::confirm::DEMO_OUTCOME.to_owned(), Role::Subtle),
            Some(_) => {
                let text = crate::confirm::ending(dialog.target.process.pid);
                self.kill_request = Some(dialog);
                (text, Role::Subtle)
            }
        };
        self.message = Some((text, at_ms + 5_000, role));
        InputResult::Changed
    }

    fn toggle(&mut self, pane: Pane, at_ms: u64) {
        let shown = !self.shown.shown(pane);
        self.shown.set(pane, shown);
        self.fit_check = shown.then_some(pane);
        self.pane_hint = None;
        if !shown && self.placed.is_some_and(|placed| !placed[pane as usize]) {
            // Nothing on screen changes, so say what the key did.
            self.pane_hint = Some((pane, format!("{} hidden", pane_title(pane)), at_ms + 3_000));
        }
    }

    fn page(&self) -> isize {
        page_step(self.viewport) as isize
    }

    fn reconcile_selection(&mut self, snapshot: &Snapshot, at_ms: u64) {
        let Some(id) = &self.selected_id else { return };
        if matching_agent(snapshot, id, &self.filter, at_ms).is_some() {
            return;
        }
        self.select(None);
        if self.panel == Panel::Details {
            self.panel = Panel::None;
        }
    }

    fn reconcile(&mut self, snapshot: &Snapshot, at_ms: u64) {
        self.reconcile_selection(snapshot, at_ms);
        if let Some(dialog) = self.kill.take()
            && self.check_kill(&dialog, snapshot, at_ms)
        {
            self.kill = Some(dialog);
        }
    }

    /// Keep the offer fixed from the first frame through dispatch. A change
    /// can arrive after y, when the dialog is no longer open.
    fn check_kill(&mut self, dialog: &KillDialog, snapshot: &Snapshot, at_ms: u64) -> bool {
        let offered = &dialog.target;
        let now = self
            .lineage
            .get()
            .ok_or(crate::confirm::NO_LINEAGE)
            .and_then(|lineage| ttam_core::kill::check_row(snapshot, &offered.row_id, lineage));
        let why = match now {
            Ok(target) if crate::confirm::same_offer(offered, &target) => return true,
            Ok(target) if target.process != offered.process => "its process changed".into(),
            Ok(_) => "the session details changed".into(),
            Err(ttam_core::kill::Refusal::NoMatch(_)) => {
                crate::confirm::unobserved(snapshot, offered)
            }
            Err(refusal) => refusal.brief(),
        };
        self.visible.confirmation = None;
        self.message = Some((
            crate::confirm::cancelled(Some(&why)),
            at_ms + 8_000,
            Role::Yellow,
        ));
        false
    }

    fn step(&mut self, snapshot: &Snapshot, delta: isize, keys: &KeyContext<'_>) {
        let view = View::build(snapshot, &self.filter, keys.at_ms);
        let ids: Vec<_> = view.selectable_agents().collect();
        if ids.is_empty() {
            self.select(None);
            return;
        }
        let current = self.selected_id.as_ref().and_then(|id| {
            ids.iter()
                .position(|&(_, row)| &snapshot.agents[row.index].id == id)
        });
        let next = match current {
            Some(index) => {
                // Page distances count screen rows, including context parents
                // and group headings. Stop on the last match within reach,
                // or the very next match if the interval is all context.
                let target = ids[index].0.saturating_add_signed(delta);
                if delta > 0 {
                    ids.partition_point(|&(row, _)| row <= target)
                        .saturating_sub(1)
                        .max((index + 1).min(ids.len() - 1))
                } else {
                    ids.partition_point(|&(row, _)| row < target)
                        .min(index.saturating_sub(1))
                }
            }
            None if delta >= 0 => ids
                .iter()
                .position(|(row, _)| *row >= self.offset)
                .unwrap_or(0),
            None => ids
                .iter()
                .rposition(|(row, _)| *row < self.offset + self.viewport.max(1))
                .unwrap_or(ids.len() - 1),
        };
        let id = &snapshot.agents[ids[next].1.index].id;
        if self.selected_id.as_ref() != Some(id) {
            if self.panel == Panel::Details
                && let Some(i) = current
            {
                details::switch(self, &view, ids[i].1.index, keys.view);
            }
            self.select(Some(id.clone()));
        }
    }

    fn jump(&mut self, snapshot: &Snapshot, last: bool, at_ms: u64) {
        let view = View::build(snapshot, &self.filter, at_ms);
        let mut ids = view.selectable();
        let pick = if last { ids.next_back() } else { ids.next() };
        self.select(pick.map(|(_, id)| id.into()));
    }

    /// Select the next session down the table that waits for you, and after
    /// the last one the first.
    fn next_waiting(&mut self, snapshot: &Snapshot, at_ms: u64) {
        let view = View::build(snapshot, &self.filter, at_ms);
        let selected = view
            .selectable()
            .find(|(_, id)| self.selected_id.as_deref() == Some(id))
            .map(|(row, _)| row);
        let next = view
            .waiting()
            .find(|&(row, _)| Some(row) > selected)
            .or_else(|| view.waiting().next());
        if let Some((_, id)) = next {
            self.select(Some(id.into()));
        } else {
            self.usage_hint = None;
            self.pane_hint = None;
            // An earlier key may still wait for the next frame to give its note.
            self.fit_check = None;
            self.none_waits = Some(at_ms + 5_000);
        }
    }

    /// Whether a press goes to the dashboard: no filter, panel, settings,
    /// help or dialog takes it.
    fn on_dashboard(&self) -> bool {
        let covered = self.help || self.settings.open || self.kill.is_some();
        !covered && !self.searching && self.panel == Panel::None
    }

    /// The key that shows all of a pane `width` wide, for its lower border,
    /// while a press does so.
    fn pane_key<'a>(&self, t: Theme, key: &str, what: &str, width: u16) -> Line<'a> {
        if !self.on_dashboard() {
            return Line::default();
        }
        let whole = key_note(t, &[(key, format!("all {what}"))], None);
        if whole.width() + 2 <= width.into() {
            whole
        } else {
            key_note(t, &[(key, "all")], None)
        }
    }

    fn taking_text(&self) -> bool {
        !self.help && (self.searching || (self.settings.open && self.settings.typing()))
    }

    fn open_help(&mut self) {
        self.help = true;
        self.help_scroll = PanelScroll::default();
    }

    fn open_panel(&mut self, panel: Panel) {
        self.details = details::Reading::default();
        if !matches!(
            (self.panel, panel),
            (Panel::Events, Panel::Pauses) | (Panel::Pauses, Panel::Events)
        ) {
            self.panel_scroll = PanelScroll::default();
            self.pauses = pauses::Cursor::default();
        }
        self.panel = panel;
    }

    fn request_refresh(&mut self, keys: &KeyContext<'_>) {
        if keys.view.live_usage.any() {
            if let Some(flag) = keys.refresh {
                // Never block: the collector picks this up on its next pass.
                flag.store(true, Ordering::Release);
            }
            self.usage_hint = Some(("◌ live usage refresh requested".into(), keys.at_ms + 5_000));
        } else {
            self.usage_hint = Some((
                format!("live usage is off · {}", keys.view.live_usage.off_hint()),
                keys.at_ms + 8_000,
            ));
        }
    }

    fn terminal_event<B: Backend>(
        &mut self,
        terminal: &Terminal<B>,
        (event, received): (Event, Instant),
        snapshot: &Snapshot,
        keys: &KeyContext<'_>,
    ) -> Result<InputResult, B::Error> {
        Ok(match event {
            Event::Resize(_, _) => {
                self.resized();
                InputResult::Changed
            }
            Event::Key(key) => {
                // A resize can still be behind this key. Even if the key
                // is ignored, the change in dimensions needs a redraw.
                let resized =
                    key.kind != KeyEventKind::Release && self.check_size(terminal.size()?);
                match self.received_key(key, snapshot, keys, received) {
                    InputResult::Ignored if resized => InputResult::Changed,
                    result => result,
                }
            }
            _ => InputResult::Ignored,
        })
    }

    fn resized(&mut self) {
        self.visible = Visible::default();
    }

    fn check_size(&mut self, size: Size) -> bool {
        if self.visible.size == Some(size) {
            return false;
        }
        self.resized();
        true
    }

    fn presented(&mut self, at: Instant) {
        for shown in [&mut self.visible.controls, &mut self.visible.confirmation]
            .into_iter()
            .flatten()
        {
            shown.since.get_or_insert(at);
        }
    }

    fn key(&mut self, key: KeyEvent, snapshot: &Snapshot, keys: &KeyContext<'_>) -> InputResult {
        self.received_key(key, snapshot, keys, Instant::now())
    }

    fn received_key(
        &mut self,
        key: KeyEvent,
        snapshot: &Snapshot,
        keys: &KeyContext<'_>,
        received: Instant,
    ) -> InputResult {
        // Some terminals report Shift+u as `u` with a SHIFT modifier.
        let mut key = key;
        if let KeyCode::Char(c) = key.code
            && c.is_ascii_lowercase()
            && key.modifiers.contains(KeyModifiers::SHIFT)
        {
            key.code = KeyCode::Char(c.to_ascii_uppercase());
        }
        let navigation = matches!(
            key.code,
            KeyCode::Up
                | KeyCode::Down
                | KeyCode::PageUp
                | KeyCode::PageDown
                | KeyCode::Home
                | KeyCode::End
        ) || (self.panel == Panel::Details && matches!(key.code, KeyCode::Left | KeyCode::Right))
            || (!self.searching && matches!(key.code, KeyCode::Char('j' | 'k' | 'w')))
            // A held Backspace erases in the settings editors.
            || (key.code == KeyCode::Backspace && self.settings.open && self.settings.editing());
        // Windows reports releases; repeats only make sense for movement.
        if key.kind == KeyEventKind::Release || (key.kind == KeyEventKind::Repeat && !navigation) {
            return InputResult::Ignored;
        }
        let at_ms = keys.at_ms;
        // An open kill dialog takes every key, Ctrl-C included.
        if let Some(dialog) = self.kill.take() {
            return self.kill_key(dialog, key, at_ms, received);
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return InputResult::Quit;
        }
        let quit = key.code == KeyCode::Char('q') && !self.taking_text();
        // A key read while the frame was missing can arrive after the next draw.
        let hidden = self
            .visible
            .controls
            .as_ref()
            .is_none_or(|shown| shown.since.is_some_and(|at| received < at));
        if hidden && !quit && key.code != KeyCode::Esc {
            return InputResult::Ignored;
        }
        if quit && let Some(result) = self.settings.quit_during_save() {
            return result;
        }
        let result = self.view_key(key, snapshot, keys);
        if result == InputResult::Changed {
            self.settings.cancel_quit();
        }
        result
    }

    fn view_key(
        &mut self,
        key: KeyEvent,
        snapshot: &Snapshot,
        keys: &KeyContext<'_>,
    ) -> InputResult {
        let at_ms = keys.at_ms;
        if self.help {
            if key.code == KeyCode::Char('q') {
                return InputResult::Quit;
            }
            if !self.help_scroll.key(key.code) {
                self.help = false;
            }
            return InputResult::Changed;
        }
        if self.settings.open {
            return self.settings_key(key);
        }
        if self.searching {
            match key.code {
                KeyCode::Enter => {
                    self.searching = false;
                    self.filter = self.filter.trim().into();
                }
                KeyCode::Esc => {
                    self.searching = false;
                    self.filter.clear();
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                }
                KeyCode::Up => self.step(snapshot, -1, keys),
                KeyCode::Down => self.step(snapshot, 1, keys),
                KeyCode::PageUp => self.step(snapshot, -self.page(), keys),
                KeyCode::PageDown => self.step(snapshot, self.page(), keys),
                KeyCode::Home => self.jump(snapshot, false, at_ms),
                KeyCode::End => self.jump(snapshot, true, at_ms),
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && !c.is_control()
                        && self.filter.chars().count() < 256 =>
                {
                    self.filter.push(c);
                }
                _ => return InputResult::Ignored,
            }
            self.reconcile_selection(snapshot, at_ms);
            return InputResult::Changed;
        }
        if self.panel != Panel::None {
            match key.code {
                KeyCode::Char('q') => return InputResult::Quit,
                KeyCode::Char('?') => self.open_help(),
                KeyCode::Enter if self.panel == Panel::Pauses => {
                    // A refresh can clear the pick just before Enter. Only a
                    // successful jump lets the next Enter open DETAILS.
                    if let Some(id) = self.pauses.take(snapshot, &self.filter, at_ms) {
                        self.select(Some(id));
                        self.panel = Panel::None;
                    }
                }
                KeyCode::Esc | KeyCode::Enter => self.panel = Panel::None,
                KeyCode::Left | KeyCode::Right if self.panel == Panel::Details => {
                    // A time-dependent filter can lose its selection between frames.
                    self.reconcile_selection(snapshot, at_ms);
                    if self.panel == Panel::Details {
                        let step = if key.code == KeyCode::Left { -1 } else { 1 };
                        self.step(snapshot, step, keys);
                    }
                }
                KeyCode::Char('E') if matches!(self.panel, Panel::Events | Panel::Pauses) => {
                    self.panel = Panel::None;
                }
                KeyCode::Char('W') if self.panel == Panel::Pauses => self.panel = Panel::None,
                KeyCode::Char('W') if self.panel == Panel::Events => self.open_panel(Panel::Pauses),
                KeyCode::Char('U') if self.panel == Panel::Usage => self.panel = Panel::None,
                KeyCode::Char('C') if self.panel == Panel::Coverage => self.panel = Panel::None,
                KeyCode::Char('R') if matches!(self.panel, Panel::Resources(_)) => {
                    self.panel = Panel::None;
                }
                KeyCode::Tab | KeyCode::BackTab => {
                    self.open_panel(match self.panel {
                        Panel::Events => Panel::Pauses,
                        Panel::Pauses => Panel::Events,
                        Panel::Resources(order) => Panel::Resources(order.other()),
                        _ => return InputResult::Ignored,
                    });
                }
                KeyCode::Char('u') => self.request_refresh(keys),
                code if self.panel == Panel::Pauses => {
                    let Some(step) = Scroll::from_key(code) else {
                        return InputResult::Ignored;
                    };
                    let view = View::build(snapshot, &self.filter, at_ms);
                    self.pauses.step(&view, self.visible.size, step, self.demo);
                }
                code if self.panel_scroll.key(code) => {
                    if self.panel == Panel::Details {
                        self.details.queued_at = self.visible.size;
                    }
                }
                _ => return InputResult::Ignored,
            }
            return InputResult::Changed;
        }
        match key.code {
            KeyCode::Char('q') => return InputResult::Quit,
            KeyCode::Up | KeyCode::Char('k') => self.step(snapshot, -1, keys),
            KeyCode::Down | KeyCode::Char('j') => self.step(snapshot, 1, keys),
            KeyCode::PageUp => self.step(snapshot, -self.page(), keys),
            KeyCode::PageDown => self.step(snapshot, self.page(), keys),
            KeyCode::Home => self.jump(snapshot, false, at_ms),
            KeyCode::End => self.jump(snapshot, true, at_ms),
            KeyCode::Char('w') => self.next_waiting(snapshot, at_ms),
            KeyCode::Char('W') => self.open_panel(Panel::Pauses),
            KeyCode::Char('/') => self.searching = true,
            // The filter goes first, then the selection, and DETAILS with it.
            KeyCode::Esc => {
                if !self.filter.is_empty() {
                    self.filter.clear();
                } else if self.selected_id.is_some() {
                    self.select(None);
                } else {
                    return InputResult::Ignored;
                }
            }
            KeyCode::Enter if self.selected_id.is_some() => self.open_panel(Panel::Details),
            KeyCode::Char('p') => self.toggle(Pane::Plan, at_ms),
            KeyCode::Char('e') => self.toggle(Pane::Events, at_ms),
            KeyCode::Char('h') => self.toggle(Pane::Helpers, at_ms),
            KeyCode::Char('c') => self.toggle(Pane::Coverage, at_ms),
            KeyCode::Char('E') => self.open_panel(Panel::Events),
            KeyCode::Char('u') => self.request_refresh(keys),
            KeyCode::Char('U') => self.open_panel(Panel::Usage),
            KeyCode::Char('C') => self.open_panel(Panel::Coverage),
            KeyCode::Char('t') => self.timeline = !self.timeline,
            KeyCode::Char('R') => self.open_panel(Panel::Resources(resources::Order::Cpu)),
            KeyCode::Char('s') => self.open_settings(at_ms),
            KeyCode::Char('x') => self.open_kill(snapshot, Stop::Graceful, at_ms),
            KeyCode::Char('X') => self.open_kill(snapshot, Stop::Forced, at_ms),
            KeyCode::Char('?') => self.open_help(),
            _ => return InputResult::Ignored,
        }
        InputResult::Changed
    }
}

// ---------------------------------------------------------------------------
// The view model: grouped tree, display states and resource ownership
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    Working,
    Waiting,
    Shell,
    Idle,
    Suspended,
    Quiet,
    Unknown,
}

impl From<Activity> for Shown {
    fn from(activity: Activity) -> Self {
        match activity {
            Activity::Working => Self::Working,
            Activity::Waiting => Self::Waiting,
            Activity::Shell => Self::Shell,
            Activity::Idle => Self::Idle,
            Activity::Suspended => Self::Suspended,
            Activity::Unknown => Self::Unknown,
        }
    }
}

/// Whether a time is known and long ago.
fn is_long_ago(at: Option<u64>, at_ms: u64) -> bool {
    at.is_some_and(|at| at_ms.saturating_sub(at) >= QUIET_AFTER_MS)
}

/// The newest record of an agent: what it did, or a model call or output that
/// was counted. Unknown where what it did last is.
fn recorded_at(agent: &Agent) -> Option<u64> {
    let (last, usage) = (agent.last_activity_ms?, &agent.usage);
    let counted = usage.observed_at_ms.max(usage.context_observed_at_ms);
    counted.max(Some(last))
}

impl Shown {
    fn of(agent: &Agent, at_ms: u64) -> Self {
        match agent.activity {
            // Display only: liveness and counts of verified rows never change.
            Activity::Working | Activity::Unknown
                if agent.liveness == Liveness::Reported
                    && is_long_ago(agent.last_activity_ms, at_ms) =>
            {
                Self::Quiet
            }
            activity => activity.into(),
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Shell => "shell",
            Self::Idle => "idle",
            Self::Suspended => "suspended",
            Self::Quiet => "quiet",
            Self::Unknown => "unknown",
        }
    }
    fn glyph(self) -> &'static str {
        match self {
            Self::Working => "⠹",
            Self::Waiting => "◆",
            Self::Shell => "❯",
            Self::Idle => "○",
            Self::Suspended => "‖",
            Self::Quiet => "…",
            Self::Unknown => "?",
        }
    }
    fn role(self) -> Role {
        match self {
            Self::Working => Role::Green,
            Self::Waiting => Role::Yellow,
            Self::Shell => Role::Accent,
            Self::Idle => Role::Dim,
            Self::Suspended => Role::Purple,
            Self::Quiet => Role::Orange,
            Self::Unknown => Role::Shade,
        }
    }
}

#[derive(Clone, Debug)]
struct GroupRow {
    provider: Provider,
    profile: String,
    home_id: String,
    sessions: usize,
    subagents: usize,
    /// Processes that host several of this group's rows. The group's header
    /// line carries the first one; each further one gets a [`Row::Host`].
    hosts: Vec<ProcessKey>,
}

#[derive(Clone, Debug)]
enum Row {
    Group(GroupRow),
    /// A group's second or later shared host, on its own line under the
    /// group's header.
    Host(Provider, ProcessKey),
    Agent(AgentRow),
    Gap,
}

impl Row {
    fn is_group(&self) -> bool {
        matches!(self, Self::Group(_))
    }
}

/// Where a row's process numbers come from.
#[derive(Clone, Copy)]
enum Owned<'a> {
    /// The row alone owns its process.
    Own(Option<&'a ResourceUsage>),
    /// Several rows share one host; its numbers show once, on the group row.
    Hosted(ProcessKey),
    /// An in-process subagent of the row above.
    InParent,
}

/// The measurements and the process-owning rows they cover. A child
/// with its own process counts on that host. One running in its parent
/// adds neither a host nor a thread.
#[derive(Clone, Copy, Default)]
struct Host<'a> {
    usage: Option<&'a ResourceUsage>,
    first: Option<&'a Agent>,
    threads: usize,
}

struct View<'a> {
    s: &'a Snapshot,
    rows: Vec<Row>,
    shown: Vec<Shown>,
    /// Working, and silent like every agent below it, by agent index.
    silent: Vec<bool>,
    is_root: Vec<bool>,
    parent_owner: Vec<Option<ProcessKey>>,
    hosts: HashMap<ProcessKey, Host<'a>>,
    /// What each agent's SURFACE cell shows, by agent index.
    surface: Vec<Option<String>>,
    /// Ancestors kept in the tree only to show where a match belongs.
    parents_only: HashSet<usize>,
    agent_rows: usize,
    at_ms: u64,
}

impl<'a> View<'a> {
    fn build(s: &'a Snapshot, filter: &str, at_ms: u64) -> Self {
        let query = filter.trim().to_lowercase();
        let shown: Vec<Shown> = s.agents.iter().map(|a| Shown::of(a, at_ms)).collect();
        let parents = tree::parents(&s.agents);
        let recorded = |i: usize| recorded_at(&s.agents[i]);
        let heard = tree::with_ancestors(&parents, |i| !is_long_ago(recorded(i), at_ms));
        let silent = shown
            .iter()
            .zip(heard)
            .map(|(&shown, heard)| shown == Shown::Working && !heard)
            .collect();
        let is_root = parents.iter().map(Option::is_none).collect();
        let parent_owner: Vec<_> = parents
            .iter()
            .map(|parent| parent.map(|p| s.agents[p].owner))
            .collect();
        let mut hosts = HashMap::<ProcessKey, Host<'_>>::new();
        for resource in &s.resources {
            hosts.entry(resource.owner).or_default().usage = Some(resource);
        }
        for (index, agent) in s.agents.iter().enumerate() {
            if parent_owner[index] != Some(agent.owner) {
                let host = hosts.entry(agent.owner).or_default();
                host.first.get_or_insert(agent);
                host.threads += 1;
            }
        }
        // A child repeats no surface: it shows one only when it differs
        // from its parent's.
        let surface: Vec<Option<String>> = (0..s.agents.len())
            .map(|i| {
                let own = surface_text(s.agents[i].surface.as_deref())?;
                match parents[i] {
                    Some(p)
                        if surface_text(s.agents[p].surface.as_deref()).as_ref() == Some(&own) =>
                    {
                        None
                    }
                    _ => Some(own),
                }
            })
            .collect();

        // A group per home, in the order of `homes`, where PLAN lists the
        // accounts. A home that is not listed follows its provider's listed
        // homes, by label.
        let listed: HashMap<&str, usize> = s
            .homes
            .iter()
            .enumerate()
            .map(|(at, home)| (home.id.as_str(), at))
            .collect();
        let mut by_home = HashMap::<&str, Vec<usize>>::new();
        for (index, agent) in s.agents.iter().enumerate() {
            by_home.entry(&agent.home_id).or_default().push(index);
        }
        let mut groups: Vec<Vec<usize>> = by_home.into_values().collect();
        groups.sort_by_cached_key(|members| {
            let agent = &s.agents[members[0]];
            (
                agent.provider.index(),
                listed
                    .get(agent.home_id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX),
                agent.profile.as_str(),
                agent.home_id.as_str(),
            )
        });
        let sort_key = |&index: &usize| {
            (
                s.agents[index].started_at_ms.unwrap_or(u64::MAX),
                s.agents[index].id.as_str(),
            )
        };
        let mut rows = Vec::new();
        let mut ordered = tree::Tree::new(&s.agents, &parents, &shown, &query);
        let mut agent_rows = 0;
        for mut members in groups {
            members.sort_by_key(sort_key);
            let tree = ordered.group(&members);
            if tree.is_empty() {
                continue;
            }
            let provider = s.agents[members[0]].provider;
            let profile = s.agents[members[0]].profile.clone();
            let sessions = tree.iter().filter(|a| a.depth == 0).count();
            let mut hosts: Vec<ProcessKey> = tree
                .iter()
                .map(|a| s.agents[a.index].owner)
                .filter(|owner| hosts.get(owner).is_some_and(|host| host.threads >= 2))
                .collect();
            hosts.sort();
            hosts.dedup();
            agent_rows += tree.len();
            let more_hosts: Vec<Row> = hosts
                .iter()
                .skip(1)
                .map(|&host| Row::Host(provider, host))
                .collect();
            rows.push(Row::Group(GroupRow {
                provider,
                profile,
                home_id: s.agents[members[0]].home_id.clone(),
                sessions,
                subagents: tree.len() - sessions,
                hosts,
            }));
            rows.extend(more_hosts);
            rows.extend(tree.into_iter().map(Row::Agent));
        }
        Self {
            s,
            rows,
            shown,
            silent,
            is_root,
            parent_owner,
            hosts,
            surface,
            parents_only: ordered.parents_only,
            agent_rows,
            at_ms,
        }
    }

    /// Only direct matches are selectable. A visible ancestor may own
    /// other work and can be selected again after clearing the filter.
    fn selectable_agents(&self) -> impl DoubleEndedIterator<Item = (usize, &AgentRow)> {
        self.rows
            .iter()
            .enumerate()
            .filter_map(|(pos, row)| match row {
                Row::Agent(a) if !self.parents_only.contains(&a.index) => Some((pos, a)),
                _ => None,
            })
    }

    fn selectable(&self) -> impl DoubleEndedIterator<Item = (usize, &'a str)> {
        self.selectable_agents()
            .map(|(pos, a)| (pos, self.s.agents[a.index].id.as_str()))
    }

    fn match_count(&self) -> usize {
        self.agent_rows - self.parents_only.len()
    }

    /// The selectable rows shown waiting, in the table's order.
    fn waiting(&self) -> impl Iterator<Item = (usize, &'a str)> {
        self.selectable_agents()
            .filter(|(_, a)| self.shown[a.index] == Shown::Waiting)
            .map(|(pos, a)| (pos, self.s.agents[a.index].id.as_str()))
    }

    // Abbreviate the count first. A shorter prefix can buy a little
    // more room for the parent count before we have to drop it.
    fn filter_count(&self, preferred: usize, available: usize) -> String {
        let parents = self.parents_only.len();
        let hits = self.match_count();
        let total = self.s.agents.len();
        let extra = if parents > 0 {
            format!(" + {}", plural(parents, "parent", "parents"))
        } else {
            String::new()
        };
        let full = format!("{hits} of {total}{extra}");
        if full.len() <= preferred {
            return full;
        }
        let short = format!("{hits}/{total}");
        if short.len() + extra.len() <= available {
            format!("{short}{extra}")
        } else {
            short
        }
    }

    #[cfg(test)]
    fn selected_row(&self, id: Option<&String>) -> Option<usize> {
        let id = id?;
        self.rows
            .iter()
            .position(|row| matches!(row, Row::Agent(a) if &self.s.agents[a.index].id == id))
    }

    fn groups(&self) -> usize {
        self.rows.iter().filter(|row| row.is_group()).count()
    }

    fn host(&self, key: ProcessKey) -> Host<'a> {
        self.hosts.get(&key).copied().unwrap_or_default()
    }

    /// How long the row has been in a state that STATE dates: a turn, a wait
    /// for you or a command. LAST ACTIVITY dates the others.
    fn state_age(&self, index: usize) -> Option<u64> {
        matches!(
            self.shown[index],
            Shown::Working | Shown::Waiting | Shown::Shell
        )
        .then(|| lasted(self.s, &self.s.agents[index], self.at_ms))
        .flatten()
    }

    fn owned(&self, index: usize) -> Owned<'a> {
        let agent = &self.s.agents[index];
        let host = self.host(agent.owner);
        if self.parent_owner[index] == Some(agent.owner) {
            Owned::InParent
        } else if host.threads >= 2 {
            Owned::Hosted(agent.owner)
        } else {
            Owned::Own(host.usage)
        }
    }

    fn counts(&self) -> Counts {
        let mut counts = Counts::default();
        for (index, agent) in self.s.agents.iter().enumerate() {
            if self.is_root[index] {
                counts.agents += 1;
            } else {
                counts.subagents += 1;
            }
            if agent.liveness == Liveness::Reported {
                counts.reported += 1;
            }
            match self.shown[index] {
                Shown::Working => counts.working += 1,
                Shown::Waiting => counts.waiting += 1,
                Shown::Shell => counts.shell += 1,
                Shown::Idle => counts.idle += 1,
                Shown::Suspended => counts.suspended += 1,
                Shown::Quiet => counts.quiet += 1,
                Shown::Unknown => counts.unknown += 1,
            }
        }
        counts
    }
}

#[derive(Default, Debug)]
struct Counts {
    agents: usize,
    subagents: usize,
    reported: usize,
    working: usize,
    waiting: usize,
    shell: usize,
    idle: usize,
    suspended: usize,
    quiet: usize,
    unknown: usize,
}

/// A selection can outlive a session or a time-dependent match.
fn matching_agent<'a>(
    snapshot: &'a Snapshot,
    id: &str,
    filter: &str,
    at_ms: u64,
) -> Option<&'a Agent> {
    let agent = snapshot.agents.iter().find(|a| a.id == id)?;
    let query = filter.trim().to_lowercase();
    (query.is_empty() || matches_filter(agent, Shown::of(agent, at_ms), &query)).then_some(agent)
}

/// Every term must belong to this agent. Keep both the recorded strings and
/// the labels a user can copy from SURFACE, MODEL and LAST ACTIVITY.
fn matches_filter(agent: &Agent, shown: Shown, query: &str) -> bool {
    let labels = [
        agent.name.as_str(),
        agent.provider.label(),
        &agent.profile,
        &agent.conversation.session_id,
        agent.project.as_deref().unwrap_or_default(),
        agent.branch.as_deref().unwrap_or_default(),
        agent.worktree_of.as_deref().unwrap_or_default(),
        agent.model.as_deref().unwrap_or_default(),
        agent.effort.as_deref().unwrap_or_default(),
        agent.agent_type.as_deref().unwrap_or_default(),
        agent.surface.as_deref().unwrap_or_default(),
        agent.last_tool.as_deref().unwrap_or_default(),
        shown.label(),
        if agent.liveness == Liveness::Reported {
            "reported"
        } else {
            "verified"
        },
        &agent.owner.pid.to_string(),
        &surface_text(agent.surface.as_deref()).unwrap_or_default(),
        &agent
            .model
            .as_deref()
            .map(|m| model_text(agent, m))
            .unwrap_or_default(),
        &agent
            .last_tool
            .as_deref()
            .map(tool_label)
            .unwrap_or_default(),
    ]
    .join(" ")
    .to_lowercase();
    query.split_whitespace().all(|term| labels.contains(term))
}

// ---------------------------------------------------------------------------
// Text helpers
// ---------------------------------------------------------------------------

fn clean(value: &str) -> String {
    ttam_core::model::clean_text(value)
}

/// Cells one grapheme cluster takes when the buffer draws it, which skips
/// clusters with a control character.
fn gw(grapheme: &str) -> usize {
    if grapheme.contains(char::is_control) {
        0
    } else {
        usize::from(grapheme.cell_width())
    }
}

/// Cells `text` takes when drawn: the sum over its grapheme clusters, each
/// measured as the buffer measures it. A cluster such as `❤️` or a ZWJ
/// sequence can be wider than the sum of its characters.
fn tw(text: &str) -> usize {
    if text.is_ascii() {
        return text.bytes().filter(|b| !b.is_ascii_control()).count();
    }
    text.graphemes(true).map(gw).sum()
}

/// The longest start of `text` in at most `max` cells, cut between grapheme
/// clusters, and its width.
fn take_width(text: &str, max: usize) -> (String, usize) {
    let mut used = 0;
    let mut end = 0;
    for (index, grapheme) in text.grapheme_indices(true) {
        let width = gw(grapheme);
        if used + width > max {
            break;
        }
        used += width;
        end = index + grapheme.len();
    }
    (text[..end].to_owned(), used)
}

/// The longest end of `text` in at most `max` cells, cut between grapheme
/// clusters, and its width.
fn take_width_end(text: &str, max: usize) -> (String, usize) {
    let mut used = 0;
    let mut start = text.len();
    for (index, grapheme) in text.grapheme_indices(true).rev() {
        let width = gw(grapheme);
        if used + width > max {
            break;
        }
        used += width;
        start = index;
    }
    (text[start..].to_owned(), used)
}

/// Cut to `width` cells, ending in "…" when anything was removed.
fn truncate(text: &str, width: usize) -> String {
    if tw(text) <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let (cut, _) = take_width(text, width - 1);
    format!("{}…", cut.trim_end())
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    wrap_words(text.split_whitespace(), width)
}

fn wrap_words<'a>(words: impl Iterator<Item = &'a str>, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in words {
        let mut word = word.to_owned();
        loop {
            let need = tw(&word) + usize::from(!line.is_empty());
            if tw(&line) + need <= width {
                if !line.is_empty() {
                    line.push(' ');
                }
                line.push_str(&word);
                break;
            }
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                continue;
            }
            let (head, used) = take_width(&word, width);
            if used == 0 {
                break;
            }
            lines.push(head.clone());
            word = word[head.len()..].to_owned();
            if word.is_empty() {
                break;
            }
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

#[derive(Clone, Debug)]
struct Seg {
    text: String,
    style: Style,
}

fn seg(text: impl Into<String>, style: Style) -> Seg {
    Seg {
        text: text.into(),
        style,
    }
}

fn width_of(segs: &[Seg]) -> usize {
    segs.iter().map(|s| tw(&s.text)).sum()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Right,
    Center,
}

/// Exactly `width` cells: pad, or cut with an ellipsis in the cut segment's style.
fn fit(segs: Vec<Seg>, width: usize, align: Align) -> Vec<Span<'static>> {
    let total = width_of(&segs);
    let mut out = Vec::new();
    if total <= width {
        let pad = width - total;
        let (left, right) = match align {
            Align::Left => (0, pad),
            Align::Right => (pad, 0),
            Align::Center => (pad / 2, pad - pad / 2),
        };
        if left > 0 {
            out.push(Span::raw(" ".repeat(left)));
        }
        out.extend(segs.into_iter().map(|s| Span::styled(s.text, s.style)));
        if right > 0 {
            out.push(Span::raw(" ".repeat(right)));
        }
        return out;
    }
    if width == 0 {
        return out;
    }
    let budget = width - 1;
    let mut used = 0;
    let mut style = Style::default();
    for s in segs {
        let w = tw(&s.text);
        style = s.style;
        if used + w <= budget {
            used += w;
            out.push(Span::styled(s.text, s.style));
            continue;
        }
        let (part, _) = take_width(&s.text, budget - used);
        let part = part.trim_end().to_owned();
        used += tw(&part);
        if !part.is_empty() {
            out.push(Span::styled(part, s.style));
        }
        break;
    }
    out.push(Span::styled("…", style));
    used += 1;
    if used < width {
        out.push(Span::raw(" ".repeat(width - used)));
    }
    out
}

fn put(buf: &mut Buffer, x: u16, y: u16, width: usize, segs: Vec<Seg>, align: Align) {
    if width == 0 {
        return;
    }
    let line = Line::from(fit(segs, width, align));
    buf.set_line(x, y, &line, width as u16);
}

fn put_line(buf: &mut Buffer, x: u16, y: u16, width: usize, line: &Line<'_>) {
    if width > 0 {
        buf.set_line(x, y, line, width as u16);
    }
}

/// Compact age: `3s 18m 3h57 12h 1d3h 1d12h 12d`. Four cells at most, and
/// five from `1d10h` to `9d23h`.
pub(crate) fn age(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 36_000 {
        format!("{}h{:02}", s / 3600, s / 60 % 60)
    } else if s < 86_400 {
        format!("{}h", s / 3600)
    } else if s < 864_000 && s % 86_400 >= 3600 {
        format!("{}d{}h", s / 86_400, s % 86_400 / 3600)
    } else {
        format!("{}d", (s / 86_400).min(999))
    }
}

/// An age beside a state, in its largest unit: up to three cells for the
/// first hundred days, so that STATE keeps its width.
fn state_age(ms: u64) -> String {
    match ms / 1000 {
        s if s < 3600 => age(ms),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", (s / 86_400).min(999)),
    }
}

/// Only ages over a day need a wider column.
const AGE_MIN: usize = 4;

fn age_cells(ages: impl IntoIterator<Item = u64>) -> usize {
    ages.into_iter()
        .map(|ms| tw(&age(ms)))
        .fold(AGE_MIN, usize::max)
}

/// Token counts: `900 3.1k 64k 1.25M`.
fn tokens(value: u64) -> String {
    if value < 1_000 {
        value.to_string()
    } else if value < 9_950 {
        format!("{:.1}k", value as f64 / 1e3)
    } else if value < 999_500 {
        format!("{:.0}k", value as f64 / 1e3)
    } else if value < 9_995_000 {
        format!("{:.2}M", value as f64 / 1e6)
    } else if value < 99_950_000 {
        format!("{:.1}M", value as f64 / 1e6)
    } else {
        format!("{:.0}M", value as f64 / 1e6)
    }
}

/// Whole-number digits with thousands separators from five digits.
fn grouped_digits(digits: &str) -> String {
    let mut grouped = String::new();
    let long = digits.len() > 4;
    for (index, c) in digits.chars().enumerate() {
        if long && index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(c);
    }
    grouped
}

enum ContextForm {
    Cell,
    Full,
}

/// The original reading decides whether a rounded endpoint is exact.
fn whole_percent(rounded: u128, partial: bool) -> String {
    match rounded {
        0 if partial => "<1%".into(),
        100 if partial => ">99%".into(),
        _ => format!("{rounded}%"),
    }
}

fn context_share(used: u64, capacity: u64, form: ContextForm) -> String {
    // Round the ratio once, ties to even. For example, 109/200 * 100
    // in floating point lies just above 54.5, while 109 * 100/200 is exact.
    let scaled = u128::from(used) * 100;
    let window = u128::from(capacity);
    let whole = scaled / window;
    let twice = 2 * (scaled % window);
    let rounded = whole + u128::from(twice > window || (twice == window && whole % 2 == 1));
    let cell = matches!(form, ContextForm::Cell);
    match rounded {
        100 if used > capacity => if cell { ">1×" } else { ">100%" }.into(),
        1000.. if cell => ">9×".into(),
        _ => whole_percent(rounded, used > 0 && used < capacity),
    }
}

fn context_counts(used: u64, capacity: u64) -> (String, String) {
    let (value, limit) = (tokens(used), tokens(capacity));
    if used != capacity && value == limit {
        (
            grouped_digits(&used.to_string()),
            grouped_digits(&capacity.to_string()),
        )
    } else {
        (value, limit)
    }
}

/// The window row can fall below the card. Keep the pair together,
/// leaving one cell for the ellipsis when the source runs long.
fn context_details(used: u64, capacity: u64, room: Option<usize>) -> (String, String) {
    let (value, limit) = context_counts(used, capacity);
    let share = context_share(used, capacity, ContextForm::Full);
    let mut reading = format!("{value} of {limit} ({share})");
    if let Some(width) = room
        && reading.len() >= width
    {
        reading = format!("{value}/{limit} ({share})");
        if reading.len() >= width {
            reading = format!("{used}/{capacity} {share}");
        }
        if reading.len() >= width {
            let (left, right) = (table_tokens(used), table_tokens(capacity));
            reading = if used != capacity && left == right {
                format!("{share} of {right}")
            } else {
                let short = context_share(used, capacity, ContextForm::Cell);
                format!("{left}/{right} ({short})")
            };
        }
    }
    (reading, limit)
}

fn out_tokens(value: u64) -> String {
    if value >= 1_000_000 {
        format!("+{:.1}M", value as f64 / 1e6)
    } else {
        format!("+{}", tokens(value))
    }
}

/// Memory: `95M 1.1G`.
fn bytes(value: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let mb = value as f64 / MB;
    if (1..1024).contains(&value) {
        "<1K".into()
    } else if mb < 1.0 && value > 0 {
        format!("{}K", value / 1024)
    } else if mb < 1000.0 {
        format!("{mb:.0}M")
    } else {
        format!("{:.1}G", mb / 1024.0)
    }
}

fn percent(value: f32) -> String {
    let value = value.max(0.0);
    if value == 0.0 {
        "0.0".into()
    } else if value < 0.05 {
        "<0.1".into()
    } else if value < 100.0 {
        format!("{value:.1}")
    } else {
        format!("{value:.0}")
    }
}

/// A CPU rate with its unit, or `—` while no rate is known.
fn cpu_text(cpu: Option<f32>) -> String {
    cpu.map_or_else(|| "—".into(), |cpu| format!("{}%", percent(cpu)))
}

/// A missing rate makes the total unknown. A partial sum would read as the whole.
fn total_cpu(rates: impl Iterator<Item = Option<f32>>) -> Option<f32> {
    rates.map(|rate| rate.map(|cpu| cpu.max(0.0))).sum()
}

/// `claude-opus-5-5` → `opus-5.5`; dates drop, `[1m]` stays.
fn short_model(model: &str) -> String {
    let model = clean(model);
    let (base, suffix) = match model.find('[') {
        Some(index) => (&model[..index], &model[index..]),
        None => (model.as_str(), ""),
    };
    let base = base.strip_prefix("claude-").unwrap_or(base);
    let parts: Vec<&str> = base
        .split('-')
        .filter(|part| !(part.len() == 8 && part.chars().all(|c| c.is_ascii_digit())))
        .collect();
    let mut out: Vec<String> = Vec::new();
    let mut index = 0;
    while index < parts.len() {
        let part = parts[index];
        let numeric =
            |p: &str| !p.is_empty() && p.len() <= 2 && p.chars().all(|c| c.is_ascii_digit());
        if numeric(part) && parts.get(index + 1).is_some_and(|next| numeric(next)) {
            out.push(format!("{part}.{}", parts[index + 1]));
            index += 2;
        } else {
            out.push(part.to_owned());
            index += 1;
        }
    }
    format!("{}{suffix}", out.join("-"))
}

fn short_effort(effort: &str) -> String {
    match effort.trim() {
        "medium" => "med".into(),
        "minimal" => "min".into(),
        other => clean(other),
    }
}

/// Map raw provider surfaces to readable tags. `cli` is the default and hidden.
fn surface_tag(surface: Option<&str>) -> Option<String> {
    let raw = surface?.trim();
    let lower = raw.to_lowercase();
    let tag = match lower.as_str() {
        "" | "cli" | "tui" | "terminal" => return None,
        "t3-code" | "t3code" | "t3" => "T3 Code".into(),
        "vscode" | "vs-code" | "claude-vscode" | "vscode-extension" => "VS Code".into(),
        "exec" => "exec".into(),
        "app-server" | "app_server" | "appserver" => "app-server".into(),
        "mcp" => "MCP".into(),
        "desktop" | "claude-desktop" | "codex-desktop" => "Desktop".into(),
        "jetbrains" => "JetBrains".into(),
        "workflow" => "workflow".into(),
        "background" => "background".into(),
        other if other.starts_with("sdk") => "SDK".into(),
        _ => truncate(&clean(raw), 12),
    };
    Some(tag)
}

/// A surface as the SURFACE column shows it: its tag, `CLI` for a terminal,
/// and None while it is unknown.
fn surface_text(surface: Option<&str>) -> Option<String> {
    let raw = surface.map(str::trim).filter(|raw| !raw.is_empty())?;
    Some(surface_tag(Some(raw)).unwrap_or_else(|| "CLI".into()))
}

fn surface_label(surface: Option<&str>) -> String {
    surface_text(surface).unwrap_or_else(|| "—".into())
}

/// `mcp__server__tool` → `server·tool`; Codex item types → short verbs.
fn tool_label(tool: &str) -> String {
    let tool = tool.trim();
    if let Some(rest) = tool.strip_prefix("mcp__") {
        let parts: Vec<&str> = rest.split("__").filter(|p| !p.is_empty()).collect();
        if parts.len() >= 2 {
            return clean(&format!("{}·{}", parts[0], parts[parts.len() - 1]));
        }
    }
    match tool {
        "commandExecution" => "shell".into(),
        "fileChange" => "edit".into(),
        "mcpToolCall" => "mcp".into(),
        "dynamicToolCall" => "tool".into(),
        "webSearch" => "web".into(),
        "imageView" => "image".into(),
        "collabAgentToolCall" => "agent".into(),
        other => clean(other),
    }
}

/// What PROJECT names: a worktree by the repository it is of, as its branch
/// tells it from the others, and every other folder by itself.
fn project_of(agent: &Agent) -> Option<&str> {
    let of = agent.worktree_of.as_deref();
    of.filter(|_| agent.branch.is_some())
        .or(agent.project.as_deref())
}

/// Home-shortened path, cut in the middle to fit `width`, so its beginning
/// and its end both stay. See [`cut_path`].
fn short_path(path: &str, home: Option<&str>, width: usize) -> String {
    let mut path = clean(path);
    if let Some(home) = home.filter(|h| !h.is_empty()) {
        let trimmed = home.trim_end_matches(['/', '\\']);
        // Windows paths compare without case: a provider can write the
        // drive letter in either case.
        let windows = trimmed.contains('\\');
        let same = |a: &str, b: &str| {
            if windows {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            }
        };
        if same(&path, trimmed) {
            path = "~".into();
        } else if let Some(rest) = path
            .get(..trimmed.len())
            .filter(|start| same(start, trimmed))
            .map(|_| &path[trimmed.len()..])
            .filter(|rest| rest.starts_with(['/', '\\']))
        {
            path = format!("~{rest}");
        }
    }
    cut_path(&path, width)
}

/// A path in at most `width` cells. One that does not fit loses components
/// from its middle, replaced by `…`: it keeps the first component (`~` or the
/// root), then adds components from the start and from the end in turn while
/// they fit, the start first, so `~/Projects/…/docs/reference`. Both `/` and
/// `\` separate components. When even the first and the last component do
/// not fit, the last component stays whole after as much of the first as
/// fits. Only when the last component alone is too long is the
/// whole path cut once in its middle. There is never more than one `…`.
fn cut_path(path: &str, width: usize) -> String {
    if tw(path) <= width {
        return path.to_owned();
    }
    // A trailing separator names no component.
    let body = match path.trim_end_matches(['/', '\\']) {
        "" => path,
        trimmed => trimmed,
    };
    let mut parts: Vec<&str> = Vec::new();
    let mut seps: Vec<char> = Vec::new();
    let mut start = 0;
    for (index, c) in body.char_indices() {
        if c == '/' || c == '\\' {
            parts.push(&body[start..index]);
            seps.push(c);
            start = index + c.len_utf8();
        }
    }
    parts.push(&body[start..]);
    let n = parts.len();
    // The first `head` components with the separator after each, the cut,
    // and the last `tail` components with the separators between them.
    let candidate = |head: usize, tail: usize| {
        let mut out = String::new();
        for index in 0..head {
            out.push_str(parts[index]);
            out.push(seps[index]);
        }
        out.push('…');
        out.push(seps[n - tail - 1]);
        for index in n - tail..n {
            out.push_str(parts[index]);
            if index + 1 < n {
                out.push(seps[index]);
            }
        }
        out
    };
    let fits = |head: usize, tail: usize| head + tail < n && tw(&candidate(head, tail)) <= width;
    if n >= 3 && fits(1, 1) {
        let (mut head, mut tail) = (1, 1);
        let (mut more_head, mut more_tail) = (true, true);
        while more_head || more_tail {
            if more_head {
                if fits(head + 1, tail) {
                    head += 1;
                } else {
                    more_head = false;
                }
            }
            if more_tail {
                if fits(head, tail + 1) {
                    tail += 1;
                } else {
                    more_tail = false;
                }
            }
        }
        return candidate(head, tail);
    }
    // No separator cut fits. When the last component fits whole, it keeps
    // the end after as much of the first component as fits, so `~…/last`.
    // Otherwise one cut in the middle of the whole path.
    if n >= 2 {
        let last = parts[n - 1];
        let front = &body[..body.len() - last.len() - seps[n - 2].len_utf8()];
        if let Some(room) = width.checked_sub(tw(last) + 2) {
            let (start, _) = take_width(front, room);
            return format!("{start}…{}{last}", seps[n - 2]);
        }
    }
    cut_middle(body, width)
}

/// Text in at most `width` cells: when it does not fit, its middle becomes
/// `…` and the end keeps the larger half.
fn cut_middle(text: &str, width: usize) -> String {
    if tw(text) <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let keep = width - 1;
    let (head, used) = take_width(text, keep / 2);
    let (tail, _) = take_width_end(&text[head.len()..], keep - used);
    format!("{head}…{tail}")
}

/// The mark of a working row, in the cell that a frame drew it in.
#[derive(Debug)]
struct Spinner {
    x: u16,
    y: u16,
    cell: Cell,
    phase: u64,
}

/// Where in its turn a row's spinner is, so that rows do not turn as one.
fn spinner_phase(agent: &Agent) -> u64 {
    agent.id.bytes().fold(0u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn spinner(phase: u64, at_ms: u64) -> &'static str {
    SPINNER[((at_ms / 100).wrapping_add(phase) % SPINNER.len() as u64) as usize]
}

/// Draw the whole window. The spinners are written once more after it: ratatui
/// leaves out a cell that is as in its last frame, and does not know that the
/// spinner has turned since.
fn draw_whole<B: Backend>(
    terminal: &mut Terminal<B>,
    snapshot: &Snapshot,
    state: &mut UiState,
    ctx: &ViewContext,
    at_ms: u64,
) -> Result<(), B::Error> {
    if state.visible.size.is_none() {
        // Autoresize compares only the final dimensions. A shrink and
        // restore between draws can still erase unchanged cells.
        terminal.resize(terminal.size()?.into())?;
    }
    terminal.draw(|frame| {
        let area = frame.area();
        draw(frame.buffer_mut(), area, snapshot, state, ctx, at_ms);
    })?;
    state.presented(Instant::now());
    turn(terminal.backend_mut(), &mut state.spinners, at_ms)
}

/// Turn the spinners of the last frame. Nothing else in it moves within a
/// second, so a session at work costs its one cell and not a whole frame.
fn turn<B: Backend>(backend: &mut B, spinners: &mut [Spinner], at_ms: u64) -> Result<(), B::Error> {
    if spinners.is_empty() {
        return Ok(());
    }
    for s in &mut *spinners {
        s.cell.set_symbol(spinner(s.phase, at_ms));
    }
    backend.draw(spinners.iter().map(|s| (s.x, s.y, &s.cell)))?;
    backend.flush()
}

/// CPU history, newest on the right, scaled to at least 25%. Cells above the
/// lowest level take `role`; flat ones sit on the track, so an idle session
/// does not draw a colored line under the row above.
fn sparkline(values: &[f32], width: usize, role: Role, t: Theme) -> Vec<Seg> {
    let values = &values[values.len().saturating_sub(width)..];
    let top = values.iter().copied().fold(25.0f32, f32::max);
    scaled_sparkline(values, top, role, t)
}

fn scaled_sparkline(values: &[f32], top: f32, role: Role, t: Theme) -> Vec<Seg> {
    values
        .iter()
        .map(|&v| {
            let level = ((v.max(0.0) / top) * (SPARK.len() - 1) as f32).round() as usize;
            let level = level.min(SPARK.len() - 1);
            let role = if level == 0 { Role::Track } else { role };
            seg(SPARK[level].to_string(), t.s(role))
        })
        .collect()
}

fn group_title(provider: Provider, profile: &str) -> String {
    let base = provider.spec().title;
    if provider.is_default_label(profile) {
        base.into()
    } else {
        format!("{base} · {}", clean(profile))
    }
}

/// Only what was observed: a coverage note in the same snapshot may say that
/// a session was not reached.
fn no_sessions() -> String {
    format!(
        "No {} session found.",
        ttam_core::providers::joined(|spec| spec.label, "or")
    )
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

// ---------------------------------------------------------------------------
// Top-level drawing
// ---------------------------------------------------------------------------

fn panel_body(area: Rect) -> Rect {
    Rect::new(area.x, area.y + 1, area.width, area.height - 2)
}

/// Up to 40 columns or 12 lines the table has no border and no panes.
fn compact_layout(size: Size) -> bool {
    size.width <= 40 || size.height <= 12
}

/// The single renderer behind the live view, exports and golden tests.
fn draw(
    buf: &mut Buffer,
    area: Rect,
    snapshot: &Snapshot,
    state: &mut UiState,
    ctx: &ViewContext,
    at_ms: u64,
) {
    let size = area.as_size();
    if state.check_size(size) {
        state.visible.size = Some(size);
        state.visible.controls = (!minimum(size)).then(Exposure::default);
    }
    // Set again below only when this frame shows the whole kill dialog.
    let kill_shown = state.visible.confirmation.take();
    // Before the first collection no frame can show what it brings, so the
    // first pass asks as if its usage were shown.
    state.usage_drawn = snapshot.generation == 0;
    state.spinners.clear();
    if area.width == 0 || area.height == 0 {
        return;
    }
    if state
        .message
        .as_ref()
        .is_some_and(|(_, until, _)| *until <= at_ms)
    {
        state.message = None;
    }
    // A reported session can turn quiet between collections.
    if !state.filter.is_empty() {
        state.reconcile_selection(snapshot, at_ms);
    }
    let view = View::build(snapshot, &state.filter, at_ms);
    // Below five lines no table row fits under the bars and the header.
    if state.visible.controls.is_none() {
        draw_minimum(buf, area, &view, ctx, state);
        return;
    }
    let compact = compact_layout(size);
    draw_summary(
        buf,
        Rect::new(area.x, area.y, area.width, 1),
        &view,
        ctx,
        state,
        compact,
    );
    let body = panel_body(area);
    let mut settings_action = None;
    if state.help {
        // A hidden panel must keep the last page the reader actually saw.
        draw_help(buf, body, state, ctx);
        state.usage_drawn = false;
    } else {
        let fit_check = state.fit_check.take();
        if fit_check.is_some() {
            state.pane_hint = None;
        }
        state.placed = None;
        if state.settings.open {
            settings_action = settings::draw_settings(buf, body, state, ctx);
        } else if state.panel != Panel::None {
            draw_panel(buf, body, &view, state, ctx, at_ms, compact);
        } else if compact {
            // No panes here, and a selection here is the whole point:
            // only a pane turned on says it needs room.
            if let Some(pane) = fit_check.filter(|&pane| pane != Pane::Details) {
                state.pane_hint = Some((
                    pane,
                    pane_space_hint(pane, "needs a larger window"),
                    at_ms + 5_000,
                ));
            }
            state.placed = Some(Pane::ALL.map(|pane| pane == Pane::Agents));
            draw_table(buf, body, &view, state, ctx, at_ms, false, false)
        } else {
            draw_dashboard(buf, body, &view, state, ctx, at_ms, fit_check);
        }
    }
    state.pane_hint.take_if(|(pane, _, until)| {
        *until <= at_ms || state.placed.is_none_or(|placed| placed[*pane as usize])
    });
    let dashboard = state.on_dashboard();
    state.none_waits.take_if(|until| {
        *until <= at_ms
            || !dashboard
            || state.message.is_some()
            || state.usage_hint.is_some()
            || state.pane_hint.is_some()
            || view.waiting().next().is_some()
    });
    // The footer says so when the window cannot show the whole dialog.
    let kill = state
        .kill
        .as_ref()
        .and_then(|dialog| kill_layout(area, dialog, state.demo, state.graceful, ctx, at_ms));
    if kill.is_some() {
        state.visible.confirmation = Some(kill_shown.unwrap_or_default());
    }
    draw_footer(
        buf,
        Rect::new(area.x, area.y + area.height - 1, area.width, 1),
        &view,
        state,
        ctx,
        compact,
        settings_action,
    );
    if let Some((rect, lines)) = kill {
        draw_kill(buf, area, rect, &lines, ctx);
    }
    // A dialog may stand on rows, and a selected one has another ground.
    state.spinners.retain_mut(|s| {
        s.cell = buf[(s.x, s.y)].clone();
        s.cell.symbol() == spinner(s.phase, at_ms)
    });
}

fn draw_minimum(buf: &mut Buffer, area: Rect, view: &View<'_>, ctx: &ViewContext, state: &UiState) {
    let counts = view.counts();
    let width = area.width as usize;
    let tag = format!("{}·{}▸", counts.agents, counts.working);
    let room = width.saturating_sub(tw(&tag) + 1);
    let counts_fit = view.s.generation > 0 && room >= 5;
    // A read can shorten its subject. Leave the age of a stale scan
    // intact before spending the rest of the line on counts.
    let available = if counts_fit && ctx.waiting.is_some() {
        room
    } else {
        width
    };
    let mut parts = Vec::new();
    if let Some(status) = short_status(view, ctx, available, false) {
        if counts_fit && tw(&status.text) <= room {
            parts.push(seg(format!("{tag} "), ctx.theme.s(Role::Bright)));
        }
        parts.push(status);
    } else {
        let text = [
            format!("{APP_TITLE} {tag}"),
            format!("◆ {tag}"),
            tag,
            "enlarge".into(),
            "◆".into(),
        ]
        .into_iter()
        .find(|candidate| tw(candidate) <= width)
        .unwrap_or_default();
        parts.push(seg(text, ctx.theme.s(Role::Bright)));
    }
    put(buf, area.x, area.y, width, parts, Align::Left);
    let (key, action) = if state.kill.is_some() && width >= 15 {
        ("Esc", " cancel kill")
    } else if state.kill.is_some() || state.taking_text() {
        ("Esc", if state.searching { " clear" } else { " cancel" })
    } else if state.settings.quitting() {
        ("q", " quit now")
    } else {
        ("q", " quit")
    };
    if area.height < 2 || width < key.len() {
        return;
    }
    let mut hint = vec![seg(key, ctx.theme.s(Role::Bright))];
    let used = key.len() + action.len();
    if used <= width {
        hint.push(seg(action, ctx.theme.s(Role::Dim)));
        let more = if state.settings.saving() {
            " · saving"
        } else {
            " · needs 20×5"
        };
        if used + tw(more) <= width {
            hint.push(seg(more, ctx.theme.s(Role::Dim)));
        }
    }
    put(
        buf,
        area.x,
        area.y + area.height - 1,
        width,
        hint,
        Align::Left,
    );
}

// ---------------------------------------------------------------------------
// Summary line
// ---------------------------------------------------------------------------

/// One `label value` pair in the summary bar.
struct Stat {
    key: &'static str,
    label: &'static str,
    /// The label when space runs out; empty leaves the bare value.
    short: &'static str,
    /// The state glyph that replaces `short` in the last resort, attached to
    /// the value (`⠹5`); empty leaves the bare value.
    glyph: &'static str,
    value: String,
    style: Style,
}

/// What the summary bar gives up, in order, until it fits. Agents, working,
/// waiting and collection status always stay. `gap` narrows the spacing between
/// groups from 3 to 2 when the layout adds no spacing, and `tight` to 1, `clock` shortens it to HH:MM, `short`
/// abbreviates the count labels from the right, and `dot` keeps only the
/// status dot for a fresh snapshot. Rarely nonzero counts go before CPU and memory.
/// Before replacing `work` and `wait` with glyphs (`⠹5 ◆2`), lose the ◆
/// mark and shorten a stalled read to its time and subject.
const SUMMARY_DROPS: [&str; 19] = [
    "brand",
    "host",
    "load",
    "gap",
    "unknown",
    "quiet",
    "mem",
    "shell",
    "idle",
    "cpu",
    "subagents",
    "suspended",
    "clock",
    "short",
    "dot",
    "tight",
    "mark",
    "brief",
    "glyphs",
];

/// Inset of the summary and footer bars on both sides: two columns when
/// cards are drawn, one otherwise.
fn bar_margin(width: usize, compact: bool) -> usize {
    if !compact && width >= 60 { 2 } else { 1 }
}

/// The top bar: `◆   agents 10   working 5   …   │   cpu 34.0%   mem 2.1G
/// load …` on the left, host and clock on the right, with generous gaps that
/// narrow before anything is dropped. `spacing` widens every gap, and with
/// it the gaps stay that wide until the last-resort tight one.
fn draw_summary(
    buf: &mut Buffer,
    rect: Rect,
    view: &View<'_>,
    ctx: &ViewContext,
    state: &UiState,
    compact: bool,
) {
    let width = rect.width as usize;
    let layout = (compact, usize::from(state.layout.spacing));
    let (mut l, mut r, gap) = summary(view, ctx, view.at_ms, layout, width);
    if width_of(&l) + gap + width_of(&r) > width
        && let Some((inset, counts)) = l.split_first_mut()
    {
        // Lay out the warning before the margins. An extra row can
        // widen both margins and must not hide a name that already fit.
        let left = width_of(counts) + if counts.is_empty() { 0 } else { gap };
        let spare = width.saturating_sub(left);
        if let Some(status) = short_status(view, ctx, spare, state.on_dashboard()) {
            let padding =
                (2 * bar_margin(width, compact)).min(spare.saturating_sub(tw(&status.text)));
            inset.text = " ".repeat(padding / 2);
            r = vec![
                status,
                seg(" ".repeat(padding.div_ceil(2)), Style::default()),
            ];
        }
    }
    let rw = width_of(&r).min(width);
    let lw = width.saturating_sub(rw + 1);
    put(buf, rect.x, rect.y, lw, l, Align::Left);
    put(
        buf,
        rect.x + (width - rw) as u16,
        rect.y,
        rw,
        r,
        Align::Right,
    );
}

/// A warning even without the full clock or colour. The mark alone is
/// the last resort for a one-cell window or unusually large counts.
fn short_status(view: &View<'_>, ctx: &ViewContext, room: usize, show_key: bool) -> Option<Seg> {
    if let Some(stall) = &ctx.waiting {
        let text = short_wait(stall, view.at_ms, room, show_key);
        return Some(seg(text, ctx.theme.bold(Role::Yellow)));
    }
    if !is_stale(view.s, view.at_ms, ctx.interval) {
        return None;
    }
    let elapsed = view.at_ms.saturating_sub(view.s.captured_at_ms);
    let status = format!("stale {}", age(elapsed));
    let text = if tw(&status) <= room {
        &status
    } else if room >= 5 {
        "stale"
    } else {
        "!"
    };
    Some(seg(text, ctx.theme.bold(Role::Red)))
}

/// Keep the elapsed time and point to the full subject when the
/// dashboard accepts C and the name itself would be cut.
fn short_wait(stall: &ttam_core::watch::Stall, at_ms: u64, room: usize, show_key: bool) -> String {
    let elapsed = at_ms.saturating_sub(stall.since_ms);
    let time = format!("◌ {}s", elapsed / 1000);
    let subject = clean(&stall.subject);
    if tw(&time) + 1 + tw(&subject) <= room {
        return format!("{time} {subject}");
    }
    let key = if show_key { " · C" } else { "" };
    let name = room.saturating_sub(tw(&time) + 1 + tw(key));
    if name >= 8 {
        return format!("{time} {}{key}", cut_middle(&subject, name));
    }
    if tw(&time) + tw(key) <= room {
        return format!("{time}{key}");
    }
    let key = if show_key && room >= 3 { " C" } else { "" };
    let small = format!("◌{}{key}", state_age(elapsed));
    if tw(&small) <= room {
        small
    } else {
        format!("◌{key}")
    }
}

/// The top bar's left and right parts and the gap between its items. The
/// terminal can shorten a collection warning further at the smallest size.
fn summary(
    view: &View<'_>,
    ctx: &ViewContext,
    at_ms: u64,
    (compact, spacing): (bool, usize),
    width: usize,
) -> (Vec<Seg>, Vec<Seg>, usize) {
    let t = ctx.theme;
    let s = view.s;
    let c = view.counts();
    let collecting = s.generation == 0;
    let margin = bar_margin(width, compact);
    let stat = |key, label, short, value: String, style| Stat {
        key,
        label,
        short,
        glyph: match key {
            "working" => Shown::Working.glyph(),
            "waiting" => Shown::Waiting.glyph(),
            _ => "",
        },
        value,
        style,
    };
    let mut counts: Vec<Stat> = Vec::new();
    if !collecting {
        counts.push(stat(
            "agents",
            "agents",
            "",
            c.agents.to_string(),
            t.bold(Role::Bright),
        ));
        counts.push(stat(
            "working",
            "working",
            "work",
            c.working.to_string(),
            if c.working > 0 {
                t.bold(Role::Green)
            } else {
                t.s(Role::Bright)
            },
        ));
        if c.waiting > 0 {
            counts.push(stat(
                "waiting",
                "waiting",
                "wait",
                c.waiting.to_string(),
                t.bold(Role::Yellow),
            ));
        }
        if c.shell > 0 {
            counts.push(stat(
                "shell",
                "shell",
                "sh",
                c.shell.to_string(),
                t.s(Role::Accent),
            ));
        }
        counts.push(stat(
            "idle",
            "idle",
            "idle",
            c.idle.to_string(),
            t.s(Role::Bright),
        ));
        if c.suspended > 0 {
            counts.push(stat(
                "suspended",
                "suspended",
                "susp",
                c.suspended.to_string(),
                t.s(Role::Purple),
            ));
        }
        if c.quiet > 0 {
            counts.push(stat(
                "quiet",
                "quiet",
                "quiet",
                c.quiet.to_string(),
                t.s(Role::Orange),
            ));
        }
        if c.unknown > 0 {
            counts.push(stat(
                "unknown",
                "unknown",
                "unk",
                c.unknown.to_string(),
                t.s(Role::Subtle),
            ));
        }
        counts.push(stat(
            "subagents",
            "subagents",
            "sub",
            c.subagents.to_string(),
            t.s(Role::Bright),
        ));
    }
    let mut resources: Vec<Stat> = Vec::new();
    if !s.resources.is_empty() {
        let cpu = total_cpu(s.resources.iter().map(|r| r.cpu_percent));
        let mem = s
            .resources
            .iter()
            .map(|r| r.rss_bytes)
            .fold(0, u64::saturating_add);
        resources.push(stat(
            "cpu",
            "cpu",
            "cpu",
            cpu_text(cpu),
            t.s(if cpu.is_some() {
                Role::Text
            } else {
                Role::Shade
            }),
        ));
        resources.push(stat("mem", "mem", "mem", bytes(mem), t.s(Role::Text)));
    }
    if let Some(load) = s.load_average {
        resources.push(stat(
            "load",
            "load",
            "load",
            format!("{:.2} {:.2} {:.2}", load[0], load[1], load[2]),
            t.s(Role::Text),
        ));
    }
    let host = truncate(&clean(s.host.trim()), 30);
    let stale = is_stale(s, at_ms, ctx.interval);
    let stalled = ctx
        .waiting
        .as_ref()
        .map(|stall| seg(format!("◌ {}", waiting(stall, at_ms)), t.bold(Role::Yellow)));
    // Only the live clock can shrink to a dot. Keep stale legible in mono.
    let status = |mode: u8| -> Vec<Seg> {
        if let Some(stall) = &stalled {
            vec![stall.clone()]
        } else if collecting {
            vec![seg("◌ collecting…", t.s(Role::Dim))]
        } else if stale {
            let text = format!("● stale {}", age(at_ms.saturating_sub(s.captured_at_ms)));
            vec![seg(text, t.bold(Role::Red))]
        } else {
            let mut segs = vec![seg("●", t.s(Role::Green))];
            let time = clock(at_ms, ctx.utc_offset_s);
            match mode {
                0 => segs.push(seg(format!(" {time}"), t.bold(Role::Bright))),
                1 => segs.push(seg(format!(" {}", &time[..5]), t.bold(Role::Bright))),
                _ => {}
            }
            segs
        }
    };
    let render = |level: usize, shortened: usize, inset: usize| {
        let dropped = |key: &str| SUMMARY_DROPS[..level].contains(&key);
        // Extra spacing keeps the wide gap until the tight one.
        let gap = if dropped("tight") {
            1
        } else if dropped("gap") && spacing == 0 {
            2
        } else {
            3 + spacing
        };
        let space = || seg(" ".repeat(gap), Style::default());
        let glyphs = dropped("glyphs");
        let pair = |stat: &Stat, label: &str| {
            if glyphs && !stat.glyph.is_empty() {
                return vec![seg(format!("{}{}", stat.glyph, stat.value), stat.style)];
            }
            let mut segs = Vec::new();
            if !label.is_empty() {
                segs.push(seg(format!("{label} "), t.s(Role::Dim)));
            }
            segs.push(seg(stat.value.clone(), stat.style));
            segs
        };
        let mark = !dropped("mark");
        let mut l = vec![seg(" ".repeat(inset), Style::default())];
        if mark {
            l.push(seg("◆", t.s(Role::Accent)));
        }
        if !dropped("brand") {
            l.push(seg(" ", Style::default()));
            l.push(seg(APP_TITLE, t.bold(Role::Bright)));
        }
        let shown: Vec<&Stat> = counts.iter().filter(|st| !dropped(st.key)).collect();
        let first_short = shown.len().saturating_sub(shortened);
        for (index, st) in shown.iter().enumerate() {
            // Without the ◆ the first count follows the margin directly.
            if mark || index > 0 {
                l.push(space());
            }
            l.extend(pair(
                st,
                if index >= first_short {
                    st.short
                } else {
                    st.label
                },
            ));
        }
        let extra: Vec<&Stat> = resources.iter().filter(|st| !dropped(st.key)).collect();
        if !extra.is_empty() {
            if !shown.is_empty() {
                l.push(space());
                l.push(seg("│", t.s(Role::Track)));
            }
            for st in extra {
                l.push(space());
                l.extend(pair(st, st.label));
            }
        }
        let mut r = Vec::new();
        if !host.is_empty() && !dropped("host") {
            r.push(seg(host.clone(), t.s(Role::Dim)));
            r.push(space());
        }
        let mode = if dropped("dot") {
            2
        } else if dropped("clock") {
            1
        } else {
            0
        };
        if dropped("brief")
            && let Some(stall) = &ctx.waiting
        {
            let text = short_wait(stall, at_ms, usize::MAX, false);
            r.push(seg(text, t.bold(Role::Yellow)));
        } else {
            r.extend(status(mode));
        }
        r.push(seg(" ".repeat(inset), Style::default()));
        (l, r, gap)
    };
    let mut level = 0;
    let mut shortened = 0;
    loop {
        let (l, r, gap) = render(level, shortened, margin);
        let needed = width_of(&l) + gap + width_of(&r);
        if needed <= width {
            return (l, r, gap);
        }
        // Keep the compact bar's warning and labels when cards appear.
        if (stalled.is_some() || stale) && margin == 2 && needed <= width + 2 {
            return render(level, shortened, 1);
        }
        match SUMMARY_DROPS.get(level) {
            Some(&"short") if shortened < counts.len() => shortened += 1,
            Some(_) => level += 1,
            None => return (l, r, gap),
        }
    }
}

// ---------------------------------------------------------------------------
// Footer
// ---------------------------------------------------------------------------

fn draw_footer(
    buf: &mut Buffer,
    rect: Rect,
    view: &View<'_>,
    state: &UiState,
    ctx: &ViewContext,
    compact: bool,
    settings_action: Option<String>,
) {
    let t = ctx.theme;
    let s = view.s;
    let width = rect.width as usize;
    // (key, label, keep rank: lower drops first, of equals the first, and
    // u8::MAX stays)
    let mut keys: Vec<(String, String, u8)> = Vec::new();
    let mut can_shorten_exits = false;
    let mut right: Vec<Seg> = Vec::new();
    let mut right_short: Vec<Seg>;
    // Before the number of gaps: on the dashboard, the key that lists them.
    let mut gap_mark = seg("◐", t.s(Role::Yellow));
    // Its forms, the longest first.
    let hint = if state.none_waits.is_some() {
        let what = if state.filter.trim().is_empty() {
            "session"
        } else {
            "match"
        };
        // Not every provider records that it waits.
        let shown = format!("no {what} is shown waiting");
        Some(vec![shown, format!("no {what} waiting"), "◆0".into()])
    } else {
        settings_action
            .as_ref()
            .or_else(|| {
                state
                    .usage_hint
                    .as_ref()
                    .filter(|(_, until)| *until > view.at_ms)
                    .map(|(text, _)| text)
            })
            .or_else(|| state.pane_hint.as_ref().map(|(_, text, _)| text))
            .map(|text| vec![text.clone()])
    };
    let overlay = state.help || state.panel != Panel::None;
    let save = if state.kill.is_some() || state.searching || (state.settings.open && !state.help) {
        None
    } else {
        state.settings.footer_notice(view.at_ms, !overlay)
    };
    let mut process = state
        .message
        .as_ref()
        .map(|(text, _, role)| (clean(text), *role));
    if state.kill.is_some() && state.visible.confirmation.is_none() {
        // The dialog is not on screen, so y cannot confirm.
        keys.push(("any key".into(), "cancel".into(), u8::MAX));
        process = Some(("window too small to confirm a kill".into(), Role::Yellow));
    } else if state.kill.is_some() {
        keys.push(("y".into(), "kill".into(), u8::MAX));
        keys.push(("any other key".into(), "cancel".into(), u8::MAX));
    } else if state.settings.quitting() {
        keys.push(("q".into(), "quit now".into(), u8::MAX));
    } else if state.help {
        keys.push(("↑↓".into(), "scroll".into(), 5));
        keys.push(("any key".into(), "close".into(), u8::MAX));
        keys.push(("q".into(), "quit".into(), u8::MAX));
    } else if settings_action.is_some() && process.is_none() {
        keys.push(("Esc".into(), String::new(), u8::MAX));
        if !state.settings.typing() {
            keys.push(("q".into(), "quit".into(), 9));
        }
    } else if state.settings.open {
        let editing = state.settings.editing();
        if !state.settings.typing() {
            keys.push(("q".into(), "quit".into(), u8::MAX));
        }
        if state.settings.saving() {
            keys.push(("Esc".into(), "back".into(), u8::MAX));
            keys.push(("?".into(), "help".into(), 5));
        } else if editing {
            keys.push(("Esc".into(), "cancel".into(), u8::MAX));
        } else {
            keys.push(("s Esc".into(), "close".into(), u8::MAX));
            keys.push(("?".into(), "help".into(), 9));
        }
    } else if state.searching {
        let query = format!("{}▏", clean(&state.filter));
        keys.push((
            "/".into(),
            cut_middle(&query, width.saturating_sub(3)),
            u8::MAX,
        ));
        keys.push(("Enter".into(), "keep".into(), 4));
        keys.push(("Esc".into(), "clear".into(), 5));
        keys.push(("↑↓".into(), "select".into(), 3));
        right.push(seg(view.filter_count(width, width), t.s(Role::Dim)));
    } else if state.panel != Panel::None {
        let picking = state.panel == Panel::Pauses && state.pauses.has_rows;
        keys.push(("q".into(), "quit".into(), u8::MAX));
        if picking {
            can_shorten_exits = true;
            keys.push(("↑↓".into(), "pick".into(), 9));
            if state.pauses.session().is_some() {
                keys.push(("Enter".into(), "agent".into(), 10));
            }
        } else {
            keys.push(("↑↓".into(), "scroll".into(), 6));
        }
        keys.push(("PgUp PgDn".into(), "page".into(), 3));
        keys.push(("Esc".into(), "back".into(), u8::MAX));
        if state.panel == Panel::Usage && ctx.live_usage.any() {
            keys.push(("u".into(), "refresh".into(), 2));
        }
        if let Panel::Resources(order) = state.panel {
            keys.push(("Tab".into(), format!("by {}", order.other().label()), 7));
            keys.push(("?".into(), "help".into(), 8));
        } else if picking {
            keys.push(("?".into(), "help".into(), 8));
        } else if matches!(state.panel, Panel::Events | Panel::Pauses) {
            keys.push(("?".into(), "help".into(), 9));
        } else {
            keys.push(("?".into(), "help".into(), u8::MAX));
        }
    } else {
        // The panes name the keys that show more of what they hold.
        gap_mark = seg("C", t.bold(Role::Bright));
        keys.push(("q".into(), "quit".into(), u8::MAX));
        if view.agent_rows > 0 {
            keys.push(("↑↓".into(), "select".into(), 9));
        }
        if view.waiting().next().is_some() {
            // Before `E events`, which ranks the same, and shorter than the
            // keys that go before it: where it does not fit, none of them
            // would have.
            keys.push(("w".into(), "waiting".into(), 6));
        }
        keys.push(("/".into(), "filter".into(), 8));
        if !state.filter.is_empty() || state.selected_id.is_some() {
            keys.push(("Esc".into(), "clear".into(), 7));
        }
        if state.selected_id.is_some() {
            keys.push(("Enter".into(), "open".into(), 2));
            keys.push(("x".into(), "kill".into(), 1));
        }
        if !compact {
            keys.push(("p e h c".into(), "panes".into(), 3));
        }
        keys.push(("E".into(), "events".into(), 6));
        if ctx.live_usage.any() {
            keys.push(("u".into(), "refresh usage".into(), 4));
        }
        keys.push(("s".into(), "settings".into(), 5));
        let help_rank = if save.is_some() { 10 } else { u8::MAX };
        keys.push(("?".into(), "help".into(), help_rank));
    }
    let has_message = process.is_some() || save.is_some() || hint.is_some();
    if has_message {
        // Set below, once the width of the keys is known.
        right_short = vec![];
    } else if right.is_empty() && s.generation > 0 {
        let gaps = s
            .diagnostics
            .iter()
            .filter(|d| d.severity != Severity::Info)
            .count();
        let counted =
            |text: String| vec![gap_mark.clone(), seg(format!(" {text}"), t.s(Role::Yellow))];
        let mark = if gaps > 0 {
            counted(plural(gaps, "coverage gap", "coverage gaps"))
        } else {
            vec![
                seg("✓", t.s(Role::Green)),
                seg(" coverage", t.s(Role::Faint)),
            ]
        };
        right_short = if gaps > 0 {
            counted(plural(gaps, "gap", "gaps"))
        } else {
            vec![seg("✓", t.s(Role::Green))]
        };
        right = mark;
        right.push(seg(
            format!(" · scan {} ms", s.collection_ms),
            t.s(Role::Faint),
        ));
    } else {
        right_short = right.clone();
    }
    // Space left of the keys, before the status and after it. Level 0 keeps
    // the bar's inset; 1 and then 2 (flush, as before the restyle) are the
    // last steps before anything is dropped.
    let margin = bar_margin(width, compact);
    let insets = |level: u8| match level {
        0 => (margin, 3, margin),
        1 => (margin, 2, 1),
        _ => (1, 2, 1),
    };
    // Key caps carry their own padding; ANSI and mono show bold keys instead,
    // and so does a truecolor footer that would otherwise lose a key.
    let render_keys = |keys: &[(String, String, u8)], gap: usize, capped: bool, left: usize| {
        let mut segs = vec![seg(" ".repeat(left), Style::default())];
        for (index, (key, label, _)) in keys.iter().enumerate() {
            if index > 0 {
                segs.push(seg(" ".repeat(gap), Style::default()));
            }
            if capped {
                segs.push(seg(format!(" {key} "), t.keycap()));
            } else {
                segs.push(seg(key.clone(), t.bold(Role::Bright)));
            }
            if !label.is_empty() {
                segs.push(seg(format!(" {label}"), t.s(Role::Subtle)));
            }
        }
        segs
    };
    if has_message {
        // Keep process feedback intact before adding a save label. Give the
        // full save result, including the way back, priority over routine hints.
        let kept: Vec<_> = keys.iter().filter(|k| k.2 == u8::MAX).cloned().collect();
        let (left, before, after) = insets(2);
        let mut room =
            width.saturating_sub(width_of(&render_keys(&kept, 2, false, left)) + before + after);
        // Even a 20-column panel can keep both exit keys and a complete
        // save label. A process warning or a pending quit still comes first.
        if overlay
            && process.is_none()
            && !state.settings.quitting()
            && let Some((_, _, label)) = &save
            && room < tw(label)
        {
            keys = vec![
                ("Esc".into(), String::new(), u8::MAX),
                ("q".into(), String::new(), u8::MAX),
            ];
            room = tw(label);
        }
        if let Some((text, role)) = process {
            right = vec![seg(truncate(&text, room), t.s(role))];
            if let Some((_, role, label)) = save
                && tw(&text) + 3 + tw(label) <= room
            {
                right.push(seg(format!(" · {label}"), t.s(role)));
            }
        } else if let Some((text, role, label)) = save {
            let spare = room.saturating_sub(tw(&text) + 3);
            let full = tw(&text) <= room;
            right = vec![seg(if full { text } else { label.to_owned() }, t.s(role))];
            if let Some(forms) = hint
                && !state.settings.quitting()
                && let Some(hint) = forms
                    .iter()
                    .map(String::as_str)
                    .chain(forms[0].split(" · ").next())
                    .find(|part| tw(part) <= spare)
            {
                right.push(seg(format!(" · {hint}"), t.s(Role::Subtle)));
            }
        } else if let Some(forms) = hint {
            let whole = forms.iter().find(|text| tw(text) <= room);
            let text = whole.map_or_else(|| truncate(&forms[0], room), Clone::clone);
            right = vec![seg(text, t.s(Role::Subtle))];
        }
        right_short = right.clone();
    }
    // 0 full status, 1 short, 2 none.
    let right_of = |choice: u8| match choice {
        0 => right.clone(),
        1 => right_short.clone(),
        _ => vec![],
    };
    let fits = |keys: &[(String, String, u8)], gap, capped, choice, level| {
        let (left, before, after) = insets(level);
        let r = right_of(choice);
        let status = if r.is_empty() {
            0
        } else {
            before + width_of(&r) + after
        };
        width_of(&render_keys(keys, gap, capped, left)) + status <= width
    };
    // Spacing and the long status go first, with key caps and then with plain
    // bold keys, so the plain footer keeps every key the caps would lose.
    // Once a key or the status has to go anyway, caps return if they fit.
    let caps: &[bool] = if t.keycap_bg().is_some() {
        &[true, false]
    } else {
        &[false]
    };
    let spacing = [(3, 0, 0), (2, 0, 0), (2, 1, 0), (2, 1, 1), (2, 1, 2)];
    let found = caps.iter().find_map(|&capped| {
        spacing
            .into_iter()
            .find(|&(gap, choice, level)| fits(&keys, gap, capped, choice, level))
            .map(|(gap, choice, level)| (gap, capped, choice, level))
    });
    let (gap, capped, choice, level) = match found {
        Some(layout) => layout,
        None => {
            let mut choice = 1;
            loop {
                let found = caps.iter().find_map(|&capped| {
                    (0..=2)
                        .find(|&level| fits(&keys, 2, capped, choice, level))
                        .map(|level| (2, capped, choice, level))
                });
                if let Some(layout) = found {
                    break layout;
                }
                let lowest = keys
                    .iter()
                    .enumerate()
                    .filter(|(_, (_, _, rank))| *rank != u8::MAX)
                    .min_by_key(|(_, (_, _, rank))| *rank)
                    .map(|(index, (_, _, rank))| (index, *rank));
                match lowest {
                    // Navigation outranks the status on the right, but not
                    // a message.
                    Some((_, rank)) if rank >= 9 && choice < 2 && !has_message => choice = 2,
                    // Even at 20 columns, " q  Enter agent  Esc" fits.
                    Some((_, rank)) if rank >= 9 && can_shorten_exits => {
                        can_shorten_exits = false;
                        for (_, label, keep) in &mut keys {
                            if *keep == u8::MAX {
                                label.clear();
                            }
                        }
                    }
                    Some((index, _)) => {
                        keys.remove(index);
                    }
                    None if choice < 2 => choice = 2,
                    None => break (2, false, choice, 2),
                }
            }
        }
    };
    let mut r = right_of(choice);
    if !r.is_empty() {
        r.push(seg(" ".repeat(insets(level).2), Style::default()));
    }
    let rw = width_of(&r).min(width);
    put(
        buf,
        rect.x,
        rect.y,
        width.saturating_sub(rw),
        render_keys(&keys, gap, capped, insets(level).0),
        Align::Left,
    );
    if rw > 0 {
        put(
            buf,
            rect.x + (width - rw) as u16,
            rect.y,
            rw,
            r,
            Align::Right,
        );
    }
}

// ---------------------------------------------------------------------------
// Dashboard layout (width ≥ 40 and height ≥ 12)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CardKind {
    Events(usize),
    Helpers,
    Coverage,
}

/// One row of cards. Each column holds one card, or HELPERS over COVERAGE
/// when they are stacked.
#[derive(Clone, Debug)]
struct CardRow {
    columns: Vec<Vec<CardKind>>,
    height: u16,
    /// The EVENTS column, which gets three parts of the width where every
    /// other column gets two.
    wide: Option<usize>,
}

impl CardRow {
    fn new(view: &View<'_>, columns: Vec<Vec<CardKind>>) -> Self {
        let wide = if columns.len() > 1 {
            columns
                .iter()
                .position(|column| matches!(column[..], [CardKind::Events(_)]))
        } else {
            None
        };
        Self {
            height: row_height(view, &columns),
            columns,
            wide,
        }
    }
}

fn card_height(view: &View<'_>, kind: CardKind) -> u16 {
    let s = view.s;
    let lines = match kind {
        CardKind::Events(shown) => shown.max(1),
        CardKind::Helpers => {
            s.helpers.len().min(HELPERS_MAX) + usize::from(s.helpers.len() > HELPERS_MAX)
        }
        CardKind::Coverage => {
            1 + s.diagnostics.len().min(COVERAGE_MAX)
                + usize::from(s.diagnostics.len() > COVERAGE_MAX)
        }
    };
    lines as u16 + 2
}

fn row_height(view: &View<'_>, columns: &[Vec<CardKind>]) -> u16 {
    columns
        .iter()
        .map(|column| column.iter().map(|&kind| card_height(view, kind)).sum())
        .max()
        .unwrap_or(0)
}

/// Rows for a run of adjacent card panes. With `stack`, HELPERS and COVERAGE
/// share one column, next to EVENTS when there is room for two columns.
fn card_rows(view: &View<'_>, kinds: &[CardKind], columns: usize, stack: bool) -> Vec<CardRow> {
    let is_side = |kind: &CardKind| matches!(kind, CardKind::Helpers | CardKind::Coverage);
    let side: Vec<CardKind> = kinds.iter().copied().filter(is_side).collect();
    let events = kinds
        .iter()
        .position(|kind| matches!(kind, CardKind::Events(_)));
    if stack && side.len() == 2 {
        match events {
            // Without EVENTS, the stacked column is the whole row.
            None => return vec![CardRow::new(view, vec![side])],
            Some(events) if columns >= 2 => {
                let mut cols = vec![vec![kinds[events]], side];
                if kinds.iter().position(is_side) < Some(events) {
                    cols.reverse();
                }
                return vec![CardRow::new(view, cols)];
            }
            Some(_) => {}
        }
    }
    kinds
        .chunks(columns.max(1))
        .map(|chunk| CardRow::new(view, chunk.iter().map(|&kind| vec![kind]).collect()))
        .collect()
}

/// What each pane takes on the dashboard, indexed by pane: `None` leaves it
/// out, otherwise the lines of PLAN, AGENTS and DETAILS or the events EVENTS
/// shows.
type Sizes = [Option<u16>; 6];

/// One block of the dashboard, top to bottom, with its height.
enum Slot {
    Plan(u16),
    Agents(u16),
    Details(u16),
    Cards(Vec<CardRow>),
}

impl Slot {
    fn height(&self) -> u16 {
        match self {
            Slot::Plan(h) | Slot::Agents(h) | Slot::Details(h) => *h,
            Slot::Cards(rows) => rows
                .iter()
                .map(|row| row.height)
                .fold(0, u16::saturating_add),
        }
    }
}

/// The panes `sizes` admits, in configured order. Adjacent EVENTS, HELPERS
/// and COVERAGE share rows of cards.
fn slots(view: &View<'_>, layout: &LayoutSettings, columns: usize, sizes: &Sizes) -> Vec<Slot> {
    let stack = layout.stack_helpers_coverage;
    let mut slots = Vec::new();
    let mut run = Vec::new();
    for pane in layout.order {
        let Some(size) = sizes[pane as usize] else {
            continue;
        };
        let slot = match pane {
            Pane::Events => {
                run.push(CardKind::Events(size.into()));
                continue;
            }
            Pane::Helpers => {
                run.push(CardKind::Helpers);
                continue;
            }
            Pane::Coverage => {
                run.push(CardKind::Coverage);
                continue;
            }
            Pane::Plan => Slot::Plan(size),
            Pane::Agents => Slot::Agents(size),
            Pane::Details => Slot::Details(size),
        };
        if !run.is_empty() {
            let rows = card_rows(view, &std::mem::take(&mut run), columns, stack);
            slots.push(Slot::Cards(rows));
        }
        slots.push(slot);
    }
    if !run.is_empty() {
        slots.push(Slot::Cards(card_rows(view, &run, columns, stack)));
    }
    slots
}

fn total(slots: &[Slot]) -> u16 {
    slots.iter().map(Slot::height).fold(0, u16::saturating_add)
}

/// Show more events in a row's EVENTS card while `spare` lines allow.
fn grow_events(view: &View<'_>, row: &mut CardRow, spare: &mut u16, available: usize) {
    for column in 0..row.columns.len() {
        let [CardKind::Events(shown)] = row.columns[column][..] else {
            continue;
        };
        let mut more = available.saturating_sub(shown);
        while more > 0 {
            let mut columns = row.columns.clone();
            columns[column] = vec![CardKind::Events(shown + more)];
            let new_height = row_height(view, &columns);
            let extra = new_height.saturating_sub(row.height);
            if extra <= *spare {
                *spare -= extra;
                row.height = row.height.max(new_height);
                row.columns = columns;
                break;
            }
            more -= 1;
        }
    }
}

fn pane_space_hint(pane: Pane, reason: &str) -> String {
    match pane {
        Pane::Coverage => format!("C for all notes · COVERAGE {reason}"),
        Pane::Details => format!("DETAILS {reason} · Enter opens the full view"),
        _ => format!("{} {reason}", pane_title(pane)),
    }
}

fn draw_dashboard(
    buf: &mut Buffer,
    body: Rect,
    view: &View<'_>,
    state: &mut UiState,
    ctx: &ViewContext,
    at_ms: u64,
    fit_check: Option<Pane>,
) {
    let t = ctx.theme;
    let s = view.s;
    if s.generation == 0 {
        put(
            buf,
            body.x,
            body.y + body.height / 2,
            body.width as usize,
            vec![seg("◌ Waiting for the first collection…", t.s(Role::Dim))],
            Align::Center,
        );
        // Check the pane once there is something to place.
        state.fit_check = fit_check;
        return;
    }
    let x = body.x + 1;
    let w = body.width.saturating_sub(2);
    let a = body.height;
    let accounts = accounts(&s.account_usage, &s.homes);
    let plan = blocks::PlanPane::of(&accounts, w.saturating_sub(4) as usize, at_ms, t);
    let plan_rules = (plan.height(true) - plan.height(false)) as u16;
    let has_rows = view.agent_rows > 0;
    let table_nat = if has_rows {
        4 + view.rows.len() as u16
    } else {
        5
    };
    let table_min = if has_rows {
        4 + 6.min(view.rows.len() as u16)
    } else {
        5
    };
    let ngaps = view.groups().saturating_sub(1) as u16;
    let layout = state.layout.clone();
    let shown = state.shown;
    let columns = if body.width >= layout.three_columns_width {
        3
    } else if body.width >= layout.two_columns_width {
        2
    } else {
        1
    };
    // DETAILS of the selected session, while one is selected.
    let details = DetailsCard::build(view, state, ctx, at_ms, w.saturating_sub(4) as usize);
    let details_full = details.as_ref().map_or(0, |card| card.height() as u16 + 2);
    let events = s.events.len().clamp(1, EVENTS_DEFAULT) as u16;
    // A shown pane with nothing to show takes no room.
    let present = |pane: Pane| match pane {
        Pane::Details => details.is_some(),
        Pane::Plan => shown.plan && !accounts.is_empty(),
        Pane::Helpers => shown.helpers && !s.helpers.is_empty(),
        pane => shown.shown(pane),
    };
    let fits = |sizes: &Sizes| total(&slots(view, &layout, columns, sizes)) <= a;
    // AGENTS always shows, at least at its smallest. Then each pane in
    // priority order takes the largest of its sizes that fits beside the
    // panes it outranks, so a pane only ever gives way to a higher one.
    let mut sizes: Sizes = [None; 6];
    sizes[Pane::Agents as usize] = Some(table_min);
    for pane in layout.priority {
        if !present(pane) {
            continue;
        }
        let kept = sizes[pane as usize].take();
        let room = a.saturating_sub(total(&slots(view, &layout, columns, &sizes)));
        // Largest first. The table scrolls and DETAILS is clipped at any
        // height between their full and smallest ones, so they take the
        // room there is.
        let candidates = match pane {
            // PLAN's forms.
            Pane::Plan => vec![plan.height(false) as u16],
            Pane::Agents => vec![table_nat.min(room).max(table_min)],
            Pane::Details => vec![details_full.min(room).max(details_full.min(4))],
            Pane::Events => (1..=events).rev().collect(),
            // A card as tall as its lines.
            Pane::Helpers | Pane::Coverage => vec![0],
        };
        let admitted = candidates.into_iter().find(|&size| {
            let mut trial = sizes;
            trial[pane as usize] = Some(size);
            fits(&trial)
        });
        sizes[pane as usize] = admitted.or(kept);
    }
    let mut slots = slots(view, &layout, columns, &sizes);
    state.placed = Some(sizes.map(|size| size.is_some()));
    if let Some(pane) = fit_check {
        let note = if !present(pane) {
            match pane {
                Pane::Plan => Some("no account usage to show".to_owned()),
                Pane::Helpers => Some("no helper processes right now".to_owned()),
                _ => None,
            }
        } else if sizes[pane as usize].is_none() {
            Some(pane_space_hint(pane, "does not fit at this height"))
        } else {
            None
        };
        if let Some(note) = note {
            state.pane_hint = Some((pane, note, at_ms + 5_000));
        }
    }

    let used = total(&slots);
    // A table taller than the body at its smallest scrolls in the body.
    if used > a {
        for slot in &mut slots {
            if let Slot::Agents(h) = slot {
                *h = h.saturating_sub(used - a);
            }
        }
    }
    let mut spare = a.saturating_sub(used);
    // What is left goes to decoration and then to more of the same panes:
    // the rules between PLAN's blocks, a line under the summary bar and the
    // gaps between the table's groups, then more events.
    let rules = sizes[Pane::Plan as usize].is_some() && plan_rules <= spare;
    if rules {
        spare -= plan_rules;
    }
    let natural = used <= a && sizes[Pane::Agents as usize] == Some(table_nat);
    let header_gap = natural && spare >= 1;
    if header_gap {
        spare -= 1;
    }
    let gaps = natural && has_rows && ngaps > 0 && a + 2 >= 30 && spare >= ngaps;
    if gaps {
        spare -= ngaps;
    }
    let available = s.events.len().min(EVENTS_MAX);
    if spare > 2 {
        for slot in &mut slots {
            if let Slot::Cards(rows) = slot {
                for row in rows {
                    grow_events(view, row, &mut spare, available);
                }
            }
        }
    }
    // Whatever is left grows the bottom pane down to the footer instead of
    // leaving blank lines under it.
    match slots.last_mut() {
        Some(Slot::Cards(rows)) => {
            if let Some(row) = rows.last_mut() {
                row.height += spare;
            }
        }
        Some(Slot::Agents(h) | Slot::Details(h)) => *h += spare,
        Some(Slot::Plan(_)) | None => {}
    }
    // An EVENTS card taller than its events, next to a taller card or at the
    // bottom, fills its lines with older events.
    for slot in &mut slots {
        if let Slot::Cards(rows) = slot {
            for row in rows {
                let lines = (row.height as usize).saturating_sub(2);
                for column in &mut row.columns {
                    if let [CardKind::Events(shown)] = column.as_mut_slice() {
                        *shown = available.min(lines).max(*shown);
                    }
                }
            }
        }
    }

    let mut y = body.y + u16::from(header_gap);
    for slot in &slots {
        match *slot {
            Slot::Plan(h) => {
                let h = h + if rules { plan_rules } else { 0 };
                let more = state.pane_key(t, "U", "details", w);
                plan.draw(buf, Rect::new(x, y, w, h), rules, more, t);
                state.usage_drawn = true;
                y += h;
            }
            Slot::Agents(h) => {
                let h = h + if gaps { ngaps } else { 0 };
                let rect = Rect::new(x, y, w, h);
                draw_table(buf, rect, view, state, ctx, at_ms, gaps, true);
                y += h;
            }
            Slot::Details(h) => {
                if let Some(card) = &details {
                    card.draw(buf, Rect::new(x, y, w, h), t, h < details_full);
                }
                y += h;
            }
            Slot::Cards(ref rows) => {
                for row in rows {
                    let rect = Rect::new(x, y, w, row.height);
                    draw_card_row(buf, rect, row, view, state, ctx, at_ms);
                    y += row.height;
                }
            }
        }
    }
}

fn draw_card_row(
    buf: &mut Buffer,
    rect: Rect,
    row: &CardRow,
    view: &View<'_>,
    state: &UiState,
    ctx: &ViewContext,
    at_ms: u64,
) {
    let count = row.columns.len() as u16;
    let gap = 1;
    let free = rect.width.saturating_sub(gap * count.saturating_sub(1));
    // EVENTS takes three parts and every other column two: 60/40 next to one
    // column, about 43/29/29 in three.
    let parts = if row.wide.is_some() {
        2 * count + 1
    } else {
        count
    };
    let mut cx = rect.x;
    for (index, column) in row.columns.iter().enumerate() {
        let cw = if index + 1 == row.columns.len() {
            (rect.x + rect.width).saturating_sub(cx)
        } else if row.wide == Some(index) {
            free * 3 / parts
        } else if row.wide.is_some() {
            free * 2 / parts
        } else {
            free / parts
        };
        let mut cy = rect.y;
        for (n, &kind) in column.iter().enumerate() {
            // The last card in a column reaches the bottom of the row.
            let ch = if n + 1 == column.len() {
                (rect.y + rect.height).saturating_sub(cy)
            } else {
                card_height(view, kind)
            };
            let card = Rect::new(cx, cy, cw, ch);
            match kind {
                CardKind::Events(shown) => {
                    draw_events_card(buf, card, view, state, ctx, at_ms, shown)
                }
                CardKind::Helpers => {
                    draw_helpers_card(buf, card, view, ctx, state.layout.spacing.into())
                }
                CardKind::Coverage => draw_coverage_card(buf, card, view, state, ctx),
            }
            cy += ch;
        }
        cx += cw + gap;
    }
}

fn card_block<'a>(t: Theme, title: Vec<Seg>, border: Role) -> Block<'a> {
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(t.s(border));
    if !title.is_empty() {
        let mut spans = vec![Span::raw(" ")];
        spans.extend(title.into_iter().map(|s| Span::styled(s.text, s.style)));
        spans.push(Span::raw(" "));
        block = block.title_top(Line::from(spans));
    }
    block
}

fn card_title(t: Theme, title: &str, extra: Option<String>) -> Vec<Seg> {
    let mut segs = vec![seg(title, t.bold(Role::Subtle))];
    if let Some(extra) = extra {
        segs.push(seg(format!(" · {extra}"), t.s(Role::Dim)));
    }
    segs
}

fn bottom_note<'a>(t: Theme, text: String) -> Line<'a> {
    Line::from(vec![
        Span::styled(format!(" {text} "), t.s(Role::Dim)),
        Span::styled("─", t.s(Role::Track)),
    ])
    .right_aligned()
}

/// The keys that show more of what a pane holds, each with what it opens, and
/// then `rest`, for its lower border.
fn key_note<'a>(t: Theme, keys: &[(&str, impl std::fmt::Display)], rest: Option<&str>) -> Line<'a> {
    let dim = |text: String| Span::styled(text, t.s(Role::Dim));
    let mut parts: Vec<Vec<Span>> = Vec::new();
    for (key, opens) in keys {
        let key = Span::styled((*key).to_owned(), t.bold(Role::Bright));
        parts.push(vec![key, dim(format!(" {opens}"))]);
    }
    parts.extend(rest.map(|rest| vec![dim(rest.to_owned())]));
    let mut line = vec![dim(" ".into())];
    line.extend(parts.join(&dim(" · ".into())));
    line.push(dim(" ".into()));
    line.push(Span::styled("─", t.s(Role::Track)));
    Line::from(line).right_aligned()
}

/// The table's frame with what its right says in at most `room` cells: the
/// `keys` that fit beside the `place` in the list, on the lower border or,
/// without one, on the rule under the header.
fn noted<'a>(
    block: Block<'a>,
    t: Theme,
    keys: &[(&str, String)],
    place: Option<&str>,
    room: usize,
    bordered: bool,
) -> Block<'a> {
    let fits = |shown: &usize| key_note(t, &keys[..*shown], place).width() <= room;
    let shown = (0..=keys.len()).rev().find(fits);
    match shown.filter(|&shown| shown > 0 || place.is_some()) {
        Some(shown) if bordered => block.title_bottom(key_note(t, &keys[..shown], place)),
        Some(shown) => block.title_top(key_note(t, &keys[..shown], place)),
        None => block,
    }
}

/// Content rectangle inside a bordered card with one column of padding.
fn card_inner(rect: Rect) -> Rect {
    Rect::new(
        rect.x + 2,
        rect.y + 1,
        rect.width.saturating_sub(4),
        rect.height.saturating_sub(2),
    )
}

// ---------------------------------------------------------------------------
// Session table
// ---------------------------------------------------------------------------

fn model_text(agent: &Agent, model: &str) -> String {
    match agent.effort.as_deref().filter(|e| !e.trim().is_empty()) {
        Some(effort) => format!("{}·{}", short_model(model), short_effort(effort)),
        None => short_model(model),
    }
}

fn agent_name_text(agent: &Agent, depth: usize) -> String {
    let name = clean(agent.name.trim());
    match agent.agent_type.as_deref().map(str::trim) {
        Some(kind) if depth > 0 && !kind.is_empty() && kind != name => {
            format!("{} · {name}", clean(kind))
        }
        _ => name,
    }
}

/// Visible rows. Only the session table can pin a group above them.
#[derive(Clone, Copy, Debug)]
struct Window {
    sticky: Option<usize>,
    start: usize,
    end: usize,
}

fn max_offset(rows: &[Row], lines: usize) -> usize {
    let n = rows.len();
    if n <= lines || lines == 0 {
        return 0;
    }
    let first = n - lines;
    if first == 0 || lines == 1 || rows[first].is_group() {
        first
    } else {
        first + 1
    }
}

fn group_before(rows: &[Row], index: usize) -> Option<usize> {
    (0..index).rev().find(|&i| rows[i].is_group())
}

fn window(rows: &[Row], lines: usize, offset: usize) -> Window {
    let n = rows.len();
    if lines == 0 {
        return Window {
            sticky: None,
            start: 0,
            end: 0,
        };
    }
    if n <= lines {
        return Window {
            sticky: None,
            start: 0,
            end: n,
        };
    }
    let start = offset.min(max_offset(rows, lines));
    // A single line shows the row itself rather than its group.
    let sticky = if start > 0 && lines > 1 && !rows[start].is_group() {
        group_before(rows, start)
    } else {
        None
    };
    let cap = lines - usize::from(sticky.is_some());
    Window {
        sticky,
        start,
        end: (start + cap).min(n),
    }
}

/// Keep the selection visible; otherwise leave the offset where it is.
fn scroll_to(rows: &[Row], lines: usize, offset: &mut usize, selected: Option<usize>) {
    *offset = (*offset).min(max_offset(rows, lines));
    let Some(selected) = selected else {
        return;
    };
    for _ in 0..4 {
        let win = window(rows, lines, *offset);
        if selected < win.start {
            *offset = if selected > 0 && rows[selected - 1].is_group() {
                selected - 1
            } else {
                selected
            };
        } else if selected >= win.end {
            *offset += selected + 1 - win.end;
        } else {
            break;
        }
        *offset = (*offset).min(max_offset(rows, lines));
    }
}

fn scroll_note(win: &Window, total: usize) -> Option<String> {
    let visible = win.end - win.start;
    if visible >= total {
        return None;
    }
    let arrow = if win.start == 0 {
        "↓"
    } else if win.end >= total {
        "↑"
    } else {
        "↕"
    };
    Some(format!("{}–{} of {total} {arrow}", win.start + 1, win.end))
}

#[allow(clippy::too_many_arguments)]
fn draw_table(
    buf: &mut Buffer,
    rect: Rect,
    view: &View<'_>,
    state: &mut UiState,
    ctx: &ViewContext,
    at_ms: u64,
    gaps: bool,
    bordered: bool,
) {
    let t = ctx.theme;
    let s = view.s;
    if rect.height < 3 || rect.width < 8 {
        return;
    }
    let mut title = Vec::new();
    if state.searching || !state.filter.is_empty() {
        let room = usize::from(rect.width.saturating_sub(4));
        let value = if state.searching {
            format!("{}▏", clean(&state.filter))
        } else {
            format!("\"{}\"", clean(&state.filter))
        };
        let short = "/ ";
        let value_width = tw(&value);
        let preferred = if state.searching { short } else { "filter " };
        let count_room = |prefix: &str| room.saturating_sub(prefix.len() + value_width + 3);
        let count = view.filter_count(count_room(preferred), count_room(short));
        let mut suffix = format!(" · {count}");
        let hint = " · Esc clears";
        if !state.searching && short.len() + value_width + tw(&suffix) + tw(hint) <= room {
            suffix.push_str(hint);
        }
        let space = room.saturating_sub(tw(&suffix));
        let prefix = if preferred.len() + value_width <= space {
            preferred
        } else {
            short
        };
        title.push(seg(prefix, t.s(Role::Dim)));
        title.push(seg(
            cut_middle(&value, space.saturating_sub(prefix.len())),
            t.s(Role::Bright),
        ));
        title.push(seg(suffix, t.s(Role::Dim)));
    }
    let stale = is_stale(s, at_ms, ctx.interval);
    let spacing = state.layout.spacing.into();
    let width = rect.width.saturating_sub(if bordered { 4 } else { 2 }) as usize;
    let plan = if state.timeline {
        // The border's own two cells, and the two beside it.
        let borderless = if bordered { 0 } else { 4 };
        timeline::plan_with_hour(view, ctx, width, borderless, spacing)
    } else {
        plan_columns(view, ctx, width, spacing)
    };
    // The keys that show more of the table, for its frame.
    let mut keys = Vec::new();
    if view.agent_rows > 0 {
        let hides = if state.timeline { "hide " } else { "" };
        keys.push(("t", format!("{hides}timeline")));
    }
    // PLAN names this one in its own frame.
    let plan_shown = state
        .placed
        .is_some_and(|placed| placed[Pane::Plan as usize]);
    if !plan_shown && (!s.account_usage.is_empty() || ctx.live_usage.any()) {
        keys.push(("U", "usage".into()));
    }
    if !s.resources.is_empty() || !s.helpers.is_empty() {
        keys.push(("R", "resources".into()));
    }
    let pauses = state.on_dashboard() && view.agent_rows > 0;
    let has_total = plan
        .hour
        .as_ref()
        .is_some_and(|hour| !hour.total.is_empty());
    if let Some(hour) = &plan.hour {
        // Without a border the scroll note needs its room on the same rule,
        // and so do the keys before the long form of the summary.
        let (note, spare) = match bordered {
            true => (5, 0),
            false => (22, key_note(t, &keys, None).width()),
        };
        let room = width.saturating_sub(width_of(&title) + note);
        let summary = hour.summary(room, spare, pauses, t);
        if !title.is_empty() && !summary.is_empty() {
            title.push(seg(" · ", t.s(Role::Dim)));
        }
        title.extend(summary);
    }
    if !state.on_dashboard() {
        keys.clear();
    } else if pauses && !bordered && !has_total {
        keys.push(("W", "pauses".into()));
    }
    // On one rule the title comes first.
    let room = match bordered {
        true => width,
        false => width.saturating_sub(width_of(&title) + 2),
    };
    // Without a border, the rule under the header carries the title, the
    // scroll note and the stale colour, and the cell left of the table the
    // selection mark.
    let (mut block, inner) = if bordered {
        let border = if stale { Role::Red } else { Role::Track };
        let spare = width.saturating_sub(width_of(&title));
        let mut block = card_block(t, title, border);
        if pauses && !has_total {
            let hint = key_note(t, &[("W", "pauses")], None);
            if hint.width() <= spare {
                block = block.title_top(hint);
            }
        }
        (block, card_inner(rect))
    } else {
        let rule = if stale { Role::Red } else { Role::Rule };
        let block = card_block(t, title, rule).borders(Borders::TOP);
        (
            block,
            Rect::new(rect.x + 1, rect.y, rect.width - 2, rect.height),
        )
    };
    let frame = if bordered {
        rect
    } else {
        Rect::new(inner.x, inner.y + 1, inner.width, 1)
    };
    let data_lines = inner.height.saturating_sub(2) as usize;

    // Header and rule.
    if inner.height >= 1 {
        let mut header = Vec::new();
        for (index, &(col, w)) in plan.cols.iter().enumerate() {
            if index > 0 {
                header.extend(fit(vec![], plan.gap, Align::Left));
            }
            let (label, align) = column_header(col, w, plan.state);
            header.extend(fit(vec![seg(label, t.s(Role::Dim))], w, align));
        }
        put_line(buf, inner.x, inner.y, width, &Line::from(header));
    }
    if bordered && inner.height >= 2 {
        put(
            buf,
            inner.x,
            inner.y + 1,
            width,
            vec![seg("─".repeat(width), t.s(Role::Rule))],
            Align::Left,
        );
    }
    if view.agent_rows == 0 {
        let message = if s.generation == 0 {
            "◌ collecting…".to_owned()
        } else if !state.filter.is_empty() {
            let detail = format!(
                "No sessions match \"{}\". Esc clears the filter.",
                clean(&state.filter)
            );
            if tw(&detail) <= width {
                detail
            } else if width >= tw("No matches. Esc clears") {
                "No matches. Esc clears".into()
            } else {
                "No matches".into()
            }
        } else {
            Some(no_sessions())
                .filter(|long| long.chars().count() <= width)
                .unwrap_or_else(|| "No sessions found.".to_owned())
        };
        if data_lines > 0 {
            put(
                buf,
                inner.x,
                inner.y + 2,
                width,
                vec![seg(message, t.s(Role::Dim))],
                Align::Left,
            );
        }
        noted(block, t, &keys, None, room, bordered).render(frame, buf);
        state.viewport = data_lines;
        return;
    }

    // Rows, with blank gaps between groups only when everything fits.
    let rows: Vec<Row> = if gaps {
        let mut out = Vec::new();
        for (index, row) in view.rows.iter().enumerate() {
            if index > 0 && row.is_group() {
                out.push(Row::Gap);
            }
            out.push(row.clone());
        }
        out
    } else {
        view.rows.clone()
    };
    // Preview the pause's session above the list, without moving the
    // dashboard's selection or scroll position until Enter.
    let preview = match state.panel {
        Panel::Pauses => state.pauses.session(),
        _ => None,
    };
    let selected = preview.or(state.selected_id.as_deref()).and_then(|id| {
        rows.iter()
            .position(|row| matches!(row, Row::Agent(a) if s.agents[a.index].id == id))
    });
    let mut offset = state.offset;
    if state.viewport != data_lines && state.viewport > 0 && data_lines > 0 {
        // Keep the selection at the same relative height across a resize.
        if let Some(sel) = selected {
            let rel = sel.saturating_sub(state.offset).min(state.viewport - 1);
            let scaled = rel * data_lines / state.viewport;
            offset = sel.saturating_sub(scaled.min(data_lines - 1));
        }
    }
    scroll_to(&rows, data_lines, &mut offset, selected);
    if preview.is_none() {
        state.offset = offset;
        state.viewport = data_lines;
    }
    let win = window(&rows, data_lines, offset);
    // Beside none of its values, a host's label says least.
    let labels_go = HOST_COLUMNS.iter().all(|&col| plan.span(col).is_none());
    let lefts = |width| {
        let lefts = group_lefts(
            view,
            |g, form| group_heading(g, form.sessions, form.subagents, t),
            |g, left| title_room(view, g, left, &plan, width, t),
            (width, labels_go),
            at_ms,
            t,
        );
        (lefts, width)
    };
    // Whether every group line has its heading, its usage with the reset and
    // its shared host's label.
    let whole = |(lefts, width): &(HashMap<&str, GroupLeft>, usize)| {
        let mut groups = rows.iter().filter_map(|row| match row {
            Row::Group(group) => Some(group),
            _ => None,
        });
        groups.all(|group| {
            let left = &lefts[group.home_id.as_str()];
            let host = group.hosts.first().copied().filter(|_| left.label);
            let host = (group.provider, host);
            let placed = host_line(view, left.segs.clone(), host, &plan, *width, t);
            let cells = |piece| {
                let placed = placed.iter().find(|placed| placed.piece == piece);
                placed.map_or(0, |placed| placed.width)
            };
            let labelled = group.hosts.is_empty() || cells(Piece::Label) > 0;
            left.whole && labelled && cells(Piece::Title) >= width_of(&left.segs)
        })
    };
    // In a window with WROTE the totals of a group's hour stand under WORKED,
    // WAITED and WROTE. They take no line's room where the table has CPU, MEM
    // or PID, before which a shared host's line ends. Else they need whole
    // lines beside them.
    let before = plan.span(Col::Wrote).and(plan.span(Col::Worked));
    let beside = before.map(|(x, _)| lefts(x.saturating_sub(plan.gap)));
    let beside = beside.filter(|beside| !labels_go || whole(beside));
    let totals = plan.hour.as_ref().filter(|_| beside.is_some());
    let (lefts, left_width) = beside.unwrap_or_else(|| lefts(width));
    let mut draw_group = |buf: &mut Buffer, y: u16, g: &GroupRow| {
        let left = lefts[g.home_id.as_str()].clone();
        state.usage_drawn |= left.usage;
        let host = g.hosts.first().copied().filter(|_| left.label);
        let at = (inner.x, y, left_width);
        draw_host_line(buf, at, view, left.segs, (g.provider, host), &plan, t);
        let rest = inner.x + left_width as u16;
        put(buf, rest, y, width - left_width, vec![], Align::Left);
        let totals = totals.and_then(|hour| hour.groups.get(&g.home_id));
        for (col, total) in timeline::Timeline::TOTALS
            .into_iter()
            .zip(totals.into_iter().flatten())
        {
            if let Some((x, width)) = plan.span(col) {
                let x = inner.x + x as u16;
                put(buf, x, y, width, vec![total.clone()], Align::Right);
            }
        }
    };
    let mut y = inner.y + 2;
    if let Some(group) = win.sticky
        && let Row::Group(g) = &rows[group]
    {
        draw_group(buf, y, g);
        y += 1;
    }
    for (pos, row) in rows.iter().enumerate().take(win.end).skip(win.start) {
        match row {
            Row::Group(g) => draw_group(buf, y, g),
            Row::Host(provider, host) => draw_host_line(
                buf,
                (inner.x, y, left_width),
                view,
                vec![],
                (*provider, Some(*host)),
                &plan,
                ctx.theme,
            ),
            Row::Agent(a) => {
                let line = Line::from(agent_cells(view, a, &plan, ctx, at_ms));
                put_line(buf, inner.x, y, width, &line);
                if view.shown[a.index] == Shown::Working
                    && let Some((x, _)) = plan.span(Col::State)
                {
                    state.spinners.push(Spinner {
                        x: inner.x + x as u16,
                        y,
                        cell: Cell::default(),
                        phase: spinner_phase(&s.agents[a.index]),
                    });
                }
                if Some(pos) == selected {
                    let row_rect = Rect::new(inner.x - 1, y, inner.width + 2, 1);
                    buf.set_style(row_rect, t.selected());
                    if let Some(cell) = buf.cell_mut((inner.x - 1, y)) {
                        cell.set_symbol("›").set_style(t.s(Role::Bright));
                    }
                    // Strong text on the selected row.
                    let (name_x, name_w) = plan.span(Col::Agent).unwrap_or((0, 0));
                    let (name_x, name_w) = (inner.x + name_x as u16, name_w as u16);
                    for cx in name_x..name_x + name_w {
                        if let Some(cell) = buf.cell_mut((cx, y))
                            && cell.symbol() != " "
                            && cell.style().fg != t.color(Role::Shade)
                        {
                            cell.modifier.insert(Modifier::BOLD);
                            if let Some(color) = t.color(Role::Bright) {
                                cell.fg = color;
                            }
                        }
                    }
                }
            }
            Row::Gap => {}
        }
        y += 1;
    }
    let total = rows.len();
    let place = scroll_note(&win, total);
    let mut room = room;
    if bordered && let Some(hour) = &plan.hour {
        // Of the legend and the keys, the last entry of the legend goes first,
        // then R, the rest of the legend, U and `t`.
        let beside = |shown: usize| {
            let keys = key_note(t, &keys[..shown], place.as_deref()).width();
            room.saturating_sub(keys + 2)
        };
        let before_r = keys.iter().take_while(|(key, _)| *key != "R").count();
        let legend = hour.legend_line(beside(before_r), beside(keys.len()));
        if !legend.is_empty() {
            room = room.saturating_sub(width_of(&legend) + 2);
            let marks = legend.into_iter().map(|s| Span::styled(s.text, s.style));
            let marks = std::iter::once(Span::raw(" ")).chain(marks);
            block = block.title_bottom(Line::from_iter(marks.chain([Span::raw(" ")])));
        }
    }
    noted(block, t, &keys, place.as_deref(), room, bordered).render(frame, buf);
}

/// A column's header in `width` cells, and how the column aligns.
fn column_header(col: Col, width: usize, state: StateMode) -> (String, Align) {
    let (label, align) = match col {
        Col::State => (
            if state == StateMode::Mark {
                ""
            } else {
                "STATE"
            },
            Align::Left,
        ),
        Col::Surface if width >= 7 => ("SURFACE", Align::Left),
        Col::Surface => ("SURF", Align::Left),
        Col::Agent => ("AGENT", Align::Left),
        Col::Last if width >= 13 => ("LAST ACTIVITY", Align::Left),
        Col::Last => ("LAST", Align::Left),
        Col::Context => ("CONTEXT", Align::Left),
        Col::Model => ("MODEL", Align::Left),
        Col::Cpu => ("CPU", Align::Left),
        Col::Project => ("PROJECT", Align::Left),
        Col::Mem => ("MEM", Align::Right),
        Col::Up => ("UP", Align::Right),
        Col::Pid => ("PID", Align::Right),
        Col::Hour => return (timeline::axis(width), Align::Left),
        Col::Worked => ("WORKED", Align::Right),
        Col::Waited => ("WAITED", Align::Right),
        Col::Wrote => ("WROTE", Align::Right),
    };
    (label.to_owned(), align)
}

/// `▍CODEX · codex-work   4 sessions · 1 subagent`, the counts only with
/// `sessions` and the subagents only with `subagents` too.
fn group_heading(group: &GroupRow, sessions: bool, subagents: bool, t: Theme) -> Vec<Seg> {
    let mut left = group_title_segs(group.provider, &group.profile, t);
    if !sessions {
        return left;
    }
    left.push(seg("   ", Style::default()));
    left.push(seg(
        plural(group.sessions, "session", "sessions"),
        t.s(Role::Dim),
    ));
    if subagents && group.subagents > 0 {
        left.push(seg(" · ", t.s(Role::Dim)));
        left.push(seg(
            plural(group.subagents, "subagent", "subagents"),
            t.s(Role::Dim),
        ));
    }
    left
}

/// What a shared host's line does without where it has no room for all.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HostLine {
    Whole,
    NoLabel,
    NoUsage,
}

/// A group line's part before its host's label.
#[derive(Clone)]
struct GroupLeft {
    segs: Vec<Seg>,
    /// It has the usage of its home's account.
    usage: bool,
    /// It has that, if any, with the time until the reset.
    whole: bool,
    /// The label of its shared host stands after it, where there is room.
    label: bool,
}

/// Each group line's left part by home: its heading and the usage of its
/// home's account, at one column for every line. A line fits
/// where it ends within its `room`; a shared host narrows that room below
/// `width`. Try to keep labels and session counts whole. Where an account
/// warning competes with a shared host, try shorter headings first. If host
/// lines still cannot fit, they lose their labels where `labels_go`, and else
/// their usage, which stays on the other lines. Only a visible account
/// warning justifies narrowing the gaps.
fn group_lefts<'v>(
    view: &'v View<'_>,
    heading: impl Fn(&GroupRow, &Form) -> Vec<Seg>,
    room: impl Fn(&GroupRow, &[Seg]) -> usize,
    (width, labels_go): (usize, bool),
    at_ms: u64,
    t: Theme,
) -> HashMap<&'v str, GroupLeft> {
    let groups: Vec<&GroupRow> = view
        .rows
        .iter()
        .filter_map(|row| match row {
            Row::Group(group) => Some(group),
            _ => None,
        })
        .collect();
    let accounts = accounts(&view.s.account_usage, &view.s.homes);
    let usages: Vec<Option<GroupUsage>> = groups
        .iter()
        .map(|group| {
            let account = accounts
                .iter()
                .find(|a| a.homes.iter().any(|(e, _)| e.home_id == group.home_id))?;
            Some(GroupUsage::of(account, &group.home_id, at_ms, t))
        })
        .collect();
    let widest = usages.iter().flatten().map(GroupUsage::label_width).max();
    let has_account_limit = usages.iter().flatten().any(GroupUsage::account_limited);
    let full = Form {
        sessions: true,
        subagents: true,
        long_cue: true,
        full_state: true,
        reset: true,
        slot: widest.unwrap_or(0).min(20),
        tight: false,
    };
    let mut forms = vec![full];
    let steps: [fn(&mut Form); 4] = [
        |form| form.subagents = false,
        |form| form.long_cue = false,
        |form| form.full_state = false,
        |form| form.reset = false,
    ];
    for step in steps {
        let mut form = forms[forms.len() - 1];
        step(&mut form);
        forms.push(form);
    }
    let whole = forms.len();
    let last = forms[whole - 1];
    forms.extend((8..last.slot).rev().map(|slot| Form { slot, ..last }));
    let names = Form {
        sessions: false,
        ..forms[forms.len() - 1]
    };
    forms.push(names);
    if has_account_limit {
        forms.push(Form {
            tight: true,
            ..names
        });
    }
    let without = |group: &GroupRow, usage: &Option<_>| GroupLeft {
        segs: heading(group, &full),
        usage: false,
        whole: usage.is_none(),
        label: true,
    };
    let lay = |form: &Form, host: HostLine| {
        let headings: Vec<Vec<Seg>> = groups.iter().map(|group| heading(group, form)).collect();
        let gap = if form.tight { 1 } else { 3 };
        let start = headings.iter().map(|h| width_of(h)).max().unwrap_or(0) + gap;
        let mut lines = Vec::new();
        let mut shows_account_limit = false;
        for ((group, mut left), usage) in groups.iter().zip(headings).zip(&usages) {
            if let Some(usage) = usage {
                let room = match host {
                    HostLine::NoLabel => width,
                    HostLine::Whole | HostLine::NoUsage => room(group, &left),
                };
                let segs = usage.segs(*form, t, room.saturating_sub(start));
                if start + width_of(&segs) <= room {
                    shows_account_limit |= usage.account_limited();
                    left.push(seg(" ".repeat(start - width_of(&left)), Style::default()));
                    left.extend(segs);
                    let left = GroupLeft {
                        segs: left,
                        usage: true,
                        whole: form.reset,
                        label: host != HostLine::NoLabel,
                    };
                    lines.push((group.home_id.as_str(), left));
                    continue;
                }
                if host != HostLine::NoUsage || room == width {
                    return None;
                }
            }
            lines.push((group.home_id.as_str(), without(group, usage)));
        }
        // A note crowded out by a shared host must not lower the threshold
        // for ordinary usage on other lines. It also governs live queries.
        (!form.tight || shows_account_limit).then_some(lines)
    };
    let laid = widest.and_then(|_| {
        // An account warning can cost more or less space than the period it
        // precedes. Try shorter headings before a shared host's line loses
        // anything.
        let all = if has_account_limit {
            &forms[..]
        } else {
            &forms[..whole]
        };
        let first = |forms: &[Form], host| forms.iter().find_map(|form| lay(form, host));
        first(all, HostLine::Whole)
            .or_else(|| first(&forms, HostLine::NoLabel).filter(|_| labels_go))
            .or_else(|| first(&forms, HostLine::NoUsage))
    });
    laid.unwrap_or_else(|| {
        let lines = groups.iter().zip(&usages);
        lines
            .map(|(group, usage)| (group.home_id.as_str(), without(group, usage)))
            .collect()
    })
    .into_iter()
    .collect()
}

/// The cells a group line's `left` part may fill in a table `width` cells
/// wide: up to its shared host's label or first column.
fn title_room(
    view: &View<'_>,
    group: &GroupRow,
    left: &[Seg],
    plan: &ColumnPlan,
    width: usize,
    t: Theme,
) -> usize {
    let host = (group.provider, group.hosts.first().copied());
    host_line(view, left.to_vec(), host, plan, width, t)
        .into_iter()
        .find(|placed| placed.piece == Piece::Title)
        .map_or(0, |placed| placed.width)
}

/// A shared host's line: `left` from the start, then the host's CPU, memory
/// and PID in the table's own CPU, MEM and PID columns, aligned like a
/// session row's. `host · 3 threads` sits in the free cells just left of the
/// first of those columns, with the PID after `host` when the PID column is
/// not shown. The thread count goes first when `left` needs the room.
/// Without any of those columns `host PID · 3 threads` ends at the table's
/// last column, where the title and the usage leave room for it.
fn draw_host_line(
    buf: &mut Buffer,
    (x, y, width): (u16, u16, usize),
    view: &View<'_>,
    left: Vec<Seg>,
    host: (Provider, Option<ProcessKey>),
    plan: &ColumnPlan,
    t: Theme,
) {
    // Blank the line first: the pieces below leave cells between them.
    put(buf, x, y, width, vec![], Align::Left);
    for placed in host_line(view, left, host, plan, width, t) {
        put(
            buf,
            x + placed.x as u16,
            y,
            placed.width,
            placed.segs,
            placed.align,
        );
    }
}

/// The columns in which a shared host's line has the host's own values.
const HOST_COLUMNS: [Col; 3] = [Col::Cpu, Col::Mem, Col::Pid];

/// What a part of a group's header line or a shared host's line holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Piece {
    Title,
    Label,
    Cpu,
    Mem,
    Pid,
}

struct Placed {
    piece: Piece,
    x: usize,
    width: usize,
    segs: Vec<Seg>,
    align: Align,
}

/// The pieces of [`draw_host_line`] that fit in `width` cells.
fn host_line(
    view: &View<'_>,
    left: Vec<Seg>,
    (provider, host): (Provider, Option<ProcessKey>),
    plan: &ColumnPlan,
    width: usize,
    t: Theme,
) -> Vec<Placed> {
    let mut pieces: Vec<Placed> = Vec::new();
    let mut label = None;
    if let Some(host) = host {
        let resource = view.host(host).usage;
        let mut column = |piece, col, segs| {
            if let Some((x, width)) = plan.span(col) {
                pieces.push(Placed {
                    piece,
                    x,
                    width,
                    segs,
                    align: Align::Right,
                });
            }
        };
        column(
            Piece::Cpu,
            Col::Cpu,
            match resource {
                Some(r) => cpu_segs(r, provider, t),
                None => vec![seg("—", t.s(Role::Shade))],
            },
        );
        if let Some(r) = resource {
            column(
                Piece::Mem,
                Col::Mem,
                vec![seg(bytes(r.rss_bytes), t.s(Role::Soft))],
            );
        }
        column(
            Piece::Pid,
            Col::Pid,
            vec![seg(host.pid.to_string(), t.s(Role::Faint))],
        );
        let pid = plan.span(Col::Pid);
        // The label ends just left of the first host column, or without any
        // of them at the end of the table's last column.
        let end = match pieces.iter().map(|piece| piece.x).min() {
            Some(anchor) => anchor.saturating_sub(plan.gap),
            None => plan.end().min(width),
        };
        let mut segs = vec![seg("host", t.s(Role::Dim))];
        if pid.is_none() {
            segs.push(seg(format!(" {}", host.pid), t.s(Role::Faint)));
        }
        let threads = view.host(host).threads;
        let note = seg(
            format!(" · {}", plural(threads, "thread", "threads")),
            t.s(Role::Dim),
        );
        // The thread count goes first when the title needs the room.
        if width_of(&left) + 2 + width_of(&segs) + tw(&note.text) <= end {
            segs.push(note);
        }
        // Without room for the label, the title keeps the line, and without
        // host columns the label never cuts the title. A line of its own
        // always shows the label, cut when it must be.
        label = if left.is_empty() {
            let shown = width_of(&segs).min(end);
            Some((end - shown, segs))
        } else if pieces.is_empty() && width_of(&left) + 2 + width_of(&segs) > end {
            None
        } else {
            end.checked_sub(width_of(&segs) + 2)
                .map(|start| (start + 2, segs))
        };
    }
    // The title gives way to the host's label and values, never the other
    // way round.
    let room = match &label {
        Some((start, _)) => start.saturating_sub(2),
        None => pieces
            .iter()
            .map(|piece| piece.x.saturating_sub(1))
            .min()
            .unwrap_or(width),
    };
    if !left.is_empty() {
        pieces.insert(
            0,
            Placed {
                piece: Piece::Title,
                x: 0,
                width: room.min(width),
                segs: left,
                align: Align::Left,
            },
        );
    }
    if let Some((start, segs)) = label {
        let shown = width_of(&segs).min(width - start.min(width));
        pieces.push(Placed {
            piece: Piece::Label,
            x: start,
            width: shown,
            segs,
            align: Align::Left,
        });
    }
    pieces.retain(|placed| placed.x + placed.width <= width);
    pieces
}

/// A process's CPU cell: its sparkline of known rates, right-aligned in
/// seven cells, and its percentage, `—` while no rate is known.
fn cpu_segs(r: &ResourceUsage, provider: Provider, t: Theme) -> Vec<Seg> {
    let spark = sparkline(&r.cpu_history, 7, t.provider_detail(provider), t);
    let mut segs = Vec::new();
    if spark.len() < 7 {
        segs.push(seg(" ".repeat(7 - spark.len()), Style::default()));
    }
    segs.extend(spark);
    segs.push(match r.cpu_percent {
        Some(cpu) => seg(format!(" {:>4}", percent(cpu)), t.s(cpu_role(cpu))),
        None => seg(format!(" {:>4}", "—"), t.s(Role::Shade)),
    });
    segs
}

/// `▍CODEX · codex-work`: the provider in bold, a named profile in the same hue.
fn group_title_segs(provider: Provider, profile: &str, t: Theme) -> Vec<Seg> {
    let role = t.provider(provider);
    let title = group_title(provider, profile);
    let mut segs = vec![seg("▍", t.s(role))];
    match title.split_once(" · ") {
        Some((base, rest)) => {
            segs.push(seg(base.to_owned(), t.bold(role)));
            segs.push(seg(format!(" · {rest}"), t.s(role)));
        }
        None => segs.push(seg(title, t.bold(role))),
    }
    segs
}

fn agent_cells(
    view: &View<'_>,
    row: &AgentRow,
    plan: &ColumnPlan,
    ctx: &ViewContext,
    at_ms: u64,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (index, &(col, width)) in plan.cols.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(" ".repeat(plan.gap)));
        }
        let (segs, align) = cell(view, row, plan, col, width, ctx, at_ms);
        spans.extend(fit(segs, width, align));
    }
    spans
}

fn state_segs(view: &View<'_>, index: usize, mode: StateMode, t: Theme, at_ms: u64) -> Vec<Seg> {
    let agent = &view.s.agents[index];
    let shown = view.shown[index];
    let style = if agent.liveness == Liveness::Reported {
        t.soft(shown.role())
    } else {
        t.s(shown.role())
    };
    let glyph = if shown == Shown::Working {
        spinner(spinner_phase(agent), at_ms)
    } else {
        shown.glyph()
    };
    let glyph_style = if agent.liveness == Liveness::Reported {
        style.remove_modifier(Modifier::ITALIC)
    } else {
        style
    };
    let mut segs = vec![seg(glyph, glyph_style)];
    if let StateMode::Age(cells) = mode {
        let word = shown.label();
        segs.push(seg(format!(" {word}"), style));
        if let Some(ms) = view.state_age(index) {
            let cells = 8 - tw(word) + cells;
            segs.push(seg(format!("{:>1$}", state_age(ms), cells), style));
        }
    }
    segs
}

/// Last activity: green within 10 s, bright within 5 min, then subdued,
/// but not where a working agent has been silent for long.
fn last_age_role(ago_ms: u64, silent: bool) -> Role {
    if silent {
        Role::Orange
    } else if ago_ms < 10_000 {
        Role::Green
    } else if ago_ms < 300_000 {
        Role::Text
    } else {
        Role::Subtle
    }
}

/// CPU percentages under 1% recede.
fn cpu_role(cpu: f32) -> Role {
    if cpu >= 1.0 { Role::Text } else { Role::Dim }
}

#[allow(clippy::too_many_arguments)]
fn cell(
    view: &View<'_>,
    row: &AgentRow,
    plan: &ColumnPlan,
    col: Col,
    width: usize,
    ctx: &ViewContext,
    at_ms: u64,
) -> (Vec<Seg>, Align) {
    let t = ctx.theme;
    let agent = &view.s.agents[row.index];
    let shade_dash = || vec![seg("—", t.s(Role::Shade))];
    // A stopped process recedes: its name, project and model turn dim.
    let stopped = view.shown[row.index] == Shown::Suspended;
    match col {
        Col::State => (
            state_segs(view, row.index, plan.state, t, at_ms),
            Align::Left,
        ),
        Col::Agent => {
            let prefix = tree_prefix(row);
            let mut segs = vec![seg(prefix.clone(), t.s(Role::Track))];
            let name_style = if stopped || view.parents_only.contains(&row.index) {
                t.s(Role::Dim)
            } else if row.depth == 0 {
                t.bold(Role::Bright)
            } else {
                t.s(Role::Text)
            };
            let name = clean(agent.name.trim());
            match agent.agent_type.as_deref().map(str::trim) {
                Some(kind) if row.depth > 0 && !kind.is_empty() && kind != name => {
                    segs.push(seg(clean(kind), t.s(t.provider_detail(agent.provider))));
                    segs.push(seg(" · ", t.s(Role::Dim)));
                    segs.push(seg(name, name_style));
                }
                _ => segs.push(seg(name, name_style)),
            }
            (segs, Align::Left)
        }
        Col::Surface => match &view.surface[row.index] {
            Some(surface) => (
                vec![seg(
                    surface.clone(),
                    t.s(if stopped { Role::Dim } else { Role::Subtle }),
                )],
                Align::Left,
            ),
            None if row.depth == 0 => (shade_dash(), Align::Left),
            None => (vec![], Align::Left),
        },
        Col::Last => {
            let cells = plan.last_age;
            let mut segs = match agent.last_activity_ms {
                Some(at) => {
                    let ago = at_ms.saturating_sub(at);
                    vec![seg(
                        format!("{:>cells$}", age(ago)),
                        t.s(last_age_role(ago, view.silent[row.index])),
                    )]
                }
                None => vec![seg(format!("{:>cells$}", "—"), t.s(Role::Shade))],
            };
            if plan.tool
                && let Some(tool) = &agent.last_tool
            {
                segs.push(seg("  ", Style::default()));
                let role = if view.shown[row.index] == Shown::Working {
                    Role::Purple
                } else {
                    Role::Subtle
                };
                segs.push(seg(
                    truncate(&tool_label(tool), width.saturating_sub(cells + 2)),
                    t.s(role),
                ));
            }
            (segs, Align::Left)
        }
        Col::Context => (context_segs(agent, plan.ctx, t), Align::Left),
        Col::Model => match &agent.model {
            Some(model) => {
                let short = short_model(model);
                let effort = agent
                    .effort
                    .as_deref()
                    .filter(|e| !e.trim().is_empty())
                    .map(short_effort);
                let role = if stopped { Role::Dim } else { Role::Accent };
                let mut segs = vec![seg(short.clone(), t.s(role))];
                if let Some(effort) = effort
                    && tw(&short) + 1 + tw(&effort) <= width
                {
                    segs.push(seg("·", t.s(Role::Dim)));
                    segs.push(seg(effort, t.s(role)));
                }
                (segs, Align::Left)
            }
            None => (shade_dash(), Align::Left),
        },
        Col::Cpu => match view.owned(row.index) {
            Owned::Own(Some(r)) => (cpu_segs(r, agent.provider, t), Align::Right),
            Owned::Own(None) => (shade_dash(), Align::Right),
            Owned::Hosted(host) => (
                vec![seg(format!("↳ {}", host.pid), t.s(Role::Dim))],
                Align::Left,
            ),
            Owned::InParent => (vec![], Align::Left),
        },
        Col::Project if row.depth == 0 => {
            let role = |role| t.s(if stopped { Role::Dim } else { role });
            let styles = [Role::Soft, Role::Purple].map(role);
            let segs = plan.folders.segs(agent, width, ctx, styles);
            (segs.unwrap_or_default(), Align::Left)
        }
        Col::Project => (vec![], Align::Left),
        Col::Mem => match view.owned(row.index) {
            Owned::Own(Some(r)) => (vec![seg(bytes(r.rss_bytes), t.s(Role::Soft))], Align::Right),
            _ => (vec![], Align::Right),
        },
        Col::Up => match agent.started_at_ms {
            Some(start) => (
                vec![seg(age(at_ms.saturating_sub(start)), t.s(Role::Subtle))],
                Align::Right,
            ),
            None => (shade_dash(), Align::Right),
        },
        Col::Pid => match view.owned(row.index) {
            Owned::Own(_) => (
                vec![seg(agent.owner.pid.to_string(), t.s(Role::Faint))],
                Align::Right,
            ),
            _ => (vec![], Align::Right),
        },
        Col::Hour | Col::Worked | Col::Waited | Col::Wrote => {
            let hour = plan.hour.as_ref().and_then(|t| t.rows.get(&row.index));
            match (hour, col) {
                (Some(hour), Col::Hour) => (hour.strip.clone(), Align::Left),
                (Some(hour), Col::Worked) => (vec![hour.worked.clone()], Align::Right),
                (Some(hour), Col::Waited) => (vec![hour.waited.clone()], Align::Right),
                (Some(hour), _) => (vec![hour.wrote.clone()], Align::Right),
                (None, _) => (vec![], Align::Left),
            }
        }
    }
}

/// Green below 60%, yellow from 60%, red from 90%.
fn severity(fraction: f64) -> Role {
    if fraction >= 0.9 {
        Role::Red
    } else if fraction >= 0.6 {
        Role::Yellow
    } else {
        Role::Green
    }
}

/// A heavy-line meter: the filled part in its severity color on an empty
/// track. Without color the empty cells use a thin line instead.
fn meter(fraction: f64, cells: usize, t: Theme) -> Vec<Seg> {
    meter_in(fraction, cells, severity(fraction), t)
}

fn meter_in(fraction: f64, cells: usize, fill: Role, t: Theme) -> Vec<Seg> {
    let fraction = fraction.clamp(0.0, 1.0);
    let mut filled = (fraction * cells as f64).round() as usize;
    if fraction > 0.0 {
        filled = filled.max(1);
    }
    vec![
        seg("━".repeat(filled), t.s(fill)),
        seg(empty_track(t).repeat(cells - filled), t.s(Role::Track)),
    ]
}

fn empty_track(t: Theme) -> &'static str {
    if t.palette == Palette::Mono {
        "─"
    } else {
        "━"
    }
}

/// Keep the unit in the four cells after the plus, including the step
/// from +999k to +1.0M. Larger SI prefixes fit every u64 count.
fn short_count(n: u64) -> String {
    if n < 999_500 {
        return tokens(n);
    }
    let mut value = n as f64 / 1e6;
    for unit in ['M', 'G', 'T', 'P', 'E'] {
        if value < 9.95 {
            return format!("{value:.1}{unit}");
        }
        if value < 999.5 {
            return format!("{value:.0}{unit}");
        }
        value /= 1e3;
    }
    unreachable!("u64::MAX is less than 19 × 10^18")
}

fn table_tokens(used: u64) -> String {
    let count = tokens(used);
    if count.len() > 5 {
        short_count(used)
    } else {
        count
    }
}

fn shared_context(pid: u32, width: usize) -> String {
    for prefix in ["↳ shared ", "↳ "] {
        let label = format!("{prefix}{pid}");
        if tw(&label) <= width {
            return label;
        }
    }
    // Never cut a PID into another number. DETAILS has the full writer.
    "↳ shared".into()
}

/// Fixed slots for every provider: bar(5) tokens(5) percent(4) +output.
/// The bar and output need different evidence. Either one can fit alone.
fn context_segs(agent: &Agent, mode: CtxMode, t: Theme) -> Vec<Seg> {
    if let Some(writer) = agent.shared_with {
        let text = shared_context(writer.pid, ctx_width(mode));
        return vec![seg(text, t.s(Role::Shade))];
    }
    let usage = &agent.usage;
    let delta = usage.output_since_start.filter(|&n| n > 0);
    let mut segs = Vec::new();
    match (
        usage.context_tokens,
        usage.context_capacity.filter(|&c| c > 0),
    ) {
        (Some(used), Some(capacity)) => {
            if mode.meter {
                segs.extend(meter(used as f64 / capacity as f64, 5, t));
                segs.push(seg(" ", Style::default()));
            }
            segs.push(seg(format!("{:>5}", table_tokens(used)), t.s(Role::Text)));
            let share = context_share(used, capacity, ContextForm::Cell);
            segs.push(seg(format!(" {share:>4}"), t.s(Role::Dim)));
        }
        (Some(used), None) => {
            if mode.meter {
                segs.push(seg("╌╌╌╌╌", t.s(Role::Track)));
                segs.push(seg(" ", Style::default()));
            }
            segs.push(seg(format!("{:>5}", table_tokens(used)), t.s(Role::Text)));
            segs.push(seg("    ?", t.s(Role::Shade)));
        }
        (None, _) => {
            // With no new call yet there is no share to show. Use its
            // space for a known delta even in the ten-cell compact view.
            let pad = if mode.meter { 6 } else { 0 };
            let size = pad + if delta.is_some() && !mode.delta { 4 } else { 5 };
            segs.push(seg(format!("{:>size$}", "—"), t.s(Role::Shade)));
            if mode.delta && delta.is_some() {
                segs.push(seg("     ", Style::default()));
            }
        }
    }
    if (mode.delta || usage.context_tokens.is_none())
        && let Some(out) = delta
    {
        segs.push(seg(format!(" +{}", short_count(out)), t.s(Role::Green)));
    }
    segs
}

// ---------------------------------------------------------------------------
// Events, helpers and coverage cards
// ---------------------------------------------------------------------------

/// Events newest first, even if a producer stored them in another order.
fn sorted_events(snapshot: &Snapshot) -> Vec<&ttam_core::model::Event> {
    let mut events: Vec<_> = snapshot.events.iter().collect();
    events.sort_by_key(|event| std::cmp::Reverse(event.at_ms));
    events
}

/// Each event's line: its age, as wide as the widest of them, its mark and
/// what happened. `spacing` widens the gaps around the mark. The lines name
/// their models as MODEL does when every line still fits in `width`: no
/// name is cut for a model, and a line without a model always means an
/// event without one.
fn event_segs(
    events: &[&ttam_core::model::Event],
    at_ms: u64,
    t: Theme,
    spacing: usize,
    width: usize,
) -> Vec<Vec<Seg>> {
    let cells = age_cells(events.iter().map(|e| at_ms.saturating_sub(e.at_ms)));
    let lines = |with_model| {
        events
            .iter()
            .map(|event| event_line(event, at_ms, t, spacing, cells, with_model))
            .collect::<Vec<_>>()
    };
    let named = lines(true);
    if named.iter().all(|segs| width_of(segs) <= width) {
        named
    } else {
        lines(false)
    }
}

fn event_line(
    event: &ttam_core::model::Event,
    at_ms: u64,
    t: Theme,
    spacing: usize,
    cells: usize,
    with_model: bool,
) -> Vec<Seg> {
    let label = if event.label.trim().is_empty() {
        clean(&event.message)
    } else {
        clean(event.label.trim())
    };
    let (mark, role, verb) = match event.kind {
        EventKind::Started => ("▲", Role::Green, "started".to_owned()),
        EventKind::Ended => ("▼", Role::Red, "ended".to_owned()),
        EventKind::State => {
            let word = event
                .message
                .strip_prefix(&format!("{}: ", event.label))
                .map(str::trim)
                .filter(|w| !w.is_empty() && !event.label.is_empty())
                .unwrap_or("changed state");
            let (mark, role) = match word {
                "waiting" => ("◆", Role::Yellow),
                "suspended" => ("‖", Role::Purple),
                _ => ("◇", Role::Dim),
            };
            (mark, role, clean(word))
        }
    };
    let pad = " ".repeat(1 + spacing);
    let mut segs = vec![
        seg(
            format!("{:>cells$}", age(at_ms.saturating_sub(event.at_ms))),
            t.s(Role::Dim),
        ),
        seg(format!("{pad}{mark}{pad}"), t.s(role)),
    ];
    if let Some(provider) = event.provider {
        segs.push(seg(provider.label(), t.s(t.provider_detail(provider))));
        segs.push(seg(" · ", t.s(Role::Dim)));
    }
    if let Some(model) = event.model.as_deref().filter(|_| with_model) {
        segs.push(seg(short_model(model), t.s(Role::Accent)));
        if let Some(effort) = event.effort.as_deref().filter(|e| !e.trim().is_empty()) {
            segs.push(seg("·", t.s(Role::Dim)));
            segs.push(seg(short_effort(effort), t.s(Role::Accent)));
        }
        segs.push(seg(" · ", t.s(Role::Dim)));
    }
    let unlabelled = event.label.trim().is_empty();
    segs.push(seg(label, t.s(Role::Text)));
    if !unlabelled {
        segs.push(seg(format!(" {verb}"), t.s(Role::Subtle)));
    }
    segs
}

fn draw_events_card(
    buf: &mut Buffer,
    rect: Rect,
    view: &View<'_>,
    state: &UiState,
    ctx: &ViewContext,
    at_ms: u64,
    shown: usize,
) {
    let t = ctx.theme;
    let spacing = state.layout.spacing.into();
    let events = sorted_events(view.s);
    let more = events.len().saturating_sub(shown);
    let title = card_title(t, "EVENTS", (more > 0).then(|| format!("{more} more")));
    let mut block = card_block(t, title, Role::Track);
    if more > 0 {
        block = block.title_bottom(state.pane_key(t, "E", "events", rect.width));
    }
    let inner = card_inner(rect);
    if events.is_empty() {
        put(
            buf,
            inner.x,
            inner.y,
            inner.width as usize,
            vec![seg(
                "No starts or exits since TTAM opened.",
                t.s(Role::Shade),
            )],
            Align::Left,
        );
    }
    let width = inner.width as usize;
    let lines = shown.min(inner.height as usize).min(events.len());
    for (index, segs) in event_segs(&events[..lines], at_ms, t, spacing, width)
        .into_iter()
        .enumerate()
    {
        put(
            buf,
            inner.x,
            inner.y + index as u16,
            width,
            segs,
            Align::Left,
        );
    }
    block.render(rect, buf);
}

/// One helper: its mark, label, detail, memory and PID, with `gap` cells
/// between the columns.
fn helper_line(
    helper: &ttam_core::model::Helper,
    label_w: usize,
    width: usize,
    gap: usize,
    t: Theme,
) -> Vec<Span<'static>> {
    let [mark, label, detail, mem, pid] = helper_segs(helper, t);
    let pid_w = pid.text.len().max(5);
    let detail_w = width.saturating_sub(2 + label_w + gap + gap + 5 + gap + pid_w);
    let space = || Span::raw(" ".repeat(gap));
    let mut spans = fit(vec![mark], 2, Align::Left);
    spans.extend(fit(vec![label], label_w, Align::Left));
    spans.push(space());
    spans.extend(fit(vec![detail], detail_w, Align::Left));
    spans.push(space());
    spans.extend(fit(vec![mem], 5, Align::Right));
    spans.push(space());
    spans.extend(fit(vec![pid], pid_w, Align::Right));
    spans
}

/// A helper's mark, label, detail, memory and PID.
fn helper_segs(helper: &ttam_core::model::Helper, t: Theme) -> [Seg; 5] {
    let role = helper.provider.map_or(Role::Dim, |p| t.provider(p));
    [
        seg("■ ", t.s(role)),
        seg(clean(&helper.label), t.s(Role::Text)),
        seg(
            clean(helper.detail.as_deref().unwrap_or("")),
            t.s(Role::Dim),
        ),
        seg(bytes(helper.rss_bytes), t.s(Role::Soft)),
        seg(helper.owner.pid.to_string(), t.s(Role::Faint)),
    ]
}

fn draw_helpers_card(
    buf: &mut Buffer,
    rect: Rect,
    view: &View<'_>,
    ctx: &ViewContext,
    spacing: usize,
) {
    let t = ctx.theme;
    let s = view.s;
    let block = card_block(
        t,
        card_title(t, "HELPERS", Some("not counted as agents".into())),
        Role::Track,
    );
    let inner = card_inner(rect);
    let width = inner.width as usize;
    let label_w = s
        .helpers
        .iter()
        .map(|h| tw(&clean(&h.label)))
        .max()
        .unwrap_or(0)
        .min(26)
        .min(width / 2);
    for (index, helper) in s.helpers.iter().take(HELPERS_MAX).enumerate() {
        if index as u16 >= inner.height {
            break;
        }
        let line = Line::from(helper_line(helper, label_w, width, GAP + spacing, t));
        put_line(buf, inner.x, inner.y + index as u16, width, &line);
    }
    if s.helpers.len() > HELPERS_MAX && (HELPERS_MAX as u16) < inner.height {
        put(
            buf,
            inner.x,
            inner.y + HELPERS_MAX as u16,
            width,
            vec![seg(
                format!("+{} more", s.helpers.len() - HELPERS_MAX),
                t.s(Role::Shade),
            )],
            Align::Left,
        );
    }
    block.render(rect, buf);
}

fn coverage_mark(severity: Severity, t: Theme) -> Seg {
    match severity {
        Severity::Info => seg("○", t.s(Role::Dim)),
        Severity::Warning => seg("◐", t.s(Role::Yellow)),
        Severity::Error => seg("✗", t.s(Role::Red)),
    }
}

fn coverage_text(severity: Severity, t: Theme) -> Style {
    t.s(if severity == Severity::Info {
        Role::Dim
    } else {
        Role::Text
    })
}

fn exit_text(interval: Duration) -> String {
    format!(
        "exits are detected at the next collection (every {})",
        interval_text(interval)
    )
}

fn interval_text(interval: Duration) -> String {
    let ms = interval.as_millis();
    if ms.is_multiple_of(1000) {
        format!("{} s", ms / 1000)
    } else {
        format!("{:.2} s", interval.as_secs_f64())
    }
}

/// The COVERAGE card's lines: when exits are seen, then at most `max` notes,
/// gaps first.
fn coverage_lines(
    view: &View<'_>,
    ctx: &ViewContext,
    width: usize,
    max: usize,
) -> Vec<Line<'static>> {
    let t = ctx.theme;
    let items = coverage_items(view.s, ctx.interval, t);
    let notes = items.len() - 1;
    let mut lines: Vec<Line<'static>> = items
        .into_iter()
        .take(1 + max)
        .map(|segs| Line::from(fit(segs, width, Align::Left)))
        .collect();
    if notes > max {
        lines.push(Line::from(fit(
            vec![seg(format!("+{} more", notes - max), t.s(Role::Shade))],
            width,
            Align::Left,
        )));
    }
    lines
}

fn sorted_diagnostics(s: &Snapshot) -> Vec<&Diagnostic> {
    let mut diagnostics: Vec<_> = s.diagnostics.iter().collect();
    diagnostics.sort_by_key(|d| match d.severity {
        Severity::Error => 0,
        Severity::Warning => 1,
        Severity::Info => 2,
    });
    diagnostics
}

/// What COVERAGE says: when exits are seen, then every note, gaps first.
fn coverage_items(s: &Snapshot, interval: Duration, t: Theme) -> Vec<Vec<Seg>> {
    let mut items = vec![vec![
        seg("○ ", t.s(Role::Dim)),
        seg(exit_text(interval), t.s(Role::Subtle)),
    ]];
    items.extend(sorted_diagnostics(s).into_iter().map(|diagnostic| {
        vec![
            coverage_mark(diagnostic.severity, t),
            seg(
                format!(" {}", source_name(&diagnostic.source)),
                t.s(Role::Subtle),
            ),
            seg("  ", Style::default()),
            seg(
                clean(&diagnostic.message),
                coverage_text(diagnostic.severity, t),
            ),
        ]
    }));
    items
}

/// COVERAGE's title: how many of its notes are gaps.
fn coverage_title(s: &Snapshot, t: Theme) -> Vec<Seg> {
    let gaps = s
        .diagnostics
        .iter()
        .filter(|d| d.severity != Severity::Info)
        .count();
    card_title(
        t,
        "COVERAGE",
        (gaps > 0).then(|| plural(gaps, "gap", "gaps")),
    )
}

fn draw_coverage_card(
    buf: &mut Buffer,
    rect: Rect,
    view: &View<'_>,
    state: &UiState,
    ctx: &ViewContext,
) {
    let t = ctx.theme;
    let block = card_block(t, coverage_title(view.s, t), Role::Track)
        .title_bottom(state.pane_key(t, "C", "notes", rect.width));
    let inner = card_inner(rect);
    for (index, line) in coverage_lines(view, ctx, inner.width as usize, COVERAGE_MAX)
        .iter()
        .take(inner.height as usize)
        .enumerate()
    {
        put_line(
            buf,
            inner.x,
            inner.y + index as u16,
            inner.width as usize,
            line,
        );
    }
    block.render(rect, buf);
}

// ---------------------------------------------------------------------------
// Details
// ---------------------------------------------------------------------------

struct Field {
    label: &'static str,
    value: String,
    role: Role,
}

fn field(label: &'static str, value: impl Into<String>, role: Role) -> Field {
    Field {
        label,
        value: value.into(),
        role,
    }
}

struct Section {
    title: &'static str,
    fields: Vec<Field>,
}

fn session_short(id: &str) -> String {
    let id = clean(id.trim());
    if tw(&id) > 12 {
        format!("{}…", take_width(&id, 8).0)
    } else {
        id
    }
}

fn detail_sections(
    view: &View<'_>,
    index: usize,
    ctx: &ViewContext,
    at_ms: u64,
    value_width: Option<usize>,
) -> Vec<Section> {
    let s = view.s;
    let agent = &s.agents[index];
    let ago = |at: u64| format!("{} ago", age(at_ms.saturating_sub(at)));
    let mut identity = Vec::new();
    if let Some(kind) = &agent.agent_type {
        identity.push(field("type", clean(kind), Role::Text));
    }
    identity.push(field(
        "liveness",
        match agent.liveness {
            Liveness::Confirmed => "verified · exact live process identity",
            Liveness::Reported => "reported by the provider · parent process verified",
        },
        Role::Text,
    ));
    let threads = view.host(agent.owner).threads;
    let pid = match view.owned(index) {
        Owned::Own(_) => agent.owner.pid.to_string(),
        Owned::Hosted(host) => format!(
            "{} · host shared by {}",
            host.pid,
            plural(threads, "thread", "threads")
        ),
        Owned::InParent => format!("{} · inside the parent process", agent.owner.pid),
    };
    identity.push(field("pid", pid, Role::Text));
    identity.push(field(
        "session",
        session_short(&agent.conversation.session_id),
        Role::Text,
    ));
    identity.push(field(
        "version",
        agent
            .version
            .as_deref()
            .map(clean)
            .unwrap_or_else(|| "—".into()),
        Role::Text,
    ));
    identity.push(field(
        "surface",
        match &agent.surface_source {
            Some(source) if agent.surface.is_some() => format!(
                "{} · {}",
                surface_label(agent.surface.as_deref()),
                clean(source)
            ),
            _ => surface_label(agent.surface.as_deref()),
        },
        Role::Text,
    ));
    identity.push(field(
        "uptime",
        agent
            .started_at_ms
            .map(|at| age(at_ms.saturating_sub(at)))
            .unwrap_or_else(|| "—".into()),
        Role::Text,
    ));
    identity.push(field("evidence", clean(&agent.evidence), Role::Subtle));

    let shown = view.shown[index];
    let mut activity = vec![field(
        "state",
        if shown == Shown::Quiet {
            format!(
                "quiet · reported {} with no activity for 15 min",
                agent.activity.label()
            )
        } else {
            state_text(shown, lasted(view.s, agent, at_ms))
        },
        shown.role(),
    )];
    activity.push(field("source", clean(&agent.activity_source), Role::Subtle));
    activity.push(field(
        "last",
        match (agent.last_activity_ms, &agent.last_tool) {
            (Some(at), Some(tool)) => format!("{} · {}", ago(at), tool_label(tool)),
            (Some(at), None) => ago(at),
            (None, Some(tool)) => tool_label(tool),
            (None, None) => "—".into(),
        },
        if view.silent[index] {
            Role::Orange
        } else {
            Role::Text
        },
    ));
    activity.push(field(
        "model",
        agent
            .model
            .as_deref()
            .map(clean)
            .unwrap_or_else(|| "—".into()),
        if agent.model.is_some() {
            Role::Accent
        } else {
            Role::Shade
        },
    ));
    activity.push(field(
        "effort",
        agent
            .effort
            .as_deref()
            .map(clean)
            .unwrap_or_else(|| "—".into()),
        Role::Text,
    ));
    activity.push(field(
        "project",
        agent
            .project
            .as_deref()
            .map(|p| short_path(p, ctx.home.as_deref(), usize::MAX))
            .unwrap_or_else(|| "—".into()),
        Role::Subtle,
    ));
    if let Some(branch) = &agent.branch {
        activity.push(field("branch", clean(branch), Role::Purple));
    }
    if let Some(main) = &agent.worktree_of {
        let main = short_path(main, ctx.home.as_deref(), usize::MAX);
        activity.push(field("worktree", format!("of {main}"), Role::Subtle));
    }
    if let Some(parent) = agent
        .parent_id
        .as_ref()
        .and_then(|id| s.agents.iter().find(|a| &a.id == id))
    {
        activity.push(field("parent", clean(&parent.name), Role::Text));
    }

    let mut resources = Vec::new();
    match view.owned(index) {
        Owned::Own(Some(r)) => resources.push(field(
            "cpu/mem",
            format!("{} · {}", cpu_text(r.cpu_percent), bytes(r.rss_bytes)),
            Role::Text,
        )),
        Owned::Own(None) => resources.push(field("cpu/mem", "— · not measured", Role::Shade)),
        Owned::Hosted(host) => {
            let numbers = view
                .host(host)
                .usage
                .map(|r| format!(" · {} · {}", cpu_text(r.cpu_percent), bytes(r.rss_bytes)))
                .unwrap_or_default();
            resources.push(field(
                "cpu/mem",
                format!(
                    "host {}{numbers} · counted once for {}",
                    host.pid,
                    plural(threads, "thread", "threads")
                ),
                Role::Text,
            ));
        }
        Owned::InParent => resources.push(field(
            "cpu/mem",
            "counted on the parent process",
            Role::Subtle,
        )),
    }
    let usage = &agent.usage;
    let (mut context, window) = match (
        usage.context_tokens,
        usage.context_capacity.filter(|&c| c > 0),
    ) {
        (Some(used), Some(capacity)) => {
            let (reading, limit) = context_details(used, capacity, value_width);
            (reading, Some(limit))
        }
        (Some(used), None) => (format!("{} · window unknown", tokens(used)), None),
        (None, capacity) => {
            let label = if agent.shared_with.is_some() {
                "accounted to the writing process"
            } else {
                "unknown"
            };
            (label.into(), capacity.map(tokens))
        }
    };
    if let Some(source) = &usage.context_source {
        context.push_str(&format!(" · {}", clean(source)));
    }
    if let Some(at) = usage.context_observed_at_ms {
        context.push_str(&format!(" · {}", ago(at)));
    }
    resources.push(field("context", context, Role::Text));
    // The capacity behind the percentage and where it came from.
    match (window, &usage.context_capacity_source) {
        (Some(capacity), source) => resources.push(field(
            "window",
            format!(
                "{capacity} · {}",
                source
                    .as_deref()
                    .map(clean)
                    .unwrap_or_else(|| "source not recorded".into())
            ),
            Role::Text,
        )),
        (None, _) if usage.context_tokens.is_some() => resources.push(field(
            "window",
            "unknown · no measured or documented capacity, so no %",
            Role::Subtle,
        )),
        (None, _) => {}
    }
    resources.push(match usage.output_since_start {
        Some(n) => field(
            "output",
            format!("{} since TTAM started", out_tokens(n)),
            Role::Green,
        ),
        None => field("output", "—", Role::Shade),
    });
    if let Some(total) = usage.stored_total_tokens {
        resources.push(field(
            "stored",
            format!("{} tokens · historical total, not context", tokens(total)),
            Role::Subtle,
        ));
    }
    if let Some(source) = &usage.source {
        resources.push(field("usage", clean(source), Role::Dim));
    }
    if let Some(writer) = agent.shared_with {
        resources.push(field(
            "shared",
            format!("conversation written by PID {}", writer.pid),
            Role::Subtle,
        ));
    }
    for note in agent.notes.iter().take(8) {
        resources.push(field("note", clean(note), Role::Subtle));
    }
    vec![
        Section {
            title: "IDENTITY",
            fields: identity,
        },
        Section {
            title: "ACTIVITY",
            fields: activity,
        },
        Section {
            title: "RESOURCES AND USAGE",
            fields: resources,
        },
    ]
}

const LABEL_W: usize = 10;

fn field_line(f: &Field, width: usize, t: Theme) -> Line<'static> {
    Line::from(fit(
        vec![
            seg(format!("{:<LABEL_W$}", f.label), t.s(Role::Dim)),
            seg(f.value.clone(), t.s(f.role)),
        ],
        width,
        Align::Left,
    ))
}

fn wrapped_field(f: &Field, width: usize, t: Theme) -> Vec<Line<'static>> {
    let value_w = width.saturating_sub(LABEL_W).max(8);
    wrap(&f.value, value_w)
        .into_iter()
        .enumerate()
        .map(|(index, part)| {
            let label = if index == 0 { f.label } else { "" };
            Line::from(vec![
                Span::styled(format!("{label:<LABEL_W$}"), t.s(Role::Dim)),
                Span::styled(part, t.s(f.role)),
            ])
        })
        .collect()
}

struct DetailsCard {
    title: Vec<Seg>,
    /// Each column's lines and width. The columns share the card's width:
    /// cells that do not divide evenly go to the first ones.
    columns: Vec<(Vec<Line<'static>>, usize)>,
    /// Cells between the columns.
    gap: usize,
}

impl DetailsCard {
    /// The selected session's card. `None` while nothing is selected.
    fn build(
        view: &View<'_>,
        state: &UiState,
        ctx: &ViewContext,
        at_ms: u64,
        width: usize,
    ) -> Option<Self> {
        let t = ctx.theme;
        let index = state
            .selected_id
            .as_ref()
            .and_then(|id| view.s.agents.iter().position(|a| &a.id == id))?;
        let gap = 3 + usize::from(state.layout.spacing);
        // Three columns when wide, two at medium widths, else one.
        let count = if width >= 108 {
            3
        } else if width >= 72 {
            2
        } else {
            1
        };
        let cells = width.saturating_sub(gap * (count - 1));
        let col_w = |index: usize| cells / count + usize::from(index < cells % count);
        let value_width = col_w(count - 1).saturating_sub(LABEL_W);
        let sections = detail_sections(view, index, ctx, at_ms, Some(value_width));
        let section_lines = |section: &Section, w: usize| {
            let mut lines = vec![Line::from(fit(
                vec![seg(section.title, t.bold(Role::Subtle))],
                w,
                Align::Left,
            ))];
            lines.extend(section.fields.iter().map(|f| field_line(f, w, t)));
            lines
        };
        let stack = |sections: &[Section], w: usize| {
            let mut all = Vec::new();
            for (index, section) in sections.iter().enumerate() {
                if index > 0 {
                    all.push(Line::default());
                }
                all.extend(section_lines(section, w));
            }
            all
        };
        let columns = match count {
            3 => sections
                .iter()
                .enumerate()
                .map(|(index, section)| (section_lines(section, col_w(index)), col_w(index)))
                .collect(),
            2 => vec![
                (section_lines(&sections[0], col_w(0)), col_w(0)),
                (stack(&sections[1..], col_w(1)), col_w(1)),
            ],
            _ => vec![(stack(&sections, col_w(0)), col_w(0))],
        };
        let agent = &view.s.agents[index];
        Some(Self {
            title: card_title(t, "DETAILS", Some(truncate(&clean(&agent.name), 40))),
            columns,
            gap,
        })
    }

    fn height(&self) -> usize {
        self.columns
            .iter()
            .map(|(lines, _)| lines.len())
            .max()
            .unwrap_or(0)
    }

    fn draw(&self, buf: &mut Buffer, rect: Rect, t: Theme, clipped: bool) {
        let mut block = card_block(t, self.title.clone(), Role::Track);
        if clipped {
            block = block.title_bottom(bottom_note(t, "Enter: full view ↓".into()));
        }
        let inner = card_inner(rect);
        let mut x = inner.x;
        for (column, col_w) in &self.columns {
            let visible = inner.height as usize;
            for (row, line) in column.iter().take(visible).enumerate() {
                // Never leave a section heading without any of its fields.
                let heading = line.spans.first().is_some_and(|span| {
                    !span.content.trim().is_empty()
                        && span
                            .content
                            .chars()
                            .all(|c| c.is_ascii_uppercase() || c == ' ')
                });
                if heading && row + 1 == visible && column.len() > visible {
                    continue;
                }
                put_line(buf, x, inner.y + row as u16, *col_w, line);
            }
            x += (col_w + self.gap) as u16;
        }
        block.render(rect, buf);
    }
}

const PANEL_BORDER_AT: u16 = 24;
const PANEL_MARGIN_AT: u16 = 40;

/// The border, when it fits, and the space to wrap the content in.
fn panel_rects(body: Rect) -> (Option<Rect>, Rect) {
    if body.width >= PANEL_BORDER_AT && body.height >= 5 {
        let margin = u16::from(body.width >= PANEL_MARGIN_AT);
        let outer = Rect::new(
            body.x + margin,
            body.y,
            body.width - 2 * margin,
            body.height,
        );
        (Some(outer), card_inner(outer))
    } else {
        let content = Rect::new(
            body.x,
            body.y + 1,
            body.width,
            body.height.saturating_sub(1),
        );
        (None, content)
    }
}

/// Give a table the same columns at every height. Add at most one cell
/// of inset per extra column, so the frame never takes back space.
fn panel_table_width(width: u16) -> u16 {
    // Reserve the border and its padding before they appear. Likewise
    // for the two outer margins, so each row stays clear of the border.
    let frame = width.saturating_sub(PANEL_BORDER_AT - 4).min(4);
    let margins = width.saturating_sub(PANEL_MARGIN_AT - 2).min(2);
    width - frame - margins
}

/// A session name identifies the content. Other panels can drop their
/// hints to make room for a page range.
enum ScrollTitle {
    Details(details::Heading),
    WithHints(Vec<Seg>),
    History(pauses::Heading),
}

/// In a short panel keep the last header (column names) and always
/// leave room for a data row.
fn header_rows(content: Rect, headers: usize) -> usize {
    headers.min(usize::from(content.height.saturating_sub(1)))
}

fn scroll_area(
    buf: &mut Buffer,
    body: Rect,
    title: ScrollTitle,
    headers: &[Line<'_>],
    rows: usize,
    window: impl FnOnce(usize, usize) -> Window,
    t: Theme,
) -> (Rect, Window) {
    let (outer, mut content) = panel_rects(body);
    if !headers.is_empty() && content.height > 1 {
        content.width = panel_table_width(body.width);
        content.x = body.x + (body.width - content.width).div_ceil(2);
        let skip = headers.len() - header_rows(content, headers.len());
        for header in &headers[skip..] {
            put_line(buf, content.x, content.y, content.width as usize, header);
            content.y += 1;
            content.height -= 1;
        }
    }
    let height = content.height as usize;
    let win = window(rows, height);
    let note = outer.and_then(|_| scroll_note(&win, rows).map(|note| bottom_note(t, note)));
    let range = (outer.is_none() && win.end - win.start < rows)
        .then(|| format!("{}–{}/{rows}", win.start + 1, win.end));
    let width = usize::from(panel_table_width(body.width));
    let below = outer.map(|_| (width + 2).saturating_sub(note.as_ref().map_or(0, Line::width)));
    let room = range.as_ref().map_or(width, |range| {
        let cells = if !headers.is_empty() {
            format!("{}/{rows}", win.end).len()
        } else {
            tw(range)
        };
        usize::from(body.width).saturating_sub(cells + 1)
    });
    let (mut title, hints, bottom) = match title {
        ScrollTitle::Details(heading) => {
            let (title, arrows) = heading.fit(t, body.width, rows, outer.is_some());
            (title, false, arrows)
        }
        ScrollTitle::WithHints(title) => (title, true, None),
        ScrollTitle::History(heading) => {
            let (title, switch) = heading.fit(room, below.unwrap_or(0), t);
            (title, true, switch)
        }
    };
    if let Some(outer) = outer {
        let mut block = card_block(t, title, Role::Track);
        if let Some(switch) = bottom {
            block = block.title_bottom(switch);
        }
        if let Some(note) = note {
            block = block.title_bottom(note);
        }
        block.render(outer, buf);
    } else {
        let mut width = body.width as usize;
        if let Some(mut range) = range {
            // In a borderless table, prefer the sort shortcut to the first
            // row number. At the smallest size only one process fits.
            if !headers.is_empty()
                && (win.start + 1 == win.end || width_of(&title) + tw(&range) >= width)
            {
                range = format!("{}/{rows}", win.end);
            }
            while hints && title.len() > 1 && width_of(&title) + tw(&range) >= width {
                title.pop();
            }
            if width_of(&title) + tw(&range) >= width {
                range = format!("{}/{}", win.end, rows);
            }
            let cells = tw(&range);
            if cells < width {
                width -= cells;
                buf.set_string(body.x + width as u16, body.y, range, t.s(Role::Dim));
                width -= 1;
            }
        }
        put(buf, body.x, body.y, width, title, Align::Left);
    }
    (content, win)
}

fn draw_scroll_panel(
    buf: &mut Buffer,
    body: Rect,
    title: ScrollTitle,
    lines: &[Line<'_>],
    scroll: &mut PanelScroll,
    t: Theme,
) {
    let (content, win) = scroll_area(
        buf,
        body,
        title,
        &[],
        lines.len(),
        |n, h| scroll.window(n, h),
        t,
    );
    for (row, line) in lines[win.start..win.end].iter().enumerate() {
        put_line(
            buf,
            content.x,
            content.y + row as u16,
            content.width as usize,
            line,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn panel_area(
    buf: &mut Buffer,
    body: Rect,
    view: &View<'_>,
    state: &mut UiState,
    ctx: &ViewContext,
    compact: bool,
    panel_lines: usize,
    summary: bool,
) -> Rect {
    let (table, panel) = panel_split(body, view, compact, panel_lines, summary);
    if let Some(table) = table {
        draw_table(buf, table, view, state, ctx, view.at_ms, false, true);
    }
    panel
}

/// Share the screen if the table can keep six rows or show all its rows.
/// A summary can borrow one of those rows once the split is decided.
fn panel_split(
    body: Rect,
    view: &View<'_>,
    compact: bool,
    panel_lines: usize,
    summary: bool,
) -> (Option<Rect>, Rect) {
    if compact || view.s.generation == 0 {
        return (None, body);
    }
    let has_rows = view.agent_rows > 0;
    let table_nat = if has_rows {
        4 + view.rows.len() as u16
    } else {
        5
    };
    let keep = if has_rows {
        4 + 6.min(view.rows.len() as u16)
    } else {
        5
    };
    // Let the list decide whether to share the screen. Only then can a
    // summary borrow one table row, still within the same half-screen cap.
    let want = |lines: usize| lines.saturating_add(2).clamp(6, u16::MAX as usize) as u16;
    let cap = (body.height / 2).max(6);
    if body.height.saturating_sub(want(panel_lines).min(cap)) < keep {
        return (None, body);
    }
    let want = want(panel_lines + usize::from(summary));
    let table_h = table_nat.min(body.height.saturating_sub(want.min(cap)));
    let table = Rect::new(body.x + 1, body.y, body.width.saturating_sub(2), table_h);
    let height = (body.height - table_h).min(want);
    (
        Some(table),
        Rect::new(body.x, body.y + table_h, body.width, height),
    )
}

fn event_lines(
    view: &View<'_>,
    at_ms: u64,
    width: usize,
    t: Theme,
    spacing: usize,
) -> Vec<Line<'static>> {
    let events = sorted_events(view.s);
    if events.is_empty() {
        return vec![Line::from(fit(
            vec![seg(
                "No starts or exits since TTAM opened.",
                t.s(Role::Shade),
            )],
            width,
            Align::Left,
        ))];
    }
    let events = &events[..events.len().min(EVENTS_MAX)];
    event_segs(events, at_ms, t, spacing, width)
        .into_iter()
        .map(|segs| Line::from(fit(segs, width, Align::Left)))
        .collect()
}

fn draw_panel(
    buf: &mut Buffer,
    body: Rect,
    view: &View<'_>,
    state: &mut UiState,
    ctx: &ViewContext,
    at_ms: u64,
    compact: bool,
) {
    // When the table fits above a panel it takes height only, so the same
    // wrapped lines determine the panel's height and go on screen.
    let width = panel_rects(body).1.width as usize;
    let t = ctx.theme;
    let (title, lines) = match state.panel {
        Panel::None => return,
        Panel::Details => return details::draw(buf, body, view, state, ctx),
        Panel::Events => {
            let count = view.s.events.len().min(EVENTS_MAX);
            (
                ScrollTitle::History(pauses::Heading::Events(count)),
                event_lines(view, at_ms, width, t, state.layout.spacing.into()),
            )
        }
        Panel::Pauses => {
            return pauses::List::of(view).draw(buf, body, view, state, ctx, compact);
        }
        Panel::Usage => {
            state.usage_drawn = true;
            (
                ScrollTitle::WithHints(card_title(
                    t,
                    "USAGE",
                    Some("sources and reset times · U closes".into()),
                )),
                usage_detail_lines(view, ctx, at_ms, width),
            )
        }
        Panel::Coverage => {
            let mut title = coverage_title(view.s, t);
            title.push(seg(" · C closes", t.s(Role::Dim)));
            (
                ScrollTitle::WithHints(title),
                coverage_detail_lines(view, ctx, width),
            )
        }
        Panel::Resources(order) => {
            let rows = view.s.resources.len() + view.s.helpers.len();
            let rect = panel_area(buf, body, view, state, ctx, compact, rows + 1, false);
            return resources::draw(buf, rect, view, order, &mut state.panel_scroll, ctx);
        }
    };
    let rect = panel_area(buf, body, view, state, ctx, compact, lines.len(), false);
    draw_scroll_panel(buf, rect, title, &lines, &mut state.panel_scroll, t);
}

fn coverage_label(severity: Severity) -> &'static str {
    match severity {
        Severity::Info => "info",
        Severity::Warning => "gap",
        Severity::Error => "error",
    }
}

fn coverage_detail_lines(view: &View<'_>, ctx: &ViewContext, width: usize) -> Vec<Line<'static>> {
    let t = ctx.theme;
    let s = view.s;
    let mut lines = Vec::new();
    if let Some(stall) = &ctx.waiting {
        // A filename can contain consecutive spaces.
        for part in wrap_words(waiting(stall, view.at_ms).split(' '), width) {
            lines.push(Line::styled(part, t.bold(Role::Yellow)));
        }
        if s.generation == 0 || s.diagnostics.is_empty() {
            return lines;
        }
        lines.push(Line::default());
        lines.push(Line::styled("Last scan", t.bold(Role::Bright)));
    }
    if s.generation == 0 {
        return vec![Line::styled("Collecting…", t.s(Role::Dim))];
    }
    if s.diagnostics.is_empty() {
        lines.push(Line::styled("No coverage notes.", t.s(Role::Subtle)));
    }
    let indented = width.saturating_sub(2);
    for d in sorted_diagnostics(s) {
        let mark = coverage_mark(d.severity, t);
        let heading = format!(
            "{} · {}",
            coverage_label(d.severity),
            source_name(&d.source)
        );
        for (i, part) in wrap(&heading, indented).into_iter().enumerate() {
            let bullet = if i == 0 { &mark.text } else { " " };
            lines.push(Line::styled(format!("{bullet} {part}"), mark.style));
        }
        for part in wrap(&clean(&d.message), indented) {
            lines.push(Line::styled(
                format!("  {part}"),
                coverage_text(d.severity, t),
            ));
        }
    }
    if ctx.waiting.is_none() {
        lines.push(Line::default());
        for part in wrap(&exit_text(ctx.interval), width) {
            lines.push(Line::styled(part, t.s(Role::Dim)));
        }
    }
    lines
}

// ---------------------------------------------------------------------------
// Help
// ---------------------------------------------------------------------------

enum HelpEntry {
    /// Text across the whole width, without a key.
    Paragraph(&'static str),
    Heading(&'static str),
    Pair(&'static str, String),
    /// A state's glyph and word, drawn in the table's style for that state.
    State(Shown, &'static str),
}

/// The help's states, each with what it says of a row.
const STATES: [(Shown, &str); 7] = [
    (
        Shown::Working,
        "the provider last recorded a turn in progress",
    ),
    (Shown::Waiting, "waiting for you (approval or input)"),
    (Shown::Shell, "running a shell command you started"),
    (Shown::Idle, "loaded and idle"),
    (Shown::Suspended, "process stopped"),
    (
        Shown::Quiet,
        "a reported subagent silent for 15 min; display only",
    ),
    (Shown::Unknown, "no trustworthy activity signal"),
];

/// The help's terms.
const TERMS: [(&str, &str); 12] = [
    ("12m", "beside a state: how long the session has been in it"),
    (
        "last",
        "orange: working, but the newest activity, model call and output recorded of it and of its current subagents are 15 min old or older. It may run a long command, hang, or wait for an approval, which Codex and Antigravity do not record",
    ),
    ("verified", "an exact live process owns the row"),
    (
        "reported",
        "softer italic state: the provider reports this subagent; its parent process is verified",
    ),
    (
        "surface",
        "where a session runs: T3 Code, VS Code, SDK, exec, CLI, or app-server for a Codex app-server whose client is not named. A child shows one only when it differs from its parent's. Details name the evidence",
    ),
    (
        "↳ pid",
        "one process hosts several threads; its CPU, memory and PID show once, in their columns on the group's host line",
    ),
    (
        "↳ shared",
        "another process writes this conversation; stats show there",
    ),
    (
        "context",
        "meter, latest-call tokens and %; green below 60%, yellow from 60%, red from 90%. % only with a known window; ? means the window is unknown. Details name the window's source",
    ),
    ("+out", "green: output tokens since TTAM started"),
    (
        "● live",
        "usage read just now · ○ cached reading · – reset: the window restarted",
    ),
    (
        "│ in PLAN",
        "how much of the limit's time had passed when it was read; a meter filled beyond it is used faster than time passes. Yellow beside the meter (out in 1d1h, ~1d1h): when the limit runs out at its rate so far, a five-hour limit at that of the last hour, if well before its reset",
    ),
    (
        "last hour",
        "each cell of the timeline has the state that took most of it: ▆ is working, ▁ idle and ║ suspended, and the other marks are STATE's. A shorter wait counts in WAITED all the same. Codex and Antigravity record no wait for an approval, so theirs counts as work. WROTE counts output tokens, those of subagents too, also of ones that ended. A strip is blank where TTAM has no history of the row, and ? where TTAM does not know. TTAM keeps it in memory, so it begins anew with TTAM",
    ),
];

/// The help's states and terms, which the page shows too.
#[derive(Serialize)]
pub(crate) struct Legend {
    states: Vec<LegendState>,
    terms: Vec<LegendTerm>,
}

#[derive(Serialize)]
struct LegendState {
    mark: &'static str,
    word: &'static str,
    role: String,
    text: &'static str,
}

#[derive(Serialize)]
struct LegendTerm {
    term: &'static str,
    text: &'static str,
}

impl Legend {
    pub(crate) fn new() -> Self {
        Self {
            states: STATES
                .map(|(shown, text)| LegendState {
                    mark: shown.glyph(),
                    word: shown.label(),
                    role: shown.role().page_name(),
                    text,
                })
                .into(),
            terms: TERMS.map(|(term, text)| LegendTerm { term, text }).into(),
        }
    }
}

fn help_entries(ctx: &ViewContext) -> Vec<HelpEntry> {
    use HelpEntry::*;
    let mut entries = vec![
        Paragraph("TTAM shows the coding agent sessions on this machine at a glance: Claude Code, Codex, Antigravity, the Cursor CLI and the Grok CLI, with what each is doing, its context and its CPU and memory, and how much of each account's plan is left. It reads what the agents record, changes none of their files and sends no telemetry. Its one action is ending a session's process with x, after you confirm. It never sends an agent a prompt or changes its settings."),
        Heading("KEYS"),
        Pair("↑↓ j k", "select a session; DETAILS shows it and the list scrolls with it".into()),
        Pair("PgUp PgDn", "move one page".into()),
        Pair("Home End", "first or last session".into()),
        Pair("w", "next session shown waiting, and after the last one the first".into()),
        Pair("W", "pauses in the last hour and time waiting together. Pick a pause with ↑↓, then Enter to select its session".into()),
        Pair("/", "match words across name, project, branch, model, effort, state, provider, profile, surface, tool, agent type, liveness, session ID or PID. Try /codex working".into()),
        Pair("Esc", "clear the filter, close a panel, or clear the selection, which hides DETAILS".into()),
        Pair("Enter", "full details for the selected session. End shows its last hour".into()),
        Pair("← →", "in full DETAILS, compare the previous or next matching session".into()),
        Pair("R", "hosts and helpers by CPU. Tab for memory. R or Esc returns".into()),
        Pair("p", "show or hide PLAN, the account usage".into()),
        Pair("e", "show or hide EVENTS".into()),
        Pair("h", "show or hide HELPERS, the helper processes".into()),
        Pair("c / C", "show or hide COVERAGE / read all notes, gaps first".into()),
        Pair("", "Toggles last for this session. [panes] and [layout] in the configuration file set the defaults, the order, which panes stay longest when space is short and the spacing. s edits them".into()),
        Pair("E", "all events. Tab for waits and stops in the last hour".into()),
        Pair(
            "u",
            if ctx.live_usage.any() {
                format!(
                    "refresh live usage now (private account queries, no model calls){}",
                    ctx.live_usage.off_note()
                )
            } else {
                format!("live usage is off; {}", ctx.live_usage.off_hint())
            },
        ),
        Pair("U", "usage details: every window with its scope, reset and read time, sources and notes".into()),
        Pair("t", "show or hide the timeline: what each session did in the last hour, how long it worked and how long it waited for you. The table leaves out columns to make room".into()),
        Pair("s", "settings: every option with its file key, edited in place and saved to the configuration file at once".into()),
        Pair("x", "end the selected session's process. A dialog shows what ends. Only y confirms, any other key cancels. Unix sends SIGTERM. Windows always ends the process forcibly".into()),
        Pair("X", "the same with SIGKILL on Unix".into()),
        Pair("?", "this help".into()),
        Pair("q Ctrl-C", "quit".into()),
        Heading("STATES"),
    ];
    entries.extend(STATES.map(|(shown, text)| State(shown, text)));
    entries.push(Heading("TERMS"));
    entries.extend(TERMS.map(|(term, text)| Pair(term, text.into())));
    entries.extend([
        Heading("ABOUT"),
        Pair(
            "theme",
            format!("{} ({})", ctx.theme.palette.name(), ctx.theme_reason),
        ),
        Pair("version", ctx.versions.app.clone()),
        Pair("core", ctx.versions.core.clone()),
    ]);
    entries
}

fn help_lines(ctx: &ViewContext, width: usize) -> Vec<Line<'static>> {
    let t = ctx.theme;
    let key_w = 12.min(width / 3);
    let mut lines = Vec::new();
    for entry in help_entries(ctx) {
        // Keys are bold; states use their table style, so help explains the
        // colors too.
        let (key, style, text) = match entry {
            HelpEntry::Paragraph(text) => {
                lines.extend(
                    wrap(text, width)
                        .into_iter()
                        .map(|part| Line::from(Span::styled(part, t.s(Role::Text)))),
                );
                continue;
            }
            HelpEntry::Heading(title) => {
                if !lines.is_empty() {
                    lines.push(Line::default());
                }
                lines.push(Line::from(vec![Span::styled(title, t.bold(Role::Subtle))]));
                continue;
            }
            HelpEntry::Pair(key, text) => (key.to_owned(), t.bold(Role::Bright), text),
            HelpEntry::State(shown, text) => (
                format!("{} {}", shown.glyph(), shown.label()),
                t.s(shown.role()),
                text.to_owned(),
            ),
        };
        for (index, part) in wrap(&text, width.saturating_sub(key_w + 1))
            .into_iter()
            .enumerate()
        {
            let key_text = if index == 0 {
                key.clone()
            } else {
                String::new()
            };
            let mut spans = fit(vec![seg(key_text, style)], key_w, Align::Left);
            spans.push(Span::raw(" "));
            spans.push(Span::styled(part, t.s(Role::Text)));
            lines.push(Line::from(spans));
        }
    }
    lines
}

fn draw_help(buf: &mut Buffer, body: Rect, state: &mut UiState, ctx: &ViewContext) {
    let t = ctx.theme;
    let width = body.width.min(100);
    let content_w = panel_rects(Rect { width, ..body }).1.width as usize;
    let lines = help_lines(ctx, content_w);
    let height = (lines.len() + 2).min(body.height as usize) as u16;
    let rect = Rect::new(
        body.x + (body.width - width) / 2,
        body.y + (body.height - height) / 2,
        width,
        height,
    );
    draw_scroll_panel(
        buf,
        rect,
        ScrollTitle::WithHints(card_title(t, "HELP", Some(PRODUCT_NAME.into()))),
        &lines,
        &mut state.help_scroll,
        t,
    );
}

// ---------------------------------------------------------------------------
// Kill confirmation
// ---------------------------------------------------------------------------

/// The kill confirmation's rectangle and lines: a small centred modal over
/// the dashboard, with the facts `ttam kill` prints. `None` when the window
/// cannot show every fact, so the dialog cannot be confirmed. The heading,
/// blank lines, demo note and key line go first, in that order (the footer
/// also shows the keys), and the agent's name takes at most two lines.
fn kill_layout(
    area: Rect,
    dialog: &KillDialog,
    demo: bool,
    graceful: bool,
    ctx: &ViewContext,
    at_ms: u64,
) -> Option<(Rect, Vec<Line<'static>>)> {
    let t = ctx.theme;
    // draw() shows only a one-line summary below this size.
    if area.width < 20 || area.height < 5 {
        return None;
    }
    let body = Rect::new(area.x, area.y + 1, area.width, area.height - 2);
    // Room on both sides, so the dialog stays apart from the cards below.
    // Narrow windows keep one column on each side.
    let side = if body.width > 46 { 6 } else { 2 };
    let width = body.width.saturating_sub(side).min(60);
    let content_w = width.saturating_sub(4) as usize;
    let label_w = 10;
    if content_w < label_w + 1 + 8 {
        return None;
    }
    let value_w = content_w - label_w - 1;
    let forced = dialog.stop == Stop::Forced || !graceful;
    let mut facts = Vec::new();
    for (label, value) in crate::confirm::facts(&dialog.target, dialog.stop, graceful, at_ms) {
        let (value, style) = match label {
            "Agent" => (clean(&value), t.s(Role::Bright)),
            "Provider" => (value, t.s(t.provider(dialog.target.provider))),
            "Project" => (
                short_path(&clean(&value), ctx.home.as_deref(), value_w),
                t.s(Role::Soft),
            ),
            "Also ends" if dialog.target.ends_with.total() > 0 => (value, t.s(Role::Yellow)),
            "Note" => (value, t.s(Role::Yellow)),
            // Bold as well, so a forced stop stands out in mono.
            "Stop" if forced => (value, t.bold(Role::Red)),
            "Stop" => (value, t.s(Role::Yellow)),
            _ => (value, t.s(Role::Text)),
        };
        let mut parts = wrap(&value, value_w);
        if parts.is_empty() {
            parts.push(String::new());
        }
        if label == "Agent" && parts.len() > 2 {
            let rest = parts[1..].join(" ");
            parts.truncate(1);
            parts.push(truncate(&rest, value_w));
        }
        for (index, part) in parts.into_iter().enumerate() {
            let key = if index == 0 { label } else { "" };
            let mut spans = fit(vec![seg(key, t.s(Role::Dim))], label_w, Align::Left);
            spans.push(Span::raw(" "));
            spans.push(Span::styled(part, style));
            facts.push(Line::from(spans));
        }
    }
    let heading = Line::from(Span::styled(
        truncate(crate::confirm::HEADING, content_w),
        t.bold(Role::Bright),
    ));
    let note = demo.then(|| {
        Line::from(Span::styled(
            truncate(crate::confirm::DEMO_NOTE, content_w),
            t.s(Role::Subtle),
        ))
    });
    let capped = t.keycap_bg().is_some();
    let key = |text: &str| {
        if capped {
            seg(format!(" {text} "), t.keycap())
        } else {
            seg(text.to_owned(), t.bold(Role::Bright))
        }
    };
    let keys = Line::from(fit(
        vec![
            key("y"),
            seg(" kill   ", t.s(Role::Subtle)),
            key("any other key"),
            seg(" cancel", t.s(Role::Subtle)),
        ],
        content_w,
        Align::Left,
    ));
    let room = body.height.saturating_sub(2) as usize;
    // (heading, blank lines, demo note, key line), fullest first.
    let lines = [
        (true, true, true, true),
        (true, false, true, true),
        (false, false, true, true),
        (false, false, false, true),
        (false, false, false, false),
    ]
    .into_iter()
    .map(|(head, blanks, extra, with_keys)| {
        let mut lines = Vec::new();
        if head {
            lines.push(heading.clone());
            if blanks {
                lines.push(Line::default());
            }
        }
        lines.extend(facts.iter().cloned());
        if blanks {
            lines.push(Line::default());
        }
        if extra {
            lines.extend(note.clone());
        }
        if with_keys {
            lines.push(keys.clone());
        }
        lines
    })
    .find(|lines| lines.len() <= room)?;
    let height = lines.len() as u16 + 2;
    let rect = Rect::new(
        body.x + (body.width - width) / 2,
        body.y + (body.height - height) / 2,
        width,
        height,
    );
    Some((rect, lines))
}

/// Draw the dialog that [`kill_layout`] placed.
fn draw_kill(buf: &mut Buffer, area: Rect, rect: Rect, lines: &[Line<'_>], ctx: &ViewContext) {
    // A blank column on each side separates the dialog from the cards.
    let margin = u16::from(rect.x > area.x);
    Clear.render(
        Rect::new(
            rect.x - margin,
            rect.y,
            rect.width + 2 * margin,
            rect.height,
        ),
        buf,
    );
    let inner = card_inner(rect);
    for (row, line) in lines.iter().take(inner.height as usize).enumerate() {
        put_line(
            buf,
            inner.x,
            inner.y + row as u16,
            inner.width as usize,
            line,
        );
    }
    card_block(ctx.theme, card_title(ctx.theme, "KILL", None), Role::Red).render(rect, buf);
}

// ---------------------------------------------------------------------------
// Plain output (--once and redirected streams)
// ---------------------------------------------------------------------------

/// The most helpers and coverage notes `--once` lists.
const ONCE_MAX: usize = 32;

/// The line that counts the `what` beyond [`ONCE_MAX`], when there are any.
fn once_more(out: &mut String, total: usize, what: &str) {
    use std::fmt::Write as _;
    if total > ONCE_MAX {
        let _ = writeln!(out, "  … {} more {what}", total - ONCE_MAX);
    }
}

/// A stable, escape-free snapshot for `--once` and redirection. Ages are
/// relative to the snapshot's capture time, and usage to when its windows
/// were chosen.
pub fn format_once(snapshot: &Snapshot) -> String {
    use std::fmt::Write as _;
    let at_ms = snapshot.captured_at_ms;
    let view = View::build(snapshot, "", at_ms);
    let home = ttam_core::settings::user_home()
        .ok()
        .map(|path| path.to_string_lossy().into_owned());
    let c = view.counts();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{PRODUCT_NAME}{}",
        if snapshot.host.trim().is_empty() {
            String::new()
        } else {
            format!(" · {}", clean(&snapshot.host))
        }
    );
    let mut counts = vec![
        plural(c.agents, "agent", "agents"),
        format!("{} working", c.working),
    ];
    for (n, label) in [
        (c.waiting, "waiting"),
        (c.shell, "shell"),
        (c.idle, "idle"),
        (c.suspended, "suspended"),
        (c.quiet, "quiet"),
        (c.unknown, "unknown"),
    ] {
        if n > 0 {
            counts.push(format!("{n} {label}"));
        }
    }
    if c.subagents > 0 {
        counts.push(format!(
            "{} ({} reported)",
            plural(c.subagents, "subagent", "subagents"),
            c.reported
        ));
    }
    let _ = writeln!(out, "{}", counts.join(" · "));
    if snapshot.resources.is_empty() {
        let _ = writeln!(out, "resources: not measured");
    } else {
        let cpu = total_cpu(snapshot.resources.iter().map(|r| r.cpu_percent));
        let mem = snapshot
            .resources
            .iter()
            .map(|r| r.rss_bytes)
            .fold(0, u64::saturating_add);
        let mut line = format!(
            "cpu {} · mem {} · {} hosting process{}, each counted once",
            cpu_text(cpu),
            bytes(mem),
            snapshot.resources.len(),
            if snapshot.resources.len() == 1 {
                ""
            } else {
                "es"
            }
        );
        if let Some(load) = snapshot.load_average {
            line.push_str(&format!(
                " · load {:.2} {:.2} {:.2}",
                load[0], load[1], load[2]
            ));
        }
        let _ = writeln!(out, "{line}");
    }
    let _ = writeln!(
        out,
        "scan {} ms · generation {}",
        snapshot.collection_ms, snapshot.generation
    );
    if snapshot.generation == 0 {
        let _ = writeln!(out, "\nWaiting for the first collection.");
    } else if snapshot.agents.is_empty() {
        let _ = writeln!(out, "\n{}", no_sessions());
    }
    for row in &view.rows {
        match row {
            Row::Group(g) => {
                let mut title = format!(
                    "\n{} · {}",
                    group_title(g.provider, &g.profile),
                    plural(g.sessions, "session", "sessions")
                );
                if g.subagents > 0 {
                    title.push_str(&format!(
                        " · {}",
                        plural(g.subagents, "subagent", "subagents")
                    ));
                }
                for host in &g.hosts {
                    let numbers = view
                        .host(*host)
                        .usage
                        .map(|r| {
                            format!(
                                " · cpu {} · mem {}",
                                cpu_text(r.cpu_percent),
                                bytes(r.rss_bytes)
                            )
                        })
                        .unwrap_or_default();
                    title.push_str(&format!(
                        " · host {}{numbers} · {}",
                        host.pid,
                        plural(view.host(*host).threads, "thread", "threads")
                    ));
                }
                let _ = writeln!(out, "{title}");
            }
            Row::Agent(a) => {
                let _ = writeln!(
                    out,
                    "  {}{}",
                    tree_prefix(a),
                    once_agent(&view, a, at_ms, home.as_deref())
                );
            }
            // The group's title lists every host.
            Row::Host(..) | Row::Gap => {}
        }
    }
    let usage_at = snapshot.usage_at_ms.unwrap_or(at_ms);
    if snapshot.account_usage.is_empty() {
        let _ = writeln!(
            out,
            "\nUsage:\n  no readings · passive mode reads provider caches only"
        );
    } else {
        let _ = writeln!(
            out,
            "\nUsage, with the time to each reset (`ttam usage` says more):"
        );
        let usage = blocks::once_usage(&snapshot.account_usage, &snapshot.homes, usage_at);
        for line in usage.lines() {
            let _ = writeln!(out, "  {line}");
        }
    }
    let events = sorted_events(snapshot);
    if !events.is_empty() {
        let _ = writeln!(out, "\nEvents (newest first):");
        let events = &events[..events.len().min(EVENTS_MAX)];
        let lines = event_segs(events, at_ms, Theme::new(Palette::Mono), 0, usize::MAX);
        for (event, segs) in events.iter().zip(lines) {
            // Drop the right-aligned age cell; print it as a readable age.
            let text: String = segs.into_iter().skip(1).map(|s| s.text).collect();
            let _ = writeln!(
                out,
                "  {:>4} ago {}",
                age(at_ms.saturating_sub(event.at_ms)),
                text.trim()
            );
        }
    }
    if !snapshot.helpers.is_empty() {
        let _ = writeln!(out, "\nHelpers (not counted as agents):");
        for helper in snapshot.helpers.iter().take(ONCE_MAX) {
            let detail = helper
                .detail
                .as_deref()
                .map(|d| format!(" · {}", clean(d)))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "  {}{detail} · pid {} · cpu {} · mem {}",
                clean(&helper.label),
                helper.owner.pid,
                cpu_text(helper.cpu_percent),
                bytes(helper.rss_bytes)
            );
        }
        once_more(&mut out, snapshot.helpers.len(), "helpers");
    }
    if !snapshot.diagnostics.is_empty() {
        let _ = writeln!(out, "\nCoverage:");
        for diagnostic in snapshot.diagnostics.iter().take(ONCE_MAX) {
            let label = coverage_label(diagnostic.severity);
            let _ = writeln!(
                out,
                "  {label} · {}: {}",
                source_name(&diagnostic.source),
                clean(&diagnostic.message)
            );
        }
        once_more(&mut out, snapshot.diagnostics.len(), "coverage notes");
    }
    let _ = writeln!(
        out,
        "\nVerified rows have an exact live owner. Reported subagents come from provider metadata under a verified parent. Context is the latest call only; unknown stays unknown."
    );
    out
}

/// How long the row has been in its state, where that is known. It had lasted
/// until the pass, also when the clock went back since. A session that was
/// resumed can have gone idle before it started here.
fn lasted(s: &Snapshot, agent: &Agent, at_ms: u64) -> Option<u64> {
    let since = agent.activity_since_ms?;
    let since = since.max(agent.started_at_ms.unwrap_or(0));
    Some(at_ms.max(s.captured_at_ms).saturating_sub(since))
}

/// A state and how long it has been so.
fn state_text(shown: Shown, lasted: Option<u64>) -> String {
    match lasted {
        Some(ms) if shown != Shown::Quiet => format!("{} for {}", shown.label(), age(ms)),
        _ => shown.label().to_owned(),
    }
}

fn once_agent(view: &View<'_>, row: &AgentRow, at_ms: u64, home: Option<&str>) -> String {
    let agent = &view.s.agents[row.index];
    let mut parts = vec![
        agent_name_text(agent, row.depth),
        state_text(view.shown[row.index], lasted(view.s, agent, at_ms)),
        match agent.liveness {
            Liveness::Confirmed => "verified".into(),
            Liveness::Reported => "reported".into(),
        },
    ];
    if let Some(surface) = &view.surface[row.index] {
        parts.push(format!("surface {surface}"));
    }
    match view.owned(row.index) {
        Owned::Own(resource) => {
            parts.push(format!("pid {}", agent.owner.pid));
            if let Some(r) = resource {
                parts.push(format!(
                    "cpu {} · mem {}",
                    cpu_text(r.cpu_percent),
                    bytes(r.rss_bytes)
                ));
            }
        }
        Owned::Hosted(host) => parts.push(format!("hosted by pid {}", host.pid)),
        Owned::InParent => parts.push(format!("in parent pid {}", agent.owner.pid)),
    }
    if let Some(model) = &agent.model {
        parts.push(model_text(agent, model));
    }
    if let Some(writer) = agent.shared_with {
        parts.push(format!("context on shared writer pid {}", writer.pid));
    } else {
        parts.push(
            match (
                agent.usage.context_tokens,
                agent.usage.context_capacity.filter(|&c| c > 0),
            ) {
                (Some(used), Some(capacity)) => {
                    let (value, limit) = context_counts(used, capacity);
                    let share = context_share(used, capacity, ContextForm::Full);
                    format!("context {value}/{limit} {share}")
                }
                (Some(used), None) => format!("context {} of unknown window", tokens(used)),
                (None, _) => "context —".into(),
            },
        );
    }
    if let Some(out) = agent.usage.output_since_start.filter(|&n| n > 0) {
        parts.push(format!("{} out", out_tokens(out)));
    }
    match (agent.last_activity_ms, &agent.last_tool) {
        (Some(at), Some(tool)) => parts.push(format!(
            "last {} ago {}",
            age(at_ms.saturating_sub(at)),
            tool_label(tool)
        )),
        (Some(at), None) => parts.push(format!("last {} ago", age(at_ms.saturating_sub(at)))),
        (None, Some(tool)) => parts.push(format!("last tool {}", tool_label(tool))),
        (None, None) => {}
    }
    if let Some(start) = agent.started_at_ms {
        parts.push(format!("up {}", age(at_ms.saturating_sub(start))));
    }
    if row.depth == 0
        && let Some(project) = project_of(agent)
    {
        parts.push(short_path(project, home, 60));
        if let Some(branch) = &agent.branch {
            parts.push(format!("branch {}", clean(branch)));
        }
    }
    parts.join(" · ")
}

// ---------------------------------------------------------------------------
// Deterministic exports for review frames and golden tests
// ---------------------------------------------------------------------------

/// Render scripted frames through the production renderer.
///
/// Used by `examples/render_frames.rs` and the golden-frame tests. Every
/// frame here is drawn by the same `draw` function as the live view.
pub mod export {
    use super::*;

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
        use KeyCode::*;
        let now = ttam_core::demo::FROZEN_NOW_MS;
        let demo = ttam_core::demo::snapshot_at(now);
        let mut out = Vec::new();
        for (w, h) in [
            (200, 50),
            (160, 40),
            (120, 30),
            (100, 24),
            (80, 24),
            (60, 20),
            (100, 12),
            (80, 12),
            (60, 10),
            (40, 12),
            (24, 8),
            (20, 5),
            (10, 3),
            (1, 1),
        ] {
            out.push(Scenario::new(format!("dark-{w}x{h}"), demo.clone(), w, h));
        }
        for palette in [Palette::Light, Palette::Ansi, Palette::Mono] {
            out.push(
                Scenario::new(
                    format!("{}-120x30", palette_slug(palette)),
                    demo.clone(),
                    120,
                    30,
                )
                .palette(palette),
            );
        }
        // The light theme at every review size.
        for (w, h) in [(200, 50), (160, 40), (100, 24), (80, 24), (60, 20)] {
            out.push(
                Scenario::new(format!("light-{w}x{h}"), demo.clone(), w, h).palette(Palette::Light),
            );
        }
        // At 160x48 EVENTS outranks DETAILS, so the selected session's
        // DETAILS is the clipped card until EVENTS is hidden.
        out.push(
            Scenario::new("dark-160x48-selected", demo.clone(), 160, 48)
                .with(vec![Step::Select("Garden planner")]),
        );
        out.push(
            Scenario::new("dark-160x48-details", demo.clone(), 160, 48).with(vec![
                Step::Select("Debug Bluetooth pairing"),
                Step::Key(Char('e')),
            ]),
        );
        // DETAILS while a session is selected, and the same size after Esc
        // equals dark-200x50.
        out.push(
            Scenario::new("dark-200x50-selected", demo.clone(), 200, 50)
                .with(vec![Step::Select("Debug Bluetooth pairing")]),
        );
        // Every provider in PLAN: Antigravity's families each on a line of
        // their own, an account whose sign-in has expired, Cursor's monthly
        // share with its two parts and Grok's week. Golden at 120x46 and
        // 100x30; the other sizes and palettes are for review.
        let providers = ttam_core::demo::with_providers_at(now);
        for (w, h) in [
            (80, 24),
            (100, 30),
            (120, 40),
            (120, 46),
            (160, 40),
            (240, 60),
        ] {
            let scenario =
                Scenario::new(format!("dark-{w}x{h}-providers"), providers.clone(), w, h);
            out.push(if matches!((w, h), (120, 46) | (100, 30)) {
                scenario
            } else {
                scenario.review()
            });
        }
        // Cursor's month on its group line, beside an account of another
        // provider.
        let mut cursor = providers.clone();
        cursor.account_usage.retain(|a| {
            a.provider == ttam_core::providers::Provider::Cursor || a.profile == "codex-work"
        });
        for (w, h) in [(100, 20), (60, 20)] {
            out.push(Scenario::new(format!("dark-{w}x{h}-cursor"), cursor.clone(), w, h).review());
        }
        // More accounts than sessions: those without a group line are in
        // PLAN and `U` only.
        let accounts = ttam_core::demo::accounts_at(now, ttam_core::demo::many_accounts());
        for (w, h) in [(80, 24), (100, 30)] {
            out.push(
                Scenario::new(format!("dark-{w}x{h}-accounts"), accounts.clone(), w, h).review(),
            );
        }
        for palette in [Palette::Light, Palette::Ansi, Palette::Mono] {
            out.push(
                Scenario::new(
                    format!("{}-120x46-providers", palette_slug(palette)),
                    providers.clone(),
                    120,
                    46,
                )
                .palette(palette)
                .review(),
            );
        }
        // The demo at the review sizes the golden frames leave out.
        for (w, h) in [(100, 30), (120, 40), (240, 60)] {
            out.push(Scenario::new(format!("dark-{w}x{h}"), demo.clone(), w, h).review());
        }
        let partial = with_fractional_usage(demo.clone());
        out.push(Scenario::new("dark-60x20-partial", partial.clone(), 60, 20).review());
        out.push(Scenario::new("dark-160x50-partial", partial.clone(), 160, 50).review());
        out.push(
            Scenario::new("dark-100x32-partial-usage", partial, 100, 32)
                .with(vec![Step::Key(Char('U'))])
                .review(),
        );
        // PLAN with every state of a reading, two homes of one account, a
        // line read before its account's, a reached limit and an account's
        // own; and a scope far longer than a block.
        let states = ttam_core::demo::plan_states_at(now);
        out.push(Scenario::new(
            "dark-200x70-plan-states",
            states.clone(),
            200,
            70,
        ));
        out.push(Scenario::new(
            "dark-110x90-plan-states",
            states.clone(),
            110,
            90,
        ));
        for w in [80, 100, 120, 160, 240, 320] {
            let name = format!("dark-{w}x100-plan-states");
            out.push(Scenario::new(name, states.clone(), w, 100).review());
        }
        let mut long = demo.clone();
        for window in &mut long.account_usage[3].windows {
            if window.scope.as_deref() == Some("Gemini Models") {
                window.scope =
                    Some("Gemini Models with a synthetic name far longer than a block".into());
            }
        }
        out.push(Scenario::new("dark-240x50-plan-long-scope", long, 240, 50));
        // Wide terminals: names and paths grow to their full length, and the
        // shared hosts sit in the CPU, MEM and PID columns.
        let wide = ttam_core::demo::wide_at(now);
        out.push(Scenario::new("dark-235x50-wide", wide.clone(), 235, 50));
        out.push(Scenario::new("dark-320x60-wide", wide.clone(), 320, 60));
        out.push(Scenario::new("dark-160x40-wide", wide.clone(), 160, 40));
        // Without the CPU, MEM and PID columns the shared hosts keep their
        // labels, the second one on a line of its own.
        out.push(Scenario::new("dark-100x30-wide", wide, 100, 30));
        // SURFACE at its widest, a client name cut at 12 cells, and at its
        // narrowest, where only short values give it the short header.
        let mut long = demo.clone();
        for agent in &mut long.agents {
            if agent.id == "codex-work-api" {
                agent.surface = Some("Synthetic Client Suite".into());
                agent.surface_source =
                    Some("Codex thread row originator \"Synthetic Client Suite\"".into());
            }
        }
        out.push(Scenario::new("dark-200x50-surface-long", long, 200, 50));
        let mut short = demo.clone();
        for agent in &mut short.agents {
            agent.surface = agent.surface.take().map(|surface| match surface.as_str() {
                "app-server" | "t3-code" => "exec".into(),
                _ => surface,
            });
        }
        out.push(Scenario::new("dark-160x40-surface-short", short, 160, 40));
        out.push(Scenario::new(
            "dark-160x40-no-cpu-rate",
            without_cpu_rates(demo.clone()),
            160,
            40,
        ));
        // No extra spacing and the widest, with HELPERS. The default +1
        // gives every other frame.
        for (w, h, spacing) in [(200, 50, 0), (200, 50, 2)] {
            let steps = vec![Step::Key(Char('h'))];
            out.push(
                Scenario::new(
                    format!("dark-{w}x{h}-spacing-{spacing}"),
                    demo.clone(),
                    w,
                    h,
                )
                .layout(LayoutSettings {
                    spacing,
                    ..LayoutSettings::default()
                })
                .with(steps),
            );
        }
        // HELPERS over COVERAGE next to EVENTS, and side by side in three
        // columns when stacking is off.
        out.push(
            Scenario::new("dark-200x52-panes", demo.clone(), 200, 52)
                .with(vec![Step::Key(Char('h')), Step::Key(Char('c'))]),
        );
        out.push(
            Scenario::new("dark-160x40-panes", demo.clone(), 160, 40)
                .with(vec![Step::Key(Char('h')), Step::Key(Char('c'))]),
        );
        out.push(
            Scenario::new("dark-240x50-unstacked", demo.clone(), 240, 50)
                .layout(LayoutSettings {
                    stack_helpers_coverage: false,
                    ..LayoutSettings::default()
                })
                .with(vec![Step::Key(Char('h')), Step::Key(Char('c'))]),
        );
        // A first selection where DETAILS does not fit says so.
        out.push(
            Scenario::new("dark-100x24-details", demo.clone(), 100, 24).with(vec![Step::Key(Down)]),
        );
        out.push(
            Scenario::new("dark-100x24-details-full", demo.clone(), 100, 24).with(vec![
                Step::Select("Debug Bluetooth pairing"),
                Step::Key(Enter),
            ]),
        );
        out.push(
            Scenario::new("dark-60x20-details-full", demo.clone(), 60, 20).with(vec![
                Step::Select("Debug Bluetooth pairing"),
                Step::Key(Enter),
            ]),
        );
        // An Antigravity session that T3 Code started through `agy acp`, its
        // context window unknown, and the CLI session kept by its lock.
        out.push(
            Scenario::new("dark-160x48-details-acp", demo.clone(), 160, 48).with(vec![
                Step::Select("Port the tile cache to Rust"),
                Step::Key(Char('e')),
            ]),
        );
        out.push(
            Scenario::new("dark-100x30-details-full-agy", demo.clone(), 100, 30).with(vec![
                Step::Select("Fix the flaky upload test"),
                Step::Key(Enter),
            ]),
        );
        for (w, h) in [(40, 12), (100, 24), (160, 48)] {
            out.push(
                Scenario::new(format!("dark-{w}x{h}-details-hour"), demo.clone(), w, h)
                    .with(vec![
                        Step::Select("ttam-ui"),
                        Step::Key(Enter),
                        Step::Key(End),
                    ])
                    .review(),
            );
        }
        let mut windows = demo.clone();
        for a in &mut windows.agents {
            let used = match a.id.as_str() {
                "claude-notes" => 1,
                "claude-ttam-ui" => 999_999,
                "claude-dev-72" => 1_000_001,
                "claude-ttam-ui-explore" => 1_000_000,
                "claude-ttam-ui-scout" => 109_000,
                "claude-ttam-ui-general" => 575_000,
                _ => continue,
            };
            a.usage.context_tokens = Some(used);
        }
        for (w, h) in [(60, 16), (100, 30), (180, 50)] {
            out.push(
                Scenario::new(format!("dark-{w}x{h}-context"), windows.clone(), w, h).review(),
            );
        }
        out.push(
            Scenario::new("dark-118x46-context-pane", windows.clone(), 118, 46)
                .with(vec![Step::Select("ttam-ui"), Step::Key(Char('p'))])
                .review(),
        );
        let mut clipped = demo.clone();
        clipped.agents.retain(|a| a.name == "Garden planner");
        clipped.agents[0].usage = ttam_core::model::Usage {
            context_tokens: Some(199_999),
            context_capacity: Some(200_000),
            context_source: Some("last request".into()),
            ..Default::default()
        };
        out.push(
            Scenario::new("dark-114x20-context-pane", clipped, 114, 20)
                .with(vec![Step::Select("Garden planner")])
                .review(),
        );
        for (w, h, name) in [(60, 22, "ttam-ui"), (100, 36, "dev-72")] {
            out.push(
                Scenario::new(
                    format!("dark-{w}x{h}-context-details"),
                    windows.clone(),
                    w,
                    h,
                )
                .with(vec![Step::Select(name), Step::Key(Enter), Step::Key(End)])
                .review(),
            );
        }
        // The last group, Antigravity's, where the narrow table has room.
        out.push(Scenario::new("dark-60x20-end", demo.clone(), 60, 20).with(vec![Step::Key(End)]));
        out.push(
            Scenario::new("dark-100x24-help", demo.clone(), 100, 24)
                .with(vec![Step::Key(Char('?'))]),
        );
        out.push(
            Scenario::new("dark-60x20-help", demo.clone(), 60, 20).with(vec![Step::Key(Char('?'))]),
        );
        out.push(
            Scenario::new("dark-100x24-events", demo.clone(), 100, 24)
                .with(vec![Step::Key(Char('E'))]),
        );
        out.push(
            Scenario::new("dark-60x20-events", demo.clone(), 60, 20)
                .with(vec![Step::Key(Char('E'))]),
        );
        for (w, h) in [(20, 5), (40, 12), (60, 20), (100, 24), (160, 40)] {
            let mut pauses = Scenario::new(format!("dark-{w}x{h}-pauses"), demo.clone(), w, h)
                .with(vec![Step::Key(Char('E')), Step::Key(Tab)]);
            pauses.golden = w == 100;
            out.push(pauses);
            out.push(
                Scenario::new(format!("dark-{w}x{h}-pause-picked"), demo.clone(), w, h)
                    .with(vec![Step::Key(Char('W')), Step::Key(End)])
                    .review(),
            );
        }
        for (w, h) in [(32, 8), (60, 12)] {
            let pauses = "/ttam-ui"
                .chars()
                .map(|ch| Step::Key(Char(ch)))
                .chain([Step::Key(Enter), Step::Key(Char('E')), Step::Key(Tab)])
                .collect();
            let mut filtered =
                Scenario::new(format!("mono-{w}x{h}-pauses-filtered"), demo.clone(), w, h)
                    .with(pauses)
                    .palette(Palette::Mono);
            filtered.golden = w == 32;
            out.push(filtered);
        }
        for (w, h) in [(240, 50), (160, 40), (100, 24), (60, 20)] {
            out.push(
                Scenario::new(format!("dark-{w}x{h}-timeline"), demo.clone(), w, h)
                    .with(vec![Step::Key(Char('t'))]),
            );
        }
        out.push(
            Scenario::new("mono-120x36-timeline", demo.clone(), 120, 36)
                .palette(Palette::Mono)
                .with(vec![Step::Key(Char('t'))]),
        );
        out.push(
            Scenario::new("dark-100x24-usage", demo.clone(), 100, 24)
                .with(vec![Step::Key(Char('U'))]),
        );
        // The account record names the week after a weekly window from
        // another record reset. Its displayed age is that older window's.
        let mut separate = demo.clone();
        let mut account = separate.account_usage.remove(0);
        let old = now - 30 * 60_000;
        let new = now - 60_000;
        let mut week = account.windows.remove(1);
        week.resets_at_ms = Some(now - 10 * 60_000);
        let rest = std::mem::take(&mut account.windows);
        account.status.limited = Some("weekly_limit".into());
        account.observed_at_ms = Some(new);
        account.source = "cached Claude statusline cache".into();
        let mut reading = ttam_core::model::AccountReading::new(account);
        reading.observe(new, rest);
        reading.observe(old, [week]);
        separate.account_usage.insert(0, reading.resolve(now));
        out.push(
            Scenario::new("dark-100x32-usage-independent", separate, 100, 32)
                .with(vec![Step::Key(Char('U'))])
                .review(),
        );
        let mut limits = demo.clone();
        let account = &mut limits.account_usage[0];
        account.status.limited = Some("organization_policy".into());
        account.windows[2].used_percent = 100.0;
        account.windows[2].limited = Some("weekly_limit".into());
        out.push(Scenario::new("dark-60x28-usage-limits", limits, 60, 28).review());
        // A live account with a reached scope read earlier and another
        // whose window has expired without a known reset time.
        let mut mixed = demo.clone();
        let windows = &mut mixed.account_usage[0].windows;
        windows[2].observed_at_ms = now - 3 * 3_600_000;
        windows[2].limited = Some("weekly_limit".into());
        windows.push(UsageWindow {
            scope: Some("Tools".into()),
            observed_at_ms: now - 6 * 3_600_000,
            resets_at_ms: None,
            ..windows[0].clone()
        });
        for (w, h) in [(100, 34), (60, 38)] {
            out.push(
                Scenario::new(format!("dark-{w}x{h}-usage-times"), mixed.clone(), w, h)
                    .with(vec![Step::Key(Char('U'))])
                    .review(),
            );
        }
        for (w, h) in [(20, 5), (40, 12), (60, 20), (100, 24), (160, 40)] {
            out.push(
                Scenario::new(format!("dark-{w}x{h}-resources"), demo.clone(), w, h)
                    .with(vec![Step::Key(Char('R'))])
                    .review(),
            );
        }
        out.push(
            Scenario::new("dark-100x24-resources-mem", demo.clone(), 100, 24)
                .with(vec![Step::Key(Char('R')), Step::Key(Tab)])
                .review(),
        );
        out.push(
            Scenario::new(
                "dark-120x44-resources-small",
                with_small_resources(demo.clone()),
                120,
                44,
            )
            .with(vec![Step::Key(Char('R'))])
            .review(),
        );
        out.push(
            Scenario::new(
                "dark-80x24-resources-unknown",
                without_cpu_rates(demo.clone()),
                80,
                24,
            )
            .with(vec![Step::Key(Char('R'))])
            .review(),
        );
        for (w, h) in [(100, 24), (40, 12)] {
            out.push(
                Scenario::new(format!("dark-{w}x{h}-coverage"), demo.clone(), w, h)
                    .with(vec![Step::Key(Char('C'))]),
            );
        }
        for (w, h, name) in [
            (20, 5, "Debug Bluetooth pairing"),
            (34, 6, "API documentation"),
            (40, 6, "Debug Bluetooth pairing"),
            (80, 6, "Debug Bluetooth pairing"),
        ] {
            out.push(
                Scenario::new(format!("dark-{w}x{h}-details-page"), demo.clone(), w, h)
                    .with(vec![
                        Step::Select(name),
                        Step::Key(Enter),
                        Step::Frame(w, h),
                        Step::Key(PageDown),
                        Step::Key(PageDown),
                        Step::Key(PageDown),
                        Step::Key(PageDown),
                    ])
                    .review(),
            );
        }
        for (w, h) in [(20, 5), (80, 6), (80, 10), (100, 24)] {
            out.push(
                Scenario::new(format!("dark-{w}x{h}-usage-page"), demo.clone(), w, h)
                    .with(vec![
                        Step::Key(Char('U')),
                        Step::Frame(w, h),
                        Step::Key(PageDown),
                    ])
                    .review(),
            );
        }
        out.push(
            Scenario::new("dark-80x20-usage-after-help", demo.clone(), 80, 20)
                .with(vec![
                    Step::Key(Char('U')),
                    Step::Frame(80, 14),
                    Step::Key(Char('?')),
                    Step::Frame(80, 20),
                    Step::Key(Esc),
                    Step::Key(PageDown),
                ])
                .review(),
        );
        out.push(
            Scenario::new("dark-100x24-filter", demo.clone(), 100, 24).with(vec![
                Step::Key(Char('/')),
                Step::Key(Char('g')),
                Step::Key(Char('p')),
                Step::Key(Char('t')),
                Step::Key(Enter),
            ]),
        );
        for (w, h) in [(100, 24), (60, 18)] {
            let keys = "/codex map working"
                .chars()
                .map(|ch| Step::Key(Char(ch)))
                .chain([Step::Key(Enter), Step::Key(Down)])
                .collect();
            out.push(
                Scenario::new(format!("dark-{w}x{h}-filter-child"), demo.clone(), w, h)
                    .with(keys)
                    .review(),
            );
        }
        let mut output = demo.clone();
        for a in &mut output.agents {
            if a.id == "codex-personal-garden" {
                a.usage = ttam_core::model::Usage {
                    output_since_start: Some(725),
                    stored_total_tokens: a.usage.stored_total_tokens,
                    ..Default::default()
                };
            } else if a.id == "claude-ttam-ui" {
                a.usage.output_since_start = Some(999_500);
            }
        }
        out.push(Scenario::new("dark-180x50-output", output.clone(), 180, 50).review());
        for (w, h, query) in [
            (60, 12, "/Garden"),
            (100, 24, "/Antigravity"),
            (140, 30, "/Antigravity"),
        ] {
            let keys = query
                .chars()
                .map(|ch| Step::Key(Char(ch)))
                .chain([Step::Key(Enter)])
                .collect();
            out.push(
                Scenario::new(format!("dark-{w}x{h}-output-filter"), output.clone(), w, h)
                    .with(keys)
                    .review(),
            );
        }
        out.push(
            Scenario::new("dark-100x24-nomatch", demo.clone(), 100, 24).with(vec![
                Step::Key(Char('/')),
                Step::Key(Char('z')),
                Step::Key(Char('z')),
                Step::Key(Enter),
            ]),
        );
        let mut empty = demo.clone();
        empty.agents.clear();
        empty.resources.clear();
        empty.events.clear();
        empty.diagnostics.retain(|d| d.severity == Severity::Info);
        out.push(Scenario::new("dark-100x24-empty", empty.clone(), 100, 24));
        out.push(Scenario::new("dark-60x20-empty", empty, 60, 20));
        let mut first = Snapshot::empty();
        first.captured_at_ms = now;
        out.push(Scenario::new(
            "dark-80x24-collecting",
            first.clone(),
            80,
            24,
        ));
        let mut stale = Scenario::new("dark-120x30-stale", demo.clone(), 120, 30);
        stale.at_ms = now + 9_000;
        out.push(stale);
        // A pass that stands still on one home, then on the first pass.
        let waiting = |name, snapshot, width, height, subject| {
            let mut scenario = Scenario::new(name, snapshot, width, height);
            scenario.at_ms = now + 12_400;
            scenario.waiting = Some(ttam_core::watch::Stall::told(subject, now));
            scenario
        };
        let mut late = Scenario::new("mono-20x5-stale", demo.clone(), 20, 5).palette(Palette::Mono);
        late.at_ms = now + 9_000;
        out.push(late);
        out.push(
            waiting("mono-20x5-waiting", demo.clone(), 20, 5, "codex:spare").palette(Palette::Mono),
        );
        let subject = "the folder /srv/work/données/a  b/.codex";
        out.push(waiting("dark-45x18-waiting", demo.clone(), 45, 18, subject).review());
        out.push(
            waiting("dark-45x18-waiting-coverage", demo.clone(), 45, 18, subject)
                .with(vec![Step::Key(Char('C'))])
                .review(),
        );
        out.push(
            waiting("mono-26x8-first-read", first.clone(), 26, 8, subject)
                .palette(Palette::Mono)
                .with(vec![Step::Key(Char('C'))])
                .review(),
        );
        out.push(
            waiting("mono-19x4-waiting", demo.clone(), 19, 4, "codex:spare")
                .palette(Palette::Mono)
                .review(),
        );
        out.push(waiting(
            "dark-120x30-waiting",
            demo.clone(),
            120,
            30,
            "codex:spare",
        ));
        out.push(waiting(
            "dark-60x20-waiting",
            demo.clone(),
            60,
            20,
            "codex:spare",
        ));
        out.push(waiting(
            "dark-80x24-collecting-waiting",
            first,
            80,
            24,
            "the folder /srv/share/a-home-with-a-long-name/.codex",
        ));
        // A step with no mark of its own, after the read before it.
        out.push(waiting(
            "dark-120x30-waiting-step",
            demo.clone(),
            120,
            30,
            "a step after the saved sign-in of claude:work",
        ));
        out.push(waiting(
            "dark-60x20-waiting-step",
            demo.clone(),
            60,
            20,
            "a step after codex:spare",
        ));
        out.push(
            Scenario::new(
                "dark-100x24-overflow-30",
                ttam_core::demo::overflow_at(now, 30),
                100,
                24,
            )
            .with(vec![Step::Key(End)]),
        );
        out.push(
            Scenario::new("dark-60x20-resized", demo.clone(), 60, 20).with(vec![
                Step::Select("Garden planner"),
                Step::Frame(200, 50),
                Step::Frame(120, 30),
            ]),
        );
        // A selection made at full size stays on screen in the short form.
        out.push(
            Scenario::new("dark-80x12-resized", demo.clone(), 80, 12)
                .with(vec![Step::Select("Garden planner"), Step::Frame(120, 30)]),
        );
        // The settings page, including a save still waiting for the disk.
        let file = SettingsSource {
            file: crate::config::ConfigFile {
                origin: crate::config::ConfigOrigin::Default,
                text: "theme = \"dark\"\n\n[panes]\nhelpers = true\n".into(),
            },
            save_path: Some("/home/demo/.ttam/config.toml".into()),
            exists: true,
        };
        let open = |down: usize, more: &[Step]| {
            let mut steps = vec![Step::Key(Char('s'))];
            steps.extend(std::iter::repeat_n(Step::Key(Down), down));
            steps.extend_from_slice(more);
            steps
        };
        for (w, h) in [(20, 5), (40, 12), (80, 24), (120, 40)] {
            out.push(
                Scenario::new(format!("dark-{w}x{h}-settings-saving"), demo.clone(), w, h)
                    .settings(file.clone())
                    .with(open(5, &[Step::Key(Enter)]))
                    .review(),
            );
        }
        for (w, h) in [(20, 5), (100, 24)] {
            out.push(
                Scenario::new(format!("dark-{w}x{h}-saving-dashboard"), demo.clone(), w, h)
                    .settings(file.clone())
                    .with(open(5, &[Step::Key(Enter), Step::Key(Esc)]))
                    .review(),
            );
        }
        out.push(
            Scenario::new("dark-120x40-settings", demo.clone(), 120, 40)
                .settings(file.clone())
                .with(open(0, &[])),
        );
        out.push(
            Scenario::new("dark-80x24-settings", demo.clone(), 80, 24)
                .settings(file.clone())
                .with(open(5, &[])),
        );
        out.push(
            Scenario::new("dark-80x24-settings-number", demo.clone(), 80, 24)
                .settings(file)
                .with(open(
                    9,
                    &[
                        Step::Key(Enter),
                        Step::Key(Backspace),
                        Step::Key(Backspace),
                        Step::Key(Char('6')),
                        Step::Key(Char('0')),
                    ],
                )),
        );
        // The demo saves nothing, so these may change settings.
        out.push(
            Scenario::new("dark-60x20-settings", demo.clone(), 60, 20)
                .with(open(6, &[Step::Key(Enter)])),
        );
        out.push(
            Scenario::new("dark-80x24-settings-order", demo.clone(), 80, 24).with(open(
                7,
                &[Step::Key(Enter), Step::Key(Down), Step::Key(Char('K'))],
            )),
        );
        out.push(
            Scenario::new("dark-80x24-settings-usage", demo.clone(), 80, 24)
                .with(open(13, &[Step::Key(Enter), Step::Key(Enter)])),
        );
        // Homes added by hand, beside the ones found.
        out.push(
            Scenario::new("dark-100x30-settings-homes", demo.clone(), 100, 30)
                .settings(SettingsSource {
                    file: crate::config::ConfigFile {
                        origin: crate::config::ConfigOrigin::Default,
                        text: "[claude]\nhomes = { work = \"/srv/demo/claude-work\" }\n\n\
                               [codex]\nhomes = { shared = \"/srv/demo/codex-shared\" }\n"
                            .into(),
                    },
                    save_path: Some("/home/demo/.ttam/config.toml".into()),
                    exists: true,
                })
                .with(open(24, &[])),
        );
        // The kill confirmation over the dashboard: a session with three
        // subagents, a lone CLI session, and a forced stop.
        out.push(
            Scenario::new("dark-60x20-kill", demo.clone(), 60, 20)
                .with(vec![Step::Select("Garden planner"), Step::Key(Char('x'))]),
        );
        out.push(
            Scenario::new("dark-80x24-kill", demo.clone(), 80, 24)
                .with(vec![Step::Select("ttam-ui"), Step::Key(Char('x'))]),
        );
        out.push(
            Scenario::new("dark-120x40-kill", demo.clone(), 120, 40)
                .with(vec![Step::Select("ttam-ui"), Step::Key(Char('X'))]),
        );
        out
    }

    fn palette_slug(palette: Palette) -> &'static str {
        match palette {
            Palette::Dark => "dark",
            Palette::Light => "light",
            Palette::Ansi => "ansi",
            Palette::Mono => "mono",
        }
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
}

#[cfg(test)]
mod tests {
    use super::export::{self, Scenario, Step};
    use super::plan::{
        WindowState, absolute_utc, account_name, credit_balance, format_usage_with, resets_text,
        window_state,
    };
    use super::*;
    use std::path::PathBuf;
    use ttam_core::demo::{FROZEN_NOW_MS as NOW, overflow_at, snapshot_at};
    use ttam_core::model::{AccountStatus, Credits, Event as LifecycleEvent, Helper, Usage};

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
                rest.chars().next().is_some_and(|c| {
                    SPINNER.iter().any(|s| s.starts_with(c)) || "◆❯○‖…?".contains(c)
                }) && !rest.starts_with("◆ Agent Monitor")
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

    // ---- golden frames, invariants and the size matrix ----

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

    fn header(buf: &Buffer) -> String {
        lines(buf)
            .into_iter()
            .find(|line| line.contains("STATE") || line.contains("AGENT"))
            .unwrap_or_default()
    }

    #[test]
    fn frame_matrix_meets_the_audit_row_and_column_targets() {
        let s = claude_and_codex();
        let frame = |w, h| render(&s, &mut UiState::new(), w, h);

        let f = frame(200, 50);
        let t = text(&f);
        assert_eq!(visible_names(&f), 14, "200x50\n{t}");
        for col in [
            "STATE", "SURFACE", "AGENT", "LAST", "CONTEXT", "MODEL", "CPU", "PROJECT", "MEM", "UP",
            "PID",
        ] {
            assert!(header(&f).contains(col), "200x50 lacks {col}\n{t}");
        }
        for part in ["PLAN", "EVENTS", "load 1.34", "demo-host", "08:30:00"] {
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
        for part in ["LAST", "CONTEXT", "Edit", "+12k", "week  36%"] {
            assert!(t.contains(part), "100x24 lacks {part}\n{t}");
        }

        let f = frame(80, 24);
        let t = text(&f);
        assert_eq!(visible_names(&f), 14, "80x24\n{t}");
        for part in ["Edit", "646k", "65%", "week  36%"] {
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
            (60, 20, "   └─ scout"),
            (40, 12, "   └─ scout"),
        ] {
            let mut state = UiState::new();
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
        let buf = render(&s, &mut UiState::new(), 200, 50);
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
            role("scan fixtures started", "Claude"),
            Some(Role::Provider(Provider::Claude))
        );
        assert_eq!(
            role("Draft the tile format", "Antigravity"),
            Some(Role::Provider(Provider::Antigravity))
        );

        // Color marks values, but greys still dominate.
        let share = export::accent_share(&render(&s, &mut UiState::new(), 160, 40), Palette::Dark);
        assert!((0.15..=0.40).contains(&share), "color share {share:.3}");
    }

    #[test]
    fn ansi_keeps_claude_red_on_the_group_and_plan_only() {
        let s = demo();
        let buf = render_with(
            &s,
            &mut UiState::new(),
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
            ("scan fixtures started", "Claude", "event provider"),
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
                let plan_at =
                    |inner| plan_columns(&view, &ctx(Palette::Dark, false), inner, spacing);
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
                        ("MODEL", has(Col::Model)),
                        ("output delta", plan.ctx.delta),
                        ("context meter", plan.ctx.meter),
                        ("last tool", plan.tool),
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
                let buf = render(&snapshot, &mut UiState::new(), w, 40);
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
        let wide = header(&render(&demo(), &mut UiState::new(), 200, 50));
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
        let buf = render(&s, &mut UiState::new(), 200, 50);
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
        let mut state = UiState::new();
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
        let line = lines(&render(&own, &mut UiState::new(), 200, 50))
            .into_iter()
            .find(|l| l.contains("explorer · Map endpoints"))
            .unwrap();
        assert!(line.contains("exec"), "{line}");

        // Without any surface the column is gone, and unknown roots show —.
        let mut none = demo();
        for agent in &mut none.agents {
            agent.surface = None;
        }
        let buf = render(&none, &mut UiState::new(), 200, 50);
        assert!(!header(&buf).contains("SURF"), "{}", text(&buf));
        let mut one = demo();
        for agent in &mut one.agents {
            if agent.id != "claude-ttam-ui" {
                agent.surface = None;
            }
        }
        let buf = render(&one, &mut UiState::new(), 200, 50);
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
        let columns = header(&render(&short, &mut UiState::new(), 200, 50));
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
    /// none: each comes as soon as AGENT would have its 22 cells without the
    /// time, or beside UP and PID up to 28.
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
                        plan.state.time() > 0 && (22..=most).contains(&names),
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
                "  ◆ Agent Monitor   agents 12   working 7   waiting 2   shell 1   idle 4   suspended 1"
            ),
            "{widest}"
        );
        let wide = first(200, 50);
        assert!(
            wide.starts_with(
                "  ◆ Agent Monitor   agents 12   working 7   waiting 2   shell 1   idle 4   suspended 1"
            ),
            "{wide}"
        );
        assert!(
            wide.contains("subagents 5   │   cpu 38.6%   mem 2.5G   load 1.34 2.31 6.54"),
            "{wide}"
        );
        assert!(wide.ends_with("demo-host   ● 08:30:00  "), "{wide}");
        // The host and load go first, then the brand; the gaps narrow before
        // any count or the machine's CPU is dropped.
        let mid = first(160, 40);
        assert!(!mid.contains("demo-host") && !mid.contains("load"), "{mid}");
        assert!(mid.contains("   │   cpu 38.6%   mem 2.5G"), "{mid}");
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

    /// At every size, with and without a border, and also where no session
    /// matches. A window that grows loses none of the keys, except `R` to the
    /// timeline's legend, and all to its totals on the one rule of a low
    /// window.
    #[test]
    fn agents_names_its_readers_in_its_frame() {
        let s = demo();
        let mut helpers = demo();
        helpers.agents.clear();
        helpers.resources.clear();
        let mut plain = demo();
        plain.resources.clear();
        plain.helpers.clear();
        for (s, filter, timeline, from) in [
            // The columns from which a border names `t` and `R`.
            (&s, "", false, [41, 60]),
            (&s, "", true, [41, 140]),
            (&s, "zz", false, [usize::MAX, 41]),
            (&helpers, "", false, [usize::MAX, 41]),
            (&plain, "", false, [41, usize::MAX]),
        ] {
            let mut state = UiState::new();
            state.filter = filter.into();
            state.timeline = timeline;
            let t = if timeline {
                " t hide timeline "
            } else {
                " t timeline "
            };
            for h in [12, 13, 40] {
                let mut named = [false; 3];
                for w in 41..=200 {
                    let all = lines(&render(s, &mut state, w, h));
                    let shown = [t, " R resources "].map(|key| all.iter().any(|l| l.contains(key)));
                    let case = format!("{filter:?} {timeline} {w}x{h}\n{}", all.join("\n"));
                    // The way to all usage is before R, or in PLAN's frame.
                    let usage = [" U usage ", " U all details "];
                    let usage = usage.map(|key| all.iter().any(|l| l.contains(key)));
                    assert!(usage != [true; 2], "{case}");
                    assert!(!shown[1] || usage != [false; 2], "{case}");
                    let shown = [shown[0], shown[1], usage != [false; 2]];
                    assert!(shown[2] || !named[2] || (timeline && h == 12), "{case}");
                    for (key, from) in from.into_iter().enumerate() {
                        let gives = timeline && (h == 12 || key == 1);
                        assert!(shown[key] || !named[key] || gives, "{case}");
                        // Beside its title the one rule has less room.
                        let from = from.saturating_add(if h == 12 { 40 } else { 0 });
                        assert!(shown[key] || usize::from(w) < from, "{case}");
                        assert!(!shown[key] || from < usize::MAX, "{case}");
                    }
                    named = shown;
                }
            }
        }
        // Where something else has the keys, no border names one.
        let keys = |s: &Snapshot, state: &mut UiState| {
            let shown = text(&render(s, state, 160, 60));
            let named = ["t timeline", "U all details", "E all events", "C all notes"];
            named.map(|key| shown.contains(key))
        };
        for opens in ["", "/", "?", "s"] {
            let mut state = UiState::new();
            for c in "hc".chars().chain(opens.chars()) {
                key(&mut state, &s, KeyCode::Char(c));
            }
            assert_eq!(keys(&s, &mut state), [opens.is_empty(); 4], "{opens}");
        }
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('U'));
        let shown = text(&render(&s, &mut state, 100, 24));
        assert!(!shown.contains("t timeline"), "{shown}");
        // A card too narrow for the words keeps the key.
        let mut state = UiState::new();
        state.layout.two_columns_width = 40;
        state.layout.three_columns_width = 40;
        state.layout.stack_helpers_coverage = false;
        key(&mut state, &s, KeyCode::Char('h'));
        key(&mut state, &s, KeyCode::Char('c'));
        let shown = text(&render(&s, &mut state, 41, 72));
        assert!(
            shown.contains(" E all ─╯") && shown.contains(" C all ─╯"),
            "{shown}"
        );
    }

    #[test]
    fn footer_turns_plain_before_it_drops_a_key() {
        let s = demo_without_waits();
        let squeeze = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
        let all = "q quit ↑↓ select / filter p e h c panes E events ? help C 2 gaps";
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
            footer.contains("Esc clear")
                && footer.contains("E events")
                && footer.contains("C 2 gaps"),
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
            t.contains("COVERAGE · 2 gaps") && !t.contains("C for all notes"),
            "{t}"
        );
        let t = text(&render(&s, &mut state, 100, 24));
        assert!(
            t.contains("STATE") && t.contains("COVERAGE · 2 gaps"),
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
        assert!(t.contains("COVERAGE · 1 gap ·"), "{t}");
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
        let frame = lines(&render(&demo(), &mut UiState::new(), 60, 20));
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
                state.timeline = timeline;
                let frame = lines(&render(&s, &mut state, width, 24));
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
                state.timeline = true;
                state.filter = "codex".into();
                let frame = lines(&render(&s, &mut state, width, 40));
                let title = format!("CODEX · {}", &name[..10]);
                let group = frame.iter().find(|line| line.contains(&title)).unwrap();
                let totals = group.trim_end_matches([' ', '│']).ends_with('k');
                first = first.or(totals.then_some(width));
                let ends = frame.iter().filter_map(|line| {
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
                state.timeline = true;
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
            let mut state = UiState::new();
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
        let mut state = UiState::new();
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
        let s = demo_without_waits();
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

    // ---- interaction scripts ----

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

    #[test]
    fn resize_script_keeps_the_selection_visible_and_highlighted() {
        let s = demo();
        let mut state = UiState::new();
        select(&mut state, &s, "Garden planner");
        for (w, h) in [
            (200, 50),
            (120, 30),
            (60, 20),
            (100, 12),
            (24, 8),
            (20, 5),
            (160, 40),
        ] {
            let buf = render(&s, &mut state, w, h);
            let row = selected_line(&buf)
                .unwrap_or_else(|| panic!("{w}x{h}: no highlight\n{}", text(&buf)));
            assert!(row.contains("Garden"), "{w}x{h}: highlight on {row}");
            assert!(
                state.offset <= View::build(&s, "", NOW).rows.len(),
                "{w}x{h}: offset"
            );
            // One line holds the row; above it the group line stays.
            if h > 5 {
                let t = text(&buf);
                assert!(t.contains("CODEX · codex-p"), "{w}x{h}: group header\n{t}");
            }
        }
    }

    /// Once for all the waits that began since the last snapshot, and none for
    /// those that began while it was off.
    #[test]
    fn the_bell_rings_when_a_session_starts_to_wait() {
        let mut state = UiState::new();
        for (bell, waits_begun, rings) in [
            (true, 0, 0),
            (true, 1, 1),
            (true, 1, 0),
            (true, 4, 1),
            (false, 5, 0),
            (true, 5, 0),
            (true, 6, 1),
        ] {
            state.bell = bell;
            let mut now = Snapshot::empty();
            now.waits_begun = waits_begun;
            let mut terminal = Vec::new();
            state.ring(&now, &mut terminal).unwrap();
            assert_eq!(terminal, vec![7; rings], "{bell} {waits_begun}");
        }
    }

    /// `w` goes down the sessions that wait and round again, within the
    /// filter.
    #[test]
    fn w_goes_to_the_next_session_that_waits() {
        let mut s = demo();
        let last = s.agents.iter_mut().find(|a| a.name == "Garden planner");
        last.unwrap().activity = Activity::Waiting;
        let mut state = UiState::new();
        let go = |state: &mut UiState| {
            key(state, &s, KeyCode::Char('w'));
            let line = selected_line(&render(&s, state, 100, 12)).unwrap_or_default();
            assert!(line.contains("◆ waiting"), "{line}");
            line
        };
        for name in ["sdk-docs-6f", "dev-72", "Garden planner", "sdk-docs-6f"] {
            let line = go(&mut state);
            assert!(line.contains(name), "{line}");
        }
        // From a row between two of them.
        select(&mut state, &s, "Release checklist");
        assert!(go(&mut state).contains("Garden planner"));
        state.filter = "sdk".into();
        assert!(go(&mut state).contains("sdk-docs-6f"));
        assert!(go(&mut state).contains("sdk-docs-6f"));
    }

    /// While a session waits the footer names `w` in an ordinary window too:
    /// the keys for panes and panels go first.
    #[test]
    fn the_footer_names_w_while_a_session_waits() {
        let s = demo();
        for (w, h, keys) in [
            (68, 20, "/ filter E events ? help"),
            (80, 24, "/ filter E events s settings ? help"),
            (80, 12, "/ filter E events s settings ? help"),
            (100, 24, "/ filter p e h c panes E events s settings ? help"),
            (120, 30, "/ filter p e h c panes E events s settings ? help"),
        ] {
            let footer = lines(&render(&s, &mut UiState::new(), w, h)).pop().unwrap();
            let words: Vec<&str> = footer.split_whitespace().collect();
            let expected = format!("q quit ↑↓ select w waiting {keys} C 2 gaps");
            assert_eq!(words.join(" "), expected, "{w}x{h}");
        }
    }

    /// No key goes for a `w` that is not there, and none goes again in a
    /// wider window.
    #[test]
    fn w_takes_no_key_off_the_footer_without_showing() {
        let (mut waits, mut none) = (demo(), demo_without_waits());
        for gaps in [0, 1, 2, 10] {
            for s in [&mut waits, &mut none] {
                s.diagnostics = vec![Diagnostic::warning("codex", "A gap."); gaps];
            }
            for (chosen, h) in [(false, 12), (false, 24), (true, 24)] {
                let footer = |s: &Snapshot, w| {
                    let mut state = UiState::new();
                    if chosen {
                        select(&mut state, s, "Garden planner");
                    }
                    lines(&render(s, &mut state, w, h)).pop().unwrap()
                };
                let mut shown: Vec<&str> = Vec::new();
                for w in 20..=240 {
                    let line = footer(&waits, w);
                    if !line.contains("waiting") {
                        assert_eq!(line, footer(&none, w), "{gaps} gaps, {w}x{h}");
                    }
                    let labels = [
                        "select", "waiting", "filter", "clear", "open", "kill", "panes", "events",
                        "usage", "settings",
                    ];
                    let now: Vec<_> = labels.into_iter().filter(|l| line.contains(l)).collect();
                    let gone = shown.iter().find(|label| !now.contains(label));
                    assert_eq!(gone, None, "{gaps} gaps, {w}x{h}: {line}");
                    shown = now;
                }
                assert!(shown.contains(&"waiting"));
            }
        }
    }

    /// Where no session waits, `w` says so in what room there is, for as long
    /// as that is so and nothing else takes its place.
    #[test]
    fn w_says_that_none_waits_only_while_none_does() {
        let mut s = demo();
        // A parent that a filter keeps only for its child is no match.
        let parent = s.agents.iter_mut().find(|a| a.name == "API documentation");
        parent.unwrap().activity = Activity::Waiting;
        let mut state = UiState::new();
        let footer = |state: &mut UiState, s: &Snapshot, width| {
            let last = lines(&render(s, state, width, 12)).pop().unwrap();
            last.trim_end().to_owned()
        };
        state.filter = "Map endpoints".into();
        for (width, says) in [
            (100, "no match is shown waiting"),
            (40, "  no match waiting"),
            (20, "  ◆0"),
        ] {
            key(&mut state, &s, KeyCode::Char('w'));
            let line = footer(&mut state, &s, width);
            assert!(line.ends_with(says), "{line}");
            assert_eq!(state.selected_id, None);
        }
        // Without the filter two wait, and `w` goes to one.
        key(&mut state, &s, KeyCode::Esc);
        assert!(!footer(&mut state, &s, 200).contains("shown waiting"));
        key(&mut state, &s, KeyCode::Char('w'));
        assert!(state.selected_id.is_some());
        assert!(!footer(&mut state, &s, 200).contains("shown waiting"));

        let waits = s.clone();
        for agent in &mut s.agents {
            agent.activity = Activity::Idle;
        }
        key(&mut state, &s, KeyCode::Char('w'));
        let line = footer(&mut state, &s, 100);
        assert!(line.ends_with("no session is shown waiting"), "{line}");
        // The next pass finds one.
        assert!(!footer(&mut state, &waits, 200).contains("shown waiting"));
        // What another key answers stays when `w` finds one.
        key(&mut state, &s, KeyCode::Char('u'));
        key(&mut state, &waits, KeyCode::Char('w'));
        assert!(footer(&mut state, &waits, 200).contains("live usage is off"));

        // It goes with the dashboard and gives way to another answer.
        for (press, after) in [
            ('E', Some(KeyCode::Esc)),
            ('?', Some(KeyCode::Esc)),
            ('s', Some(KeyCode::Esc)),
            ('/', Some(KeyCode::Enter)),
            ('u', None),
            ('h', None),
        ] {
            key(&mut state, &s, KeyCode::Char('w'));
            assert!(footer(&mut state, &s, 100).contains("shown waiting"));
            key(&mut state, &s, KeyCode::Char(press));
            assert!(!footer(&mut state, &s, 100).contains("waiting"), "{press}");
            if let Some(close) = after {
                key(&mut state, &s, close);
            }
            state.usage_hint = None;
            state.pane_hint = None;
            assert!(!footer(&mut state, &s, 100).contains("waiting"), "{press}");
        }
        // An earlier key that no frame was drawn for yet has no say either:
        // the first selection and a pane turned on, where neither fits.
        for earlier in [KeyCode::Down, KeyCode::Char('c')] {
            for (width, height) in [(100, 24), (100, 12)] {
                let mut state = UiState::new();
                key(&mut state, &s, earlier);
                key(&mut state, &s, KeyCode::Char('w'));
                let footer = lines(&render(&s, &mut state, width, height)).pop().unwrap();
                assert!(footer.contains("shown waiting"), "{earlier:?}: {footer}");
            }
        }
        // The outcome of a process action stays.
        state.message = Some(("synthetic outcome".into(), NOW + 1_000, Role::Yellow));
        key(&mut state, &s, KeyCode::Char('w'));
        let line = footer(&mut state, &s, 100);
        assert!(line.ends_with("synthetic outcome"), "{line}");
        // And the answer does not come late, once the outcome is gone.
        state.message = None;
        assert!(!footer(&mut state, &s, 100).contains("waiting"));
    }

    /// Between two seconds only the spinners move, so turning them gives the
    /// frame that drawing it all again would, also where a dialog or the help
    /// covers rows. A whole draw then finds them turned: one that comes a full
    /// turn after the last has each spinner as ratatui remembers it.
    #[test]
    fn turned_spinners_give_the_frame_of_a_whole_draw() {
        use ratatui::backend::TestBackend;
        let s = demo();
        let ctx = ctx(Palette::Dark, false);
        for (w, h) in [(160, 40), (60, 20), (40, 16), (24, 6)] {
            let mut uncovered = 0;
            for open in ["", "row", "kill", "help"] {
                let mut state = kill_state(&s, "ttam-ui");
                match open {
                    "" => state = UiState::new(),
                    "kill" => {
                        key(&mut state, &s, KeyCode::Char('x'));
                        assert!(state.kill.is_some());
                    }
                    "help" => state.help = true,
                    _ => {}
                }
                let (first, later) = (NOW + 500, NOW + 800);
                let again = first + SPINNER.len() as u64 * 100;
                let mut screen = Terminal::new(TestBackend::new(w, h)).unwrap();
                draw_whole(&mut screen, &s, &mut state, &ctx, first).unwrap();
                turn(screen.backend_mut(), &mut state.spinners, later).unwrap();
                let turned = state.spinners.len();
                let whole = render_with(&s, &mut state, &ctx, w, h, later);
                assert_eq!(screen.backend().buffer(), &whole, "{w}x{h} {open}");
                draw_whole(&mut screen, &s, &mut state, &ctx, again).unwrap();
                let whole = render_with(&s, &mut state, &ctx, w, h, again);
                assert_eq!(screen.backend().buffer(), &whole, "{w}x{h} {open}, again");
                match (w, open) {
                    (160, "" | "row") => assert_eq!(turned, 7),
                    (60, "row") => uncovered = turned,
                    (60, "kill") => assert!((1..uncovered).contains(&turned)),
                    (_, "help") => assert_eq!(turned, 0, "{w}x{h} {open}"),
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn scrolling_script_on_thirty_sessions() {
        let s = overflow_at(NOW, 30);
        let mut state = UiState::new();
        render(&s, &mut state, 100, 24);
        key(&mut state, &s, KeyCode::Down);
        assert_eq!(
            state.selected_id.as_deref(),
            Some("claude-overflow-00"),
            "↓ selects the first visible row"
        );
        key(&mut state, &s, KeyCode::End);
        let t = text(&render(&s, &mut state, 100, 24));
        assert!(t.contains("session-29") && t.contains("of 31 ↑"), "{t}");
        assert!(t.contains("▍CLAUDE CODE"), "sticky group header\n{t}");
        key(&mut state, &s, KeyCode::Home);
        let t = text(&render(&s, &mut state, 100, 24));
        assert!(
            t.contains("session-00") && t.contains("1–") && t.contains("↓"),
            "{t}"
        );
        let before = View::build(&s, "", NOW)
            .selected_row(state.selected_id.as_ref())
            .unwrap();
        key(&mut state, &s, KeyCode::PageDown);
        let after = View::build(&s, "", NOW)
            .selected_row(state.selected_id.as_ref())
            .unwrap();
        assert_eq!(after - before, state.viewport - 1, "PgDn moves one page");
        let t = text(&render(&s, &mut state, 100, 24));
        assert!(
            selected_line(&render(&s, &mut state, 100, 24)).is_some(),
            "{t}"
        );
    }

    fn matching_children() -> Snapshot {
        let mut s = overflow_at(NOW, 24);
        for (i, [parent, child]) in s.agents.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            child.parent_id = Some(parent.id.clone());
            child.name = format!("hit-{i:02}");
        }
        s
    }

    #[test]
    fn paging_a_filtered_tree_shows_every_matching_child_in_both_directions() {
        let s = matching_children();
        for (width, height) in [(40, 12), (60, 18), (100, 24)] {
            for (start, page, last) in [
                (KeyCode::Home, KeyCode::PageDown, 23),
                (KeyCode::End, KeyCode::PageUp, 1),
            ] {
                let mut state = UiState::new();
                state.filter = "hit-".into();
                state.searching = start == KeyCode::End;
                let mut unseen: Vec<_> = (0..12).map(|i| format!("hit-{i:02}")).collect();
                key(&mut state, &s, start);
                for _ in 0..12 {
                    let frame = render(&s, &mut state, width, height);
                    let visible = text(&frame);
                    assert!(
                        selected_line(&frame).is_some_and(|l| l.contains("hit-")),
                        "{visible}"
                    );
                    unseen.retain(|label| !visible.contains(label.as_str()));
                    if state.selected_id.as_ref() == Some(&s.agents[last].id) {
                        break;
                    }
                    key(&mut state, &s, page);
                }
                assert!(
                    unseen.is_empty(),
                    "{page:?} at {width}x{height} skipped {unseen:?}"
                );
                assert_eq!(state.selected_id.as_ref(), Some(&s.agents[last].id));
            }
        }
    }

    #[test]
    fn a_kept_filter_uses_the_short_prefix_to_fit_its_parent_count_and_hint() {
        let s = demo();
        let mut state = UiState::new();
        state.filter = "Map endpoints".into();
        let narrow = text(&render(&s, &mut state, 40, 12));
        assert!(
            narrow.contains("\"Map endpoints\" · 1/17 + 1 parent"),
            "{narrow}"
        );
        let wider = text(&render(&s, &mut state, 60, 18));
        assert!(wider.contains("1 of 17 + 1 parent · Esc clears"), "{wider}");
    }

    #[test]
    fn clearing_the_selection_also_clears_the_details_hint() {
        let s = demo();
        let mut state = UiState::new();
        for cancelled_by_filter in [false, true] {
            key(&mut state, &s, KeyCode::Down);
            assert!(text(&render(&s, &mut state, 100, 24)).contains("DETAILS does not fit"));
            if cancelled_by_filter {
                for c in "/Map endpoints".chars() {
                    key(&mut state, &s, KeyCode::Char(c));
                }
                key(&mut state, &s, KeyCode::Enter);
            } else {
                key(&mut state, &s, KeyCode::Esc);
            }
            let t = text(&render(&s, &mut state, 100, 24));
            assert!(
                state.selected_id.is_none() && !t.contains("DETAILS does not fit"),
                "{t}"
            );
        }
    }

    #[test]
    fn filter_words_match_one_agent_across_visible_and_recorded_labels() {
        let s = demo();
        let hits = |filter: &str| {
            let mut state = UiState::new();
            state.filter = filter.into();
            session_rows(&render(&s, &mut state, 150, 42)).join("\n")
        };
        let found = hits("   t3  CODE   working  api  edit ");
        assert!(
            found.contains("API documentation") && !found.contains("Map endpoints"),
            "{found}"
        );
        assert_eq!(found, hits("fileChange  T3-code  working api"));
        // Edit belongs to the parent, not the explorer below it.
        assert!(hits("edit endpoints").is_empty());
        assert_eq!(hits("  "), hits(""));
    }

    #[test]
    fn a_matching_parent_and_child_are_both_selectable() {
        let s = demo();
        let mut state = UiState::new();
        state.filter = "codex working".into();
        for (code, name) in [
            (KeyCode::Home, "API documentation"),
            (KeyCode::End, "Map endpoints"),
        ] {
            key(&mut state, &s, code);
            let buf = render(&s, &mut state, 160, 36);
            let t = text(&buf);
            assert!(t.contains("2 of 17 · Esc clears"), "{t}");
            assert!(selected_line(&buf).unwrap().contains(name), "{t}");
        }
    }

    #[test]
    fn a_quiet_row_leaves_a_working_filter_between_collections() {
        let mut s = demo();
        let child = s
            .agents
            .iter_mut()
            .find(|a| a.name == "Map endpoints")
            .unwrap();
        child.liveness = Liveness::Reported;
        child.last_activity_ms = Some(NOW);
        let mut state = UiState::new();
        state.filter = "working endpoints".into();
        key(&mut state, &s, KeyCode::Home);
        key(&mut state, &s, KeyCode::Enter);
        assert!(text(&render(&s, &mut state, 100, 24)).contains("Map endpoints"));
        let buf = render_with(
            &s,
            &mut state,
            &ctx(Palette::Dark, false),
            100,
            24,
            NOW + QUIET_AFTER_MS,
        );
        let t = text(&buf);
        assert!(
            state.selected_id.is_none() && t.contains("No sessions match"),
            "{t}"
        );
    }

    #[test]
    fn narrow_filter_titles_keep_the_cursor_and_count() {
        let s = demo();
        let mut state = UiState::new();
        for ch in "/map codex".chars() {
            key(&mut state, &s, KeyCode::Char(ch));
        }
        key(&mut state, &s, KeyCode::Enter);
        let t = text(&render(&s, &mut state, 40, 12));
        assert!(t.contains("\"map codex\" · 1/17 + 1 parent"), "{t}");
        for ch in "/ 画像のないテスト end".chars() {
            key(&mut state, &s, KeyCode::Char(ch));
        }
        let t = text(&render(&s, &mut state, 24, 8));
        assert!(t.contains("end▏ · 0/17") && t.contains("No matches"), "{t}");
    }

    #[test]
    fn filtering_counts_and_selects_only_matches_while_showing_their_parents() {
        let mut s = demo();
        let mut state = UiState::new();
        select(&mut state, &s, "API documentation");
        for ch in "/Map endpoints".chars() {
            key(&mut state, &s, KeyCode::Char(ch));
        }
        let buf = render(&s, &mut state, 100, 24);
        let t = text(&buf);
        assert!(
            t.contains("1 of 17 + 1 parent") && t.contains("API documentation"),
            "{t}"
        );
        assert!(
            state.selected_id.is_none() && selected_line(&buf).is_none(),
            "{t}"
        );
        for code in [
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Home,
            KeyCode::Up,
            KeyCode::End,
        ] {
            key(&mut state, &s, code);
            let buf = render(&s, &mut state, 100, 24);
            assert!(
                state.selected_id.as_deref() == Some("codex-work-api-explorer")
                    && selected_line(&buf).unwrap().contains("explorer"),
                "{code:?}\n{}",
                text(&buf)
            );
        }
        let child = s
            .agents
            .iter_mut()
            .find(|a| a.name == "Map endpoints")
            .unwrap();
        child.name = "Renamed".into();
        state.reconcile(&s, NOW);
        let buf = render(&s, &mut state, 100, 24);
        assert!(selected_line(&buf).is_none() && session_rows(&buf).is_empty());
    }

    #[test]
    fn filter_script_keeps_ancestors_and_escape_clears_without_quitting() {
        let s = demo();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('/'));
        for c in "gpt".chars() {
            key(&mut state, &s, KeyCode::Char(c));
        }
        key(&mut state, &s, KeyCode::Enter);
        let t = text(&render(&s, &mut state, 100, 24));
        assert!(t.contains("filter \"gpt\" · 6 of 17"), "{t}");
        assert!(
            t.contains("Garden planner") && !t.contains("ttam-ui"),
            "{t}"
        );
        // A child match keeps its parent.
        state.filter = "Map endpoints".into();
        let t = text(&render(&s, &mut state, 100, 24));
        assert!(
            t.contains("API documentation") && t.contains("└─ explorer"),
            "{t}"
        );
        assert_eq!(key(&mut state, &s, KeyCode::Esc), InputResult::Changed);
        assert!(state.filter.is_empty());
        let t = text(&render(&s, &mut state, 100, 24));
        assert!(t.contains("ttam-ui"), "{t}");
    }

    #[test]
    fn details_browses_the_matching_sessions_in_table_order() {
        let s = matching_children();
        let mut state = UiState::new();
        for ch in "/hit-".chars() {
            key(&mut state, &s, KeyCode::Char(ch));
        }
        for code in [KeyCode::Enter, KeyCode::Home, KeyCode::Enter, KeyCode::Left] {
            key(&mut state, &s, code);
        }
        for i in 0..12 {
            let frame = lines(&render(&s, &mut state, 60, 12));
            assert!(frame[1].contains(&format!("DETAILS · hit-{i:02}")));
            let hint = &frame[10];
            assert!(hint.contains(&format!("match {} of 12", i + 1)), "{hint}");
            assert_eq!(hint.contains('←'), i > 0);
            assert_eq!(hint.contains('→'), i < 11);
            let narrow = lines(&render(&s, &mut state, 24, 7));
            assert_eq!(narrow[5].contains('←'), i > 0);
            assert_eq!(narrow[5].contains('→'), i < 11);
            key(&mut state, &s, KeyCode::Right);
        }
        // No wrap at the end. Esc returns to the last row seen in DETAILS.
        key(&mut state, &s, KeyCode::Left);
        key(&mut state, &s, KeyCode::Esc);
        let frame = render(&s, &mut state, 60, 12);
        assert!(selected_line(&frame).unwrap().contains("hit-10"));
        assert_eq!(state.filter, "hit-");
    }

    #[test]
    fn details_compares_the_same_field_across_wraps_and_missing_values() {
        let mut s = overflow_at(NOW, 3);
        s.agents[0].branch = Some("feature/first".into());
        s.agents[1].branch = None;
        s.agents[2].branch = Some("feature/last".into());
        for session in &mut s.agents {
            session.project = Some("demo".into());
        }
        s.agents[2].evidence = "many words ".repeat(20);
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Home);
        key(&mut state, &s, KeyCode::Enter);
        let top = |state: &mut UiState| lines(&render(&s, state, 48, 8))[2].clone();
        for _ in 0..60 {
            if top(&mut state).contains("branch") {
                break;
            }
            key(&mut state, &s, KeyCode::Down);
        }
        assert!(top(&mut state).contains("feature/first"));
        for (code, expected) in [
            (KeyCode::Right, "ACTIVITY"),
            (KeyCode::Right, "feature/last"),
            (KeyCode::Up, "project"),
            (KeyCode::Left, "project"),
            (KeyCode::Home, "IDENTITY"),
            (KeyCode::Left, "IDENTITY"),
        ] {
            key(&mut state, &s, code);
            let line = top(&mut state);
            assert!(line.contains(expected), "{code:?} {line}");
            if expected == "feature/last" {
                // Reflow while comparing, then resume scrolling at this field.
                for w in [28, 80] {
                    let frame = lines(&render(&s, &mut state, w, 8));
                    assert!(frame[2].contains("branch"), "{}", frame[2]);
                }
            }
        }
        key(&mut state, &s, KeyCode::End);
        assert!(!top(&mut state).contains("IDENTITY"));
        key(&mut state, &s, KeyCode::Esc);
        key(&mut state, &s, KeyCode::Enter);
        assert!(top(&mut state).contains("IDENTITY"));
    }

    #[test]
    fn details_offers_only_available_moves_and_drops_a_lost_match() {
        let mut s = overflow_at(NOW, 3);
        let mut state = UiState::new();
        state.filter = "session-00".into();
        key(&mut state, &s, KeyCode::Home);
        key(&mut state, &s, KeyCode::Enter);
        let one = lines(&render(&s, &mut state, 80, 8));
        assert!(!one[6].contains("match") && !one[6].contains('→'));

        // More sessions now match, then the current one leaves the list.
        for agent in &mut s.agents {
            agent.project = Some("session-00".into());
        }
        // The blank just before ACTIVITY belongs to that heading.
        for _ in 0..40 {
            if lines(&render(&s, &mut state, 80, 8))[3].contains("ACTIVITY") {
                break;
            }
            key(&mut state, &s, KeyCode::Down);
        }
        let right = |kind| event(KeyCode::Right, KeyModifiers::NONE, kind);
        send(&mut state, &s, right(KeyEventKind::Repeat));
        send(&mut state, &s, right(KeyEventKind::Release));
        let next = lines(&render(&s, &mut state, 80, 8));
        assert!(next[1].contains("session-01") && next[2].contains("ACTIVITY"));
        s.agents[1].project = None;
        key(&mut state, &s, KeyCode::Right);
        assert!(state.selected_id.is_none());
        assert_eq!(state.panel, Panel::None);
    }

    #[test]
    fn details_hint_keeps_its_place_as_the_line_range_grows() {
        let mut state = UiState::new();
        let s = overflow_at(NOW, 17);
        state.select(Some(s.agents[2].id.clone()));
        key(&mut state, &s, KeyCode::Enter);
        for w in [24, 25, 27, 38, 39, 40, 42, 44] {
            let hint = |state: &mut UiState, h| {
                let frame = lines(&render(&s, state, w, h));
                let line = &frame[usize::from(h) - 2];
                let (_, rest) = line.split_once('←').expect(line);
                rest.split_once('→').expect(line).0.to_owned()
            };
            assert_eq!(hint(&mut state, 12), hint(&mut state, 24), "{w}");
            for h in [24, 12] {
                render(&s, &mut state, w, h);
                key(&mut state, &s, KeyCode::End);
                let bottom = lines(&render(&s, &mut state, w, h));
                let line = &bottom[usize::from(h) - 2];
                let (_, rest) = line.split_once('→').expect(line);
                assert!(rest.contains(" ─") && rest.contains(" ↑ "), "{line}");
            }
            key(&mut state, &s, KeyCode::Home);
        }
    }

    #[test]
    fn details_resolves_end_in_the_window_where_it_was_pressed() {
        let s = overflow_at(NOW, 2);
        let shrink = |draw_between| {
            let mut state = UiState::new();
            key(&mut state, &s, KeyCode::Home);
            key(&mut state, &s, KeyCode::Enter);
            render(&s, &mut state, 24, 24);
            key(&mut state, &s, KeyCode::End);
            if draw_between {
                render(&s, &mut state, 24, 24);
            }
            state.resized();
            render(&s, &mut state, 24, 12)
        };
        assert_eq!(shrink(false), shrink(true));
    }

    #[test]
    fn details_scrolls_the_outgoing_session_even_when_keys_arrive_together() {
        use export::Step::{Frame, Key};
        let browse = |draw_between: bool, resize: bool| {
            let mut s = export::Scenario::new("compare", demo(), 100, 12);
            s.steps
                .extend("/codex".chars().map(|ch| Key(KeyCode::Char(ch))));
            s.steps
                .extend([Key(KeyCode::Enter), Key(KeyCode::Home), Key(KeyCode::Enter)]);
            if draw_between {
                s.steps.push(Frame(100, 12));
            }
            s.steps.push(Key(KeyCode::PageDown));
            if draw_between {
                s.steps.push(Frame(100, 12));
            }
            if resize {
                s.steps.push(Frame(40, 12));
            }
            s.steps.push(Key(KeyCode::Right));
            export::render(&s)
        };
        let together = browse(false, false);
        assert_eq!(together, browse(true, false));
        assert_eq!(together, browse(false, true));
        assert_eq!(together, browse(true, true));
        let page = lines(&together);
        assert!(page[1].contains("Debug Bluetooth pairing"));
        assert!(page[2].contains("uptime"), "{}", page[2]);
    }

    #[test]
    fn details_compares_the_last_hour_from_the_bottom_until_you_scroll_up() {
        use KeyCode::*;
        let s = demo();
        for (w, h) in [(20, 5), (40, 12), (100, 24), (100, 70)] {
            let mut state = UiState::new();
            key(&mut state, &s, Home);
            key(&mut state, &s, Enter);
            render(&s, &mut state, w, h);
            key(&mut state, &s, End);
            for _ in 1..s.agents.len() {
                key(&mut state, &s, Right);
                let page = render(&s, &mut state, w, h);
                key(&mut state, &s, End);
                assert_eq!(text(&page), text(&render(&s, &mut state, w, h)), "{w}×{h}");
            }
            state.resized();
            let small = text(&render(&s, &mut state, 40, 12));
            assert!(small.contains("wrote"), "{small}");
            key(&mut state, &s, Home);
            key(&mut state, &s, Left);
            let first = text(&render(&s, &mut state, 40, 12));
            assert!(first.contains("IDENTITY"), "{first}");
        }
    }

    #[test]
    fn details_keeps_the_compared_field_when_a_shorter_page_cannot_move() {
        use KeyCode::*;
        use export::Step::{Frame, Key};
        let compare = |steps: &[export::Step]| {
            // One line above the end on the first page, the same field
            // is at the bottom on the second, where output does not wrap.
            let mut rows = overflow_at(NOW, 2);
            rows.agents[0].usage.output_last_hour = Some(12_000);
            rows.agents[1].usage.output_last_hour = None;
            let mut s = export::Scenario::new("compare", rows, 40, 8);
            s.steps.extend("/session".chars().map(|ch| Key(Char(ch))));
            s.steps.extend([
                Key(Enter),
                Key(Home),
                Key(Enter),
                Key(End),
                Key(Up),
                Key(Right),
                Frame(40, 8),
            ]);
            s.steps.extend_from_slice(steps);
            s.steps.push(Key(Left));
            export::render(&s)
        };
        let original = compare(&[]);
        assert_eq!(compare(&[Key(Down)]), original);
        assert_eq!(compare(&[Key(PageDown), Frame(40, 8)]), original);
        // Moving away and back picks the bottom, as does End.
        let last = compare(&[Key(End)]);
        assert_ne!(last, original);
        assert_eq!(compare(&[Key(Up), Key(Down)]), last);
    }

    #[test]
    fn details_keeps_the_blank_before_a_heading_until_the_next_session() {
        let s = overflow_at(NOW, 2);
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Home);
        key(&mut state, &s, KeyCode::Enter);
        for _ in 0..40 {
            let page = render(&s, &mut state, 48, 8);
            if lines(&page)[3].contains("ACTIVITY") {
                assert_eq!(render(&s, &mut state, 48, 8), page);
                key(&mut state, &s, KeyCode::Right);
                assert!(lines(&render(&s, &mut state, 48, 8))[2].contains("ACTIVITY"));
                return;
            }
            key(&mut state, &s, KeyCode::Down);
        }
        panic!("no separator above ACTIVITY");
    }

    #[test]
    fn details_keeps_the_new_field_after_scrolling_and_resizing() {
        let s = demo();
        let mut state = UiState::new();
        state.filter = "codex".into();
        for code in [
            KeyCode::Home,
            KeyCode::Enter,
            KeyCode::PageDown,
            KeyCode::PageDown,
            KeyCode::Right,
            KeyCode::Down,
        ] {
            key(&mut state, &s, code);
            render(&s, &mut state, 40, 8);
        }
        let top = |state: &mut UiState, w| lines(&render(&s, state, w, 8))[2].clone();
        assert!(top(&mut state, 40).contains("surface"));
        assert!(top(&mut state, 80).contains("surface"));
        key(&mut state, &s, KeyCode::Right);
        assert!(top(&mut state, 80).contains("surface"));
    }

    #[test]
    fn details_tracks_a_wrapped_line_of_the_second_note() {
        let mut s = overflow_at(NOW, 2);
        for agent in &mut s.agents {
            agent.notes = vec![
                "first".into(),
                "second note with many words of context".into(),
                "third".into(),
                "fourth".into(),
                "fifth".into(),
            ];
        }
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Home);
        key(&mut state, &s, KeyCode::Enter);
        let top = |state: &mut UiState, w| lines(&render(&s, state, w, 7))[2].clone();
        for _ in 0..80 {
            if top(&mut state, 32).contains("second") {
                break;
            }
            key(&mut state, &s, KeyCode::Down);
        }
        assert!(top(&mut state, 32).contains("second"));
        key(&mut state, &s, KeyCode::Down);
        let wrapped = top(&mut state, 32);
        assert!(wrapped.contains("words"), "{wrapped}");
        assert!(top(&mut state, 80).contains("second"));
        assert_eq!(top(&mut state, 32), wrapped);
        key(&mut state, &s, KeyCode::Right);
        assert!(top(&mut state, 32).contains("second"));
    }

    #[test]
    fn details_script_shows_identity_activity_and_resources() {
        let s = demo();
        let mut state = UiState::new();
        select(&mut state, &s, "Debug Bluetooth pairing");
        key(&mut state, &s, KeyCode::Enter);
        assert_eq!(state.panel, Panel::Details);
        let mut all = String::new();
        for _ in 0..6 {
            all.push_str(&text(&render(&s, &mut state, 100, 24)));
            key(&mut state, &s, KeyCode::PageDown);
        }
        let session = session_short(
            &s.agents
                .iter()
                .find(|a| a.name == "Debug Bluetooth pairing")
                .unwrap()
                .conversation
                .session_id,
        );
        for part in [
            "7700 · host shared by 3 threads",
            session.as_str(),
            "0.167.0",
            "surface   CLI",
            "gpt-6.1-sol",
            "xhigh",
            "50k of 400k (12%)",
            "rollout token_count",
            "3h57 ago · shell",
            "uptime    4h10",
            "host 7700 · 1.2% · 340M · counted once for 3 threads",
            "exact process start identity",
            "rollout turn events",
            "Synthetic demo row.",
        ] {
            assert!(all.contains(part), "details lack {part:?}\n{all}");
        }
        // Full screen at 60x20 scrolls, and Esc closes. `d` does nothing.
        key(&mut state, &s, KeyCode::Home);
        let first = text(&render(&s, &mut state, 60, 20));
        assert!(first.contains("of ") && first.contains("↓"), "{first}");
        key(&mut state, &s, KeyCode::Down);
        let second = text(&render(&s, &mut state, 60, 20));
        assert_ne!(first, second, "details scroll");
        assert_eq!(
            key(&mut state, &s, KeyCode::Char('d')),
            InputResult::Ignored
        );
        assert_eq!(state.panel, Panel::Details);
        key(&mut state, &s, KeyCode::Esc);
        assert_eq!(state.panel, Panel::None);
        assert!(state.selected_id.is_some(), "closing keeps the selection");
        // At 160x51 EVENTS outranks DETAILS, so the card is clipped. With
        // EVENTS hidden it fits whole under the table.
        let t = text(&render(&s, &mut state, 160, 51));
        assert!(
            t.contains("DETAILS · Debug Bluetooth pairing")
                && t.contains("Enter: full view ↓")
                && t.contains("EVENTS"),
            "{t}"
        );
        key(&mut state, &s, KeyCode::Char('e'));
        let t = text(&render(&s, &mut state, 160, 51));
        assert!(
            t.contains("DETAILS · Debug Bluetooth pairing")
                && !t.contains("Enter: full view ↓")
                && t.contains("PLAN")
                && !t.contains("EVENTS"),
            "{t}"
        );
        // Esc clears the selection, and DETAILS goes with it.
        assert_eq!(key(&mut state, &s, KeyCode::Esc), InputResult::Changed);
        assert!(state.selected_id.is_none());
        let t = text(&render(&s, &mut state, 160, 55));
        assert!(!t.contains("DETAILS"), "{t}");
        assert_eq!(key(&mut state, &s, KeyCode::Esc), InputResult::Ignored);
        assert_eq!(
            key(&mut state, &s, KeyCode::Char('d')),
            InputResult::Ignored
        );
    }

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

    /// What `ttam usage` prints of the accounts at `at`, in UTC.
    fn usage_text(s: &Snapshot, at: u64) -> String {
        format_usage_with(&s.account_usage, &s.homes, at, &|_| 0)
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

    /// The head of `entry`'s block, 60 cells wide, as an account of its own.
    fn head_of(entry: &AccountUsage) -> String {
        let accounts = accounts(std::slice::from_ref(entry), &[]);
        let t = Theme::new(Palette::Dark);
        let head = blocks::Block::of(&accounts[0], NOW, t).head(60, t);
        head.into_iter().map(|s| s.text).collect()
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
    fn details_and_plain_output_carry_scoped_windows() {
        let s = demo();
        let usage = usage_text(&s, NOW);
        assert!(
            usage.contains(
                "\nFable\n  week    58.0% used, 61% of the time passed · resets in 2d18h"
            ) && !usage.contains("binding"),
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
        let t = text(&render(&s, &mut state, 200, 60));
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
                        view.lines()
                            .any(|line| line.contains("organization policy")
                                && line.contains("account")),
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
                .any(|line| line.contains("limited: synthetic lock")
                    && line.contains("read 3h00 ago")),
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

    #[test]
    fn once_counts_the_coverage_notes_and_helpers_it_leaves_out() {
        let mut s = demo();
        s.diagnostics = (1..=40)
            .map(|n| ttam_core::model::Diagnostic::info(format!("source-{n}"), "Synthetic note."))
            .collect();
        let helper = s.helpers[0].clone();
        s.helpers = vec![helper; 35];
        let once = format_once(&s);
        assert!(once.contains("source-32:"), "{once}");
        assert!(!once.contains("source-33:"), "{once}");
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
            block.contains("\nmonth     12.0% used · reset time unknown\n")
                && !block.contains("week"),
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
        let asked =
            ttam_core::providers::joined_where(|p| p != Provider::Codex, |s| s.label, "and");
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
        let t = text(&render(&s, &mut UiState::new(), 200, 50));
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
        let mut state = UiState::new();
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

    /// EVENTS names each event's model as MODEL does, in MODEL's colour,
    /// when every line fits with it. Otherwise no line names one: a model
    /// never costs a name its cells.
    #[test]
    fn events_name_their_models_when_every_line_fits() {
        let s = demo();
        let open = |w, h| {
            let mut state = UiState::new();
            key(&mut state, &s, KeyCode::Char('E'));
            render(&s, &mut state, w, h)
        };
        let wide = open(100, 24);
        let t = text(&wide);
        assert!(
            t.contains("Claude · opus-5.5·high · Check resize behaviour started"),
            "{t}"
        );
        let (x, y) = find(&wide, "opus-5.5·high · Check resize").unwrap();
        let role = Theme::new(Palette::Dark).role_of(wide[(x as u16, y as u16)].fg);
        assert_eq!(role, Some(Role::Accent), "{t}");
        let t = text(&open(60, 20));
        assert!(
            t.contains("Claude · dev-72 started") && !t.contains("opus-5.5"),
            "{t}"
        );
        // Every line is cut here, with or without a model: the names stay.
        let t = text(&open(35, 20));
        assert!(
            t.contains("Claude · dev-72") && !t.contains("opus-5.5"),
            "{t}"
        );
    }

    #[test]
    fn events_are_newest_first_labelled_and_expand_to_thirty() {
        let mut s = demo();
        // Producer order must not matter.
        s.events.reverse();
        let t = text(&render(&s, &mut UiState::new(), 200, 50));
        let first = t.find("scan fixtures started").unwrap();
        let second = t.find("Audit renderer parity started").unwrap();
        assert!(first < second, "{t}");
        // The title counts the events the card has no line for.
        let shown = event_lines(&t);
        assert!(
            t.contains("Claude · haiku-5.5·low · scan fixtures started")
                && t.contains(&format!("EVENTS · {} more", s.events.len() - shown)),
            "{t}"
        );
        let once = format_once(&s);
        assert!(
            once.find("3m ago").unwrap() < once.find("2h18 ago").unwrap(),
            "{once}"
        );
        s.events = (0..40)
            .map(|n| LifecycleEvent {
                at_ms: NOW - n * 60_000,
                message: format!("Observed task-{n:02}"),
                kind: EventKind::Started,
                provider: Some(Provider::Codex),
                label: format!("task-{n:02}"),
                row_id: None,
                model: None,
                effort: None,
            })
            .collect();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('E'));
        let t = text(&render(&s, &mut state, 100, 24));
        assert!(
            t.contains("30 newest first") && t.contains("task-00"),
            "{t}"
        );
        key(&mut state, &s, KeyCode::End);
        let t = text(&render(&s, &mut state, 100, 24));
        assert!(t.contains("task-29") && !t.contains("task-30"), "{t}");
        // e does not close the full view; E does.
        assert_eq!(
            key(&mut state, &s, KeyCode::Char('e')),
            InputResult::Ignored
        );
        key(&mut state, &s, KeyCode::Char('E'));
        assert_eq!(state.panel, Panel::None);
        // Some terminals send Shift+e as e with SHIFT.
        let keys = KeyContext {
            view: &export::context(Palette::Dark, LiveUsage::default()),
            refresh: None,
            at_ms: NOW,
        };
        state.key(
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::SHIFT),
            &s,
            &keys,
        );
        assert_eq!(state.panel, Panel::Events);
    }

    #[test]
    fn shift_w_opens_pauses_without_a_current_wait() {
        let s = demo();
        let mut state = UiState::new();
        state.filter = "ttam-ui".into();
        let frame = text(&render(&s, &mut state, 80, 24));
        assert!(
            frame.contains("W pauses") && !frame.contains("w waiting"),
            "{frame}"
        );
        let keys = KeyContext {
            view: &export::context(Palette::Dark, LiveUsage::default()),
            refresh: None,
            at_ms: NOW,
        };
        let open = KeyEvent::new(KeyCode::Char('w'), KeyModifiers::SHIFT);
        state.key(open, &s, &keys);
        state.key(
            KeyEvent {
                kind: KeyEventKind::Repeat,
                ..open
            },
            &s,
            &keys,
        );
        let frame = text(&render(&s, &mut state, 80, 24));
        assert!(
            frame.contains("PAUSES") && !frame.contains("W pauses"),
            "{frame}"
        );
        assert!(
            frame.contains("any session waiting 10m · two or more at once 0s"),
            "{frame}"
        );
        key(&mut state, &s, KeyCode::Tab);
        assert_eq!(state.panel, Panel::Events);
        key(&mut state, &s, KeyCode::Char('W'));
        assert_eq!(state.panel, Panel::Pauses);
        key(&mut state, &s, KeyCode::Char('W'));
        assert_eq!(state.panel, Panel::None);
        assert_eq!(state.filter, "ttam-ui");
    }

    #[test]
    fn pauses_count_coincident_waits_once_even_when_three_overlap() {
        use Activity::{Unknown, Waiting, Working};
        use ttam_core::model::Stretch;
        let mut s = demo();
        // Minutes before the scan. Touching at 50, then three overlap
        // between 20 and 15. The first wait crosses the edge of the hour.
        let waits: &[&[(u64, Activity)]] = &[
            &[(68, Waiting), (50, Unknown), (20, Waiting), (10, Working)],
            &[(50, Waiting), (40, Working), (24, Waiting), (15, Working)],
            &[(22, Waiting), (13, Working)],
        ];
        for (agent, stretches) in s.agents.iter_mut().zip(waits) {
            agent.name = "coincident".into();
            agent.activity = Working;
            agent.timeline = stretches
                .iter()
                .map(|&(minutes, activity)| Stretch {
                    activity,
                    since_ms: NOW - 60_000 * minutes,
                })
                .collect();
        }
        let mut state = UiState::new();
        state.filter = "coincident".into();
        key(&mut state, &s, KeyCode::Char('W'));
        for (w, h) in [(80, 24), (80, 7), (120, 6)] {
            let frame = text(&render(&s, &mut state, w, h));
            assert!(
                frame.contains("any session waiting 34m · two or more at once 9m"),
                "{frame}"
            );
        }
    }

    #[test]
    fn pauses_keep_the_dashboard_beside_the_wait_totals() {
        let s = demo();
        let mut state = UiState::new();
        for (w, h) in [(66, 12), (66, 13), (80, 24)] {
            let frame = text(&render(&s, &mut state, w, h));
            assert!(frame.contains("W pauses"), "{frame}");
        }
        key(&mut state, &s, KeyCode::Char('W'));
        let frame = text(&render(&s, &mut state, 60, 20));
        let (table, pauses) = frame.split_once("PAUSES").expect(&frame);
        assert!(
            table.contains("STATE") && table.contains("ttam-ui"),
            "{frame}"
        );
        assert!(
            pauses.contains("two or more at once 14m") && pauses.contains("Tab events"),
            "{frame}"
        );
    }

    #[test]
    fn a_long_pause_list_keeps_the_whole_screen_when_the_table_would_crowd_it_out() {
        use ttam_core::model::Stretch;
        let mut s = overflow_at(NOW, 20);
        for (activity, label, heading) in [
            (Activity::Suspended, "‖ suspended", 0),
            (Activity::Waiting, "◆ waiting", 1),
        ] {
            for agent in &mut s.agents {
                agent.timeline = vec![
                    Stretch {
                        activity,
                        since_ms: NOW - 180_000,
                    },
                    Stretch {
                        activity: Activity::Working,
                        since_ms: NOW - 1_000,
                    },
                ];
            }
            let mut state = UiState::new();
            key(&mut state, &s, KeyCode::Char('W'));
            for (height, rows) in [(19, 14), (20, 15)] {
                let frame = text(&render(&s, &mut state, 80, height));
                assert_eq!(frame.matches(label).count(), rows - heading, "{frame}");
            }
        }
    }

    #[test]
    fn a_wide_borderless_timeline_offers_pauses_beside_the_other_keys() {
        let s = demo();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('t'));
        // The extra shortcut must not cost the session count or another key.
        for width in [120, 160] {
            let frame = text(&render(&s, &mut state, width, 12));
            for hint in ["last hour", "t hide timeline", "U usage", "R resources"] {
                assert!(frame.contains(hint), "{hint}\n{frame}");
            }
            if width == 160 {
                assert!(frame.contains("W pauses"), "{frame}");
            }
        }
    }

    #[test]
    fn a_timeline_of_only_a_matching_child_still_offers_pauses() {
        let s = demo();
        let mut state = UiState::new();
        state.filter = "scout".into();
        key(&mut state, &s, KeyCode::Char('t'));
        for height in [12, 24] {
            let frame = text(&render(&s, &mut state, 160, height));
            assert!(
                frame.contains("scout") && frame.contains("WAITED"),
                "{frame}"
            );
            assert!(
                !frame.contains("last hour") && frame.contains("W pauses"),
                "{frame}"
            );
        }
    }

    #[test]
    fn pauses_keep_both_times_above_the_last_row_of_a_narrow_page() {
        let mut s = demo();
        for agent in &mut s.agents {
            agent.activity = Activity::Waiting;
            agent.timeline = vec![ttam_core::model::Stretch {
                since_ms: NOW - 3_599_999,
                activity: Activity::Waiting,
            }];
        }
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('W'));
        key(&mut state, &s, KeyCode::End);
        for (width, height) in [(20, 6), (24, 7), (40, 12), (80, 24)] {
            let frame = text(&render(&s, &mut state, width, height));
            let summary = frame
                .lines()
                .find(|line| line.contains("2+ ") || line.contains("two or more"))
                .expect(&frame);
            assert_eq!(summary.matches("59m59").count(), 2, "{frame}");
            assert!(frame.contains("TIME") && frame.contains("open"), "{frame}");
            assert!(frame.contains("Tab"), "{frame}");
        }
    }

    #[test]
    fn pause_picker_keeps_the_duration_and_the_way_to_the_session() {
        let mut s = overflow_at(NOW, 1);
        s.agents[0].timeline = vec![ttam_core::model::Stretch {
            activity: Activity::Suspended,
            since_ms: NOW - 3_599_999,
        }];
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('W'));
        key(&mut state, &s, KeyCode::Home);
        let mut arrows = false;
        for w in 20..=42 {
            let frame = lines(&render(&s, &mut state, w, 5));
            let row = &frame[3];
            assert!(
                row.contains("59m59") && row.contains('›') && row.contains("open"),
                "{row}"
            );
            let keys = frame[4].split_whitespace().collect::<Vec<_>>().join(" ");
            for key in ["q", "Esc", "Enter agent"] {
                assert!(keys.contains(key), "{keys}");
            }
            assert!(!arrows || keys.contains("↑↓ pick"), "{keys}");
            arrows = keys.contains("↑↓ pick");
        }
        assert!(arrows);
        key(&mut state, &s, KeyCode::Enter);
        assert_eq!(state.selected_id.as_ref(), Some(&s.agents[0].id));
    }

    #[test]
    fn pause_selection_is_local_until_enter_even_for_a_resumed_session() {
        use KeyCode::*;
        let s = demo();
        let mut state = UiState::new();
        select(&mut state, &s, "notes");
        let before = state.selected_id.clone();
        let resumed = s.agents.iter().find(|a| a.name == "ttam-ui").unwrap();
        for code in [Char('W'), End] {
            key(&mut state, &s, code);
        }
        let last = text(&render(&s, &mut state, 20, 5));
        assert!(
            last.contains("Enter agent") && last.contains("47m ttam-ui"),
            "{last}"
        );
        for code in [Tab, BackTab, Char('?'), Esc] {
            key(&mut state, &s, code);
        }
        assert_eq!(text(&render(&s, &mut state, 20, 5)), last);
        key(&mut state, &s, Esc);
        assert_eq!(state.selected_id, before);
        key(&mut state, &s, Char('W'));
        let first = text(&render(&s, &mut state, 40, 12));
        assert!(first.contains("↑↓ pick") && !first.contains('›'), "{first}");
        key(&mut state, &s, Enter);
        assert_eq!(state.panel, Panel::Pauses);
        assert_eq!(state.selected_id, before);
        for code in [End, Char('k')] {
            key(&mut state, &s, code);
        }
        let page = text(&render(&s, &mut state, 40, 12));
        assert!(
            page.lines()
                .any(|l| l.contains('›') && l.contains("26m ttam-ui")),
            "{page}"
        );
        key(&mut state, &s, Enter);
        assert_eq!(state.panel, Panel::None);
        assert_eq!(state.selected_id.as_ref(), Some(&resumed.id));
        key(&mut state, &s, Enter);
        assert!(text(&render(&s, &mut state, 40, 12)).contains("DETAILS"));
    }

    #[test]
    fn pause_preview_follows_the_demo_through_refresh_resize_and_tab() {
        use KeyCode::*;
        let s = demo();
        let mut state = UiState::new();
        state.demo = true;
        select(&mut state, &s, "notes");
        let before = state.selected_id.clone();
        let target = s.agents.iter().find(|a| a.name == "ttam-ui").unwrap();
        for code in [Char('W'), End] {
            key(&mut state, &s, code);
        }
        let page = text(&render(&s, &mut state, 100, 24));
        let marked: Vec<_> = page.lines().filter(|l| l.contains('›')).collect();
        assert_eq!(marked.len(), 2, "{page}");
        assert!(marked.iter().all(|l| l.contains("ttam-ui")), "{page}");
        key(&mut state, &s, Tab);
        let later = ttam_core::demo::next_at(&s, NOW + 2_500);
        render(&later, &mut state, 20, 5);
        key(&mut state, &later, Tab);
        let small = text(&render(&later, &mut state, 20, 5));
        assert!(
            small.contains("5/5") && small.contains("Enter agent"),
            "{small}"
        );
        assert_eq!(state.selected_id, before);
        let later = ttam_core::demo::next_at(&later, NOW + 5_000);
        key(&mut state, &later, Enter);
        assert_eq!(state.selected_id.as_ref(), Some(&target.id));
    }

    #[test]
    fn pause_selection_follows_the_recorded_wait_as_the_hour_and_order_change() {
        use Activity::{Waiting, Working};
        use ttam_core::model::Stretch;
        let minute = 60_000;
        let mut s = overflow_at(NOW, 2);
        for agent in &mut s.agents {
            agent.name = "same name".into();
            agent.activity = Waiting;
        }
        let target = s.agents[0].id.clone();
        // Twelve minutes of the older wait are in the hour. The other
        // session's eleven-minute open wait is about to overtake it.
        s.agents[0].timeline = [(70, Waiting), (48, Working), (4, Waiting)]
            .map(|(ago, activity)| Stretch {
                activity,
                since_ms: NOW - ago * minute,
            })
            .into();
        s.agents[1].timeline = vec![Stretch {
            activity: Waiting,
            since_ms: NOW - 11 * minute,
        }];
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('W'));
        key(&mut state, &s, KeyCode::Down);
        let page = text(&render(&s, &mut state, 20, 5));
        assert!(
            page.contains("12m") && page.contains("48m") && page.contains('›'),
            "{page}"
        );
        s.agents.swap(0, 1);
        s.captured_at_ms += 2 * minute;
        let moved = text(&render(&s, &mut state, 20, 5));
        for part in ["2/3", "10m", "50m", "›"] {
            assert!(moved.contains(part), "{moved}");
        }
        key(&mut state, &s, KeyCode::Enter);
        assert_eq!(state.selected_id, Some(target));
    }

    #[test]
    fn a_replaced_pause_cannot_send_enter_to_another_session_or_wait() {
        use ttam_core::model::Stretch;
        let mut s = overflow_at(NOW, 2);
        for agent in &mut s.agents {
            agent.timeline = vec![Stretch {
                activity: Activity::Waiting,
                since_ms: NOW - 1_000,
            }];
            agent.name = "same".into();
        }
        for repaint in [false, true] {
            for change in ["gone", "replaced", "filtered"] {
                let mut state = UiState::new();
                state.filter = "same".into();
                key(&mut state, &s, KeyCode::Char('W'));
                key(&mut state, &s, KeyCode::Home);
                assert!(text(&render(&s, &mut state, 40, 12)).contains("Enter agent"));
                let mut next = s.clone();
                match change {
                    "gone" => {
                        next.agents.remove(0);
                    }
                    "replaced" => next.agents[0].timeline[0].since_ms += 1,
                    _ => next.agents[0].name = "outside".into(),
                }
                if repaint {
                    let page = text(&render(&next, &mut state, 40, 12));
                    assert!(
                        !page.contains('›') && !page.contains("Enter agent"),
                        "{change}: {page}"
                    );
                }
                key(&mut state, &next, KeyCode::Enter);
                assert_eq!(state.selected_id, None, "{change} repaint={repaint}");
            }
        }
    }

    #[test]
    fn pause_paging_uses_the_visible_rows_including_before_the_first_panel_draw() {
        use KeyCode::*;
        use ttam_core::model::Stretch;
        let mut s = overflow_at(NOW, 11);
        for (i, agent) in s.agents.iter_mut().enumerate() {
            agent.timeline = vec![Stretch {
                activity: Activity::Waiting,
                since_ms: NOW - (11 - i as u64) * 60_000,
            }];
        }
        for (w, h, last, next) in [(20, 5, 0, 1), (40, 10, 3, 3), (80, 24, 6, 6)] {
            for (step, index) in [(Down, 0), (Up, last), (PageDown, next)] {
                for draw in [false, true] {
                    let mut state = UiState::new();
                    render(&s, &mut state, w, h);
                    for code in [Char('W'), step, Enter] {
                        key(&mut state, &s, code);
                        if draw {
                            render(&s, &mut state, w, h);
                        }
                    }
                    assert_eq!(
                        state.selected_id.as_ref(),
                        Some(&s.agents[index].id),
                        "{w}×{h} {step:?} draw={draw}"
                    );
                }
            }
        }
    }

    #[test]
    fn an_expired_pause_cannot_open_another_sessions_details() {
        use KeyCode::*;
        let s = demo();
        let mut next = s.clone();
        let agent = next
            .agents
            .iter_mut()
            .find(|a| a.name == "ttam-ui")
            .unwrap();
        agent.timeline.clear();
        for (w, h) in [(40, 12), (100, 24)] {
            for redraw in [false, true] {
                let mut state = UiState::new();
                select(&mut state, &s, "notes");
                let previous = state.selected_id.clone();
                key(&mut state, &s, Char('W'));
                key(&mut state, &s, End);
                let page = text(&render(&s, &mut state, w, h));
                assert!(page.lines().any(|l| l.contains('›') && l.contains("47m")));
                if redraw {
                    render(&next, &mut state, w, h);
                }
                for _ in 0..2 {
                    key(&mut state, &next, Enter);
                    assert_eq!(state.panel, Panel::Pauses);
                    assert_eq!(state.selected_id, previous);
                }
                key(&mut state, &next, Esc);
                assert_eq!(state.panel, Panel::None);
                assert_eq!(state.selected_id, previous);
            }
        }
    }

    #[test]
    fn leaving_a_pause_preview_keeps_the_scrolled_dashboard_in_place() {
        use KeyCode::*;
        let mut s = overflow_at(NOW, 40);
        for agent in &mut s.agents {
            agent.timeline.clear();
        }
        s.agents[0].timeline = vec![ttam_core::model::Stretch {
            activity: Activity::Waiting,
            since_ms: NOW - 60_000,
        }];
        let back = |pick| {
            let mut state = UiState::new();
            state.selected_id = Some(s.agents[25].id.clone());
            render(&s, &mut state, 100, 24);
            for _ in 0..4 {
                key(&mut state, &s, Up);
            }
            render(&s, &mut state, 100, 24);
            key(&mut state, &s, Char('W'));
            render(&s, &mut state, 100, 24);
            if pick {
                key(&mut state, &s, Home);
                let preview = text(&render(&s, &mut state, 100, 24));
                assert_eq!(preview.matches("session-00").count(), 2);
                render(&s, &mut state, 100, 36);
            }
            key(&mut state, &s, Esc);
            text(&render(&s, &mut state, 100, 24))
        };
        assert_eq!(back(true), back(false));
    }

    #[test]
    fn events_show_individual_pauses_even_after_work_resumes() {
        let s = demo();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('E'));
        let events = text(&render(&s, &mut state, 100, 24));
        assert!(events.contains("Tab pauses"), "{events}");
        key(&mut state, &s, KeyCode::Tab);
        let frame = text(&render(&s, &mut state, 100, 24));
        let (_, pauses) = frame.split_once("PAUSES").expect(&frame);
        assert!(
            pauses.contains("any session waiting 36m · two or more at once 14m"),
            "{frame}"
        );
        let waits: Vec<_> = pauses.lines().filter(|l| l.contains("ttam-ui")).collect();
        assert_eq!(waits.len(), 2, "{frame}");
        for (wait, end) in waits.iter().zip(["26m", "47m"]) {
            assert!(wait.contains("5m") && wait.contains(end), "{wait}");
            assert!(
                wait.contains("waiting") && wait.contains("working"),
                "{wait}"
            );
        }
        let stopped = pauses.lines().find(|l| l.contains("notes")).unwrap();
        assert!(
            stopped.contains("1h") && stopped.contains("suspended"),
            "{stopped}"
        );
        let at = |name| pauses.find(name).unwrap();
        assert!(at("notes") < at("dev-72") && at("dev-72") < at("ttam-ui"));
        key(&mut state, &s, KeyCode::BackTab);
        assert!(text(&render(&s, &mut state, 100, 24)).contains("newest first"));
        key(&mut state, &s, KeyCode::Tab);
        key(&mut state, &s, KeyCode::Char('E'));
        assert_eq!(state.panel, Panel::None);
    }

    #[test]
    fn pauses_stop_at_the_snapshot_and_do_not_join_across_unknowns() {
        use ttam_core::model::Stretch;
        let mut s = demo();
        let agent = &mut s.agents[0];
        agent.name = "boundary".into();
        agent.activity = Activity::Waiting;
        agent.timeline = [
            (Activity::Waiting, 68 * 60_000),
            (Activity::Unknown, 56 * 60_000),
            (Activity::Waiting, 133_000),
            (Activity::Working, 4_000),
            (Activity::Suspended, 800),
            (Activity::Waiting, 0),
        ]
        .map(|(activity, age)| Stretch {
            activity,
            since_ms: NOW - age,
        })
        .to_vec();
        let mut state = UiState::new();
        state.filter = "boundary".into();
        key(&mut state, &s, KeyCode::Char('E'));
        key(&mut state, &s, KeyCode::Tab);
        let frame = text(&render_with(
            &s,
            &mut state,
            &ctx(Palette::Mono, false),
            100,
            24,
            NOW + 700_000,
        ));
        let (_, panel) = frame.split_once("PAUSES").expect(&frame);
        let (_, body) = panel.split_once('\n').expect(&frame);
        let rows: Vec<_> = body.lines().filter(|l| l.contains("boundary")).collect();
        assert_eq!(rows.len(), 4, "{frame}");
        assert!(
            panel.contains("any session waiting 6m09s · two or more at once 0s"),
            "{frame}"
        );
        assert!(
            rows[0].contains("56m?") && rows[2].contains("0s ago"),
            "{frame}"
        );
        for (row, duration) in rows.iter().zip(["4m", "2m09s", "<1s", "0s"]) {
            assert!(row.contains(duration), "{frame}");
        }
        assert!(
            !rows[2].contains("open") && rows[3].contains("open"),
            "{frame}"
        );
        assert!(
            !panel.contains("sdk-docs") && !panel.contains("notes"),
            "{frame}"
        );
    }

    #[test]
    fn events_and_pauses_keep_their_own_places_until_closed() {
        let s = demo();
        let mut state = UiState::new();
        let mut act = |code| {
            key(&mut state, &s, code);
            text(&render(&s, &mut state, 20, 5))
        };
        let start = act(KeyCode::Char('E'));
        let end = act(KeyCode::End);
        let first = act(KeyCode::Tab);
        let last = act(KeyCode::End);
        assert!(first.contains("1/5") && first.contains("notes"), "{first}");
        assert!(last.contains("5/5") && last.contains("ttam-ui"), "{last}");
        assert_ne!(start, end);
        assert_eq!(act(KeyCode::Tab), end);
        assert_eq!(act(KeyCode::BackTab), last);
        act(KeyCode::Esc);
        assert_eq!(act(KeyCode::Char('E')), start);
        assert_eq!(act(KeyCode::Tab), first);
    }

    #[test]
    fn filtered_pauses_keep_the_scope_beside_tab_and_the_page() {
        let s = demo();
        let mut state = UiState::new();
        for ch in "/ttam-ui".chars() {
            key(&mut state, &s, KeyCode::Char(ch));
        }
        key(&mut state, &s, KeyCode::Enter);
        key(&mut state, &s, KeyCode::Char('E'));
        key(&mut state, &s, KeyCode::Tab);
        for (width, height) in [(32, 8), (20, 5), (60, 12)] {
            let frame = text(&render(&s, &mut state, width, height));
            let title = frame.lines().find(|l| l.contains("PAUSES")).expect(&frame);
            assert!(
                title.contains("filtered") || title.contains(" /"),
                "{title}"
            );
            assert!(frame.contains("Tab"), "{frame}");
            if width == 20 {
                assert!(title.contains("1/2"), "{title}");
            }
        }
        for width in 26..=34 {
            let frame = text(&render(&s, &mut state, width, 5));
            let title = frame.lines().find(|l| l.contains("PAUSES")).expect(&frame);
            assert!(
                title.contains(" /ttam-ui") && title.contains(" Tab"),
                "{title}"
            );
        }
        key(&mut state, &s, KeyCode::Tab);
        let all = text(&render(&s, &mut state, 32, 8));
        let title = all.lines().find(|l| l.contains("EVENTS")).expect(&all);
        assert!(
            !title.contains("filtered") && !title.contains(" /"),
            "{title}"
        );
    }

    #[test]
    fn filtered_pauses_keep_tab_at_the_last_row_of_a_long_list() {
        let mut s = ttam_core::demo::overflow_at(NOW, 20);
        for agent in &mut s.agents {
            agent.activity = Activity::Working;
            agent.timeline = (0..100)
                .map(|n| ttam_core::model::Stretch {
                    activity: if n % 2 == 0 {
                        Activity::Waiting
                    } else {
                        Activity::Working
                    },
                    since_ms: NOW - (99 - n) * 500,
                })
                .collect();
        }
        let mut state = UiState::new();
        state.filter = "session".into();
        for code in [KeyCode::Char('E'), KeyCode::Tab, KeyCode::End] {
            key(&mut state, &s, code);
        }
        let frame = text(&render(&s, &mut state, 20, 5));
        for label in ["PAUSES", "MATCHES", "Tab", "1000/1000"] {
            assert!(frame.contains(label), "{frame}");
        }
    }

    #[test]
    fn pauses_keep_the_tally_as_the_title_grows() {
        let s = demo();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('E'));
        key(&mut state, &s, KeyCode::Tab);
        for width in [31, 37, 38, 40, 42, 60, 100] {
            let frame = text(&render(&s, &mut state, width, 12));
            assert!(frame.contains("4 waits, 1 stop"), "{frame}");
        }
        state.filter = "notes".into();
        let one = text(&render(&s, &mut state, 100, 24));
        let title = one
            .lines()
            .find(|line| line.contains("PAUSES"))
            .expect(&one);
        assert!(title.contains("1 stop") && !title.contains("wait"), "{one}");
        assert!(!one.contains("any session waiting"), "{one}");
    }

    #[test]
    fn events_keep_both_shortcuts_when_the_whole_list_fits() {
        for (count, height) in [(0, 12), (1, 12), (3, 12), (8, 24), (22, 40)] {
            let mut s = demo();
            s.events.truncate(count);
            let mut state = UiState::new();
            key(&mut state, &s, KeyCode::Char('E'));
            for width in [24, 26, 27, 28, 32, 35, 36, 37, 40, 60] {
                let frame = text(&render(&s, &mut state, width, height));
                assert!(
                    frame.contains("Tab pauses") && frame.contains("E closes"),
                    "{frame}"
                );
                if width == 60 {
                    assert_eq!(frame.contains("newest first"), count > 1, "{frame}");
                }
            }
        }
    }

    #[test]
    fn events_keep_the_switch_clear_of_counts_and_page_ranges() {
        let s = demo();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('E'));
        for width in 37..=41 {
            let frame = text(&render(&s, &mut state, width, 12));
            let title = frame.lines().find(|l| l.contains("EVENTS")).expect(&frame);
            assert!(title.contains("E closes"), "{frame}");
        }
        for width in [30, 40, 60] {
            for position in [KeyCode::Home, KeyCode::PageDown, KeyCode::End] {
                key(&mut state, &s, position);
                let frame = text(&render(&s, &mut state, width, 8));
                assert!(frame.contains("22 newest first"), "{frame}");
                assert!(
                    frame.contains("Tab pauses") && frame.contains("of 22"),
                    "{frame}"
                );
                if width >= 40 {
                    assert!(frame.contains("E closes"), "{frame}");
                }
            }
        }
        render(&s, &mut state, 42, 5);
        key(&mut state, &s, KeyCode::End);
        let short = text(&render(&s, &mut state, 42, 5));
        let title = short
            .lines()
            .find(|line| line.contains("EVENTS"))
            .expect(&short);
        for label in ["EVENTS 22", "Tab pauses", "E closes", "22/22"] {
            assert!(title.contains(label), "{short}");
        }
    }

    #[test]
    fn filtered_pauses_include_the_matching_child_without_its_context_parent() {
        use ttam_core::model::Stretch;
        let mut s = demo();
        let parent = s.agents[0].id.clone();
        let child = s
            .agents
            .iter_mut()
            .find(|a| a.parent_id.as_ref() == Some(&parent))
            .unwrap();
        child.name = "only-child".into();
        let child_id = child.id.clone();
        child.activity = Activity::Working;
        child.timeline = vec![
            Stretch {
                activity: Activity::Waiting,
                since_ms: NOW - 180_000,
            },
            Stretch {
                activity: Activity::Working,
                since_ms: NOW - 60_000,
            },
        ];
        let mut state = UiState::new();
        state.filter = "only-child".into();
        key(&mut state, &s, KeyCode::Down);
        let selected = state.selected_id.clone().unwrap();
        key(&mut state, &s, KeyCode::Char('E'));
        key(&mut state, &s, KeyCode::Tab);
        let frame = text(&render(&s, &mut state, 100, 24));
        let (_, panel) = frame.split_once("PAUSES").expect(&frame);
        assert!(panel.contains("1 wait") && !panel.contains("0 stops") && panel.contains("2m"));
        assert!(panel.contains("↳ only-child") && !panel.contains("ttam-ui"));
        assert!(
            panel.contains("any session waiting 2m · two or more at once 0s"),
            "{panel}"
        );
        key(&mut state, &s, KeyCode::Enter);
        assert_eq!(state.panel, Panel::Pauses);
        key(&mut state, &s, KeyCode::Esc);
        assert_eq!(state.panel, Panel::None);
        assert_eq!(state.filter, "only-child");
        assert_eq!(state.selected_id, Some(selected));
        state.select(None);
        for code in [KeyCode::Char('W'), KeyCode::Char('j'), KeyCode::Enter] {
            key(&mut state, &s, code);
        }
        assert_eq!(state.filter, "only-child");
        assert_eq!(state.selected_id, Some(child_id));
    }

    #[test]
    fn paging_keeps_one_line_of_context_in_short_panels() {
        let s = demo();
        for open in [
            KeyCode::Char('?'),
            KeyCode::Char('E'),
            KeyCode::Char('U'),
            KeyCode::Char('C'),
            KeyCode::Enter,
        ] {
            let mut state = UiState::new();
            select(&mut state, &s, "API documentation");
            key(&mut state, &s, open);
            let top = text(&render(&s, &mut state, 80, 8));
            assert!(top.contains("1–4 of "), "{open:?}\n{top}");
            key(&mut state, &s, KeyCode::PageDown);
            let next = text(&render(&s, &mut state, 80, 8));
            assert!(next.contains("4–7 of "), "{open:?}\n{next}");
            key(&mut state, &s, KeyCode::PageUp);
            assert_eq!(text(&render(&s, &mut state, 80, 8)), top, "{open:?}");
        }
    }

    #[test]
    fn paging_before_the_first_frame_uses_the_opening_height() {
        let s = demo();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('U'));
        key(&mut state, &s, KeyCode::PageDown);
        let usage = text(&render(&s, &mut state, 80, 10));
        assert!(usage.contains("6–11 of "), "{usage}");
    }

    #[test]
    fn paging_help_leaves_a_panel_at_the_same_position() {
        let s = demo();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('U'));
        key(&mut state, &s, KeyCode::PageDown);
        let usage = text(&render(&s, &mut state, 80, 10));
        assert!(usage.contains("6–11 of "), "{usage}");
        key(&mut state, &s, KeyCode::Char('?'));
        render(&s, &mut state, 80, 10);
        key(&mut state, &s, KeyCode::PageDown);
        render(&s, &mut state, 80, 10);
        key(&mut state, &s, KeyCode::Esc);
        assert_eq!(text(&render(&s, &mut state, 80, 10)), usage);
        key(&mut state, &s, KeyCode::PageDown);
        let next = text(&render(&s, &mut state, 80, 10));
        assert!(next.contains("11–16 of "), "{next}");
    }

    #[test]
    fn paging_through_a_resize_keeps_the_edge_line_visible() {
        let s = demo();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('?'));
        render(&s, &mut state, 80, 10);
        key(&mut state, &s, KeyCode::PageDown);
        let help = text(&render(&s, &mut state, 80, 20));
        assert!(help.contains("6–21 of "), "{help}");
        key(&mut state, &s, KeyCode::PageDown);
        let help = text(&render(&s, &mut state, 80, 20));
        assert!(help.contains("21–36 of "), "{help}");
        key(&mut state, &s, KeyCode::PageUp);
        let help = text(&render(&s, &mut state, 80, 10));
        assert!(help.contains("16–21 of "), "{help}");
    }

    #[test]
    fn paging_after_help_uses_the_last_range_the_reader_saw() {
        let s = demo();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('U'));
        let usage = text(&render(&s, &mut state, 80, 14));
        assert!(usage.contains("1–10 of "), "{usage}");
        key(&mut state, &s, KeyCode::Char('?'));
        let help = text(&render(&s, &mut state, 80, 20));
        assert!(help.contains("HELP"), "{help}");
        key(&mut state, &s, KeyCode::Esc);
        key(&mut state, &s, KeyCode::PageDown);
        let next = text(&render(&s, &mut state, 80, 20));
        assert!(next.contains("10–25 of "), "{next}");
    }

    #[test]
    fn paging_without_a_border_shows_the_range_next_to_the_title() {
        let s = demo();
        for (code, title) in [
            ('U', "USAGE"),
            ('C', "COVERAGE"),
            ('E', "EVENTS"),
            ('?', "HELP"),
        ] {
            let mut state = UiState::new();
            key(&mut state, &s, KeyCode::Char(code));
            let top = text(&render(&s, &mut state, 20, 5));
            assert!(top.contains(title) && top.contains("1–2/"), "{top}");
            key(&mut state, &s, KeyCode::PageDown);
            let next = text(&render(&s, &mut state, 20, 5));
            assert!(next.contains(title) && next.contains("2–3/"), "{next}");
        }
    }

    #[test]
    fn paging_keeps_the_session_name_when_the_range_gains_a_digit() {
        let s = demo();
        for (w, name) in [(40, "Debug Bluetooth pairing"), (34, "API documentation")] {
            let mut state = UiState::new();
            select(&mut state, &s, name);
            key(&mut state, &s, KeyCode::Enter);
            let title = |state: &mut UiState| lines(&render(&s, state, w, 6))[1].clone();
            let first = title(&mut state);
            assert!(first.contains(name) && first.contains("1–3/"), "{first}");
            for _ in 0..4 {
                key(&mut state, &s, KeyCode::PageDown);
                let caption = title(&mut state);
                assert!(caption.contains(name), "{caption}");
            }
            let later = title(&mut state);
            assert!(later.contains("11/"), "{later}");
            key(&mut state, &s, KeyCode::End);
            let last = title(&mut state);
            assert!(last.contains(name) && last.contains('/'), "{last}");
            key(&mut state, &s, KeyCode::Home);
            assert_eq!(title(&mut state), first);
        }
    }

    #[test]
    fn paging_narrow_details_keeps_a_name_and_a_position() {
        let mut s = demo();
        for (name, prefix) in [
            ("Debug Bluetooth pairing", "Deb"),
            ("東京で会議を開く", "東"),
        ] {
            s.agents[0].name = name.into();
            let mut state = UiState::new();
            select(&mut state, &s, name);
            key(&mut state, &s, KeyCode::Enter);
            for (code, position) in [
                (KeyCode::Home, "2/"),
                (KeyCode::PageDown, "3/"),
                (KeyCode::End, "/"),
            ] {
                key(&mut state, &s, code);
                let heading = &lines(&render(&s, &mut state, 20, 5))[1];
                assert!(
                    heading.contains("DETAILS")
                        && heading.contains(prefix)
                        && heading.contains('…')
                        && heading.contains(position),
                    "{heading}"
                );
            }
        }
    }

    #[test]
    fn paging_back_from_end_keeps_fast_keys_in_order() {
        let mut s = demo();
        s.events.truncate(9);
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('E'));
        render(&s, &mut state, 80, 8);
        key(&mut state, &s, KeyCode::End);
        key(&mut state, &s, KeyCode::PageUp);
        let t = text(&render(&s, &mut state, 80, 8));
        assert!(t.contains("3–6 of 9"), "{t}");
    }

    #[test]
    fn help_scrolls_to_every_line_and_any_other_key_closes() {
        let s = demo();
        for (w, h) in [(100, 24), (60, 20)] {
            let mut state = UiState::new();
            key(&mut state, &s, KeyCode::Char('?'));
            let top = text(&render(&s, &mut state, w, h));
            assert!(top.contains("HELP") && top.contains("KEYS"), "{top}");
            key(&mut state, &s, KeyCode::End);
            let bottom = text(&render(&s, &mut state, w, h));
            let card = bottom.lines().filter(|line| line.contains('│'));
            let words: Vec<_> = card
                .flat_map(|line| line.split_whitespace())
                .filter(|word| *word != "│")
                .collect();
            assert!(
                words.join(" ").ends_with(
                    "version 0.9.0 · build 0123456789ab core 0.9.0 · schema_version 9 · query_version 9"
                ),
                "{w}x{h}\n{bottom}"
            );
            let (end, total) = bottom
                .lines()
                .find_map(|line| {
                    let (_, rest) = line.split_once('–')?;
                    let (end, rest) = rest.split_once(" of ")?;
                    Some((end, rest.split_whitespace().next()?))
                })
                .unwrap_or_else(|| panic!("no scroll range\n{bottom}"));
            assert_eq!(end, total, "{w}x{h}\n{bottom}");
            assert_eq!(
                key(&mut state, &s, KeyCode::Char('x')),
                InputResult::Changed
            );
            assert!(!state.help);
            key(&mut state, &s, KeyCode::Char('?'));
            assert_eq!(key(&mut state, &s, KeyCode::Char('q')), InputResult::Quit);
        }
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
        // The configured order wins.
        let layout = LayoutSettings {
            order: [
                Pane::Events,
                Pane::Agents,
                Pane::Details,
                Pane::Helpers,
                Pane::Coverage,
                Pane::Plan,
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

    #[test]
    fn short_bodies_drop_panes_from_the_lowest_priority_and_shrink_the_table_last() {
        let s = demo();
        let keys = [KeyCode::Down, KeyCode::Char('h'), KeyCode::Char('c')];
        // Priority order, highest first.
        let shown = |buf: &Buffer| {
            let t = text(buf);
            [
                t.contains("STATE"),
                t.contains("╭ PLAN"),
                t.contains("EVENTS"),
                t.contains("DETAILS ·"),
                t.contains("HELPERS"),
                t.contains("COVERAGE ·"),
            ]
        };
        // The key that hides each pane of `shown`.
        let hide = [
            None,
            Some(KeyCode::Char('p')),
            Some(KeyCode::Char('e')),
            Some(KeyCode::Esc),
            Some(KeyCode::Char('h')),
            Some(KeyCode::Char('c')),
        ];
        let mut previous: Option<([bool; 6], bool)> = None;
        for h in (13..=70u16).rev() {
            let buf = render_layout(&s, LayoutSettings::default(), &keys, 200, h);
            let now = shown(&buf);
            let t = text(&buf);
            assert!(now[0], "{h}: the table always stays\n{t}");
            // A pane shown without one it outranks takes none of the room
            // that one needs: with it hidden, the other still does not fit.
            for higher in 0..6 {
                for lower in higher + 1..6 {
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
                let gave_up = (0..6).any(|pane| previous[pane] && !now[pane]);
                for pane in 0..6 {
                    assert!(
                        previous[pane] || !now[pane] || gave_up || (previous_card && !card),
                        "{h}: pane {pane} came back\n{t}"
                    );
                }
            }
            // The table keeps every row while any card below it is shown.
            if now[2..].iter().any(|&on| on) || card {
                assert_eq!(visible_names(&buf), 17, "{h}: the table shrank first\n{t}");
            }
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
            [true; 6]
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
                    let card_rows =
                        blocks::PlanPane::of(&accounts, inner, NOW, theme).height(false);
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
                state.panel == Panel::None
                    && !state.help
                    && !state.settings.open
                    && !state.searching,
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

    /// Its sizes are set for the Claude and Codex content.
    #[test]
    fn helpers_and_coverage_stack_next_to_events_when_there_is_room() {
        let s = claude_and_codex();
        // Enough height: one column, HELPERS over COVERAGE, beside a wider
        // EVENTS card.
        let buf = render_layout(&s, LayoutSettings::default(), &HC, 200, 50);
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
            &[KeyCode::Char('h')],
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
        let buf = render_layout(&s, unstacked, &HC, 240, 70);
        let x = |needle| find(&buf, needle).unwrap().0;
        let (events_w, helpers_w) = (x("HELPERS") - x("EVENTS"), x("COVERAGE") - x("HELPERS"));
        assert!(events_w > helpers_w + 20, "{}", text(&buf));
        // Without EVENTS, HELPERS sits over COVERAGE across the whole row.
        let keys = [KeyCode::Char('e'), KeyCode::Char('h'), KeyCode::Char('c')];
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
        let buf = render_layout(&s, LayoutSettings::default(), &HC, 200, 40);
        let t = text(&buf);
        assert!(t.contains("HELPERS") && !t.contains("COVERAGE ·"), "{t}");
        assert_eq!(
            find(&buf, "EVENTS").unwrap().1,
            find(&buf, "HELPERS").unwrap().1
        );
        // Three columns keep the stack.
        let buf = render_layout(&s, LayoutSettings::default(), &HC, 240, 50);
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
            (149, unstacked.clone(), false, false),
            (150, unstacked.clone(), true, false),
            (239, unstacked.clone(), true, false),
            (240, unstacked.clone(), true, true),
            // Stacking needs two columns.
            (149, LayoutSettings::default(), false, false),
            (150, LayoutSettings::default(), true, false),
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
            let buf = render_layout(&s, layout, &HC, w, 70);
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
        assert!(!t.contains("p e h c"), "{t}");
    }

    #[test]
    fn pane_toggles_show_and_hide_each_pane_and_gaps_stay_marked() {
        let mut s = demo();
        let mut state = UiState::new();
        let render_text = |state: &mut UiState, s: &Snapshot| text(&render(s, state, 200, 52));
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
        assert!(t.contains("COVERAGE · 2 gaps"), "{t}");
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
        // Only the table is left, and it keeps its place under the bar.
        let all = lines(&render(&s, &mut state, 200, 50));
        assert!(all[3].contains("STATE"), "{}", all.join("\n"));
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
            t.contains("COVERAGE ─")
                && !t.contains("COVERAGE ·")
                && t.contains("Synthetic data")
                && t.contains("✓ coverage"),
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
        // At 100x24 EVENTS is on but has no room.
        let t = text(&render(&s, &mut state, 100, 24));
        assert!(!t.contains("EVENTS"), "{t}");
        key(&mut state, &s, KeyCode::Char('e'));
        let t = text(&render(&s, &mut state, 100, 24));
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
            &mut UiState::new(),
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
        let fresh = render(&s, &mut UiState::new(), 120, 30);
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
            let t = text(&render(&first, &mut UiState::new(), w, h));
            assert!(t.contains("collecting") && !t.contains('╭'), "{t}");
            let buf = render(&empty, &mut UiState::new(), w, h);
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
            let mut state = UiState::new();
            state.filter = "zz".into();
            let t = text(&render(&demo(), &mut state, w, h));
            assert!(t.contains("No sessions match \"zz\""), "{t}");
        }
        let t = text(&render(&empty, &mut UiState::new(), 36, 10));
        assert!(t.contains("No sessions found.") && !t.contains('╭'), "{t}");
        let mut state = UiState::new();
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
            assert_eq!(visible_names(&buf), 17, "{palette:?}");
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
    }

    // ---- semantic invariants ----

    fn resources_text(s: &Snapshot, state: &mut UiState, w: u16, h: u16) -> String {
        let t = text(&render(s, state, w, h));
        t.split_once("RESOURCES")
            .unwrap_or_else(|| panic!("{t}"))
            .1
            .to_owned()
    }

    #[test]
    fn resources_rank_each_process_once_and_keep_the_dashboard_selection() {
        let mut s = demo();
        s.helpers[0].cpu_percent = Some(125.0);
        let mut state = UiState::new();
        select(&mut state, &s, "Garden planner");
        state.filter = "garden".into();
        let original = text(&render(&s, &mut state, 120, 44));
        key(&mut state, &s, KeyCode::Char('R'));
        let panel = resources_text(&s, &mut state, 120, 44);
        assert!(
            panel.contains("10 hosts") && panel.contains("5 helpers"),
            "{panel}"
        );
        assert_eq!(panel.matches("7700").count(), 1, "{panel}");
        assert!(
            panel
                .lines()
                .any(|l| l.contains("7700") && l.contains("3 threads") && l.contains("340M")),
            "{panel}"
        );
        let at = |t: &str, pid: &str| {
            t.find(pid)
                .unwrap_or_else(|| panic!("missing {pid} in {t}"))
        };
        assert!(at(&panel, "7802") < at(&panel, "41230"), "{panel}");
        assert!(
            panel
                .lines()
                .any(|l| l.contains("7802") && l.contains("helper") && l.contains("125%")),
            "{panel}"
        );
        assert!(
            panel
                .lines()
                .any(|l| l.contains("41230") && l.contains("23.4%") && l.contains("40.0%")),
            "{panel}"
        );
        key(&mut state, &s, KeyCode::Tab);
        let mem = resources_text(&s, &mut state, 120, 44);
        assert!(at(&mem, "41230") < at(&mem, "7802"), "{mem}");
        assert_eq!(
            key(&mut state, &s, KeyCode::Char('x')),
            InputResult::Ignored
        );
        key(&mut state, &s, KeyCode::Char('R'));
        assert_eq!(text(&render(&s, &mut state, 120, 44)), original);
    }

    /// A host says what the agents it has now do together, and is idle only
    /// where each of them is. What the long idle ones hold is added up.
    #[test]
    fn resources_say_what_each_hosts_agents_do() {
        const HOUR: u64 = 3_600_000;
        let mut s = demo();
        let panel = |s: &Snapshot| {
            let mut state = UiState::new();
            key(&mut state, s, KeyCode::Char('R'));
            resources_text(s, &mut state, 140, 44)
        };
        let shows = |s: &Snapshot, hosts: &[(&str, &str)], idle: &str| {
            let panel = panel(s);
            for (pid, said) in hosts {
                let line = panel.lines().find(|line| line.contains(pid));
                let (_, rest) = line.unwrap().split_once(pid).unwrap();
                let words: Vec<_> = rest.split_whitespace().take(3).collect();
                assert_eq!(words.join(" "), *said, "{panel}");
            }
            let sum = format!("· agents idle over 1h: {idle}");
            assert!(panel.contains(&sum), "{panel}");
        };
        let hosts = [
            ("3812 ", "○ idle 12h"),
            // It works itself, and so do two of its subagents.
            ("41230 ", "⠹ working 26m"),
            ("5120 ", "‖ suspended Claude"),
            // Three threads: an unknown, an idle and a busy one.
            ("7700 ", "❯ shell 3m"),
            ("7802 ", "Codex helper ·"),
        ];
        shows(&s, &hosts, "1 host, 380M");

        let threads = |s: &mut Snapshot, states: [(Activity, Option<u64>); 3]| {
            let hosted = s.agents.iter_mut().filter(|a| a.owner.pid == 7700);
            for (agent, (activity, ago)) in hosted.zip(states) {
                agent.activity = activity;
                agent.activity_since_ms = ago.map(|ago| NOW - ago);
                agent.started_at_ms = Some(NOW - 24 * HOUR);
            }
        };
        let idle = |ago: Option<u64>| (Activity::Idle, ago);
        let long = idle(Some(5 * HOUR));
        // One that waits for you shows, whatever the others do.
        let waits = (Activity::Waiting, Some(60_000));
        threads(&mut s, [long, waits, (Activity::Working, Some(HOUR))]);
        shows(&s, &[("7700 ", "◆ waiting 1m")], "1 host, 380M");
        threads(&mut s, [long, idle(Some(HOUR)), idle(Some(9 * HOUR))]);
        shows(&s, &[("7700 ", "○ idle 1h")], "2 hosts, 720M");
        threads(&mut s, [long, idle(Some(HOUR - 1)), long]);
        shows(&s, &[("7700 ", "○ idle 59m")], "1 host, 380M");
        // Any of them can have gone idle just now.
        threads(&mut s, [long, idle(None), long]);
        shows(&s, &[("7700 ", "○ idle Codex")], "1 host, 380M");
        // It was resumed here a minute ago, long after its last turn.
        threads(&mut s, [long; 3]);
        s.agents.iter_mut().for_each(|agent| {
            if agent.owner.pid == 7700 {
                agent.started_at_ms = Some(NOW - 60_000);
            }
        });
        shows(&s, &[("7700 ", "○ idle 1m")], "1 host, 380M");
        threads(&mut s, [(Activity::Waiting, Some(2_400 * HOUR)); 3]);
        s.agents
            .iter_mut()
            .for_each(|agent| agent.started_at_ms = None);
        shows(&s, &[("7700 ", "◆ waiting 100d")], "1 host, 380M");
    }

    #[test]
    fn resources_keep_totals_in_snapshot_order_for_both_sorts() {
        let mut s = demo();
        for (i, host) in s.resources.iter_mut().enumerate() {
            host.cpu_percent = Some([3.1, 3.1, 1.55].get(i).copied().unwrap_or(0.0));
            host.rss_bytes = (i as u64 + 1) << 20;
        }
        for helper in &mut s.helpers {
            helper.cpu_percent = Some(0.0);
            helper.rss_bytes = 0;
        }
        // Adding these rates in reverse order would round 7.75 down to 7.7.
        assert!(format_once(&s).contains("cpu 7.8% · mem 55M"));
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('R'));
        for heading in ["CPU↓", "MEM↓", "CPU↓"] {
            let panel = resources_text(&s, &mut state, 120, 44);
            assert!(
                panel.contains(heading) && panel.contains("CPU 7.8% · MEM 55M"),
                "{panel}"
            );
            key(&mut state, &s, KeyCode::Tab);
        }
    }

    #[test]
    fn resources_show_the_share_next_to_the_ranked_metric() {
        let s = demo();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('R'));
        for (sort, value, share) in [("CPU↓", "23.4%", "61%"), ("MEM↓", "412M", "13%")] {
            let panel = resources_text(&s, &mut state, 40, 12);
            let tokens = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
            let header = panel.lines().find(|line| line.contains(sort)).unwrap();
            let process = panel.lines().find(|line| line.contains("41230")).unwrap();
            assert!(
                tokens(header).contains(&format!("{sort} SHARE")),
                "{header}"
            );
            assert!(
                tokens(process).contains(&format!("{value} {share}")),
                "{process}"
            );
            key(&mut state, &s, KeyCode::Tab);
        }
    }

    #[test]
    fn resources_leave_space_inside_the_frame_as_it_appears() {
        let s = demo();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('R'));
        for width in [24, 25, 26, 39, 40, 41] {
            let panel = resources_text(&s, &mut state, width, 9);
            let rows = panel.lines().filter(|l| l.trim().starts_with('│'));
            assert_eq!(rows.clone().count(), 5);
            for row in rows {
                let row = row.trim();
                assert!(
                    row.starts_with("│ ") && row.ends_with(" │"),
                    "{width}: {row}"
                );
            }
        }
    }

    #[test]
    fn resources_keep_columns_as_the_table_widens() {
        let mut wide = demo();
        wide.helpers[0].owner.pid = 111_112;
        for s in [&demo(), &wide] {
            let mut state = UiState::new();
            key(&mut state, s, KeyCode::Char('R'));
            let names = [
                "MEM",
                "PID",
                "SHARE",
                "PEAK CPU",
                "RECENT CPU",
                "PROVIDER",
                "PROCESS",
                "AGENTS",
                "CPU SHARE",
            ];
            let mut visible = HashSet::new();
            let mut last_mem = 0;
            for width in 20..=120 {
                let panel = resources_text(s, &mut state, width, 12);
                let heading = panel.lines().find(|line| line.contains("CPU↓")).unwrap();
                let mem = tw(heading.split_once("MEM").unwrap().0);
                assert!(mem >= last_mem, "MEM moved left at {width}: {heading}");
                last_mem = mem;
                for name in names {
                    if heading.contains(name) {
                        visible.insert(name);
                    } else {
                        assert!(
                            !visible.contains(&name),
                            "lost {name} at {width}: {heading}"
                        );
                    }
                }
            }
            assert_eq!(visible.len(), names.len());
        }
    }

    #[test]
    fn resources_beside_agents_tell_long_names_apart_at_every_width() {
        let mut s = demo();
        let names = ["migration-rollout-EU", "migration-rollout-US"];
        for (pid, name) in [41230, 3812].into_iter().zip(names) {
            let session = s.agents.iter_mut().find(|agent| agent.owner.pid == pid);
            session.unwrap().name = name.into();
        }
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('R'));
        let shows = |width| {
            let panel = resources_text(&s, &mut state, width, 24);
            let agents = panel.contains(" AGENTS ");
            assert!(
                !agents || names.iter().all(|name| panel.contains(name)),
                "{panel}"
            );
            agents
        };
        assert_eq!((80..=140).map(shows).last(), Some(true));
    }

    #[test]
    fn resources_keep_counts_and_totals_across_the_border_transition() {
        let s = demo();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('R'));
        for height in [5, 6, 7] {
            let counts = resources_text(&s, &mut state, 48, height);
            assert!(
                counts.contains("10 hosts") && counts.contains("5 helpers"),
                "{counts}"
            );
            let totals = resources_text(&s, &mut state, 60, height);
            assert!(
                totals.contains("CPU 38.6%") && totals.contains("MEM 3.1G"),
                "{totals}"
            );
        }
        let wide = text(&render(&s, &mut state, 180, 44));
        assert!(wide.lines().next().unwrap().contains("mem 2.5G"), "{wide}");
        assert!(
            wide.lines()
                .any(|line| line.contains("10 hosts + 5 helpers") && line.contains("MEM 3.1G")),
            "{wide}"
        );
    }

    #[test]
    fn resources_keep_totals_beside_a_three_digit_page() {
        let s = overflow_at(NOW, 95);
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('R'));
        key(&mut state, &s, KeyCode::End);
        for width in 65..=70 {
            let panel = resources_text(&s, &mut state, width, 5);
            let title = panel.lines().next().unwrap();
            assert!(
                title.contains("CPU ") && title.contains("MEM ") && title.contains("100/100"),
                "{title}"
            );
        }
    }

    #[test]
    fn resources_keep_columns_when_a_taller_window_adds_a_border() {
        let mut s = demo();
        s.resources[0].cpu_percent = Some(125.0);
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('R'));
        key(&mut state, &s, KeyCode::Tab);
        for width in [24, 29, 34, 39, 40, 41, 46, 60, 75, 80, 90] {
            let mut header = |height| {
                resources_text(&s, &mut state, width, height)
                    .lines()
                    .find(|line| line.contains("MEM↓"))
                    .unwrap()
                    .trim_matches([' ', '│'])
                    .to_owned()
            };
            assert_eq!(header(6), header(7), "{width} columns");
        }
    }

    #[test]
    fn resources_distinguish_a_trace_from_zero_in_totals_shares_and_peaks() {
        let s = export::with_small_resources(demo());
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('R'));
        let cpu = resources_text(&s, &mut state, 120, 44);
        assert!(cpu.contains("CPU <0.1% · MEM <1K"), "{cpu}");
        let host = cpu.lines().find(|line| line.contains("41230")).unwrap();
        assert_eq!(host.matches("<0.1%").count(), 2, "{host}");
        assert!(host.contains("100%") && host.contains("<1K"), "{host}");
        let idle = cpu.lines().find(|line| line.contains("3812")).unwrap();
        assert!(idle.contains("0.0%") && idle.contains("0M"), "{idle}");
        let compact = resources_text(&s, &mut state, 20, 5);
        assert!(
            compact.contains("<0.1%") && compact.contains("<1K"),
            "{compact}"
        );
        key(&mut state, &s, KeyCode::Tab);
        let mem = resources_text(&s, &mut state, 120, 44);
        assert!(
            mem.lines().any(|line| line.contains("41230")
                && line.contains("<1K")
                && line.contains("100%")),
            "{mem}"
        );
        let report = format_once(&s);
        assert!(
            report.contains("<0.1%") && report.contains("<1K"),
            "{report}"
        );
    }

    #[test]
    fn resources_keep_missing_cpu_distinct_from_zero_after_refresh() {
        let mut s = demo();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('R'));
        let before = resources_text(&s, &mut state, 120, 46);
        assert!(before.find("41230").unwrap() < before.find("3812").unwrap());
        assert!(
            before.contains("CPU SHARE") && before.contains("CPU 38.6%"),
            "{before}"
        );
        assert!(
            before
                .lines()
                .any(|l| l.contains("41230") && l.contains("61%")),
            "{before}"
        );
        s.resources[0].cpu_percent = None;
        s.resources[0].cpu_history.clear();
        state.reconcile(&s, NOW);
        let after = resources_text(&s, &mut state, 120, 46);
        assert!(after.contains("CPU —"), "{after}");
        let columns = before
            .lines()
            .find(|line| line.contains("CPU SHARE"))
            .unwrap();
        assert!(after.lines().any(|line| line == columns), "{after}");
        let first = resources_text(&export::without_cpu_rates(demo()), &mut state, 120, 46);
        assert!(first.lines().any(|line| line == columns), "{first}");
        assert!(
            after.find("41230").unwrap() > after.find("3812").unwrap(),
            "{after}"
        );
        assert!(
            after
                .lines()
                .any(|l| l.contains("41230") && l.contains('—') && !l.contains("0.0%")),
            "{after}"
        );
        assert!(
            after
                .lines()
                .any(|l| l.contains("3812") && l.contains("0.0%") && l.contains('—')),
            "{after}"
        );
        s.agents.clear();
        s.resources.clear();
        s.helpers.clear();
        state.reconcile(&s, NOW);
        let empty = resources_text(&s, &mut state, 60, 16);
        assert!(empty.contains("No processes"), "{empty}");
    }

    #[test]
    fn resources_share_counts_helpers_and_peak_uses_only_recent_known_rates() {
        let mut s = demo();
        s.resources[0].cpu_history.insert(0, 900.0);
        for r in &mut s.resources {
            r.cpu_percent = Some(0.0);
        }
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('R'));
        let idle = resources_text(&s, &mut state, 120, 44);
        assert!(
            idle.contains("CPU 0.0%")
                && idle.contains("CPU SHARE")
                && idle
                    .lines()
                    .any(|l| l.contains("41230") && l.contains('—') && !l.contains(" 0%")),
            "{idle}"
        );
        assert!(!idle.contains("900%") && idle.contains("40.0%"), "{idle}");

        s.resources[0].cpu_percent = Some(0.2);
        s.helpers[0].cpu_percent = Some(125.0);
        let busy = resources_text(&s, &mut state, 120, 44);
        assert!(busy.contains("CPU 125%"), "{busy}");
        assert!(
            busy.lines()
                .any(|l| l.contains("7802") && l.contains(">99%")),
            "{busy}"
        );
        assert!(
            busy.lines()
                .any(|l| l.contains("41230") && l.contains("<1%")),
            "{busy}"
        );
        key(&mut state, &s, KeyCode::Tab);
        let mem = resources_text(&s, &mut state, 120, 44);
        assert!(mem.contains("MEM SHARE"), "{mem}");
        assert!(
            mem.lines()
                .any(|l| l.contains("41230") && l.contains("13%")),
            "{mem}"
        );
    }

    #[test]
    fn resources_keep_headings_visible_and_sort_from_the_top() {
        let s = demo();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('R'));
        let panel = resources_text(&s, &mut state, 60, 9);
        assert!(
            panel.contains("CPU") && panel.contains("MEM") && panel.contains("41230"),
            "{panel}"
        );
        key(&mut state, &s, KeyCode::End);
        let bottom = resources_text(&s, &mut state, 60, 9);
        assert!(
            bottom.contains("CPU") && bottom.contains("MEM") && !bottom.contains("41230"),
            "{bottom}"
        );
        key(&mut state, &s, KeyCode::Tab);
        let top = resources_text(&s, &mut state, 60, 9);
        assert!(top.contains("41230") && top.contains("412M"), "{top}");
        key(&mut state, &s, KeyCode::Esc);
        assert_eq!(state.panel, Panel::None);
    }

    #[test]
    fn resources_page_over_processes_without_counting_the_header() {
        let s = demo();
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('R'));
        let page = |state: &mut UiState, range: &str| {
            let view = resources_text(&s, state, 40, 9);
            assert!(view.contains(range) && view.contains("PROCESS"), "{view}");
            view
        };
        let first = page(&mut state, "1–4 of 15");
        key(&mut state, &s, KeyCode::PageDown);
        let second = page(&mut state, "4–7 of 15");
        assert!(first.contains("5520") && second.contains("5520"));
        key(&mut state, &s, KeyCode::PageUp);
        assert_eq!(page(&mut state, "1–4 of 15"), first);
        key(&mut state, &s, KeyCode::End);
        key(&mut state, &s, KeyCode::Tab);
        let by_mem = page(&mut state, "1–4 of 15");
        assert!(by_mem.contains("MEM↓"), "{by_mem}");
        key(&mut state, &s, KeyCode::End);
        let last = resources_text(&s, &mut state, 20, 5);
        assert!(last.contains("Tab") && last.contains("15/15"), "{last}");
    }

    #[test]
    fn shared_host_numbers_appear_once_and_totals_sum_owners() {
        let s = demo();
        let t = text(&render(&s, &mut UiState::new(), 200, 50));
        assert_eq!(t.matches("340M").count(), 1, "host memory once\n{t}");
        assert_eq!(
            t.matches("↳ 7700").count(),
            3,
            "hosted threads point at their host\n{t}"
        );
        assert!(t.contains("host · 3 threads"), "{t}");
        assert_eq!(
            t.matches("412M").count(),
            1,
            "in-process children repeat nothing\n{t}"
        );
        // An agy acp server's session and its subagent share its process.
        assert_eq!(t.matches("270M").count(), 1, "server memory once\n{t}");
        assert!(t.contains("cpu 38.6%") && t.contains("mem 2.5G"), "{t}");
        let cpu: f32 = s.resources.iter().filter_map(|r| r.cpu_percent).sum();
        assert!((cpu - 38.6).abs() < 0.05);
    }

    #[test]
    fn an_unknown_cpu_rate_is_shown_as_unknown_never_as_zero() {
        let s = export::without_cpu_rates(demo());
        let once = format_once(&s);
        assert!(once.contains("cpu — · mem"), "{once}");
        assert!(!once.contains("cpu 0.0%"), "{once}");
        let mut state = UiState::new();
        let frame = text(&render(&s, &mut state, 160, 40));
        assert!(frame.contains("cpu —"), "{frame}");
        assert!(!frame.contains(" 0.0"), "{frame}");
        // One process without a rate leaves the total unknown.
        let mut one = demo();
        one.resources[0].cpu_percent = None;
        let frame = text(&render(&one, &mut UiState::new(), 160, 40));
        assert!(frame.contains("cpu —"), "{frame}");
    }

    #[test]
    fn separate_child_process_resources_are_visible_once() {
        let mut s = demo();
        let child = s
            .agents
            .iter()
            .position(|a| a.provider == Provider::Codex && a.parent_id.is_some())
            .unwrap();
        let owner = ProcessKey {
            pid: 9999,
            started: 1234,
        };
        s.agents[child].owner = owner;
        s.resources.push(ResourceUsage {
            owner,
            cpu_percent: Some(12.0),
            rss_bytes: 181 * 1024 * 1024,
            cpu_history: vec![12.0],
        });
        assert!(matches!(
            View::build(&s, "", NOW).owned(child),
            Owned::Own(Some(_))
        ));
        let t = text(&render(&s, &mut UiState::new(), 200, 50));
        assert_eq!(t.matches("181M").count(), 1, "{t}");
        assert!(!t.contains("↳ 9999"), "{t}");
        assert!(format_once(&s).contains("181M"));

        let mut sibling = s.agents[child].clone();
        sibling.id = "other-child-on-9999".into();
        sibling.name = "Other child".into();
        s.agents.push(sibling);
        assert!(matches!(View::build(&s, "", NOW).owned(child), Owned::Hosted(p) if p == owner));
        let t = text(&render(&s, &mut UiState::new(), 200, 50));
        assert_eq!(t.matches("181M").count(), 1, "{t}");
        assert_eq!(t.matches("↳ 9999").count(), 2, "{t}");
        // Its own host line, under the group's first host.
        assert!(
            t.contains("host · 2 threads") && t.contains("181M    9999"),
            "{t}"
        );
        assert_eq!(format_once(&s).matches("181M").count(), 1);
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
            let mut state = UiState::new();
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
            let mut state = UiState::new();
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
            let mut state = UiState::new();
            select(&mut state, &s, "Garden planner");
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
        let hostile = "synthetic\u{1b}]0;title\u{7}\r\n\tvalue";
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
        for control in ['\u{1b}', '\u{7}', '\r', '\t'] {
            assert!(!once.contains(control), "{control:?} in plain output");
        }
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
                    !cell.symbol().chars().any(char::is_control),
                    "control in cell at {w}x{h}"
                );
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
        let t = text(&render(&s, &mut UiState::new(), 120, 30));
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
        let t = text(&render(&deep, &mut UiState::new(), 200, 120));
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

    /// The title says who needs you, counted as in the top bar, which keeps
    /// the counts of a stale snapshot and says that they are stale.
    #[test]
    fn the_title_counts_who_waits_and_who_works() {
        const SECOND: Duration = Duration::from_secs(1);
        let mut s = demo();
        let now = s.captured_at_ms;
        assert_eq!(title_text(&s, now, SECOND), "2 waiting · 7 working · TTAM");
        assert_eq!(
            title_text(&s, now + 60_000, SECOND),
            "stale · 2 waiting · 7 working · TTAM"
        );
        for agent in &mut s.agents {
            if agent.activity == Activity::Waiting {
                agent.activity = Activity::Idle;
            }
        }
        assert_eq!(title_text(&s, now, SECOND), "7 working · TTAM");
        s.agents.clear();
        assert_eq!(title_text(&s, now, SECOND), "TTAM");
        assert_eq!(title_text(&Snapshot::empty(), now, SECOND), "TTAM");
    }

    // ---- helpers and formats ----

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
        }
        let frame = text(&render(&s, &mut UiState::new(), 200, 60));
        for cell in ["◆ waiting 12m ", " working 12m ", "❯ shell   12m "] {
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
        let mut state = UiState::new();
        select(&mut state, &s, "sdk-docs-6f");
        let dark = ctx(Palette::Dark, false);
        let earlier = s.captured_at_ms - 13 * 60_000;
        let frame = text(&render_with(&s, &mut state, &dark, 200, 60, earlier));
        for cell in ["◆ waiting 12m ", "waiting for 12m"] {
            assert!(frame.contains(cell), "{cell:?}\n{frame}");
        }
        // One that was resumed a minute ago has done nothing before that here.
        for a in &mut s.agents {
            a.started_at_ms = Some(s.captured_at_ms - 60_000);
        }
        let frame = text(&render(&s, &mut state, 200, 60));
        for cell in ["◆ waiting  1m ", "waiting for 1m"] {
            assert!(frame.contains(cell), "{cell:?}\n{frame}");
        }
        assert!(format_once(&s).contains("idle for 1m"));
        for a in &mut s.agents {
            a.activity_since_ms = None;
        }
        let frame = text(&render(&s, &mut UiState::new(), 200, 60));
        assert!(frame.contains("◆ waiting       SDK"), "{frame}");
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
        assert_eq!(surface_tag(Some("cli")), None);
        assert_eq!(surface_tag(Some("t3-code")).as_deref(), Some("T3 Code"));
        assert_eq!(surface_tag(Some("sdk-ts")).as_deref(), Some("SDK"));
        assert_eq!(surface_tag(Some("vscode")).as_deref(), Some("VS Code"));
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
        for _ in 0..4 {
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
                        Col::Agent => {
                            let tag = surface_tag(agent.surface.as_deref())
                                .filter(|_| a.depth == 0)
                                .map_or(0, |tag| 2 + tw(&tag));
                            tw(&tree_prefix(a)) + tw(&agent_name_text(agent, a.depth)) + tag
                        }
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
        let t = text(&render(&s, &mut UiState::new(), 320, 60));
        // The quiet state's glyph is the only `…`.
        for row in session_rows(&render(&s, &mut UiState::new(), 320, 60)) {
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
            let drawn = lines(&render(s, &mut UiState::new(), 280, 50));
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
        let mut state = UiState::new();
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
        // RESOURCES and PAUSES say it too, beside AGENTS.
        for open in ['R', 'W'] {
            let mut state = UiState::new();
            key(&mut state, &s, KeyCode::Char(open));
            let drawn = lines(&render(&s, &mut state, 280, 50));
            let named = drawn.iter().filter(|line| {
                line.contains("ttam-ui") && line.contains(" ~/Projects/ttam feature/wide-layout ")
            });
            assert!(named.count() > 1, "{}", drawn.join("\n"));
        }
        // Beside another worktree of the repository each has its branch.
        let other = s.agents.iter_mut().find(|a| a.name == "API documentation");
        let other = other.unwrap();
        other.project = Some("~/.t3/worktrees/ttam/t3-81b7d2e4".into());
        other.worktree_of = Some("~/Projects/ttam".into());
        other.branch = Some("fix/row-alignment".into());
        for width in [160, 200] {
            let drawn = lines(&render(&s, &mut UiState::new(), width, 50));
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
                agent.timeline = vec![ttam_core::model::Stretch {
                    activity: Activity::Waiting,
                    since_ms: NOW - 60_000,
                }];
            }
            for (open, heading, column, next) in [
                (None, "STATE  ", "PROJECT", Some("MODEL")),
                (Some('W'), "TIME↓", "PROJECT", None),
                (Some('R'), "CPU↓", "PROCESS", None),
            ] {
                let mut state = UiState::new();
                if let Some(open) = open {
                    key(&mut state, &s, KeyCode::Char(open));
                }
                let mut told = 0;
                for width in (85..=175).step_by(2) {
                    let drawn = lines(&render(&s, &mut state, width, 40));
                    let list = drawn.iter().skip_while(|line| !line.contains(heading));
                    let list: Vec<_> = list.collect();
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

    /// The column just after the first occurrence of `needle` in `line`.
    fn end_col(line: &str, needle: &str) -> usize {
        let byte = line
            .find(needle)
            .unwrap_or_else(|| panic!("no {needle} in {line}"));
        line[..byte].chars().count() + needle.chars().count()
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
        let all = lines(&render(&s, &mut UiState::new(), 200, 50));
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
        let all = lines(&render(&s, &mut UiState::new(), 130, 30));
        let host = row_of(&all, "▍CODEX · codex-work");
        let own = row_of(&all, "API documentation");
        assert!(host.contains("host 7700 · 3 threads"), "{host}");
        assert_eq!(end_col(&host, "1.2"), end_col(&own, "6.8"), "{host}\n{own}");
        let all = lines(&render(&s, &mut UiState::new(), 100, 24));
        let host = row_of(&all, "▍CODEX · codex-work");
        assert!(host.contains("host 7700 · 3 threads"), "{host}");
        assert!(!host.contains("1.2") && !host.contains("340M"), "{host}");
        // A narrow title gives up the thread count before the label.
        let mut long = s.clone();
        for agent in long.agents.iter_mut().filter(|a| a.profile == "codex-work") {
            agent.profile = "codex-work-with-a-rather-long-profile-label-here-too".into();
        }
        let all = lines(&render(&long, &mut UiState::new(), 130, 60));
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
        let all = lines(&render(&wide, &mut UiState::new(), 235, 50));
        let first = row_of(&all, "▍CODEX · codex-work");
        let second = row_of(&all, "host · 2 threads");
        assert!(first.contains("host · 3 threads"), "{first}");
        assert_eq!(end_col(&first, "7700"), end_col(&second, "7900"));
        assert_eq!(end_col(&first, "340M"), end_col(&second, "280M"));
        let t = text(&render(&wide, &mut UiState::new(), 235, 50));
        assert_eq!(t.matches("280M").count(), 1, "{t}");
        assert_eq!(t.matches("↳ 7900").count(), 2, "{t}");
        // Without the CPU, MEM and PID columns the label ends at the last
        // column and carries the PID, and a host's own line is never blank.
        for (w, h) in [(80, 24), (100, 30), (100, 40), (110, 40)] {
            let buf = render(&wide, &mut UiState::new(), w, h);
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
        let mut state = UiState::new();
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
            let buf = render_layout(&s, layout, &[], 235, 50);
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
        let buf = render(&s, &mut UiState::new(), 320, 60);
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
            let buf = render_layout(&s, layout, &[KeyCode::Char('h')], 200, 50);
            let all = lines(&buf);
            let header = header(&buf);
            let top = all.iter().position(|l| l.contains("╭ PLAN")).unwrap();
            let end = top + all[top..].iter().position(|l| l.contains('╰')).unwrap();
            plans.push(all[top..=end].to_vec());
            let bar = &all[0];
            let events = all
                .iter()
                .find(|l| l.contains("scan fixtures started"))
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
        let mut state = UiState::new();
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
        assert!(t.contains("›○ idle          Garden planner"), "{t}");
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
        assert_eq!(s.events.len(), 22);
        assert_eq!(s.host, "demo-host");
        // Scenario exports are frozen: the same input renders the same frame.
        let a = export::render(&Scenario::new("x", demo(), 80, 24));
        let b = export::render(&Scenario::new("x", demo(), 80, 24).clone());
        assert_eq!(export::text(&a), export::text(&b));
        let _ = Step::Frame(1, 1);
    }

    // ---- kill: the x dialog ----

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

    fn shown_since(state: &UiState) -> Instant {
        state
            .visible
            .confirmation
            .as_ref()
            .and_then(|frame| frame.since)
            .expect("dialog on screen")
    }

    /// Show the open dialog in a frame, then press y once the dwell passed.
    fn confirm_kill(state: &mut UiState, s: &Snapshot) -> InputResult {
        render(s, state, 80, 24);
        let at = shown_since(state) + crate::confirm::DWELL;
        send_at(state, s, press(KeyCode::Char('y')), at)
    }

    #[test]
    fn x_opens_the_dialog_and_only_y_confirms() {
        let s = demo();
        let cancels = [
            press(KeyCode::Char('n')),
            press(KeyCode::Esc),
            press(KeyCode::Char('q')),
            press(KeyCode::Char('x')),
            press(KeyCode::Down),
            press(KeyCode::Enter),
            press(KeyCode::Char('/')),
            press(KeyCode::Char('Y')),
            event(KeyCode::Char('y'), KeyModifiers::SHIFT, KeyEventKind::Press),
            event(
                KeyCode::Char('y'),
                KeyModifiers::CONTROL,
                KeyEventKind::Press,
            ),
            event(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
                KeyEventKind::Press,
            ),
            event(KeyCode::Down, KeyModifiers::NONE, KeyEventKind::Repeat),
        ];
        for cancel in cancels {
            let mut state = kill_state(&s, "Garden planner");
            let selected = state.selected_id.clone();
            assert_eq!(
                key(&mut state, &s, KeyCode::Char('x')),
                InputResult::Changed
            );
            let dialog = state.kill.as_ref().expect("dialog opens");
            assert_eq!(dialog.target.name, "Garden planner");
            assert_eq!(dialog.stop, Stop::Graceful);
            // A release or a repeat of a non-navigation key leaves it open.
            for ignored in [
                event(
                    KeyCode::Char('x'),
                    KeyModifiers::NONE,
                    KeyEventKind::Release,
                ),
                event(KeyCode::Char('y'), KeyModifiers::NONE, KeyEventKind::Repeat),
            ] {
                assert_eq!(send(&mut state, &s, ignored), InputResult::Ignored);
                assert!(state.kill.is_some());
            }
            // The key closes the dialog and does nothing else: no quit, no
            // movement, no search, no panel, no kill.
            assert_eq!(
                send(&mut state, &s, cancel),
                InputResult::Changed,
                "{cancel:?}"
            );
            assert!(
                state.kill.is_none() && state.kill_request.is_none(),
                "{cancel:?}"
            );
            assert_eq!(state.selected_id, selected, "{cancel:?}");
            assert!(!state.searching && state.panel == Panel::None && !state.help);
            assert_eq!(state.message.as_ref().unwrap().0, "kill cancelled");
        }
        let mut state = kill_state(&s, "Garden planner");
        key(&mut state, &s, KeyCode::Char('x'));
        assert_eq!(confirm_kill(&mut state, &s), InputResult::Changed);
        assert!(state.kill.is_none());
        let request = state.kill_request.take().expect("confirmed");
        assert_eq!(request.target.process.pid, 9001);
        assert_eq!(request.stop, Stop::Graceful);
        assert!(
            state
                .message
                .as_ref()
                .unwrap()
                .0
                .contains("ending pid 9001")
        );
    }

    #[test]
    fn y_confirms_only_after_the_dialog_was_on_screen_for_a_moment() {
        let s = demo();
        let y = press(KeyCode::Char('y'));
        // x and y together, as from a paste: no frame showed the dialog.
        let mut state = kill_state(&s, "Garden planner");
        key(&mut state, &s, KeyCode::Char('x'));
        send_at(&mut state, &s, y, Instant::now() + Duration::from_secs(5));
        assert!(state.kill.is_none() && state.kill_request.is_none());
        assert!(state.message.as_ref().unwrap().0.contains("not on screen"));
        // Shown, but y came within the dwell.
        let mut state = kill_state(&s, "Garden planner");
        key(&mut state, &s, KeyCode::Char('x'));
        render(&s, &mut state, 80, 24);
        let ready = shown_since(&state) + crate::confirm::DWELL;
        send_at(&mut state, &s, y, ready - Duration::from_millis(1));
        assert!(state.kill.is_none() && state.kill_request.is_none());
        assert!(state.message.as_ref().unwrap().0.contains("too soon"));
        // The dwell counts from the first frame, not from later ones.
        let mut state = kill_state(&s, "Garden planner");
        key(&mut state, &s, KeyCode::Char('x'));
        render(&s, &mut state, 80, 24);
        let ready = shown_since(&state) + crate::confirm::DWELL;
        render_with(
            &s,
            &mut state,
            &ctx(Palette::Dark, false),
            80,
            24,
            NOW + 200,
        );
        send_at(&mut state, &s, y, ready);
        assert!(state.kill_request.is_some());
        // A window that shrank below the dialog: the footer says so and y
        // cancels.
        let mut state = kill_state(&s, "Garden planner");
        key(&mut state, &s, KeyCode::Char('x'));
        render(&s, &mut state, 80, 24);
        let frame = lines(&render(&s, &mut state, 30, 6));
        assert!(state.visible.confirmation.is_none());
        assert!(!frame.iter().any(|line| line.contains("KILL")), "{frame:?}");
        assert!(frame.last().unwrap().contains("window too"), "{frame:?}");
        send_at(&mut state, &s, y, Instant::now() + Duration::from_secs(5));
        assert!(state.kill.is_none() && state.kill_request.is_none());
    }

    #[test]
    fn a_resize_invalidates_confirmation_even_before_the_next_frame() {
        use ratatui::backend::TestBackend;
        let s = demo();
        let keys = KeyContext {
            view: &export::context(Palette::Dark, LiveUsage::default()),
            refresh: None,
            at_ms: NOW,
        };
        let ctx = ctx(Palette::Dark, false);
        for stop in ['x', 'X'] {
            for resize in [None, Some((30, 6)), Some((80, 24))] {
                for ms in [299, 300] {
                    let mut state = kill_state(&s, "Garden planner");
                    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
                    key(&mut state, &s, KeyCode::Char(stop));
                    draw_whole(&mut terminal, &s, &mut state, &ctx, NOW).unwrap();
                    let read = shown_since(&state) + Duration::from_millis(ms);
                    match resize {
                        Some((80, 24)) => {
                            // Only the restored size came through.
                            let signal = (Event::Resize(80, 24), read);
                            state.terminal_event(&terminal, signal, &s, &keys).unwrap();
                        }
                        Some((w, h)) => terminal.backend_mut().resize(w, h),
                        None => {}
                    }
                    // The read outlived a frame. The channel can deliver y
                    // before any resize event, and well after it was read.
                    let (ask, _asks) = mpsc::channel();
                    let (send, events) = mpsc::channel();
                    let mut input = Input {
                        ask,
                        events,
                        asked: false,
                    };
                    assert!(input.next(Duration::ZERO).unwrap().is_none());
                    send.send(Ok((Event::Key(press(KeyCode::Char('y'))), read)))
                        .unwrap();
                    let event = input.next(Duration::ZERO).unwrap().unwrap();
                    assert_eq!(event.1, read);
                    state.terminal_event(&terminal, event, &s, &keys).unwrap();
                    assert!(state.kill.is_none());
                    assert_eq!(state.kill_request.is_some(), resize.is_none() && ms == 300);
                }
            }
        }
    }

    #[test]
    fn a_shrink_and_restore_between_draws_repaints_the_confirmation() {
        use ratatui::backend::TestBackend;
        let s = demo();
        let ctx = ctx(Palette::Dark, false);
        for stop in ['x', 'X'] {
            let mut state = kill_state(&s, "Garden planner");
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            key(&mut state, &s, KeyCode::Char(stop));
            draw_whole(&mut terminal, &s, &mut state, &ctx, NOW).unwrap();
            let original = text(terminal.backend().buffer());
            assert!(original.contains("Garden planner") && original.contains("9001"));

            terminal.backend_mut().resize(19, 4);
            terminal.backend_mut().resize(80, 24);
            state.resized();
            draw_whole(&mut terminal, &s, &mut state, &ctx, NOW).unwrap();
            assert_eq!(text(terminal.backend().buffer()), original);
            let ready = shown_since(&state) + crate::confirm::DWELL;
            send_at(&mut state, &s, press(KeyCode::Char('y')), ready);
            assert!(state.kill_request.is_some());
        }
    }

    #[test]
    fn a_new_dialog_gets_its_full_dwell_after_the_terminal_write() {
        use ratatui::backend::TestBackend;
        let s = demo();
        let ctx = ctx(Palette::Dark, false);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        for delay in [None, Some(0), Some(299), Some(300)] {
            let mut state = kill_state(&s, "Garden planner");
            key(&mut state, &s, KeyCode::Char('x'));
            draw_whole(&mut terminal, &s, &mut state, &ctx, NOW).unwrap();
            let earlier = shown_since(&state) + Duration::from_secs(3);

            // A second frame, still large enough, without a resize event.
            let area = Rect::new(0, 0, 90, 25);
            let mut buf = Buffer::empty(area);
            draw(&mut buf, area, &s, &mut state, &ctx, NOW + 60_000);
            let flushed = earlier + Duration::from_secs(1);
            state.presented(flushed);
            let read = delay.map_or(earlier, |ms| flushed + Duration::from_millis(ms));
            send_at(&mut state, &s, press(KeyCode::Char('y')), read);
            assert_eq!(
                state.kill_request.is_some(),
                delay == Some(300),
                "{delay:?}"
            );
        }
    }

    #[test]
    fn shift_x_forces_and_windows_always_forces() {
        let s = demo();
        let mut state = kill_state(&s, "ttam-ui");
        key(&mut state, &s, KeyCode::Char('X'));
        let dialog = state.kill.as_ref().unwrap();
        assert_eq!(dialog.stop, Stop::Forced);
        assert_eq!(dialog.target.ends_with.subagents.len(), 3);
        assert_eq!(dialog.target.ends_with.total(), 3);
        let mut state = kill_state(&s, "ttam-ui");
        state.graceful = false;
        key(&mut state, &s, KeyCode::Char('x'));
        assert_eq!(state.kill.as_ref().unwrap().stop, Stop::Forced);
        let frame = text(&render(&s, &mut state, 80, 24));
        assert!(frame.contains("Windows has only forced"), "{frame}");
    }

    #[test]
    fn rows_that_cannot_be_killed_show_why_instead_of_a_dialog() {
        let s = demo();
        for (name, why) in [
            ("Audit renderer parity", "subagent"),
            ("Map endpoints", "child thread"),
            ("API documentation", "Codex app server"),
            ("Debug Bluetooth pairing", "hosts 3 sessions"),
        ] {
            let mut state = kill_state(&s, name);
            key(&mut state, &s, KeyCode::Char('x'));
            assert!(state.kill.is_none(), "{name}");
            let message = &state.message.as_ref().unwrap().0;
            assert!(
                message.starts_with("cannot kill") && message.contains(why),
                "{name}: {message}"
            );
        }
        let cursor = ttam_core::demo::with_providers_at(NOW);
        let mut state = kill_state(&cursor, "Tidy the billing exports");
        key(&mut state, &cursor, KeyCode::Char('x'));
        assert!(state.kill.is_none());
        assert_eq!(
            state.message.as_ref().unwrap().0,
            "cannot kill: a Cursor CLI may hold other chats"
        );
        // No selection: no dialog.
        let mut state = UiState::new();
        key(&mut state, &s, KeyCode::Char('x'));
        assert!(state.kill.is_none());
        assert!(state.message.as_ref().unwrap().0.contains("select"));
        // This monitor's ancestors are not read (yet): no dialog.
        let mut state = kill_state(&s, "Garden planner");
        state.lineage = Arc::default();
        key(&mut state, &s, KeyCode::Char('x'));
        assert!(state.kill.is_none());
        assert!(state.message.as_ref().unwrap().0.contains("process tree"));
        // Search mode types the letter.
        let mut state = kill_state(&s, "Garden planner");
        key(&mut state, &s, KeyCode::Char('/'));
        key(&mut state, &s, KeyCode::Char('x'));
        assert!(state.kill.is_none());
        assert_eq!(state.filter, "x");
    }

    #[test]
    fn a_lineage_whose_thread_cannot_start_leaves_x_refused() {
        let s = demo();
        let mut state = kill_state(&s, "Garden planner");
        state.lineage = monitor_lineage(false, crate::confirm::tests::cannot_start);
        key(&mut state, &s, KeyCode::Char('x'));
        assert!(state.kill.is_none());
        assert_eq!(
            state.message.unwrap().0,
            crate::confirm::cannot(&crate::confirm::NO_LINEAGE.brief())
        );
    }

    /// The hook gives the terminal back only for a panic of the thread that
    /// holds it. No real terminal is touched: `restore` only counts.
    #[test]
    fn a_panic_on_another_thread_leaves_the_terminal_to_the_view() {
        static RESTORED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        fn restore() {
            RESTORED.fetch_add(1, Ordering::SeqCst);
        }
        let panics = PanicGuard::install(restore);
        let worker = std::thread::Builder::new()
            .name("ttam-synthetic-worker".into())
            .spawn(|| panic!("synthetic worker failure"))
            .unwrap();
        assert!(worker.join().is_err());
        assert_eq!(RESTORED.load(Ordering::SeqCst), 0);
        // Kept for the normal screen, not written over the view.
        let kept = panics.take_kept();
        assert!(
            kept.iter()
                .any(|message| message.contains("ttam-synthetic-worker")
                    && message.contains("synthetic worker failure")),
            "{kept:?}"
        );
        // Beyond the bound a message is not kept, and the count says so.
        let mut many = KeptPanics::default();
        for n in 0..KEPT_PANICS + 2 {
            many.keep(format!("synthetic {n}"));
        }
        let lines = many.lines();
        assert_eq!(lines.len(), KEPT_PANICS + 1, "{lines:?}");
        assert!(lines.last().unwrap().starts_with("2 more"), "{lines:?}");
        let own = panic::catch_unwind(|| panic!("synthetic view failure"));
        assert!(own.is_err());
        assert_eq!(RESTORED.load(Ordering::SeqCst), 1);
        drop(panics);
    }

    /// A kill whose thread panics before it reports would leave the view
    /// waiting: every later confirmation would say another kill runs.
    #[test]
    fn a_kill_whose_thread_panics_says_its_outcome_is_not_known_and_frees_the_view() {
        fn act(_: &ttam_core::kill::Target, _: Stop) -> ttam_core::platform::TerminateReport {
            panic!("synthetic kill failure")
        }
        /// A [`crate::confirm::Spawn`] that waits for the work's thread.
        fn joined(name: &str, work: Box<dyn FnOnce() + Send>) -> io::Result<()> {
            let thread = std::thread::Builder::new().name(name.into()).spawn(work)?;
            assert!(thread.join().is_err());
            Ok(())
        }
        let s = demo();
        let mut state = kill_state(&s, "Garden planner");
        key(&mut state, &s, KeyCode::Char('x'));
        confirm_kill(&mut state, &s);
        let (done, results) = std::sync::mpsc::channel();
        assert!(state.start_kill_request(&s, joined, act, &done, NOW));
        assert!(state.kill_running);
        state.kill_finished(results.try_recv().expect("the kill reported"), NOW);
        assert!(!state.kill_running);
        assert_eq!(state.message.unwrap().0, crate::confirm::OUTCOME_UNKNOWN);
    }

    #[test]
    fn a_kill_whose_thread_cannot_start_ends_nothing_and_says_so() {
        static ACTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        fn act(_: &ttam_core::kill::Target, _: Stop) -> ttam_core::platform::TerminateReport {
            ACTED.fetch_add(1, Ordering::SeqCst);
            ttam_core::platform::TerminateReport {
                outcome: ttam_core::platform::Termination::Ended,
                method: "test",
            }
        }
        /// A [`crate::confirm::Spawn`] that runs the work on the calling thread.
        fn inline(_: &str, work: Box<dyn FnOnce() + Send>) -> io::Result<()> {
            work();
            Ok(())
        }
        let s = demo();
        let mut state = kill_state(&s, "Garden planner");
        key(&mut state, &s, KeyCode::Char('x'));
        confirm_kill(&mut state, &s);
        let (done, results) = std::sync::mpsc::channel();
        assert!(state.start_kill_request(&s, crate::confirm::tests::cannot_start, act, &done, NOW));
        assert_eq!(ACTED.load(Ordering::SeqCst), 0);
        assert!(results.try_recv().is_err());
        let frame = lines(&render(&s, &mut state, 80, 24));
        assert!(
            frame.last().unwrap().contains(crate::confirm::NOT_STARTED),
            "{frame:?}"
        );
        // No kill runs: x opens the confirmation again, and its y starts one.
        key(&mut state, &s, KeyCode::Char('x'));
        assert!(state.kill.is_some(), "{:?}", state.message);
        confirm_kill(&mut state, &s);
        assert!(state.start_kill_request(&s, inline, act, &done, NOW));
        assert_eq!(ACTED.load(Ordering::SeqCst), 1);
        state.kill_finished(results.try_recv().expect("the kill reported"), NOW);
        assert_eq!(state.message.unwrap().0, "ended pid 9001 (Garden planner)");
    }

    #[test]
    fn an_incomplete_scan_cancels_even_a_queued_kill_before_its_worker_starts() {
        let s = demo();
        let mut state = kill_state(&s, "Garden planner");
        key(&mut state, &s, KeyCode::Char('x'));
        confirm_kill(&mut state, &s);
        let owner = state.kill_request.as_ref().unwrap().target.process;
        let mut partial = s.clone();
        partial.unchecked_owners.insert(owner);
        state.reconcile(&partial, NOW);
        let (done, _) = std::sync::mpsc::channel();
        state.start_kill_request(
            &partial,
            |_, _| panic!("started a worker after the scan lost track of the owner"),
            |_, _| unreachable!(),
            &done,
            NOW,
        );
        assert!(!state.kill_running && state.kill_request.is_none());
        assert_eq!(
            state.message.as_ref().unwrap().0,
            "kill cancelled: incomplete ownership scan"
        );
        key(&mut state, &partial, KeyCode::Char('x'));
        assert!(state.kill.is_none());
        key(&mut state, &s, KeyCode::Char('x'));
        assert!(state.kill.is_some());
    }

    #[test]
    fn a_dialog_cannot_silently_change_which_other_sessions_would_end() {
        let mut s = ttam_core::kill::test_support::snapshot();
        let mut state = kill_state(&s, "name codex");
        key(&mut state, &s, KeyCode::Char('x'));
        render(&s, &mut state, 80, 24);
        let offered = &state.kill.as_ref().unwrap().target;
        let row = s.agents.iter_mut().find(|a| a.id == "codex-child").unwrap();
        row.id.push_str("-replacement");
        let now = ttam_core::kill::check_row(&s, &offered.row_id, &[]).unwrap();
        assert_eq!(now.ends_with.total(), offered.ends_with.total());
        assert_ne!(now.ends_with, offered.ends_with);
        state.reconcile(&s, NOW);
        assert!(state.kill.is_none() && state.visible.confirmation.is_none());
        assert!(state.message.unwrap().0.starts_with("kill cancelled"));
    }

    #[test]
    fn the_dialog_closes_when_its_row_ends_or_changes_process() {
        let s = demo();
        let open = || {
            let mut state = kill_state(&s, "Garden planner");
            key(&mut state, &s, KeyCode::Char('x'));
            assert!(state.kill.is_some());
            state
        };
        // A new snapshot with the same row keeps it open.
        let mut state = open();
        state.reconcile(&s, NOW);
        assert!(state.kill.is_some());
        let mut gone = s.clone();
        gone.agents.retain(|a| a.name != "Garden planner");
        let mut state = open();
        state.reconcile(&gone, NOW);
        assert!(state.kill.is_none());
        assert!(
            state
                .message
                .as_ref()
                .unwrap()
                .0
                .ends_with(ttam_core::kill::UNOBSERVED)
        );
        // A row whose home could not be looked at names that home.
        let mut unknown = gone.clone();
        let planner = s.agents.iter().find(|a| a.name == "Garden planner");
        let home = unknown
            .homes
            .iter_mut()
            .find(|home| home.id == planner.unwrap().home_id)
            .unwrap();
        home.present = None;
        let label = home.label.clone();
        let mut state = open();
        state.reconcile(&unknown, NOW);
        assert_eq!(
            state.message.as_ref().unwrap().0,
            crate::confirm::cancelled(Some(&crate::confirm::unobserved_in(&label)))
        );
        let mut changed = s.clone();
        let agent = changed
            .agents
            .iter_mut()
            .find(|a| a.name == "Garden planner")
            .unwrap();
        agent.owner.started += 1;
        let owner = agent.owner;
        changed
            .owners
            .insert(owner, ttam_core::model::OwnerProcess::cli(Provider::Codex));
        let mut state = open();
        state.reconcile(&changed, NOW);
        assert!(state.kill.is_none());
        assert!(
            state
                .message
                .as_ref()
                .unwrap()
                .0
                .contains("process changed")
        );
    }

    #[test]
    fn demo_confirmation_does_nothing_and_says_so() {
        let s = demo();
        let mut state = kill_state(&s, "Garden planner");
        state.demo = true;
        key(&mut state, &s, KeyCode::Char('x'));
        let frame = text(&render(&s, &mut state, 80, 24));
        assert!(
            frame.contains("Demo data: confirming does nothing."),
            "{frame}"
        );
        assert_eq!(confirm_kill(&mut state, &s), InputResult::Changed);
        assert!(state.kill.is_none() && state.kill_request.is_none());
        assert!(
            state
                .message
                .as_ref()
                .unwrap()
                .0
                .contains("nothing was killed")
        );
    }

    #[test]
    fn kill_messages_stay_visible_in_small_footers() {
        let s = demo();
        let mut texts: Vec<(String, Role)> = Vec::new();
        for name in [
            "Debug Bluetooth pairing",
            "Audit renderer parity",
            "Map endpoints",
            "API documentation",
            "Old migration plan",
        ] {
            let mut state = kill_state(&s, name);
            key(&mut state, &s, KeyCode::Char('x'));
            let (text, _, role) = state.message.clone().expect("refused");
            texts.push((text, role));
        }
        let target = ttam_core::kill::check_row(&s, "claude-ttam-ui", &[]).unwrap();
        for outcome in [
            ttam_core::platform::Termination::Ended,
            ttam_core::platform::Termination::Sent,
            ttam_core::platform::Termination::AccessDenied,
            ttam_core::platform::Termination::Failed("OS error 1".into()),
        ] {
            let report = ttam_core::platform::TerminateReport {
                outcome,
                method: "pidfd",
            };
            texts.push((
                crate::confirm::outcome_brief(&target, Stop::Graceful, &report),
                Role::Green,
            ));
        }
        for (text, role) in texts {
            for (w, h) in [(60, 20), (80, 24)] {
                let mut state = kill_state(&s, "Garden planner");
                state.message = Some((text.clone(), NOW + 5_000, role));
                let frame = lines(&render(&s, &mut state, w, h));
                let footer = frame.last().unwrap();
                // At least the first words, shortened with an ellipsis.
                let head: String = text.chars().take(16).collect();
                assert!(footer.contains(&head), "{w}x{h}: {text}\n{footer}");
                assert!(footer.contains("quit"), "{w}x{h}: {footer}");
            }
        }
    }

    #[test]
    fn the_footer_and_help_name_the_kill_key() {
        let s = demo();
        let mut state = kill_state(&s, "Garden planner");
        let frame = lines(&render(&s, &mut state, 160, 40));
        assert!(frame.last().unwrap().contains("x  kill"), "{frame:?}");
        key(&mut state, &s, KeyCode::Char('x'));
        let frame = lines(&render(&s, &mut state, 160, 40));
        let footer = frame.last().unwrap();
        assert!(
            footer.contains("kill") && footer.contains("cancel"),
            "{footer}"
        );
        let entries = help_entries(&ctx(Palette::Dark, false));
        assert!(entries.iter().any(|e| matches!(e, HelpEntry::Pair("x", _))));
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

    #[test]
    fn kill_dialog_fits_every_size_and_never_leaves_the_frame() {
        let s = demo();
        for (w, h) in [(60, 20), (80, 24), (120, 40), (100, 16), (200, 50)] {
            let mut state = kill_state(&s, "ttam-ui");
            key(&mut state, &s, KeyCode::Char('x'));
            assert_kill_frame(&render(&s, &mut state, w, h), &format!("{w}x{h}"));
        }
        // Small windows show every fact or no dialog at all, and then the
        // dialog cannot be confirmed.
        for (w, h) in [
            (40, 12),
            (40, 10),
            (30, 10),
            (30, 6),
            (24, 8),
            (20, 5),
            (10, 3),
        ] {
            for stop in ['x', 'X'] {
                let mut state = kill_state(&s, "ttam-ui");
                key(&mut state, &s, KeyCode::Char(stop));
                let buf = render(&s, &mut state, w, h);
                let label = format!("{w}x{h} {stop}");
                assert_eq!(lines(&buf).len(), h as usize, "{label}");
                if state.visible.confirmation.is_some() {
                    assert_kill_frame(&buf, &label);
                } else {
                    let frame = text(&buf);
                    assert!(!frame.contains("KILL"), "{label}\n{frame}");
                    // y does not confirm, and the footer says so as far as it fits.
                    if w >= 20 && h >= 4 {
                        let footer = lines(&buf).pop().unwrap();
                        assert!(footer.contains("any key cancel"), "{label}\n{frame}");
                    }
                }
            }
            if (w, h) == (40, 12) {
                let mut state = kill_state(&s, "ttam-ui");
                key(&mut state, &s, KeyCode::Char('X'));
                render(&s, &mut state, w, h);
                assert!(
                    state.visible.confirmation.is_some(),
                    "40x12 shows the dialog"
                );
            }
        }
        // A long name takes two lines at most and leaves room for the rest.
        let mut long = s.clone();
        for agent in &mut long.agents {
            if agent.name == "ttam-ui" {
                agent.name = "word ".repeat(40);
            }
        }
        let mut state = UiState::new();
        state.graceful = true;
        state.lineage = Arc::new(OnceLock::from(vec![]));
        state.selected_id = Some("claude-ttam-ui".into());
        key(&mut state, &long, KeyCode::Char('x'));
        let buf = render(&long, &mut state, 40, 14);
        assert!(state.visible.confirmation.is_some(), "{}", text(&buf));
        assert_kill_frame(&buf, "40x14 long name");
    }
}
