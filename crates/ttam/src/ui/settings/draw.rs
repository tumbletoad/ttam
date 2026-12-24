//! How the settings page is drawn.

use super::{
    Edit, SettingsPage,
    list::{DEFS, Kind, NOT_SET},
    save::{Notice, Saving},
};
use crate::config::{ConfigOrigin, FileSettings, SettingValue};
use crate::ui::{
    ViewContext,
    dashboard::{bottom_note, card_block, card_title},
    panels::panel_rects,
    state::UiState,
    table::{Window, scroll_note},
    text::{
        Align, Seg, clean, fit, gw, put, put_line, seg, take_width, take_width_end, truncate, tw,
        width_of, wrap, wrap_words,
    },
    theme::{Role, Theme},
};
use ratatui::{buffer::Buffer, layout::Rect, style::Style, text::Line, widgets::Widget};
use unicode_segmentation::UnicodeSegmentation;

const INDENT: usize = 6;

fn indented(segs: Vec<Seg>, width: usize) -> Line<'static> {
    let mut all = vec![seg(" ".repeat(INDENT), Style::default())];
    all.extend(segs);
    Line::from(fit(all, width, Align::Left))
}

/// Pack `key label` pairs into at most `max` lines.
fn hint_lines(pairs: &[(&str, String)], width: usize, t: Theme, max: usize) -> Vec<Line<'static>> {
    let mut lines: Vec<Vec<Seg>> = vec![vec![]];
    for (key, label) in pairs {
        let pair = if key.is_empty() {
            vec![seg(label.clone(), t.s(Role::Subtle))]
        } else {
            vec![
                seg(*key, t.bold(Role::Bright)),
                seg(format!(" {label}"), t.s(Role::Subtle)),
            ]
        };
        let line = lines.last_mut().expect("one line");
        let gap = if line.is_empty() { 0 } else { 2 };
        if !line.is_empty() && width_of(line) + gap + width_of(&pair) > width {
            lines.push(pair);
        } else {
            if gap > 0 {
                line.push(seg("  ", Style::default()));
            }
            line.extend(pair);
        }
    }
    lines.truncate(max);
    lines
        .into_iter()
        .map(|segs| Line::from(fit(segs, width, Align::Left)))
        .collect()
}

// A single cluster can exceed the whole row. Mark just that omission
// before wrapping so it cannot hide the rest of the path.
fn drawable_path(path: &str, width: usize) -> String {
    path.graphemes(true)
        .map(|g| if gw(g) > width { "…" } else { g })
        .collect()
}

/// Prefer a word break between homes, labels and paths. Keep consecutive
/// spaces inside a word so that a break cannot swallow one of them.
fn home_lines(text: &str, width: usize) -> Vec<String> {
    let text = drawable_path(text, width);
    let breaks = text.grapheme_indices(true).filter_map(|(i, g)| {
        (g == " " && !text[..i].ends_with(' ') && !text[i + 1..].starts_with(' ')).then_some(i)
    });
    let mut start = 0;
    let words = breaks.chain(std::iter::once(text.len())).map(|end| {
        let word = &text[start..end];
        start = end + 1;
        word
    });
    wrap_words(words, width)
}

/// A path in at most `max` lines of `width` cells. One that does not fit
/// loses its middle, so the file name at its end stays.
pub(super) fn path_parts(path: &str, width: usize, max: usize) -> Vec<String> {
    let max = max.max(1);
    let drawable = drawable_path(path, width);
    let path = drawable.as_str();
    let mut parts = wrap_words(std::iter::once(path), width);
    if parts.len() <= max || width < 2 {
        parts.truncate(max);
        return parts;
    }
    // A wide character can leave a cell unused at a line break. Fit from
    // the end so that the last line keeps the file name or typing cursor.
    let mut lines = Vec::with_capacity(max);
    let mut rest = path;
    for _ in 1..max {
        let (tail, _) = take_width_end(rest, width);
        rest = &rest[..rest.len() - tail.len()];
        lines.push(tail);
    }
    let prefix = ((width * max - 1) / 3).min(width - 1);
    let (head, used) = take_width(rest, prefix);
    let (tail, _) = take_width_end(&rest[head.len()..], width - 1 - used);
    lines.push(format!("{head}…{tail}"));
    lines.reverse();
    lines
}

fn input(buffer: &str) -> String {
    format!("{}▏", clean(buffer))
}

fn section_note(section: &str) -> &'static str {
    match section {
        "PANES" => " · shown at start",
        _ => "",
    }
}

fn show(value: &SettingValue) -> String {
    match value {
        SettingValue::Bool(value) => value.to_string(),
        SettingValue::Integer(value) => value.to_string(),
        SettingValue::Float(value) => value.to_string(),
        SettingValue::Text(value) if value.is_empty() => NOT_SET.into(),
        SettingValue::Text(value) => clean(value),
        SettingValue::List(items) if items.is_empty() => NOT_SET.into(),
        SettingValue::List(items) => clean(&items.join(", ")),
    }
}

/// A value's color by its meaning. Not set is a placeholder.
fn value_role(kind: Kind, value: &SettingValue) -> Role {
    match (kind, value) {
        (_, SettingValue::Text(text)) if text.is_empty() || text == NOT_SET => Role::Shade,
        (_, SettingValue::List(items)) if items.is_empty() => Role::Shade,
        (_, SettingValue::Bool(true)) => Role::Green,
        (_, SettingValue::Bool(false)) => Role::Subtle,
        (Kind::Choice(..), _) => Role::Purple,
        (Kind::Number { .. }, _) => Role::Accent,
        (Kind::List, _) => Role::Text,
        _ => Role::Soft,
    }
}

impl SettingsPage {
    fn path_text(&self) -> String {
        match &self.source.save_path {
            Some(path) => clean(&ttam_core::wire::display_path(path)),
            None => "none".into(),
        }
    }

    fn file_note(&self) -> &'static str {
        if self.source.save_path.is_none() {
            return "Demo: changes apply to this session and are never saved.";
        }
        if !self.exists {
            return "Not created yet. The first change creates it.";
        }
        match self.source.file.origin {
            ConfigOrigin::Explicit => "Given with --config. Changes are saved here.",
            ConfigOrigin::Default => "Edit it by hand or here. Saving keeps comments.",
        }
    }

    /// The file's path in at most `max` lines.
    fn path_lines(&self, t: Theme, width: usize, max: usize) -> Vec<Line<'static>> {
        let label = "File  ";
        path_parts(&self.path_text(), width.saturating_sub(tw(label)), max)
            .into_iter()
            .enumerate()
            .map(|(index, part)| {
                let head = if index == 0 { label } else { "      " };
                Line::from(fit(
                    vec![seg(head, t.s(Role::Dim)), seg(part, t.bold(Role::Bright))],
                    width,
                    Align::Left,
                ))
            })
            .collect()
    }

    /// The note under the path. A file that fails the checks says why.
    fn note_lines(&self, t: Theme, width: usize) -> Vec<Line<'static>> {
        let (note, max, role) = match &self.broken {
            Some(error) => (
                format!(
                    "This file does not pass the checks: {error}. Fix it by hand and restart. Until then no values are shown and nothing can be changed here."
                ),
                3,
                Role::Red,
            ),
            None => (self.file_note().to_owned(), 2, Role::Dim),
        };
        let rest = width.saturating_sub(INDENT);
        let mut parts = wrap(&note, rest);
        if parts.len() > max {
            parts.truncate(max);
            if let Some(last) = parts.last_mut() {
                *last = truncate(&format!("{last} …"), rest);
            }
        }
        parts
            .into_iter()
            .map(|part| indented(vec![seg(part, t.s(role))], width))
            .collect()
    }

    fn hints(&self) -> Vec<(&'static str, String)> {
        let def = &DEFS[self.selected];
        let select = ("↑↓", "select".to_owned());
        if self.saving() {
            return vec![select, ("Esc", "back to agents".into())];
        }
        if self.broken.is_some() {
            return vec![("", "fix the file by hand".into()), select];
        }
        let mut pairs = match (&self.edit, def.kind) {
            (
                Edit::Number(_),
                Kind::Number {
                    min, max, whole, ..
                },
            ) => {
                let what = if self.fresh { "replace" } else { "type" };
                return vec![
                    (
                        if whole { "0-9" } else { "0-9 ." },
                        format!("{what}, {min} to {max}"),
                    ),
                    ("Backspace", "erase".into()),
                    ("Enter", "accept".into()),
                    ("Esc", "cancel".into()),
                ];
            }
            (Edit::List { .. }, _) => {
                return vec![
                    ("↑↓", "pick".into()),
                    ("K J  Shift+↑↓", "move".into()),
                    ("Enter", "accept".into()),
                    ("Esc", "cancel".into()),
                ];
            }
            (Edit::Path(_), _) => {
                return vec![
                    ("Backspace", "erase".into()),
                    ("Enter", "accept, empty unsets".into()),
                    ("Esc", "cancel".into()),
                ];
            }
            (_, Kind::Bool) => vec![("Enter", "toggle".into())],
            (_, Kind::Choice(..)) => def
                .next_choice(&self.values)
                .map(|(next, _)| ("Enter", format!("next: {next}")))
                .into_iter()
                .collect(),
            (_, Kind::Number { step, .. }) => {
                vec![("Enter", "type".into()), ("← →", format!("step {step}"))]
            }
            (_, Kind::List) => vec![("Enter", "reorder".into())],
            (_, Kind::Path) => vec![("Enter", "edit".into())],
            (_, Kind::ReadOnly) => vec![("", "edit it by hand in the file".into())],
        };
        if !matches!(def.kind, Kind::ReadOnly) {
            pairs.push(("r", "reset to default".into()));
        }
        pairs.push(select);
        pairs
    }

    fn list_lines(&self, ctx: &ViewContext, content: Rect) -> SettingLines {
        let t = ctx.theme;
        let width = content.width as usize;
        let defaults = FileSettings::default();
        let mut lines = Vec::new();
        let mut focus = 0..0;
        let mut field = 0..0;
        let mut marked = Vec::new();
        let mut starts = Vec::new();
        let rest = width.saturating_sub(INDENT);
        for (index, def) in DEFS.iter().enumerate() {
            let first = index == 0 || DEFS[index - 1].section != def.section;
            if first && index > 0 {
                lines.push(Line::default());
            }
            // A section's first setting starts at its heading.
            let start = lines.len();
            starts.push(start);
            if first {
                lines.push(Line::from(fit(
                    vec![
                        seg(def.section, t.bold(Role::Accent)),
                        seg(section_note(def.section), t.s(Role::Dim)),
                    ],
                    width,
                    Align::Left,
                )));
            }
            // A one-field view has no neighbours to align values with.
            let key_w = if content.height < 4 {
                tw(&def.key)
            } else {
                DEFS.iter()
                    .filter(|other| other.section == def.section)
                    .map(|other| tw(&other.key))
                    .max()
                    .unwrap_or(0)
            } + 2;
            // Four cells mark the selection and a non-default value.
            let key_w = key_w.min(width.saturating_sub(4));
            let selected = index == self.selected;
            let value = def.value(&self.values);
            let default = def.value(&defaults);
            let broken = self.broken.is_some();
            let differs = !broken && !matches!(def.kind, Kind::ReadOnly) && value != default;
            let pending = def.live.is_none() && value != def.value(&self.start);
            let edit = if selected { &self.edit } else { &Edit::None };
            let role = value_role(def.kind, &value);
            let (value_text, value_style) = match edit {
                Edit::Number(buffer) | Edit::Path(buffer) => (input(buffer), t.bold(Role::Bright)),
                Edit::List { .. } => ("reordering".into(), t.s(Role::Yellow)),
                Edit::None if broken => ("unknown".into(), t.s(Role::Shade)),
                Edit::None if differs => (show(&value), t.bold(role)),
                Edit::None => (show(&value), t.s(role)),
            };
            let mut head = vec![
                seg(if selected { "› " } else { "  " }, t.bold(Role::Accent)),
                seg(if differs { "● " } else { "  " }, t.s(Role::Accent)),
                seg(
                    format!("{:<key_w$}", def.key),
                    if selected {
                        t.bold(Role::Bright)
                    } else {
                        t.s(Role::Bright)
                    },
                ),
            ];
            let inline = width_of(&head) + tw(&value_text) <= width;
            if selected {
                marked.push(lines.len());
                field = lines.len()..lines.len() + if inline { 1 } else { 2 };
            }
            if inline {
                head.push(seg(value_text, value_style));
                lines.push(Line::from(fit(head, width, Align::Left)));
            } else {
                lines.push(Line::from(fit(head, width, Align::Left)));
                let parts = match def.kind {
                    Kind::Path => path_parts(&value_text, rest, usize::MAX),
                    Kind::ReadOnly => home_lines(&value_text, rest),
                    _ => wrap(&value_text, rest),
                };
                for part in parts {
                    lines.push(indented(vec![seg(part, value_style)], width));
                }
                if matches!(edit, Edit::Path(_)) {
                    field.end = lines.len();
                }
            }
            if let Edit::List { items, cursor } = edit {
                for (n, item) in items.iter().enumerate() {
                    if n == *cursor {
                        marked.push(lines.len());
                        field = lines.len()..lines.len() + 1;
                    }
                    lines.push(indented(
                        vec![
                            seg(if n == *cursor { "› " } else { "  " }, t.bold(Role::Accent)),
                            seg(format!("{}  ", n + 1), t.s(Role::Dim)),
                            seg(item.clone(), t.bold(Role::Bright)),
                        ],
                        width,
                    ));
                }
            }
            let mut flags = Vec::new();
            if differs {
                flags.push(seg("default: ", t.s(Role::Dim)));
                flags.push(seg(show(&default), t.s(Role::Subtle)));
            }
            if pending {
                if !flags.is_empty() {
                    flags.push(seg(" · ", t.s(Role::Dim)));
                }
                flags.push(seg("restart to apply", t.s(Role::Yellow)));
            }
            if !flags.is_empty() {
                lines.push(indented(flags, width));
            }
            let mut about = def.about.clone();
            if def.live.is_none() {
                about.push_str(" Applies at the next start.");
            }
            if let Some(now) = def.now {
                about.push_str(&format!(" Now {}.", now(ctx)));
            }
            for part in wrap(&about, rest) {
                lines.push(indented(vec![seg(part, t.s(Role::Dim))], width));
            }
            if selected {
                focus = start..lines.len();
            }
        }
        SettingLines {
            lines,
            focus,
            field,
            marked,
            starts,
        }
    }
}

struct SettingLines {
    lines: Vec<Line<'static>>,
    /// The selected setting's lines, kept in view.
    focus: std::ops::Range<usize>,
    /// The key and first value line, the whole path being edited, or the reorder cursor.
    field: std::ops::Range<usize>,
    /// Lines to highlight.
    marked: Vec<usize>,
    /// The first line of each setting.
    starts: Vec<usize>,
}

/// At five rows a wrapped value can use both content lines. Return the
/// primary action for the footer when there is no hint line left.
pub(in crate::ui) fn draw_settings(
    buf: &mut Buffer,
    body: Rect,
    state: &mut UiState,
    ctx: &ViewContext,
) -> Option<String> {
    let t = ctx.theme;
    let page = &mut state.settings;
    let (outer, content) = panel_rects(body);
    let width = content.width as usize;
    let height = content.height as usize;
    let mut path = page.path_lines(t, width, 3);
    let mut notes = page.note_lines(t, width);
    notes.push(Line::default());
    let saving = page.saving.as_ref().map(Saving::notice);
    let message = saving
        .as_deref()
        .map(|text| (text, Role::Yellow))
        .or_else(|| page.status.as_ref().map(Notice::details));
    let mut status = match message {
        Some((text, role)) => wrap(text, width)
            .into_iter()
            .map(|part| Line::from(fit(vec![seg(part, t.s(role))], width, Align::Left)))
            .collect(),
        None => Vec::new(),
    };
    if status.len() > 3 {
        status.truncate(3);
        if let Some(last) = status.last_mut() {
            let text: String = last.spans.iter().map(|s| s.content.as_ref()).collect();
            *last = Line::from(fit(
                vec![seg(format!("{}…", text.trim_end()), t.s(Role::Red))],
                width,
                Align::Left,
            ));
        }
    }
    let mut rule = true;
    let actions = page.hints();
    let mut hints = hint_lines(&actions, width, t, 2);
    let SettingLines {
        mut lines,
        focus,
        mut field,
        marked,
        starts,
    } = page.list_lines(ctx, content);
    // Room for the selected setting first: drop the file note, the path's
    // extra lines and the rule above the keys. Then keep at least three
    // setting lines: also drop the status and the second line of keys. The
    // first path line gives way to the field and the first edit hint.
    for need in [focus.len().max(3), 3] {
        while path.len() + notes.len() + status.len() + usize::from(rule) + hints.len() + need
            > height
        {
            if notes.pop().is_some() {
            } else if path.len() > 1 {
                path = page.path_lines(t, width, path.len() - 1);
            } else if rule {
                rule = false;
            } else if need == 3 && status.pop().is_some() {
            } else if need == 3 && hints.len() > 1 {
                hints.pop();
            } else {
                break;
            }
        }
    }
    if height < 4 {
        let spare = height.saturating_sub(field.len().min(2));
        hints.truncate(spare);
        path.truncate(spare - hints.len());
    }
    let heading = if page.saving() {
        "Saving…"
    } else if page.source.save_path.is_none() {
        if width >= 26 {
            "demo, not saved"
        } else {
            "demo"
        }
    } else if status.is_empty() {
        page.status.as_ref().map_or("auto-save", Notice::label)
    } else {
        "auto-save"
    };
    let mut title = card_title(t, "SETTINGS", None);
    let gap = if width_of(&title) + 3 + tw(heading) <= width {
        " · "
    } else {
        " "
    };
    title.push(seg(format!("{gap}{heading}"), t.s(Role::Dim)));
    let mut bottom_lines = Vec::new();
    if rule {
        bottom_lines.push(Line::from(fit(
            vec![seg("─".repeat(width), t.s(Role::Track))],
            width,
            Align::Left,
        )));
    }
    bottom_lines.extend(status);
    let needs_action = hints.is_empty() && !page.saving();
    bottom_lines.extend(hints);
    let bottom = bottom_lines.len();
    if matches!(page.edit, Edit::Path(_)) && path.len() + field.len() + bottom > height {
        path.clear();
    }
    let top: Vec<Line> = path.into_iter().chain(notes).collect();
    let list_h = height.saturating_sub(top.len() + bottom);
    if field.len() > list_h
        && list_h >= 2
        && let Edit::Path(text) = &page.edit
    {
        // Keep the key and the end being edited together on a short page.
        field.end = field.start + list_h;
        let parts = path_parts(&input(text), width.saturating_sub(INDENT), list_h - 1);
        for (line, part) in lines[field.start + 1..field.end].iter_mut().zip(parts) {
            *line = indented(vec![seg(part, t.bold(Role::Bright))], width);
        }
    }
    let total = lines.len();
    // Start the view at a setting rather than in the middle of one, at the
    // list's end and in a window of another width too.
    let setting_from = |line| starts.iter().copied().find(|&start| start >= line);
    let last = total.saturating_sub(list_h);
    let mut scroll = setting_from(page.scroll.min(last)).unwrap_or(last);
    if focus.len() > list_h || focus.start < scroll {
        // The value or reorder cursor takes precedence over a section heading.
        scroll = focus.start.max(field.end.saturating_sub(list_h));
    } else if focus.end > scroll + list_h {
        scroll = setting_from(focus.end - list_h).unwrap_or(focus.start);
    }
    page.scroll = scroll;
    let end = content.y + content.height;
    let below = end.saturating_sub(bottom as u16).max(content.y);
    let listed = lines.iter().enumerate().skip(scroll).take(list_h);
    let rows = top
        .iter()
        .map(|line| (None, line))
        .chain(listed.map(|(n, line)| (Some(n), line)));
    for (y, (index, line)) in (content.y..end).zip(rows) {
        put_line(buf, content.x, y, width, line);
        if index.is_some_and(|index| marked.contains(&index)) {
            buf.set_style(Rect::new(content.x, y, content.width, 1), t.selected());
        }
    }
    for (y, line) in (below..end).zip(&bottom_lines) {
        put_line(buf, content.x, y, width, line);
    }
    if let Some(outer) = outer {
        let mut block = card_block(t, title, Role::Track);
        let win = Window {
            sticky: None,
            start: scroll,
            end: (scroll + list_h).min(total),
        };
        if let Some(note) = scroll_note(&win, total) {
            block = block.title_bottom(bottom_note(t, note));
        }
        block.render(outer, buf);
    } else {
        put(buf, body.x, body.y, width, title, Align::Left);
    }
    needs_action.then(|| match DEFS[page.selected].kind {
        _ if page.broken.is_some() => "fix the file".into(),
        _ if page.editing() => "Enter accept".into(),
        Kind::ReadOnly => "edit in file".into(),
        Kind::Choice(..) => "Enter next".into(),
        _ => format!("{} {}", actions[0].0, actions[0].1),
    })
}
