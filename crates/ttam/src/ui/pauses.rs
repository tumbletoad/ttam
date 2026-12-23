//! The other page of EVENTS. A strip can hide a short pause and the
//! WAITED total cannot distinguish one long wait from several short ones.

use super::*;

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

pub(super) struct List {
    rows: Vec<Pause>,
    waits: usize,
}

impl List {
    pub(super) fn of(view: &View<'_>) -> Self {
        let end = view.s.captured_at_ms;
        let mut rows = Vec::new();
        let mut waits = 0;
        for row in &view.rows {
            let Row::Agent(row) = row else { continue };
            let index = row.index;
            if view.parents_only.contains(&index) {
                continue;
            }
            for (kind, from, to, next) in timeline::stretches(&view.s.agents[index], end) {
                match kind {
                    Shown::Waiting => waits += 1,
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
        Self { rows, waits }
    }

    pub(super) fn height(&self) -> usize {
        self.rows.len() + 1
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
        );
        let (area, win) = scroll_area(
            buf,
            rect,
            title,
            Some(table.line(None, view, ctx)),
            self.rows.len(),
            scroll,
            t,
        );
        for (i, row) in self.rows[win.start..win.end].iter().enumerate() {
            let line = table.line(Some(row), view, ctx);
            put_line(buf, area.x, area.y + i as u16, width, &line);
        }
    }

    fn title(&self, filter: &str, t: Theme) -> ScrollTitle {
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
        ScrollTitle::History(Heading::Pauses {
            filter: clean(filter),
            hints,
        })
    }
}

pub(super) enum Heading {
    Events(usize),
    Pauses { filter: String, hints: Vec<Seg> },
}

impl Heading {
    pub(super) fn fit(
        self,
        room: usize,
        below: usize,
        t: Theme,
    ) -> (Vec<Seg>, Option<Line<'static>>) {
        let (mut title, hints, bottom) = match self {
            Self::Events(count) => {
                let n = format!(" {count}");
                let order = format!("{count} newest first");
                let close = " · E closes";
                let full = tw("EVENTS · ") + tw(&order) + tw(close);
                let (tab, bottom) =
                    page_switch(room, below, " pauses", tw("EVENTS") + tw(&n), full, t);
                let width = room.saturating_sub(width_of(&tab));
                let mut title = card_title(t, "EVENTS", None);
                let mut hints = Vec::new();
                if width >= full - 2 || (bottom.is_some() && width >= tw("EVENTS · ") + tw(&order))
                {
                    let sep = if (full - 2..full).contains(&width) {
                        " "
                    } else {
                        " · "
                    };
                    hints.push(seg(format!("{sep}{order}"), t.s(Role::Dim)));
                } else if width >= tw("EVENTS") + tw(&n) {
                    title.push(seg(n, t.s(Role::Dim)));
                }
                title.extend(tab);
                hints.push(seg(close, t.s(Role::Dim)));
                (title, hints, bottom)
            }
            Self::Pauses { filter, hints } => {
                // Add words to the heading only after the tally and legend fit.
                let short = "PAUSES 1h";
                let full = if filter.is_empty() {
                    "PAUSES · last hour"
                } else {
                    "PAUSES 1h · filtered"
                };
                let cue = if filter.is_empty() {
                    0
                } else {
                    2 + tw(&filter).min(3)
                };
                let all = tw(full) + width_of(&hints);
                let (tab, bottom) = page_switch(room, below, " events", tw(short) + cue, all, t);
                let width = room.saturating_sub(width_of(&tab));
                let name = if filter.is_empty() && width >= all {
                    full
                } else if width >= tw(short) + cue {
                    short
                } else {
                    "PAUSES"
                };
                let mut title = card_title(t, name, None);
                if !filter.is_empty() {
                    let spare = width.saturating_sub(tw(name));
                    if spare >= tw(" · filtered") {
                        title.push(seg(" · filtered", t.s(Role::Subtle)));
                    } else if spare >= 3 {
                        let query = cut_middle(&filter, spare - 2);
                        title.push(seg(format!(" /{query}"), t.s(Role::Subtle)));
                    }
                }
                title.extend(tab);
                (title, hints, bottom)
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

/// Move Tab to the lower border when that buys room for the counts.
/// On a short terminal it shares the top row with the page range.
fn page_switch(
    room: usize,
    below: usize,
    destination: &str,
    minimum: usize,
    full: usize,
    t: Theme,
) -> (Vec<Seg>, Option<Line<'static>>) {
    let long = " · Tab";
    let short = " Tab";
    if room >= full + tw(long) + tw(destination) {
        return (
            vec![
                seg(long, t.s(Role::Accent)),
                seg(destination, t.s(Role::Dim)),
            ],
            None,
        );
    }
    if below >= tw(short) + tw(destination) + 1 {
        let switch = Line::from(vec![
            Span::styled(short, t.s(Role::Accent)),
            Span::styled(format!("{destination} "), t.s(Role::Dim)),
        ]);
        return (Vec::new(), Some(switch));
    }
    let mut tab = vec![seg(short, t.s(Role::Accent))];
    if room >= minimum + tw(short) + tw(destination) {
        tab.push(seg(destination, t.s(Role::Dim)));
    }
    (tab, None)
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
    gap: usize,
    filtered: bool,
}

impl Table {
    fn new<'a>(width: usize, agents: impl Iterator<Item = &'a Agent>, filtered: bool) -> Self {
        // Keep duration, the state mark, end and name at 20 columns.
        // Add fields in order so none disappears as the window grows.
        let (mut app, mut pid) = (3, 0);
        for agent in agents {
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
            gap,
            filtered,
        }
    }

    fn line(&self, row: Option<&Pause>, view: &View<'_>, ctx: &ViewContext) -> Line<'static> {
        let t = ctx.theme;
        let mut spans = Vec::new();
        for &(field, width) in &self.columns {
            if !spans.is_empty() {
                spans.push(Span::raw(" ".repeat(self.gap)));
            }
            let (label, align) = match field {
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
            };
            let value = match row {
                Some(row) => row.cell(field, width, view, ctx),
                None if matches!(field, Field::Time) => seg(label, t.bold(Role::Accent)),
                None => seg(label, t.bold(Role::Subtle)),
            };
            spans.extend(fit(vec![value], width, align));
        }
        Line::from(spans)
    }
}

impl Pause {
    fn cell(&self, field: Field, width: usize, view: &View<'_>, ctx: &ViewContext) -> Seg {
        let t = ctx.theme;
        let agent = &view.s.agents[self.index];
        let provider = t.provider_detail(agent.provider);
        match field {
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
                        return seg(format!("{when}?"), t.s(Role::Dim));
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
                let path = agent.project.as_ref().map_or_else(
                    || "—".into(),
                    |path| short_path(path, ctx.home.as_deref(), width),
                );
                seg(path, t.s(Role::Soft))
            }
        }
    }
}
