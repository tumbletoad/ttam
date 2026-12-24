//! What Claude Code keeps of an account's usage: the answer in its account
//! file, and the status line's records beside it.

use super::{
    BUDGET_SPENT, CACHED_NOTE, Diagnostics, Lenient, lenient_list, metadata_label, percentage,
    timestamp, unread, valid_observation,
};
use crate::claude_sign_in::CLAUDE_MAX;
use crate::files::{open_regular, regular_stamp};
use crate::model::{
    AccountReading, AccountUsage, Home, Provider, Record, UsageWindow, WindowKind, same_scope,
};
use crate::sign_in::Account;
use crate::wire::MAX_SAFE_INTEGER;
use serde::Deserialize;
use std::io::{BufReader, Read};
use std::path::Path;

/// The source of a status line reading while it is live, and once not.
pub(crate) const STATUSLINE_SOURCE: &str = "live Claude statusline cache";
pub(crate) const STATUSLINE_CACHED: &str = "cached Claude statusline cache";
/// The source of a usage answer Claude Code saved in its account file,
/// while it is live.
pub(crate) const SAVED_SOURCE: &str = "live Claude Code usage cache";
const SAVED_NOTE: &str =
    "Claude Code saved this answer of Claude's usage service less than five minutes ago.";

pub(crate) const STATUSLINE_NOTE: &str = "Timestamped statusline observation; plan and limit metadata can come from the local account cache.";
/// What a row says of a status line record that gives it its time.
static STATUSLINE: Record = Record {
    source: STATUSLINE_CACHED,
    note: Some(STATUSLINE_NOTE),
    live_source: STATUSLINE_SOURCE,
    live_note: Some(STATUSLINE_NOTE),
};

// Ordinary derived structs stream unknown branches into serde's IgnoredAny.
// No Value, flatten, credential, token, email or profile-content fields exist.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeRoot {
    oauth_account: Option<ClaudeAccount>,
    cached_usage_utilization: Option<ClaudeCache>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeAccount {
    organization_type: Option<String>,
    organization_rate_limit_tier: Option<String>,
    #[serde(default, deserialize_with = "crate::token_usage::lenient")]
    plan_display_name: Option<String>,
    #[serde(default, deserialize_with = "crate::token_usage::lenient")]
    billing_type: Option<String>,
    #[serde(default, deserialize_with = "crate::token_usage::lenient")]
    profile_fetched_at: Option<u64>,
    account_uuid: Option<String>,
    /// Read as the sign-in check reads it, so that both name one sign-in.
    #[serde(default, deserialize_with = "crate::token_usage::lenient")]
    organization_uuid: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeCache {
    account_uuid: Option<String>,
    fetched_at_ms: Option<u64>,
    /// Read by [`claude_usage`], so that a malformed answer leaves the
    /// account and the plan readable.
    utilization: Option<Box<serde_json::value::RawValue>>,
}
/// Claude's usage answer: what its usage service returns, what Claude Code
/// returns from its `get_usage` control request as `rate_limits`, and what it
/// caches in the account file. Same field names and units in all three.
#[derive(Deserialize)]
struct ClaudeUtilization {
    five_hour: Option<ClaudeWindow>,
    seven_day: Option<ClaudeWindow>,
    #[serde(alias = "lockedReason")]
    locked_reason: Option<String>,
    #[serde(alias = "extraUsage")]
    extra_usage: Option<ExtraUsage>,
    // The scoped entries below are newer and their shapes are not documented.
    // A malformed entry is skipped; it never hides the windows above.
    #[serde(default)]
    seven_day_opus: Option<Lenient<ClaudeWindow>>,
    #[serde(default)]
    seven_day_sonnet: Option<Lenient<ClaudeWindow>>,
    #[serde(default, deserialize_with = "lenient_list")]
    limits: Vec<ClaudeLimit>,
    #[serde(default, deserialize_with = "lenient_list")]
    model_scoped: Vec<ClaudeModelLimit>,
}
#[derive(Deserialize)]
struct ClaudeWindow {
    utilization: Option<f64>,
    #[serde(default)]
    resets_at: ResetsAt,
    #[serde(alias = "lockedReason")]
    locked_reason: Option<String>,
}
/// An entry of `limits`: every limit of the account, each with a kind
/// (`weekly_all`, `weekly_scoped`, ...), a group (`weekly`, ...) and, for a
/// limit on part of the usage, a scope.
#[derive(Deserialize)]
struct ClaudeLimit {
    kind: Option<String>,
    group: Option<String>,
    percent: Option<f64>,
    #[serde(default)]
    resets_at: ResetsAt,
    #[serde(default)]
    scope: Option<Lenient<ClaudeScope>>,
    #[serde(alias = "lockedReason")]
    locked_reason: Option<String>,
}
#[derive(Deserialize)]
struct ClaudeScope {
    #[serde(default)]
    model: Option<Lenient<ScopeName>>,
    #[serde(default)]
    surface: Option<Lenient<ScopeName>>,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum ScopeName {
    Named {
        display_name: Option<String>,
        id: Option<String>,
    },
    Text(String),
}
impl ScopeName {
    fn label(self) -> Option<String> {
        match self {
            Self::Named { display_name, id } => display_name
                .as_deref()
                .and_then(metadata_label)
                .or_else(|| id.as_deref().and_then(metadata_label)),
            Self::Text(text) => metadata_label(&text),
        }
    }
}
/// An entry of `model_scoped`: one model family's limit.
#[derive(Deserialize)]
struct ClaudeModelLimit {
    display_name: Option<String>,
    utilization: Option<f64>,
    #[serde(default)]
    resets_at: ResetsAt,
    #[serde(alias = "lockedReason")]
    locked_reason: Option<String>,
}

/// When a Claude limit resets, in Unix milliseconds. The service gives an
/// RFC 3339 string or Unix seconds. Anything else, or a time outside
/// JavaScript's safe range, is no reset time and keeps the rest of its entry.
#[derive(Default)]
struct ResetsAt(Option<u64>);
impl<'de> Deserialize<'de> for ResetsAt {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Text(String),
            Seconds(f64),
            Other(serde::de::IgnoredAny),
        }
        let ms = match Raw::deserialize(deserializer)? {
            Raw::Text(text) => timestamp(&text),
            // Rounded, since a decimal fraction of a second is not exact in
            // binary. Saturates: NaN and a time before 1970 become 0, a
            // huge one u64::MAX, and the range below drops both.
            Raw::Seconds(seconds) => Some((seconds * 1000.0).round() as u64),
            Raw::Other(_) => None,
        };
        Ok(Self(ms.filter(|ms| (1..=MAX_SAFE_INTEGER).contains(ms))))
    }
}

/// A Claude limit's period from its group or kind name, such as
/// `weekly_scoped`: its kind and its length when the name says it. `None`
/// when it names no period this knows.
fn known_period(limit: &ClaudeLimit) -> Option<(WindowKind, Option<u64>)> {
    let names = [limit.group.as_deref(), limit.kind.as_deref()];
    names.into_iter().flatten().find_map(|name| {
        let name = name.to_ascii_lowercase();
        let minutes = if name.starts_with("weekly") || name.starts_with("seven_day") {
            10_080
        } else if name.starts_with("daily") {
            1440
        } else if name.starts_with("five_hour") {
            300
        } else if name.starts_with("monthly") {
            return Some((WindowKind::Monthly, None));
        } else {
            return None;
        };
        Some((WindowKind::of_minutes(minutes), Some(minutes)))
    })
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ExtraUsage {
    Details {
        is_enabled: Option<bool>,
        utilization: Option<f64>,
        used_credits: Option<f64>,
        monthly_limit: Option<f64>,
    },
    Label(String),
    Enabled(bool),
}

impl ExtraUsage {
    fn label(self) -> Option<String> {
        match self {
            Self::Label(label) => metadata_label(&label),
            Self::Enabled(enabled) => Some(
                if enabled {
                    "extra usage enabled"
                } else {
                    "extra usage disabled"
                }
                .into(),
            ),
            Self::Details {
                is_enabled,
                utilization,
                used_credits,
                monthly_limit,
            } => {
                if is_enabled == Some(false) {
                    return Some("extra usage disabled".into());
                }
                if let Some(percent) = utilization.and_then(percentage) {
                    return Some(format!("extra usage {percent:.0}%"));
                }
                if let (Some(used), Some(limit)) = (used_credits, monthly_limit)
                    && used.is_finite()
                    && limit.is_finite()
                    && used >= 0.0
                    && limit > 0.0
                {
                    return Some(format!("extra usage {:.0}%", used / limit * 100.0));
                }
                is_enabled.map(|_| "extra usage enabled".into())
            }
        }
    }
}

/// Whether the Claude account file at `path` holds a usage reading of the
/// account it names that was fetched before `since_ms`: Claude Code 2.1.330
/// answers a usage query from it when its own fetch fails, whichever
/// organization or plan it was for. A successful fetch rewrites it.
/// Returns `None` when the file cannot be read.
pub(crate) fn claude_cache_before(path: &Path, since_ms: u64) -> Option<bool> {
    let Some(stamp) = regular_stamp(path) else {
        let absent = crate::sign_in::without_regular_file(path)? == Account::Absent;
        return absent.then_some(false);
    };
    if stamp.length > CLAUDE_MAX as u64 {
        return None;
    }
    let file = open_regular(path).ok()??;
    let root: ClaudeRoot = serde_json::from_reader(BufReader::new(file.take(stamp.length))).ok()?;
    let account = root.oauth_account.and_then(|account| account.account_uuid);
    Some(root.cached_usage_utilization.is_some_and(|cache| {
        cache.account_uuid == account && cache.fetched_at_ms.is_some_and(|at| at < since_ms)
    }))
}

/// The reading of a Claude account file, and the account the file names:
/// `None` when it cannot be read. A cached reading fetched before `since_ms`
/// is of the sign-in before: Claude Code keeps it across a switch of the
/// organization, since it names only the account.
pub(super) fn read_claude(
    path: &Path,
    home: &Home,
    since_ms: u64,
    at_ms: u64,
    budget: &mut usize,
    diagnostics: &mut Diagnostics,
) -> (AccountReading, Option<Account>) {
    let mut reading = unread(Provider::Claude, home);
    let Some(stamp) = regular_stamp(path) else {
        return (reading, crate::sign_in::without_regular_file(path));
    };
    if stamp.length > CLAUDE_MAX as u64 {
        return (reading, Some(Account::NotRead));
    }
    if stamp.length > *budget as u64 {
        diagnostics.warn("budget", BUDGET_SPENT);
        return (reading, None);
    }
    let parsed = (|| -> Option<ClaudeRoot> {
        let file = open_regular(path).ok()??;
        *budget = budget.saturating_sub(stamp.length as usize);
        let reader = BufReader::new(file.take(stamp.length));
        let mut deserializer = serde_json::Deserializer::from_reader(reader);
        let root = ClaudeRoot::deserialize(&mut deserializer).ok()?;
        deserializer.end().ok()?;
        Some(root)
    })();
    let Some(root) = parsed else {
        diagnostics.warn(
            "claude-parse",
            "Claude account cache is unreadable or incomplete; usage remains unknown.",
        );
        return (reading, None);
    };
    if let Some(account) = &root.oauth_account {
        claude_plan(account, &mut reading, at_ms);
    }
    let current_id = root
        .oauth_account
        .as_ref()
        .and_then(|account| account.account_uuid.as_deref())
        .filter(|id| !id.is_empty());
    let named = Some(crate::claude_sign_in::identity(
        current_id,
        root.oauth_account
            .as_ref()
            .and_then(|account| account.organization_uuid.as_deref()),
    ));
    let Some(cache) = root.cached_usage_utilization else {
        return (reading, named);
    };
    if current_id.is_none() || current_id != cache.account_uuid.as_deref() {
        diagnostics.warn(
            "claude-account",
            "Claude cached usage does not match the current account; cached limits were ignored.",
        );
        return (reading, named);
    }
    let Some(observed) = cache
        .fetched_at_ms
        .filter(|value| valid_observation(*value, at_ms))
    else {
        diagnostics.warn(
            "claude-time",
            "Claude cached usage has no valid observation timestamp; cached limits were ignored.",
        );
        return (reading, named);
    };
    if observed < since_ms || Some(observed) < reading.unbilled_profile_ms {
        return (reading, named);
    }
    let Some(answer) = cache.utilization else {
        return (reading, named);
    };
    let usage = claude_usage(answer.get().as_bytes(), reading.row.clone(), observed);
    if let Err(Malformed) = usage {
        diagnostics.warn(
            "claude-parse",
            "Claude account cache holds a usage answer that could not be read; usage remains unknown.",
        );
    }
    if let Ok(Some(mut usage)) = usage {
        usage.unbilled_profile_ms = reading.unbilled_profile_ms;
        reading = usage;
        reading.saved = Some(crate::model::Saved {
            fetched_at_ms: observed,
        });
        let row = &mut reading.row;
        row.source = format!(
            "cached Claude usage ({} cachedUsageUtilization)",
            path.file_name().unwrap_or_default().to_string_lossy()
        );
        row.note = Some(CACHED_NOTE.into());
        reading.live = Some(crate::model::Live {
            source: SAVED_SOURCE.into(),
            note: Some(SAVED_NOTE.into()),
        });
    }
    (reading, named)
}

/// Bytes that are not a Claude usage answer.
#[derive(Debug)]
pub(crate) struct Malformed;

/// `row` with the Claude usage answer in `bytes`, read at `observed_at_ms`,
/// as one record. No reading when the answer holds no window, no
/// reason the account is limited and no extra usage. A window the answer
/// reports as absent stays absent: it is never 0%.
pub(crate) fn claude_usage(
    bytes: &[u8],
    row: AccountUsage,
    observed_at_ms: u64,
) -> Result<Option<AccountReading>, Malformed> {
    let usage: ClaudeUtilization = serde_json::from_slice(bytes).map_err(|_| Malformed)?;
    let mut reading = AccountReading::new(row);
    usage.apply(&mut reading, observed_at_ms);
    let status = &reading.row.status;
    if !reading.has_windows() && status.limited.is_none() && status.extra_usage.is_none() {
        return Ok(None);
    }
    reading.row.observed_at_ms = Some(observed_at_ms);
    Ok(Some(reading))
}

impl ClaudeUtilization {
    fn apply(self, reading: &mut AccountReading, observed_at_ms: u64) {
        let window = |scope: Option<String>,
                      (kind, window_minutes, label): (WindowKind, Option<u64>, Option<String>),
                      used: Option<f64>,
                      resets_at: ResetsAt,
                      limited: Option<&str>| {
            Some(UsageWindow {
                scope,
                kind,
                label,
                used_percent: used.and_then(percentage)?,
                window_minutes,
                resets_at_ms: resets_at.0,
                limited: limited.and_then(metadata_label),
                observed_at_ms,
                earlier: None,
            })
        };
        let session = (WindowKind::Session, Some(300), None);
        let week = (WindowKind::Weekly, Some(10_080), None);
        let mut windows = Vec::new();
        for (own, period) in [(self.five_hour, session), (self.seven_day, week.clone())] {
            if let Some(own) = own {
                windows.extend(window(
                    None,
                    period,
                    own.utilization,
                    own.resets_at,
                    own.locked_reason.as_deref(),
                ));
            }
        }
        let repeated: Vec<(String, ClaudeModelLimit)> = self
            .model_scoped
            .into_iter()
            .filter_map(|limit| {
                Some((
                    limit.display_name.as_deref().and_then(metadata_label)?,
                    limit,
                ))
            })
            .collect();
        // `limits` names the period, and repeats the account's own windows
        // without a scope. `model_scoped` repeats the weekly scoped limits
        // without a period. A repeat is one more report of the same window,
        // which the reading takes as one.
        for limit in self.limits {
            let known = known_period(&limit);
            let account_wide = limit
                .kind
                .as_deref()
                .is_some_and(|kind| kind.to_ascii_lowercase().ends_with("_all"));
            let scope = match limit.scope {
                // Without a scope, only an entry whose kind says it covers
                // the whole account, over a period this knows. A scoped kind
                // whose scope is missing, or another surface's limit, does
                // not.
                None if known.is_none() || !account_wide => continue,
                None => None,
                Some(scope) => {
                    let name = scope.value().and_then(|scope| {
                        scope
                            .model
                            .and_then(Lenient::value)
                            .and_then(ScopeName::label)
                            .or_else(|| {
                                scope
                                    .surface
                                    .and_then(Lenient::value)
                                    .and_then(ScopeName::label)
                            })
                    });
                    match name {
                        Some(name) => Some(name),
                        None => continue,
                    }
                }
            };
            let names = [limit.group.as_deref(), limit.kind.as_deref()];
            let label = names.into_iter().flatten().find_map(metadata_label);
            let period = match (known, label) {
                (Some((kind, minutes)), _) => (kind, minutes, None),
                // An entry that names no period at all, for a scope that
                // `model_scoped` lists, is the weekly limit it repeats.
                (None, None)
                    if repeated
                        .iter()
                        .any(|(name, _)| same_scope(scope.as_deref(), Some(name))) =>
                {
                    (WindowKind::Weekly, None, None)
                }
                // A period this does not know keeps the provider's name.
                (None, label) => (WindowKind::Other, None, label),
            };
            windows.extend(window(
                scope,
                period,
                limit.percent,
                limit.resets_at,
                limit.locked_reason.as_deref(),
            ));
        }
        for (name, limit) in repeated {
            windows.extend(window(
                Some(name),
                (WindowKind::Weekly, None, None),
                limit.utilization,
                limit.resets_at,
                limit.locked_reason.as_deref(),
            ));
        }
        for (name, scoped) in [
            ("Opus", self.seven_day_opus),
            ("Sonnet", self.seven_day_sonnet),
        ] {
            if let Some(scoped) = scoped.and_then(Lenient::value) {
                windows.extend(window(
                    Some(name.into()),
                    week.clone(),
                    scoped.utilization,
                    scoped.resets_at,
                    scoped.locked_reason.as_deref(),
                ));
            }
        }
        let reason = self.locked_reason.as_deref().and_then(metadata_label);
        reading.row.status.limited = crate::model::limit_window(&mut windows, reason);
        reading.observe(observed_at_ms, windows);
        let status = &mut reading.row.status;
        status.extra_usage = self.extra_usage.and_then(ExtraUsage::label);
    }
}

/// Every status line file written since `since_ms`, and not too old at
/// `at_ms`, is one more report of the account-wide windows, which says its
/// own source where it gives the row its time. They are taken newest first,
/// so that an older file cannot undo what a newer one kept of an earlier
/// report.
pub(super) fn merge_statusline(
    reading: &mut AccountReading,
    readings: &[crate::claude_status::StatuslineReading],
    at_ms: u64,
    since_ms: u64,
) {
    let since_ms = since_ms.max(reading.unbilled_profile_ms.unwrap_or_default());
    let mut usable: Vec<_> = readings
        .iter()
        .filter(|r| {
            r.written_at_ms > 0
                && r.written_at_ms >= since_ms
                && r.written_at_ms <= at_ms.saturating_add(300_000)
                && at_ms.saturating_sub(r.written_at_ms) <= 86_400_000
                && !r.windows.is_empty()
        })
        .collect();
    usable.sort_by_key(|r| std::cmp::Reverse(r.written_at_ms));
    let Some(newest) = usable.first().map(|r| r.written_at_ms) else {
        return;
    };
    for r in usable {
        reading.observe_record(&STATUSLINE, r.written_at_ms, r.windows.iter().cloned());
    }
    reading.row.observed_at_ms = reading.row.observed_at_ms.max(Some(newest));
    // Without a saved answer the status line is the reading's own.
    if reading.saved.is_none() {
        reading.row.source = STATUSLINE_CACHED.into();
        reading.row.note = Some(STATUSLINE_NOTE.into());
        reading.live = Some(crate::model::Live {
            source: STATUSLINE_SOURCE.into(),
            note: Some(STATUSLINE_NOTE.into()),
        });
    }
}

/// A rate limit can describe a seat within a different plan. Prefer the
/// display name, then the organization type, before inferring a plan from it.
fn claude_plan(account: &ClaudeAccount, reading: &mut AccountReading, at_ms: u64) {
    if let Some(name) = account
        .plan_display_name
        .as_deref()
        .filter(|name| plan_display_name(name))
    {
        reading.row.plan = metadata_label(&format!("Claude {name}"));
        return;
    }
    let kind = account.organization_type.as_deref().unwrap_or("");
    let tier = account
        .organization_rate_limit_tier
        .as_deref()
        .unwrap_or("");
    let plans = [
        ("claude_max", "Claude Max"),
        ("claude_pro", "Claude Pro"),
        ("claude_team", "Claude Team"),
        ("claude_enterprise", "Claude Enterprise"),
        ("claude_free", "Claude Free"),
    ];
    let Some((marker, plan)) = plans
        .into_iter()
        .find(|(marker, _)| kind == *marker)
        .or_else(|| plans.into_iter().find(|(marker, _)| tier.contains(marker)))
    else {
        return;
    };
    // Claude Code can retain both the old personal tier and its usage
    // after billing ends. "none" alone does not establish a free plan.
    if matches!(marker, "claude_max" | "claude_pro")
        && account.billing_type.as_deref() == Some("none")
    {
        reading.unbilled_profile_ms = Some(
            account
                .profile_fetched_at
                .filter(|&t| t <= at_ms)
                .unwrap_or_default(),
        );
        reading.row.note =
            Some("Claude Code reports no billing. The current plan is unknown.".into());
        return;
    }
    reading.row.plan = Some(if marker == "claude_max" && tier.ends_with("_20x") {
        format!("{plan} 20x")
    } else {
        plan.into()
    });
}

/// Whether `name` has the shape Claude Code 2.1.330 requires of a plan
/// display name, `^[\p{L}\p{N}](?:[\p{L}\p{N} .+-]{0,38}[\p{L}\p{N}+])?$`,
/// with the standard library's letters and digits, which take a little more
/// than those categories: Claude Code checks the name itself before it
/// saves it, so this only keeps anything else in the file off the row.
/// Checked on the value as written, so that nothing is cleaned into passing.
fn plan_display_name(name: &str) -> bool {
    let word = char::is_alphanumeric;
    let chars: Vec<char> = name.chars().take(41).collect();
    let Some((&first, rest)) = chars.split_first() else {
        return false;
    };
    let Some((&last, middle)) = rest.split_last() else {
        return word(first);
    };
    chars.len() <= 40
        && word(first)
        && middle
            .iter()
            .all(|&c| word(c) || matches!(c, ' ' | '.' | '+' | '-'))
        && (word(last) || last == '+')
}

#[cfg(test)]
mod tests;
