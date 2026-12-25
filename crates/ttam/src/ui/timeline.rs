//! The timeline (`t`): what each row of the table did in the last hour, as a
//! strip of cells, with the time it worked, the time it waited for you and
//! the tokens it wrote.

use super::{
    GAP, ViewContext,
    columns::{Col, ColumnPlan, StateMode, plan_columns},
    concurrent::{Concurrent, HOUR_MS, Intervals},
    session::{Section, field},
    text::{Seg, age, grouped_digits, plural, seg, state_age, tokens, width_of},
    theme::{Role, Theme},
    view::{Row, Shown, View},
};
use ratatui::style::Style;
use std::collections::HashMap;
use ttam_core::model::{Activity, Agent, EndedSession, Stretch};

/// The shortest strip beside the totals, and the longest without them.
const SHORT: usize = 12;
/// The shortest strip beside WROTE.
const SHORT_BY_WROTE: usize = 17;
/// The shortest strip, in a window of the smallest size.
const SHORTEST: usize = 6;
/// WORKED and WAITED.
const TOTAL_W: usize = 6;
const WROTE_W: usize = 5;
/// The narrowest name beside the totals.
const SHORT_NAME: usize = 12;
const LEGEND_GAP: usize = 3;

/// Each state in the order the legend names them.
const STATES: [Shown; 8] = [
    Shown::Working,
    Shown::Waiting,
    Shown::Shell,
    Shown::Failed,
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

/// Clip at the scan. The next state distinguishes a gap from a known
/// transition, and a state ending at the scan from one beginning then.
pub(super) fn stretches(
    agent: &Agent,
    end: u64,
) -> impl Iterator<Item = (Stretch, u64, u64, Option<Activity>)> + '_ {
    between(&agent.timeline, end.saturating_sub(HOUR_MS), end)
}

/// An ended session contributes only through the last scan that read it.
pub(super) fn ended_stretches(
    session: &EndedSession,
    end: u64,
) -> impl Iterator<Item = (Stretch, u64, u64, Option<Activity>)> + '_ {
    between(
        &session.timeline,
        end.saturating_sub(HOUR_MS),
        session.last_seen_ms.min(end),
    )
}

fn between(
    timeline: &[Stretch],
    start: u64,
    end: u64,
) -> impl Iterator<Item = (Stretch, u64, u64, Option<Activity>)> + '_ {
    let ends = timeline.iter().skip(1).map(Some);
    timeline
        .iter()
        .zip(ends.chain([None]))
        .filter_map(move |(stretch, next)| {
            let from = stretch.since_ms.max(start);
            let to = next.map_or(end, |stretch| stretch.since_ms.min(end));
            (from < to || (next.is_none() && from == to)).then_some((
                *stretch,
                from,
                to,
                next.map(|stretch| stretch.activity),
            ))
        })
}

/// A row that the table shows quiet is so from its last sign of life on.
fn hour(agent: &Agent, shown: Shown, end: u64) -> Vec<(Shown, u64, u64)> {
    let mut hour: Vec<_> = stretches(agent, end)
        .map(|(stretch, from, to, _)| (Shown::from(stretch.activity), from, to))
        .collect();
    if shown == Shown::Quiet
        && let Some((shown, from, to)) = hour.pop()
    {
        let silent = agent.last_activity_ms.unwrap_or(from).max(from).min(to);
        hour.extend([(shown, from, silent), (Shown::Quiet, silent, to)]);
    }
    // Keep an open pause even on the first scan, when it has no length yet.
    hour.retain(|(shown, from, to)| from < to || shown.pause().is_some());
    hour
}

/// The state that took most of each of `cells` equal parts of the hour
/// before `end`, and none where TTAM knows of nothing.
fn strip(hour: &[(Shown, u64, u64)], end: u64, cells: usize) -> Vec<Option<Shown>> {
    // Each edge is rounded by itself, so no part of the hour is left out.
    let edge = |cell: usize| end.saturating_sub(HOUR_MS * (cells - cell) as u64 / cells as u64);
    let most = |cell| {
        let (begins, ends) = (edge(cell), edge(cell + 1));
        let first = hour.partition_point(|(_, _, to)| *to <= begins);
        let within = hour[first..].iter().take_while(|(_, from, _)| *from < ends);
        let mut spent = STATES.map(|state| (state, 0));
        for &(shown, from, to) in within {
            let state = spent.iter_mut().find(|(state, _)| *state == shown);
            state.expect("every state").1 += to.min(ends) - from.max(begins);
        }
        let some = spent.into_iter().filter(|(_, ms)| *ms > 0);
        some.max_by_key(|(_, ms)| *ms).map(|(state, _)| state)
    };
    (0..cells).map(most).collect()
}

fn time_in(hour: &[(Shown, u64, u64)], state: Shown) -> u64 {
    let of = hour.iter().filter(|(shown, ..)| *shown == state);
    of.map(|(_, from, to)| to - from).sum()
}

/// Time in one hour, to the second.
pub(super) fn elapsed(ms: u64, width: usize) -> String {
    let seconds = ms / 1_000;
    match seconds {
        0 if ms > 0 => "<1s".into(),
        60..3600 if !seconds.is_multiple_of(60) => {
            // In a five-cell column, 59m59 follows the table's 3h57.
            let unit = if width == 5 && seconds >= 600 {
                ""
            } else {
                "s"
            };
            format!("{}m{:02}{unit}", seconds / 60, seconds % 60)
        }
        _ => state_age(ms),
    }
}

/// Time belongs to this row alone. Output can include children whose rows
/// have gone away, and its first reading can differ from the first state.
pub(super) fn details(view: &View<'_>, index: usize) -> Section {
    let agent = &view.s.agents[index];
    let end = view.s.captured_at_ms;
    let spans = hour(agent, view.shown[index], end);
    let duration = |ms| elapsed(ms, usize::MAX);
    let history = spans.first().map_or(0, |(_, from, _)| end - from);
    let mut fields = Vec::new();
    if spans.is_empty() {
        fields.push(field("history", "none yet", Role::Shade));
    } else if history < HOUR_MS {
        fields.push(field(
            "history",
            format!("{} of 1h", duration(history)),
            Role::Subtle,
        ));
    }
    for state in STATES {
        let times = spans
            .iter()
            .filter(|(s, ..)| *s == state)
            .map(|(_, from, to)| to - from);
        let (count, total, longest) = times.fold((0, 0, 0), |(n, sum, max), time| {
            (n + 1, sum + time, max.max(time))
        });
        if count == 0 {
            continue;
        }
        let mut value = duration(total);
        if let Some([_, many]) = state.pause() {
            if count > 1 {
                // The field's label says "failed" already.
                let many = many.trim_start_matches("failed ");
                value.push_str(&format!(" · {count} {many} · max {}", duration(longest)));
            }
            if view.shown[index] == state
                && let Some(&(_, from, to)) = spans.last()
            {
                value.push_str(" · open");
                if count > 1 {
                    value.push(' ');
                    value.push_str(&duration(to - from));
                }
            }
        }
        let label = match state {
            Shown::Working => "worked",
            Shown::Waiting => "waited",
            state => state.label(),
        };
        fields.push(field(label, value, state.role()));
    }
    fields.push(match agent.usage.output_last_hour {
        Some(count) => {
            let mut value = grouped_digits(&count.to_string());
            value.push_str(if count == 1 { " token" } else { " tokens" });
            if let Some(since) = agent.usage.output_counted_since_ms {
                let counted = duration(end.saturating_sub(since).min(HOUR_MS));
                value.push_str(&format!(" in {counted}"));
            }
            value.push_str(" · with any subagents");
            field("wrote", value, Role::Text)
        }
        None => field("wrote", "—", Role::Shade),
    });
    Section {
        title: "LAST HOUR",
        fields,
    }
}

/// The minutes ago that a strip of `cells` begins at, a quarter apart where
/// the labels have room, and `now` at its end.
pub(super) fn axis(cells: usize) -> String {
    let labels: &[&str] = match cells {
        40.. => &["60m", "45m", "30m", "15m"],
        20.. => &["60m", "30m"],
        8.. => &["60m"],
        _ => &[""],
    };
    let part = cells / labels.len();
    let axis: String = labels
        .iter()
        .map(|label| format!("{label:<part$}"))
        .collect();
    let end = cells.saturating_sub(3);
    axis.chars().take(end).chain("now".chars()).collect()
}

/// The time in a state. None at all beside a state not known is no zero.
fn known(ms: u64, unknown: bool) -> Option<u64> {
    (ms > 0 || !unknown).then_some(ms)
}

/// Sums over several sessions can go past an hour. Keep the minutes in 3h57.
fn duration(ms: u64) -> String {
    if ms < HOUR_MS {
        elapsed(ms, TOTAL_W)
    } else {
        age(ms)
    }
}

/// A time in WORKED or WAITED.
fn time_seg(ms: Option<u64>, role: Role, t: Theme, show: fn(u64) -> String) -> Seg {
    match ms {
        None => seg("?", t.s(Role::Shade)),
        Some(0) => seg("0", t.s(Role::Shade)),
        Some(1..=999) => seg("<1s", t.s(role)),
        Some(ms) => seg(show(ms), t.s(role)),
    }
}

/// Output tokens in WROTE, which are unknown where nothing counts them.
fn wrote_seg(wrote: Option<u64>, t: Theme) -> Seg {
    match wrote {
        None => seg("—", t.s(Role::Shade)),
        Some(0) => seg("0", t.s(Role::Shade)),
        Some(wrote) => seg(tokens(wrote), t.s(Role::Text)),
    }
}

/// A row's hour as the table shows it.
#[derive(Clone, Debug)]
pub(super) struct Hour {
    pub(super) strip: Vec<Seg>,
    pub(super) worked: Seg,
    pub(super) waited: Seg,
    /// With what its subagents wrote.
    pub(super) wrote: Seg,
}

/// The last hour of the view's rows, in strips of `cells` cells.
#[derive(Clone, Debug)]
pub(super) struct Timeline {
    /// By agent index.
    pub(super) rows: HashMap<usize, Hour>,
    /// WORKED, WAITED and WROTE of each group's sessions together, by home.
    pub(super) groups: HashMap<String, [Seg; 3]>,
    /// How many sessions match and what they did together, without their
    /// subagents. A filter may leave none.
    pub(super) total: Option<(Seg, Together)>,
    /// Elapsed work in the same sessions, only when some of it overlapped.
    pub(super) working: Option<Concurrent>,
    /// What the marks in the strips mean.
    pub(super) legend: Vec<Vec<Seg>>,
    /// Whether the last of those is about the cells without one.
    blank: bool,
}

/// What sessions did in the hour. What each wrote has its subagents' part.
#[derive(Clone, Debug, Default)]
pub(super) struct Together {
    worked: u64,
    waited: u64,
    /// Some of it is not known.
    unsure: bool,
    pub(super) wrote: Option<u64>,
    /// How long ago the first of those tokens could count.
    counted: u64,
}

impl Together {
    /// Adds the session of this index, without its subagents' time.
    pub(super) fn add(&mut self, view: &View<'_>, index: usize) {
        let (agent, end) = (&view.s.agents[index], view.s.captured_at_ms);
        self.add_hour(&hour(agent, view.shown[index], end), agent, end);
    }

    /// Adds a session that ended, until a pass last saw it.
    pub(super) fn add_ended(&mut self, session: &EndedSession, end: u64) {
        let hour: Vec<_> = ended_stretches(session, end)
            .map(|(stretch, from, to, _)| (Shown::from(stretch.activity), from, to))
            .collect();
        self.add_time(&hour);
        self.add_tokens(
            session.output_last_hour,
            session.output_counted_since_ms,
            end,
        );
    }

    fn add_hour(&mut self, hour: &[(Shown, u64, u64)], agent: &Agent, end: u64) {
        self.add_time(hour);
        let usage = &agent.usage;
        self.add_tokens(usage.output_last_hour, usage.output_counted_since_ms, end);
    }

    fn add_time(&mut self, hour: &[(Shown, u64, u64)]) {
        self.worked += time_in(hour, Shown::Working);
        self.waited += time_in(hour, Shown::Waiting);
        self.unsure |= time_in(hour, Shown::Unknown) > 0;
    }

    pub(super) fn add_tokens(&mut self, tokens: Option<u64>, since_ms: Option<u64>, end: u64) {
        if let Some(tokens) = tokens {
            self.wrote = Some(tokens.saturating_add(self.wrote.unwrap_or(0)));
            let since = since_ms.unwrap_or(end);
            self.counted = self.counted.max(end.saturating_sub(since));
        }
    }

    pub(super) fn worked(&self) -> Option<u64> {
        known(self.worked, self.unsure)
    }

    pub(super) fn waited(&self) -> Option<u64> {
        known(self.waited, self.unsure)
    }

    /// How much of the hour the tokens are counted in, if not all.
    pub(super) fn counted(&self) -> Option<String> {
        (self.wrote.is_some() && self.counted < HOUR_MS).then(|| age(self.counted))
    }

    /// WORKED, WAITED and WROTE.
    pub(super) fn segs(&self, t: Theme) -> [Seg; 3] {
        self.formatted(t, duration)
    }

    /// Keep a heading's words before spending its spare cells on seconds.
    pub(super) fn compact(&self, t: Theme) -> [Seg; 3] {
        self.formatted(t, age)
    }

    fn formatted(&self, t: Theme, show: fn(u64) -> String) -> [Seg; 3] {
        [
            time_seg(self.worked(), Role::Green, t, show),
            time_seg(self.waited(), Role::Yellow, t, show),
            wrote_seg(self.wrote, t),
        ]
    }
}

impl Timeline {
    /// The columns after the strip.
    pub(super) const TOTALS: [Col; 3] = [Col::Worked, Col::Waited, Col::Wrote];

    pub(super) fn of(view: &View<'_>, cells: usize, t: Theme) -> Self {
        // What a pass read holds for that pass, however old it is by now.
        let end = view.s.captured_at_ms;
        let (mut sessions, mut all) = (0, Together::default());
        let mut working = Intervals::default();
        let mut groups: HashMap<&str, Together> = HashMap::new();
        let mut seen = Vec::new();
        let mut rows = HashMap::new();
        for row in &view.rows {
            let Row::Agent(row) = row else { continue };
            let agent = &view.s.agents[row.index];
            let hour = hour(agent, view.shown[row.index], end);
            let work = time_in(&hour, Shown::Working);
            let wait = time_in(&hour, Shown::Waiting);
            let unknown = time_in(&hour, Shown::Unknown) > 0;
            if row.depth == 0 && !view.parents_only.contains(&row.index) {
                sessions += 1;
                // Only intervals of measured work count, just as in WORKED.
                for &(shown, from, to) in &hour {
                    if shown == Shown::Working {
                        working.add(from, to, false);
                    }
                }
                for together in [&mut all, groups.entry(&agent.home_id).or_default()] {
                    together.add_hour(&hour, agent, end);
                }
            }
            let strip = strip(&hour, end, cells);
            let marks = strip.chunk_by(|a, b| a == b).map(|part| match part[0] {
                Some(shown) => seg(mark(shown).repeat(part.len()), t.s(shown.role())),
                None => seg(" ".repeat(part.len()), Style::default()),
            });
            let hour = Hour {
                strip: marks.collect(),
                worked: time_seg(known(work, unknown), Role::Green, t, duration),
                waited: time_seg(known(wait, unknown), Role::Yellow, t, duration),
                wrote: wrote_seg(agent.usage.output_last_hour, t),
            };
            rows.insert(row.index, hour);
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
        let blank = seen.contains(&None);
        if blank {
            legend.push(vec![dim("blank: no history".into())]);
        }
        Self {
            rows,
            groups: groups
                .into_iter()
                .map(|(home, together)| (home.to_owned(), together.segs(t)))
                .collect(),
            total: (sessions > 0).then(|| {
                let sessions = plural(sessions, "session", "sessions");
                (seg(sessions, t.s(Role::Subtle)), all)
            }),
            working: (sessions > 1 && cells > 0)
                .then(|| working.measure(end, cells))
                .filter(|time| time.together > 0),
            legend,
            blank,
        }
    }

    /// Each bar lines up with its column
    /// of history, even on a table too narrow for the totals.
    pub(super) fn work_line(
        &self,
        before: usize,
        totals: bool,
        stacked: bool,
        t: Theme,
    ) -> Option<Vec<Seg>> {
        let work = self.working.as_ref()?;
        let dim = |text: &str| seg(text, t.s(Role::Dim));
        let duration = |ms| seg(elapsed(ms, 6), t.s(Role::Green));
        let peak = seg(work.peak().to_string(), t.bold(Role::Green));
        let mut line = vec![dim("work peak "), peak.clone()];
        // The name can shrink once to give the totals their columns.
        if totals {
            for mut label in [
                vec![
                    dim("1+ working "),
                    duration(work.any),
                    dim(" · 2+ at once "),
                ],
                vec![dim("1+ working "), duration(work.any), dim(" · 2+ ")],
                vec![dim("2+ working ")],
            ] {
                label.extend([duration(work.together), dim(" · peak "), peak.clone()]);
                if width_of(&label) + 2 <= before {
                    line = label;
                    break;
                }
            }
        }
        let gap = before.checked_sub(width_of(&line) + 1)?;
        line.push(dim(" "));
        line.push(dim(&" ".repeat(gap)));
        if stacked {
            line.extend(work.stacked(false, t));
        } else {
            line.extend(work.bars(1, Role::Green, t));
        }
        Some(line)
    }

    /// What the table's sessions did together, in at most `width` cells: only
    /// how long they worked and waited where more does not leave `spare` cells,
    /// and what they wrote only after all the rest.
    pub(super) fn summary(&self, width: usize, spare: usize, pauses: bool, t: Theme) -> Vec<Seg> {
        let dim = |text: &str| seg(text, t.s(Role::Dim));
        let Some((sessions, total)) = &self.total else {
            return vec![];
        };
        let forms = |[worked, waited, wrote]: [Seg; 3]| {
            let short = vec![dim("worked "), worked, dim(" · waited "), waited];
            let mut long = vec![dim("last hour · "), sessions.clone(), dim(" ")];
            long.extend(short.iter().cloned());
            let mut all = long.clone();
            all.extend([dim(" · wrote "), wrote]);
            all.extend(total.counted().map(|age| dim(&format!(" in {age}"))));
            let mut hinted = long.clone();
            if pauses {
                let hint = [dim(" · "), seg("W", t.bold(Role::Bright)), dim(" pauses")];
                all.extend(hint.clone());
                hinted.extend(hint);
            }
            [(all, spare), (hinted, spare), (long, spare), (short, 0)]
        };
        let fits = |(form, spare): &(Vec<Seg>, usize)| width_of(form) + spare <= width;
        let [full, ..] = forms(total.segs(t));
        if fits(&full) {
            return full.0;
        }
        let fits = forms(total.compact(t)).into_iter().find(fits);
        fits.map(|(form, _)| form).unwrap_or_default()
    }

    pub(super) fn beside_chart(&self, width: usize, t: Theme) -> Vec<Seg> {
        let summary = self.summary(width, 0, false, t);
        if summary.is_empty()
            && let Some((_, total)) = &self.total
        {
            let [worked, waited, _] = total.compact(t);
            let short = vec![
                seg("work ", t.s(Role::Dim)),
                worked,
                seg(" · wait ", t.s(Role::Dim)),
                waited,
            ];
            if width_of(&short) <= width {
                return short;
            }
        }
        summary
    }

    /// The legend in one line of at most `width` cells, or nothing. What a
    /// blank means is said only within `whole` cells.
    pub(super) fn legend_line(&self, width: usize, whole: usize) -> Vec<Seg> {
        let gap = seg(" ".repeat(LEGEND_GAP), Style::default());
        let marks = &self.legend[..self.legend.len() - usize::from(self.blank)];
        let forms = [(&self.legend[..], whole), (marks, width)];
        let mut lines = forms
            .map(|(items, room)| (items.join(&gap), room))
            .into_iter();
        let fits = lines.find(|(line, room)| width_of(line) <= *room);
        fits.map(|(line, _)| line).unwrap_or_default()
    }
}

/// The cells of a strip that shares `room` with the table's columns: each gets
/// every second cell after the `first` that are the table's. So a wider window
/// takes none from either, and the table loses no column to a longer strip.
fn share(room: usize, first: usize) -> usize {
    room.saturating_sub(first) / 2
}

/// The table's columns with the last hour after them, in `width` cells. The
/// totals come before all but the mark and the name, and then the rest of the
/// table's columns as in a narrower table. WROTE has its cells from the strip
/// and takes no other column's place. `borderless` cells of the width are gone
/// once the window is tall enough for a border, so only the names use them and
/// a taller window takes nothing away.
pub(super) fn plan_with_hour(
    view: &View<'_>,
    ctx: &ViewContext,
    width: usize,
    borderless: usize,
    spacing: usize,
) -> ColumnPlan {
    let whole = plan_columns(view, ctx, width.saturating_sub(borderless), spacing);
    let mark = StateMode::Mark.width();
    let gap = GAP + spacing;
    let totals = 3 * gap + 2 * TOTAL_W;
    // Give the table a head start for a name, compact context and last activity
    // before growing the strip or adding WROTE.
    let first = mark + gap + 16 + gap + 10 + gap + 4;
    let mut plan;
    if let Some(room) = width
        .checked_sub(totals + borderless)
        .filter(|room| *room >= mark + gap + SHORT_NAME + SHORT)
    {
        // The strip also has what a table with all its columns leaves over.
        let cells = share(room, first).max(SHORT);
        let cells = cells.max(room.saturating_sub(whole.end()));
        plan = plan_columns(view, ctx, room - cells, spacing);
        // The strip waits at its shortest beside WROTE until that has its
        // cells too, so it is never shorter in a wider window.
        let wrote = cells.checked_sub(gap + WROTE_W);
        let wrote = wrote.filter(|cells| *cells >= SHORT_BY_WROTE);
        plan.cols
            .push((Col::Hour, wrote.unwrap_or(cells.min(SHORT_BY_WROTE))));
        plan.cols
            .extend([Col::Worked, Col::Waited].map(|col| (col, TOTAL_W)));
        plan.cols.extend(wrote.map(|_| (Col::Wrote, WROTE_W)));
        // What no further column fits in keeps the hour at the window's edge.
        let over = width.saturating_sub(plan.end());
        let mut cols = plan.cols.iter_mut();
        if let Some((_, name)) = cols.find(|(col, _)| *col == Col::Agent) {
            *name += over;
        }
    } else {
        // Too narrow for more than a name and a strip, at the least gap.
        let room = width.saturating_sub(2 * GAP + mark);
        let cells = share(room, SHORTEST).clamp(SHORTEST, SHORT);
        plan = ColumnPlan {
            cols: vec![
                (Col::State, mark),
                (Col::Agent, room.saturating_sub(cells).max(1)),
                (Col::Hour, cells),
            ],
            state: StateMode::Mark,
            gap: GAP,
            ..whole
        };
    }
    let cells = plan.width(Col::Hour);
    plan.hour = Some(Timeline::of(view, cells, ctx.theme));
    plan
}

#[cfg(test)]
mod tests {
    use super::super::{
        LiveUsage, dashboard::draw, export, state::UiState, table::draw_table, theme::Palette,
    };
    use super::*;
    use crossterm::event::KeyCode;
    use ratatui::{buffer::Buffer, layout::Rect};
    use ttam_core::demo::{FROZEN_NOW_MS as NOW, snapshot_at};
    use ttam_core::model::Stretch;
    use ttam_core::model::{Liveness, Snapshot};

    const MIN: u64 = 60_000;

    /// The demo with one row, which did what `timeline` says: each activity
    /// and how many minutes ago it began.
    fn did(timeline: &[(Activity, u64)]) -> Snapshot {
        let mut s = snapshot_at(NOW);
        s.agents.truncate(1);
        s.agents[0].timeline = timeline
            .iter()
            .map(|&(activity, minutes)| Stretch::new(activity, NOW - minutes * MIN))
            .collect();
        s.agents[0].activity = timeline.last().unwrap().0;
        s.agents[0].usage.output_last_hour = Some(1_900);
        s.agents[0].usage.output_counted_since_ms = Some(NOW - 23 * MIN);
        s
    }

    /// The session table alone, with the timeline.
    fn drawn(s: &Snapshot, state: &mut UiState, w: u16, h: u16) -> Vec<String> {
        state.timeline = true;
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        let ctx = export::context(Palette::Dark, LiveUsage::default());
        let view = View::build(s, &state.filter, NOW + 5_000);
        draw_table(
            &mut buf,
            area,
            &view,
            state,
            &ctx,
            NOW + 5_000,
            false,
            w > 40,
        );
        export::text(&buf).lines().map(str::to_owned).collect()
    }

    // At default spacing each cell covers one minute at this width.
    const MINUTE_WIDTH: u16 = 201;

    fn row(s: &Snapshot) -> String {
        let lines = drawn(s, &mut UiState::new(), MINUTE_WIDTH, 10);
        let row = lines.iter().find(|line| line.contains("ttam-ui"));
        row.expect("the session")
            .trim_end_matches(['│', ' '])
            .to_owned()
    }

    fn last_hour(s: Snapshot) -> String {
        use KeyCode::*;
        use export::Step::Key;
        let mut page = export::Scenario::new("hour", s, 100, 24);
        page.at_ms = NOW + 5_000;
        page.steps.extend([Key(Home), Key(Enter), Key(End)]);
        let frame = export::text(&export::render(&page));
        frame.split_once("LAST HOUR").expect(&frame).1.to_owned()
    }

    #[test]
    fn details_measures_each_recorded_pause_inside_the_hour() {
        use Activity::*;
        let page = last_hour(did(&[
            (Waiting, 75),
            (Unknown, 54),
            (Waiting, 51),
            (Working, 47),
            (Suspended, 13),
            (Shell, 9),
            (Suspended, 7),
            (Waiting, 0),
        ]));
        for value in [
            "worked    34m",
            "waited    10m · 3 waits · max 6m · open 0s",
            "unknown   3m",
            "suspended 11m · 2 stops · max 7m",
            "shell     2m",
            "wrote     1900 tokens in 23m · with any subagents",
        ] {
            assert!(page.contains(value), "{value}\n{page}");
        }
        assert!(!page.contains("history"));
        let resumed = last_hour(did(&[(Waiting, 3), (Working, 0)]));
        assert!(resumed.contains("waited    3m"));
        assert!(!resumed.contains("open"));
        let paused = last_hour(did(&[(Waiting, 8), (Working, 3), (Waiting, 2)]));
        assert!(paused.contains("waited    7m · 2 waits · max 5m · open 2m"));
        let failed = last_hour(did(&[(Failed, 9), (Working, 6), (Failed, 4)]));
        assert!(failed.contains("failed    7m · 2 periods · max 4m · open 4m"));
    }

    #[test]
    fn details_distinguishes_unseen_time_and_unmeasured_output_from_zero() {
        let fresh = last_hour(did(&[(Activity::Suspended, 0)]));
        assert!(fresh.contains("history   0s of 1h"));
        assert!(fresh.contains("suspended 0s · open"));
        let mut s = did(&[(Activity::Unknown, 7), (Activity::Waiting, 0)]);
        s.agents[0].usage.output_last_hour = None;
        let page = last_hour(s.clone());
        assert!(page.contains("history   7m of 1h"), "{page}");
        assert!(page.contains("unknown   7m"));
        assert!(page.contains("waited    0s · open"));
        assert!(!page.contains("worked"));
        assert!(page.contains("wrote     —"));
        let agent = &mut s.agents[0];
        agent.timeline[1].since_ms -= 1;
        agent.usage.output_last_hour = Some(0);
        agent.usage.output_counted_since_ms = Some(NOW - 125 * MIN);
        let page = last_hour(s);
        assert!(page.contains("waited    <1s · open"));
        assert!(page.contains("wrote     0 tokens in 1h · with any subagents"));
    }

    /// What a plan shows of its columns, for a comparison with a wider one.
    fn shows(plan: &ColumnPlan) -> [usize; 6] {
        let has = |col| usize::from(plan.width(col) > 0);
        let last = has(Col::Last) + usize::from(has(Col::Last) > 0 && plan.tool);
        [
            plan.width(Col::Hour),
            has(Col::Worked) + has(Col::Waited),
            has(Col::Wrote),
            plan.width(Col::State),
            plan.width(Col::Context),
            last,
        ]
    }

    /// In a wider window the strip is no shorter and no column goes away,
    /// whatever the spacing and the rows.
    #[test]
    fn a_wider_table_with_the_hour_shows_no_less() {
        let s = snapshot_at(NOW);
        let ctx = export::context(Palette::Dark, LiveUsage::default());
        for filter in ["", "Audit renderer"] {
            let view = View::build(&s, filter, NOW);
            for spacing in 0..=2 {
                let mut before = plan_with_hour(&view, &ctx, 18, 0, spacing);
                assert!(before.width(Col::Agent) >= 6, "{before:?}");
                for width in 19..=440 {
                    let plan = plan_with_hour(&view, &ctx, width, 0, spacing);
                    assert_eq!(plan.end(), width, "{plan:?}");
                    let lost = before.cols.iter().find(|(col, _)| plan.width(*col) == 0);
                    let less = shows(&before).into_iter().zip(shows(&plan));
                    assert!(
                        lost.is_none() && less.into_iter().all(|(was, is)| was <= is),
                        "{filter:?} +{spacing} at {width}: {before:?} then {plan:?}"
                    );
                    let wrote = plan.width(Col::Wrote) > 0;
                    let both = plan.width(Col::Last) > 0 && plan.state != StateMode::Mark;
                    assert!(!wrote || both, "WROTE came first at {width}: {plan:?}");
                    before = plan;
                }
                let whole = plan_columns(&view, &ctx, 440, spacing);
                assert_eq!(before.cols.len(), whole.cols.len() + 4);
            }
        }
    }

    /// Nor in a taller one, where the table gets a border.
    #[test]
    fn a_taller_window_with_the_hour_shows_no_less() {
        let s = snapshot_at(NOW);
        let ctx = export::context(Palette::Dark, LiveUsage::default());
        let mut state = UiState::new();
        state.timeline = true;
        for spacing in 0..=2 {
            state.layout.spacing = spacing;
            let mut header = |width, height| {
                let area = Rect::new(0, 0, width, height);
                let mut buf = Buffer::empty(area);
                draw(&mut buf, area, &s, &mut state, &ctx, NOW);
                let text = export::text(&buf);
                let line = text.lines().find(|line| line.contains(" now"));
                let line = line.unwrap_or_else(|| panic!("{width}x{height}\n{text}"));
                let words = line.replace(['│', '…'], " ");
                let start = line.find("60m").expect("the strip's start");
                let strip = line.find("now").unwrap() - start;
                let words: Vec<String> = words.split_whitespace().map(str::to_owned).collect();
                (words, strip)
            };
            for width in 41..=240 {
                assert_eq!(header(width, 12), header(width, 13), "{width} +{spacing}");
            }
        }
    }

    #[test]
    fn totals_keep_seconds_without_costing_a_hint_or_an_output_count() {
        use Activity::{Waiting, Working};
        let minutes = did(&[(Working, 60), (Waiting, 1)]);
        let mut s = minutes.clone();
        s.agents[0].timeline[1].since_ms -= 1_000;
        let lines = drawn(&s, &mut UiState::new(), MINUTE_WIDTH, 10);
        assert!(
            lines[1].contains("worked 58m59s · waited 1m01s"),
            "{}",
            lines[1]
        );
        assert!(row(&s).ends_with("58m59s    1m01s    1.9k"), "{}", row(&s));
        for w in 40..110 {
            let at = |s: &Snapshot| drawn(s, &mut UiState::new(), w, 10).join("\n");
            let even = at(&minutes);
            let odd = at(&s);
            for word in [
                "worked",
                "waited",
                "last hour",
                "W pauses",
                "wrote 1.9k in 23m",
            ] {
                assert!(!even.contains(word) || odd.contains(word), "{w} {odd}");
            }
        }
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
        let strip = format!(
            "{}{}{}{}{}      24m      15m    1.9k",
            "▁".repeat(15),
            "▆".repeat(15),
            "◆".repeat(15),
            "?".repeat(6),
            "▆".repeat(9)
        );
        assert!(row(&s).ends_with(&strip), "{}", row(&s));
        let lines = drawn(&s, &mut UiState::new(), MINUTE_WIDTH, 10);
        let summary = "│ last hour · 1 session worked 24m · waited 15m · wrote 1.9k in 23m";
        assert!(lines[0].contains("W pauses"));
        assert!(lines[1].starts_with(summary), "{}", lines[1]);
        let heads = "60m            45m            30m            15m         now   WORKED   WAITED   WROTE │";
        assert!(lines[3].ends_with(heads), "{}", lines[3]);
        assert!(lines[9].starts_with("╰ ▆ working   ◆ waiting   ▁ idle   ? unknown ─"));
    }

    /// Also where the hour does not divide by the cells: each millisecond is
    /// in one of them, and the last one ends now.
    #[test]
    fn a_strip_of_any_length_shows_the_whole_hour() {
        use Shown::{Idle, Waiting};
        for cells in SHORTEST..=400 {
            for ago in [1, 14, 20 * MIN, HOUR_MS] {
                let strip = strip(&[(Waiting, NOW - ago, NOW - ago + 1)], NOW, cells);
                let shown = strip.iter().filter(|cell| cell.is_some()).count();
                assert_eq!(shown, 1, "{ago} ms ago in {cells} cells");
                assert!(ago > 14 || strip[cells - 1] == Some(Waiting), "{cells}");
                let mut intervals = Intervals::default();
                intervals.add(NOW - ago, NOW - ago + 1, false);
                let peaks = intervals.measure(NOW, cells).peaks;
                let active: Vec<usize> = strip
                    .iter()
                    .map(|cell| usize::from(cell.is_some()))
                    .collect();
                assert_eq!(peaks, active, "{ago} ms ago in {cells} cells");
            }
        }
        // Most of the last 138461 ms, by 15.
        let from = NOW - 69_238;
        let hour = [(Idle, NOW - HOUR_MS, from), (Waiting, from, NOW)];
        let strip = strip(&hour, NOW, 26);
        assert_eq!((strip[24], strip[25]), (Some(Idle), Some(Waiting)));
    }
    #[test]
    fn parallel_work_lines_up_and_keeps_its_totals_at_wider_sizes() {
        let s = snapshot_at(NOW);
        let mut state = UiState::new();
        for spacing in 0..=2 {
            state.layout.spacing = spacing;
            let mut shown = [false; 3];
            for width in 41..=160 {
                let lines = drawn(&s, &mut state, width, 16);
                let chart = &lines[2];
                let labels = ["peak 5", "2+", "1+"].map(|name| chart.contains(name));
                assert!(
                    labels[0] && shown.iter().zip(labels).all(|(&was, is)| !was || is),
                    "{width} +{spacing}: {chart}"
                );
                shown = labels;
                let bar = |c: char| super::super::SPARK.contains(&c);
                assert!(!chart.contains('─'));
                assert!(lines[4].trim_matches(['│', ' ']).chars().all(|c| c == '─'));
                let axis: Vec<_> = lines[3].chars().collect();
                let start = chart.chars().position(bar).expect("work bars");
                let end = start + chart.chars().filter(|&ch| bar(ch)).count();
                if width == 60 && spacing == 1 {
                    assert!(
                        lines[1].chars().skip(start).take(end - start).any(bar),
                        "{}",
                        lines[1]
                    );
                }
                assert_eq!(
                    axis[start..start + 3],
                    ['6', '0', 'm'],
                    "{width} +{spacing}"
                );
                assert_eq!(axis[end - 3..end], ['n', 'o', 'w'], "{width} +{spacing}");
            }
            assert_eq!(shown, [true; 3]);
        }
    }

    #[test]
    fn what_came_before_ttam_saw_a_row_stays_blank() {
        let s = did(&[(Activity::Working, 20)]);
        let strip = format!(
            "  {}{}      20m        0    1.9k",
            " ".repeat(40),
            "▆".repeat(20)
        );
        assert!(row(&s).ends_with(&strip), "{}", row(&s));
        let lines = drawn(&s, &mut UiState::new(), MINUTE_WIDTH, 10);
        assert!(lines[9].contains("▆ working   blank: no history ─"));
    }

    #[test]
    fn an_hour_in_a_state_not_known_has_no_total() {
        let s = did(&[(Activity::Unknown, 60)]);
        assert!(
            row(&s).ends_with("?????        ?        ?    1.9k"),
            "{}",
            row(&s)
        );
        let lines = drawn(&s, &mut UiState::new(), MINUTE_WIDTH, 10);
        assert!(lines[1].contains("1 session worked ? · waited ? · wrote "));
    }

    /// The table calls a subagent quiet that says nothing for 15 minutes, so
    /// its work ends with its last sign of life.
    #[test]
    fn a_silent_subagent_worked_until_its_last_sign_of_life() {
        let mut s = did(&[(Activity::Working, 50)]);
        s.agents[0].liveness = Liveness::Reported;
        s.agents[0].last_activity_ms = Some(NOW - 30 * MIN);
        let strip = format!(
            "{}{}      20m        0    1.9k",
            "▆".repeat(20),
            "…".repeat(30)
        );
        assert!(row(&s).ends_with(&strip), "{}", row(&s));
        let page = last_hour(s);
        assert!(page.contains("worked    20m"));
        assert!(page.contains("quiet     30m"));
    }

    #[test]
    fn sessions_share_an_hour_but_their_work_adds_up() {
        use Activity::{Idle, Unknown, Working};
        let mut s = snapshot_at(NOW);
        // Times before the scan. Two sessions change places at 50m.
        // Only the second spell overlaps, with three from 20m to 15m.
        let periods: &[&[(u64, Activity)]] = &[
            &[(68, Working), (50, Unknown), (20, Working), (10, Idle)],
            &[(50, Working), (40, Idle), (24, Working), (15, Idle)],
            &[(22, Working), (13, Idle)],
        ];
        let roots = s.agents.iter_mut().filter(|a| a.parent_id.is_none());
        for (agent, periods) in roots.zip(periods) {
            agent.name = "cohort".into();
            agent.activity = Idle;
            agent.timeline = periods
                .iter()
                .map(|&(minutes, activity)| Stretch::new(activity, NOW - minutes * MIN))
                .collect();
        }
        // Every matching subagent and every parent shown only for context
        // has a full hour of work which must stay out of these totals.
        for agent in &mut s.agents {
            if agent.name == "cohort" {
                continue;
            }
            if agent.parent_id.is_some() {
                agent.name = "cohort child".into();
            }
            agent.activity = Working;
            agent.timeline = vec![Stretch::new(Working, NOW - 60 * MIN)];
        }
        let mut state = UiState::new();
        state.filter = "cohort".into();
        let lines = drawn(&s, &mut state, 280, 40);
        let head = &lines[1];
        assert!(head.contains("3 sessions worked 48m"), "{head}");
        assert!(
            lines[2].contains("1+ working 34m · 2+ at once 9m · peak 3"),
            "{}",
            lines[2]
        );
        let view = View::build(&s, &state.filter, NOW);
        let theme = export::context(Palette::Dark, LiveUsage::default()).theme;
        let work = Timeline::of(&view, 60, theme).working.unwrap();
        let minutes = [
            vec![1; 20],
            vec![0; 16],
            vec![1; 2],
            vec![2; 2],
            vec![3; 5],
            vec![2; 2],
            vec![1; 3],
            vec![0; 10],
        ]
        .concat();
        assert_eq!(work.peaks, minutes);
        state.filter = "cohort child".into();
        assert!(!drawn(&s, &mut state, 280, 40)[2].contains("peak"));
    }

    #[test]
    fn two_sessions_working_in_the_same_minute_need_not_overlap() {
        use Activity::{Idle, Working};
        let mut s = snapshot_at(NOW);
        s.agents.retain(|a| a.parent_id.is_none());
        s.agents.truncate(2);
        let at = |ago: u64, activity| Stretch::new(activity, NOW - ago);
        s.agents[0].activity = Idle;
        s.agents[1].activity = Working;
        s.agents[0].timeline = vec![at(28_000, Working), at(8_000, Idle)];
        s.agents[1].timeline = vec![at(8_000, Working)];
        let header = |s: &Snapshot| drawn(s, &mut UiState::new(), 200, 15).join("\n");
        let one = header(&s);
        assert!(one.contains("worked 28s") && !one.contains("peak"), "{one}");
        s.agents[1].timeline[0].since_ms -= 1;
        let both = header(&s);
        assert!(
            both.lines()
                .any(|line| line.contains("2+ at once <1s · peak 2") && line.contains("▁▆")),
            "{both}"
        );
        s.agents[1].liveness = Liveness::Reported;
        s.agents[1].last_activity_ms = Some(NOW - 32 * MIN);
        assert!(!header(&s).contains("peak"));
    }

    /// The sum has each session once, with the subagents that its own count
    /// has, and says since when it counts while that is less than the hour.
    #[test]
    fn the_hour_says_what_each_row_wrote() {
        let mut s = snapshot_at(NOW);
        for agent in &mut s.agents {
            agent.usage.output_last_hour = None;
            agent.usage.output_counted_since_ms = None;
        }
        let wrote = |s: &Snapshot| {
            let lines = drawn(s, &mut UiState::new(), 200, 40);
            let summary = lines[1]
                .split("  ")
                .find(|s| s.contains("waited"))
                .unwrap()
                .trim_end();
            let (_, sum) = summary.split_once("waited 50m").unwrap();
            let cell = |line: &String| {
                line.trim_end_matches([' ', '│'])
                    .rsplit(' ')
                    .next()
                    .map(str::to_owned)
            };
            (
                sum.to_owned(),
                lines
                    .iter()
                    .find(|line| line.contains("ttam-ui"))
                    .and_then(cell),
            )
        };
        assert_eq!(wrote(&s), (" · wrote —".into(), Some("—".into())));
        let mut count = |id: &str, tokens, ago| {
            let agent = s.agents.iter_mut().find(|agent| agent.name == id).unwrap();
            agent.usage.output_last_hour = Some(tokens);
            agent.usage.output_counted_since_ms = Some(NOW - ago);
        };
        count("ttam-ui", 12_300, 59 * MIN);
        count("Audit renderer parity", 9_000, 5 * MIN);
        let sum = " · wrote 12k in 59m";
        assert_eq!(wrote(&s), (sum.into(), Some("12k".into())));
        // Another session is counted for the whole hour, so TTAM is open that
        // long and ttam-ui began later.
        let notes = s.agents.iter_mut().find(|agent| agent.name == "notes");
        let usage = &mut notes.unwrap().usage;
        usage.output_last_hour = Some(0);
        usage.output_counted_since_ms = Some(NOW - 60 * MIN);
        assert_eq!(wrote(&s).0, " · wrote 12k");
    }

    /// A group's line adds up its sessions, each with its subagents' part
    /// once, and with a filter those that match.
    #[test]
    fn a_group_line_adds_up_its_sessions() {
        let s = snapshot_at(NOW);
        let end = |filter: &str, what: &str| {
            let mut state = UiState::new();
            state.filter = filter.into();
            let lines = drawn(&s, &mut state, 200, 40);
            let line = lines[1..].iter().find(|line| line.contains(what)).unwrap();
            let line = line.trim_end_matches([' ', '│']);
            let cells: Vec<&str> = line.split_whitespace().collect();
            cells[cells.len() - 3..].join(" ")
        };
        assert_eq!(end("", "▍CLAUDE"), "1h10 50m 19k");
        assert_eq!(end("", "-work"), "43m ? 8.7k");
        assert_eq!(end("ttam-ui", "▍CLAUDE"), "46m 10m 16k");
        assert_eq!(end("ttam-ui", "ttam-ui"), "46m 10m 16k");
        // Its subagent matches and it does not, so nothing is added up.
        assert_eq!(end("Audit renderer", "▍CLAUDE"), "2d17h ● 0m");
    }

    #[test]
    fn a_timeline_without_rows_adds_up_nothing() {
        for s in [Snapshot::empty(), did(&[(Activity::Idle, 5)])] {
            let mut state = UiState::new();
            state.filter = "zz".into();
            let lines = drawn(&s, &mut state, 140, 10);
            assert!(!lines[0].contains("last hour"), "{}", lines[0]);
            assert!(lines[9].starts_with("╰──"), "{}", lines[9]);
        }
    }

    /// The timeline is the same table: a filter, the selection and the scroll
    /// note stay, and the summary counts the rows shown.
    #[test]
    fn the_timeline_keeps_the_filter_and_the_selection() {
        let s = snapshot_at(NOW);
        let mut state = UiState::new();
        state.filter = "ttam-ui".into();
        state.selected_id = Some(s.agents[0].id.clone());
        let lines = drawn(&s, &mut state, 160, 12);
        assert!(lines[0].contains("filter \"ttam-ui\" · "), "{}", lines[0]);
        assert!(lines[0].contains(" · Esc clears"));
        assert!(lines[1].contains("last hour · 1 session worked "));
        assert!(
            lines
                .iter()
                .any(|line| line.contains("› ") || line.starts_with("│›"))
        );
        // The parent of a subagent that matches is no match.
        state.filter = "Map endpoints".into();
        let lines = drawn(&s, &mut state, 160, 12);
        assert!(lines[0].contains("1 of 17 + 1 parent"), "{}", lines[0]);
        assert!(!lines[0].contains("last hour"), "{}", lines[0]);
        assert!(lines.iter().any(|line| line.contains("▆")), "{lines:?}");
        let mut state = UiState::new();
        let short = drawn(&s, &mut state, 100, 10);
        assert!(
            short[9].contains(" of ") && short[9].ends_with("↓ ─╯"),
            "{}",
            short[9]
        );
        assert!(!short[9].contains("working"), "no room for the legend");
    }
}
