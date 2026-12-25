use super::{Palette, Scenario, Step, with_fractional_usage, without_cpu_rates};
use crate::config::LayoutSettings;
use crossterm::event::KeyCode::{Char, Down, End, Enter};
use ttam_core::model::Snapshot;

pub(super) fn sizes_and_themes(out: &mut Vec<Scenario>, demo: &Snapshot) {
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
    let mut persistent = demo.clone();
    let agent = persistent
        .agents
        .iter_mut()
        .find(|a| a.name == "API documentation")
        .unwrap();
    agent.model = Some("gpt-6.3-astra".into());
    agent.effort = Some("persistent".into());
    for w in [80, 320] {
        out.push(Scenario::new(
            format!("dark-{w}x40-effort"),
            persistent.clone(),
            w,
            40,
        ));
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
}

pub(super) fn providers(out: &mut Vec<Scenario>, now: u64) {
    // Antigravity's families each get a line. Cursor's monthly share
    // has two parts.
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
}

pub(super) fn review_sizes(out: &mut Vec<Scenario>, demo: &Snapshot) {
    for (w, h) in [(100, 30), (120, 40), (240, 60)] {
        out.push(Scenario::new(format!("dark-{w}x{h}"), demo.clone(), w, h).review());
    }
}

pub(super) fn plan_limits(out: &mut Vec<Scenario>, demo: &Snapshot, now: u64) {
    let partial = with_fractional_usage(demo.clone());
    out.push(Scenario::new("dark-60x20-partial", partial.clone(), 60, 20).review());
    out.push(Scenario::new("dark-160x50-partial", partial.clone(), 160, 50).review());
    out.push(
        Scenario::new("dark-100x32-partial-usage", partial, 100, 32)
            .with(vec![Step::Key(Char('U'))])
            .review(),
    );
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
}

pub(super) fn columns(out: &mut Vec<Scenario>, demo: &Snapshot, now: u64) {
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
}

pub(super) fn spacing_and_panes(out: &mut Vec<Scenario>, demo: &Snapshot) {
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
    let mut busy = demo.clone();
    busy.resources.truncate(4);
    busy.helpers.truncate(3);
    busy.agents
        .retain(|a| busy.resources.iter().any(|r| r.owner == a.owner));
    busy.diagnostics.truncate(1);
    busy.diagnostics[0].message = "A session was unavailable during the last scan. Its last known activity is shown until the next successful collection.".into();
    busy.events = demo
        .events
        .iter()
        .cycle()
        .take(80)
        .enumerate()
        .map(|(i, e)| {
            let mut event = e.clone();
            event.at_ms = demo.events[0].at_ms - i as u64 * 60_000;
            event
        })
        .collect();
    out.push(
        Scenario::new("dark-208x78-events", busy, 208, 78)
            .with(vec![Step::Key(Char('h')), Step::Key(Char('c'))]),
    );
    out.push(
        Scenario::new("dark-200x52-panes", demo.clone(), 200, 52)
            .with(vec![Step::Key(Char('h')), Step::Key(Char('c'))]),
    );
    out.push(
        Scenario::new("dark-160x40-panes", demo.clone(), 160, 40)
            .with(vec![Step::Key(Char('h')), Step::Key(Char('c'))]),
    );
    out.push(
        Scenario::new("dark-240x50-panes", demo.clone(), 240, 50)
            .with(vec![Step::Key(Char('h')), Step::Key(Char('c'))]),
    );
}

pub(super) fn details_and_events(out: &mut Vec<Scenario>, demo: &Snapshot) {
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
}

pub(super) fn context(out: &mut Vec<Scenario>, demo: &Snapshot) {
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
}

fn palette_slug(palette: Palette) -> &'static str {
    match palette {
        Palette::Dark => "dark",
        Palette::Light => "light",
        Palette::Ansi => "ansi",
        Palette::Mono => "mono",
    }
}
