//! The panels that show one thing in full over the table, and how they scroll.

use super::{
    ViewContext,
    cards::{coverage_detail_lines, coverage_title},
    dashboard::{bottom_note, card_block, card_inner, card_title, compact_layout, panel_body},
    details, events, pauses,
    plan::details::usage_detail_lines,
    projects,
    session::{header_rows, panel_split},
    state::{Panel, PanelScroll, Scroll, UiState, page_step},
    table::{Window, draw_table, scroll_note},
    text::{Align, Seg, put, put_line, seg, tw, width_of},
    theme::{Role, Theme},
    view::View,
};
use ratatui::{
    buffer::Buffer,
    layout::{Rect, Size},
    text::Line,
    widgets::Widget,
};

const PANEL_BORDER_AT: u16 = 24;
const PANEL_MARGIN_AT: u16 = 40;

/// The border, when it fits, and the space to wrap the content in.
pub(super) fn panel_rects(body: Rect) -> (Option<Rect>, Rect) {
    if body.width >= PANEL_BORDER_AT && body.height >= 5 {
        let margin = u16::from(body.width >= PANEL_MARGIN_AT);
        let outer = Rect::new(
            body.x + margin,
            body.y,
            body.width - 2 * margin,
            body.height,
        );
        (Some(outer), card_inner(outer))
    } else {
        let content = Rect::new(
            body.x,
            body.y + 1,
            body.width,
            body.height.saturating_sub(1),
        );
        (None, content)
    }
}

/// Give a table the same columns at every height. Add at most one cell
/// of inset per extra column, so the frame never takes back space.
pub(super) fn panel_table_width(width: u16) -> u16 {
    // Reserve the border and its padding before they appear. Likewise
    // for the two outer margins, so each row stays clear of the border.
    let frame = width.saturating_sub(PANEL_BORDER_AT - 4).min(4);
    let margins = width.saturating_sub(PANEL_MARGIN_AT - 2).min(2);
    width - frame - margins
}

/// A scroll position for a list whose picked row follows a stable key
/// when a fresh snapshot changes the order.
#[derive(Debug, Default)]
pub(super) struct Picker {
    top: usize,
    height: usize,
}

impl Picker {
    pub(super) fn window(&mut self, total: usize, height: usize, picked: Option<usize>) -> Window {
        self.height = height;
        if let Some(row) = picked {
            self.top = self.top.min(row).max((row + 1).saturating_sub(height));
        }
        self.top = self.top.min(total.saturating_sub(height));
        Window {
            start: self.top,
            end: (self.top + height).min(total),
            sticky: None,
        }
    }

    /// The same height as the panel will have, even before its first draw.
    pub(super) fn step(
        &mut self,
        view: &View<'_>,
        size: Option<Size>,
        headers: usize,
        n: usize,
        picked: Option<usize>,
        step: Scroll,
    ) -> usize {
        let height = size.map_or(1, |size| {
            let body = panel_body(Rect::new(0, 0, size.width, size.height));
            // Above the column names there can be a summary.
            let lines = n + headers.min(1);
            let (_, panel) = panel_split(body, view, compact_layout(size), lines, headers > 1);
            let content = panel_rects(panel).1;
            (usize::from(content.height) - header_rows(content, headers)).max(1)
        });
        self.height = height;
        self.step_visible(n, picked, step)
    }

    // A dashboard pane shares its row with other cards. Page by the rows actually drawn.
    pub(super) fn step_visible(&mut self, n: usize, picked: Option<usize>, step: Scroll) -> usize {
        let height = self.height.max(1);
        let win = self.window(n, height, picked);
        let next = match step {
            Scroll::Home => 0,
            Scroll::End => n - 1,
            Scroll::Down => picked.map_or(win.start, |row| row + 1),
            Scroll::Up => picked.map_or(win.end - 1, |row| row.saturating_sub(1)),
            Scroll::PageDown => {
                self.top += page_step(height);
                picked.unwrap_or(win.start) + page_step(height)
            }
            Scroll::PageUp => {
                self.top = self.top.saturating_sub(page_step(height));
                picked
                    .unwrap_or(win.start)
                    .saturating_sub(page_step(height))
            }
        }
        .min(n - 1);
        self.window(n, height, Some(next));
        next
    }
}

/// Use the left inset if it fits and otherwise the first column gap.
pub(super) fn mark_picked(
    buf: &mut Buffer,
    rect: Rect,
    area: Rect,
    y: u16,
    first: usize,
    t: Theme,
) {
    let left = area.x.saturating_sub(1).max(rect.x);
    let x = if buf[(left, y)].symbol() == " " {
        left
    } else {
        area.x + first as u16
    };
    buf.set_style(Rect::new(left, y, area.right() - left, 1), t.selected());
    buf[(x, y)].set_symbol("›").set_style(t.bold(Role::Bright));
}

/// A session name identifies the content. Other panels can drop their
/// hints to make room for a page range.
pub(super) enum ScrollTitle {
    Details(details::Heading),
    WithHints(Vec<Seg>),
    Resources {
        title: Vec<Seg>,
        focused: bool,
        show_key: bool,
    },
    History(pauses::Heading),
}

pub(super) fn scroll_area(
    buf: &mut Buffer,
    body: Rect,
    title: ScrollTitle,
    headers: &[Line<'_>],
    rows: usize,
    window: impl FnOnce(usize, usize) -> Window,
    t: Theme,
) -> (Rect, Window) {
    let focused = matches!(title, ScrollTitle::Resources { focused: true, .. });
    let (outer, mut content) = if matches!(title, ScrollTitle::Resources { .. })
        && body.height >= 4
        && body.width >= PANEL_BORDER_AT
    {
        (Some(body), card_inner(body))
    } else {
        panel_rects(body)
    };
    if !headers.is_empty() && content.height > 1 {
        content.width = panel_table_width(body.width);
        content.x = body.x + (body.width - content.width).div_ceil(2);
        let skip = headers.len() - header_rows(content, headers.len());
        for header in &headers[skip..] {
            put_line(buf, content.x, content.y, content.width as usize, header);
            content.y += 1;
            content.height -= 1;
        }
    }
    let height = content.height as usize;
    let win = window(rows, height);
    let note = outer.and_then(|_| scroll_note(&win, rows).map(|note| bottom_note(t, note)));
    let range = (outer.is_none() && win.end - win.start < rows)
        .then(|| format!("{}–{}/{rows}", win.start + 1, win.end));
    let width = usize::from(panel_table_width(body.width));
    let below = outer.map(|_| (width + 2).saturating_sub(note.as_ref().map_or(0, Line::width)));
    let room = range.as_ref().map_or(width, |range| {
        let cells = if !headers.is_empty() {
            format!("{}/{rows}", win.end).len()
        } else {
            tw(range)
        };
        usize::from(body.width).saturating_sub(cells + 1)
    });
    let (mut title, hints, bottom) = match title {
        ScrollTitle::Details(heading) => {
            let (title, arrows) = heading.fit(t, body.width, rows, outer.is_some());
            (title, false, arrows)
        }
        ScrollTitle::Resources {
            title, show_key, ..
        } => {
            let hint = (show_key && below.is_some_and(|room| room >= 9))
                .then(|| Line::styled(" R focus ", t.bold(Role::Bright)));
            (title, true, hint)
        }
        ScrollTitle::WithHints(title) => (title, true, None),
        ScrollTitle::History(heading) => {
            let (title, switch) = heading.fit(room, below.unwrap_or(0), t);
            (title, true, switch)
        }
    };
    if let Some(outer) = outer {
        let mut block = card_block(t, title, if focused { Role::Accent } else { Role::Track });
        if let Some(switch) = bottom {
            block = block.title_bottom(switch);
        }
        if let Some(note) = note {
            block = block.title_bottom(note);
        }
        block.render(outer, buf);
    } else {
        let mut width = body.width as usize;
        if let Some(mut range) = range {
            // In a borderless table, prefer the sort shortcut to the first
            // row number. At the smallest size only one process fits.
            if !headers.is_empty()
                && (win.start + 1 == win.end || width_of(&title) + tw(&range) >= width)
            {
                range = format!("{}/{rows}", win.end);
            }
            while hints && title.len() > 1 && width_of(&title) + tw(&range) >= width {
                title.pop();
            }
            if width_of(&title) + tw(&range) >= width {
                range = format!("{}/{}", win.end, rows);
            }
            let cells = tw(&range);
            if cells < width {
                width -= cells;
                buf.set_string(body.x + width as u16, body.y, range, t.s(Role::Dim));
                width -= 1;
            }
        }
        put(buf, body.x, body.y, width, title, Align::Left);
    }
    (content, win)
}

pub(super) fn draw_scroll_panel(
    buf: &mut Buffer,
    body: Rect,
    title: ScrollTitle,
    lines: &[Line<'_>],
    scroll: &mut PanelScroll,
    t: Theme,
) {
    let (content, win) = scroll_area(
        buf,
        body,
        title,
        &[],
        lines.len(),
        |n, h| scroll.window(n, h),
        t,
    );
    for (row, line) in lines[win.start..win.end].iter().enumerate() {
        put_line(
            buf,
            content.x,
            content.y + row as u16,
            content.width as usize,
            line,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn panel_area(
    buf: &mut Buffer,
    body: Rect,
    view: &View<'_>,
    state: &mut UiState,
    ctx: &ViewContext,
    compact: bool,
    panel_lines: usize,
    summary: bool,
) -> Rect {
    let (table, panel) = panel_split(body, view, compact, panel_lines, summary);
    if let Some(table) = table {
        draw_table(buf, table, view, state, ctx, view.at_ms, false, true);
    }
    panel
}

pub(super) fn draw_panel(
    buf: &mut Buffer,
    body: Rect,
    view: &View<'_>,
    state: &mut UiState,
    ctx: &ViewContext,
    at_ms: u64,
    compact: bool,
) {
    // When the table fits above a panel it takes height only, so the same
    // wrapped lines determine the panel's height and go on screen.
    let width = panel_rects(body).1.width as usize;
    let t = ctx.theme;
    let (title, lines) = match state.panel {
        Panel::None | Panel::Resources(_) => return,
        Panel::Details => return details::draw(buf, body, view, state, ctx),
        Panel::Events => return events::draw(buf, body, view, state, ctx, compact),
        Panel::Pauses => {
            return pauses::List::of(view).draw(buf, body, view, state, ctx, compact);
        }
        Panel::Usage => {
            state.usage_drawn = true;
            (
                ScrollTitle::WithHints(card_title(
                    t,
                    "USAGE",
                    Some("sources and reset times · U closes".into()),
                )),
                usage_detail_lines(view, ctx, at_ms, width),
            )
        }
        Panel::Coverage => {
            let mut title = coverage_title(view.s, t);
            title.push(seg(" · C closes", t.s(Role::Dim)));
            (
                ScrollTitle::WithHints(title),
                coverage_detail_lines(view, ctx, width),
            )
        }

        Panel::Projects(order) => {
            let list = projects::List::showing(view, &mut state.projects);
            let lines = list.rows.len() + 1;
            let rect = panel_area(buf, body, view, state, ctx, compact, lines, false);
            return list.draw(buf, rect, state, view, order, ctx);
        }
    };
    let rect = panel_area(buf, body, view, state, ctx, compact, lines.len(), false);
    draw_scroll_panel(buf, rect, title, &lines, &mut state.panel_scroll, t);
}
