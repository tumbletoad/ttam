//! What the views say about an account's plan usage: the names of accounts,
//! homes, periods and windows, a window's state, the plan's name, a reached
//! limit, credits, extra usage and resets, the reading's status, the lines of
//! the `U` panel and the text of `ttam usage`. PLAN's blocks
//! ([`super::blocks`]) and the AGENTS group lines lay these out; keeping the
//! words apart lets the layout change without touching them.

use super::*;

/// An account's name: the product for the default home, and the home's
/// label for any other, after the provider unless the label begins with it
/// (`codex-work`, `claude-2`). Labels are unique only within a provider, and
/// plain text has no colour to tell `Claude · work` from `Antigravity · work`.
/// Only the default home has a label that reads as the default: where
/// labels are given or made, no other home gets one.
pub(super) fn account_name(account: &AccountUsage) -> String {
    home_name(account.provider, &account.profile)
}

/// The other homes of `accounts` signed in to the same account as
/// `account`, where there are.
pub(super) fn same_account_text(
    account: &AccountUsage,
    accounts: &[AccountUsage],
) -> Option<String> {
    let same = account.same_account.as_ref()?;
    let others: Vec<String> = accounts
        .iter()
        .filter(|other| {
            other.home_id != account.home_id && other.same_account.as_ref() == Some(same)
        })
        .map(account_name)
        .collect();
    (!others.is_empty()).then(|| format!("same account as {}", others.join(", ")))
}

/// Why the reading failed, and after a refusal how long TTAM still waits
/// before it asks again.
pub(super) fn error_text(account: &AccountUsage, at_ms: u64) -> Option<String> {
    let error = clean(account.status.error.as_deref()?.trim());
    let waits = account.status.retry_at_ms;
    Some(match waits.filter(|&at| at >= at_ms.saturating_add(1000)) {
        Some(at) => format!(
            "{error} TTAM waits at least {} before it asks again.",
            age(at - at_ms)
        ),
        None => error,
    })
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

/// How text names a window: its period, after its scope when it has one. An
/// account whose every scope has one usual week, as Claude's model limits
/// do, leaves that week out.
pub(super) fn window_name(account: &AccountUsage, window: &UsageWindow) -> String {
    let Some(scope) = scope_of(window) else {
        return period_text(account, window);
    };
    match scope_period(account, window) {
        Some(period) => format!("{scope} {period}"),
        None => scope,
    }
}

/// The period a scoped window's name carries: none when each scope of the
/// account has only a usual week. Beside a scope that names its periods, a
/// bare figure would read as any of them.
pub(super) fn scope_period(account: &AccountUsage, window: &UsageWindow) -> Option<String> {
    let lone_week = |window: &UsageWindow| {
        scope_of(window).is_some_and(|scope| windows_of(account, Some(&scope)).count() == 1)
            && window.kind == WindowKind::Weekly
            && odd_length(window).is_none()
    };
    let unnamed = scope_of(window).is_some()
        && account
            .windows
            .iter()
            .filter(|w| w.scope.is_some())
            .all(lone_week);
    (!unnamed).then(|| period_text(account, window))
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

pub(super) fn credits_text(account: &AccountUsage) -> Option<String> {
    let credits = account.status.credits.as_ref()?;
    if credits.unlimited {
        return Some("unlimited credits".into());
    }
    match credits
        .balance
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
    {
        Some(balance) => Some(format!("credits {}", credit_balance(balance))),
        None if credits.has_credits => Some("credits".into()),
        None => None,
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
    credit_digits(!negative || whole == "0", &whole)
}

/// Whole-number digits with thousands separators from five digits, and a
/// minus sign unless `positive`.
fn credit_digits(positive: bool, digits: &str) -> String {
    let mut grouped = String::new();
    let long = digits.len() > 4;
    for (index, c) in digits.chars().enumerate() {
        if long && index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(c);
    }
    if positive {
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
    pub(super) fn of(entry: &AccountUsage, homes: &[ttam_core::model::HomeInfo]) -> Self {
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
pub(super) fn accounts<'a>(
    entries: &'a [AccountUsage],
    homes: &[ttam_core::model::HomeInfo],
) -> Vec<Account<'a>> {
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
    // Most providers give whole percents, so a point more since the earlier
    // reading can be the rounding of next to nothing.
    let (used, over, nothing) = match recent {
        Some(earlier) => (
            window.used_percent - earlier.used_percent,
            window.observed_at_ms.saturating_sub(earlier.observed_at_ms),
            1.0,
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
/// the last hour beside it, nothing without one.
fn recent_use(window: &UsageWindow) -> String {
    window.earlier.map_or_else(String::new, |earlier| {
        format!(
            ", +{:.1}% in {}",
            (window.used_percent - earlier.used_percent).max(0.0),
            age(window.observed_at_ms.saturating_sub(earlier.observed_at_ms))
        )
    })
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

/// Each reason once, in [`limit_text`]'s words. A bucket can repeat
/// the same reason on every window.
fn reached<'a>(
    windows: impl Iterator<Item = &'a UsageWindow>,
    at_ms: u64,
    own: Option<&'a str>,
) -> Vec<String> {
    let reasons = windows.filter_map(|window| reached_reason(window, at_ms));
    let mut texts: Vec<String> = Vec::new();
    for reason in reasons.chain(own) {
        let text = limit_text(reason);
        if !texts.contains(&text) {
            texts.push(text);
        }
    }
    texts
}

/// Plain reports give scoped limits separately, with the scope's name.
fn account_limits(entry: &AccountUsage, at_ms: u64) -> Vec<String> {
    reached(windows_of(entry, None), at_ms, own_limit(entry))
}

/// `--once` puts the reasons together. `usage` puts each scoped
/// reason beside its window instead.
pub(super) fn once_limits(entry: &AccountUsage, at_ms: u64) -> Vec<String> {
    let mut account: Vec<_> = account_limits(entry, at_ms)
        .into_iter()
        .map(|reason| (reason, Vec::new()))
        .collect();
    let mut scoped = Vec::new();
    for scope in scopes(entry) {
        for reason in reached(windows_of(entry, Some(&scope)), at_ms, None) {
            if let Some((_, names)) = account.iter_mut().find(|(limit, _)| *limit == reason) {
                names.push(scope.clone());
            } else {
                scoped.push(format!("{scope} ({reason})"));
            }
        }
    }
    account
        .into_iter()
        .map(|(reason, names)| {
            if names.is_empty() {
                reason
            } else {
                format!("{reason} (account-wide and {})", names.join(", "))
            }
        })
        .chain(scoped)
        .collect()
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

/// A scope's first word, or its last where an earlier scope of the account
/// begins with the same word: `Gemini Models` and `Gemini 4 Argon` read
/// `Gemini` and `Argon`.
fn scope_word(entry: &AccountUsage, scope: &str) -> String {
    let first = |scope: &str| {
        scope
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_owned()
    };
    let taken = scopes(entry)
        .iter()
        .take_while(|other| !same_scope(Some(other), Some(scope)))
        .any(|other| first(other) == first(scope));
    match scope.split_whitespace().last() {
        Some(last) if taken => last.to_owned(),
        _ => first(scope),
    }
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
                    seg(format!("{:>4}", format!("{pct:.0}%")), style),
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
/// for when the next one ends. `None` where they are not asked. With
/// `errors_only`, an account that has no resets to read for a reason that
/// is no failure, such as one outside the programme, says nothing.
pub(super) fn resets_text(
    account: &AccountUsage,
    at_ms: u64,
    stamp: &dyn Fn(u64) -> String,
    errors_only: bool,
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
            (None, Some(reason)) if !errors_only => Some(clean(reason.trim())),
            _ => None,
        };
    };
    let mut text = match reading.at(at_ms) {
        Some(0) => "none available".to_owned(),
        Some(count) => {
            let mut text = format!("{count} available");
            if let Some(end) = reading.next_expires_at_ms {
                text.push_str(&format!(
                    ", the next expires in {} at {}",
                    age(end.saturating_sub(at_ms)),
                    stamp(end)
                ));
            }
            text
        }
        None => format!(
            "{} available when read, one has expired since",
            reading.available
        ),
    };
    text.push_str(&format!(
        ", read {} ago",
        age(at_ms.saturating_sub(reading.observed_at_ms))
    ));
    if let Some((what, why)) = why {
        text.push_str(&format!("; {what}: {}", clean(why.trim())));
    }
    Some(text)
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

/// What the `U` panel says of one account: its name and plan, its state,
/// each limit with its figure, reset and mark, where the reading comes from,
/// each home's own state, and its extras.
pub(super) fn account_details(joint: &Account<'_>, at_ms: u64, t: Theme) -> Vec<Detail> {
    let account = joint.entry();
    let state = joint.state();
    let stamp = |at: u64| {
        format!(
            "{} ago ({})",
            age(at_ms.saturating_sub(at)),
            absolute_utc(at)
        )
    };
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
    // The `read` line gives a live reading's age.
    let read_ms = account
        .observed_at_ms
        .filter(|_| state != State::Live)
        .map(|at| at_ms.saturating_sub(at));
    status.extend(state.segs(read_ms, true, t));
    let windows = reached(account.windows.iter(), at_ms, None);
    status.extend(limit_segs(&windows, t));
    lines.push(Detail::Cut("status", status));
    let field = |label: &str, text: String, role: Role| Detail::Field(label.into(), text, role);
    if let Some(reason) = own_limit(account) {
        lines.push(field(
            "account",
            format!("✗ {}", limit_text(reason)),
            Role::Red,
        ));
    }
    let error = account.status.error.as_deref().map(|e| clean(e.trim()));
    let again = account.status.retry_at_ms.map(|at| {
        format!(
            "TTAM may ask again from {}, in {}.",
            absolute_utc(at),
            age(at.saturating_sub(at_ms))
        )
    });
    match (error, again) {
        (Some(error), Some(again)) => {
            lines.push(field("error", format!("{error} {again}"), Role::Yellow))
        }
        (Some(error), None) => lines.push(field("error", error, Role::Yellow)),
        (None, Some(again)) => lines.push(field("retry", again, Role::Yellow)),
        (None, None) => {}
    }
    // A window's line: its period in the label column, then its figure and
    // what its mark stands for.
    let window_line = |label: String, window: Option<&UsageWindow>| {
        let mut text = match (window_state(window, at_ms), window) {
            (WindowState::Missing, _) => "no reading".to_owned(),
            (WindowState::Invalid, _) => "unreadable percentage".to_owned(),
            (WindowState::Reset, Some(w)) => match w.resets_at_ms {
                Some(at) => format!(
                    "window restarted at {}; the cached figure no longer applies",
                    absolute_utc(at)
                ),
                None => "reset since the reading · reset time unknown".to_owned(),
            },
            (WindowState::Used(pct, Some(left)), Some(w)) => {
                let mut text = format!("{pct:.1}% used{}", recent_use(w));
                if let Some(passed) = passed(w) {
                    text.push_str(&format!(", {} of the time passed", whole_share(passed)));
                }
                text.push_str(&format!(
                    " · resets in {} ({})",
                    age(left),
                    w.resets_at_ms.map(absolute_utc).unwrap_or_default()
                ));
                if let Some(out) = runs_out(account, w, at_ms) {
                    text.push_str(&format!(
                        " · {} ({})",
                        out.words(at_ms),
                        absolute_utc(out.at)
                    ));
                }
                text
            }
            (WindowState::Used(pct, None), Some(w)) => {
                format!("{pct:.1}% used{} · reset time unknown", recent_use(w))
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
    if let Some(at) = account.observed_at_ms {
        lines.push(field("read", stamp(at), Role::Subtle));
    }
    lines.push(field("source", clean(&account.source), Role::Subtle));
    // Each home of a shared account, with its own state, time and source.
    if joint.homes.len() > 1 {
        for (index, (home, state)) in joint.homes.iter().enumerate() {
            let state: String = state
                .segs(None, true, t)
                .into_iter()
                .map(|s| s.text)
                .collect();
            let mut text = format!("{} · {state}", account_name(home));
            if let Some(at) = home.observed_at_ms {
                text.push_str(&format!(" · read {}", stamp(at)));
            }
            text.push_str(&format!(" · {}", clean(&home.source)));
            lines.push(field(
                if index == 0 { "homes" } else { "" },
                text,
                Role::Subtle,
            ));
        }
    }
    // The field label already names them.
    if let Some(credits) = credits_cell(account) {
        lines.push(field("credits", credits, Role::Subtle));
    }
    if let Some(resets) = resets_text(account, at_ms, &|at| absolute_utc(at), false) {
        lines.push(field("resets", resets, Role::Subtle));
    }
    if let Some(extra) = &account.status.extra_usage {
        let extra = clean(extra.trim());
        let extra = extra.strip_prefix("extra usage ").unwrap_or(&extra);
        lines.push(field("extra", extra.to_owned(), Role::Subtle));
    }
    // Why an account without a reading has none, which the status line only
    // names.
    if let Some(note) = account
        .note
        .as_ref()
        .or(account.status.unavailable.as_ref())
    {
        lines.push(field("note", clean(note), Role::Dim));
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
        for detail in account_details(joint, at_ms, t) {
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

/// `ttam usage` as text: one line per account, at `at_ms`, with reset times
/// in local time.
pub fn format_usage(accounts: &[AccountUsage], at_ms: u64) -> String {
    format_usage_with(accounts, at_ms, &local_offset_seconds)
}

/// [`format_usage`] with the UTC offset, in seconds, that applies at a given
/// instant.
pub(super) fn format_usage_with(
    accounts: &[AccountUsage],
    at_ms: u64,
    offset: &dyn Fn(u64) -> i32,
) -> String {
    let mut out = String::new();
    if accounts.is_empty() {
        out.push_str(&format!(
            "No {} home was found.\n",
            ttam_core::providers::joined(|spec| spec.label, "or")
        ));
    }
    for account in accounts {
        out.push_str(&usage_line(account, accounts, at_ms, offset));
        out.push('\n');
    }
    out
}

fn usage_line(
    account: &AccountUsage,
    accounts: &[AccountUsage],
    at_ms: u64,
    offset: &dyn Fn(u64) -> i32,
) -> String {
    let mut parts = vec![account_name(account)];
    parts.extend(same_account_text(account, accounts));
    if account
        .plan
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty())
    {
        parts.push(tier_label(account.plan.as_deref()));
    }
    let read = account.observed_at_ms;
    let mut resets = resets_text(account, at_ms, &|at| local_stamp(at, offset(at)), true)
        .map(|resets| format!("usage resets {resets}"));
    let window = |label: &str, window: Option<&UsageWindow>| match window_state(window, at_ms) {
        WindowState::Missing => format!("{label} unknown"),
        WindowState::Invalid => format!("{label} unreadable"),
        WindowState::Reset => format!("{label} reset since the reading"),
        WindowState::Used(pct, reset_in) => {
            let mut text = format!("{label} {pct:.0}% used, {:.0}% left", 100.0 - pct);
            if let (Some(reset_in), Some(at)) = (reset_in, window.and_then(|w| w.resets_at_ms)) {
                text.push_str(&format!(
                    ", resets in {} at {}",
                    age(reset_in),
                    local_stamp(at, offset(at))
                ));
            }
            if let Some(out) = window.and_then(|w| runs_out(account, w, at_ms)) {
                text.push_str(&format!(
                    ", {} at {}",
                    out.words(at_ms),
                    local_stamp(out.at, offset(out.at))
                ));
            }
            text
        }
    };
    if read.is_some() {
        for period in own_periods(account) {
            let found = window_for(account, None, &period);
            parts.push(window(
                &found.map_or_else(|| period_name(&period), |w| period_text(account, w)),
                found,
            ));
        }
        for limit in account.windows.iter().filter(|w| w.scope.is_some()) {
            let mut text = window(&window_name(account, limit), Some(limit));
            if let Some(at) = window_lag(account, limit) {
                text.push_str(&format!(" (read {} ago)", age(at_ms.saturating_sub(at))));
            }
            if let Some(reason) = reached_reason(limit, at_ms) {
                text.push_str(&format!(" (limited: {})", limit_text(reason)));
            }
            parts.push(text);
        }
        if let Some(credits) = credits_text(account) {
            parts.push(credits);
        }
        if let Some(extra) = extra_cell(account) {
            parts.push(format!("extra usage {extra}"));
        }
        parts.extend(resets.take());
        for limit in account_limits(account, at_ms) {
            parts.push(format!("limit reached: {limit}"));
        }
    }
    // The resets are read apart from the usage, so they are shown also
    // without a usage reading.
    parts.extend(resets);
    let error = error_text(account, at_ms);
    let kind = if account.status.live {
        "live"
    } else {
        "cached"
    };
    let read = read.map(|at| format!("{kind}, read {} ago", age(at_ms.saturating_sub(at))));
    let unavailable = account
        .status
        .unavailable
        .as_deref()
        .map(|r| clean(r.trim()));
    parts.push(match (read, error) {
        (read, None) if let Some(why) = account.status.unusable => match read {
            Some(read) => format!("{read}; {}", unusable_text(account, why)),
            None => format!("no reading: {}", unusable_text(account, why)),
        },
        (None, error) if let Some(reason) = unavailable => match error {
            Some(error) => format!(
                "no plan usage: {}; error: {error}",
                reason.trim_end_matches('.')
            ),
            None => format!("no plan usage: {reason}"),
        },
        // The error is a failed query's, or why the home or its sign-in
        // could not be read, when no query need have run.
        (Some(read), Some(error)) => format!("{read}; error: {error}"),
        (None, Some(error)) => format!("no reading: {error}"),
        (Some(read), None) if account.status.refreshing => {
            format!("{read}; live query did not finish")
        }
        (None, None) if account.status.refreshing => "no reading: live query did not finish".into(),
        (None, None) => match account.note.as_deref().map(str::trim) {
            Some(note) if !note.is_empty() => format!("no reading: {}", clean(note)),
            _ => "no reading".into(),
        },
        (Some(read), None) => read,
    });
    parts.join(" · ")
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

    fn demo() -> Snapshot {
        snapshot_at(NOW)
    }

    #[test]
    fn a_window_without_a_reset_read_longer_ago_than_its_length_shows_as_reset() {
        let mut rows = demo().account_usage;
        let session = rows[0]
            .windows
            .iter_mut()
            .find(|w| w.scope.is_none() && w.kind == WindowKind::Session)
            .unwrap();
        session.resets_at_ms = None;
        session.window_minutes = Some(300);
        session.observed_at_ms = NOW - 6 * 3_600_000;
        let text = format_usage_with(&rows, NOW, &|_| 0);
        let claude = text.lines().next().unwrap();
        assert!(claude.contains(" · 5h reset since the reading"), "{text}");
    }

    /// After a refusal the words say until when TTAM waits, rounded down so
    /// that "at least" holds, and nothing of a wait that is over; a second
    /// home of one account names the other.
    #[test]
    fn usage_text_says_the_wait_after_a_refusal_and_a_shared_account() {
        let mut rows = demo().account_usage;
        rows[0].status.error = Some("The service turned the request away.".into());
        rows[1].provider = rows[0].provider;
        let id = rows[0].home_id.clone();
        for row in &mut rows[..2] {
            row.same_account = Some(id.clone());
        }
        let first = account_name(&rows[0]);
        let second = account_name(&rows[1]);
        for (left, said) in [
            (
                Some(119_999),
                " TTAM waits at least 1m before it asks again.",
            ),
            (
                Some(59_000),
                " TTAM waits at least 59s before it asks again.",
            ),
            (Some(999), ""),
            (Some(0), ""),
            (None, ""),
        ] {
            rows[0].status.retry_at_ms = left.map(|left| NOW + left);
            let text = format_usage_with(&rows, NOW, &|_| 0);
            let lines: Vec<&str> = text.lines().collect();
            let error = format!("error: The service turned the request away.{said}");
            assert!(lines[0].contains(&error), "{text}");
            assert!(
                lines[0].contains(&format!(" · same account as {second}")),
                "{text}"
            );
            assert!(
                lines[1].contains(&format!(" · same account as {first}")),
                "{text}"
            );
        }
    }

    #[test]
    fn usage_text_has_one_line_per_account_with_what_is_left_and_when_it_resets() {
        let s = demo();
        let text = format_usage_with(&s.account_usage, NOW, &|_| 0);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        let reset = |w: Option<&UsageWindow>| local_stamp(w.unwrap().resets_at_ms.unwrap(), 0);
        let claude = &s.account_usage[0];
        assert_eq!(
            lines[0],
            format!(
                "Claude Code · Max 20x · 5h 6% used, 94% left, resets in 2h26 at {} \
                 · week 36% used, 64% left, resets in 2d18h at {} \
                 · Fable 58% used, 42% left, resets in 2d18h at {} \
                 · extra usage 12% · usage resets 2 available, the next expires in 4d6h at {}, \
                 read 40s ago · live, read 2s ago",
                reset(own(claude, WindowKind::Session)),
                reset(own(claude, WindowKind::Weekly)),
                reset(own(claude, WindowKind::Weekly)),
                local_stamp(
                    claude
                        .reset_credits
                        .as_ref()
                        .unwrap()
                        .reading
                        .unwrap()
                        .next_expires_at_ms
                        .unwrap(),
                    0
                ),
            )
        );
        // An expired window shows no stale percentage.
        assert!(
            lines[1]
                .starts_with("codex-work · Business · 5h reset since the reading · week 71% used")
                && lines[1].ends_with(" · cached, read 3h00 ago")
                && !lines[1].contains("88%"),
            "{}",
            lines[1]
        );
        assert!(
            lines[2].starts_with("codex-personal · Plus · 5h unknown · week 100% used, 0% left")
                && lines[2].contains(" · credits 1,200 · limit reached: weekly limit · ")
                && lines[2].ends_with(" · live, read 1m ago"),
            "{}",
            lines[2]
        );
        // A line per model family, and no plan: the quota summary names none.
        assert!(
            lines[3].starts_with("Antigravity · Gemini Models 5h 40% used, 60% left")
                && lines[3].contains(" · Claude and GPT models 5h 0% used, 100% left · ")
                && lines[3].ends_with(" · live, read 20s ago"),
            "{}",
            lines[3]
        );
        // Reset times are local.
        let east = format_usage_with(&s.account_usage, NOW, &|_| 3600);
        let at = own(claude, WindowKind::Session)
            .unwrap()
            .resets_at_ms
            .unwrap();
        assert!(east.contains(&local_stamp(at, 3600)), "{east}");
        assert_ne!(local_stamp(at, 3600), local_stamp(at, 0));

        // Without a reading the line says why.
        let mut accounts = s.account_usage[..3].to_vec();
        let blank = |account: &mut AccountUsage| {
            account.windows.clear();
            account.observed_at_ms = None;
            account.status = AccountStatus::default();
        };
        blank(&mut accounts[0]);
        accounts[0].note = Some("No cached usage reading available.".into());
        blank(&mut accounts[1]);
        accounts[1].status.error = Some("synthetic failure".into());
        blank(&mut accounts[2]);
        accounts[2].status.refreshing = true;
        let text = format_usage_with(&accounts, NOW, &|_| 0);
        assert_eq!(
            text,
            "Claude Code · Max 20x · usage resets 2 available, the next expires in 4d6h at Nov 15 \
             14:30, read 40s ago · no reading: No cached usage reading available.\n\
             codex-work · Business · no reading: synthetic failure\n\
             codex-personal · Plus · no reading: live query did not finish\n"
        );
        // An account without plan usage says so calmly, also when a later
        // check fails.
        accounts[1].status.error = None;
        accounts[1].status.unavailable = Some("Synthetic API key sign-in.".into());
        accounts[2].status.refreshing = false;
        accounts[2].status.unavailable = Some("Synthetic API key sign-in.".into());
        accounts[2].status.error = Some("synthetic failure".into());
        let text = format_usage_with(&accounts, NOW, &|_| 0);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[1..],
            [
                "codex-work · Business · no plan usage: Synthetic API key sign-in.",
                "codex-personal · Plus · no plan usage: Synthetic API key sign-in; error: synthetic failure",
            ]
        );
        // A failed query keeps the earlier reading and says so.
        let mut accounts = s.account_usage.clone();
        accounts[2].status.error = Some("synthetic failure".into());
        accounts[2].status.live = false;
        let text = format_usage_with(&accounts, NOW, &|_| 0);
        assert!(
            text.lines()
                .nth(2)
                .unwrap()
                .ends_with(" · cached, read 1m ago; error: synthetic failure"),
            "{text}"
        );
        // An Antigravity sign-in TTAM cannot use says why: expired without a
        // reading, expired beside a cached one, and kept where TTAM does not
        // read it, which is no lack of plan usage.
        let expired_words = ttam_core::antigravity_usage::WORDS.expired;
        let antigravity = &s.account_usage[3];
        let mut unread = antigravity.clone();
        unread.windows.clear();
        unread.observed_at_ms = None;
        unread.status = AccountStatus {
            unusable: Some(Unusable::Expired),
            unavailable: Some(expired_words.into()),
            ..AccountStatus::default()
        };
        let mut cached = antigravity.clone();
        cached.observed_at_ms = Some(NOW - 40 * 60_000);
        cached.note = Some(expired_words.into());
        cached.status = AccountStatus {
            unusable: Some(Unusable::Expired),
            ..AccountStatus::default()
        };
        let mut elsewhere = unread.clone();
        elsewhere.status = AccountStatus {
            unusable: Some(Unusable::NotReadHere),
            unavailable: Some("Synthetic sign-in kept elsewhere.".into()),
            ..AccountStatus::default()
        };
        let text = format_usage_with(&[unread, cached, elsewhere], NOW, &|_| 0);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0], "Antigravity · no reading: sign-in expired: start Antigravity",
            "{text}"
        );
        assert!(
            lines[1].ends_with(" · cached, read 40m ago; sign-in expired: start Antigravity"),
            "{text}"
        );
        assert_eq!(
            lines[2], "Antigravity · no reading: Synthetic sign-in kept elsewhere.",
            "{text}"
        );
        assert_eq!(
            format_usage_with(&[], NOW, &|_| 0),
            format!(
                "No {} home was found.\n",
                ttam_core::providers::joined(|spec| spec.label, "or")
            )
        );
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

    fn home(entry: &AccountUsage, present: Option<bool>) -> ttam_core::model::HomeInfo {
        ttam_core::model::HomeInfo {
            id: entry.home_id.clone(),
            provider: entry.provider,
            label: entry.profile.clone(),
            path: format!("/invented/{}", entry.profile),
            present,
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
        assert_eq!(
            account_limits(&row, NOW),
            ["independent window reason", "weekly limit"]
        );
        row.windows[1].resets_at_ms = Some(NOW);
        assert_eq!(account_limits(&row, NOW), ["weekly limit"]);
    }

    #[test]
    fn reached_limits_are_marked_while_their_window_runs() {
        let read = |row: &AccountUsage| account_limits(row, NOW);
        let mut row = entry("work", Some(MIN));
        row.windows[1].limited = Some("weekly_limit".into());
        assert_eq!(read(&row), ["weekly limit"]);
        // The week has restarted since.
        row.windows[1].resets_at_ms = Some(NOW - 1);
        assert!(read(&row).is_empty());
        let mut row = entry("work", Some(MIN));
        row.status.limited = Some("five_hour".into());
        assert_eq!(own_limit(&row), Some("five_hour"));
        assert_eq!(read(&row), ["5h limit"]);
        row.windows[0].limited = Some("five_hour".into());
        row.status.limit_from_window = true;
        assert!(own_limit(&row).is_none());
        assert_eq!(read(&row), ["5h limit"]);
        row.windows[0].limited = None;
        row.status.limited = Some("spend_cap".into());
        row.status.limit_from_window = false;
        assert_eq!(own_limit(&row), Some("spend_cap"));
        assert_eq!(read(&row), ["spend cap"]);
        // A window's reason that names no period, which the entry repeats
        // while the window runs, is said once, and not after its reset.
        row.windows[0].limited = Some("synthetic_lock".into());
        row.status.limited = Some("synthetic_lock".into());
        row.status.limit_from_window = true;
        assert_eq!(read(&row), ["synthetic lock"]);
        row.windows[0].resets_at_ms = Some(NOW - 1);
        assert!(read(&row).is_empty());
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
    fn group_text(
        entries: &[AccountUsage],
        homes: &[ttam_core::model::HomeInfo],
        at: usize,
    ) -> String {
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
