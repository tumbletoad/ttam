//! Text in terminal cells: widths, cuts, wraps and the short forms of figures.

use super::{
    SPARK, SPINNER, ViewContext,
    dashboard::draw,
    state::UiState,
    table::table_tokens,
    theme::{Role, Theme},
};
use anyhow::Result;
use ratatui::{
    Terminal,
    backend::Backend,
    buffer::{Buffer, Cell, CellWidth},
    style::Style,
    text::{Line, Span},
};
use std::{borrow::Cow, time::Instant};
use ttam_core::model::{Agent, Provider, Snapshot};
use unicode_segmentation::UnicodeSegmentation;

pub(super) fn clock(at_ms: u64, offset_s: i32) -> String {
    let seconds = ((at_ms / 1000) as i64 + i64::from(offset_s)).rem_euclid(86_400);
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

pub(super) fn clean(value: &str) -> String {
    ttam_core::model::line_text(value)
}

/// What a line shows of a text, without the space around that.
pub(super) fn line_of(text: &str) -> String {
    clean(text).trim().to_owned()
}

/// What [`line_of`] gives, `None` where that is empty. Whether there is a text
/// and whether two say the same is decided on this.
pub(super) fn said(text: Option<&str>) -> Option<String> {
    text.map(line_of).filter(|text| !text.is_empty())
}

/// Erase the last grapheme cluster as typed. The display can hide direction marks.
pub(super) fn erase_last(text: &mut String) {
    if let Some((start, _)) = text.grapheme_indices(true).next_back() {
        text.truncate(start);
    }
}

/// Cells one grapheme cluster takes when the buffer draws it, which skips
/// clusters with a control character.
pub(super) fn gw(grapheme: &str) -> usize {
    if grapheme.contains(char::is_control) {
        0
    } else {
        usize::from(grapheme.cell_width())
    }
}

/// Cells `text` takes when drawn: the sum over its grapheme clusters, each
/// measured as the buffer measures it. A cluster such as `❤️` or a ZWJ
/// sequence can be wider than the sum of its characters.
pub(super) fn tw(text: &str) -> usize {
    if text.is_ascii() {
        return text.bytes().filter(|b| !b.is_ascii_control()).count();
    }
    text.graphemes(true).map(gw).sum()
}

/// The longest start of `text` in at most `max` cells, cut between grapheme
/// clusters, and its width.
pub(super) fn take_width(text: &str, max: usize) -> (String, usize) {
    let mut used = 0;
    let mut end = 0;
    for (index, grapheme) in text.grapheme_indices(true) {
        let width = gw(grapheme);
        if used + width > max {
            break;
        }
        used += width;
        end = index + grapheme.len();
    }
    (text[..end].to_owned(), used)
}

/// The longest end of `text` in at most `max` cells, cut between grapheme
/// clusters, and its width.
pub(super) fn take_width_end(text: &str, max: usize) -> (String, usize) {
    let mut used = 0;
    let mut start = text.len();
    for (index, grapheme) in text.grapheme_indices(true).rev() {
        let width = gw(grapheme);
        if used + width > max {
            break;
        }
        used += width;
        start = index;
    }
    (text[start..].to_owned(), used)
}

/// Cut to `width` cells, ending in "…" when anything was removed.
pub(super) fn truncate(text: &str, width: usize) -> String {
    if tw(text) <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let (cut, _) = take_width(text, width - 1);
    format!("{}…", cut.trim_end())
}

pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    wrap_words(text.split_whitespace(), width)
}

pub(super) fn wrap_words<'a>(words: impl Iterator<Item = &'a str>, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    'words: for mut word in words {
        let mut cells = tw(word);
        if !line.is_empty() && tw(&line) + 1 + cells > width {
            lines.push(std::mem::take(&mut line));
        }
        // Each cut ends on a grapheme boundary, so its cells can be subtracted.
        while cells > width {
            let (head, used) = take_width(word, width);
            if used == 0 {
                continue 'words;
            }
            word = &word[head.len()..];
            cells -= used;
            lines.push(head);
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

#[derive(Clone, Debug)]
pub(super) struct Seg {
    pub(super) text: String,
    pub(super) style: Style,
}

pub(super) fn seg(text: impl Into<String>, style: Style) -> Seg {
    Seg {
        text: text.into(),
        style,
    }
}

pub(super) fn width_of(segs: &[Seg]) -> usize {
    segs.iter().map(|s| tw(&s.text)).sum()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Align {
    Left,
    Right,
    Center,
}

/// Exactly `width` cells: pad, or cut with an ellipsis in the cut segment's style.
pub(super) fn fit(segs: Vec<Seg>, width: usize, align: Align) -> Vec<Span<'static>> {
    let total = width_of(&segs);
    let mut out = Vec::new();
    if total <= width {
        let pad = width - total;
        let (left, right) = match align {
            Align::Left => (0, pad),
            Align::Right => (pad, 0),
            Align::Center => (pad / 2, pad - pad / 2),
        };
        if left > 0 {
            out.push(Span::raw(" ".repeat(left)));
        }
        out.extend(segs.into_iter().map(|s| Span::styled(s.text, s.style)));
        if right > 0 {
            out.push(Span::raw(" ".repeat(right)));
        }
        return out;
    }
    if width == 0 {
        return out;
    }
    let budget = width - 1;
    let mut used = 0;
    let mut style = Style::default();
    for s in segs {
        let w = tw(&s.text);
        style = s.style;
        if used + w <= budget {
            used += w;
            out.push(Span::styled(s.text, s.style));
            continue;
        }
        let (part, _) = take_width(&s.text, budget - used);
        let part = part.trim_end().to_owned();
        used += tw(&part);
        if !part.is_empty() {
            out.push(Span::styled(part, s.style));
        }
        break;
    }
    out.push(Span::styled("…", style));
    used += 1;
    if used < width {
        out.push(Span::raw(" ".repeat(width - used)));
    }
    out
}

pub(super) fn put(buf: &mut Buffer, x: u16, y: u16, width: usize, segs: Vec<Seg>, align: Align) {
    if width == 0 {
        return;
    }
    let line = Line::from(fit(segs, width, align));
    buf.set_line(x, y, &line, width as u16);
}

pub(super) fn put_line(buf: &mut Buffer, x: u16, y: u16, width: usize, line: &Line<'_>) {
    if width > 0 {
        buf.set_line(x, y, line, width as u16);
    }
}

/// Compact age: `3s 18m 3h57 12h 1d3h 1d12h 12d`. Four cells at most, and
/// five from `1d10h` to `9d23h`.
pub(crate) fn age(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 36_000 {
        format!("{}h{:02}", s / 3600, s / 60 % 60)
    } else if s < 86_400 {
        format!("{}h", s / 3600)
    } else if s < 864_000 && s % 86_400 >= 3600 {
        format!("{}d{}h", s / 86_400, s % 86_400 / 3600)
    } else {
        format!("{}d", (s / 86_400).min(999))
    }
}

/// An age beside a state, in its largest unit: up to three cells for the
/// first hundred days, so that STATE keeps its width.
pub(super) fn state_age(ms: u64) -> String {
    match ms / 1000 {
        s if s < 3600 => age(ms),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", (s / 86_400).min(999)),
    }
}

/// Only ages over a day need a wider column.
pub(super) const AGE_MIN: usize = 4;

pub(super) fn age_cells(ages: impl IntoIterator<Item = u64>) -> usize {
    ages.into_iter()
        .map(|ms| tw(&age(ms)))
        .fold(AGE_MIN, usize::max)
}

/// Token counts: `900 3.1k 64k 1.25M`.
pub(super) fn tokens(value: u64) -> String {
    if value < 1_000 {
        value.to_string()
    } else if value < 9_950 {
        format!("{:.1}k", value as f64 / 1e3)
    } else if value < 999_500 {
        format!("{:.0}k", value as f64 / 1e3)
    } else if value < 9_995_000 {
        format!("{:.2}M", value as f64 / 1e6)
    } else if value < 99_950_000 {
        format!("{:.1}M", value as f64 / 1e6)
    } else {
        format!("{:.0}M", value as f64 / 1e6)
    }
}

/// Whole-number digits with thousands separators from five digits.
pub(super) fn grouped_digits(digits: &str) -> String {
    let mut grouped = String::new();
    let long = digits.len() > 4;
    for (index, c) in digits.chars().enumerate() {
        if long && index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(c);
    }
    grouped
}

pub(super) enum ContextForm {
    Cell,
    Full,
}

/// The original reading decides whether a rounded endpoint is exact.
pub(super) fn whole_percent(rounded: u128, partial: bool) -> String {
    match rounded {
        0 if partial => "<1%".into(),
        100 if partial => ">99%".into(),
        _ => format!("{rounded}%"),
    }
}

pub(super) fn context_share(used: u64, capacity: u64, form: ContextForm) -> String {
    // Round the ratio once, ties to even. For example, 109/200 * 100
    // in floating point lies just above 54.5, while 109 * 100/200 is exact.
    let scaled = u128::from(used) * 100;
    let window = u128::from(capacity);
    let whole = scaled / window;
    let twice = 2 * (scaled % window);
    let rounded = whole + u128::from(twice > window || (twice == window && whole % 2 == 1));
    let cell = matches!(form, ContextForm::Cell);
    match rounded {
        100 if used > capacity => if cell { ">1×" } else { ">100%" }.into(),
        1000.. if cell => ">9×".into(),
        _ => whole_percent(rounded, used > 0 && used < capacity),
    }
}

pub(super) fn context_counts(used: u64, capacity: u64) -> (String, String) {
    let (value, limit) = (tokens(used), tokens(capacity));
    if used != capacity && value == limit {
        (
            grouped_digits(&used.to_string()),
            grouped_digits(&capacity.to_string()),
        )
    } else {
        (value, limit)
    }
}

/// The window row can fall below the card. Keep the pair together,
/// leaving one cell for the ellipsis when the source runs long.
pub(super) fn context_details(used: u64, capacity: u64, room: Option<usize>) -> (String, String) {
    let (value, limit) = context_counts(used, capacity);
    let share = context_share(used, capacity, ContextForm::Full);
    let mut reading = format!("{value} of {limit} ({share})");
    if let Some(width) = room
        && reading.len() >= width
    {
        reading = format!("{value}/{limit} ({share})");
        if reading.len() >= width {
            reading = format!("{used}/{capacity} {share}");
        }
        if reading.len() >= width {
            let (left, right) = (table_tokens(used), table_tokens(capacity));
            reading = if used != capacity && left == right {
                format!("{share} of {right}")
            } else {
                let short = context_share(used, capacity, ContextForm::Cell);
                format!("{left}/{right} ({short})")
            };
        }
    }
    (reading, limit)
}

pub(super) fn out_tokens(value: u64) -> String {
    if value >= 1_000_000 {
        format!("+{:.1}M", value as f64 / 1e6)
    } else {
        format!("+{}", tokens(value))
    }
}

/// Memory: `95M 1.1G`.
pub(super) fn bytes(value: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let mb = value as f64 / MB;
    if (1..1024).contains(&value) {
        "<1K".into()
    } else if mb < 1.0 && value > 0 {
        format!("{}K", value / 1024)
    } else if mb < 1000.0 {
        format!("{mb:.0}M")
    } else {
        format!("{:.1}G", mb / 1024.0)
    }
}

// Switch precision when a tenth would read "100.0". Compare in f64 so
// the f32 just below 99.95 still rounds to 99.9.
pub(super) fn percent(value: f32) -> String {
    let value = value.max(0.0);
    if value == 0.0 {
        "0.0".into()
    } else if value < 0.05 {
        "<0.1".into()
    } else if f64::from(value) < 99.95 {
        format!("{value:.1}")
    } else {
        format!("{value:.0}")
    }
}

/// A CPU rate with its unit, or `—` while no rate is known.
pub(super) fn cpu_text(cpu: Option<f32>) -> String {
    cpu.map_or_else(|| "—".into(), |cpu| format!("{}%", percent(cpu)))
}

/// A missing rate makes the total unknown. A partial sum would read as the whole.
pub(super) fn total_cpu(rates: impl Iterator<Item = Option<f32>>) -> Option<f32> {
    rates.map(|rate| rate.map(|cpu| cpu.max(0.0))).sum()
}

/// `claude-opus-5-5` → `opus-5.5`; dates drop, `[1m]` stays.
pub(super) fn short_model(model: &str) -> String {
    let model = clean(model);
    let (base, suffix) = match model.find('[') {
        Some(index) => (&model[..index], &model[index..]),
        None => (model.as_str(), ""),
    };
    let base = base.strip_prefix("claude-").unwrap_or(base);
    let parts: Vec<&str> = base
        .split('-')
        .filter(|part| !(part.len() == 8 && part.chars().all(|c| c.is_ascii_digit())))
        .collect();
    let mut out: Vec<String> = Vec::new();
    let mut index = 0;
    while index < parts.len() {
        let part = parts[index];
        let numeric =
            |p: &str| !p.is_empty() && p.len() <= 2 && p.chars().all(|c| c.is_ascii_digit());
        if numeric(part) && parts.get(index + 1).is_some_and(|next| numeric(next)) {
            out.push(format!("{part}.{}", parts[index + 1]));
            index += 2;
        } else {
            out.push(part.to_owned());
            index += 1;
        }
    }
    format!("{}{suffix}", out.join("-"))
}

pub(super) fn short_effort(effort: Option<&str>) -> Option<String> {
    let effort = said(effort)?;
    Some(match effort.as_str() {
        "medium" => "med".into(),
        "minimal" => "min".into(),
        _ => effort,
    })
}

/// The tag used in SURFACE, DETAILS and the filter. Known tags share their text.
pub(super) fn surface_text(surface: Option<&str>) -> Option<Cow<'static, str>> {
    let raw = said(surface)?;
    let tag = match raw.to_lowercase().as_str() {
        "cli" | "tui" | "terminal" => "CLI",
        "t3-code" | "t3code" | "t3" => "T3 Code",
        "vscode" | "vs-code" | "claude-vscode" | "vscode-extension" => "VS Code",
        "exec" => "exec",
        "app-server" | "app_server" | "appserver" => "app-server",
        "mcp" => "MCP",
        "desktop" | "claude-desktop" | "codex-desktop" => "Desktop",
        "jetbrains" => "JetBrains",
        "workflow" => "workflow",
        "background" => "background",
        other if other.starts_with("sdk") => "SDK",
        _ => return Some(Cow::Owned(truncate(&raw, 12))),
    };
    Some(Cow::Borrowed(tag))
}

/// `mcp__server__tool` → `server·tool`; Codex item types → short verbs.
pub(super) fn tool_label(tool: &str) -> String {
    let tool = line_of(tool);
    if let Some(rest) = tool.strip_prefix("mcp__") {
        let parts: Vec<&str> = rest.split("__").filter(|p| !p.is_empty()).collect();
        if parts.len() >= 2 {
            return format!("{}·{}", parts[0], parts[parts.len() - 1]);
        }
    }
    match tool.as_str() {
        "commandExecution" => "shell".into(),
        "fileChange" => "edit".into(),
        "mcpToolCall" => "mcp".into(),
        "dynamicToolCall" => "tool".into(),
        "webSearch" => "web".into(),
        "imageView" => "image".into(),
        "collabAgentToolCall" => "agent".into(),
        _ => tool,
    }
}

/// What a row did last: the error that ended its turn, else its newest tool.
pub(super) fn did_last(agent: &Agent) -> Option<String> {
    let error = agent.failure.map(|failure| failure.label().to_owned());
    error.or_else(|| agent.last_tool.as_deref().map(tool_label))
}

/// What PROJECT names: a worktree by the repository it is of, as its branch
/// tells it from the others, and every other folder by itself.
pub(super) fn project_of(agent: &Agent) -> Option<&str> {
    let of = agent.worktree_of.as_deref();
    of.filter(|_| agent.branch.is_some())
        .or(agent.project.as_deref())
}

/// Home-shortened path, cut in the middle to fit `width`, so its beginning
/// and its end both stay. See [`cut_path`].
pub(super) fn short_path(path: &str, home: Option<&str>, width: usize) -> String {
    let mut path = clean(path);
    if let Some(home) = home.filter(|h| !h.is_empty()) {
        let trimmed = home.trim_end_matches(['/', '\\']);
        // Windows paths compare without case: a provider can write the
        // drive letter in either case.
        let windows = trimmed.contains('\\');
        let same = |a: &str, b: &str| {
            if windows {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            }
        };
        if same(&path, trimmed) {
            path = "~".into();
        } else if let Some(rest) = path
            .get(..trimmed.len())
            .filter(|start| same(start, trimmed))
            .map(|_| &path[trimmed.len()..])
            .filter(|rest| rest.starts_with(['/', '\\']))
        {
            path = format!("~{rest}");
        }
    }
    cut_path(&path, width)
}

/// A path in at most `width` cells. One that does not fit loses components
/// from its middle, replaced by `…`: it keeps the first component (`~` or the
/// root), then adds components from the start and from the end in turn while
/// they fit, the start first, so `~/Projects/…/docs/reference`. Both `/` and
/// `\` separate components. When even the first and the last component do
/// not fit, the last component stays whole after as much of the first as
/// fits. Only when the last component alone is too long is the
/// whole path cut once in its middle. There is never more than one `…`.
pub(super) fn cut_path(path: &str, width: usize) -> String {
    if tw(path) <= width {
        return path.to_owned();
    }
    // A trailing separator names no component.
    let body = match path.trim_end_matches(['/', '\\']) {
        "" => path,
        trimmed => trimmed,
    };
    let mut parts: Vec<&str> = Vec::new();
    let mut seps: Vec<char> = Vec::new();
    let mut start = 0;
    for (index, c) in body.char_indices() {
        if c == '/' || c == '\\' {
            parts.push(&body[start..index]);
            seps.push(c);
            start = index + c.len_utf8();
        }
    }
    parts.push(&body[start..]);
    let n = parts.len();
    // The first `head` components with the separator after each, the cut,
    // and the last `tail` components with the separators between them.
    let candidate = |head: usize, tail: usize| {
        let mut out = String::new();
        for index in 0..head {
            out.push_str(parts[index]);
            out.push(seps[index]);
        }
        out.push('…');
        out.push(seps[n - tail - 1]);
        for index in n - tail..n {
            out.push_str(parts[index]);
            if index + 1 < n {
                out.push(seps[index]);
            }
        }
        out
    };
    let fits = |head: usize, tail: usize| head + tail < n && tw(&candidate(head, tail)) <= width;
    if n >= 3 && fits(1, 1) {
        let (mut head, mut tail) = (1, 1);
        let (mut more_head, mut more_tail) = (true, true);
        while more_head || more_tail {
            if more_head {
                if fits(head + 1, tail) {
                    head += 1;
                } else {
                    more_head = false;
                }
            }
            if more_tail {
                if fits(head, tail + 1) {
                    tail += 1;
                } else {
                    more_tail = false;
                }
            }
        }
        return candidate(head, tail);
    }
    // No separator cut fits. When the last component fits whole, it keeps
    // the end after as much of the first component as fits, so `~…/last`.
    // Otherwise one cut in the middle of the whole path.
    if n >= 2 {
        let last = parts[n - 1];
        let front = &body[..body.len() - last.len() - seps[n - 2].len_utf8()];
        if let Some(room) = width.checked_sub(tw(last) + 2) {
            let (start, _) = take_width(front, room);
            return format!("{start}…{}{last}", seps[n - 2]);
        }
    }
    cut_middle(body, width)
}

/// Text in at most `width` cells: when it does not fit, its middle becomes
/// `…` and the end keeps the larger half.
pub(super) fn cut_middle(text: &str, width: usize) -> String {
    if tw(text) <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let keep = width - 1;
    let (head, used) = take_width(text, keep / 2);
    let (tail, _) = take_width_end(&text[head.len()..], keep - used);
    format!("{head}…{tail}")
}

/// The mark of a working row, in the cell that a frame drew it in.
#[derive(Debug)]
pub(super) struct Spinner {
    pub(super) x: u16,
    pub(super) y: u16,
    pub(super) cell: Cell,
    pub(super) phase: u64,
}

/// Where in its turn a row's spinner is, so that rows do not turn as one.
pub(super) fn spinner_phase(agent: &Agent) -> u64 {
    agent.id.bytes().fold(0u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

pub(super) fn spinner(phase: u64, at_ms: u64) -> &'static str {
    SPINNER[((at_ms / 100).wrapping_add(phase) % SPINNER.len() as u64) as usize]
}

/// Draw the whole window. The spinners are written once more after it: ratatui
/// leaves out a cell that is as in its last frame, and does not know that the
/// spinner has turned since.
pub(super) fn draw_whole<B: Backend>(
    terminal: &mut Terminal<B>,
    snapshot: &Snapshot,
    state: &mut UiState,
    ctx: &ViewContext,
    at_ms: u64,
) -> Result<(), B::Error> {
    if state.visible.size.is_none() {
        // Autoresize compares only the final dimensions. A shrink and
        // restore between draws can still erase unchanged cells.
        terminal.resize(terminal.size()?.into())?;
    }
    terminal.draw(|frame| {
        let area = frame.area();
        draw(frame.buffer_mut(), area, snapshot, state, ctx, at_ms);
    })?;
    state.presented(Instant::now());
    turn(terminal.backend_mut(), &mut state.spinners, at_ms)
}

/// Turn the spinners of the last frame. Nothing else in it moves within a
/// second, so a session at work costs its one cell and not a whole frame.
pub(super) fn turn<B: Backend>(
    backend: &mut B,
    spinners: &mut [Spinner],
    at_ms: u64,
) -> Result<(), B::Error> {
    if spinners.is_empty() {
        return Ok(());
    }
    for s in &mut *spinners {
        s.cell.set_symbol(spinner(s.phase, at_ms));
    }
    backend.draw(spinners.iter().map(|s| (s.x, s.y, &s.cell)))?;
    backend.flush()
}

/// CPU history, newest on the right, scaled to at least 25%. Cells above the
/// lowest level take `role`; flat ones sit on the track, so an idle session
/// does not draw a colored line under the row above.
pub(super) fn sparkline(values: &[f32], width: usize, role: Role, t: Theme) -> Vec<Seg> {
    let values = &values[values.len().saturating_sub(width)..];
    let top = values.iter().copied().fold(25.0f32, f32::max);
    scaled_sparkline(values, top, role, t)
}

pub(super) fn scaled_sparkline(values: &[f32], top: f32, role: Role, t: Theme) -> Vec<Seg> {
    sparkline_row(values, top, role, t, 1, 0)
}

/// One horizontal slice of the graph, numbered from the bottom. A known
/// zero still draws the dim baseline, distinct from a missing sample.
pub(super) fn sparkline_row(
    values: &[f32],
    top: f32,
    role: Role,
    t: Theme,
    height: usize,
    row: usize,
) -> Vec<Seg> {
    let steps = height * SPARK.len() - 1;
    values
        .iter()
        .map(|&v| {
            let level = ((v.max(0.0) / top) * steps as f32).round() as usize;
            let role = if level == 0 { Role::Track } else { role };
            let symbol = level
                .checked_sub(row * SPARK.len())
                .map_or(' ', |n| SPARK[n.min(SPARK.len() - 1)]);
            seg(symbol.to_string(), t.s(role))
        })
        .collect()
}

pub(super) fn group_title(provider: Provider, profile: &str) -> String {
    let base = provider.spec().title;
    if provider.is_default_label(profile) {
        base.into()
    } else {
        format!("{base} · {}", clean(profile))
    }
}

/// Only what was observed: a coverage note in the same snapshot may say that
/// a session was not reached.
pub(super) fn no_sessions() -> String {
    format!(
        "No {} session found.",
        ttam_core::providers::joined(|spec| spec.label, "or")
    )
}

pub(super) fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}
