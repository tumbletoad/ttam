//! Time with one or several sessions in the same state during the last hour.

use super::{
    SPARK,
    text::{Seg, seg},
    theme::{Role, Theme},
};

pub(super) const HOUR_MS: u64 = 60 * 60 * 1000;

/// A known transition leaves before the next interval starts. A session
/// seen for the last time still counts at that instant.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Edge {
    Left,
    Began,
    LastSeen,
}

#[derive(Default)]
pub(super) struct Intervals(Vec<(u64, Edge)>);

#[derive(Clone, Debug)]
pub(super) struct Concurrent {
    pub(super) any: u64,
    pub(super) together: u64,
    /// Most sessions at once in each cell, oldest first.
    pub(super) peaks: Vec<usize>,
}

impl Intervals {
    /// Both ends are already clipped to the hour. An interval can have
    /// zero length only when it was seen just at its last scan.
    pub(super) fn add(&mut self, from: u64, to: u64, last: bool) {
        let edge = if last { Edge::LastSeen } else { Edge::Left };
        self.0.extend([(from, Edge::Began), (to, edge)]);
    }

    pub(super) fn measure(self, end: u64, cells: usize) -> Concurrent {
        let Self(mut changes) = self;
        changes.sort_unstable();
        let mut time = Concurrent {
            any: 0,
            together: 0,
            peaks: vec![0; cells],
        };
        // Inverse of the timeline's cell boundaries. Each millisecond
        // belongs to exactly one cell, even when the hour divides unevenly.
        let cell = |at: u64| {
            let offset = HOUR_MS - (end - at);
            ((offset * cells as u64 / HOUR_MS) as usize).min(cells - 1)
        };
        let mut previous = 0;
        let mut active = 0;
        for (at, change) in changes {
            let elapsed = at - previous;
            if active > 0 && elapsed > 0 {
                time.any += elapsed;
                if active > 1 {
                    time.together += elapsed;
                }
                for peak in &mut time.peaks[cell(previous)..=cell(at - 1)] {
                    *peak = (*peak).max(active);
                }
            }
            match change {
                Edge::Left => active -= 1,
                Edge::Began => active += 1,
                Edge::LastSeen => {
                    let peak = &mut time.peaks[cell(at)];
                    *peak = (*peak).max(active);
                    active -= 1;
                }
            }
            previous = at;
        }
        time
    }
}

impl Concurrent {
    pub(super) fn peak(&self) -> usize {
        self.peaks.iter().copied().max().unwrap_or(0)
    }

    /// One peak per cell of the strip, or the largest in a group of minutes.
    pub(super) fn bars(&self, group: usize, color: Role, t: Theme) -> impl Iterator<Item = Seg> {
        let peak = self.peak();
        self.peaks.chunks_exact(group).map(move |counts| {
            let count = counts.iter().copied().max().unwrap_or(0);
            let (level, role) = if count == 0 {
                (0, Role::Track)
            } else {
                // A short spell must remain visible even beside a high peak.
                ((count * (SPARK.len() - 1) / peak).max(1), color)
            };
            seg(SPARK[level].to_string(), t.s(role))
        })
    }
}
