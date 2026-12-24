use super::{Scenario, SettingsSource, Step};
use crossterm::event::KeyCode::{Backspace, Char, Down, Enter, Esc};
use ttam_core::model::Snapshot;

pub(super) fn settings(out: &mut Vec<Scenario>, demo: &Snapshot) {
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
}

pub(super) fn confirmation(out: &mut Vec<Scenario>, demo: &Snapshot) {
    // One session has three subagents. The other runs alone.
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
}
