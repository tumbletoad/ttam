//! The session table: its columns, its scroll window and its rows.

use super::{
    ViewContext,
    columns::{Col, ColumnPlan, CtxMode, StateMode, ctx_width, plan_columns},
    dashboard::{card_block, card_inner, key_note, noted},
    is_stale,
    plan::{
        accounts,
        group::{Form, GroupUsage},
    },
    state::{Panel, UiState},
    text::{
        Align, ContextForm, Seg, Spinner, age, bytes, clean, context_share, cut_middle, did_last,
        fit, group_title, no_sessions, percent, plural, put, put_line, seg, short_effort,
        short_model, sparkline, spinner, spinner_phase, state_age, tokens, truncate, tw, width_of,
    },
    theme::{Palette, Role, Theme},
    timeline,
    tree::{AgentRow, tree_prefix},
    view::{GroupRow, Owned, Row, Shown, View},
};
use crate::config::Pane;
use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Borders, Widget},
};
use std::collections::HashMap;
use ttam_core::model::{Agent, Liveness, ProcessKey, Provider, ResourceUsage, WaitingFor};

pub(super) fn model_text(agent: &Agent, model: &str) -> String {
    match agent.effort.as_deref().filter(|e| !e.trim().is_empty()) {
        Some(effort) => format!("{}·{}", short_model(model), short_effort(effort)),
        None => short_model(model),
    }
}

pub(super) fn agent_name_text(agent: &Agent, depth: usize) -> String {
    let name = clean(agent.name.trim());
    match agent.agent_type.as_deref().map(str::trim) {
        Some(kind) if depth > 0 && !kind.is_empty() && kind != name => {
            format!("{} · {name}", clean(kind))
        }
        _ => name,
    }
}

/// Visible rows. Only the session table can pin a group above them.
#[derive(Clone, Copy, Debug)]
pub(super) struct Window {
    pub(super) sticky: Option<usize>,
    pub(super) start: usize,
    pub(super) end: usize,
}

fn max_offset(rows: &[Row], lines: usize) -> usize {
    let n = rows.len();
    if n <= lines || lines == 0 {
        return 0;
    }
    let first = n - lines;
    if first == 0 || lines == 1 || rows[first].is_group() {
        first
    } else {
        first + 1
    }
}

fn group_before(rows: &[Row], index: usize) -> Option<usize> {
    (0..index).rev().find(|&i| rows[i].is_group())
}

fn window(rows: &[Row], lines: usize, offset: usize) -> Window {
    let n = rows.len();
    if lines == 0 {
        return Window {
            sticky: None,
            start: 0,
            end: 0,
        };
    }
    if n <= lines {
        return Window {
            sticky: None,
            start: 0,
            end: n,
        };
    }
    let start = offset.min(max_offset(rows, lines));
    // A single line shows the row itself rather than its group.
    let sticky = if start > 0 && lines > 1 && !rows[start].is_group() {
        group_before(rows, start)
    } else {
        None
    };
    let cap = lines - usize::from(sticky.is_some());
    Window {
        sticky,
        start,
        end: (start + cap).min(n),
    }
}

/// Keep the selection visible; otherwise leave the offset where it is.
fn scroll_to(rows: &[Row], lines: usize, offset: &mut usize, selected: Option<usize>) {
    *offset = (*offset).min(max_offset(rows, lines));
    let Some(selected) = selected else {
        return;
    };
    for _ in 0..4 {
        let win = window(rows, lines, *offset);
        if selected < win.start {
            *offset = if selected > 0 && rows[selected - 1].is_group() {
                selected - 1
            } else {
                selected
            };
        } else if selected >= win.end {
            *offset += selected + 1 - win.end;
        } else {
            break;
        }
        *offset = (*offset).min(max_offset(rows, lines));
    }
}

pub(super) fn scroll_note(win: &Window, total: usize) -> Option<String> {
    let visible = win.end - win.start;
    if visible >= total {
        return None;
    }
    let arrow = if win.start == 0 {
        "↓"
    } else if win.end >= total {
        "↑"
    } else {
        "↕"
    };
    Some(format!("{}–{} of {total} {arrow}", win.start + 1, win.end))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_table(
    buf: &mut Buffer,
    rect: Rect,
    view: &View<'_>,
    state: &mut UiState,
    ctx: &ViewContext,
    at_ms: u64,
    gaps: bool,
    bordered: bool,
) {
    let t = ctx.theme;
    let s = view.s;
    if rect.height < 3 || rect.width < 8 {
        return;
    }
    let mut title = Vec::new();
    if state.searching || !state.filter.is_empty() {
        let room = usize::from(rect.width.saturating_sub(4));
        let value = if state.searching {
            format!("{}▏", clean(&state.filter))
        } else {
            format!("\"{}\"", clean(&state.filter))
        };
        let short = "/ ";
        let value_width = tw(&value);
        let preferred = if state.searching { short } else { "filter " };
        let count_room = |prefix: &str| room.saturating_sub(prefix.len() + value_width + 3);
        let count = view.filter_count(count_room(preferred), count_room(short));
        let mut suffix = format!(" · {count}");
        let hint = " · Esc clears";
        if !state.searching && short.len() + value_width + tw(&suffix) + tw(hint) <= room {
            suffix.push_str(hint);
        }
        let space = room.saturating_sub(tw(&suffix));
        let prefix = if preferred.len() + value_width <= space {
            preferred
        } else {
            short
        };
        title.push(seg(prefix, t.s(Role::Dim)));
        title.push(seg(
            cut_middle(&value, space.saturating_sub(prefix.len())),
            t.s(Role::Bright),
        ));
        title.push(seg(suffix, t.s(Role::Dim)));
    }
    let stale = is_stale(s, at_ms, ctx.interval);
    let spacing = state.layout.spacing.into();
    let width = rect.width.saturating_sub(if bordered { 4 } else { 2 }) as usize;
    let plan = if state.timeline {
        // The border's own two cells, and the two beside it.
        let borderless = if bordered { 0 } else { 4 };
        timeline::plan_with_hour(view, ctx, width, borderless, spacing)
    } else {
        plan_columns(view, ctx, width, spacing)
    };
    // The keys that show more of the table, for its frame.
    let mut keys = Vec::new();
    if view.agent_rows > 0 {
        let hides = if state.timeline { "hide " } else { "" };
        keys.push(("t", format!("{hides}timeline")));
    }
    // PLAN names this one in its own frame.
    let plan_shown = state
        .placed
        .is_some_and(|placed| placed[Pane::Plan as usize]);
    if !plan_shown && (!s.account_usage.is_empty() || ctx.live_usage.any()) {
        keys.push(("U", "usage".into()));
    }
    if !s.resources.is_empty() || !s.helpers.is_empty() {
        keys.push(("R", "resources".into()));
    }
    let pauses = state.on_dashboard() && view.agent_rows > 0;
    let has_total = plan
        .hour
        .as_ref()
        .is_some_and(|hour| !hour.total.is_empty());
    if let Some(hour) = &plan.hour {
        // Without a border the scroll note needs its room on the same rule,
        // and so do the keys before the long form of the summary.
        let (note, spare) = match bordered {
            true => (5, 0),
            false => (22, key_note(t, &keys, None).width()),
        };
        let room = width.saturating_sub(width_of(&title) + note);
        let summary = hour.summary(room, spare, pauses, t);
        if !title.is_empty() && !summary.is_empty() {
            title.push(seg(" · ", t.s(Role::Dim)));
        }
        title.extend(summary);
    }
    if !state.on_dashboard() {
        keys.clear();
    } else if pauses && !bordered && !has_total {
        keys.push(("W", "pauses".into()));
    }
    // TIMELINE's legend grows into the cells that would be left for this one.
    if pauses && !state.timeline {
        keys.push(("P", "projects".into()));
    }
    // On one rule the title comes first.
    let room = match bordered {
        true => width,
        false => width.saturating_sub(width_of(&title) + 2),
    };
    // Without a border, the rule under the header carries the title, the
    // scroll note and the stale colour, and the cell left of the table the
    // selection mark.
    let (mut block, inner) = if bordered {
        let border = if stale { Role::Red } else { Role::Track };
        let spare = width.saturating_sub(width_of(&title));
        let mut block = card_block(t, title, border);
        if pauses && !has_total {
            let hint = key_note(t, &[("W", "pauses")], None);
            if hint.width() <= spare {
                block = block.title_top(hint);
            }
        }
        (block, card_inner(rect))
    } else {
        let rule = if stale { Role::Red } else { Role::Rule };
        let block = card_block(t, title, rule).borders(Borders::TOP);
        (
            block,
            Rect::new(rect.x + 1, rect.y, rect.width - 2, rect.height),
        )
    };
    let frame = if bordered {
        rect
    } else {
        Rect::new(inner.x, inner.y + 1, inner.width, 1)
    };
    let data_lines = inner.height.saturating_sub(2) as usize;

    // Header and rule.
    if inner.height >= 1 {
        let mut header = Vec::new();
        for (index, &(col, w)) in plan.cols.iter().enumerate() {
            if index > 0 {
                header.extend(fit(vec![], plan.gap, Align::Left));
            }
            let (label, align) = column_header(col, w, plan.state);
            header.extend(fit(vec![seg(label, t.s(Role::Dim))], w, align));
        }
        put_line(buf, inner.x, inner.y, width, &Line::from(header));
    }
    if bordered && inner.height >= 2 {
        put(
            buf,
            inner.x,
            inner.y + 1,
            width,
            vec![seg("─".repeat(width), t.s(Role::Rule))],
            Align::Left,
        );
        if let Some(hour) = &plan.hour
            && let Some((before, cells)) = plan.span(Col::Hour)
            && let Some(work) = hour.work_line(before, plan.width(Col::Worked) > 0, t)
        {
            put(buf, inner.x, inner.y + 1, before + cells, work, Align::Left);
        }
    }
    if view.agent_rows == 0 {
        let message = if s.generation == 0 {
            "◌ collecting…".to_owned()
        } else if !state.filter.is_empty() {
            let detail = format!(
                "No sessions match \"{}\". Esc clears the filter.",
                clean(&state.filter)
            );
            if tw(&detail) <= width {
                detail
            } else if width >= tw("No matches. Esc clears") {
                "No matches. Esc clears".into()
            } else {
                "No matches".into()
            }
        } else {
            Some(no_sessions())
                .filter(|long| long.chars().count() <= width)
                .unwrap_or_else(|| "No sessions found.".to_owned())
        };
        if data_lines > 0 {
            put(
                buf,
                inner.x,
                inner.y + 2,
                width,
                vec![seg(message, t.s(Role::Dim))],
                Align::Left,
            );
        }
        noted(block, t, &keys, None, room, bordered).render(frame, buf);
        state.viewport = data_lines;
        return;
    }

    // Rows, with blank gaps between groups only when everything fits.
    let rows: Vec<Row> = if gaps {
        let mut out = Vec::new();
        for (index, row) in view.rows.iter().enumerate() {
            if index > 0 && row.is_group() {
                out.push(Row::Gap);
            }
            out.push(row.clone());
        }
        out
    } else {
        view.rows.clone()
    };
    // Preview the pause's session above the list, without moving the
    // dashboard's selection or scroll position until Enter.
    let preview = match state.panel {
        Panel::Pauses => state.pauses.session(),
        Panel::Events => state.events.session(view, state.demo),
        _ => None,
    };
    let selected = preview.or(state.selected_id.as_deref()).and_then(|id| {
        rows.iter()
            .position(|row| matches!(row, Row::Agent(a) if s.agents[a.index].id == id))
    });
    let mut offset = state.offset;
    if state.viewport != data_lines && state.viewport > 0 && data_lines > 0 {
        // Keep the selection at the same relative height across a resize.
        if let Some(sel) = selected {
            let rel = sel.saturating_sub(state.offset).min(state.viewport - 1);
            let scaled = rel * data_lines / state.viewport;
            offset = sel.saturating_sub(scaled.min(data_lines - 1));
        }
    }
    scroll_to(&rows, data_lines, &mut offset, selected);
    if preview.is_none() {
        state.offset = offset;
        state.viewport = data_lines;
    }
    let win = window(&rows, data_lines, offset);
    // Beside none of its values, a host's label says least.
    let labels_go = HOST_COLUMNS.iter().all(|&col| plan.span(col).is_none());
    let lefts = |width| {
        let lefts = group_lefts(
            view,
            |g, form| group_heading(g, form.sessions, form.subagents, t),
            |g, left| title_room(view, g, left, &plan, width, t),
            (width, labels_go),
            at_ms,
            t,
        );
        (lefts, width)
    };
    // Whether every group line has its heading, its usage with the reset and
    // its shared host's label.
    let whole = |(lefts, width): &(HashMap<&str, GroupLeft>, usize)| {
        let mut groups = rows.iter().filter_map(|row| match row {
            Row::Group(group) => Some(group),
            _ => None,
        });
        groups.all(|group| {
            let left = &lefts[group.home_id.as_str()];
            let host = group.hosts.first().copied().filter(|_| left.label);
            let host = (group.provider, host);
            let placed = host_line(view, left.segs.clone(), host, &plan, *width, t);
            let cells = |piece| {
                let placed = placed.iter().find(|placed| placed.piece == piece);
                placed.map_or(0, |placed| placed.width)
            };
            let labelled = group.hosts.is_empty() || cells(Piece::Label) > 0;
            left.whole && labelled && cells(Piece::Title) >= width_of(&left.segs)
        })
    };
    // In a window with WROTE the totals of a group's hour stand under WORKED,
    // WAITED and WROTE. They take no line's room where the table has CPU, MEM
    // or PID, before which a shared host's line ends. Else they need whole
    // lines beside them.
    let before = plan.span(Col::Wrote).and(plan.span(Col::Worked));
    let beside = before.map(|(x, _)| lefts(x.saturating_sub(plan.gap)));
    let beside = beside.filter(|beside| !labels_go || whole(beside));
    let totals = plan.hour.as_ref().filter(|_| beside.is_some());
    let (lefts, left_width) = beside.unwrap_or_else(|| lefts(width));
    let mut draw_group = |buf: &mut Buffer, y: u16, g: &GroupRow| {
        let left = lefts[g.home_id.as_str()].clone();
        state.usage_drawn |= left.usage;
        let host = g.hosts.first().copied().filter(|_| left.label);
        let at = (inner.x, y, left_width);
        draw_host_line(buf, at, view, left.segs, (g.provider, host), &plan, t);
        let rest = inner.x + left_width as u16;
        put(buf, rest, y, width - left_width, vec![], Align::Left);
        let totals = totals.and_then(|hour| hour.groups.get(&g.home_id));
        for (col, total) in timeline::Timeline::TOTALS
            .into_iter()
            .zip(totals.into_iter().flatten())
        {
            if let Some((x, width)) = plan.span(col) {
                let x = inner.x + x as u16;
                put(buf, x, y, width, vec![total.clone()], Align::Right);
            }
        }
    };
    let mut y = inner.y + 2;
    if let Some(group) = win.sticky
        && let Row::Group(g) = &rows[group]
    {
        draw_group(buf, y, g);
        y += 1;
    }
    for (pos, row) in rows.iter().enumerate().take(win.end).skip(win.start) {
        match row {
            Row::Group(g) => draw_group(buf, y, g),
            Row::Host(provider, host) => draw_host_line(
                buf,
                (inner.x, y, left_width),
                view,
                vec![],
                (*provider, Some(*host)),
                &plan,
                ctx.theme,
            ),
            Row::Agent(a) => {
                let line = Line::from(agent_cells(view, a, &plan, ctx, at_ms));
                put_line(buf, inner.x, y, width, &line);
                if view.shown[a.index] == Shown::Working
                    && let Some((x, _)) = plan.span(Col::State)
                {
                    state.spinners.push(Spinner {
                        x: inner.x + x as u16,
                        y,
                        cell: Cell::default(),
                        phase: spinner_phase(&s.agents[a.index]),
                    });
                }
                if Some(pos) == selected {
                    let row_rect = Rect::new(inner.x - 1, y, inner.width + 2, 1);
                    buf.set_style(row_rect, t.selected());
                    if let Some(cell) = buf.cell_mut((inner.x - 1, y)) {
                        cell.set_symbol("›").set_style(t.s(Role::Bright));
                    }
                    // Strong text on the selected row.
                    let (name_x, name_w) = plan.span(Col::Agent).unwrap_or((0, 0));
                    let (name_x, name_w) = (inner.x + name_x as u16, name_w as u16);
                    for cx in name_x..name_x + name_w {
                        if let Some(cell) = buf.cell_mut((cx, y))
                            && cell.symbol() != " "
                            && cell.style().fg != t.color(Role::Shade)
                        {
                            cell.modifier.insert(Modifier::BOLD);
                            if let Some(color) = t.color(Role::Bright) {
                                cell.fg = color;
                            }
                        }
                    }
                }
            }
            Row::Gap => {}
        }
        y += 1;
    }
    let total = rows.len();
    let place = scroll_note(&win, total);
    let mut room = room;
    if bordered && let Some(hour) = &plan.hour {
        // Of the legend and the keys, the last entry of the legend goes first,
        // then R, the rest of the legend, U and `t`.
        let beside = |shown: usize| {
            let keys = key_note(t, &keys[..shown], place.as_deref()).width();
            room.saturating_sub(keys + 2)
        };
        let before_r = keys.iter().take_while(|(key, _)| *key != "R").count();
        let legend = hour.legend_line(beside(before_r), beside(keys.len()));
        if !legend.is_empty() {
            room = room.saturating_sub(width_of(&legend) + 2);
            let marks = legend.into_iter().map(|s| Span::styled(s.text, s.style));
            let marks = std::iter::once(Span::raw(" ")).chain(marks);
            block = block.title_bottom(Line::from_iter(marks.chain([Span::raw(" ")])));
        }
    }
    noted(block, t, &keys, place.as_deref(), room, bordered).render(frame, buf);
}

/// A column's header in `width` cells, and how the column aligns.
pub(super) fn column_header(col: Col, width: usize, state: StateMode) -> (String, Align) {
    let (label, align) = match col {
        Col::State => (
            if state == StateMode::Mark {
                ""
            } else {
                "STATE"
            },
            Align::Left,
        ),
        Col::Surface if width >= 7 => ("SURFACE", Align::Left),
        Col::Surface => ("SURF", Align::Left),
        Col::Agent => ("AGENT", Align::Left),
        Col::Last if width >= 13 => ("LAST ACTIVITY", Align::Left),
        Col::Last => ("LAST", Align::Left),
        Col::Context => ("CONTEXT", Align::Left),
        Col::Model => ("MODEL", Align::Left),
        Col::Cpu => ("CPU", Align::Left),
        Col::Project => ("PROJECT", Align::Left),
        Col::Mem => ("MEM", Align::Right),
        Col::Up => ("UP", Align::Right),
        Col::Pid => ("PID", Align::Right),
        Col::Hour => return (timeline::axis(width), Align::Left),
        Col::Worked => ("WORKED", Align::Right),
        Col::Waited => ("WAITED", Align::Right),
        Col::Wrote => ("WROTE", Align::Right),
    };
    (label.to_owned(), align)
}

/// `▍CODEX · codex-work   4 sessions · 1 subagent`, the counts only with
/// `sessions` and the subagents only with `subagents` too.
pub(super) fn group_heading(
    group: &GroupRow,
    sessions: bool,
    subagents: bool,
    t: Theme,
) -> Vec<Seg> {
    let mut left = group_title_segs(group.provider, &group.profile, t);
    if !sessions {
        return left;
    }
    left.push(seg("   ", Style::default()));
    left.push(seg(
        plural(group.sessions, "session", "sessions"),
        t.s(Role::Dim),
    ));
    if subagents && group.subagents > 0 {
        left.push(seg(" · ", t.s(Role::Dim)));
        left.push(seg(
            plural(group.subagents, "subagent", "subagents"),
            t.s(Role::Dim),
        ));
    }
    left
}

/// What a shared host's line does without where it has no room for all.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HostLine {
    Whole,
    NoLabel,
    NoUsage,
}

/// A group line's part before its host's label.
#[derive(Clone)]
struct GroupLeft {
    segs: Vec<Seg>,
    /// It has the usage of its home's account.
    usage: bool,
    /// It has that, if any, with the time until the reset.
    whole: bool,
    /// The label of its shared host stands after it, where there is room.
    label: bool,
}

/// Each group line's left part by home: its heading and the usage of its
/// home's account, at one column for every line. A line fits
/// where it ends within its `room`; a shared host narrows that room below
/// `width`. Try to keep labels and session counts whole. Where an account
/// warning competes with a shared host, try shorter headings first. If host
/// lines still cannot fit, they lose their labels where `labels_go`, and else
/// their usage, which stays on the other lines. Only a visible account
/// warning justifies narrowing the gaps.
fn group_lefts<'v>(
    view: &'v View<'_>,
    heading: impl Fn(&GroupRow, &Form) -> Vec<Seg>,
    room: impl Fn(&GroupRow, &[Seg]) -> usize,
    (width, labels_go): (usize, bool),
    at_ms: u64,
    t: Theme,
) -> HashMap<&'v str, GroupLeft> {
    let groups: Vec<&GroupRow> = view
        .rows
        .iter()
        .filter_map(|row| match row {
            Row::Group(group) => Some(group),
            _ => None,
        })
        .collect();
    let accounts = accounts(&view.s.account_usage, &view.s.homes);
    let usages: Vec<Option<GroupUsage>> = groups
        .iter()
        .map(|group| {
            let account = accounts
                .iter()
                .find(|a| a.homes.iter().any(|(e, _)| e.home_id == group.home_id))?;
            Some(GroupUsage::of(account, &group.home_id, at_ms, t))
        })
        .collect();
    let widest = usages.iter().flatten().map(GroupUsage::label_width).max();
    let has_account_limit = usages.iter().flatten().any(GroupUsage::account_limited);
    let full = Form {
        sessions: true,
        subagents: true,
        long_cue: true,
        full_state: true,
        reset: true,
        slot: widest.unwrap_or(0).min(20),
        tight: false,
    };
    let mut forms = vec![full];
    let steps: [fn(&mut Form); 4] = [
        |form| form.subagents = false,
        |form| form.long_cue = false,
        |form| form.full_state = false,
        |form| form.reset = false,
    ];
    for step in steps {
        let mut form = forms[forms.len() - 1];
        step(&mut form);
        forms.push(form);
    }
    let whole = forms.len();
    let last = forms[whole - 1];
    forms.extend((8..last.slot).rev().map(|slot| Form { slot, ..last }));
    let names = Form {
        sessions: false,
        ..forms[forms.len() - 1]
    };
    forms.push(names);
    if has_account_limit {
        forms.push(Form {
            tight: true,
            ..names
        });
    }
    let without = |group: &GroupRow, usage: &Option<_>| GroupLeft {
        segs: heading(group, &full),
        usage: false,
        whole: usage.is_none(),
        label: true,
    };
    let lay = |form: &Form, host: HostLine| {
        let headings: Vec<Vec<Seg>> = groups.iter().map(|group| heading(group, form)).collect();
        let gap = if form.tight { 1 } else { 3 };
        let start = headings.iter().map(|h| width_of(h)).max().unwrap_or(0) + gap;
        let mut lines = Vec::new();
        let mut shows_account_limit = false;
        for ((group, mut left), usage) in groups.iter().zip(headings).zip(&usages) {
            if let Some(usage) = usage {
                let room = match host {
                    HostLine::NoLabel => width,
                    HostLine::Whole | HostLine::NoUsage => room(group, &left),
                };
                let segs = usage.segs(*form, t, room.saturating_sub(start));
                if start + width_of(&segs) <= room {
                    shows_account_limit |= usage.account_limited();
                    left.push(seg(" ".repeat(start - width_of(&left)), Style::default()));
                    left.extend(segs);
                    let left = GroupLeft {
                        segs: left,
                        usage: true,
                        whole: form.reset,
                        label: host != HostLine::NoLabel,
                    };
                    lines.push((group.home_id.as_str(), left));
                    continue;
                }
                if host != HostLine::NoUsage || room == width {
                    return None;
                }
            }
            lines.push((group.home_id.as_str(), without(group, usage)));
        }
        // A note crowded out by a shared host must not lower the threshold
        // for ordinary usage on other lines. It also governs live queries.
        (!form.tight || shows_account_limit).then_some(lines)
    };
    let laid = widest.and_then(|_| {
        // An account warning can cost more or less space than the period it
        // precedes. Try shorter headings before a shared host's line loses
        // anything.
        let all = if has_account_limit {
            &forms[..]
        } else {
            &forms[..whole]
        };
        let first = |forms: &[Form], host| forms.iter().find_map(|form| lay(form, host));
        first(all, HostLine::Whole)
            .or_else(|| first(&forms, HostLine::NoLabel).filter(|_| labels_go))
            .or_else(|| first(&forms, HostLine::NoUsage))
    });
    laid.unwrap_or_else(|| {
        let lines = groups.iter().zip(&usages);
        lines
            .map(|(group, usage)| (group.home_id.as_str(), without(group, usage)))
            .collect()
    })
    .into_iter()
    .collect()
}

/// The cells a group line's `left` part may fill in a table `width` cells
/// wide: up to its shared host's label or first column.
fn title_room(
    view: &View<'_>,
    group: &GroupRow,
    left: &[Seg],
    plan: &ColumnPlan,
    width: usize,
    t: Theme,
) -> usize {
    let host = (group.provider, group.hosts.first().copied());
    host_line(view, left.to_vec(), host, plan, width, t)
        .into_iter()
        .find(|placed| placed.piece == Piece::Title)
        .map_or(0, |placed| placed.width)
}

/// A shared host's line: `left` from the start, then the host's CPU, memory
/// and PID in the table's own CPU, MEM and PID columns, aligned like a
/// session row's. `host · 3 threads` sits in the free cells just left of the
/// first of those columns, with the PID after `host` when the PID column is
/// not shown. The thread count goes first when `left` needs the room.
/// Without any of those columns `host PID · 3 threads` ends at the table's
/// last column, where the title and the usage leave room for it.
fn draw_host_line(
    buf: &mut Buffer,
    (x, y, width): (u16, u16, usize),
    view: &View<'_>,
    left: Vec<Seg>,
    host: (Provider, Option<ProcessKey>),
    plan: &ColumnPlan,
    t: Theme,
) {
    // Blank the line first: the pieces below leave cells between them.
    put(buf, x, y, width, vec![], Align::Left);
    for placed in host_line(view, left, host, plan, width, t) {
        put(
            buf,
            x + placed.x as u16,
            y,
            placed.width,
            placed.segs,
            placed.align,
        );
    }
}

/// The columns in which a shared host's line has the host's own values.
const HOST_COLUMNS: [Col; 3] = [Col::Cpu, Col::Mem, Col::Pid];

/// What a part of a group's header line or a shared host's line holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Piece {
    Title,
    Label,
    Cpu,
    Mem,
    Pid,
}

pub(super) struct Placed {
    pub(super) piece: Piece,
    x: usize,
    width: usize,
    pub(super) segs: Vec<Seg>,
    align: Align,
}

/// The pieces of [`draw_host_line`] that fit in `width` cells.
pub(super) fn host_line(
    view: &View<'_>,
    left: Vec<Seg>,
    (provider, host): (Provider, Option<ProcessKey>),
    plan: &ColumnPlan,
    width: usize,
    t: Theme,
) -> Vec<Placed> {
    let mut pieces: Vec<Placed> = Vec::new();
    let mut label = None;
    if let Some(host) = host {
        let resource = view.host(host).usage;
        let mut column = |piece, col, segs| {
            if let Some((x, width)) = plan.span(col) {
                pieces.push(Placed {
                    piece,
                    x,
                    width,
                    segs,
                    align: Align::Right,
                });
            }
        };
        column(
            Piece::Cpu,
            Col::Cpu,
            match resource {
                Some(r) => cpu_segs(r, provider, t),
                None => vec![seg("—", t.s(Role::Shade))],
            },
        );
        if let Some(r) = resource {
            column(
                Piece::Mem,
                Col::Mem,
                vec![seg(bytes(r.rss_bytes), t.s(Role::Soft))],
            );
        }
        column(
            Piece::Pid,
            Col::Pid,
            vec![seg(host.pid.to_string(), t.s(Role::Faint))],
        );
        let pid = plan.span(Col::Pid);
        // The label ends just left of the first host column, or without any
        // of them at the end of the table's last column.
        let end = match pieces.iter().map(|piece| piece.x).min() {
            Some(anchor) => anchor.saturating_sub(plan.gap),
            None => plan.end().min(width),
        };
        let mut segs = vec![seg("host", t.s(Role::Dim))];
        if pid.is_none() {
            segs.push(seg(format!(" {}", host.pid), t.s(Role::Faint)));
        }
        let threads = view.host(host).threads;
        let note = seg(
            format!(" · {}", plural(threads, "thread", "threads")),
            t.s(Role::Dim),
        );
        // The thread count goes first when the title needs the room.
        if width_of(&left) + 2 + width_of(&segs) + tw(&note.text) <= end {
            segs.push(note);
        }
        // Without room for the label, the title keeps the line, and without
        // host columns the label never cuts the title. A line of its own
        // always shows the label, cut when it must be.
        label = if left.is_empty() {
            let shown = width_of(&segs).min(end);
            Some((end - shown, segs))
        } else if pieces.is_empty() && width_of(&left) + 2 + width_of(&segs) > end {
            None
        } else {
            end.checked_sub(width_of(&segs) + 2)
                .map(|start| (start + 2, segs))
        };
    }
    // The title gives way to the host's label and values, never the other
    // way round.
    let room = match &label {
        Some((start, _)) => start.saturating_sub(2),
        None => pieces
            .iter()
            .map(|piece| piece.x.saturating_sub(1))
            .min()
            .unwrap_or(width),
    };
    if !left.is_empty() {
        pieces.insert(
            0,
            Placed {
                piece: Piece::Title,
                x: 0,
                width: room.min(width),
                segs: left,
                align: Align::Left,
            },
        );
    }
    if let Some((start, segs)) = label {
        let shown = width_of(&segs).min(width - start.min(width));
        pieces.push(Placed {
            piece: Piece::Label,
            x: start,
            width: shown,
            segs,
            align: Align::Left,
        });
    }
    pieces.retain(|placed| placed.x + placed.width <= width);
    pieces
}

/// A process's CPU cell: its sparkline of known rates, right-aligned in
/// seven cells, and its percentage, `—` while no rate is known.
fn cpu_segs(r: &ResourceUsage, provider: Provider, t: Theme) -> Vec<Seg> {
    let spark = sparkline(&r.cpu_history, 7, t.provider_detail(provider), t);
    let mut segs = Vec::new();
    if spark.len() < 7 {
        segs.push(seg(" ".repeat(7 - spark.len()), Style::default()));
    }
    segs.extend(spark);
    segs.push(match r.cpu_percent {
        Some(cpu) => seg(format!(" {:>4}", percent(cpu)), t.s(cpu_role(cpu))),
        None => seg(format!(" {:>4}", "—"), t.s(Role::Shade)),
    });
    segs
}

/// `▍CODEX · codex-work`: the provider in bold, a named profile in the same hue.
fn group_title_segs(provider: Provider, profile: &str, t: Theme) -> Vec<Seg> {
    let role = t.provider(provider);
    let title = group_title(provider, profile);
    let mut segs = vec![seg("▍", t.s(role))];
    match title.split_once(" · ") {
        Some((base, rest)) => {
            segs.push(seg(base.to_owned(), t.bold(role)));
            segs.push(seg(format!(" · {rest}"), t.s(role)));
        }
        None => segs.push(seg(title, t.bold(role))),
    }
    segs
}

fn agent_cells(
    view: &View<'_>,
    row: &AgentRow,
    plan: &ColumnPlan,
    ctx: &ViewContext,
    at_ms: u64,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (index, &(col, width)) in plan.cols.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(" ".repeat(plan.gap)));
        }
        let (segs, align) = cell(view, row, plan, col, width, ctx, at_ms);
        spans.extend(fit(segs, width, align));
    }
    spans
}

fn state_segs(view: &View<'_>, index: usize, mode: StateMode, t: Theme, at_ms: u64) -> Vec<Seg> {
    let agent = &view.s.agents[index];
    let shown = view.shown[index];
    let style = if agent.liveness == Liveness::Reported {
        t.soft(shown.role())
    } else {
        t.s(shown.role())
    };
    let glyph = if shown == Shown::Working {
        spinner(spinner_phase(agent), at_ms)
    } else {
        shown.glyph()
    };
    let glyph_style = if agent.liveness == Liveness::Reported {
        style.remove_modifier(Modifier::ITALIC)
    } else {
        style
    };
    let mut segs = vec![seg(glyph, glyph_style)];
    if let StateMode::Age(cells) = mode {
        // What a session asks of you says more than that it waits.
        let word = agent.waiting_for.map_or(shown.label(), WaitingFor::label);
        segs.push(seg(format!(" {word}"), style));
        if let Some(ms) = view.state_age(index) {
            let cells = 8 - tw(word) + cells;
            segs.push(seg(format!("{:>1$}", state_age(ms), cells), style));
        }
    }
    segs
}

/// Last activity: green within 10 s, bright within 5 min, then subdued,
/// but not where a working agent has been silent for long.
fn last_age_role(ago_ms: u64, silent: bool) -> Role {
    if silent {
        Role::Orange
    } else if ago_ms < 10_000 {
        Role::Green
    } else if ago_ms < 300_000 {
        Role::Text
    } else {
        Role::Subtle
    }
}

/// CPU percentages under 1% recede.
pub(super) fn cpu_role(cpu: f32) -> Role {
    if cpu >= 1.0 { Role::Text } else { Role::Dim }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn cell(
    view: &View<'_>,
    row: &AgentRow,
    plan: &ColumnPlan,
    col: Col,
    width: usize,
    ctx: &ViewContext,
    at_ms: u64,
) -> (Vec<Seg>, Align) {
    let t = ctx.theme;
    let agent = &view.s.agents[row.index];
    let shade_dash = || vec![seg("—", t.s(Role::Shade))];
    // A stopped process recedes: its name, project and model turn dim.
    let stopped = view.shown[row.index] == Shown::Suspended;
    match col {
        Col::State => (
            state_segs(view, row.index, plan.state, t, at_ms),
            Align::Left,
        ),
        Col::Agent => {
            let prefix = tree_prefix(row);
            let mut segs = vec![seg(prefix.clone(), t.s(Role::Track))];
            let name_style = if stopped || view.parents_only.contains(&row.index) {
                t.s(Role::Dim)
            } else if row.depth == 0 {
                t.bold(Role::Bright)
            } else {
                t.s(Role::Text)
            };
            let name = clean(agent.name.trim());
            match agent.agent_type.as_deref().map(str::trim) {
                Some(kind) if row.depth > 0 && !kind.is_empty() && kind != name => {
                    segs.push(seg(clean(kind), t.s(t.provider_detail(agent.provider))));
                    segs.push(seg(" · ", t.s(Role::Dim)));
                    segs.push(seg(name, name_style));
                }
                _ => segs.push(seg(name, name_style)),
            }
            (segs, Align::Left)
        }
        Col::Surface => match &view.surface[row.index] {
            Some(surface) => (
                vec![seg(
                    surface.clone(),
                    t.s(if stopped { Role::Dim } else { Role::Subtle }),
                )],
                Align::Left,
            ),
            None if row.depth == 0 => (shade_dash(), Align::Left),
            None => (vec![], Align::Left),
        },
        Col::Last => {
            let cells = plan.last_age;
            let mut segs = match agent.last_activity_ms {
                Some(at) => {
                    let ago = at_ms.saturating_sub(at);
                    vec![seg(
                        format!("{:>cells$}", age(ago)),
                        t.s(last_age_role(ago, view.silent[row.index])),
                    )]
                }
                None => vec![seg(format!("{:>cells$}", "—"), t.s(Role::Shade))],
            };
            if plan.tool
                && let Some(did) = did_last(agent)
            {
                segs.push(seg("  ", Style::default()));
                let role = match view.shown[row.index] {
                    Shown::Working => Role::Purple,
                    Shown::Failed => Role::Red,
                    _ => Role::Subtle,
                };
                segs.push(seg(
                    truncate(&did, width.saturating_sub(cells + 2)),
                    t.s(role),
                ));
            }
            (segs, Align::Left)
        }
        Col::Context => (context_segs(agent, plan.ctx, t), Align::Left),
        Col::Model => match &agent.model {
            Some(model) => {
                let short = short_model(model);
                let effort = agent
                    .effort
                    .as_deref()
                    .filter(|e| !e.trim().is_empty())
                    .map(short_effort);
                let role = if stopped { Role::Dim } else { Role::Accent };
                let mut segs = vec![seg(short.clone(), t.s(role))];
                if let Some(effort) = effort
                    && tw(&short) + 1 + tw(&effort) <= width
                {
                    segs.push(seg("·", t.s(Role::Dim)));
                    segs.push(seg(effort, t.s(role)));
                }
                (segs, Align::Left)
            }
            None => (shade_dash(), Align::Left),
        },
        Col::Cpu => match view.owned(row.index) {
            Owned::Own(Some(r)) => (cpu_segs(r, agent.provider, t), Align::Right),
            Owned::Own(None) => (shade_dash(), Align::Right),
            Owned::Hosted(host) => (
                vec![seg(format!("↳ {}", host.pid), t.s(Role::Dim))],
                Align::Left,
            ),
            Owned::InParent => (vec![], Align::Left),
        },
        Col::Project if row.depth == 0 => {
            let role = |role| t.s(if stopped { Role::Dim } else { role });
            let styles = [Role::Soft, Role::Purple].map(role);
            let segs = plan.folders.segs(agent, width, ctx, styles);
            (segs.unwrap_or_default(), Align::Left)
        }
        Col::Project => (vec![], Align::Left),
        Col::Mem => match view.owned(row.index) {
            Owned::Own(Some(r)) => (vec![seg(bytes(r.rss_bytes), t.s(Role::Soft))], Align::Right),
            _ => (vec![], Align::Right),
        },
        Col::Up => match agent.started_at_ms {
            Some(start) => (
                vec![seg(age(at_ms.saturating_sub(start)), t.s(Role::Subtle))],
                Align::Right,
            ),
            None => (shade_dash(), Align::Right),
        },
        Col::Pid => match view.owned(row.index) {
            Owned::Own(_) => (
                vec![seg(agent.owner.pid.to_string(), t.s(Role::Faint))],
                Align::Right,
            ),
            _ => (vec![], Align::Right),
        },
        Col::Hour | Col::Worked | Col::Waited | Col::Wrote => {
            let hour = plan.hour.as_ref().and_then(|t| t.rows.get(&row.index));
            match (hour, col) {
                (Some(hour), Col::Hour) => (hour.strip.clone(), Align::Left),
                (Some(hour), Col::Worked) => (vec![hour.worked.clone()], Align::Right),
                (Some(hour), Col::Waited) => (vec![hour.waited.clone()], Align::Right),
                (Some(hour), _) => (vec![hour.wrote.clone()], Align::Right),
                (None, _) => (vec![], Align::Left),
            }
        }
    }
}

/// Green below 60%, yellow from 60%, red from 90%.
pub(super) fn severity(fraction: f64) -> Role {
    if fraction >= 0.9 {
        Role::Red
    } else if fraction >= 0.6 {
        Role::Yellow
    } else {
        Role::Green
    }
}

/// A heavy-line meter: the filled part in its severity color on an empty
/// track. Without color the empty cells use a thin line instead.
pub(super) fn meter(fraction: f64, cells: usize, t: Theme) -> Vec<Seg> {
    meter_in(fraction, cells, severity(fraction), t)
}

pub(super) fn meter_in(fraction: f64, cells: usize, fill: Role, t: Theme) -> Vec<Seg> {
    let fraction = fraction.clamp(0.0, 1.0);
    let mut filled = (fraction * cells as f64).round() as usize;
    if fraction > 0.0 {
        filled = filled.max(1);
    }
    vec![
        seg("━".repeat(filled), t.s(fill)),
        seg(empty_track(t).repeat(cells - filled), t.s(Role::Track)),
    ]
}

pub(super) fn empty_track(t: Theme) -> &'static str {
    if t.palette == Palette::Mono {
        "─"
    } else {
        "━"
    }
}

/// Keep the unit in the four cells after the plus, including the step
/// from +999k to +1.0M. Larger SI prefixes fit every u64 count.
fn short_count(n: u64) -> String {
    if n < 999_500 {
        return tokens(n);
    }
    let mut value = n as f64 / 1e6;
    for unit in ['M', 'G', 'T', 'P', 'E'] {
        if value < 9.95 {
            return format!("{value:.1}{unit}");
        }
        if value < 999.5 {
            return format!("{value:.0}{unit}");
        }
        value /= 1e3;
    }
    unreachable!("u64::MAX is less than 19 × 10^18")
}

pub(super) fn table_tokens(used: u64) -> String {
    let count = tokens(used);
    if count.len() > 5 {
        short_count(used)
    } else {
        count
    }
}

fn shared_context(pid: u32, width: usize) -> String {
    for prefix in ["↳ shared ", "↳ "] {
        let label = format!("{prefix}{pid}");
        if tw(&label) <= width {
            return label;
        }
    }
    // Never cut a PID into another number. DETAILS has the full writer.
    "↳ shared".into()
}

/// Fixed slots for every provider: bar(5) tokens(5) percent(4) +output.
/// The bar and output need different evidence. Either one can fit alone.
fn context_segs(agent: &Agent, mode: CtxMode, t: Theme) -> Vec<Seg> {
    if let Some(writer) = agent.shared_with {
        let text = shared_context(writer.pid, ctx_width(mode));
        return vec![seg(text, t.s(Role::Shade))];
    }
    let usage = &agent.usage;
    let delta = usage.output_since_start.filter(|&n| n > 0);
    let mut segs = Vec::new();
    match (
        usage.context_tokens,
        usage.context_capacity.filter(|&c| c > 0),
    ) {
        (Some(used), Some(capacity)) => {
            if mode.meter {
                segs.extend(meter(used as f64 / capacity as f64, 5, t));
                segs.push(seg(" ", Style::default()));
            }
            segs.push(seg(format!("{:>5}", table_tokens(used)), t.s(Role::Text)));
            let share = context_share(used, capacity, ContextForm::Cell);
            segs.push(seg(format!(" {share:>4}"), t.s(Role::Dim)));
        }
        (Some(used), None) => {
            if mode.meter {
                segs.push(seg("╌╌╌╌╌", t.s(Role::Track)));
                segs.push(seg(" ", Style::default()));
            }
            segs.push(seg(format!("{:>5}", table_tokens(used)), t.s(Role::Text)));
            segs.push(seg("    ?", t.s(Role::Shade)));
        }
        (None, _) => {
            // With no new call yet there is no share to show. Use its
            // space for a known delta even in the ten-cell compact view.
            let pad = if mode.meter { 6 } else { 0 };
            let size = pad + if delta.is_some() && !mode.delta { 4 } else { 5 };
            segs.push(seg(format!("{:>size$}", "—"), t.s(Role::Shade)));
            if mode.delta && delta.is_some() {
                segs.push(seg("     ", Style::default()));
            }
        }
    }
    if (mode.delta || usage.context_tokens.is_none())
        && let Some(out) = delta
    {
        segs.push(seg(format!(" +{}", short_count(out)), t.s(Role::Green)));
    }
    segs
}
