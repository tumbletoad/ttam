//! Column widths and placement for the AGENTS table.

use super::{
    GAP, ViewContext,
    project::{Folders, paths},
    table::{agent_name_text, model_text},
    text::{AGE_MIN, age_cells, bytes, clean, did_last, percent, state_age, tw},
    timeline,
    tree::{AgentRow, tree_prefix},
    view::{Owned, Row, View},
};
use ttam_core::model::ResourceUsage;

const AGENT_BASE: usize = 22;
const AGENT_NARROW: usize = 16;
pub(super) const CPU_SPARK: usize = 7;
const CPU_DIGITS: usize = 4;
const CPU_BASE: usize = CPU_SPARK + 1 + CPU_DIGITS;
const MEM_BASE: usize = 5;
/// The most cells PROJECT has before it shares what the table has to spare.
pub(super) const PROJECT_MAX: usize = 19;

/// Session table columns, in display order. Whatever the width, visible
/// columns always keep this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Col {
    State,
    Surface,
    Agent,
    Project,
    Model,
    Context,
    Last,
    Up,
    Cpu,
    Mem,
    Pid,
    /// The timeline appends a strip and its totals to the table.
    Hour,
    Worked,
    Waited,
    Wrote,
}

pub(super) const COLUMN_ORDER: [Col; 11] = [
    Col::State,
    Col::Surface,
    Col::Agent,
    Col::Project,
    Col::Model,
    Col::Context,
    Col::Last,
    Col::Up,
    Col::Cpu,
    Col::Mem,
    Col::Pid,
];

/// One way the session table gives up width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shrink {
    Drop(Col),
    /// PROJECT loses the room it has beside short paths for their branches.
    Branches,
    /// CONTEXT loses its output delta.
    ContextDelta,
    /// CONTEXT loses its meter.
    ContextMeter,
    /// LAST ACTIVITY loses the tool.
    LastTool,
    /// AGENT gives up its spare cells before the state age takes its share.
    AgentNarrow,
    /// STATE keeps its mark and loses the word and how long it has been so.
    StateWord,
}

/// How the session table gives up width, first step first, until the rest
/// fits. STATE and AGENT always stay.
const SHRINK_ORDER: [Shrink; 15] = [
    Shrink::Drop(Col::Pid),
    Shrink::Drop(Col::Up),
    Shrink::Drop(Col::Mem),
    // SURFACE goes before PROJECT and long before AGENT is narrowed: DETAILS
    // still names the surface.
    Shrink::Drop(Col::Surface),
    Shrink::Branches,
    Shrink::Drop(Col::Project),
    Shrink::Drop(Col::Cpu),
    Shrink::ContextDelta,
    Shrink::ContextMeter,
    Shrink::LastTool,
    Shrink::AgentNarrow,
    Shrink::Drop(Col::Model),
    Shrink::Drop(Col::Context),
    Shrink::StateWord,
    Shrink::Drop(Col::Last),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StateMode {
    /// The mark, the word and its [`state_age`] in this many cells, kept
    /// also while no row has one: a lone session's turns move no column.
    Age(usize),
    Mark,
}

impl StateMode {
    pub(super) fn width(self) -> usize {
        match self {
            // The mark, and the longest word that has an age beside it.
            Self::Age(cells) => 2 + 7 + 1 + cells,
            Self::Mark => 1,
        }
    }

    /// The cells of its time, beside what the longest word alone takes.
    pub(super) fn time(self) -> usize {
        self.width().saturating_sub(tw("‖ suspended"))
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct CtxMode {
    pub(super) meter: bool,
    pub(super) delta: bool,
}

#[derive(Clone, Debug)]
pub(super) struct ColumnPlan {
    pub(super) cols: Vec<(Col, usize)>,
    pub(super) state: StateMode,
    pub(super) ctx: CtxMode,
    pub(super) tool: bool,
    /// The cells of LAST's age.
    pub(super) last_age: usize,
    /// The folders that PROJECT tells apart.
    pub(super) folders: Folders,
    /// Cells between two columns: [`GAP`] plus the layout's spacing.
    pub(super) gap: usize,
    pub(super) hour: Option<timeline::Timeline>,
}

impl ColumnPlan {
    /// Resize a visible column. A dropped column stays dropped.
    fn resize(&mut self, col: Col, cells: usize) {
        if let Some((_, w)) = self.cols.iter_mut().find(|(c, _)| *c == col) {
            *w = cells;
        }
    }

    fn set_state(&mut self, state: StateMode) {
        self.state = state;
        self.resize(Col::State, state.width());
    }

    fn shrink(&mut self, inner: usize, content: &Content) {
        for step in SHRINK_ORDER {
            let excess = self.end().saturating_sub(inner);
            // A longer state age or a wider reading should not displace
            // another column. Borrow the extra cells from the name while
            // the reading is visible, up to the usual limit for narrowing it.
            let readings = self.width(Col::Cpu).saturating_sub(CPU_BASE)
                + self.width(Col::Mem).saturating_sub(MEM_BASE);
            if excess <= self.state.time() + readings.min(AGENT_BASE - AGENT_NARROW) {
                if excess > 0 {
                    self.resize(Col::Agent, self.width(Col::Agent) - excess);
                }
                return;
            }
            match step {
                Shrink::Drop(col) => {
                    self.cols.retain(|(c, _)| *c != col);
                    if matches!(col, Col::Pid | Col::Up)
                        && self.width(Col::Pid) == 0
                        && self.width(Col::Up) == 0
                    {
                        self.resize(Col::Agent, AGENT_BASE);
                    }
                }
                Shrink::Branches => self.resize(Col::Project, content.paths()),
                Shrink::ContextDelta => {
                    self.ctx.delta = false;
                    self.resize(Col::Context, ctx_width(self.ctx));
                }
                Shrink::ContextMeter => {
                    self.ctx.meter = false;
                    self.resize(Col::Context, ctx_width(self.ctx));
                }
                Shrink::LastTool => {
                    self.tool = false;
                    self.resize(Col::Last, self.last_age);
                }
                Shrink::AgentNarrow => {
                    self.resize(
                        Col::Agent,
                        self.width(Col::Agent)
                            .saturating_sub(excess)
                            .max(AGENT_NARROW),
                    );
                }
                Shrink::StateWord => self.set_state(StateMode::Mark),
            }
        }
        // Only the mark and name remain.
        let excess = self.end().saturating_sub(inner);
        self.resize(
            Col::Agent,
            self.width(Col::Agent).saturating_sub(excess).max(1),
        );
    }

    fn grow(&mut self, inner: usize, content: &Content) {
        let mut spare = inner.saturating_sub(self.end());
        if spare == 0 {
            return;
        }
        let name = self.width(Col::Agent);
        let path = self.width(Col::Project);
        let path_need = if path == 0 {
            0
        } else {
            content.project.saturating_sub(path)
        };
        let (agent, project) = share_names(spare, content.agent.saturating_sub(name), path_need);
        self.resize(Col::Agent, name + agent);
        self.resize(Col::Project, path + project);
        spare -= agent + project;

        let mut extend = |col, goal: usize| {
            if let Some((_, w)) = self.cols.iter_mut().find(|(c, _)| *c == col) {
                let extra = goal.saturating_sub(*w).min(spare);
                *w += extra;
                spare -= extra;
            }
        };
        if self.tool {
            extend(Col::Last, self.last_age + 2 + content.tool);
        }
        extend(Col::Model, content.model);
        extend(Col::Project, content.branch);
    }

    pub(super) fn width(&self, col: Col) -> usize {
        self.cols
            .iter()
            .find(|(c, _)| *c == col)
            .map_or(0, |(_, w)| *w)
    }

    /// Where a visible column starts and how wide it is.
    pub(super) fn span(&self, col: Col) -> Option<(usize, usize)> {
        let mut x = 0;
        for (index, &(c, w)) in self.cols.iter().enumerate() {
            if index > 0 {
                x += self.gap;
            }
            if c == col {
                return Some((x, w));
            }
            x += w;
        }
        None
    }

    /// The cell just past the last column.
    pub(super) fn end(&self) -> usize {
        let cells: usize = self.cols.iter().map(|&(_, w)| w).sum();
        cells + self.gap * self.cols.len().saturating_sub(1)
    }
}

/// Spare cells for AGENT and PROJECT, three parts to two, rounding in
/// AGENT's favour. What one does not need goes to the other.
fn share_names(spare: usize, agent_need: usize, project_need: usize) -> (usize, usize) {
    if agent_need + project_need <= spare {
        return (agent_need, project_need);
    }
    let agent = (spare * 3).div_ceil(5).min(agent_need);
    let project = (spare - agent).min(project_need);
    ((spare - project).min(agent_need), project)
}

pub(super) fn ctx_width(mode: CtxMode) -> usize {
    10 + 6 * (usize::from(mode.meter) + usize::from(mode.delta))
}

/// Widest visible values. Empty columns take no space.
#[derive(Default)]
struct Content {
    state_age: usize,
    agent: usize,
    project: usize,
    own: usize,
    folders: Folders,
    branch: usize,
    surface: usize,
    model: usize,
    tool: usize,
    last: usize,
    up: usize,
    pid: usize,
    has_context: bool,
    ctx: CtxMode,
    cpu: usize,
    mem: usize,
}

impl Content {
    fn measure(view: &View<'_>, ctx: &ViewContext) -> Self {
        let mut content = Self::default();
        for row in &view.rows {
            match row {
                Row::Agent(row) => content.measure_agent(view, ctx, row),
                Row::Group(group) => {
                    // A group lists all its shared hosts, including the
                    // ones that spill onto their own lines.
                    for host in &group.hosts {
                        content.cpu = content.cpu.max(CPU_BASE);
                        content.measure_process(host.pid, view.host(*host).usage);
                    }
                }
                Row::Host(..) | Row::Gap => {}
            }
        }
        content
    }

    fn measure_agent(&mut self, view: &View<'_>, ctx: &ViewContext, row: &AgentRow) {
        let agent = &view.s.agents[row.index];
        if let Some(ms) = view.state_age(row.index) {
            self.state_age = self.state_age.max(tw(&state_age(ms)));
        }
        self.agent = self
            .agent
            .max(tw(&tree_prefix(row)) + tw(&agent_name_text(agent, row.depth)));
        if let Some(surface) = view.row_surface(row.index) {
            self.surface = self.surface.max(tw(surface));
        }
        if row.depth == 0
            && let Some([named, own]) = paths(agent, ctx)
        {
            let cells = tw(&named);
            self.project = self.project.max(cells);
            self.own = self.own.max(tw(&own));
            if let Some(branch) = &agent.branch {
                self.branch = self.branch.max(cells + 1 + tw(&clean(branch)));
            }
            self.folders.put([named, own], agent.branch.as_deref());
        }
        if let Some(model) = &agent.model {
            self.model = self.model.max(tw(&model_text(agent, model)));
        }
        let context = agent.usage.context_tokens.is_some();
        let output = agent.usage.output_since_start.is_some_and(|n| n > 0);
        self.has_context |= context || output || agent.shared_with.is_some();
        // A delta alone fits beside the dash for an unknown context.
        self.ctx.delta |= context && output;
        self.ctx.meter |= context && agent.usage.context_capacity.is_some_and(|c| c > 0);

        let elapsed = |at| view.at_ms.saturating_sub(at);
        let did = did_last(agent);
        if agent.last_activity_ms.is_some() || did.is_some() {
            self.last = self
                .last
                .max(age_cells(agent.last_activity_ms.map(elapsed)));
        }
        if let Some(did) = did {
            self.tool = self.tool.max(tw(&did));
        }
        if let Some(at) = agent.started_at_ms {
            self.up = self.up.max(age_cells([elapsed(at)]));
        }

        if let Owned::Own(resource) = view.owned(row.index) {
            self.measure_process(agent.owner.pid, resource);
        }
    }

    fn measure_process(&mut self, pid: u32, resource: Option<&ResourceUsage>) {
        self.pid = self.pid.max(pid.to_string().len());
        if let Some(r) = resource {
            let digits = r.cpu_percent.map_or(0, |cpu| percent(cpu).len());
            self.cpu = self.cpu.max(CPU_SPARK + 1 + digits.max(CPU_DIGITS));
            self.mem = self.mem.max(bytes(r.rss_bytes).len().max(MEM_BASE));
        }
    }

    /// PROJECT's cells for its paths. A worktree can go by its own.
    fn paths(&self) -> usize {
        self.own.clamp(7, PROJECT_MAX)
    }

    fn natural(&self, gap: usize) -> ColumnPlan {
        let state = StateMode::Age(self.state_age.max(3));
        let tool = self.tool > 0;
        let last = self.last + if tool { 2 + self.tool.clamp(4, 11) } else { 0 };
        // Reserve extra room for a long name while PID or UP is present.
        let agent = if self.pid > 0 || self.up > 0 {
            self.agent.clamp(AGENT_BASE, 28)
        } else {
            AGENT_BASE
        };
        let width = |col| match col {
            Col::State => Some(state.width()),
            Col::Surface => (self.surface > 0).then_some(self.surface.max(4)),
            Col::Agent => Some(agent),
            Col::Project => (self.project > 0).then(|| match self.paths() {
                PROJECT_MAX => PROJECT_MAX,
                // Room for the branches too, or they would leave where a
                // wider table gets another column.
                short => short.max(self.folders.least(PROJECT_MAX)),
            }),
            // Room for a 13-cell model, the separator and a compact effort.
            Col::Model => (self.model > 0).then_some(self.model.clamp(5, 19)),
            Col::Context => self.has_context.then(|| ctx_width(self.ctx)),
            Col::Last => (last > 0).then_some(last),
            Col::Up => (self.up > 0).then_some(self.up),
            Col::Cpu => (self.cpu > 0).then_some(self.cpu),
            Col::Mem => (self.mem > 0).then_some(self.mem),
            Col::Pid => (self.pid > 0).then_some(self.pid.max(3)),
            Col::Hour | Col::Worked | Col::Waited | Col::Wrote => None,
        };
        ColumnPlan {
            cols: COLUMN_ORDER
                .into_iter()
                .filter_map(|col| width(col).map(|w| (col, w)))
                .collect(),
            state,
            ctx: self.ctx,
            tool,
            last_age: self.last.max(AGE_MIN),
            folders: Folders::default(),
            gap,
            hour: None,
        }
    }
}

/// The table's columns at `inner` cells with `spacing` extra cells per gap.
/// The table gives up width by [`SHRINK_ORDER`] until the rest fits at its
/// natural widths. Spare cells then go to AGENT and PROJECT, three parts to
/// two, up to their longest value, then to the tool, model and branches.
pub(super) fn plan_columns(
    view: &View<'_>,
    ctx: &ViewContext,
    inner: usize,
    spacing: usize,
) -> ColumnPlan {
    let content = Content::measure(view, ctx);
    let mut plan = content.natural(GAP + spacing);
    // Give a long effort its last few cells only after every column fits.
    let model = content.model.min(24);
    let extra = model.saturating_sub(plan.width(Col::Model));
    if extra > 0 && plan.end() + extra <= inner {
        plan.resize(Col::Model, model);
    }
    plan.shrink(inner, &content);
    plan.grow(inner, &content);
    plan.folders = content.folders;
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spare_cells_go_three_to_two_then_to_the_name_that_still_needs_them() {
        assert_eq!(share_names(1, 20, 20), (1, 0));
        assert_eq!(share_names(10, 20, 20), (6, 4));
        assert_eq!(share_names(10, 2, 20), (2, 8));
        assert_eq!(share_names(10, 20, 1), (9, 1));
        assert_eq!(share_names(30, 10, 5), (10, 5));
        assert_eq!(share_names(0, 10, 5), (0, 0));
    }
}
