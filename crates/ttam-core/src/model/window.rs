//! Usage windows, their scope and when they reset.

use serde::Serialize;

/// How long a usage window runs. An open set in JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowKind {
    /// A rolling window of less than a day, such as five hours.
    Session,
    Weekly,
    /// A month or a billing cycle of 28 to 32 days.
    Monthly,
    /// Any other length, or one the provider names without a known length.
    Other,
}

impl WindowKind {
    /// The kind a window of this length has.
    pub fn of_minutes(minutes: u64) -> Self {
        const DAY: u64 = 1440;
        match minutes {
            0 => Self::Other,
            m if m < DAY => Self::Session,
            m if (6 * DAY..=8 * DAY).contains(&m) => Self::Weekly,
            m if (28 * DAY..=32 * DAY).contains(&m) => Self::Monthly,
            _ => Self::Other,
        }
    }
}

/// One limit on an account's plan usage: on the whole account, or on the
/// part its `scope` names.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageWindow {
    /// What part of the account's usage the limit covers, for example a
    /// model family, compared without case. `None`: the whole account.
    pub scope: Option<String>,
    pub kind: WindowKind,
    /// The provider's name for a window of kind `Other`, when it gives one.
    pub label: Option<String>,
    pub used_percent: f64,
    /// `None` when the provider does not say how long the window is.
    #[serde(with = "crate::wire::safe_opt")]
    pub window_minutes: Option<u64>,
    #[serde(with = "crate::wire::safe_opt")]
    pub resets_at_ms: Option<u64>,
    /// Why this window blocks usage, when the provider says it does.
    pub limited: Option<String>,
    /// When this window was read. It can be older than the account's
    /// reading, for example when a newer source updated only some windows.
    #[serde(with = "crate::wire::safe")]
    pub observed_at_ms: u64,
    /// The oldest reading of the last hour that this TTAM took of the same
    /// window, 15 minutes or more before this one. `None` when it has none,
    /// for a window that names no reset, and in a reading that is not shown
    /// yet.
    pub earlier: Option<EarlierShare>,
}

/// What floating point can add to the difference of two shares, in percent:
/// a provider's 0.048 and 0.028 left are 95.19999999999999% and 97.2% used.
pub const SHARE_ERROR: f64 = 1e-6;

/// How much of a window was used when it was read before.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct EarlierShare {
    pub used_percent: f64,
    #[serde(with = "crate::wire::safe")]
    pub observed_at_ms: u64,
}

/// At most this many limits are kept and shown per account.
pub(crate) const WINDOWS_MAX: usize = 16;

/// What tells a window from the other windows of its scope: its kind, and
/// for kind other its label and its length. A session or weekly window of
/// another length is the same period.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Period {
    pub kind: WindowKind,
    pub label: Option<String>,
    pub minutes: Option<u64>,
}

impl Period {
    pub const SESSION: Self = Self::of_kind(WindowKind::Session);
    pub const WEEK: Self = Self::of_kind(WindowKind::Weekly);

    const fn of_kind(kind: WindowKind) -> Self {
        Self {
            kind,
            label: None,
            minutes: None,
        }
    }

    /// The period a provider's reason for a limit names, in the words
    /// providers use for it: `weekly_limit` names the week.
    pub fn named_by(reason: &str) -> Option<Self> {
        let words = reason.trim().to_ascii_lowercase();
        match words.strip_suffix("_limit").unwrap_or(&words) {
            "weekly" | "secondary" | "seven_day" | "week" => Some(Self::WEEK),
            "primary" | "five_hour" | "5h" | "session" => Some(Self::SESSION),
            _ => None,
        }
    }
}

/// Where a record says why the whole account is limited: a `reason` that
/// names the period of one of the record's own account-wide `windows` is
/// that window's, so it ends when that window does
/// ([`UsageWindow::current`]). The reason when it names none of them.
pub(crate) fn limit_window(windows: &mut [UsageWindow], reason: Option<String>) -> Option<String> {
    let named = Period::named_by(reason.as_deref()?);
    match windows
        .iter_mut()
        .find(|w| w.scope.is_none() && Some(w.period()) == named)
    {
        Some(window) => {
            window.limited = window.limited.take().or(reason);
            None
        }
        None => reason,
    }
}

/// Whether two scopes are the same, ignoring case. `None` is the whole
/// account.
pub fn same_scope(left: Option<&str>, right: Option<&str>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.trim().eq_ignore_ascii_case(right.trim()),
        (left, right) => left.is_none() && right.is_none(),
    }
}

impl UsageWindow {
    pub fn period(&self) -> Period {
        let other = self.kind == WindowKind::Other;
        Period {
            kind: self.kind,
            label: self.label.clone().filter(|_| other),
            minutes: self.window_minutes.filter(|_| other),
        }
    }

    /// Whether `other` reports the same limit: one scope and one period.
    /// Two windows that differ in either are two limits, also when their
    /// names read the same.
    pub fn same_limit(&self, other: &Self) -> bool {
        same_scope(self.scope.as_deref(), other.scope.as_deref()) && self.period() == other.period()
    }

    /// Whether the window has not ended by `at_ms`: its reset has not
    /// passed, or without one, its length since it was observed, since a
    /// window that shows usage had begun by then. Without either it has not.
    pub fn current(&self, at_ms: u64) -> bool {
        let end = self.resets_at_ms.or_else(|| {
            self.window_minutes.map(|minutes| {
                self.observed_at_ms
                    .saturating_add(minutes.saturating_mul(60_000))
            })
        });
        end.is_none_or(|end| end > at_ms)
    }
}
