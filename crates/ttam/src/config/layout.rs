/// The panes of the live view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Pane {
    /// Account usage (the PLAN card).
    Plan,
    /// The session table.
    Agents,
    Details,
    Events,
    Resources,
    Helpers,
    Coverage,
}

impl Pane {
    pub const ALL: [Pane; 7] = [
        Pane::Plan,
        Pane::Agents,
        Pane::Details,
        Pane::Events,
        Pane::Resources,
        Pane::Helpers,
        Pane::Coverage,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Pane::Plan => "plan",
            Pane::Agents => "agents",
            Pane::Details => "details",
            Pane::Events => "events",
            Pane::Resources => "resources",
            Pane::Helpers => "helpers",
            Pane::Coverage => "coverage",
        }
    }
}

/// Which panes are shown. The agents pane is always shown. DETAILS has no
/// switch: the live view shows it while a session is selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Panes {
    pub plan: bool,
    pub events: bool,
    pub resources: bool,
    pub helpers: bool,
    pub coverage: bool,
}

impl Default for Panes {
    fn default() -> Self {
        Self {
            plan: true,
            events: true,
            resources: true,
            helpers: false,
            coverage: false,
        }
    }
}

impl Panes {
    /// Whether a pane with a switch is on. The agents pane is always on, and
    /// DETAILS, which follows the selection, is never on here.
    pub fn shown(&self, pane: Pane) -> bool {
        match pane {
            Pane::Agents => true,
            Pane::Details => false,
            Pane::Plan => self.plan,
            Pane::Events => self.events,
            Pane::Resources => self.resources,
            Pane::Helpers => self.helpers,
            Pane::Coverage => self.coverage,
        }
    }
    /// Show or hide a pane with a switch. The agents pane stays shown and
    /// DETAILS follows the selection.
    pub fn set(&mut self, pane: Pane, shown: bool) {
        match pane {
            Pane::Agents | Pane::Details => {}
            Pane::Plan => self.plan = shown,
            Pane::Events => self.events = shown,
            Pane::Resources => self.resources = shown,
            Pane::Helpers => self.helpers = shown,
            Pane::Coverage => self.coverage = shown,
        }
    }
}

/// The resolved `[panes]` and `[layout]` settings. The live view keeps a copy
/// it can replace at run time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutSettings {
    /// Panes shown at start.
    pub panes: Panes,
    /// Extra spaces in every horizontal gap between columns and between the
    /// items of the top bar, within [`SPACING`].
    pub spacing: u8,
}

impl Default for LayoutSettings {
    fn default() -> Self {
        Self {
            panes: Panes::default(),
            spacing: 1,
        }
    }
}

/// The accepted values of `layout.spacing`.
pub const SPACING: std::ops::RangeInclusive<i64> = 0..=2;
