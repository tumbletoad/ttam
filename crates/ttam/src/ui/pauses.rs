//! Pauses in the last hour. A strip can hide a short pause and the
//! WAITED total cannot distinguish one long wait from several short ones.

use super::{
    SPARK, ViewContext,
    dashboard::{card_title, compact_layout, panel_body},
    panels::{
        ScrollTitle, draw_scroll_panel, panel_area, panel_rects, panel_table_width, scroll_area,
    },
    project::Folders,
    session::{header_rows, panel_split},
    state::{PanelScroll, Scroll, UiState, page_step},
    table::Window,
    text::{Align, Seg, clean, cut_middle, fit, plural, put_line, seg, state_age, tw, width_of},
    theme::{Role, Theme},
    timeline,
    view::{Row, Shown, View, matching_agent},
};
use ratatui::{
    buffer::Buffer,
    layout::{Rect, Size},
    text::{Line, Span},
};
use ttam_core::model::{Activity, Agent, Snapshot, Stretch};

struct Pause {
    index: usize,
    stretch: Stretch,
    duration: u64,
    end: End,
}

/// Open waits overtake earlier ones. Neither rank nor the time clipped
/// to the last hour identifies the pause the reader picked.
#[derive(Default, Debug)]
pub(super) struct Cursor {
    picked: Option<Choice>,
    top: usize,
    pub(super) has_rows: bool,
}

#[derive(Debug)]
struct Choice {
    session: String,
    stretch: Stretch,
    demo_at: Option<u64>,
}

impl Choice {
    fn at(&self, snapshot: &Snapshot) -> Stretch {
        // The demo recreates every timestamp at the same age on each
        // pass. Live history keeps the recorded start instead.
        let mut stretch = self.stretch;
        if let Some(at) = self.demo_at {
            let age = at.saturating_sub(stretch.since_ms);
            stretch.since_ms = snapshot.captured_at_ms.saturating_sub(age);
        }
        stretch
    }
}

impl Cursor {
    pub(super) fn session(&self) -> Option<&str> {
        self.picked.as_ref().map(|p| p.session.as_str())
    }

    fn locate(&self, view: &View<'_>, list: &List) -> Option<usize> {
        let choice = self.picked.as_ref()?;
        let stretch = choice.at(view.s);
        list.rows
            .iter()
            .position(|row| row.stretch == stretch && view.s.agents[row.index].id == choice.session)
    }

    pub(super) fn take(&mut self, snapshot: &Snapshot, filter: &str, at_ms: u64) -> Option<String> {
        let choice = self.picked.take()?;
        let stretch = choice.at(snapshot);
        let owner = matching_agent(snapshot, &choice.session, filter, at_ms)?;
        timeline::stretches(owner, snapshot.captured_at_ms)
            .any(|(s, ..)| s == stretch)
            .then_some(choice.session)
    }

    fn window(&mut self, total: usize, height: usize, picked: Option<usize>) -> Window {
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

    pub(super) fn step(&mut self, view: &View<'_>, size: Option<Size>, step: Scroll, demo: bool) {
        let list = List::of(view);
        let n = list.rows.len();
        if n == 0 {
            *self = Self::default();
            return;
        }
        let height = size.map_or(1, |size| list.height(view, size));
        let picked = self.locate(view, &list);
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
        let row = &list.rows[next];
        self.picked = Some(Choice {
            session: view.s.agents[row.index].id.clone(),
            stretch: row.stretch,
            demo_at: demo.then_some(view.s.captured_at_ms),
        });
    }
}

/// Open first, then the most recently observed endings.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum End {
    Open,
    Observed { ago: u64, gap: bool },
}

/// Elapsed time in the recorded waits. Each agent has at most one
/// stretch open at a time, so two open waits mean two different agents.
struct Waiting {
    any: u64,
    together: u64,
    /// Most sessions waiting at once in each minute, oldest first.
    minutes: [usize; 60],
}

impl Waiting {
    fn measure(mut changes: Vec<(u64, isize)>, open: usize, end: u64) -> Self {
        changes.sort_unstable();
        let mut time = Self {
            any: 0,
            together: 0,
            minutes: [0; 60],
        };
        // Include waits first seen at the scan without lending them any time.
        time.minutes[59] = open;
        let mut previous = 0;
        let mut active = 0;
        for (at, change) in changes {
            let elapsed = at - previous;
            if active > 0 && elapsed > 0 {
                time.any += elapsed;
                if active > 1 {
                    time.together += elapsed;
                }
                // Count simultaneous waits, not all waits touching a minute.
                // [previous, at) excludes the start of the next minute.
                let first = 60 - (end - previous).div_ceil(60_000) as usize;
                let after = 60 - ((end - at) / 60_000) as usize;
                for peak in &mut time.minutes[first..after] {
                    *peak = (*peak).max(active as usize);
                }
            }
            active += change;
            previous = at;
        }
        time
    }

    fn times(&self, one: &'static str, two: &'static str, cells: usize, t: Theme) -> Line<'static> {
        Line::from(vec![
            Span::styled(one, t.s(Role::Dim)),
            Span::styled(timeline::elapsed(self.any, cells), t.s(Role::Yellow)),
            Span::styled(two, t.s(Role::Dim)),
            Span::styled(timeline::elapsed(self.together, cells), t.s(Role::Yellow)),
        ])
    }

    fn peak(&self) -> usize {
        self.minutes.iter().copied().max().unwrap_or(0)
    }

    fn totals(&self, width: usize, peak: usize, t: Theme) -> Line<'static> {
        let count = peak.to_string();
        let mut fallback = None;
        for (one, two) in [
            ("any session waiting ", " · two or more at once "),
            ("1+ waiting ", " · two or more at once "),
            ("1+ waiting ", " · 2+ at once "),
            ("waiting ", " · 2+ "),
            ("wait ", "  2+ "),
        ] {
            let mut line = self.times(one, two, 6, t);
            if line.width() + tw(" · peak ") + count.len() <= width {
                line.push_span(Span::styled(" · peak ", t.s(Role::Dim)));
                line.push_span(Span::styled(count, t.bold(Role::Yellow)));
                return line;
            }
            if line.width() <= width && fallback.is_none() {
                fallback = Some(line);
            }
        }
        // Give the two durations priority in the smallest tables.
        fallback.unwrap_or_else(|| self.times("wait ", "  2+ ", 5, t))
    }

    fn summary(&self, width: usize, t: Theme) -> Line<'static> {
        let peak = self.peak();
        let mut line = self.totals(width, peak, t);
        // Keep the axis steady as seconds tick over to minutes. The long
        // labels with two 59m59s durations take 63 cells before the count.
        let reserved = 63 + peak.to_string().len().max(2);
        // Keep both ends of the hour and at most five minutes per bar.
        let (left, right) = ("−1h ", " now");
        let labels = tw(left) + tw(right);
        let room = width.saturating_sub(line.width().max(reserved) + labels + 1);
        let Some(cells) = [60, 30, 20, 15, 12].into_iter().find(|&n| n <= room) else {
            return line;
        };
        let gap = width - line.width() - cells - labels;
        line.push_span(Span::styled(format!("{:>gap$}{left}", ""), t.s(Role::Dim)));
        for group in self.minutes.chunks_exact(60 / cells) {
            let count = group.iter().copied().max().unwrap_or(0);
            let (level, role) = if count == 0 {
                (0, Role::Track)
            } else {
                // A short isolated wait must remain visible even beside a high peak.
                ((count * (SPARK.len() - 1) / peak).max(1), Role::Yellow)
            };
            line.push_span(Span::styled(SPARK[level].to_string(), t.s(role)));
        }
        line.push_span(Span::styled(right, t.s(Role::Dim)));
        line
    }
}

pub(super) struct List {
    rows: Vec<Pause>,
    waits: usize,
    waiting: Waiting,
}

impl List {
    pub(super) fn of(view: &View<'_>) -> Self {
        let end = view.s.captured_at_ms;
        let mut rows = Vec::new();
        let mut waits = 0;
        let mut open = 0;
        let mut changes = Vec::new();
        for row in &view.rows {
            let Row::Agent(row) = row else { continue };
            let index = row.index;
            if view.parents_only.contains(&index) {
                continue;
            }
            for (stretch, from, to, next) in timeline::stretches(&view.s.agents[index], end) {
                match stretch.activity {
                    Activity::Waiting => {
                        waits += 1;
                        open += usize::from(next.is_none());
                        if from < to {
                            changes.extend([(from, 1), (to, -1)]);
                        }
                    }
                    Activity::Suspended => {}
                    _ => continue,
                }
                rows.push(Pause {
                    index,
                    stretch,
                    duration: to - from,
                    end: match next {
                        None => End::Open,
                        Some(activity) => End::Observed {
                            ago: end - to,
                            gap: activity == Activity::Unknown,
                        },
                    },
                });
            }
        }
        rows.sort_unstable_by_key(|row| (std::cmp::Reverse(row.duration), row.end, row.index));
        Self {
            rows,
            waits,
            waiting: Waiting::measure(changes, open, end),
        }
    }

    fn table_lines(&self) -> usize {
        self.rows.len() + 1
    }

    fn has_summary(&self) -> bool {
        self.waits > 0
    }

    /// Also used before the first draw, for example W, Page Down, Enter
    /// received together.
    fn height(&self, view: &View<'_>, size: Size) -> usize {
        let body = panel_body(Rect::new(0, 0, size.width, size.height));
        let (_, panel) = panel_split(
            body,
            view,
            compact_layout(size),
            self.table_lines(),
            self.has_summary(),
        );
        let content = panel_rects(panel).1;
        usize::from(content.height) - header_rows(content, 1 + usize::from(self.has_summary()))
    }

    pub(super) fn draw(
        &self,
        buf: &mut Buffer,
        body: Rect,
        view: &View<'_>,
        state: &mut UiState,
        ctx: &ViewContext,
        compact: bool,
    ) {
        let picked = state.pauses.locate(view, self);
        if picked.is_none() {
            state.pauses.picked = None;
        }
        let rect = panel_area(
            buf,
            body,
            view,
            state,
            ctx,
            compact,
            self.table_lines(),
            self.has_summary(),
        );
        let t = ctx.theme;
        let filter = state.filter.trim();
        let title = self.title(filter, t);
        let cursor = &mut state.pauses;
        if self.rows.is_empty() {
            *cursor = Cursor::default();
            let empty = if view.s.generation == 0 {
                "Collecting…"
            } else if !filter.is_empty() && view.agent_rows == 0 {
                "No matching agents"
            } else if view.agent_rows == 0 {
                "No agents to show"
            } else {
                "No pauses recorded"
            };
            draw_scroll_panel(
                buf,
                rect,
                title,
                &[Line::styled(empty, t.s(Role::Dim))],
                &mut PanelScroll::default(),
                t,
            );
            return;
        }
        let width = panel_table_width(rect.width) as usize;
        let table = Table::new(
            width,
            self.rows.iter().map(|row| &view.s.agents[row.index]),
            !filter.is_empty(),
            ctx,
        );
        let mut headers = Vec::with_capacity(2);
        if self.has_summary() {
            headers.push(self.waiting.summary(width, t));
        }
        headers.push(table.line(None, view, ctx));
        cursor.has_rows = true;
        let (area, win) = scroll_area(
            buf,
            rect,
            title,
            &headers,
            self.rows.len(),
            |n, h| cursor.window(n, h, picked),
            t,
        );
        for (i, row) in self.rows[win.start..win.end].iter().enumerate() {
            let line = table.line(Some(row), view, ctx);
            let y = area.y + i as u16;
            put_line(buf, area.x, y, width, &line);
            if picked == Some(win.start + i) {
                // Use the left inset. Only the narrowest table has none,
                // and even there a full TIME has a gap after it.
                let left = area.x.saturating_sub(1).max(rect.x);
                let x = if buf[(left, y)].symbol() == " " {
                    left
                } else {
                    area.x + table.columns[0].1 as u16
                };
                buf.set_style(Rect::new(left, y, area.right() - left, 1), t.selected());
                buf[(x, y)].set_symbol("›").set_style(t.bold(Role::Bright));
            }
        }
    }

    fn title(&self, filter: &str, t: Theme) -> ScrollTitle {
        ScrollTitle::History(Heading::Pauses {
            filter: clean(filter),
            hints: self.hints(t),
        })
    }

    fn hints(&self, t: Theme) -> Vec<Seg> {
        let mut hints = Vec::new();
        if self
            .rows
            .iter()
            .any(|row| matches!(row.end, End::Observed { gap: true, .. }))
        {
            hints.push(seg(" · ? gap", t.s(Role::Dim)));
        }
        if !self.rows.is_empty() {
            let stops = self.rows.len() - self.waits;
            let mut counts = Vec::new();
            if self.waits > 0 {
                counts.push(plural(self.waits, "wait", "waits"));
            }
            if stops > 0 {
                counts.push(plural(stops, "stop", "stops"));
            }
            hints.push(seg(format!(" · {}", counts.join(", ")), t.s(Role::Subtle)));
            hints.push(seg(" · longest first", t.s(Role::Dim)));
        }
        hints
    }

    /// All of it with nothing cut, for the browser page's tests.
    #[cfg(test)]
    pub(super) fn whole(&self, view: &View<'_>, ctx: &ViewContext) -> Whole {
        const WIDTH: usize = 1_000;
        let agents = self.rows.iter().map(|row| &view.s.agents[row.index]);
        let table = Table::new(WIDTH, agents, false, ctx);
        let cells = |row: &Pause| {
            let cell = |&(field, width)| row.cell(field, width, &table.folders, view, ctx);
            table.columns.iter().map(cell).collect()
        };
        Whole {
            hints: self.hints(ctx.theme),
            summary: self
                .has_summary()
                .then(|| self.waiting.totals(WIDTH, self.waiting.peak(), ctx.theme)),
            minutes: self.has_summary().then(|| self.waiting.minutes.to_vec()),
            columns: table
                .columns
                .iter()
                .map(|&(field, width)| table.head(field, width))
                .collect(),
            rows: self.rows.iter().map(cells).collect(),
        }
    }
}

#[cfg(test)]
pub(super) struct Whole {
    pub hints: Vec<Seg>,
    pub summary: Option<Line<'static>>,
    pub minutes: Option<Vec<usize>>,
    pub columns: Vec<(&'static str, Align)>,
    pub rows: Vec<Vec<Vec<Seg>>>,
}

pub(super) enum Heading {
    Events(usize),
    Pauses { filter: String, hints: Vec<Seg> },
}

impl Heading {
    /// Move Tab to the lower border before shortening the label or
    /// dropping hints from the right. Keep the two shortcuts together
    /// when the entire list fits and needs no page range.
    pub(super) fn fit(
        self,
        room: usize,
        below: usize,
        t: Theme,
    ) -> (Vec<Seg>, Option<Line<'static>>) {
        let dim = t.s(Role::Dim);
        let accent = t.s(Role::Accent);
        let mut bottom = None;
        let mut switch = |target: &'static str, minimum: usize, full: usize| {
            let wide = full + tw(" · Tab") + tw(target) <= room;
            let mut tab = Vec::new();
            if !wide && below > tw(" Tab") + tw(target) {
                bottom = Some(Line::from(vec![
                    Span::styled(" Tab", accent),
                    Span::styled(format!("{target} "), dim),
                ]));
            } else {
                tab.push(seg(if wide { " · Tab" } else { " Tab" }, accent));
                if minimum + width_of(&tab) + tw(target) <= room {
                    tab.push(seg(target, dim));
                }
            }
            tab
        };
        let (mut title, hints) = match self {
            Self::Events(n) => {
                let mut title = card_title(t, "EVENTS", None);
                let count = format!(" {n}");
                let order = if n > 1 { " newest first" } else { "" };
                let close = " · E closes";
                let minimum = width_of(&title) + tw(&count);
                let full = minimum + 2 + tw(order) + tw(close);
                let tab = switch(" pauses", minimum, full);
                if full + width_of(&tab) <= room {
                    title.extend(tab);
                    title.push(seg(format!(" ·{count}{order}"), dim));
                    title.push(seg(close, dim));
                    return (title, bottom);
                }
                if minimum + width_of(&tab) <= room {
                    title.push(seg(count, dim));
                }
                title.extend(tab);
                let mut hints = Vec::new();
                if bottom.is_some() && !order.is_empty() {
                    hints.push(seg(order, dim));
                }
                if let Some(line) = &mut bottom
                    && width_of(&title) + width_of(&hints) + tw(close) > room
                    && line.width() + tw(" E closes ") <= below
                {
                    line.push_span(Span::styled(" E closes ", dim));
                } else {
                    hints.push(seg(close, dim));
                }
                (title, hints)
            }
            Self::Pauses { filter, hints } => {
                let filtered = !filter.is_empty();
                let short = "PAUSES 1h";
                let wide = "PAUSES · last hour";
                // Keep a short query intact before expanding Tab to Tab events.
                let marker = " · filtered";
                let cue = if !filtered {
                    String::new()
                } else if tw(&filter) + 2 <= tw(marker) {
                    format!(" /{filter}")
                } else {
                    marker.to_owned()
                };
                let minimum = tw(short) + tw(&cue);
                let full = if filtered { minimum } else { tw(wide) } + width_of(&hints);
                let tab = switch(" events", minimum, full);
                let width = room.saturating_sub(width_of(&tab));
                let name = if !filtered && width >= full {
                    wide
                } else if width >= minimum {
                    short
                } else {
                    "PAUSES"
                };
                let mut title = card_title(t, name, None);
                let spare = width.saturating_sub(tw(name));
                if filtered && spare >= tw(&cue) {
                    title.push(seg(cue, t.s(Role::Subtle)));
                } else if filtered && spare >= 3 {
                    let query = cut_middle(&filter, spare - 2);
                    title.push(seg(format!(" /{query}"), t.s(Role::Subtle)));
                }
                title.extend(tab);
                (title, hints)
            }
        };
        for hint in hints {
            if width_of(&title) + tw(&hint.text) > room {
                break;
            }
            title.push(hint);
        }
        (title, bottom)
    }
}

#[derive(Clone, Copy)]
enum Field {
    Time,
    Kind,
    End,
    Agent,
    Now,
    App,
    Host,
    Project,
}

struct Table {
    columns: Vec<(Field, usize)>,
    folders: Folders,
    gap: usize,
    filtered: bool,
}

impl Table {
    fn new<'a>(
        width: usize,
        agents: impl Iterator<Item = &'a Agent>,
        filtered: bool,
        ctx: &ViewContext,
    ) -> Self {
        // Keep duration, the state mark, end and name at 20 columns.
        // Add fields in order so none disappears as the window grows.
        let (mut app, mut pid) = (3, 0);
        let mut folders = Folders::default();
        for agent in agents {
            folders.add(agent, ctx);
            app = app.max(agent.provider.label().len());
            pid = pid.max(agent.owner.pid);
        }
        let time = if width < 40 { 5 } else { 6 };
        let mut free = width.saturating_sub(time + 1 + 4 + 3);
        let mut fits = true;
        let mut take = |extra, name| {
            fits &= free >= extra + name;
            if !fits {
                return 0;
            }
            free -= extra;
            extra
        };
        let kind = 1 + take(10, 11);
        let end = 4 + take(3, 12);
        let now = take(10, 14).saturating_sub(1);
        let app = take(app + 1, 16).saturating_sub(1);
        let host = take(pid.to_string().len().max(8) + 1, 16).saturating_sub(1);
        let mut project = take(15, 18).saturating_sub(1);
        let gap = if project > 0 && free >= 18 + 7 {
            free -= 7;
            2
        } else {
            1
        };
        if project > 0 {
            let extra = free.saturating_sub(18).div_ceil(2);
            project += extra;
            free -= extra;
        }
        let columns = [
            (Field::Time, time),
            (Field::Kind, kind),
            (Field::End, end),
            (Field::Agent, free),
            (Field::Now, now),
            (Field::App, app),
            (Field::Host, host),
            (Field::Project, project),
        ]
        .into_iter()
        .filter(|(_, cells)| *cells > 0)
        .collect();
        Self {
            columns,
            folders,
            gap,
            filtered,
        }
    }

    /// A column's label, and where its cells stand.
    fn head(&self, field: Field, width: usize) -> (&'static str, Align) {
        match field {
            Field::Time => ("TIME↓", Align::Right),
            Field::Kind => (if width == 1 { "" } else { "PAUSE" }, Align::Left),
            Field::End => ("END", Align::Right),
            // At the last page of a long list the range and Tab can
            // take every spare cell of the title. The column has seven.
            Field::Agent if self.filtered => ("MATCHES", Align::Left),
            Field::Agent => ("AGENT", Align::Left),
            Field::Now => ("AT SCAN", Align::Left),
            Field::App => ("APP", Align::Left),
            Field::Host => ("HOST PID", Align::Right),
            Field::Project => ("PROJECT", Align::Left),
        }
    }

    fn line(&self, row: Option<&Pause>, view: &View<'_>, ctx: &ViewContext) -> Line<'static> {
        let t = ctx.theme;
        let mut spans = Vec::new();
        for &(field, width) in &self.columns {
            if !spans.is_empty() {
                spans.push(Span::raw(" ".repeat(self.gap)));
            }
            let (label, align) = self.head(field, width);
            let value = match row {
                Some(row) => row.cell(field, width, &self.folders, view, ctx),
                None if matches!(field, Field::Time) => vec![seg(label, t.bold(Role::Accent))],
                None => vec![seg(label, t.bold(Role::Subtle))],
            };
            spans.extend(fit(value, width, align));
        }
        Line::from(spans)
    }
}

impl Pause {
    fn cell(
        &self,
        field: Field,
        width: usize,
        folders: &Folders,
        view: &View<'_>,
        ctx: &ViewContext,
    ) -> Vec<Seg> {
        let t = ctx.theme;
        let agent = &view.s.agents[self.index];
        let provider = t.provider_detail(agent.provider);
        let kind = Shown::from(self.stretch.activity);
        let cell = match field {
            Field::Time => seg(timeline::elapsed(self.duration, width), t.bold(kind.role())),
            Field::Kind if width == 1 => seg(kind.glyph(), t.s(kind.role())),
            Field::Kind => seg(
                format!("{} {}", kind.glyph(), kind.label()),
                t.s(kind.role()),
            ),
            Field::End => match self.end {
                End::Open => seg("open", t.bold(kind.role())),
                End::Observed { ago, gap } => {
                    let when = match ago {
                        1..1_000 => "<1s".into(),
                        _ => state_age(ago),
                    };
                    if gap {
                        return vec![seg(format!("{when}?"), t.s(Role::Dim))];
                    }
                    let ago = if width >= 7 { " ago" } else { "" };
                    seg(format!("{when}{ago}"), t.s(Role::Subtle))
                }
            },
            Field::Agent => {
                let name = clean(agent.name.trim());
                let prefix = if view.is_root[self.index] { "" } else { "↳ " };
                seg(format!("{prefix}{name}"), t.s(Role::Text))
            }
            Field::Now => {
                let current = Shown::of(agent, view.s.captured_at_ms);
                seg(current.label(), t.s(current.role()))
            }
            Field::App => seg(agent.provider.label(), t.s(provider)),
            Field::Host => seg(agent.owner.pid.to_string(), t.s(Role::Subtle)),
            Field::Project => {
                let styles = [Role::Soft, Role::Purple].map(|role| t.s(role));
                match folders.segs(agent, width, ctx, styles) {
                    Some(segs) => return segs,
                    None => seg("—", t.s(Role::Soft)),
                }
            }
        };
        vec![cell]
    }
}
