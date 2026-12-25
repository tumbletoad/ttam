use super::Case;
use crate::ui::{
    EVENTS_MAX, LiveUsage, QUIET_AFTER_MS, Versions, ViewContext, blocks,
    cards::{coverage_items, coverage_title, event_segs, helper_segs, sorted_events},
    columns::{Col, ColumnPlan, CtxMode, plan_columns},
    dashboard::card_title,
    pauses,
    plan::{
        Account, accounts,
        details::{self, Detail},
        group::GroupUsage,
    },
    projects, resources,
    session::detail_sections,
    stale_after,
    summary::summary,
    table::{
        cell, column_header,
        groups::{Piece, group_heading, host_line},
    },
    text::{Align, Seg, line_of, no_sessions, seg, truncate},
    theme::{Palette, Role, Theme},
    timeline,
    view::{Row, Shown, View},
};
use ratatui::style::Modifier;
use serde_json::{Value, json};
use std::time::Duration;
use ttam_core::demo::HOME;
use ttam_core::model::{ProcessKey, Provider, Snapshot};

/// Wider than any table the export draws, so no cell is cut.
const UNLIMITED: usize = 100_000;

pub(super) fn col_id(col: Col) -> &'static str {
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

/// The cells of one case, as the terminal view draws them. A row in `unfamiliar` has an
/// activity the terminal cannot hold, which the contract reads as unknown.
pub(super) fn case_value(case: &Case, snapshot: &Snapshot, unfamiliar: &[(&str, &str)]) -> Value {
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
