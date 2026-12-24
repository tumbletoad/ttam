use super::{Palette, Scenario, Step};
use crossterm::event::KeyCode::{Char, End};
use ttam_core::model::{Severity, Snapshot};

pub(super) fn empty_and_waiting(out: &mut Vec<Scenario>, demo: &Snapshot, now: u64) {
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
}

pub(super) fn overflow_and_resize(out: &mut Vec<Scenario>, demo: &Snapshot, now: u64) {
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
}
