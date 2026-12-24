//! Account limits from existing local caches only. No provider requests.
//! Which account each reading belongs to comes from [`SignIns`].
//! Every reading keeps its own time; whether it is live is decided where it
//! is shown ([`AccountReading::resolve`]).

mod claude;
mod codex;

use crate::files::{Stamp, regular_stamp};
use crate::homes::{Looks, Presence};
use crate::model::{
    AccountReading, AccountStatus, AccountUsage, Diagnostic, Home, Moment, PerProvider, Provider,
    Unusable,
};
use crate::sign_in::{Account, ClaudeConfigDir, Generation, SignIn, SignIns, Unknown};
use crate::token_usage::Object;
#[cfg(test)]
pub(crate) use claude::{SAVED_SOURCE, STATUSLINE_CACHED, STATUSLINE_SOURCE};
pub(crate) use claude::{claude_cache_before, claude_usage};
use claude::{merge_statusline, read_claude};
#[cfg(test)]
pub(crate) use codex::CODEX_ROLLOUT_SOURCE;
pub(crate) use codex::{CODEX_CACHED_SOURCE, CodexLimits};
use codex::{discover_codex, read_codex};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a reading stands before its files are looked at again. A pass
/// can come every quarter second, and one look at a Codex home lists up to
/// three days of session directories.
const RECHECK: Duration = Duration::from_secs(10);
const BYTE_BUDGET: usize = 5 * 1024 * 1024;

pub(crate) const HOMES_MAX: usize = 16;
pub(crate) const NO_READING: &str = "No cached usage reading available.";
/// The note of a home whose directory is missing and has no reading.
pub(crate) const MISSING_HOME: &str =
    "Home directory is missing: no usage reading, and no account query until it appears.";
/// The note of a home whose directory could not be looked at and that has
/// no reading.
pub(crate) const UNKNOWN_HOME: &str =
    "Home directory could not be looked at: its account is not read this time.";
pub(crate) const CACHED_NOTE: &str =
    "Cached historical observation; current account limits may have changed.";

/// Why a passive reading of a home whose account TTAM could not identify is
/// not live.
pub(crate) const UNIDENTIFIED: &str =
    "TTAM could not tell which account this home is signed in to, so its reading is not live.";

const BUDGET_SPENT: &str =
    "Account cache byte budget was exhausted; cached usage coverage is incomplete.";
/// The note and diagnostic for a home beyond [`HOMES_MAX`].
const CAPPED: &str = "Not read: account usage is read for at most 16 homes per provider.";

/// A provider with a passive reader.
#[derive(Clone, Copy)]
enum Reader {
    Claude,
    Codex,
}

fn reader(provider: Provider) -> Option<Reader> {
    match provider {
        Provider::Claude => Some(Reader::Claude),
        Provider::Codex => Some(Reader::Codex),
        // They keep no usage cache: their plan usage is read only live, and
        // their saved sign-in is not looked at here.
        Provider::Antigravity | Provider::Cursor | Provider::Grok => None,
    }
}

/// Whether the passive reader gives `provider`'s homes a row.
pub fn reads_passively(provider: Provider) -> bool {
    reader(provider).is_some()
}

pub struct AccountUsageCollector {
    cache: HashMap<CacheKey, Cached>,
    /// Where the Claude status line export writes, when not in the user
    /// home's `.cache` (see [`crate::claude_status::cache_home`]).
    cache_home: Option<PathBuf>,
}

struct Cached {
    checked: Instant,
    /// The sign-in `reading` was read for.
    generation: Generation,
    stamps: Vec<Stamp>,
    reading: AccountReading,
    /// The reading last handed on, which stays while the sign-in cannot be
    /// read.
    shown: Option<AccountReading>,
}

impl Default for AccountUsageCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl AccountUsageCollector {
    pub fn new() -> Self {
        Self::with_cache_home(crate::claude_status::cache_home())
    }

    /// A collector that looks for the status line export in `cache_home`,
    /// or with `None` in each user home's `.cache`, whatever the
    /// environment says.
    pub(crate) fn with_cache_home(cache_home: Option<PathBuf>) -> Self {
        Self {
            cache: HashMap::new(),
            cache_home,
        }
    }

    /// Forget the provider's reading of `home`, which is no longer listed.
    pub fn forget(&mut self, provider: Provider, home: &Path) {
        self.cache.remove(&cache_key(provider, home));
    }

    /// One reading per home at `now`, for the generation of the sign-in it
    /// was read for, which its row carries. `looks` is what the pass saw of
    /// the homes.
    pub fn collect(
        &mut self,
        sign_ins: &mut SignIns,
        homes: &PerProvider<Vec<Home>>,
        looks: &mut Looks,
        now: Moment,
    ) -> (Vec<AccountReading>, Vec<Diagnostic>) {
        let mut rows = Vec::new();
        let mut diagnostics = Diagnostics::default();
        let mut budget = BYTE_BUDGET;
        for (provider, homes) in homes.iter() {
            let Some(reader) = reader(provider) else {
                continue;
            };
            for home in homes.iter().take(HOMES_MAX) {
                let key = cache_key(provider, &home.path);
                match looks.presence(&home.path) {
                    Presence::There => {}
                    // A file beside the home, such as the default Claude
                    // home's account file, can outlive it.
                    Presence::Gone => {
                        self.cache.remove(&key);
                        let mut row = unread(provider, home);
                        row.row.note = Some(MISSING_HOME.into());
                        rows.push(row);
                        continue;
                    }
                    // As for a sign-in that cannot be read. A share that fails
                    // can report the sign-in file as not found, which reads as
                    // signed out, so nothing of the home is read. What was
                    // shown keeps its own time, but nothing says it is current.
                    Presence::Unknown => {
                        let mut row = self
                            .cache
                            .get(&key)
                            .and_then(|cache| cache.shown.clone())
                            .unwrap_or_else(|| {
                                let mut row = unread(provider, home);
                                row.row.note = Some(UNKNOWN_HOME.into());
                                row
                            });
                        row.row.status.error = Some(UNKNOWN_HOME.into());
                        row.live = None;
                        rows.push(row);
                        continue;
                    }
                }
                let (account, generation, since_ms) = match sign_ins.check(provider, home) {
                    SignIn::Known {
                        account,
                        generation,
                        since_ms,
                    } => (account, generation, since_ms),
                    // Nothing read for the account saved is kept either: a
                    // later check that fails would show it again.
                    SignIn::Overridden(name) => {
                        self.cache.remove(&key);
                        rows.push(overridden(home, name));
                        continue;
                    }
                    SignIn::Unknown(why @ (Unknown::Unreadable | Unknown::Settings)) => {
                        diagnostics.warn("sign-in", why.why());
                        let mut row = self
                            .cache
                            .get(&key)
                            .and_then(|cache| cache.shown.clone())
                            .unwrap_or_else(|| unread(provider, home));
                        // A reading is live only for the sign-in seen.
                        row.row.status.error = Some(why.why().into());
                        row.live = None;
                        rows.push(row);
                        continue;
                    }
                    // What was read may be of another sign-in than the one
                    // Claude Code uses.
                    SignIn::Unknown(why @ Unknown::AccountFile) => {
                        let mut row = unread(provider, home);
                        row.row.note = Some(why.why().into());
                        if let Some(cache) = self.cache.get_mut(&key) {
                            cache.shown = Some(row.clone());
                        }
                        rows.push(row);
                        continue;
                    }
                };
                if let Some(limit) = sign_ins.over_bound(provider, home) {
                    diagnostics.push(format!(
                        "The sign-in file of {} home {} is larger than its {} read bound, so an account switch there is not seen.",
                        provider.label(),
                        home.label,
                        size(limit)
                    ));
                }
                let subject = crate::watch::Subject::Home(provider, &home.label);
                let mut row = crate::watch::reading(subject, || match reader {
                    Reader::Claude => self.claude(
                        sign_ins,
                        home,
                        account,
                        generation,
                        since_ms,
                        now,
                        &mut budget,
                        &mut diagnostics,
                    ),
                    Reader::Codex => self.codex(
                        home,
                        generation,
                        since_ms,
                        now,
                        &mut budget,
                        &mut diagnostics,
                    ),
                });
                // Whose reading it is cannot be told: no record the passive
                // readers read names its account.
                if !matches!(account, Account::Named(_)) && row.row.observed_at_ms.is_some() {
                    row.live = None;
                    row.row.status.error = Some(UNIDENTIFIED.into());
                }
                if let Some(cache) = self.cache.get_mut(&key) {
                    cache.shown = Some(row.clone());
                }
                rows.push(row);
            }
            rows.extend(
                homes
                    .iter()
                    .skip(HOMES_MAX)
                    .map(|home| capped(provider, home)),
            );
        }
        let listed: HashSet<_> = homes
            .iter()
            .flat_map(|(provider, homes)| {
                homes
                    .iter()
                    .take(HOMES_MAX)
                    .map(move |home| cache_key(provider, &home.path))
            })
            .collect();
        self.cache.retain(|key, _| listed.contains(key));
        if homes.values().any(|homes| homes.len() > HOMES_MAX) {
            diagnostics.warn("homes", CAPPED);
        }
        (rows, diagnostics.items)
    }

    #[allow(clippy::too_many_arguments)]
    fn claude(
        &mut self,
        sign_ins: &mut SignIns,
        home: &Home,
        account: Account,
        generation: Generation,
        since_ms: u64,
        now: Moment,
        budget: &mut usize,
        diagnostics: &mut Diagnostics,
    ) -> AccountReading {
        let default = sign_ins.default_claude_home(home);
        if default && fs::symlink_metadata(&home.path).is_ok_and(|m| m.file_type().is_symlink()) {
            return unread(Provider::Claude, home);
        }
        let key = cache_key(Provider::Claude, &home.path);
        let Some(path) = sign_ins.claude_account_file(home) else {
            return unread(Provider::Claude, home);
        };
        if self
            .cache
            .get(&key)
            .is_none_or(|cache| due(cache, generation, now))
        {
            let stamps: Vec<_> = regular_stamp(&path).into_iter().collect();
            match self.cache.get_mut(&key) {
                Some(cache)
                    if cache.generation == generation
                        && cache.stamps == stamps
                        && cache.reading.has_windows() =>
                {
                    cache.checked = now.at;
                }
                _ => {
                    let (mut reading, named) =
                        read_claude(&path, home, since_ms, now.at_ms, budget, diagnostics);
                    // The file changed since the check: its reading is the
                    // next generation's.
                    if named != Some(account) {
                        reading = unread(Provider::Claude, home);
                    }
                    self.cache.insert(
                        key.clone(),
                        Cached {
                            checked: now.at,
                            generation,
                            stamps,
                            reading,
                            shown: None,
                        },
                    );
                }
            }
        }
        let mut reading = self.cache[&key].reading.clone();
        reading.row.home_id = home.id(Provider::Claude);
        reading.row.profile = home.label.clone();
        reading.row.sign_in = Some(generation);
        // The export does not say which account wrote it: only the account
        // of the Claude Code run without `CLAUDE_CONFIG_DIR`.
        if sign_ins.claude_config_dir(home) == ClaudeConfigDir::Unset
            && let Some(user_home) = sign_ins.user_home()
        {
            let directory = crate::claude_status::directory(self.cache_home.as_deref(), user_home);
            let (readings, status_diagnostics) =
                crate::claude_status::read_directory(user_home, home, &directory, now.at_ms);
            let remaining = 16_usize.saturating_sub(diagnostics.items.len());
            diagnostics
                .items
                .extend(status_diagnostics.into_iter().take(remaining));
            merge_statusline(&mut reading, &readings, now.at_ms, since_ms);
        }
        reading
    }

    fn codex(
        &mut self,
        home: &Home,
        generation: Generation,
        since_ms: u64,
        now: Moment,
        budget: &mut usize,
        diagnostics: &mut Diagnostics,
    ) -> AccountReading {
        let key = cache_key(Provider::Codex, &home.path);
        if self
            .cache
            .get(&key)
            .is_none_or(|cache| due(cache, generation, now))
        {
            let stamps = discover_codex(&home.path, now.at_ms, diagnostics);
            match self.cache.get_mut(&key) {
                Some(cache)
                    if cache.generation == generation
                        && cache.stamps == stamps
                        && cache.reading.has_windows() =>
                {
                    cache.checked = now.at;
                }
                _ => {
                    // Rollouts do not name their account.
                    let reading =
                        read_codex(home, &stamps, since_ms, now.at_ms, budget, diagnostics);
                    self.cache.insert(
                        key.clone(),
                        Cached {
                            checked: now.at,
                            generation,
                            stamps,
                            reading,
                            shown: None,
                        },
                    );
                }
            }
        }
        let mut reading = self.cache[&key].reading.clone();
        reading.row.home_id = home.id(Provider::Codex);
        reading.row.profile = home.label.clone();
        reading.row.sign_in = Some(generation);
        reading
    }
}

/// Whether a cached reading is looked at again at `now`.
fn due(cache: &Cached, generation: Generation, now: Moment) -> bool {
    cache.generation != generation || now.at.saturating_duration_since(cache.checked) >= RECHECK
}

/// What a home's reading is kept under: its path as its ID takes it, so a
/// home listed under another spelling keeps its reading.
type CacheKey = (Provider, Vec<u8>);

fn cache_key(provider: Provider, home: &Path) -> CacheKey {
    (provider, crate::wire::home_key(home))
}

/// The entry of a home beyond [`HOMES_MAX`]: every home keeps one, and it
/// says why it has no reading.
pub fn capped(provider: Provider, home: &Home) -> AccountReading {
    let mut reading = unread(provider, home);
    reading.row.note = Some(CAPPED.into());
    reading
}

/// The entry of a Claude home whose own settings set `name`, which shows no
/// account.
pub(crate) fn overridden(home: &Home, name: &str) -> AccountReading {
    let mut reading = unread(Provider::Claude, home);
    reading.row.note = None;
    reading.row.status.unusable = Some(Unusable::Overridden);
    reading.row.status.unavailable = Some(crate::claude_settings::why(name));
    reading
}

fn unread(provider: Provider, home: &Home) -> AccountReading {
    AccountReading::new(empty(provider, home))
}

fn empty(provider: Provider, home: &Home) -> AccountUsage {
    AccountUsage {
        provider,
        home_id: home.id(provider),
        profile: home.label.clone(),
        same_account: None,
        plan: None,
        windows: Vec::new(),
        observed_at_ms: None,
        source: match provider {
            Provider::Claude => "cached Claude usage",
            Provider::Codex => CODEX_CACHED_SOURCE,
            Provider::Antigravity => "no local Antigravity usage cache",
            Provider::Cursor => "no local Cursor usage cache",
            Provider::Grok => "no local Grok usage cache",
        }
        .into(),
        note: Some(NO_READING.into()),
        status: AccountStatus::default(),
        reset_credits: None,
        output: None,
        sign_in: None,
    }
}

#[derive(Default)]
struct Diagnostics {
    items: Vec<Diagnostic>,
    seen: HashSet<&'static str>,
}
impl Diagnostics {
    fn warn(&mut self, key: &'static str, message: &str) {
        if self.seen.insert(key) {
            self.push(message.into());
        }
    }

    fn push(&mut self, message: String) {
        if self.items.len() < 16 {
            self.items
                .push(Diagnostic::warning("account_usage", message));
        }
    }
}

fn size(bytes: usize) -> String {
    const MIB: usize = 1024 * 1024;
    if bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else {
        format!("{} KiB", bytes / 1024)
    }
}

/// A value that may not have the expected shape. Undocumented provider data
/// is read through it, so one odd entry is skipped instead of failing the
/// whole reading.
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum Lenient<T> {
    Value(T),
    Other(serde::de::IgnoredAny),
}
impl<T> Lenient<T> {
    pub(crate) fn value(self) -> Option<T> {
        match self {
            Self::Value(value) => Some(value),
            Self::Other(_) => None,
        }
    }
}

/// A list of objects, of which an entry that is not an object, or malformed,
/// is skipped. Anything that is not a list reads as an empty list.
pub(crate) fn lenient_list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    let list = Option::<Lenient<Vec<Lenient<Object<T>>>>>::deserialize(deserializer)?;
    Ok(list
        .and_then(Lenient::value)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| entry.value()?.0)
        .collect())
}

pub(crate) fn metadata_label(value: &str) -> Option<String> {
    let label: String = value
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect();
    let label = label.trim();
    (!label.is_empty()).then(|| label.to_owned())
}

fn percentage(value: f64) -> Option<f64> {
    (value.is_finite() && (0.0..=100.0).contains(&value)).then_some(value)
}
/// A record's time, read at `at_ms`, is valid up to five minutes ahead.
fn valid_observation(value: u64, at_ms: u64) -> bool {
    value > 0 && value <= at_ms.saturating_add(300_000)
}
fn timestamp(value: &str) -> Option<u64> {
    time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .ok()
        .and_then(|value| u64::try_from(value.unix_timestamp_nanos() / 1_000_000).ok())
        .filter(|value| *value > 0)
}

#[cfg(test)]
pub(crate) mod tests;
