//! The footer: the keys, the message and the coverage note.

use super::{
    ViewContext,
    session::offers_end,
    state::{Panel, UiState},
    summary::bar_margin,
    text::{Align, Seg, clean, cut_middle, plural, put, seg, truncate, tw, width_of},
    theme::Role,
    view::View,
};
use ratatui::{buffer::Buffer, layout::Rect, style::Style};
use ttam_core::model::Severity;

pub(super) fn draw_footer(
    buf: &mut Buffer,
    rect: Rect,
    view: &View<'_>,
    state: &UiState,
    ctx: &ViewContext,
    compact: bool,
    settings_action: Option<String>,
) {
    let t = ctx.theme;
    let s = view.s;
    let width = rect.width as usize;
    // (key, label, keep rank: lower drops first, of equals the first, and
    // u8::MAX stays)
    let mut keys: Vec<(String, String, u8)> = Vec::new();
    let mut can_shorten_exits = false;
    let mut right: Vec<Seg> = Vec::new();
    let mut right_short: Vec<Seg>;
    // Before the number of gaps: on the dashboard, the key that lists them.
    let mut gap_mark = seg("◐", t.s(Role::Yellow));
    // Its forms, the longest first.
    let hint = if state.none_calls.is_some() {
        let what = if state.filter.trim().is_empty() {
            "session"
        } else {
            "match"
        };
        // Not every provider records that it waits.
        let shown = format!("no {what} is shown waiting or failed");
        Some(vec![shown, format!("no {what} waiting"), "◆0".into()])
    } else {
        settings_action
            .as_ref()
            .or_else(|| {
                state
                    .usage_hint
                    .as_ref()
                    .filter(|(_, until)| *until > view.at_ms)
                    .map(|(text, _)| text)
            })
            .map(|text| vec![text.clone()])
            .or_else(|| {
                state
                    .pane_hint
                    .as_ref()
                    .filter(|_| state.on_dashboard())
                    .map(|(_, forms, _)| forms.clone())
            })
    };
    let overlay = state.help || state.panel != Panel::None;
    let save = if state.kill.is_some() || state.searching || (state.settings.open && !state.help) {
        None
    } else {
        state.settings.footer_notice(view.at_ms, !overlay)
    };
    let mut process = state
        .message
        .as_ref()
        .map(|(text, _, role)| (clean(text), *role));
    if state.kill.is_some() && state.visible.confirmation.is_none() {
        // The dialog is not on screen, so y cannot confirm.
        keys.push(("any key".into(), "cancel".into(), u8::MAX));
        process = Some(("window too small to confirm a kill".into(), Role::Yellow));
    } else if state.kill.is_some() {
        keys.push(("y".into(), "kill".into(), u8::MAX));
        keys.push(("any other key".into(), "cancel".into(), u8::MAX));
    } else if state.settings.quitting() {
        keys.push(("q".into(), "quit now".into(), u8::MAX));
    } else if state.help {
        if state.help_scroll.overflows {
            keys.push(("↑↓".into(), "scroll".into(), 5));
        }
        keys.push(("any key".into(), "close".into(), u8::MAX));
        keys.push(("q".into(), "quit".into(), u8::MAX));
    } else if settings_action.is_some() && process.is_none() {
        keys.push(("Esc".into(), String::new(), u8::MAX));
        if !state.settings.typing() {
            keys.push(("q".into(), "quit".into(), 9));
        }
    } else if state.settings.open {
        let editing = state.settings.editing();
        if !state.settings.typing() {
            keys.push(("q".into(), "quit".into(), u8::MAX));
        }
        if state.settings.saving() {
            keys.push(("Esc".into(), "back".into(), u8::MAX));
            keys.push(("?".into(), "help".into(), 5));
        } else if editing {
            keys.push(("Esc".into(), "cancel".into(), u8::MAX));
        } else {
            keys.push(("s Esc".into(), "close".into(), u8::MAX));
            keys.push(("?".into(), "help".into(), 9));
        }
    } else if state.searching {
        let query = format!("{}▏", clean(&state.filter));
        keys.push((
            "/".into(),
            cut_middle(&query, width.saturating_sub(3)),
            u8::MAX,
        ));
        keys.push(("Enter".into(), "keep".into(), 4));
        keys.push(("Esc".into(), "clear".into(), 5));
        keys.push(("↑↓".into(), "select".into(), 3));
        right.push(seg(view.filter_count(width, width), t.s(Role::Dim)));
    } else if state.panel != Panel::None {
        let projects = matches!(state.panel, Panel::Projects(_)) && state.projects.has_rows;
        let resources = matches!(state.panel, Panel::Resources(_))
            && !(view.s.resources.is_empty() && view.s.helpers.is_empty());
        let picking = match state.panel {
            Panel::Events => !s.events.is_empty(),
            Panel::Pauses => state.pauses.has_rows,
            Panel::Resources(_) => resources,
            _ => projects,
        };
        let agent = match state.panel {
            Panel::Events => state.events.session(view, state.demo).is_some(),
            Panel::Pauses => state.pauses.session().is_some(),
            Panel::Resources(_) => resources && state.resources.agent(view).is_some(),
            _ => projects && state.projects.agent(view).is_some(),
        };
        keys.push(("q".into(), "quit".into(), u8::MAX));
        if picking {
            can_shorten_exits = true;
            keys.push(("↑↓".into(), "pick".into(), 9));
            if resources && state.resources.can_open(view) {
                let action = if width < 24 { "open" } else { "agents" };
                keys.push(("Enter".into(), action.into(), 10));
            } else if projects && state.projects.folder_picked() {
                let action = if width < 24 { "open" } else { "sessions" };
                keys.push(("Enter".into(), action.into(), 10));
            } else if agent {
                keys.push(("Enter".into(), "agent".into(), 10));
            }
        } else if state.panel_scroll.overflows {
            keys.push(("↑↓".into(), "scroll".into(), 6));
        }
        if picking || state.panel_scroll.overflows {
            keys.push(("PgUp PgDn".into(), "page".into(), 3));
        }
        keys.push(("Esc".into(), "back".into(), u8::MAX));
        if state.panel == Panel::Usage && ctx.live_usage.any() {
            keys.push(("u".into(), "refresh".into(), 2));
        }
        let other = match state.panel {
            Panel::Resources(order) if !state.resources.inside() => Some(order.other().label()),
            Panel::Projects(order) => Some(order.next().label()),
            _ => None,
        };
        if let Some(other) = other {
            keys.push(("Tab".into(), format!("by {other}"), 7));
            if let Panel::Projects(order) = state.panel {
                keys.push((
                    "Shift+Tab".into(),
                    format!("by {}", order.previous().label()),
                    1,
                ));
            }
            keys.push(("?".into(), "help".into(), 8));
        } else if picking {
            keys.push(("?".into(), "help".into(), 8));
        } else if matches!(state.panel, Panel::Events | Panel::Pauses) {
            keys.push(("?".into(), "help".into(), 9));
        } else {
            keys.push(("?".into(), "help".into(), u8::MAX));
        }
    } else {
        // The panes name the keys that show more of what they hold.
        gap_mark = seg("C", t.bold(Role::Bright));
        keys.push(("q".into(), "quit".into(), u8::MAX));
        if view.agent_rows > 0 {
            keys.push(("↑↓".into(), "select".into(), 9));
        }
        if let Some(shown) = view.calling() {
            // Before `E events`, which ranks the same, and shorter than the
            // keys that go before it: where it does not fit, none of them
            // would have.
            keys.push(("w".into(), shown.label().into(), 6));
        }
        keys.push(("/".into(), "filter".into(), 8));
        if !state.filter.is_empty() || state.selected_id.is_some() {
            keys.push(("Esc".into(), "clear".into(), 7));
        }
        if let Some(id) = &state.selected_id {
            keys.push(("Enter".into(), "open".into(), 2));
            let offered = state.lineage.get().is_some()
                && view
                    .s
                    .agents
                    .iter()
                    .find(|a| &a.id == id)
                    .is_some_and(offers_end);
            let label = if offered { "kill" } else { "check kill" };
            keys.push(("x".into(), label.into(), 1));
        }
        if !compact {
            keys.push(("p e h c".into(), "panes".into(), 3));
        }
        keys.push(("E".into(), "events".into(), 6));
        if ctx.live_usage.any() {
            keys.push(("u".into(), "refresh usage".into(), 4));
        }
        keys.push(("s".into(), "settings".into(), 5));
        let help_rank = if save.is_some() { 10 } else { u8::MAX };
        keys.push(("?".into(), "help".into(), help_rank));
    }
    let has_message = process.is_some() || save.is_some() || hint.is_some();
    if has_message {
        // Set below, once the width of the keys is known.
        right_short = vec![];
    } else if right.is_empty() && s.generation > 0 {
        let gaps = s
            .diagnostics
            .iter()
            .filter(|d| d.severity != Severity::Info)
            .count();
        let counted =
            |text: String| vec![gap_mark.clone(), seg(format!(" {text}"), t.s(Role::Yellow))];
        let mark = if gaps > 0 {
            counted(plural(gaps, "coverage gap", "coverage gaps"))
        } else {
            vec![
                seg("✓", t.s(Role::Green)),
                seg(" coverage", t.s(Role::Faint)),
            ]
        };
        right_short = if gaps > 0 {
            counted(plural(gaps, "gap", "gaps"))
        } else {
            vec![seg("✓", t.s(Role::Green))]
        };
        right = mark;
        right.push(seg(
            format!(" · scan {} ms", s.collection_ms),
            t.s(Role::Faint),
        ));
    } else {
        right_short = right.clone();
    }
    // Space left of the keys, before the status and after it. Level 0 keeps
    // the bar's inset; 1 and then 2 (flush, as before the restyle) are the
    // last steps before anything is dropped.
    let margin = bar_margin(width, compact);
    let insets = |level: u8| match level {
        0 => (margin, 3, margin),
        1 => (margin, 2, 1),
        _ => (1, 2, 1),
    };
    // Key caps carry their own padding; ANSI and mono show bold keys instead,
    // and so does a truecolor footer that would otherwise lose a key.
    let render_keys = |keys: &[(String, String, u8)], gap: usize, capped: bool, left: usize| {
        let mut segs = vec![seg(" ".repeat(left), Style::default())];
        for (index, (key, label, _)) in keys.iter().enumerate() {
            if index > 0 {
                segs.push(seg(" ".repeat(gap), Style::default()));
            }
            if capped {
                segs.push(seg(format!(" {key} "), t.keycap()));
            } else {
                segs.push(seg(key.clone(), t.bold(Role::Bright)));
            }
            if !label.is_empty() {
                segs.push(seg(format!(" {label}"), t.s(Role::Subtle)));
            }
        }
        segs
    };
    if has_message {
        // Keep process feedback intact before adding a save label. Give the
        // full save result, including the way back, priority over routine hints.
        let kept: Vec<_> = keys.iter().filter(|k| k.2 == u8::MAX).cloned().collect();
        let (left, before, after) = insets(2);
        let mut room =
            width.saturating_sub(width_of(&render_keys(&kept, 2, false, left)) + before + after);
        // Even a 20-column panel can keep both exit keys and a complete
        // save label. A process warning or a pending quit still comes first.
        if overlay
            && process.is_none()
            && !state.settings.quitting()
            && let Some((_, _, label)) = &save
            && room < tw(label)
        {
            keys = vec![
                ("Esc".into(), String::new(), u8::MAX),
                ("q".into(), String::new(), u8::MAX),
            ];
            room = tw(label);
        }
        if let Some((text, role)) = process {
            right = vec![seg(truncate(&text, room), t.s(role))];
            if let Some((_, role, label)) = save
                && tw(&text) + 3 + tw(label) <= room
            {
                right.push(seg(format!(" · {label}"), t.s(role)));
            }
        } else if let Some((text, role, label)) = save {
            let spare = room.saturating_sub(tw(&text) + 3);
            let full = tw(&text) <= room;
            right = vec![seg(if full { text } else { label.to_owned() }, t.s(role))];
            if let Some(forms) = hint
                && !state.settings.quitting()
                && let Some(hint) = forms
                    .iter()
                    .map(String::as_str)
                    .chain(forms[0].split(" · ").next())
                    .find(|part| tw(part) <= spare)
            {
                right.push(seg(format!(" · {hint}"), t.s(Role::Subtle)));
            }
        } else if let Some(forms) = hint {
            let whole = forms.iter().find(|text| tw(text) <= room);
            let text = whole.map_or_else(|| truncate(&forms[0], room), Clone::clone);
            right = vec![seg(text, t.s(Role::Subtle))];
        }
        right_short = right.clone();
    }
    // 0 full status, 1 short, 2 none.
    let right_of = |choice: u8| match choice {
        0 => right.clone(),
        1 => right_short.clone(),
        _ => vec![],
    };
    let fits = |keys: &[(String, String, u8)], gap, capped, choice, level| {
        let (left, before, after) = insets(level);
        let r = right_of(choice);
        let status = if r.is_empty() {
            0
        } else {
            before + width_of(&r) + after
        };
        width_of(&render_keys(keys, gap, capped, left)) + status <= width
    };
    // Spacing and the long status go first, with key caps and then with plain
    // bold keys, so the plain footer keeps every key the caps would lose.
    // Once a key or the status has to go anyway, caps return if they fit.
    let caps: &[bool] = if t.keycap_bg().is_some() {
        &[true, false]
    } else {
        &[false]
    };
    let spacing = [(3, 0, 0), (2, 0, 0), (2, 1, 0), (2, 1, 1), (2, 1, 2)];
    let found = caps.iter().find_map(|&capped| {
        spacing
            .into_iter()
            .find(|&(gap, choice, level)| fits(&keys, gap, capped, choice, level))
            .map(|(gap, choice, level)| (gap, capped, choice, level))
    });
    let (gap, capped, choice, level) = match found {
        Some(layout) => layout,
        None => {
            let mut choice = 1;
            loop {
                let found = caps.iter().find_map(|&capped| {
                    (0..=2)
                        .find(|&level| fits(&keys, 2, capped, choice, level))
                        .map(|level| (2, capped, choice, level))
                });
                if let Some(layout) = found {
                    break layout;
                }
                let lowest = keys
                    .iter()
                    .enumerate()
                    .filter(|(_, (_, _, rank))| *rank != u8::MAX)
                    .min_by_key(|(_, (_, _, rank))| *rank)
                    .map(|(index, (_, _, rank))| (index, *rank));
                match lowest {
                    // Navigation outranks the status on the right, but not
                    // a message.
                    Some((_, rank)) if rank >= 9 && choice < 2 && !has_message => choice = 2,
                    // Even at 20 columns, " q  Enter agent  Esc" fits.
                    Some((_, rank)) if rank >= 9 && can_shorten_exits => {
                        can_shorten_exits = false;
                        // Inside a project or a host, Esc goes up one level.
                        // Keep that distinction even on a one-row page.
                        if matches!(state.panel, Panel::Projects(_)) && state.projects.sessions()
                            || matches!(state.panel, Panel::Resources(_))
                                && state.resources.inside()
                        {
                            for (key, label, _) in &mut keys {
                                if key == "q" {
                                    label.clear();
                                }
                            }
                            if let Some(gap) = [2, 1]
                                .into_iter()
                                .find(|&gap| fits(&keys, gap, false, choice, 2))
                            {
                                break (gap, false, choice, 2);
                            }
                        }
                        for (_, label, keep) in &mut keys {
                            if *keep == u8::MAX {
                                label.clear();
                            }
                        }
                    }
                    Some((index, _)) => {
                        keys.remove(index);
                    }
                    None if choice < 2 => choice = 2,
                    None => break (2, false, choice, 2),
                }
            }
        }
    };
    let mut r = right_of(choice);
    if !r.is_empty() {
        r.push(seg(" ".repeat(insets(level).2), Style::default()));
    }
    let rw = width_of(&r).min(width);
    put(
        buf,
        rect.x,
        rect.y,
        width.saturating_sub(rw),
        render_keys(&keys, gap, capped, insets(level).0),
        Align::Left,
    );
    if rw > 0 {
        put(
            buf,
            rect.x + (width - rw) as u16,
            rect.y,
            rw,
            r,
            Align::Right,
        );
    }
}
