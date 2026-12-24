//! Saving a change: the write that runs beside the page, its outcome and what
//! the page and the running view do with it.

use super::{DEFS, Edit, SettingsPage};
use crate::config::{self, SettingValue};
use crate::ui::{
    state::{InputResult, Panel, UiState},
    theme::Role,
};
use anyhow::{Context as _, Result};
use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender},
};

/// One accepted edit. Only the live event loop starts the write. Drawing
/// and handling keys can continue even when the file system stops answering.
#[derive(Debug)]
pub(super) struct Saving {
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
pub(super) enum Notice {
    Saved(String),
    Error(String),
    Unconfirmed,
    Info(String, Role),
}

impl Notice {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Saved(_) => "Saved",
            Self::Error(_) => "Not saved",
            Self::Unconfirmed => "Check file",
            Self::Info(..) => "auto-save",
        }
    }

    pub(super) fn details(&self) -> (&str, Role) {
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
    pub(super) fn notice(&self) -> String {
        let key = &DEFS[self.selected].key;
        if self.quit {
            format!("Saving {key} before exit. Press q again to quit now.")
        } else {
            format!("Saving {key}…")
        }
    }
}

/// Error text on one line: TOML errors span several.
pub(super) fn one_line(text: &str) -> String {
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

impl SettingsPage {
    pub(in crate::ui) fn saving(&self) -> bool {
        self.saving.is_some()
    }

    pub(in crate::ui) fn start_save(&mut self, spawn: crate::confirm::Spawn) {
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

    pub(in crate::ui) fn footer_notice(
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

    pub(in crate::ui) fn quitting(&self) -> bool {
        self.saving.as_ref().is_some_and(|save| save.quit)
    }

    /// A fast q after accepting an edit should leave the change on disk.
    /// Another q need never wait for the disk.
    pub(in crate::ui) fn quit_during_save(&mut self) -> Option<InputResult> {
        let save = self.saving.as_mut()?;
        Some(if std::mem::replace(&mut save.quit, true) {
            InputResult::Quit
        } else {
            InputResult::Changed
        })
    }

    pub(in crate::ui) fn cancel_quit(&mut self) {
        if let Some(save) = &mut self.saving {
            save.quit = false;
        }
    }
}

impl UiState {
    pub(super) fn commit(&mut self, value: Option<SettingValue>, draft: Edit) {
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

    pub(in crate::ui) fn poll_save(&mut self, at_ms: u64) -> InputResult {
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

    pub(super) fn finish_write(&mut self) -> Option<&Notice> {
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
        let key = &def.key;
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
        page.status = Some(match (&page.source.save_path, def.live.is_some()) {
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
        if let Some(apply) = &def.live {
            apply(self, &values);
        }
        let page = &mut self.settings;
        page.exists = saved.exists;
        page.text = saved.text;
        page.values = values;
    }
}
