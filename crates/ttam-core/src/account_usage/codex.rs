//! The rate limits that Codex writes into its session files, its rollouts.

use super::{BUDGET_SPENT, CACHED_NOTE, empty, metadata_label, percentage, valid_observation};
use crate::diagnostics::Diagnostics;
use crate::files::{Stamp, open_regular, regular_stamp};
use crate::model::{
    AccountReading, Credits, Home, Provider, UsageWindow, WINDOWS_MAX, WindowKind, unix_ms,
};
use serde::Deserialize;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const TAIL_MAX: usize = 256 * 1024;
const LINE_MAX: usize = 64 * 1024;

pub(crate) const CODEX_CACHED_SOURCE: &str = "cached Codex rollout rate_limits";
/// The source and note of a Codex rollout record while it is live.
pub(crate) const CODEX_ROLLOUT_SOURCE: &str = "live Codex rollout rate_limits";
const CODEX_ROLLOUT_NOTE: &str =
    "A Codex session wrote these rate limits less than five minutes ago.";

fn directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum CreditBalance {
    Text(String),
    Number(serde_json::Number),
}
impl CreditBalance {
    pub(crate) fn label(self) -> Option<String> {
        match self {
            Self::Text(text) => metadata_label(&text),
            Self::Number(number) => metadata_label(&number.to_string()),
        }
    }
}

/// The newest rollouts of the three days up to `at_ms`.
pub(super) fn discover_codex(home: &Path, at_ms: u64, diagnostics: &mut Diagnostics) -> Vec<Stamp> {
    let sessions = home.join("sessions");
    if !directory(home) || !directory(&sessions) {
        return Vec::new();
    }
    let Ok(today) = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(at_ms) * 1_000_000)
        .map(time::OffsetDateTime::date)
    else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for days in 0..3 {
        let Some(date) = today.checked_sub(time::Duration::days(days)) else {
            continue;
        };
        let year = sessions.join(format!("{:04}", date.year()));
        let month = year.join(format!("{:02}", date.month() as u8));
        let day = month.join(format!("{:02}", date.day()));
        if !directory(&year) || !directory(&month) || !directory(&day) {
            continue;
        }
        let Ok(entries) = fs::read_dir(day) else {
            diagnostics.warn("codex-directory", "A recent Codex cache directory is unreadable; cached usage coverage is incomplete.");
            continue;
        };
        for (count, entry) in entries.enumerate() {
            crate::watch::progress();
            if count == 256 {
                diagnostics.warn("codex-files", "Recent Codex cache discovery is limited to 256 files per day; cached usage coverage is incomplete.");
                break;
            }
            let Ok(entry) = entry else {
                continue;
            };
            if entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "jsonl")
                && let Some(stamp) = regular_stamp(&entry.path())
            {
                candidates.push(stamp);
            }
        }
    }
    candidates.sort_by(|left, right| {
        right
            .modified
            .cmp(&left.modified)
            .then_with(|| right.path.cmp(&left.path))
    });
    candidates.truncate(3);
    candidates
}

#[derive(Deserialize)]
struct CodexRecord {
    timestamp: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    payload: CodexPayload,
}
#[derive(Deserialize)]
struct CodexPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    rate_limits: Option<CodexLimits>,
}
/// A Codex rate-limit bucket, as rollouts (snake_case) and the app-server
/// (camelCase) spell it.
#[derive(Debug, Deserialize)]
pub(crate) struct CodexLimits {
    /// `codex` for the account's own limits. Another ID is a separate
    /// bucket, read as scoped windows.
    #[serde(alias = "limitId")]
    pub(crate) limit_id: Option<String>,
    #[serde(alias = "limitName")]
    limit_name: Option<String>,
    primary: Option<CodexWindow>,
    secondary: Option<CodexWindow>,
    #[serde(alias = "planType")]
    pub(crate) plan_type: Option<String>,
    credits: Option<CodexCredits>,
    #[serde(alias = "rateLimitReachedType")]
    rate_limit_reached_type: Option<String>,
}
#[derive(Debug, Deserialize)]
struct CodexCredits {
    #[serde(default, alias = "hasCredits")]
    has_credits: bool,
    #[serde(default)]
    unlimited: bool,
    balance: Option<CreditBalance>,
}
#[derive(Debug, Deserialize)]
struct CodexWindow {
    #[serde(alias = "usedPercent")]
    used_percent: Option<f64>,
    #[serde(alias = "windowDurationMins")]
    window_minutes: Option<u64>,
    #[serde(alias = "resetsAt")]
    resets_at: Option<u64>,
}

impl CodexLimits {
    /// What another bucket covers: its name, else its ID.
    pub(crate) fn scope(&self, id: &str) -> Option<String> {
        self.limit_name
            .as_deref()
            .and_then(metadata_label)
            .or_else(|| metadata_label(id))
    }

    /// Why the bucket blocks usage, when Codex says it does.
    pub(crate) fn limited(&self) -> Option<String> {
        self.rate_limit_reached_type
            .as_deref()
            .and_then(metadata_label)
    }

    pub(crate) fn credits(&self) -> Option<Credits> {
        self.credits.as_ref().map(|credits| Credits {
            has_credits: credits.has_credits,
            unlimited: credits.unlimited,
            balance: credits.balance.clone().and_then(CreditBalance::label),
        })
    }

    /// The bucket's windows under `scope`, read at `observed_at_ms`, as they
    /// are listed: the reading takes two of one period as one. A window's kind follows its duration. Without one,
    /// `secondary` is the week, and `primary` is the five-hour window, or the
    /// month on the Free and Go plans (`plan`, the bucket's own when it names
    /// one); without a plan either, it is of kind `other` and says `primary`.
    /// A limit marks every window of a scoped bucket, since Codex does not
    /// say which one binds.
    pub(crate) fn windows(
        &self,
        scope: Option<String>,
        plan: Option<&str>,
        observed_at_ms: u64,
    ) -> Vec<UsageWindow> {
        let primary = match self.plan_type.as_deref().or(plan).map(str::trim) {
            Some(p) if p.eq_ignore_ascii_case("free") || p.eq_ignore_ascii_case("go") => {
                (WindowKind::Monthly, None)
            }
            Some(_) => (WindowKind::Session, None),
            None => (WindowKind::Other, Some("primary")),
        };
        let limited = scope.as_ref().and_then(|_| self.limited());
        [
            (&self.primary, primary),
            (&self.secondary, (WindowKind::Weekly, None)),
        ]
        .into_iter()
        .filter_map(|(window, (kind, label))| {
            let window = window.as_ref()?;
            let window_minutes = window
                .window_minutes
                .filter(|value| (1..=525_600).contains(value));
            let (kind, label) = match window_minutes {
                Some(minutes) => (WindowKind::of_minutes(minutes), None),
                None => (kind, label.map(str::to_owned)),
            };
            Some(UsageWindow {
                scope: scope.clone(),
                kind,
                label,
                used_percent: percentage(window.used_percent?)?,
                window_minutes,
                resets_at_ms: window
                    .resets_at
                    .and_then(|value| value.checked_mul(1000))
                    .filter(|value| *value > 0),
                limited: limited.clone(),
                observed_at_ms,
                earlier: None,
            })
        })
        .collect()
    }
}

/// Records observed before `since_ms` are not used. Of each bucket the
/// newest record is read, and of two of one time the later one: a newer
/// record reads the same counter later.
pub(super) fn read_codex(
    home: &Home,
    stamps: &[Stamp],
    since_ms: u64,
    at_ms: u64,
    budget: &mut usize,
    diagnostics: &mut Diagnostics,
) -> AccountReading {
    // The account's own bucket.
    let mut own: Option<(u64, CodexLimits)> = None;
    // Other buckets, in the order first read: `(observed, ID, scope,
    // record)`. Their windows are read once the account's plan is known, as
    // the live reader does.
    let mut scoped: Vec<(u64, String, String, CodexLimits)> = Vec::new();
    for stamp in stamps {
        let amount = TAIL_MAX.min(*budget).min(stamp.length as usize);
        if amount == 0 {
            diagnostics.warn("budget", BUDGET_SPENT);
            break;
        }
        // Reserve before I/O, including errors, so every attempted read is
        // covered by the shared cycle budget.
        *budget = budget.saturating_sub(amount);
        let result = (|| -> std::io::Result<Option<Vec<u8>>> {
            let Some(mut file) = open_regular(&stamp.path)? else {
                return Ok(None);
            };
            file.seek(SeekFrom::Start(stamp.length.saturating_sub(amount as u64)))?;
            let mut tail = Vec::with_capacity(amount);
            file.take(amount as u64).read_to_end(&mut tail)?;
            Ok(Some(tail))
        })();
        let Ok(Some(tail)) = result else {
            diagnostics.warn(
                "codex-read",
                "A Codex usage cache could not be read; cached usage coverage is incomplete.",
            );
            continue;
        };
        for line in tail
            .split(|byte| *byte == b'\n')
            .skip(usize::from(stamp.length > amount as u64))
        {
            if line.is_empty() || line.len() > LINE_MAX {
                continue;
            }
            let Ok(record) = serde_json::from_slice::<CodexRecord>(line) else {
                continue;
            };
            if record.kind != "event_msg" || record.payload.kind.as_deref() != Some("token_count") {
                continue;
            }
            let Some(observed) = record
                .timestamp
                .as_deref()
                .and_then(unix_ms)
                .filter(|value| valid_observation(*value, at_ms) && *value >= since_ms)
            else {
                continue;
            };
            let Some(limits) = record.payload.rate_limits else {
                continue;
            };
            if let Some(id) = limits.limit_id.clone().filter(|id| id != "codex") {
                let Some(scope) = limits.scope(&id) else {
                    continue;
                };
                if limits
                    .windows(Some(scope.clone()), None, observed)
                    .is_empty()
                {
                    continue;
                }
                match scoped.iter().position(|(_, known, ..)| *known == id) {
                    Some(i) if scoped[i].0 <= observed => scoped[i] = (observed, id, scope, limits),
                    Some(_) => {}
                    None if scoped.len() < WINDOWS_MAX => {
                        scoped.push((observed, id, scope, limits))
                    }
                    None => {}
                }
                continue;
            }
            if own
                .as_ref()
                .is_some_and(|(previous, _)| *previous > observed)
            {
                continue;
            }
            let read = !limits.windows(None, None, observed).is_empty()
                || limits
                    .plan_type
                    .as_deref()
                    .and_then(metadata_label)
                    .is_some()
                || limits.limited().is_some()
                || limits.credits.is_some();
            if read {
                own = Some((observed, limits));
            }
        }
    }
    let mut row = empty(Provider::Codex, home);
    let mut windows = Vec::new();
    if let Some((observed, limits)) = &own {
        row.plan = limits.plan_type.as_deref().and_then(metadata_label);
        row.status.credits = limits.credits();
        windows = limits.windows(None, None, *observed);
        row.status.limited = crate::model::limit_window(&mut windows, limits.limited());
    }
    row.observed_at_ms = own
        .as_ref()
        .map(|(observed, _)| *observed)
        .or_else(|| scoped.iter().map(|(at, ..)| *at).max());
    let plan = row.plan.clone();
    let mut reading = AccountReading::new(row);
    if let Some(observed) = reading.row.observed_at_ms {
        reading.row.note = Some(CACHED_NOTE.into());
        reading.live = Some(crate::model::Live {
            source: CODEX_ROLLOUT_SOURCE.into(),
            note: Some(CODEX_ROLLOUT_NOTE.into()),
        });
        reading.observe(observed, windows);
    }
    for (observed, _, scope, limits) in scoped {
        reading.observe(
            observed,
            limits.windows(Some(scope), plan.as_deref(), observed),
        );
    }
    reading
}

#[cfg(test)]
mod tests;
