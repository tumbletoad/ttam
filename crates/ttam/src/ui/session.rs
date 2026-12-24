//! What DETAILS says of a session, and its card.

use super::{
    ViewContext,
    dashboard::{bottom_note, card_block, card_inner, card_title},
    plain::{lasted, state_text},
    state::UiState,
    text::{
        Align, Seg, age, bytes, clean, context_details, cpu_text, fit, out_tokens, plural,
        put_line, seg, short_path, surface_label, take_width, tokens, tool_label, truncate, tw,
        wrap,
    },
    theme::{Role, Theme},
    view::{Owned, Shown, View},
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    text::{Line, Span},
    widgets::Widget,
};
use ttam_core::model::{Agent, Liveness, RowAction};

pub(super) fn offers_end(agent: &Agent) -> bool {
    agent.actions.contains(&RowAction::End)
}

pub(super) struct Field {
    pub(super) label: &'static str,
    pub(super) value: String,
    pub(super) role: Role,
}

pub(super) fn field(label: &'static str, value: impl Into<String>, role: Role) -> Field {
    Field {
        label,
        value: value.into(),
        role,
    }
}

pub(super) struct Section {
    pub(super) title: &'static str,
    pub(super) fields: Vec<Field>,
}

pub(super) fn session_short(id: &str) -> String {
    let id = clean(id.trim());
    if tw(&id) > 12 {
        format!("{}…", take_width(&id, 8).0)
    } else {
        id
    }
}

pub(super) fn detail_sections(
    view: &View<'_>,
    index: usize,
    ctx: &ViewContext,
    at_ms: u64,
    value_widths: Option<(usize, usize)>,
) -> Vec<Section> {
    let (identity_width, usage_width) = value_widths.unzip();
    let s = view.s;
    let agent = &s.agents[index];
    let ago = |at: u64| format!("{} ago", age(at_ms.saturating_sub(at)));
    let mut identity = Vec::new();
    if let Some(kind) = &agent.agent_type {
        identity.push(field("type", clean(kind), Role::Text));
    }
    identity.push(field(
        "liveness",
        match agent.liveness {
            Liveness::Confirmed => "verified · exact live process identity",
            Liveness::Reported => "reported by the provider · parent process verified",
        },
        Role::Text,
    ));
    let threads = view.host(agent.owner).threads;
    let mut pid = match view.owned(index) {
        Owned::Own(_) => agent.owner.pid.to_string(),
        Owned::Hosted(host) => format!(
            "{} · shared by {}",
            host.pid,
            plural(threads, "thread", "threads")
        ),
        Owned::InParent => format!("{} · in parent process", agent.owner.pid),
    };
    // The card gains columns as it grows. Give the refusal priority over
    // the description, and show it only as a whole.
    if !offers_end(agent) {
        const WARNING: &str = " · cannot end";
        let fits = |text: &str| identity_width.is_none_or(|w| tw(text) + tw(WARNING) <= w);
        if fits(&pid) {
            pid.push_str(WARNING);
        } else {
            let number = agent.owner.pid.to_string();
            if fits(&number) {
                pid = number + WARNING;
            }
        }
    }
    identity.push(field("pid", pid, Role::Text));
    identity.push(field(
        "session",
        session_short(&agent.conversation.session_id),
        Role::Text,
    ));
    identity.push(field(
        "version",
        agent
            .version
            .as_deref()
            .map(clean)
            .unwrap_or_else(|| "—".into()),
        Role::Text,
    ));
    identity.push(field(
        "surface",
        match &agent.surface_source {
            Some(source) if agent.surface.is_some() => format!(
                "{} · {}",
                surface_label(agent.surface.as_deref()),
                clean(source)
            ),
            _ => surface_label(agent.surface.as_deref()),
        },
        Role::Text,
    ));
    identity.push(field(
        "uptime",
        agent
            .started_at_ms
            .map(|at| age(at_ms.saturating_sub(at)))
            .unwrap_or_else(|| "—".into()),
        Role::Text,
    ));
    identity.push(field("evidence", clean(&agent.evidence), Role::Subtle));

    let shown = view.shown[index];
    let mut activity = vec![field(
        "state",
        if shown == Shown::Quiet {
            format!(
                "quiet · reported {} with no activity for 15 min",
                agent.activity.label()
            )
        } else {
            state_text(shown, lasted(view.s, agent, at_ms), agent)
        },
        shown.role(),
    )];
    activity.push(field("source", clean(&agent.activity_source), Role::Subtle));
    activity.push(field(
        "last",
        match (agent.last_activity_ms, &agent.last_tool) {
            (Some(at), Some(tool)) => format!("{} · {}", ago(at), tool_label(tool)),
            (Some(at), None) => ago(at),
            (None, Some(tool)) => tool_label(tool),
            (None, None) => "—".into(),
        },
        if view.silent[index] {
            Role::Orange
        } else {
            Role::Text
        },
    ));
    activity.push(field(
        "model",
        agent
            .model
            .as_deref()
            .map(clean)
            .unwrap_or_else(|| "—".into()),
        if agent.model.is_some() {
            Role::Accent
        } else {
            Role::Shade
        },
    ));
    activity.push(field(
        "effort",
        agent
            .effort
            .as_deref()
            .map(clean)
            .unwrap_or_else(|| "—".into()),
        Role::Text,
    ));
    activity.push(field(
        "project",
        agent
            .project
            .as_deref()
            .map(|p| short_path(p, ctx.home.as_deref(), usize::MAX))
            .unwrap_or_else(|| "—".into()),
        Role::Subtle,
    ));
    if let Some(branch) = &agent.branch {
        activity.push(field("branch", clean(branch), Role::Purple));
    }
    if let Some(main) = &agent.worktree_of {
        let main = short_path(main, ctx.home.as_deref(), usize::MAX);
        activity.push(field("worktree", format!("of {main}"), Role::Subtle));
    }
    if let Some(parent) = agent
        .parent_id
        .as_ref()
        .and_then(|id| s.agents.iter().find(|a| &a.id == id))
    {
        activity.push(field("parent", clean(&parent.name), Role::Text));
    }

    let mut resources = Vec::new();
    match view.owned(index) {
        Owned::Own(Some(r)) => resources.push(field(
            "cpu/mem",
            format!("{} · {}", cpu_text(r.cpu_percent), bytes(r.rss_bytes)),
            Role::Text,
        )),
        Owned::Own(None) => resources.push(field("cpu/mem", "— · not measured", Role::Shade)),
        Owned::Hosted(host) => {
            let numbers = view
                .host(host)
                .usage
                .map(|r| format!(" · {} · {}", cpu_text(r.cpu_percent), bytes(r.rss_bytes)))
                .unwrap_or_default();
            resources.push(field(
                "cpu/mem",
                format!(
                    "host {}{numbers} · counted once for {}",
                    host.pid,
                    plural(threads, "thread", "threads")
                ),
                Role::Text,
            ));
        }
        Owned::InParent => resources.push(field(
            "cpu/mem",
            "counted on the parent process",
            Role::Subtle,
        )),
    }
    let usage = &agent.usage;
    let (mut context, window) = match (
        usage.context_tokens,
        usage.context_capacity.filter(|&c| c > 0),
    ) {
        (Some(used), Some(capacity)) => {
            let (reading, limit) = context_details(used, capacity, usage_width);
            (reading, Some(limit))
        }
        (Some(used), None) => (format!("{} · window unknown", tokens(used)), None),
        (None, capacity) => {
            let label = if agent.shared_with.is_some() {
                "accounted to the writing process"
            } else {
                "unknown"
            };
            (label.into(), capacity.map(tokens))
        }
    };
    if let Some(source) = &usage.context_source {
        context.push_str(&format!(" · {}", clean(source)));
    }
    if let Some(at) = usage.context_observed_at_ms {
        context.push_str(&format!(" · {}", ago(at)));
    }
    resources.push(field("context", context, Role::Text));
    // The capacity behind the percentage and where it came from.
    match (window, &usage.context_capacity_source) {
        (Some(capacity), source) => resources.push(field(
            "window",
            format!(
                "{capacity} · {}",
                source
                    .as_deref()
                    .map(clean)
                    .unwrap_or_else(|| "source not recorded".into())
            ),
            Role::Text,
        )),
        (None, _) if usage.context_tokens.is_some() => resources.push(field(
            "window",
            "unknown · no measured or documented capacity, so no %",
            Role::Subtle,
        )),
        (None, _) => {}
    }
    resources.push(match usage.output_since_start {
        Some(n) => field(
            "output",
            format!("{} since TTAM started", out_tokens(n)),
            Role::Green,
        ),
        None => field("output", "—", Role::Shade),
    });
    if let Some(total) = usage.stored_total_tokens {
        resources.push(field(
            "stored",
            format!("{} tokens · historical total, not context", tokens(total)),
            Role::Subtle,
        ));
    }
    if let Some(source) = &usage.source {
        resources.push(field("usage", clean(source), Role::Dim));
    }
    if let Some(writer) = agent.shared_with {
        resources.push(field(
            "shared",
            format!("conversation written by PID {}", writer.pid),
            Role::Subtle,
        ));
    }
    for note in agent.notes.iter().take(8) {
        resources.push(field("note", clean(note), Role::Subtle));
    }
    vec![
        Section {
            title: "IDENTITY",
            fields: identity,
        },
        Section {
            title: "ACTIVITY",
            fields: activity,
        },
        Section {
            title: "RESOURCES AND USAGE",
            fields: resources,
        },
    ]
}

pub(super) const LABEL_W: usize = 10;

fn field_line(f: &Field, width: usize, t: Theme) -> Line<'static> {
    Line::from(fit(
        vec![
            seg(format!("{:<LABEL_W$}", f.label), t.s(Role::Dim)),
            seg(f.value.clone(), t.s(f.role)),
        ],
        width,
        Align::Left,
    ))
}

pub(super) fn wrapped_field(f: &Field, width: usize, t: Theme) -> Vec<Line<'static>> {
    let value_w = width.saturating_sub(LABEL_W).max(8);
    wrap(&f.value, value_w)
        .into_iter()
        .enumerate()
        .map(|(index, part)| {
            let label = if index == 0 { f.label } else { "" };
            Line::from(vec![
                Span::styled(format!("{label:<LABEL_W$}"), t.s(Role::Dim)),
                Span::styled(part, t.s(f.role)),
            ])
        })
        .collect()
}

pub(super) struct DetailsCard {
    title: Vec<Seg>,
    /// Each column's lines and width. The columns share the card's width:
    /// cells that do not divide evenly go to the first ones.
    columns: Vec<(Vec<Line<'static>>, usize)>,
    /// Cells between the columns.
    gap: usize,
}

impl DetailsCard {
    /// The selected session's card. `None` while nothing is selected.
    pub(super) fn build(
        view: &View<'_>,
        state: &UiState,
        ctx: &ViewContext,
        at_ms: u64,
        width: usize,
    ) -> Option<Self> {
        let t = ctx.theme;
        let index = state
            .selected_id
            .as_ref()
            .and_then(|id| view.s.agents.iter().position(|a| &a.id == id))?;
        let gap = 3 + usize::from(state.layout.spacing);
        // Three columns when wide, two at medium widths, else one.
        let count = if width >= 108 {
            3
        } else if width >= 72 {
            2
        } else {
            1
        };
        let cells = width.saturating_sub(gap * (count - 1));
        let col_w = |index: usize| cells / count + usize::from(index < cells % count);
        let identity = col_w(0).saturating_sub(LABEL_W);
        let usage = col_w(count - 1).saturating_sub(LABEL_W);
        let sections = detail_sections(view, index, ctx, at_ms, Some((identity, usage)));
        let section_lines = |section: &Section, w: usize| {
            let mut lines = vec![Line::from(fit(
                vec![seg(section.title, t.bold(Role::Subtle))],
                w,
                Align::Left,
            ))];
            lines.extend(section.fields.iter().map(|f| field_line(f, w, t)));
            lines
        };
        let stack = |sections: &[Section], w: usize| {
            let mut all = Vec::new();
            for (index, section) in sections.iter().enumerate() {
                if index > 0 {
                    all.push(Line::default());
                }
                all.extend(section_lines(section, w));
            }
            all
        };
        let columns = match count {
            3 => sections
                .iter()
                .enumerate()
                .map(|(index, section)| (section_lines(section, col_w(index)), col_w(index)))
                .collect(),
            2 => vec![
                (section_lines(&sections[0], col_w(0)), col_w(0)),
                (stack(&sections[1..], col_w(1)), col_w(1)),
            ],
            _ => vec![(stack(&sections, col_w(0)), col_w(0))],
        };
        let agent = &view.s.agents[index];
        Some(Self {
            title: card_title(t, "DETAILS", Some(truncate(&clean(&agent.name), 40))),
            columns,
            gap,
        })
    }

    pub(super) fn height(&self) -> usize {
        self.columns
            .iter()
            .map(|(lines, _)| lines.len())
            .max()
            .unwrap_or(0)
    }

    pub(super) fn draw(&self, buf: &mut Buffer, rect: Rect, t: Theme, clipped: bool) {
        let mut block = card_block(t, self.title.clone(), Role::Track);
        if clipped {
            block = block.title_bottom(bottom_note(t, "Enter: full view ↓".into()));
        }
        let inner = card_inner(rect);
        let mut x = inner.x;
        for (column, col_w) in &self.columns {
            let visible = inner.height as usize;
            for (row, line) in column.iter().take(visible).enumerate() {
                // Never leave a section heading without any of its fields.
                let heading = line.spans.first().is_some_and(|span| {
                    !span.content.trim().is_empty()
                        && span
                            .content
                            .chars()
                            .all(|c| c.is_ascii_uppercase() || c == ' ')
                });
                if heading && row + 1 == visible && column.len() > visible {
                    continue;
                }
                put_line(buf, x, inner.y + row as u16, *col_w, line);
            }
            x += (col_w + self.gap) as u16;
        }
        block.render(rect, buf);
    }
}

/// In a short panel keep the last header (column names) and always
/// leave room for a data row.
pub(super) fn header_rows(content: Rect, headers: usize) -> usize {
    headers.min(usize::from(content.height.saturating_sub(1)))
}

/// Share the screen if the table can keep six rows or show all its rows.
/// A summary can borrow one of those rows once the split is decided.
pub(super) fn panel_split(
    body: Rect,
    view: &View<'_>,
    compact: bool,
    panel_lines: usize,
    summary: bool,
) -> (Option<Rect>, Rect) {
    if compact || view.s.generation == 0 {
        return (None, body);
    }
    let has_rows = view.agent_rows > 0;
    let table_nat = if has_rows {
        4 + view.rows.len() as u16
    } else {
        5
    };
    let keep = if has_rows {
        4 + 6.min(view.rows.len() as u16)
    } else {
        5
    };
    // Let the list decide whether to share the screen. Only then can a
    // summary borrow one table row, still within the same half-screen cap.
    let want = |lines: usize| lines.saturating_add(2).clamp(6, u16::MAX as usize) as u16;
    let cap = (body.height / 2).max(6);
    if body.height.saturating_sub(want(panel_lines).min(cap)) < keep {
        return (None, body);
    }
    let want = want(panel_lines + usize::from(summary));
    let table_h = table_nat.min(body.height.saturating_sub(want.min(cap)));
    let table = Rect::new(body.x + 1, body.y, body.width.saturating_sub(2), table_h);
    let height = (body.height - table_h).min(want);
    (
        Some(table),
        Rect::new(body.x, body.y + table_h, body.width, height),
    )
}
