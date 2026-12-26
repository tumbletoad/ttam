//! The resource panel ranks processes, including helpers. It uses the
//! unfiltered snapshot, just as the summary above the table does.

use super::{
    ViewContext,
    dashboard::card_title,
    panels::{
        Picker, ScrollTitle, draw_scroll_panel, mark_picked, panel_table_width, resource_frame,
        scroll_area,
    },
    plain::lasted,
    project::Folders,
    state::{Scroll, UiState},
    table::{agent_name_text, cpu_role, meter_in},
    text::{
        Align, Seg, bytes, clean, cpu_text, fit, line_of, plural, put, put_line, scaled_sparkline,
        seg, sparkline_row, state_age, surface_text, total_cpu, tw, whole_percent, width_of,
    },
    theme::{Role, Theme},
    view::{Host, Shown, View},
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    text::{Line, Span},
};
use std::{cmp::Ordering, collections::HashMap};
use ttam_core::model::{Agent, Helper, ProcessKey, Provider, ResourceUsage, Snapshot};

const READINGS: usize = 12;

/// `◆ waiting 100d`.
pub(super) const AGENTS: usize = 14;

/// Hosts whose agents have been idle for this long are added up in the title.
const LONG_IDLE_MS: u64 = 3_600_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Order {
    Cpu,
    #[default]
    Memory,
}

impl Order {
    pub(super) fn other(self) -> Self {
        match self {
            Self::Cpu => Self::Memory,
            Self::Memory => Self::Cpu,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Cpu => "CPU",
            Self::Memory => "MEM",
        }
    }

    fn amount(self, row: &Process<'_>) -> Option<f64> {
        match self {
            Self::Cpu => row.cpu.map(f64::from),
            Self::Memory => Some(row.memory as f64),
        }
    }
}

enum Source<'a> {
    Host(Host<'a>),
    Helper(&'a Helper),
}

struct Process<'a> {
    key: ProcessKey,
    cpu: Option<f32>,
    memory: u64,
    /// Nothing for a helper.
    state: Option<Joint>,
    source: Source<'a>,
}

/// What the agents of a process or a project do now together: one that waits
/// for you comes first and then the busiest, so they are idle only where each is.
#[derive(Clone, Copy)]
pub(super) struct Joint {
    shown: Shown,
    /// How long that has been so, where it is known. There may have been work
    /// since, by an agent that is gone.
    lasted: Option<u64>,
}

impl Joint {
    pub(super) fn of(view: &View<'_>, index: usize) -> Self {
        Self {
            shown: view.shown[index],
            lasted: lasted(view.s, &view.s.agents[index], view.at_ms),
        }
    }

    fn priority(self) -> u8 {
        match self.shown {
            Shown::Idle => 0,
            Shown::Failed => 1,
            Shown::Suspended => 2,
            Shown::Quiet => 3,
            Shown::Unknown => 4,
            Shown::Shell => 5,
            Shown::Working => 6,
            Shown::Waiting => 7,
        }
    }

    pub(super) fn join(self, other: Self) -> Self {
        let lasted = match self.priority().cmp(&other.priority()) {
            Ordering::Less => return other,
            Ordering::Greater => return self,
            Ordering::Equal if self.shown == Shown::Idle => {
                self.lasted.zip(other.lasted).map(|(a, b)| a.min(b))
            }
            Ordering::Equal => self.lasted.max(other.lasted),
        };
        Self { lasted, ..self }
    }

    fn long_idle(self) -> bool {
        self.shown == Shown::Idle && self.lasted >= Some(LONG_IDLE_MS)
    }

    /// As in STATE of the table, and how long idle ones have been so.
    pub(super) fn segs(self, t: Theme) -> Vec<Seg> {
        self.with_label(self.shown.label(), t)
    }

    fn with_label(self, label: &str, t: Theme) -> Vec<Seg> {
        let dated = !matches!(self.shown, Shown::Quiet | Shown::Suspended);
        let lasted = self.lasted.filter(|_| dated);
        let role = self.shown.role();
        state(self.shown.glyph(), label, lasted, role, t)
    }
}

/// A state in the cells of AGENTS, with its time at their end.
pub(super) fn state(glyph: &str, word: &str, ms: Option<u64>, role: Role, t: Theme) -> Vec<Seg> {
    let (time, cells) = (ms.map(state_age).unwrap_or_default(), AGENTS - 2 - tw(word));
    vec![seg(format!("{glyph} {word}{time:>cells$}"), t.s(role))]
}

impl Process<'_> {
    /// The one agent a host runs.
    fn agent(&self) -> Option<&Agent> {
        match self.source {
            Source::Host(host) if host.threads <= 1 => host.first,
            _ => None,
        }
    }

    fn provider(&self) -> Option<Provider> {
        match self.source {
            Source::Host(host) => host.first.map(|agent| agent.provider),
            Source::Helper(helper) => helper.provider,
        }
    }

    fn history(&self) -> &[f32] {
        let history = match self.source {
            Source::Host(Host { usage: Some(r), .. }) => &r.cpu_history,
            Source::Host(_) => return &[],
            Source::Helper(h) => &h.cpu_history,
        };
        &history[history.len().saturating_sub(READINGS)..]
    }

    fn name(&self, width: usize, table: &Table, ctx: &ViewContext) -> Vec<Seg> {
        let t = ctx.theme;
        match self.source {
            Source::Host(host) => {
                let Some(agent) = host.first else {
                    return vec![seg("host", t.s(Role::Dim))];
                };
                if host.threads > 1 {
                    let mut name = format!("{} threads", host.threads);
                    if name.len() + tw(" · shared host") <= width {
                        name.push_str(" · shared host");
                    }
                    return vec![seg(name, t.bold(Role::Bright))];
                }
                agent_name(
                    seg(line_of(&agent.name), t.s(Role::Bright)),
                    agent,
                    width,
                    &table.folders,
                    ctx,
                )
            }
            Source::Helper(helper) => {
                let mut name = vec![
                    seg(
                        if width < 14 { "h " } else { "helper · " },
                        t.s(Role::Subtle),
                    ),
                    seg(clean(&helper.label), t.s(Role::Text)),
                ];
                if let Some(detail) = &helper.detail
                    && width_of(&name) + 8 <= width
                {
                    name.push(seg(format!(" · {}", clean(detail)), t.s(Role::Dim)));
                }
                name
            }
        }
    }
}

fn agent_name(
    label: Seg,
    agent: &Agent,
    width: usize,
    folders: &Folders,
    ctx: &ViewContext,
) -> Vec<Seg> {
    let t = ctx.theme;
    let mut name = vec![label];
    if let Some(surface) = surface_text(agent.surface.as_deref())
        && width_of(&name) + 3 + tw(&surface) <= width
    {
        name.push(seg(format!(" · {surface}"), t.s(Role::Dim)));
    }
    let room = width.saturating_sub(width_of(&name) + 3);
    let styles = [Role::Subtle, Role::Purple].map(|role| t.s(role));
    if room >= 12
        && let Some(project) = folders.segs(agent, room, ctx, styles)
    {
        name.push(seg(" · ", t.s(Role::Subtle)));
        name.extend(project);
    }
    name
}

fn processes<'a>(view: &View<'a>) -> Vec<Process<'a>> {
    let mut states = HashMap::<ProcessKey, Joint>::new();
    for (index, agent) in view.s.agents.iter().enumerate() {
        let state = Joint::of(view, index);
        states
            .entry(agent.owner)
            .and_modify(|host| *host = host.join(state))
            .or_insert(state);
    }
    let hosts = view.s.resources.iter().map(|r| Process {
        key: r.owner,
        cpu: r.cpu_percent,
        memory: r.rss_bytes,
        state: states.get(&r.owner).copied(),
        source: Source::Host(view.host(r.owner)),
    });
    let helpers = view.s.helpers.iter().map(|h| Process {
        key: h.owner,
        cpu: h.cpu_percent,
        memory: h.rss_bytes,
        state: None,
        source: Source::Helper(h),
    });
    hosts.chain(helpers).collect()
}

fn rank(rows: &mut [Process<'_>], order: Order) {
    // Known zero outranks a missing rate. Break ties deterministically
    // even when a new collection lists the processes in another order.
    rows.sort_unstable_by(|a, b| {
        let memory = b.memory.cmp(&a.memory);
        match order {
            Order::Cpu => b
                .cpu
                .partial_cmp(&a.cpu)
                .unwrap_or(Ordering::Equal)
                .then(memory),
            Order::Memory => memory,
        }
        .then(a.key.cmp(&b.key))
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Column {
    Metric(Order),
    Share,
    Recent,
    Peak,
    Pid,
    Agents,
    App,
    Name,
}

struct Table {
    order: Order,
    total: Option<f64>,
    scale: f32,
    gap: usize,
    columns: Vec<(Column, usize)>,
    folders: Folders,
}

impl Table {
    fn new(rows: &[Process<'_>], order: Order, width: usize, ctx: &ViewContext) -> Self {
        let total: Option<f64> = rows.iter().map(|p| order.amount(p)).sum();
        let total = total.filter(|&sum| sum > 0.0);
        // A rate just below 100 can round to "100.0%", wider than "125%".
        let fastest = rows.iter().filter_map(|p| p.cpu).reduce(f32::max);
        let cpu = cpu_text(fastest)
            .len()
            .max(if fastest >= Some(100.0) { 6 } else { 5 });
        let memory = bytes(rows.iter().map(|p| p.memory).max().unwrap_or_default())
            .len()
            .max(5);
        let pid = rows
            .iter()
            .map(|p| p.key.pid)
            .max()
            .unwrap_or_default()
            .to_string()
            .len()
            .max(3);
        let mut folders = Folders::default();
        for agent in rows.iter().filter_map(Process::agent) {
            folders.add(agent, ctx);
        }
        let app = rows
            .iter()
            .filter_map(Process::provider)
            .map(|p| tw(p.label()))
            .max()
            .unwrap_or(0)
            .max(8);
        let high = rows
            .iter()
            .flat_map(Process::history)
            .copied()
            .reduce(f32::max);

        // Add columns in priority order, with one gap each. Skipping a
        // wide column for a narrower one would drop the latter on resize.
        let mut gaps = 2;
        let mut free = width.saturating_sub(cpu + memory + gaps);
        let mut fits = true;
        let mut take = |cells, name_min, gap: bool| {
            let gap = usize::from(gap);
            fits &= free >= cells + gap + name_min;
            if !fits {
                return 0;
            }
            free -= cells + gap;
            gaps += gap;
            cells
        };
        let pid = take(pid, 10, true);
        let hosts = rows.iter().any(|row| matches!(row.source, Source::Host(_)));
        let mut share = take(5, 9, true);
        let recent = take(READINGS, 10, true);
        let peak = take(9, 12, true);
        // Reserve the share bar before spending space on secondary labels.
        if share > 0 {
            share += take(4, 15, false);
            share += take(2, 17, false);
        }
        let name_min = 17;
        let app = take(app, name_min, true);
        // The names that this column would cut say more than it does, so
        // beside it neither wider gaps nor SHARE's bar cut them either.
        let agents = if hosts { take(AGENTS, 21, true) } else { 0 };
        let name_min = if agents > 0 { 21 } else { name_min };
        // Widen gaps only after the last column arrives. Otherwise every
        // added column can pull the previous ones back to the left.
        let last = if hosts { agents } else { app };
        let gap = if last > 0 && free >= name_min + gaps {
            free -= gaps;
            2
        } else {
            1
        };
        if gap == 2 && free >= name_min + 6 {
            let extra = (free - name_min).min(4);
            share += extra;
            free -= extra;
        }
        let mut columns = [
            (Column::Metric(Order::Cpu), cpu),
            (Column::Metric(Order::Memory), memory),
            (Column::Share, share),
            (Column::Recent, recent),
            (Column::Peak, peak),
            (Column::Pid, pid),
            (Column::Agents, agents),
            (Column::App, app),
            (Column::Name, free),
        ];
        // Keep SHARE beside its metric even when the heading is too
        // narrow to spell out CPU SHARE or MEM SHARE.
        if order == Order::Cpu {
            columns.swap(1, 2);
        }
        let columns = columns.into_iter().filter(|(_, n)| *n > 0).collect();
        Self {
            order,
            total,
            scale: high.unwrap_or_default().max(25.0),
            gap,
            columns,
            folders,
        }
    }

    fn offset(&self, column: Column) -> Option<usize> {
        let mut x = 0;
        for &(col, width) in &self.columns {
            if col == column {
                return Some(x);
            }
            x += width + self.gap;
        }
        None
    }

    fn line(&self, process: Option<&Process<'_>>, ctx: &ViewContext) -> Line<'static> {
        let mut line = Vec::new();
        for &(col, width) in &self.columns {
            if !line.is_empty() {
                line.push(Span::raw(" ".repeat(self.gap)));
            }
            let align = match col {
                Column::Agents | Column::App | Column::Name => Align::Left,
                _ => Align::Right,
            };
            let cells = match process {
                None => self.heading(col, width, ctx.theme),
                Some(p) => self.cell(p, col, width, ctx),
            };
            line.extend(fit(cells, width, align));
        }
        Line::from(line)
    }

    fn heading(&self, col: Column, width: usize, t: Theme) -> Vec<Seg> {
        let name = match col {
            Column::Metric(by) if by == self.order => {
                return vec![seg(format!("{}↓", by.label()), t.bold(Role::Accent))];
            }
            Column::Metric(by) => by.label(),
            Column::Share if width >= 9 => match self.order {
                Order::Cpu => "CPU SHARE",
                Order::Memory => "MEM SHARE",
            },
            Column::Share => "SHARE",
            Column::Recent => "RECENT CPU",
            Column::Peak => "PEAK CPU",
            Column::Pid => "PID",
            Column::Agents => "AGENTS",
            Column::App => "PROVIDER",
            Column::Name if width < 4 => "",
            Column::Name if width < 7 => "NAME",
            Column::Name => "PROCESS",
        };
        vec![seg(name, t.bold(Role::Subtle))]
    }

    fn cell(&self, p: &Process<'_>, col: Column, width: usize, ctx: &ViewContext) -> Vec<Seg> {
        let t = ctx.theme;
        let tone = p
            .provider()
            .map_or(Role::Subtle, |provider| t.provider_detail(provider));
        let data = p.history();
        let value = match col {
            Column::Metric(Order::Cpu) => {
                seg(cpu_text(p.cpu), t.s(p.cpu.map_or(Role::Shade, cpu_role)))
            }
            Column::Metric(Order::Memory) => seg(bytes(p.memory), t.s(Role::Soft)),
            Column::Share => {
                let (Some(amount), Some(total)) = (self.order.amount(p), self.total) else {
                    return vec![seg("—", t.s(Role::Shade))];
                };
                return share(amount / total, width, t);
            }
            Column::Recent if !data.is_empty() => {
                return scaled_sparkline(data, self.scale, tone, t);
            }
            Column::Recent => seg("—", t.s(Role::Shade)),
            Column::Peak => seg(
                cpu_text(data.iter().copied().reduce(f32::max)),
                t.s(Role::Dim),
            ),
            Column::Pid => seg(p.key.pid.to_string(), t.s(Role::Subtle)),
            Column::Agents => return p.state.map_or_else(Vec::new, |state| state.segs(t)),
            Column::App => seg(p.provider().map_or("—", Provider::label), t.s(tone)),
            Column::Name => return p.name(width, self, ctx),
        };
        vec![value]
    }
}

/// SHARE: a bar where there is room for one, and the percentage.
pub(super) fn share(fraction: f64, width: usize, t: Theme) -> Vec<Seg> {
    let rounded = (fraction * 100.0).round() as u128;
    let label = whole_percent(rounded, fraction > 0.0 && fraction < 1.0);
    let mut share = if width > 5 {
        meter_in(fraction, width - 5, Role::Accent, t)
    } else {
        Vec::new()
    };
    share.push(seg(format!(" {label:>4}"), t.s(Role::Text)));
    share
}

/// What the heading adds: how many processes there are, what they use
/// together and the memory of hosts idle for long, as far as it fits.
fn sums(rows: &[Process<'_>], s: &Snapshot, room: usize, t: Theme) -> Vec<Seg> {
    let hosts = plural(s.resources.len(), "host", "hosts");
    let helpers = plural(s.helpers.len(), "helper", "helpers");
    let counts = format!(" · {hosts}, {helpers}");
    if tw(&counts) > room {
        return vec![];
    }
    // Sum hosts in snapshot order, then helpers. Ranking first could
    // change the rounded total when switching between CPU and memory.
    let total = total_cpu(rows.iter().map(|p| p.cpu));
    let (mut mem, mut idle, mut idle_mem) = (0u64, 0, 0u64);
    for row in rows {
        mem = mem.saturating_add(row.memory);
        if row.state.is_some_and(Joint::long_idle) {
            idle += 1;
            idle_mem = idle_mem.saturating_add(row.memory);
        }
    }
    let totals = format!(" · CPU {} · MEM {}", cpu_text(total), bytes(mem));
    if tw(&counts) + tw(&totals) > room {
        return vec![seg(counts, t.s(Role::Subtle))];
    }
    // The dashboard sums hosts alone. Make the wider scope explicit
    // where both totals can appear on the same screen.
    let all = format!(" · all {hosts} + {helpers}");
    let combined = !s.resources.is_empty() && !s.helpers.is_empty();
    let counts = if combined && tw(&all) + tw(&totals) <= room {
        all
    } else {
        counts
    };
    let room = room - tw(&counts) - tw(&totals);
    let mut sums = vec![seg(counts, t.s(Role::Subtle)), seg(totals, t.s(Role::Dim))];
    let hosts = plural(idle, "host", "hosts");
    let idles = format!(" · agents idle over 1h: {hosts}, {}", bytes(idle_mem));
    if idle > 0 && tw(&idles) <= room {
        sums.push(seg(idles, t.s(Role::Dim)));
    }
    sums
}

/// The list with nothing cut, for the browser page's tests.
#[cfg(test)]
pub(super) struct Whole {
    pub sums: Vec<Seg>,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Vec<Seg>>>,
}

#[cfg(test)]
pub(super) fn whole(view: &View<'_>, order: Order, ctx: &ViewContext) -> Whole {
    const WIDTH: usize = 1_000;
    let mut rows = processes(view);
    let sums = sums(&rows, view.s, WIDTH, ctx.theme);
    let table = Table::new(&rows, order, WIDTH, ctx);
    rank(&mut rows, order);
    let cells = |p: &Process<'_>| {
        let cell = |&(col, width): &(Column, usize)| table.cell(p, col, width, ctx);
        table.columns.iter().map(cell).collect()
    };
    let heading = |&(col, width): &(Column, usize)| {
        let segs = table.heading(col, width, ctx.theme);
        segs.into_iter().map(|seg| seg.text).collect()
    };
    Whole {
        sums,
        columns: table.columns.iter().map(heading).collect(),
        rows: rows.iter().map(cells).collect(),
    }
}

/// Keep the process list and its scroll position while looking at one host.
#[derive(Debug, Default)]
pub(super) struct Cursor {
    picked: Option<ProcessKey>,
    page: Picker,
    agents: Option<Agents>,
}

#[derive(Debug, Default)]
struct Agents {
    picked: Option<String>,
    page: Picker,
}

impl Cursor {
    pub(super) fn inside(&self) -> bool {
        self.agents.is_some()
    }

    /// From a host's agents to the list, if they are open.
    pub(super) fn back(&mut self) -> bool {
        self.agents.take().is_some()
    }

    fn host(&self, view: &View<'_>) -> Option<ProcessKey> {
        let key = self.picked?;
        view.host(key).usage?;
        Some(key)
    }

    fn open_host<'a>(&self, view: &View<'a>) -> Option<(&'a ResourceUsage, Vec<Member<'a>>)> {
        self.agents.as_ref()?;
        let key = self.picked?;
        let usage = view.host(key).usage?;
        let rows = members(view, |owner| owner == key);
        (!rows.is_empty()).then_some((usage, rows))
    }

    pub(super) fn can_open(&self, view: &View<'_>) -> bool {
        !self.inside()
            && self.host(view).is_some_and(|key| {
                view.s
                    .agents
                    .iter()
                    .filter(|a| a.owner == key)
                    .nth(1)
                    .is_some()
            })
    }

    pub(super) fn agent<'a>(&'a self, view: &View<'a>) -> Option<&'a str> {
        let key = self.host(view)?;
        let id = match &self.agents {
            Some(agents) => agents.picked.as_deref()?,
            None => view.s.agents.iter().find(|a| a.owner == key)?.id.as_str(),
        };
        // A refresh may have moved the row onto another process or
        // left it visible only as the parent of a filter match.
        view.selectable_agents()
            .any(|(_, row)| {
                let a = &view.s.agents[row.index];
                a.owner == key && a.id == id
            })
            .then_some(id)
    }

    pub(super) fn enter(&mut self, view: &View<'_>) -> Option<String> {
        if self.can_open(view) {
            self.agents = Some(Agents::default());
            return None;
        }
        self.agent(view).map(str::to_owned)
    }

    fn locate(&self, rows: &[Process<'_>]) -> Option<usize> {
        let key = self.picked?;
        rows.iter().position(|row| row.key == key)
    }

    pub(super) fn step(&mut self, view: &View<'_>, order: Order, step: Scroll) {
        if self.inside() {
            if let Some((_, rows)) = self.open_host(view)
                && let Some(agents) = &mut self.agents
            {
                let picked = agents.locate(&rows);
                let next = agents.page.step_visible(rows.len(), picked, step);
                agents.picked = Some(rows[next].agent.id.clone());
            } else {
                self.back();
            }
            return;
        }
        let mut rows = processes(view);
        if rows.is_empty() {
            *self = Self::default();
            return;
        }
        rank(&mut rows, order);
        let picked = self.locate(&rows);
        let next = self.page.step_visible(rows.len(), picked, step);
        self.picked = Some(rows[next].key);
    }
}

struct Member<'a> {
    agent: &'a Agent,
    state: Joint,
    child: bool,
    matches: bool,
}

fn members<'a>(view: &View<'a>, include: impl Fn(ProcessKey) -> bool) -> Vec<Member<'a>> {
    let mut found = vec![false; view.s.agents.len()];
    for (_, row) in view.selectable_agents() {
        found[row.index] = true;
    }
    let mut rows: Vec<_> = view
        .s
        .agents
        .iter()
        .enumerate()
        .filter(|(_, agent)| include(agent.owner))
        .map(|(index, agent)| Member {
            agent,
            state: Joint::of(view, index),
            child: !view.is_root(index),
            matches: found[index],
        })
        .collect();
    // Start with the state that put the host in the overview.
    rows.sort_unstable_by(|a, b| {
        b.state
            .priority()
            .cmp(&a.state.priority())
            .then_with(|| a.agent.name.cmp(&b.agent.name))
            .then_with(|| a.agent.id.cmp(&b.agent.id))
    });
    rows
}

/// Show up to three agents beneath each shared host in the same order as
/// Enter. Give each host its first line before any host gets a second.
fn shared_previews<'a>(view: &View<'a>, spare: &mut usize) -> HashMap<ProcessKey, Vec<Member<'a>>> {
    let mut previews = HashMap::<ProcessKey, Vec<Member<'_>>>::new();
    for member in members(view, |key| view.host(key).threads > 1) {
        previews.entry(member.agent.owner).or_default().push(member);
    }
    let mut limit = 0;
    for depth in 1..=3 {
        let count = previews.values().filter(|list| list.len() >= depth).count();
        if count == 0 || count > *spare {
            break;
        }
        *spare -= count;
        limit = depth;
    }
    for list in previews.values_mut() {
        list.truncate(limit);
    }
    previews
}

impl Agents {
    fn locate(&self, rows: &[Member<'_>]) -> Option<usize> {
        let id = self.picked.as_ref()?;
        rows.iter().position(|row| &row.agent.id == id)
    }

    fn draw(
        &mut self,
        buf: &mut Buffer,
        rect: Rect,
        rows: &[Member<'_>],
        usage: &ResourceUsage,
        ctx: &ViewContext,
    ) {
        let picked = self.locate(rows);
        if picked.is_none() {
            self.picked = None;
        }
        let t = ctx.theme;
        let width = panel_table_width(rect.width) as usize;
        let mut title = card_title(t, &format!("HOST {}", usage.owner.pid), None);
        let found = rows.iter().filter(|row| row.matches).count();
        if found < rows.len() {
            let count = format!(" · {}", plural(found, "match", "matches"));
            if width_of(&title) + tw(&count) <= width {
                title.push(seg(count, t.s(Role::Subtle)));
            }
        }
        let totals = format!(
            " · CPU {} · MEM {}",
            cpu_text(usage.cpu_percent),
            bytes(usage.rss_bytes)
        );
        if width_of(&title) + tw(&totals) <= width {
            title.push(seg(totals, t.s(Role::Dim)));
        }
        let mut folders = Folders::default();
        for row in rows {
            folders.add(row.agent, ctx);
        }
        let state = if width >= AGENTS + 12 { AGENTS } else { 11 };
        let gap = if width >= 40 { 2 } else { 1 };
        let header = Line::styled(
            format!("{:<state$}{:gap$}AGENT", "STATE", ""),
            t.bold(Role::Subtle),
        );
        let (area, win) = scroll_area(
            buf,
            rect,
            ScrollTitle::Resources {
                title,
                focused: true,
                show_key: false,
            },
            &[header],
            rows.len(),
            |n, h| self.page.window(n, h, picked),
            t,
        );
        for (i, row) in rows[win.start..win.end].iter().enumerate() {
            let y = area.y + i as u16;
            let shown = row.state.shown;
            let word = shown.label_for(row.agent);
            let cells = if state == AGENTS {
                row.state.with_label(word, t)
            } else {
                vec![seg(format!("{} {word}", shown.glyph()), t.s(shown.role()))]
            };
            let mut line = fit(cells, state, Align::Left);
            line.push(Span::raw(" ".repeat(gap)));
            let room = width.saturating_sub(state + gap);
            let label = agent_name_text(row.agent, usize::from(row.child));
            let name = seg(
                label,
                t.s(if row.matches { Role::Bright } else { Role::Dim }),
            );
            line.extend(fit(
                agent_name(name, row.agent, room, &folders, ctx),
                room,
                Align::Left,
            ));
            put_line(buf, area.x, y, width, &Line::from(line));
            if picked == Some(win.start + i) {
                mark_picked(buf, rect, area, y, state, t);
            }
        }
    }
}

pub(super) fn draw_card(
    buf: &mut Buffer,
    rect: Rect,
    view: &View<'_>,
    state: &mut UiState,
    ctx: &ViewContext,
) {
    let t = ctx.theme;
    let focus = state.panel.resource_order();
    let order = focus.unwrap_or_default();
    let show_key = state.on_dashboard();
    let cursor = &mut state.resources;
    if focus.is_none() {
        *cursor = Cursor::default();
    }
    let host = cursor.open_host(view);
    if let (Some((usage, rows)), Some(agents)) = (host, &mut cursor.agents) {
        agents.draw(buf, rect, &rows, usage, ctx);
        return;
    }
    cursor.back();
    let mut rows = processes(view);
    let width = panel_table_width(rect.width) as usize;
    let s = view.s;
    if rows.is_empty() {
        *cursor = Cursor::default();
        let empty = if s.generation == 0 {
            "Collecting…"
        } else {
            "No processes to show"
        };
        draw_scroll_panel(
            buf,
            rect,
            ScrollTitle::Resources {
                title: card_title(t, "RESOURCES", None),
                focused: true,
                show_key: false,
            },
            &[Line::styled(empty, t.s(Role::Dim))],
            &mut state.panel_scroll,
            t,
        );
        return;
    }
    let table = Table::new(&rows, order, width, ctx);
    let mut title = card_title(t, "RESOURCES", None);
    // A framed card has a separate line for the totals. Reserve the widest
    // page range so that scrolling never changes which totals fit.
    let n = rows.len();
    let framed = resource_frame(rect);
    let room = if framed {
        let range = if rect.height == 5 && n > 1 {
            tw(&format!("{n} of {n} ↕  "))
        } else if n + 4 > usize::from(rect.height) {
            tw(&format!("{n}–{n} of {n} ↕  "))
        } else {
            0
        };
        // The first separator is removed inside the frame.
        usize::from(rect.width - 4).saturating_sub(range) + tw(" · ")
    } else {
        width
            .min(usize::from(rect.width).saturating_sub(tw(&format!("{n}/{n} "))))
            .saturating_sub(width_of(&title))
    };
    let mut sums = sums(&rows, s, room, t);
    if framed && sums.is_empty() {
        sums.push(seg(plural(n, "process", "processes"), t.s(Role::Subtle)));
    }
    if focus.is_some() && sums.is_empty() {
        title.push(seg(
            if width < 24 { " Tab" } else { " · Tab" },
            t.s(Role::Dim),
        ));
        title.push(seg(format!(" {}", order.other().label()), t.s(Role::Dim)));
    }
    title.extend(sums);
    rank(&mut rows, order);
    let picked = cursor.locate(&rows);
    if picked.is_none() {
        cursor.picked = None;
    }
    let (area, win) = scroll_area(
        buf,
        rect,
        ScrollTitle::Resources {
            title,
            focused: focus.is_some(),
            show_key,
        },
        &[table.line(None, ctx)],
        rows.len(),
        |n, h| cursor.page.window(n, h, picked),
        t,
    );
    // Page by processes. Extra lines may never displace a process.
    let mut spare = (area.height as usize).saturating_sub(rows.len());
    let mut previews = if focus.is_some() && spare > 0 && width >= 40 {
        shared_previews(view, &mut spare)
    } else {
        HashMap::new()
    };
    let graph = table.offset(Column::Recent);
    let graphs = if graph.is_some() {
        rows.iter().filter(|p| !p.history().is_empty()).count()
    } else {
        0
    };
    let rule = graphs > 0 && spare >= graphs + rows.len() - 1;
    if rule {
        spare -= rows.len() - 1;
    }
    let extra = (spare / graphs.max(1)).min(if focus.is_some() && rule { 3 } else { 1 });
    let mut start = area.y;
    for (row, p) in rows[win.start..win.end].iter().enumerate() {
        if row > 0 && rule {
            buf.set_string(area.x, start, "─".repeat(width), t.s(Role::Track));
            start += 1;
        }
        let height = if graph.is_some() && !p.history().is_empty() {
            1 + extra
        } else {
            1
        };
        let y = if focus.is_some() {
            start + (height - 1) as u16
        } else {
            start
        };
        put_line(buf, area.x, y, width, &table.line(Some(p), ctx));
        if height > 1
            && let Some(offset) = graph
        {
            let x = area.x + (offset + READINGS - p.history().len()) as u16;
            let tone = p
                .provider()
                .map_or(Role::Subtle, |provider| t.provider_detail(provider));
            for level in 0..height {
                let cells = sparkline_row(p.history(), table.scale, tone, t, height, level);
                put_line(
                    buf,
                    x,
                    start + (height - 1 - level) as u16,
                    READINGS,
                    &Line::from(fit(cells, p.history().len(), Align::Right)),
                );
            }
        }
        if picked == Some(win.start + row) {
            mark_picked(buf, rect, area, y, table.columns[0].1, t);
        }
        start += height as u16;
        if let Some(list) = previews.remove(&p.key) {
            let indent = table.offset(Column::Agents).unwrap_or(4);
            for member in list {
                let shown = member.state.shown;
                let mut detail = member.state.with_label(shown.label_for(member.agent), t);
                let name = agent_name_text(member.agent, usize::from(member.child));
                let tone = if member.matches {
                    Role::Text
                } else {
                    Role::Dim
                };
                detail.push(seg(format!("  {name}"), t.s(tone)));
                let x = area.x + indent as u16;
                buf.set_string(x - 2, start, "↳", t.s(Role::Subtle));
                put(buf, x, start, width - indent, detail, Align::Left);
                start += 1;
            }
        }
    }
}
