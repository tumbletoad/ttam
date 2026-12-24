//! The web page's oracle: what the terminal view writes in the top bar, in
//! every cell of the agents table, in PLAN's blocks, and in DETAILS, TIMELINE,
//! PAUSES, PROJECTS, RESOURCES, EVENTS, HELPERS and COVERAGE, and around its confirmation to end a
//! session, for the demo and for invented variants, drawn by the terminal's own functions
//! at a width where nothing is cut, and CONTEXT and LAST in their narrowest
//! forms. The page's tests format the same snapshots and must write the same
//! text in the same roles. Refresh with `TTAM_BLESS=1 cargo test web_cells`.

use super::{
    EVENTS_MAX, LiveUsage, QUIET_AFTER_MS, Versions, ViewContext, blocks,
    cards::{coverage_items, coverage_title, event_segs, helper_segs, sorted_events},
    columns::{COLUMN_ORDER, Col, ColumnPlan, CtxMode, plan_columns},
    dashboard::card_title,
    export, pauses,
    plan::{
        Account, accounts, credit_balance,
        details::{self, Detail},
        group::GroupUsage,
    },
    projects, resources,
    session::detail_sections,
    stale_after,
    summary::summary,
    table::{Piece, cell, column_header, group_heading, host_line},
    text::{
        Align, Seg, age, bytes, cpu_text, gw, line_of, no_sessions, out_tokens, percent, seg,
        short_path, tokens, truncate, tw,
    },
    theme::{Palette, Role, Theme},
    timeline,
    view::{Row, Shown, View},
};
use ratatui::style::Modifier;
use serde_json::{Value, json};
use std::{collections::HashMap, panic, time::Duration};
use ttam_core::demo::{FROZEN_NOW_MS as NOW, HOME, snapshot_at, wide_at};
use ttam_core::model::{
    AccountOutput, AccountUsage, Activity, Agent, EventKind, Liveness, ProcessKey, Provider,
    ResourceUsage, SessionOutput, Snapshot, TurnFailure, UsageWindow, WaitingFor,
};

const FIXTURE: &str = "crates/ttam/tests/fixtures/web/cells.json";
/// Wider than any table the export draws, so no cell is cut.
const UNLIMITED: usize = 100_000;

fn col_id(col: Col) -> &'static str {
    match col {
        Col::State => "state",
        Col::Surface => "surface",
        Col::Agent => "agent",
        Col::Project => "project",
        Col::Model => "model",
        Col::Context => "context",
        Col::Last => "last",
        Col::Up => "up",
        Col::Cpu => "cpu",
        Col::Mem => "mem",
        Col::Pid => "pid",
        Col::Hour | Col::Worked | Col::Waited | Col::Wrote => {
            unreachable!("the page has them in TIMELINE")
        }
    }
}

fn align_id(align: Align) -> &'static str {
    match align {
        Align::Left => "left",
        Align::Right => "right",
        Align::Center => "center",
    }
}

/// A segment as `[text]` without a colour, else `[text, role, flags...]`,
/// with `bold`, `italic` and `soft` (the role's hue softened, as a reported
/// row's state is) as the flags.
fn seg_value(seg: &Seg, t: Theme) -> Value {
    let style = seg.style;
    let Some(colour) = style.fg else {
        assert!(
            style.add_modifier.is_empty() && seg.text.trim().is_empty(),
            "{seg:?} has no colour"
        );
        return json!([seg.text]);
    };
    let role = t
        .role_of(colour)
        .unwrap_or_else(|| panic!("{seg:?}: a colour of no role"));
    let mut out = vec![json!(seg.text), json!(role.page_name())];
    let known = Modifier::BOLD | Modifier::ITALIC;
    assert!(known.contains(style.add_modifier), "{seg:?}");
    if style.add_modifier.contains(Modifier::BOLD) {
        out.push(json!("bold"));
    }
    if style.add_modifier.contains(Modifier::ITALIC) {
        out.push(json!("italic"));
    }
    if t.color(role) != Some(colour) {
        out.push(json!("soft"));
    }
    Value::Array(out)
}

fn segs_value(segs: &[Seg], t: Theme) -> Value {
    Value::Array(segs.iter().map(|seg| seg_value(seg, t)).collect())
}

/// The top bar's segments without the blank ones between its items, which
/// the page draws as gaps.
fn bar_value(segs: &[Seg], t: Theme) -> Value {
    let shown: Vec<Seg> = segs
        .iter()
        .filter(|seg| seg.style.fg.is_some() || !seg.text.trim().is_empty())
        .cloned()
        .collect();
    segs_value(&shown, t)
}

struct Case {
    name: &'static str,
    /// The snapshot's name in the fixture's `snapshots`, or the JSON sample.
    snapshot: &'static str,
    at_ms: u64,
    utc_offset_s: i32,
    /// What the pass waits for, and since when.
    waiting: Option<(&'static str, u64)>,
    filter: &'static str,
}

/// The cells of one case, as the terminal view draws them. A row in `unfamiliar` has an
/// activity the terminal cannot hold, which the contract reads as unknown.
fn case_value(case: &Case, snapshot: &Snapshot, unfamiliar: &[(&str, &str)]) -> Value {
    let ctx = ViewContext {
        theme: Theme::new(Palette::Dark),
        theme_reason: "web cells",
        interval: Duration::from_secs(1),
        live_usage: LiveUsage::default(),
        home: Some(HOME.into()),
        utc_offset_s: case.utc_offset_s,
        waiting: case
            .waiting
            .map(|(subject, since_ms)| ttam_core::watch::Stall::told(subject, since_ms)),
        versions: Versions::running(),
    };
    let t = ctx.theme;
    let mut view = View::build(snapshot, case.filter, case.at_ms);
    for (id, _) in unfamiliar {
        let index = snapshot.agents.iter().position(|a| a.id == *id).unwrap();
        // No rule of the terminal, such as quiet, reads a value it never saw.
        view.shown[index] = Shown::Unknown;
    }
    let (left, right, _) = summary(&view, &ctx, case.at_ms, (false, 0), UNLIMITED);
    let plan = plan_columns(&view, &ctx, UNLIMITED, 0);
    let columns: Vec<Value> = plan
        .cols
        .iter()
        .map(|&(col, width)| {
            let (_, align) = column_header(col, width, plan.state);
            json!({ "id": col_id(col), "align": align_id(align) })
        })
        .collect();
    let host = |left: Vec<Seg>, host: (Provider, Option<ProcessKey>)| {
        let mut parts = serde_json::Map::new();
        for placed in host_line(&view, left, host, &plan, plan.end(), t) {
            let name = match placed.piece {
                Piece::Title => "title",
                Piece::Label => "label",
                Piece::Cpu => "cpu",
                Piece::Mem => "mem",
                Piece::Pid => "pid",
            };
            parts.insert(name.into(), segs_value(&placed.segs, t));
        }
        parts
    };
    let accounts = accounts(&snapshot.account_usage, &snapshot.homes);
    let rows: Vec<Value> = view
        .rows
        .iter()
        .map(|row| match row {
            Row::Group(group) => {
                let mut parts = host(
                    group_heading(group, true, true, t),
                    (group.provider, group.hosts.first().copied()),
                );
                parts.insert("kind".into(), json!("group"));
                parts.insert("provider".into(), json!(group.provider.id()));
                if let Some(usage) = group_usage(&accounts, &group.home_id, case.at_ms, t) {
                    parts.insert("usage".into(), usage);
                }
                Value::Object(parts)
            }
            Row::Host(provider, key) => {
                let mut parts = host(vec![], (*provider, Some(*key)));
                parts.insert("kind".into(), json!("host"));
                parts.insert("provider".into(), json!(provider.id()));
                Value::Object(parts)
            }
            Row::Agent(agent) => {
                let mut cells = serde_json::Map::new();
                for &(col, width) in &plan.cols {
                    let (segs, align) = cell(&view, agent, &plan, col, width, &ctx, case.at_ms);
                    cells.insert(
                        col_id(col).into(),
                        json!({ "align": align_id(align), "segs": segs_value(&segs, t) }),
                    );
                }
                let mut row = json!({
                    "kind": "agent",
                    "row_id": snapshot.agents[agent.index].id,
                    "cells": cells,
                });
                if view.parents_only.contains(&agent.index) {
                    row["parent_only"] = json!(true);
                }
                row
            }
            Row::Gap => unreachable!("the view has no gaps"),
        })
        .collect();
    let mut result = json!({
        "name": case.name,
        "snapshot": case.snapshot,
        "now_ms": case.at_ms,
        "utc_offset_s": case.utc_offset_s,
        "waiting": case.waiting.map(|(subject, since_ms)| json!({ "subject": subject, "since_ms": since_ms })),
        "interval_ms": ctx.interval.as_millis() as u64,
        "stale_after_ms": stale_after(ctx.interval),
        "quiet_after_ms": QUIET_AFTER_MS,
        "home": HOME,
        "bar": { "left": bar_value(&left, t), "right": bar_value(&right, t) },
        "columns": columns,
        "compact": compact_value(&view, &ctx, case.at_ms),
        "rows": rows,
        "filter": case.filter,
        "found": (!case.filter.is_empty()).then(|| view.filter_count(UNLIMITED, UNLIMITED)),
        "empty": (snapshot.agents.is_empty()).then(no_sessions),
        "plan_blocks": plan_blocks(snapshot, case.at_ms, t),
        // Every home's, also where the home has no session and so no line.
        "group_usages": snapshot
            .account_usage
            .iter()
            .filter_map(|entry| {
                let usage = group_usage(&accounts, &entry.home_id, case.at_ms, t)?;
                Some(json!([entry.home_id, usage]))
            })
            .collect::<Vec<_>>(),
        "details": details_value(&view, &ctx, case.at_ms),
        "timeline": {
            "long": timeline_value(&view, 100, t),
            "full": timeline_value(&view, 60, t),
            "short": timeline_value(&view, 20, t),
        },
        "pauses": pauses_value(&view, &ctx),
        "projects": {
            "worked": list_value(projects::whole(&view, projects::Order::Worked, &ctx,None), t),
            "wrote": list_value(projects::whole(&view, projects::Order::Wrote, &ctx,None), t),
            "waited": list_value(projects::whole(&view, projects::Order::Waited, &ctx,None), t),
        },
        "resources": {
            "cpu": list_value(resources::whole(&view, resources::Order::Cpu, &ctx), t),
            "mem": list_value(resources::whole(&view, resources::Order::Memory, &ctx), t),
        },
        "cards": cards_value(snapshot, &ctx, case.at_ms),
    });
    if case.name == "projects" {
        // Live and ended sessions of one project. Its path has two spellings.
        let folder = "c:/src/app/";
        let list = |order| list_value(projects::whole(&view, order, &ctx, Some(folder)), t);
        result["project_sessions"] = json!({
            "folder":folder,
            "worked":list(projects::Order::Worked),
            "wrote":list(projects::Order::Wrote),
            "waited":list(projects::Order::Waited),
        });
    }
    result
}

/// What a group line says of its home's account in the parts the page lays
/// out: the main limit's label, its share and reset, the state, the other
/// reached limits and the other homes.
fn group_usage(accounts: &[Account<'_>], home_id: &str, at_ms: u64, t: Theme) -> Option<Value> {
    let account = accounts
        .iter()
        .find(|a| a.homes.iter().any(|(e, _)| e.home_id == home_id))?;
    let usage = GroupUsage::of(account, home_id, at_ms, t);
    Some(json!({
        "label": usage.label.as_ref().map(|(reached, label)| json!({ "reached": reached, "text": label })),
        "share": seg_value(&usage.share, t),
        "reset": seg_value(&usage.reset, t),
        "state": segs_value(&usage.state[0], t),
        "note": segs_value(&usage.note, t),
        "cue": usage.cue(true),
    }))
}

/// The `U` panel's lines of an account before they are fitted: a line of
/// its own without a label, else its label and segments.
fn details_of(account: &Account<'_>, s: &Snapshot, at_ms: u64, t: Theme) -> Vec<Value> {
    details::account_details(
        account,
        details::writers(account, s),
        at_ms,
        t,
        &details::absolute_utc,
    )
    .into_iter()
    .map(|detail| match detail {
        Detail::Own(segs) => json!([null, segs_value(&segs, t)]),
        Detail::Cut(label, segs) => json!([label, segs_value(&segs, t)]),
        Detail::Field(label, text, role) => {
            json!([label, segs_value(&[seg(text, t.s(role))], t)])
        }
    })
    .collect()
}

/// What each block of PLAN says before it is fitted to a width: its head's
/// parts, its limit lines with their labels whole, the account's own limit,
/// its extras and its reason.
fn plan_blocks(s: &Snapshot, at_ms: u64, t: Theme) -> Vec<Value> {
    accounts(&s.account_usage, &s.homes)
        .iter()
        .map(|account| {
            let block = blocks::Block::of(account, at_ms, t);
            let lines: Vec<Value> = block
                .limits
                .iter()
                .map(|limit| {
                    json!({
                        "mark": segs_value(std::slice::from_ref(&limit.mark), t),
                        "label": limit.label,
                        "out": limit.out,
                        "figure": segs_value(&limit.figure(), t),
                    })
                })
                .collect();
            json!({
                "provider": block.provider.id(),
                "names": block.names,
                "plan": block.plan,
                "asking": block.asking,
                "state": segs_value(&block.state[0], t),
                "lines": lines,
                "own": block.own,
                "extras": block.extras.iter().map(|item| segs_value(item, t)).collect::<Vec<_>>(),
                "reason": block.reason,
                "details": details_of(account, s, at_ms, t),
            })
        })
        .collect()
}

fn details_value(view: &View<'_>, ctx: &ViewContext, at_ms: u64) -> Vec<Value> {
    let t = ctx.theme;
    view.rows
        .iter()
        .filter_map(|row| match row {
            Row::Agent(agent) => Some(agent.index),
            _ => None,
        })
        .map(|index| {
            let agent = &view.s.agents[index];
            let sections: Vec<Value> = detail_sections(view, index, ctx, at_ms, None)
                .iter()
                .chain([&timeline::details(view, index)])
                .map(|section| {
                    let fields: Vec<Value> = section
                        .fields
                        .iter()
                        .map(|f| json!([f.label, f.value, f.role.page_name()]))
                        .collect();
                    json!({ "title": section.title, "fields": fields })
                })
                .collect();
            let title = card_title(t, "DETAILS", Some(truncate(&line_of(&agent.name), 40)));
            json!({ "row_id": agent.id, "title": segs_value(&title, t), "sections": sections })
        })
        .collect()
}

/// The timeline of each group and agent of the table, in strips of `cells`
/// cells. A group has none.
fn timeline_value(view: &View<'_>, cells: usize, t: Theme) -> Value {
    let timeline = timeline::Timeline::of(view, cells, t);
    let hours = view.rows.iter().filter_map(|row| {
        let (strip, [worked, waited, wrote]) = match row {
            // A filter can leave a home with no session of its own to add up.
            Row::Group(group) => match timeline.groups.get(&group.home_id) {
                Some(totals) => (Value::Null, totals.each_ref()),
                None => return Some(json!([null, [""], [""], [""]])),
            },
            Row::Agent(row) => {
                let hour = timeline.rows.get(&row.index)?;
                let totals = [&hour.worked, &hour.waited, &hour.wrote];
                (segs_value(&hour.strip, t), totals)
            }
            _ => return None,
        };
        let totals = [worked, waited, wrote].map(|total| seg_value(total, t));
        Some(json!([strip, totals[0], totals[1], totals[2]]))
    });
    let mut total = Vec::new();
    let mut counted = None;
    if let Some((sessions, all)) = &timeline.total {
        total.push(sessions.clone());
        total.extend(all.segs(t));
        counted = all.counted();
    }
    let mut value = json!({
        "axis": timeline::axis(cells),
        "rows": hours.collect::<Vec<_>>(),
        "total": segs_value(&total, t),
        "counted": counted,
        "legend": timeline.legend.iter().map(|item| segs_value(item, t)).collect::<Vec<_>>(),
    });
    // The browser keeps one bar per minute whichever strip fits.
    if cells == 60
        && let Some(work) = timeline.working
    {
        value["working"] = json!({
            "any": timeline::elapsed(work.any, 6),
            "together": timeline::elapsed(work.together, 6),
            "minutes": work.peaks,
        });
    }
    value
}

/// PAUSES: what its title adds, how long anyone waited, and the list.
fn pauses_value(view: &View<'_>, ctx: &ViewContext) -> Value {
    let t = ctx.theme;
    let whole = pauses::List::of(view).whole(view, ctx);
    let summary = whole.summary.map(|line| {
        let segs = line.spans.iter().map(|s| seg(s.content.clone(), s.style));
        segs_value(&segs.collect::<Vec<_>>(), t)
    });
    let columns = whole.columns.iter();
    let cells = |row: &Vec<Vec<Seg>>| row.iter().map(|cell| segs_value(cell, t)).collect();
    json!({
        "hints": segs_value(&whole.hints, t),
        "summary": summary,
        "minutes": whole.minutes,
        "columns": columns.map(|(label, align)| json!([label, align_id(*align)])).collect::<Vec<_>>(),
        "rows": whole.rows.iter().map(cells).collect::<Vec<Value>>(),
    })
}

/// PROJECTS or RESOURCES in one order: what its heading adds, and the list.
fn list_value(whole: resources::Whole, t: Theme) -> Value {
    let row = |cells: &Vec<Vec<Seg>>| cells.iter().map(|segs| segs_value(segs, t)).collect();
    json!({
        "sums": segs_value(&whole.sums, t),
        "columns": whole.columns,
        "rows": whole.rows.iter().map(row).collect::<Vec<Value>>(),
    })
}

/// Pauses of every kind: open and over, before the hour and at the scan, one
/// that a gap ended, shorter than a second, several at once, and three alike
/// in length and end; a row whose hour TTAM knows nothing of and a session
/// that ended.
fn paused() -> Snapshot {
    use Activity::{Failed, Idle, Suspended, Unknown, Waiting, Working};
    use ttam_core::model::Stretch;
    let mut s = snapshot_at(NOW);
    // Milliseconds before the scan.
    let states: &[&[(u64, Activity)]] = &[
        &[
            (4_000_000, Waiting),
            (3_000_000, Unknown),
            (700_000, Waiting),
            (400_000, Unknown),
        ],
        &[(5_000_000, Suspended)],
        &[
            (800_000, Waiting),
            (739_000, Working),
            (1_200, Waiting),
            (700, Working),
        ],
        &[
            (3_600_500, Waiting),
            (3_599_500, Idle),
            (700_000, Waiting),
            (400_000, Suspended),
            (100_000, Idle),
        ],
        &[(60_000, Working), (0, Waiting)],
        &[
            (3_600_000, Waiting),
            (3_600_000, Working),
            (900_000, Waiting),
            (600_000, Working),
        ],
        &[(700_000, Waiting), (400_000, Idle), (0, Working)],
        &[(900_000, Waiting), (600_000, Working), (61_000, Waiting)],
        // Both totals must distinguish a fraction of a second from zero.
        &[
            (600_500, Suspended),
            (600_000, Idle),
            (1_150, Working),
            (800, Waiting),
            (300, Suspended),
        ],
        &[
            (800_000, Failed),
            (650_000, Working),
            (500_000, Failed),
            (300_000, Unknown),
            (0, Failed),
        ],
        &[],
    ];
    s.agents.truncate(states.len());
    for (agent, states) in s.agents.iter_mut().zip(states) {
        let stretch = |&(ago, activity)| Stretch::new(activity, NOW - ago);
        agent.timeline = states.iter().map(stretch).collect();
        put(
            agent,
            agent.timeline.last().map_or(Unknown, |last| last.activity),
        );
    }
    s.agents[0].usage.output_last_hour = Some(1);
    s.agents[0].usage.output_counted_since_ms = None;
    s.agents[0].project = Some(format!("{HOME}/notes"));
    s.agents[0].worktree_of = Some(format!("{HOME}/Projects/notes"));
    s.agents[1].project = None;
    s.agents[2].worktree_of = Some(format!("{HOME}/Projects/api"));
    s.agents[2].branch = None;
    s.agents[9].failure = Some(TurnFailure::UsageLimit);
    s.agents[9].activity_since_ms = Some(NOW);
    let past = &mut s.ended_sessions[0];
    past.timeline = [(500_000, Failed), (300_000, Working), (200_000, Failed)]
        .map(|(ago, activity)| Stretch::new(activity, past.last_seen_ms - ago))
        .into();
    s
}

/// Sessions of one folder in two spellings and in a worktree, of a folder
/// below it and of none; with equal times, an hour not known, no tokens
/// counted, a subagent in another home and two that name each other parent.
/// Others ended, in two of these folders, in one that has none left and in
/// none, before the hour that is shown and after.
fn worked() -> Snapshot {
    use Activity::{Idle, Unknown, Waiting, Working};
    use ttam_core::model::{EndedSession, Stretch};
    type Session = (
        Option<&'static str>,
        &'static [(u64, Activity)],
        Option<(u64, u64)>,
    );
    // Its folder, its states since so many minutes, and the tokens it wrote in
    // how many of them.
    let sessions: [Session; 11] = [
        (
            Some("C:\\src\\app"),
            &[(50, Working), (20, Idle)],
            Some((9_000, 40)),
        ),
        (Some("c:/src/app/"), &[(30, Waiting), (25, Working)], None),
        (Some("/w/fix"), &[(60, Idle)], Some((0, 60))),
        (
            Some("/src/b"),
            &[(20, Working), (10, Idle)],
            Some((1_000, 20)),
        ),
        (
            Some("/src/a"),
            &[(20, Working), (10, Idle)],
            Some((1_000, 20)),
        ),
        (
            Some("/src/c"),
            &[(20, Working), (10, Waiting)],
            Some((1_000, 20)),
        ),
        (Some("/src/idle"), &[(60, Idle)], None),
        (Some("/src/unknown"), &[(60, Unknown)], Some((9_500, 5))),
        (None, &[(60, Unknown)], None),
        (None, &[(60, Unknown), (1, Working)], None),
        (Some("/src/app/docs"), &[(10, Working)], Some((100, 9))),
    ];
    // The same of those that ended so many minutes ago, the latest first.
    let ended: [(u64, Session); 6] = [
        (3, (Some("/src/gone"), &[(4, Working)], Some((70, 59)))),
        (
            7,
            (
                Some("C:\\src\\app"),
                &[(65, Idle), (61, Working), (9, Waiting)],
                Some((3_000, 60)),
            ),
        ),
        (8, (Some("/w/gone"), &[(30, Working), (20, Idle)], None)),
        (12, (None, &[(70, Unknown)], None)),
        (12, (Some("/src/c"), &[(12, Working)], Some((0, 12)))),
        (60, (Some("/src/over"), &[(80, Working)], None)),
    ];
    let mut s = snapshot_at(NOW);
    s.agents.truncate(sessions.len());
    let homes = [s.agents[0].home_id.clone(), "another".into()];
    let ago = |minutes: u64| NOW - minutes * 60_000;
    let stretch = |&(minutes, activity): &(u64, Activity)| Stretch::new(activity, ago(minutes));
    let session = |(at, (last, (folder, states, wrote))): (usize, (u64, Session))| EndedSession {
        row_id: format!("ended {at}"),
        provider: Provider::Claude,
        home_id: homes[0].clone(),
        name: format!("ended {at}"),
        project: folder.map(Into::into),
        worktree_of: (folder == Some("/w/gone")).then(|| "/src/gone".into()),
        last_seen_ms: ago(last),
        timeline: states.iter().map(stretch).collect(),
        output_last_hour: wrote.map(|(tokens, _)| tokens),
        output_counted_since_ms: wrote.map(|(_, minutes)| ago(minutes)),
    };
    for (agent, (folder, states, wrote)) in s.agents.iter_mut().zip(sessions) {
        agent.project = folder.map(Into::into);
        agent.worktree_of = None;
        agent.home_id.clone_from(&homes[0]);
        agent.parent_id = None;
        agent.timeline = states.iter().map(stretch).collect();
        let last = agent.timeline.last().unwrap();
        agent.activity_since_ms = Some(last.since_ms);
        put(agent, last.activity);
        agent.usage.output_last_hour = wrote.map(|(tokens, _)| tokens);
        agent.usage.output_counted_since_ms = wrote.map(|(_, minutes)| ago(minutes));
    }
    s.agents[2].worktree_of = Some("/src/a".into());
    // Below a session of its own home, and below one of another.
    s.agents[6].parent_id = Some(s.agents[3].id.clone());
    s.agents[7].home_id.clone_from(&homes[1]);
    s.agents[7].parent_id = Some(s.agents[3].id.clone());
    s.agents[8].parent_id = Some(s.agents[9].id.clone());
    s.agents[9].parent_id = Some(s.agents[8].id.clone());
    s.ended_sessions = ended.into_iter().enumerate().map(session).collect();
    s
}

/// Accounts and who wrote on them: one with three homes, of which one is not
/// counted, and more sessions than are named, one with the most that are, of which three wrote the same, one
/// on which nothing was written, one where that is not counted, and one with a
/// session that is only on it with a part.
fn written() -> Snapshot {
    let mut s = worked();
    s.agents[0].name =
        "\u{202b} A \u{202e}name\u{7}that\u{2066} is\u{61c} c\u{200f}ut, with 漢字漢字 ".into();
    s.ended_sessions[0].name = "\u{85}c\u{202e}ut off long ago in a home".into();
    s.agents[3].name = "zeta, last by name".into();
    let open = s.agents.iter().map(|agent| agent.id.clone());
    let ended = s.ended_sessions.iter().map(|one| one.row_id.clone());
    let (open, ended): (Vec<_>, Vec<_>) = (open.collect(), ended.collect());
    let output = |minutes: u64, wrote: &[(&String, u64)]| {
        let sessions: Vec<_> = wrote
            .iter()
            .map(|&(id, tokens)| SessionOutput {
                row_id: id.clone(),
                output_last_hour: tokens,
            })
            .collect();
        Some(AccountOutput {
            output_last_hour: wrote.iter().map(|(_, tokens)| tokens).sum(),
            output_counted_since_ms: NOW - minutes * 60_000,
            sessions,
        })
    };
    let first = [(&open[0], 52_300), (&open[1], 90), (&ended[0], 7)];
    let second = [(&ended[1], 9_000), (&ended[2], 400), (&open[0], 400)];
    let four = [
        (&open[3], 40),
        (&open[4], 40),
        (&ended[3], 40),
        (&open[5], 2),
    ];
    let template = &s.account_usage[0];
    let account = |home: &str, same: Option<&str>, output| AccountUsage {
        home_id: home.into(),
        profile: home.into(),
        same_account: same.map(Into::into),
        output,
        ..template.clone()
    };
    s.account_usage = vec![
        account("one", Some("one"), output(300, &first)),
        account("another", Some("one"), output(20, &second)),
        account("a third", Some("one"), None),
        account("four", None, output(50, &four)),
        account("nothing", None, output(5, &[])),
        account("uncounted", None, None),
        account("borrowed", None, output(59, &[(&open[0], 1_234)])),
    ];
    s
}

/// Hosts whose agents have been idle for exactly an hour and for just less,
/// that have several which are idle, wait or work together, with a time that is
/// not known, or none; one whose subagent is listed before it, two that use the
/// same, a rate not known, and a helper of no provider.
fn hosts() -> Snapshot {
    use Activity::{Idle, Suspended, Waiting, Working};
    const HOUR: u64 = 3_600_000;
    let mut s = snapshot_at(NOW);
    let mut child = agent(&mut s, "agy-atlas-reviewer").clone();
    s.agents.retain(|agent| agent.parent_id.is_none());
    // Milliseconds before the scan.
    let hosts: [&[(Activity, Option<u64>)]; 7] = [
        &[(Idle, Some(HOUR))],
        &[(Idle, Some(HOUR - 1))],
        &[(Idle, Some(5 * HOUR)), (Idle, None)],
        &[
            (Idle, Some(5 * HOUR)),
            (Idle, Some(2 * HOUR)),
            (Idle, Some(9 * HOUR)),
        ],
        &[(Working, Some(2 * HOUR)), (Waiting, Some(60_000))],
        &[(Working, None), (Working, Some(90_000))],
        &[(Suspended, Some(25 * HOUR))],
    ];
    let mut agents = s.agents.iter_mut();
    for (host, states) in s.resources.iter().zip(hosts) {
        for (&(activity, ago), agent) in states.iter().zip(&mut agents) {
            agent.owner = host.owner;
            put(agent, activity);
            agent.activity_since_ms = ago.map(|ago| NOW - ago);
            agent.started_at_ms = Some(NOW - 48 * HOUR);
        }
    }
    child.owner = s.agents.last().unwrap().owner;
    put(&mut child, Idle);
    s.agents.insert(0, child);
    let rates = [Some(312.5), Some(0.03), Some(2.5), Some(2.5), None];
    for (host, rate) in s.resources.iter_mut().zip(rates) {
        host.cpu_percent = rate;
    }
    for host in &mut s.resources[2..4] {
        host.rss_bytes = 300 << 20;
    }
    s.resources[0].cpu_history = (0..14).map(|n| 900.0 - 50.0 * n as f32).collect();
    s.helpers[0].provider = None;
    s.helpers[0].detail = None;
    s
}

/// EVENTS, HELPERS and COVERAGE as the terminal writes each line before it
/// fits the line to its card.
fn cards_value(s: &Snapshot, ctx: &ViewContext, at_ms: u64) -> Value {
    let t = ctx.theme;
    let events = sorted_events(s);
    let events = &events[..events.len().min(EVENTS_MAX)];
    let events: Vec<Value> = event_segs(events, at_ms, t, 0, UNLIMITED)
        .iter()
        .map(|segs| segs_value(segs, t))
        .collect();
    let helpers: Vec<Value> = s
        .helpers
        .iter()
        .map(|helper| {
            Value::Array(
                helper_segs(helper, t)
                    .iter()
                    .map(|seg| seg_value(seg, t))
                    .collect(),
            )
        })
        .collect();
    let coverage: Vec<Value> = coverage_items(s, ctx.interval, t)
        .iter()
        .map(|segs| segs_value(segs, t))
        .collect();
    json!({
        "events_title": segs_value(&card_title(t, "EVENTS", None), t),
        "no_events": seg_value(&seg("No starts or exits since TTAM opened.", t.s(Role::Shade)), t),
        "events": events,
        "helpers_title": segs_value(&card_title(t, "HELPERS", Some("not counted as agents".into())), t),
        "helpers": helpers,
        "coverage_title": segs_value(&coverage_title(s, t), t),
        "coverage": coverage,
    })
}

/// What CONTEXT and LAST say in each agent row in the terminal's narrowest
/// forms, without the meter, the output and the tool, as the page shows them
/// in a narrow table.
fn compact_value(view: &View<'_>, ctx: &ViewContext, at_ms: u64) -> Vec<Value> {
    let plan = ColumnPlan {
        ctx: CtxMode::default(),
        tool: false,
        ..plan_columns(view, ctx, UNLIMITED, 0)
    };
    view.rows
        .iter()
        .filter_map(|row| match row {
            Row::Agent(agent) => Some(agent),
            _ => None,
        })
        .map(|agent| {
            let mut cells = serde_json::Map::new();
            for col in [Col::Context, Col::Last] {
                if plan.span(col).is_none() {
                    continue;
                }
                let (segs, align) = cell(view, agent, &plan, col, UNLIMITED, ctx, at_ms);
                cells.insert(
                    col_id(col).into(),
                    json!({ "align": align_id(align), "segs": segs_value(&segs, ctx.theme) }),
                );
            }
            json!([view.s.agents[agent.index].id, cells])
        })
        .collect()
}

fn agent<'a>(s: &'a mut Snapshot, id: &str) -> &'a mut Agent {
    s.agents
        .iter_mut()
        .find(|agent| agent.id == id)
        .unwrap_or_else(|| panic!("no demo row {id}"))
}

/// Puts a demo row in another state, without what its old one asked or met.
fn put(agent: &mut Agent, activity: Activity) {
    if agent.activity != activity {
        (agent.waiting_for, agent.failure) = (None, None);
    }
    agent.activity = activity;
}

/// The demo while no CPU rate is known, with every other value a cell can
/// lack taken away from some row, and names and models as a provider may
/// write them.
fn unknowns() -> Snapshot {
    let mut s = export::without_cpu_rates(snapshot_at(NOW));
    {
        let a = agent(&mut s, "claude-dev-72");
        a.surface = None;
        a.surface_source = None;
        a.model = None;
        a.project = Some(format!("{HOME}/Dev/scratch"));
        a.started_at_ms = None;
    }
    {
        let a = agent(&mut s, "claude-notes");
        a.last_activity_ms = None;
        a.last_tool = None;
        a.usage.context_tokens = None;
        a.usage.output_since_start = Some(725);
        a.effort = Some("minimal".into());
    }
    {
        let a = agent(&mut s, "claude-sdk-docs");
        a.model = Some("claude-sonnet-5-5-20261101[1m]".into());
        a.effort = Some("  ".into());
        a.surface = Some("A provider's own surface".into());
        a.usage.context_capacity = Some(0);
        a.usage.output_since_start = Some(1_500_000);
        a.last_tool = Some("mcp__browser__tabs__open_page".into());
    }
    {
        let a = agent(&mut s, "claude-ttam-ui-general");
        a.agent_type = Some(format!("{}\u{200f}", a.name));
    }
    agent(&mut s, "codex-personal-garden").profile = "Codex Default".into();
    {
        let a = agent(&mut s, "codex-work-release");
        a.name = "Release\tchecklist".into();
        a.last_tool = Some("commandExecution".into());
    }
    // TTAM began 23 minutes ago.
    for agent in &mut s.agents {
        let since = &mut agent.usage.output_counted_since_ms;
        *since = since.map(|_| NOW - 23 * 60_000);
    }
    s.resources.retain(|r| r.owner.pid != 9001);
    for r in &mut s.resources {
        match r.owner.pid {
            5520 => r.rss_bytes = 512 * 1024,
            3812 => r.rss_bytes = 3 << 30,
            _ => {}
        }
    }
    s
}

/// Two rows without a context window, an output delta, a model or a
/// project: the columns and the context cell that only such a table has.
fn bare() -> Snapshot {
    let mut s = snapshot_at(NOW);
    s.agents
        .retain(|a| ["codex-personal-garden", "codex-work-api"].contains(&a.id.as_str()));
    {
        let a = agent(&mut s, "codex-work-api");
        a.model = None;
        a.project = None;
        a.last_activity_ms = None;
        a.last_tool = None;
        a.usage.context_tokens = None;
        a.usage.output_since_start = None;
        a.started_at_ms = Some(NOW - 13 * 86_400_000);
    }
    let pids: Vec<u32> = s.agents.iter().map(|a| a.owner.pid).collect();
    s.resources.retain(|r| pids.contains(&r.owner.pid));
    for r in &mut s.resources {
        if r.owner.pid == 9001 {
            r.cpu_percent = Some(150.0);
            r.cpu_history = vec![40.0, 150.0];
            r.rss_bytes = 1536 << 20;
        } else {
            // An f32 that reads 23.5 at one decimal, where the f64 of its
            // JSON text reads 23.4.
            r.cpu_percent = Some(23.45);
        }
    }
    s.load_average = None;
    s
}

type Set = Box<dyn Fn(&mut Agent, &mut ResourceUsage)>;

/// Rows copied from the demo's `template`, each in a process of its own with
/// the CPU, the memory and the time in its state that `set` gives it.
fn rows_like(template: &str, rows: Vec<(String, Set)>) -> Snapshot {
    let mut s = snapshot_at(NOW);
    let base = agent(&mut s, template).clone();
    let resource = |pid: u32| ResourceUsage {
        owner: ProcessKey {
            pid,
            started: u64::from(pid) + 7_000,
        },
        cpu_percent: Some(0.0),
        rss_bytes: 100 << 20,
        cpu_history: Vec::new(),
    };
    s.agents.clear();
    s.resources.clear();
    for (n, (id, set)) in rows.into_iter().enumerate() {
        let mut a = base.clone();
        let mut r = resource(20_000 + n as u32);
        a.name.clone_from(&id);
        a.id = id;
        a.owner = r.owner;
        a.parent_id = None;
        a.shared_with = None;
        a.agent_type = None;
        a.started_at_ms = Some(NOW - 3_600_000);
        a.last_activity_ms = Some(NOW - 30_000);
        a.activity_since_ms = None;
        set(&mut a, &mut r);
        s.agents.push(a);
        s.resources.push(r);
    }
    s
}

/// Values at the edges of the terminal's rules: the quiet rule, the age,
/// context and CPU colours and every rounding of a cell, and text whose width
/// only a cluster-aware count gets right.
fn edges() -> Snapshot {
    let ago = |ms: u64| NOW - ms;
    let mut rows: Vec<(String, Set)> = vec![
        (
            // Carries a state of a later build, which can date it.
            "edge-thinking".into(),
            Box::new(move |a, _| {
                a.activity = Activity::Unknown;
                a.activity_since_ms = Some(ago(60_000));
                a.liveness = Liveness::Reported;
                a.last_activity_ms = Some(ago(QUIET_AFTER_MS));
            }),
        ),
        (
            "edge-unknown-quiet".into(),
            Box::new(move |a, _| {
                a.activity = Activity::Unknown;
                a.liveness = Liveness::Reported;
                a.last_activity_ms = Some(ago(QUIET_AFTER_MS));
            }),
        ),
        (
            "edge-working-quiet".into(),
            Box::new(move |a, _| {
                a.activity = Activity::Working;
                a.activity_since_ms = Some(ago(QUIET_AFTER_MS));
                a.liveness = Liveness::Reported;
                a.last_activity_ms = Some(ago(QUIET_AFTER_MS));
            }),
        ),
        (
            "edge-working-not-yet".into(),
            Box::new(move |a, _| {
                a.activity = Activity::Working;
                a.liveness = Liveness::Reported;
                a.last_activity_ms = Some(ago(QUIET_AFTER_MS - 1));
            }),
        ),
    ];
    // LAST and UP at each step of an age and of its colour, and LAST as wide
    // as its widest age.
    let ages: [(u64, u64); 10] = [
        (9_999, 59_999),
        (10_000, 60_000),
        (299_999, 3_599_999),
        (300_000, 3_600_000),
        (999, 35_999_999),
        (1_000, 36_000_000),
        (59_999, 86_399_999),
        (60_000, 86_400_000 + 3_599_999),
        (3_600_000, 864_000_000 - 1),
        (864_000_000 - 1, 864_000_000),
    ];
    for (n, (last, up)) in ages.into_iter().enumerate() {
        rows.push((
            format!("edge-age-{n}"),
            Box::new(move |a, _| {
                a.last_activity_ms = Some(ago(last));
                a.started_at_ms = Some(ago(up));
            }),
        ));
    }
    rows.push((
        "edge-age-long".into(),
        Box::new(move |a, _| {
            a.last_activity_ms = Some(ago(86_400_000 + 3_600_000));
            a.started_at_ms = Some(ago(1_000 * 86_400_000));
        }),
    ));
    // STATE's time at each step, beside words of each length, as wide as its
    // widest, and none beside a state that LAST ACTIVITY dates. The last two
    // were resumed long after their state began.
    let since: [(Activity, u64); 11] = [
        (Activity::Working, 59_999),
        (Activity::Waiting, 60_000),
        (Activity::Shell, 3_599_999),
        (Activity::Working, 3_600_000),
        (Activity::Waiting, 86_399_999),
        (Activity::Shell, 86_400_000),
        (Activity::Working, 100 * 86_400_000),
        (Activity::Idle, 60_000),
        (Activity::Suspended, 60_000),
        (Activity::Waiting, 43_200_000),
        (Activity::Idle, 43_200_000),
    ];
    for (n, (activity, ms)) in since.into_iter().enumerate() {
        rows.push((
            format!("edge-since-{n}"),
            Box::new(move |a, _| {
                a.activity = activity;
                a.activity_since_ms = Some(ago(ms));
                a.started_at_ms = Some(ago(if n < 9 { ms } else { 120_000 }));
            }),
        ));
    }
    // Each error that ends a turn, beside a tool that LAST no longer names,
    // and one of an unknown time.
    use TurnFailure::{Other, RateLimit, ServerError, SignIn, UsageLimit};
    let failed = [UsageLimit, RateLimit, ServerError, SignIn, Other];
    for (n, failure) in failed.into_iter().enumerate() {
        rows.push((
            format!("edge-failed-{n}"),
            Box::new(move |a, _| {
                a.activity = Activity::Failed;
                a.failure = Some(failure);
                a.activity_since_ms = Some(ago(QUIET_AFTER_MS));
                a.last_activity_ms = (failure != Other).then(|| ago(QUIET_AFTER_MS));
                a.last_tool = Some("Bash".into());
            }),
        ));
    }
    // What a session asks of you, also of a time that is not known.
    use WaitingFor::{Approval, Dialog, Question};
    for (n, asks) in [Approval, Question, Dialog].into_iter().enumerate() {
        rows.push((
            format!("edge-asks-{n}"),
            Box::new(move |a, _| {
                a.activity = Activity::Waiting;
                a.waiting_for = Some(asks);
                a.activity_since_ms = (asks != Dialog).then(|| ago(QUIET_AFTER_MS));
                a.last_tool = Some("Bash".into());
            }),
        ));
    }
    // LAST of working sessions, silent for long and just not, and of those
    // whose subagent is silent too, is of unknown age, or has one that is not,
    // and of which a model call or output was counted since.
    let silent: [(&str, Option<&str>, Activity, Option<u64>); 13] = [
        ("alone", None, Activity::Working, Some(QUIET_AFTER_MS)),
        ("not-yet", None, Activity::Working, Some(QUIET_AFTER_MS - 1)),
        ("idle", None, Activity::Idle, Some(QUIET_AFTER_MS)),
        ("both", None, Activity::Working, Some(QUIET_AFTER_MS)),
        (
            "both-1",
            Some("both"),
            Activity::Working,
            Some(QUIET_AFTER_MS),
        ),
        ("undated", None, Activity::Working, Some(QUIET_AFTER_MS)),
        ("undated-1", Some("undated"), Activity::Working, None),
        ("deep", None, Activity::Working, Some(QUIET_AFTER_MS)),
        ("deep-1", Some("deep"), Activity::Idle, Some(QUIET_AFTER_MS)),
        ("deep-2", Some("deep-1"), Activity::Working, Some(1_000)),
        ("called", None, Activity::Working, Some(QUIET_AFTER_MS)),
        ("wrote", None, Activity::Working, Some(QUIET_AFTER_MS)),
        (
            "wrote-1",
            Some("wrote"),
            Activity::Working,
            Some(QUIET_AFTER_MS),
        ),
    ];
    for (id, parent, activity, last) in silent {
        rows.push((
            format!("edge-silent-{id}"),
            Box::new(move |a, _| {
                a.parent_id = parent.map(|parent| format!("edge-silent-{parent}"));
                a.activity = activity;
                a.last_activity_ms = last.map(ago);
                // A model call or output counted a second ago. A reported
                // agent is quiet all the same.
                a.usage.context_observed_at_ms = (id == "called").then(|| ago(1_000));
                a.usage.observed_at_ms = (id == "wrote-1").then(|| ago(1_000));
                if id == "wrote-1" {
                    a.liveness = Liveness::Reported;
                }
            }),
        ));
    }
    // CONTEXT at each rounding of its share, its colour and its meter, with
    // token counts and output deltas at each unit's edge.
    let contexts: [(u64, u64, u64); 14] = [
        (5, 1_000, 999),
        (15, 1_000, 1_000),
        (25, 1_000, 9_949),
        (100, 1_000, 9_950),
        (300, 1_000, 999_499),
        (599, 1_000, 999_500),
        (600, 1_000, 999_999),
        (899, 1_000, 1_000_000),
        (900, 1_000, 1_049_999),
        (1_000, 1_000, 1_050_000),
        (1_200, 1_000, 99_949_999),
        (9_950, 1_000_000, 99_950_000),
        (999_500, 2_000_000, 0),
        (9_995_000, 20_000_000, 1),
    ];
    for (n, (used, capacity, out)) in contexts.into_iter().enumerate() {
        rows.push((
            format!("edge-ctx-{n}"),
            Box::new(move |a, _| {
                a.usage.context_tokens = Some(used);
                a.usage.context_capacity = Some(capacity);
                a.usage.output_since_start = Some(out);
            }),
        ));
    }
    // CPU and MEM at each rounding of a percentage, of a sparkline level and
    // of a unit, and the colour's edge at 1%.
    let cpus: [(f32, &[f32], u64); 10] = [
        (0.99, &[0.99, 1.0], 0),
        (1.0, &[1.785_714_3, 5.357_143], 1),
        (0.95, &[8.928_572, 12.5], 1_023),
        (0.05, &[16.071_428, 19.642_857], 1_024),
        (9.95, &[23.214_285, 25.0], (1 << 20) - 1),
        (99.94, &[30.0, 0.0], 1 << 20),
        (99.95, &[99.95, 99.94], 1_048_051_712),
        (99.96, &[0.0, 200.0], (1_000 << 20) - 1),
        (100.0, &[100.0], 1_000 << 20),
        (100.5, &[0.5; 9], 1_127_428_915),
    ];
    for (n, (cpu, history, rss)) in cpus.into_iter().enumerate() {
        rows.push((
            format!("edge-cpu-{n}"),
            Box::new(move |_, r| {
                r.cpu_percent = Some(cpu);
                r.cpu_history = history.to_vec();
                r.rss_bytes = rss;
            }),
        ));
    }
    // Surfaces cut to the terminal's 12 cells, and names, models, tools and
    // projects whose clusters are wide, zero-width, combined or emoji.
    let texts: [(&str, &str); 6] = [
        ("ｶﾞｷﾞｸﾞｹﾞｺﾞｻﾞｼﾞ", "👩\u{200d}👩\u{200d}👧\u{200d}👦 family plan"),
        (
            "日本語のサーフェス",
            "❤\u{fe0f} e\u{301}te\u{301} ⌚\u{fe0e}",
        ),
        ("👍🏽👍🏽👍🏽👍🏽👍🏽👍🏽👍🏽", "🇳🇱🇧🇪 1\u{fe0f}\u{20e3} नमस्ते"),
        ("ｈｅｌｌｏ ｗｏｒｌｄ", "a\u{200b}b\u{ad}c\u{feff}d"),
        (
            "e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}",
            "한국어 \u{1100}\u{1161}\u{11a8}",
        ),
        (
            "ｶ\u{3099}ｷ\u{3099}ｸ\u{3099}ｹ\u{3099}ｺ\u{3099}ｻ\u{3099}ｼ\u{3099}",
            "🧑🏽\u{200d}💻 ☝🏽 🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
        ),
    ];
    for (n, (surface, text)) in texts.into_iter().enumerate() {
        rows.push((
            format!("edge-text-{n}"),
            Box::new(move |a, _| {
                a.surface = Some(surface.into());
                a.name = text.into();
                a.model = Some(format!("{text}-5-5"));
                a.last_tool = Some(format!("mcp__{text}__tool"));
                a.project = Some(format!("{HOME}/Dev/{text}/src/{surface}"));
            }),
        ));
    }
    for used in [545_000, 575_000, 999_999, 1_000_001] {
        rows.push((
            format!("edge-window-{used}"),
            Box::new(move |a, _| {
                a.usage.context_tokens = Some(used);
            }),
        ));
    }
    rows_like("claude-dev-72", rows)
}

/// Two homes with sessions on the same two host processes: each group draws
/// its own line for the second host.
fn two_homes() -> Snapshot {
    let mut s = snapshot_at(NOW);
    let base = agent(&mut s, "codex-work-release").clone();
    let host = |pid: u32| ProcessKey {
        pid,
        started: u64::from(pid) + 7_000,
    };
    s.agents.clear();
    s.resources.clear();
    for (id, profile, pid) in [
        ("work-one", "codex-work", 7_100),
        ("work-two", "codex-work", 7_200),
        ("personal-one", "codex-personal", 7_100),
        ("personal-two", "codex-personal", 7_200),
    ] {
        let home = s.homes.iter().find(|home| home.label == profile).unwrap();
        let mut a = base.clone();
        a.id = id.into();
        a.name = id.into();
        a.home_id = home.id.clone();
        a.conversation.home_id = home.id.clone();
        a.profile = profile.into();
        a.owner = host(pid);
        s.agents.push(a);
    }
    for (pid, cpu) in [(7_100, 3.5), (7_200, 0.4)] {
        s.resources.push(ResourceUsage {
            owner: host(pid),
            cpu_percent: Some(cpu),
            rss_bytes: 200 << 20,
            cpu_history: vec![cpu],
        });
    }
    s
}

/// [`two_homes`] with both homes under one label: each group still draws its
/// own line for the second host.
fn two_homes_one_label() -> Snapshot {
    let mut s = two_homes();
    for home in s
        .homes
        .iter_mut()
        .filter(|home| home.label == "codex-personal")
    {
        home.label = "codex-work".into();
    }
    for a in s
        .agents
        .iter_mut()
        .filter(|a| a.profile == "codex-personal")
    {
        a.profile = "codex-work".into();
    }
    s
}

/// Codex's second home under the first one's label, and a row of a home that
/// is not listed: groups follow `homes` and part by home, whatever the label.
fn one_label() -> Snapshot {
    let mut s = snapshot_at(NOW);
    let personal = agent(&mut s, "codex-personal-garden").home_id.clone();
    for home in s.homes.iter_mut().filter(|home| home.id == personal) {
        home.label = "codex-work".into();
    }
    for a in s.agents.iter_mut().filter(|a| a.home_id == personal) {
        a.profile = "codex-work".into();
    }
    let mut unlisted = agent(&mut s, "codex-work-release").clone();
    unlisted.id = "unlisted-release".into();
    unlisted.home_id = "codex-0000000000000009".into();
    unlisted.conversation.home_id = unlisted.home_id.clone();
    unlisted.profile = "a-codex-home".into();
    s.agents.push(unlisted);
    s
}

/// A row that reads another's context, in a table where no row has a known
/// context window: the context cell is ten cells wide.
fn shared_without_window() -> Snapshot {
    let mut s = snapshot_at(NOW);
    s.agents
        .retain(|a| ["claude-dev-72", "claude-dev-72-reader"].contains(&a.id.as_str()));
    for a in &mut s.agents {
        a.usage.context_capacity = None;
    }
    let pids: Vec<u32> = s.agents.iter().map(|a| a.owner.pid).collect();
    s.resources.retain(|r| pids.contains(&r.owner.pid));
    s
}

/// One row with nothing but its state, its name and its process.
fn lone() -> Snapshot {
    let mut s = snapshot_at(NOW);
    s.agents.retain(|a| a.id == "claude-dev-72");
    let a = agent(&mut s, "claude-dev-72");
    a.surface = None;
    a.surface_source = None;
    a.project = None;
    a.model = None;
    a.effort = None;
    a.last_activity_ms = None;
    a.last_tool = None;
    a.started_at_ms = None;
    a.usage.context_tokens = None;
    a.usage.output_since_start = None;
    s.resources.clear();
    s
}

/// One terminal row with a last activity and no tool: SURFACE and LAST
/// ACTIVITY are too narrow for their long headers.
fn cli_row() -> Snapshot {
    let mut s = snapshot_at(NOW);
    s.agents.retain(|a| a.id == "claude-dev-72");
    agent(&mut s, "claude-dev-72").last_tool = None;
    s.resources.retain(|r| r.owner.pid == 3812);
    s
}

fn empty(generation: u64) -> Snapshot {
    let mut s = snapshot_at(NOW);
    s.generation = generation;
    s.agents.clear();
    s.resources.clear();
    s
}

/// Processes of a provider and no session, as when its app is open.
fn helpers_alone() -> Snapshot {
    let mut s = empty(4);
    s.account_usage.clear();
    s.diagnostics.clear();
    s.events.clear();
    s
}

/// A snapshot with no rows, for the PLAN card of `accounts`.
fn accounts_only(accounts: Vec<AccountUsage>) -> Snapshot {
    let mut s = helpers_alone();
    s.helpers.clear();
    s.account_usage = accounts;
    s
}

/// The demo's accounts beside each other provider's: Antigravity's model
/// families, with a sign-in expired after a reading, one expired before any
/// and one that names no account, Cursor's month and Grok's week.
fn providers() -> Snapshot {
    accounts_only(ttam_core::demo::with_providers_at(NOW).account_usage)
}

/// An account of `provider` on the home `profile`, read `read` ms ago.
fn account(
    provider: Provider,
    profile: &str,
    read: Option<u64>,
    windows: Vec<UsageWindow>,
) -> AccountUsage {
    AccountUsage {
        provider,
        home_id: ttam_core::wire::home_id_in_style(provider, &format!("{HOME}/{profile}"), false),
        profile: profile.into(),
        same_account: None,
        plan: None,
        windows,
        observed_at_ms: read.map(|ms| NOW - ms),
        source: "invented".into(),
        note: None,
        status: ttam_core::model::AccountStatus::default(),
        reset_credits: None,
        output: None,
        sign_in: None,
    }
}

/// Each limit cell's forms, and the CREDITS, RESETS and EXTRA cells: an
/// account read 2 s ago with a scoped window read 3 h ago and resets whose
/// latest read failed, a refused and a refreshing query with older
/// readings, a live reading 20 minutes old with no resets left, no reading
/// with resets of which one has expired since, no plan usage, a reached
/// limit read from a cache, other periods and odd lengths.
fn usage_states() -> Snapshot {
    use ttam_core::demo::window;
    use ttam_core::model::{Credits, EarlierShare, ResetCredits, Resets};
    const MIN: u64 = 60_000;
    const HOUR: u64 = 60 * MIN;
    let ago = |ms: u64| NOW - ms;
    let ahead = |ms: u64| Some(NOW + ms);
    let mut lagging = account(
        Provider::Claude,
        "claude",
        Some(2_000),
        vec![
            window(None, 40.0, 300, ahead(2 * HOUR), ago(2_000)),
            window(None, 20.0, 10_080, ahead(50 * HOUR), ago(2_000)),
            window(Some("Fable"), 30.0, 10_080, ahead(50 * HOUR), ago(3 * HOUR)),
            // Longer than any account's name: cut scope lines give room back.
            window(
                Some("Haiku with a long family name"),
                99.0,
                300,
                ahead(HOUR),
                ago(2_000),
            ),
        ],
    );
    // Two points in 15 minutes give no forecast, also as floating point has
    // them.
    lagging.windows[3].used_percent = (1.0 - 0.028) * 100.0;
    lagging.windows[3].earlier = Some(EarlierShare {
        used_percent: (1.0 - 0.048) * 100.0,
        observed_at_ms: ago(15 * MIN + 2_000),
    });
    // Some use in the last hour, though it rounds to none.
    lagging.windows[0].earlier = Some(EarlierShare {
        used_percent: 39.96,
        observed_at_ms: ago(30 * MIN + 2_000),
    });
    lagging.plan = Some("max".into());
    lagging.status.live = true;
    let resets = |available, next_expires_at_ms, read| Resets {
        available,
        next_expires_at_ms,
        observed_at_ms: ago(read),
    };
    lagging.reset_credits = Some(ResetCredits {
        reading: Some(resets(12, ahead(239 * HOUR + 30 * MIN), HOUR)),
        error: Some("the usage service answered 500".into()),
        unavailable: None,
    });
    let mut failed = account(
        Provider::Codex,
        "codex-error",
        Some(3 * HOUR),
        vec![
            window(None, 30.0, 300, ahead(HOUR), ago(3 * HOUR)),
            window(None, 50.0, 10_080, ahead(70 * HOUR), ago(3 * HOUR)),
        ],
    );
    failed.status.error = Some("the usage endpoint answered 503".into());
    failed.status.retry_at_ms = ahead(2 * MIN + 5_000);
    failed.plan = Some("pro_lite".into());
    let mut refreshing = account(
        Provider::Codex,
        "work",
        Some(10 * MIN),
        vec![window(None, 12.0, 10_080, ahead(90 * HOUR), ago(10 * MIN))],
    );
    refreshing.status.refreshing = true;
    refreshing.windows[0].earlier = Some(EarlierShare {
        used_percent: 9.5,
        observed_at_ms: ago(50 * MIN),
    });
    let mut old = account(
        Provider::Claude,
        "claude-2",
        Some(20 * MIN),
        vec![
            window(None, 150.0, 240, ahead(HOUR), ago(20 * MIN)),
            window(None, 64.5, 10_080, None, ago(20 * MIN)),
        ],
    );
    old.status.live = true;
    old.reset_credits = Some(ResetCredits {
        reading: Some(resets(0, None, 20 * MIN)),
        ..ResetCredits::default()
    });
    let mut none = account(Provider::Claude, "claude-3", None, Vec::new());
    none.reset_credits = Some(ResetCredits {
        reading: Some(resets(1, Some(ago(MIN)), HOUR)),
        ..ResetCredits::default()
    });
    let mut unavailable = account(Provider::Cursor, "cursor", None, Vec::new());
    unavailable.status.unavailable = Some("an API key sign-in has no plan usage".into());
    let mut limited = account(
        Provider::Codex,
        "codex-limited",
        Some(HOUR),
        vec![
            window(None, 100.0, 300, ahead(2 * HOUR), ago(HOUR)),
            window(None, 80.0, 10_080, ahead(30 * HOUR), ago(HOUR)),
        ],
    );
    // Not all of it, though it rounds to that.
    limited.windows[0].earlier = Some(EarlierShare {
        used_percent: 0.02,
        observed_at_ms: ago(HOUR + 40 * MIN),
    });
    limited.status.limited = Some("five_hour".into());
    limited.plan = Some("Team annual prepaid".into());
    limited.status.credits = Some(Credits {
        has_credits: false,
        unlimited: true,
        balance: None,
    });
    limited.status.extra_usage = Some("extra usage disabled".into());
    let mut daily = window(None, 91.0, 1_440, ahead(5 * HOUR), ago(2_000));
    daily.label = Some("Daily tokens".into());
    let mut other = account(
        Provider::Grok,
        "grok",
        Some(2_000),
        vec![
            daily,
            window(None, 33.0, 43_200, ahead(400 * HOUR), ago(2_000)),
        ],
    );
    other.status.live = true;
    other.status.credits = Some(Credits {
        has_credits: true,
        unlimited: false,
        balance: None,
    });
    other.status.extra_usage = Some("extra usage enabled".into());
    let mut lone = account(
        Provider::Antigravity,
        "work",
        Some(2_000),
        vec![window(
            Some("Gemini Models"),
            45.0,
            43_200,
            ahead(300 * HOUR),
            ago(2 * HOUR),
        )],
    );
    lone.status.live = true;
    let mut s = accounts_only(vec![
        lagging,
        failed,
        refreshing,
        old,
        none,
        unavailable,
        limited,
        other,
        lone,
    ]);
    // The state changes EVENTS words in its own way, the events it cannot
    // name a row or a provider for, a model without an effort, and an age
    // over a day that widens every line's age.
    let event = |ms: u64, kind, provider, label: &str, message: &str| ttam_core::model::Event {
        at_ms: NOW - ms,
        message: message.into(),
        kind,
        provider,
        label: label.into(),
        row_id: None,
        model: None,
        effort: None,
    };
    let modelled = |ms, model: &str, effort: &str, label| ttam_core::model::Event {
        model: Some(model.into()),
        effort: Some(effort.into()),
        ..event(ms, EventKind::Started, Some(Provider::Codex), label, label)
    };
    s.events = vec![
        event(
            5_000,
            EventKind::State,
            Some(Provider::Claude),
            "notes",
            "notes: suspended",
        ),
        event(
            9_000,
            EventKind::State,
            Some(Provider::Codex),
            "Release",
            "Release: compacting",
        ),
        event(
            70_000,
            EventKind::State,
            Some(Provider::Grok),
            "",
            "a state change without a row",
        ),
        event(
            4 * HOUR,
            EventKind::Started,
            None,
            "  ",
            "Started: an unnamed session",
        ),
        event(
            26 * HOUR,
            EventKind::Ended,
            Some(Provider::Cursor),
            "Composer",
            "Composer ended",
        ),
        modelled(30 * HOUR, "gpt-6.1-sol", " ", "Blank effort"),
        modelled(36 * HOUR, "gpt-6.1-sol", "xhigh", "Release"),
    ];
    s
}

/// What the resolver decides: two homes of one account where the newer
/// shows, a tie that shows the first, a home without a reading beside one
/// with, and a home of another account apart; each state of a home, a hold
/// under a live reading and a query beside a cached one; scopes read 4:59
/// and 5:00 before the reading; a reached window, one read well before the
/// reading, one restarted since, and an account's own reason beside a window
/// it names and without one.
fn resolved() -> Snapshot {
    use ttam_core::demo::window;
    use ttam_core::model::{HomeInfo, ResetCredits, Resets};
    const MIN: u64 = 60_000;
    const HOUR: u64 = 60 * MIN;
    let ahead = |ms: u64| Some(NOW + ms);
    let codex = |profile: &str, read: Option<u64>, week: f64| {
        let at = NOW - read.unwrap_or(0);
        account(
            Provider::Codex,
            profile,
            read,
            vec![
                window(None, 10.0, 300, ahead(HOUR), at),
                window(None, week, 10_080, ahead(50 * HOUR), at),
            ],
        )
    };
    let joined = |rows: &mut [&mut AccountUsage]| {
        let id = rows[0].home_id.clone();
        for row in rows {
            row.same_account = Some(id.clone());
        }
    };
    let mut older = codex("older", Some(10 * MIN), 20.0);
    let mut partial = codex("partial", Some(MIN), 99.99);
    partial.windows[0].used_percent = 0.01;
    partial.windows[0].resets_at_ms = None;
    let mut newer = codex("newer", Some(MIN), 30.0);
    newer.status.live = true;
    joined(&mut [&mut older, &mut newer]);
    let mut tie_a = codex("tie-a", Some(3 * MIN), 40.0);
    let mut tie_b = codex("tie-b", Some(3 * MIN), 60.0);
    joined(&mut [&mut tie_a, &mut tie_b]);
    let mut unread = codex("unread", None, 0.0);
    unread.windows.clear();
    let mut read = codex("read", Some(2 * MIN), 50.0);
    joined(&mut [&mut unread, &mut read]);
    // Beside the home that shows: a refusal, a sign-in that has expired, and
    // of the usage resets a reading, a reason and an error.
    let resets = |reading, error: Option<&str>| {
        Some(ResetCredits {
            reading,
            error: error.map(Into::into),
            unavailable: None,
        })
    };
    let mut shown = codex("shown", Some(MIN), 50.0);
    shown.reset_credits = resets(None, Some("the resets were not answered"));
    let mut turned_away = codex("turned-away", Some(3 * MIN), 45.0);
    turned_away.status.error = Some("the usage service answered 429".into());
    turned_away.status.retry_at_ms = ahead(4 * MIN);
    turned_away.reset_credits = resets(
        Some(Resets {
            available: 2,
            next_expires_at_ms: ahead(30 * HOUR),
            observed_at_ms: NOW - 3 * MIN,
        }),
        None,
    );
    let mut ended = codex("ended", None, 0.0);
    ended.windows.clear();
    ended.status.unusable = Some(ttam_core::model::Unusable::Expired);
    ended.note = Some("A synthetic sign-in expired: start the app.".into());
    ended.reset_credits = Some(ResetCredits {
        unavailable: Some("not asked: a synthetic sign-in expired".into()),
        ..ResetCredits::default()
    });
    joined(&mut [&mut turned_away, &mut shown, &mut ended]);
    let mut apart = codex("apart", Some(4 * MIN), 70.0);
    apart.same_account = Some("codex:elsewhere".into());
    let unseen = codex("unseen", Some(25 * MIN), 10.0);
    let mut refused = codex("refused", Some(6 * MIN), 10.0);
    refused.status.error = Some("the usage service turned the request away".into());
    refused.status.retry_at_ms = ahead(2 * MIN);
    let mut held = codex("held", Some(18_000), 10.0);
    held.status.live = true;
    // A wait that is over.
    held.status.retry_at_ms = Some(NOW - 5_000);
    let mut asked = codex("asked", Some(14 * MIN), 10.0);
    asked.status.refreshing = true;
    let mut asking = codex("asking", None, 0.0);
    asking.windows.clear();
    asking.status.refreshing = true;
    let mut unused = codex("unused", Some(3 * HOUR), 10.0);
    unused.status.unusable = Some(ttam_core::model::Unusable::Expired);
    let mut elsewhere = codex("elsewhere", None, 0.0);
    elsewhere.windows.clear();
    elsewhere.status.unusable = Some(ttam_core::model::Unusable::NotReadHere);
    elsewhere.status.unavailable =
        Some("The sign-in is kept in a synthetic vault, which TTAM does not read.".into());
    let mut overridden = codex("overridden", None, 0.0);
    overridden.windows.clear();
    overridden.status.unusable = Some(ttam_core::model::Unusable::Overridden);
    overridden.status.unavailable = Some("Its settings.json sets a synthetic name.".into());
    let mut reached = codex("reached", Some(MIN), 100.0);
    reached.windows[1].limited = Some("weekly_limit".into());
    reached.windows[0].limited = Some("five_hour".into());
    reached.windows[0].resets_at_ms = Some(NOW - MIN);
    // A reached week read ten minutes before the reading: the mark, and the
    // week's own age.
    let mut reached_older = codex("reached-older", Some(MIN), 100.0);
    reached_older.status.live = true;
    reached_older.windows[1].limited = Some("weekly_limit".into());
    reached_older.windows[1].observed_at_ms = NOW - 11 * MIN;
    let mut named = codex("named", Some(MIN), 100.0);
    named.status.limited = Some("seven_day".into());
    // The account record named the week but had no window. The week
    // came from another record and cannot clear the account's limit.
    let mut separate = codex("separate", Some(30 * MIN), 70.0);
    separate.status.limited = Some("weekly_limit".into());
    separate.windows[1].resets_at_ms = Some(NOW - 10 * MIN);
    // Fast weeks: one whose use a reached five-hour limit only pauses, one
    // that would run out within that pause, one that its account's own limit
    // stops, and one that would run out when exactly nine tenths of it have
    // passed, as five hours in `exact` would. A reached week stops the fast
    // five hours beside it, as does a model family's week in `family`, whose
    // provider only says that all of it is used.
    let mut paused = codex("paused", Some(MIN), 90.0);
    paused.windows[0].used_percent = 100.0;
    paused.windows[0].limited = Some("five_hour".into());
    paused.status.limited = Some("five_hour".into());
    paused.status.limit_from_window = true;
    let mut within = codex("within", Some(MIN), 99.9);
    within.windows[0] = paused.windows[0].clone();
    within.status = paused.status.clone();
    let mut exact = codex("exact", Some(0), 10.0);
    exact.windows[0].used_percent = 32.0;
    exact.windows[0].resets_at_ms = Some(NOW + 300 * MIN - 5_184_000);
    let mut family = codex("family", Some(0), 100.0);
    family.windows[0].used_percent = 70.0;
    family.windows[0].resets_at_ms = ahead(2 * HOUR);
    for window in &mut family.windows {
        window.scope = Some("Gemini".into());
    }
    let mut stopped = codex("stopped", Some(MIN), 100.0);
    stopped.windows[0].used_percent = 90.0;
    stopped.windows[0].resets_at_ms = ahead(2 * HOUR);
    stopped.windows[1].limited = Some("weekly_limit".into());
    let mut edge = codex("edge", Some(0), 50.0);
    edge.windows[1].resets_at_ms = ahead(55 * 10_080 * MIN / 100);
    // Five hours just begun and a week about to reset, each with half a
    // percent of its time behind or before it, and a millisecond more.
    let ends = |label, more| {
        let mut ends = codex(label, Some(0), 20.0);
        ends.windows[0].resets_at_ms = ahead(300 * MIN - 300 * MIN / 200 - more);
        ends.windows[1].resets_at_ms = ahead(10_080 * MIN / 200 + more);
        ends
    };
    let mut own = codex("own", Some(MIN), 90.0);
    own.status.limited = Some("spend_cap".into());
    own.status.credits = Some(ttam_core::model::Credits {
        has_credits: true,
        unlimited: false,
        balance: None,
    });
    // The entry repeats a window's reason that names no period, and the
    // window has reset since: the reason was the window's.
    let mut repeated = codex("repeated", Some(MIN), 40.0);
    repeated.windows[0].limited = Some("synthetic_lock".into());
    repeated.windows[0].resets_at_ms = Some(NOW - MIN);
    repeated.status.limited = Some("synthetic_lock".into());
    repeated.status.limit_from_window = true;
    // Same words, but the account's own policy survives the reset.
    let mut policy = codex("policy", Some(MIN), 40.0);
    policy.windows.clone_from(&repeated.windows);
    policy.status.limited.clone_from(&repeated.status.limited);
    // The independent restriction heads the note even with a reached scope.
    let mut scoped_week = window(Some("Fable"), 100.0, 10_080, ahead(HOUR), NOW - MIN);
    scoped_week.limited = Some("weekly_limit".into());
    policy.windows.push(scoped_week);
    let mut scoped_five = window(Some("FABLE"), 100.0, 300, ahead(HOUR), NOW - MIN);
    scoped_five.limited = Some("five_hour_limit".into());
    policy.windows.push(scoped_five);
    // Names that share their words: each label still says which one it is.
    let mut families = codex("families", Some(0), 40.0);
    families.windows = ["Gemini Argon", "Gemini", "Gemini 5 Argon"]
        .map(|scope| window(Some(scope), 40.0, 10_080, ahead(50 * HOUR), NOW))
        .into();
    let mut scoped = account(
        Provider::Claude,
        "claude",
        Some(2_000),
        vec![
            window(None, 40.0, 300, ahead(2 * HOUR), NOW - 2_000),
            window(
                Some("Fable"),
                30.0,
                10_080,
                ahead(50 * HOUR),
                NOW - 2_000 - 299_000,
            ),
            window(
                Some("Haiku"),
                50.0,
                10_080,
                ahead(50 * HOUR),
                NOW - 2_000 - 300_000,
            ),
            // A whole period elapsed without a reported reset time.
            window(Some("Tools"), 25.0, 300, None, NOW - 6 * HOUR),
        ],
    );
    scoped.status.live = true;
    let mut s = accounts_only(vec![
        scoped,
        partial,
        older,
        tie_a,
        unread,
        turned_away,
        shown,
        ended,
        apart,
        newer,
        tie_b,
        read,
        unseen,
        refused,
        held,
        asked,
        asking,
        unused,
        elsewhere,
        overridden,
        reached,
        reached_older,
        named,
        separate,
        paused,
        within,
        exact,
        family,
        stopped,
        edge,
        ends("ends", 0),
        ends("inner", 1),
        own,
        repeated,
        policy,
        families,
    ]);
    s.homes = s
        .account_usage
        .iter()
        .map(|row| HomeInfo {
            id: row.home_id.clone(),
            provider: row.provider,
            label: row.profile.clone(),
            path: format!("{HOME}/{}", row.profile),
            present: (row.profile != "unseen").then_some(true),
        })
        .collect();
    s
}

/// One account of each provider on its default home, none of them read:
/// which periods each provider's card shows without a reading. COVERAGE
/// names a home by the home's name, and keeps the source of a provider TTAM
/// does not know as it is.
fn every_provider() -> Snapshot {
    let mut s = accounts_only(
        Provider::ALL
            .into_iter()
            .map(|provider| account(provider, provider.id(), None, Vec::new()))
            .collect(),
    );
    s.diagnostics = Provider::ALL
        .into_iter()
        .flat_map(|provider| {
            let id = provider.id();
            [
                ttam_core::model::Diagnostic::info(format!("{id}:{id}"), "the default home"),
                ttam_core::model::Diagnostic::info(
                    format!("{id}:{id}-work"),
                    "a home that repeats it",
                ),
                ttam_core::model::Diagnostic::info(format!("{id}:Team"), "a home of its own name"),
            ]
        })
        .chain([
            ttam_core::model::Diagnostic::warning("example:work", "a provider TTAM does not know"),
            ttam_core::model::Diagnostic::warning("collector:", "a source of no home"),
        ])
        .collect();
    s
}

/// The snapshots the cases draw, but the demo, which is the JSON sample.
/// Those for the agents table leave out the parts no cell reads.
fn snapshots() -> Vec<(&'static str, Snapshot)> {
    let mut output = lone();
    output.agents[0].usage = ttam_core::model::Usage {
        output_since_start: Some(725),
        stored_total_tokens: Some(9_000_000),
        ..Default::default()
    };
    let mut no_capacity = shared_without_window();
    agent(&mut no_capacity, "claude-dev-72")
        .usage
        .output_since_start = Some(12_000_000);
    let mut named = vec![
        ("wide", wide_at(NOW)),
        ("unknowns", unknowns()),
        ("bare", bare()),
        ("empty", empty(4)),
        ("collecting", empty(0)),
        ("edges", edges()),
        ("two homes", two_homes()),
        ("two homes one label", two_homes_one_label()),
        ("one label", one_label()),
        ("shared without a window", shared_without_window()),
        ("lone", lone()),
        ("output only", output),
        ("output without capacity", no_capacity),
        ("cli row", cli_row()),
        // A Cursor CLI session among the other providers' rows.
        ("more providers", ttam_core::demo::with_providers_at(NOW)),
        ("pauses", paused()),
        ("projects", worked()),
    ];
    for (_, s) in &mut named {
        s.helpers.clear();
        s.diagnostics.clear();
        s.events.clear();
        s.account_usage.clear();
    }
    named.extend([
        ("providers", providers()),
        ("usage states", usage_states()),
        ("resolved", resolved()),
        ("every provider", every_provider()),
        ("hosts", hosts()),
        ("written", written()),
        ("helpers alone", helpers_alone()),
    ]);
    named
}

const DEMO: &str = "json/snapshot-demo.json";

/// Rows whose activity the wire carries as a value no build of TTAM writes
/// today, by snapshot.
fn unfamiliar(snapshot: &str) -> &'static [(&'static str, &'static str)] {
    match snapshot {
        "edges" => &[("edge-thinking", "thinking")],
        _ => &[],
    }
}

fn cases() -> Vec<Case> {
    let case = |name, snapshot, at_ms, utc_offset_s| Case {
        name,
        snapshot,
        at_ms,
        utc_offset_s,
        waiting: None,
        filter: "",
    };
    let waiting = |name, snapshot, subject| Case {
        waiting: Some((subject, NOW - 12_400)),
        ..case(name, snapshot, NOW, 0)
    };
    let filtered = |name, filter| Case {
        filter,
        ..case(name, DEMO, NOW, 0)
    };
    vec![
        case("demo", DEMO, NOW, 0),
        case("demo, 16 minutes later", DEMO, NOW + 16 * 60_000, 0),
        case("wide", "wide", NOW, 0),
        case(
            "unknowns, an hour east of UTC",
            "unknowns",
            NOW + 1_500,
            3_600,
        ),
        case("bare", "bare", NOW, 0),
        case("empty", "empty", NOW, 0),
        case("collecting", "collecting", NOW, 0),
        waiting("waiting", DEMO, "codex:spare"),
        waiting(
            "collecting, waiting",
            "collecting",
            "the folder /srv/share/a-home-with-a-long-name/.codex",
        ),
        case("edges", "edges", NOW, 0),
        case("two homes", "two homes", NOW, 0),
        case("two homes one label", "two homes one label", NOW, 0),
        case("one label", "one label", NOW, 0),
        case("shared without a window", "shared without a window", NOW, 0),
        case("lone", "lone", NOW, 0),
        case("output only", "output only", NOW, 0),
        case("output without capacity", "output without capacity", NOW, 0),
        case("cli row", "cli row", NOW, 0),
        case("more providers", "more providers", NOW, 0),
        case("pauses", "pauses", NOW, 0),
        case("projects", "projects", NOW, 0),
        case("providers", "providers", NOW, 0),
        case("usage states", "usage states", NOW, 0),
        case("resolved", "resolved", NOW, 0),
        case("every provider", "every provider", NOW, 0),
        case("hosts", "hosts", NOW, 0),
        case("written", "written", NOW, 0),
        case("helpers alone", "helpers alone", NOW, 0),
        filtered("a filter that finds sessions and subagents", "gpt WORKING"),
        filtered("a filter that finds subagents alone", "haiku low scout"),
        filtered("a filter that finds nothing", "zz"),
        Case {
            filter: "cu\u{2069}t",
            ..case("a filter that finds a name as shown", "written", NOW, 0)
        },
    ]
}

/// The demo's rows that match each filter: one for each thing it reads, in
/// the words of the record and in those of the row.
fn filters() -> Vec<Value> {
    let demo = snapshot_at(NOW);
    let filters = [
        " \u{2003}",
        "dev-72",
        "ANTIGRAVITY",
        "codex-work",
        "bec52882d4eb",
        "~/dev/api",
        "pairing-timeout",
        "projects/ttam",
        "claude-opus",
        "opus-5.5·high",
        "6.1-sol medium",
        "explore",
        "t3-code",
        "mcp__playwright",
        "playwright…",
        "quiet",
        "verified shell",
        "reported",
        "3812",
        "codex\u{2003}idle",
        "codex idle zz",
        "failed usage limit",
        "waiting approve",
    ];
    let found = |filter: &str| {
        let view = View::build(&demo, filter, NOW);
        view.selectable().map(|(_, id)| id).collect::<Vec<_>>()
    };
    filters.map(|filter| json!([filter, found(filter)])).into()
}

/// Paths as PROJECT shortens them by the home.
fn paths() -> Vec<Value> {
    let windows = r"C:\Users\Demo";
    [
        ("/home/demo", HOME),
        ("/home/demo/Projects/ttam", HOME),
        ("/home/demo/", "/home/demo/"),
        ("/home/demox/notes", HOME),
        ("/srv/home/demo/notes", HOME),
        (r"c:\users\demo\src\app", windows),
        (r"C:\Users\Demo", r"C:\Users\Demo\"),
    ]
    .into_iter()
    .map(|(path, home)| {
        json!({ "path": path, "home": home, "text": short_path(path, Some(home), usize::MAX) })
    })
    .collect()
}

/// A snapshot as the page receives it. `to_value` would widen each f32 to
/// its f64 digits, which the wire never writes.
fn wire(snapshot: &Snapshot) -> Value {
    serde_json::from_str(&serde_json::to_string(snapshot).unwrap()).unwrap()
}

/// The wire of a named snapshot, with its unfamiliar values written in.
fn patched(name: &str, snapshot: &Snapshot) -> Value {
    let mut value = wire(snapshot);
    for (id, activity) in unfamiliar(name) {
        let rows = value["agents"].as_array_mut().unwrap();
        let row = rows.iter_mut().find(|row| row["row_id"] == *id).unwrap();
        row["activity"] = json!(activity);
    }
    value
}

/// What each formatter writes at both sides of each of its rounding and unit
/// edges.
fn formats() -> Value {
    const DAY: u64 = 86_400_000;
    let tokens_at = [
        0,
        999,
        1_000,
        1_049,
        1_050,
        1_051,
        1_150,
        9_949,
        9_950,
        9_951,
        10_499,
        10_500,
        999_499,
        999_500,
        999_999,
        1_000_000,
        1_005_000,
        1_015_000,
        9_994_999,
        9_995_000,
        9_995_001,
        10_050_000,
        99_949_999,
        99_950_000,
        100_500_000,
        9_007_199_254_740_991,
    ];
    let bytes_at = [
        0,
        1,
        1_023,
        1_024,
        (1 << 20) - 1,
        1 << 20,
        (1 << 20) + (1 << 19) - 1,
        (1 << 20) + (1 << 19),
        (5 << 20) / 2,
        1_048_051_712,
        (1_000 << 20) - 1,
        1_000 << 20,
        (1_075 << 20) - 1,
        1_075 << 20,
        1_127_428_915,
        9_007_199_254_740_991,
    ];
    let percent_at: [f32; 15] = [
        0.0, 0.04, 0.05, 0.15, 0.25, 0.95, 0.99, 1.0, 9.95, 99.94, 99.95, 99.96, 100.0, 100.5,
        101.5,
    ];
    let age_at = [
        0,
        999,
        1_000,
        59_999,
        60_000,
        3_599_999,
        3_600_000,
        3_660_000,
        35_999_999,
        36_000_000,
        DAY - 1,
        DAY,
        DAY + 3_599_999,
        DAY + 3_600_000,
        10 * DAY - 1,
        10 * DAY,
        999 * DAY,
        1_000 * DAY,
    ];
    json!({
        "tokens": tokens_at.map(|n| json!([n, tokens(n)])),
        "out_tokens": tokens_at.map(|n| json!([n, out_tokens(n)])),
        "bytes": bytes_at.map(|n| json!([n, bytes(n)])),
        "percent": percent_at.map(|v| json!([v, percent(v)])),
        "cpu": percent_at.map(|v| json!([v, cpu_text(Some(v))])),
        "age": age_at.map(|ms| json!([ms, age(ms)])),
        "credits": credits_at().iter().map(|&text| json!([text, credit_balance(text)])).collect::<Vec<_>>(),
    })
}

/// Credit balances at the edges of how a number can be written: exponents
/// with leading zeros, at and past the bounds kept and past the integers the
/// terminal parses, negative zero, a fraction that rounds up into one more
/// digit or one more group, and text that is no number.
fn credits_at() -> Vec<&'static str> {
    vec![
        "53137.25257",
        "1200.5",
        "-12345.5",
        "2.5e16",
        "0.5e-1",
        "1e00000000000000000002",
        "1e+00000000000000000002",
        "1e-00000000000000000001",
        "5e-0001",
        "1e0000000000000000000000000000001000",
        "1e0000000000000000000000000000001001",
        "1e1000",
        "1e1001",
        "1e-1000",
        "1e-1001",
        "1e9223372036854775807",
        "1e9223372036854775808",
        "1e-9223372036854775808",
        "1e-9223372036854775809",
        "1e-0",
        "1e+0",
        "-0",
        "-0.0",
        "-0e5",
        "-0.4",
        "-0.5",
        "+0",
        "0.5",
        "0.49",
        ".5",
        "5.",
        "999.5",
        "9999.4",
        "9999.5",
        "99999.5",
        "999999.5",
        "-9999.5",
        "9.9995e3",
        "0.00099995e7",
        "00012345",
        "123456789012345678901.5",
        " 42 ",
        "\t7\n",
        "1,200",
        "1e",
        "1e+",
        "1e+-1",
        "1e--1",
        "e5",
        ".",
        "-",
        "+",
        "",
        "1.2.3",
        "0x10",
        "inf",
        "NaN",
    ]
}

/// Text in each class of cluster the terminal measures: wide, fullwidth and
/// halfwidth, zero-width, combining and emoji sequences, with its width and
/// how `truncate` cuts it at each width up to one past it.
fn widths() -> Vec<Value> {
    [
        "plain ascii",
        "\u{ff76}\u{ff9e}\u{ff77}\u{ff9e}\u{ff78}\u{ff9e}\u{ff79}\u{ff9e}\u{ff7a}\u{ff9e}\u{ff7b}\u{ff9e}\u{ff7c}\u{ff9e}",
        "\u{ff76}\u{3099}\u{ff77}\u{3099}\u{ff78}\u{3099}",
        "\u{30ab}\u{3099}\u{30ad}\u{3099}",
        "日本語テキスト",
        "ｈｅｌｌｏ",
        "한국어 \u{1100}\u{1161}\u{11a8}",
        "e\u{301}le\u{300}ve Z\u{351}\u{352}\u{353}",
        "a\u{200b}b\u{ad}c\u{feff}d\u{200d}e",
        "a\u{7}b\u{1b}c",
        "👩\u{200d}👩\u{200d}👧\u{200d}👦 family",
        "👍🏽 ok ☝🏽",
        "❤\u{fe0f} ❤ ❤\u{fe0f}\u{200d}🔥 ❤\u{200d}🔥",
        "⌚\u{fe0e} ⌚ ⌚\u{fe0f}",
        "1\u{fe0f}\u{20e3} #\u{fe0f}\u{20e3} 1\u{20e3}",
        "🇳🇱🇧🇪 🇳",
        "🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f} flag",
        "🧑🏽\u{200d}💻 dev",
        "नमस्ते क्षत्रिय",
        "กำ ไทย",
        "لا عربي",
        "葛\u{e0100} 漢\u{fe00}",
        "abc日本😀x",
        "↳ ▍━╌▁█ ·…",
    ]
    .into_iter()
    .map(|text| {
        let width = tw(text);
        let cuts: Vec<String> = (0..=width + 1).map(|cells| truncate(text, cells)).collect();
        json!({ "text": text, "width": width, "cuts": cuts })
    })
    .collect()
}

fn fixture() -> String {
    let mut named = serde_json::Map::new();
    let mut by_name = HashMap::new();
    for (name, mut snapshot) in snapshots() {
        // Several cases change the demo's owners or liveness.
        ttam_core::kill::list_actions(&mut snapshot, &[]);
        for agent in &snapshot.agents {
            let state = agent.activity;
            let asks = agent.waiting_for.is_none() || state == Activity::Waiting;
            let failed = agent.failure.is_none() || state == Activity::Failed;
            assert!(asks && failed, "{name}: {} is {state:?}", agent.id);
        }
        named.insert(name.into(), patched(name, &snapshot));
        by_name.insert(name, snapshot);
    }
    by_name.insert(DEMO, snapshot_at(NOW));
    let cases: Vec<Value> = cases()
        .iter()
        .map(|case| case_value(case, &by_name[case.snapshot], unfamiliar(case.snapshot)))
        .collect();
    let value = json!({
        "column_order": COLUMN_ORDER.map(col_id),
        "cases": cases,
        "filters": filters(),
        "paths": paths(),
        "formats": formats(),
        "widths": widths(),
        "end": end(),
        "snapshots": named,
    });
    let mut out = String::new();
    write_value(&mut out, &value, 0);
    out + "\n"
}

/// What the terminal says around its confirmation to end a session, and the
/// browser view's own words for what only it meets, which the page writes.
fn end() -> Value {
    use crate::confirm;
    use ttam_core::kill;
    let why = kill::UNOBSERVED;
    json!({
        "heading": confirm::HEADING,
        "demo_note": confirm::DEMO_NOTE,
        "demo_outcome": confirm::DEMO_OUTCOME,
        "dwell_ms": confirm::DWELL.as_millis() as u64,
        "cannot": [[why, confirm::cannot(why)]],
        "cancelled": [[null, confirm::cancelled(None)], [why, confirm::cancelled(Some(why))]],
        "ending": [[4242, confirm::ending(4242)]],
        "gone": kill::Refusal::NoMatch(String::new()).brief(),
        "gone_from": [["work", confirm::unobserved_in("work")]],
        "nothing_else": confirm::ends_text(&kill::Ends::default()),
        "refusals": confirm::PAGE_REFUSALS.into_iter().map(|(reason, why)| (reason.to_owned(), json!(why))).collect::<serde_json::Map<_, _>>(),
        "no_answer": confirm::PAGE_NO_ANSWER,
        "unknown": confirm::PAGE_UNKNOWN,
    })
}

/// `value` indented down to the depth of a table row or a snapshot's agent,
/// each deeper value on one line, so a changed cell shows as one changed row.
fn write_value(out: &mut String, value: &Value, depth: usize) {
    const OPEN: usize = 4;
    let indent = |depth: usize| "  ".repeat(depth);
    let mut list = |open: char, close: char, items: Vec<(Option<&String>, &Value)>| {
        out.push(open);
        out.push('\n');
        let count = items.len();
        for (index, (name, item)) in items.into_iter().enumerate() {
            out.push_str(&indent(depth + 1));
            if let Some(name) = name {
                out.push_str(&Value::String(name.clone()).to_string());
                out.push_str(": ");
            }
            write_value(out, item, depth + 1);
            out.push_str(if index + 1 < count { ",\n" } else { "\n" });
        }
        out.push_str(&indent(depth));
        out.push(close);
    };
    match value {
        Value::Array(items) if depth < OPEN && !items.is_empty() => {
            list('[', ']', items.iter().map(|item| (None, item)).collect());
        }
        Value::Object(fields) if depth < OPEN && !fields.is_empty() => {
            list('{', '}', fields.iter().map(|(k, v)| (Some(k), v)).collect());
        }
        _ => out.push_str(&value.to_string()),
    }
}

const WIDTHS: &str = "web/widths.js";

/// What the terminal's width rule says of each code point, found by asking
/// `gw` itself: unicode-width's own width of the character alone, and how it
/// joins the characters around it in one cluster. The bits are those of
/// web/cells.js.
fn width_class(c: char) -> u8 {
    let gw = |text: String| gw(&text);
    let sound_mark = u8::from(matches!(c, '\u{ff9e}' | '\u{ff9f}'));
    let alone = gw(c.to_string()) as u8 - sound_mark;
    let after = |tail: &str| gw(format!("{c}{tail}"));
    let woman = "\u{200d}\u{1f469}";
    let presentation = if alone == 0 {
        after("\u{fe0f}") == 2
    } else {
        after(&format!("\u{fe0f}{woman}")) == 2
    };
    let modifier_base = alone > 0 && after("\u{1f3fb}") == 2;
    let text_presentation = alone != 1 && after("\u{fe0e}") == 1;
    let emoji = alone == 2 && after(woman) == 2 && !matches!(c, '\u{1f3fb}'..='\u{1f3ff}');
    alone
        | u8::from(emoji) << 2
        | u8::from(presentation) << 3
        | u8::from(modifier_base) << 4
        | u8::from(text_presentation) << 5
}

/// web/widths.js: each run of code points with one class, as the distance
/// from the previous run's start and the class.
fn widths_module() -> String {
    let (mut starts, mut classes) = (Vec::new(), Vec::new());
    let mut at = 0u32;
    let mut current = None;
    for cp in 0..=0x10_ffffu32 {
        let Some(c) = char::from_u32(cp) else {
            continue;
        };
        let class = width_class(c);
        if current != Some(class) {
            starts.push((cp - at).to_string());
            classes.push(class.to_string());
            at = cp;
            current = Some(class);
        }
    }
    let list = |items: Vec<String>| {
        let mut out = String::new();
        for line in items.chunks(40) {
            out.push_str("  ");
            out.push_str(&line.join(", "));
            out.push_str(",\n");
        }
        out
    };
    format!(
        "// Generated by crates/ttam/src/ui/web_cells.rs from the terminal's own width rule, which is the\n\
         // unicode-width crate's (MIT OR Apache-2.0, https://github.com/unicode-rs/unicode-width).\n\
         // Refresh with `TTAM_BLESS=1 cargo test web_cells`.\n\n\
         /** How far each run of code points starts after the one before. */\n\
         export const STARTS = [\n{}];\n\n\
         /** Each run's class: its width alone and how it joins a cluster, as web/cells.js reads it. */\n\
         export const CLASSES = [\n{}];\n",
        list(starts),
        list(classes)
    )
}

/// `text` as the committed `file`, a path from the repository's root, holds
/// it, or the file written anew under `TTAM_BLESS`.
fn assert_committed(file: &str, text: &str) {
    let path = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).join(file);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(text) {
        assert!(
            std::env::var_os("TTAM_BLESS").is_some(),
            "{file} changed; review and refresh with TTAM_BLESS=1 cargo test web_cells"
        );
        std::fs::write(&path, text).unwrap();
    }
}

#[test]
fn web_widths_match_the_committed_module() {
    assert_committed(WIDTHS, &widths_module());
}

#[test]
fn web_cells_match_the_committed_fixture() {
    use ttam_core::wire::schema_check::{SNAPSHOT, Schemas};
    let (strict, published) = (Schemas::load(), Schemas::published());
    for (name, snapshot) in snapshots() {
        strict.assert_valid(SNAPSHOT, None, &wire(&snapshot));
        // An unfamiliar value is one the published contract allows.
        published.assert_valid(SNAPSHOT, None, &patched(name, &snapshot));
    }
    assert_committed(FIXTURE, &fixture());
}
