//! TIMELINE (`t`): what each row of the table did in the last hour, as a strip
//! of cells, with the time it worked and the time it waited for you.

use super::*;

const HOUR_MS: u64 = 60 * 60 * 1000;
/// How many cells a strip can have: half a minute to five minutes each.
const STRIPS: [usize; 5] = [120, 60, 40, 20, 12];
const GAP: usize = 2;
/// WORKED and WAITED.
const TOTAL_W: usize = 6;
const LEGEND_GAP: usize = 3;

/// Each state in the order the legend names them.
const STATES: [Shown; 7] = [
    Shown::Working,
    Shown::Waiting,
    Shown::Shell,
    Shown::Idle,
    Shown::Suspended,
    Shown::Quiet,
    Shown::Unknown,
];

/// A state in a strip: the table's mark, except that work is a bar, an idle
/// time the ground it stands on, and a stopped process a mark that fonts draw
/// as wide as a cell.
fn mark(shown: Shown) -> &'static str {
    match shown {
        Shown::Working => "▆",
        Shown::Idle => "▁",
        Shown::Suspended => "║",
        other => other.glyph(),
    }
}

/// The states of an agent's hour before `end`, each from when until when. One
/// that the table shows quiet is so from its last sign of life on.
fn hour(agent: &Agent, shown: Shown, end: u64) -> Vec<(Shown, u64, u64)> {
    let start = end.saturating_sub(HOUR_MS);
    let ends = agent.timeline.iter().skip(1).map(|next| next.since_ms);
    let mut hour: Vec<_> = agent
        .timeline
        .iter()
        .zip(ends.chain([end]))
        .map(|(stretch, to)| {
            let from = stretch.since_ms.max(start);
            (Shown::from(stretch.activity), from, to.min(end))
        })
        .collect();
    if shown == Shown::Quiet
        && let Some((shown, from, to)) = hour.pop()
    {
        let silent = agent.last_activity_ms.unwrap_or(from).max(from).min(to);
        hour.extend([(shown, from, silent), (Shown::Quiet, silent, to)]);
    }
    hour.retain(|(_, from, to)| from < to);
    hour
}

/// The state that took most of each of `cells` equal parts of the hour
/// before `end`, and none where TTAM knows of nothing.
fn strip(hour: &[(Shown, u64, u64)], end: u64, cells: usize) -> Vec<Option<Shown>> {
    let start = end.saturating_sub(HOUR_MS);
    let part = HOUR_MS / cells as u64;
    (0..cells as u64)
        .map(|cell| {
            let (from, to) = (start + cell * part, start + (cell + 1) * part);
            let spent = |state: Shown| -> u64 {
                hour.iter()
                    .filter(|(shown, ..)| *shown == state)
                    .map(|(_, a, b)| (*b).min(to).saturating_sub((*a).max(from)))
                    .sum()
            };
            STATES
                .into_iter()
                .map(|state| (spent(state), state))
                .filter(|(ms, _)| *ms > 0)
                .max_by_key(|(ms, _)| *ms)
                .map(|(_, state)| state)
        })
        .collect()
}

fn time_in(hour: &[(Shown, u64, u64)], state: Shown) -> u64 {
    let of = hour.iter().filter(|(shown, ..)| *shown == state);
    of.map(|(_, from, to)| to - from).sum()
}

/// The cells of a name and of a strip in `width` cells, and whether the
/// totals have room. The names stay whole beside a strip of 40 cells or more,
/// a long one is cut before the strip gets shorter than that, and the totals
/// go last.
fn widths(names: usize, width: usize) -> (usize, usize, bool) {
    let totals = 2 * (GAP + TOTAL_W);
    let room = |name: usize, totals: usize| width.saturating_sub(name + GAP + totals);
    let longest = |room: usize| STRIPS.into_iter().find(|&cells| cells <= room);
    let whole = longest(room(names.clamp(16, 32), totals)).filter(|&cells| cells >= 40);
    let (cells, totals) = match whole.or_else(|| longest(room(16, totals))) {
        Some(cells) => (cells, totals),
        None => (longest(room(4, 0)).unwrap_or(12), 0),
    };
    (room(cells, totals).min(names.max(16)), cells, totals > 0)
}

/// The minutes ago that a strip of `cells` begins at, a quarter apart where
/// the labels have room, and `now` at its end.
pub(super) fn axis(cells: usize) -> String {
    let labels: &[&str] = match cells {
        40.. => &["60m", "45m", "30m", "15m"],
        20.. => &["60m", "30m"],
        _ => &["60m"],
    };
    let part = cells / labels.len();
    let axis: String = labels
        .iter()
        .map(|label| format!("{label:<part$}"))
        .collect();
    let end = cells.saturating_sub(3);
    axis.chars().take(end).chain("now".chars()).collect()
}

/// A time in WORKED or WAITED. None at all beside a state not known is no
/// zero.
fn time_seg(ms: u64, unknown: bool, role: Role, t: Theme) -> Seg {
    match ms {
        0 if unknown => seg("?", t.s(Role::Shade)),
        0 => seg("0", t.s(Role::Shade)),
        ms => seg(age(ms), t.s(role)),
    }
}

/// A line of the timeline before it is fitted to a width.
pub(super) enum Entry {
    Group(Vec<Seg>),
    Agent {
        name: Vec<Seg>,
        strip: Vec<Seg>,
        worked: Seg,
        waited: Seg,
    },
}

/// The timeline of the view's rows with strips of `cells` cells.
pub(super) struct Timeline {
    pub(super) entries: Vec<Entry>,
    /// How many sessions there are, and how long they worked and waited
    /// together, without their subagents.
    pub(super) total: [Seg; 3],
    /// What the marks in the strips mean.
    pub(super) legend: Vec<Vec<Seg>>,
}

impl Timeline {
    pub(super) fn of(view: &View<'_>, cells: usize, t: Theme) -> Self {
        // What a pass read holds for that pass, however old it is by now.
        let end = view.s.captured_at_ms;
        let (mut sessions, mut worked, mut waited, mut unsure) = (0, 0, 0, false);
        let mut seen = Vec::new();
        let mut entries = Vec::new();
        for row in &view.rows {
            let row = match row {
                Row::Agent(row) => row,
                Row::Group(group) => {
                    let title = group_title_segs(group.provider, &group.profile, t);
                    entries.push(Entry::Group(title));
                    continue;
                }
                Row::Host(..) | Row::Gap => continue,
            };
            let agent = &view.s.agents[row.index];
            let hour = hour(agent, view.shown[row.index], end);
            let work = time_in(&hour, Shown::Working);
            let wait = time_in(&hour, Shown::Waiting);
            let unknown = time_in(&hour, Shown::Unknown) > 0;
            if row.depth == 0 {
                sessions += 1;
                worked += work;
                waited += wait;
                unsure |= unknown;
            }
            let strip = strip(&hour, end, cells);
            let marks = strip.chunk_by(|a, b| a == b).map(|part| match part[0] {
                Some(shown) => seg(mark(shown).repeat(part.len()), t.s(shown.role())),
                None => seg(" ".repeat(part.len()), Style::default()),
            });
            let stopped = view.shown[row.index] == Shown::Suspended;
            entries.push(Entry::Agent {
                name: agent_name_segs(row, agent, stopped, t),
                strip: marks.collect(),
                worked: time_seg(work, unknown, Role::Green, t),
                waited: time_seg(wait, unknown, Role::Yellow, t),
            });
            seen.extend(strip);
        }
        let dim = |text: String| seg(text, t.s(Role::Dim));
        let mut legend: Vec<_> = STATES
            .into_iter()
            .filter(|state| seen.contains(&Some(*state)))
            .map(|state| {
                let label = dim(format!(" {}", state.label()));
                vec![seg(mark(state), t.s(state.role())), label]
            })
            .collect();
        if seen.contains(&None) {
            legend.push(vec![dim("blank: not seen".into())]);
        }
        let sessions = plural(sessions, "session", "sessions");
        Self {
            entries,
            total: [
                seg(sessions, t.s(Role::Subtle)),
                time_seg(worked, unsure, Role::Green, t),
                time_seg(waited, unsure, Role::Yellow, t),
            ],
            legend,
        }
    }
}

/// The timeline fitted to `width` cells, the column heads first.
fn lines(view: &View<'_>, filter: &str, width: usize, t: Theme) -> Vec<Line<'static>> {
    let names = view.rows.iter().map(|row| match row {
        Row::Agent(row) => {
            let name = agent_name_text(&view.s.agents[row.index], row.depth);
            tw(&tree_prefix(row)) + tw(&name)
        }
        _ => 0,
    });
    let (name_w, cells, totals) = widths(names.max().unwrap_or(0), width);
    let line = |name: Vec<Seg>, strip: Vec<Seg>, worked: Seg, waited: Seg| {
        let mut spans = fit(name, name_w, Align::Left);
        spans.extend(fit(vec![], GAP, Align::Left));
        spans.extend(fit(strip, cells, Align::Left));
        for total in [worked, waited].into_iter().filter(|_| totals) {
            spans.extend(fit(vec![], GAP, Align::Left));
            spans.extend(fit(vec![total], TOTAL_W, Align::Right));
        }
        Line::from(spans)
    };
    let dim = |text: &str| seg(text, t.s(Role::Dim));
    let mut lines = vec![line(
        vec![dim("AGENT")],
        vec![dim(&axis(cells))],
        dim("WORKED"),
        dim("WAITED"),
    )];
    if view.agent_rows == 0 {
        let none = dim(&no_rows(view.s, filter, width));
        lines.push(Line::from(fit(vec![none], width, Align::Left)));
        return lines;
    }
    let timeline = Timeline::of(view, cells, t);
    for (at, entry) in timeline.entries.into_iter().enumerate() {
        match entry {
            Entry::Group(title) => {
                if at > 0 {
                    lines.push(Line::default());
                }
                lines.push(Line::from(fit(title, width, Align::Left)));
            }
            Entry::Agent {
                name,
                strip,
                worked,
                waited,
            } => lines.push(line(name, strip, worked, waited)),
        }
    }
    lines.push(Line::default());
    let [sessions, worked, waited] = timeline.total;
    lines.push(line(vec![sessions], vec![], worked, waited));
    let mut at = width;
    for mut entry in timeline.legend {
        if at + LEGEND_GAP + width_of(&entry) > width {
            lines.push(Line::default());
            at = 0;
        } else {
            entry.insert(0, seg(" ".repeat(LEGEND_GAP), Style::default()));
        }
        at += width_of(&entry);
        let spans = entry.into_iter().map(|s| Span::styled(s.text, s.style));
        lines.last_mut().expect("the heads").extend(spans);
    }
    lines
}

pub(super) fn draw(
    buf: &mut Buffer,
    body: Rect,
    view: &View<'_>,
    state: &mut UiState,
    ctx: &ViewContext,
) {
    let t = ctx.theme;
    let mut scroll = state.panel_scroll;
    draw_scroll_panel(
        buf,
        body,
        card_title(t, "TIMELINE", Some("the last hour · t closes".into())),
        1,
        |width| lines(view, &state.filter, width, t),
        &mut scroll,
        t,
    );
    state.panel_scroll = scroll;
}

#[cfg(test)]
mod tests {
    use super::*;
    use ttam_core::demo::{FROZEN_NOW_MS as NOW, snapshot_at};
    use ttam_core::model::Stretch;

    const MIN: u64 = 60_000;

    /// The demo with one row, which did what `timeline` says: each activity
    /// and how many minutes ago it began.
    fn did(timeline: &[(Activity, u64)]) -> Snapshot {
        let mut s = snapshot_at(NOW);
        s.agents.truncate(1);
        s.agents[0].timeline = timeline
            .iter()
            .map(|&(activity, minutes)| Stretch {
                activity,
                since_ms: NOW - minutes * MIN,
            })
            .collect();
        s.agents[0].activity = timeline.last().unwrap().0;
        s
    }

    fn drawn(s: &Snapshot, filter: &str, width: usize) -> Vec<String> {
        let view = View::build(s, filter, NOW + 5_000);
        lines(&view, filter, width, Theme::new(Palette::Dark))
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn a_strip_and_its_totals_say_what_the_hour_was() {
        use Activity::{Idle, Unknown, Waiting, Working};
        let s = did(&[
            (Idle, 300),
            (Working, 45),
            (Waiting, 30),
            (Unknown, 15),
            (Working, 9),
        ]);
        let lines = drawn(&s, "", 100);
        assert_eq!(
            lines[0].trim_end(),
            "AGENT             60m            45m            30m            15m         now  WORKED  WAITED"
        );
        let strip = format!(
            "{}{}{}{}{}",
            "▁".repeat(15),
            "▆".repeat(15),
            "◆".repeat(15),
            "?".repeat(6),
            "▆".repeat(9)
        );
        assert_eq!(
            lines[2],
            format!("ttam-ui           {strip}     24m     15m")
        );
        let total = lines[lines.len() - 2]
            .split_whitespace()
            .collect::<Vec<_>>();
        assert_eq!(total, ["1", "session", "24m", "15m"]);
        assert_eq!(
            lines.last().unwrap(),
            "▆ working   ◆ waiting   ▁ idle   ? unknown"
        );
    }

    #[test]
    fn what_came_before_ttam_saw_a_row_stays_blank() {
        let lines = drawn(&did(&[(Activity::Working, 20)]), "", 100);
        let strip = format!("{}{}", " ".repeat(40), "▆".repeat(20));
        assert_eq!(
            lines[2],
            format!("ttam-ui           {strip}     20m       0")
        );
        assert!(lines.last().unwrap().ends_with("blank: not seen"));
    }

    #[test]
    fn an_hour_in_a_state_not_known_has_no_total() {
        let lines = drawn(&did(&[(Activity::Unknown, 60)]), "", 100);
        for line in [&lines[2], &lines[lines.len() - 2]] {
            assert!(line.ends_with("       ?       ?"), "{line}");
        }
    }

    /// The table calls a subagent quiet that says nothing for 15 minutes, so
    /// its work ends with its last sign of life.
    #[test]
    fn a_silent_subagent_worked_until_its_last_sign_of_life() {
        let mut s = did(&[(Activity::Working, 50)]);
        s.agents[0].liveness = Liveness::Reported;
        s.agents[0].last_activity_ms = Some(NOW - 30 * MIN);
        let lines = drawn(&s, "", 100);
        let strip = format!("{}{}{}", " ".repeat(10), "▆".repeat(20), "…".repeat(30));
        assert_eq!(
            lines[2],
            format!("ttam-ui           {strip}     20m       0")
        );
    }

    /// Every line fits, a strip has a part of the hour for each of its cells,
    /// and a name is cut only beside a strip that is short already.
    #[test]
    fn a_timeline_fits_every_width() {
        let s = snapshot_at(NOW);
        for width in 20..200 {
            let lines = drawn(&s, "", width);
            for line in &lines {
                assert!(tw(line) <= width, "{width}: {line}");
            }
            let cell = |part: &str| tw(lines[0].split(part).next().unwrap());
            let cells = cell("now") + 3 - cell("60m");
            assert!(STRIPS.contains(&cells), "{width}: {}", lines[0]);
            assert_eq!(lines[0].contains("WORKED"), width >= 46, "{width}");
            let whole = lines.iter().any(|l| l.contains("Debug Bluetooth pairing "));
            assert!(whole || cells <= 40, "{width}: {lines:?}");
        }
    }

    #[test]
    fn a_timeline_without_rows_says_so() {
        let s = snapshot_at(NOW);
        assert!(drawn(&s, "zz", 80)[1].contains("No sessions match \"zz\""));
        let none = Snapshot::empty();
        assert!(drawn(&none, "", 80)[1].contains("collecting"));
    }
}
