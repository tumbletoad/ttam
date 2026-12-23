//! Browse full DETAILS in table order. Lines wrap differently even for two
//! sessions on the same host, so follow a field by its section and label.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Place {
    section: &'static str,
    label: Option<&'static str>,
}

#[derive(Debug, Default)]
pub(super) struct Reading {
    first: Option<Place>,
    /// Keep the original field across a shorter page or a missing field.
    comparing: Option<Place>,
}

impl Reading {
    pub(super) fn switch(&mut self) {
        self.comparing = self.comparing.or(self.first);
    }
}

pub(super) struct Heading {
    name: String,
    position: usize,
    total: usize,
    filtered: bool,
}

impl Heading {
    /// Use the lower rule, or spare room after the name if there is no
    /// border. The current line range has already taken its space.
    pub(super) fn fit(
        self,
        t: Theme,
        room: usize,
        below: Option<usize>,
    ) -> (Vec<Seg>, Option<Line<'static>>) {
        let mut title = card_title(t, "DETAILS", Some(self.name));
        if self.total < 2 {
            return (title, None);
        }
        let current = self.position;
        let total = self.total;
        let what = if self.filtered { "match" } else { "session" };
        let spare = below.unwrap_or_else(|| room.saturating_sub(width_of(&title)));
        let arrow = t.bold(Role::Bright);
        for (label, gap) in [
            (format!("{what} {current} of {total}"), " "),
            (format!("{current}/{total}"), ""),
            (String::new(), ""),
        ] {
            let mut hint = Vec::new();
            if current > 1 {
                hint.push(seg(format!("←{gap}"), arrow));
            }
            if !label.is_empty() {
                hint.push(seg(label, t.s(Role::Dim)));
            }
            if current < total {
                hint.push(seg(format!("{gap}→"), arrow));
            }
            if width_of(&hint) + 3 > spare {
                continue;
            }
            if below.is_some() {
                let mut spans = vec![Span::raw(" ")];
                spans.extend(hint.into_iter().map(|s| Span::styled(s.text, s.style)));
                spans.push(Span::raw(" "));
                return (title, Some(Line::from(spans)));
            }
            title.push(seg(" · ", t.s(Role::Dim)));
            title.extend(hint);
            break;
        }
        (title, None)
    }
}

pub(super) fn draw(
    buf: &mut Buffer,
    body: Rect,
    view: &View<'_>,
    state: &mut UiState,
    ctx: &ViewContext,
) {
    let Some((position, (_, agent))) = view
        .selectable_agents()
        .enumerate()
        .find(|(_, (_, a))| Some(&view.s.agents[a.index].id) == state.selected_id.as_ref())
    else {
        return;
    };
    let heading = Heading {
        name: truncate(&clean(&view.s.agents[agent.index].name), 40),
        position: position + 1,
        total: view.match_count(),
        filtered: !state.filter.trim().is_empty(),
    };
    let t = ctx.theme;
    let content = panel_rects(body).1;
    let mut lines = Vec::new();
    let mut places = Vec::new();
    for section in detail_sections(view, agent.index, ctx, view.at_ms, None) {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        let heading = Place {
            section: section.title,
            label: None,
        };
        places.push((lines.len(), heading));
        lines.push(Line::styled(section.title, t.bold(Role::Subtle)));
        for f in &section.fields {
            places.push((
                lines.len(),
                Place {
                    label: Some(f.label),
                    ..heading
                },
            ));
            lines.extend(wrapped_field(f, content.width as usize, t));
        }
    }

    let reading = &mut state.details;
    let scroll = &mut state.panel_scroll;
    // Wrapping can change on each refresh. Keep the comparison in view
    // until the reader scrolls, then page from the lines they last saw.
    if let Some(place) = reading.comparing {
        scroll.anchor = places
            .iter()
            .find(|(_, field)| *field == place)
            .or_else(|| {
                places
                    .iter()
                    .find(|(_, field)| field.section == place.section)
            })
            .map(|&(line, _)| line);
    }
    if !scroll.pending.is_empty() {
        reading.comparing = None;
    }
    let win = draw_scroll_panel(buf, body, ScrollTitle::Details(heading), &lines, scroll, t);
    // At a section break the reader sees the next heading first.
    let first = win.start + usize::from(lines[win.start].spans.is_empty());
    reading.first = places
        .iter()
        .rev()
        .find(|(line, _)| *line <= first)
        .map(|&(_, field)| field);
}
