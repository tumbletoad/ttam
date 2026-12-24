//! How account readings from different sources combine into one row.

#[cfg(test)]
use super::WindowKind;
use super::{Provider, UsageWindow, WINDOWS_MAX};
use serde::Serialize;
use std::time::Duration;

/// What a Claude row says of a record merged into a reading beside the
/// reading's own, when that record gives the row its time: its source and
/// note once it is not live, and while it is.
#[derive(Debug, PartialEq)]
pub struct Record {
    pub source: &'static str,
    pub note: Option<&'static str>,
    pub live_source: &'static str,
    pub live_note: Option<&'static str>,
}

/// An account as its readers know it: its row without windows, and the
/// newest report of each limit, from which the row is made when it is
/// shown, which can be later than it was read. A window can reset in
/// between.
#[derive(Debug, Clone)]
pub struct AccountReading {
    /// Everything shown but `windows`, which [`Self::resolve`] sets.
    /// `status.limited` is only a reason the provider gave for the whole
    /// account, and `observed_at_ms` when the reading was last taken.
    pub row: AccountUsage,
    /// The newest report of each limit, with what its record says of itself
    /// where that is not what the reading says: account-wide limits first,
    /// then scoped ones, each in the order first read. At most
    /// [`WINDOWS_MAX`].
    reports: Vec<(UsageWindow, Option<&'static Record>)>,
    /// The provider's own saved copy of the answer its live route gives,
    /// where the reading holds it. Not in the JSON.
    pub saved: Option<Saved>,
    /// A Claude profile that contradicts the paid tier. Older answers may
    /// belong to that tier even though the account did not change. Zero
    /// withholds the tier without discarding undatable usage history.
    pub(crate) unbilled_profile_ms: Option<u64>,
    /// What the row says while it is live, set by its producer where
    /// nothing stands against it: the reading is of the sign-in seen, which
    /// could be read, of a home that could be looked at, and, for a passive
    /// record, of an account TTAM could identify. `row` is the
    /// reading as it is once it is not live. Only [`Self::resolve`] decides
    /// which. Not in the JSON.
    pub live: Option<Live>,
}

/// How long a reading is live after it was taken, whoever took it, for
/// every provider. Claude's usage service allows less than one request a
/// minute per account, whoever asks (docs/design.md), so its readings are
/// asked no more often than this.
pub(crate) const LIVE_FOR: Duration = Duration::from_secs(5 * 60);

/// What a row says while its reading is live, where it says otherwise than
/// once it is not.
#[derive(Debug, Clone, PartialEq)]
pub struct Live {
    pub source: String,
    pub note: Option<String>,
}

impl Live {
    /// The live form of a row now shown with `source` and `note`.
    pub fn as_shown(row: &AccountUsage) -> Self {
        Self {
            source: row.source.clone(),
            note: row.note.clone(),
        }
    }
}

/// An answer a provider saved for its own reuse, as a passive reader found
/// it for the sign-in the reading is for: Claude Code's usage answer in its
/// account file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Saved {
    /// When the provider fetched the answer, on the wall clock.
    pub fetched_at_ms: u64,
}

impl AccountReading {
    pub fn new(row: AccountUsage) -> Self {
        Self {
            row,
            reports: Vec::new(),
            saved: None,
            unbilled_profile_ms: None,
            live: None,
        }
    }

    /// Take what one record read at `at_ms` reports. Of each limit the
    /// newest report is kept, and of two of one time the one taken last; a
    /// limit the record does not report keeps its earlier report. A record
    /// that reports one limit more than once reports its higher share, with
    /// the length, reset and reason either report gives, under the scope of
    /// the first.
    pub fn observe(&mut self, at_ms: u64, windows: impl IntoIterator<Item = UsageWindow>) {
        self.take(at_ms, windows, None);
    }

    /// [`Self::observe`] for a record that says `record` of itself.
    pub fn observe_record(
        &mut self,
        record: &'static Record,
        at_ms: u64,
        windows: impl IntoIterator<Item = UsageWindow>,
    ) {
        self.take(at_ms, windows, Some(record));
    }

    fn take(
        &mut self,
        at_ms: u64,
        windows: impl IntoIterator<Item = UsageWindow>,
        record: Option<&'static Record>,
    ) {
        let mut reports: Vec<UsageWindow> = Vec::new();
        for window in windows {
            let window = UsageWindow {
                observed_at_ms: at_ms,
                ..window
            };
            match reports.iter_mut().find(|known| known.same_limit(&window)) {
                // Fields or buckets of one record that report one limit: the
                // higher share binds.
                Some(known) => {
                    let scope = known.scope.clone();
                    let (high, low) = if window.used_percent > known.used_percent {
                        (window, known.clone())
                    } else {
                        (known.clone(), window)
                    };
                    *known = UsageWindow {
                        scope,
                        window_minutes: high.window_minutes.or(low.window_minutes),
                        resets_at_ms: high.resets_at_ms.or(low.resets_at_ms),
                        limited: high.limited.or(low.limited),
                        ..high
                    };
                }
                None => reports.push(window),
            }
        }
        for window in reports {
            match self
                .reports
                .iter_mut()
                .find(|(known, _)| known.same_limit(&window))
            {
                Some(known) if known.0.observed_at_ms <= at_ms => {
                    // A status line can give a newer share without saying
                    // whether the limit is reached or when it resets.
                    // A falling share starts a new window even before the
                    // previous one was due to end.
                    let earlier = &known.0;
                    let same_window =
                        window.used_percent >= earlier.used_percent && earlier.current(at_ms);
                    let window = if same_window {
                        UsageWindow {
                            limited: window.limited.or_else(|| earlier.limited.clone()),
                            resets_at_ms: window.resets_at_ms.or(earlier.resets_at_ms),
                            ..window
                        }
                    } else {
                        window
                    };
                    *known = (window, record);
                }
                Some(_) => {}
                None => {
                    let place = match window.scope {
                        None => self
                            .reports
                            .iter()
                            .filter(|(w, _)| w.scope.is_none())
                            .count(),
                        Some(_) => self.reports.len(),
                    };
                    self.reports.insert(place, (window, record));
                    self.reports.truncate(WINDOWS_MAX);
                }
            }
        }
    }

    /// The newest report of each limit, as [`Self::resolve`] lists them.
    pub fn windows(&self) -> impl Iterator<Item = &UsageWindow> {
        self.reports.iter().map(|(window, _)| window)
    }

    /// Whether any limit is reported.
    pub fn has_windows(&self) -> bool {
        !self.reports.is_empty()
    }

    /// The row shown at `at_ms`, with the windows kept. Without a reason of
    /// its own, the account is limited by an account-wide window that has
    /// not ended. The row's `observed_at_ms` is the oldest account-wide
    /// window's, when it has one, and that window's [`Record`], where it has
    /// one, says the row's source and note, but for the note of a row whose
    /// sign-in is unusable; without such a window the time, source and note
    /// are the reading's own.
    ///
    /// The row is live exactly when it has a [`Live`] form and the time it
    /// shows is under [`LIVE_FOR`] before `at_ms`, not after it: then it
    /// says what that form, or that record while it is live, says, and
    /// neither an error nor an unusable sign-in.
    pub fn resolve(&self, at_ms: u64) -> AccountUsage {
        let mut row = self.row.clone();
        let own = || self.reports.iter().filter(|(w, _)| w.scope.is_none());
        if row.status.limited.is_none() || row.status.limit_from_window {
            row.status.limited =
                own().find_map(|(w, _)| w.limited.clone().filter(|_| w.current(at_ms)));
            row.status.limit_from_window = row.status.limited.is_some();
        }
        let oldest = own().min_by_key(|(w, _)| w.observed_at_ms);
        let record = oldest.and_then(|(_, record)| *record);
        if let Some((window, _)) = oldest {
            row.observed_at_ms = Some(window.observed_at_ms);
        }
        if let Some(record) = record {
            row.source = record.source.into();
            // Why the home's sign-in is unusable says why the reading is not
            // refreshed.
            if row.status.unusable.is_none() {
                row.note = record.note.map(Into::into);
            }
        }
        row.windows = self.reports.iter().map(|(w, _)| w.clone()).collect();
        let fresh = |at: u64| {
            at_ms
                .checked_sub(at)
                .is_some_and(|age| u128::from(age) < LIVE_FOR.as_millis())
        };
        let live = self
            .live
            .as_ref()
            .filter(|_| row.observed_at_ms.is_some_and(fresh));
        row.status.live = live.is_some();
        if let Some(live) = live {
            match record {
                Some(record) => {
                    row.source = record.live_source.into();
                    row.note = record.live_note.map(Into::into);
                }
                None => {
                    row.source.clone_from(&live.source);
                    row.note.clone_from(&live.note);
                }
            }
            row.status.error = None;
            row.status.unusable = None;
        }
        row
    }
}

/// Whether a pass may start the live usage queries that are due. `Cached`
/// starts none; a query already running still delivers its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageMode {
    Cached,
    Live,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccountUsage {
    pub provider: Provider,
    /// The home this reading belongs to.
    pub home_id: String,
    /// Display label of the home. Not an identity.
    pub profile: String,
    /// The `home_id` of the first listed home of the same provider that is
    /// signed in to the same account, where another home is. `None` when
    /// the home is alone or its account is not known.
    pub same_account: Option<String>,
    pub plan: Option<String>,
    /// Account-wide windows first, then scoped ones in the order the
    /// provider lists them. Empty without a reading.
    pub windows: Vec<UsageWindow>,
    #[serde(with = "crate::wire::safe_opt")]
    pub observed_at_ms: Option<u64>,
    pub source: String,
    pub note: Option<String>,
    pub status: AccountStatus,
    /// The usage resets the account holds, a fact of its own with its own
    /// time. `None` where they are not asked: for every provider but Claude,
    /// and for Claude without live usage or with them switched off.
    pub reset_credits: Option<ResetCredits>,
    /// What the home's agents wrote in the last hour, since this account is
    /// signed in to it. `None` where that is not counted, or which account is
    /// signed in is not known.
    pub output: Option<AccountOutput>,
    /// The generation of the home's sign-in this was read for. `None` when
    /// it belongs to no known sign-in. Internal: never part of the JSON output.
    #[serde(skip)]
    pub sign_in: Option<crate::sign_in::Generation>,
}

/// What the agents of one home wrote on the account signed in to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccountOutput {
    #[serde(with = "crate::wire::safe")]
    pub output_last_hour: u64,
    /// Since when the first of it is counted, which can be before that hour.
    #[serde(with = "crate::wire::safe")]
    pub output_counted_since_ms: u64,
    /// The sessions that wrote it, the one that wrote the most first.
    pub sessions: Vec<SessionOutput>,
}

impl AccountOutput {
    /// Of what sessions `wrote`, by row, counted since `since_ms`.
    pub(crate) fn new<'a>(wrote: impl IntoIterator<Item = (&'a str, u64)>, since_ms: u64) -> Self {
        let mut rows = std::collections::HashMap::<&str, u64>::new();
        for (id, tokens) in wrote.into_iter().filter(|(_, tokens)| *tokens > 0) {
            let sum = rows.entry(id).or_default();
            *sum = sum.saturating_add(tokens);
        }
        let output_last_hour = rows
            .values()
            .fold(0, |sum: u64, one| sum.saturating_add(*one));
        let mut sessions: Vec<_> = rows
            .into_iter()
            .map(|(id, tokens)| SessionOutput {
                row_id: id.to_owned(),
                output_last_hour: tokens,
            })
            .collect();
        sessions.sort_by(|a, b| {
            let most = b.output_last_hour.cmp(&a.output_last_hour);
            most.then_with(|| a.row_id.cmp(&b.row_id))
        });
        Self {
            output_last_hour,
            output_counted_since_ms: since_ms,
            sessions,
        }
    }
}

/// What a session and its subagents wrote on an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionOutput {
    /// Its row, or that of an ended session.
    pub row_id: String,
    #[serde(with = "crate::wire::safe")]
    pub output_last_hour: u64,
}

/// What is known of the usage resets a Claude account holds, as TTAM asks
/// Claude's usage service for them beside the account's usage. Neither
/// reading makes the other look newer or older, and a failure of this one
/// hides nothing of the usage.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ResetCredits {
    /// The latest reading for the account signed in, kept with its own time
    /// after a read that failed or found the sign-in unusable. `None` before
    /// the first one, which is not zero resets.
    pub reading: Option<Resets>,
    /// Why the latest read failed.
    pub error: Option<String>,
    /// Why the latest read asked nothing, such as a sign-in that has expired
    /// or that names no account. Not an error.
    pub unavailable: Option<String>,
}

/// One reading of an account's usage resets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Resets {
    /// The resets that can be used.
    #[serde(with = "crate::wire::safe")]
    pub available: u64,
    /// When the first of them stops being usable. `None` when none is held
    /// or none of them ends.
    #[serde(with = "crate::wire::safe_opt")]
    pub next_expires_at_ms: Option<u64>,
    #[serde(with = "crate::wire::safe")]
    pub observed_at_ms: u64,
}

impl Resets {
    /// The resets still known to be usable at `at_ms`: once the next one has
    /// expired, the count read before can be too high.
    pub fn at(&self, at_ms: u64) -> Option<u64> {
        self.next_expires_at_ms
            .is_none_or(|end| end > at_ms)
            .then_some(self.available)
    }
}

#[cfg(test)]
impl AccountUsage {
    /// The account-wide window of a kind.
    pub(crate) fn own(&self, kind: WindowKind) -> Option<&UsageWindow> {
        self.windows
            .iter()
            .find(|w| w.scope.is_none() && w.kind == kind)
    }

    /// The windows that have a scope, in order.
    pub(crate) fn scoped(&self) -> Vec<&UsageWindow> {
        self.windows.iter().filter(|w| w.scope.is_some()).collect()
    }

    /// The shares a view shows at `at_ms`: none without a reading's time,
    /// else one per window still running, as scope, kind, length in minutes
    /// and share used, in order.
    pub(crate) fn shares(&self, at_ms: u64) -> Vec<(Option<&str>, WindowKind, Option<u64>, f64)> {
        if self.observed_at_ms.is_none() {
            return Vec::new();
        }
        self.windows
            .iter()
            .filter(|w| w.current(at_ms))
            .map(|w| (w.scope.as_deref(), w.kind, w.window_minutes, w.used_percent))
            .collect()
    }
}

/// The reading that shows `row`: its windows as one record per time they
/// were observed at. A Claude row has no live form.
#[cfg(test)]
impl From<AccountUsage> for AccountReading {
    fn from(mut row: AccountUsage) -> Self {
        let windows = std::mem::take(&mut row.windows);
        let mut times: Vec<u64> = windows.iter().map(|w| w.observed_at_ms).collect();
        times.sort_unstable();
        times.dedup();
        let mut reading = Self::new(row);
        for at in times {
            let observed = windows.iter().filter(|w| w.observed_at_ms == at).cloned();
            reading.observe(at, observed);
        }
        reading
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AccountStatus {
    pub live: bool,
    pub refreshing: bool,
    pub limited: Option<String>,
    /// Whether `limited` repeats a window's reason. The provider can give
    /// the same words for an independent restriction on the account.
    pub limit_from_window: bool,
    pub credits: Option<Credits>,
    pub error: Option<String>,
    /// While a refusal of the provider's service holds the home, the
    /// earliest moment TTAM may ask it again. Fixed when the refusal is
    /// taken.
    #[serde(with = "crate::wire::safe_opt")]
    pub retry_at_ms: Option<u64>,
    /// Why no plan usage is read for the account, as the latest live answer
    /// said, for example an API key sign-in or a saved sign-in that names no
    /// account, or as the home's own settings say. Not an error.
    pub unavailable: Option<String>,
    pub extra_usage: Option<String>,
    /// Why the home's saved sign-in is not used: the latest live query found
    /// it so and asked nothing, or the home's own settings say so, which
    /// needs no query. `note` says so in words with an earlier reading, and
    /// `unavailable` without one.
    #[serde(rename = "unusable_sign_in")]
    pub unusable: Option<Unusable>,
}

/// Why a home's saved sign-in is not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Unusable {
    /// Its token has expired. Any launch of the provider's own tool renews it.
    #[serde(rename = "expired")]
    Expired,
    /// It names no account, so whose usage its token would read is unknown.
    #[serde(rename = "names_no_account")]
    Unnamed,
    /// It may be kept where TTAM does not read it, such as the macOS
    /// keychain, or a setting or second login picks one TTAM does not read.
    /// Whether one is saved is unknown. Nothing failed.
    #[serde(rename = "not_read_here")]
    NotReadHere,
    /// The home's own settings may have its sessions sign in with something
    /// else, whatever is saved: nothing is shown or asked for it.
    #[serde(rename = "overridden_by_settings")]
    Overridden,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Credits {
    pub has_credits: bool,
    pub unlimited: bool,
    pub balance: Option<String>,
}
