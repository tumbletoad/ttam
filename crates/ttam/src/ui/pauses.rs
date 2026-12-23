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
        let title = self.title(rect, filter, t);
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

    fn title(&self, rect: Rect, filter: &str, t: Theme) -> ScrollTitle {
        let (outer, content) = panel_rects(rect);
        let mut room = usize::from(panel_table_width(rect.width));
        // A borderless table shares its title with the page number.
        if outer.is_none() && self.height() > usize::from(content.height) {
            let count = self.rows.len();
            let page = format!(" {count}/{count}");
            room = room.min(usize::from(rect.width).saturating_sub(page.len()));
        }
        let query = (!filter.is_empty() && room >= tw("PAUSES /… Tab")).then(|| clean(filter));
        // Keep enough of a shortened term to show both ends.
        let reserve = query.as_deref().map_or(0, |q| " /".len() + tw(q).min(3));
        let name = if room >= 34 && filter.is_empty() {
            "PAUSES · last hour"
        } else if room >= "PAUSES 1h Tab".len() + reserve {
            "PAUSES 1h"
        } else {
            "PAUSES"
        };
        let mut label = card_title(t, name, None);
        if let Some(query) = query {
            let spare = room.saturating_sub(width_of(&label) + tw(tab_key(room)));
            let cue = if spare >= tw(" · filtered") {
                " · filtered".to_owned()
            } else {
                let query = cut_middle(&query, spare.saturating_sub(2));
                format!(" /{query}")
            };
            label.push(seg(cue, t.s(Role::Subtle)));
        }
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
        ScrollTitle::History(Heading {
            room,
            label,
            target: "events",
            hints,
        })
    }
}

pub(super) fn events_title(width: u16, count: usize, t: Theme) -> ScrollTitle {
    let room = usize::from(panel_table_width(width));
    let order = format!("{count} newest first");
    let close = " · E closes";
    let full = tw("EVENTS · ") + tw(&order) + tw(close);
    let sep = if (full - 2..full).contains(&room) {
        " "
    } else {
        " · "
    };
    ScrollTitle::History(Heading {
        room,
        label: card_title(t, "EVENTS", None),
        target: "pauses",
        hints: vec![
            seg(format!("{sep}{order}"), t.s(Role::Dim)),
            seg(close, t.s(Role::Dim)),
        ],
    })
}

pub(super) struct Heading {
    room: usize,
    label: Vec<Seg>,
    target: &'static str,
    hints: Vec<Seg>,
}

fn tab_key(room: usize) -> &'static str {
    if room < 24 { " Tab" } else { " · Tab" }
}

impl Heading {
    /// Keep the page switch beside the title when it fits. The left end of
    /// the lower border can carry it otherwise, clear of the scroll range.
    pub(super) fn fit(self, below: usize, t: Theme) -> (Vec<Seg>, Option<Line<'static>>) {
        let room = self.room;
        let mut title = self.label;
        let key = tab_key(room);
        let target = format!(" {}", self.target);
        let all = width_of(&title) + tw(key) + tw(&target) + width_of(&self.hints);
        let mut bottom = None;
        if all > room && " Tab ".len() + tw(&target) <= below {
            bottom = Some(Line::from(vec![
                Span::styled(" Tab", t.s(Role::Accent)),
                Span::styled(format!("{target} "), t.s(Role::Dim)),
            ]));
        } else {
            title.push(seg(key, t.s(Role::Accent)));
            title.push(seg(target, t.s(Role::Dim)));
        }
        title.extend(self.hints);
        while title.len() > 1 && width_of(&title) > room {
            title.pop();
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
