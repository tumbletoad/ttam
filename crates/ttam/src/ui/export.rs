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
use ttam_core::model::{Severity, Snapshot, UsageWindow};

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
        let scenario = Scenario::new(format!("dark-{w}x{h}-providers"), providers.clone(), w, h);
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
        out.push(Scenario::new(format!("dark-{w}x{h}-accounts"), accounts.clone(), w, h).review());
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
    for (w, h) in [(20, 8), (32, 12), (40, 12)] {
        out.push(
            Scenario::new(format!("dark-{w}x{h}-events"), demo.clone(), w, h)
                .with(vec![Step::Key(Char('E'))])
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
        out.push(Scenario::new(format!("dark-{w}x{h}-context"), windows.clone(), w, h).review());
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
        Scenario::new("dark-100x24-help", demo.clone(), 100, 24).with(vec![Step::Key(Char('?'))]),
    );
    out.push(
        Scenario::new("dark-60x20-help", demo.clone(), 60, 20).with(vec![Step::Key(Char('?'))]),
    );
    let mut to_an_event = vec![Step::Key(Char('E'))];
    to_an_event.resize_with(8, || Step::Key(Down));
    out.push(Scenario::new("dark-100x24-events", demo.clone(), 100, 24).with(to_an_event));
    out.push(
        Scenario::new("dark-60x20-events", demo.clone(), 60, 20).with(vec![Step::Key(Char('E'))]),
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
    {
        use ttam_core::model::{Activity::*, Stretch};
        let mut closed = demo.clone();
        let past = &mut closed.ended_sessions[0];
        past.timeline = [(45, Waiting), (13, Working), (11, Suspended)]
            .map(|(minutes, activity)| Stretch {
                since_ms: now - minutes * 60_000,
                activity,
            })
            .into();
        out.push(
            Scenario::new("dark-100x24-pauses-ended", closed, 100, 24).with(vec![
                Step::Key(Char('W')),
                Step::Key(Down),
                Step::Key(Down),
            ]),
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
        Scenario::new("dark-100x24-usage", demo.clone(), 100, 24).with(vec![Step::Key(Char('U'))]),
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
        let mut agents = Scenario::new(format!("dark-{w}x{h}-host-agents"), demo.clone(), w, h)
            .with(vec![
                Step::Key(Char('R')),
                Step::Key(Down),
                Step::Key(Enter),
                Step::Key(Down),
            ]);
        agents.golden = w == 100;
        out.push(agents);
    }
    for (w, h) in [(20, 5), (40, 12), (60, 20), (100, 24), (160, 40)] {
        out.push(
            Scenario::new(format!("dark-{w}x{h}-projects"), demo.clone(), w, h)
                .with(vec![Step::Key(Char('P'))])
                .review(),
        );
        let mut sessions =
            Scenario::new(format!("dark-{w}x{h}-project-sessions"), demo.clone(), w, h).with(vec![
                Step::Key(Char('P')),
                Step::Key(Down),
                Step::Key(Enter),
            ]);
        sessions.golden = w == 100;
        out.push(sessions);
    }
    out.push(
        Scenario::new("dark-100x24-project-picked", demo.clone(), 100, 24)
            .with(vec![Step::Key(Char('P')), Step::Key(Down)])
            .review(),
    );
    out.push(
        Scenario::new("dark-100x24-projects-wrote", demo.clone(), 100, 24)
            .with(vec![Step::Key(Char('P')), Step::Key(Tab)])
            .review(),
    );
    for (w, h) in [(20, 8), (40, 12), (100, 24)] {
        out.push(
            Scenario::new(format!("dark-{w}x{h}-projects-waited"), demo.clone(), w, h)
                .with(vec![Step::Key(Char('P')), Step::Key(Tab), Step::Key(Tab)])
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
