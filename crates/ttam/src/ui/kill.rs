//! The dialog that confirms the end of a session.

use super::{
    ViewContext,
    dashboard::{card_block, card_inner, card_title},
    state::KillDialog,
    text::{Align, clean, fit, put_line, seg, short_path, truncate, wrap},
    theme::Role,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    text::{Line, Span},
    widgets::{Clear, Widget},
};
use ttam_core::platform::Stop;

/// The kill confirmation's rectangle and lines: a small centred modal over
/// the dashboard, with the facts `ttam kill` prints. `None` when the window
/// cannot show every fact, so the dialog cannot be confirmed. The heading,
/// blank lines, demo note and key line go first, in that order (the footer
/// also shows the keys), and the agent's name takes at most two lines.
pub(super) fn kill_layout(
    area: Rect,
    dialog: &KillDialog,
    demo: bool,
    graceful: bool,
    ctx: &ViewContext,
    at_ms: u64,
) -> Option<(Rect, Vec<Line<'static>>)> {
    let t = ctx.theme;
    // draw() shows only a one-line summary below this size.
    if area.width < 20 || area.height < 5 {
        return None;
    }
    let body = Rect::new(area.x, area.y + 1, area.width, area.height - 2);
    // Room on both sides, so the dialog stays apart from the cards below.
    // Narrow windows keep one column on each side.
    let side = if body.width > 46 { 6 } else { 2 };
    let width = body.width.saturating_sub(side).min(60);
    let content_w = width.saturating_sub(4) as usize;
    let label_w = 10;
    if content_w < label_w + 1 + 8 {
        return None;
    }
    let value_w = content_w - label_w - 1;
    let forced = dialog.stop == Stop::Forced || !graceful;
    let mut facts = Vec::new();
    for (label, value) in crate::confirm::facts(&dialog.target, dialog.stop, graceful, at_ms) {
        let (value, style) = match label {
            "Agent" => (clean(&value), t.s(Role::Bright)),
            "Provider" => (value, t.s(t.provider(dialog.target.provider))),
            "Project" => (
                short_path(&clean(&value), ctx.home.as_deref(), value_w),
                t.s(Role::Soft),
            ),
            "Also ends" if dialog.target.ends_with.total() > 0 => (value, t.s(Role::Yellow)),
            "Note" => (value, t.s(Role::Yellow)),
            // Bold as well, so a forced stop stands out in mono.
            "Stop" if forced => (value, t.bold(Role::Red)),
            "Stop" => (value, t.s(Role::Yellow)),
            _ => (value, t.s(Role::Text)),
        };
        let mut parts = wrap(&value, value_w);
        if parts.is_empty() {
            parts.push(String::new());
        }
        if label == "Agent" && parts.len() > 2 {
            let rest = parts[1..].join(" ");
            parts.truncate(1);
            parts.push(truncate(&rest, value_w));
        }
        for (index, part) in parts.into_iter().enumerate() {
            let key = if index == 0 { label } else { "" };
            let mut spans = fit(vec![seg(key, t.s(Role::Dim))], label_w, Align::Left);
            spans.push(Span::raw(" "));
            spans.push(Span::styled(part, style));
            facts.push(Line::from(spans));
        }
    }
    let heading = Line::from(Span::styled(
        truncate(crate::confirm::HEADING, content_w),
        t.bold(Role::Bright),
    ));
    let note = demo.then(|| {
        Line::from(Span::styled(
            truncate(crate::confirm::DEMO_NOTE, content_w),
            t.s(Role::Subtle),
        ))
    });
    let capped = t.keycap_bg().is_some();
    let key = |text: &str| {
        if capped {
            seg(format!(" {text} "), t.keycap())
        } else {
            seg(text.to_owned(), t.bold(Role::Bright))
        }
    };
    let keys = Line::from(fit(
        vec![
            key("y"),
            seg(" kill   ", t.s(Role::Subtle)),
            key("any other key"),
            seg(" cancel", t.s(Role::Subtle)),
        ],
        content_w,
        Align::Left,
    ));
    let room = body.height.saturating_sub(2) as usize;
    // (heading, blank lines, demo note, key line), fullest first.
    let lines = [
        (true, true, true, true),
        (true, false, true, true),
        (false, false, true, true),
        (false, false, false, true),
        (false, false, false, false),
    ]
    .into_iter()
    .map(|(head, blanks, extra, with_keys)| {
        let mut lines = Vec::new();
        if head {
            lines.push(heading.clone());
            if blanks {
                lines.push(Line::default());
            }
        }
        lines.extend(facts.iter().cloned());
        if blanks {
            lines.push(Line::default());
        }
        if extra {
            lines.extend(note.clone());
        }
        if with_keys {
            lines.push(keys.clone());
        }
        lines
    })
    .find(|lines| lines.len() <= room)?;
    let height = lines.len() as u16 + 2;
    let rect = Rect::new(
        body.x + (body.width - width) / 2,
        body.y + (body.height - height) / 2,
        width,
        height,
    );
    Some((rect, lines))
}

/// Draw the dialog that [`kill_layout`] placed.
pub(super) fn draw_kill(
    buf: &mut Buffer,
    area: Rect,
    rect: Rect,
    lines: &[Line<'_>],
    ctx: &ViewContext,
) {
    // A blank column on each side separates the dialog from the cards.
    let margin = u16::from(rect.x > area.x);
    Clear.render(
        Rect::new(
            rect.x - margin,
            rect.y,
            rect.width + 2 * margin,
            rect.height,
        ),
        buf,
    );
    let inner = card_inner(rect);
    for (row, line) in lines.iter().take(inner.height as usize).enumerate() {
        put_line(
            buf,
            inner.x,
            inner.y + row as u16,
            inner.width as usize,
            line,
        );
    }
    card_block(ctx.theme, card_title(ctx.theme, "KILL", None), Role::Red).render(rect, buf);
}
