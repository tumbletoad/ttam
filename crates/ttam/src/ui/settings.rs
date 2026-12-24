//! The settings page (`s`): every setting of the configuration file with its
//! key, value, description and default. A change applies to the running view
//! where it can once saved through [`crate::config::save_setting`], which
//! keeps the file's comments and layout.

mod draw;
mod list;
mod save;
#[cfg(test)]
mod tests;

use super::{
    state::{InputResult, UiState},
    theme::Role,
};
use crate::config::{Config, ConfigFile, FileSettings, SettingValue};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
pub(super) use draw::draw_settings;
use list::{DEFS, Def, Kind};
use save::{Notice, Saving, one_line};
use std::path::PathBuf;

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
                if matches!(def.kind, Kind::ReadOnly) {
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
        let value = def.value(&self.settings.values);
        match (def.kind, value) {
            (Kind::Bool, SettingValue::Bool(on)) => {
                self.commit(Some(SettingValue::Bool(!on)), Edit::None);
            }
            (Kind::Choice(..), _) => {
                if let Some((_, written)) = def.next_choice(&self.settings.values) {
                    self.commit(written, Edit::None);
                }
            }
            (Kind::Number { .. }, _) => {
                let number = def.number(&self.settings.values);
                self.settings.edit = Edit::Number(number.to_string());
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
        let current = def.number(&self.settings.values);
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
}
