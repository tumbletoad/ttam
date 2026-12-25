//! The session table: its columns, its scroll window and its rows.

use super::{
    ViewContext,
    columns::{CPU_SPARK, Col, ColumnPlan, CtxMode, StateMode, ctx_width, plan_columns},
    dashboard::{card_block, card_inner, key_note, noted},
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
    widgets::{Block, Borders, Widget},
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
    let plan = if state.timeline && view.agent_rows > 0 {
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
        bordered,
        at_ms,
    };
    // A compact table needs six rows left for its agents and groups.
    let overview = (bordered || (inner.height >= 10 && width >= 35))
        && view.agent_rows > 0
        && table.plan.hour.is_some();
    let separate = overview && matches!(state.panel, Panel::None | Panel::Resources(_));
    let mut chart_above_header = false;
    if overview && let Some(hour) = &table.plan.hour {
        let t = ctx.theme;
        let span = table.plan.span(Col::Hour);
        let mut stacked = false;
        if separate {
            let mut summary = hour.summary(width, 0, false, t);
            if let (Some((before, cells)), Some(work)) = (span, &hour.working) {
                let shorter = hour.beside_chart(before.saturating_sub(2), t);
                if !shorter.is_empty() || summary.is_empty() {
                    summary = shorter;
                    stacked = true;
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
        // Above an open panel the summary stays in the title and the chart
        // takes the space of the rule, leaving the same number of agent rows.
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
            chart_above_header = !separate;
        }
    }
    let mut frame = table.frame(rect, state, separate);
    table.draw_header(buf, chart_above_header);
    let place = if view.agent_rows == 0 {
        table.draw_empty(buf, state);
        None
    } else {
        let place = table.draw_rows(buf, state, gaps);
        frame = table.with_legend(frame, place.as_deref());
        place
    };
    let place = place.as_deref();
    noted(
        frame.block,
        ctx.theme,
        &frame.keys,
        place,
        frame.room,
        bordered,
    )
    .render(frame.area, buf);
}

/// What every part of the table is drawn from.
struct Table<'a> {
    view: &'a View<'a>,
    ctx: &'a ViewContext,
    plan: ColumnPlan,
    /// The header, the rule under it and the rows.
    inner: Rect,
    /// Without a border, that rule carries the title, the scroll note and the
    /// stale colour, and the cell left of the table the selection mark.
    bordered: bool,
    at_ms: u64,
}

struct Frame<'a> {
    block: Block<'a>,
    area: Rect,
    /// The keys that show more of the table.
    keys: Vec<(&'static str, String)>,
    /// The cells that these have, with the place in the list.
    room: usize,
}

impl Table<'_> {
    fn width(&self) -> usize {
        self.inner.width.into()
    }

    /// How many rows fit.
    fn lines(&self) -> usize {
        self.inner.height.saturating_sub(2).into()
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

    fn frame<'b>(&self, rect: Rect, state: &UiState, separate: bool) -> Frame<'b> {
        let t = self.ctx.theme;
        let s = self.view.s;
        let mut keys = Vec::new();
        if self.view.agent_rows > 0 {
            let hides = if state.timeline { "hide " } else { "" };
            keys.push(("t", format!("{hides}timeline")));
        }
        // PLAN names this one in its own frame.
        let plan_shown = state
            .placed
            .is_some_and(|placed| placed[Pane::Plan as usize]);
        if !plan_shown && (!s.account_usage.is_empty() || self.ctx.live_usage.any()) {
            keys.push(("U", "usage".into()));
        }
        if !state.placed.is_some_and(|p| p[Pane::Resources as usize])
            && (!s.resources.is_empty() || !s.helpers.is_empty())
        {
            keys.push(("R", "resources".into()));
        }
        let pauses = state.on_dashboard() && self.view.agent_rows > 0;
        let hour = self.plan.hour.as_ref();
        let has_total = !separate && hour.is_some_and(|hour| hour.total.is_some());
        let room = self.width() - if self.bordered { 0 } else { 2 };
        let mut title = self.filter_title(state, room);
        if self.bordered && title.is_empty() && (separate || hour.is_none()) {
            title.push(seg("AGENTS", t.bold(Role::Subtle)));
        }
        if let Some(hour) = hour.filter(|_| !separate) {
            // Without a border the scroll note needs its room on the same rule,
            // and so do the keys before the long form of the summary.
            let (note, spare) = match self.bordered {
                true => (5, 0),
                false => (22, key_note(t, &keys, None).width()),
            };
            let room = self.width().saturating_sub(width_of(&title) + note);
            let summary = hour.summary(room, spare, pauses, t);
            if !title.is_empty() && !summary.is_empty() {
                title.push(seg(" · ", t.s(Role::Dim)));
            }
            title.extend(summary);
        }
        if !state.on_dashboard() {
            keys.clear();
        } else if pauses && !self.bordered && !has_total {
            keys.push(("W", "pauses".into()));
        }
        // TIMELINE's legend grows into the cells that would be left for this one.
        if pauses && !state.timeline {
            keys.push(("P", "projects".into()));
        }
        let beside = room.saturating_sub(width_of(&title));
        let stale = is_stale(s, self.at_ms, self.ctx.interval);
        if !self.bordered {
            let rule = if stale { Role::Red } else { Role::Rule };
            return Frame {
                block: card_block(t, title, rule).borders(Borders::TOP),
                area: Rect::new(self.inner.x, self.inner.y + 1, self.inner.width, 1),
                keys,
                // On one rule the title comes first.
                room: beside,
            };
        }
        let border = if stale { Role::Red } else { Role::Track };
        let mut block = card_block(t, title, border);
        if pauses && !has_total {
            let hint = key_note(t, &[("W", "pauses")], None);
            if hint.width() <= beside {
                block = block.title_top(hint);
            }
        }
        Frame {
            block,
            area: rect,
            keys,
            room,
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
        if !self.bordered || inner.height < 2 || chart_above_header {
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
            let (x, y) = (self.inner.x, self.inner.y + 2);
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
        for (y, pos) in (inner.y + 2..).zip(shown) {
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

    /// `frame` with what the marks of the hour mean on its lower border.
    fn with_legend<'b>(&self, mut frame: Frame<'b>, place: Option<&str>) -> Frame<'b> {
        let Some(hour) = self.plan.hour.as_ref().filter(|_| self.bordered) else {
            return frame;
        };
        // Of the legend and the keys, the last entry of the legend goes first,
        // then R, the rest of the legend, U and `t`.
        let beside = |shown: usize| {
            let keys = key_note(self.ctx.theme, &frame.keys[..shown], place).width();
            frame.room.saturating_sub(keys + 2)
        };
        let before_r = frame.keys.iter().take_while(|(key, _)| *key != "R").count();
        let legend = hour.legend_line(beside(before_r), beside(frame.keys.len()));
        if !legend.is_empty() {
            frame.room = frame.room.saturating_sub(width_of(&legend) + 2);
            let marks = legend.into_iter().map(|s| Span::styled(s.text, s.style));
            let marks = std::iter::once(Span::raw(" ")).chain(marks);
            let line = Line::from_iter(marks.chain([Span::raw(" ")]));
            frame.block = frame.block.title_bottom(line);
        }
        frame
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
            if let Some(kind) = kind {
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
