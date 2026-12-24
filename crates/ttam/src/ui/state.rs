//! What the user did to the view: the selection, the filter, the panels and the
//! keys that change them.

use super::{
    ViewContext,
    dashboard::key_note,
    details, events, pauses, projects, resources,
    settings::SettingsPage,
    start_kill,
    table::Window,
    text::{Spinner, line_of},
    theme::{Role, Theme},
    view::{View, matching_agent},
};
use crate::config::{LayoutSettings, Pane, Panes};
use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{Terminal, backend::Backend, layout::Size, text::Line};
use std::{
    io::{self, Write},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use ttam_core::model::Snapshot;
use ttam_core::platform::Stop;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Panel {
    #[default]
    None,
    Details,
    Events,
    Pauses,
    Usage,
    Coverage,
    Resources(resources::Order),
    Projects(projects::Order),
}

pub(super) fn page_step(height: usize) -> usize {
    height.saturating_sub(1).max(1)
}

#[derive(Debug)]
pub(super) enum Scroll {
    Home,
    End,
    Up,
    Down,
    PageUp,
    PageDown,
}

#[derive(Debug, Default)]
pub(super) struct PanelScroll {
    pub(super) start: usize,
    lines_shown: Option<usize>,
    /// Whether the last frame had more lines than fit.
    pub(super) overflows: bool,
    pub(super) pending: Vec<Scroll>,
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
    pub(super) fn advance(&mut self, total: usize, height: usize) -> bool {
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

    pub(super) fn window(&mut self, total: usize, height: usize) -> Window {
        self.advance(total, height);
        let start = self.start;
        let end = (start + height).min(total);
        self.lines_shown = Some(end - start);
        self.overflows = total > height;
        Window {
            sticky: None,
            start,
            end,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct UiState {
    /// The selected session. Nothing is selected at start. The dashboard
    /// shows DETAILS while a session is selected.
    pub(super) selected_id: Option<String>,
    pub(super) filter: String,
    pub(super) searching: bool,
    /// The configured layout. The settings page may replace it at run time.
    pub(super) layout: LayoutSettings,
    /// Panes shown in this session. The toggle keys change it.
    pub(super) shown: Panes,
    /// A pane just turned on, or DETAILS after a first selection. The next
    /// frame says so if it does not fit.
    pub(super) fit_check: Option<Pane>,
    /// A pane notice, longest form first, and when to forget it.
    /// A hint never displaces an action's result in the footer.
    pub(super) pane_hint: Option<(Pane, Vec<String>, u64)>,
    /// Panes the last frame placed, by `Pane as usize`. None before the
    /// first frame and on screens that do not place panes.
    pub(super) placed: Option<[bool; 6]>,
    /// Whether the last frame drew account usage: PLAN, a group line with
    /// usage or USAGE. Each place that draws usage sets it.
    pub(super) usage_drawn: bool,
    /// The spinners that the last frame shows.
    pub(super) spinners: Vec<Spinner>,
    pub(super) help: bool,
    pub(super) help_scroll: PanelScroll,
    pub(super) panel: Panel,
    pub(super) panel_scroll: PanelScroll,
    pub(super) details: details::Reading,
    pub(super) events: events::Cursor,
    pub(super) pauses: pauses::Cursor,
    pub(super) projects: projects::Cursor,
    pub(super) resources: resources::Cursor,
    /// Whether the table shows what its rows did in the last hour.
    pub(super) timeline: bool,
    /// First visible table row (group rows count).
    pub(super) offset: usize,
    /// Visible table data lines in the last frame.
    pub(super) viewport: usize,
    /// Process warnings and outcomes take precedence over other notices.
    pub(super) message: Option<(String, u64, Role)>,
    /// Until when the dashboard's footer answers `w` with that no session
    /// calls. It goes sooner once one does or another hint takes its place.
    pub(super) none_calls: Option<u64>,
    pub(super) usage_hint: Option<(String, u64)>,
    /// The settings page (`s`).
    pub(super) settings: SettingsPage,
    /// The kill confirmation (`x`), while it is open.
    pub(super) kill: Option<KillDialog>,
    pub(super) visible: Visible,
    /// A confirmed kill, for the event loop to run off the UI thread.
    pub(super) kill_request: Option<KillDialog>,
    /// A started kill has not reported its result yet.
    pub(super) kill_running: bool,
    /// Synthetic data: confirming a kill does nothing.
    pub(super) demo: bool,
    /// Ring the terminal's bell when a session starts to wait or fails.
    pub(super) bell: bool,
    /// That of the last snapshot.
    calls: u64,
    /// This monitor's PID and ancestors. They are never kill targets.
    /// Unset until read, or when the process tree could not be read.
    pub(super) lineage: Arc<OnceLock<Vec<u32>>>,
    /// Whether the platform can stop a process gracefully.
    pub(super) graceful: bool,
}

/// A resize can erase the whole frame even when its only notification
/// reports the original dimensions. Invalidate all input cutoffs together.
#[derive(Debug, Default)]
pub(super) struct Visible {
    pub(super) size: Option<Size>,
    pub(super) controls: Option<Exposure>,
    pub(super) confirmation: Option<Exposure>,
}

/// Present only while visible. The first completed write starts the clock.
#[derive(Debug, Default)]
pub(super) struct Exposure {
    pub(super) since: Option<Instant>,
}

pub(super) const MIN_WIDTH: u16 = 20;

pub(super) fn minimum(size: Size) -> bool {
    size.width < MIN_WIDTH || size.height < 5
}

/// The kill confirmation: the target as resolved and how it would stop.
#[derive(Debug, Clone)]
pub(super) struct KillDialog {
    pub(super) target: ttam_core::kill::Target,
    pub(super) stop: Stop,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum InputResult {
    Ignored,
    Changed,
    Quit,
}

pub(super) struct KeyContext<'a> {
    pub(super) view: &'a ViewContext,
    pub(super) refresh: Option<&'a AtomicBool>,
    pub(super) at_ms: u64,
}

/// A pane's name as its card title spells it, for messages.
pub(super) fn pane_title(pane: Pane) -> String {
    pane.name().to_uppercase()
}

impl UiState {
    #[cfg(test)]
    pub(super) fn new() -> Self {
        Self::with_layout(LayoutSettings::default())
    }

    pub(super) fn with_layout(layout: LayoutSettings) -> Self {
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
    pub(super) fn select(&mut self, id: Option<String>) {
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
    /// wait for you or failed between the last snapshot and the new one, `now`.
    pub(super) fn ring(&mut self, now: &Snapshot, terminal: &mut impl Write) -> io::Result<()> {
        let before = std::mem::replace(&mut self.calls, now.calls);
        if self.bell && now.calls > before {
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
    pub(super) fn start_kill_request(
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
    pub(super) fn kill_finished(&mut self, (brief, ok): (String, bool), at_ms: u64) {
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
            self.pane_hint = Some((
                pane,
                vec![format!("{} hidden", pane_title(pane))],
                at_ms + 3_000,
            ));
        }
    }

    fn page(&self) -> isize {
        page_step(self.viewport) as isize
    }

    pub(super) fn reconcile_selection(&mut self, snapshot: &Snapshot, at_ms: u64) {
        let Some(id) = &self.selected_id else { return };
        if matching_agent(snapshot, id, &self.filter, at_ms).is_some() {
            return;
        }
        self.select(None);
        if self.panel == Panel::Details {
            self.panel = Panel::None;
        }
    }

    pub(super) fn reconcile(&mut self, snapshot: &Snapshot, at_ms: u64) {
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

    /// Select the next session down the table that waits for you, or that
    /// failed where none waits, and after the last one the first.
    fn next_calling(&mut self, snapshot: &Snapshot, at_ms: u64) {
        let view = View::build(snapshot, &self.filter, at_ms);
        let selected = view
            .selectable()
            .find(|(_, id)| self.selected_id.as_deref() == Some(id))
            .map(|(row, _)| row);
        let next = view.calling().and_then(|shown| {
            view.shown_as(shown)
                .find(|&(row, _)| Some(row) > selected)
                .or_else(|| view.shown_as(shown).next())
        });
        if let Some((_, id)) = next {
            self.select(Some(id.into()));
        } else {
            self.usage_hint = None;
            self.pane_hint = None;
            // An earlier key may still wait for the next frame to give its note.
            self.fit_check = None;
            self.none_calls = Some(at_ms + 5_000);
        }
    }

    /// Whether a press goes to the dashboard: no filter, panel, settings,
    /// help or dialog takes it.
    pub(super) fn on_dashboard(&self) -> bool {
        let covered = self.help || self.settings.open || self.kill.is_some();
        !covered && !self.searching && self.panel == Panel::None
    }

    /// The key that shows all of a pane `width` wide, for its lower border,
    /// while a press does so.
    pub(super) fn pane_key<'a>(&self, t: Theme, key: &str, what: &str, width: u16) -> Line<'a> {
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

    pub(super) fn taking_text(&self) -> bool {
        !self.help && (self.searching || (self.settings.open && self.settings.typing()))
    }

    pub(super) fn open_help(&mut self) {
        self.help = true;
        self.help_scroll = PanelScroll::default();
    }

    fn open_panel(&mut self, panel: Panel) {
        self.details = details::Reading::default();
        if !matches!(
            (self.panel, panel),
            (Panel::Resources(_), Panel::Resources(_))
        ) {
            self.resources = resources::Cursor::default();
        }
        if !matches!(
            (self.panel, panel),
            (Panel::Projects(_), Panel::Projects(_))
        ) {
            self.projects = projects::Cursor::default();
        }
        if !matches!(
            (self.panel, panel),
            (Panel::Events, Panel::Pauses) | (Panel::Pauses, Panel::Events)
        ) {
            self.panel_scroll = PanelScroll::default();
            self.events = events::Cursor::default();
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

    pub(super) fn terminal_event<B: Backend>(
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

    pub(super) fn resized(&mut self) {
        self.visible = Visible::default();
    }

    pub(super) fn check_size(&mut self, size: Size) -> bool {
        if self.visible.size == Some(size) {
            return false;
        }
        self.resized();
        true
    }

    pub(super) fn presented(&mut self, at: Instant) {
        for shown in [&mut self.visible.controls, &mut self.visible.confirmation]
            .into_iter()
            .flatten()
        {
            shown.since.get_or_insert(at);
        }
    }

    pub(super) fn key(
        &mut self,
        key: KeyEvent,
        snapshot: &Snapshot,
        keys: &KeyContext<'_>,
    ) -> InputResult {
        self.received_key(key, snapshot, keys, Instant::now())
    }

    pub(super) fn received_key(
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
                    self.filter = line_of(&self.filter);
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
                KeyCode::Enter if self.panel == Panel::Events => {
                    let view = View::build(snapshot, &self.filter, at_ms);
                    if let Some(id) = self.events.session(&view, self.demo) {
                        self.select(Some(id.to_owned()));
                        self.panel = Panel::None;
                    }
                }
                KeyCode::Enter
                    if matches!(self.panel, Panel::Projects(_) | Panel::Resources(_)) =>
                {
                    let view = View::build(snapshot, &self.filter, at_ms);
                    let agent = match self.panel {
                        Panel::Projects(_) => self.projects.enter(&view),
                        _ => self.resources.enter(&view),
                    };
                    if let Some(id) = agent {
                        self.select(Some(id));
                        self.panel = Panel::None;
                    }
                }
                KeyCode::Esc
                    if matches!(self.panel, Panel::Projects(_)) && self.projects.sessions() =>
                {
                    self.projects.back();
                }
                KeyCode::Esc
                    if matches!(self.panel, Panel::Resources(_)) && self.resources.inside() =>
                {
                    self.resources.back()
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
                KeyCode::Char('P') if matches!(self.panel, Panel::Projects(_)) => {
                    self.panel = Panel::None;
                }
                KeyCode::Tab | KeyCode::BackTab => {
                    self.open_panel(match self.panel {
                        Panel::Events => Panel::Pauses,
                        Panel::Pauses => Panel::Events,
                        Panel::Resources(order) if !self.resources.inside() => {
                            Panel::Resources(order.other())
                        }
                        Panel::Projects(order) => {
                            let back = key.code == KeyCode::BackTab
                                || key.modifiers.contains(KeyModifiers::SHIFT);
                            Panel::Projects(if back { order.previous() } else { order.next() })
                        }
                        _ => return InputResult::Ignored,
                    });
                }
                KeyCode::Char('u') => self.request_refresh(keys),
                code if matches!(self.panel, Panel::Projects(_) | Panel::Resources(_)) => {
                    let Some(step) = Scroll::from_key(code) else {
                        return InputResult::Ignored;
                    };
                    let view = View::build(snapshot, &self.filter, at_ms);
                    match self.panel {
                        Panel::Projects(order) => {
                            self.projects.step(&view, self.visible.size, order, step)
                        }
                        Panel::Resources(order) => {
                            self.resources.step(&view, self.visible.size, order, step)
                        }
                        _ => unreachable!(),
                    }
                }
                code if matches!(self.panel, Panel::Events | Panel::Pauses) => {
                    let Some(step) = Scroll::from_key(code) else {
                        return InputResult::Ignored;
                    };
                    let view = View::build(snapshot, &self.filter, at_ms);
                    let (size, demo) = (self.visible.size, self.demo);
                    match self.panel {
                        Panel::Events => self.events.step(&view, size, step, demo),
                        _ => self.pauses.step(&view, size, step, demo),
                    }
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
            KeyCode::Char('w') => self.next_calling(snapshot, at_ms),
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
            KeyCode::Char('P') => self.open_panel(Panel::Projects(projects::Order::Worked)),
            KeyCode::Char('s') => self.open_settings(at_ms),
            KeyCode::Char('x') => self.open_kill(snapshot, Stop::Graceful, at_ms),
            KeyCode::Char('X') => self.open_kill(snapshot, Stop::Forced, at_ms),
            KeyCode::Char('?') => self.open_help(),
            _ => return InputResult::Ignored,
        }
        InputResult::Changed
    }
}
