//! The session table: its columns, its scroll window and its rows.

use super::{
    ViewContext,
    columns::{CPU_SPARK, Col, ColumnPlan, CtxMode, StateMode, ctx_width, plan_columns},
    dashboard::{card_block, card_inner, card_title},
    is_stale,
    state::{Panel, UiState},
    text::{
        Align, ContextForm, Seg, Spinner, age, bytes, clean, context_share, cut_middle, did_last,
        fit, line_of, no_sessions, percent, put, put_line, said, seg, short_effort, short_model,
        sparkline, spinner, spinner_phase, state_age, tokens, truncate, tw, width_of,
    },
    theme::{Palette, Role, Theme},
    timeline,
    tree::{AgentRow, tree_prefix},
    view::{Owned, Row, Shown, View},
};
use crate::config::Pane;
use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Widget,
};
use ttam_core::model::{Agent, Liveness, Provider, ResourceUsage};

pub(super) mod groups;

use groups::GroupLines;

pub(super) fn model_text(agent: &Agent, model: &str) -> String {
    match short_effort(agent.effort.as_deref()) {
        Some(effort) => format!("{}·{effort}", short_model(model)),
        None => short_model(model),
    }
}

/// A subagent's type where it says more than its name, and its name.
fn kind_and_name(agent: &Agent, depth: usize) -> (Option<String>, String) {
    let name = line_of(&agent.name);
    let kind = said(agent.agent_type.as_deref()).filter(|kind| depth > 0 && *kind != name);
    (kind, name)
}

pub(super) fn agent_name_text(agent: &Agent, depth: usize) -> String {
    match kind_and_name(agent, depth) {
        (Some(kind), name) => format!("{kind} · {name}"),
        (None, name) => name,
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
    if visible == 1 {
        Some(format!("{} of {total} {arrow}", win.end))
    } else {
        Some(format!("{}–{} of {total} {arrow}", win.start + 1, win.end))
    }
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
    if rect.height < 3 || rect.width < 8 {
        return;
    }
    let inner = if bordered {
        card_inner(rect)
    } else {
        Rect::new(rect.x + 1, rect.y, rect.width - 2, rect.height)
    };
    let width = usize::from(inner.width);
    let spacing = state.layout.spacing.into();
    let plan = if state.shows_timeline() && view.agent_rows > 0 {
        // The border's own two cells, and the two beside it.
        let borderless = if bordered { 0 } else { 4 };
        timeline::plan_with_hour(view, ctx, width, borderless, spacing)
    } else {
        plan_columns(view, ctx, width, spacing)
    };
    let mut table = Table {
        view,
        ctx,
        plan,
        inner,
        heading_rows: 2,
        bordered,
        at_ms,
    };
    // A compact table needs six rows left for its agents and groups.
    let overview = (bordered || (inner.height >= 10 && width >= 35))
        && view.agent_rows > 0
        && table.plan.hour.is_some();
    let separate = overview && state.panel == Panel::None;
    let mut panel_chart = None;
    let mut chart_margin = 0;
    if overview && let Some(hour) = &table.plan.hour {
        let t = ctx.theme;
        let span = table.plan.span(Col::Hour);
        let mut stacked = false;
        if separate {
            let mut summary = hour.summary(width, t);
            if let (Some((before, cells)), Some(work)) = (span, &hour.working) {
                let shorter = hour.beside_chart(before.saturating_sub(2), t);
                if !shorter.is_empty() || summary.is_empty() {
                    summary = shorter;
                    stacked = true;
                    chart_margin = width.saturating_sub(before + cells + 2);
                    put(
                        buf,
                        inner.x + before as u16,
                        inner.y,
                        cells,
                        work.stacked(true, t).collect(),
                        Align::Left,
                    );
                }
            }
            put(
                buf,
                inner.x,
                inner.y,
                width_of(&summary),
                summary,
                Align::Left,
            );
            table.inner.y += 2;
            table.inner.height -= 2;
        }
        // Above an open panel the chart replaces the rule.
        if let Some((before, cells)) = span
            && let Some(work) =
                hour.work_line(before, table.plan.width(Col::Worked) > 0, stacked, t)
        {
            put(
                buf,
                inner.x,
                inner.y + u16::from(separate),
                before + cells,
                work,
                Align::Left,
            );
            if !separate {
                panel_chart = Some((before, cells));
            }
        }
    }
    let legend = bordered && separate;
    if legend {
        table.inner.height -= 1;
        // The legend replaces the header rule when every line is needed.
        let gaps = if gaps {
            view.groups().saturating_sub(1)
        } else {
            0
        };
        if usize::from(table.inner.height) < view.rows.len() + gaps + 2 {
            table.heading_rows = 1;
        }
    }
    table.draw_header(buf, panel_chart.is_some());
    let place = if view.agent_rows == 0 {
        table.draw_empty(buf, state);
        None
    } else {
        table.draw_rows(buf, state, gaps)
    };
    let t = ctx.theme;
    let stale = is_stale(view.s, at_ms, ctx.interval);
    if bordered {
        let border = if stale { Role::Red } else { Role::Track };
        card_block(t, card_title(t, "AGENTS", None), border).render(rect, buf);
    }
    // A compact table uses its header rule for context. A full timeline
    // has a line of its own inside the pane, below the last agent.
    let y = if legend {
        inner.bottom() - 1
    } else {
        table.inner.y + 1
    };
    if let Some((before, cells)) = panel_chart {
        table.panel_context(buf, state, place.as_deref(), before, cells);
    } else {
        table.draw_context(buf, state, y, place.as_deref(), legend, chart_margin);
    }
}

/// What every part of the table is drawn from.
struct Table<'a> {
    view: &'a View<'a>,
    ctx: &'a ViewContext,
    plan: ColumnPlan,
    /// The header, the rule under it and the rows.
    inner: Rect,
    heading_rows: u16,
    /// Without a border, that rule carries the title, the scroll note and the
    /// stale colour, and the cell left of the table the selection mark.
    bordered: bool,
    at_ms: u64,
}

impl Table<'_> {
    fn width(&self) -> usize {
        self.inner.width.into()
    }

    /// How many rows fit.
    fn lines(&self) -> usize {
        self.inner.height.saturating_sub(self.heading_rows).into()
    }

    /// The filter and how much it finds, in at most `room` cells.
    fn filter_title(&self, state: &UiState, room: usize) -> Vec<Seg> {
        if !state.searching && state.filter.is_empty() {
            return Vec::new();
        }
        let t = self.ctx.theme;
        let value = if state.searching {
            format!("{}▏", clean(&state.filter))
        } else {
            format!("\"{}\"", clean(&state.filter))
        };
        let short = "/ ";
        let value_width = tw(&value);
        let preferred = if state.searching { short } else { "filter " };
        let count_room = |prefix: &str| room.saturating_sub(prefix.len() + value_width + 3);
        let count = self
            .view
            .filter_count(count_room(preferred), count_room(short));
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
        let value = cut_middle(&value, space.saturating_sub(prefix.len()));
        vec![
            seg(prefix, t.s(Role::Dim)),
            seg(value, t.s(Role::Bright)),
            seg(suffix, t.s(Role::Dim)),
        ]
    }

    // With another list open, the chart shares the only context line.
    // Keep the range after the chart where possible. The filter takes
    // precedence over the work totals to its left.
    fn panel_context(
        &self,
        buf: &mut Buffer,
        state: &UiState,
        place: Option<&str>,
        before: usize,
        cells: usize,
    ) {
        let t = self.ctx.theme;
        let mut room = before.saturating_sub(1);
        let mut left = Vec::new();
        if let Some(place) = place {
            let width = tw(place);
            let range = seg(place, t.s(Role::Dim));
            if before + cells + 1 + width <= self.width() {
                let x = self.inner.right() - width as u16;
                put(buf, x, self.inner.y, width, vec![range], Align::Right);
            } else if width <= room {
                room = room.saturating_sub(width + 2);
                left.extend([range, seg("  ", t.s(Role::Dim))]);
            }
        }
        left.extend(self.filter_title(state, room));
        if !left.is_empty() {
            put(buf, self.inner.x, self.inner.y, before, left, Align::Left);
        }
    }

    fn draw_context(
        &self,
        buf: &mut Buffer,
        state: &UiState,
        y: u16,
        place: Option<&str>,
        legend: bool,
        chart_margin: usize,
    ) {
        let t = self.ctx.theme;
        let width = self.width();
        let mut right = Vec::new();
        let filtering = state.searching || !state.filter.is_empty();
        if let Some(place) = place.filter(|p| tw(p) + if filtering { 24 } else { 0 } <= width) {
            right.push(seg(place, t.s(Role::Dim)));
        }
        let room = width.saturating_sub(width_of(&right) + if right.is_empty() { 2 } else { 4 });
        let mut left = self.filter_title(state, room);
        if legend && let Some(hour) = &self.plan.hour {
            let available =
                room.saturating_sub(width_of(&left) + if left.is_empty() { 0 } else { 3 });
            let mut marks = hour.legend_line(available.saturating_sub(tw("t hide timeline")));
            if marks.is_empty() && left.is_empty() {
                marks = hour.legend_line(available);
            }
            if !marks.is_empty() {
                if !left.is_empty() {
                    left.push(seg("   ", t.s(Role::Dim)));
                }
                left.extend(marks);
            }
        }
        if state.on_dashboard() && self.view.agent_rows > 0 {
            let placed = |pane: Pane| state.placed.is_some_and(|p| p[pane as usize]);
            let s = self.view.s;
            let keys = [
                (
                    "t",
                    if state.shows_timeline() && room >= width_of(&left) + tw("t hide timeline") {
                        "hide timeline"
                    } else {
                        "timeline"
                    },
                    true,
                ),
                ("W", "pauses", true),
                ("P", "projects", !state.shows_timeline()),
                (
                    "U",
                    "usage",
                    !placed(Pane::Plan)
                        && (!s.account_usage.is_empty() || self.ctx.live_usage.any()),
                ),
                (
                    "R",
                    "resources",
                    !placed(Pane::Resources) && (!s.resources.is_empty() || !s.helpers.is_empty()),
                ),
            ];
            let mut hints = Vec::new();
            let mut corners = self.inner.y.saturating_sub(2)..self.inner.y;
            for (key, action, show) in keys {
                let need = tw(key) + 1 + tw(action) + if hints.is_empty() { 0 } else { 3 };
                if show && width_of(&left) + width_of(&hints) + need <= room {
                    if !hints.is_empty() {
                        hints.push(seg("   ", t.s(Role::Dim)));
                    }
                    hints.push(seg(key, t.bold(Role::Bright)));
                    hints.push(seg(format!(" {action}"), t.s(Role::Dim)));
                } else if show
                    && tw(key) + 1 + tw(action) <= chart_margin
                    && let Some(y) = corners.next()
                {
                    let x = self.inner.right() - tw(action) as u16;
                    buf.set_string(x - 2, y, key, t.bold(Role::Bright));
                    buf.set_string(x, y, action, t.s(Role::Dim));
                }
            }
            if !hints.is_empty() && !right.is_empty() {
                hints.push(seg("  ", t.s(Role::Dim)));
            }
            hints.extend(right);
            right = hints;
        }
        if !left.is_empty() || !right.is_empty() {
            let split = width.saturating_sub(width_of(&right));
            put(buf, self.inner.x, y, split, left, Align::Left);
            put(
                buf,
                self.inner.x + split as u16,
                y,
                width - split,
                right,
                Align::Right,
            );
        } else if !self.bordered {
            let rule = if is_stale(self.view.s, self.at_ms, self.ctx.interval) {
                Role::Red
            } else {
                Role::Rule
            };
            buf.set_string(self.inner.x, y, "─".repeat(width), t.s(rule));
        }
    }

    /// The columns' names and, in a border, the rule under them.
    fn draw_header(&self, buf: &mut Buffer, chart_above_header: bool) {
        let t = self.ctx.theme;
        let Self { plan, inner, .. } = self;
        let mut header = Vec::new();
        for (index, &(col, w)) in plan.cols.iter().enumerate() {
            if index > 0 {
                header.extend(fit(vec![], plan.gap, Align::Left));
            }
            let (label, align) = column_header(col, w, plan.state);
            header.extend(fit(vec![seg(label, t.s(Role::Dim))], w, align));
        }
        put_line(
            buf,
            inner.x,
            inner.y + u16::from(chart_above_header),
            self.width(),
            &Line::from(header),
        );
        if !self.bordered || self.heading_rows < 2 || inner.height < 2 || chart_above_header {
            return;
        }
        let y = inner.y + 1;
        let rule = vec![seg("─".repeat(self.width()), t.s(Role::Rule))];
        put(buf, inner.x, y, self.width(), rule, Align::Left);
    }

    /// Why there are no rows.
    fn draw_empty(&self, buf: &mut Buffer, state: &mut UiState) {
        let width = self.width();
        let message = if self.view.s.generation == 0 {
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
        if self.lines() > 0 {
            let message = vec![seg(message, self.ctx.theme.s(Role::Dim))];
            let (x, y) = (self.inner.x, self.inner.y + self.heading_rows);
            put(buf, x, y, width, message, Align::Left);
        }
        state.viewport = self.lines();
    }

    /// Draw the rows in view and say which of them these are, if not all.
    /// `gaps` puts a blank line between two groups.
    fn draw_rows(&self, buf: &mut Buffer, state: &mut UiState, gaps: bool) -> Option<String> {
        let Self {
            view, plan, inner, ..
        } = self;
        let (width, t) = (self.width(), self.ctx.theme);
        let mut rows = Vec::with_capacity(view.rows.len());
        for row in &view.rows {
            if gaps && row.is_group() && !rows.is_empty() {
                rows.push(Row::Gap);
            }
            rows.push(row.clone());
        }
        let (win, selected) = self.scroll(&rows, state);
        let groups = GroupLines::new(view, plan, width, self.at_ms, t);
        let shown = win.sticky.into_iter().chain(win.start..win.end);
        for (y, pos) in (inner.y + self.heading_rows..).zip(shown) {
            match &rows[pos] {
                Row::Group(group) => {
                    state.usage_drawn |= groups.draw(buf, (inner.x, y, width), group);
                }
                Row::Host(provider, host) => {
                    groups.draw_host(buf, (inner.x, y), vec![], (*provider, Some(*host)));
                }
                Row::Agent(row) => {
                    let line = Line::from(agent_cells(view, row, plan, self.ctx, self.at_ms));
                    put_line(buf, inner.x, y, width, &line);
                    if view.shown[row.index] == Shown::Working
                        && let Some((x, _)) = plan.span(Col::State)
                    {
                        state.spinners.push(Spinner {
                            x: inner.x + x as u16,
                            y,
                            cell: Cell::default(),
                            phase: spinner_phase(&view.s.agents[row.index]),
                        });
                    }
                    if Some(pos) == selected {
                        self.mark_selected(buf, y);
                    }
                }
                Row::Gap => {}
            }
        }
        scroll_note(&win, rows.len())
    }

    /// The rows in view, scrolled to the selected one, and which that is.
    fn scroll(&self, rows: &[Row], state: &mut UiState) -> (Window, Option<usize>) {
        let lines = self.lines();
        // Preview the pause's session above the list, without moving the
        // dashboard's selection or scroll position until Enter.
        let preview = match state.panel {
            Panel::Pauses => state.pauses.session(),
            Panel::Events => state.events.session(self.view, state.demo),
            _ => None,
        };
        let agents = &self.view.s.agents;
        let selected = preview.or(state.selected_id.as_deref()).and_then(|id| {
            rows.iter()
                .position(|row| matches!(row, Row::Agent(a) if agents[a.index].id == id))
        });
        let mut offset = state.offset;
        if state.viewport != lines && state.viewport > 0 && lines > 0 {
            // Keep the selection at the same relative height across a resize.
            if let Some(sel) = selected {
                let rel = sel.saturating_sub(state.offset).min(state.viewport - 1);
                let scaled = rel * lines / state.viewport;
                offset = sel.saturating_sub(scaled.min(lines - 1));
            }
        }
        scroll_to(rows, lines, &mut offset, selected);
        if preview.is_none() {
            state.offset = offset;
            state.viewport = lines;
        }
        (window(rows, lines, offset), selected)
    }

    /// The selected row's colour and mark, with strong text for its name.
    fn mark_selected(&self, buf: &mut Buffer, y: u16) {
        let t = self.ctx.theme;
        let inner = self.inner;
        buf.set_style(Rect::new(inner.x - 1, y, inner.width + 2, 1), t.selected());
        if let Some(cell) = buf.cell_mut((inner.x - 1, y)) {
            cell.set_symbol("›").set_style(t.s(Role::Bright));
        }
        let (x, width) = self.plan.span(Col::Agent).unwrap_or((0, 0));
        let start = inner.x + x as u16;
        for x in start..start + width as u16 {
            if let Some(cell) = buf.cell_mut((x, y))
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

/// The latest CPU readings, then the current rate or a dash.
fn cpu_segs(r: &ResourceUsage, provider: Provider, plan: &ColumnPlan, t: Theme) -> Vec<Seg> {
    let spark = sparkline(&r.cpu_history, CPU_SPARK, t.provider_detail(provider), t);
    let mut segs = Vec::new();
    if spark.len() < CPU_SPARK {
        segs.push(seg(" ".repeat(CPU_SPARK - spark.len()), Style::default()));
    }
    segs.extend(spark);
    let rate = r.cpu_percent.map_or_else(|| "—".into(), percent);
    let role = r.cpu_percent.map_or(Role::Shade, cpu_role);
    let digits = plan.width(Col::Cpu).saturating_sub(CPU_SPARK + 1);
    segs.push(seg(format!(" {rate:>digits$}"), t.s(role)));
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
        let word = shown.label_for(agent);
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
            let (kind, name) = kind_and_name(agent, row.depth);
            // Leave enough of a child's name to tell siblings apart.
            if let Some(kind) = kind
                && tw(&prefix) + tw(&kind) + 3 + tw(&name).min(8) <= width
            {
                segs.push(seg(kind, t.s(t.provider_detail(agent.provider))));
                segs.push(seg(" · ", t.s(Role::Dim)));
            }
            segs.push(seg(name, name_style));
            (segs, Align::Left)
        }
        Col::Surface => match view.row_surface(row.index) {
            Some(surface) => (
                vec![seg(
                    surface,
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
                let effort = short_effort(agent.effort.as_deref());
                let role = if stopped { Role::Dim } else { Role::Accent };
                let mut segs = vec![seg(short.clone(), t.s(role))];
                if let Some(effort) = effort {
                    let room = width.saturating_sub(tw(&short) + 1);
                    let label = if effort == "persistent" && room < tw(&effort) {
                        "pers."
                    } else {
                        &effort
                    };
                    if tw(label) <= room {
                        segs.push(seg("·", t.s(Role::Dim)));
                        segs.push(seg(label, t.s(role)));
                    }
                }
                (segs, Align::Left)
            }
            None => (shade_dash(), Align::Left),
        },
        Col::Cpu => match view.owned(row.index) {
            Owned::Own(Some(r)) => (cpu_segs(r, agent.provider, plan, t), Align::Right),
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
