use super::{Palette, Scenario, Step, with_small_resources, without_cpu_rates};
use crossterm::event::KeyCode::{Char, Down, End, Enter, Esc, PageDown, Tab};
use ttam_core::model::{Snapshot, UsageWindow};

pub(super) fn end_and_help(out: &mut Vec<Scenario>, demo: &Snapshot) {
    // The last group, Antigravity's, where the narrow table has room.
    out.push(Scenario::new("dark-60x20-end", demo.clone(), 60, 20).with(vec![Step::Key(End)]));
    out.push(
        Scenario::new("dark-100x24-help", demo.clone(), 100, 24).with(vec![Step::Key(Char('?'))]),
    );
    out.push(
        Scenario::new("dark-60x20-help", demo.clone(), 60, 20).with(vec![Step::Key(Char('?'))]),
    );
}

pub(super) fn history(out: &mut Vec<Scenario>, demo: &Snapshot, now: u64) {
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
            .map(|(minutes, activity)| Stretch::new(activity, now - minutes * 60_000))
            .into();
        out.push(
            Scenario::new("dark-100x24-pauses-ended", closed, 100, 24)
                .with(vec![Step::Key(Char('W')), Step::Key(End)]),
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
    let mut few = demo.clone();
    few.agents.retain(|a| a.parent_id.is_none());
    few.agents.retain(|a| {
        matches!(
            a.name.as_str(),
            "ttam-ui" | "API documentation" | "Debug Bluetooth pairing" | "Release checklist"
        )
    });
    few.resources
        .retain(|r| few.agents.iter().any(|a| a.owner == r.owner));
    out.push(
        Scenario::new("dark-128x42-timeline", few, 128, 42)
            .with(vec![Step::Key(Char('t')), Step::Key(Down)]),
    );
    out.push(Scenario::new("dark-240x50-timeline", demo.clone(), 240, 50));
    for (w, h) in [(160, 40), (100, 24), (60, 20)] {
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
}

pub(super) fn account_usage(out: &mut Vec<Scenario>, demo: &Snapshot, now: u64) {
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
}

pub(super) fn projects_and_resources(out: &mut Vec<Scenario>, demo: &Snapshot) {
    for (w, h) in [(20, 5), (40, 12), (60, 20), (100, 24), (160, 40)] {
        let mut resources = Scenario::new(format!("dark-{w}x{h}-resources"), demo.clone(), w, h)
            .with(vec![Step::Key(Char('R'))]);
        resources.golden = w == 160;
        out.push(resources);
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
}

pub(super) fn paging(out: &mut Vec<Scenario>, demo: &Snapshot) {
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
}

pub(super) fn filters(out: &mut Vec<Scenario>, demo: &Snapshot) {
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
}
