//! PLAN as blocks: one per account, stacked in columns. A block's head
//! names the account and says its state; a line per limit has the same
//! slots in every block, so the meters stand under each other.

use super::{
    dashboard::{card_block, card_inner, card_title},
    plan::{
        self, Account, ResetsCell, State, WindowState, account_name, accounts, credits_cell,
        extra_cell, fold, limit_label, limit_text, own_limit, own_periods, passed, period_name,
        reached_reason, read_age, runs_out, scopes, settled, tier_label, unusable_text,
        waits_until, window_for, window_lag, window_state, windows_of,
    },
    table::{empty_track, meter, severity},
    text::{Align, Seg, age, clean, put, seg, truncate, tw, width_of, wrap},
    theme::{Palette, Role, Theme},
};
use ratatui::{buffer::Buffer, layout::Rect, style::Style, text::Line, widgets::Widget};
use std::cmp::Reverse;
use ttam_core::model::{AccountUsage, HomeInfo, Provider, UsageWindow};

/// The cells of a limit line beside its label: mark 2, then 1, meter 10,
/// 1, share 4, 1 and reset 5.
pub(super) const LINE: usize = 24;
const METER: usize = 10;
/// ` │ ` between two columns.
pub(super) const GAP: usize = 3;
/// The narrowest label slot, where a pane is narrower than one block.
const SLOT_MIN: usize = 8;
/// The label slot of a block at its narrowest, which gives a head room for
/// a name, a plan and a state in compact words.
const SLOT: usize = 20;
/// The most cells a forecast takes: `out in 2d18h`.
const OUT: usize = 12;
/// The cells a state's age is fitted as, so a ticking age moves nothing.
const AGE: usize = 5;
/// The narrowest a name is cut to.
const NAME_MIN: usize = 8;
/// The most rows a reason wraps over.
const REASON_ROWS: usize = 3;

/// A limit line before its label is fitted.
pub(super) struct Limit {
    /// `✗ `, `○ ` or blank, in two cells.
    pub(super) mark: Seg,
    pub(super) label: String,
    /// The time until the limit runs out at its rate so far, where that is
    /// well before its reset.
    pub(super) out: Option<String>,
    /// Ten cells, four and five.
    meter: Vec<Seg>,
    share: Seg,
    reset: Seg,
}

impl Limit {
    fn of(
        entry: &AccountUsage,
        label: String,
        window: Option<&UsageWindow>,
        at_ms: u64,
        t: Theme,
    ) -> Self {
        let reached = window.is_some_and(|w| reached_reason(w, at_ms).is_some());
        let dashed = || seg("╌".repeat(METER), t.s(Role::Track));
        let (meter, share, reset, marked) = match window_state(window, at_ms) {
            WindowState::Used(pct, reset_in) => {
                let style = if reached {
                    t.bold(Role::Text)
                } else {
                    t.s(Role::Text)
                };
                (
                    tick(
                        meter(pct / 100.0, METER, t),
                        window.and_then(passed).filter(|_| !reached),
                        t,
                    ),
                    seg(format!("{:>4}", plan::usage_share(pct)), style),
                    seg(
                        format!("{:<5}", reset_in.map(age).unwrap_or_default()),
                        t.s(Role::Dim),
                    ),
                    true,
                )
            }
            WindowState::Reset => (
                vec![seg(empty_track(t).repeat(METER), t.s(Role::Track))],
                seg("   –", t.s(Role::Shade)),
                seg("reset", t.s(Role::Shade)),
                false,
            ),
            WindowState::Missing => (
                vec![dashed()],
                seg("   —", t.s(Role::Shade)),
                seg("     ", Style::default()),
                false,
            ),
            WindowState::Invalid => (
                vec![dashed()],
                seg("   ?", t.s(Role::Dim)),
                seg("     ", Style::default()),
                true,
            ),
        };
        let mark = match window.filter(|_| marked) {
            Some(_) if reached => seg("✗ ", t.bold(Role::Red)),
            Some(w) if window_lag(entry, w).is_some() => seg("○ ", t.s(Role::Dim)),
            _ => seg("  ", Style::default()),
        };
        Self {
            mark,
            label,
            out: window
                .and_then(|w| runs_out(entry, w, at_ms))
                .map(|out| age(out.at - at_ms)),
            meter,
            share,
            reset,
        }
    }

    /// The meter, the share and the reset, with a cell before each.
    pub(super) fn figure(&self) -> Vec<Seg> {
        let gap = || seg(" ", Style::default());
        let mut figure = vec![gap()];
        figure.extend_from_slice(&self.meter);
        figure.extend([gap(), self.share.clone(), gap(), self.reset.clone()]);
        figure
    }
}

/// One account's block before it is fitted to a width.
pub(super) struct Block {
    pub(super) provider: Provider,
    /// The account's homes' names, in listed order.
    pub(super) names: Vec<String>,
    pub(super) plan: Option<String>,
    /// `◌`: a query runs for one of its homes.
    pub(super) asking: bool,
    /// The state in full and compact words.
    pub(super) state: [Vec<Seg>; 2],
    /// The cells of the age the state ends with.
    age_w: Option<usize>,
    pub(super) limits: Vec<Limit>,
    /// The account's own reached limit, in words.
    pub(super) own: Option<String>,
    /// Each extra: the resets, extra usage and credits.
    pub(super) extras: Vec<Vec<Seg>>,
    /// Why the state is as it is, where the state alone leaves it open.
    pub(super) reason: Option<String>,
}

impl Block {
    pub(super) fn of(account: &Account<'_>, at_ms: u64, t: Theme) -> Self {
        let entry = account.entry();
        let state = account.state();
        let read_ms = entry.observed_at_ms.map(|at| at_ms.saturating_sub(at));
        let mut limits = Vec::new();
        if entry.observed_at_ms.is_some() {
            for period in own_periods(entry) {
                let window = window_for(entry, None, &period);
                let label = window.map_or_else(|| period_name(&period), |w| limit_label(entry, w));
                limits.push((period, Limit::of(entry, label, window, at_ms, t)));
            }
            for scope in scopes(entry) {
                for window in windows_of(entry, Some(&scope)) {
                    let label = limit_label(entry, window);
                    limits.push((
                        window.period(),
                        Limit::of(entry, label, Some(window), at_ms, t),
                    ));
                }
            }
            // Stable: within a period the account-wide limit, then the scopes in their order.
            limits.sort_by(|a, b| a.0.cmp(&b.0));
        }
        let limits = limits.into_iter().map(|(_, limit)| limit).collect();
        let item = |label: &str, value: Vec<Seg>| {
            let mut segs = vec![seg(format!("{label} "), t.s(Role::Dim))];
            segs.extend(value);
            segs
        };
        let mut extras = Vec::new();
        if let Some(cell) = ResetsCell::of(entry, at_ms) {
            extras.push(item("resets", cell.segs(t)));
        }
        if let Some(text) = extra_cell(entry) {
            let role = extra_role(&text);
            extras.push(item("extra", vec![seg(text, t.s(role))]));
        }
        if let Some(text) = credits_cell(entry) {
            extras.push(item("credits", vec![seg(text, t.s(credits_role(entry)))]));
        }
        let plan = entry
            .plan
            .as_deref()
            .filter(|p| !p.trim().is_empty())
            .map(|p| tier_label(Some(p)));
        Self {
            provider: entry.provider,
            names: account.homes.iter().map(|(e, _)| account_name(e)).collect(),
            plan,
            asking: account.asking(),
            state: [true, false].map(|full| state.segs(read_ms, full, t)),
            age_w: read_ms.map(|ms| tw(&read_age(ms))),
            limits,
            own: own_limit(entry).map(|reason| format!("account · {}", limit_text(reason))),
            extras,
            reason: reason(entry, state, at_ms),
        }
    }

    /// The widest label of its limit lines.
    pub(super) fn label_w(&self) -> usize {
        self.limits.iter().map(|l| tw(&l.label)).max().unwrap_or(0)
    }

    pub(super) fn height(&self, width: usize) -> usize {
        1 + self.limits.len()
            + usize::from(self.own.is_some())
            + usize::from(!self.extras.is_empty())
            + self.reason_rows(width).len()
    }

    /// The reason wrapped at spaces to rows of `width` cells, its last row
    /// cut with `…` where more is left.
    fn reason_rows(&self, width: usize) -> Vec<String> {
        let Some(reason) = &self.reason else {
            return Vec::new();
        };
        let room = width.saturating_sub(2);
        let mut rows = wrap(reason, room);
        if rows.len() > REASON_ROWS {
            let rest = rows.split_off(REASON_ROWS - 1).join(" ");
            rows.push(truncate(&rest, room));
        }
        rows
    }

    /// The head in `width` cells: the names and the plan left, the refresh
    /// slot and the state right. A short head gives up the state's full
    /// words, then the plan, then the other homes' names for their count,
    /// and only then cuts the name, never below [`NAME_MIN`] cells.
    pub(super) fn head(&self, width: usize, t: Theme) -> Vec<Seg> {
        let role = t.provider(self.provider);
        let (first, others) = self.names.split_first().expect("an account has a home");
        let others_text = |long: bool| match (others.len(), long) {
            (0, _) => String::new(),
            (_, true) => format!(" + {}", others.join(" + ")),
            (n, false) => format!(" +{n}"),
        };
        let plan_text = |shown: bool| match (&self.plan, shown) {
            (Some(plan), true) => format!("  {plan}"),
            _ => String::new(),
        };
        // The state's age counts as [`AGE`] cells whatever it says now.
        let right = |full: bool| {
            let age = self.age_w.map_or(0, |w| AGE.saturating_sub(w));
            2 + width_of(&self.state[usize::from(!full)]) + age
        };
        let left =
            |plan: bool, long: bool| 1 + tw(first) + tw(&others_text(long)) + tw(&plan_text(plan));
        let forms = [
            (true, true, true),
            (true, true, false),
            (false, true, false),
            (false, false, false),
        ];
        let (plan, long, full) = forms
            .into_iter()
            .find(|&(plan, long, full)| left(plan, long) + 1 + right(full) <= width)
            .unwrap_or((false, false, false));
        let room = width.saturating_sub(1 + tw(&others_text(long)) + 1 + right(full));
        let name = truncate(first, room.max(NAME_MIN));
        let mut segs = vec![seg("▍", t.s(role)), seg(name, t.bold(role))];
        let others = others_text(long);
        if !others.is_empty() {
            segs.push(seg(others, t.s(role)));
        }
        let plan = plan_text(plan);
        if !plan.is_empty() {
            segs.push(seg(plan, t.s(Role::Subtle)));
        }
        let state = &self.state[usize::from(!full)];
        let pad = width.saturating_sub(width_of(&segs) + 2 + width_of(state));
        segs.push(seg(" ".repeat(pad.max(1)), Style::default()));
        segs.push(if self.asking {
            seg("◌ ", t.s(Role::Dim))
        } else {
            seg("  ", Style::default())
        });
        segs.extend(state.iter().cloned());
        segs
    }

    /// Every line of the block in `width` cells, before each is fitted.
    pub(super) fn lines(&self, width: usize, t: Theme) -> Vec<Vec<Seg>> {
        let slot = slot(width);
        let mut lines = vec![self.head(width, t)];
        for limit in &self.limits {
            let label = truncate(&limit.label, slot);
            // Beside the meter, in the room the label leaves.
            let forms = limit.out.iter();
            let out = forms
                .flat_map(|out| [format!("out in {out}"), format!("~{out}")])
                .find(|out| tw(&label) + 1 + tw(out) <= slot)
                .unwrap_or_default();
            let pad = " ".repeat(slot.saturating_sub(tw(&label) + tw(&out)));
            let mut line = vec![
                limit.mark.clone(),
                seg(label + &pad, t.s(Role::Subtle)),
                seg(out, t.s(Role::Yellow)),
            ];
            line.extend(limit.figure());
            lines.push(line);
        }
        if let Some(own) = &self.own {
            lines.push(vec![seg(format!("✗ {own}"), t.bold(Role::Red))]);
        }
        if !self.extras.is_empty() {
            // As many items as fit, each whole.
            let mut line = vec![seg("  ", Style::default())];
            for (index, item) in self.extras.iter().enumerate() {
                let gap = if index == 0 { 0 } else { 3 };
                if width_of(&line) + gap + width_of(item) > width {
                    break;
                }
                if gap > 0 {
                    line.push(seg(" ".repeat(gap), Style::default()));
                }
                line.extend(item.iter().cloned());
            }
            lines.push(line);
        }
        for row in self.reason_rows(width) {
            lines.push(vec![seg(format!("  {row}"), t.s(Role::Dim))]);
        }
        lines
    }
}

/// The accounts for `--once`, a line for each where it fits: its homes, plan
/// and state, and what PLAN says below them, but for its meters and reasons.
pub(super) fn once_usage(entries: &[AccountUsage], homes: &[HomeInfo], at_ms: u64) -> String {
    let t = Theme::new(Palette::Mono);
    let text = |segs: &[Seg]| segs.iter().map(|s| s.text.as_str()).collect::<String>();
    // One fact, without the padding and the dots that part it in PLAN.
    let words = |fact: &str| {
        let words = fact.split_whitespace().filter(|word| *word != "·");
        words.collect::<Vec<_>>().join(" ")
    };
    let mut lines = String::new();
    for account in accounts(&settled(entries), homes) {
        let block = Block::of(&account, at_ms, t);
        let mut names = block.names;
        for name in names.iter_mut().skip(1) {
            name.insert_str(0, "+ ");
        }
        if let (Some(last), Some(plan)) = (names.last_mut(), block.plan) {
            *last += &format!("  {plan}");
        }
        let mut facts = vec![text(&account.said(at_ms, t))];
        facts.extend(block.limits.iter().map(|limit| {
            let [mark, share, reset] = [&limit.mark, &limit.share, &limit.reset];
            let fact = [&mark.text, &limit.label, &share.text, &reset.text].map(String::as_str);
            let out = limit.out.as_ref().map(|out| format!(", out in {out}"));
            words(&fact.join(" ")) + &out.unwrap_or_default()
        }));
        facts.extend(block.own.map(|own| words(&format!("✗ {own}"))));
        facts.extend(block.extras.iter().map(|extra| words(&text(extra))));
        let names = names.iter().map(|name| (" ", name.as_str()));
        let facts = facts.iter().flat_map(|fact| fact.split(" · "));
        lines += &fold(names.chain(facts.map(|fact| (" · ", fact))), 0);
        lines.push('\n');
    }
    lines
}

/// The meter with `│` in the cell its window had reached when it was read: a
/// share filled beyond it is used faster than the time passes.
fn tick(meter: Vec<Seg>, passed: Option<f64>, t: Theme) -> Vec<Seg> {
    let Some(passed) = passed else { return meter };
    let at = ((passed * METER as f64) as usize).min(METER - 1);
    let mut segs = Vec::new();
    let mut x = 0;
    for part in meter {
        let cells: Vec<char> = part.text.chars().collect();
        let end = x + cells.len();
        if (x..end).contains(&at) {
            let run = |cells: &[char]| seg(cells.iter().collect::<String>(), part.style);
            let (before, after) = (&cells[..at - x], &cells[at - x + 1..]);
            segs.extend([run(before), seg("│", t.s(Role::Text)), run(after)]);
        } else {
            segs.push(part);
        }
        x = end;
    }
    segs
}

/// The label slot of a block `width` cells wide.
fn slot(width: usize) -> usize {
    width.saturating_sub(LINE).max(SLOT_MIN)
}

/// The reason line: why the home could not be looked at or its sign-in is
/// not used, and for an entry without a reading why it has none. A failed
/// or refused request beside figures says so in its state alone.
fn reason(entry: &AccountUsage, state: State, at_ms: u64) -> Option<String> {
    let text = |text: Option<&String>| text.map(|t| clean(t.trim())).filter(|t| !t.is_empty());
    let error = text(entry.status.error.as_ref());
    match state {
        State::Unseen => error.or_else(|| text(entry.note.as_ref())),
        State::Unusable(why) => Some(unusable_text(entry, why)),
        _ if entry.observed_at_ms.is_some() => None,
        State::Refused => {
            let wait = waits_until(entry, at_ms);
            let wait = wait.map(|at| format!("May ask again in {}", age(at - at_ms)));
            let parts: Vec<String> = wait.into_iter().chain(error).collect();
            (!parts.is_empty()).then(|| parts.join(" · "))
        }
        State::Failed => error,
        State::NoPlan => text(entry.status.unavailable.as_ref()),
        _ => text(entry.note.as_ref()),
    }
}

/// The CREDITS item's role: green while credits can be spent.
fn credits_role(account: &AccountUsage) -> Role {
    match &account.status.credits {
        Some(c) if c.has_credits || c.unlimited => Role::Green,
        _ => Role::Subtle,
    }
}

/// The EXTRA item's role: a share used by severity, like the meters.
pub(super) fn extra_role(text: &str) -> Role {
    match text {
        "off" => Role::Shade,
        "on" => Role::Green,
        _ => match text.strip_suffix('%').and_then(|p| p.parse::<f64>().ok()) {
            Some(pct) => severity(pct / 100.0),
            None => Role::Subtle,
        },
    }
}

/// How many columns `count` blocks of `natural` cells take in `inner`
/// cells: as many as fit, one per block at most.
pub(super) fn columns(count: usize, inner: usize, natural: usize) -> usize {
    count.clamp(1, ((inner + GAP) / (natural + GAP)).max(1))
}

/// The width the longest label of `blocks` needs, with a slot of at least
/// [`SLOT`] cells.
fn natural(blocks: &[Block]) -> usize {
    let longest = blocks.iter().map(Block::label_w).max().unwrap_or(0);
    longest.max(SLOT) + LINE
}

/// The width at which the longest label of `blocks` has room for a forecast
/// in words beside it.
fn widest(blocks: &[Block]) -> usize {
    let longest = blocks.iter().map(Block::label_w).max().unwrap_or(0);
    (longest + 1 + OUT).max(SLOT) + LINE
}

/// Which blocks each column has, from top to bottom: in their order down one
/// column and on in the next, where that takes no more rows than packing them.
fn stacks(heights: &[usize], columns: usize) -> Vec<Vec<usize>> {
    let packed = packed(heights, columns);
    let most = [false, true].map(|rules| rows(&packed, heights, rules));
    in_order(heights, columns, most).unwrap_or(packed)
}

/// The rows of the tallest column, with a rule between two blocks while `rules`.
fn rows(stacks: &[Vec<usize>], heights: &[usize], rules: bool) -> usize {
    let column = |blocks: &Vec<usize>| {
        let rows = blocks.iter().map(|&block| heights[block]);
        rows.sum::<usize>() + usize::from(rules) * blocks.len().saturating_sub(1)
    };
    stacks.iter().map(column).max().unwrap_or(0)
}

/// The blocks in their order, where that fits in columns of at most `most`
/// rows, without the rules between blocks and with them. No column stays empty.
fn in_order(heights: &[usize], columns: usize, most: [usize; 2]) -> Option<Vec<Vec<usize>>> {
    let mut stacks: Vec<Vec<usize>> = vec![Vec::new()];
    let mut above = 0;
    for (block, height) in heights.iter().enumerate() {
        let later = columns.checked_sub(stacks.len())?;
        let rules = stacks.last()?.len();
        let fits = above + height <= most[0] && above + height + rules <= most[1];
        if !fits || heights.len() - block <= later {
            stacks.push(Vec::new());
            above = 0;
        }
        stacks.last_mut()?.push(block);
        above += height;
    }
    (stacks.len() == columns).then_some(stacks)
}

/// The tallest first, each to the column that is the shortest so far, so that
/// the pane takes few rows. Within a column, and from each column's first to
/// the next one's, the blocks keep their order.
fn packed(heights: &[usize], columns: usize) -> Vec<Vec<usize>> {
    let mut tallest: Vec<usize> = (0..heights.len()).collect();
    tallest.sort_by_key(|&block| Reverse(heights[block]));
    let mut stacks = vec![(0, Vec::new()); columns];
    for block in tallest {
        if let Some((height, blocks)) = stacks.iter_mut().min_by_key(|(height, _)| *height) {
            *height += heights[block];
            blocks.push(block);
        }
    }
    let mut stacks: Vec<_> = stacks.into_iter().map(|(_, blocks)| blocks).collect();
    for blocks in &mut stacks {
        blocks.sort_unstable();
    }
    stacks.sort_unstable();
    stacks
}

/// The blocks of a pane and where they stand.
pub(super) struct PlanPane {
    pub(super) blocks: Vec<Block>,
    /// The blocks of each column, from top to bottom.
    columns: Vec<Vec<usize>>,
    /// Every block's width.
    pub(super) width: usize,
}

impl PlanPane {
    /// Each block takes its share of the `inner` cells, up to the width its
    /// longest line needs; what is left stays open at the right.
    pub(super) fn of(accounts: &[Account<'_>], inner: usize, at_ms: u64, t: Theme) -> Self {
        let blocks: Vec<Block> = accounts.iter().map(|a| Block::of(a, at_ms, t)).collect();
        let columns = columns(blocks.len(), inner, natural(&blocks));
        let share = inner.saturating_sub(GAP * (columns - 1)) / columns;
        let width = share.min(widest(&blocks));
        let heights: Vec<usize> = blocks.iter().map(|b| b.height(width)).collect();
        Self {
            columns: stacks(&heights, columns),
            width,
            blocks,
        }
    }

    /// The pane's height in rows, with its borders, and with the rules between
    /// the blocks of a column while `rules`.
    pub(super) fn height(&self, rules: bool) -> usize {
        let heights: Vec<usize> = self.blocks.iter().map(|b| b.height(self.width)).collect();
        2 + rows(&self.columns, &heights, rules)
    }

    /// Draw the pane in `rect`, with a rule between two columns and, while
    /// `rules`, between two blocks of one. `more` goes on the lower border.
    pub(super) fn draw(&self, buf: &mut Buffer, rect: Rect, rules: bool, more: Line<'_>, t: Theme) {
        let inner = card_inner(rect);
        card_block(t, card_title(t, "PLAN", None), Role::Track)
            .title_bottom(more)
            .render(rect, buf);
        let step = self.width + GAP;
        let [bottom, right] = [
            inner.y + inner.height,
            rect.x + rect.width.saturating_sub(1),
        ];
        let style = t.s(Role::Track);
        // The rule before column `c`, in the middle of the gap, or the border.
        let edge = |c: usize| match c {
            0 => rect.x,
            c if c < self.columns.len() => inner.x + (c * step - 2) as u16,
            _ => right,
        };
        for x in (1..self.columns.len()).map(edge) {
            buf[(x, rect.y)].set_symbol("┬").set_style(style);
            for y in inner.y..bottom {
                buf[(x, y)].set_symbol("│").set_style(style);
            }
            buf[(x, bottom)].set_symbol("┴").set_style(style);
        }
        for (c, blocks) in self.columns.iter().enumerate() {
            let x = inner.x + (c * step) as u16;
            let mut y = inner.y;
            for (nth, &block) in blocks.iter().enumerate() {
                if nth > 0 && rules && y < bottom {
                    let (from, to) = (edge(c), edge(c + 1));
                    // The rule of the column before can end here too.
                    let joint = if buf[(from, y)].symbol() == "┤" {
                        "┼"
                    } else {
                        "├"
                    };
                    buf[(from, y)].set_symbol(joint).set_style(style);
                    for x in from + 1..to {
                        buf[(x, y)].set_symbol("─").set_style(style);
                    }
                    buf[(to, y)].set_symbol("┤").set_style(style);
                    y += 1;
                }
                for line in self.blocks[block].lines(self.width, t) {
                    if y < bottom {
                        put(buf, x, y, self.width, line, Align::Left);
                    }
                    y += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Modifier;
    use ttam_core::demo::{FROZEN_NOW_MS as NOW, plan_states_at, snapshot_at, with_providers_at};
    use ttam_core::model::Unusable;
    use ttam_core::model::{AccountStatus, Credits};

    const MIN: u64 = 60_000;

    fn t() -> Theme {
        Theme::new(Palette::Dark)
    }

    fn words(segs: &[Seg]) -> String {
        segs.iter().map(|s| s.text.as_str()).collect()
    }

    /// The blocks of `entries`, each its own account unless they share one.
    fn blocks_of(entries: &[AccountUsage]) -> Vec<Block> {
        accounts(entries, &[])
            .iter()
            .map(|a| Block::of(a, NOW, t()))
            .collect()
    }

    fn block(entry: &AccountUsage) -> Block {
        blocks_of(std::slice::from_ref(entry)).remove(0)
    }

    fn lines(block: &Block, width: usize) -> Vec<String> {
        block.lines(width, t()).iter().map(|l| words(l)).collect()
    }

    #[test]
    fn the_column_count_depends_on_the_accounts_and_the_width_alone() {
        for count in 1..=9 {
            let mut before = 0;
            for inner in 35..=394 {
                let columns = columns(count, inner, 40);
                let fit = |c: usize| c == 1 || c * 40 + GAP * (c - 1) <= inner;
                assert!((1..=count).contains(&columns), "{count} at {inner}");
                assert!(columns >= before, "{count} at {inner}: fewer columns");
                // As many as fit, one per account at most.
                assert!(fit(columns), "{count} at {inner}");
                assert!(columns == count || !fit(columns + 1), "{count} at {inner}");
                before = columns;
            }
        }
        // Four accounts: four where four fit, else as many as fit.
        assert_eq!(columns(4, 194, 45), 4);
        assert_eq!(columns(4, 143, 45), 3);
        assert_eq!(columns(4, 114, 45), 2);
        assert_eq!(columns(4, 40, 45), 1);
        assert_eq!(columns(5, 194, 45), 4);
    }

    #[test]
    fn the_blocks_stack_in_few_rows_and_keep_their_order() {
        // The demo's four accounts in three columns and in two.
        assert_eq!(stacks(&[5, 3, 4, 6], 3), [vec![0], vec![1, 2], vec![3]]);
        assert_eq!(stacks(&[5, 3, 4, 6], 2), [[0, 2], [1, 3]]);
        // The whole order, where it costs no row and leaves no column empty.
        assert_eq!(stacks(&[4; 5], 3), [vec![0, 1], vec![2, 3], vec![4]]);
        assert_eq!(stacks(&[2, 2, 2, 9], 3), [vec![0, 1], vec![2], vec![3]]);
        // In order the second column would have a rule more.
        assert_eq!(stacks(&[5, 3, 2, 2], 2), [[0, 3], [1, 2]]);
        // Never more rows than with the blocks side by side in listed order.
        for count in 1..=6 {
            for code in 0..5_usize.pow(count) {
                let heights: Vec<usize> =
                    (0..count).map(|n| 2 + code / 5_usize.pow(n) % 5).collect();
                for columns in 1..=heights.len().min(4) {
                    let stacks = stacks(&heights, columns);
                    let mut all: Vec<usize> = stacks.concat();
                    all.sort_unstable();
                    assert!(
                        all.into_iter().eq(0..heights.len()),
                        "{heights:?}: {stacks:?}"
                    );
                    assert!(stacks.iter().all(|s| s.is_sorted()) && stacks.is_sorted());
                    let bands = heights.chunks(columns);
                    let ruled = bands.len() - 1;
                    let bands: usize = bands.map(|band| band.iter().max().unwrap()).sum();
                    assert!(
                        rows(&stacks, &heights, false) <= bands
                            && rows(&stacks, &heights, true) <= bands + ruled,
                        "{heights:?} in {columns}: {stacks:?}"
                    );
                }
            }
        }
    }

    /// A long reason has more rows than the limits of another account.
    #[test]
    fn any_four_accounts_take_no_more_rows_than_side_by_side() {
        let entries = plan_states_at(NOW).account_usage;
        for chosen in (0..1_u32 << entries.len()).filter(|chosen| chosen.count_ones() == 4) {
            let chosen = entries
                .iter()
                .enumerate()
                .filter(|(n, _)| chosen >> n & 1 == 1);
            let four: Vec<AccountUsage> = chosen.map(|(_, entry)| entry.clone()).collect();
            for terminal in [100, 120, 160] {
                let pane = PlanPane::of(&accounts(&four, &[]), terminal - 6, NOW, t());
                let height = |block: &Block| block.height(pane.width);
                let rows = pane.blocks.chunks(pane.columns.len());
                let rows: usize = rows.map(|r| r.iter().map(height).max().unwrap()).sum();
                let names: Vec<_> = four.iter().map(|entry| &entry.profile).collect();
                assert!(pane.height(false) <= 2 + rows, "{terminal}: {names:?}");
            }
        }
    }

    #[test]
    fn blocks_take_their_share_up_to_their_widest_and_no_line_is_wider() {
        for s in [snapshot_at(NOW), with_providers_at(NOW)] {
            let accounts = accounts(&s.account_usage, &s.homes);
            for terminal in 41..=400 {
                let inner = terminal - 6;
                let pane = PlanPane::of(&accounts, inner, NOW, t());
                let area = Rect::new(0, 0, terminal as u16 - 2, pane.height(true) as u16);
                let mut buf = Buffer::empty(area);
                pane.draw(&mut buf, area, true, Line::default(), t());
                let (columns, width) = (pane.columns.len(), pane.width);
                let widest = widest(&pane.blocks);
                let used = columns * width + GAP * (columns - 1);
                // At their widest, or sharing the width with less than a
                // cell per column left over.
                assert!(used <= inner, "{terminal}");
                assert!(width == widest || inner - used < columns, "{terminal}");
                assert!(width <= widest, "{terminal}");
                // Each account's head stands once, under its column's others.
                for (c, blocks) in pane.columns.iter().enumerate() {
                    let x = (2 + c * (width + GAP)) as u16;
                    let heads: Vec<String> = (1..area.height - 1)
                        .filter(|&y| buf[(x, y)].symbol() == "▍")
                        .map(|y| (x + 1..x + 5).map(|x| buf[(x, y)].symbol()).collect())
                        .collect();
                    let names = blocks
                        .iter()
                        .map(|&b| words(&pane.blocks[b].head(width, t())));
                    let names: Vec<String> =
                        names.map(|n| n.chars().skip(1).take(4).collect()).collect();
                    assert_eq!(heads, names, "{terminal}: column {c}");
                }
                for block in &pane.blocks {
                    for line in block.lines(width, t()) {
                        assert!(width_of(&line) <= width, "{terminal}: {}", words(&line));
                    }
                    // The label slot is the block's width less the figures.
                    for line in &block.limits {
                        assert_eq!(width_of(&line.figure()), LINE - 2);
                    }
                    assert_eq!(slot(width), width.saturating_sub(LINE).max(8));
                }
            }
        }
    }

    /// A label is the period and one word of a scope; one that is still
    /// too long for its slot is cut at its end.
    #[test]
    fn a_label_of_any_length_is_cut_at_its_end_within_the_block() {
        let mut entry = snapshot_at(NOW).account_usage[0].clone();
        entry.windows[2].scope = Some("Synthetic model family ".repeat(20_000));
        assert_eq!(block(&entry).limits[2].label, "week · Synthetic");
        entry.windows[2].scope = Some("Synthetic".repeat(20_000));
        let block = block(&entry);
        for width in [40, 52, 60] {
            let all = lines(&block, width);
            for line in &all {
                assert!(tw(line) <= width, "{line}");
            }
            assert!(all[3].starts_with("  week · Synth"), "{all:?}");
            assert!(all[3].contains("… ━"), "{all:?}");
        }
    }

    /// The head gives up, in order, the state's full words, the plan, the
    /// other homes' names, and then cuts the name down to eight cells.
    #[test]
    fn a_short_head_gives_up_its_parts_in_order() {
        let mut work = snapshot_at(NOW).account_usage[1].clone();
        work.profile = "codex-synthetic-workstation".into();
        work.same_account = Some(work.home_id.clone());
        work.status.error = Some("synthetic failure".into());
        work.status.live = false;
        let mut other = work.clone();
        other.home_id = "codex:ci".into();
        other.profile = "codex-ci".into();
        other.observed_at_ms = None;
        let block = blocks_of(&[work, other]).remove(0);
        let head = |width: usize| words(&block.head(width, t()));
        assert_eq!(block.names, ["codex-synthetic-workstation", "codex-ci"]);
        let full = "▍codex-synthetic-workstation + codex-ci  Business";
        let forms = [
            (full, "! failed · cached 3h00"),
            (full, "! failed 3h00"),
            ("▍codex-synthetic-workstation + codex-ci ", "! failed 3h00"),
            ("▍codex-synthetic-workstation +1 ", "! failed 3h00"),
            ("▍codex-synth… +1 ", "! failed 3h00"),
            ("▍codex-s… +1 ", "! failed 3h00"),
        ];
        let mut seen = vec![false; forms.len()];
        for width in (10..=90).rev() {
            let text = head(width);
            let form = forms
                .iter()
                .position(|(left, state)| text.starts_with(left) && text.ends_with(state));
            if let Some(form) = form {
                assert!(seen[form + 1..].iter().all(|s| !s), "{width}: {text}");
                seen[form] = true;
            }
            // The name is never cut below eight cells.
            assert!(!text.contains("codex-…"), "{width}: {text}");
            // The state is never cut.
            assert!(text.ends_with(" 3h00"), "{width}: {text}");
        }
        assert!(seen.iter().all(|&s| s), "{seen:?}");
    }

    /// A refused account in a block of the narrowest width keeps its plan
    /// and says its state in compact words.
    #[test]
    fn a_head_keeps_its_plan_beside_a_long_state() {
        let mut entry = snapshot_at(NOW).account_usage[0].clone();
        entry.profile = "claude-3".into();
        entry.plan = Some("Synthetic Ultra".into());
        entry.status.live = false;
        entry.status.retry_at_ms = Some(NOW + MIN);
        entry.observed_at_ms = Some(NOW - 6 * MIN);
        let block = block(&entry);
        let head = |width: usize| words(&block.head(width, t()));
        assert_eq!(
            head(SLOT + LINE),
            format!("▍claude-3  Synthetic Ultra{}! refused 6m", " ".repeat(6))
        );
        let wide = head(80);
        assert!(wide.starts_with("▍claude-3  Synthetic Ultra "), "{wide}");
        assert!(wide.ends_with("  ! refused · cached 6m"), "{wide}");
    }

    #[test]
    fn a_query_and_a_ticking_age_move_nothing_else_on_the_head() {
        let mut entry = snapshot_at(NOW).account_usage[0].clone();
        for width in 24..=80 {
            entry.observed_at_ms = Some(NOW - 9 * MIN);
            entry.status.refreshing = false;
            let before = words(&block(&entry).head(width, t()));
            entry.status.refreshing = true;
            let asking = words(&block(&entry).head(width, t()));
            let at = before.find("  ● 9m").expect("a slot before the state");
            assert_eq!(before.replacen("  ● 9m", "◌ ● 9m", 1), asking, "{width}");
            assert_eq!(asking.find("◌ ● 9m"), Some(at));
            entry.observed_at_ms = Some(NOW - 10 * MIN);
            entry.status.refreshing = false;
            let later = words(&block(&entry).head(width, t()));
            assert_eq!(later[..at], before[..at], "{width}: {later}");
        }
    }

    /// Every provider's limits stand in the same slots: the meter starts
    /// two cells and a label slot in, and the share and reset follow.
    #[test]
    fn every_providers_limits_draw_in_the_same_slots() {
        let s = with_providers_at(NOW);
        for block in blocks_of(&s.account_usage) {
            for width in [40, 52, 60] {
                let all = lines(&block, width);
                let meter = 2 + slot(width) + 1;
                for line in &all[1..=block.limits.len()] {
                    let cells: Vec<char> = line.chars().collect();
                    assert!(matches!(cells[meter], '━' | '╌' | '│'), "{line}");
                    assert!(
                        matches!(cells[meter + METER - 1], '━' | '╌' | '│'),
                        "{line}"
                    );
                    assert_eq!(cells[meter + METER], ' ', "{line}");
                }
            }
        }
        let periods = |block: &Block| -> Vec<String> {
            block.limits.iter().map(|l| l.label.clone()).collect()
        };
        let all = blocks_of(&s.account_usage);
        let named = |name: &str| all.iter().find(|b| b.names[0] == name).unwrap();
        assert_eq!(
            periods(named("Claude Code")),
            ["5h", "week", "week · Fable"]
        );
        assert_eq!(periods(named("codex-personal")), ["5h", "week"]);
        assert!(
            named("codex-personal")
                .extras
                .iter()
                .any(|e| words(e) == "credits 1,200")
        );
        assert_eq!(
            periods(named("Antigravity")),
            // Two scopes begin with `Gemini`: the later one reads by its last word.
            [
                "5h · Gemini",
                "5h · Claude",
                "week · Gemini",
                "week · Claude",
                "week · Argon"
            ]
        );
        let cursor = all.iter().find(|b| b.provider == Provider::Cursor).unwrap();
        assert_eq!(periods(cursor), ["month", "month · Auto", "month · Other"]);
    }

    #[test]
    fn each_window_state_and_mark_has_its_line() {
        let mut entry = snapshot_at(NOW).account_usage[0].clone();
        entry.windows[0].resets_at_ms = Some(NOW - 1);
        entry.windows[1].limited = Some("weekly_limit".into());
        entry.windows[2].observed_at_ms = entry.observed_at_ms.unwrap() - 5 * MIN;
        let all = lines(&block(&entry), 52);
        assert_eq!(
            all[1],
            format!("  5h{} {}    – reset", " ".repeat(26), "━".repeat(10))
        );
        assert!(
            all[2].starts_with("✗ week ") && all[2].ends_with(" 36% 2d18h"),
            "{all:?}"
        );
        assert!(all[3].starts_with("○ week · Fable "), "{all:?}");
        entry.windows[2].limited = Some("weekly_limit".into());
        assert!(lines(&block(&entry), 52)[3].starts_with("✗ week · Fable "));
        entry.windows[2].limited = None;
        // A missing week has no mark and a dashed track; a share out of
        // range reads as unknown.
        entry.windows.remove(1);
        entry.windows[1].used_percent = 140.0;
        let all = lines(&block(&entry), 52);
        assert_eq!(
            all[2].trim_end(),
            format!("  week{} {}    —", " ".repeat(24), "╌".repeat(10))
        );
        assert!(
            all[3]
                .trim_end()
                .ends_with(&format!("{}    ?", "╌".repeat(10))),
            "{all:?}"
        );
        // A reached limit's share is bold.
        let mut entry = snapshot_at(NOW).account_usage[2].clone();
        let block = block(&entry);
        let week = &block.limits[1];
        assert_eq!(words(std::slice::from_ref(&week.mark)), "✗ ");
        let share = &week.share;
        assert!(share.style.add_modifier.contains(Modifier::BOLD));
        // The account's own reached limit has a line after the limits.
        entry.status.limited = Some("spend_cap".into());
        entry.status.limit_from_window = false;
        let all = lines(&super::tests::block(&entry), 52);
        assert_eq!(all[3], "✗ account · spend cap");
    }

    /// A week read now, with `used` percent of it used and `passed` of its
    /// hundred parts behind it.
    fn week(used: f64, passed: u64) -> AccountUsage {
        let mut entry = snapshot_at(NOW).account_usage[0].clone();
        let part = 7 * 24 * 60 * MIN / 100;
        let reset = Some(NOW + (100 - passed) * part);
        entry.windows = vec![ttam_core::demo::window(None, used, 10_080, reset, NOW)];
        entry.reset_credits = None;
        entry.status = AccountStatus::default();
        entry
    }

    #[test]
    fn a_limit_shows_how_much_of_its_time_has_passed() {
        let meter = |entry: &AccountUsage| -> String {
            let line = &lines(&block(entry), 44)[2];
            line.chars().skip(2 + 20 + 1).take(METER).collect()
        };
        assert_eq!(meter(&week(20.0, 0)), "│━━━━━━━━━");
        assert_eq!(meter(&week(20.0, 59)), "━━━━━│━━━━");
        assert_eq!(meter(&week(20.0, 99)), "━━━━━━━━━│");
        // A reached limit and one of unknown length or reset show no time.
        let plain = "━".repeat(METER);
        let mut entry = week(100.0, 59);
        entry.windows[0].limited = Some("weekly_limit".into());
        assert_eq!(meter(&entry), plain);
        let mut entry = week(20.0, 59);
        entry.windows[0].window_minutes = None;
        assert_eq!(meter(&entry), plain);
        let mut entry = week(20.0, 59);
        entry.windows[0].resets_at_ms = None;
        assert_eq!(meter(&entry), plain);
    }

    #[test]
    fn a_limit_that_runs_out_well_before_its_reset_says_when() {
        let out = |entry: &AccountUsage| block(entry).limits.pop().unwrap().out;
        // 80% in half the week: the rest lasts an eighth of it, 21 hours.
        let fast = week(80.0, 50);
        assert_eq!(out(&fast).as_deref(), Some("21h"));
        let line = |entry: &AccountUsage, width: usize| {
            let block = block(entry);
            let line = &lines(&block, width)[block.limits.len()];
            line.split(['━', '│']).next().unwrap().to_owned()
        };
        assert_eq!(line(&fast, 44), "  week      out in 21h ");
        // Beside a longer label or in a narrower block, in short.
        assert_eq!(line(&fast, 34), "  week  ~21h ");
        let mut scoped = fast.clone();
        scoped.windows[0].scope = Some("Fable".into());
        assert_eq!(line(&scoped, 44), "  week · Fable    ~21h ");
        assert_eq!(line(&scoped, 47), "  week · Fable out in 21h ");
        // And nothing where it does not fit.
        assert_eq!(line(&scoped, 36), "  week · Fable ");
        // On pace, or running out in the week's last tenth.
        assert_eq!(out(&week(0.0, 50)), None);
        assert_eq!(out(&week(50.0, 50)), None);
        assert_eq!(out(&week(54.0, 50)), None);
        assert!(out(&week(56.0, 50)).is_some());
        // Half used in 45% of the week runs out when 90% of it has passed,
        // and 32% of five hours in 86m24s at 270 minutes, to the
        // millisecond: that is no forecast, and any sooner is one.
        assert_eq!(out(&week(50.0, 45)), None);
        let mut entry = week(32.0, 0);
        entry.windows[0].window_minutes = Some(300);
        for (used_for, some) in [(5_184_000, false), (5_183_999, true)] {
            entry.windows[0].resets_at_ms =
                Some(entry.windows[0].observed_at_ms + 300 * MIN - used_for);
            assert_eq!(out(&entry).is_some(), some, "{used_for}");
        }
        // Too early in the week to go by.
        assert_eq!(out(&week(50.0, 9)), None);
        assert!(out(&week(50.0, 11)).is_some());
        // Used up, or more than that.
        assert_eq!(out(&week(100.0, 50)), None);
        assert_eq!(out(&week(120.0, 50)), None);
        // Reached, by the window or the account.
        let mut entry = fast.clone();
        entry.windows[0].limited = Some("weekly_limit".into());
        assert_eq!(out(&entry), None);
        let mut entry = fast.clone();
        entry.status.limited = Some("spend_cap".into());
        assert_eq!(out(&entry), None);
        // A reached five-hour limit pauses the week's use until it resets,
        // also in an entry that still names it after that.
        let window = ttam_core::demo::window;
        for reset in [NOW + 150 * MIN, NOW - MIN] {
            let mut five = window(None, 100.0, 300, Some(reset), NOW - 60 * MIN);
            five.limited = Some("five_hour_limit".into());
            let mut entry = fast.clone();
            entry.status.limited.clone_from(&five.limited);
            entry.status.limit_from_window = true;
            entry.windows.insert(0, five);
            assert_eq!(out(&entry).as_deref(), Some("21h"));
        }
        // But the week does not run out within that pause.
        let mut entry = week(99.0, 50);
        assert_eq!(out(&entry).as_deref(), Some("50m"));
        let mut five = window(None, 100.0, 300, Some(NOW + 150 * MIN), NOW);
        entry.windows.insert(0, five.clone());
        assert_eq!(out(&entry), None);
        five.resets_at_ms = Some(NOW + 40 * MIN);
        entry.windows[0] = five;
        assert_eq!(out(&entry).as_deref(), Some("50m"));
        // A reached week stops the five hours' and a model's.
        let mut entry = scoped.clone();
        entry
            .windows
            .push(window(None, 80.0, 300, Some(NOW + 150 * MIN), NOW));
        entry.windows.push(week(40.0, 50).windows.remove(0));
        let outs = |entry: &AccountUsage| -> Vec<bool> {
            let limits = block(entry).limits;
            limits.iter().map(|limit| limit.out.is_some()).collect()
        };
        assert_eq!(outs(&entry), [true, false, true]);
        entry.windows[2] = week(100.0, 50).windows.remove(0);
        entry.windows[2].limited = Some("weekly_limit".into());
        assert_eq!(outs(&entry), [false, false, false]);
        // Also where the provider only says that all of it is used, and a
        // model family's own week those of that family alone.
        entry.windows[2].limited = None;
        assert_eq!(outs(&entry), [false, false, false]);
        for (scope, some) in [("Fable", false), ("Sonnet", true)] {
            entry.windows[1].scope = Some("Fable".into());
            entry.windows[2].scope = Some(scope.into());
            assert_eq!(outs(&entry)[1], some, "{scope}");
        }
        // An old reading whose forecast has passed.
        let mut entry = fast;
        entry.windows[0].observed_at_ms -= 22 * 60 * MIN;
        entry.windows[0].resets_at_ms = entry.windows[0].resets_at_ms.map(|at| at - 22 * 60 * MIN);
        assert_eq!(out(&entry), None);
    }

    #[test]
    fn a_limit_of_hours_runs_out_at_the_rate_of_the_last_hour() {
        let used = |minutes: u64, reset: u64, used: f64, earlier: f64| {
            let mut entry = week(used, 50);
            entry.windows = vec![ttam_core::demo::window(
                None,
                used,
                minutes,
                Some(NOW + reset * MIN),
                NOW,
            )];
            entry.windows[0].earlier = Some(ttam_core::model::EarlierShare {
                used_percent: earlier,
                observed_at_ms: NOW - 40 * MIN,
            });
            block(&entry).limits.into_iter().find_map(|limit| limit.out)
        };
        // Near half of its five hours with 40% used it would last at its
        // average rate, but not at 20% in 40 minutes.
        assert_eq!(used(300, 151, 40.0, 20.0).as_deref(), Some("2h00"));
        assert_eq!(used(300, 150, 40.0, 0.0).as_deref(), Some("1h00"));
        // And 80% used would not, but does at 1% in 40 minutes, or none.
        for earlier in [79.0, 80.0, 80.4] {
            assert_eq!(used(300, 150, 80.0, earlier), None, "{earlier}");
        }
        // Two points can be half rounding, however little is left.
        assert_eq!(used(300, 200, 96.0, 94.0), None);
        // As the shares left 0.048 and 0.028 come out.
        let (before, now) = ((1.0 - 0.048) * 100.0, (1.0 - 0.028) * 100.0);
        assert!(now - before > 2.0);
        assert_eq!(used(300, 200, now, before), None);
        assert_eq!(used(300, 200, now, before - 0.1).as_deref(), Some("53m"));
        assert_eq!(used(300, 200, 97.0, 94.0).as_deref(), Some("40m"));
        // Still not in its first tenth, or when it runs out in its last one.
        assert_eq!(used(300, 271, 40.0, 0.0), None);
        assert_eq!(used(300, 150, 40.0, 20.0), None);
        // An hour says nothing of a week's rate.
        assert_eq!(used(10_080, 5_040, 80.0, 40.0).as_deref(), Some("21h"));
        assert_eq!(used(10_080, 5_040, 40.0, 0.0), None);
    }

    #[test]
    fn an_extras_item_is_never_cut() {
        let mut entry = snapshot_at(NOW).account_usage[0].clone();
        entry.status.credits = Some(Credits {
            has_credits: true,
            unlimited: false,
            balance: Some("53137.2".into()),
        });
        let block = block(&entry);
        let extras = |width: usize| lines(&block, width)[4].clone();
        assert_eq!(extras(60), "  resets 2 · 4d6h   extra 12%   credits 53,137");
        assert_eq!(extras(45), "  resets 2 · 4d6h   extra 12%");
        assert_eq!(extras(20), "  resets 2 · 4d6h");
        assert_eq!(extras(17), "  resets 2 · 4d6h");
        assert_eq!(extras(16), "  ");
    }

    #[test]
    fn a_reason_line_says_what_the_state_leaves_open() {
        let base = AccountUsage {
            windows: Vec::new(),
            observed_at_ms: None,
            note: None,
            status: AccountStatus::default(),
            reset_credits: None,
            ..snapshot_at(NOW).account_usage[1].clone()
        };
        let reason = |entry: &AccountUsage, homes: &[ttam_core::model::HomeInfo]| {
            let accounts = accounts(std::slice::from_ref(entry), homes);
            Block::of(&accounts[0], NOW, t()).reason
        };
        let with = |f: &dyn Fn(&mut AccountUsage)| {
            let mut entry = base.clone();
            f(&mut entry);
            entry
        };
        let failed = with(&|e| e.status.error = Some("Synthetic failure.".into()));
        assert_eq!(reason(&failed, &[]).as_deref(), Some("Synthetic failure."));
        let refused = with(&|e| {
            e.status.error = Some("Synthetic refusal.".into());
            e.status.retry_at_ms = Some(NOW + 9 * MIN);
        });
        assert_eq!(
            reason(&refused, &[]).as_deref(),
            Some("May ask again in 9m · Synthetic refusal.")
        );
        let none = with(&|e| e.status.unavailable = Some("Synthetic API key.".into()));
        assert_eq!(reason(&none, &[]).as_deref(), Some("Synthetic API key."));
        let unread = with(&|e| e.note = Some("Synthetic note.".into()));
        assert_eq!(reason(&unread, &[]).as_deref(), Some("Synthetic note."));
        assert_eq!(reason(&base, &[]), None);
        let expired = with(&|e| e.status.unusable = Some(Unusable::Expired));
        assert!(
            reason(&expired, &[])
                .unwrap()
                .starts_with("sign-in expired")
        );
        let unnamed = with(&|e| e.status.unusable = Some(Unusable::Unnamed));
        assert_eq!(
            reason(&unnamed, &[]).as_deref(),
            Some("sign-in names no account, so it is not asked")
        );
        let home = ttam_core::model::HomeInfo {
            id: base.home_id.clone(),
            provider: base.provider,
            label: base.profile.clone(),
            path: "/invented".into(),
            present: None,
        };
        let unseen = with(&|e| {
            e.status.error = Some("Synthetic home was not looked at.".into());
            e.observed_at_ms = Some(NOW - MIN);
        });
        assert_eq!(
            reason(&unseen, &[home]).as_deref(),
            Some("Synthetic home was not looked at.")
        );
        // Beside figures a failed or refused request says so in the state.
        let mut beside = snapshot_at(NOW).account_usage[1].clone();
        beside.status.error = Some("Synthetic failure.".into());
        assert_eq!(reason(&beside, &[]), None);
        beside.status.retry_at_ms = Some(NOW + 9 * MIN);
        assert_eq!(reason(&beside, &[]), None);
        // An account without a reading has no limit lines: the reason says why.
        let block = Block::of(&accounts(std::slice::from_ref(&failed), &[])[0], NOW, t());
        assert!(block.limits.is_empty());
        assert_eq!(lines(&block, 40)[1], "  Synthetic failure.");
    }

    /// A reason wraps at spaces over at most three rows, and the third ends
    /// in `…` where more is left.
    #[test]
    fn a_reason_wraps_over_at_most_three_rows() {
        let reason = |words: usize| {
            let mut entry = AccountUsage {
                windows: Vec::new(),
                observed_at_ms: None,
                ..snapshot_at(NOW).account_usage[1].clone()
            };
            entry.status = AccountStatus {
                error: Some(vec!["synthetic"; words].join(" ")),
                ..AccountStatus::default()
            };
            let block = block(&entry);
            let all = lines(&block, 40);
            assert_eq!(block.height(40), all.len());
            all[1..].to_vec()
        };
        let three = "  synthetic synthetic synthetic";
        assert_eq!(reason(3), [three]);
        assert_eq!(reason(5), [three, "  synthetic synthetic"]);
        let cut = "  synthetic synthetic synthetic synthet…";
        assert_eq!(reason(12), [three, three, cut]);
        assert_eq!(tw(cut), 40);
    }

    #[test]
    fn a_shared_account_is_one_block_named_by_its_homes() {
        let mut s = snapshot_at(NOW);
        let id = s.account_usage[1].home_id.clone();
        s.account_usage[1].same_account = Some(id.clone());
        s.account_usage[2].same_account = Some(id);
        let all = blocks_of(&s.account_usage);
        assert_eq!(all.len(), 3);
        assert_eq!(all[1].names, ["codex-work", "codex-personal"]);
    }
}
