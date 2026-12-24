//! What the views say about an account's plan usage: the names of accounts,
//! homes, periods and windows, a window's state, the plan's name, a reached
//! limit, credits, extra usage and resets, the reading's status, the lines of
//! the `U` panel and the text of `ttam usage`. PLAN's blocks
//! ([`super::blocks`]) and the AGENTS group lines lay these out; keeping the
//! words apart lets the layout change without touching them.

use super::{
    ViewContext,
    detect::local_offset_seconds,
    session::{LABEL_W, field, wrapped_field},
    table::severity,
    text::{
        Align, Seg, age, clean, fit, grouped_digits, seg, tokens, truncate, tw, whole_percent,
        width_of,
    },
    theme::{Palette, Role, Theme},
    timeline::Together,
    tree,
    view::View,
};
use ratatui::{
    style::Style,
    text::{Line, Span},
};
use ttam_core::model::{
    AccountUsage, HomeInfo, HomeOutput, Period, Provider, SHARE_ERROR, Snapshot, Unusable,
    UsageWindow, WindowKind, same_scope,
};

/// An account's name: the product for the default home, and the home's
/// label for any other, after the provider unless the label begins with it
/// (`codex-work`, `claude-2`). Labels are unique only within a provider, and
/// plain text has no colour to tell `Claude · work` from `Antigravity · work`.
/// Only the default home has a label that reads as the default: where
/// labels are given or made, no other home gets one.
pub(super) fn account_name(account: &AccountUsage) -> String {
    home_name(account.provider, &account.profile)
}

/// A home's name in the views: the product alone for the default home.
fn home_name(provider: Provider, label: &str) -> String {
    if provider.is_default_label(label) {
        return provider.spec().product.into();
    }
    let label = clean(label.trim());
    if provider.label_rest(&label) == label {
        format!("{} · {label}", provider.label())
    } else {
        label
    }
}

/// A diagnostic's source as the views name it: a home's source
/// (`codex:codex-work`) by the home's name.
pub(super) fn source_name(source: &str) -> String {
    source
        .split_once(':')
        .and_then(|(id, label)| Some(home_name(Provider::from_id(id)?, label)))
        .unwrap_or_else(|| clean(source))
}

pub(super) fn tier_label(plan: Option<&str>) -> String {
    let Some(plan) = plan.map(str::trim).filter(|p| !p.is_empty()) else {
        return "—".into();
    };
    let lower = plan.to_lowercase();
    match lower.as_str() {
        "prolite" | "pro_lite" | "pro-lite" => "Pro Lite".into(),
        "plus" | "pro" | "team" | "business" | "enterprise" | "free" | "edu" | "max" => {
            let mut chars = plan.chars();
            chars
                .next()
                .map(|c| c.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase())
                .unwrap_or_default()
        }
        _ => clean(plan),
    }
}

/// A usage column is a period: session and weekly windows of any length
/// share 5H and WEEK, and each other period has its own. Its name in text:
/// `5h`, `week`, `month`, or the label of a period of kind other, else its
/// length.
pub(super) fn period_name(period: &Period) -> String {
    match period.kind {
        WindowKind::Session => "5h".into(),
        WindowKind::Weekly => "week".into(),
        WindowKind::Monthly => "month".into(),
        WindowKind::Other => period
            .label
            .as_deref()
            .map(|label| clean(label.trim()))
            .filter(|label| !label.is_empty())
            .or_else(|| period.minutes.filter(|&m| m > 0).map(window_label))
            .unwrap_or_else(|| "other".into()),
    }
}

/// The period's name, followed by the length when another of `peers` has
/// the same name, so the two read apart.
pub(super) fn period_name_among(period: &Period, peers: &[Period]) -> String {
    let name = period_name(period);
    let length = period
        .minutes
        .filter(|&m| m > 0)
        .map(window_label)
        .filter(|length| *length != name);
    match length {
        Some(length) if peers.iter().any(|p| p != period && period_name(p) == name) => {
            format!("{name} {length}")
        }
        _ => name,
    }
}

/// The length a window in the period's column has unless its cell says
/// another.
fn usual_minutes(period: &Period) -> Option<u64> {
    match period.kind {
        WindowKind::Session => Some(300),
        WindowKind::Weekly => Some(10_080),
        WindowKind::Monthly | WindowKind::Other => None,
    }
}

/// A session or weekly window's length when it is not the column's usual
/// one, which its cell then shows.
pub(super) fn odd_length(window: &UsageWindow) -> Option<String> {
    let usual = usual_minutes(&window.period())?;
    window
        .window_minutes
        .filter(|&m| m != 0 && m != usual)
        .map(window_label)
}

/// A window's period in text: its odd length, else its period's name among
/// the other periods of its scope.
pub(super) fn period_text(account: &AccountUsage, window: &UsageWindow) -> String {
    odd_length(window).unwrap_or_else(|| {
        let peers: Vec<Period> = windows_of(account, window.scope.as_deref())
            .map(UsageWindow::period)
            .collect();
        period_name_among(&window.period(), &peers)
    })
}

pub(super) fn scope_of(window: &UsageWindow) -> Option<String> {
    window.scope.as_deref().map(|scope| clean(scope.trim()))
}

/// The scopes of an account's windows, first seen first, one per scope.
pub(super) fn scopes(account: &AccountUsage) -> Vec<String> {
    let mut scopes: Vec<String> = Vec::new();
    for scope in account.windows.iter().filter_map(scope_of) {
        if !scopes.iter().any(|s| same_scope(Some(s), Some(&scope))) {
            scopes.push(scope);
        }
    }
    scopes
}

/// The windows of one scope, or the account-wide ones for `None`.
pub(super) fn windows_of<'a>(
    account: &'a AccountUsage,
    scope: Option<&str>,
) -> impl Iterator<Item = &'a UsageWindow> {
    let scope = scope.map(str::to_owned);
    account
        .windows
        .iter()
        .filter(move |window| same_scope(scope_of(window).as_deref(), scope.as_deref()))
}

pub(super) fn window_for<'a>(
    account: &'a AccountUsage,
    scope: Option<&str>,
    period: &Period,
) -> Option<&'a UsageWindow> {
    windows_of(account, scope).find(|window| window.period() == *period)
}

/// The account-wide window of a kind.
#[cfg(test)]
pub(super) fn own(account: &AccountUsage, kind: WindowKind) -> Option<&UsageWindow> {
    account
        .windows
        .iter()
        .find(|w| w.scope.is_none() && w.kind == kind)
}

/// The account-wide periods an account shows. Claude and Codex accounts
/// have a five-hour and a weekly window, so both show, as unknown when one
/// is missing, unless the account has only windows of other periods or
/// scoped ones. Any other account-wide period shows when it is there.
pub(super) fn own_periods(account: &AccountUsage) -> Vec<Period> {
    let own: Vec<Period> = windows_of(account, None).map(UsageWindow::period).collect();
    let account_wide = match account.provider {
        Provider::Claude | Provider::Codex => true,
        // Each of its windows belongs to a model family.
        Provider::Antigravity => false,
        // Its plan has one monthly cycle and no shorter limit.
        Provider::Cursor => false,
        // Its plan has one period, which its answer names.
        Provider::Grok => false,
    };
    let usual = account_wide
        && (account.windows.is_empty()
            || own
                .iter()
                .any(|p| matches!(p.kind, WindowKind::Session | WindowKind::Weekly)));
    let mut periods = if usual {
        vec![Period::SESSION, Period::WEEK]
    } else {
        Vec::new()
    };
    for period in own {
        if !periods.contains(&period) {
            periods.push(period);
        }
    }
    periods.sort();
    periods
}

pub(super) enum WindowState {
    Missing,
    Invalid,
    /// The window restarted after the reading; the old figure no longer applies.
    Reset,
    Used(f64, Option<u64>),
}

pub(super) fn window_state(window: Option<&UsageWindow>, at_ms: u64) -> WindowState {
    let Some(window) = window else {
        return WindowState::Missing;
    };
    if !window.used_percent.is_finite() || !(0.0..=100.0).contains(&window.used_percent) {
        return WindowState::Invalid;
    }
    if !window.current(at_ms) {
        return WindowState::Reset;
    }
    WindowState::Used(window.used_percent, window.resets_at_ms.map(|r| r - at_ms))
}

/// Keep whole percentages within the four cells shared by PLAN and the
/// group line, without rounding away the last fraction of a window.
pub(super) fn usage_share(pct: f64) -> String {
    whole_percent(pct.round_ties_even() as u128, pct > 0.0 && pct < 100.0)
}

fn detailed_share(pct: f64) -> String {
    let text = format!("{:.1}%", pct.abs());
    match text.as_str() {
        "0.0%" if pct > 0.0 => "<0.1%".into(),
        "100.0%" if pct < 100.0 => ">99.9%".into(),
        _ => text,
    }
}

fn window_label(minutes: u64) -> String {
    match minutes {
        0 => String::new(),
        m if m % 10_080 == 0 => format!("{}w", m / 10_080),
        m if m % 1440 == 0 => format!("{}d", m / 1440),
        m if m % 60 == 0 => format!("{}h", m / 60),
        m => format!("{m}m"),
    }
}

pub(super) fn limit_text(reason: &str) -> String {
    let reason = clean(reason.trim());
    match Period::named_by(&reason) {
        Some(period) if period == Period::WEEK => "weekly limit".into(),
        Some(_) => "5h limit".into(),
        None if reason.is_empty() => "limit reached".into(),
        None => reason.replace('_', " "),
    }
}

/// A credit balance for display. A number is rounded to a whole number,
/// half away from zero, with thousands separators when it has more than four
/// digits: `53137.25257` → `53,137`, `1200.5` → `1201`, `2.5e16` →
/// `25,000,000,000,000,000`. Rounding works on the written digits, so a
/// balance of any length keeps every digit. Anything else, and an exponent
/// beyond ±1000, is shown as the provider wrote it. The JSON output keeps the
/// exact value.
pub(super) fn credit_balance(text: &str) -> String {
    let raw = text.trim();
    let (negative, body) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw.strip_prefix('+').unwrap_or(raw)),
    };
    let (mantissa, exponent) = match body.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (body, None),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if (int.is_empty() && frac.is_empty()) || !digits(int) || !digits(frac) {
        return clean(raw);
    }
    let shift: i64 = match exponent {
        None => 0,
        Some(exponent) => {
            // `parse` fails on an exponent that does not fit, and the range
            // check needs no negation, so no exponent can overflow.
            let unsigned = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
            match exponent.parse::<i64>() {
                Ok(shift)
                    if !unsigned.is_empty()
                        && digits(unsigned)
                        && (-1000..=1000).contains(&shift) =>
                {
                    shift
                }
                _ => return clean(raw),
            }
        }
    };
    // Move the decimal point by the exponent: the whole part, and the first
    // digit after the point, which decides the rounding.
    let all: Vec<u8> = int.bytes().chain(frac.bytes()).collect();
    let point = int.len() as i64 + shift;
    let (mut whole, next) = if point <= 0 {
        let next = if point == 0 {
            all.first().copied()
        } else {
            None
        };
        (vec![b'0'], next)
    } else {
        let point = point as usize;
        let mut whole: Vec<u8> = all.iter().copied().take(point).collect();
        whole.resize(point, b'0');
        (whole, all.get(point).copied())
    };
    if next.is_some_and(|b| b >= b'5') {
        let mut index = whole.len();
        loop {
            if index == 0 {
                whole.insert(0, b'1');
                break;
            }
            index -= 1;
            if whole[index] == b'9' {
                whole[index] = b'0';
            } else {
                whole[index] += 1;
                break;
            }
        }
    }
    let first = whole
        .iter()
        .position(|&b| b != b'0')
        .unwrap_or(whole.len() - 1);
    let whole = String::from_utf8(whole[first..].to_vec()).unwrap_or_default();
    let grouped = grouped_digits(&whole);
    if !negative || whole == "0" {
        grouped
    } else {
        format!("-{grouped}")
    }
}

/// What an unusable sign-in's state says on one line.
pub(super) fn unusable_text(account: &AccountUsage, why: Unusable) -> String {
    // The reason is in the note beside a reading, else in place of one.
    let reason = account
        .status
        .unavailable
        .as_deref()
        .or(account.note.as_deref());
    match why {
        Unusable::Expired => clean(&ttam_core::token_usage::expired_clause(reason)),
        Unusable::Unnamed => "sign-in names no account, so it is not asked".into(),
        Unusable::NotReadHere | Unusable::Overridden => {
            clean(reason.unwrap_or(NOT_READ_HERE).trim())
        }
    }
}

/// What a sign-in TTAM does not read says without the provider's own words.
const NOT_READ_HERE: &str = "The sign-in may be kept where TTAM does not read it.";

/// The state of a home's reading: the first that holds, in this order.
/// Live outranks a problem of TTAM's own request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum State {
    Live,
    /// The pass could not look at the home.
    Unseen,
    /// A refusal of the provider's service holds the home.
    Refused,
    Failed,
    Unusable(Unusable),
    Cached,
    /// The account has no plan usage to read. A calm state.
    NoPlan,
    Asking,
    NotRead,
}

impl State {
    pub(super) fn of(entry: &AccountUsage, homes: &[HomeInfo]) -> Self {
        let status = &entry.status;
        let unseen = homes
            .iter()
            .any(|home| home.id == entry.home_id && home.present.is_none());
        if status.live {
            Self::Live
        } else if unseen {
            Self::Unseen
        } else if status.retry_at_ms.is_some() {
            Self::Refused
        } else if status.error.is_some() {
            Self::Failed
        } else if let Some(why) = status.unusable {
            Self::Unusable(why)
        } else if entry.observed_at_ms.is_some() {
            Self::Cached
        } else if status.unavailable.is_some() {
            Self::NoPlan
        } else if status.refreshing {
            Self::Asking
        } else {
            Self::NotRead
        }
    }

    /// The state's mark and role, and its word in full and compact.
    pub(super) fn words(self) -> (&'static str, Role, &'static str, &'static str) {
        match self {
            Self::Live => ("●", Role::Green, "live", "live"),
            Self::Unseen => ("!", Role::Yellow, "unseen", "unseen"),
            Self::Refused => ("!", Role::Yellow, "refused", "refused"),
            Self::Failed => ("!", Role::Yellow, "failed", "failed"),
            Self::Unusable(Unusable::Expired) => ("⊘", Role::Dim, "expired", "expired"),
            Self::Unusable(Unusable::Unnamed) => ("⊘", Role::Dim, "no account", "no account"),
            Self::Unusable(Unusable::NotReadHere) => {
                ("⊘", Role::Dim, "sign-in not read", "not read")
            }
            Self::Unusable(Unusable::Overridden) => {
                ("⊘", Role::Dim, "account not shown", "not shown")
            }
            Self::Cached => ("○", Role::Dim, "cached", ""),
            Self::NoPlan => ("⊘", Role::Dim, "no plan usage", "no plan"),
            Self::Asking => ("◌", Role::Dim, "asking", "asking"),
            Self::NotRead => ("—", Role::Shade, "not read", "not read"),
        }
    }

    /// The state in `full` or compact words, with the age of the reading
    /// where it has one: `● 0m`, `○ cached 14m`, `! failed · cached 9m`.
    pub(super) fn segs(self, read_ms: Option<u64>, full: bool, t: Theme) -> Vec<Seg> {
        let (mark, role, long, short) = self.words();
        let word = if full { long } else { short };
        let mut segs = vec![seg(mark, t.s(role))];
        if !word.is_empty() && !(self == Self::Live && read_ms.is_some()) {
            segs.push(seg(format!(" {word}"), t.s(role)));
        }
        if let Some(ms) = read_ms {
            let lead = match self {
                Self::Live | Self::Cached => " ",
                _ if full => " · cached ",
                _ => " ",
            };
            segs.push(seg(format!("{lead}{}", read_age(ms)), t.s(Role::Dim)));
        }
        segs
    }
}

/// A reading's age beside its state, in whole minutes: a ticking second
/// draws the eye to what has not changed.
pub(super) fn read_age(ms: u64) -> String {
    if ms < 60_000 { "0m".into() } else { age(ms) }
}

/// One account: its homes in listed order, each with its own state. It
/// shows, whole, the entry of the home read most recently.
pub(super) struct Account<'a> {
    pub(super) homes: Vec<(&'a AccountUsage, State)>,
    shown: usize,
}

impl<'a> Account<'a> {
    pub(super) fn entry(&self) -> &'a AccountUsage {
        self.homes[self.shown].0
    }

    pub(super) fn state(&self) -> State {
        self.homes[self.shown].1
    }

    /// The state in full words, with the age of a reading that is not live.
    pub(super) fn said(&self, at_ms: u64, t: Theme) -> Vec<Seg> {
        let read_at = self.entry().observed_at_ms;
        let read_at = read_at.filter(|_| self.state() != State::Live);
        let read_ms = read_at.map(|at| at_ms.saturating_sub(at));
        self.state().segs(read_ms, true, t)
    }

    /// Whether `◌` stands before the state: a query runs for any of its
    /// homes, and the state does not say so itself.
    pub(super) fn asking(&self) -> bool {
        self.state() != State::Asking && self.homes.iter().any(|(entry, _)| entry.status.refreshing)
    }

    /// `first + other`: its homes' names in listed order.
    pub(super) fn name(&self) -> String {
        let names: Vec<String> = self.homes.iter().map(|(e, _)| account_name(e)).collect();
        names.join(" + ")
    }
}

/// The accounts of `entries` in their order: entries with the same
/// `same_account` are one account, at the place of the first. On a tie of
/// read times, or without any reading, the first home's entry shows.
pub(super) fn accounts<'a>(entries: &'a [AccountUsage], homes: &[HomeInfo]) -> Vec<Account<'a>> {
    let mut accounts: Vec<Account<'a>> = Vec::new();
    for entry in entries {
        let home = (entry, State::of(entry, homes));
        let joint = entry.same_account.as_ref().and_then(|same| {
            accounts
                .iter_mut()
                .find(|a| a.homes[0].0.same_account.as_ref() == Some(same))
        });
        match joint {
            Some(account) => {
                if entry.observed_at_ms > account.entry().observed_at_ms {
                    account.shown = account.homes.len();
                }
                account.homes.push(home);
            }
            None => accounts.push(Account {
                homes: vec![home],
                shown: 0,
            }),
        }
    }
    accounts
}

/// A window read this long or longer before its entry's reading is older
/// than the entry's state says.
const OLDER_MS: u64 = 5 * 60_000;

/// When a window was read [`OLDER_MS`] or more before the entry's reading,
/// its own read time.
pub(super) fn window_lag(entry: &AccountUsage, window: &UsageWindow) -> Option<u64> {
    let at = window.observed_at_ms;
    (at.saturating_add(OLDER_MS) <= entry.observed_at_ms?).then_some(at)
}

/// The collector attaches a reason to a window in the record that gave
/// it. After merging reports, a window of that period can be unrelated.
pub(super) fn reached_reason(window: &UsageWindow, at_ms: u64) -> Option<&str> {
    window.limited.as_deref().filter(|_| window.current(at_ms))
}

/// How much of its length a window had behind it when it was read, from 0
/// to 1. `None` for a window of unknown length or reset.
pub(super) fn passed(window: &UsageWindow) -> Option<f64> {
    let length = window.window_minutes?.checked_mul(60_000)?;
    let left = window.resets_at_ms?.checked_sub(window.observed_at_ms)?;
    (length > 0 && left <= length).then(|| (length - left) as f64 / length as f64)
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

/// When a window runs out, if its use goes on at its rate.
pub(super) struct RunsOut {
    pub(super) at: u64,
    /// The time its rate was taken over, where that is not all of the
    /// window so far.
    over: Option<u64>,
}

impl RunsOut {
    /// `at its rate over 48m runs out in 35m`.
    pub(super) fn words(&self, at_ms: u64) -> String {
        let rate = match self.over {
            Some(over) => format!("its rate over {}", age(over)),
            None => "its average rate".into(),
        };
        format!("at {rate} runs out in {}", age(self.at - at_ms))
    }
}

/// The rate is the average since the window began, and for a window of
/// hours that of the last hour, where TTAM read it then: who works faster
/// now than before has less time left than the average says. A week has
/// nights in it, so an hour says nothing of its rate.
///
/// A rate says nothing in a window's first tenth, and running out in its
/// last tenth is no news. `None` too while a limit keeps the account from
/// using the window until after that time: a spent window of its own scope
/// or of the whole account, or the account's own limit.
pub(super) fn runs_out(entry: &AccountUsage, window: &UsageWindow, at_ms: u64) -> Option<RunsOut> {
    let length = window.window_minutes?.checked_mul(60_000)?;
    let reset = window.resets_at_ms?;
    let start = reset.checked_sub(length)?;
    let used_for = window.observed_at_ms.checked_sub(start)?;
    let tenth = length / 10;
    if used_for < tenth || window.used_percent >= 100.0 || own_limit(entry).is_some() {
        return None;
    }
    let recent = window
        .earlier
        .filter(|_| window.kind == WindowKind::Session);
    // Most providers give whole percents, so half of two points more since
    // the earlier reading can be rounding.
    let (used, over, nothing) = match recent {
        Some(earlier) => (
            window.used_percent - earlier.used_percent,
            window.observed_at_ms.saturating_sub(earlier.observed_at_ms),
            2.0 + SHARE_ERROR,
        ),
        None => (window.used_percent, used_for, 0.0),
    };
    if used <= nothing {
        return None;
    }
    let left = (over as f64 * (100.0 - window.used_percent) / used).round();
    let at = window.observed_at_ms.saturating_add(left as u64);
    let scope = scope_of(window);
    let stops = |w: &UsageWindow| {
        let theirs = scope_of(w);
        (theirs.is_none() || same_scope(theirs.as_deref(), scope.as_deref()))
            && spent(w, at_ms)
            && w.resets_at_ms.is_none_or(|reset| reset > at)
    };
    (at > at_ms && at < reset - tenth && !entry.windows.iter().any(stops)).then_some(RunsOut {
        at,
        over: recent.map(|_| over),
    })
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

/// Whether nothing is left of a running window: its provider says it is
/// reached, or, as not every provider says so, all of it is used.
fn spent(window: &UsageWindow, at_ms: u64) -> bool {
    (window.limited.is_some() || window.used_percent >= 100.0) && window.current(at_ms)
}

/// A window's copy is already counted with the window and expires with it.
pub(super) fn own_limit(entry: &AccountUsage) -> Option<&str> {
    entry
        .status
        .limited
        .as_deref()
        .filter(|_| !entry.status.limit_from_window)
}

/// The reasons of the windows reached at `at_ms`, each once, in
/// [`limit_text`]'s words: a bucket can repeat one on every window.
fn reached(windows: &[UsageWindow], at_ms: u64) -> Vec<String> {
    let mut texts: Vec<String> = Vec::new();
    for reason in windows.iter().filter_map(|w| reached_reason(w, at_ms)) {
        let text = limit_text(reason);
        if !texts.contains(&text) {
            texts.push(text);
        }
    }
    texts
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

/// The main limit of an account: the window its group lines show. It goes by
/// which windows the reading has, never by their shares: the week, then the
/// month, then any other period, then five hours, the account-wide window
/// before a scoped one, and among scoped ones the provider's first.
pub(super) fn main_window(entry: &AccountUsage) -> Option<&UsageWindow> {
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

/// A limit's label in PLAN and on a group line: its period, and for a
/// scoped limit a word of the scope after it (`week · Fable`). The `U`
/// panel names the scope whole.
pub(super) fn limit_label(entry: &AccountUsage, window: &UsageWindow) -> String {
    let period = period_text(entry, window);
    match scope_of(window) {
        Some(scope) => format!("{period} · {}", scope_word(entry, &scope)),
        None => period,
    }
}

/// A scope's first word, or else its last, or else all of it: the first that
/// no other scope of the account is called and none before it has. `Gemini
/// Models` and `Gemini 4 Argon` read `Gemini` and `Argon`.
fn scope_word(entry: &AccountUsage, scope: &str) -> String {
    let same = |a: &str, b: &str| same_scope(Some(a), Some(b));
    let all = scopes(entry);
    let mut had: Vec<&str> = Vec::new();
    for own in &all {
        let mut words = own.split_whitespace();
        let ends = [words.next(), words.next_back()].into_iter().flatten();
        let free = |word: &&str| {
            let others = all.iter().filter(|other| *other != own);
            !others
                .map(String::as_str)
                .chain(had.iter().copied())
                .any(|other| same(other, word))
        };
        let word = ends.into_iter().find(free).unwrap_or(own);
        if same(own, scope) {
            return word.to_owned();
        }
        had.push(word);
    }
    scope.to_owned()
}

/// Which parts of the usage a group line keeps: a short line gives them up
/// in this order, then the label narrows to `slot` cells, and last the
/// heading gives up its session count and the gaps narrow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Form {
    pub(super) sessions: bool,
    pub(super) subagents: bool,
    pub(super) long_cue: bool,
    pub(super) full_state: bool,
    pub(super) reset: bool,
    pub(super) slot: usize,
    pub(super) tight: bool,
}

/// What a group line says of its home's account: the main limit, the
/// state, the other reached limits and the account's other homes.
pub(super) struct GroupUsage {
    /// The main limit's label, and whether that limit is reached.
    pub(super) label: Option<(bool, String)>,
    /// The share in four cells, and the time to the reset in five.
    pub(super) share: Seg,
    pub(super) reset: Seg,
    /// The state in full and compact words.
    pub(super) state: [Vec<Seg>; 2],
    /// `✗ 5h +1`: the other reached limits.
    pub(super) note: Vec<Seg>,
    warning: Option<AccountWarning>,
    others: Vec<String>,
}

struct AccountWarning {
    badge: Seg,
    /// State segments to keep beside the badge, including any query mark.
    keep: usize,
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
    pub(super) fn of(account: &Account<'_>, home_id: &str, at_ms: u64, t: Theme) -> Self {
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

    pub(super) fn account_limited(&self) -> bool {
        self.warning.is_some()
    }

    /// The cells the mark and the label take whole.
    pub(super) fn label_width(&self) -> usize {
        self.label
            .as_ref()
            .map_or(0, |(reached, label)| 2 * usize::from(*reached) + tw(label))
    }

    /// `✗ week 58% 2d3h  ● 18s  ✗ 5h  also codex-ci`, with the mark and the
    /// label right-aligned in `form.slot` cells. A slot of no cells, where no
    /// line has a main limit, leaves out the blank share and reset too.
    pub(super) fn segs(&self, form: Form, t: Theme, available: usize) -> Vec<Seg> {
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
    pub(super) fn cue(&self, long: bool) -> Option<String> {
        let first = self.others.first()?;
        Some(match (long, self.others.len()) {
            (true, 1) => format!("also {first}"),
            (true, n) => format!("also {first} +{}", n - 1),
            (false, n) => format!("+{n}"),
        })
    }
}

/// The credits item: the balance, rounded by [`credit_balance`].
pub(super) fn credits_cell(account: &AccountUsage) -> Option<String> {
    let credits = account.status.credits.as_ref()?;
    if credits.unlimited {
        return Some("unlimited".into());
    }
    match credits
        .balance
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
    {
        Some(balance) => Some(credit_balance(balance)),
        None => credits.has_credits.then(|| "yes".into()),
    }
}

/// The resets item of a Claude account: the resets it can use, and how long
/// until the first of them ends, while the count read still holds.
pub(super) struct ResetsCell {
    count: u64,
    /// ` · 4d`: until the next one ends.
    ends: Option<String>,
    /// The latest read failed or asked nothing: drawn dim, as a cached
    /// reading is.
    pub(super) kept: bool,
}

impl ResetsCell {
    pub(super) fn of(account: &AccountUsage, at_ms: u64) -> Option<Self> {
        let resets = account.reset_credits.as_ref()?;
        let reading = resets.reading?;
        let count = reading.at(at_ms)?;
        Some(Self {
            count,
            ends: reading
                .next_expires_at_ms
                .filter(|_| count > 0)
                .map(|end| format!(" · {}", age(end.saturating_sub(at_ms)))),
            kept: resets.error.is_some() || resets.unavailable.is_some(),
        })
    }

    pub(super) fn segs(self, t: Theme) -> Vec<Seg> {
        let role = match (self.kept, self.count) {
            (true, _) => Role::Dim,
            (false, 0) => Role::Subtle,
            (false, _) => Role::Green,
        };
        let mut segs = vec![seg(self.count.to_string(), t.s(role))];
        segs.extend(self.ends.map(|ends| seg(ends, t.s(Role::Dim))));
        segs
    }
}

/// What is known of a Claude account's usage resets, in words, with `stamp`
/// for when the next one ends. `None` where they are not asked.
pub(super) fn resets_text(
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
            (Some(error), _) => Some(format!("unknown: {}", clean(error.trim()))),
            (None, Some(reason)) => Some(clean(reason.trim())),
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
    facts.extend(why.map(|(what, why)| format!("{what}: {}", clean(why.trim()))));
    Some(facts.join(" · "))
}

/// The extra usage item: `on`, `off` or the share used.
pub(super) fn extra_cell(account: &AccountUsage) -> Option<String> {
    let extra = clean(account.status.extra_usage.as_deref()?.trim());
    let short = extra.strip_prefix("extra usage ").unwrap_or(&extra);
    let text = match short {
        "enabled" => "on",
        "disabled" => "off",
        other => other,
    };
    (!text.is_empty()).then(|| text.to_owned())
}

pub(super) fn absolute_utc(at_ms: u64) -> String {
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
pub(super) enum Detail {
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

/// Until when TTAM asks a home's provider nothing, while that is a second
/// ahead or more.
pub(super) fn waits_until(entry: &AccountUsage, at_ms: u64) -> Option<u64> {
    let until = entry.status.retry_at_ms?;
    (until >= at_ms.saturating_add(1000)).then_some(until)
}

/// Why a home's latest read gave nothing, and when TTAM may ask again: the
/// line's label, then its text.
fn trouble(
    entry: &AccountUsage,
    at_ms: u64,
    moment: &dyn Fn(u64) -> String,
) -> Option<(&'static str, String)> {
    let error = entry.status.error.as_deref().map(|e| clean(e.trim()));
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

/// What a session and its agents wrote in the last hour, and since when that
/// is counted: the part of each home, or all of it in the session's own.
fn wrote_by_home<'a>(
    home: &'a str,
    wrote: Option<u64>,
    since_ms: Option<u64>,
    by_home: &'a [HomeOutput],
) -> Vec<(&'a str, Option<u64>, Option<u64>)> {
    if by_home.is_empty() {
        return vec![(home, wrote, since_ms)];
    }
    let part = |part: &'a HomeOutput| {
        let wrote = Some(part.output_last_hour);
        (part.home_id.as_str(), wrote, part.output_counted_since_ms)
    };
    by_home.iter().map(part).collect()
}

/// Who wrote on an account in the last hour: all its tokens, and the share of
/// each session that wrote most of them or whose agents did.
pub(super) fn writers(joint: &Account<'_>, s: &Snapshot) -> Option<String> {
    let short = |name: &str| truncate(&clean(name.trim()), WRITER_W);
    let parents = tree::parents(&s.agents);
    let open = s.agents.iter().zip(parents).filter_map(|(agent, parent)| {
        let usage = &agent.usage;
        let parts = wrote_by_home(
            &agent.home_id,
            usage.output_last_hour,
            usage.output_counted_since_ms,
            &usage.output_by_home,
        );
        parent.is_none().then(|| (short(&agent.name), parts))
    });
    let ended = s.ended_sessions.iter().map(|session| {
        let parts = wrote_by_home(
            &session.home_id,
            session.output_last_hour,
            session.output_counted_since_ms,
            &session.output_by_home,
        );
        (short(&session.name) + " (ended)", parts)
    });
    let mut all = Together::default();
    let mut writers = Vec::new();
    for (name, mut parts) in open.chain(ended) {
        parts.retain(|(home, ..)| joint.homes.iter().any(|(entry, _)| entry.home_id == *home));
        for (_, wrote, since_ms) in &parts {
            all.add_tokens(*wrote, *since_ms, s.captured_at_ms);
        }
        let wrote = parts.iter().filter_map(|(_, wrote, _)| *wrote).sum::<u64>();
        writers.extend((wrote > 0).then_some((wrote, name)));
    }
    let total = all.wrote?;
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
        let rest = others.iter().map(|(tokens, _)| tokens).sum();
        said.push_str(&format!(" · {} others {}", others.len(), share(rest)));
    }
    Some(said)
}

/// What the `U` panel says of one account: its name and plan, its state,
/// each limit with its figure, reset and mark, who wrote on it, where the
/// reading comes from, each home's own state, and its extras. `moment` writes
/// a time.
pub(super) fn account_details(
    joint: &Account<'_>,
    wrote: Option<String>,
    at_ms: u64,
    t: Theme,
    moment: &dyn Fn(u64) -> String,
) -> Vec<Detail> {
    let account = joint.entry();
    let stamp = |at: u64| format!("{} ago ({})", age(at_ms.saturating_sub(at)), moment(at));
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
    // A window's line: its period in the label column, then its figure and
    // what its mark stands for.
    let window_line = |label: String, window: Option<&UsageWindow>| {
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
                    stamp(at)
                ));
            }
        }
        Detail::Field(label, text, Role::Text)
    };
    for period in own_periods(account) {
        let window = window_for(account, None, &period);
        lines.push(window_line(
            window.map_or_else(|| period_name(&period), |w| period_text(account, w)),
            window,
        ));
    }
    // A scope's name heads its windows, so the label column can name each
    // one's period however long the name is.
    for scope in scopes(account) {
        lines.push(Detail::Own(vec![seg(scope.clone(), t.s(Role::Subtle))]));
        for window in windows_of(account, Some(&scope)) {
            lines.push(window_line(
                format!("  {}", period_text(account, window)),
                Some(window),
            ));
        }
    }
    if let Some(wrote) = wrote {
        lines.push(field("wrote", wrote, Role::Text));
    }
    if let Some(at) = account.observed_at_ms {
        lines.push(field("read", stamp(at), Role::Subtle));
    }
    lines.push(field("source", clean(&account.source), Role::Subtle));
    // Each home of a shared account, with its own state, time and source, and
    // what the lines of the home shown leave out.
    if joint.homes.len() > 1 {
        let answer = |entry: &AccountUsage| {
            let resets = entry.reset_credits.clone()?;
            let count = resets.reading.map(|r| (r.available, r.next_expires_at_ms));
            Some((count, resets.error, resets.unavailable))
        };
        for (index, &(home, home_state)) in joint.homes.iter().enumerate() {
            let said = home_state.segs(None, true, t);
            let mut parts = vec![account_name(home)];
            parts.push(said.into_iter().map(|s| s.text).collect());
            parts.extend(home.observed_at_ms.map(|at| format!("read {}", stamp(at))));
            parts.push(clean(&home.source));
            if index != joint.shown {
                parts.extend(trouble(home, at_ms, moment).map(|(_, text)| text));
                // A note beside a reading only describes it.
                let read = matches!(home_state, State::Live | State::Cached);
                parts.extend(note_of(home).filter(|_| !read));
                // The same answer from two homes is said once.
                if answer(home) != answer(account) {
                    let resets = resets_text(home, at_ms, moment);
                    parts.extend(resets.map(|resets| format!("resets: {resets}")));
                }
            }
            let label = if index == 0 { "homes" } else { "" };
            lines.push(field(label, parts.join(" · "), Role::Subtle));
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
        let extra = clean(extra.trim());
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

pub(super) fn usage_detail_lines(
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
            vec![seg(
                "No usage readings. Passive mode reads provider caches only.",
                t.s(Role::Dim),
            )],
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

/// `entries` once a one-shot command prints: nothing asks on then.
pub(super) fn settled(entries: &[AccountUsage]) -> Vec<AccountUsage> {
    let mut entries = entries.to_vec();
    for status in entries.iter_mut().map(|entry| &mut entry.status) {
        if std::mem::take(&mut status.refreshing) && !status.live && status.error.is_none() {
            status.error = Some("The live query did not finish.".into());
        }
    }
    entries
}

/// [`format_usage`] with the UTC offset, in seconds, that applies at a given
/// instant.
pub(super) fn format_usage_with(
    entries: &[AccountUsage],
    homes: &[HomeInfo],
    at_ms: u64,
    offset: &dyn Fn(u64) -> i32,
) -> String {
    if entries.is_empty() {
        let providers = ttam_core::providers::joined(|spec| spec.label, "or");
        return format!("No {providers} home was found.\n");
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

/// Each part after what stands between it and the one before, from the cell
/// `label` on, on as many lines as keep them within 80 columns with the indent
/// of `--once`. A line breaks only between two parts, so one that is longer
/// stays whole and can be copied and searched for.
pub(super) fn fold<'a>(parts: impl Iterator<Item = (&'a str, &'a str)>, label: usize) -> String {
    const INDENT: usize = 2;
    let width = 78 - label;
    let mut lines = String::new();
    let mut used = 0;
    for (between, fact) in parts {
        if used > 0 && used + tw(between) + tw(fact) > width {
            lines.push_str(&format!("\n{:1$}", "", label + INDENT));
            used = INDENT;
        } else if used > 0 {
            lines.push_str(between);
            used += tw(between);
        }
        lines.push_str(fact);
        used += tw(fact);
    }
    lines
}

/// A local date and time, for example `Nov 18 02:30`.
fn local_stamp(at_ms: u64, offset_s: i32) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let seconds = (at_ms / 1000) as i64 + i64::from(offset_s);
    let (days, time) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (proleptic Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    format!(
        "{} {day} {:02}:{:02}",
        MONTHS[(month - 1) as usize],
        time / 3600,
        time / 60 % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ttam_core::demo::{FROZEN_NOW_MS as NOW, snapshot_at};
    use ttam_core::model::AccountStatus;
    use ttam_core::model::Snapshot;

    fn demo() -> Snapshot {
        snapshot_at(NOW)
    }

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
            format!(
                "No {} home was found.\n",
                ttam_core::providers::joined(|spec| spec.label, "or")
            )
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
    }

    const MIN: u64 = 60_000;

    fn words(segs: Vec<Seg>) -> String {
        segs.into_iter().map(|s| s.text).collect()
    }

    /// A Codex home `profile` read `read` ms before `NOW`, with a week, a
    /// five-hour window and nothing else.
    fn entry(profile: &str, read: Option<u64>) -> AccountUsage {
        let at = read.map_or(NOW, |ms| NOW - ms);
        AccountUsage {
            provider: Provider::Codex,
            home_id: format!("codex:{profile}"),
            profile: profile.into(),
            same_account: None,
            plan: None,
            windows: vec![
                ttam_core::demo::window(None, 10.0, 300, Some(NOW + 60 * MIN), at),
                ttam_core::demo::window(None, 40.0, 10_080, Some(NOW + 3000 * MIN), at),
            ],
            observed_at_ms: read.map(|ms| NOW - ms),
            source: format!("invented {profile}"),
            note: None,
            status: AccountStatus::default(),
            reset_credits: None,
            sign_in: None,
        }
    }

    fn home(entry: &AccountUsage, present: Option<bool>) -> HomeInfo {
        HomeInfo {
            id: entry.home_id.clone(),
            provider: entry.provider,
            label: entry.profile.clone(),
            path: format!("/invented/{}", entry.profile),
            present,
        }
    }

    /// No two scopes of an account have one label, whatever their order.
    #[test]
    fn a_scope_reads_as_a_word_that_only_it_has() {
        for (names, words) in [
            (
                &["Gemini Models", "Gemini 4 Argon"][..],
                &["Gemini", "Argon"][..],
            ),
            (&["Gemini Argon", "Gemini"], &["Argon", "Gemini"]),
            (&["Gemini", "gemini argon"], &["Gemini", "argon"]),
            (
                &["Gemini 4 Argon", "Gemini 5 Argon", "Gemini 6 Argon"],
                &["Gemini", "Argon", "Gemini 6 Argon"],
            ),
            (
                &["Argon", "Gemini", "Gemini Argon"],
                &["Argon", "Gemini", "Gemini Argon"],
            ),
        ] {
            let mut entry = demo().account_usage[0].clone();
            let week = entry.windows.pop().unwrap();
            entry.windows = names
                .iter()
                .map(|name| UsageWindow {
                    scope: Some((*name).into()),
                    ..week.clone()
                })
                .collect();
            let said: Vec<String> = names.iter().map(|name| scope_word(&entry, name)).collect();
            assert_eq!(said, words);
        }
    }

    /// Each state in full and compact words, with and without figures; no
    /// two states read alike at one age.
    #[test]
    fn each_state_has_its_words_in_both_phrasings() {
        let t = Theme::new(Palette::Dark);
        let with = |change: &dyn Fn(&mut AccountUsage), read: Option<u64>| {
            let mut row = entry("work", read);
            change(&mut row);
            row
        };
        let unseen = entry("unseen", Some(25 * MIN));
        let homes = [home(&unseen, None)];
        let cases: Vec<(AccountUsage, State, [&str; 2])> = vec![
            (
                with(&|r| r.status.live = true, Some(18_000)),
                State::Live,
                ["● 0m", "● 0m"],
            ),
            (
                unseen,
                State::Unseen,
                ["! unseen · cached 25m", "! unseen 25m"],
            ),
            (
                with(&|r| r.status.retry_at_ms = Some(NOW + MIN), Some(6 * MIN)),
                State::Refused,
                ["! refused · cached 6m", "! refused 6m"],
            ),
            (
                with(&|r| r.status.error = Some("x".into()), Some(9 * MIN)),
                State::Failed,
                ["! failed · cached 9m", "! failed 9m"],
            ),
            (
                with(
                    &|r| r.status.unusable = Some(Unusable::Expired),
                    Some(180 * MIN),
                ),
                State::Unusable(Unusable::Expired),
                ["⊘ expired · cached 3h00", "⊘ expired 3h00"],
            ),
            (
                with(
                    &|r| r.status.unusable = Some(Unusable::Unnamed),
                    Some(120 * MIN),
                ),
                State::Unusable(Unusable::Unnamed),
                ["⊘ no account · cached 2h00", "⊘ no account 2h00"],
            ),
            (
                with(
                    &|r| r.status.unusable = Some(Unusable::NotReadHere),
                    Some(40 * MIN),
                ),
                State::Unusable(Unusable::NotReadHere),
                ["⊘ sign-in not read · cached 40m", "⊘ not read 40m"],
            ),
            (
                with(&|r| r.status.unusable = Some(Unusable::Overridden), None),
                State::Unusable(Unusable::Overridden),
                ["⊘ account not shown", "⊘ not shown"],
            ),
            (
                with(&|_| {}, Some(14 * MIN)),
                State::Cached,
                ["○ cached 14m", "○ 14m"],
            ),
            (
                with(&|r| r.status.unavailable = Some("x".into()), None),
                State::NoPlan,
                ["⊘ no plan usage", "⊘ no plan"],
            ),
            (
                with(&|r| r.status.refreshing = true, None),
                State::Asking,
                ["◌ asking", "◌ asking"],
            ),
            (
                with(&|_| {}, None),
                State::NotRead,
                ["— not read", "— not read"],
            ),
        ];
        let mut seen = Vec::new();
        for (row, state, [full, short]) in &cases {
            assert_eq!(State::of(row, &homes), *state, "{full}");
            let read = row.observed_at_ms.map(|at| NOW - at);
            assert_eq!(words(state.segs(read, true, t)), *full);
            assert_eq!(words(state.segs(read, false, t)), *short);
            seen.push(words(state.segs(read.map(|_| MIN), false, t)));
        }
        for (index, text) in seen.iter().enumerate() {
            assert!(!seen[..index].contains(text), "{text} twice");
        }
        // The problem words without figures.
        for (state, text) in [
            (State::Unseen, "! unseen"),
            (State::Refused, "! refused"),
            (State::Failed, "! failed"),
            (State::Unusable(Unusable::Expired), "⊘ expired"),
            (State::Unusable(Unusable::Unnamed), "⊘ no account"),
        ] {
            assert_eq!(words(state.segs(None, true, t)), text);
            assert_eq!(words(state.segs(None, false, t)), text);
        }
        let unread = State::Unusable(Unusable::NotReadHere);
        assert_eq!(words(unread.segs(None, true, t)), "⊘ sign-in not read");
        assert_eq!(words(unread.segs(None, false, t)), "⊘ not read");
    }

    /// The age beside a state is in whole minutes, rounded down, and as
    /// other ages are from an hour on.
    #[test]
    fn the_age_beside_a_state_is_in_whole_minutes() {
        let t = Theme::new(Palette::Dark);
        for (ms, text) in [
            (0, "○ cached 0m"),
            (59_000, "○ cached 0m"),
            (60_000, "○ cached 1m"),
            (59 * MIN + 59_000, "○ cached 59m"),
            (60 * MIN, "○ cached 1h00"),
        ] {
            assert_eq!(words(State::Cached.segs(Some(ms), true, t)), text);
        }
        assert_eq!(words(State::Live.segs(Some(59_000), true, t)), "● 0m");
    }

    /// A live reading outranks a hold on its home, and a query for any home
    /// of the account puts `◌` before the state unless the state is the
    /// asking itself.
    #[test]
    fn live_outranks_a_hold_and_a_query_marks_the_head() {
        let t = Theme::new(Palette::Dark);
        let mut row = entry("work", Some(18_000));
        row.status.live = true;
        row.status.retry_at_ms = Some(NOW + MIN);
        row.status.error = Some("turned away".into());
        let read = |rows: &[AccountUsage]| {
            let block = crate::ui::blocks::Block::of(&accounts(rows, &[])[0], NOW, t);
            let head = words(block.head(40, t));
            head[head.find("  ").unwrap()..].trim().to_owned()
        };
        assert_eq!(read(std::slice::from_ref(&row)), "● 0m");
        row.status.refreshing = true;
        assert_eq!(read(std::slice::from_ref(&row)), "◌ ● 0m");
        let asking = AccountUsage {
            observed_at_ms: None,
            windows: Vec::new(),
            status: AccountStatus {
                refreshing: true,
                ..AccountStatus::default()
            },
            ..entry("work", None)
        };
        assert_eq!(read(&[asking]), "◌ asking");
    }

    /// A window read five minutes or more before the reading is older,
    /// including when the limit is reached.
    #[test]
    fn a_window_is_older_from_five_minutes_even_when_reached() {
        let mut row = entry("work", Some(0));
        row.windows[1].observed_at_ms = NOW - 5 * MIN + 1_000;
        assert!(window_lag(&row, &row.windows[1]).is_none());
        row.windows[1].observed_at_ms = NOW - 5 * MIN;
        assert_eq!(window_lag(&row, &row.windows[1]), Some(NOW - 5 * MIN));
        row.windows[1].limited = Some("weekly_limit".into());
        assert_eq!(window_lag(&row, &row.windows[1]), Some(NOW - 5 * MIN));
        assert_eq!(reached_reason(&row.windows[1], NOW), Some("weekly_limit"));
    }

    /// The limits a block marks: its windows', then the account's own.
    fn limits(row: &AccountUsage) -> Vec<String> {
        let mut limits = reached(&row.windows, NOW);
        limits.extend(own_limit(row).map(limit_text));
        limits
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

    #[test]
    fn reached_limits_are_marked_while_their_window_runs() {
        let mut row = entry("work", Some(MIN));
        row.windows[1].limited = Some("weekly_limit".into());
        assert_eq!(limits(&row), ["weekly limit"]);
        // The week has restarted since.
        row.windows[1].resets_at_ms = Some(NOW - 1);
        assert!(limits(&row).is_empty());
        let mut row = entry("work", Some(MIN));
        row.status.limited = Some("five_hour".into());
        assert_eq!(own_limit(&row), Some("five_hour"));
        assert_eq!(limits(&row), ["5h limit"]);
        row.windows[0].limited = Some("five_hour".into());
        row.status.limit_from_window = true;
        assert!(own_limit(&row).is_none());
        assert_eq!(limits(&row), ["5h limit"]);
        row.windows[0].limited = None;
        row.status.limited = Some("spend_cap".into());
        row.status.limit_from_window = false;
        assert_eq!(own_limit(&row), Some("spend_cap"));
        assert_eq!(limits(&row), ["spend cap"]);
        // A window's reason that names no period, which the entry repeats
        // while the window runs, is said once, and not after its reset.
        row.windows[0].limited = Some("synthetic_lock".into());
        row.status.limited = Some("synthetic_lock".into());
        row.status.limit_from_window = true;
        assert_eq!(limits(&row), ["synthetic lock"]);
        row.windows[0].resets_at_ms = Some(NOW - 1);
        assert!(limits(&row).is_empty());
    }

    /// Homes of one account are one account at the first one's place, named
    /// by both, showing the entry read most recently; on a tie or without
    /// any reading the first. A home of another account stays apart.
    #[test]
    fn the_homes_of_one_account_show_the_newest_reading() {
        let shared = |rows: &mut [AccountUsage], id: &str| {
            for row in rows {
                row.same_account = Some(id.into());
            }
        };
        let mut rows = vec![
            entry("codex-a", Some(10 * MIN)),
            entry("codex-other", Some(MIN)),
            entry("codex-b", Some(2 * MIN)),
        ];
        rows[1].same_account = Some("codex:elsewhere".into());
        let (first, rest) = rows.split_at_mut(1);
        shared(first, "codex:codex-a");
        shared(&mut rest[1..], "codex:codex-a");
        let all = accounts(&rows, &[]);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].name(), "codex-a + codex-b");
        assert_eq!(all[0].entry().profile, "codex-b");
        assert_eq!(all[1].name(), "codex-other");
        // A tie shows the first home.
        rows[2].observed_at_ms = rows[0].observed_at_ms;
        assert_eq!(accounts(&rows, &[])[0].entry().profile, "codex-a");
        // A reading before none, whichever home is first.
        rows[0].observed_at_ms = None;
        assert_eq!(accounts(&rows, &[])[0].entry().profile, "codex-b");
        rows[0].observed_at_ms = Some(NOW - MIN);
        rows[2].observed_at_ms = None;
        assert_eq!(accounts(&rows, &[])[0].entry().profile, "codex-a");
    }

    #[test]
    fn local_stamps_are_civil_dates() {
        assert_eq!(local_stamp(0, 0), "Jan 1 00:00");
        assert_eq!(local_stamp(1_794_969_000_000, 0), "Nov 18 02:30");
        assert_eq!(local_stamp(1_794_969_000_000, -3 * 3600), "Nov 17 23:30");
        assert_eq!(local_stamp(1_709_251_140_000, 0), "Feb 29 23:59");
        assert_eq!(local_stamp(1_709_251_140_000, 60), "Mar 1 00:00");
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
}
