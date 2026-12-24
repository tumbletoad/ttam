//! What a group line of AGENTS says of its home's account.

use super::{
    Account, State, WindowState, account_name, limit_label, own_limit, period_text, reached_reason,
    scope_of, usage_share, window_lag, window_state,
};
use crate::ui::{
    table::severity,
    text::{Seg, age, seg, truncate, tw, width_of},
    theme::{Role, Theme},
};
use ratatui::style::Style;
use ttam_core::model::{AccountUsage, UsageWindow, WindowKind, same_scope};

/// Which parts of the usage a group line keeps: a short line gives them up
/// in this order, then the label narrows to `slot` cells, and last the
/// heading gives up its session count and the gaps narrow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ui) struct Form {
    pub(in crate::ui) sessions: bool,
    pub(in crate::ui) subagents: bool,
    pub(in crate::ui) long_cue: bool,
    pub(in crate::ui) full_state: bool,
    pub(in crate::ui) reset: bool,
    pub(in crate::ui) slot: usize,
    pub(in crate::ui) tight: bool,
}

/// What a group line says of its home's account: the main limit, the
/// state, the other reached limits and the account's other homes.
pub(in crate::ui) struct GroupUsage {
    /// The main limit's label, and whether that limit is reached.
    pub(in crate::ui) label: Option<(bool, String)>,
    /// The share in four cells, and the time to the reset in five.
    pub(in crate::ui) share: Seg,
    pub(in crate::ui) reset: Seg,
    /// The state in full and compact words.
    pub(in crate::ui) state: [Vec<Seg>; 2],
    /// `✗ 5h +1`: the other reached limits.
    pub(in crate::ui) note: Vec<Seg>,
    warning: Option<AccountWarning>,
    others: Vec<String>,
}

struct AccountWarning {
    badge: Seg,
    /// State segments to keep beside the badge, including any query mark.
    keep: usize,
}

/// The main limit of an account: the window its group lines show. It goes by
/// which windows the reading has, never by their shares: the week, then the
/// month, then any other period, then five hours, the account-wide window
/// before a scoped one, and among scoped ones the provider's first.
fn main_window(entry: &AccountUsage) -> Option<&UsageWindow> {
    let rank = |window: &UsageWindow| match window.kind {
        WindowKind::Weekly => 0,
        WindowKind::Monthly => 1,
        WindowKind::Other => 2,
        WindowKind::Session => 3,
    };
    entry.windows.iter().min_by_key(|window| {
        let other = window.kind == WindowKind::Other;
        (
            rank(window),
            window.scope.is_some(),
            other.then(|| window.period()),
        )
    })
}

// Keep part of the model family when “week · Fable” would read “week ·…”.
fn group_label(label: &str, width: usize) -> String {
    if tw(label) > width
        && let Some((period, family)) = label.rsplit_once(" · ")
    {
        let short = match period {
            "week" => "wk",
            "month" => "mo",
            other => other,
        };
        return truncate(&format!("{short}·{family}"), width);
    }
    truncate(label, width)
}

impl GroupUsage {
    pub(in crate::ui) fn of(account: &Account<'_>, home_id: &str, at_ms: u64, t: Theme) -> Self {
        let entry = account.entry();
        let main = main_window(entry);
        let reached = main.is_some_and(|window| reached_reason(window, at_ms).is_some());
        let blank = |cells: usize| seg(" ".repeat(cells), Style::default());
        let (share, reset) = match window_state(main, at_ms) {
            WindowState::Missing => (blank(4), blank(5)),
            WindowState::Invalid => (seg("   ?", t.s(Role::Dim)), blank(5)),
            WindowState::Reset => (
                seg("   –", t.s(Role::Shade)),
                seg("reset", t.s(Role::Shade)),
            ),
            WindowState::Used(pct, reset_in) => {
                let role = severity(pct / 100.0);
                let style = if reached { t.bold(role) } else { t.s(role) };
                let reset = reset_in.map(age).unwrap_or_default();
                (
                    seg(format!("{:>4}", usage_share(pct)), style),
                    seg(format!("{reset:<5}"), t.s(Role::Dim)),
                )
            }
        };
        // A main limit read well before the reading is as old as itself,
        // also where it is reached.
        let (state, read_at) = match main.and_then(|window| window_lag(entry, window)) {
            Some(at) => (State::Cached, Some(at)),
            None => (account.state(), entry.observed_at_ms),
        };
        let read_ms = read_at.map(|at| at_ms.saturating_sub(at));
        let asking = account.asking();
        let state = [true, false].map(|full| {
            let mut segs = Vec::new();
            if asking {
                segs.push(seg("◌ ", t.s(Role::Dim)));
            }
            segs.extend(state.segs(read_ms, full, t));
            segs
        });
        let mut limits: Vec<String> = Vec::new();
        let others = entry
            .windows
            .iter()
            .filter(|window| !main.is_some_and(|main| std::ptr::eq(main, *window)))
            .filter(|window| reached_reason(window, at_ms).is_some())
            .map(|window| scope_of(window).unwrap_or_else(|| period_text(entry, window)));
        for name in others {
            if !limits
                .iter()
                .any(|known| same_scope(Some(known), Some(&name)))
            {
                limits.push(name);
            }
        }
        let warning = if own_limit(entry).is_some() {
            // A lone warning may need the space after the state mark.
            // With several limits, keep the age for context too.
            let (badge, keep) = if limits.is_empty() {
                (" ✗acct".to_owned(), 1 + usize::from(asking))
            } else {
                (format!(" ✗acct+{}", limits.len()), state[1].len())
            };
            limits.insert(0, "account".to_owned());
            Some(AccountWarning {
                badge: seg(badge, t.bold(Role::Red)),
                keep,
            })
        } else {
            None
        };
        let mut note = Vec::new();
        if let Some(first) = limits.first() {
            note.push(seg(format!("✗ {first}"), t.bold(Role::Red)));
            if limits.len() > 1 {
                note.push(seg(format!(" +{}", limits.len() - 1), t.s(Role::Dim)));
            }
        }
        Self {
            label: main.map(|window| (reached, limit_label(entry, window))),
            share,
            reset,
            state,
            note,
            warning,
            others: account
                .homes
                .iter()
                .filter(|(home, _)| home.home_id != home_id)
                .map(|(home, _)| account_name(home))
                .collect(),
        }
    }

    pub(in crate::ui) fn account_limited(&self) -> bool {
        self.warning.is_some()
    }

    /// The cells the mark and the label take whole.
    pub(in crate::ui) fn label_width(&self) -> usize {
        self.label
            .as_ref()
            .map_or(0, |(reached, label)| 2 * usize::from(*reached) + tw(label))
    }

    /// `✗ week 58% 2d3h  ● 18s  ✗ 5h  also codex-ci`, with the mark and the
    /// label right-aligned in `form.slot` cells. A slot of no cells, where no
    /// line has a main limit, leaves out the blank share and reset too.
    pub(in crate::ui) fn segs(&self, form: Form, t: Theme, available: usize) -> Vec<Seg> {
        let mut segs = Vec::new();
        let gap = if form.tight { " " } else { "  " };
        let (mark, label) = match &self.label {
            Some((reached, label)) => {
                let mark = if *reached { "✗ " } else { "" };
                let width = form.slot.saturating_sub(tw(mark));
                (mark, group_label(label, width))
            }
            None => ("", String::new()),
        };
        let pad = form.slot.saturating_sub(tw(mark) + tw(&label));
        if pad > 0 {
            segs.push(seg(" ".repeat(pad), Style::default()));
        }
        if !mark.is_empty() {
            segs.push(seg(mark, t.bold(Role::Red)));
        }
        if !label.is_empty() {
            segs.push(seg(label, t.s(Role::Dim)));
        }
        if form.slot > 0 {
            segs.push(seg(" ", Style::default()));
            segs.push(self.share.clone());
            if form.reset {
                segs.push(seg(" ", Style::default()));
                segs.push(self.reset.clone());
            }
            segs.push(seg(gap, Style::default()));
        }
        let before_state = segs.len();
        segs.extend(self.state[usize::from(!form.full_state)].iter().cloned());
        // Join the mark to its word or age on a tight line: “●0m”.
        if form.tight
            && let Some(part) = segs[before_state..]
                .iter_mut()
                .find(|p| p.text.starts_with(' '))
        {
            part.text.remove(0);
        }
        let before_note = segs.len();
        if !self.note.is_empty() {
            segs.push(seg(gap, Style::default()));
            segs.extend(self.note.iter().cloned());
        }
        let after_note = segs.len();
        if let Some(cue) = self.cue(form.long_cue) {
            segs.push(seg(gap, Style::default()));
            segs.push(seg(cue, t.s(Role::Dim)));
        }
        if form.tight
            && let Some(warning) = &self.warning
            && width_of(&segs) > available
        {
            segs.splice(before_note..after_note, [warning.badge.clone()]);
            if width_of(&segs) > available {
                segs.drain(before_state + warning.keep..before_note);
            }
        }
        segs
    }

    /// The account's other homes: `also codex-ci +1` in `long` words, else
    /// `+2`.
    pub(in crate::ui) fn cue(&self, long: bool) -> Option<String> {
        let first = self.others.first()?;
        Some(match (long, self.others.len()) {
            (true, 1) => format!("also {first}"),
            (true, n) => format!("also {first} +{}", n - 1),
            (false, n) => format!("+{n}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::accounts;
    use super::super::tests::{MIN, entry, home, limits, words};
    use super::*;
    use crate::ui::theme::Palette;
    use ttam_core::demo::FROZEN_NOW_MS as NOW;
    use ttam_core::model::HomeInfo;

    /// A group line's usage in the fullest form, with the label's slot six
    /// cells wide.
    fn group_text(entries: &[AccountUsage], homes: &[HomeInfo], at: usize) -> String {
        let t = Theme::new(Palette::Dark);
        let id = &entries[at].home_id;
        let all = accounts(entries, homes);
        let account = all
            .iter()
            .find(|a| a.homes.iter().any(|(e, _)| &e.home_id == id))
            .unwrap();
        let form = Form {
            sessions: true,
            subagents: true,
            long_cue: true,
            full_state: true,
            reset: true,
            slot: 6,
            tight: false,
        };
        words(GroupUsage::of(account, id, NOW, t).segs(form, t, usize::MAX))
    }

    /// The main limit, its reset and the account's state, and what stands
    /// in for a figure that cannot be shown.
    #[test]
    fn a_group_line_says_the_main_limit_and_the_state() {
        let live = {
            let mut row = entry("work", Some(18_000));
            row.status.live = true;
            row
        };
        let refused = {
            let mut row = entry("work", Some(6 * MIN));
            row.status.retry_at_ms = Some(NOW + MIN);
            row
        };
        let unread = {
            let mut row = entry("work", None);
            row.windows.clear();
            row
        };
        let reset = {
            let mut row = entry("work", Some(14 * MIN));
            row.windows[1].resets_at_ms = Some(NOW - MIN);
            row
        };
        let invalid = {
            let mut row = entry("work", Some(14 * MIN));
            row.windows[1].used_percent = f64::NAN;
            row
        };
        for (row, text) in [
            (live, "  week  40% 2d2h   ● 0m"),
            (
                entry("work", Some(14 * MIN)),
                "  week  40% 2d2h   ○ cached 14m",
            ),
            (refused, "  week  40% 2d2h   ! refused · cached 6m"),
            // The state stands where the others' states stand.
            (unread.clone(), "                   — not read"),
            (reset, "  week    – reset  ○ cached 14m"),
            (invalid, "  week    ?        ○ cached 14m"),
        ] {
            assert_eq!(group_text(&[row], &[], 0), text);
        }
        // Where no line has a main limit, the state follows the heading.
        let t = Theme::new(Palette::Dark);
        let unread = [unread];
        let all = accounts(&unread, &[]);
        let usage = GroupUsage::of(&all[0], &unread[0].home_id, NOW, t);
        let form = Form {
            sessions: true,
            subagents: true,
            long_cue: true,
            full_state: true,
            reset: true,
            slot: 0,
            tight: false,
        };
        assert_eq!(words(usage.segs(form, t, usize::MAX)), "— not read");
    }

    /// The main limit keeps its mark. Among other reached limits, the
    /// account comes first and each scope counts once.
    #[test]
    fn a_group_line_marks_its_reached_limits() {
        let mut row = entry("work", Some(MIN));
        row.windows[1].limited = Some("weekly_limit".into());
        assert_eq!(
            group_text(&[row.clone()], &[], 0),
            "✗ week  40% 2d2h   ○ cached 1m"
        );
        row.windows[1].limited = None;
        row.windows[0].limited = Some("primary".into());
        assert_eq!(
            group_text(&[row.clone()], &[], 0),
            "  week  40% 2d2h   ○ cached 1m  ✗ 5h"
        );
        let scoped =
            |used| ttam_core::demo::window(Some("Fable"), used, 300, Some(NOW + MIN), NOW - MIN);
        let (mut five, mut week) = (scoped(100.0), scoped(100.0));
        five.limited = Some("five_hour".into());
        week.window_minutes = Some(10_080);
        week.kind = WindowKind::Weekly;
        week.limited = Some("weekly".into());
        week.scope = Some("FABLE".into());
        row.windows.extend([five, week]);
        assert_eq!(
            group_text(&[row.clone()], &[], 0),
            "  week  40% 2d2h   ○ cached 1m  ✗ 5h +1"
        );
        row.status.limited = Some("credits_exhausted".into());
        assert_eq!(
            group_text(&[row], &[], 0),
            "  week  40% 2d2h   ○ cached 1m  ✗ account +2"
        );
    }

    /// A main limit read five minutes or more before the reading says its
    /// own age, as cached.
    #[test]
    fn an_older_main_limit_reads_as_cached_with_its_age() {
        let mut row = entry("work", Some(2_000));
        row.status.live = true;
        row.windows[1].observed_at_ms = NOW - 2_000 - 10 * MIN;
        assert_eq!(
            group_text(&[row.clone()], &[], 0),
            "  week  40% 2d2h   ○ cached 10m"
        );
        // A reached limit keeps its mark and still says its own age.
        row.windows[1].limited = Some("weekly_limit".into());
        assert_eq!(
            group_text(&[row.clone()], &[], 0),
            "✗ week  40% 2d2h   ○ cached 10m"
        );
        row.windows[1].limited = None;
        row.windows[1].observed_at_ms = NOW - 2_000 - 4 * MIN;
        assert_eq!(group_text(&[row], &[], 0), "  week  40% 2d2h   ● 0m");
    }

    /// Every home of one account shows the account's figures, read last,
    /// and names the others.
    #[test]
    fn the_homes_of_one_account_show_the_same_usage_and_name_each_other() {
        let mut rows = vec![
            entry("codex-a", Some(9 * MIN)),
            entry("codex-b", Some(MIN)),
            entry("codex-c", None),
        ];
        rows[1].windows[1].used_percent = 55.0;
        for row in &mut rows {
            row.same_account = Some("codex:codex-a".into());
        }
        let homes: Vec<_> = rows.iter().map(|row| home(row, Some(true))).collect();
        let figures = "  week  55% 2d2h   ○ cached 1m  ";
        assert_eq!(
            group_text(&rows, &homes, 0),
            format!("{figures}also codex-b +1")
        );
        assert_eq!(
            group_text(&rows, &homes, 1),
            format!("{figures}also codex-a +1")
        );
        assert_eq!(
            group_text(&rows[..2], &homes, 1),
            format!("{figures}also codex-a")
        );
        let t = Theme::new(Palette::Dark);
        let all = accounts(&rows, &homes);
        let short = Form {
            sessions: false,
            subagents: false,
            long_cue: false,
            full_state: false,
            reset: false,
            slot: 4,
            tight: false,
        };
        let usage = GroupUsage::of(&all[0], "codex:codex-c", NOW, t);
        assert_eq!(
            words(usage.segs(short, t, usize::MAX)),
            "week  55%  ○ 1m  +2"
        );
    }

    #[test]
    fn a_matching_period_cannot_transfer_an_account_limit_to_a_window() {
        let mut row = entry("work", Some(MIN));
        row.status.limited = Some("weekly_limit".into());
        row.windows[1].observed_at_ms = NOW - 30 * MIN;
        let group = group_text(&[row.clone()], &[], 0);
        assert!(
            group.contains("✗ account") && !group.starts_with("✗"),
            "{group}"
        );
        row.windows[1].limited = Some("independent_window_reason".into());
        assert_eq!(limits(&row), ["independent window reason", "weekly limit"]);
        row.windows[1].resets_at_ms = Some(NOW);
        assert_eq!(limits(&row), ["weekly limit"]);
    }

    /// The window a group line shows of each provider's shape: chosen by
    /// which windows the reading has, never by their shares.
    #[test]
    fn the_main_limit_goes_by_the_windows_a_reading_has() {
        let w = |scope: Option<&str>, minutes: u64, used: f64| {
            ttam_core::demo::window(scope, used, minutes, Some(NOW + 60 * MIN), NOW)
        };
        let other = |scope: Option<&str>, label: &str, minutes: u64| UsageWindow {
            kind: WindowKind::Other,
            label: Some(label.into()),
            ..w(scope, minutes, 10.0)
        };
        let main = |windows: Vec<UsageWindow>| {
            let mut row = entry("work", Some(0));
            row.windows = windows;
            main_window(&row).map(|window| limit_label(&row, window))
        };
        let cases: [(&str, Vec<UsageWindow>, Option<&str>); 9] = [
            (
                "Claude: the account's week over a fuller five hours and a scoped week",
                vec![
                    w(None, 300, 99.0),
                    w(None, 10_080, 1.0),
                    w(Some("Fable"), 10_080, 90.0),
                ],
                Some("week"),
            ),
            (
                "Codex with credits",
                vec![w(None, 300, 10.0), w(None, 10_080, 40.0)],
                Some("week"),
            ),
            (
                "Antigravity, scoped only: the provider's first week",
                vec![
                    w(Some("Gemini Models"), 300, 15.0),
                    w(Some("Claude and GPT"), 10_080, 80.0),
                    w(Some("Gemini Models"), 10_080, 30.0),
                ],
                Some("week · Claude"),
            ),
            (
                "Cursor: the plan's month over its parts",
                vec![w(Some("Auto"), 43_200, 52.0), w(None, 43_200, 34.0)],
                Some("month"),
            ),
            (
                "a monthly part alone",
                vec![w(Some("Auto"), 43_200, 52.0)],
                Some("month · Auto"),
            ),
            (
                "another period: the account's before a scoped one",
                vec![
                    other(Some("Pro"), "Quota", 1440),
                    other(None, "Daily", 1440),
                ],
                Some("Daily"),
            ),
            ("five hours alone", vec![w(None, 300, 10.0)], Some("5h")),
            (
                "scoped five hours alone",
                vec![w(Some("Pro"), 300, 10.0)],
                Some("5h · Pro"),
            ),
            ("no window", vec![], None),
        ];
        for (shape, windows, label) in cases {
            assert_eq!(main(windows).as_deref(), label, "{shape}");
        }
    }
}
