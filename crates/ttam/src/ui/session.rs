//! What DETAILS says of a session, and its card.

use super::{
    ViewContext,
    dashboard::{bottom_note, card_block, card_inner, card_title},
    plain::{lasted, state_text},
    state::UiState,
    text::{
        Align, Seg, age, bytes, clean, context_details, cpu_text, fit, line_of, out_tokens, plural,
        put_line, said, seg, short_path, surface_text, take_width, tokens, tool_label, truncate,
        tw, wrap,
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
use ttam_core::model::{Agent, Liveness, ResourceUsage, RowAction};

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
    let id = line_of(id);
    if tw(&id) > 12 {
        format!("{}…", take_width(&id, 8).0)
    } else {
        id
    }
}

/// What DETAILS says of the agent at `index`. The card gives the widths of the
/// first and the last section's values, for what is said only where it fits.
pub(super) fn detail_sections(
    view: &View<'_>,
    index: usize,
    ctx: &ViewContext,
    at_ms: u64,
    value_widths: Option<(usize, usize)>,
) -> Vec<Section> {
    let (identity_width, usage_width) = value_widths.unzip();
    let details = Details {
        view,
        index,
        agent: &view.s.agents[index],
        ctx,
        at_ms,
    };
    let section = |title, fields| Section { title, fields };
    vec![
        section("IDENTITY", details.identity(identity_width)),
        section("ACTIVITY", details.activity()),
        section("RESOURCES AND USAGE", details.resources(usage_width)),
    ]
}

fn or_dash(text: Option<String>) -> String {
    text.unwrap_or_else(|| "—".into())
}

struct Details<'a> {
    view: &'a View<'a>,
    index: usize,
    agent: &'a Agent,
    ctx: &'a ViewContext,
    at_ms: u64,
}

impl Details<'_> {
    fn since(&self, at: u64) -> String {
        age(self.at_ms.saturating_sub(at))
    }

    fn path(&self, path: &str) -> String {
        short_path(path, self.ctx.home.as_deref(), usize::MAX)
    }

    fn threads(&self) -> String {
        let threads = self.view.host(self.agent.owner).threads;
        plural(threads, "thread", "threads")
    }

    fn identity(&self, width: Option<usize>) -> Vec<Field> {
        let agent = self.agent;
        let kind = said(agent.agent_type.as_deref());
        let mut fields: Vec<Field> = kind
            .map(|kind| field("type", kind, Role::Text))
            .into_iter()
            .collect();
        let liveness = match agent.liveness {
            Liveness::Confirmed => "verified · exact live process identity",
            Liveness::Reported => "reported by the provider · parent process verified",
        };
        let surface = surface_text(agent.surface.as_deref());
        let surface = match (surface, &agent.surface_source) {
            (Some(surface), Some(source)) => format!("{surface} · {}", clean(source)),
            (surface, _) => or_dash(surface),
        };
        let session = session_short(&agent.conversation.session_id);
        let version = or_dash(agent.version.as_deref().map(clean));
        let uptime = or_dash(agent.started_at_ms.map(|at| self.since(at)));
        fields.extend([
            field("liveness", liveness, Role::Text),
            field("pid", self.pid(width), Role::Text),
            field("session", session, Role::Text),
            field("version", version, Role::Text),
            field("surface", surface, Role::Text),
            field("uptime", uptime, Role::Text),
            field("evidence", clean(&agent.evidence), Role::Subtle),
        ]);
        fields
    }

    fn pid(&self, width: Option<usize>) -> String {
        const WARNING: &str = " · cannot end";
        let number = self.agent.owner.pid.to_string();
        let described = match self.view.owned(self.index) {
            Owned::Own(_) => number.clone(),
            Owned::Hosted(host) => format!("{} · shared by {}", host.pid, self.threads()),
            Owned::InParent => format!("{number} · in parent process"),
        };
        if offers_end(self.agent) {
            return described;
        }
        // The card gains columns as it grows. Give the refusal priority over
        // the description, and show it only as a whole.
        let fits = |text: &str| width.is_none_or(|w| tw(text) + tw(WARNING) <= w);
        if fits(&described) {
            described + WARNING
        } else if fits(&number) {
            number + WARNING
        } else {
            described
        }
    }

    fn activity(&self) -> Vec<Field> {
        let agent = self.agent;
        let shown = self.view.shown[self.index];
        let state = if shown == Shown::Quiet {
            let reported = agent.activity.label();
            format!("quiet · reported {reported} with no activity for 15 min")
        } else {
            state_text(shown, lasted(self.view.s, agent, self.at_ms), agent)
        };
        let last = agent
            .last_activity_ms
            .map(|at| format!("{} ago", self.since(at)));
        let last = match (last, agent.last_tool.as_deref().map(tool_label)) {
            (Some(ago), Some(tool)) => format!("{ago} · {tool}"),
            (ago, tool) => or_dash(ago.or(tool)),
        };
        let last_role = match self.view.silent[self.index] {
            true => Role::Orange,
            false => Role::Text,
        };
        let model = match agent.model.as_deref() {
            Some(model) => field("model", clean(model), Role::Accent),
            None => field("model", "—", Role::Shade),
        };
        let effort = or_dash(said(agent.effort.as_deref()));
        let project = or_dash(agent.project.as_deref().map(|p| self.path(p)));
        let mut fields = vec![
            field("state", state, shown.role()),
            field("source", clean(&agent.activity_source), Role::Subtle),
            field("last", last, last_role),
            model,
            field("effort", effort, Role::Text),
            field("project", project, Role::Subtle),
        ];
        if let Some(branch) = &agent.branch {
            fields.push(field("branch", clean(branch), Role::Purple));
        }
        if let Some(main) = &agent.worktree_of {
            let main = format!("of {}", self.path(main));
            fields.push(field("worktree", main, Role::Subtle));
        }
        let mut agents = self.view.s.agents.iter();
        let parent = agent.parent_id.as_ref();
        if let Some(parent) = parent.and_then(|id| agents.find(|a| &a.id == id)) {
            fields.push(field("parent", line_of(&parent.name), Role::Text));
        }
        fields
    }

    fn resources(&self, width: Option<usize>) -> Vec<Field> {
        let agent = self.agent;
        let usage = &agent.usage;
        let mut fields = vec![self.process()];
        fields.extend(self.context(width));
        fields.push(match usage.output_since_start {
            Some(n) => {
                let output = format!("{} since TTAM started", out_tokens(n));
                field("output", output, Role::Green)
            }
            None => field("output", "—", Role::Shade),
        });
        if let Some(total) = usage.stored_total_tokens {
            let total = tokens(total);
            let stored = format!("{total} tokens · historical total, not context");
            fields.push(field("stored", stored, Role::Subtle));
        }
        if let Some(source) = &usage.source {
            fields.push(field("usage", clean(source), Role::Dim));
        }
        if let Some(writer) = agent.shared_with {
            let writer = format!("conversation written by PID {}", writer.pid);
            fields.push(field("shared", writer, Role::Subtle));
        }
        let notes = agent.notes.iter().take(8);
        fields.extend(notes.map(|note| field("note", clean(note), Role::Subtle)));
        fields
    }

    fn process(&self) -> Field {
        let measured = |r: &ResourceUsage| {
            let (cpu, memory) = (cpu_text(r.cpu_percent), bytes(r.rss_bytes));
            format!("{cpu} · {memory}")
        };
        let (value, role) = match self.view.owned(self.index) {
            Owned::Own(Some(r)) => (measured(r), Role::Text),
            Owned::Own(None) => ("— · not measured".into(), Role::Shade),
            Owned::Hosted(host) => {
                let usage = self.view.host(host).usage;
                let numbers = usage.map_or_else(String::new, |r| format!(" · {}", measured(r)));
                let (pid, threads) = (host.pid, self.threads());
                let host = format!("host {pid}{numbers} · counted once for {threads}");
                (host, Role::Text)
            }
            Owned::InParent => ("counted on the parent process".into(), Role::Subtle),
        };
        field("cpu/mem", value, role)
    }

    /// The context, then the capacity behind its percentage and where that
    /// came from.
    fn context(&self, width: Option<usize>) -> Vec<Field> {
        let usage = &self.agent.usage;
        let capacity = usage.context_capacity.filter(|&c| c > 0);
        let (mut context, window) = match (usage.context_tokens, capacity) {
            (Some(used), Some(capacity)) => {
                let (reading, limit) = context_details(used, capacity, width);
                (reading, Some(limit))
            }
            (Some(used), None) => (format!("{} · window unknown", tokens(used)), None),
            (None, capacity) => {
                let label = match self.agent.shared_with {
                    Some(_) => "accounted to the writing process",
                    None => "unknown",
                };
                (label.into(), capacity.map(tokens))
            }
        };
        if let Some(source) = &usage.context_source {
            context.push_str(&format!(" · {}", clean(source)));
        }
        if let Some(at) = usage.context_observed_at_ms {
            context.push_str(&format!(" · {} ago", self.since(at)));
        }
        let mut fields = vec![field("context", context, Role::Text)];
        if let Some(capacity) = window {
            let source = usage.context_capacity_source.as_deref().map(clean);
            let source = source.unwrap_or_else(|| "source not recorded".into());
            fields.push(field(
                "window",
                format!("{capacity} · {source}"),
                Role::Text,
            ));
        } else if usage.context_tokens.is_some() {
            let unknown = "unknown · no measured or documented capacity, so no %";
            fields.push(field("window", unknown, Role::Subtle));
        }
        fields
    }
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
            title: card_title(t, "DETAILS", Some(truncate(&line_of(&agent.name), 40))),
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
