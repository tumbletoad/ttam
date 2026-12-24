//! The settings page (`s`): every setting of the configuration file with its
//! key, value, description and default. A change applies to the running view
//! where it can once saved through [`config::save_setting`], which
//! keeps the file's comments and layout.

use super::{
    ViewContext,
    cards::interval_text,
    dashboard::{bottom_note, card_block, card_title},
    panels::panel_rects,
    state::{InputResult, Panel, UiState},
    table::{Window, scroll_note},
    text::{
        Align, Seg, clean, fit, put, put_line, seg, take_width, take_width_end, truncate, tw,
        width_of, wrap,
    },
    theme::{Role, Theme},
};
use crate::config::{self, Config, ConfigFile, ConfigOrigin, FileSettings, Pane, SettingValue};
use anyhow::{Context as _, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{buffer::Buffer, layout::Rect, style::Style, text::Line, widgets::Widget};
use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender},
};
use ttam_core::model::Provider;

/// What the settings page starts from.
#[derive(Clone, Debug, Default)]
pub struct SettingsSource {
    pub file: ConfigFile,
    /// The absolute path a change is saved to. `None` saves nothing, as in
    /// the demo.
    pub save_path: Option<PathBuf>,
    /// Whether the file existed at start.
    pub exists: bool,
}

impl SettingsSource {
    pub fn of(config: &Config) -> Self {
        Self {
            file: config.file.clone(),
            save_path: config
                .save_path
                .as_ref()
                .map(|path| std::path::absolute(path).unwrap_or_else(|_| path.clone())),
            exists: config.loaded_from.is_some(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Bool,
    /// Enter cycles through the values.
    Choice(&'static [&'static str]),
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

struct Def {
    section: &'static str,
    key: String,
    kind: Kind,
    about: String,
    /// Applied to the running view. Otherwise it applies at the next start.
    live: bool,
}

const THEMES: &[&str] = &["auto", "dark", "light", "ansi"];
/// A switch whose default is described, not shown.
const SWITCH: &[&str] = &[NOT_SET, "on", "off"];
/// `layout.spacing` as the page shows it, one per value of [`config::SPACING`].
const SPACINGS: &[&str] = &["+0", "+1", "+2"];
/// How a key that is not set is shown.
const NOT_SET: &str = "not set";
const WIDTH: Kind = Kind::Number {
    min: *config::COLUMN_WIDTHS.start() as f64,
    max: *config::COLUMN_WIDTHS.end() as f64,
    step: 10.0,
    whole: true,
};

fn def(
    section: &'static str,
    key: impl Into<String>,
    kind: Kind,
    live: bool,
    about: impl Into<String>,
) -> Def {
    Def {
        section,
        key: key.into(),
        kind,
        about: about.into(),
        live,
    }
}

/// Every setting in page order: the general ones, then a section per
/// provider, built from its spec.
static DEFS: std::sync::LazyLock<Vec<Def>> = std::sync::LazyLock::new(|| {
    let mut defs = vec![
        def(
            "GENERAL",
            "theme",
            Kind::Choice(THEMES),
            true,
            "Colors. auto follows the terminal background. ansi uses the terminal's own palette.",
        ),
        def(
            "GENERAL",
            "interval_seconds",
            Kind::Number {
                min: *ttam_core::settings::INTERVAL_SECONDS.start(),
                max: *ttam_core::settings::INTERVAL_SECONDS.end(),
                step: 0.25,
                whole: false,
            },
            false,
            "Seconds between collections, 0.25 to 60. Not set: 1 s, or 3 s on Windows. --interval overrides it.",
        ),
        def(
            "GENERAL",
            "bell",
            Kind::Bool,
            true,
            "Ring the terminal's bell when a Claude Code or Grok session starts to wait for you, or a Claude Code or Codex session fails. The terminal decides what that is: a sound, a flash or a mark on its tab.",
        ),
        def(
            "PANES",
            "panes.plan",
            Kind::Bool,
            true,
            "PLAN, the account usage.",
        ),
        def(
            "PANES",
            "panes.events",
            Kind::Bool,
            true,
            "EVENTS, session starts and exits.",
        ),
        def(
            "PANES",
            "panes.helpers",
            Kind::Bool,
            true,
            "HELPERS, the helper processes.",
        ),
        def(
            "PANES",
            "panes.coverage",
            Kind::Bool,
            true,
            "COVERAGE notes.",
        ),
        def(
            "LAYOUT",
            "layout.order",
            Kind::List,
            true,
            "Panes from top to bottom.",
        ),
        def(
            "LAYOUT",
            "layout.priority",
            Kind::List,
            true,
            "Panes kept longest first when the terminal is too short.",
        ),
        def(
            "LAYOUT",
            "layout.two_columns_width",
            WIDTH,
            true,
            "Terminal columns from which EVENTS, HELPERS and COVERAGE share a row in two columns, 40 to 1000.",
        ),
        def(
            "LAYOUT",
            "layout.three_columns_width",
            WIDTH,
            true,
            "Terminal columns from which they may use three columns, 40 to 1000 and not below the two-column width.",
        ),
        def(
            "LAYOUT",
            "layout.stack_helpers_coverage",
            Kind::Bool,
            true,
            "Stack HELPERS and COVERAGE in one column when there is room.",
        ),
        def(
            "LAYOUT",
            "layout.spacing",
            Kind::Choice(SPACINGS),
            true,
            "Extra spaces between the columns of AGENTS, HELPERS and DETAILS and between the items of the top bar.",
        ),
        def(
            "USAGE",
            "usage.live",
            Kind::Choice(SWITCH),
            false,
            format!(
                "Live {} account queries. Not set: on in the live view and off in one-shot modes.",
                ttam_core::providers::joined(|spec| spec.label, "and")
            ),
        ),
        def(
            "USAGE",
            "usage.keychain",
            Kind::Choice(SWITCH),
            false,
            "On macOS, live queries read the sign-ins that Claude Code, Antigravity and the Cursor CLI keep in the login keychain, through Apple's security tool, unless this is off. macOS can ask for the login password when the keychain is locked or an item wants confirmation. No effect on other systems.",
        ),
        def(
            "USAGE",
            "usage.requests",
            Kind::Bool,
            false,
            "TTAM's own usage requests with a home's saved sign-in. false: Claude is asked by Claude Code alone, without its resets, and Antigravity, Cursor and Grok not at all.",
        ),
        def(
            "USAGE",
            "usage.programs",
            Kind::Bool,
            false,
            "The provider programs TTAM starts to ask usage or to renew a sign-in: Claude Code, codex app-server and on Windows agy models. false: Claude is asked by request alone, and Codex not at all.",
        ),
    ];
    for provider in Provider::ALL {
        let spec = provider.spec();
        let (id, product) = (spec.id, spec.product);
        defs.push(def(
            spec.title,
            format!("{id}.usage"),
            Kind::Bool,
            false,
            format!(
                "Live account queries for {product}. false turns them off, also when usage.live is on."
            ),
        ));
        if provider == Provider::Claude {
            defs.push(def(
                spec.title,
                format!("{id}.requests"),
                Kind::Bool,
                false,
                "Ask Claude's usage service for each account's usage and resets with the home's saved sign-in. false reads no Claude sign-in: Claude Code answers, without resets.",
            ));
            defs.push(def(
                spec.title,
                format!("{id}.programs"),
                Kind::Bool,
                false,
                "Start Claude Code where the saved sign-in cannot be used or the service cannot be reached, and to renew an expired sign-in. false: the usage service alone answers.",
            ));
        }
        if spec.executable.is_some() {
            defs.push(def(
                spec.title,
                format!("{id}.binary"),
                Kind::Path,
                false,
                format!("Native {product} executable for live usage. Not set: found on PATH."),
            ));
        }
        if !spec.takes_homes() {
            continue;
        }
        let mut found = vec![spec.default_home.shown()];
        found.extend(spec.home_variable.map(str::to_owned));
        if let ttam_core::providers::DefaultHome::WithSiblings(dir) = spec.default_home {
            found.push(format!("~/.*{}*", dir.trim_start_matches('.')));
        }
        found.push(format!("the homes of running {product}"));
        defs.push(def(
            spec.title,
            format!("{id}.homes"),
            Kind::ReadOnly,
            false,
            format!(
                "{} homes to add, label = path. Found without it: {}.",
                spec.label,
                ttam_core::providers::sentence(&found, "and"),
            ),
        ));
    }
    defs
});

fn section_note(section: &str) -> &'static str {
    match section {
        "PANES" => " · shown at start",
        _ => "",
    }
}

/// A provider's setting: its provider and the key in its table.
fn provider_setting(key: &str) -> Option<(Provider, &str)> {
    let (id, name) = key.split_once('.')?;
    Some((Provider::from_id(id)?, name))
}

/// A setting's value, with the default for a key that is not set.
fn value_of(key: &str, s: &FileSettings) -> SettingValue {
    use SettingValue::*;
    let path = |path: &Option<PathBuf>| {
        Text(
            path.as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
        )
    };
    let names = |panes: &[Pane; 6]| List(panes.iter().map(|p| p.name().to_owned()).collect());
    let homes = |homes: &[(String, PathBuf)]| {
        List(
            homes
                .iter()
                .map(|(label, path)| format!("{label} = {}", path.display()))
                .collect(),
        )
    };
    let layout = &s.layout;
    if let Some(pane) = key.strip_prefix("panes.").and_then(Pane::from_name) {
        return Bool(layout.panes.shown(pane));
    }
    if let Some((provider, name)) = provider_setting(key) {
        return match name {
            "usage" => Bool(s.queries[provider].enabled),
            "requests" => Bool(s.queries[provider].requests),
            "programs" => Bool(s.queries[provider].programs),
            "binary" => path(&s.queries[provider].binary),
            "homes" => homes(&s.homes[provider]),
            _ => Text(String::new()),
        };
    }
    match key {
        "theme" => Text(s.theme.clone().unwrap_or_else(|| "auto".into())),
        // The default differs by platform, so it is described, not shown.
        "interval_seconds" => match s.interval_seconds {
            Some(seconds) => Float(seconds),
            None => Text(String::new()),
        },
        "bell" => Bool(s.bell),
        "layout.order" => names(&layout.order),
        "layout.priority" => names(&layout.priority),
        "layout.two_columns_width" => Integer(layout.two_columns_width.into()),
        "layout.three_columns_width" => Integer(layout.three_columns_width.into()),
        "layout.stack_helpers_coverage" => Bool(layout.stack_helpers_coverage),
        "layout.spacing" => Text(format!("+{}", layout.spacing)),
        "usage.keychain" => switch(s.keychain),
        "usage.live" => switch(s.live_usage),
        "usage.requests" => Bool(s.requests.unwrap_or(true)),
        "usage.programs" => Bool(s.programs.unwrap_or(true)),
        _ => Text(String::new()),
    }
}

/// A [`SWITCH`] as the page shows it.
fn switch(value: Option<bool>) -> SettingValue {
    SettingValue::Text(
        match value {
            None => NOT_SET,
            Some(true) => "on",
            Some(false) => "off",
        }
        .into(),
    )
}

fn show(value: &SettingValue) -> String {
    match value {
        SettingValue::Bool(value) => value.to_string(),
        SettingValue::Integer(value) => value.to_string(),
        SettingValue::Float(value) => value.to_string(),
        SettingValue::Text(value) if value.is_empty() => NOT_SET.into(),
        SettingValue::Text(value) => clean(value),
        SettingValue::List(items) if items.is_empty() => NOT_SET.into(),
        SettingValue::List(items) => clean(&items.join(", ")),
    }
}

/// A number setting's value. A collection interval that is not set is the
/// platform's default.
fn number(value: &SettingValue) -> f64 {
    match value {
        SettingValue::Integer(value) => *value as f64,
        SettingValue::Float(value) => *value,
        _ => ttam_core::settings::default_interval_seconds(),
    }
}

/// What a choice writes to the file. `not set` removes the key.
fn choice_value(key: &str, choice: &str) -> Option<SettingValue> {
    match (key, choice) {
        ("usage.live" | "usage.keychain", NOT_SET) => None,
        ("usage.live" | "usage.keychain", choice) => Some(SettingValue::Bool(choice == "on")),
        ("layout.spacing", choice) => choice
            .trim_start_matches('+')
            .parse()
            .ok()
            .map(SettingValue::Integer),
        (_, choice) => Some(SettingValue::Text(choice.into())),
    }
}

/// Error text on one line: TOML errors span several.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A save error with its cause first, so a long path in the context is what
/// a short page cuts off.
fn reason_first(error: &anyhow::Error) -> String {
    let reason = one_line(&error.root_cause().to_string());
    let context = one_line(&error.to_string());
    if context == reason {
        reason
    } else {
        format!("{reason} ({context})")
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
enum Edit {
    #[default]
    None,
    Number(String),
    List {
        items: Vec<String>,
        cursor: usize,
    },
    Path(String),
}

/// One accepted edit. Only the live event loop starts the write. Drawing
/// and handling keys can continue even when the file system stops answering.
#[derive(Debug)]
struct Saving {
    selected: usize,
    draft: Edit,
    reset: bool,
    quit: bool,
    request: Option<Write>,
    reply: Receiver<Result<config::Saved>>,
}

#[derive(Debug)]
struct Write {
    path: PathBuf,
    value: Option<SettingValue>,
    send: Sender<Result<config::Saved>>,
}

#[derive(Debug)]
enum Notice {
    Saved(String),
    Error(String),
    Unconfirmed,
    Info(String, Role),
}

impl Notice {
    fn label(&self) -> &'static str {
        match self {
            Self::Saved(_) => "Saved",
            Self::Error(_) => "Not saved",
            Self::Unconfirmed => "Check file",
            Self::Info(..) => "auto-save",
        }
    }

    fn details(&self) -> (&str, Role) {
        match self {
            Self::Saved(text) => (text, Role::Green),
            Self::Error(text) => (text, Role::Red),
            Self::Unconfirmed => (
                "Save unconfirmed. Check the file before retrying.",
                Role::Yellow,
            ),
            Self::Info(text, role) => (text, *role),
        }
    }
}

impl Saving {
    fn notice(&self) -> String {
        let key = &DEFS[self.selected].key;
        if self.quit {
            format!("Saving {key} before exit. Press q again to quit now.")
        } else {
            format!("Saving {key}…")
        }
    }
}

/// The settings page and this session's settings.
#[derive(Debug, Default)]
pub(super) struct SettingsPage {
    pub(super) open: bool,
    selected: usize,
    scroll: usize,
    edit: Edit,
    source: SettingsSource,
    /// The file's text as last read or written, or the demo's own.
    text: String,
    values: FileSettings,
    /// The settings this process started with.
    start: FileSettings,
    exists: bool,
    saving: Option<Saving>,
    /// A successful save reported while the page was closed.
    report_until: u64,
    /// The outcome of the last change.
    status: Option<Notice>,
    /// Why the loaded file fails the page's checks, which can happen when a
    /// command-line option overrode the bad value at start. The page then
    /// shows no values and changes nothing.
    broken: Option<String>,
    /// The next digit replaces the number being edited.
    fresh: bool,
    /// A theme the page changed, for the view to apply.
    pub(super) theme: Option<String>,
}

impl SettingsPage {
    pub(super) fn new(source: SettingsSource) -> Self {
        let (values, broken) = match FileSettings::parse(&source.file.text) {
            Ok(values) => (values, None),
            Err(error) => (
                FileSettings::default(),
                Some(
                    one_line(&format!("{error:#}"))
                        .trim_end_matches('.')
                        .to_owned(),
                ),
            ),
        };
        Self {
            text: source.file.text.clone(),
            start: values.clone(),
            values,
            exists: source.exists,
            broken,
            source,
            ..Self::default()
        }
    }

    pub(super) fn editing(&self) -> bool {
        self.edit != Edit::None
    }

    /// Typing text, so `q` is a letter.
    pub(super) fn typing(&self) -> bool {
        matches!(self.edit, Edit::Path(_))
    }

    pub(super) fn saving(&self) -> bool {
        self.saving.is_some()
    }

    pub(super) fn start_save(&mut self, spawn: crate::confirm::Spawn) {
        let Some(save) = &mut self.saving else { return };
        let Some(write) = save.request.take() else {
            return;
        };
        let key = &DEFS[save.selected].key;
        let failed = write.send.clone();
        let job = move || {
            let _ = write
                .send
                .send(config::save_setting(&write.path, key, write.value.as_ref()));
        };
        if let Err(error) = spawn("ttam-save", Box::new(job)) {
            let _ = failed.send(Err(error).context("Cannot start the settings save"));
        }
    }

    pub(super) fn footer_notice(
        &self,
        at_ms: u64,
        can_open: bool,
    ) -> Option<(String, Role, &'static str)> {
        if let Some(save) = &self.saving {
            return Some((save.notice(), Role::Yellow, "Saving"));
        }
        // A file error can contain a full path. Keep it on the page.
        let notice = self.status.as_ref()?;
        let (text, role) = match notice {
            Notice::Error(_) if can_open => ("Not saved. Press s for details.".into(), Role::Red),
            Notice::Error(_) => ("Not saved. See Settings for details.".into(), Role::Red),
            Notice::Unconfirmed => ("Save unconfirmed. Check the file.".into(), Role::Yellow),
            Notice::Saved(text) if at_ms < self.report_until => (text.clone(), Role::Green),
            _ => return None,
        };
        Some((text, role, notice.label()))
    }

    pub(super) fn quitting(&self) -> bool {
        self.saving.as_ref().is_some_and(|save| save.quit)
    }

    /// A fast q after accepting an edit should leave the change on disk.
    /// Another q need never wait for the disk.
    pub(super) fn quit_during_save(&mut self) -> Option<InputResult> {
        let save = self.saving.as_mut()?;
        Some(if std::mem::replace(&mut save.quit, true) {
            InputResult::Quit
        } else {
            InputResult::Changed
        })
    }

    pub(super) fn cancel_quit(&mut self) {
        if let Some(save) = &mut self.saving {
            save.quit = false;
        }
    }

    fn select(&mut self, delta: isize) {
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(DEFS.len() - 1);
        self.status = None;
    }
}

impl UiState {
    pub(super) fn open_settings(&mut self, at_ms: u64) {
        self.settings.open = true;
        if self.settings.report_until <= at_ms
            && matches!(self.settings.status, Some(Notice::Saved(_)))
        {
            self.settings.status = None;
        }
        self.settings.report_until = 0;
    }

    pub(super) fn settings_key(&mut self, key: KeyEvent) -> InputResult {
        let def = &DEFS[self.settings.selected];
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        // Windows reports AltGr as Ctrl+Alt, and many layouts need it for
        // characters such as \ and ~.
        let chord = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let typing = !key.modifiers.intersects(chord) || key.modifiers.contains(chord);
        let fresh = std::mem::take(&mut self.settings.fresh);
        match std::mem::take(&mut self.settings.edit) {
            Edit::None => self.settings_browse(key, def),
            Edit::Number(mut buffer) => {
                let whole = matches!(def.kind, Kind::Number { whole: true, .. });
                match key.code {
                    KeyCode::Esc => return InputResult::Changed,
                    KeyCode::Char('q') => return InputResult::Quit,
                    KeyCode::Enter => {
                        let parsed = if whole {
                            buffer.parse::<i64>().ok().map(SettingValue::Integer)
                        } else {
                            buffer
                                .parse::<f64>()
                                .ok()
                                .filter(|value| value.is_finite())
                                .map(SettingValue::Float)
                        };
                        match parsed {
                            Some(value) => {
                                self.commit(Some(value), Edit::Number(buffer));
                                return InputResult::Changed;
                            }
                            None => {
                                let what = if whole { "a whole number" } else { "a number" };
                                self.settings.status =
                                    Some(Notice::Error(format!("{} needs {what}", def.key)));
                            }
                        }
                    }
                    KeyCode::Backspace => {
                        buffer.pop();
                    }
                    KeyCode::Char(c) if typing && (c.is_ascii_digit() || (c == '.' && !whole)) => {
                        if fresh {
                            buffer.clear();
                        }
                        if buffer.len() < 12 {
                            buffer.push(c);
                        }
                    }
                    _ => {
                        self.settings.edit = Edit::Number(buffer);
                        self.settings.fresh = fresh;
                        return InputResult::Ignored;
                    }
                }
                self.settings.edit = Edit::Number(buffer);
                InputResult::Changed
            }
            Edit::List {
                mut items,
                mut cursor,
            } => {
                let last = items.len().saturating_sub(1);
                match (key.code, shift) {
                    (KeyCode::Esc, _) => return InputResult::Changed,
                    (KeyCode::Char('q'), _) => return InputResult::Quit,
                    (KeyCode::Enter, _) => {
                        self.commit(
                            Some(SettingValue::List(items.clone())),
                            Edit::List { items, cursor },
                        );
                        return InputResult::Changed;
                    }
                    (KeyCode::Up, true) | (KeyCode::Char('K'), _) => {
                        if cursor > 0 {
                            items.swap(cursor, cursor - 1);
                            cursor -= 1;
                        }
                    }
                    (KeyCode::Down, true) | (KeyCode::Char('J'), _) => {
                        if cursor < last {
                            items.swap(cursor, cursor + 1);
                            cursor += 1;
                        }
                    }
                    (KeyCode::Up | KeyCode::Char('k'), _) => cursor = cursor.saturating_sub(1),
                    (KeyCode::Down | KeyCode::Char('j'), _) => cursor = (cursor + 1).min(last),
                    (KeyCode::Home, _) => cursor = 0,
                    (KeyCode::End, _) => cursor = last,
                    _ => {
                        self.settings.edit = Edit::List { items, cursor };
                        return InputResult::Ignored;
                    }
                }
                self.settings.edit = Edit::List { items, cursor };
                InputResult::Changed
            }
            Edit::Path(mut text) => {
                match key.code {
                    KeyCode::Esc => return InputResult::Changed,
                    KeyCode::Enter => {
                        let path = text.trim();
                        let value = (!path.is_empty()).then(|| SettingValue::Text(path.to_owned()));
                        self.commit(value, Edit::Path(text));
                        return InputResult::Changed;
                    }
                    KeyCode::Backspace => {
                        text.pop();
                    }
                    KeyCode::Char(c) if typing && !c.is_control() => {
                        if text.chars().count() < 1024 {
                            text.push(c);
                        }
                    }
                    _ => {
                        self.settings.edit = Edit::Path(text);
                        return InputResult::Ignored;
                    }
                }
                self.settings.edit = Edit::Path(text);
                InputResult::Changed
            }
        }
    }

    fn settings_browse(&mut self, key: KeyEvent, def: &'static Def) -> InputResult {
        let edits = matches!(
            key.code,
            KeyCode::Enter
                | KeyCode::Left
                | KeyCode::Right
                | KeyCode::Delete
                | KeyCode::Char(' ' | '-' | '+' | '=' | 'r')
        );
        if edits && self.settings.saving() {
            // A write may have finished while waiting for this key. An
            // error restores the previous editor, where the key never belonged.
            match self.finish_write() {
                None => return InputResult::Ignored,
                Some(Notice::Saved(_)) => {}
                Some(_) => return InputResult::Changed,
            }
        }
        let page = &mut self.settings;
        if edits && page.broken.is_some() {
            page.status = Some(Notice::Error(
                "Nothing is changed here until the file is fixed by hand and ttam restarts.".into(),
            ));
            return InputResult::Changed;
        }
        match key.code {
            KeyCode::Char('q') => return InputResult::Quit,
            KeyCode::Char('?') => self.open_help(),
            KeyCode::Esc | KeyCode::Char('s') => {
                page.open = false;
                page.status = None;
            }
            KeyCode::Up | KeyCode::Char('k') => page.select(-1),
            KeyCode::Down | KeyCode::Char('j') => page.select(1),
            KeyCode::PageUp => page.select(-5),
            KeyCode::PageDown => page.select(5),
            KeyCode::Home => page.select(-(DEFS.len() as isize)),
            KeyCode::End => page.select(DEFS.len() as isize),
            KeyCode::Enter | KeyCode::Char(' ') => self.activate(def),
            KeyCode::Left | KeyCode::Char('-') => self.step_number(def, -1.0),
            KeyCode::Right | KeyCode::Char('+' | '=') => self.step_number(def, 1.0),
            KeyCode::Delete | KeyCode::Char('r') => {
                if def.kind == Kind::ReadOnly {
                    self.read_only(def);
                } else {
                    self.commit(None, Edit::None);
                }
            }
            _ => return InputResult::Ignored,
        }
        InputResult::Changed
    }

    fn read_only(&mut self, def: &Def) {
        self.settings.status = Some(Notice::Info(
            format!(
                "{} is not edited here. Change it by hand in the file. It applies at the next start.",
                def.key
            ),
            Role::Subtle,
        ));
    }

    fn activate(&mut self, def: &'static Def) {
        let value = value_of(&def.key, &self.settings.values);
        match (def.kind, value) {
            (Kind::Bool, SettingValue::Bool(on)) => {
                self.commit(Some(SettingValue::Bool(!on)), Edit::None);
            }
            (Kind::Choice(choices), SettingValue::Text(current)) => {
                let index = choices.iter().position(|c| *c == current).unwrap_or(0);
                let next = choices[(index + 1) % choices.len()];
                self.commit(choice_value(&def.key, next), Edit::None);
            }
            (Kind::Number { .. }, value) => {
                self.settings.edit = Edit::Number(number(&value).to_string());
                self.settings.fresh = true;
                self.settings.status = None;
            }
            (Kind::List, SettingValue::List(items)) => {
                self.settings.edit = Edit::List { items, cursor: 0 };
                self.settings.status = None;
            }
            (Kind::Path, SettingValue::Text(text)) => {
                self.settings.edit = Edit::Path(text);
                self.settings.status = None;
            }
            (Kind::ReadOnly, _) => self.read_only(def),
            _ => {}
        }
    }

    /// Step a number by `direction` steps, within its range.
    fn step_number(&mut self, def: &'static Def, direction: f64) {
        let Kind::Number {
            min,
            max,
            step,
            whole,
        } = def.kind
        else {
            return;
        };
        let current = number(&value_of(&def.key, &self.settings.values));
        let next = ((current / step).round() + direction) * step;
        let next = next.clamp(min, max);
        if next == current {
            return;
        }
        let value = if whole {
            SettingValue::Integer(next as i64)
        } else {
            SettingValue::Float(next)
        };
        self.commit(Some(value), Edit::None);
    }

    fn commit(&mut self, value: Option<SettingValue>, draft: Edit) {
        let page = &mut self.settings;
        let reset = value.is_none();
        let selected = page.selected;
        if let Some(path) = &page.source.save_path {
            page.status = None;
            let (send, reply) = mpsc::channel();
            page.saving = Some(Saving {
                selected,
                draft,
                reset,
                quit: false,
                request: Some(Write {
                    path: path.clone(),
                    value,
                    send,
                }),
                reply,
            });
        } else {
            let saved = config::edit_config_text(&page.text, &DEFS[selected].key, value.as_ref())
                .map(|(text, values)| config::Saved {
                    text,
                    values,
                    exists: page.exists,
                });
            self.apply_save(selected, reset, draft, saved);
        }
    }

    pub(super) fn poll_save(&mut self, at_ms: u64) -> InputResult {
        let quit = self.settings.quitting();
        match self.finish_write() {
            None => return InputResult::Ignored,
            Some(Notice::Saved(_)) if quit => return InputResult::Quit,
            Some(Notice::Saved(_)) => self.settings.report_until = at_ms.saturating_add(5_000),
            // A quit from Help or a panel can fail without a visible
            // explanation. Reveal the settings page or its dashboard notice.
            Some(_) if quit => {
                self.help = false;
                self.panel = Panel::None;
            }
            Some(_) => {}
        }
        InputResult::Changed
    }

    fn finish_write(&mut self) -> Option<&Notice> {
        let reply = self.settings.saving.as_ref()?.reply.try_recv();
        if matches!(reply, Err(mpsc::TryRecvError::Empty)) {
            return None;
        }
        let save = self.settings.saving.take().expect("a save reported");
        // An older refresh hint must not read like an explanation of the result.
        self.usage_hint = None;
        match reply {
            Ok(result) => self.apply_save(save.selected, save.reset, save.draft, result),
            Err(_) => {
                self.settings.selected = save.selected;
                self.settings.edit = save.draft;
                self.settings.status = Some(Notice::Unconfirmed);
            }
        }
        self.settings.status.as_ref()
    }

    /// Browsing during a save may have moved the cursor to another key.
    /// Apply the accepted setting, or restore its editor on failure.
    fn apply_save(
        &mut self,
        selected: usize,
        reset: bool,
        draft: Edit,
        saved: Result<config::Saved>,
    ) {
        let page = &mut self.settings;
        let def = &DEFS[selected];
        let key = def.key.as_str();
        let saved = match saved {
            Ok(saved) => saved,
            Err(error) => {
                let reason = if page.source.save_path.is_some() {
                    format!("✗ Not saved: {}", reason_first(&error))
                } else {
                    one_line(&format!("{error:#}"))
                };
                page.status = Some(Notice::Error(reason));
                page.selected = selected;
                page.edit = draft;
                return;
            }
        };
        let values = saved.values;
        let what = if reset {
            format!("{key} reset to its default")
        } else {
            format!("{key} changed")
        };
        page.status = Some(match (&page.source.save_path, def.live) {
            (None, true) => Notice::Info(
                format!("{what} for this session. The demo saves nothing."),
                Role::Yellow,
            ),
            (None, false) => Notice::Info(
                format!("{what}. It applies at the next start, and the demo saves nothing."),
                Role::Yellow,
            ),
            (Some(_), true) => Notice::Saved(format!("✓ Saved: {what}.")),
            (Some(_), false) => {
                Notice::Saved(format!("✓ Saved: {what}. It applies at the next start."))
            }
        });
        if key == "theme" {
            page.theme = Some(values.theme.clone().unwrap_or_else(|| "auto".into()));
        }
        if key == "bell" {
            self.bell = values.bell;
        }
        if key.starts_with("panes.") || key.starts_with("layout.") {
            self.layout = values.layout.clone();
        }
        if let Some(pane) = key.strip_prefix("panes.").and_then(Pane::from_name) {
            // A new default also shows or hides the pane now.
            self.shown.set(pane, values.layout.panes.shown(pane));
        }
        let page = &mut self.settings;
        page.exists = saved.exists;
        page.text = saved.text;
        page.values = values;
    }
}

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

const INDENT: usize = 6;

fn indented(segs: Vec<Seg>, width: usize) -> Line<'static> {
    let mut all = vec![seg(" ".repeat(INDENT), Style::default())];
    all.extend(segs);
    Line::from(fit(all, width, Align::Left))
}

/// Pack `key label` pairs into at most `max` lines.
fn hint_lines(pairs: &[(&str, String)], width: usize, t: Theme, max: usize) -> Vec<Line<'static>> {
    let mut lines: Vec<Vec<Seg>> = vec![vec![]];
    for (key, label) in pairs {
        let pair = if key.is_empty() {
            vec![seg(label.clone(), t.s(Role::Subtle))]
        } else {
            vec![
                seg(*key, t.bold(Role::Bright)),
                seg(format!(" {label}"), t.s(Role::Subtle)),
            ]
        };
        let line = lines.last_mut().expect("one line");
        let gap = if line.is_empty() { 0 } else { 2 };
        if !line.is_empty() && width_of(line) + gap + width_of(&pair) > width {
            lines.push(pair);
        } else {
            if gap > 0 {
                line.push(seg("  ", Style::default()));
            }
            line.extend(pair);
        }
    }
    lines.truncate(max);
    lines
        .into_iter()
        .map(|segs| Line::from(fit(segs, width, Align::Left)))
        .collect()
}

/// A path in at most `max` lines of `width` cells. One that does not fit
/// loses its middle, so the file name at its end stays.
fn path_parts(path: &str, width: usize, max: usize) -> Vec<String> {
    let max = max.max(1);
    let parts = wrap(path, width);
    if parts.len() <= max || width < 2 {
        return parts.into_iter().take(max).collect();
    }
    let room = width * max - 1;
    let (head, used) = take_width(path, room / 3);
    let (tail, _) = take_width_end(&path[head.len()..], room - used);
    let cut = format!("{head}…{tail}");
    let mut rest = cut.as_str();
    let mut lines = Vec::new();
    while !rest.is_empty() && lines.len() < max {
        let (line, used) = take_width(rest, width);
        if used == 0 {
            break;
        }
        rest = &rest[line.len()..];
        lines.push(line);
    }
    lines
}

/// A value's color by its meaning. Not set is a placeholder.
fn value_role(kind: Kind, value: &SettingValue) -> Role {
    match (kind, value) {
        (_, SettingValue::Text(text)) if text.is_empty() || text == NOT_SET => Role::Shade,
        (_, SettingValue::List(items)) if items.is_empty() => Role::Shade,
        (_, SettingValue::Bool(true)) => Role::Green,
        (_, SettingValue::Bool(false)) => Role::Subtle,
        (Kind::Choice(_), _) => Role::Purple,
        (Kind::Number { .. }, _) => Role::Accent,
        (Kind::List, _) => Role::Text,
        _ => Role::Soft,
    }
}

impl SettingsPage {
    fn path_text(&self) -> String {
        match &self.source.save_path {
            Some(path) => ttam_core::wire::display_path(path),
            None => "none".into(),
        }
    }

    fn file_note(&self) -> &'static str {
        if self.source.save_path.is_none() {
            return "Demo: changes apply to this session and are never saved.";
        }
        if !self.exists {
            return "Not created yet. The first change creates it.";
        }
        match self.source.file.origin {
            ConfigOrigin::Explicit => "Given with --config. Changes are saved here.",
            ConfigOrigin::Default => "Edit it by hand or here. Saving keeps comments.",
        }
    }

    /// The file's path in at most `max` lines.
    fn path_lines(&self, t: Theme, width: usize, max: usize) -> Vec<Line<'static>> {
        let label = "File  ";
        path_parts(&self.path_text(), width.saturating_sub(tw(label)), max)
            .into_iter()
            .enumerate()
            .map(|(index, part)| {
                let head = if index == 0 { label } else { "      " };
                Line::from(fit(
                    vec![seg(head, t.s(Role::Dim)), seg(part, t.bold(Role::Bright))],
                    width,
                    Align::Left,
                ))
            })
            .collect()
    }

    /// The note under the path. A file that fails the checks says why.
    fn note_lines(&self, t: Theme, width: usize) -> Vec<Line<'static>> {
        let (note, max, role) = match &self.broken {
            Some(error) => (
                format!(
                    "This file does not pass the checks: {error}. Fix it by hand and restart. Until then no values are shown and nothing can be changed here."
                ),
                3,
                Role::Red,
            ),
            None => (self.file_note().to_owned(), 2, Role::Dim),
        };
        let rest = width.saturating_sub(INDENT);
        let mut parts = wrap(&note, rest);
        if parts.len() > max {
            parts.truncate(max);
            if let Some(last) = parts.last_mut() {
                *last = truncate(&format!("{last} …"), rest);
            }
        }
        parts
            .into_iter()
            .map(|part| indented(vec![seg(part, t.s(role))], width))
            .collect()
    }

    fn hints(&self) -> Vec<(&'static str, String)> {
        let def = &DEFS[self.selected];
        let select = ("↑↓", "select".to_owned());
        if self.saving() {
            return vec![select, ("Esc", "back to agents".into())];
        }
        if self.broken.is_some() {
            return vec![("", "fix the file by hand".into()), select];
        }
        let mut pairs = match (&self.edit, def.kind) {
            (
                Edit::Number(_),
                Kind::Number {
                    min, max, whole, ..
                },
            ) => {
                let what = if self.fresh { "replace" } else { "type" };
                return vec![
                    (
                        if whole { "0-9" } else { "0-9 ." },
                        format!("{what}, {min} to {max}"),
                    ),
                    ("Backspace", "erase".into()),
                    ("Enter", "accept".into()),
                    ("Esc", "cancel".into()),
                ];
            }
            (Edit::List { .. }, _) => {
                return vec![
                    ("↑↓", "pick".into()),
                    ("K J  Shift+↑↓", "move".into()),
                    ("Enter", "accept".into()),
                    ("Esc", "cancel".into()),
                ];
            }
            (Edit::Path(_), _) => {
                return vec![
                    ("Backspace", "erase".into()),
                    ("Enter", "accept, empty unsets".into()),
                    ("Esc", "cancel".into()),
                ];
            }
            (_, Kind::Bool) => vec![("Enter", "toggle".into())],
            (_, Kind::Choice(choices)) => {
                let current = value_of(&def.key, &self.values);
                let index = choices
                    .iter()
                    .position(|c| SettingValue::Text((*c).into()) == current)
                    .unwrap_or(0);
                vec![(
                    "Enter",
                    format!("next: {}", choices[(index + 1) % choices.len()]),
                )]
            }
            (_, Kind::Number { step, .. }) => {
                vec![("Enter", "type".into()), ("← →", format!("step {step}"))]
            }
            (_, Kind::List) => vec![("Enter", "reorder".into())],
            (_, Kind::Path) => vec![("Enter", "edit".into())],
            (_, Kind::ReadOnly) => vec![("", "edit it by hand in the file".into())],
        };
        if def.kind != Kind::ReadOnly {
            pairs.push(("r", "reset to default".into()));
        }
        pairs.push(select);
        pairs
    }

    fn list_lines(&self, ctx: &ViewContext, content: Rect) -> SettingLines {
        let t = ctx.theme;
        let width = content.width as usize;
        let defaults = FileSettings::default();
        let mut lines = Vec::new();
        let mut focus = 0..0;
        let mut field = 0..0;
        let mut marked = Vec::new();
        let mut starts = Vec::new();
        let rest = width.saturating_sub(INDENT);
        for (index, def) in DEFS.iter().enumerate() {
            let first = index == 0 || DEFS[index - 1].section != def.section;
            if first && index > 0 {
                lines.push(Line::default());
            }
            // A section's first setting starts at its heading.
            let start = lines.len();
            starts.push(start);
            if first {
                lines.push(Line::from(fit(
                    vec![
                        seg(def.section, t.bold(Role::Accent)),
                        seg(section_note(def.section), t.s(Role::Dim)),
                    ],
                    width,
                    Align::Left,
                )));
            }
            // A one-field view has no neighbours to align values with.
            let key_w = if content.height < 4 {
                tw(&def.key)
            } else {
                DEFS.iter()
                    .filter(|other| other.section == def.section)
                    .map(|other| tw(&other.key))
                    .max()
                    .unwrap_or(0)
            } + 2;
            // Four cells mark the selection and a non-default value.
            let key_w = key_w.min(width.saturating_sub(4));
            let selected = index == self.selected;
            let value = value_of(&def.key, &self.values);
            let default = value_of(&def.key, &defaults);
            let broken = self.broken.is_some();
            let differs = !broken && def.kind != Kind::ReadOnly && value != default;
            let pending = !def.live && value != value_of(&def.key, &self.start);
            let edit = if selected { &self.edit } else { &Edit::None };
            let role = value_role(def.kind, &value);
            let (value_text, value_style) = match edit {
                Edit::Number(buffer) | Edit::Path(buffer) => {
                    (format!("{}▏", clean(buffer)), t.bold(Role::Bright))
                }
                Edit::List { .. } => ("reordering".into(), t.s(Role::Yellow)),
                Edit::None if broken => ("unknown".into(), t.s(Role::Shade)),
                Edit::None if differs => (show(&value), t.bold(role)),
                Edit::None => (show(&value), t.s(role)),
            };
            let mut head = vec![
                seg(if selected { "› " } else { "  " }, t.bold(Role::Accent)),
                seg(if differs { "● " } else { "  " }, t.s(Role::Accent)),
                seg(
                    format!("{:<key_w$}", def.key),
                    if selected {
                        t.bold(Role::Bright)
                    } else {
                        t.s(Role::Bright)
                    },
                ),
            ];
            let inline = width_of(&head) + tw(&value_text) <= width;
            if selected {
                marked.push(lines.len());
                field = lines.len()..lines.len() + if inline { 1 } else { 2 };
            }
            if inline {
                head.push(seg(value_text, value_style));
                lines.push(Line::from(fit(head, width, Align::Left)));
            } else {
                lines.push(Line::from(fit(head, width, Align::Left)));
                for part in wrap(&value_text, rest) {
                    lines.push(indented(vec![seg(part, value_style)], width));
                }
            }
            if let Edit::List { items, cursor } = edit {
                for (n, item) in items.iter().enumerate() {
                    if n == *cursor {
                        marked.push(lines.len());
                        field = lines.len()..lines.len() + 1;
                    }
                    lines.push(indented(
                        vec![
                            seg(if n == *cursor { "› " } else { "  " }, t.bold(Role::Accent)),
                            seg(format!("{}  ", n + 1), t.s(Role::Dim)),
                            seg(item.clone(), t.bold(Role::Bright)),
                        ],
                        width,
                    ));
                }
            }
            let mut flags = Vec::new();
            if differs {
                flags.push(seg("default: ", t.s(Role::Dim)));
                flags.push(seg(show(&default), t.s(Role::Subtle)));
            }
            if pending {
                if !flags.is_empty() {
                    flags.push(seg(" · ", t.s(Role::Dim)));
                }
                flags.push(seg("restart to apply", t.s(Role::Yellow)));
            }
            if !flags.is_empty() {
                lines.push(indented(flags, width));
            }
            let mut about = def.about.clone();
            if !def.live {
                about.push_str(" Applies at the next start.");
            }
            match def.key.as_str() {
                "theme" => about.push_str(&format!(
                    " Now {} ({}).",
                    ctx.theme.palette.name(),
                    ctx.theme_reason
                )),
                "interval_seconds" => {
                    about.push_str(&format!(" Now {}.", interval_text(ctx.interval)))
                }
                "usage.live" => about.push_str(if ctx.live_usage.on {
                    " Now on."
                } else {
                    " Now off."
                }),
                _ => {}
            }
            for part in wrap(&about, rest) {
                lines.push(indented(vec![seg(part, t.s(Role::Dim))], width));
            }
            if selected {
                focus = start..lines.len();
            }
        }
        SettingLines {
            lines,
            focus,
            field,
            marked,
            starts,
        }
    }
}

struct SettingLines {
    lines: Vec<Line<'static>>,
    /// The selected setting's lines, kept in view.
    focus: std::ops::Range<usize>,
    /// The key and first value line, or the reorder cursor.
    field: std::ops::Range<usize>,
    /// Lines to highlight.
    marked: Vec<usize>,
    /// The first line of each setting.
    starts: Vec<usize>,
}

/// At five rows a wrapped value can use both content lines. Return the
/// primary action for the footer when there is no hint line left.
pub(super) fn draw_settings(
    buf: &mut Buffer,
    body: Rect,
    state: &mut UiState,
    ctx: &ViewContext,
) -> Option<String> {
    let t = ctx.theme;
    let page = &mut state.settings;
    let (outer, content) = panel_rects(body);
    let width = content.width as usize;
    let height = content.height as usize;
    let mut path = page.path_lines(t, width, 3);
    let mut notes = page.note_lines(t, width);
    notes.push(Line::default());
    let saving = page.saving.as_ref().map(Saving::notice);
    let message = saving
        .as_deref()
        .map(|text| (text, Role::Yellow))
        .or_else(|| page.status.as_ref().map(Notice::details));
    let mut status = match message {
        Some((text, role)) => wrap(text, width)
            .into_iter()
            .map(|part| Line::from(fit(vec![seg(part, t.s(role))], width, Align::Left)))
            .collect(),
        None => Vec::new(),
    };
    if status.len() > 3 {
        status.truncate(3);
        if let Some(last) = status.last_mut() {
            let text: String = last.spans.iter().map(|s| s.content.as_ref()).collect();
            *last = Line::from(fit(
                vec![seg(format!("{}…", text.trim_end()), t.s(Role::Red))],
                width,
                Align::Left,
            ));
        }
    }
    let mut rule = true;
    let actions = page.hints();
    let mut hints = hint_lines(&actions, width, t, 2);
    let SettingLines {
        lines,
        focus,
        field,
        marked,
        starts,
    } = page.list_lines(ctx, content);
    // Room for the selected setting first: drop the file note, the path's
    // extra lines and the rule above the keys. Then keep at least three
    // setting lines: also drop the status and the second line of keys. The
    // first path line gives way to the field and the first edit hint.
    for need in [focus.len().max(3), 3] {
        while path.len() + notes.len() + status.len() + usize::from(rule) + hints.len() + need
            > height
        {
            if notes.pop().is_some() {
            } else if path.len() > 1 {
                path = page.path_lines(t, width, path.len() - 1);
            } else if rule {
                rule = false;
            } else if need == 3 && status.pop().is_some() {
            } else if need == 3 && hints.len() > 1 {
                hints.pop();
            } else {
                break;
            }
        }
    }
    if height < 4 {
        let spare = height.saturating_sub(field.len());
        hints.truncate(spare);
        path.truncate(spare - hints.len());
    }
    let heading = if page.saving() {
        "Saving…"
    } else if page.source.save_path.is_none() {
        if width >= 26 {
            "demo, not saved"
        } else {
            "demo"
        }
    } else if status.is_empty() {
        page.status.as_ref().map_or("auto-save", Notice::label)
    } else {
        "auto-save"
    };
    let mut title = card_title(t, "SETTINGS", None);
    let gap = if width_of(&title) + 3 + tw(heading) <= width {
        " · "
    } else {
        " "
    };
    title.push(seg(format!("{gap}{heading}"), t.s(Role::Dim)));
    let top: Vec<Line> = path.into_iter().chain(notes).collect();
    let mut bottom_lines = Vec::new();
    if rule {
        bottom_lines.push(Line::from(fit(
            vec![seg("─".repeat(width), t.s(Role::Track))],
            width,
            Align::Left,
        )));
    }
    bottom_lines.extend(status);
    let needs_action = hints.is_empty() && !page.saving();
    bottom_lines.extend(hints);
    let bottom = bottom_lines.len();
    let list_h = height.saturating_sub(top.len() + bottom);
    let total = lines.len();
    let mut scroll = page.scroll.min(total.saturating_sub(list_h));
    if focus.len() > list_h || focus.start < scroll {
        // The value or reorder cursor takes precedence over a section heading.
        scroll = focus.start.max(field.end.saturating_sub(list_h));
    } else if focus.end > scroll + list_h {
        scroll = focus.end - list_h;
        // Start the view at a setting rather than in the middle of one.
        if let Some(&next) = starts.iter().find(|&&start| start >= scroll)
            && next <= focus.start
        {
            scroll = next;
        }
    }
    page.scroll = scroll;
    let end = content.y + content.height;
    let below = end.saturating_sub(bottom as u16).max(content.y);
    let listed = lines.iter().enumerate().skip(scroll).take(list_h);
    let rows = top
        .iter()
        .map(|line| (None, line))
        .chain(listed.map(|(n, line)| (Some(n), line)));
    for (y, (index, line)) in (content.y..end).zip(rows) {
        put_line(buf, content.x, y, width, line);
        if index.is_some_and(|index| marked.contains(&index)) {
            buf.set_style(Rect::new(content.x, y, content.width, 1), t.selected());
        }
    }
    for (y, line) in (below..end).zip(&bottom_lines) {
        put_line(buf, content.x, y, width, line);
    }
    if let Some(outer) = outer {
        let mut block = card_block(t, title, Role::Track);
        let win = Window {
            sticky: None,
            start: scroll,
            end: (scroll + list_h).min(total),
        };
        if let Some(note) = scroll_note(&win, total) {
            block = block.title_bottom(bottom_note(t, note));
        }
        block.render(outer, buf);
    } else {
        put(buf, body.x, body.y, width, title, Align::Left);
    }
    needs_action.then(|| match DEFS[page.selected].kind {
        _ if page.broken.is_some() => "fix the file".into(),
        _ if page.editing() => "Enter accept".into(),
        Kind::ReadOnly => "edit in file".into(),
        Kind::Choice(_) => "Enter next".into(),
        _ => format!("{} {}", actions[0].0, actions[0].1),
    })
}

#[cfg(test)]
mod tests {
    use super::super::{
        LiveUsage,
        dashboard::draw,
        detect::{Detected, apply_theme},
        export,
        state::KeyContext,
        theme::Palette,
    };
    use super::*;
    use crate::config::LayoutSettings;
    use crate::ui::help::help_lines;
    use KeyCode::*;
    use crossterm::event::KeyEventKind;
    use std::fs;
    use std::{
        io,
        time::{Duration, Instant},
    };
    use ttam_core::model::Snapshot;

    fn press_with(state: &mut UiState, code: KeyCode, modifiers: KeyModifiers) -> InputResult {
        press_at(state, KeyEvent::new(code, modifiers), Instant::now())
    }

    fn press_at(state: &mut UiState, key: KeyEvent, read: Instant) -> InputResult {
        let keys = KeyContext {
            view: &export::context(Palette::Dark, LiveUsage::default()),
            refresh: None,
            at_ms: ttam_core::demo::FROZEN_NOW_MS,
        };
        let snapshot = ttam_core::demo::snapshot_at(keys.at_ms);
        state.received_key(key, &snapshot, &keys, read)
    }

    fn press(state: &mut UiState, code: KeyCode) -> InputResult {
        press_with(state, code, KeyModifiers::NONE)
    }

    fn typed(state: &mut UiState, text: &str) {
        for c in text.chars() {
            press(state, Char(c));
        }
    }

    fn state_with(source: SettingsSource) -> UiState {
        let mut state = UiState::new();
        state.settings = SettingsPage::new(source);
        state
    }

    /// The demo: nothing is saved.
    fn opened() -> UiState {
        let mut state = state_with(SettingsSource::default());
        assert_eq!(press(&mut state, Char('s')), InputResult::Changed);
        assert!(state.settings.open);
        state
    }

    fn select(state: &mut UiState, key: &str) {
        state.settings.selected = DEFS.iter().position(|def| def.key == key).unwrap();
    }

    fn status(state: &UiState) -> String {
        state
            .settings
            .status
            .as_ref()
            .map(|notice| notice.details().0.to_owned())
            .unwrap_or_default()
    }

    fn render(state: &mut UiState, w: u16, h: u16) -> String {
        let ctx = export::context(Palette::Dark, LiveUsage::default());
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        let snapshot = ttam_core::demo::snapshot_at(ttam_core::demo::FROZEN_NOW_MS);
        draw(
            &mut buf,
            area,
            &snapshot,
            state,
            &ctx,
            ttam_core::demo::FROZEN_NOW_MS,
        );
        state.presented(Instant::now());
        export::text(&buf)
    }

    #[test]
    fn s_opens_the_page_and_s_esc_and_help_behave() {
        let mut state = opened();
        assert_eq!(press(&mut state, Char('s')), InputResult::Changed);
        assert!(!state.settings.open);
        press(&mut state, Char('s'));
        press(&mut state, Esc);
        assert!(!state.settings.open);

        // Help opens over the page and any key returns to it.
        press(&mut state, Char('s'));
        press(&mut state, Char('?'));
        assert!(state.help && state.settings.open);
        press(&mut state, Char('x'));
        assert!(!state.help && state.settings.open);
        assert_eq!(press(&mut state, Char('q')), InputResult::Quit);
        assert_eq!(
            press_with(&mut state, Char('c'), KeyModifiers::CONTROL),
            InputResult::Quit
        );

        // While typing a filter, s is a letter.
        let mut state = state_with(SettingsSource::default());
        press(&mut state, Char('/'));
        press(&mut state, Char('s'));
        assert!(!state.settings.open);
        assert_eq!(state.filter, "s");
    }

    #[test]
    fn arrows_and_j_k_select_a_setting() {
        let mut state = opened();
        assert_eq!(state.settings.selected, 0);
        press(&mut state, Down);
        press(&mut state, Char('j'));
        assert_eq!(state.settings.selected, 2);
        press(&mut state, Char('k'));
        press(&mut state, Up);
        press(&mut state, Up);
        assert_eq!(state.settings.selected, 0);
        press(&mut state, End);
        assert_eq!(state.settings.selected, DEFS.len() - 1);
        press(&mut state, Down);
        assert_eq!(state.settings.selected, DEFS.len() - 1);
        press(&mut state, Home);
        press(&mut state, PageDown);
        assert_eq!(state.settings.selected, 5);
        assert_eq!(press(&mut state, Char('x')), InputResult::Ignored);
    }

    #[test]
    fn enter_toggles_booleans_and_cycles_choices() {
        let mut state = opened();
        select(&mut state, "panes.helpers");
        press(&mut state, Enter);
        assert!(state.layout.panes.helpers);
        assert!(state.shown.helpers, "a new default shows the pane now");
        assert!(status(&state).contains("The demo saves nothing"));
        press(&mut state, Char(' '));
        assert!(!state.layout.panes.helpers && !state.shown.helpers);

        select(&mut state, "bell");
        press(&mut state, Enter);
        assert!(state.bell, "it applies at once");

        select(&mut state, "layout.stack_helpers_coverage");
        press(&mut state, Enter);
        assert!(!state.layout.stack_helpers_coverage);

        // Spacing is a choice of +0, +1 and +2 that applies at once. +1 is
        // the default: only the other two carry the marker.
        select(&mut state, "layout.spacing");
        assert_eq!(state.layout.spacing, 1);
        assert!(render(&mut state, 120, 40).contains("next: +2"));
        for spacing in [2, 0, 1] {
            press(&mut state, Enter);
            assert_eq!(state.layout.spacing, spacing);
            let page = render(&mut state, 120, 40);
            let row = page
                .lines()
                .find(|line| line.contains("› ") && line.contains("layout.spacing"))
                .unwrap_or_else(|| panic!("{page}"));
            assert!(row.contains(&format!("+{spacing}")), "{page}");
            assert_eq!(row.contains('●'), spacing != 1, "{page}");
            if spacing != 1 {
                assert!(page.contains("default: +1"), "{page}");
            }
        }
        assert!(state.settings.text.contains("spacing = 1"));
        press(&mut state, Char('r'));
        assert!(!state.settings.text.contains("spacing"));

        select(&mut state, "theme");
        for theme in ["dark", "light", "ansi", "auto"] {
            press(&mut state, Enter);
            assert_eq!(state.settings.theme.take().as_deref(), Some(theme));
        }

        select(&mut state, "usage.live");
        for live in [Some(true), Some(false), None] {
            press(&mut state, Enter);
            assert_eq!(state.settings.values.live_usage, live);
        }
        press(&mut state, Enter);
        let page = render(&mut state, 120, 40);
        assert!(page.contains("restart to apply"), "{page}");
        // Restarting is what applies it: the session keeps its usage setting.
        assert!(status(&state).contains("next start"));
    }

    #[test]
    fn numbers_are_typed_stepped_and_checked() {
        let mut state = opened();
        select(&mut state, "layout.two_columns_width");
        press(&mut state, Enter);
        assert_eq!(state.settings.edit, Edit::Number("150".into()));
        for _ in 0..3 {
            press(&mut state, Backspace);
        }
        // Letters are not typed, and q quits only outside a text field.
        typed(&mut state, "1a6x0");
        assert_eq!(state.settings.edit, Edit::Number("160".into()));
        press(&mut state, Enter);
        assert_eq!(state.settings.edit, Edit::None);
        assert_eq!(state.layout.two_columns_width, 160);

        press(&mut state, Right);
        press(&mut state, Char('+'));
        assert_eq!(state.layout.two_columns_width, 180);
        press(&mut state, Left);
        press(&mut state, Char('-'));
        assert_eq!(state.layout.two_columns_width, 160);

        // An invalid value shows the loader's error and changes nothing.
        press(&mut state, Enter);
        for _ in 0..3 {
            press(&mut state, Backspace);
        }
        typed(&mut state, "300");
        press(&mut state, Enter);
        assert!(
            status(&state).contains("layout.two_columns_width (300) must not be larger"),
            "{}",
            status(&state)
        );
        assert_eq!(state.settings.edit, Edit::Number("300".into()));
        assert_eq!(state.layout.two_columns_width, 160);
        let page = render(&mut state, 80, 24);
        assert!(page.contains("must not be larger"), "{page}");
        // Esc cancels the edit, a second Esc closes the page.
        press(&mut state, Esc);
        assert_eq!(state.settings.edit, Edit::None);
        assert!(state.settings.open);
        assert_eq!(state.layout.two_columns_width, 160);

        press(&mut state, Enter);
        for _ in 0..3 {
            press(&mut state, Backspace);
        }
        press(&mut state, Enter);
        assert!(status(&state).contains("needs a whole number"));
        press(&mut state, Esc);

        // Steps stay in range.
        select(&mut state, "layout.three_columns_width");
        press(&mut state, Enter);
        for _ in 0..3 {
            press(&mut state, Backspace);
        }
        typed(&mut state, "1000");
        press(&mut state, Enter);
        press(&mut state, Right);
        assert_eq!(state.layout.three_columns_width, 1000);

        // The interval takes fractions and applies at the next start.
        select(&mut state, "interval_seconds");
        press(&mut state, Enter);
        let Edit::Number(buffer) = state.settings.edit.clone() else {
            panic!("number edit");
        };
        assert_eq!(
            buffer,
            ttam_core::settings::default_interval_seconds().to_string()
        );
        for _ in 0..buffer.len() {
            press(&mut state, Backspace);
        }
        typed(&mut state, "0.5");
        press(&mut state, Enter);
        assert_eq!(state.settings.values.interval_seconds, Some(0.5));
        press(&mut state, Left);
        assert_eq!(state.settings.values.interval_seconds, Some(0.25));
        press(&mut state, Left);
        assert_eq!(state.settings.values.interval_seconds, Some(0.25));
        assert!(status(&state).contains("next start"));
        press(&mut state, Esc);
        assert!(!state.settings.open);
    }

    #[test]
    fn a_typed_digit_replaces_the_number_and_the_keys_name_the_range() {
        let mut state = opened();
        select(&mut state, "layout.two_columns_width");
        press(&mut state, Enter);
        assert!(render(&mut state, 80, 24).contains("replace, 40 to 1000"));
        typed(&mut state, "17");
        assert_eq!(state.settings.edit, Edit::Number("17".into()));
        assert!(render(&mut state, 80, 24).contains("type, 40 to 1000"));
        press(&mut state, Char('0'));
        press(&mut state, Enter);
        assert_eq!(state.layout.two_columns_width, 170);
        // Backspace first edits the value instead.
        press(&mut state, Enter);
        press(&mut state, Backspace);
        press(&mut state, Char('5'));
        assert_eq!(state.settings.edit, Edit::Number("175".into()));
    }

    #[test]
    fn altgr_characters_are_typed_and_backspace_repeats_in_editors() {
        let mut state = opened();
        select(&mut state, "claude.binary");
        press(&mut state, Enter);
        // Windows reports AltGr as Ctrl+Alt.
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        for c in ['~', '\\', '@'] {
            press_with(&mut state, Char(c), altgr);
        }
        typed(&mut state, "x");
        assert_eq!(state.settings.edit, Edit::Path("~\\@x".into()));
        let keys = KeyContext {
            view: &export::context(Palette::Dark, LiveUsage::default()),
            refresh: None,
            at_ms: ttam_core::demo::FROZEN_NOW_MS,
        };
        let held = KeyEvent::new_with_kind(Backspace, KeyModifiers::NONE, KeyEventKind::Repeat);
        for _ in 0..2 {
            state.key(held, &Snapshot::empty(), &keys);
        }
        assert_eq!(state.settings.edit, Edit::Path("~\\".into()));
    }

    #[test]
    fn a_file_that_fails_the_checks_shows_why_and_changes_nothing() {
        // The loader accepts this file when --interval overrides the interval.
        let text = "theme = 'light'\ninterval_seconds = 100\n";
        let mut state = state_with(SettingsSource {
            file: ConfigFile {
                origin: ConfigOrigin::Default,
                text: text.into(),
            },
            save_path: Some(PathBuf::from("/synthetic/.ttam/config.toml")),
            exists: true,
        });
        press(&mut state, Char('s'));
        let page = render(&mut state, 120, 40);
        assert!(page.contains("does not pass the checks"), "{page}");
        assert!(page.contains("interval must be"), "{page}");
        let theme = page.lines().find(|line| line.contains("› ")).unwrap();
        assert!(
            theme.contains("theme") && theme.contains("unknown"),
            "{page}"
        );
        press(&mut state, Enter);
        press(&mut state, Char('r'));
        assert!(
            status(&state).contains("fixed by hand"),
            "{}",
            status(&state)
        );
        assert_eq!(state.settings.theme, None);
        assert_eq!(state.settings.text, text);
        assert!(state.settings.open && !state.settings.editing());
    }

    #[test]
    fn a_reordered_list_keeps_its_cursor_in_view_in_a_short_body() {
        for (w, h) in [(60, 14), (60, 12)] {
            let mut state = opened();
            select(&mut state, "layout.priority");
            press(&mut state, Enter);
            press(&mut state, End);
            let page = render(&mut state, w, h);
            assert!(
                page.lines()
                    .any(|line| line.contains("› 6") && line.contains("coverage")),
                "{w}x{h}\n{page}"
            );
        }
    }

    #[test]
    fn a_long_path_loses_its_middle_and_keeps_the_file_name() {
        let path = format!("/synthetic/{}/.ttam/config.toml", "deep/".repeat(40));
        for max in [1, 2, 3] {
            let parts = path_parts(&path, 30, max);
            assert_eq!(parts.len(), max);
            assert!(parts.iter().all(|part| tw(part) <= 30), "{parts:?}");
            let joined = parts.concat();
            assert!(joined.starts_with("/synth"), "{joined}");
            assert!(joined.contains('…'), "{joined}");
            assert!(joined.ends_with("/.ttam/config.toml"), "{joined}");
        }
        assert_eq!(
            path_parts("/home/demo/config.toml", 30, 1),
            ["/home/demo/config.toml"]
        );
    }

    #[test]
    fn lists_are_reordered_in_place() {
        let mut state = opened();
        select(&mut state, "layout.order");
        press(&mut state, Enter);
        press(&mut state, Down);
        press(&mut state, Char('K'));
        let Edit::List { items, cursor } = state.settings.edit.clone() else {
            panic!("list edit");
        };
        assert_eq!(items[..2], ["agents", "plan"]);
        assert_eq!(cursor, 0);
        // Nothing moves above the top.
        press(&mut state, Char('K'));
        press_with(&mut state, Down, KeyModifiers::SHIFT);
        press(&mut state, Char('J'));
        press(&mut state, Up);
        press(&mut state, Char('j'));
        let page = render(&mut state, 80, 24);
        assert!(page.contains("reordering"), "{page}");
        press(&mut state, Enter);
        assert_eq!(state.settings.edit, Edit::None);
        assert_eq!(
            state.layout.order.map(Pane::name),
            ["plan", "details", "agents", "events", "helpers", "coverage"]
        );

        // Esc leaves the list as it was.
        select(&mut state, "layout.priority");
        press(&mut state, Enter);
        press_with(&mut state, Down, KeyModifiers::SHIFT);
        press(&mut state, Esc);
        assert_eq!(state.layout.priority, LayoutSettings::default().priority);
        assert!(state.settings.open);
    }

    #[test]
    fn paths_are_typed_and_empty_unsets() {
        let mut state = opened();
        select(&mut state, "claude.binary");
        press(&mut state, Enter);
        assert_eq!(state.settings.edit, Edit::Path(String::new()));
        typed(&mut state, "/opt/q/claude");
        assert!(state.settings.typing());
        press(&mut state, Enter);
        assert_eq!(
            state.settings.values.queries[Provider::Claude]
                .binary
                .as_deref(),
            Some(std::path::Path::new("/opt/q/claude"))
        );
        press(&mut state, Enter);
        for _ in 0.."/opt/q/claude".len() {
            press(&mut state, Backspace);
        }
        press(&mut state, Enter);
        assert_eq!(state.settings.values.queries[Provider::Claude].binary, None);
        // Esc cancels typing.
        press(&mut state, Enter);
        typed(&mut state, "x");
        press(&mut state, Esc);
        assert_eq!(state.settings.values.queries[Provider::Claude].binary, None);
    }

    #[test]
    fn r_and_delete_reset_and_homes_are_read_only() {
        let mut state = opened();
        select(&mut state, "panes.helpers");
        press(&mut state, Enter);
        press(&mut state, Char('r'));
        assert!(!state.layout.panes.helpers);
        assert!(status(&state).contains("reset to its default"));
        select(&mut state, "layout.two_columns_width");
        press(&mut state, Right);
        press(&mut state, Delete);
        assert_eq!(state.layout.two_columns_width, 150);
        assert_eq!(state.settings.text, "[panes]\n\n[layout]\n");

        // The homes to add are tables of labels, edited by hand.
        for provider in Provider::ALL.into_iter().filter(|p| p.spec().takes_homes()) {
            let key = format!("{}.homes", provider.id());
            select(&mut state, &key);
            let before = state.settings.text.clone();
            press(&mut state, Char('r'));
            assert!(status(&state).contains("by hand"), "{key}");
            press(&mut state, Enter);
            assert!(status(&state).contains("by hand"), "{key}");
            assert_eq!(state.settings.text, before);
        }
    }

    #[test]
    fn each_provider_has_its_usage_binary_and_homes_in_its_own_section() {
        let text = "[codex]\nhomes = { shared = \"/srv/synthetic/codex-shared\" }\n";
        let mut state = state_with(SettingsSource {
            file: ConfigFile {
                origin: ConfigOrigin::Default,
                text: text.into(),
            },
            save_path: None,
            exists: true,
        });
        press(&mut state, Char('s'));
        for provider in Provider::ALL {
            let spec = provider.spec();
            let keys: Vec<&str> = DEFS
                .iter()
                .filter(|def| def.section == spec.title)
                .map(|def| def.key.as_str())
                .collect();
            let id = spec.id;
            // A provider asked without an executable has no binary to name,
            // and one with one home no homes to add.
            let expected: Vec<String> = [
                Some("usage"),
                (provider == Provider::Claude).then_some("requests"),
                (provider == Provider::Claude).then_some("programs"),
                spec.executable.map(|_| "binary"),
                spec.takes_homes().then_some("homes"),
            ]
            .into_iter()
            .flatten()
            .map(|key| format!("{id}.{key}"))
            .collect();
            assert_eq!(keys, expected);
            // Each key is shown under the provider's heading, after the
            // previous provider's keys.
            select(&mut state, keys.last().unwrap());
            let page = render(&mut state, 120, 40);
            let heading = page
                .lines()
                .position(|line| line.contains(&format!("│ {} ", spec.title)))
                .unwrap_or_else(|| panic!("{page}"));
            for key in &keys {
                let row = page
                    .lines()
                    .position(|line| line.contains(&format!(" {key} ")))
                    .unwrap_or_else(|| panic!("{key}\n{page}"));
                assert!(row > heading, "{key}\n{page}");
            }
        }
        let page = render(&mut state, 120, 40);
        assert!(
            page.contains("shared = /srv/synthetic/codex-shared"),
            "{page}"
        );

        // usage is on unless switched off, and a change applies at the
        // next start.
        select(&mut state, "codex.usage");
        assert!(state.settings.values.queries[Provider::Codex].enabled);
        press(&mut state, Enter);
        assert!(!state.settings.values.queries[Provider::Codex].enabled);
        assert!(
            state.settings.text.contains("usage = false"),
            "{}",
            state.settings.text
        );
        assert!(status(&state).contains("next start"), "{}", status(&state));
        let page = render(&mut state, 120, 40);
        assert!(page.contains("restart to apply"), "{page}");
        press(&mut state, Char('r'));
        assert_eq!(state.settings.text, text);
    }

    fn file_page(path: &std::path::Path) -> UiState {
        let mut state = state_with(SettingsSource {
            save_path: Some(path.to_owned()),
            ..SettingsSource::default()
        });
        press(&mut state, Char('s'));
        state
    }

    #[test]
    fn hidden_controls_cannot_change_a_setting_or_schedule_a_save() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let mut state = file_page(&path);
        select(&mut state, "panes.helpers");
        render(&mut state, 80, 24);
        state.resized();
        assert_eq!(press(&mut state, Enter), InputResult::Ignored);
        render(&mut state, 19, 24);
        state.resized();
        assert_eq!(press(&mut state, Char(' ')), InputResult::Ignored);
        assert!(!state.settings.saving());

        render(&mut state, 80, 24);
        let queued = Instant::now() - Duration::from_secs(1);
        let enter = KeyEvent::new(Enter, KeyModifiers::NONE);
        assert_eq!(press_at(&mut state, enter, queued), InputResult::Ignored);
        assert!(!state.settings.saving());
        select(&mut state, "claude.binary");
        press(&mut state, Enter);
        typed(&mut state, "draft");
        let hidden = render(&mut state, 80, 4);
        assert!(
            hidden.contains("Esc cancel") && !hidden.contains("quit"),
            "{hidden}"
        );
        for code in [Char('q'), Backspace, Enter] {
            assert_eq!(press(&mut state, code), InputResult::Ignored);
        }
        assert!(!state.settings.saving() && !path.exists());
        assert!(render(&mut state, 80, 24).contains("draft"));
        assert_eq!(press_at(&mut state, enter, queued), InputResult::Ignored);
        assert!(!state.settings.saving());
        press(&mut state, Enter);
        assert!(state.settings.saving());
        render(&mut state, 0, 0);
        assert_eq!(press(&mut state, Char('q')), InputResult::Changed);
        assert!(render(&mut state, 19, 24).contains("q quit now"));
        assert_eq!(press(&mut state, Char('q')), InputResult::Quit);
    }

    #[test]
    fn a_save_request_leaves_disk_and_the_live_view_unchanged_until_serviced() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let mut state = file_page(&path);
        select(&mut state, "panes.helpers");
        press(&mut state, Enter);
        assert!(!path.exists(), "the input handler wrote the file");
        assert!(!state.shown.shown(Pane::Helpers));
        for (w, h) in [(20, 5), (40, 12), (120, 40)] {
            let frame = render(&mut state, w, h);
            assert!(frame.contains("Saving"), "{frame}");
        }
        press(&mut state, Esc);
        let dashboard = render(&mut state, 120, 40);
        assert!(
            dashboard.contains("Saving") && !dashboard.contains("SETTINGS"),
            "{dashboard}"
        );
        press(&mut state, Down);
        assert!(state.selected_id.is_some());
        press(&mut state, Char('s'));
        assert!(render(&mut state, 120, 40).contains("Saving"));
    }

    #[test]
    fn a_save_request_does_not_leave_the_user_waiting_to_quit() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = file_page(&tmp.path().join("config.toml"));
        press(&mut state, Enter);
        assert_eq!(press(&mut state, Char('q')), InputResult::Changed);
        let pending = render(&mut state, 80, 24);
        assert!(pending.contains("quit now"), "{pending}");
        assert_eq!(press(&mut state, Char('q')), InputResult::Quit);
    }

    fn run_worker(_name: &str, work: Box<dyn FnOnce() + Send>) -> io::Result<()> {
        std::thread::spawn(work).join().unwrap();
        Ok(())
    }

    fn finish_save(state: &mut UiState) -> InputResult {
        state.settings.start_save(run_worker);
        state.poll_save(ttam_core::demo::FROZEN_NOW_MS)
    }

    #[test]
    fn the_next_edit_uses_a_save_that_completed_while_waiting_for_input() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let mut state = file_page(&path);
        select(&mut state, "panes.helpers");
        press(&mut state, Enter);
        state.settings.start_save(run_worker);
        assert_eq!(press(&mut state, Enter), InputResult::Changed);
        assert_eq!(finish_save(&mut state), InputResult::Changed);
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "[panes]\nhelpers = false\n"
        );
        assert!(!state.shown.shown(Pane::Helpers));
    }

    #[test]
    fn a_failed_save_never_redirects_a_key_to_the_restored_editor() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("blocked");
        fs::write(&file, "").unwrap();
        let mut state = file_page(&file.join("config.toml"));
        select(&mut state, "interval_seconds");
        press(&mut state, Enter);
        typed(&mut state, "2.5");
        press(&mut state, Enter);
        press(&mut state, Down);
        state.settings.start_save(run_worker);
        assert_eq!(press(&mut state, Enter), InputResult::Changed);
        assert!(!state.settings.saving());
        assert_eq!(state.settings.edit, Edit::Number("2.5".into()));
        assert!(status(&state).contains("Not saved"));
    }

    #[test]
    fn short_pages_keep_the_choice_and_the_keys_that_change_it() {
        let mut state = opened();
        for (w, h) in [(20, 5), (24, 7), (40, 6), (40, 7)] {
            let frame = render(&mut state, w, h);
            assert!(frame.contains("theme") && frame.contains("auto"), "{frame}");
            assert!(frame.contains("Enter next: dark"), "{frame}");
        }
        press(&mut state, Down);
        press(&mut state, Enter);
        typed(&mut state, "2.5");
        for (w, h) in [(20, 6), (24, 7), (40, 6), (40, 7)] {
            let frame = render(&mut state, w, h);
            assert!(
                frame.contains("2.5▏") && frame.contains("0-9 . type"),
                "{frame}"
            );
        }
    }

    #[test]
    fn a_wrapped_setting_keeps_its_action_and_escape_at_five_rows() {
        let mut state = opened();
        for (field, action) in [
            ("theme", "Enter next"),
            ("interval_seconds", "Enter type"),
            ("layout.priority", "Enter reorder"),
            ("codex.binary", "Enter edit"),
            ("codex.homes", "edit"),
        ] {
            select(&mut state, field);
            for width in [20, 24, 27, 40] {
                let frame = render(&mut state, width, 5);
                let footer = frame.lines().last().unwrap().trim_end();
                assert!(frame.contains(action), "{field}\n{frame}");
                assert!(footer.contains("Esc") && !footer.ends_with('…'), "{frame}");
            }
        }
        select(&mut state, "interval_seconds");
        press(&mut state, Enter);
        typed(&mut state, "2.5");
        let frame = render(&mut state, 20, 5);
        assert!(
            frame.contains("2.5▏") && frame.contains("Enter accept"),
            "{frame}"
        );
        press(&mut state, Esc);
        assert!(render(&mut state, 20, 5).contains("Enter type"));
    }

    #[test]
    fn a_short_page_keeps_the_field_and_the_save_outcome_visible() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = file_page(&tmp.path().join("config.toml"));
        select(&mut state, "interval_seconds");
        press(&mut state, Enter);
        typed(&mut state, "2.5");
        press(&mut state, Enter);
        let pending = render(&mut state, 20, 5);
        assert!(
            pending.contains("interval_seconds") && pending.contains("Saving"),
            "{pending}"
        );
        state
            .settings
            .start_save(|_, _| Err(io::Error::other("no threads")));
        assert_eq!(state.poll_save(0), InputResult::Changed);
        let failed = render(&mut state, 20, 5);
        assert!(
            failed.contains("Not saved") && failed.contains("2.5▏"),
            "{failed}"
        );
        press(&mut state, Enter);
        assert_eq!(finish_save(&mut state), InputResult::Changed);
        let saved = render(&mut state, 20, 5);
        assert!(saved.contains("Saved") && saved.contains("2.5"), "{saved}");
    }

    #[test]
    fn a_slow_save_keeps_navigation_live_and_applies_just_the_original_edit() {
        // Hold the worker at its first instruction, without timing the test.
        thread_local! {
            static WORK: std::cell::RefCell<Option<Box<dyn FnOnce() + Send>>> = const { std::cell::RefCell::new(None) };
        }
        fn hold(_name: &str, work: Box<dyn FnOnce() + Send>) -> io::Result<()> {
            assert!(WORK.replace(Some(work)).is_none());
            Ok(())
        }
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let mut state = file_page(&path);
        select(&mut state, "panes.helpers");
        press(&mut state, Enter);
        state.settings.start_save(hold);
        assert_eq!(state.poll_save(0), InputResult::Ignored);
        press(&mut state, Down);
        assert_eq!(DEFS[state.settings.selected].key, "panes.coverage");
        for key in [Enter, Char('r'), Right] {
            assert_eq!(press(&mut state, key), InputResult::Ignored);
            state.settings.start_save(hold);
        }
        assert!(!state.shown.shown(Pane::Helpers));
        press(&mut state, Esc);
        press(&mut state, Down);
        let id = state.selected_id.clone();
        assert!(id.is_some());
        let pending = render(&mut state, 120, 40);
        assert!(pending.contains("Saving panes.helpers"), "{pending}");
        let small = render(&mut state, 20, 5);
        let footer = small
            .lines()
            .last()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>();
        assert_eq!(footer, ["q", "quit", "Saving"], "{small}");
        assert_eq!(state.poll_save(0), InputResult::Ignored);
        assert!(!path.exists());

        std::thread::spawn(WORK.take().unwrap()).join().unwrap();
        assert_eq!(
            state.poll_save(ttam_core::demo::FROZEN_NOW_MS),
            InputResult::Changed
        );
        assert!(state.shown.shown(Pane::Helpers));
        assert_eq!(state.selected_id, id);
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "[panes]\nhelpers = true\n"
        );
        assert!(render(&mut state, 120, 40).contains("Saved"));
        assert!(render(&mut state, 20, 5).contains("Saved"));
        assert_eq!(state.poll_save(0), InputResult::Ignored);
    }

    #[test]
    fn quit_after_a_save_waits_for_success_and_a_failure_keeps_the_draft() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let mut state = file_page(&path);
        select(&mut state, "interval_seconds");
        press(&mut state, Enter);
        typed(&mut state, "2.5");
        press(&mut state, Enter);
        press(&mut state, Down);
        assert_eq!(press(&mut state, Char('q')), InputResult::Changed);
        fs::write(&path, "theme = [").unwrap();
        assert_eq!(finish_save(&mut state), InputResult::Changed);
        assert_eq!(state.settings.edit, Edit::Number("2.5".into()));
        assert_eq!(DEFS[state.settings.selected].key, "interval_seconds");
        assert!(status(&state).contains("Not saved"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "theme = [");

        fs::write(&path, "").unwrap();
        press(&mut state, Enter);
        assert_eq!(press(&mut state, Char('q')), InputResult::Changed);
        assert_eq!(finish_save(&mut state), InputResult::Quit);
        assert!(
            fs::read_to_string(path)
                .unwrap()
                .contains("interval_seconds = 2.5")
        );
    }

    #[test]
    fn a_background_failure_reports_on_the_dashboard_and_keeps_paths_on_the_page() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = file_page(&tmp.path().join("config.toml"));
        select(&mut state, "interval_seconds");
        press(&mut state, Enter);
        typed(&mut state, "2.5");
        press(&mut state, Enter);
        press(&mut state, Esc);
        state
            .settings
            .start_save(|_, _| Err(io::Error::other("failure in /private-dir/config.toml")));
        // A failure remains on return to the dashboard, even if a
        // longer-lived view or another message was covering it.
        assert_eq!(state.poll_save(0), InputResult::Changed);
        press(&mut state, Char('/'));
        let search = render(&mut state, 120, 40);
        assert!(
            search.contains("Esc") && !search.contains("Not saved"),
            "{search}"
        );
        press(&mut state, Esc);
        let frame = render(&mut state, 120, 40);
        assert!(
            frame.contains("Not saved") && !frame.contains("private-dir"),
            "{frame}"
        );
        assert!(render(&mut state, 20, 5).contains("Not saved"));
        press(&mut state, Char('s'));
        assert_eq!(state.settings.edit, Edit::Number("2.5".into()));
        assert!(status(&state).contains("private-dir"));
    }

    #[test]
    fn a_failed_save_only_names_the_settings_key_where_it_works() {
        let tmp = tempfile::tempdir().unwrap();
        for path in [
            vec![Char('E')],
            vec![Char('U')],
            vec![Char('C')],
            vec![Down, Enter],
            vec![Char('?')],
            vec![Char('E'), Char('?')],
            vec![Down, Enter, Char('?')],
        ] {
            let mut state = file_page(&tmp.path().join("config.toml"));
            select(&mut state, "interval_seconds");
            press(&mut state, Enter);
            typed(&mut state, "2.5");
            press(&mut state, Enter);
            press(&mut state, Esc);
            for code in path {
                press(&mut state, code);
            }
            assert!(state.panel != Panel::None || state.help);
            state
                .settings
                .start_save(|_, _| Err(io::Error::other("private-dir")));
            assert_eq!(state.poll_save(0), InputResult::Changed);
            let frame = render(&mut state, 100, 24);
            let footer = frame.lines().last().unwrap();
            assert!(
                footer.contains("Not saved") && !footer.contains("Press s"),
                "{footer}"
            );
            assert!(!frame.contains("private-dir"));
            if state.help {
                assert_eq!(press(&mut state, Esc), InputResult::Changed);
            }
            if state.panel != Panel::None {
                assert_eq!(press(&mut state, Esc), InputResult::Changed);
            }
            // Closing both overlays before the next draw can also leave
            // a note that the details pane did not fit.
            let frame = render(&mut state, 100, 24);
            assert!(frame.contains("Not saved. Press s"), "{frame}");
            assert_eq!(press(&mut state, Char('s')), InputResult::Changed);
            assert!(state.settings.open && status(&state).contains("private-dir"));
            assert_eq!(state.settings.edit, Edit::Number("2.5".into()));
        }
    }

    #[test]
    fn a_narrow_panel_keeps_the_save_result_and_a_way_back() {
        let tmp = tempfile::tempdir().unwrap();
        for overlay in ['E', '?'] {
            let mut state = file_page(&tmp.path().join("config.toml"));
            press(&mut state, Enter);
            press(&mut state, Esc);
            press(&mut state, Char(overlay));
            let check = |state: &mut UiState, label: &str| {
                for width in [20, 24, 32, 38] {
                    let frame = render(state, width, 5);
                    let footer = frame.lines().last().unwrap();
                    assert!(footer.contains(label), "{footer}");
                    assert!(
                        footer.contains("Esc") || footer.contains("close"),
                        "{footer}"
                    );
                }
            };
            check(&mut state, "Saving");
            state
                .settings
                .start_save(|_, _| Err(io::Error::other("no threads")));
            assert_eq!(state.poll_save(0), InputResult::Changed);
            check(&mut state, "Not saved");
            press(&mut state, Esc);
            assert!(state.panel == Panel::None && !state.help);
        }
    }

    #[test]
    fn a_failed_deferred_quit_reveals_the_save_error_from_another_panel() {
        let tmp = tempfile::tempdir().unwrap();
        for keys in ["?", "E", "U?", "C", "uE?"] {
            let mut state = file_page(&tmp.path().join("config.toml"));
            press(&mut state, Enter);
            press(&mut state, Esc);
            for key in keys.chars() {
                press(&mut state, Char(key));
            }
            assert!(state.help || state.panel != Panel::None);
            assert_eq!(press(&mut state, Char('q')), InputResult::Changed);
            state
                .settings
                .start_save(|_, _| Err(io::Error::other("no threads")));
            assert_eq!(state.poll_save(0), InputResult::Changed);
            let frame = render(&mut state, 120, 40);
            assert!(
                frame.contains("Not saved. Press s") && !frame.contains("no threads"),
                "{frame}"
            );
            assert!(render(&mut state, 20, 5).contains("Not saved"));
            press(&mut state, Char('s'));
            assert!(state.settings.open && status(&state).contains("no threads"));
        }
    }

    #[test]
    fn a_lost_write_result_does_not_claim_success_or_quit() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = file_page(&tmp.path().join("config.toml"));
        select(&mut state, "panes.helpers");
        press(&mut state, Enter);
        press(&mut state, Esc);
        press(&mut state, Char('q'));
        state.settings.start_save(|_, _| Ok(()));
        assert_eq!(
            state.poll_save(ttam_core::demo::FROZEN_NOW_MS),
            InputResult::Changed
        );
        let dashboard = render(&mut state, 120, 40);
        assert!(dashboard.contains("Save unconfirmed"), "{dashboard}");
        assert!(render(&mut state, 20, 5).contains("Check file"));
        assert!(!state.shown.shown(Pane::Helpers));
        press(&mut state, Char('s'));
        assert!(status(&state).contains("Check the file"));
        assert!(render(&mut state, 20, 5).contains("Check file"));
    }

    #[test]
    fn a_save_result_stays_visible_over_a_usage_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = file_page(&tmp.path().join("config.toml"));
        press(&mut state, Enter);
        press(&mut state, Esc);
        press(&mut state, Char('u'));
        assert_eq!(finish_save(&mut state), InputResult::Changed);
        for (w, h) in [(20, 5), (100, 24)] {
            let frame = render(&mut state, w, h);
            assert!(frame.contains("Saved"), "{frame}");
        }
        let frame = render(&mut state, 100, 24);
        assert!(
            frame.contains("Saved: theme") && !frame.contains("live usage is off"),
            "{frame}"
        );
        press(&mut state, Char('u'));
        let frame = render(&mut state, 100, 24);
        assert!(
            frame.contains("Saved") && frame.contains("live usage is off"),
            "{frame}"
        );
    }

    #[test]
    fn a_process_result_keeps_its_space_beside_a_failing_save() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = file_page(&tmp.path().join("config.toml"));
        let now = ttam_core::demo::FROZEN_NOW_MS;
        press(&mut state, Enter);
        press(&mut state, Esc);
        press(&mut state, Char('q'));
        let warning = "could not end pid 1001";
        state.kill_finished((warning.into(), false), now);
        let frame = render(&mut state, 60, 12);
        assert!(
            frame.contains(warning) && frame.contains("Saving"),
            "{frame}"
        );
        state
            .settings
            .start_save(|_, _| Err(io::Error::other("no threads")));
        assert_eq!(state.poll_save(now), InputResult::Changed);
        let frame = render(&mut state, 60, 12);
        assert!(
            frame.contains(warning) && frame.contains("Not saved"),
            "{frame}"
        );
        assert!(render(&mut state, 32, 12).contains(warning));
    }

    #[test]
    fn opening_settings_keeps_a_new_success_but_not_an_expired_one() {
        let tmp = tempfile::tempdir().unwrap();
        for elapsed in [4_999, 5_000] {
            let mut state = file_page(&tmp.path().join("config.toml"));
            press(&mut state, Enter);
            press(&mut state, Esc);
            state.settings.start_save(run_worker);
            state.poll_save(ttam_core::demo::FROZEN_NOW_MS - elapsed);
            press(&mut state, Char('s'));
            let frame = render(&mut state, 120, 40);
            assert_eq!(frame.contains("Saved:"), elapsed < 5_000, "{frame}");
        }
    }

    #[test]
    fn help_over_settings_explains_why_quit_would_interrupt_a_save() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = file_page(&tmp.path().join("config.toml"));
        press(&mut state, Enter);
        press(&mut state, Char('?'));
        assert_eq!(press(&mut state, Char('q')), InputResult::Changed);
        for (w, h) in [(20, 5), (80, 24)] {
            let frame = render(&mut state, w, h);
            let footer = frame.lines().last().unwrap();
            assert!(
                footer.contains("quit now") && footer.contains("Saving"),
                "{frame}"
            );
        }
    }

    #[test]
    fn ignored_input_does_not_cancel_a_deferred_quit() {
        let tmp = tempfile::tempdir().unwrap();
        for (close, ignored) in [(false, Enter), (true, Char('z'))] {
            let mut state = file_page(&tmp.path().join("config.toml"));
            press(&mut state, Enter);
            if close {
                press(&mut state, Esc);
            }
            assert_eq!(press(&mut state, Char('q')), InputResult::Changed);
            assert_eq!(press(&mut state, ignored), InputResult::Ignored);
            assert_eq!(finish_save(&mut state), InputResult::Quit);
        }
    }

    #[test]
    fn returning_to_the_monitor_cancels_the_queued_quit() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = file_page(&tmp.path().join("config.toml"));
        press(&mut state, Enter);
        press(&mut state, Char('q'));
        press(&mut state, Esc);
        press(&mut state, Char('/'));
        press(&mut state, Char('q'));
        assert_eq!(state.filter, "q");
        assert_eq!(finish_save(&mut state), InputResult::Changed);
    }

    #[test]
    fn a_save_that_cannot_start_allows_retry_and_keeps_the_live_theme() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let mut state = file_page(&path);
        press(&mut state, Enter);
        state
            .settings
            .start_save(|_, _| Err(io::Error::other("no threads")));
        assert_eq!(state.poll_save(0), InputResult::Changed);
        assert!(status(&state).contains("no threads"));
        assert!(state.settings.theme.is_none());
        assert!(!path.exists());
        press(&mut state, Enter);
        assert_eq!(finish_save(&mut state), InputResult::Changed);
        assert_eq!(state.settings.theme.as_deref(), Some("dark"));
    }

    #[test]
    fn changes_are_saved_at_once_and_a_failed_save_changes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("home").join(".ttam").join("config.toml");
        let mut state = state_with(SettingsSource {
            file: ConfigFile::default(),
            save_path: Some(path.clone()),
            exists: false,
        });
        press(&mut state, Char('s'));
        let page = render(&mut state, 120, 40);
        assert!(page.contains("Not created yet"), "{page}");
        assert!(page.contains("config.toml"), "{page}");

        // The first change creates the directory and the file.
        select(&mut state, "panes.helpers");
        press(&mut state, Enter);
        assert_eq!(finish_save(&mut state), InputResult::Changed);
        assert!(status(&state).starts_with("✓ Saved"), "{}", status(&state));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[panes]\nhelpers = true\n"
        );
        assert!(state.settings.exists);

        // A file edited by hand meanwhile keeps the hand edit, and the page
        // shows the file as saved.
        let by_hand = "# by hand\n[panes]\nhelpers = true\nevents = false\n";
        fs::write(&path, by_hand).unwrap();
        select(&mut state, "layout.two_columns_width");
        press(&mut state, Right);
        assert_eq!(finish_save(&mut state), InputResult::Changed);
        assert!(status(&state).starts_with("✓ Saved"), "{}", status(&state));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(by_hand), "{text}");
        assert!(text.contains("two_columns_width = 160"), "{text}");
        assert_eq!(state.settings.text, text);
        assert!(!state.settings.values.layout.panes.events);

        // A file that no longer parses is not written, and nothing changes.
        let broken = "theme = [\n";
        fs::write(&path, broken).unwrap();
        select(&mut state, "panes.plan");
        press(&mut state, Enter);
        assert_eq!(finish_save(&mut state), InputResult::Changed);
        assert!(state.layout.panes.plan);
        assert!(state.settings.values.layout.panes.plan);
        assert!(status(&state).contains("Not saved"), "{}", status(&state));
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);
        let page = render(&mut state, 80, 24);
        assert!(page.contains("Not saved"), "{page}");

        // A restart-only setting says so once saved.
        fs::write(&path, "").unwrap();
        select(&mut state, "usage.live");
        press(&mut state, Enter);
        assert_eq!(finish_save(&mut state), InputResult::Changed);
        assert!(status(&state).contains("applies at the next start"));

        // A save error gives its cause before the long path.
        let blocker = tmp.path().join("blocker");
        fs::write(&blocker, "").unwrap();
        let deep = blocker
            .join("x".repeat(80))
            .join(".ttam")
            .join("config.toml");
        let mut state = state_with(SettingsSource {
            file: ConfigFile::default(),
            save_path: Some(deep),
            exists: false,
        });
        press(&mut state, Char('s'));
        select(&mut state, "panes.helpers");
        press(&mut state, Enter);
        assert_eq!(finish_save(&mut state), InputResult::Changed);
        let text = status(&state);
        let cause = text.find("os error").expect("the cause");
        // Windows fails creating the directory, Linux already reading the file.
        let context = text.find("(Cannot").expect("the context");
        assert!(cause < context, "{text}");
        let page = render(&mut state, 80, 24);
        assert!(page.contains("os error"), "{page}");
    }

    #[test]
    fn saving_keeps_the_file_comments() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let text =
            "# synthetic\ntheme = 'light' # mine\n\n[layout]\n# wide\ntwo_columns_width = 170\n";
        fs::write(&path, text).unwrap();
        let mut state = state_with(SettingsSource {
            file: ConfigFile {
                origin: ConfigOrigin::Explicit,
                text: text.into(),
            },
            save_path: Some(path.clone()),
            exists: true,
        });
        press(&mut state, Char('s'));
        assert!(render(&mut state, 80, 24).contains("Given with --config"));
        select(&mut state, "theme");
        press(&mut state, Enter);
        assert_eq!(finish_save(&mut state), InputResult::Changed);
        assert_eq!(state.settings.theme.as_deref(), Some("ansi"));
        select(&mut state, "layout.two_columns_width");
        press(&mut state, Right);
        assert_eq!(finish_save(&mut state), InputResult::Changed);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# synthetic\ntheme = \"ansi\" # mine\n\n[layout]\n# wide\ntwo_columns_width = 180\n"
        );
    }

    #[test]
    fn theme_and_layout_apply_to_the_running_view() {
        let mono = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
        let mut ctx = export::context(Palette::Dark, LiveUsage::default());
        let mut auto = Some(Detected {
            palette: Palette::Dark,
            reason: "start",
        });
        for (theme, palette) in [
            ("light", Palette::Light),
            ("ansi", Palette::Ansi),
            ("auto", Palette::Dark),
            ("dark", Palette::Dark),
        ] {
            apply_theme(&mut ctx, theme, &mut auto);
            // auto reuses the start's detection, which already saw NO_COLOR.
            let expected = if mono && theme != "auto" {
                Palette::Mono
            } else {
                palette
            };
            assert_eq!(ctx.theme.palette, expected, "{theme}");
        }
        apply_theme(&mut ctx, "auto", &mut auto);
        assert_eq!(ctx.theme_reason, "start");

        // EVENTS moved to the top shows above the session table at once.
        let mut state = opened();
        select(&mut state, "layout.order");
        press(&mut state, Enter);
        press(&mut state, End);
        for _ in 0..2 {
            press(&mut state, Up);
        }
        for _ in 0..3 {
            press(&mut state, Char('K'));
        }
        press(&mut state, Enter);
        assert_eq!(state.layout.order[0], Pane::Events);
        press(&mut state, Esc);
        let page = render(&mut state, 120, 40);
        let row = |needle: &str| page.lines().position(|line| line.contains(needle));
        assert!(row("EVENTS") < row("STATE"), "{page}");

        // A pane turned off by default leaves the view at once.
        press(&mut state, Char('s'));
        select(&mut state, "panes.events");
        press(&mut state, Enter);
        press(&mut state, Esc);
        let page = render(&mut state, 120, 40);
        assert!(!page.contains("EVENTS"), "{page}");
    }

    #[test]
    fn every_setting_and_mode_renders_at_review_sizes() {
        let tmp = tempfile::tempdir().unwrap();
        let source = SettingsSource {
            file: ConfigFile::default(),
            save_path: Some(tmp.path().join("config.toml")),
            exists: false,
        };
        for (w, h) in [(60, 20), (80, 24), (120, 40)] {
            for (index, def) in DEFS.iter().enumerate() {
                let mut state = state_with(source.clone());
                press(&mut state, Char('s'));
                state.settings.selected = index;
                let page = render(&mut state, w, h);
                for line in page.lines() {
                    assert_eq!(tw(line), w as usize, "{w}x{h} {}\n{page}", def.key);
                }
                assert!(
                    page.contains(def.key.as_str()),
                    "{w}x{h} {}\n{page}",
                    def.key
                );
                assert!(page.contains("SETTINGS"), "{page}");
                assert!(page.contains("File  "), "{page}");
                // Start each kind of edit and check its row stays in view.
                press(&mut state, Enter);
                let page = render(&mut state, w, h);
                assert!(
                    page.contains(def.key.as_str()),
                    "{w}x{h} {} editing\n{page}",
                    def.key
                );
                match def.kind {
                    Kind::Number { .. } | Kind::Path => assert!(page.contains('▏'), "{page}"),
                    Kind::List => assert!(page.contains("› 1"), "{page}"),
                    _ => {}
                }
            }
        }
        // Short and narrow bodies never panic and keep every line in bounds.
        for (w, h) in [(20, 4), (24, 6), (30, 8), (40, 12), (60, 10)] {
            let mut state = state_with(source.clone());
            press(&mut state, Char('s'));
            press(&mut state, End);
            let page = render(&mut state, w, h);
            assert_eq!(page.lines().count(), h as usize);
        }
    }

    #[test]
    fn footer_and_help_name_the_settings_key() {
        let mut state = state_with(SettingsSource::default());
        let page = render(&mut state, 160, 40);
        let footer = page.lines().last().unwrap().to_owned();
        assert!(footer.contains("s  settings"), "{footer}");
        let help: String = help_lines(&export::context(Palette::Dark, LiveUsage::default()), 70)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(help.contains("settings"), "{help}");
        press(&mut state, Char('s'));
        let page = render(&mut state, 80, 24);
        let footer = page.lines().last().unwrap().to_owned();
        assert!(footer.contains("close"), "{footer}");
    }
}
