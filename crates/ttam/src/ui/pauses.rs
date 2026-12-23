//! The other page of EVENTS. A strip can hide a short pause and the
//! WAITED total cannot distinguish one long wait from several short ones.

use super::*;

struct Pause {
    index: usize,
    kind: Shown,
    duration: u64,
    /// Age at the scan. None while the pause is still in progress.
    ended: Option<u64>,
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
            for (kind, from, to, current) in timeline::stretches(&view.s.agents[index], end) {
                match kind {
                    Shown::Waiting => waits += 1,
                    Shown::Suspended => {}
                    _ => continue,
                }
                rows.push(Pause {
                    index,
                    kind,
                    duration: to - from,
                    ended: (!current).then_some(end - to),
                });
            }
        }
        rows.sort_unstable_by_key(|row| (std::cmp::Reverse(row.duration), row.ended, row.index));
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
        let filtered = !state.filter.trim().is_empty();
        let title = self.title(rect.width, filtered, t);
        let scroll = &mut state.panel_scroll;
        if self.rows.is_empty() {
            let empty = if view.s.generation == 0 {
                "Collecting…"
            } else if filtered && view.agent_rows == 0 {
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
        let table = Table::new(width);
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

    fn title(&self, width: u16, filtered: bool, t: Theme) -> ScrollTitle {
        let room = panel_table_width(width) as usize;
        let name = if room >= 34 {
            "PAUSES · last hour"
        } else {
            "PAUSES 1h"
        };
        let mut title = card_title(t, name, None);
        add_tab(&mut title, "events", room, t);
        if filtered {
            title.push(seg(" · filtered", t.s(Role::Subtle)));
        }
        let waits = plural(self.waits, "wait", "waits");
        let stops = plural(self.rows.len() - self.waits, "stop", "stops");
        title.push(seg(format!(" · {waits}, {stops}"), t.s(Role::Subtle)));
        title.push(seg(" · longest first", t.s(Role::Dim)));
        fitted_title(title, room)
    }
}

pub(super) fn events_title(width: u16, count: usize, t: Theme) -> ScrollTitle {
    let room = panel_table_width(width) as usize;
    let mut title = card_title(t, "EVENTS", None);
    add_tab(&mut title, "pauses", room, t);
    title.push(seg(format!(" · {count} newest first"), t.s(Role::Dim)));
    title.push(seg(" · E closes", t.s(Role::Dim)));
    fitted_title(title, room)
}

fn add_tab(title: &mut Vec<Seg>, target: &str, room: usize, t: Theme) {
    title.push(seg(
        if room < 24 { " Tab" } else { " · Tab" },
        t.s(Role::Accent),
    ));
    title.push(seg(format!(" {target}"), t.s(Role::Dim)));
}

fn fitted_title(mut title: Vec<Seg>, room: usize) -> ScrollTitle {
    while title.len() > 1 && width_of(&title) > room {
        title.pop();
    }
    ScrollTitle::WithHints(title)
}

fn elapsed(ms: u64) -> String {
    let seconds = ms / 1_000;
    match seconds {
        0 if ms > 0 => "<1s".into(),
        60..3600 if !seconds.is_multiple_of(60) => {
            format!("{}m{:02}s", seconds / 60, seconds % 60)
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
}

impl Table {
    fn new(width: usize) -> Self {
        // Keep duration, the state mark, end and name at 20 columns.
        // Add fields in order so none disappears as the window grows.
        let mut free = width.saturating_sub(6 + 1 + 4 + 3);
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
        let app = take(13, 16).saturating_sub(1);
        let host = take(11, 16).saturating_sub(1);
        let mut project = take(15, 18).saturating_sub(1);
        let gap = if project > 0 && free >= 18 + 7 {
            free -= 7;
            2
        } else {
            1
        };
        if project > 0 {
            let extra = free.saturating_sub(19) / 2;
            project += extra;
            free -= extra;
        }
        let columns = [
            (Field::Time, 6),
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
        Self { columns, gap }
    }

    fn line(&self, row: Option<&Pause>, view: &View<'_>, ctx: &ViewContext) -> Line<'static> {
        let t = ctx.theme;
        let mut spans = Vec::new();
        for &(field, width) in &self.columns {
            if !spans.is_empty() {
                spans.push(Span::raw(" ".repeat(self.gap)));
            }
            let (label, align) = match field {
                Field::Time => ("TIME", Align::Right),
                Field::Kind => (if width == 1 { "" } else { "PAUSE" }, Align::Left),
                Field::End => ("END", Align::Right),
                Field::Agent => ("AGENT", Align::Left),
                Field::Now => ("AT SCAN", Align::Left),
                Field::App => ("APP", Align::Left),
                Field::Host => ("HOST PID", Align::Right),
                Field::Project => ("PROJECT", Align::Left),
            };
            let value = match row {
                Some(row) => row.cell(field, width, view, ctx),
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
            Field::Time => seg(elapsed(self.duration), t.bold(self.kind.role())),
            Field::Kind if width == 1 => seg(self.kind.glyph(), t.s(self.kind.role())),
            Field::Kind => seg(
                format!("{} {}", self.kind.glyph(), self.kind.label()),
                t.s(self.kind.role()),
            ),
            Field::End => match self.ended {
                Some(ms) => {
                    let when = if ms < 1_000 {
                        elapsed(ms)
                    } else {
                        state_age(ms)
                    };
                    let ago = if width >= 7 { " ago" } else { "" };
                    seg(format!("{when}{ago}"), t.s(Role::Subtle))
                }
                None => seg("open", t.bold(self.kind.role())),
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
