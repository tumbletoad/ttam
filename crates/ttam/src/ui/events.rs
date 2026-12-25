//! EVENTS opened with `E`: every event, and the way from one to its session.

use super::{
    ViewContext,
    cards::{event_segs, sorted_events},
    panels::{
        Picker, ScrollTitle, draw_scroll_panel, mark_picked, panel_area, panel_table_width,
        scroll_area,
    },
    pauses::Heading,
    state::{PanelScroll, Scroll, UiState},
    text::{Align, fit, put, seg, tw},
    theme::Role,
    view::View,
};
use ratatui::{
    buffer::Buffer,
    layout::{Rect, Size},
    text::Line,
};
use ttam_core::model::Event;

/// New events push the others down, so a place in the list does not identify
/// the one the reader picked.
#[derive(Default, Debug)]
pub(super) struct Cursor {
    picked: Option<Choice>,
    page: Picker,
}

/// A session has at most one event in a collection.
#[derive(Debug, PartialEq)]
struct Choice {
    row: Option<String>,
    /// Its date. The demo recreates every event at the same age on each
    /// pass, so there it is the age.
    at: u64,
}

impl Choice {
    fn of(event: &Event, view: &View<'_>, demo: bool) -> Self {
        Self {
            row: event.row_id.clone(),
            at: if demo {
                view.s.captured_at_ms.saturating_sub(event.at_ms)
            } else {
                event.at_ms
            },
        }
    }
}

fn shown<'a>(view: &View<'a>) -> Vec<&'a Event> {
    let mut events = sorted_events(view.s);
    events.truncate(ttam_core::collector::TERMINAL_EVENTS);
    events
}

impl Cursor {
    fn locate(&self, events: &[&Event], view: &View<'_>, demo: bool) -> Option<usize> {
        let picked = self.picked.as_ref()?;
        events
            .iter()
            .position(|event| Choice::of(event, view, demo) == *picked)
    }

    /// The row that Enter goes to, while the list has the event and the table
    /// the row.
    pub(super) fn session<'a>(&self, view: &View<'a>, demo: bool) -> Option<&'a str> {
        let events = shown(view);
        let event = events[self.locate(&events, view, demo)?];
        let row = event.row_id.as_deref()?;
        view.selectable().map(|(_, id)| id).find(|id| *id == row)
    }

    pub(super) fn step(&mut self, view: &View<'_>, size: Option<Size>, step: Scroll, demo: bool) {
        let events = shown(view);
        if events.is_empty() {
            return;
        }
        let picked = self.locate(&events, view, demo);
        let next = self.page.step(view, size, 0, events.len(), picked, step);
        self.picked = Some(Choice::of(events[next], view, demo));
    }
}

pub(super) fn draw(
    buf: &mut Buffer,
    body: Rect,
    view: &View<'_>,
    state: &mut UiState,
    ctx: &ViewContext,
    compact: bool,
) {
    let t = ctx.theme;
    let events = shown(view);
    let picked = state.events.locate(&events, view, state.demo);
    let lines = events.len().max(1);
    let rect = panel_area(buf, body, view, state, ctx, compact, lines, false);
    let title = ScrollTitle::History(Heading::Events(events.len()));
    let width = usize::from(panel_table_width(body.width));
    if events.is_empty() {
        let none = seg("No starts or exits since TTAM opened.", t.s(Role::Shade));
        let none = [Line::from(fit(vec![none], width, Align::Left))];
        return draw_scroll_panel(buf, rect, title, &none, &mut PanelScroll::default(), t);
    }
    let segs = event_segs(&events, view.at_ms, t, state.layout.spacing.into(), width);
    let window = |n, h| state.events.page.window(n, h, picked);
    let (area, win) = scroll_area(buf, rect, title, &[], events.len(), window, t);
    for (row, segs) in (win.start..win.end).zip(&segs[win.start..win.end]) {
        let y = area.y + (row - win.start) as u16;
        put(buf, area.x, y, width, segs.clone(), Align::Left);
        if picked == Some(row) {
            mark_picked(buf, rect, area, y, tw(&segs[0].text), t);
        }
    }
}
