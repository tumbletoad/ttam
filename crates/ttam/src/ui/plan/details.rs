//! What the `U` panel and `ttam usage` say of each account, line by line.

use super::{
    Account, State, WindowState, account_name, accounts, credits_cell, fold, limit_text, own_limit,
    own_periods, passed, period_name, period_text, reached, reached_reason, runs_out, scopes,
    settled, tier_label, waits_until, window_for, window_lag, window_state, windows_of,
};
use crate::ui::{
    ViewContext,
    detect::local_offset_seconds,
    session::{LABEL_W, field, wrapped_field},
    text::{Align, Seg, age, clean, fit, line_of, seg, tokens, truncate, tw, whole_percent},
    theme::{Palette, Role, Theme},
    timeline::Together,
    view::View,
};
use ratatui::text::{Line, Span};
use std::collections::HashMap;
use ttam_core::model::{AccountUsage, HomeInfo, SHARE_ERROR, Snapshot, UsageWindow};

pub(in crate::ui) fn absolute_utc(at_ms: u64) -> String {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(at_ms) * 1_000_000)
        .map(|at| {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02} UTC",
                at.year(),
                u8::from(at.month()),
                at.day(),
                at.hour(),
                at.minute()
            )
        })
        .unwrap_or_else(|_| "unknown time".into())
}

/// A line of an account in the `U` panel before it is fitted to a width.
pub(in crate::ui) enum Detail {
    /// A line of its own from the first column: the account's name, a
    /// scope's name.
    Own(Vec<Seg>),
    /// The label column, then segments that the line cuts where it is too
    /// short.
    Cut(&'static str, Vec<Seg>),
    /// The label column, then a text in one role that wraps after it. A
    /// label too long for the column gets a line of its own.
    Field(String, String, Role),
}

/// Why a home's latest read gave nothing, and when TTAM may ask again: the
/// line's label, then its text.
fn trouble(
    entry: &AccountUsage,
    at_ms: u64,
    moment: &dyn Fn(u64) -> String,
) -> Option<(&'static str, String)> {
    let error = entry.status.error.as_deref().map(line_of);
    let again = waits_until(entry, at_ms).map(|at| {
        format!(
            "TTAM may ask again from {}, in {}.",
            moment(at),
            age(at - at_ms)
        )
    });
    match (error, again) {
        (Some(error), Some(again)) => Some(("error", format!("{error} {again}"))),
        (Some(error), None) => Some(("error", error)),
        (None, again) => again.map(|again| ("retry", again)),
    }
}

/// What a home's reading has to add, or why there is none.
fn note_of(entry: &AccountUsage) -> Option<String> {
    let note = entry.note.as_ref().or(entry.status.unavailable.as_ref());
    note.map(|note| clean(note))
}

/// The most cells of a session's name among an account's writers.
const WRITER_W: usize = 24;

/// Who wrote on an account in the last hour: all its tokens, and the share of
/// each session that wrote most of them or whose agents did.
pub(in crate::ui) fn writers(joint: &Account<'_>, s: &Snapshot) -> Option<String> {
    let mut all = Together::default();
    let mut rows: HashMap<&str, u64> = HashMap::new();
    for output in joint
        .homes
        .iter()
        .filter_map(|(entry, _)| entry.output.as_ref())
    {
        let (wrote, since_ms) = (output.output_last_hour, output.output_counted_since_ms);
        all.add_tokens(Some(wrote), Some(since_ms), s.captured_at_ms);
        for session in &output.sessions {
            let wrote = rows.entry(&session.row_id).or_default();
            *wrote = wrote.saturating_add(session.output_last_hour);
        }
    }
    let total = all.wrote?;
    let open = s.agents.iter().map(|agent| (&agent.id, &agent.name, ""));
    let ended = s
        .ended_sessions
        .iter()
        .map(|one| (&one.row_id, &one.name, " (ended)"));
    let mut writers: Vec<_> = open
        .chain(ended)
        .filter_map(|(id, name, suffix)| {
            let wrote = *rows.get(id.as_str())?;
            Some((wrote, truncate(&line_of(name), WRITER_W) + suffix))
        })
        .collect();
    let share = |tokens: u64| {
        let share = tokens as f64 / total as f64;
        whole_percent((share * 100.0).round() as u128, share < 1.0)
    };
    writers.sort_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.cmp(y)));
    let hour = all.counted().unwrap_or_else(|| "1h".into());
    let mut said = format!("{} tokens in {hour}", tokens(total));
    // One more takes no more room than to say that there is one.
    let named = if writers.len() > 4 { 3 } else { 4 };
    for (tokens, name) in writers.iter().take(named) {
        said.push_str(&format!(" · {name} {}", share(*tokens)));
    }
    if let Some(others @ [_, ..]) = writers.get(named..) {
        let rest = others
            .iter()
            .fold(0, |sum: u64, (tokens, _)| sum.saturating_add(*tokens));
        said.push_str(&format!(" · {} others {}", others.len(), share(rest)));
    }
    Some(said)
}

/// How long ago `at` was, and when.
fn ago(at: u64, at_ms: u64, moment: &dyn Fn(u64) -> String) -> String {
    format!("{} ago ({})", age(at_ms.saturating_sub(at)), moment(at))
}

/// What a window's line says after its period: its figure, and what its mark
/// stands for.
fn window_text(
    account: &AccountUsage,
    window: Option<&UsageWindow>,
    at_ms: u64,
    moment: &dyn Fn(u64) -> String,
) -> String {
    let mut text = match (window_state(window, at_ms), window) {
        (WindowState::Missing, _) => "no reading".to_owned(),
        (WindowState::Invalid, _) => "unreadable percentage".to_owned(),
        (WindowState::Reset, Some(w)) => match w.resets_at_ms {
            Some(at) => format!(
                "window restarted at {} · the cached figure no longer applies",
                moment(at)
            ),
            None => "reset since the reading · reset time unknown".to_owned(),
        },
        (WindowState::Used(pct, Some(left)), Some(w)) => {
            let mut text = format!("{} used{}", detailed_share(pct), recent_use(w));
            if let Some(passed) = passed(w) {
                text.push_str(&format!(", {} of the time passed", whole_share(passed)));
            }
            text.push_str(&format!(
                " · resets in {} ({})",
                age(left),
                w.resets_at_ms.map(moment).unwrap_or_default()
            ));
            if let Some(out) = runs_out(account, w, at_ms) {
                text.push_str(&format!(" · {} ({})", out.words(at_ms), moment(out.at)));
            }
            text
        }
        (WindowState::Used(pct, None), _) => {
            format!("{} used · reset time unknown", detailed_share(pct))
        }
        _ => "—".to_owned(),
    };
    if let Some(window) = window {
        if let Some(reason) = reached_reason(window, at_ms) {
            text.push_str(&format!(" · limited: {}", limit_text(reason)));
        }
        if let Some(at) = window_lag(account, window) {
            text.push_str(&format!(
                " · read {}, before the account's reading",
                ago(at, at_ms, moment)
            ));
        }
    }
    text
}

/// One home of a shared account: its own state, time and source, and what the
/// lines of the home shown leave out.
fn home_text(
    joint: &Account<'_>,
    index: usize,
    at_ms: u64,
    t: Theme,
    moment: &dyn Fn(u64) -> String,
) -> String {
    let (home, state) = joint.homes[index];
    let said = state.segs(None, true, t);
    let mut parts = vec![account_name(home)];
    parts.push(said.into_iter().map(|s| s.text).collect());
    let at = home.observed_at_ms;
    parts.extend(at.map(|at| format!("read {}", ago(at, at_ms, moment))));
    parts.push(clean(&home.source));
    if index != joint.shown {
        parts.extend(trouble(home, at_ms, moment).map(|(_, text)| text));
        // A note beside a reading only describes it.
        let read = matches!(state, State::Live | State::Cached);
        parts.extend(note_of(home).filter(|_| !read));
        // The answer of the home shown is not said again.
        let answer = |entry: &AccountUsage| {
            let resets = entry.reset_credits.clone()?;
            let count = resets.reading.map(|r| (r.available, r.next_expires_at_ms));
            Some((count, resets.error, resets.unavailable))
        };
        if answer(home) != answer(joint.entry()) {
            let resets = resets_text(home, at_ms, moment);
            parts.extend(resets.map(|resets| format!("resets: {resets}")));
        }
    }
    parts.join(" · ")
}

/// What the `U` panel says of one account: its name and plan, its state,
/// each limit with its figure, reset and mark, who wrote on it, where the
/// reading comes from, each home's own state, and its extras. `moment` writes
/// a time.
pub(in crate::ui) fn account_details(
    joint: &Account<'_>,
    wrote: Option<String>,
    at_ms: u64,
    t: Theme,
    moment: &dyn Fn(u64) -> String,
) -> Vec<Detail> {
    let account = joint.entry();
    let mut lines = vec![Detail::Own(vec![
        seg(joint.name(), t.s(Role::Bright)),
        seg(
            format!("  {}", tier_label(account.plan.as_deref())),
            t.s(Role::Subtle),
        ),
    ])];
    let mut status = Vec::new();
    if joint.asking() {
        status.push(seg("◌ ", t.s(Role::Dim)));
    }
    status.extend(joint.said(at_ms, t));
    status.extend(limit_segs(&reached(&account.windows, at_ms), t));
    lines.push(Detail::Cut("status", status));
    let field = |label: &str, text: String, role: Role| Detail::Field(label.into(), text, role);
    if let Some(reason) = own_limit(account) {
        lines.push(field(
            "account",
            format!("✗ {}", limit_text(reason)),
            Role::Red,
        ));
    }
    if let Some((label, text)) = trouble(account, at_ms, moment) {
        lines.push(field(label, text, Role::Yellow));
    }
    for period in own_periods(account) {
        let window = window_for(account, None, &period);
        let period = window.map_or_else(|| period_name(&period), |w| period_text(account, w));
        let text = window_text(account, window, at_ms, moment);
        lines.push(Detail::Field(period, text, Role::Text));
    }
    // A scope's name heads its windows, so the label column can name each
    // one's period however long the name is.
    for scope in scopes(account) {
        lines.push(Detail::Own(vec![seg(scope.clone(), t.s(Role::Subtle))]));
        for window in windows_of(account, Some(&scope)) {
            let period = format!("  {}", period_text(account, window));
            let text = window_text(account, Some(window), at_ms, moment);
            lines.push(Detail::Field(period, text, Role::Text));
        }
    }
    if let Some(wrote) = wrote {
        lines.push(field("wrote", wrote, Role::Text));
    }
    if let Some(at) = account.observed_at_ms {
        lines.push(field("read", ago(at, at_ms, moment), Role::Subtle));
    }
    lines.push(field("source", clean(&account.source), Role::Subtle));
    if joint.homes.len() > 1 {
        for index in 0..joint.homes.len() {
            let label = if index == 0 { "homes" } else { "" };
            let text = home_text(joint, index, at_ms, t, moment);
            lines.push(field(label, text, Role::Subtle));
        }
    }
    // The field label already names them.
    if let Some(credits) = credits_cell(account) {
        lines.push(field("credits", credits, Role::Subtle));
    }
    if let Some(resets) = resets_text(account, at_ms, moment) {
        lines.push(field("resets", resets, Role::Subtle));
    }
    if let Some(extra) = &account.status.extra_usage {
        let extra = line_of(extra);
        let extra = extra.strip_prefix("extra usage ").unwrap_or(&extra);
        lines.push(field("extra", extra.to_owned(), Role::Subtle));
    }
    // Why an account without a reading has none, which the status line only
    // names.
    if let Some(note) = note_of(account) {
        lines.push(field("note", note, Role::Dim));
    }
    lines
}

pub(in crate::ui) fn usage_detail_lines(
    view: &View<'_>,
    ctx: &ViewContext,
    at_ms: u64,
    width: usize,
) -> Vec<Line<'static>> {
    let t = ctx.theme;
    let s = view.s;
    let mut lines = Vec::new();
    if s.account_usage.is_empty() {
        lines.push(Line::from(fit(
            vec![seg("No usage readings.", t.s(Role::Dim))],
            width,
            Align::Left,
        )));
    }
    for (n, joint) in accounts(&s.account_usage, &s.homes).iter().enumerate() {
        if n > 0 {
            lines.push(Line::default());
        }
        for detail in account_details(joint, writers(joint, s), at_ms, t, &absolute_utc) {
            match detail {
                Detail::Own(segs) => lines.push(Line::from(fit(segs, width, Align::Left))),
                Detail::Cut(label, segs) => {
                    let mut line = vec![seg(format!("{label:<LABEL_W$}"), t.s(Role::Dim))];
                    line.extend(segs);
                    lines.push(Line::from(fit(line, width, Align::Left)));
                }
                Detail::Field(label, text, role) => {
                    let mut part = wrapped_field(&field("", text, role), width, t);
                    // A label too long for the column gets a line of its
                    // own, so it is never cut.
                    if tw(&label) >= LABEL_W {
                        part.insert(
                            0,
                            Line::from(fit(vec![seg(label, t.s(Role::Dim))], width, Align::Left)),
                        );
                    } else if let Some(first) = part.first_mut() {
                        first.spans[0] = Span::styled(format!("{label:<LABEL_W$}"), t.s(Role::Dim));
                    }
                    lines.extend(part);
                }
            }
        }
    }
    lines.push(Line::default());
    lines.extend(wrapped_field(
        &field(
            "live",
            ctx.live_usage.said("u asks the collector for "),
            Role::Dim,
        ),
        width,
        t,
    ));
    lines
}

/// The accounts for `ttam usage`, each as the `U` panel shows it, with local
/// times.
pub fn format_usage(entries: &[AccountUsage], homes: &[HomeInfo], at_ms: u64) -> String {
    format_usage_with(entries, homes, at_ms, &local_offset_seconds)
}

/// [`format_usage`] with the UTC offset, in seconds, that applies at a given
/// instant.
pub(in crate::ui) fn format_usage_with(
    entries: &[AccountUsage],
    homes: &[HomeInfo],
    at_ms: u64,
    offset: &dyn Fn(u64) -> i32,
) -> String {
    if entries.is_empty() {
        // The settings can leave out a home that is there.
        return "No usage readings: no home was found whose account is read with these settings.\n\
                `ttam usage --help` says how each account is read.\n"
            .into();
    }
    let entries = settled(entries);
    let t = Theme::new(Palette::Mono);
    let moment = |at| local_stamp(at, offset(at));
    let words = |segs: Vec<Seg>| segs.into_iter().map(|s| s.text).collect::<String>();
    let block = |joint: &Account<'_>| {
        // A one-shot command has seen no hour.
        let details = account_details(joint, None, at_ms, t, &moment);
        let lines = details.into_iter().map(|detail| match detail {
            Detail::Own(segs) => words(segs) + "\n",
            Detail::Cut(label, segs) => {
                format!("{label:<LABEL_W$}{}\n", folded(&words(segs)))
            }
            Detail::Field(label, text, _) if tw(&label) >= LABEL_W => {
                format!("{label}\n{:LABEL_W$}{}\n", "", folded(&text))
            }
            Detail::Field(label, text, _) => {
                format!("{label:<LABEL_W$}{}\n", folded(&text))
            }
        });
        lines.collect::<String>()
    };
    let blocks: Vec<String> = accounts(&entries, homes).iter().map(block).collect();
    blocks.join("\n")
}

/// `text` after its label, folded between two facts.
fn folded(text: &str) -> String {
    fold(text.split(" · ").map(|fact| (" · ", fact)), LABEL_W)
}

/// What is known of a Claude account's usage resets, in words, with `stamp`
/// for when the next one ends. `None` where they are not asked.
pub(in crate::ui) fn resets_text(
    account: &AccountUsage,
    at_ms: u64,
    stamp: &dyn Fn(u64) -> String,
) -> Option<String> {
    let resets = account.reset_credits.as_ref()?;
    let why = resets
        .error
        .as_deref()
        .map(|error| ("refresh failed", error))
        .or(resets.unavailable.as_deref().map(|reason| ("now", reason)));
    let Some(reading) = resets.reading else {
        return match (&resets.error, &resets.unavailable) {
            (Some(error), _) => Some(format!("unknown: {}", line_of(error))),
            (None, Some(reason)) => Some(line_of(reason)),
            _ => None,
        };
    };
    let mut facts = match reading.at(at_ms) {
        Some(0) => vec!["none available".to_owned()],
        Some(count) => {
            let end = reading.next_expires_at_ms.map(|end| {
                let left = age(end.saturating_sub(at_ms));
                format!("next expires in {left} ({})", stamp(end))
            });
            let count = format!("{count} available");
            std::iter::once(count).chain(end).collect()
        }
        None => vec![
            format!("{} available when read", reading.available),
            "one has expired since".to_owned(),
        ],
    };
    let read_ago = age(at_ms.saturating_sub(reading.observed_at_ms));
    facts.push(format!("read {read_ago} ago"));
    facts.extend(why.map(|(what, why)| format!("{what}: {}", line_of(why))));
    Some(facts.join(" · "))
}

/// Each reached limit after a state: ` · ✗ weekly limit`.
fn limit_segs(limits: &[String], t: Theme) -> Vec<Seg> {
    limits
        .iter()
        .flat_map(|text| {
            [
                seg(" · ", t.s(Role::Dim)),
                seg(format!("✗ {text}"), t.bold(Role::Red)),
            ]
        })
        .collect()
}

fn detailed_share(pct: f64) -> String {
    let text = format!("{:.1}%", pct.abs());
    match text.as_str() {
        "0.0%" if pct > 0.0 => "<0.1%".into(),
        "100.0%" if pct < 100.0 => ">99.9%".into(),
        _ => text,
    }
}

/// A share of the time as `U` says it, in whole percent. Rounding never
/// makes it none or all of the time while the window runs.
fn whole_share(share: f64) -> String {
    match format!("{:.0}", share * 100.0).as_str() {
        "0" => "under 1%".into(),
        "100" => "over 99%".into(),
        percent => format!("{percent}%"),
    }
}

/// `, +18.0% in 48m`: how much of a window was used since the reading of
/// the last hour beside it, nothing without one. Rounding makes it neither
/// nothing nor all of the window.
fn recent_use(window: &UsageWindow) -> String {
    let Some(earlier) = window.earlier else {
        return String::new();
    };
    let gained = (window.used_percent - earlier.used_percent).max(0.0);
    let said = match format!("{gained:.1}").as_str() {
        "0.0" if gained > SHARE_ERROR => "under 0.1%".into(),
        "100.0" if gained < 100.0 - SHARE_ERROR => "over 99.9%".into(),
        gained => format!("+{gained}%"),
    };
    let over = window.observed_at_ms.saturating_sub(earlier.observed_at_ms);
    format!(", {said} in {}", age(over))
}

/// A local date and time, for example `Nov 18 02:30`.
fn local_stamp(at_ms: u64, offset_s: i32) -> String {
    let seconds = (at_ms / 1000) as i64 + i64::from(offset_s);
    let Ok(at) = time::OffsetDateTime::from_unix_timestamp(seconds) else {
        return "unknown time".into();
    };
    let (month, day, hour, minute) = (at.month(), at.day(), at.hour(), at.minute());
    format!("{month:.3} {day} {hour:02}:{minute:02}")
}

#[cfg(test)]
mod tests {
    use super::super::tests::{MIN, demo, entry};
    use super::*;
    use ttam_core::demo::FROZEN_NOW_MS as NOW;

    #[test]
    fn usage_text_reserves_zero_and_full_for_the_actual_endpoints() {
        let mut rows = demo().account_usage;
        rows.truncate(1);
        for (used, display) in [
            (-0.0, "0.0%"),
            (f64::from_bits(1), "<0.1%"),
            (0.05_f64.next_down(), "<0.1%"),
            (0.05, "0.1%"),
            (0.25, "0.2%"),
            (99.95_f64.next_down(), "99.9%"),
            (99.95, ">99.9%"),
            (100.0_f64.next_down(), ">99.9%"),
            (100.0, "100.0%"),
        ] {
            rows[0].windows[0].used_percent = used;
            let text = usage_text(&rows);
            assert!(
                text.contains(&format!("5h        {display} used,")),
                "{used}: {text}"
            );
        }
    }

    /// The blocks of `rows` in UTC, in the homes of the demo.
    fn usage_text(rows: &[AccountUsage]) -> String {
        format_usage_with(rows, &demo().homes, NOW, &|_| 0)
    }

    /// A whole block, as `ttam usage` prints it: the `U` panel's lines with
    /// local times, broken between two facts where they pass 80 columns.
    #[test]
    fn usage_text_is_a_block_per_account_with_local_times() {
        let s = demo();
        let text = usage_text(&s.account_usage);
        let blocks: Vec<&str> = text.split("\n\n").collect();
        assert_eq!(blocks.len(), 4, "{text}");
        assert_eq!(
            blocks[0],
            "Claude Code  Max 20x\n\
             status    ● live\n\
             5h        6.0% used, 51% of the time passed · resets in 2h26 (Nov 11 10:56)\n\
             week      36.0% used, 61% of the time passed · resets in 2d18h (Nov 14 02:30)\n\
             Fable\n  \
               week    58.0% used, 61% of the time passed · resets in 2d18h (Nov 14 02:30)\n\
             read      2s ago (Nov 11 08:29)\n\
             source    live Claude usage service\n\
             resets    2 available · next expires in 4d6h (Nov 15 14:30) · read 40s ago\n\
             extra     12%"
        );
        // An expired window shows no stale percentage.
        assert!(
            blocks[1].contains("window restarted at") && !blocks[1].contains("88.0%"),
            "{text}"
        );
        assert!(
            blocks[1].contains(
                "\nweek      71.0% used, 41% of the time passed · resets in 4d (Nov 15 08:30)\n\
                 \x20           at its average rate runs out in 1d1h (Nov 12 "
            ),
            "{text}"
        );
        assert!(text.lines().all(|line| tw(line) <= 78), "{text}");
        assert!(text.ends_with("quota summary\n"), "{text}");
        // Each time in the offset of its own day: the clocks change in between.
        let change = NOW + 24 * 60 * MIN;
        let offset = |at| if at < change { 3600 } else { 7200 };
        let east = format_usage_with(&s.account_usage, &s.homes, NOW, &offset);
        assert!(east.contains("resets in 2h26 (Nov 11 11:56)"), "{east}");
        assert!(east.contains("resets in 2d18h (Nov 14 04:30)"), "{east}");
        assert_eq!(
            format_usage_with(&[], &[], NOW, &|_| 0),
            "No usage readings: no home was found whose account is read with these settings.\n\
             `ttam usage --help` says how each account is read.\n"
        );
    }

    /// A one-shot command that gave up on its query says so, and says nothing
    /// of it beside an answer or an error.
    #[test]
    fn usage_text_says_that_a_query_did_not_finish() {
        let unfinished = "\nerror     The live query did not finish.\n";
        let mut row = demo().account_usage.remove(1);
        row.status.refreshing = true;
        let text = usage_text(std::slice::from_ref(&row));
        assert!(text.contains(unfinished), "{text}");
        assert!(!text.contains('◌'), "nothing asks on: {text}");
        row.status.live = true;
        assert!(!usage_text(std::slice::from_ref(&row)).contains("error"));
        row.status.live = false;
        row.status.error = Some("synthetic failure".into());
        let text = usage_text(&[row]);
        assert!(text.contains("\nerror     synthetic failure\n"), "{text}");
    }

    /// The home that shows does not hide what the others say of their own
    /// reads, and of the usage resets where that differs.
    #[test]
    fn the_homes_of_one_account_keep_their_own_troubles_and_resets() {
        use ttam_core::model::{ResetCredits, Resets};
        let read = |available, read| ResetCredits {
            reading: Some(Resets {
                available,
                next_expires_at_ms: Some(NOW + 102 * 60 * MIN),
                observed_at_ms: NOW - read,
            }),
            ..ResetCredits::default()
        };
        let mut rows = [
            entry("a", Some(9 * MIN)),
            entry("b", Some(MIN)),
            entry("c", None),
        ];
        for row in &mut rows {
            row.same_account = Some("codex:a".into());
        }
        rows[0].status.error = Some("turned away".into());
        rows[0].status.retry_at_ms = Some(NOW + 2 * MIN);
        rows[0].reset_credits = Some(read(2, 40_000));
        rows[2].status.refreshing = true;
        let said = |rows: &[AccountUsage], part: &str| {
            let text = usage_text(rows) + "\n";
            assert!(text.contains(part), "{part}\n{text}");
            assert!(text.lines().all(|line| tw(line) <= 78), "{text}");
        };
        said(
            &rows,
            " · invented a\n\
             \x20           turned away TTAM may ask again from Nov 11 08:32, in 2m.\n\
             \x20           resets: 2 available · next expires in 4d6h (Nov 15 14:30)\n\
             \x20           read 40s ago\n",
        );
        said(
            &rows,
            "c · ! failed · invented c · The live query did not finish.\n",
        );
        // Another answer in the home shown, with a reason or an error.
        rows[1].reset_credits = Some(ResetCredits {
            unavailable: Some("not eligible".into()),
            ..ResetCredits::default()
        });
        said(&rows, "\nresets    not eligible\n");
        said(&rows, "  resets: 2 available · next expires in 4d6h ");
        rows.swap(0, 1);
        said(&rows, "\nresets    not eligible\n");
        rows.swap(0, 1);
        rows[1].reset_credits = Some(read(1, 50_000));
        rows[0].reset_credits = Some(ResetCredits {
            error: Some("no answer".into()),
            ..ResetCredits::default()
        });
        said(&rows, "\nresets    1 available · next expires in 4d6h ");
        said(&rows, "  resets: unknown: no answer\n");
        // One answer is said once.
        rows[0].reset_credits = Some(read(1, 70_000));
        assert_eq!(usage_text(&rows).matches("1 available").count(), 1);
        // A note beside a home's reading only describes it.
        rows[0].status = Default::default();
        rows[0].note = Some("Synthetic note.".into());
        assert!(!usage_text(&rows).contains("Synthetic note."));
        rows[0].observed_at_ms = None;
        rows[0].windows.clear();
        said(&rows, " · Synthetic note.\n");
        // The home shown says its own error once, above the homes.
        rows[1].status.error = Some("interrupted".into());
        said(&rows, "\nerror     interrupted\n");
        assert_eq!(usage_text(&rows).matches("interrupted").count(), 1);
    }

    #[test]
    fn local_stamps_are_civil_dates() {
        assert_eq!(local_stamp(0, 0), "Jan 1 00:00");
        assert_eq!(local_stamp(1_794_969_000_000, 0), "Nov 18 02:30");
        assert_eq!(local_stamp(1_794_969_000_000, -3 * 3600), "Nov 17 23:30");
        assert_eq!(local_stamp(1_709_251_140_000, 0), "Feb 29 23:59");
        assert_eq!(local_stamp(1_709_251_140_000, 60), "Mar 1 00:00");
    }
}
