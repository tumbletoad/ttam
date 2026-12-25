//! The frame: the bars, the panes between them and what lies over them.

use super::{
    APP_TITLE, EVENTS_DEFAULT, ViewContext,
    arrange::{Arrangement, CardKind, CardRow, Room, Slot, card_height},
    blocks,
    cards::{coverage_lines, draw_coverage_card, draw_events_card, draw_helpers_card},
    footer::draw_footer,
    help::draw_help,
    kill::{draw_kill, kill_layout},
    panels::draw_panel,
    plan::accounts,
    resources,
    session::DetailsCard,
    settings,
    state::{Exposure, Panel, UiState, minimum, pane_title},
    summary::{draw_summary, short_status},
    table::draw_table,
    text::{Align, Seg, put, seg, spinner, tw},
    theme::{Role, Theme},
    view::View,
};
use crate::config::Pane;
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
        } else if compact && state.panel.resource_order().is_some() {
            resources::draw_card(buf, body, &view, state, ctx);
        } else if state.panel != Panel::None && state.panel.resource_order().is_none() {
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

/// Why a pane that was just turned on is not on the dashboard. `present` says
/// that it has something to show.
fn refusal(pane: Pane, present: bool) -> Option<Vec<String>> {
    match pane {
        _ if present => Some(pane_space_hints(pane, "does not fit at this height")),
        Pane::Plan => Some(vec!["no account usage to show".into()]),
        Pane::Resources => Some(vec!["no processes to show".into()]),
        Pane::Helpers => Some(vec!["no helper processes right now".into()]),
        _ => None,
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
    let inner = w.saturating_sub(4) as usize;
    let shown = state.shown;
    let plan = (shown.plan && !s.account_usage.is_empty()).then(|| {
        let accounts = accounts(&s.account_usage, &s.homes);
        blocks::PlanPane::of(&accounts, inner, at_ms, t)
    });
    let (plan_height, plan_rules) = plan.as_ref().map_or((0, 0), |pane| {
        let height = pane.height(false) as u16;
        (height, pane.height(true) as u16 - height)
    });
    // DETAILS of the selected session, while one is selected.
    let details = DetailsCard::build(view, state, ctx, at_ms, inner);
    let details_full = details.as_ref().map_or(0, |card| card.height() as u16 + 2);
    let rows = view.rows.len() as u16;
    let header = if state.timeline { 6 } else { 4 };
    let focus = state.panel.resource_order().is_some();
    let processes = if focus {
        state.resources.row_count(view).clamp(1, body.height.into()) as u16
    } else {
        (s.resources.len() + s.helpers.len()).clamp(1, 3) as u16
    };
    let agent_rows = if !focus && state.layout.priority[0] == Pane::Agents {
        ((u32::from(body.height) * 2 / 5) as u16).max(6)
    } else {
        6
    };
    let agent_limit = if focus {
        body.height.saturating_sub(4)
    } else {
        body.height
    };
    let events = s.events.len().clamp(1, EVENTS_DEFAULT) as u16;
    // A pane with nothing to show takes no room.
    let ranges = Pane::ALL.map(|pane| match pane {
        Pane::Plan => plan.as_ref().map(|_| (plan_height, plan_height)),
        Pane::Agents if view.agent_rows > 0 => Some((
            (header + rows.min(agent_rows)).min(agent_limit),
            header + rows,
        )),
        Pane::Agents => Some((5, 5)),
        Pane::Details => details
            .is_some()
            .then_some((details_full.min(4), details_full)),
        Pane::Resources => (focus
            || (shown.resources && (!s.resources.is_empty() || !s.helpers.is_empty())))
        .then_some((1, processes)),
        Pane::Events => shown.events.then_some((1, events)),
        Pane::Helpers => (shown.helpers && !s.helpers.is_empty()).then_some((0, 0)),
        Pane::Coverage => shown.coverage.then_some((0, 0)),
    });
    let room = Room {
        view,
        layout: &state.layout,
        size: body.as_size(),
        ranges,
        timeline: state.timeline,
    };
    let sizes = room.sizes(focus);
    state.placed = Some(sizes.map(|size| size.is_some()));
    if let Some(pane) = fit_check
        && sizes[pane as usize].is_none()
        && let Some(note) = refusal(pane, ranges[pane as usize].is_some())
    {
        state.pane_hint = Some((pane, note, at_ms + 5_000));
    }
    let Arrangement {
        slots,
        rules,
        header_gap,
        gaps,
    } = room.arrange(&sizes, plan_rules);
    let mut y = body.y + u16::from(header_gap);
    for slot in &slots {
        match *slot {
            Slot::Plan(h) => {
                if let Some(pane) = &plan {
                    let more = state.pane_key(t, "U", "details", w);
                    pane.draw(buf, Rect::new(x, y, w, h), rules, more, t);
                    state.usage_drawn = true;
                }
                y += h;
            }
            Slot::Agents(h) => {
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
    state: &mut UiState,
    ctx: &ViewContext,
    at_ms: u64,
) {
    let count = row.columns.len() as u16;
    let gap = 1;
    let free = rect.width.saturating_sub(gap * count.saturating_sub(1));
    let weights = row.weights(free);
    let parts: u16 = weights.iter().sum();
    let mut cx = rect.x;
    for (index, column) in row.columns.iter().enumerate() {
        let cw = if index + 1 == row.columns.len() {
            (rect.x + rect.width).saturating_sub(cx)
        } else {
            (u32::from(free) * u32::from(weights[index]) / u32::from(parts)) as u16
        };
        let mut cy = rect.y;
        // Show processes before wrapping notes. Spend the rest on CPU history.
        let mut spare = rect.height as usize;
        for &kind in column {
            let height = match kind {
                CardKind::Resources(_) => state.resources.row_count(view).max(1) + 3,
                _ => card_height(view, kind) as usize,
            };
            spare = spare.saturating_sub(height);
        }
        let mut free_height = rect.height;
        let mut notes = Vec::new();
        if column.contains(&CardKind::Coverage) {
            notes = coverage_lines(view, ctx, cw.saturating_sub(4) as usize, spare);
            free_height -= notes.len() as u16 + 2;
        }
        if column.contains(&CardKind::Helpers) {
            free_height -= card_height(view, CardKind::Helpers);
        }
        for &kind in column {
            let ch = match kind {
                CardKind::Events(_) => rect.height,
                CardKind::Resources(_) => free_height,
                CardKind::Coverage => notes.len() as u16 + 2,
                _ => card_height(view, kind),
            };
            let card = Rect::new(cx, cy, cw, ch);
            match kind {
                CardKind::Events(shown) => {
                    draw_events_card(buf, card, view, state, ctx, at_ms, shown)
                }
                CardKind::Resources(_) => resources::draw_card(buf, card, view, state, ctx),
                CardKind::Helpers => {
                    draw_helpers_card(buf, card, view, ctx, state.layout.spacing.into())
                }
                CardKind::Coverage => draw_coverage_card(buf, card, view, state, ctx, &notes),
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
