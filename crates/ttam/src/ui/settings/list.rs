//! The settings the page lists: each with how it is edited, what the file has
//! of it and how a change reaches the running view.

use super::super::{ViewContext, cards::interval_text, state::UiState};
use crate::config::{self, FileSettings, Pane, SettingValue};
use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
};
use ttam_core::model::Provider;

#[derive(Clone, Copy, Debug)]
pub(super) enum Kind {
    Bool,
    /// Enter cycles through the values. The function says what one writes to
    /// the file, where `None` removes the key.
    Choice(&'static [&'static str], fn(&str) -> Option<SettingValue>),
    Number {
        min: f64,
        max: f64,
        step: f64,
        whole: bool,
    },
    /// A permutation of the panes.
    List,
    /// A path. Empty means not set.
    Path,
    /// Shown only. Edited by hand in the file.
    ReadOnly,
}

/// How a key that is not set is shown.
pub(super) const NOT_SET: &str = "not set";
const THEME: Kind = Kind::Choice(&["auto", "dark", "light", "ansi"], |choice| {
    Some(SettingValue::Text(choice.into()))
});
/// A switch whose default is described, not shown.
const SWITCH: Kind = Kind::Choice(&[NOT_SET, "on", "off"], |choice| {
    (choice != NOT_SET).then_some(SettingValue::Bool(choice == "on"))
});
/// One choice per value of [`config::SPACING`].
const SPACING: Kind = Kind::Choice(&["+0", "+1", "+2"], |choice| {
    let spaces = choice.trim_start_matches('+').parse().ok();
    spaces.map(SettingValue::Integer)
});
const INTERVAL: Kind = Kind::Number {
    min: *ttam_core::settings::INTERVAL_SECONDS.start(),
    max: *ttam_core::settings::INTERVAL_SECONDS.end(),
    step: 0.25,
    whole: false,
};
const WIDTH: Kind = Kind::Number {
    min: *config::COLUMN_WIDTHS.start() as f64,
    max: *config::COLUMN_WIDTHS.end() as f64,
    step: 10.0,
    whole: true,
};

type Read = Box<dyn Fn(&FileSettings) -> SettingValue + Send + Sync>;
type Apply = Box<dyn Fn(&mut UiState, &FileSettings) + Send + Sync>;

pub(super) struct Def {
    pub(super) section: &'static str,
    pub(super) key: String,
    pub(super) kind: Kind,
    pub(super) about: String,
    /// The value, with the default for a key that is not set.
    read: Read,
    /// Applies a change to the running view. Without it the change applies
    /// at the next start.
    pub(super) live: Option<Apply>,
    /// What the running view uses, where that is not always the file's.
    pub(super) now: Option<fn(&ViewContext) -> String>,
}

impl Def {
    fn new(
        section: &'static str,
        key: impl Into<String>,
        kind: Kind,
        read: impl Fn(&FileSettings) -> SettingValue + Send + Sync + 'static,
        about: impl Into<String>,
    ) -> Self {
        Self {
            section,
            key: key.into(),
            kind,
            about: about.into(),
            read: Box::new(read),
            live: None,
            now: None,
        }
    }

    fn live(mut self, apply: impl Fn(&mut UiState, &FileSettings) + Send + Sync + 'static) -> Self {
        self.live = Some(Box::new(apply));
        self
    }

    fn now(mut self, now: fn(&ViewContext) -> String) -> Self {
        self.now = Some(now);
        self
    }

    pub(super) fn value(&self, settings: &FileSettings) -> SettingValue {
        (self.read)(settings)
    }

    /// What Enter changes a choice to, and what that writes to the file.
    pub(super) fn next_choice(
        &self,
        settings: &FileSettings,
    ) -> Option<(&'static str, Option<SettingValue>)> {
        let Kind::Choice(choices, written) = self.kind else {
            return None;
        };
        let current = self.value(settings);
        let index = choices
            .iter()
            .position(|choice| SettingValue::Text((*choice).into()) == current)
            .unwrap_or(0);
        let next = choices[(index + 1) % choices.len()];
        Some((next, written(next)))
    }

    /// The value of a number. A collection interval that is not set is the
    /// platform's default.
    pub(super) fn number(&self, settings: &FileSettings) -> f64 {
        match self.value(settings) {
            SettingValue::Integer(value) => value as f64,
            SettingValue::Float(value) => value,
            _ => ttam_core::settings::default_interval_seconds(),
        }
    }
}

fn text(value: impl Into<String>) -> SettingValue {
    SettingValue::Text(value.into())
}

fn path(path: Option<&Path>) -> SettingValue {
    text(path.map_or_else(String::new, |path| path.display().to_string()))
}

fn names(panes: &[Pane]) -> SettingValue {
    SettingValue::List(panes.iter().map(|pane| pane.name().to_owned()).collect())
}

fn homes(homes: &[(String, PathBuf)]) -> SettingValue {
    let shown = |(label, path): &(String, PathBuf)| format!("{label} = {}", path.display());
    SettingValue::List(homes.iter().map(shown).collect())
}

fn switch(value: Option<bool>) -> SettingValue {
    text(match value {
        None => NOT_SET,
        Some(true) => "on",
        Some(false) => "off",
    })
}

fn theme(settings: &FileSettings) -> String {
    settings.theme.clone().unwrap_or_else(|| "auto".into())
}

fn apply_layout(ui: &mut UiState, settings: &FileSettings) {
    ui.layout = settings.layout.clone();
}

/// Every setting in page order: the general ones, then a section per
/// provider, built from its spec.
pub(super) static DEFS: LazyLock<Vec<Def>> = LazyLock::new(|| {
    let mut defs = general();
    defs.extend(panes());
    defs.extend(layout());
    defs.extend(usage());
    defs.extend(Provider::ALL.into_iter().flat_map(provider));
    defs
});

fn general() -> Vec<Def> {
    let section = "GENERAL";
    vec![
        Def::new(
            section,
            "theme",
            THEME,
            |s| text(theme(s)),
            "Colors. auto follows the terminal background. \
             ansi uses the terminal's own palette.",
        )
        .live(|ui, s| ui.settings.theme = Some(theme(s)))
        .now(|ctx| format!("{} ({})", ctx.theme.palette.name(), ctx.theme_reason)),
        // The default differs by platform, so it is described, not shown.
        Def::new(
            section,
            "interval_seconds",
            INTERVAL,
            |s| {
                s.interval_seconds
                    .map_or_else(|| text(""), SettingValue::Float)
            },
            "Seconds between collections, 0.25 to 60. Not set: 1 s, or 3 s on Windows. \
             --interval overrides it.",
        )
        .now(|ctx| interval_text(ctx.interval)),
        Def::new(
            section,
            "bell",
            Kind::Bool,
            |s| SettingValue::Bool(s.bell),
            "Ring the terminal's bell when a session starts to wait for you (Claude Code, Grok) or \
             fails (Claude Code, Codex). The terminal decides: a sound, a flash or a mark on its tab.",
        )
        .live(|ui, s| ui.bell = s.bell),
    ]
}

fn panes() -> impl Iterator<Item = Def> {
    let panes = [
        (Pane::Plan, "PLAN, the account usage."),
        (Pane::Events, "EVENTS, session starts and exits."),
        (
            Pane::Resources,
            "RESOURCES, the processes using the most CPU.",
        ),
        (Pane::Helpers, "HELPERS, the helper processes."),
        (Pane::Coverage, "COVERAGE notes."),
    ];
    panes.into_iter().map(|(pane, about)| {
        let key = format!("panes.{}", pane.name());
        let shown = move |s: &FileSettings| s.layout.panes.shown(pane);
        Def::new(
            "PANES",
            key,
            Kind::Bool,
            move |s| SettingValue::Bool(shown(s)),
            about,
        )
        .live(move |ui, s| {
            apply_layout(ui, s);
            // A new default also shows or hides the pane now.
            ui.shown.set(pane, shown(s));
        })
    })
}

fn layout() -> impl Iterator<Item = Def> {
    let section = "LAYOUT";
    let defs = [
        Def::new(
            section,
            "layout.order",
            Kind::List,
            |s| names(&s.layout.order),
            "Panes from top to bottom.",
        ),
        Def::new(
            section,
            "layout.priority",
            Kind::List,
            |s| names(&s.layout.priority),
            "Panes kept longest first when the terminal is too short.",
        ),
        Def::new(
            section,
            "layout.two_columns_width",
            WIDTH,
            |s| SettingValue::Integer(s.layout.two_columns_width.into()),
            "Terminal columns from which EVENTS, RESOURCES, HELPERS and COVERAGE share a row in two columns, \
             40 to 1000.",
        ),
        Def::new(
            section,
            "layout.three_columns_width",
            WIDTH,
            |s| SettingValue::Integer(s.layout.three_columns_width.into()),
            "Terminal columns from which they may use three columns, 40 to 1000 and not below the \
             two-column width.",
        ),
        Def::new(
            section,
            "layout.stack_helpers_coverage",
            Kind::Bool,
            |s| SettingValue::Bool(s.layout.stack_helpers_coverage),
            "Stack HELPERS and COVERAGE in one column when there is room.",
        ),
        Def::new(
            section,
            "layout.spacing",
            SPACING,
            |s| text(format!("+{}", s.layout.spacing)),
            "Extra spaces between the columns of AGENTS, HELPERS and DETAILS and between the items \
             of the top bar.",
        ),
    ];
    defs.into_iter().map(|def| def.live(apply_layout))
}

fn usage() -> Vec<Def> {
    let section = "USAGE";
    vec![
        Def::new(
            section,
            "usage.live",
            SWITCH,
            |s| switch(s.live_usage),
            format!(
                "Live {} account queries. Not set: on in the live view and off in one-shot modes.",
                ttam_core::providers::joined(|spec| spec.label, "and")
            ),
        )
        .now(|ctx| if ctx.live_usage.on { "on" } else { "off" }.into()),
        Def::new(
            section,
            "usage.keychain",
            SWITCH,
            |s| switch(s.keychain),
            "On macOS, live queries read the sign-ins that Claude Code, Antigravity and the Cursor \
             CLI keep in the login keychain, through Apple's security tool, unless this is off. \
             macOS can ask for the login password when the keychain is locked or an item wants \
             confirmation. No effect on other systems.",
        ),
        Def::new(
            section,
            "usage.requests",
            Kind::Bool,
            |s| SettingValue::Bool(s.requests.unwrap_or(true)),
            "TTAM's own usage requests with a home's saved sign-in. false: Claude is asked by \
             Claude Code alone, without its resets, and Antigravity, Cursor and Grok not at all.",
        ),
        Def::new(
            section,
            "usage.programs",
            Kind::Bool,
            |s| SettingValue::Bool(s.programs.unwrap_or(true)),
            "The provider programs TTAM starts to ask usage or to renew a sign-in: Claude Code, \
             codex app-server and on Windows agy models. false: Claude is asked by request alone, \
             and Codex not at all.",
        ),
    ]
}

fn provider(provider: Provider) -> Vec<Def> {
    let spec = provider.spec();
    let (section, id, product) = (spec.title, spec.id, spec.product);
    let mut defs = vec![Def::new(
        section,
        format!("{id}.usage"),
        Kind::Bool,
        move |s| SettingValue::Bool(s.queries[provider].enabled),
        format!(
            "Live account queries for {product}. false turns them off, also when usage.live is on."
        ),
    )];
    if provider == Provider::Claude {
        defs.push(Def::new(
            section,
            format!("{id}.requests"),
            Kind::Bool,
            move |s| SettingValue::Bool(s.queries[provider].requests),
            "Ask Claude's usage service for each account's usage and resets with the home's saved \
             sign-in. false reads no Claude sign-in: Claude Code answers, without resets.",
        ));
        defs.push(Def::new(
            section,
            format!("{id}.programs"),
            Kind::Bool,
            move |s| SettingValue::Bool(s.queries[provider].programs),
            "Start Claude Code where the saved sign-in cannot be used or the service cannot be \
             reached, and to renew an expired sign-in. false: the usage service alone answers.",
        ));
    }
    if spec.executable.is_some() {
        defs.push(Def::new(
            section,
            format!("{id}.binary"),
            Kind::Path,
            move |s| path(s.queries[provider].binary.as_deref()),
            format!("Native {product} executable for live usage. Not set: found on PATH."),
        ));
    }
    if !spec.takes_homes() {
        return defs;
    }
    let mut found = vec![spec.default_home.shown()];
    found.extend(spec.home_variable.map(str::to_owned));
    if let ttam_core::providers::DefaultHome::WithSiblings(dir) = spec.default_home {
        found.push(format!("~/.*{}*", dir.trim_start_matches('.')));
    }
    found.push(format!("the homes of running {product}"));
    defs.push(Def::new(
        section,
        format!("{id}.homes"),
        Kind::ReadOnly,
        move |s| homes(&s.homes[provider]),
        format!(
            "{} homes to add, label = path. Found without it: {}.",
            spec.label,
            ttam_core::providers::sentence(&found, "and"),
        ),
    ));
    defs
}
