//! The EVENTS, HELPERS and COVERAGE cards.

use super::{
    COVERAGE_MAX, EVENTS_MAX, GAP, HELPERS_MAX, ViewContext,
    dashboard::{card_block, card_inner, card_title},
    plan::source_name,
    state::UiState,
    text::{
        Align, Seg, age, age_cells, bytes, clean, fit, plural, put, put_line, seg, short_effort,
        short_model, tw, width_of, wrap, wrap_words,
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
use ttam_core::model::{Diagnostic, EventKind, Severity, Snapshot};

/// Events newest first, even if a producer stored them in another order.
pub(super) fn sorted_events(snapshot: &Snapshot) -> Vec<&ttam_core::model::Event> {
    let mut events: Vec<_> = snapshot.events.iter().collect();
    events.sort_by_key(|event| std::cmp::Reverse(event.at_ms));
    events
}

/// Each event's line: its age, as wide as the widest of them, its mark and
/// what happened. `spacing` widens the gaps around the mark. The lines name
/// their models as MODEL does when every line still fits in `width`: no
/// name is cut for a model, and a line without a model always means an
/// event without one.
pub(super) fn event_segs(
    events: &[&ttam_core::model::Event],
    at_ms: u64,
    t: Theme,
    spacing: usize,
    width: usize,
) -> Vec<Vec<Seg>> {
    let cells = age_cells(events.iter().map(|e| at_ms.saturating_sub(e.at_ms)));
    let lines = |with_model| {
        events
            .iter()
            .map(|event| event_line(event, at_ms, t, spacing, cells, with_model))
            .collect::<Vec<_>>()
    };
    let named = lines(true);
    if named.iter().all(|segs| width_of(segs) <= width) {
        named
    } else {
        lines(false)
    }
}

fn event_line(
    event: &ttam_core::model::Event,
    at_ms: u64,
    t: Theme,
    spacing: usize,
    cells: usize,
    with_model: bool,
) -> Vec<Seg> {
    let label = if event.label.trim().is_empty() {
        clean(&event.message)
    } else {
        clean(event.label.trim())
    };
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
                "suspended" => ("‖", Role::Purple),
                _ => ("◇", Role::Dim),
            };
            (mark, role, clean(word))
        }
    };
    let pad = " ".repeat(1 + spacing);
    let mut segs = vec![
        seg(
            format!("{:>cells$}", age(at_ms.saturating_sub(event.at_ms))),
            t.s(Role::Dim),
        ),
        seg(format!("{pad}{mark}{pad}"), t.s(role)),
    ];
    if let Some(provider) = event.provider {
        segs.push(seg(provider.label(), t.s(t.provider_detail(provider))));
        segs.push(seg(" · ", t.s(Role::Dim)));
    }
    if let Some(model) = event.model.as_deref().filter(|_| with_model) {
        segs.push(seg(short_model(model), t.s(Role::Accent)));
        if let Some(effort) = event.effort.as_deref().filter(|e| !e.trim().is_empty()) {
            segs.push(seg("·", t.s(Role::Dim)));
            segs.push(seg(short_effort(effort), t.s(Role::Accent)));
        }
        segs.push(seg(" · ", t.s(Role::Dim)));
    }
    let unlabelled = event.label.trim().is_empty();
    segs.push(seg(label, t.s(Role::Text)));
    if !unlabelled {
        segs.push(seg(format!(" {verb}"), t.s(Role::Subtle)));
    }
    segs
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
    for (index, segs) in event_segs(&events[..lines], at_ms, t, spacing, width)
        .into_iter()
        .enumerate()
    {
        put(
            buf,
            inner.x,
            inner.y + index as u16,
            width,
            segs,
            Align::Left,
        );
    }
    block.render(rect, buf);
}

/// One helper: its mark, label, detail, memory and PID, with `gap` cells
/// between the columns.
fn helper_line(
    helper: &ttam_core::model::Helper,
    label_w: usize,
    width: usize,
    gap: usize,
    t: Theme,
) -> Vec<Span<'static>> {
    let [mark, label, detail, mem, pid] = helper_segs(helper, t);
    let pid_w = pid.text.len().max(5);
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
    for (index, helper) in s.helpers.iter().take(HELPERS_MAX).enumerate() {
        if index as u16 >= inner.height {
            break;
        }
        let line = Line::from(helper_line(helper, label_w, width, GAP + spacing, t));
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

/// The COVERAGE card's lines: when exits are seen, then at most `max` notes,
/// gaps first.
fn coverage_lines(
    view: &View<'_>,
    ctx: &ViewContext,
    width: usize,
    max: usize,
) -> Vec<Line<'static>> {
    let t = ctx.theme;
    let items = coverage_items(view.s, ctx.interval, t);
    let notes = items.len() - 1;
    let mut lines: Vec<Line<'static>> = items
        .into_iter()
        .take(1 + max)
        .map(|segs| Line::from(fit(segs, width, Align::Left)))
        .collect();
    if notes > max {
        lines.push(Line::from(fit(
            vec![seg(format!("+{} more", notes - max), t.s(Role::Shade))],
            width,
            Align::Left,
        )));
    }
    lines
}

fn sorted_diagnostics(s: &Snapshot) -> Vec<&Diagnostic> {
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
) {
    let t = ctx.theme;
    let block = card_block(t, coverage_title(view.s, t), Role::Track)
        .title_bottom(state.pane_key(t, "C", "notes", rect.width));
    let inner = card_inner(rect);
    for (index, line) in coverage_lines(view, ctx, inner.width as usize, COVERAGE_MAX)
        .iter()
        .take(inner.height as usize)
        .enumerate()
    {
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

pub(super) fn event_lines(
    view: &View<'_>,
    at_ms: u64,
    width: usize,
    t: Theme,
    spacing: usize,
) -> Vec<Line<'static>> {
    let events = sorted_events(view.s);
    if events.is_empty() {
        return vec![Line::from(fit(
            vec![seg(
                "No starts or exits since TTAM opened.",
                t.s(Role::Shade),
            )],
            width,
            Align::Left,
        ))];
    }
    let events = &events[..events.len().min(EVENTS_MAX)];
    event_segs(events, at_ms, t, spacing, width)
        .into_iter()
        .map(|segs| Line::from(fit(segs, width, Align::Left)))
        .collect()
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
