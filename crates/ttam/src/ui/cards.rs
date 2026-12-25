//! The EVENTS, HELPERS and COVERAGE cards.

use super::{
    COVERAGE_MAX, GAP, HELPERS_MAX, ViewContext,
    dashboard::{card_block, card_inner, card_title},
    plan::source_name,
    state::{MIN_WIDTH, UiState},
    text::{
        Align, Seg, age, age_cells, bytes, clean, fit, plural, put, put_line, said, seg,
        short_effort, short_model, truncate, tw, width_of, wrap, wrap_words,
    },
    theme::{Role, Theme},
    view::View,
    waiting,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::Widget,
};
use std::time::Duration;
use ttam_core::model::{Diagnostic, Event, EventKind, Severity, Snapshot};

/// Events newest first, even if a producer stored them in another order.
pub(super) fn sorted_events(snapshot: &Snapshot) -> Vec<&Event> {
    let mut events: Vec<_> = snapshot.events.iter().collect();
    events.sort_by_key(|event| std::cmp::Reverse(event.at_ms));
    events
}

/// Keep the name and mark together. Add the action as a whole word, then
/// the provider. Models appear only when all lines fit with them at the
/// requested spacing, so a missing model on such a line means none was known.
pub(super) fn event_segs(
    events: &[&Event],
    at_ms: u64,
    t: Theme,
    spacing: usize,
    width: usize,
) -> Vec<Vec<Seg>> {
    let cells = age_cells(events.iter().map(|e| at_ms.saturating_sub(e.at_ms)));
    // Leave one cell either side of the mark.
    let room = width.saturating_sub(cells + 3);
    let mut lines: Vec<_> = events.iter().map(|e| event_line(e, t)).collect();
    let widest = lines.iter().map(|l| l.plain_width).max().unwrap_or(0);
    if widest > room {
        // Compare names as they appear at the smallest size so widening the
        // window never takes away the provider that told two sessions apart.
        let narrow = usize::from(MIN_WIDTH).saturating_sub(cells + 3).min(room);
        let names: Vec<_> = lines.iter().map(|l| truncate(&l.label, narrow)).collect();
        for (i, line) in lines.iter_mut().enumerate() {
            if line.plain_width > room {
                let shared = names
                    .iter()
                    .enumerate()
                    .any(|(j, name)| name == &names[i] && events[j].provider != events[i].provider);
                if shared && events[i].provider.is_some() {
                    // Two letters and an ellipsis distinguish Claude, Codex and Cursor.
                    line.provider_width = room.saturating_sub(tw(&line.label) + tw(" · ")).max(3);
                } else {
                    line.provider_width = 0;
                }
                if line.provider_width > 0 || line.action_width > room {
                    line.verb.clear();
                }
            }
        }
        // A name can be another name plus its action. Resolve the longest
        // names first since dropping one action can reveal another clash.
        let mut order: Vec<_> = (0..lines.len()).collect();
        order.sort_unstable_by_key(|&i| std::cmp::Reverse(lines[i].label.len()));
        for i in order {
            let line = &lines[i];
            if !line.verb.is_empty()
                && lines.iter().enumerate().any(|(j, other)| {
                    // A shared provider can reappear as the window grows.
                    let same = events[i].provider == events[j].provider;
                    let hidden = line.provider_width == 0 && other.provider_width == 0;
                    (same || hidden)
                        && other.verb.is_empty()
                        && other.mark == line.mark
                        && other.label.strip_prefix(&line.label) == Some(line.verb.as_str())
                })
            {
                lines[i].verb.clear();
            }
        }
    }
    let extra = spacing.min(room.saturating_sub(widest) / 2);
    let available = room - 2 * extra;
    let with_models = extra == spacing
        && lines
            .iter()
            .all(|l| l.plain_width + model_width(&l.model) <= available);
    let pad = " ".repeat(1 + extra);
    events
        .iter()
        .zip(lines)
        .map(|(event, line)| {
            let age = age(at_ms.saturating_sub(event.at_ms));
            let mut segs = vec![
                seg(format!("{age:>cells$}"), t.s(Role::Dim)),
                seg(format!("{pad}{}{pad}", line.mark), t.s(line.role)),
            ];
            if line.provider_width > 0
                && let Some(provider) = event.provider
            {
                let name = truncate(provider.label(), line.provider_width);
                segs.push(seg(name, t.s(t.provider_detail(provider))));
                segs.push(seg(" · ", t.s(Role::Dim)));
            }
            if with_models && !line.model.is_empty() {
                segs.extend(line.model);
                segs.push(seg(" · ", t.s(Role::Dim)));
            }
            segs.push(seg(line.label, t.s(Role::Text)));
            if !line.verb.is_empty() {
                segs.push(seg(line.verb, t.s(Role::Subtle)));
            }
            segs
        })
        .collect()
}

fn model_width(model: &[Seg]) -> usize {
    if model.is_empty() {
        0
    } else {
        width_of(model) + tw(" · ")
    }
}

struct EventLine {
    mark: &'static str,
    role: Role,
    model: Vec<Seg>,
    label: String,
    verb: String,
    provider_width: usize,
    /// Name and action, then both with the provider.
    action_width: usize,
    plain_width: usize,
}

fn event_line(event: &Event, t: Theme) -> EventLine {
    let name = said(Some(&event.label));
    let (mark, role, verb) = match event.kind {
        EventKind::Started => ("▲", Role::Green, "started".to_owned()),
        EventKind::Ended => ("▼", Role::Red, "ended".to_owned()),
        EventKind::State => {
            let word = event
                .message
                .strip_prefix(&format!("{}: ", event.label))
                .map(str::trim)
                .filter(|w| !w.is_empty() && !event.label.is_empty())
                .unwrap_or("changed state");
            let (mark, role) = match word {
                "waiting" => ("◆", Role::Yellow),
                "failed" => ("✗", Role::Red),
                "suspended" => ("‖", Role::Purple),
                _ => ("◇", Role::Dim),
            };
            (mark, role, clean(word))
        }
    };
    let mut model = Vec::new();
    if let Some(name) = event.model.as_deref() {
        model.push(seg(short_model(name), t.s(Role::Accent)));
        if let Some(effort) = short_effort(event.effort.as_deref()) {
            model.push(seg("·", t.s(Role::Dim)));
            model.push(seg(effort, t.s(Role::Accent)));
        }
    }
    let (label, verb) = match name {
        Some(name) => (name, format!(" {verb}")),
        None => (clean(&event.message), String::new()),
    };
    let action_width = tw(&label) + tw(&verb);
    let provider_width = event.provider.map_or(0, |p| tw(p.label()));
    EventLine {
        mark,
        role,
        model,
        action_width,
        provider_width,
        plain_width: action_width + event.provider.map_or(0, |_| provider_width + tw(" · ")),
        label,
        verb,
    }
}

/// Use fixed columns on the dashboard. In a narrow card the compact
/// list can keep more of a name and disambiguate similar names.
fn dashboard_events(
    events: &[&Event],
    at_ms: u64,
    t: Theme,
    spacing: usize,
    width: usize,
) -> Vec<Line<'static>> {
    let ages = age_cells(events.iter().map(|e| at_ms.saturating_sub(e.at_ms)));
    let rows: Vec<_> = events.iter().map(|e| event_line(e, t)).collect();
    let widest = |size: fn(&EventLine) -> usize| rows.iter().map(size).max().unwrap_or(0);
    let provider = widest(|r| r.provider_width);
    let action = widest(|r| tw(&r.verb));
    let name = widest(|r| tw(&r.label));
    let fixed = ages + 1 + provider + action;
    let gaps = 2 + usize::from(provider > 0);
    if width < 48 || width < fixed + gaps + name.min(24) {
        return event_segs(events, at_ms, t, spacing, width)
            .into_iter()
            .map(|s| Line::from(fit(s, width, Align::Left)))
            .collect();
    }
    let gap = (1 + spacing).min(((width - fixed).saturating_sub(name) / gaps).max(1));
    let room = width - fixed - gaps * gap;
    let model = widest(|r| width_of(&r.model));
    let with_model = model > 0 && gap == 1 + spacing && name + model + gap <= room;
    let label = room - if with_model { model + gap } else { 0 };
    let pad = " ".repeat(gap);
    rows.into_iter()
        .zip(events)
        .map(|(row, event)| {
            let age = age(at_ms.saturating_sub(event.at_ms));
            let mut spans = vec![
                Span::styled(format!("{age:>ages$}{pad}"), t.s(Role::Dim)),
                Span::styled(format!("{}{pad}", row.mark), t.s(row.role)),
            ];
            if provider > 0 {
                let app = event
                    .provider
                    .map(|p| seg(p.label(), t.s(t.provider_detail(p))));
                spans.extend(fit(app.into_iter().collect(), provider, Align::Left));
                spans.push(Span::raw(pad.clone()));
            }
            if with_model {
                spans.extend(fit(row.model, model, Align::Left));
                spans.push(Span::raw(pad.clone()));
            }
            spans.extend(fit(
                vec![seg(row.label, t.s(Role::Text))],
                label,
                Align::Left,
            ));
            spans.extend(fit(
                vec![seg(row.verb, t.s(Role::Subtle))],
                action,
                Align::Right,
            ));
            Line::from(spans)
        })
        .collect()
}

pub(super) fn draw_events_card(
    buf: &mut Buffer,
    rect: Rect,
    view: &View<'_>,
    state: &UiState,
    ctx: &ViewContext,
    at_ms: u64,
    shown: usize,
) {
    let t = ctx.theme;
    let spacing = state.layout.spacing.into();
    let events = sorted_events(view.s);
    let more = events.len().saturating_sub(shown);
    let title = card_title(t, "EVENTS", (more > 0).then(|| format!("{more} more")));
    let mut block = card_block(t, title, Role::Track);
    if more > 0 {
        block = block.title_bottom(state.pane_key(t, "E", "events", rect.width));
    }
    let inner = card_inner(rect);
    if events.is_empty() {
        put(
            buf,
            inner.x,
            inner.y,
            inner.width as usize,
            vec![seg(
                "No starts or exits since TTAM opened.",
                t.s(Role::Shade),
            )],
            Align::Left,
        );
    }
    let width = inner.width as usize;
    let lines = shown.min(inner.height as usize).min(events.len());
    for (index, line) in dashboard_events(&events[..lines], at_ms, t, spacing, width)
        .iter()
        .enumerate()
    {
        put_line(buf, inner.x, inner.y + index as u16, width, line);
    }
    block.render(rect, buf);
}

/// One helper: its mark, label, detail, memory and PID, with `gap` cells
/// between the columns.
fn helper_line(
    helper: &ttam_core::model::Helper,
    label_w: usize,
    pid_w: usize,
    width: usize,
    gap: usize,
    t: Theme,
) -> Vec<Span<'static>> {
    let [mark, label, detail, mem, pid] = helper_segs(helper, t);
    let detail_w = width.saturating_sub(2 + label_w + gap + gap + 5 + gap + pid_w);
    let space = || Span::raw(" ".repeat(gap));
    let mut spans = fit(vec![mark], 2, Align::Left);
    spans.extend(fit(vec![label], label_w, Align::Left));
    spans.push(space());
    spans.extend(fit(vec![detail], detail_w, Align::Left));
    spans.push(space());
    spans.extend(fit(vec![mem], 5, Align::Right));
    spans.push(space());
    spans.extend(fit(vec![pid], pid_w, Align::Right));
    spans
}

/// A helper's mark, label, detail, memory and PID.
pub(super) fn helper_segs(helper: &ttam_core::model::Helper, t: Theme) -> [Seg; 5] {
    let role = helper.provider.map_or(Role::Dim, |p| t.provider(p));
    [
        seg("■ ", t.s(role)),
        seg(clean(&helper.label), t.s(Role::Text)),
        seg(
            clean(helper.detail.as_deref().unwrap_or("")),
            t.s(Role::Dim),
        ),
        seg(bytes(helper.rss_bytes), t.s(Role::Soft)),
        seg(helper.owner.pid.to_string(), t.s(Role::Faint)),
    ]
}

pub(super) fn draw_helpers_card(
    buf: &mut Buffer,
    rect: Rect,
    view: &View<'_>,
    ctx: &ViewContext,
    spacing: usize,
) {
    let t = ctx.theme;
    let s = view.s;
    let block = card_block(
        t,
        card_title(t, "HELPERS", Some("not counted as agents".into())),
        Role::Track,
    );
    let inner = card_inner(rect);
    let width = inner.width as usize;
    let label_w = s
        .helpers
        .iter()
        .map(|h| tw(&clean(&h.label)))
        .max()
        .unwrap_or(0)
        .min(26)
        .min(width / 2);
    let pid_w = s
        .helpers
        .iter()
        .take(HELPERS_MAX)
        .map(|h| h.owner.pid.to_string().len())
        .fold(5, usize::max);
    for (index, helper) in s.helpers.iter().take(HELPERS_MAX).enumerate() {
        if index as u16 >= inner.height {
            break;
        }
        let line = Line::from(helper_line(helper, label_w, pid_w, width, GAP + spacing, t));
        put_line(buf, inner.x, inner.y + index as u16, width, &line);
    }
    if s.helpers.len() > HELPERS_MAX && (HELPERS_MAX as u16) < inner.height {
        put(
            buf,
            inner.x,
            inner.y + HELPERS_MAX as u16,
            width,
            vec![seg(
                format!("+{} more", s.helpers.len() - HELPERS_MAX),
                t.s(Role::Shade),
            )],
            Align::Left,
        );
    }
    block.render(rect, buf);
}

fn coverage_mark(severity: Severity, t: Theme) -> Seg {
    match severity {
        Severity::Info => seg("○", t.s(Role::Dim)),
        Severity::Warning => seg("◐", t.s(Role::Yellow)),
        Severity::Error => seg("✗", t.s(Role::Red)),
    }
}

fn coverage_text(severity: Severity, t: Theme) -> Style {
    t.s(if severity == Severity::Info {
        Role::Dim
    } else {
        Role::Text
    })
}

fn exit_text(interval: Duration) -> String {
    format!(
        "exits are detected at the next collection (every {})",
        interval_text(interval)
    )
}

pub(super) fn interval_text(interval: Duration) -> String {
    let ms = interval.as_millis();
    if ms.is_multiple_of(1000) {
        format!("{} s", ms / 1000)
    } else {
        format!("{:.2} s", interval.as_secs_f64())
    }
}

/// Keep a line for every visible note before wrapping longer messages.
pub(super) fn coverage_lines(
    view: &View<'_>,
    ctx: &ViewContext,
    width: usize,
    mut spare: usize,
) -> Vec<Line<'static>> {
    let t = ctx.theme;
    let items = coverage_items(view.s, ctx.interval, t);
    let notes = items.len() - 1;
    let max = COVERAGE_MAX;
    let mut lines = Vec::new();
    for mut item in items.into_iter().take(1 + max) {
        let indent = width_of(&item[..item.len() - 1]);
        if spare > 0 && width_of(&item) > width && width >= indent + 12 {
            let message = item.last().unwrap();
            let parts = wrap_words(message.text.split(' '), width - indent);
            if parts.len() <= 1 + spare.min(2) {
                let style = message.style;
                spare -= parts.len() - 1;
                item.pop();
                for part in parts {
                    item.push(seg(part, style));
                    lines.push(Line::from(fit(item, width, Align::Left)));
                    item = vec![seg(" ".repeat(indent), Style::default())];
                }
                continue;
            }
        }
        lines.push(Line::from(fit(item, width, Align::Left)));
    }
    if notes > max {
        lines.push(Line::from(fit(
            vec![seg(format!("+{} more", notes - max), t.s(Role::Shade))],
            width,
            Align::Left,
        )));
    }
    lines
}

/// The notes of a pass, gaps first.
pub(crate) fn sorted_diagnostics(s: &Snapshot) -> Vec<&Diagnostic> {
    let mut diagnostics: Vec<_> = s.diagnostics.iter().collect();
    diagnostics.sort_by_key(|d| match d.severity {
        Severity::Error => 0,
        Severity::Warning => 1,
        Severity::Info => 2,
    });
    diagnostics
}

/// What COVERAGE says: when exits are seen, then every note, gaps first.
pub(super) fn coverage_items(s: &Snapshot, interval: Duration, t: Theme) -> Vec<Vec<Seg>> {
    let mut items = vec![vec![
        seg("○ ", t.s(Role::Dim)),
        seg(exit_text(interval), t.s(Role::Subtle)),
    ]];
    items.extend(sorted_diagnostics(s).into_iter().map(|diagnostic| {
        vec![
            coverage_mark(diagnostic.severity, t),
            seg(
                format!(" {}", source_name(&diagnostic.source)),
                t.s(Role::Subtle),
            ),
            seg("  ", Style::default()),
            seg(
                clean(&diagnostic.message),
                coverage_text(diagnostic.severity, t),
            ),
        ]
    }));
    items
}

/// COVERAGE's title: how many of its notes are gaps.
pub(super) fn coverage_title(s: &Snapshot, t: Theme) -> Vec<Seg> {
    let gaps = s
        .diagnostics
        .iter()
        .filter(|d| d.severity != Severity::Info)
        .count();
    card_title(
        t,
        "COVERAGE",
        (gaps > 0).then(|| plural(gaps, "gap", "gaps")),
    )
}

pub(super) fn draw_coverage_card(
    buf: &mut Buffer,
    rect: Rect,
    view: &View<'_>,
    state: &UiState,
    ctx: &ViewContext,
    lines: &[Line<'_>],
) {
    let t = ctx.theme;
    let block = card_block(t, coverage_title(view.s, t), Role::Track)
        .title_bottom(state.pane_key(t, "C", "notes", rect.width));
    let inner = card_inner(rect);
    for (index, line) in lines.iter().take(inner.height as usize).enumerate() {
        put_line(
            buf,
            inner.x,
            inner.y + index as u16,
            inner.width as usize,
            line,
        );
    }
    block.render(rect, buf);
}

pub(super) fn coverage_label(severity: Severity) -> &'static str {
    match severity {
        Severity::Info => "info",
        Severity::Warning => "gap",
        Severity::Error => "error",
    }
}

pub(super) fn coverage_detail_lines(
    view: &View<'_>,
    ctx: &ViewContext,
    width: usize,
) -> Vec<Line<'static>> {
    let t = ctx.theme;
    let s = view.s;
    let mut lines = Vec::new();
    if let Some(stall) = &ctx.waiting {
        // A filename can contain consecutive spaces.
        for part in wrap_words(waiting(stall, view.at_ms).split(' '), width) {
            lines.push(Line::styled(part, t.bold(Role::Yellow)));
        }
        if s.generation == 0 || s.diagnostics.is_empty() {
            return lines;
        }
        lines.push(Line::default());
        lines.push(Line::styled("Last scan", t.bold(Role::Bright)));
    }
    if s.generation == 0 {
        return vec![Line::styled("Collecting…", t.s(Role::Dim))];
    }
    if s.diagnostics.is_empty() {
        lines.push(Line::styled("No coverage notes.", t.s(Role::Subtle)));
    }
    let indented = width.saturating_sub(2);
    for d in sorted_diagnostics(s) {
        let mark = coverage_mark(d.severity, t);
        let heading = format!(
            "{} · {}",
            coverage_label(d.severity),
            source_name(&d.source)
        );
        for (i, part) in wrap(&heading, indented).into_iter().enumerate() {
            let bullet = if i == 0 { &mark.text } else { " " };
            lines.push(Line::styled(format!("{bullet} {part}"), mark.style));
        }
        for part in wrap(&clean(&d.message), indented) {
            lines.push(Line::styled(
                format!("  {part}"),
                coverage_text(d.severity, t),
            ));
        }
    }
    if ctx.waiting.is_none() {
        lines.push(Line::default());
        for part in wrap(&exit_text(ctx.interval), width) {
            lines.push(Line::styled(part, t.s(Role::Dim)));
        }
    }
    lines
}
