//! The frame: which panes a window has room for, and where they stand.

use super::{
    APP_TITLE, COVERAGE_MAX, EVENTS_DEFAULT, EVENTS_MAX, HELPERS_MAX, ViewContext, blocks,
    cards::{draw_coverage_card, draw_events_card, draw_helpers_card},
    footer::draw_footer,
    help::draw_help,
    kill::{draw_kill, kill_layout},
    panels::draw_panel,
    plan::accounts,
    session::DetailsCard,
    settings,
    state::{Exposure, Panel, UiState, minimum, pane_title},
    summary::{draw_summary, short_status},
    table::draw_table,
    text::{Align, Seg, put, seg, spinner, tw},
    theme::{Role, Theme},
    view::View,
};
use crate::config::{LayoutSettings, Pane};
use ratatui::{
    buffer::Buffer,
    layout::{Rect, Size},
    text::{Line, Span},
    widgets::{Block, BorderType},
};
use ttam_core::model::Snapshot;

pub(super) fn panel_body(area: Rect) -> Rect {
    Rect::new(area.x, area.y + 1, area.width, area.height - 2)
}

/// Up to 40 columns or 12 lines the table has no border and no panes.
pub(super) fn compact_layout(size: Size) -> bool {
    size.width <= 40 || size.height <= 12
}

/// The single renderer behind the live view, exports and golden tests.
pub(super) fn draw(
    buf: &mut Buffer,
    area: Rect,
    snapshot: &Snapshot,
    state: &mut UiState,
    ctx: &ViewContext,
    at_ms: u64,
) {
    let size = area.as_size();
    if state.check_size(size) {
        state.visible.size = Some(size);
        state.visible.controls = (!minimum(size)).then(Exposure::default);
    }
    // Set again below only when this frame shows the whole kill dialog.
    let kill_shown = state.visible.confirmation.take();
    // Before the first collection no frame can show what it brings, so the
    // first pass asks as if its usage were shown.
    state.usage_drawn = snapshot.generation == 0;
    state.spinners.clear();
    if area.width == 0 || area.height == 0 {
        return;
    }
    if state
        .message
        .as_ref()
        .is_some_and(|(_, until, _)| *until <= at_ms)
    {
        state.message = None;
    }
    // A reported session can turn quiet between collections.
    if !state.filter.is_empty() {
        state.reconcile_selection(snapshot, at_ms);
    }
    let view = View::build(snapshot, &state.filter, at_ms);
    // Below five lines no table row fits under the bars and the header.
    if state.visible.controls.is_none() {
        draw_minimum(buf, area, &view, ctx, state);
        return;
    }
    let compact = compact_layout(size);
    draw_summary(
        buf,
        Rect::new(area.x, area.y, area.width, 1),
        &view,
        ctx,
        state,
        compact,
    );
    let body = panel_body(area);
    let mut settings_action = None;
    if state.help {
        // A hidden panel must keep the last page the reader actually saw.
        draw_help(buf, body, state, ctx);
        state.usage_drawn = false;
    } else {
        // A first selection while typing cannot offer Enter until the filter lets it open DETAILS.
        let fit_check = state
            .fit_check
            .take_if(|pane| *pane != Pane::Details || !state.searching);
        if fit_check.is_some() {
            state.pane_hint = None;
        }
        state.placed = None;
        if state.settings.open {
            settings_action = settings::draw_settings(buf, body, state, ctx);
        } else if state.panel != Panel::None {
            draw_panel(buf, body, &view, state, ctx, at_ms, compact);
        } else if compact {
            // No panes here, and a selection here is the whole point:
            // only a pane turned on says it needs room.
            if let Some(pane) = fit_check.filter(|&pane| pane != Pane::Details) {
                state.pane_hint = Some((
                    pane,
                    pane_space_hints(pane, "needs a larger window"),
                    at_ms + 5_000,
                ));
            }
            state.placed = Some(Pane::ALL.map(|pane| pane == Pane::Agents));
            draw_table(buf, body, &view, state, ctx, at_ms, false, false)
        } else {
            draw_dashboard(buf, body, &view, state, ctx, at_ms, fit_check);
        }
    }
    state.pane_hint.take_if(|(pane, _, until)| {
        *until <= at_ms
            || (compact && *pane == Pane::Details)
            || state.placed.is_none_or(|placed| placed[*pane as usize])
    });
    let dashboard = state.on_dashboard();
    state.none_calls.take_if(|until| {
        *until <= at_ms
            || !dashboard
            || state.message.is_some()
            || state.usage_hint.is_some()
            || state.pane_hint.is_some()
            || view.calling().is_some()
    });
    // The footer says so when the window cannot show the whole dialog.
    let kill = state
        .kill
        .as_ref()
        .and_then(|dialog| kill_layout(area, dialog, state.demo, state.graceful, ctx, at_ms));
    if kill.is_some() {
        state.visible.confirmation = Some(kill_shown.unwrap_or_default());
    }
    draw_footer(
        buf,
        Rect::new(area.x, area.y + area.height - 1, area.width, 1),
        &view,
        state,
        ctx,
        compact,
        settings_action,
    );
    if let Some((rect, lines)) = kill {
        draw_kill(buf, area, rect, &lines, ctx);
    }
    // A dialog may stand on rows, and a selected one has another ground.
    state.spinners.retain_mut(|s| {
        s.cell = buf[(s.x, s.y)].clone();
        s.cell.symbol() == spinner(s.phase, at_ms)
    });
}

fn draw_minimum(buf: &mut Buffer, area: Rect, view: &View<'_>, ctx: &ViewContext, state: &UiState) {
    let counts = view.counts();
    let width = area.width as usize;
    let tag = format!("{}·{}▸", counts.agents, counts.working);
    let room = width.saturating_sub(tw(&tag) + 1);
    let counts_fit = view.s.generation > 0 && room >= 5;
    // A read can shorten its subject. Leave the age of a stale scan
    // intact before spending the rest of the line on counts.
    let available = if counts_fit && ctx.waiting.is_some() {
        room
    } else {
        width
    };
    let mut parts = Vec::new();
    if let Some(status) = short_status(view, ctx, available, false) {
        if counts_fit && tw(&status.text) <= room {
            parts.push(seg(format!("{tag} "), ctx.theme.s(Role::Bright)));
        }
        parts.push(status);
    } else {
        let text = [
            format!("{APP_TITLE} {tag}"),
            format!("◆ {tag}"),
            tag,
            "enlarge".into(),
            "◆".into(),
        ]
        .into_iter()
        .find(|candidate| tw(candidate) <= width)
        .unwrap_or_default();
        parts.push(seg(text, ctx.theme.s(Role::Bright)));
    }
    put(buf, area.x, area.y, width, parts, Align::Left);
    let (key, action) = if state.kill.is_some() && width >= 15 {
        ("Esc", " cancel kill")
    } else if state.kill.is_some() || state.taking_text() {
        ("Esc", if state.searching { " clear" } else { " cancel" })
    } else if state.settings.quitting() {
        ("q", " quit now")
    } else {
        ("q", " quit")
    };
    if area.height < 2 || width < key.len() {
        return;
    }
    let mut hint = vec![seg(key, ctx.theme.s(Role::Bright))];
    let used = key.len() + action.len();
    if used <= width {
        hint.push(seg(action, ctx.theme.s(Role::Dim)));
        let more = if state.settings.saving() {
            " · saving"
        } else {
            " · needs 20×5"
        };
        if used + tw(more) <= width {
            hint.push(seg(more, ctx.theme.s(Role::Dim)));
        }
    }
    put(
        buf,
        area.x,
        area.y + area.height - 1,
        width,
        hint,
        Align::Left,
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CardKind {
    Events(usize),
    Helpers,
    Coverage,
}

/// One row of cards. Each column holds one card, or HELPERS over COVERAGE
/// when they are stacked.
#[derive(Clone, Debug)]
struct CardRow {
    columns: Vec<Vec<CardKind>>,
    height: u16,
    /// The EVENTS column, which gets three parts of the width where every
    /// other column gets two.
    wide: Option<usize>,
}

impl CardRow {
    fn new(view: &View<'_>, columns: Vec<Vec<CardKind>>) -> Self {
        let wide = if columns.len() > 1 {
            columns
                .iter()
                .position(|column| matches!(column[..], [CardKind::Events(_)]))
        } else {
            None
        };
        Self {
            height: row_height(view, &columns),
            columns,
            wide,
        }
    }
}

fn card_height(view: &View<'_>, kind: CardKind) -> u16 {
    let s = view.s;
    let lines = match kind {
        CardKind::Events(shown) => shown.max(1),
        CardKind::Helpers => {
            s.helpers.len().min(HELPERS_MAX) + usize::from(s.helpers.len() > HELPERS_MAX)
        }
        CardKind::Coverage => {
            1 + s.diagnostics.len().min(COVERAGE_MAX)
                + usize::from(s.diagnostics.len() > COVERAGE_MAX)
        }
    };
    lines as u16 + 2
}

fn row_height(view: &View<'_>, columns: &[Vec<CardKind>]) -> u16 {
    columns
        .iter()
        .map(|column| column.iter().map(|&kind| card_height(view, kind)).sum())
        .max()
        .unwrap_or(0)
}

/// Rows for a run of adjacent card panes. With `stack`, HELPERS and COVERAGE
/// share one column, next to EVENTS when there is room for two columns.
fn card_rows(view: &View<'_>, kinds: &[CardKind], columns: usize, stack: bool) -> Vec<CardRow> {
    let is_side = |kind: &CardKind| matches!(kind, CardKind::Helpers | CardKind::Coverage);
    let side: Vec<CardKind> = kinds.iter().copied().filter(is_side).collect();
    let events = kinds
        .iter()
        .position(|kind| matches!(kind, CardKind::Events(_)));
    if stack && side.len() == 2 {
        match events {
            // Without EVENTS, the stacked column is the whole row.
            None => return vec![CardRow::new(view, vec![side])],
            Some(events) if columns >= 2 => {
                let mut cols = vec![vec![kinds[events]], side];
                if kinds.iter().position(is_side) < Some(events) {
                    cols.reverse();
                }
                return vec![CardRow::new(view, cols)];
            }
            Some(_) => {}
        }
    }
    kinds
        .chunks(columns.max(1))
        .map(|chunk| CardRow::new(view, chunk.iter().map(|&kind| vec![kind]).collect()))
        .collect()
}

/// What each pane takes on the dashboard, indexed by pane: `None` leaves it
/// out, otherwise the lines of PLAN, AGENTS and DETAILS or the events EVENTS
/// shows.
type Sizes = [Option<u16>; 6];

/// One block of the dashboard, top to bottom, with its height.
enum Slot {
    Plan(u16),
    Agents(u16),
    Details(u16),
    Cards(Vec<CardRow>),
}

impl Slot {
    fn height(&self) -> u16 {
        match self {
            Slot::Plan(h) | Slot::Agents(h) | Slot::Details(h) => *h,
            Slot::Cards(rows) => rows
                .iter()
                .map(|row| row.height)
                .fold(0, u16::saturating_add),
        }
    }
}

/// The panes `sizes` admits, in configured order. Adjacent EVENTS, HELPERS
/// and COVERAGE share rows of cards.
fn slots(view: &View<'_>, layout: &LayoutSettings, columns: usize, sizes: &Sizes) -> Vec<Slot> {
    let stack = layout.stack_helpers_coverage;
    let mut slots = Vec::new();
    let mut run = Vec::new();
    for pane in layout.order {
        let Some(size) = sizes[pane as usize] else {
            continue;
        };
        let slot = match pane {
            Pane::Events => {
                run.push(CardKind::Events(size.into()));
                continue;
            }
            Pane::Helpers => {
                run.push(CardKind::Helpers);
                continue;
            }
            Pane::Coverage => {
                run.push(CardKind::Coverage);
                continue;
            }
            Pane::Plan => Slot::Plan(size),
            Pane::Agents => Slot::Agents(size),
            Pane::Details => Slot::Details(size),
        };
        if !run.is_empty() {
            let rows = card_rows(view, &std::mem::take(&mut run), columns, stack);
            slots.push(Slot::Cards(rows));
        }
        slots.push(slot);
    }
    if !run.is_empty() {
        slots.push(Slot::Cards(card_rows(view, &run, columns, stack)));
    }
    slots
}

fn total(slots: &[Slot]) -> u16 {
    slots.iter().map(Slot::height).fold(0, u16::saturating_add)
}

/// The largest size from `full` down to `least` that is no line `over`. A pane
/// gives up at least one of its size for each line too many.
fn largest(least: u16, full: u16, over: impl Fn(u16) -> u16) -> Option<u16> {
    let mut size = full;
    loop {
        match over(size) {
            0 => return Some(size),
            lines => size = size.checked_sub(lines).filter(|&size| size >= least)?,
        }
    }
}

/// Show more events in a row's EVENTS card while `spare` lines allow.
fn grow_events(view: &View<'_>, row: &mut CardRow, spare: &mut u16, available: usize) {
    for column in 0..row.columns.len() {
        let [CardKind::Events(shown)] = row.columns[column][..] else {
            continue;
        };
        let mut more = available.saturating_sub(shown);
        while more > 0 {
            let mut columns = row.columns.clone();
            columns[column] = vec![CardKind::Events(shown + more)];
            let new_height = row_height(view, &columns);
            let extra = new_height.saturating_sub(row.height);
            if extra <= *spare {
                *spare -= extra;
                row.height = row.height.max(new_height);
                row.columns = columns;
                break;
            }
            more -= 1;
        }
    }
}

fn pane_space_hints(pane: Pane, reason: &str) -> Vec<String> {
    match pane {
        Pane::Coverage => vec![format!("C for all notes · COVERAGE {reason}")],
        Pane::Details => vec![
            format!("DETAILS {reason} · Enter opens the full view"),
            "DETAILS does not fit · Enter opens the full view".into(),
            "DETAILS does not fit · Enter opens it".into(),
            "Enter opens DETAILS".into(),
        ],
        _ => vec![format!("{} {reason}", pane_title(pane))],
    }
}

fn draw_dashboard(
    buf: &mut Buffer,
    body: Rect,
    view: &View<'_>,
    state: &mut UiState,
    ctx: &ViewContext,
    at_ms: u64,
    fit_check: Option<Pane>,
) {
    let t = ctx.theme;
    let s = view.s;
    if s.generation == 0 {
        put(
            buf,
            body.x,
            body.y + body.height / 2,
            body.width as usize,
            vec![seg("◌ Waiting for the first collection…", t.s(Role::Dim))],
            Align::Center,
        );
        // Check the pane once there is something to place.
        state.fit_check = fit_check;
        return;
    }
    let x = body.x + 1;
    let w = body.width.saturating_sub(2);
    let a = body.height;
    let accounts = accounts(&s.account_usage, &s.homes);
    let plan = blocks::PlanPane::of(&accounts, w.saturating_sub(4) as usize, at_ms, t);
    let plan_height = plan.height(false) as u16;
    let plan_rules = plan.height(true) as u16 - plan_height;
    let has_rows = view.agent_rows > 0;
    let table_nat = if has_rows {
        4 + view.rows.len() as u16
    } else {
        5
    };
    let table_min = if has_rows {
        4 + 6.min(view.rows.len() as u16)
    } else {
        5
    };
    let ngaps = view.groups().saturating_sub(1) as u16;
    let layout = state.layout.clone();
    let shown = state.shown;
    let columns = if body.width >= layout.three_columns_width {
        3
    } else if body.width >= layout.two_columns_width {
        2
    } else {
        1
    };
    // DETAILS of the selected session, while one is selected.
    let details = DetailsCard::build(view, state, ctx, at_ms, w.saturating_sub(4) as usize);
    let details_full = details.as_ref().map_or(0, |card| card.height() as u16 + 2);
    let events = s.events.len().clamp(1, EVENTS_DEFAULT) as u16;
    // A shown pane with nothing to show takes no room.
    let present = |pane: Pane| match pane {
        Pane::Details => details.is_some(),
        Pane::Plan => shown.plan && !accounts.is_empty(),
        Pane::Helpers => shown.helpers && !s.helpers.is_empty(),
        pane => shown.shown(pane),
    };
    // AGENTS always shows, at least at its smallest. Then each pane in
    // priority order takes the largest size that fits beside the panes that
    // outrank it, so a pane only ever gives way to a higher one.
    let mut sizes: Sizes = [None; 6];
    sizes[Pane::Agents as usize] = Some(table_min);
    for pane in layout.priority {
        if !present(pane) {
            continue;
        }
        // The table scrolls and DETAILS is clipped at any height between
        // their smallest and full ones, and EVENTS shows fewer events.
        let (least, full) = match pane {
            Pane::Plan => (plan_height, plan_height),
            Pane::Agents => (table_min, table_nat),
            Pane::Details => (details_full.min(4), details_full),
            Pane::Events => (1, events),
            // A card as tall as its lines.
            Pane::Helpers | Pane::Coverage => (0, 0),
        };
        let over = |size| {
            let mut trial = sizes;
            trial[pane as usize] = Some(size);
            total(&slots(view, &layout, columns, &trial)).saturating_sub(a)
        };
        if let Some(size) = largest(least, full, over) {
            sizes[pane as usize] = Some(size);
        }
    }
    let mut slots = slots(view, &layout, columns, &sizes);
    state.placed = Some(sizes.map(|size| size.is_some()));
    if let Some(pane) = fit_check {
        let note = if !present(pane) {
            match pane {
                Pane::Plan => Some(vec!["no account usage to show".into()]),
                Pane::Helpers => Some(vec!["no helper processes right now".into()]),
                _ => None,
            }
        } else if sizes[pane as usize].is_none() {
            Some(pane_space_hints(pane, "does not fit at this height"))
        } else {
            None
        };
        if let Some(note) = note {
            state.pane_hint = Some((pane, note, at_ms + 5_000));
        }
    }

    let used = total(&slots);
    // A table taller than the body at its smallest scrolls in the body.
    if used > a {
        for slot in &mut slots {
            if let Slot::Agents(h) = slot {
                *h = h.saturating_sub(used - a);
            }
        }
    }
    let mut spare = a.saturating_sub(used);
    // What is left goes to decoration and then to more of the same panes:
    // the rules between PLAN's blocks, a line under the summary bar and the
    // gaps between the table's groups, then more events.
    let rules = sizes[Pane::Plan as usize].is_some() && plan_rules <= spare;
    if rules {
        spare -= plan_rules;
    }
    let natural = used <= a && sizes[Pane::Agents as usize] == Some(table_nat);
    let header_gap = natural && spare >= 1;
    if header_gap {
        spare -= 1;
    }
    let gaps = natural && has_rows && ngaps > 0 && a + 2 >= 30 && spare >= ngaps;
    if gaps {
        spare -= ngaps;
    }
    let available = s.events.len().min(EVENTS_MAX);
    if spare > 2 {
        for slot in &mut slots {
            if let Slot::Cards(rows) = slot {
                for row in rows {
                    grow_events(view, row, &mut spare, available);
                }
            }
        }
    }
    // Whatever is left grows the bottom pane down to the footer instead of
    // leaving blank lines under it.
    match slots.last_mut() {
        Some(Slot::Cards(rows)) => {
            if let Some(row) = rows.last_mut() {
                row.height += spare;
            }
        }
        Some(Slot::Agents(h) | Slot::Details(h)) => *h += spare,
        Some(Slot::Plan(_)) | None => {}
    }
    // An EVENTS card taller than its events, next to a taller card or at the
    // bottom, fills its lines with older events.
    for slot in &mut slots {
        if let Slot::Cards(rows) = slot {
            for row in rows {
                let lines = (row.height as usize).saturating_sub(2);
                for column in &mut row.columns {
                    if let [CardKind::Events(shown)] = column.as_mut_slice() {
                        *shown = available.min(lines).max(*shown);
                    }
                }
            }
        }
    }

    let mut y = body.y + u16::from(header_gap);
    for slot in &slots {
        match *slot {
            Slot::Plan(h) => {
                let h = h + if rules { plan_rules } else { 0 };
                let more = state.pane_key(t, "U", "details", w);
                plan.draw(buf, Rect::new(x, y, w, h), rules, more, t);
                state.usage_drawn = true;
                y += h;
            }
            Slot::Agents(h) => {
                let h = h + if gaps { ngaps } else { 0 };
                let rect = Rect::new(x, y, w, h);
                draw_table(buf, rect, view, state, ctx, at_ms, gaps, true);
                y += h;
            }
            Slot::Details(h) => {
                if let Some(card) = &details {
                    card.draw(buf, Rect::new(x, y, w, h), t, h < details_full);
                }
                y += h;
            }
            Slot::Cards(ref rows) => {
                for row in rows {
                    let rect = Rect::new(x, y, w, row.height);
                    draw_card_row(buf, rect, row, view, state, ctx, at_ms);
                    y += row.height;
                }
            }
        }
    }
}

fn draw_card_row(
    buf: &mut Buffer,
    rect: Rect,
    row: &CardRow,
    view: &View<'_>,
    state: &UiState,
    ctx: &ViewContext,
    at_ms: u64,
) {
    let count = row.columns.len() as u16;
    let gap = 1;
    let free = rect.width.saturating_sub(gap * count.saturating_sub(1));
    // EVENTS takes three parts and every other column two: 60/40 next to one
    // column, about 43/29/29 in three.
    let parts = if row.wide.is_some() {
        2 * count + 1
    } else {
        count
    };
    let mut cx = rect.x;
    for (index, column) in row.columns.iter().enumerate() {
        let cw = if index + 1 == row.columns.len() {
            (rect.x + rect.width).saturating_sub(cx)
        } else if row.wide == Some(index) {
            free * 3 / parts
        } else if row.wide.is_some() {
            free * 2 / parts
        } else {
            free / parts
        };
        let mut cy = rect.y;
        for (n, &kind) in column.iter().enumerate() {
            // The last card in a column reaches the bottom of the row.
            let ch = if n + 1 == column.len() {
                (rect.y + rect.height).saturating_sub(cy)
            } else {
                card_height(view, kind)
            };
            let card = Rect::new(cx, cy, cw, ch);
            match kind {
                CardKind::Events(shown) => {
                    draw_events_card(buf, card, view, state, ctx, at_ms, shown)
                }
                CardKind::Helpers => {
                    draw_helpers_card(buf, card, view, ctx, state.layout.spacing.into())
                }
                CardKind::Coverage => draw_coverage_card(buf, card, view, state, ctx),
            }
            cy += ch;
        }
        cx += cw + gap;
    }
}

pub(super) fn card_block<'a>(t: Theme, title: Vec<Seg>, border: Role) -> Block<'a> {
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(t.s(border));
    if !title.is_empty() {
        let mut spans = vec![Span::raw(" ")];
        spans.extend(title.into_iter().map(|s| Span::styled(s.text, s.style)));
        spans.push(Span::raw(" "));
        block = block.title_top(Line::from(spans));
    }
    block
}

pub(super) fn card_title(t: Theme, title: &str, extra: Option<String>) -> Vec<Seg> {
    let mut segs = vec![seg(title, t.bold(Role::Subtle))];
    if let Some(extra) = extra {
        segs.push(seg(format!(" · {extra}"), t.s(Role::Dim)));
    }
    segs
}

pub(super) fn bottom_note<'a>(t: Theme, text: String) -> Line<'a> {
    Line::from(vec![
        Span::styled(format!(" {text} "), t.s(Role::Dim)),
        Span::styled("─", t.s(Role::Track)),
    ])
    .right_aligned()
}

/// The keys that show more of what a pane holds, each with what it opens, and
/// then `rest`, for its lower border.
pub(super) fn key_note<'a>(
    t: Theme,
    keys: &[(&str, impl std::fmt::Display)],
    rest: Option<&str>,
) -> Line<'a> {
    let dim = |text: String| Span::styled(text, t.s(Role::Dim));
    let mut parts: Vec<Vec<Span>> = Vec::new();
    for (key, opens) in keys {
        let key = Span::styled((*key).to_owned(), t.bold(Role::Bright));
        parts.push(vec![key, dim(format!(" {opens}"))]);
    }
    parts.extend(rest.map(|rest| vec![dim(rest.to_owned())]));
    let mut line = vec![dim(" ".into())];
    line.extend(parts.join(&dim(" · ".into())));
    line.push(dim(" ".into()));
    line.push(Span::styled("─", t.s(Role::Track)));
    Line::from(line).right_aligned()
}

/// The table's frame with what its right says in at most `room` cells: the
/// `keys` that fit beside the `place` in the list, on the lower border or,
/// without one, on the rule under the header.
pub(super) fn noted<'a>(
    block: Block<'a>,
    t: Theme,
    keys: &[(&str, String)],
    place: Option<&str>,
    room: usize,
    bordered: bool,
) -> Block<'a> {
    let fits = |shown: &usize| key_note(t, &keys[..*shown], place).width() <= room;
    let shown = (0..=keys.len()).rev().find(fits);
    match shown.filter(|&shown| shown > 0 || place.is_some()) {
        Some(shown) if bordered => block.title_bottom(key_note(t, &keys[..shown], place)),
        Some(shown) => block.title_top(key_note(t, &keys[..shown], place)),
        None => block,
    }
}

/// Content rectangle inside a bordered card with one column of padding.
pub(super) fn card_inner(rect: Rect) -> Rect {
    Rect::new(
        rect.x + 2,
        rect.y + 1,
        rect.width.saturating_sub(4),
        rect.height.saturating_sub(2),
    )
}
