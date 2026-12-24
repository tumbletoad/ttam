//! The top bar.

use super::{
    APP_TITLE, ViewContext, is_stale,
    state::UiState,
    text::{
        Align, Seg, age, bytes, clean, clock, cpu_text, cut_middle, line_of, put, seg, state_age,
        total_cpu, truncate, tw, width_of,
    },
    theme::Role,
    view::{Shown, View},
    waiting,
};
use ratatui::{buffer::Buffer, layout::Rect, style::Style};

/// One `label value` pair in the summary bar.
struct Stat {
    key: &'static str,
    label: &'static str,
    /// The label when space runs out; empty leaves the bare value.
    short: &'static str,
    /// The state glyph that replaces `short` in the last resort, attached to
    /// the value (`⠹5`); empty leaves the bare value.
    glyph: &'static str,
    value: String,
    style: Style,
}

/// What the summary bar gives up, in order, until it fits. Agents, working,
/// waiting and collection status always stay. `gap` narrows the spacing between
/// groups from 3 to 2 when the layout adds no spacing, and `tight` to 1, `clock` shortens it to HH:MM, `short`
/// abbreviates the count labels from the right, and `dot` keeps only the
/// status dot for a fresh snapshot. Rarely nonzero counts go before CPU and memory.
/// Before replacing `work` and `wait` with glyphs (`⠹5 ◆2`), lose the ◆
/// mark and shorten a stalled read to its time and subject.
const SUMMARY_DROPS: [&str; 20] = [
    "brand",
    "host",
    "load",
    "gap",
    "unknown",
    "quiet",
    "mem",
    "shell",
    "idle",
    "cpu",
    "subagents",
    "suspended",
    "failed",
    "clock",
    "short",
    "dot",
    "tight",
    "mark",
    "brief",
    "glyphs",
];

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
    if let Some(stall) = &ctx.waiting {
        let text = short_wait(stall, view.at_ms, room, show_key);
        return Some(seg(text, ctx.theme.bold(Role::Yellow)));
    }
    if !is_stale(view.s, view.at_ms, ctx.interval) {
        return None;
    }
    let elapsed = view.at_ms.saturating_sub(view.s.captured_at_ms);
    let status = format!("stale {}", age(elapsed));
    let text = if tw(&status) <= room {
        &status
    } else if room >= 5 {
        "stale"
    } else {
        "!"
    };
    Some(seg(text, ctx.theme.bold(Role::Red)))
}

/// Keep the elapsed time and point to the full subject when the
/// dashboard accepts C and the name itself would be cut.
fn short_wait(stall: &ttam_core::watch::Stall, at_ms: u64, room: usize, show_key: bool) -> String {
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
    let t = ctx.theme;
    let s = view.s;
    let c = view.counts();
    let collecting = s.generation == 0;
    let margin = bar_margin(width, compact);
    let stat = |key, label, short, value: String, style| Stat {
        key,
        label,
        short,
        glyph: match key {
            "working" => Shown::Working.glyph(),
            "waiting" => Shown::Waiting.glyph(),
            _ => "",
        },
        value,
        style,
    };
    let mut counts: Vec<Stat> = Vec::new();
    if !collecting {
        counts.push(stat(
            "agents",
            "agents",
            "",
            c.agents.to_string(),
            t.bold(Role::Bright),
        ));
        counts.push(stat(
            "working",
            "working",
            "work",
            c.working.to_string(),
            if c.working > 0 {
                t.bold(Role::Green)
            } else {
                t.s(Role::Bright)
            },
        ));
        if c.waiting > 0 {
            counts.push(stat(
                "waiting",
                "waiting",
                "wait",
                c.waiting.to_string(),
                t.bold(Role::Yellow),
            ));
        }
        if c.shell > 0 {
            counts.push(stat(
                "shell",
                "shell",
                "sh",
                c.shell.to_string(),
                t.s(Role::Accent),
            ));
        }
        if c.failed > 0 {
            counts.push(stat(
                "failed",
                "failed",
                "fail",
                c.failed.to_string(),
                t.bold(Role::Red),
            ));
        }
        counts.push(stat(
            "idle",
            "idle",
            "idle",
            c.idle.to_string(),
            t.s(Role::Bright),
        ));
        if c.suspended > 0 {
            counts.push(stat(
                "suspended",
                "suspended",
                "susp",
                c.suspended.to_string(),
                t.s(Role::Purple),
            ));
        }
        if c.quiet > 0 {
            counts.push(stat(
                "quiet",
                "quiet",
                "quiet",
                c.quiet.to_string(),
                t.s(Role::Orange),
            ));
        }
        if c.unknown > 0 {
            counts.push(stat(
                "unknown",
                "unknown",
                "unk",
                c.unknown.to_string(),
                t.s(Role::Subtle),
            ));
        }
        counts.push(stat(
            "subagents",
            "subagents",
            "sub",
            c.subagents.to_string(),
            t.s(Role::Bright),
        ));
    }
    let mut resources: Vec<Stat> = Vec::new();
    if !s.resources.is_empty() {
        let cpu = total_cpu(s.resources.iter().map(|r| r.cpu_percent));
        let mem = s
            .resources
            .iter()
            .map(|r| r.rss_bytes)
            .fold(0, u64::saturating_add);
        resources.push(stat(
            "cpu",
            "cpu",
            "cpu",
            cpu_text(cpu),
            t.s(if cpu.is_some() {
                Role::Text
            } else {
                Role::Shade
            }),
        ));
        resources.push(stat("mem", "mem", "mem", bytes(mem), t.s(Role::Text)));
    }
    if let Some(load) = s.load_average {
        resources.push(stat(
            "load",
            "load",
            "load",
            format!("{:.2} {:.2} {:.2}", load[0], load[1], load[2]),
            t.s(Role::Text),
        ));
    }
    let host = truncate(&line_of(&s.host), 30);
    let stale = is_stale(s, at_ms, ctx.interval);
    let stalled = ctx
        .waiting
        .as_ref()
        .map(|stall| seg(format!("◌ {}", waiting(stall, at_ms)), t.bold(Role::Yellow)));
    // Only the live clock can shrink to a dot. Keep stale legible in mono.
    let status = |mode: u8| -> Vec<Seg> {
        if let Some(stall) = &stalled {
            vec![stall.clone()]
        } else if collecting {
            vec![seg("◌ collecting…", t.s(Role::Dim))]
        } else if stale {
            let text = format!("● stale {}", age(at_ms.saturating_sub(s.captured_at_ms)));
            vec![seg(text, t.bold(Role::Red))]
        } else {
            let mut segs = vec![seg("●", t.s(Role::Green))];
            let time = clock(at_ms, ctx.utc_offset_s);
            match mode {
                0 => segs.push(seg(format!(" {time}"), t.bold(Role::Bright))),
                1 => segs.push(seg(format!(" {}", &time[..5]), t.bold(Role::Bright))),
                _ => {}
            }
            segs
        }
    };
    let render = |level: usize, shortened: usize, inset: usize| {
        let dropped = |key: &str| SUMMARY_DROPS[..level].contains(&key);
        // Extra spacing keeps the wide gap until the tight one.
        let gap = if dropped("tight") {
            1
        } else if dropped("gap") && spacing == 0 {
            2
        } else {
            3 + spacing
        };
        let space = || seg(" ".repeat(gap), Style::default());
        let glyphs = dropped("glyphs");
        let pair = |stat: &Stat, label: &str| {
            if glyphs && !stat.glyph.is_empty() {
                return vec![seg(format!("{}{}", stat.glyph, stat.value), stat.style)];
            }
            let mut segs = Vec::new();
            if !label.is_empty() {
                segs.push(seg(format!("{label} "), t.s(Role::Dim)));
            }
            segs.push(seg(stat.value.clone(), stat.style));
            segs
        };
        let mark = !dropped("mark");
        let mut l = vec![seg(" ".repeat(inset), Style::default())];
        if mark {
            l.push(seg("◆", t.s(Role::Accent)));
        }
        if !dropped("brand") {
            l.push(seg(" ", Style::default()));
            l.push(seg(APP_TITLE, t.bold(Role::Bright)));
        }
        let shown: Vec<&Stat> = counts.iter().filter(|st| !dropped(st.key)).collect();
        let first_short = shown.len().saturating_sub(shortened);
        for (index, st) in shown.iter().enumerate() {
            // Without the ◆ the first count follows the margin directly.
            if mark || index > 0 {
                l.push(space());
            }
            l.extend(pair(
                st,
                if index >= first_short {
                    st.short
                } else {
                    st.label
                },
            ));
        }
        let extra: Vec<&Stat> = resources.iter().filter(|st| !dropped(st.key)).collect();
        if !extra.is_empty() {
            if !shown.is_empty() {
                l.push(space());
                l.push(seg("│", t.s(Role::Track)));
            }
            for st in extra {
                l.push(space());
                l.extend(pair(st, st.label));
            }
        }
        let mut r = Vec::new();
        if !host.is_empty() && !dropped("host") {
            r.push(seg(host.clone(), t.s(Role::Dim)));
            r.push(space());
        }
        let mode = if dropped("dot") {
            2
        } else if dropped("clock") {
            1
        } else {
            0
        };
        if dropped("brief")
            && let Some(stall) = &ctx.waiting
        {
            let text = short_wait(stall, at_ms, usize::MAX, false);
            r.push(seg(text, t.bold(Role::Yellow)));
        } else {
            r.extend(status(mode));
        }
        r.push(seg(" ".repeat(inset), Style::default()));
        (l, r, gap)
    };
    let mut level = 0;
    let mut shortened = 0;
    loop {
        let (l, r, gap) = render(level, shortened, margin);
        let needed = width_of(&l) + gap + width_of(&r);
        if needed <= width {
            return (l, r, gap);
        }
        // Keep the compact bar's warning and labels when cards appear.
        if (stalled.is_some() || stale) && margin == 2 && needed <= width + 2 {
            return render(level, shortened, 1);
        }
        match SUMMARY_DROPS.get(level) {
            Some(&"short") if shortened < counts.len() => shortened += 1,
            Some(_) => level += 1,
            None => return (l, r, gap),
        }
    }
}
