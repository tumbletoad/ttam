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
    pub fn from_name(name: &str) -> Option<Pane> {
        Pane::ALL.into_iter().find(|pane| pane.name() == name)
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
    /// Panes from top to bottom.
    pub order: [Pane; 7],
    /// Panes kept longest first when the terminal is too short.
    pub priority: [Pane; 7],
    /// Terminal width from which the cards below share a row in two columns.
    pub two_columns_width: u16,
    /// Terminal width from which they may use three columns.
    pub three_columns_width: u16,
    /// Stack HELPERS and COVERAGE in one column next to EVENTS when there is
    /// room.
    pub stack_helpers_coverage: bool,
    /// Extra spaces in every horizontal gap between columns and between the
    /// items of the top bar, within [`SPACING`].
    pub spacing: u8,
}

impl Default for LayoutSettings {
    fn default() -> Self {
        Self {
            panes: Panes::default(),
            order: Pane::ALL,
            priority: [
                Pane::Agents,
                Pane::Plan,
                Pane::Resources,
                Pane::Events,
                Pane::Details,
                Pane::Helpers,
                Pane::Coverage,
            ],
            two_columns_width: 110,
            three_columns_width: 240,
            stack_helpers_coverage: true,
            spacing: 1,
        }
    }
}

/// The accepted values of `layout.spacing`.
pub const SPACING: std::ops::RangeInclusive<i64> = 0..=2;
/// The smallest and largest accepted column thresholds.
pub const COLUMN_WIDTHS: std::ops::RangeInclusive<i64> = 40..=1000;
