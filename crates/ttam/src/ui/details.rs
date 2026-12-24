//! Browse full DETAILS in table order. Lines wrap differently even for two
//! sessions on the same host, so follow a field by its section and label.

use super::{
    ViewContext,
    dashboard::{bottom_note, card_title, panel_body},
    panels::{ScrollTitle, draw_scroll_panel, panel_rects, panel_table_width},
    session::{detail_sections, wrapped_field},
    state::{PanelScroll, Scroll, UiState},
    text::{Seg, line_of, seg, truncate, tw, width_of},
    theme::{Role, Theme},
    timeline,
    view::View,
};
use ratatui::{
    buffer::Buffer,
    layout::{Rect, Size},
    text::{Line, Span},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Place {
    section: &'static str,
    label: Option<&'static str>,
    occurrence: usize,
}

/// What to keep in view across a shorter page or a missing field.
#[derive(Clone, Copy, Debug, Default)]
enum Anchor {
    #[default]
    Top,
    Bottom,
    /// A wrapped line, or -1 on the blank before a section heading.
    Field(Place, isize),
}

#[derive(Debug, Default)]
pub(super) struct Reading {
    anchor: Anchor,
    /// A resize can arrive before a scroll key gets its first draw.
    pub(super) queued_at: Option<Size>,
}

struct Page {
    lines: Vec<Line<'static>>,
    fields: Vec<(Place, std::ops::Range<usize>)>,
}

impl Page {
    fn new(view: &View<'_>, index: usize, ctx: &ViewContext, width: u16) -> Self {
        let mut lines = Vec::new();
        let mut fields = Vec::new();
        let mut sections = detail_sections(view, index, ctx, view.at_ms, None);
        sections.push(timeline::details(view, index));
        for section in sections {
            if !lines.is_empty() {
                lines.push(Line::default());
            }
            let heading = Place {
                section: section.title,
                label: None,
                occurrence: 0,
            };
            let start = lines.len();
            lines.push(Line::styled(section.title, ctx.theme.bold(Role::Subtle)));
            fields.push((heading, start..lines.len()));
            for (i, f) in section.fields.iter().enumerate() {
                // In particular, RESOURCES AND USAGE may have several notes.
                let occurrence = section.fields[..i]
                    .iter()
                    .filter(|p| p.label == f.label)
                    .count();
                let place = Place {
                    label: Some(f.label),
                    occurrence,
                    ..heading
                };
                let start = lines.len();
                lines.extend(wrapped_field(f, width as usize, ctx.theme));
                fields.push((place, start..lines.len()));
            }
        }
        Self { lines, fields }
    }

    fn anchor(&self, reading: &Reading) -> Option<usize> {
        let (target, offset) = match reading.anchor {
            Anchor::Top => return Some(0),
            Anchor::Bottom => return Some(self.lines.len()),
            Anchor::Field(place, offset) => (place, offset),
        };
        if let Some((_, span)) = self.fields.iter().find(|(place, _)| *place == target) {
            return Some(
                span.start
                    .saturating_add_signed(offset)
                    .min(span.end.saturating_sub(1)),
            );
        }
        self.fields
            .iter()
            .find(|(place, _)| place.section == target.section)
            .map(|(_, span)| span.start)
    }

    fn position(&self, state: &mut UiState, height: u16) {
        let height = usize::from(height);
        let reading = &mut state.details;
        let scroll = &mut state.panel_scroll;
        reading.queued_at = None;
        if let Some(line) = self.anchor(reading) {
            scroll.start = line.min(self.lines.len().saturating_sub(height));
        }
        // On a page that fits, only End chooses the bottom. A field that
        // was clamped there by the layout still belongs to the reader.
        let end = matches!(scroll.pending.first(), Some(Scroll::End));
        if scroll.pending.is_empty() || !scroll.advance(self.lines.len(), height) {
            return;
        }
        if scroll.start + height >= self.lines.len() && (end || scroll.start > 0) {
            reading.anchor = Anchor::Bottom;
        } else if let Some((place, span)) =
            self.fields.iter().find(|(_, span)| span.end > scroll.start)
        {
            reading.anchor = Anchor::Field(*place, scroll.start as isize - span.start as isize);
        }
    }
}

/// Finish a scroll in the layout it belonged to, before changing
/// sessions or reflowing the text in a different window.
fn finish_scroll(state: &mut UiState, view: &View<'_>, index: usize, ctx: &ViewContext) {
    if let Some(size) = state.details.queued_at {
        let content = panel_rects(panel_body(Rect::new(0, 0, size.width, size.height))).1;
        let page = Page::new(view, index, ctx, content.width);
        page.position(state, content.height);
    }
}

pub(super) fn switch(state: &mut UiState, view: &View<'_>, index: usize, ctx: &ViewContext) {
    finish_scroll(state, view, index, ctx);
    // A different session starts at the field's label, even if its value
    // wraps differently. Page keys now use the new session's dimensions.
    if let Anchor::Field(_, offset) = &mut state.details.anchor {
        *offset = 0;
    }
    state.panel_scroll = PanelScroll::default();
}

pub(super) struct Heading {
    name: String,
    position: usize,
    total: usize,
    filtered: bool,
}

impl Heading {
    /// Reserve the widest line range this page can show. Scrolling or
    /// growing taller must not shorten the hint as the numbers change.
    pub(super) fn fit(
        self,
        t: Theme,
        width: u16,
        rows: usize,
        bordered: bool,
    ) -> (Vec<Seg>, Option<Line<'static>>) {
        let mut title = card_title(t, "DETAILS", Some(self.name));
        if self.total < 2 {
            return (title, None);
        }
        let current = self.position;
        let total = self.total;
        let what = if self.filtered { "match" } else { "session" };
        let spare = if bordered {
            let range = bottom_note(t, format!("{rows}–{rows} of {rows} ↕"));
            (usize::from(panel_table_width(width)) + 2).saturating_sub(range.width())
        } else {
            let range = format!("{rows}–{rows}/{rows}");
            usize::from(width).saturating_sub(width_of(&title) + tw(&range) + 1)
        };
        let arrow = t.bold(Role::Bright);
        for (label, gap) in [
            (format!("{what} {current} of {total}"), " "),
            (format!("{current}/{total}"), ""),
            (String::new(), ""),
        ] {
            let mut hint = Vec::new();
            if current > 1 {
                hint.push(seg(format!("←{gap}"), arrow));
            }
            if !label.is_empty() {
                hint.push(seg(label, t.s(Role::Dim)));
            }
            if current < total {
                hint.push(seg(format!("{gap}→"), arrow));
            }
            if width_of(&hint) + 3 > spare {
                continue;
            }
            if bordered {
                let mut spans = vec![Span::raw(" ")];
                spans.extend(hint.into_iter().map(|s| Span::styled(s.text, s.style)));
                spans.push(Span::raw(" "));
                return (title, Some(Line::from(spans)));
            }
            title.push(seg(" · ", t.s(Role::Dim)));
            title.extend(hint);
            break;
        }
        (title, None)
    }
}

pub(super) fn draw(
    buf: &mut Buffer,
    body: Rect,
    view: &View<'_>,
    state: &mut UiState,
    ctx: &ViewContext,
) {
    let Some((position, (_, agent))) = view
        .selectable_agents()
        .enumerate()
        .find(|(_, (_, a))| Some(&view.s.agents[a.index].id) == state.selected_id.as_ref())
    else {
        return;
    };
    let heading = Heading {
        name: truncate(&line_of(&view.s.agents[agent.index].name), 40),
        position: position + 1,
        total: view.match_count(),
        filtered: !state.filter.trim().is_empty(),
    };
    let content = panel_rects(body).1;
    if state.details.queued_at != state.visible.size {
        finish_scroll(state, view, agent.index, ctx);
    }
    let page = Page::new(view, agent.index, ctx, content.width);
    page.position(state, content.height);
    draw_scroll_panel(
        buf,
        body,
        ScrollTitle::Details(heading),
        &page.lines,
        &mut state.panel_scroll,
        ctx.theme,
    );
}
