//! Which panes the dashboard has room for, and how tall each of them is.

use super::{COVERAGE_MAX, EVENTS_MAX, HELPERS_MAX, view::View};
use crate::config::{LayoutSettings, Pane};
use ratatui::layout::Size;

/// The smallest and the full size of each pane that can show, by
/// `Pane as usize`: the lines of PLAN, AGENTS and DETAILS and the events of
/// EVENTS or processes of RESOURCES. HELPERS and COVERAGE are as tall as their lines.
pub(super) type Ranges = [Option<(u16, u16)>; Pane::ALL.len()];

/// The size each pane gets of its range. `None` leaves it out.
pub(super) type Sizes = [Option<u16>; Pane::ALL.len()];

/// The part of the window between its two bars, and what wants to stand in it.
pub(super) struct Room<'a> {
    pub(super) view: &'a View<'a>,
    pub(super) layout: &'a LayoutSettings,
    pub(super) size: Size,
    pub(super) ranges: Ranges,
    pub(super) timeline: bool,
}

/// The panes from top to bottom, and the lines that were left for decoration.
pub(super) struct Arrangement {
    pub(super) slots: Vec<Slot>,
    /// Rules between PLAN's blocks.
    pub(super) rules: bool,
    /// A line under the summary bar.
    pub(super) header_gap: bool,
    /// Lines between the table's groups.
    pub(super) gaps: bool,
}

impl Room<'_> {
    /// Reserve a usable minimum for each pane first. Then give the remaining
    /// rows to panes in priority order, charging shared rows only once.
    pub(super) fn sizes(&self, focus_resources: bool) -> Sizes {
        let mut sizes: Sizes = [None; Pane::ALL.len()];
        let agents = Pane::Agents as usize;
        let resources = Pane::Resources as usize;
        sizes[agents] = self.ranges[agents].map(|(least, _)| least);
        if focus_resources && let Some((least, full)) = self.ranges[resources] {
            self.grow(&mut sizes, resources, least, full);
        }
        let priority = self.layout.priority.map(|pane| pane as usize);
        for pane in priority {
            if sizes[pane].is_none()
                && let Some((least, full)) = self.ranges[pane]
            {
                // Reserve up to three process rows together with the graph headings.
                let wanted = if pane == resources { full } else { least };
                self.grow(&mut sizes, pane, least, wanted);
            }
        }
        for pane in priority {
            if let (Some(least), Some((_, full))) = (sizes[pane], self.ranges[pane]) {
                self.grow(&mut sizes, pane, least, full);
            }
        }
        sizes
    }

    fn grow(&self, sizes: &mut Sizes, pane: usize, least: u16, full: u16) {
        if sizes[pane] == Some(full) {
            return;
        }
        let over = |size| {
            let mut trial = *sizes;
            trial[pane] = Some(size);
            total(&self.slots(&trial)).saturating_sub(self.size.height)
        };
        if let Some(size) = largest(least, full, over) {
            sizes[pane] = Some(size);
        }
    }

    /// The panes `sizes` admits, in configured order. Adjacent EVENTS, RESOURCES, HELPERS
    /// and COVERAGE share rows of cards.
    fn slots(&self, sizes: &Sizes) -> Vec<Slot> {
        let Self {
            view, layout, size, ..
        } = self;
        let columns = if size.width >= layout.three_columns_width {
            3
        } else if size.width >= layout.two_columns_width {
            2
        } else {
            1
        };
        let stack = layout.stack_helpers_coverage;
        let mut slots = Vec::new();
        let mut run = Vec::new();
        for pane in layout.order {
            let Some(size) = sizes[pane as usize] else {
                continue;
            };
            let slot = match pane {
                Pane::Events => {
                    run.push(CardKind::Events(size.into()));
                    continue;
                }
                // Leave room for both metrics and a recognisable process name.
                Pane::Resources
                    if (columns == 2 && self.size.width < 80)
                        || (columns == 3 && self.size.width < 110) =>
                {
                    Slot::Cards(vec![CardRow::new(
                        view,
                        vec![vec![CardKind::Resources(size.into())]],
                    )])
                }
                Pane::Resources => {
                    run.push(CardKind::Resources(size.into()));
                    continue;
                }
                Pane::Helpers => {
                    run.push(CardKind::Helpers);
                    continue;
                }
                Pane::Coverage => {
                    run.push(CardKind::Coverage);
                    continue;
                }
                Pane::Plan => Slot::Plan(size),
                Pane::Agents => Slot::Agents(size),
                Pane::Details => Slot::Details(size),
            };
            if !run.is_empty() {
                let rows = card_rows(view, &std::mem::take(&mut run), columns, stack);
                slots.push(Slot::Cards(rows));
            }
            slots.push(slot);
        }
        if !run.is_empty() {
            slots.push(Slot::Cards(card_rows(view, &run, columns, stack)));
        }
        slots
    }

    /// Give the lines that `sizes` leave to decoration, with `plan_rules`
    /// lines between PLAN's blocks, and then to more of the same panes.
    pub(super) fn arrange(&self, sizes: &Sizes, plan_rules: u16) -> Arrangement {
        let height = self.size.height;
        let mut slots = self.slots(sizes);
        // The timeline reserves group gaps first. The line under the bar and the gaps between
        // groups wait for a whole table: a pane of lower priority that splits a
        // row of cards can leave lines beside a table that is cut.
        let agents = Pane::Agents as usize;
        let whole = sizes[agents] == self.ranges[agents].map(|(_, full)| full);
        let mut spare = height.saturating_sub(total(&slots));
        let mut spend = |lines: u16, wanted: bool| {
            let fits = wanted && lines <= spare;
            spare -= if fits { lines } else { 0 };
            fits
        };
        let between = self.view.groups().saturating_sub(1) as u16;
        let priority_gaps = spend(between, self.timeline && whole && between > 0);
        let rules = spend(plan_rules, sizes[Pane::Plan as usize].is_some());
        let header_gap = spend(1, whole);
        let gaps = priority_gaps || spend(between, whole && between > 0 && height >= 28);
        for slot in &mut slots {
            match slot {
                Slot::Plan(h) if rules => *h += plan_rules,
                Slot::Agents(h) if gaps => *h += between,
                _ => {}
            }
        }
        self.fill(&mut slots, spare);
        Arrangement {
            slots,
            rules,
            header_gap,
            gaps,
        }
    }

    /// Give the `spare` lines, where there are more than two, to older events,
    /// and what is left to the bottom pane, so that no blank lines stand above
    /// the footer, unless the bottom pane is PLAN, which does not grow.
    fn fill(&self, slots: &mut [Slot], mut spare: u16) {
        let available = self.view.s.events.len().min(EVENTS_MAX);
        if spare > 2 {
            for row in card_rows_of(slots) {
                grow_events(self.view, row, &mut spare, available);
            }
        }
        match slots.last_mut() {
            Some(Slot::Cards(rows)) => {
                if let Some(row) = rows.last_mut() {
                    row.height += spare;
                }
            }
            Some(Slot::Agents(h) | Slot::Details(h)) => *h += spare,
            Some(Slot::Plan(_)) | None => {}
        }
        // An EVENTS card taller than its events, next to a taller card or at
        // the bottom, fills its lines with older events.
        for row in card_rows_of(slots) {
            let lines = (row.height as usize).saturating_sub(2);
            for column in &mut row.columns {
                if let [CardKind::Events(shown)] = column.as_mut_slice() {
                    *shown = available.min(lines).max(*shown);
                }
            }
        }
    }
}

fn card_rows_of(slots: &mut [Slot]) -> impl Iterator<Item = &mut CardRow> {
    slots
        .iter_mut()
        .filter_map(|slot| match slot {
            Slot::Cards(rows) => Some(rows),
            _ => None,
        })
        .flatten()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CardKind {
    Events(usize),
    Resources(usize),
    Helpers,
    Coverage,
}

/// One row of cards. Each column holds one card, or HELPERS over COVERAGE
/// when they are stacked.
#[derive(Clone, Debug)]
pub(super) struct CardRow {
    pub(super) columns: Vec<Vec<CardKind>>,
    pub(super) height: u16,
}

impl CardRow {
    /// Resource graphs need more space than prose. When RESOURCES is
    /// absent, keep the wider column for EVENTS.
    pub(super) fn weights(&self) -> Vec<u16> {
        let resources = self
            .columns
            .iter()
            .any(|c| matches!(c[..], [CardKind::Resources(_)]));
        self.columns
            .iter()
            .map(|column| match column[..] {
                [CardKind::Resources(_)] => 5,
                [CardKind::Events(_)] => 3,
                _ if resources && self.columns.len() == 2 => 3,
                _ => 2,
            })
            .collect()
    }

    fn new(view: &View<'_>, columns: Vec<Vec<CardKind>>) -> Self {
        Self {
            height: row_height(view, &columns),
            columns,
        }
    }
}

pub(super) fn card_height(view: &View<'_>, kind: CardKind) -> u16 {
    let s = view.s;
    let lines = match kind {
        CardKind::Events(shown) => shown.max(1),
        CardKind::Resources(shown) => shown + 1,
        CardKind::Helpers => {
            s.helpers.len().min(HELPERS_MAX) + usize::from(s.helpers.len() > HELPERS_MAX)
        }
        CardKind::Coverage => {
            1 + s.diagnostics.len().min(COVERAGE_MAX)
                + usize::from(s.diagnostics.len() > COVERAGE_MAX)
        }
    };
    lines as u16 + 2
}

fn row_height(view: &View<'_>, columns: &[Vec<CardKind>]) -> u16 {
    columns
        .iter()
        .map(|column| column.iter().map(|&kind| card_height(view, kind)).sum())
        .max()
        .unwrap_or(0)
}

/// Rows for a run of adjacent card panes. With `stack`, HELPERS and COVERAGE
/// share one column, next to EVENTS when there is room for two columns.
fn card_rows(view: &View<'_>, kinds: &[CardKind], columns: usize, stack: bool) -> Vec<CardRow> {
    let is_side = |kind: &CardKind| matches!(kind, CardKind::Helpers | CardKind::Coverage);
    let side: Vec<CardKind> = kinds.iter().copied().filter(is_side).collect();
    let stack = stack && side.len() == 2 && (columns >= 2 || kinds.len() == 2);
    let mut groups = Vec::new();
    let mut grouped = false;
    for kind in kinds {
        if stack && is_side(kind) {
            if !grouped {
                groups.push(side.clone());
                grouped = true;
            }
        } else {
            groups.push(vec![*kind]);
        }
    }
    groups
        .chunks(columns)
        .map(|chunk| CardRow::new(view, chunk.to_vec()))
        .collect()
}

/// One block of the dashboard, top to bottom, with its height.
pub(super) enum Slot {
    Plan(u16),
    Agents(u16),
    Details(u16),
    Cards(Vec<CardRow>),
}

impl Slot {
    fn height(&self) -> u16 {
        match self {
            Slot::Plan(h) | Slot::Agents(h) | Slot::Details(h) => *h,
            Slot::Cards(rows) => rows
                .iter()
                .map(|row| row.height)
                .fold(0, u16::saturating_add),
        }
    }
}

fn total(slots: &[Slot]) -> u16 {
    slots.iter().map(Slot::height).fold(0, u16::saturating_add)
}

/// The largest size from `full` down to `least` that is no line `over`. A pane
/// gives up at least one of its size for each line too many.
fn largest(least: u16, full: u16, over: impl Fn(u16) -> u16) -> Option<u16> {
    let mut size = full;
    loop {
        match over(size) {
            0 => return Some(size),
            lines => size = size.checked_sub(lines).filter(|&size| size >= least)?,
        }
    }
}

/// Show more events in a row's EVENTS card while `spare` lines allow.
fn grow_events(view: &View<'_>, row: &mut CardRow, spare: &mut u16, available: usize) {
    for column in 0..row.columns.len() {
        let [CardKind::Events(shown)] = row.columns[column][..] else {
            continue;
        };
        let mut more = available.saturating_sub(shown);
        while more > 0 {
            let mut columns = row.columns.clone();
            columns[column] = vec![CardKind::Events(shown + more)];
            let new_height = row_height(view, &columns);
            let extra = new_height.saturating_sub(row.height);
            if extra <= *spare {
                *spare -= extra;
                row.height = row.height.max(new_height);
                row.columns = columns;
                break;
            }
            more -= 1;
        }
    }
}
