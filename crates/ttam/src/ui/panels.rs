//! The panels that show one thing in full over the table, and how they scroll.

use super::{
    EVENTS_MAX, ViewContext,
    cards::{coverage_detail_lines, coverage_title, event_lines},
    dashboard::{bottom_note, card_block, card_inner, card_title},
    details, pauses,
    plan::usage_detail_lines,
    projects, resources,
    session::{header_rows, panel_split},
    state::{Panel, PanelScroll, UiState},
    table::{Window, draw_table, scroll_note},
    text::{Align, Seg, put, put_line, seg, tw, width_of},
    theme::{Role, Theme},
    view::View,
};
use ratatui::{buffer::Buffer, layout::Rect, text::Line, widgets::Widget};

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

/// A session name identifies the content. Other panels can drop their
/// hints to make room for a page range.
pub(super) enum ScrollTitle {
    Details(details::Heading),
    WithHints(Vec<Seg>),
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
    let (outer, mut content) = panel_rects(body);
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
        ScrollTitle::WithHints(title) => (title, true, None),
        ScrollTitle::History(heading) => {
            let (title, switch) = heading.fit(room, below.unwrap_or(0), t);
            (title, true, switch)
        }
    };
    if let Some(outer) = outer {
        let mut block = card_block(t, title, Role::Track);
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
        Panel::None => return,
        Panel::Details => return details::draw(buf, body, view, state, ctx),
        Panel::Events => {
            let count = view.s.events.len().min(EVENTS_MAX);
            let width = usize::from(panel_table_width(body.width));
            (
                ScrollTitle::History(pauses::Heading::Events(count)),
                event_lines(view, at_ms, width, t, state.layout.spacing.into()),
            )
        }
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
        Panel::Resources(order) => {
            let rows = view.s.resources.len() + view.s.helpers.len();
            let rect = panel_area(buf, body, view, state, ctx, compact, rows + 1, false);
            return resources::draw(buf, rect, view, order, &mut state.panel_scroll, ctx);
        }
        Panel::Projects(order) => {
            let list = projects::List::of(view);
            let lines = list.rows.len() + 1;
            let rect = panel_area(buf, body, view, state, ctx, compact, lines, false);
            return list.draw(buf, rect, view, order, &mut state.panel_scroll, ctx);
        }
    };
    let rect = panel_area(buf, body, view, state, ctx, compact, lines.len(), false);
    draw_scroll_panel(buf, rect, title, &lines, &mut state.panel_scroll, t);
}
