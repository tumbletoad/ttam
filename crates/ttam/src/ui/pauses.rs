//! Pauses in the last hour. A strip can hide a short pause and the
//! WAITED total cannot distinguish one long wait from several short ones.

use super::{project::Folders, *};

struct Pause {
    index: usize,
    kind: Shown,
    duration: u64,
    end: End,
}

/// Open first, then the most recently observed endings.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum End {
    Open,
    Observed { ago: u64, gap: bool },
}

/// Elapsed time in the recorded waits. Each agent has at most one
/// stretch open at a time, so two open waits mean two different agents.
#[derive(Default)]
struct Waiting {
    any: u64,
    together: u64,
}

impl Waiting {
    fn measure(mut changes: Vec<(u64, isize)>) -> Self {
        changes.sort_unstable();
        let mut time = Self::default();
        let mut previous = 0;
        let mut active = 0;
        for (at, change) in changes {
            let elapsed = at - previous;
            if active > 0 {
                time.any += elapsed;
            }
            if active > 1 {
                time.together += elapsed;
            }
            active += change;
            previous = at;
        }
        time
    }

    fn summary(&self, width: usize, t: Theme) -> Line<'static> {
        let line = |one: &'static str, two: &'static str, cells| {
            Line::from(vec![
                Span::styled(one, t.s(Role::Dim)),
                Span::styled(elapsed(self.any, cells), t.s(Role::Yellow)),
                Span::styled(two, t.s(Role::Dim)),
                Span::styled(elapsed(self.together, cells), t.s(Role::Yellow)),
            ])
        };
        [
            ("any session waiting ", " · two or more at once "),
            ("1+ waiting ", " · 2+ at once "),
            ("waiting ", " · 2+ "),
        ]
        .into_iter()
        .map(|(one, two)| line(one, two, 6))
        .find(|line| line.width() <= width)
        // Two five-cell times fit even in the smallest table.
        .unwrap_or_else(|| line("wait ", "  2+ ", 5))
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
        let mut changes = Vec::new();
        for row in &view.rows {
            let Row::Agent(row) = row else { continue };
            let index = row.index;
            if view.parents_only.contains(&index) {
                continue;
            }
            for (kind, from, to, next) in timeline::stretches(&view.s.agents[index], end) {
                match kind {
                    Shown::Waiting => {
                        waits += 1;
                        if from < to {
                            changes.extend([(from, 1), (to, -1)]);
                        }
                    }
                    Shown::Suspended => {}
                    _ => continue,
                }
                rows.push(Pause {
                    index,
                    kind,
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
            waiting: Waiting::measure(changes),
        }
    }

    pub(super) fn table_lines(&self) -> usize {
        self.rows.len() + 1
    }

    pub(super) fn has_summary(&self) -> bool {
        self.waits > 0
    }

    pub(super) fn draw(
        &self,
        buf: &mut Buffer,
        rect: Rect,
        view: &View<'_>,
        state: &mut UiState,
        ctx: &ViewContext,
    ) {
        let t = ctx.theme;
        let filter = state.filter.trim();
        let title = self.title(filter, t);
        let scroll = &mut state.panel_scroll;
        if self.rows.is_empty() {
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
                scroll,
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
        let (area, win) = scroll_area(buf, rect, title, &headers, self.rows.len(), scroll, t);
        for (i, row) in self.rows[win.start..win.end].iter().enumerate() {
            let line = table.line(Some(row), view, ctx);
            put_line(buf, area.x, area.y + i as u16, width, &line);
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
                .then(|| self.waiting.summary(WIDTH, ctx.theme)),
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

fn elapsed(ms: u64, width: usize) -> String {
    let seconds = ms / 1_000;
    match seconds {
        0 if ms > 0 => "<1s".into(),
        60..3600 if !seconds.is_multiple_of(60) => {
            // In a five-cell column, 59m59 follows the table's 3h57.
            let unit = if width == 5 && seconds >= 600 {
                ""
            } else {
                "s"
            };
            format!("{}m{:02}{unit}", seconds / 60, seconds % 60)
        }
        _ => state_age(ms),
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
        let cell = match field {
            Field::Time => seg(elapsed(self.duration, width), t.bold(self.kind.role())),
            Field::Kind if width == 1 => seg(self.kind.glyph(), t.s(self.kind.role())),
            Field::Kind => seg(
                format!("{} {}", self.kind.glyph(), self.kind.label()),
                t.s(self.kind.role()),
            ),
            Field::End => match self.end {
                End::Open => seg("open", t.bold(self.kind.role())),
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
