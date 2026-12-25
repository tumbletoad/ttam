//! The project panel: what the sessions of each project did in the last hour,
//! across agent apps and accounts. Like the resource panel it leaves out the
//! filter.

use super::{
    ViewContext,
    dashboard::card_title,
    panels::{Picker, ScrollTitle, draw_scroll_panel, mark_picked, panel_table_width, scroll_area},
    project::{self, Folders},
    resources::{self, Joint},
    state::{Scroll, UiState},
    text::{Align, Seg, cut_middle, fit, line_of, plural, put_line, seg, short_path, tw, width_of},
    theme::{Role, Theme},
    timeline::Together,
    tree,
    view::View,
};
use ratatui::{
    buffer::Buffer,
    layout::{Rect, Size},
    text::{Line, Span},
};
use std::collections::HashMap;
use ttam_core::model::Provider;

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

/// A folder without a recorded path is a selectable group too.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Folder(Option<String>);

impl Folder {
    fn of(path: Option<&str>) -> Self {
        Self(path.map(project::plain))
    }
}

#[derive(Debug)]
enum Choice {
    Folder(Folder),
    Session { id: String, ended: bool },
}

#[derive(Default, Debug)]
pub(super) struct Cursor {
    picked: Option<Choice>,
    page: Picker,
    /// Keep the folder and its page to return to after reading its sessions.
    open: Option<(Folder, Picker)>,
    pub(super) has_rows: bool,
}

impl Cursor {
    pub(super) fn sessions(&self) -> bool {
        self.open.is_some()
    }

    pub(super) fn folder_picked(&self) -> bool {
        matches!(self.picked, Some(Choice::Folder(_)))
    }

    pub(super) fn agent(&self, view: &View<'_>) -> Option<&str> {
        let Choice::Session { id, ended: false } = self.picked.as_ref()? else {
            return None;
        };
        view.selectable()
            .any(|(_, row)| row == id)
            .then_some(id.as_str())
    }

    pub(super) fn enter(&mut self, view: &View<'_>) -> Option<String> {
        if let Some((folder, _)) = &self.open {
            // The session may have moved, ended or left the filter since
            // the last frame. Only its current row can receive the jump.
            let id = self.agent(view)?;
            self.locate(&List::of(view, Some(folder)).rows)?;
            return Some(id.to_owned());
        }
        if let Some(Choice::Folder(folder)) = self.picked.take() {
            self.open = Some((folder, std::mem::take(&mut self.page)));
        }
        None
    }

    /// From a project's sessions to the list, if they are open.
    pub(super) fn back(&mut self) -> bool {
        let Some((folder, page)) = self.open.take() else {
            return false;
        };
        self.picked = Some(Choice::Folder(folder));
        self.page = page;
        true
    }

    fn locate(&self, rows: &[Project<'_>]) -> Option<usize> {
        let picked = self.picked.as_ref()?;
        rows.iter().position(|row| match picked {
            Choice::Folder(folder) => *folder == Folder::of(row.folder),
            Choice::Session { id, ended } => {
                *ended == (row.ended > 0) && row.session.is_some_and(|session| session.id == id)
            }
        })
    }

    pub(super) fn step(&mut self, view: &View<'_>, size: Option<Size>, order: Order, step: Scroll) {
        let mut list = List::showing(view, self);
        if list.rows.is_empty() {
            *self = Self::default();
            return;
        }
        rank(&mut list.rows, order);
        let picked = self.locate(&list.rows);
        let next = self.page.step(view, size, 1, list.rows.len(), picked, step);
        let row = &list.rows[next];
        self.picked = Some(match row.session {
            Some(session) => Choice::Session {
                id: session.id.to_owned(),
                ended: row.ended > 0,
            },
            None => Choice::Folder(Folder::of(row.folder)),
        });
    }
}

#[derive(Clone, Copy)]
struct Session<'a> {
    id: &'a str,
    name: &'a str,
    provider: Provider,
}

#[derive(Hash, PartialEq, Eq)]
enum Group {
    Folder(Folder),
    Live(usize),
    Ended(usize),
}

pub(super) struct Project<'a> {
    session: Option<Session<'a>>,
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
            session: None,
            sessions: 0,
            ended: 0,
            ended_ago: None,
            spent: Together::default(),
            state: None,
        }
    }
}

/// All projects, or the sessions contributing to one project.
pub(super) struct List<'a> {
    pub(super) rows: Vec<Project<'a>>,
    all: Together,
}

impl<'a> List<'a> {
    pub(super) fn showing(view: &View<'a>, cursor: &mut Cursor) -> Self {
        if let Some((folder, _)) = &cursor.open {
            let list = Self::of(view, Some(folder));
            if !list.rows.is_empty() {
                return list;
            }
            // The chosen folder left the hour. Do not follow its old rank.
            *cursor = Cursor::default();
        }
        Self::of(view, None)
    }

    fn of(view: &View<'a>, picked: Option<&Folder>) -> Self {
        let agents = &view.s.agents;
        let parents = tree::parents_in_home(agents, &tree::parents(agents));
        let mut projects = HashMap::<Group, Project<'_>>::new();
        let mut all = Together::default();
        // Retain the overview's spelling when sorting sessions of a folder
        // whose path the apps wrote in more than one way.
        let mut first = None;
        let mut group = |path: Option<&'a str>, session| {
            let key = Folder::of(path);
            match picked {
                None => Some((Group::Folder(key), path)),
                Some(wanted) if wanted == &key => Some((session, *first.get_or_insert(path))),
                _ => None,
            }
        };
        for (index, &root) in tree::roots(&parents).iter().enumerate() {
            let agent = &agents[root];
            let folder = folder(&agent.worktree_of, &agent.project);
            let Some((key, folder)) = group(folder, Group::Live(root)) else {
                continue;
            };
            let project = projects.entry(key).or_insert_with(|| Project::new(folder));
            let state = Joint::of(view, index);
            project.state = Some(project.state.map_or(state, |all| all.join(state)));
            if index == root {
                project.sessions += 1;
                project.session = picked.map(|_| Session {
                    id: &agent.id,
                    name: &agent.name,
                    provider: agent.provider,
                });
                for spent in [&mut project.spent, &mut all] {
                    spent.add(view, index);
                }
            }
        }
        for (index, session) in view.s.ended_sessions.iter().enumerate() {
            let folder = folder(&session.worktree_of, &session.project);
            let Some((key, folder)) = group(folder, Group::Ended(index)) else {
                continue;
            };
            let project = projects.entry(key).or_insert_with(|| Project::new(folder));
            project.ended += 1;
            project.session = picked.map(|_| Session {
                id: &session.row_id,
                name: &session.name,
                provider: session.provider,
            });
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
        state: &mut UiState,
        view: &View<'_>,
        order: Order,
        ctx: &ViewContext,
    ) {
        let t = ctx.theme;
        let Self { rows, all } = &mut self;
        let cursor = &mut state.projects;
        cursor.has_rows = !rows.is_empty();
        let mut title = card_title(
            t,
            if cursor.sessions() {
                "SESSIONS"
            } else {
                "PROJECTS"
            },
            None,
        );
        if rows.is_empty() {
            *cursor = Cursor::default();
            let empty = if view.s.generation == 0 {
                "Collecting…"
            } else {
                "No sessions to show"
            };
            let line = Line::styled(empty, t.s(Role::Dim));
            let title = ScrollTitle::WithHints(title);
            return draw_scroll_panel(buf, rect, title, &[line], &mut state.panel_scroll, t);
        }
        rank(rows, order);
        let picked = cursor.locate(rows);
        if picked.is_none() {
            cursor.picked = None;
        }
        let width = panel_table_width(rect.width) as usize;
        let table = Table::new(rows, all, order, width, ctx);
        // Reserve the longest page number that a short window puts on this line.
        let page = format!("{}/{}", rows.len(), rows.len());
        let room = width
            .min(usize::from(rect.width).saturating_sub(page.len() + 1))
            .saturating_sub(width_of(&title));
        let (count, left) = if cursor.sessions() {
            let path = session_title(rows[0].folder, room, ctx);
            let left = room.saturating_sub(tw(&path.text));
            title.push(path);
            (0, left)
        } else {
            (named(rows), room)
        };
        let sums = sums(count, all, left, t);
        if sums.is_empty() {
            let tab = if width < 24 { " Tab" } else { " · Tab" };
            if !cursor.sessions() || left >= tw(tab) {
                title.push(seg(tab, t.s(Role::Dim)));
                let label = format!(" {}", order.next().label());
                if !cursor.sessions() || left >= tw(tab) + tw(&label) {
                    title.push(seg(label, t.s(Role::Dim)));
                }
            }
        }
        title.extend(sums);
        let (area, win) = scroll_area(
            buf,
            rect,
            ScrollTitle::WithHints(title),
            &[table.line(None, ctx)],
            rows.len(),
            |n, h| cursor.page.window(n, h, picked),
            t,
        );
        for (row, project) in rows[win.start..win.end].iter().enumerate() {
            let line = table.line(Some(project), ctx);
            let y = area.y + row as u16;
            put_line(buf, area.x, y, width, &line);
            if picked == Some(win.start + row) {
                mark_picked(buf, rect, area, y, table.columns[0].1, t);
            }
        }
    }
}

fn session_title(path: Option<&str>, room: usize, ctx: &ViewContext) -> Seg {
    let gap = if room < 12 { " " } else { " · " };
    let available = room.saturating_sub(tw(gap));
    let folder = match path {
        Some(path) => short_path(path, ctx.home.as_deref(), available),
        None => cut_middle(
            if available < 18 {
                "no folder"
            } else {
                "no folder recorded"
            },
            available,
        ),
    };
    seg(format!("{gap}{folder}"), ctx.theme.s(Role::Bright))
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
            .then_with(|| {
                a.session
                    .map(|s| (s.name, s.id))
                    .cmp(&b.session.map(|s| (s.name, s.id)))
            })
            .then_with(|| a.folder.cmp(&b.folder))
    });
}

#[derive(Clone, Copy)]
enum Column {
    Metric(Order),
    Share,
    Agents,
    Sessions,
    Provider,
    Name,
}

struct Table {
    order: Order,
    /// What all rows have together of what they are sorted by.
    total: u64,
    gap: usize,
    columns: Vec<(Column, usize)>,
    folders: Folders,
    detailed: bool,
    has_agents: bool,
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
        let detailed = rows.first().is_some_and(|p| p.session.is_some());
        let provider = rows
            .iter()
            .filter_map(|row| row.session)
            .map(|s| s.provider.label().len())
            .max()
            .unwrap_or(0);
        let sessions = take(provider.max(8), 16);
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
            (
                if detailed {
                    Column::Provider
                } else {
                    Column::Sessions
                },
                sessions,
            ),
            (Column::Name, free),
        ];
        // SHARE stands beside what it is a share of.
        match order {
            Order::Worked => columns.swap(1, 2),
            Order::Wrote => {}
            Order::Waited => columns.swap(2, 3),
        }
        let mut folders = Folders::default();
        if !detailed {
            for folder in rows.iter().filter_map(|row| row.folder) {
                folders.add_folder(folder, ctx);
            }
        }
        Self {
            order,
            total: order.amount(all).unwrap_or(0),
            gap,
            columns: columns.into_iter().filter(|(_, n)| *n > 0).collect(),
            folders,
            detailed,
            has_agents: agents > 0,
        }
    }

    fn line(&self, project: Option<&Project<'_>>, ctx: &ViewContext) -> Line<'static> {
        let mut line = Vec::new();
        for &(col, width) in &self.columns {
            if !line.is_empty() {
                line.push(Span::raw(" ".repeat(self.gap)));
            }
            let align = match col {
                Column::Agents | Column::Name | Column::Provider => Align::Left,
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
            Column::Provider => "PROVIDER",
            Column::Name if self.detailed => "SESSION",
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
            Column::Provider => {
                let app = p.session.expect("provider column is for sessions").provider;
                seg(app.label(), t.s(t.provider_detail(app)))
            }
            Column::Name => {
                if let Some(session) = p.session {
                    let mut name = Vec::new();
                    if p.state.is_none() && !self.has_agents {
                        name.push(seg(
                            if width >= 11 { "ended " } else { "▼ " },
                            t.s(Role::Dim),
                        ));
                    }
                    name.push(seg(line_of(session.name), t.s(Role::Bright)));
                    return name;
                }
                match p.folder {
                    Some(folder) => seg(self.folders.folder(folder, width, ctx), t.s(Role::Bright)),
                    None => seg("no folder recorded", t.s(Role::Dim)),
                }
            }
        };
        vec![value]
    }
}

/// The title's additions, the columns and the cells, at a width where nothing
/// is cut, for the browser page's test.
#[cfg(test)]
pub(super) fn whole(
    view: &View<'_>,
    order: Order,
    ctx: &ViewContext,
    folder: Option<&str>,
) -> resources::Whole {
    const WIDTH: usize = 1_000;
    let picked = folder.map(|path| Folder::of(Some(path)));
    let List { mut rows, all } = List::of(view, picked.as_ref());
    rank(&mut rows, order);
    let table = Table::new(&rows, &all, order, WIDTH, ctx);
    let cells = |p: &Project<'_>| {
        let cell = |&(col, width): &(Column, usize)| table.cell(p, col, width, ctx);
        table.columns.iter().map(cell).collect()
    };
    let heading = |&(col, width): &(Column, usize)| table.heading(col, width, ctx.theme).text;
    resources::Whole {
        sums: sums(
            if picked.is_some() { 0 } else { named(&rows) },
            &all,
            WIDTH,
            ctx.theme,
        ),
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
    let forms = |[worked, waited, wrote]: [Seg; 3]| {
        let mut brief = short.clone();
        brief.extend([dim(" · worked "), worked, dim(" · waited "), waited]);
        let mut long = brief.clone();
        long.extend([dim(" · wrote "), wrote]);
        long.extend(all.counted().map(|age| dim(&format!(" in {age}"))));
        [long, brief]
    };
    let [full, _] = forms(all.segs(t));
    if width_of(&full) <= room {
        return full;
    }
    forms(all.compact(t))
        .into_iter()
        .find(|form| width_of(form) <= room)
        .unwrap_or_default()
}
