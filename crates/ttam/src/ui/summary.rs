//! The top bar.

use super::{
    APP_TITLE, ViewContext, is_stale,
    state::UiState,
    text::{
        Align, Seg, age, bytes, clean, clock, cpu_text, cut_middle, line_of, put, seg, state_age,
        total_cpu, truncate, tw, width_of,
    },
    theme::{Role, Theme},
    view::{Shown, View},
    waiting,
};
use ratatui::{buffer::Buffer, layout::Rect, style::Style};
use ttam_core::{model::Snapshot, watch::Stall};

/// What the top bar gives up until it fits, in this order. Agents, working,
/// waiting and the collection status always stay.
#[derive(Clone, Copy)]
enum Cut {
    Brand,
    Host,
    Load,
    /// The gaps, from 3 columns to 2, where the layout adds no spacing.
    Gap,
    // The counts that are rarely above zero go before CPU and memory.
    Unknown,
    Quiet,
    Mem,
    Shell,
    Idle,
    Cpu,
    Subagents,
    Suspended,
    Failed,
    /// The clock's seconds.
    Seconds,
    /// The counts' labels, for their short ones, from the right.
    Labels,
    /// The clock: the dot alone says that the snapshot is fresh.
    Clock,
    /// The gaps, to 1 column.
    Tight,
    /// The ◆ at the start.
    Mark,
    /// What a stalled read says besides its time and subject.
    Stall,
    /// `work` and `wait`, for their glyphs (`⠹5 ◆2`). `CUTS` counts up to
    /// this step, so it stays the last.
    Glyphs,
}

/// All of `Cut`.
const CUTS: usize = Cut::Glyphs as usize + 1;

/// How much of the bar is drawn.
#[derive(Clone, Copy)]
struct Fit {
    /// So many of `Cut` are gone.
    cuts: usize,
    /// So many of the counts, from the right, have their short label.
    shortened: usize,
    /// Blank columns at each end.
    inset: usize,
}

impl Fit {
    fn gone(self, cut: Cut) -> bool {
        (cut as usize) < self.cuts
    }
}

/// What becomes of a pair when space runs out.
#[derive(Clone, Copy)]
enum Narrow {
    Stays,
    Goes(Cut),
    /// It stays, in the end with this state's glyph for its label.
    Glyph(Shown),
}

/// One `label value` pair of the bar.
struct Stat {
    label: &'static str,
    /// The label when space runs out; empty leaves the bare value.
    short: &'static str,
    value: String,
    style: Style,
    narrow: Narrow,
}

impl Stat {
    fn segs(&self, label: &str, t: Theme) -> Vec<Seg> {
        let mut segs = Vec::new();
        if !label.is_empty() {
            segs.push(seg(format!("{label} "), t.s(Role::Dim)));
        }
        segs.push(seg(self.value.clone(), self.style));
        segs
    }
}

/// What the bar says of the collection.
enum Status<'a> {
    Stalled(&'a Stall),
    Collecting,
    /// The snapshot's age.
    Stale(u64),
    Fresh,
}

impl<'a> Status<'a> {
    fn of(s: &Snapshot, ctx: &'a ViewContext, at_ms: u64) -> Self {
        if let Some(stall) = &ctx.waiting {
            Self::Stalled(stall)
        } else if s.generation == 0 {
            Self::Collecting
        } else if is_stale(s, at_ms, ctx.interval) {
            Self::Stale(at_ms.saturating_sub(s.captured_at_ms))
        } else {
            Self::Fresh
        }
    }
}

/// Inset of the summary and footer bars on both sides: two columns when
/// cards are drawn, one otherwise.
pub(super) fn bar_margin(width: usize, compact: bool) -> usize {
    if !compact && width >= 60 { 2 } else { 1 }
}

/// The top bar: `◆   agents 10   working 5   …   │   cpu 34.0%   mem 2.1G
/// load …` on the left, host and clock on the right, with generous gaps that
/// narrow before anything is dropped. `spacing` widens every gap, and with
/// it the gaps stay that wide until the last-resort tight one.
pub(super) fn draw_summary(
    buf: &mut Buffer,
    rect: Rect,
    view: &View<'_>,
    ctx: &ViewContext,
    state: &UiState,
    compact: bool,
) {
    let width = rect.width as usize;
    let layout = (compact, usize::from(state.layout.spacing));
    let (mut l, mut r, gap) = summary(view, ctx, view.at_ms, layout, width);
    if width_of(&l) + gap + width_of(&r) > width
        && let Some((inset, counts)) = l.split_first_mut()
    {
        // Lay out the warning before the margins. An extra row can
        // widen both margins and must not hide a name that already fit.
        let left = width_of(counts) + if counts.is_empty() { 0 } else { gap };
        let spare = width.saturating_sub(left);
        if let Some(status) = short_status(view, ctx, spare, state.on_dashboard()) {
            let padding =
                (2 * bar_margin(width, compact)).min(spare.saturating_sub(tw(&status.text)));
            inset.text = " ".repeat(padding / 2);
            r = vec![
                status,
                seg(" ".repeat(padding.div_ceil(2)), Style::default()),
            ];
        }
    }
    let rw = width_of(&r).min(width);
    let lw = width.saturating_sub(rw + 1);
    put(buf, rect.x, rect.y, lw, l, Align::Left);
    put(
        buf,
        rect.x + (width - rw) as u16,
        rect.y,
        rw,
        r,
        Align::Right,
    );
}

/// A warning even without the full clock or colour. The mark alone is
/// the last resort for a one-cell window or unusually large counts.
pub(super) fn short_status(
    view: &View<'_>,
    ctx: &ViewContext,
    room: usize,
    show_key: bool,
) -> Option<Seg> {
    let (text, role) = match Status::of(view.s, ctx, view.at_ms) {
        Status::Stalled(stall) => (short_wait(stall, view.at_ms, room, show_key), Role::Yellow),
        Status::Stale(ms) => {
            let whole = format!("stale {}", age(ms));
            let text = if tw(&whole) <= room {
                whole
            } else if room >= 5 {
                "stale".into()
            } else {
                "!".into()
            };
            (text, Role::Red)
        }
        Status::Collecting | Status::Fresh => return None,
    };
    Some(seg(text, ctx.theme.bold(role)))
}

/// Keep the elapsed time and point to the full subject when the
/// dashboard accepts C and the name itself would be cut.
fn short_wait(stall: &Stall, at_ms: u64, room: usize, show_key: bool) -> String {
    let elapsed = at_ms.saturating_sub(stall.since_ms);
    let time = format!("◌ {}s", elapsed / 1000);
    let subject = clean(&stall.subject);
    if tw(&time) + 1 + tw(&subject) <= room {
        return format!("{time} {subject}");
    }
    let key = if show_key { " · C" } else { "" };
    let name = room.saturating_sub(tw(&time) + 1 + tw(key));
    if name >= 8 {
        return format!("{time} {}{key}", cut_middle(&subject, name));
    }
    if tw(&time) + tw(key) <= room {
        return format!("{time}{key}");
    }
    let key = if show_key && room >= 3 { " C" } else { "" };
    let small = format!("◌{}{key}", state_age(elapsed));
    if tw(&small) <= room {
        small
    } else {
        format!("◌{key}")
    }
}

/// The top bar's left and right parts and the gap between its items. The
/// terminal can shorten a collection warning further at the smallest size.
pub(super) fn summary(
    view: &View<'_>,
    ctx: &ViewContext,
    at_ms: u64,
    (compact, spacing): (bool, usize),
    width: usize,
) -> (Vec<Seg>, Vec<Seg>, usize) {
    let bar = Bar::of(view, ctx, at_ms, spacing);
    let warns = matches!(bar.status, Status::Stalled(_) | Status::Stale(_));
    let mut fit = Fit {
        cuts: 0,
        shortened: 0,
        inset: bar_margin(width, compact),
    };
    loop {
        let (l, r, gap) = bar.parts(fit);
        let needed = width_of(&l) + gap + width_of(&r);
        if needed <= width {
            return (l, r, gap);
        }
        // Keep the compact bar's warning and labels when cards appear.
        if warns && fit.inset == 2 && needed <= width + 2 {
            return bar.parts(Fit { inset: 1, ..fit });
        }
        if fit.cuts == Cut::Labels as usize && fit.shortened < bar.counts.len() {
            fit.shortened += 1;
        } else if fit.cuts < CUTS {
            fit.cuts += 1;
        } else {
            return (l, r, gap);
        }
    }
}

/// All that the bar can say.
struct Bar<'a> {
    counts: Vec<Stat>,
    resources: Vec<Stat>,
    host: String,
    status: Status<'a>,
    /// All that a stalled read says. Made once, as it can be long and `parts`
    /// is asked for at every step.
    stalled: String,
    ctx: &'a ViewContext,
    at_ms: u64,
    spacing: usize,
}

impl<'a> Bar<'a> {
    fn of(view: &View<'_>, ctx: &'a ViewContext, at_ms: u64, spacing: usize) -> Self {
        let s = view.s;
        let status = Status::of(s, ctx, at_ms);
        Self {
            counts: if s.generation == 0 {
                Vec::new()
            } else {
                counts(view, ctx.theme)
            },
            resources: resources(s, ctx.theme),
            host: truncate(&line_of(&s.host), 30),
            stalled: match status {
                Status::Stalled(stall) => format!("◌ {}", waiting(stall, at_ms)),
                _ => String::new(),
            },
            status,
            ctx,
            at_ms,
            spacing,
        }
    }

    fn parts(&self, fit: Fit) -> (Vec<Seg>, Vec<Seg>, usize) {
        let gap = if fit.gone(Cut::Tight) {
            1
        } else if fit.gone(Cut::Gap) && self.spacing == 0 {
            2
        } else {
            3 + self.spacing
        };
        (self.left(fit, gap), self.right(fit, gap), gap)
    }

    fn left(&self, fit: Fit, gap: usize) -> Vec<Seg> {
        let t = self.ctx.theme;
        let mark = !fit.gone(Cut::Mark);
        let mut l = vec![blank(fit.inset)];
        if mark {
            l.push(seg("◆", t.s(Role::Accent)));
        }
        if !fit.gone(Cut::Brand) {
            l.push(blank(1));
            l.push(seg(APP_TITLE, t.bold(Role::Bright)));
        }
        let stays = |stat: &&Stat| !matches!(stat.narrow, Narrow::Goes(cut) if fit.gone(cut));
        let counts: Vec<&Stat> = self.counts.iter().filter(stays).collect();
        let first_short = counts.len().saturating_sub(fit.shortened);
        for (index, stat) in counts.iter().enumerate() {
            // Without the ◆ the first count follows the margin directly.
            if mark || index > 0 {
                l.push(blank(gap));
            }
            match stat.narrow {
                Narrow::Glyph(shown) if fit.gone(Cut::Glyphs) => {
                    l.push(seg(format!("{}{}", shown.glyph(), stat.value), stat.style));
                }
                _ if index >= first_short => l.extend(stat.segs(stat.short, t)),
                _ => l.extend(stat.segs(stat.label, t)),
            }
        }
        for (index, stat) in self.resources.iter().filter(stays).enumerate() {
            if index == 0 && !counts.is_empty() {
                l.push(blank(gap));
                l.push(seg("│", t.s(Role::Track)));
            }
            l.push(blank(gap));
            l.extend(stat.segs(stat.label, t));
        }
        l
    }

    fn right(&self, fit: Fit, gap: usize) -> Vec<Seg> {
        let t = self.ctx.theme;
        let mut r = Vec::new();
        if !self.host.is_empty() && !fit.gone(Cut::Host) {
            r.push(seg(self.host.clone(), t.s(Role::Dim)));
            r.push(blank(gap));
        }
        match self.status {
            Status::Stalled(stall) => {
                let text = if fit.gone(Cut::Stall) {
                    short_wait(stall, self.at_ms, usize::MAX, false)
                } else {
                    self.stalled.clone()
                };
                r.push(seg(text, t.bold(Role::Yellow)));
            }
            Status::Collecting => r.push(seg("◌ collecting…", t.s(Role::Dim))),
            // Only the live clock can shrink to a dot. Keep stale legible in mono.
            Status::Stale(ms) => {
                r.push(seg(format!("● stale {}", age(ms)), t.bold(Role::Red)));
            }
            Status::Fresh => {
                r.push(seg("●", t.s(Role::Green)));
                if !fit.gone(Cut::Clock) {
                    let time = clock(self.at_ms, self.ctx.utc_offset_s);
                    let end = if fit.gone(Cut::Seconds) {
                        5
                    } else {
                        time.len()
                    };
                    r.push(seg(format!(" {}", &time[..end]), t.bold(Role::Bright)));
                }
            }
        }
        r.push(blank(fit.inset));
        r
    }
}

fn blank(width: usize) -> Seg {
    seg(" ".repeat(width), Style::default())
}

/// The counts, with those that are usually zero only when they are not.
fn counts(view: &View<'_>, t: Theme) -> Vec<Stat> {
    let c = view.counts();
    let stat = |label, short, count: usize, style, narrow| {
        Some(Stat {
            label,
            short,
            value: count.to_string(),
            style,
            narrow,
        })
    };
    let rare = |label, short, count, style, cut| match count {
        0 => None,
        _ => stat(label, short, count, style, Narrow::Goes(cut)),
    };
    let working_glyph = Narrow::Glyph(Shown::Working);
    let waiting_glyph = Narrow::Glyph(Shown::Waiting);
    let working = match c.working {
        0 => t.s(Role::Bright),
        _ => t.bold(Role::Green),
    };
    let waiting = match c.waiting {
        0 => None,
        n => stat("waiting", "wait", n, t.bold(Role::Yellow), waiting_glyph),
    };
    let plain = t.s(Role::Bright);
    [
        stat("agents", "", c.agents, t.bold(Role::Bright), Narrow::Stays),
        stat("working", "work", c.working, working, working_glyph),
        waiting,
        rare("shell", "sh", c.shell, t.s(Role::Accent), Cut::Shell),
        rare("failed", "fail", c.failed, t.bold(Role::Red), Cut::Failed),
        stat("idle", "idle", c.idle, plain, Narrow::Goes(Cut::Idle)),
        rare(
            "suspended",
            "susp",
            c.suspended,
            t.s(Role::Purple),
            Cut::Suspended,
        ),
        rare("quiet", "quiet", c.quiet, t.s(Role::Orange), Cut::Quiet),
        rare("unknown", "unk", c.unknown, t.s(Role::Subtle), Cut::Unknown),
        stat(
            "subagents",
            "sub",
            c.subagents,
            plain,
            Narrow::Goes(Cut::Subagents),
        ),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// What all processes use, and the machine's load.
fn resources(s: &Snapshot, t: Theme) -> Vec<Stat> {
    let stat = |label, value, role, cut| Stat {
        label,
        short: label,
        value,
        style: t.s(role),
        narrow: Narrow::Goes(cut),
    };
    let mut all = Vec::new();
    if !s.resources.is_empty() {
        let cpu = total_cpu(s.resources.iter().map(|r| r.cpu_percent));
        let mem = s
            .resources
            .iter()
            .map(|r| r.rss_bytes)
            .fold(0, u64::saturating_add);
        let known = if cpu.is_some() {
            Role::Text
        } else {
            Role::Shade
        };
        all.push(stat("cpu", cpu_text(cpu), known, Cut::Cpu));
        all.push(stat("mem", bytes(mem), Role::Text, Cut::Mem));
    }
    if let Some([one, five, fifteen]) = s.load_average {
        let load = format!("{one:.2} {five:.2} {fifteen:.2}");
        all.push(stat("load", load, Role::Text, Cut::Load));
    }
    all
}
