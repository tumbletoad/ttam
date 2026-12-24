//! The line of each group in the session table: its heading, the usage of its
//! home's account and the values of its shared host.

use super::cpu_segs;
use crate::ui::{
    columns::{Col, ColumnPlan},
    plan::{
        accounts,
        group::{Form, GroupUsage},
    },
    text::{Align, Seg, bytes, group_title, plural, put, seg, tw, width_of},
    theme::{Role, Theme},
    timeline,
    view::{GroupRow, Row, View},
};
use ratatui::{buffer::Buffer, style::Style};
use std::collections::HashMap;
use ttam_core::model::{ProcessKey, Provider};

/// `▍CODEX · codex-work   4 sessions · 1 subagent`, the counts only with
/// `sessions` and the subagents only with `subagents` too.
pub(in crate::ui) fn group_heading(
    group: &GroupRow,
    sessions: bool,
    subagents: bool,
    t: Theme,
) -> Vec<Seg> {
    let mut left = group_title_segs(group.provider, &group.profile, t);
    if !sessions {
        return left;
    }
    left.push(seg("   ", Style::default()));
    left.push(seg(
        plural(group.sessions, "session", "sessions"),
        t.s(Role::Dim),
    ));
    if subagents && group.subagents > 0 {
        left.push(seg(" · ", t.s(Role::Dim)));
        left.push(seg(
            plural(group.subagents, "subagent", "subagents"),
            t.s(Role::Dim),
        ));
    }
    left
}

/// The line of every group in one frame.
pub(super) struct GroupLines<'a> {
    view: &'a View<'a>,
    plan: &'a ColumnPlan,
    theme: Theme,
    lefts: HashMap<&'a str, GroupLeft>,
    /// The cells before the totals of the hour.
    width: usize,
    /// WORKED, WAITED and WROTE by home, where they have cells of their own.
    totals: Option<&'a HashMap<String, [Seg; 3]>>,
}

impl<'a> GroupLines<'a> {
    pub(super) fn new(
        view: &'a View<'a>,
        plan: &'a ColumnPlan,
        width: usize,
        at_ms: u64,
        theme: Theme,
    ) -> Self {
        // Beside none of its values, a host's label says least.
        let labels_go = HOST_COLUMNS.iter().all(|&col| plan.span(col).is_none());
        let lines = |width, totals| Self {
            view,
            plan,
            theme,
            lefts: group_lefts(view, plan, (width, labels_go), at_ms, theme),
            width,
            totals,
        };
        // In a window with WROTE the totals of a group's hour stand under WORKED,
        // WAITED and WROTE. They take no line's room where the table has CPU, MEM
        // or PID, before which a shared host's line ends. Else they need whole
        // lines beside them.
        let hour = plan.hour.as_ref().map(|hour| &hour.groups);
        let before = plan.span(Col::Wrote).and(plan.span(Col::Worked));
        before
            .map(|(x, _)| lines(x.saturating_sub(plan.gap), hour))
            .filter(|beside| !labels_go || beside.are_whole())
            .unwrap_or_else(|| lines(width, None))
    }

    /// Whether every line has its heading, its usage with the reset and its
    /// shared host's label.
    fn are_whole(&self) -> bool {
        group_rows(self.view).all(|group| {
            let (left, host) = self.parts(group);
            let segs = left.segs.clone();
            let placed = host_line(self.view, segs, host, self.plan, self.width, self.theme);
            let cells = |piece| {
                let placed = placed.iter().find(|placed| placed.piece == piece);
                placed.map_or(0, |placed| placed.width)
            };
            let labelled = group.hosts.is_empty() || cells(Piece::Label) > 0;
            left.whole && labelled && cells(Piece::Title) >= width_of(&left.segs)
        })
    }

    /// A group's left part, and the shared host whose values stand after it.
    fn parts(&self, group: &GroupRow) -> (&GroupLeft, (Provider, Option<ProcessKey>)) {
        let left = &self.lefts[group.home_id.as_str()];
        let host = group.hosts.first().copied().filter(|_| left.label);
        (left, (group.provider, host))
    }

    /// Draw a group's line, and say whether it has the usage of its account.
    pub(super) fn draw(
        &self,
        buf: &mut Buffer,
        (x, y, width): (u16, u16, usize),
        group: &GroupRow,
    ) -> bool {
        let (left, host) = self.parts(group);
        self.draw_host(buf, (x, y), left.segs.clone(), host);
        let rest = x + self.width as u16;
        put(buf, rest, y, width - self.width, vec![], Align::Left);
        let totals = self.totals.and_then(|totals| totals.get(&group.home_id));
        let columns = timeline::Timeline::TOTALS.into_iter();
        for (col, total) in columns.zip(totals.into_iter().flatten()) {
            if let Some((column, width)) = self.plan.span(col) {
                let x = x + column as u16;
                put(buf, x, y, width, vec![total.clone()], Align::Right);
            }
        }
        left.usage
    }

    /// A shared host's line: `left` from the start, then the host's CPU, memory
    /// and PID in the table's own CPU, MEM and PID columns, aligned like a
    /// session row's. `host · 3 threads` sits in the free cells just left of the
    /// first of those columns, with the PID after `host` when the PID column is
    /// not shown. The thread count goes first when `left` needs the room.
    /// Without any of those columns `host PID · 3 threads` ends at the table's
    /// last column, where the title and the usage leave room for it.
    pub(super) fn draw_host(
        &self,
        buf: &mut Buffer,
        (x, y): (u16, u16),
        left: Vec<Seg>,
        host: (Provider, Option<ProcessKey>),
    ) {
        // Blank the line first: the pieces below leave cells between them.
        put(buf, x, y, self.width, vec![], Align::Left);
        for placed in host_line(self.view, left, host, self.plan, self.width, self.theme) {
            let x = x + placed.x as u16;
            put(buf, x, y, placed.width, placed.segs, placed.align);
        }
    }
}

fn group_rows<'v>(view: &'v View<'_>) -> impl Iterator<Item = &'v GroupRow> {
    view.rows.iter().filter_map(|row| match row {
        Row::Group(group) => Some(group),
        _ => None,
    })
}

/// What a shared host's line does without where it has no room for all.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HostLine {
    Whole,
    NoLabel,
    NoUsage,
}

/// A group line's part before its host's label.
#[derive(Clone)]
struct GroupLeft {
    segs: Vec<Seg>,
    /// It has the usage of its home's account.
    usage: bool,
    /// It has that, if any, with the time until the reset.
    whole: bool,
    /// The label of its shared host stands after it, where there is room.
    label: bool,
}

/// Each group line's left part by home: its heading and the usage of its
/// home's account, at one column for every line. A line fits
/// where it ends within its room; a shared host narrows that room below
/// `width`. Try to keep labels and session counts whole. Where an account
/// warning competes with a shared host, try shorter headings first. If host
/// lines still cannot fit, they lose their labels where `labels_go`, and else
/// their usage, which stays on the other lines. Only a visible account
/// warning justifies narrowing the gaps.
fn group_lefts<'v>(
    view: &'v View<'_>,
    plan: &ColumnPlan,
    (width, labels_go): (usize, bool),
    at_ms: u64,
    t: Theme,
) -> HashMap<&'v str, GroupLeft> {
    let groups: Vec<&GroupRow> = group_rows(view).collect();
    let heading =
        |group: &GroupRow, form: &Form| group_heading(group, form.sessions, form.subagents, t);
    let accounts = accounts(&view.s.account_usage, &view.s.homes);
    let usages: Vec<Option<GroupUsage>> = groups
        .iter()
        .map(|group| {
            let account = accounts
                .iter()
                .find(|a| a.homes.iter().any(|(e, _)| e.home_id == group.home_id))?;
            Some(GroupUsage::of(account, &group.home_id, at_ms, t))
        })
        .collect();
    let widest = usages.iter().flatten().map(GroupUsage::label_width).max();
    let has_account_limit = usages.iter().flatten().any(GroupUsage::account_limited);
    let full = Form {
        sessions: true,
        subagents: true,
        long_cue: true,
        full_state: true,
        reset: true,
        slot: widest.unwrap_or(0).min(20),
        tight: false,
    };
    let mut forms = vec![full];
    let steps: [fn(&mut Form); 4] = [
        |form| form.subagents = false,
        |form| form.long_cue = false,
        |form| form.full_state = false,
        |form| form.reset = false,
    ];
    for step in steps {
        let mut form = forms[forms.len() - 1];
        step(&mut form);
        forms.push(form);
    }
    let whole = forms.len();
    let last = forms[whole - 1];
    forms.extend((8..last.slot).rev().map(|slot| Form { slot, ..last }));
    let names = Form {
        sessions: false,
        ..forms[forms.len() - 1]
    };
    forms.push(names);
    if has_account_limit {
        forms.push(Form {
            tight: true,
            ..names
        });
    }
    let without = |group: &GroupRow, usage: &Option<_>| GroupLeft {
        segs: heading(group, &full),
        usage: false,
        whole: usage.is_none(),
        label: true,
    };
    let lay = |form: &Form, host: HostLine| {
        let headings: Vec<Vec<Seg>> = groups.iter().map(|group| heading(group, form)).collect();
        let gap = if form.tight { 1 } else { 3 };
        let start = headings.iter().map(|h| width_of(h)).max().unwrap_or(0) + gap;
        let mut lines = Vec::new();
        let mut shows_account_limit = false;
        for ((group, mut left), usage) in groups.iter().zip(headings).zip(&usages) {
            if let Some(usage) = usage {
                let room = match host {
                    HostLine::NoLabel => width,
                    HostLine::Whole | HostLine::NoUsage => {
                        title_room(view, group, &left, plan, width, t)
                    }
                };
                let segs = usage.segs(*form, t, room.saturating_sub(start));
                if start + width_of(&segs) <= room {
                    shows_account_limit |= usage.account_limited();
                    left.push(seg(" ".repeat(start - width_of(&left)), Style::default()));
                    left.extend(segs);
                    let left = GroupLeft {
                        segs: left,
                        usage: true,
                        whole: form.reset,
                        label: host != HostLine::NoLabel,
                    };
                    lines.push((group.home_id.as_str(), left));
                    continue;
                }
                if host != HostLine::NoUsage || room == width {
                    return None;
                }
            }
            lines.push((group.home_id.as_str(), without(group, usage)));
        }
        // A note crowded out by a shared host must not lower the threshold
        // for ordinary usage on other lines. It also governs live queries.
        (!form.tight || shows_account_limit).then_some(lines)
    };
    let laid = widest.and_then(|_| {
        // An account warning can cost more or less space than the period it
        // precedes. Try shorter headings before a shared host's line loses
        // anything.
        let all = if has_account_limit {
            &forms[..]
        } else {
            &forms[..whole]
        };
        let first = |forms: &[Form], host| forms.iter().find_map(|form| lay(form, host));
        first(all, HostLine::Whole)
            .or_else(|| first(&forms, HostLine::NoLabel).filter(|_| labels_go))
            .or_else(|| first(&forms, HostLine::NoUsage))
    });
    laid.unwrap_or_else(|| {
        let lines = groups.iter().zip(&usages);
        lines
            .map(|(group, usage)| (group.home_id.as_str(), without(group, usage)))
            .collect()
    })
    .into_iter()
    .collect()
}

/// The cells a group line's `left` part may fill in a table `width` cells
/// wide: up to its shared host's label or first column.
fn title_room(
    view: &View<'_>,
    group: &GroupRow,
    left: &[Seg],
    plan: &ColumnPlan,
    width: usize,
    t: Theme,
) -> usize {
    let host = (group.provider, group.hosts.first().copied());
    host_line(view, left.to_vec(), host, plan, width, t)
        .into_iter()
        .find(|placed| placed.piece == Piece::Title)
        .map_or(0, |placed| placed.width)
}

/// The columns in which a shared host's line has the host's own values.
const HOST_COLUMNS: [Col; 3] = [Col::Cpu, Col::Mem, Col::Pid];

/// What a part of a group's header line or a shared host's line holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ui) enum Piece {
    Title,
    Label,
    Cpu,
    Mem,
    Pid,
}

pub(in crate::ui) struct Placed {
    pub(in crate::ui) piece: Piece,
    x: usize,
    width: usize,
    pub(in crate::ui) segs: Vec<Seg>,
    align: Align,
}

/// The pieces of [`GroupLines::draw_host`] that fit in `width` cells.
pub(in crate::ui) fn host_line(
    view: &View<'_>,
    left: Vec<Seg>,
    (provider, host): (Provider, Option<ProcessKey>),
    plan: &ColumnPlan,
    width: usize,
    t: Theme,
) -> Vec<Placed> {
    let mut pieces: Vec<Placed> = Vec::new();
    let mut label = None;
    if let Some(host) = host {
        let resource = view.host(host).usage;
        let mut column = |piece, col, segs| {
            if let Some((x, width)) = plan.span(col) {
                pieces.push(Placed {
                    piece,
                    x,
                    width,
                    segs,
                    align: Align::Right,
                });
            }
        };
        column(
            Piece::Cpu,
            Col::Cpu,
            match resource {
                Some(r) => cpu_segs(r, provider, plan, t),
                None => vec![seg("—", t.s(Role::Shade))],
            },
        );
        if let Some(r) = resource {
            column(
                Piece::Mem,
                Col::Mem,
                vec![seg(bytes(r.rss_bytes), t.s(Role::Soft))],
            );
        }
        column(
            Piece::Pid,
            Col::Pid,
            vec![seg(host.pid.to_string(), t.s(Role::Faint))],
        );
        let pid = plan.span(Col::Pid);
        // The label ends just left of the first host column, or without any
        // of them at the end of the table's last column.
        let end = match pieces.iter().map(|piece| piece.x).min() {
            Some(anchor) => anchor.saturating_sub(plan.gap),
            None => plan.end().min(width),
        };
        let mut segs = vec![seg("host", t.s(Role::Dim))];
        if pid.is_none() {
            segs.push(seg(format!(" {}", host.pid), t.s(Role::Faint)));
        }
        let threads = view.host(host).threads;
        let note = seg(
            format!(" · {}", plural(threads, "thread", "threads")),
            t.s(Role::Dim),
        );
        // The thread count goes first when the title needs the room.
        if width_of(&left) + 2 + width_of(&segs) + tw(&note.text) <= end {
            segs.push(note);
        }
        // Without room for the label, the title keeps the line, and without
        // host columns the label never cuts the title. A line of its own
        // always shows the label, cut when it must be.
        label = if left.is_empty() {
            let shown = width_of(&segs).min(end);
            Some((end - shown, segs))
        } else if pieces.is_empty() && width_of(&left) + 2 + width_of(&segs) > end {
            None
        } else {
            end.checked_sub(width_of(&segs) + 2)
                .map(|start| (start + 2, segs))
        };
    }
    // The title gives way to the host's label and values, never the other
    // way round.
    let room = match &label {
        Some((start, _)) => start.saturating_sub(2),
        None => pieces
            .iter()
            .map(|piece| piece.x.saturating_sub(1))
            .min()
            .unwrap_or(width),
    };
    if !left.is_empty() {
        pieces.insert(
            0,
            Placed {
                piece: Piece::Title,
                x: 0,
                width: room.min(width),
                segs: left,
                align: Align::Left,
            },
        );
    }
    if let Some((start, segs)) = label {
        let shown = width_of(&segs).min(width - start.min(width));
        pieces.push(Placed {
            piece: Piece::Label,
            x: start,
            width: shown,
            segs,
            align: Align::Left,
        });
    }
    pieces.retain(|placed| placed.x + placed.width <= width);
    pieces
}

/// `▍CODEX · codex-work`: the provider in bold, a named profile in the same hue.
fn group_title_segs(provider: Provider, profile: &str, t: Theme) -> Vec<Seg> {
    let role = t.provider(provider);
    let title = group_title(provider, profile);
    let mut segs = vec![seg("▍", t.s(role))];
    match title.split_once(" · ") {
        Some((base, rest)) => {
            segs.push(seg(base.to_owned(), t.bold(role)));
            segs.push(seg(format!(" · {rest}"), t.s(role)));
        }
        None => segs.push(seg(title, t.bold(role))),
    }
    segs
}
