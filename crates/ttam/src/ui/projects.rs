//! The project panel: what the sessions of each project did in the last hour,
//! across agent apps and accounts. Like the resource panel it leaves out the
//! filter.

use super::{
    ViewContext,
    dashboard::card_title,
    panels::{ScrollTitle, draw_scroll_panel, panel_table_width, scroll_area},
    project::{self, Folders},
    resources::{self, Joint},
    state::PanelScroll,
    text::{Align, Seg, fit, plural, put_line, seg, width_of},
    theme::{Role, Theme},
    timeline::Together,
    tree,
    view::View,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    text::{Line, Span},
};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Order {
    Worked,
    Wrote,
    Waited,
}

impl Order {
    pub(super) fn next(self) -> Self {
        match self {
            Self::Worked => Self::Wrote,
            Self::Wrote => Self::Waited,
            Self::Waited => Self::Worked,
        }
    }

    pub(super) fn previous(self) -> Self {
        match self {
            Self::Worked => Self::Waited,
            Self::Wrote => Self::Worked,
            Self::Waited => Self::Wrote,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Worked => "WORKED",
            Self::Wrote => "WROTE",
            Self::Waited => "WAITED",
        }
    }

    fn amount(self, spent: &Together) -> Option<u64> {
        match self {
            Self::Worked => spent.worked(),
            Self::Wrote => spent.wrote,
            Self::Waited => spent.waited(),
        }
    }
}

/// The folder of a session, in a worktree the same one of its repository.
fn folder<'a>(worktree_of: &'a Option<String>, project: &'a Option<String>) -> Option<&'a str> {
    worktree_of.as_deref().or(project.as_deref())
}

pub(super) struct Project<'a> {
    /// Nothing where no folder is recorded.
    folder: Option<&'a str>,
    sessions: usize,
    /// How many more ended in the hour, and how long ago the last of them.
    ended: usize,
    ended_ago: Option<u64>,
    spent: Together,
    /// What its agents do now, subagents included, if it has any.
    state: Option<Joint>,
}

impl<'a> Project<'a> {
    fn new(folder: Option<&'a str>) -> Self {
        Self {
            folder,
            sessions: 0,
            ended: 0,
            ended_ago: None,
            spent: Together::default(),
            state: None,
        }
    }
}

/// Every project, and what all their sessions did together.
pub(super) struct List<'a> {
    pub(super) rows: Vec<Project<'a>>,
    all: Together,
}

impl<'a> List<'a> {
    pub(super) fn of(view: &View<'a>) -> Self {
        let agents = &view.s.agents;
        let parents = tree::parents_in_home(agents, &tree::parents(agents));
        let mut projects = HashMap::<Option<String>, Project<'_>>::new();
        let mut all = Together::default();
        for (index, &root) in tree::roots(&parents).iter().enumerate() {
            let folder = folder(&agents[root].worktree_of, &agents[root].project);
            let state = Joint::of(view, index);
            let project = projects
                .entry(folder.map(project::plain))
                .or_insert_with(|| Project::new(folder));
            project.state = Some(project.state.map_or(state, |all| all.join(state)));
            if index == root {
                project.sessions += 1;
                for spent in [&mut project.spent, &mut all] {
                    spent.add(view, index);
                }
            }
        }
        for session in &view.s.ended_sessions {
            let folder = folder(&session.worktree_of, &session.project);
            let project = projects
                .entry(folder.map(project::plain))
                .or_insert_with(|| Project::new(folder));
            project.ended += 1;
            // The latest is first.
            project
                .ended_ago
                .get_or_insert(view.at_ms.saturating_sub(session.last_seen_ms));
            for spent in [&mut project.spent, &mut all] {
                spent.add_ended(session, view.s.captured_at_ms);
            }
        }
        Self {
            rows: projects.into_values().collect(),
            all,
        }
    }

    pub(super) fn draw(
        mut self,
        buf: &mut Buffer,
        rect: Rect,
        view: &View<'_>,
        order: Order,
        scroll: &mut PanelScroll,
        ctx: &ViewContext,
    ) {
        let t = ctx.theme;
        let Self { rows, all } = &mut self;
        let mut title = card_title(t, "PROJECTS", None);
        if rows.is_empty() {
            let empty = if view.s.generation == 0 {
                "Collecting…"
            } else {
                "No sessions to show"
            };
            let line = Line::styled(empty, t.s(Role::Dim));
            let title = ScrollTitle::WithHints(title);
            return draw_scroll_panel(buf, rect, title, &[line], scroll, t);
        }
        rank(rows, order);
        let width = panel_table_width(rect.width) as usize;
        let table = Table::new(rows, all, order, width, ctx);
        // Reserve the longest page number that a short window puts on this line.
        let page = format!("{}/{}", rows.len(), rows.len());
        let room = width
            .min(usize::from(rect.width).saturating_sub(page.len() + 1))
            .saturating_sub(width_of(&title));
        let sums = sums(named(rows), all, room, t);
        if sums.is_empty() {
            let tab = if width < 24 { " Tab" } else { " · Tab" };
            title.push(seg(tab, t.s(Role::Dim)));
            title.push(seg(format!(" {}", order.next().label()), t.s(Role::Dim)));
        }
        title.extend(sums);
        let (area, win) = scroll_area(
            buf,
            rect,
            ScrollTitle::WithHints(title),
            &[table.line(None, ctx)],
            rows.len(),
            |n, h| scroll.window(n, h),
            t,
        );
        for (row, project) in rows[win.start..win.end].iter().enumerate() {
            let line = table.line(Some(project), ctx);
            put_line(buf, area.x, area.y + row as u16, width, &line);
        }
    }
}

/// How many projects have a name: how many the sessions without a folder
/// belong to is not known.
fn named(rows: &[Project<'_>]) -> usize {
    rows.iter().filter(|row| row.folder.is_some()).count()
}

fn rank(rows: &mut [Project<'_>], order: Order) {
    use Order::*;
    let [second, third] = match order {
        Worked => [Wrote, Waited],
        Wrote => [Worked, Waited],
        Waited => [Worked, Wrote],
    };
    rows.sort_unstable_by(|a, b| {
        let cmp = |by: Order| by.amount(&b.spent).cmp(&by.amount(&a.spent));
        cmp(order)
            .then_with(|| cmp(second))
            .then_with(|| cmp(third))
            .then_with(|| a.folder.cmp(&b.folder))
    });
}

#[derive(Clone, Copy)]
enum Column {
    Metric(Order),
    Share,
    Agents,
    Sessions,
    Name,
}

struct Table {
    order: Order,
    /// What all rows have together of what they are sorted by.
    total: u64,
    gap: usize,
    columns: Vec<(Column, usize)>,
    folders: Folders,
}

impl Table {
    fn new(
        rows: &[Project<'_>],
        all: &Together,
        order: Order,
        width: usize,
        ctx: &ViewContext,
    ) -> Self {
        // Keep the project name in place when all three metrics fit.
        // WORKED and WAITED can share the extra cell for the sort arrow.
        let (metric, last) = match order {
            Order::Worked | Order::Waited => (7, 6),
            Order::Wrote => (6, 7),
        };
        // Add columns in priority order, with one gap each, as RESOURCES does.
        let mut gaps = 1;
        let mut free = width.saturating_sub(metric + gaps);
        let mut fits = true;
        let mut take = |cells, name_min| {
            fits &= free >= cells + 1 + name_min;
            if !fits {
                return 0;
            }
            free -= cells + 1;
            gaps += 1;
            cells
        };
        let second = take(6, 8);
        let third = take(last, 10);
        let agents = take(resources::AGENTS, 10);
        let mut share = take(5, 16);
        let sessions = take(8, 16);
        let gap = if sessions > 0 && free >= 16 + gaps {
            free -= gaps;
            2
        } else {
            1
        };
        if gap == 2 && free >= 24 + 6 {
            let extra = (free - 24).min(10);
            share += extra;
            free -= extra;
        }
        // With room for two numbers, pair waits with work unless sorting by output.
        let [worked, wrote, waited] = match order {
            Order::Worked => [metric, third, second],
            Order::Wrote => [third, metric, second],
            Order::Waited => [second, third, metric],
        };
        let mut columns = [
            (Column::Metric(Order::Worked), worked),
            (Column::Metric(Order::Wrote), wrote),
            (Column::Share, share),
            (Column::Metric(Order::Waited), waited),
            (Column::Agents, agents),
            (Column::Sessions, sessions),
            (Column::Name, free),
        ];
        // SHARE stands beside what it is a share of.
        match order {
            Order::Worked => columns.swap(1, 2),
            Order::Wrote => {}
            Order::Waited => columns.swap(2, 3),
        }
        let mut folders = Folders::default();
        for folder in rows.iter().filter_map(|row| row.folder) {
            folders.add_folder(folder, ctx);
        }
        Self {
            order,
            total: order.amount(all).unwrap_or(0),
            gap,
            columns: columns.into_iter().filter(|(_, n)| *n > 0).collect(),
            folders,
        }
    }

    fn line(&self, project: Option<&Project<'_>>, ctx: &ViewContext) -> Line<'static> {
        let mut line = Vec::new();
        for &(col, width) in &self.columns {
            if !line.is_empty() {
                line.push(Span::raw(" ".repeat(self.gap)));
            }
            let align = match col {
                Column::Agents | Column::Name => Align::Left,
                _ => Align::Right,
            };
            let cells = match project {
                None => vec![self.heading(col, width, ctx.theme)],
                Some(project) => self.cell(project, col, width, ctx),
            };
            line.extend(fit(cells, width, align));
        }
        Line::from(line)
    }

    fn heading(&self, col: Column, width: usize, t: Theme) -> Seg {
        let name = match col {
            Column::Metric(by) if by == self.order => {
                return seg(format!("{}↓", by.label()), t.bold(Role::Accent));
            }
            Column::Metric(by) => by.label(),
            Column::Share if width >= 11 => match self.order {
                Order::Worked => "WORK SHARE",
                Order::Wrote => "WROTE SHARE",
                Order::Waited => "WAIT SHARE",
            },
            Column::Share => "SHARE",
            Column::Agents => "AGENTS",
            Column::Sessions => "SESSIONS",
            Column::Name => "PROJECT",
        };
        seg(name, t.bold(Role::Subtle))
    }

    fn cell(&self, p: &Project<'_>, col: Column, width: usize, ctx: &ViewContext) -> Vec<Seg> {
        let t = ctx.theme;
        let [worked, waited, wrote] = p.spent.segs(t);
        let value = match col {
            Column::Metric(Order::Worked) => worked,
            Column::Metric(Order::Wrote) => wrote,
            Column::Metric(Order::Waited) => waited,
            Column::Share => match self.order.amount(&p.spent) {
                Some(amount) if self.total > 0 => {
                    return resources::share(amount as f64 / self.total as f64, width, t);
                }
                _ => seg("—", t.s(Role::Shade)),
            },
            Column::Agents => match p.state {
                Some(state) => return state.segs(t),
                None => return resources::state("▼", "ended", p.ended_ago, Role::Dim, t),
            },
            Column::Sessions => {
                let mut counts = Vec::new();
                if p.sessions > 0 {
                    counts.push(seg(p.sessions.to_string(), t.s(Role::Subtle)));
                }
                if p.ended > 0 {
                    let space = if p.sessions > 0 { " " } else { "" };
                    counts.push(seg(format!("{space}+{}", p.ended), t.s(Role::Dim)));
                }
                return counts;
            }
            Column::Name => match p.folder {
                Some(folder) => seg(self.folders.folder(folder, width, ctx), t.s(Role::Bright)),
                None => seg("no folder recorded", t.s(Role::Dim)),
            },
        };
        vec![value]
    }
}

/// The title's additions, the columns and the cells, at a width where nothing
/// is cut, for the browser page's test.
#[cfg(test)]
pub(super) fn whole(view: &View<'_>, order: Order, ctx: &ViewContext) -> resources::Whole {
    const WIDTH: usize = 1_000;
    let List { mut rows, all } = List::of(view);
    rank(&mut rows, order);
    let table = Table::new(&rows, &all, order, WIDTH, ctx);
    let cells = |p: &Project<'_>| {
        let cell = |&(col, width): &(Column, usize)| table.cell(p, col, width, ctx);
        table.columns.iter().map(cell).collect()
    };
    let heading = |&(col, width): &(Column, usize)| table.heading(col, width, ctx.theme).text;
    resources::Whole {
        sums: sums(named(&rows), &all, WIDTH, ctx.theme),
        columns: table.columns.iter().map(heading).collect(),
        rows: rows.iter().map(cells).collect(),
    }
}

/// What the heading adds: how many projects have a name and what all sessions
/// did together, as far as it fits.
fn sums(named: usize, all: &Together, room: usize, t: Theme) -> Vec<Seg> {
    let dim = |text: &str| seg(text, t.s(Role::Dim));
    let mut short = Vec::new();
    if named > 0 {
        let count = plural(named, "project", "projects");
        short.push(seg(format!(" · {count}"), t.s(Role::Subtle)));
    }
    let [worked, waited, wrote] = all.segs(t);
    short.extend([dim(" · worked "), worked, dim(" · waited "), waited]);
    let mut long = short.clone();
    long.extend([dim(" · wrote "), wrote]);
    long.extend(all.counted().map(|age| dim(&format!(" in {age}"))));
    let mut forms = [long, short].into_iter();
    forms
        .find(|form| width_of(form) <= room)
        .unwrap_or_default()
}
