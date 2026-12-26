//! The help.

use super::{
    PRODUCT_NAME, ViewContext,
    dashboard::card_title,
    panels::{ScrollTitle, draw_scroll_panel, panel_rects},
    state::UiState,
    text::{Align, fit, seg, wrap},
    theme::Role,
    view::Shown,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    text::{Line, Span},
};
use serde::Serialize;

pub(super) enum HelpEntry {
    /// Text across the whole width, without a key.
    Paragraph(&'static str),
    Heading(&'static str),
    Pair(&'static str, String),
    /// A state's glyph and word, drawn in the table's style for that state.
    State(Shown, &'static str),
}

/// The help's states, each with what it says of a row.
const STATES: [(Shown, &str); 8] = [
    (
        Shown::Working,
        "the provider last recorded a turn in progress",
    ),
    (
        Shown::Waiting,
        "waiting for you; STATE says approve, answer or dialog where the app records which",
    ),
    (Shown::Shell, "running a shell command you started"),
    (
        Shown::Failed,
        "an error or a usage limit ended the last turn; LAST names it",
    ),
    (Shown::Idle, "loaded and idle"),
    (Shown::Suspended, "process stopped"),
    (
        Shown::Quiet,
        "a reported subagent silent for 15 min; display only",
    ),
    (Shown::Unknown, "no trustworthy activity signal"),
];

/// The help's terms.
const TERMS: [(&str, &str); 12] = [
    ("12m", "beside a state: how long the session has been in it"),
    (
        "last",
        "orange: working, but the newest activity, model call and output recorded of it and of its current subagents are 15 min old or older. It may run a long command, hang, or wait for an approval, which Codex and Antigravity do not record",
    ),
    ("verified", "an exact live process owns the row"),
    (
        "reported",
        "softer italic state: the provider reports this subagent; its parent process is verified",
    ),
    (
        "surface",
        "where a session runs: T3 Code, VS Code, SDK, exec, CLI, or app-server for a Codex app-server whose client is not named. A child shows one only when it differs from its parent's. Details name the evidence",
    ),
    (
        "↳ pid",
        "one process hosts several threads; its CPU, memory and PID show once, in their columns on the group's host line",
    ),
    (
        "↳ shared",
        "another process writes this conversation; stats show there",
    ),
    (
        "context",
        "meter, latest-call tokens and %; green below 60%, yellow from 60%, red from 90%. % only with a known window; ? means the window is unknown. Details name the window's source",
    ),
    ("+out", "green: output tokens since TTAM started"),
    (
        "● live",
        "usage read just now · ○ cached reading · – reset: the window restarted",
    ),
    (
        "∣ in PLAN",
        "how much of the limit's time had passed when it was read; a meter filled beyond it is used faster than time passes. Yellow beside the meter (out in 1d1h, ~1d1h): when the limit runs out at its rate so far, a five-hour limit at that of the last hour, if well before its reset",
    ),
    (
        "last hour",
        "each cell of the timeline has the state that took most of it: ▆ is working, ▁ idle and ║ suspended, and the other marks are STATE's. A shorter wait counts in WAITED all the same. Codex and Antigravity record no wait for an approval, so theirs counts as work. WROTE counts output tokens, those of subagents too, also of ones that ended. A strip is blank where TTAM has no history of the row, and ? where TTAM does not know. TTAM keeps it in memory, so it begins anew with TTAM",
    ),
];

/// The help's states and terms, which the page shows too.
#[derive(Serialize)]
pub(crate) struct Legend {
    states: Vec<LegendState>,
    terms: Vec<LegendTerm>,
}

#[derive(Serialize)]
struct LegendState {
    mark: &'static str,
    word: &'static str,
    role: String,
    text: &'static str,
}

#[derive(Serialize)]
struct LegendTerm {
    term: &'static str,
    text: &'static str,
}

impl Legend {
    pub(crate) fn new() -> Self {
        Self {
            states: STATES
                .map(|(shown, text)| LegendState {
                    mark: shown.glyph(),
                    word: shown.label(),
                    role: shown.role().page_name(),
                    text,
                })
                .into(),
            terms: TERMS.map(|(term, text)| LegendTerm { term, text }).into(),
        }
    }
}

pub(super) fn help_entries(ctx: &ViewContext) -> Vec<HelpEntry> {
    use HelpEntry::*;
    let mut entries = vec![
        Paragraph("TTAM shows the coding agent sessions on this machine at a glance: Claude Code, Codex, Antigravity, the Cursor CLI and the Grok CLI, with what each is doing, its context and its CPU and memory, and how much of each account's plan is left. It reads what the agents record, changes none of their files and sends no telemetry. Its one action is ending a session's process with x, after you confirm. It never sends an agent a prompt or changes its settings."),
        Heading("KEYS"),
        Pair("↑↓ j k", "select a session; DETAILS shows it and the list scrolls with it".into()),
        Pair("PgUp PgDn", "move one page".into()),
        Pair("Home End", "first or last session".into()),
        Pair("w", "next session shown waiting, else failed, and after the last one the first".into()),
        Pair("W", "pauses in the last hour and time waiting together. ↑↓ picks a pause, Enter selects a live session. ▼ ended".into()),
        Pair("/", "match words across name, project, branch, model, effort, state, provider, profile, surface, tool, agent type, liveness, session ID or PID. Try /codex working".into()),
        Pair("Esc", "clear the filter, close a panel, or clear the selection, which hides DETAILS".into()),
        Pair("Enter", "full details for the selected session. End shows its last hour".into()),
        Pair("← →", "in full DETAILS, compare the previous or next matching session".into()),
        Pair("R", "open RESOURCES full screen. Tab switches between memory and CPU. Enter selects the agent or lists the host’s agents to choose from. Esc goes back".into()),
        Pair("P", "projects in the last hour. ↑↓ then Enter for sessions, again to select a match in AGENTS. Tab or Shift+Tab to sort".into()),
        Pair("p", "show or hide PLAN, the account usage".into()),
        Pair("e", "show or hide EVENTS".into()),
        Pair("r", "show or hide RESOURCES, including recent CPU graphs for hosts and helpers".into()),
        Pair("h", "show or hide HELPERS, the helper processes".into()),
        Pair("c / C", "show or hide COVERAGE / read all notes, gaps first".into()),
        Pair("", "Toggles last for this session. [panes] and [layout] in the configuration file set the defaults, the order, which panes stay longest when space is short and the spacing. s edits them".into()),
        Pair("E", "all events. ↑↓ picks one, Enter selects its session. Tab for waits, failed periods and stops in the last hour".into()),
        Pair(
            "u",
            if ctx.live_usage.any() {
                format!(
                    "refresh live usage now (private account queries, no model calls){}",
                    ctx.live_usage.off_note()
                )
            } else {
                format!("live usage is off; {}", ctx.live_usage.off_hint())
            },
        ),
        Pair("U", "usage details: every window with its scope, reset and read time, sources and notes".into()),
        Pair("t", "show or hide the timeline: what each session did in the last hour, how long it worked and how long it waited for you. The table leaves out columns to make room".into()),
        Pair("s", "settings: every option with its file key, edited in place and saved to the configuration file at once".into()),
        Pair("x", "end the selected session's process or see why TTAM refuses. Only y confirms, any other key cancels. Unix sends SIGTERM. Windows always ends the process forcibly".into()),
        Pair("X", "the same with SIGKILL on Unix".into()),
        Pair("?", "this help".into()),
        Pair("q Ctrl-C", "quit".into()),
        Heading("STATES"),
    ];
    entries.extend(STATES.map(|(shown, text)| State(shown, text)));
    entries.push(Heading("TERMS"));
    entries.extend(TERMS.map(|(term, text)| Pair(term, text.into())));
    entries.extend([
        Heading("ABOUT"),
        Pair(
            "theme",
            format!("{} ({})", ctx.theme.palette.name(), ctx.theme_reason),
        ),
        Pair("version", ctx.versions.app.clone()),
        Pair("core", ctx.versions.core.clone()),
    ]);
    entries
}

pub(super) fn help_lines(ctx: &ViewContext, width: usize) -> Vec<Line<'static>> {
    let t = ctx.theme;
    let key_w = 12.min(width / 3);
    let mut lines = Vec::new();
    for entry in help_entries(ctx) {
        // Keys are bold; states use their table style, so help explains the
        // colors too.
        let (key, style, text) = match entry {
            HelpEntry::Paragraph(text) => {
                lines.extend(
                    wrap(text, width)
                        .into_iter()
                        .map(|part| Line::from(Span::styled(part, t.s(Role::Text)))),
                );
                continue;
            }
            HelpEntry::Heading(title) => {
                if !lines.is_empty() {
                    lines.push(Line::default());
                }
                lines.push(Line::from(vec![Span::styled(title, t.bold(Role::Subtle))]));
                continue;
            }
            HelpEntry::Pair(key, text) => (key.to_owned(), t.bold(Role::Bright), text),
            HelpEntry::State(shown, text) => (
                format!("{} {}", shown.glyph(), shown.label()),
                t.s(shown.role()),
                text.to_owned(),
            ),
        };
        for (index, part) in wrap(&text, width.saturating_sub(key_w + 1))
            .into_iter()
            .enumerate()
        {
            let key_text = if index == 0 {
                key.clone()
            } else {
                String::new()
            };
            let mut spans = fit(vec![seg(key_text, style)], key_w, Align::Left);
            spans.push(Span::raw(" "));
            spans.push(Span::styled(part, t.s(Role::Text)));
            lines.push(Line::from(spans));
        }
    }
    lines
}

pub(super) fn draw_help(buf: &mut Buffer, body: Rect, state: &mut UiState, ctx: &ViewContext) {
    let t = ctx.theme;
    let width = body.width.min(100);
    let content_w = panel_rects(Rect { width, ..body }).1.width as usize;
    let lines = help_lines(ctx, content_w);
    let height = (lines.len() + 3).min(body.height as usize) as u16;
    let rect = Rect::new(
        body.x + (body.width - width) / 2,
        body.y + (body.height - height) / 2,
        width,
        height,
    );
    draw_scroll_panel(
        buf,
        rect,
        ScrollTitle::WithHints(card_title(t, "HELP", Some(PRODUCT_NAME.into()))),
        &lines,
        &mut state.help_scroll,
        t,
    );
}
