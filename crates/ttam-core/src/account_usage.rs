//! Account limits from existing local caches only. No provider requests.
//! Which account each reading belongs to comes from [`SignIns`].
//! Every reading keeps its own time; whether it is live is decided where it
//! is shown ([`AccountReading::resolve`]).

use crate::homes::{Looks, Presence};
use crate::model::{
    AccountReading, AccountStatus, AccountUsage, Credits, Diagnostic, Home, Moment, PerProvider,
    Provider, Record, Unusable, UsageWindow, WINDOWS_MAX, WindowKind, same_scope,
};
use crate::sign_in::{Account, ClaudeConfigDir, Generation, SignIn, SignIns, Unknown};
use crate::token_usage::Object;
use crate::wire::MAX_SAFE_INTEGER;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// How long a reading stands before its files are looked at again. A pass
/// can come every quarter second, and one look at a Codex home lists up to
/// three days of session directories.
const RECHECK: Duration = Duration::from_secs(10);
const BYTE_BUDGET: usize = 5 * 1024 * 1024;
pub(crate) const CLAUDE_MAX: usize = 4 * 1024 * 1024;
const TAIL_MAX: usize = 256 * 1024;
const LINE_MAX: usize = 64 * 1024;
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
pub(crate) const CODEX_CACHED_SOURCE: &str = "cached Codex rollout rate_limits";
/// The source and note of a Codex rollout record while it is live.
pub(crate) const CODEX_ROLLOUT_SOURCE: &str = "live Codex rollout rate_limits";
const CODEX_ROLLOUT_NOTE: &str =
    "A Codex session wrote these rate limits less than five minutes ago.";
/// The source of a status line reading while it is live, and once not.
pub(crate) const STATUSLINE_SOURCE: &str = "live Claude statusline cache";
pub(crate) const STATUSLINE_CACHED: &str = "cached Claude statusline cache";
/// The source of a usage answer Claude Code saved in its account file,
/// while it is live.
pub(crate) const SAVED_SOURCE: &str = "live Claude Code usage cache";
const SAVED_NOTE: &str =
    "Claude Code saved this answer of Claude's usage service less than five minutes ago.";
/// Why a passive reading of a home whose account TTAM could not identify is
/// not live.
pub(crate) const UNIDENTIFIED: &str =
    "TTAM could not tell which account this home is signed in to, so its reading is not live.";
pub(crate) const STATUSLINE_NOTE: &str = "Timestamped statusline observation; plan and limit metadata can come from the local account cache.";
/// What a row says of a status line record that gives it its time.
static STATUSLINE: Record = Record {
    source: STATUSLINE_CACHED,
    note: Some(STATUSLINE_NOTE),
    live_source: STATUSLINE_SOURCE,
    live_note: Some(STATUSLINE_NOTE),
};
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

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Stamp {
    path: PathBuf,
    pub(crate) length: u64,
    modified: Option<SystemTime>,
    /// Only in [`native_stamp`].
    native: Native,
}

impl std::fmt::Debug for Stamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Stamp")
    }
}

/// What the platform records of a file and a user cannot set back: which
/// file it is, and when its content or metadata last changed. A file moved
/// over another is another file, and a rewrite in place moves the change
/// time, also when the size and the write time are kept. The change time
/// has the platform clock's step, so a rewrite in place within the step of
/// the change before it looks the same. Each part is empty where the file
/// system does not give it, without taking the other with it.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Native {
    /// The device and the file's number on it.
    file: Option<(u64, u128)>,
    changed: Option<(i64, i64)>,
}

impl Stamp {
    /// The write time and the change time, for a test that measures them.
    #[cfg(test)]
    pub(crate) fn times(&self) -> (Option<SystemTime>, Option<(i64, i64)>) {
        (self.modified, self.native.changed)
    }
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

pub(crate) fn same_path(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        crate::wire::path_key(left) == crate::wire::path_key(right)
    }
    #[cfg(not(windows))]
    {
        left == right
    }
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

pub(crate) fn regular_stamp(path: &Path) -> Option<Stamp> {
    stamped(path).map(|(stamp, _)| stamp)
}

/// The stamp that tells a check whether a saved sign-in changed:
/// [`regular_stamp`] with the file's [`Native`] record, so that a
/// replacement that keeps the size and the write time is seen too.
pub(crate) fn native_stamp(path: &Path) -> Option<Stamp> {
    #[cfg(test)]
    if let Some(stamp) = tests::hidden_stamp(path) {
        return stamp;
    }
    let (mut stamp, metadata) = stamped(path)?;
    stamp.native = native(path, &metadata);
    Some(stamp)
}

fn stamped(path: &Path) -> Option<(Stamp, fs::Metadata)> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    let stamp = Stamp {
        path: path.into(),
        length: metadata.len(),
        modified: metadata.modified().ok(),
        native: Native::default(),
    };
    Some((stamp, metadata))
}

/// The stamp of `file`, opened at `path`, read through its handle: the file
/// a reader reads, also where `path` is a link. An error where the platform
/// does not give every part of it.
pub(crate) fn handle_stamp(path: &Path, file: &File) -> std::io::Result<Stamp> {
    #[cfg(test)]
    if let Some(stamp) = tests::hidden_stamp(path) {
        return stamp.ok_or_else(|| std::io::Error::other("a stamp a test hid"));
    }
    let metadata = file.metadata()?;
    #[cfg(unix)]
    let native = native(path, &metadata);
    #[cfg(windows)]
    let native = native_of(file);
    if native.file.is_none() || native.changed.is_none() {
        return Err(std::io::Error::other("no file number or change time"));
    }
    Ok(Stamp {
        path: path.into(),
        length: metadata.len(),
        modified: Some(metadata.modified()?),
        native,
    })
}

#[cfg(unix)]
fn native(_: &Path, metadata: &fs::Metadata) -> Native {
    use std::os::unix::fs::MetadataExt;
    Native {
        file: Some((metadata.dev(), u128::from(metadata.ino()))),
        changed: Some((metadata.ctime(), metadata.ctime_nsec())),
    }
}

/// Read from a handle opened for its attributes alone, which a writer's
/// lock does not refuse and which does not keep the file from being
/// replaced.
#[cfg(windows)]
fn native(path: &Path, _: &fs::Metadata) -> Native {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_or_else(|_| Native::default(), |file| native_of(&file))
}

#[cfg(windows)]
fn native_of(file: &File) -> Native {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FILE_ID_INFO, FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx,
    };
    let mut id = FILE_ID_INFO::default();
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: the handle is open for the calls, and each buffer is a valid
    // out pointer of the size given for its class.
    let (has_id, has_basic) = unsafe {
        (
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&raw mut id).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            ) != 0,
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                (&raw mut basic).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            ) != 0,
        )
    };
    Native {
        file: has_id.then(|| {
            (
                id.VolumeSerialNumber,
                u128::from_le_bytes(id.FileId.Identifier),
            )
        }),
        changed: has_basic.then_some((basic.ChangeTime, 0)),
    }
}

fn directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

pub(crate) fn open_regular(path: &Path) -> std::io::Result<Option<File>> {
    if regular_stamp(path).is_none() {
        return Ok(None);
    }
    #[cfg(test)]
    tests::before_open(path);
    // The path can be replaced by a link between the check and the open: the
    // last component is never followed, and the handle opened is checked.
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Ok(None);
    }
    crate::watch::progress();
    Ok(Some(file))
}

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

pub(crate) fn metadata_label(value: &str) -> Option<String> {
    let label: String = value
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect();
    let label = label.trim();
    (!label.is_empty()).then(|| label.to_owned())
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
fn read_claude(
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
fn merge_statusline(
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

/// The newest rollouts of the three days up to `at_ms`.
fn discover_codex(home: &Path, at_ms: u64, diagnostics: &mut Diagnostics) -> Vec<Stamp> {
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
fn read_codex(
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
                .and_then(timestamp)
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
pub(crate) mod tests {
    use super::*;

    /// The stamps [`hide_changes`] holds, by path.
    static HIDDEN: std::sync::Mutex<Vec<(PathBuf, Option<Stamp>)>> =
        std::sync::Mutex::new(Vec::new());

    /// From now on the stamp of `path` stays what it is now, as a
    /// stamp does that cannot show a change: a rewrite in place within one
    /// step of the system clock, or a keyring entry whose size and write
    /// time are kept.
    pub(crate) fn hide_changes(path: &Path) {
        if hidden_stamp(path).is_none() {
            let stamp = native_stamp(path);
            HIDDEN.lock().unwrap().push((path.into(), stamp));
        }
    }

    /// The stamp of `path` shows its changes again.
    pub(crate) fn show_changes(path: &Path) {
        HIDDEN.lock().unwrap().retain(|(hidden, _)| hidden != path);
    }

    pub(super) fn hidden_stamp(path: &Path) -> Option<Option<Stamp>> {
        let hidden = HIDDEN.lock().unwrap();
        hidden
            .iter()
            .find(|(hidden, _)| hidden == path)
            .map(|(_, stamp)| stamp.clone())
    }
    use crate::model::now_ms;
    use tempfile::TempDir;

    pub(crate) type Hook = Option<Box<dyn Fn(&Path)>>;

    thread_local! {
        /// Run between [`open_regular`]'s check of a path and its open, on
        /// the test's own thread.
        static BEFORE_OPEN: std::cell::RefCell<Hook> = const { std::cell::RefCell::new(None) };
    }

    /// Run `hook` before each open of a file on this thread, until another
    /// one, or none, is set.
    pub(crate) fn set_before_open(hook: Hook) {
        BEFORE_OPEN.with(|before| *before.borrow_mut() = hook);
    }

    static OPENED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

    /// How many times `path` was opened, on any thread, since the test
    /// binary started.
    pub(crate) fn opens_of(path: &Path) -> usize {
        OPENED.lock().unwrap().iter().filter(|p| *p == path).count()
    }

    pub(super) fn before_open(path: &Path) {
        OPENED.lock().unwrap().push(path.into());
        BEFORE_OPEN.with(|hook| {
            if let Some(hook) = &*hook.borrow() {
                hook(path);
            }
        });
    }

    /// Link `link` to the file `target`, or say why this platform would not
    /// let a test do it.
    fn link_file(target: &Path, link: &Path) -> Result<(), String> {
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(target, link);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(target, link);
        linked.map_err(|error| format!("cannot create a file link here: {error}"))
    }

    #[test]
    fn a_file_replaced_by_a_link_after_its_check_is_not_read() {
        let dir = TempDir::new().unwrap();
        let ours = dir.path().join("ours.json");
        let theirs = dir.path().join("theirs.json");
        fs::write(&ours, "ours").unwrap();
        fs::write(&theirs, "theirs").unwrap();
        if let Err(why) = link_file(&theirs, &dir.path().join("probe")) {
            println!("skipped: {why}");
            return;
        }
        let target = theirs.clone();
        BEFORE_OPEN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |path: &Path| {
                fs::remove_file(path).unwrap();
                link_file(&target, path).unwrap();
            }))
        });
        let opened = open_regular(&ours);
        BEFORE_OPEN.with(|hook| hook.borrow_mut().take());
        let mut read = String::new();
        if let Ok(Some(mut file)) = opened {
            file.read_to_string(&mut read).unwrap();
        }
        assert!(read.is_empty(), "{read}");
        assert_eq!(fs::read_to_string(&ours).unwrap(), "theirs");
    }

    impl AccountUsageCollector {
        /// [`Self::collect`], each reading shown now.
        fn rows(
            &mut self,
            sign_ins: &mut SignIns,
            homes: &PerProvider<Vec<Home>>,
        ) -> (Vec<AccountUsage>, Vec<Diagnostic>) {
            let (readings, diagnostics) =
                self.collect(sign_ins, homes, &mut Looks::default(), Moment::now());
            let at = now_ms();
            (
                readings.iter().map(|r| r.resolve(at)).collect(),
                diagnostics,
            )
        }
    }

    /// The row [`read_codex`] reads, shown now.
    fn codex_row(
        home: &Home,
        stamps: &[Stamp],
        since_ms: u64,
        budget: &mut usize,
        diagnostics: &mut Diagnostics,
    ) -> AccountUsage {
        let at = now_ms();
        read_codex(home, stamps, since_ms, at, budget, diagnostics).resolve(at)
    }

    /// The row [`read_claude`] reads, shown now, and the account it names.
    fn claude_row(
        path: &Path,
        home: &Home,
        budget: &mut usize,
        diagnostics: &mut Diagnostics,
    ) -> (AccountUsage, Option<Account>) {
        let at = now_ms();
        let (reading, account) = read_claude(path, home, 0, at, budget, diagnostics);
        (reading.resolve(at), account)
    }

    fn home(root: &Path, name: &str) -> Home {
        Home {
            label: name.into(),
            path: root.join(name),
            origin: crate::model::Origin::Named,
        }
    }
    /// The sign-ins of a user whose home is `user`.
    fn sign_ins(user: &Path) -> SignIns {
        SignIns::new(Some(user.into()), None)
    }
    /// The default Claude home of the user `root`, and the account file
    /// beside it.
    fn claude_fixture(root: &Path, cache_id: &str, utilization: f64) {
        fs::create_dir_all(root.join(".claude")).unwrap();
        fs::write(root.join(".claude.json"), format!(r#"{{"oauthAccount":{{"organizationType":"claude_max","organizationRateLimitTier":"default_claude_max_20x","accountUuid":"synthetic-current","emailAddress":"PRIVATE EMAIL"}},"cachedUsageUtilization":{{"accountUuid":"{cache_id}","fetchedAtMs":1000000,"utilization":{{"five_hour":{{"utilization":{utilization},"resets_at":"invalid"}},"seven_day":{{"utilization":42,"resets_at":"2026-11-12T00:00:00Z"}}}}}},"secret":"PRIVATE TOKEN","unknown":{{"messages":["PRIVATE CONTENT"]}}}}"#)).unwrap();
    }

    #[test]
    fn matching_claude_cache_preserves_stale_time_and_exports_no_identity_or_secrets() {
        let temp = TempDir::new().unwrap();
        claude_fixture(temp.path(), "synthetic-current", 12.5);
        let (rows, _) = AccountUsageCollector::new().rows(
            &mut sign_ins(temp.path()),
            &PerProvider::claude_codex([home(temp.path(), ".claude")].to_vec(), [].to_vec()),
        );
        let row = &rows[0];
        assert_eq!(row.plan.as_deref(), Some("Claude Max 20x"));
        assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 12.5);
        assert_eq!(row.own(WindowKind::Session).unwrap().resets_at_ms, None);
        assert_eq!(row.observed_at_ms, Some(1000000));
        assert!(row.source.contains("cached"));
        assert!(row.note.as_ref().unwrap().contains("historical"));
        let output = serde_json::to_string(&rows).unwrap();
        for forbidden in [
            "PRIVATE",
            "synthetic-current",
            "emailAddress",
            "accountUuid",
        ] {
            assert!(!output.contains(forbidden));
        }
    }

    #[test]
    fn mismatch_and_custom_claude_homes_do_not_use_global_usage() {
        let temp = TempDir::new().unwrap();
        claude_fixture(temp.path(), "different-synthetic-account", 15.0);
        let (rows, diagnostics) = AccountUsageCollector::new().rows(
            &mut sign_ins(temp.path()),
            &PerProvider::claude_codex(
                [home(temp.path(), ".claude"), home(temp.path(), "custom")].to_vec(),
                [].to_vec(),
            ),
        );
        assert!(
            rows.iter().all(|row| row.own(WindowKind::Session).is_none()
                && row.own(WindowKind::Weekly).is_none())
        );
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("does not match"))
        );
        assert_eq!(rows[1].plan, None);
    }

    #[test]
    fn each_claude_home_reads_its_own_account_file() {
        let temp = TempDir::new().unwrap();
        // The default home's account file is beside it; another home's is in it.
        claude_fixture(temp.path(), "synthetic-current", 12.0);
        let second = temp.path().join(".claude-2");
        fs::create_dir_all(&second).unwrap();
        claude_fixture(&second, "synthetic-current", 64.0);
        let empty_home = temp.path().join("empty");
        fs::create_dir_all(&empty_home).unwrap();
        let homes = [
            home(temp.path(), ".claude"),
            home(temp.path(), ".claude-2"),
            home(temp.path(), "empty"),
        ];
        let (rows, _) = AccountUsageCollector::new().rows(
            &mut sign_ins(temp.path()),
            &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
        );
        let used: Vec<_> = rows
            .iter()
            .map(|row| row.own(WindowKind::Session).map(|w| w.used_percent))
            .collect();
        assert_eq!(used, [Some(12.0), Some(64.0), None]);
        assert_eq!(rows[1].profile, ".claude-2");
        assert_eq!(rows[1].home_id, homes[1].id(Provider::Claude));
        assert_ne!(rows[0].home_id, rows[1].home_id);
    }

    /// Claude Code 2.1.330 takes a non-empty legacy `.config.json` in the
    /// home for its account file, beside the default home's `.claude.json`
    /// too, which it then leaves unused with its old cache. Where TTAM
    /// cannot tell which file it takes, the row shows nothing and says why.
    #[test]
    fn a_claude_home_with_a_legacy_configuration_file_reads_its_cache_there_or_nothing() {
        let temp = TempDir::new().unwrap();
        claude_fixture(temp.path(), "synthetic-current", 12.0);
        let default = home(temp.path(), ".claude");
        fs::create_dir_all(&default.path).unwrap();
        claude_fixture(&default.path, "synthetic-current", 55.0);
        let legacy = default.path.join(".config.json");
        fs::rename(default.path.join(".claude.json"), &legacy).unwrap();
        let homes = PerProvider::claude_codex(vec![default], Vec::new());
        let mut collector = AccountUsageCollector::new();
        let mut sign_ins = sign_ins(temp.path());
        let (rows, _) = collector.rows(&mut sign_ins, &homes);
        assert_eq!(
            rows[0].own(WindowKind::Session).map(|w| w.used_percent),
            Some(55.0)
        );
        assert!(
            rows[0].source.contains(".config.json"),
            "{}",
            rows[0].source
        );
        fs::write(&legacy, "").unwrap();
        let (rows, _) = collector.rows(&mut sign_ins, &homes);
        assert!(
            rows[0].windows.is_empty() && rows[0].observed_at_ms.is_none(),
            "{:?}",
            rows[0]
        );
        assert_eq!(
            rows[0].note.as_deref(),
            Some(Unknown::AccountFile.why()),
            "{:?}",
            rows[0]
        );
        // Without it, `.claude.json` beside the home is the account file, of
        // a sign-in after one TTAM could not follow: a reading fetched before
        // is not shown.
        fs::remove_file(&legacy).unwrap();
        let (rows, _) = collector.rows(&mut sign_ins, &homes);
        assert_ne!(rows[0].note.as_deref(), Some(Unknown::AccountFile.why()));
        assert!(rows[0].windows.is_empty(), "{:?}", rows[0]);
        claude_fixture(temp.path(), "synthetic-current", 12.0);
        let mut cache = fs::read_to_string(temp.path().join(".claude.json")).unwrap();
        cache = cache.replace("1000000", &now_ms().to_string());
        fs::write(temp.path().join(".claude.json"), cache).unwrap();
        let (rows, _) = AccountUsageCollector::new().rows(&mut sign_ins, &homes);
        assert_eq!(
            rows[0].own(WindowKind::Session).map(|w| w.used_percent),
            Some(12.0)
        );
    }

    /// A home whose own settings hand Claude Code another sign-in shows
    /// nothing of the account saved there: no plan, no saved answer, no
    /// status line reading and no shared account, at once, and also when a
    /// later look fails. Without the settings it is an ordinary home again,
    /// whose account is seen afresh.
    #[test]
    fn a_claude_home_its_own_settings_override_shows_no_account() {
        use crate::claude_settings::tests::{HIDDEN, gateway, save};
        let temp = TempDir::new().unwrap();
        claude_fixture(temp.path(), "synthetic-current", 12.0);
        let default = home(temp.path(), ".claude");
        let other = home(temp.path(), ".claude-other");
        fs::create_dir_all(&other.path).unwrap();
        fs::copy(
            temp.path().join(".claude.json"),
            other.path.join(".claude.json"),
        )
        .unwrap();
        let export = temp.path().join(".cache/ttam/claude-statusline");
        fs::create_dir_all(&export).unwrap();
        let exported = |at: u64| {
            fs::write(
                export.join("synthetic.json"),
                serde_json::json!({
                    "session_id": "11111111-2222-4333-8444-555555555555",
                    "rate_limits": {"five_hour": {"used_percentage": 71.0, "resets_at": at / 1000 + 3600}},
                    "written_at": at,
                })
                .to_string(),
            )
            .unwrap();
        };
        exported(now_ms());
        let homes = PerProvider::claude_codex(vec![default.clone(), other.clone()], Vec::new());
        let mut collector = AccountUsageCollector::with_cache_home(None);
        let mut sign_ins = sign_ins(temp.path());
        let mut rows = || {
            let (mut rows, diagnostics) = collector.rows(&mut sign_ins, &homes);
            sign_ins.same_accounts(&homes, &mut Looks::default(), &mut rows);
            (rows, diagnostics)
        };
        let (before, _) = rows();
        assert_eq!(
            before[0].own(WindowKind::Session).map(|w| w.used_percent),
            Some(71.0),
            "{:?}",
            before[0]
        );
        assert!(before[0].plan.is_some());
        assert_eq!(before[1].same_account, Some(before[0].home_id.clone()));

        let nothing_shown = |row: &AccountUsage| {
            assert!(
                row.plan.is_none() && row.windows.is_empty() && row.observed_at_ms.is_none(),
                "{row:?}"
            );
            assert!(!row.status.live && row.sign_in.is_none(), "{row:?}");
        };
        save(&default.path, &gateway());
        let (after, diagnostics) = rows();
        nothing_shown(&after[0]);
        assert_eq!(after[0].status.unusable, Some(Unusable::Overridden));
        assert_eq!(after[0].status.error, None);
        assert!(
            after[0]
                .status
                .unavailable
                .as_deref()
                .unwrap()
                .contains("ANTHROPIC_AUTH_TOKEN")
        );
        assert_eq!(
            (&after[0].same_account, &after[1].same_account),
            (&None, &None)
        );
        assert!(after[1].plan.is_some(), "{:?}", after[1]);
        assert!(!format!("{after:?}{diagnostics:?}").contains(HIDDEN));
        assert!(!serde_json::to_string(&after).unwrap().contains(HIDDEN));

        save(&default.path, "{");
        let (damaged, _) = rows();
        nothing_shown(&damaged[0]);
        assert_eq!(
            damaged[0].status.error.as_deref(),
            Some(Unknown::Settings.why())
        );

        save(&default.path, "{}");
        let (again, _) = rows();
        assert!(again[0].plan.is_some() && again[0].windows.is_empty());
        assert_eq!(again[0].status.unusable, None);
        assert!(again[0].sign_in.is_some() && again[0].sign_in != before[0].sign_in);
        assert_eq!(again[1].same_account, Some(again[0].home_id.clone()));
        exported(now_ms() + 1);
        assert!(rows().0[0].own(WindowKind::Session).is_some());
    }

    /// A settings file that cannot be read leaves the account unknown: what
    /// was shown stays, no longer live, and is this account's again after.
    #[test]
    fn a_claude_home_whose_settings_cannot_be_read_keeps_its_reading_but_not_live() {
        let temp = TempDir::new().unwrap();
        claude_fixture(temp.path(), "synthetic-current", 12.0);
        let default = home(temp.path(), ".claude");
        let homes = PerProvider::claude_codex(vec![default.clone()], Vec::new());
        let mut collector = AccountUsageCollector::with_cache_home(None);
        let mut sign_ins = sign_ins(temp.path());
        let first = collector.rows(&mut sign_ins, &homes).0.remove(0);
        crate::claude_settings::tests::save(&default.path, "{");
        let unknown = collector.rows(&mut sign_ins, &homes).0.remove(0);
        assert_eq!(unknown.windows, first.windows);
        assert!(!unknown.status.live);
        assert_eq!(
            unknown.status.error.as_deref(),
            Some(Unknown::Settings.why())
        );
        crate::claude_settings::tests::save(&default.path, "{}");
        let after = collector.rows(&mut sign_ins, &homes).0.remove(0);
        assert_eq!((after.windows, after.status.error), (first.windows, None));
        assert_eq!(after.sign_in, first.sign_in);
    }

    #[test]
    fn invalid_percentage_partial_and_huge_claude_files_are_bounded() {
        let temp = TempDir::new().unwrap();
        claude_fixture(temp.path(), "synthetic-current", 1000.0);
        let homes = [home(temp.path(), ".claude")];
        let (rows, _) = AccountUsageCollector::new().rows(
            &mut sign_ins(temp.path()),
            &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
        );
        assert!(rows[0].own(WindowKind::Session).is_none());
        assert!(rows[0].own(WindowKind::Weekly).is_some());
        fs::write(temp.path().join(".claude.json"), b"{\"oauthAccount\":").unwrap();
        let (rows, diagnostics) = AccountUsageCollector::new().rows(
            &mut sign_ins(temp.path()),
            &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
        );
        assert!(rows[0].own(WindowKind::Session).is_none());
        assert!(!diagnostics.is_empty());
        File::create(temp.path().join(".claude.json"))
            .unwrap()
            .set_len((CLAUDE_MAX + 1) as u64)
            .unwrap();
        let (rows, diagnostics) = AccountUsageCollector::new().rows(
            &mut sign_ins(temp.path()),
            &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
        );
        assert!(rows[0].own(WindowKind::Session).is_none());
        // Too large to tell even which account is signed in.
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("4 MiB read bound"))
        );
    }

    #[test]
    fn cache_does_not_reread_within_ten_seconds() {
        let temp = TempDir::new().unwrap();
        claude_fixture(temp.path(), "synthetic-current", 12.0);
        let homes = [home(temp.path(), ".claude")];
        let mut collector = AccountUsageCollector::new();
        let mut signs = sign_ins(temp.path());
        let (first, _) = collector.rows(
            &mut signs,
            &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
        );
        claude_fixture(temp.path(), "different-account-longer", 99.0);
        let (cached, _) = collector.rows(
            &mut signs,
            &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
        );
        assert_eq!(
            first[0].own(WindowKind::Session).unwrap().used_percent,
            cached[0].own(WindowKind::Session).unwrap().used_percent
        );
        for cache in collector.cache.values_mut() {
            cache.checked = Instant::now() - RECHECK;
        }
        let (updated, _) = collector.rows(
            &mut signs,
            &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
        );
        assert!(updated[0].own(WindowKind::Session).is_none());
    }

    #[test]
    fn codex_rate_limits_are_historical_and_content_is_ignored() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "codex");
        let date = time::OffsetDateTime::now_utc().date();
        let day = home.path.join(format!(
            "sessions/{:04}/{:02}/{:02}",
            date.year(),
            date.month() as u8,
            date.day()
        ));
        fs::create_dir_all(&day).unwrap();
        fs::write(day.join("synthetic.jsonl"), concat!(
            "{\"type\":\"response_item\",\"payload\":{\"content\":\"PRIVATE CONTENT\"}}\n",
            "{\"timestamp\":\"2020-01-01T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":33.5,\"window_minutes\":300,\"resets_at\":1577836801},\"secondary\":{\"used_percent\":-1,\"window_minutes\":10080}}}}\n",
            "{\"timestamp\":\"invalid\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":99,\"window_minutes\":300}}}}\n",
            "{\"partial\":"
        )).unwrap();
        let (rows, _) = AccountUsageCollector::new().rows(
            &mut sign_ins(temp.path()),
            &PerProvider::claude_codex([].to_vec(), [home].to_vec()),
        );
        assert_eq!(rows[0].own(WindowKind::Session).unwrap().used_percent, 33.5);
        assert_eq!(
            rows[0].own(WindowKind::Session).unwrap().resets_at_ms,
            Some(1577836801000)
        );
        assert!(rows[0].own(WindowKind::Weekly).is_none());
        assert_eq!(rows[0].observed_at_ms, Some(1577836800000));
        assert!(rows[0].note.as_ref().unwrap().contains("historical"));
        assert!(!serde_json::to_string(&rows).unwrap().contains("PRIVATE"));
    }

    /// The entry of a home whose directory is missing says so, in passive
    /// and live mode alike: no mode reads or queries it.
    #[test]
    fn a_missing_home_says_its_directory_is_missing() {
        let temp = TempDir::new().unwrap();
        let (claude, codex) = (home(temp.path(), ".claude-gone"), home(temp.path(), "gone"));
        let (rows, _) = AccountUsageCollector::new().rows(
            &mut sign_ins(temp.path()),
            &PerProvider::claude_codex([claude].to_vec(), [codex].to_vec()),
        );
        for row in &rows {
            assert!(row.observed_at_ms.is_none() && row.windows.is_empty());
            assert_eq!(row.note.as_deref(), Some(MISSING_HOME), "{}", row.profile);
        }
    }

    /// While a pass cannot look at a home, the reading it last showed keeps
    /// its windows and its own time, is not live and says why: a status
    /// line reading of Claude and a cached rollout reading of Codex alike.
    #[test]
    fn the_kept_reading_of_a_home_that_could_not_be_looked_at_is_not_live() {
        let temp = TempDir::new().unwrap();
        let user = temp.path().join("share");
        let (claude, codex) = (home(&user, ".claude"), home(&user, "codex"));
        claude_fixture(&user, "synthetic-current", 12.5);
        let cache = temp.path().join("cache");
        let statusline = crate::claude_status::directory(Some(&cache), &user);
        fs::create_dir_all(&statusline).unwrap();
        fs::write(
            statusline.join("synthetic.json"),
            format!(r#"{{"session_id":"11111111-2222-4333-8444-555555555555","written_at":{},"rate_limits":{{"five_hour":{{"used_percentage":81}},"seven_day":{{"used_percentage":60}}}}}}"#, now_ms()),
        )
        .unwrap();
        let date = time::OffsetDateTime::now_utc().date();
        let day = codex.path.join(format!(
            "sessions/{:04}/{:02}/{:02}",
            date.year(),
            date.month() as u8,
            date.day()
        ));
        fs::create_dir_all(&day).unwrap();
        fs::write(day.join("synthetic.jsonl"), "{\"timestamp\":\"2020-01-01T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":33.5,\"window_minutes\":300}}}}
").unwrap();
        let homes = PerProvider::claude_codex(vec![claude], vec![codex]);
        let mut collector = AccountUsageCollector::with_cache_home(Some(cache));
        let mut signs = sign_ins(&user);
        let (first, _) = collector.rows(&mut signs, &homes);
        assert!(first[0].status.live, "{:?}", first[0]);
        assert_eq!(
            first[0].own(WindowKind::Session).unwrap().used_percent,
            81.0
        );
        assert_eq!(
            first[1].own(WindowKind::Session).unwrap().used_percent,
            33.5
        );
        fs::rename(&user, temp.path().join("away")).unwrap();
        let (held, _) = collector.rows(&mut signs, &homes);
        for (row, before) in held.iter().zip(&first) {
            assert!(!row.status.live, "{row:?}");
            assert_eq!(row.status.error.as_deref(), Some(UNKNOWN_HOME));
            assert_eq!(row.windows, before.windows);
            assert_eq!(row.observed_at_ms, before.observed_at_ms);
        }
    }

    #[test]
    fn invalid_values_and_empty_cache_stay_unknown() {
        assert!(percentage(f64::NAN).is_none());
        assert!(percentage(f64::INFINITY).is_none());
        assert!(percentage(-1.0).is_none());
        assert!(timestamp("bad").is_none());
        assert!(!valid_observation(u64::MAX, now_ms()));
        let temp = TempDir::new().unwrap();
        let codex = home(temp.path(), "codex");
        fs::create_dir(&codex.path).unwrap();
        let (rows, _) = AccountUsageCollector::new().rows(
            &mut sign_ins(temp.path()),
            &PerProvider::claude_codex([].to_vec(), [codex].to_vec()),
        );
        assert_eq!(rows[0].note.as_deref(), Some(NO_READING));
        #[cfg(windows)]
        assert!(same_path(
            Path::new(r"\\?\C:\Synthetic\.claude"),
            Path::new(r"C:\Synthetic\.claude")
        ));
    }

    #[test]
    fn codex_metadata_comes_from_the_same_newest_valid_limits_record() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "codex");
        let path = temp.path().join("synthetic.jsonl");
        fs::write(&path, concat!(
            "{\"timestamp\":\"2020-01-01T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"plan_type\":\"old\",\"primary\":{\"used_percent\":33,\"window_minutes\":300},\"credits\":{\"has_credits\":true,\"balance\":\"900\"}}}}\n",
            "{\"timestamp\":\"2020-01-02T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"plan_type\":\"pro\",\"primary\":{\"used_percent\":100,\"window_minutes\":300,\"resets_at\":1578009600},\"credits\":{\"has_credits\":false,\"unlimited\":false,\"balance\":\"0\"},\"rate_limit_reached_type\":\"weekly\",\"secret\":\"PRIVATE TOKEN\"}}}\n",
            "{\"timestamp\":\"2020-01-03T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":999,\"window_minutes\":300}}}}\n"
        )).unwrap();
        let row = codex_row(
            &home,
            &[regular_stamp(&path).unwrap()],
            0,
            &mut BYTE_BUDGET.clone(),
            &mut Diagnostics::default(),
        );
        assert_eq!(row.plan.as_deref(), Some("pro"));
        assert_eq!(row.status.limited.as_deref(), Some("weekly"));
        assert_eq!(
            row.status.credits.as_ref().unwrap().balance.as_deref(),
            Some("0")
        );
        assert_eq!(row.observed_at_ms, Some(1577923200000));
        assert!(!row.status.live);
        assert!(!serde_json::to_string(&row).unwrap().contains("PRIVATE"));
    }

    #[test]
    fn a_claude_profile_without_billing_does_not_confirm_a_paid_personal_tier() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("synthetic.json");
        let home = home(temp.path(), ".claude");
        let read = |kind: &str, billing: &str, fetched: u64, profile: &str| {
            fs::write(&path, format!(r#"{{"oauthAccount":{{"accountUuid":"same","organizationType":"{kind}","billingType":{billing},"profileFetchedAt":{profile}}},"cachedUsageUtilization":{{"accountUuid":"same","fetchedAtMs":{fetched},"utilization":{{"seven_day":{{"utilization":38}}}}}}}}"#)).unwrap();
            claude_row(
                &path,
                &home,
                &mut BYTE_BUDGET.clone(),
                &mut Diagnostics::default(),
            )
            .0
        };
        for kind in ["claude_max", "claude_pro"] {
            let old = read(kind, r#""none""#, 1000, "2000");
            assert_eq!(old.plan, None);
            assert!(old.windows.is_empty() && old.observed_at_ms.is_none());
            assert!(old.note.unwrap().contains("billing"));
            assert_eq!(read(kind, r#""none""#, 2000, "2000").windows.len(), 1);
            let undated = read(kind, r#""none""#, 1000, "null");
            assert!(undated.plan.is_none() && undated.windows.len() == 1);
            for billing in [r#""stripe_subscription""#, "null", "42"] {
                let active = read(kind, billing, 1000, "2000");
                assert!(active.plan.is_some() && active.windows.len() == 1);
            }
        }
        for kind in ["claude_team", "claude_enterprise", "claude_free"] {
            let other = read(kind, r#""none""#, 1000, "2000");
            assert!(other.plan.is_some() && other.windows.len() == 1);
        }
    }

    #[test]
    fn a_claude_organization_with_a_personal_rate_limit_keeps_its_plan_and_usage() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("synthetic.json");
        for (kind, expected) in [
            ("claude_team", "Claude Team"),
            ("claude_enterprise", "Claude Enterprise"),
            ("claude_free", "Claude Free"),
        ] {
            let file = format!(
                r#"{{"oauthAccount":{{"accountUuid":"same","organizationType":"{kind}","organizationRateLimitTier":"default_claude_max_20x","billingType":"none","profileFetchedAt":2000}}}}"#
            );
            crate::live_usage::tests::save_answer_in(&path, &file, "same", 1000, 0);
            let row = claude_row(
                &path,
                &home(temp.path(), ".claude"),
                &mut BYTE_BUDGET.clone(),
                &mut Diagnostics::default(),
            )
            .0;
            assert_eq!(row.plan.as_deref(), Some(expected));
            assert_eq!(row.observed_at_ms, Some(1000));
        }
    }

    #[test]
    fn a_claude_plan_is_named_by_a_display_name_claude_code_accepts_else_by_type_and_tier() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("synthetic.json");
        let plan = |name: &str| {
            fs::write(&path, format!(r#"{{"oauthAccount":{{"organizationType":"claude_max","organizationRateLimitTier":"default_claude_max_20x","accountUuid":"same","planDisplayName":{name}}}}}"#)).unwrap();
            claude_row(
                &path,
                &home(temp.path(), ".claude"),
                &mut BYTE_BUDGET.clone(),
                &mut Diagnostics::default(),
            )
            .0
            .plan
        };
        let forty = format!("\"{}\"", "a".repeat(40));
        for (name, expected) in [
            (r#""Ultra""#, "Claude Ultra"),
            (r#""Max 20x+""#, "Claude Max 20x+"),
            (r#""Équipe 2.0""#, "Claude Équipe 2.0"),
            (r#""九""#, "Claude 九"),
            (&forty, &*format!("Claude {}", "a".repeat(40))),
        ] {
            assert_eq!(plan(name).as_deref(), Some(expected), "{name}");
        }
        for name in [
            r#""Ultra\u001b[31m""#,
            r#""Ul\ttra""#,
            r#""Ultra\n""#,
            r#"" Ultra""#,
            r#""Ultra-""#,
            r#""Ultra!""#,
            r#""""#,
            &format!("\"{}\"", "a".repeat(41)),
            "null",
            "42",
        ] {
            assert_eq!(plan(name).as_deref(), Some("Claude Max 20x"), "{name}");
        }
    }

    #[test]
    fn claude_locked_reason_and_extra_usage_are_allowlisted_metadata() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("synthetic.json");
        // Read a minute ago: a five-hour window without a reset has not
        // ended yet.
        let fetched = now_ms() - 60_000;
        fs::write(&path, format!(r#"{{"oauthAccount":{{"accountUuid":"same"}},"cachedUsageUtilization":{{"accountUuid":"same","fetchedAtMs":{fetched},"utilization":{{"five_hour":{{"utilization":100,"locked_reason":"organization_policy"}},"extra_usage":{{"is_enabled":true,"utilization":12,"token":"PRIVATE TOKEN"}}}}}}}}"#)).unwrap();
        let row = claude_row(
            &path,
            &home(temp.path(), ".claude"),
            &mut BYTE_BUDGET.clone(),
            &mut Diagnostics::default(),
        )
        .0;
        assert_eq!(row.status.limited.as_deref(), Some("organization_policy"));
        assert_eq!(row.status.extra_usage.as_deref(), Some("extra usage 12%"));
        assert!(!serde_json::to_string(&row).unwrap().contains("PRIVATE"));
    }

    /// The row of an account file whose usage answer `utilization` was
    /// fetched ten minutes ago, so that the row is no longer live.
    fn claude_cached(utilization: &str) -> AccountUsage {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("synthetic.json");
        let fetched = now_ms() - 10 * 60_000;
        fs::write(&path, format!(r#"{{"oauthAccount":{{"accountUuid":"same"}},"cachedUsageUtilization":{{"accountUuid":"same","fetchedAtMs":{fetched},"utilization":{utilization}}}}}"#)).unwrap();
        claude_row(
            &path,
            &home(temp.path(), ".claude"),
            &mut BYTE_BUDGET.clone(),
            &mut Diagnostics::default(),
        )
        .0
    }

    #[test]
    fn a_usage_answer_that_cannot_be_read_says_so_and_keeps_the_plan() {
        for (utilization, said) in [(r#"{"five_hour":"full"}"#, true), ("{}", false)] {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("synthetic.json");
            let fetched = now_ms() - 60_000;
            fs::write(&path, format!(r#"{{"oauthAccount":{{"accountUuid":"same","organizationType":"claude_max","organizationRateLimitTier":"default_claude_max_20x"}},"cachedUsageUtilization":{{"accountUuid":"same","fetchedAtMs":{fetched},"utilization":{utilization}}}}}"#)).unwrap();
            let mut diagnostics = Diagnostics::default();
            let (row, _) = claude_row(
                &path,
                &home(temp.path(), ".claude"),
                &mut BYTE_BUDGET.clone(),
                &mut diagnostics,
            );
            assert_eq!(row.plan.as_deref(), Some("Claude Max 20x"), "{utilization}");
            assert!(row.observed_at_ms.is_none() && row.windows.is_empty());
            let warned = diagnostics
                .items
                .iter()
                .any(|item| item.message.contains("usage answer that could not be read"));
            assert_eq!(warned, said, "{utilization}");
        }
    }

    /// 2030-01-01T00:00:00Z.
    const RESETS_S: u64 = 1_893_456_000;

    /// Each reset time `resets_at` may be, and the time it reads as.
    pub(crate) fn reset_times() -> Vec<(String, Option<u64>)> {
        let ms = Some(RESETS_S * 1000);
        vec![
            (r#""2030-01-01T00:00:00Z""#.into(), ms),
            (r#""2030-01-01T01:00:00+01:00""#.into(), ms),
            (RESETS_S.to_string(), ms),
            (format!("{RESETS_S}.0"), ms),
            (format!("{RESETS_S}.002"), Some(RESETS_S * 1000 + 2)),
            (
                r#""2030-01-01T00:00:00.002Z""#.into(),
                Some(RESETS_S * 1000 + 2),
            ),
            ("null".into(), None),
            ("true".into(), None),
            (r#""soon""#.into(), None),
            (format!(r#""{RESETS_S}""#), None),
            (r#"{"at":1}"#.into(), None),
            ("[1893456000]".into(), None),
            ("-1".into(), None),
            ("0".into(), None),
            ("1e300".into(), None),
            // Within the safe range as seconds, beyond it as milliseconds.
            ((crate::wire::MAX_SAFE_INTEGER / 1000 + 1).to_string(), None),
        ]
    }

    #[test]
    fn a_reset_time_is_a_string_or_unix_seconds_and_anything_else_keeps_its_window() {
        for (resets, expected) in reset_times() {
            let row = claude_cached(&format!(
                r#"{{"five_hour":{{"utilization":10,"resets_at":{resets}}},
                "seven_day":{{"utilization":20,"resets_at":{resets}}},
                "limits":[{{"kind":"weekly_scoped","group":"weekly","percent":30,"resets_at":{resets},"scope":{{"model":{{"display_name":"Synthetic"}}}}}}]}}"#
            ));
            let session = row.own(WindowKind::Session).expect(&resets);
            let week = row.own(WindowKind::Weekly).expect(&resets);
            let scoped = row
                .windows
                .iter()
                .find(|w| w.scope.as_deref() == Some("Synthetic"))
                .expect(&resets);
            assert_eq!(
                [session.used_percent, week.used_percent, scoped.used_percent],
                [10.0, 20.0, 30.0],
                "{resets}"
            );
            for window in [session, week, scoped] {
                assert_eq!(window.resets_at_ms, expected, "{resets}");
            }
        }
    }

    #[test]
    fn claude_says_the_account_or_one_window_is_limited() {
        let row = claude_cached(r#"{"locked_reason":"synthetic_account_limit"}"#);
        assert_eq!(
            row.status.limited.as_deref(),
            Some("synthetic_account_limit")
        );
        assert!(row.windows.is_empty());
        assert_eq!(row.note.as_deref(), Some(CACHED_NOTE));
        let row = claude_cached(
            r#"{"five_hour":{"utilization":40},"seven_day":{"utilization":100,"resets_at":1893456000,"locked_reason":"synthetic_week_limit"}}"#,
        );
        assert_eq!(row.own(WindowKind::Session).unwrap().limited, None);
        assert_eq!(
            row.own(WindowKind::Weekly).unwrap().limited.as_deref(),
            Some("synthetic_week_limit")
        );
    }

    #[test]
    fn extra_usage_alone_is_a_reading_and_spend_is_not_extra_usage() {
        for (extra, label) in [
            (
                r#"{"is_enabled":false,"utilization":50}"#,
                "extra usage disabled",
            ),
            (r#"{"is_enabled":true,"utilization":12}"#, "extra usage 12%"),
            (
                r#"{"is_enabled":true,"utilization":null,"used_credits":5,"monthly_limit":20}"#,
                "extra usage 25%",
            ),
            (
                r#"{"is_enabled":true,"monthly_limit":null}"#,
                "extra usage enabled",
            ),
        ] {
            let row = claude_cached(&format!(r#"{{"five_hour":null,"extra_usage":{extra}}}"#));
            assert_eq!(row.status.extra_usage.as_deref(), Some(label), "{extra}");
            assert!(row.windows.is_empty());
            assert!(row.observed_at_ms.is_some());
            assert_eq!(row.note.as_deref(), Some(CACHED_NOTE));
        }
        let spend = r#""spend":{"enabled":true,"percent":50,"used_credits":5,"monthly_limit":10}"#;
        let row = claude_cached(&format!(r#"{{"seven_day":{{"utilization":20}},{spend}}}"#));
        assert_eq!(row.status.extra_usage, None);
        assert!(row.own(WindowKind::Weekly).is_some());
        let row = claude_cached(&format!(r#"{{"five_hour":null,{spend}}}"#));
        assert_eq!(row.status.extra_usage, None);
        assert_eq!(row.observed_at_ms, None);
        assert_eq!(row.note.as_deref(), Some(NO_READING));
    }

    /// The row a Claude home whose account cache holds `utilization` shows.
    /// Not the default home, so no status line export is read.
    fn claude_scoped(utilization: &str) -> AccountUsage {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "custom");
        fs::create_dir_all(&home.path).unwrap();
        fs::write(
            home.path.join(".claude.json"),
            format!(r#"{{"oauthAccount":{{"accountUuid":"same"}},"cachedUsageUtilization":{{"accountUuid":"same","fetchedAtMs":1000000,"utilization":{utilization}}}}}"#),
        )
        .unwrap();
        AccountUsageCollector::new()
            .rows(
                &mut sign_ins(temp.path()),
                &PerProvider::claude_codex([home].to_vec(), [].to_vec()),
            )
            .0
            .remove(0)
    }

    #[test]
    fn claude_scoped_windows_come_from_limits_model_scoped_and_per_model_windows() {
        let row = claude_scoped(
            r#"{"five_hour":null,"seven_day":{"utilization":30,"resets_at":"2026-11-12T00:00:00Z","limit_dollars":null},
            "seven_day_opus":{"utilization":12.5,"resets_at":"2026-11-13T00:00:00Z"},"seven_day_sonnet":null,
            "limits":[
              {"kind":"weekly_all","group":"weekly","percent":30,"severity":"normal","resets_at":"2026-11-12T00:00:00Z","scope":null,"is_active":true},
              {"kind":"weekly_scoped","group":"weekly","percent":64,"severity":"normal","resets_at":"2026-11-12T00:00:00Z","scope":{"model":{"id":null,"display_name":"Synthetic"},"surface":null},"is_active":false,"future":{"nested":[1]}},
              {"kind":"daily_scoped","percent":5,"scope":{"model":null,"surface":{"display_name":"Synthetic surface"}}},
              {"kind":"monthly_scoped","percent":9,"scope":{"model":{"display_name":"Synthetic"}}},
              {"kind":"fortnight_scoped","group":"fortnight","percent":11,"scope":{"model":{"display_name":"Synthetic"}}},
              {"kind":"weekly_scoped","percent":"high","scope":{"model":{"display_name":"Malformed"}}},
              {"kind":"weekly_scoped","percent":101,"scope":{"model":{"display_name":"Too high"}}},
              {"kind":"weekly_scoped","percent":7,"scope":"PRIVATE CONTENT"},
              42
            ],
            "model_scoped":[{"display_name":"synthetic","utilization":99},{"display_name":"Other","utilization":3,"resets_at":"bad","locked_reason":"synthetic_lock"},{"display_name":null,"utilization":50}],
            "unknown_block":{"rows":[{"display_name":"PRIVATE CONTENT"}]}}"#,
        );
        let windows: Vec<_> = row
            .windows
            .iter()
            .map(|w| {
                (
                    w.scope.as_deref(),
                    w.kind,
                    w.label.as_deref(),
                    w.used_percent,
                    w.window_minutes,
                    w.resets_at_ms.is_some(),
                    w.limited.as_deref(),
                )
            })
            .collect();
        use WindowKind::*;
        assert_eq!(
            windows,
            [
                // The account's own week, reported again in `limits`; its
                // five-hour window is absent.
                (None, Weekly, None, 30.0, Some(10_080), true, None),
                // The lowercase repeat in `model_scoped` is the same limit
                // in the same reading: its higher share, with the length and
                // reset `limits` gives, in the place and the name `limits`
                // gave it.
                (
                    Some("Synthetic"),
                    Weekly,
                    None,
                    99.0,
                    Some(10_080),
                    true,
                    None
                ),
                (
                    Some("Synthetic surface"),
                    Other,
                    None,
                    5.0,
                    Some(1440),
                    false,
                    None
                ),
                // One scope can have windows of several periods.
                (Some("Synthetic"), Monthly, None, 9.0, None, false, None),
                (
                    Some("Synthetic"),
                    Other,
                    Some("fortnight"),
                    11.0,
                    None,
                    false,
                    None
                ),
                (
                    Some("Other"),
                    Weekly,
                    None,
                    3.0,
                    None,
                    false,
                    Some("synthetic_lock")
                ),
                (Some("Opus"), Weekly, None, 12.5, Some(10_080), true, None),
            ]
        );
        assert_eq!(row.observed_at_ms, Some(1000000));
        // Every window carries the cache's own observation time.
        assert!(row.windows.iter().all(|w| w.observed_at_ms == 1000000));
        let output = serde_json::to_string(&row).unwrap();
        assert!(!output.contains("PRIVATE"));
        assert!(output.contains(r#""scope":"Synthetic surface","kind":"other""#));
    }

    #[test]
    fn a_scoped_week_in_limits_and_model_scoped_shows_its_higher_share() {
        let row = claude_scoped(
            r#"{"limits":[{"kind":"weekly_scoped","group":"weekly","percent":64,"resets_at":"2030-01-01T00:00:00Z","locked_reason":"weekly_limit","scope":{"model":{"display_name":"Synthetic"}}}],
            "model_scoped":[{"display_name":"Synthetic","utilization":99}]}"#,
        );
        // The repeat without a reset keeps what `limits` says of the window.
        assert_eq!(
            row.shares(now_ms()),
            [(Some("Synthetic"), WindowKind::Weekly, Some(10_080), 99.0)]
        );
        let week = row.scoped()[0];
        assert_eq!(week.resets_at_ms, Some(1_893_456_000_000));
        assert!(week.limited.is_some());
        assert!(
            row.windows.iter().all(|w| w.used_percent != 64.0),
            "{row:?}"
        );
    }

    #[test]
    fn an_account_wide_week_in_limits_is_the_accounts_week() {
        let row = claude_scoped(
            r#"{"seven_day":{"utilization":30},"limits":[{"kind":"weekly_all","group":"weekly","percent":32,"resets_at":"2030-01-01T00:00:00Z","scope":null},{"kind":"weekly_scoped","percent":7,"scope":{"model":{"display_name":""}}}]}"#,
        );
        // The same week twice: the higher share, once.
        assert_eq!(
            row.shares(now_ms()),
            [(None, WindowKind::Weekly, Some(10_080), 32.0)]
        );
        let week = row.own(WindowKind::Weekly).unwrap();
        assert_eq!(week.resets_at_ms, Some(1_893_456_000_000));
        // Without a separate `seven_day` it is still the account's week.
        // A scoped kind without its scope, or the limit of one surface, is
        // not.
        let row = claude_scoped(
            r#"{"limits":[{"kind":"weekly_all","group":"weekly","percent":32,"resets_at":"2030-01-01T00:00:00Z","scope":null},{"kind":"weekly_scoped","group":"weekly","percent":99},{"kind":"weekly_cowork","group":"weekly","percent":88,"scope":null}]}"#,
        );
        assert_eq!(
            row.shares(now_ms()),
            [(None, WindowKind::Weekly, Some(10_080), 32.0)]
        );
    }

    #[test]
    fn two_codex_buckets_of_one_name_keep_the_windows_of_both() {
        let mut codex = CodexHome::new();
        codex.sign_in("synthetic-a");
        let read_s = now_ms() as i64 / 1000 - 60;
        let at = time::OffsetDateTime::from_unix_timestamp(read_s)
            .unwrap()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let record = |limits: &str| {
            format!(
                "{{\"timestamp\":\"{at}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{limits}}}}}\n"
            )
        };
        fs::write(
            &codex.rollout,
            record(r#"{"limit_id":"codex_a","limit_name":"Synthetic","primary":{"used_percent":30,"window_minutes":300}}"#)
                + &record(r#"{"limit_id":"codex_b","limit_name":"Synthetic","secondary":{"used_percent":60,"window_minutes":10080}}"#),
        )
        .unwrap();
        let row = codex.collect();
        assert_eq!(row.observed_at_ms, Some(read_s as u64 * 1000));
        assert_eq!(
            row.shares(now_ms()),
            [
                (Some("Synthetic"), WindowKind::Session, Some(300), 30.0),
                (Some("Synthetic"), WindowKind::Weekly, Some(10_080), 60.0),
            ]
        );
    }

    #[test]
    fn a_claude_limit_that_names_no_period_is_its_model_scoped_weekly_limit_once() {
        let row = claude_scoped(
            r#"{"limits":[{"percent":40,"resets_at":"2026-11-12T00:00:00Z","scope":{"model":{"display_name":"Synthetic"}}}],
            "model_scoped":[{"display_name":"Synthetic","utilization":40}]}"#,
        );
        let scoped: Vec<_> = row
            .scoped()
            .iter()
            .map(|w| {
                (
                    w.scope.as_deref(),
                    w.kind,
                    w.used_percent,
                    w.resets_at_ms.is_some(),
                )
            })
            .collect();
        assert_eq!(
            scoped,
            [(Some("Synthetic"), WindowKind::Weekly, 40.0, true)]
        );
    }

    #[test]
    fn two_windows_of_one_bucket_over_one_period_keep_the_higher_share() {
        // A five-hour and a four-hour window are both session windows.
        let pair = r#""primary":{"used_percent":20,"window_minutes":300},"secondary":{"used_percent":60,"window_minutes":240}"#;
        for (rate_limits, scope) in [
            (format!("{{{pair}}}"), None),
            (
                format!(r#"{{"limit_id":"codex_other","limit_name":"Synthetic",{pair}}}"#),
                Some("Synthetic".to_owned()),
            ),
        ] {
            let windows: Vec<_> = codex_record(&rate_limits)
                .into_iter()
                .map(|w| (w.scope, w.kind, w.used_percent, w.window_minutes))
                .collect();
            assert_eq!(
                windows,
                [(scope, WindowKind::Session, 60.0, Some(240))],
                "{rate_limits}"
            );
        }
    }

    #[test]
    fn a_passive_codex_bucket_without_a_plan_follows_the_accounts_free_plan() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("synthetic.jsonl");
        fs::write(&path, concat!(
            "{\"timestamp\":\"2020-01-01T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex_other\",\"limit_name\":\"Synthetic\",\"primary\":{\"used_percent\":12}}}}\n",
            "{\"timestamp\":\"2020-01-01T00:01:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex\",\"plan_type\":\"free\",\"primary\":{\"used_percent\":3}}}}\n",
        )).unwrap();
        let row = codex_row(
            &home(temp.path(), "codex"),
            &[regular_stamp(&path).unwrap()],
            0,
            &mut BYTE_BUDGET.clone(),
            &mut Diagnostics::default(),
        );
        let kinds: Vec<_> = row
            .windows
            .iter()
            .map(|w| (w.scope.as_deref(), w.kind))
            .collect();
        assert_eq!(
            kinds,
            [
                (None, WindowKind::Monthly),
                (Some("Synthetic"), WindowKind::Monthly)
            ]
        );
    }

    #[test]
    fn claude_scoped_windows_absent_or_malformed_leave_the_reading_intact() {
        for utilization in [
            r#"{"seven_day":{"utilization":30}}"#,
            r#"{"seven_day":{"utilization":30},"limits":null,"model_scoped":null,"seven_day_opus":null}"#,
            r#"{"seven_day":{"utilization":30},"limits":"bogus","model_scoped":{"display_name":"x"},"seven_day_opus":"bogus"}"#,
            r#"{"seven_day":{"utilization":30},"limits":[{"scope":{"model":{"display_name":""}},"percent":5}],"model_scoped":[[],{"utilization":5}]}"#,
        ] {
            let row = claude_scoped(utilization);
            assert!(row.scoped().is_empty(), "{utilization}");
            assert_eq!(
                row.own(WindowKind::Weekly).map(|w| w.used_percent),
                Some(30.0),
                "{utilization}"
            );
        }
        // A reading with only a scoped window is still a reading.
        let row =
            claude_scoped(r#"{"model_scoped":[{"display_name":"Synthetic","utilization":0}]}"#);
        assert_eq!(row.scoped().len(), 1);
        assert_eq!(row.scoped()[0].used_percent, 0.0);
        assert_eq!(row.observed_at_ms, Some(1000000));
        // At most WINDOWS_MAX, however many the provider lists.
        let many: Vec<String> = (0..40)
            .map(|n| format!(r#"{{"display_name":"model {n}","utilization":{n}}}"#))
            .collect();
        let row = claude_scoped(&format!(r#"{{"model_scoped":[{}]}}"#, many.join(",")));
        assert_eq!(row.windows.len(), WINDOWS_MAX);
    }

    #[test]
    fn codex_other_buckets_are_scoped_windows_and_never_replace_the_account_windows() {
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "codex");
        let path = temp.path().join("synthetic.jsonl");
        fs::write(&path, concat!(
            "{\"timestamp\":\"2020-01-01T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex\",\"limit_name\":null,\"primary\":{\"used_percent\":20,\"window_minutes\":300}}}}\n",
            "{\"timestamp\":\"2020-01-02T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex_synthetic\",\"limit_name\":\"Synthetic bucket\",\"primary\":{\"used_percent\":10,\"window_minutes\":300},\"secondary\":{\"used_percent\":40,\"window_minutes\":10080,\"resets_at\":1578009600}}}}\n",
            "{\"timestamp\":\"2020-01-03T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex_synthetic\",\"limit_name\":\"synthetic BUCKET\",\"primary\":{\"used_percent\":50,\"window_minutes\":300},\"rate_limit_reached_type\":\"rate_limit_reached\"}}}\n",
            "{\"timestamp\":\"2020-01-01T12:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex_unnamed\",\"secondary\":{\"used_percent\":5,\"window_minutes\":10080}}}}\n",
            "{\"timestamp\":\"2020-01-01T13:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex_pair\",\"limit_name\":\"Pair\",\"primary\":{\"used_percent\":80,\"window_minutes\":300,\"resets_at\":1},\"secondary\":{\"used_percent\":40,\"window_minutes\":10080}}}}\n",
        )).unwrap();
        let row = codex_row(
            &home,
            &[regular_stamp(&path).unwrap()],
            0,
            &mut BYTE_BUDGET.clone(),
            &mut Diagnostics::default(),
        );
        // The account's own bucket keeps its windows and observation time.
        assert_eq!(row.own(WindowKind::Session).unwrap().used_percent, 20.0);
        assert_eq!(row.observed_at_ms, Some(1577836800000));
        assert!(row.status.limited.is_none());
        let scoped: Vec<_> = row
            .scoped()
            .iter()
            .map(|w| {
                (
                    w.scope.as_deref().unwrap(),
                    w.kind,
                    w.used_percent,
                    w.limited.as_deref(),
                    w.observed_at_ms,
                )
            })
            .collect();
        use WindowKind::*;
        assert_eq!(
            scoped,
            [
                // Buckets in the order first read. The newest record of a
                // bucket replaces all its windows, and keeps its own time,
                // not the account's.
                (
                    "synthetic BUCKET",
                    Session,
                    50.0,
                    Some("rate_limit_reached"),
                    1578009600000
                ),
                ("codex_unnamed", Weekly, 5.0, None, 1577880000000),
                // Both windows stay, also the one that has reset since.
                ("Pair", Session, 80.0, None, 1577883600000),
                ("Pair", Weekly, 40.0, None, 1577883600000),
            ]
        );
        // Two scopes with a weekly window each: both keep their scope in JSON.
        let json = serde_json::to_value(&row).unwrap();
        let weekly: Vec<&serde_json::Value> = json["windows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|w| w["kind"] == "weekly")
            .map(|w| &w["scope"])
            .collect();
        assert_eq!(
            weekly,
            [
                &serde_json::json!("codex_unnamed"),
                &serde_json::json!("Pair")
            ]
        );
    }

    /// The account's windows as one rollout record with `rate_limits` says.
    fn codex_record(rate_limits: &str) -> Vec<UsageWindow> {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("synthetic.jsonl");
        fs::write(&path, format!(
            "{{\"timestamp\":\"2020-01-01T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{rate_limits}}}}}\n"
        )).unwrap();
        codex_row(
            &home(temp.path(), "codex"),
            &[regular_stamp(&path).unwrap()],
            0,
            &mut BYTE_BUDGET.clone(),
            &mut Diagnostics::default(),
        )
        .windows
    }

    #[test]
    fn codex_free_and_go_have_a_monthly_primary_only_when_it_has_no_duration() {
        use WindowKind::*;
        let kinds = |rate_limits: &str| -> Vec<(WindowKind, Option<u64>)> {
            codex_record(rate_limits)
                .iter()
                .map(|w| (w.kind, w.window_minutes))
                .collect()
        };
        for plan in ["free", "go", "Free"] {
            assert_eq!(
                kinds(&format!(
                    r#"{{"plan_type":"{plan}","primary":{{"used_percent":12}},"secondary":{{"used_percent":3}}}}"#
                )),
                [(Monthly, None), (Weekly, None)],
                "{plan}"
            );
            // An explicit duration wins, and the kind follows from it.
            assert_eq!(
                kinds(&format!(
                    r#"{{"plan_type":"{plan}","primary":{{"used_percent":12,"window_minutes":300}}}}"#
                )),
                [(Session, Some(300))],
                "{plan}"
            );
        }
        assert_eq!(
            kinds(r#"{"plan_type":"plus","primary":{"used_percent":12}}"#),
            [(Session, None)]
        );
        // A scoped bucket follows its own plan.
        let scoped = codex_record(
            r#"{"limit_id":"codex_other","plan_type":"go","primary":{"used_percent":12}}"#,
        );
        assert_eq!(
            (scoped[0].scope.as_deref(), scoped[0].kind),
            (Some("codex_other"), Monthly)
        );
    }

    #[test]
    fn a_codex_window_without_boundaries_is_kept_and_a_31_day_cycle_is_monthly() {
        let windows = codex_record(
            r#"{"primary":{"used_percent":12},"secondary":{"used_percent":7,"window_minutes":44640,"resets_at":1577923200}}"#,
        );
        let kept: Vec<_> = windows
            .iter()
            .map(|w| (w.kind, w.used_percent, w.window_minutes, w.resets_at_ms))
            .collect();
        assert_eq!(
            kept,
            [
                (WindowKind::Other, 12.0, None, None),
                (WindowKind::Monthly, 7.0, Some(44_640), Some(1577923200000)),
            ]
        );
        let json = serde_json::to_value(&windows[1]).unwrap();
        assert_eq!(json["kind"], "monthly");
        for (days, kind) in [
            (28, WindowKind::Monthly),
            (30, WindowKind::Monthly),
            (31, WindowKind::Monthly),
            (7, WindowKind::Weekly),
            (1, WindowKind::Other),
            (14, WindowKind::Other),
            (90, WindowKind::Other),
        ] {
            assert_eq!(WindowKind::of_minutes(days * 1440), kind, "{days} days");
        }
        assert_eq!(WindowKind::of_minutes(300), WindowKind::Session);
    }

    #[test]
    fn statusline_shows_the_newest_report_of_each_window_and_keeps_age() {
        use crate::claude_status::StatuslineReading;
        let temp = TempDir::new().unwrap();
        let mut cache = unread(Provider::Claude, &home(temp.path(), ".claude"));
        let reading = |written, reset, used, kind| StatuslineReading {
            session_id: "synthetic".into(),
            written_at_ms: written,
            context_capacity: None,
            windows: vec![UsageWindow {
                scope: None,
                kind,
                label: None,
                used_percent: used,
                window_minutes: None,
                resets_at_ms: Some(reset),
                limited: None,
                observed_at_ms: written,
                earlier: None,
            }],
        };
        let at = 200_000_000;
        // Scoped windows from an older cache reading keep that reading's
        // time; the cache's own account-wide window is replaced.
        let scoped = UsageWindow {
            scope: Some("Synthetic".into()),
            kind: WindowKind::Weekly,
            label: None,
            used_percent: 50.0,
            window_minutes: Some(10_080),
            resets_at_ms: None,
            limited: None,
            observed_at_ms: at - 7_200_000,
            earlier: None,
        };
        let cached_week = UsageWindow {
            scope: None,
            ..scoped.clone()
        };
        cache.observe(at - 7_200_000, [cached_week, scoped]);
        use WindowKind::*;
        let readings = vec![
            reading(at - 100, at + 10000, 20.0, Session),
            reading(at - 200, at + 10000, 40.0, Session),
            reading(at - 300, at + 20000, 1.0, Session),
            // Reset since it was written.
            reading(at - 400, at - 1, 90.0, Session),
            reading(at - 500, at + 20000, 60.0, Weekly),
            reading(at - 86_400_001, at + 999999, 100.0, Session),
        ];
        merge_statusline(&mut cache, &readings, at, 0);
        let row = cache.resolve(at);
        // The newest report of each window, whatever its share.
        assert_eq!(row.own(Session).unwrap().used_percent, 20.0);
        assert_eq!(row.own(Weekly).unwrap().used_percent, 60.0);
        assert_eq!(row.observed_at_ms, Some(at - 500));
        assert_eq!(row.scoped()[0].observed_at_ms, at - 7_200_000);
        assert_eq!(row.windows.len(), 3);
        assert_eq!(row.source, STATUSLINE_SOURCE);
        // After an account switch, readings written before it are not used.
        let mut switched = unread(Provider::Claude, &home(temp.path(), ".claude"));
        merge_statusline(&mut switched, &readings, at, at - 250);
        let switched = switched.resolve(at);
        assert_eq!(switched.own(Session).unwrap().used_percent, 20.0);
        assert!(switched.own(Weekly).is_none());
        assert_eq!(switched.observed_at_ms, Some(at - 100));
        let mut none = unread(Provider::Claude, &home(temp.path(), ".claude"));
        merge_statusline(&mut none, &readings, at, at);
        let none = none.resolve(at);
        assert!(none.observed_at_ms.is_none() && none.source != STATUSLINE_SOURCE);
    }

    /// A row's source and note are of the record that gives it its time,
    /// the newer of a saved answer at 80 % and a status line record at
    /// 70 %, a minute apart. Live while that time is fresh, cached after.
    #[test]
    fn a_claude_row_names_the_record_its_time_is_of() {
        use crate::claude_status::StatuslineReading;
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("synthetic.json");
        let at = now_ms();
        let (older, newer) = (at - 2 * 60_000, at - 60_000);
        let reset = (at / 1000 + 7200) * 1000;
        let saved = "cached Claude usage (synthetic.json cachedUsageUtilization)";
        let home = home(temp.path(), ".claude");
        for (fetched, written, shown) in [
            (
                older,
                newer,
                (70.0, newer, STATUSLINE_SOURCE, STATUSLINE_CACHED),
            ),
            (newer, older, (80.0, newer, SAVED_SOURCE, saved)),
        ] {
            fs::write(&path, format!(r#"{{"oauthAccount":{{"accountUuid":"same"}},"cachedUsageUtilization":{{"accountUuid":"same","fetchedAtMs":{fetched},"utilization":{{"five_hour":{{"utilization":80,"resets_at":{}}}}}}}}}"#, reset / 1000)).unwrap();
            let used = 70.0;
            let (mut budget, mut diagnostics) = (usize::MAX, Diagnostics::default());
            let (mut reading, _) = read_claude(&path, &home, 0, at, &mut budget, &mut diagnostics);
            let status = StatuslineReading {
                session_id: "synthetic".into(),
                written_at_ms: written,
                context_capacity: None,
                windows: vec![UsageWindow {
                    scope: None,
                    kind: WindowKind::Session,
                    label: None,
                    used_percent: used,
                    window_minutes: Some(300),
                    resets_at_ms: Some(reset),
                    limited: None,
                    observed_at_ms: written,
                    earlier: None,
                }],
            };
            merge_statusline(&mut reading, &[status], at, 0);
            let (share, time, live, cached) = shown;
            let row = reading.resolve(at);
            let session = |row: &AccountUsage| row.own(WindowKind::Session).unwrap().used_percent;
            assert_eq!(
                (
                    session(&row),
                    row.observed_at_ms,
                    row.status.live,
                    row.source.as_str()
                ),
                (share, Some(time), true, live)
            );
            let later = reading.resolve(at + 5 * 60_000);
            assert_eq!(
                (session(&later), later.status.live, later.source.as_str()),
                (share, false, cached)
            );
        }
    }

    #[test]
    fn the_statusline_shows_the_window_still_running_however_many_sessions_saw_one_end() {
        use crate::claude_status::StatuslineReading;
        let temp = TempDir::new().unwrap();
        let hour = 3_600_000;
        let at = 200_000_000;
        // Session files in the order they are read: five-hour windows at the
        // share each ended with, then the one running now.
        let readings: Vec<_> = [(23, 19, 90.0), (18, 14, 80.0), (13, 9, 70.0), (8, 4, 60.0)]
            .into_iter()
            .map(|(written, reset, used)| (at - written * hour, at - reset * hour, used))
            .chain([(at - hour, at + 4 * hour, 10.0)])
            .map(|(written, reset, used)| StatuslineReading {
                session_id: "synthetic".into(),
                written_at_ms: written,
                context_capacity: None,
                windows: vec![UsageWindow {
                    scope: None,
                    kind: WindowKind::Session,
                    label: None,
                    used_percent: used,
                    window_minutes: Some(300),
                    resets_at_ms: Some(reset),
                    limited: None,
                    observed_at_ms: written,
                    earlier: None,
                }],
            })
            .collect();
        let mut reading = unread(Provider::Claude, &home(temp.path(), ".claude"));
        merge_statusline(&mut reading, &readings, at, 0);
        let row = reading.resolve(at);
        let five_hours = row.own(WindowKind::Session).unwrap();
        assert_eq!(
            (
                five_hours.used_percent,
                five_hours.window_minutes,
                five_hours.resets_at_ms
            ),
            (10.0, Some(300), Some(at + 4 * hour))
        );
        assert!(five_hours.current(at));
    }

    #[test]
    fn the_statusline_never_takes_an_account_past_the_window_limit() {
        use crate::claude_status::StatuslineReading;
        let temp = TempDir::new().unwrap();
        let at = 200_000_000;
        let window = |scope: Option<String>, kind| UsageWindow {
            scope,
            kind,
            label: None,
            used_percent: 10.0,
            window_minutes: None,
            resets_at_ms: Some(at + 10_000),
            limited: None,
            observed_at_ms: at - 100,
            earlier: None,
        };
        let mut cache = unread(Provider::Claude, &home(temp.path(), ".claude"));
        cache.observe(
            at - 100,
            (0..WINDOWS_MAX).map(|n| window(Some(format!("model {n}")), WindowKind::Weekly)),
        );
        let reading = StatuslineReading {
            session_id: "synthetic".into(),
            written_at_ms: at - 100,
            context_capacity: None,
            windows: vec![
                window(None, WindowKind::Session),
                window(None, WindowKind::Weekly),
            ],
        };
        merge_statusline(&mut cache, &[reading], at, 0);
        let row = cache.resolve(at);
        assert_eq!(row.windows.len(), WINDOWS_MAX);
        assert!(row.own(WindowKind::Session).is_some() && row.own(WindowKind::Weekly).is_some());
    }

    /// A Codex home with one rollout of today, read by one collector.
    struct CodexHome {
        temp: TempDir,
        home: Home,
        rollout: PathBuf,
        collector: AccountUsageCollector,
        sign_ins: SignIns,
    }

    impl CodexHome {
        fn new() -> Self {
            let temp = TempDir::new().unwrap();
            let home = home(temp.path(), "codex");
            let date = time::OffsetDateTime::now_utc().date();
            let day = home.path.join(format!(
                "sessions/{:04}/{:02}/{:02}",
                date.year(),
                date.month() as u8,
                date.day()
            ));
            fs::create_dir_all(&day).unwrap();
            Self {
                sign_ins: sign_ins(temp.path()),
                temp,
                home,
                rollout: day.join("synthetic.jsonl"),
                collector: AccountUsageCollector::new(),
            }
        }

        fn sign_in(&self, id: &str) {
            crate::providers::rewrite(
                &self.home.path.join("auth.json"),
                &format!(
                    r#"{{"auth_mode":"chatgpt","OPENAI_API_KEY":null,"tokens":{{"id_token":"PRIVATE TOKEN","access_token":"PRIVATE TOKEN","refresh_token":"PRIVATE TOKEN","account_id":"{id}"}},"last_refresh":"2026-01-01T00:00:00Z"}}"#
                ),
            );
        }

        /// Token count records, each `(observed at, used percent)`.
        fn write(&self, records: &[(u64, f64)]) {
            let mut text = String::new();
            for (at_ms, used) in records {
                let at =
                    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(*at_ms) * 1_000_000)
                        .unwrap()
                        .format(&time::format_description::well_known::Rfc3339)
                        .unwrap();
                text += &format!(
                    "{{\"timestamp\":\"{at}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{{\"primary\":{{\"used_percent\":{used},\"window_minutes\":300}}}}}}}}\n"
                );
            }
            fs::write(&self.rollout, text).unwrap();
        }

        /// The home's row, read again now as the next ten-second check would.
        fn collect(&mut self) -> AccountUsage {
            self.read().resolve(now_ms())
        }

        /// The home's reading, read again now as the next ten-second check
        /// would.
        fn read(&mut self) -> AccountReading {
            let key = cache_key(Provider::Codex, &self.home.path);
            if let Some(cache) = self.collector.cache.get_mut(&key) {
                cache.checked = Instant::now() - RECHECK;
            }
            self.collector
                .collect(
                    &mut self.sign_ins,
                    &PerProvider::claude_codex(
                        [].to_vec(),
                        std::slice::from_ref(&self.home).to_vec(),
                    ),
                    &mut Looks::default(),
                    Moment::now(),
                )
                .0
                .remove(0)
        }
    }

    /// With no query of TTAM's own, as with live usage off, a Codex rollout
    /// record is live by the rule every reading follows: under five minutes
    /// before the output's clock and not after it, of an account TTAM could
    /// identify.
    #[test]
    fn a_codex_rollout_record_is_live_under_five_minutes_before_the_outputs_clock() {
        let mut codex = CodexHome::new();
        codex.sign_in("synthetic-a");
        let written = now_ms() / 1000 * 1000 - 60_000;
        codex.write(&[(written, 30.0)]);
        let reading = codex.read();
        for (at, live) in [
            (written - 1, false),
            (written, true),
            (written + 299_999, true),
            (written + 300_000, false),
        ] {
            let row = reading.resolve(at);
            assert_eq!(row.status.live, live, "{at}: {row:?}");
            assert_eq!(row.observed_at_ms, Some(written));
            assert_eq!(row.status.error, None);
            let (source, note) = if live {
                (CODEX_ROLLOUT_SOURCE, CODEX_ROLLOUT_NOTE)
            } else {
                (CODEX_CACHED_SOURCE, CACHED_NOTE)
            };
            assert_eq!(row.source, source);
            assert_eq!(row.note.as_deref(), Some(note));
        }
        // Rollouts do not name their account, so one of a sign-in that
        // names none is not live, and says why.
        let mut unnamed = CodexHome::new();
        fs::write(
            unnamed.home.path.join("auth.json"),
            r#"{"OPENAI_API_KEY":"PRIVATE KEY"}"#,
        )
        .unwrap();
        unnamed.write(&[(written, 30.0)]);
        let row = unnamed.read().resolve(written + 1000);
        assert_eq!(row.observed_at_ms, Some(written));
        assert!(!row.status.live, "{row:?}");
        assert_eq!(row.status.error.as_deref(), Some(UNIDENTIFIED));
    }

    #[test]
    fn a_codex_rollout_from_before_an_account_switch_is_not_shown_for_the_new_account() {
        let mut codex = CodexHome::new();
        let now = now_ms();
        codex.write(&[(now - 60_000, 30.0)]);
        codex.sign_in("synthetic-a");
        let first = codex.collect();
        assert_eq!(first.own(WindowKind::Session).unwrap().used_percent, 30.0);
        assert!(first.sign_in.is_some());
        // The same account after a token refresh is no switch.
        codex.sign_in("synthetic-a");
        let refreshed = codex.collect();
        assert_eq!(refreshed.observed_at_ms, first.observed_at_ms);
        assert_eq!(refreshed.sign_in, first.sign_in);
        // A rewrite of the same length within one tick of the file system's
        // clock keeps its stamp.
        std::thread::sleep(Duration::from_millis(20));
        codex.sign_in("synthetic-b");
        let switched = codex.collect();
        assert!(switched.observed_at_ms.is_none() && switched.own(WindowKind::Session).is_none());
        assert!(switched.sign_in.is_some() && switched.sign_in != first.sign_in);
        // A record written after the switch is shown.
        codex.write(&[(now - 60_000, 30.0), (now_ms() + 1, 55.0)]);
        let after = codex.collect();
        assert_eq!(after.own(WindowKind::Session).unwrap().used_percent, 55.0);
        assert_eq!(after.sign_in, switched.sign_in);
        let output = serde_json::to_string(&after).unwrap();
        assert!(!output.contains("PRIVATE") && !output.contains("synthetic-b"));
        // While the sign-in cannot be read, what was shown stays, and a newer
        // record is not taken for any account.
        codex.write(&[
            (now - 60_000, 30.0),
            (now_ms() + 1, 55.0),
            (now_ms() + 2, 66.0),
        ]);
        fs::write(codex.home.path.join("auth.json"), "{\"partial\":").unwrap();
        let unknown = codex.collect();
        assert_eq!(unknown.own(WindowKind::Session).unwrap().used_percent, 55.0);
        codex.sign_in("synthetic-b");
        let readable = codex.collect();
        assert_eq!(
            readable.own(WindowKind::Session).unwrap().used_percent,
            66.0
        );
        assert_eq!(readable.sign_in, switched.sign_in);
        // A sign-in file that is gone is a switch too.
        std::thread::sleep(Duration::from_millis(10));
        fs::remove_file(codex.home.path.join("auth.json")).unwrap();
        let absent = codex.collect();
        assert!(absent.observed_at_ms.is_none());
        assert!(matches!(
            codex.sign_ins.check(Provider::Codex, &codex.home),
            SignIn::Known {
                account: Account::Absent,
                ..
            }
        ));
    }

    #[test]
    fn a_rollout_written_before_a_switch_is_found_is_not_the_new_accounts() {
        let mut codex = CodexHome::new();
        codex.sign_in("synthetic-a");
        let old = now_ms() - 60_000;
        codex.write(&[(old, 30.0)]);
        assert_eq!(
            codex
                .collect()
                .own(WindowKind::Session)
                .unwrap()
                .used_percent,
            30.0
        );
        // B signs in and a session writes a record, all before the next
        // check finds the switch: the record names no account, so it may
        // still be A's.
        codex.sign_in("synthetic-b");
        let between = now_ms();
        codex.write(&[(old, 30.0), (between, 55.0)]);
        std::thread::sleep(Duration::from_millis(5));
        assert!(codex.collect().own(WindowKind::Session).is_none());
        // A record written once the switch was found is B's.
        codex.write(&[(old, 30.0), (between, 55.0), (now_ms(), 77.0)]);
        assert_eq!(
            codex
                .collect()
                .own(WindowKind::Session)
                .unwrap()
                .used_percent,
            77.0
        );
    }

    #[test]
    fn a_rollout_written_while_another_account_was_signed_in_is_not_shown_after_a_switch_back() {
        let mut codex = CodexHome::new();
        codex.sign_in("synthetic-a");
        let old = now_ms() - 60_000;
        codex.write(&[(old, 30.0)]);
        // No query answers: the live service only checks the sign-in.
        let mut live = crate::live_usage::LiveUsageService::new(
            None,
            PerProvider::claude_codex(Vec::new(), vec![codex.home.clone()]),
            &crate::settings::queries_with(PerProvider::claude_codex(
                None,
                Some(codex.temp.path().join("missing-codex")),
            )),
        );
        let first = codex.read();
        let mut poll = |codex: &mut CodexHome, passive: &AccountReading| {
            live.poll(
                &mut codex.sign_ins,
                &mut Looks::default(),
                std::time::Instant::now(),
                crate::live_usage::Starts::Due,
                crate::live_usage::Admission::Queued,
                std::slice::from_ref(passive),
                &crate::live_usage::Working::new(),
            )
            .remove(0)
            .resolve(now_ms())
        };
        assert_eq!(
            poll(&mut codex, &first)
                .own(WindowKind::Session)
                .unwrap()
                .used_percent,
            30.0
        );
        // Between two passive checks, B signs in and writes a record, then A
        // signs in again. Only the live service sees B.
        std::thread::sleep(Duration::from_millis(20));
        codex.sign_in("synthetic-b");
        std::thread::sleep(Duration::from_millis(20));
        poll(&mut codex, &first);
        codex.write(&[(old, 30.0), (now_ms(), 71.0)]);
        std::thread::sleep(Duration::from_millis(20));
        codex.sign_in("synthetic-a");
        std::thread::sleep(Duration::from_millis(20));
        poll(&mut codex, &first);
        let second = codex.read();
        assert_eq!(
            second
                .resolve(now_ms())
                .own(WindowKind::Session)
                .map(|w| w.used_percent),
            None
        );
        assert_eq!(
            poll(&mut codex, &second)
                .own(WindowKind::Session)
                .map(|w| w.used_percent),
            None
        );
    }

    /// A Codex rollout record of now minus a minute: `rate_limits` as written.
    fn codex_line(rate_limits: &str) -> String {
        codex_line_at(now_ms() / 1000 * 1000 - 60_000, rate_limits)
    }

    /// A Codex rollout record of `at_ms`: `rate_limits` as written.
    fn codex_line_at(at_ms: u64, rate_limits: &str) -> String {
        let at = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(at_ms) * 1_000_000)
            .unwrap()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        format!(
            "{{\"timestamp\":\"{at}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{rate_limits}}}}}\n"
        )
    }

    /// The row the Codex reader shows now for a rollout of `lines`.
    fn codex_rollout(lines: &[String]) -> AccountUsage {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("synthetic.jsonl");
        fs::write(&path, lines.concat()).unwrap();
        codex_row(
            &home(temp.path(), "codex"),
            &[regular_stamp(&path).unwrap()],
            0,
            &mut BYTE_BUDGET.clone(),
            &mut Diagnostics::default(),
        )
    }

    #[test]
    fn a_report_from_before_a_newer_reports_window_began_gives_way_to_it() {
        let now = now_ms();
        let hour = 3_600_000;
        // 98% nine hours ago, with neither a reset nor a length, so of the
        // five-hour window by its plan, and 12% now in a five-hour window that
        // ends in two hours: it began three hours ago.
        let row = codex_rollout(&[
            codex_line_at(
                now - 9 * hour,
                r#"{"limit_id":"codex_a","limit_name":"Synthetic","plan_type":"plus","primary":{"used_percent":98}}"#,
            ),
            codex_line_at(
                now - 60_000,
                &format!(
                    r#"{{"limit_id":"codex_b","limit_name":"Synthetic","primary":{{"used_percent":12,"window_minutes":300,"resets_at":{}}}}}"#,
                    (now + 2 * hour) / 1000
                ),
            ),
        ]);
        assert_eq!(
            row.shares(now),
            [(Some("Synthetic"), WindowKind::Session, Some(300), 12.0)]
        );
        assert_eq!(
            row.scoped()[0].resets_at_ms,
            Some((now + 2 * hour) / 1000 * 1000)
        );
    }

    #[test]
    fn of_records_of_one_bucket_at_one_time_the_later_one_shows() {
        let now = now_ms();
        let at = now / 1000 * 1000 - 60_000;
        let bucket = |prefix: &str, used: u32, reset: u64| {
            codex_line_at(
                at,
                &format!(
                    r#"{{{prefix}"primary":{{"used_percent":{used},"window_minutes":300,"resets_at":{}}}}}"#,
                    reset / 1000
                ),
            )
        };
        for prefix in ["", r#""limit_id":"codex_a","limit_name":"Synthetic","#] {
            let running = bucket(prefix, 15, now + 3_600_000);
            let ended = bucket(prefix, 80, now - 2000);
            for (lines, used) in [
                ([running.clone(), ended.clone()], 80.0),
                ([ended.clone(), running.clone()], 15.0),
            ] {
                let row = codex_rollout(&lines);
                assert_eq!(row.windows.len(), 1, "{lines:?}");
                assert_eq!(row.windows[0].used_percent, used, "{lines:?}");
            }
        }
    }

    #[test]
    fn an_account_wide_limit_listed_after_the_most_scoped_ones_is_shown_and_limits_the_account() {
        let scoped: Vec<String> = (0..WINDOWS_MAX)
            .map(|n| {
                format!(
                    r#"{{"kind":"weekly_scoped","group":"weekly","percent":{n},"scope":{{"model":{{"display_name":"model {n}"}}}}}}"#
                )
            })
            .collect();
        let row = claude_scoped(&format!(
            r#"{{"limits":[{},{{"kind":"weekly_all","group":"weekly","percent":100,"resets_at":"2030-01-01T00:00:00Z","locked_reason":"weekly_limit","scope":null}}]}}"#,
            scoped.join(",")
        ));
        assert_eq!(row.windows.len(), WINDOWS_MAX);
        assert_eq!(
            row.own(WindowKind::Weekly).map(|w| w.used_percent),
            Some(100.0)
        );
        assert_eq!(row.status.limited.as_deref(), Some("weekly_limit"));
    }

    #[test]
    fn a_passive_window_that_resets_during_a_failed_refresh_gives_way_to_the_one_still_running() {
        let mut codex = CodexHome::new();
        codex.sign_in("synthetic-a");
        let now = now_ms();
        // Two buckets of one name report one limit: 90% resets in two
        // seconds, 22% in five hours.
        let soon = now / 1000 + 2;
        let later = now / 1000 + 5 * 3600;
        fs::write(
            &codex.rollout,
            codex_line(&format!(r#"{{"limit_id":"codex_a","limit_name":"Synthetic","primary":{{"used_percent":90,"window_minutes":300,"resets_at":{soon}}}}}"#))
                + &codex_line(&format!(r#"{{"limit_id":"codex_b","limit_name":"Synthetic","primary":{{"used_percent":22,"window_minutes":300,"resets_at":{later}}}}}"#)),
        )
        .unwrap();
        let passive = [codex.read()];
        let mut live = crate::live_usage::LiveUsageService::new(
            None,
            PerProvider::claude_codex(Vec::new(), vec![codex.home.clone()]),
            &crate::settings::queries_with(PerProvider::claude_codex(
                None,
                Some(codex.temp.path().join("missing-codex")),
            )),
        );
        // The refresh fails four seconds on, after the 90% window reset.
        let at = now + 4000;
        let rows: Vec<AccountUsage> = live
            .poll(
                &mut codex.sign_ins,
                &mut Looks::default(),
                std::time::Instant::now(),
                crate::live_usage::Starts::All,
                crate::live_usage::Admission::Queued,
                &passive,
                &crate::live_usage::Working::new(),
            )
            .iter()
            .map(|r| r.resolve(at))
            .collect();
        // The failure says nothing of a record four seconds old.
        assert!(rows[0].status.live && rows[0].status.error.is_none());
        assert_eq!(
            rows[0].shares(at),
            [(Some("Synthetic"), WindowKind::Session, Some(300), 22.0)]
        );
        let running = rows[0]
            .scoped()
            .into_iter()
            .find(|w| w.current(at))
            .unwrap();
        assert_eq!(running.resets_at_ms, Some(later * 1000));
    }

    #[test]
    fn a_status_line_window_that_resets_before_the_output_gives_way_to_the_one_still_running() {
        use crate::claude_status::StatuslineReading;
        let temp = TempDir::new().unwrap();
        let at = 200_000_000;
        let reading = |reset, used| StatuslineReading {
            session_id: "synthetic".into(),
            written_at_ms: at - 1000,
            context_capacity: None,
            windows: vec![UsageWindow {
                scope: None,
                kind: WindowKind::Session,
                label: None,
                used_percent: used,
                window_minutes: Some(300),
                resets_at_ms: Some(reset),
                limited: None,
                observed_at_ms: at - 1000,
                earlier: None,
            }],
        };
        let mut reading_now = unread(Provider::Claude, &home(temp.path(), ".claude"));
        merge_statusline(
            &mut reading_now,
            &[reading(at + 2000, 90.0), reading(at + 3_600_000, 22.0)],
            at,
            0,
        );
        let row = reading_now.resolve(at + 4000);
        let five_hours = row.own(WindowKind::Session).unwrap();
        assert_eq!(
            (five_hours.used_percent, five_hours.window_minutes),
            (22.0, Some(300))
        );
        assert_eq!(five_hours.resets_at_ms, Some(at + 3_600_000));
        assert!(five_hours.current(at + 4000));
    }

    #[test]
    fn a_limit_entry_without_a_period_joins_its_dated_entry_and_its_model_scoped_repeat() {
        let row = claude_scoped(
            r#"{"limits":[
              {"kind":"weekly_scoped","group":"weekly","percent":20,"resets_at":"2030-01-01T00:00:00Z","locked_reason":"weekly_limit","scope":{"model":{"display_name":"Synthetic"}}},
              {"percent":95,"scope":{"model":{"display_name":"Synthetic"}}}],
            "model_scoped":[{"display_name":"Synthetic","utilization":30}]}"#,
        );
        let scoped: Vec<_> = row
            .scoped()
            .iter()
            .map(|w| {
                (
                    w.kind,
                    w.used_percent,
                    w.resets_at_ms.is_some(),
                    w.limited.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            scoped,
            [(WindowKind::Weekly, 95.0, true, Some("weekly_limit"))]
        );
    }

    /// The windows `ttam --json usage --cached` lists for status line files
    /// written in the order given.
    fn status_line_windows(files: &[serde_json::Value]) -> serde_json::Value {
        let temp = TempDir::new().unwrap();
        let claude = home(temp.path(), ".claude");
        fs::create_dir_all(&claude.path).unwrap();
        let directory = temp.path().join("statusline");
        fs::create_dir_all(&directory).unwrap();
        for (n, file) in files.iter().enumerate() {
            fs::write(directory.join(format!("{n}.json")), file.to_string()).unwrap();
        }
        let at = now_ms();
        let (readings, _) =
            crate::claude_status::read_directory(temp.path(), &claude, &directory, at);
        assert_eq!(readings.len(), files.len());
        let mut reading = unread(Provider::Claude, &claude);
        merge_statusline(&mut reading, &readings, at, 0);
        serde_json::to_value(reading.resolve(at).windows).unwrap()
    }

    #[test]
    fn status_line_files_show_the_same_windows_in_any_order() {
        let at = now_ms();
        let hour = 3_600_000;
        let file = |session: u8, written: u64, five_hour: serde_json::Value| {
            serde_json::json!({
                "session_id": format!("11111111-2222-4333-8444-55555555555{session}"),
                "written_at": written,
                "rate_limits": {"five_hour": five_hour},
            })
        };
        // 90% without a reset, 22% still running, and 90% reset since,
        // written at the same time as the first.
        let undated = file(1, at - 3 * hour, serde_json::json!({"used_percentage": 90}));
        let running = file(
            2,
            at - 60_000,
            serde_json::json!({"used_percentage": 22, "resets_at": (at + 2 * hour) / 1000}),
        );
        let reset = file(
            3,
            at - 3 * hour,
            serde_json::json!({"used_percentage": 90, "resets_at": (at - hour) / 1000}),
        );
        let forward = status_line_windows(&[undated.clone(), running.clone(), reset.clone()]);
        let backward = status_line_windows(&[reset, running, undated]);
        assert_eq!(forward, backward);
    }

    #[test]
    fn an_account_wide_limit_entry_that_is_locked_limits_the_account() {
        let row = claude_scoped(
            r#"{"limits":[{"kind":"weekly_all","group":"weekly","percent":100,"resets_at":"2030-01-01T00:00:00Z","locked_reason":"weekly_limit","scope":null}]}"#,
        );
        assert_eq!(row.status.limited.as_deref(), Some("weekly_limit"));
    }

    #[test]
    fn account_wide_windows_come_before_scoped_ones() {
        let row = claude_scoped(
            r#"{"limits":[
              {"kind":"weekly_scoped","group":"weekly","percent":64,"scope":{"model":{"display_name":"Synthetic"}}},
              {"kind":"weekly_all","group":"weekly","percent":30,"scope":null},
              {"kind":"weekly_scoped","group":"weekly","percent":12,"scope":{"model":{"display_name":"Second"}}}]}"#,
        );
        let scopes: Vec<_> = row.windows.iter().map(|w| w.scope.as_deref()).collect();
        assert_eq!(scopes, [None, Some("Synthetic"), Some("Second")]);
    }

    #[test]
    fn a_newer_status_line_window_that_resets_later_than_an_older_one_can_end_replaces_it() {
        let at = now_ms();
        let hour = 3_600_000;
        let file = |session: u8, written: u64, five_hour: serde_json::Value| {
            serde_json::json!({
                "session_id": format!("11111111-2222-4333-8444-55555555555{session}"),
                "written_at": written,
                "rate_limits": {"five_hour": five_hour},
            })
        };
        let newer = file(
            2,
            at - 60_000,
            serde_json::json!({"used_percentage": 22, "resets_at": (at + 2 * hour) / 1000}),
        );
        let shown: Vec<_> = [
            // Without a reset, five hours after it was written at the latest.
            file(
                1,
                at - 20 * hour,
                serde_json::json!({"used_percentage": 90}),
            ),
            file(1, at - 4 * hour, serde_json::json!({"used_percentage": 90})),
            // The provider ended the window early.
            file(
                1,
                at - 30 * 60_000,
                serde_json::json!({"used_percentage": 60, "resets_at": (at + hour) / 1000}),
            ),
        ]
        .into_iter()
        .map(|older| status_line_windows(&[older, newer.clone()])[0]["used_percent"].clone())
        .collect();
        assert_eq!(shown, [22.0, 22.0, 22.0]);
    }

    /// The row of a Claude home whose account cache, fetched ten minutes
    /// before `at`, holds `utilization`, once a status line record a minute
    /// old reports the weekly window at 3 % with the reset `week_reset`.
    fn after_a_status_line_week(utilization: &str, week_reset: u64, at: u64) -> AccountUsage {
        let week = UsageWindow {
            resets_at_ms: Some(week_reset),
            ..status_line_window(WindowKind::Weekly, 3.0)
        };
        with_status_lines(utilization, at - 10 * 60_000, &[(at - 60_000, week)], at)
    }

    /// An account-wide status line window of `kind` at `used` %, without a
    /// reset.
    fn status_line_window(kind: WindowKind, used: f64) -> UsageWindow {
        UsageWindow {
            scope: None,
            kind,
            label: None,
            used_percent: used,
            window_minutes: Some(if kind == WindowKind::Weekly {
                10_080
            } else {
                300
            }),
            resets_at_ms: None,
            limited: None,
            observed_at_ms: 0,
            earlier: None,
        }
    }

    /// The row at `at` of a Claude home whose account cache, fetched at
    /// `fetched`, holds `utilization`, with one status line file per
    /// `(written, window)`, read in this order.
    fn with_status_lines(
        utilization: &str,
        fetched: u64,
        files: &[(u64, UsageWindow)],
        at: u64,
    ) -> AccountUsage {
        use crate::claude_status::StatuslineReading;
        let temp = TempDir::new().unwrap();
        let home = home(temp.path(), "custom");
        fs::create_dir_all(&home.path).unwrap();
        fs::write(
            home.path.join(".claude.json"),
            format!(
                r#"{{"oauthAccount":{{"accountUuid":"same"}},"cachedUsageUtilization":{{"accountUuid":"same","fetchedAtMs":{fetched},"utilization":{utilization}}}}}"#
            ),
        )
        .unwrap();
        let (mut reading, _) = read_claude(
            &home.path.join(".claude.json"),
            &home,
            0,
            at,
            &mut BYTE_BUDGET.clone(),
            &mut Diagnostics::default(),
        );
        let files: Vec<_> = files
            .iter()
            .map(|(written, window)| StatuslineReading {
                session_id: "synthetic".into(),
                written_at_ms: *written,
                context_capacity: None,
                windows: vec![UsageWindow {
                    observed_at_ms: *written,
                    ..window.clone()
                }],
            })
            .collect();
        merge_statusline(&mut reading, &files, at, 0);
        reading.resolve(at)
    }

    /// A saved answer newer than a status line file keeps the file's report
    /// of a window the answer does not report.
    #[test]
    fn a_saved_answer_newer_than_a_status_line_keeps_the_window_only_the_status_line_reports() {
        let at = now_ms();
        let reset = (at + 30 * 3_600_000) / 1000;
        let row = with_status_lines(
            &format!(r#"{{"seven_day":{{"utilization":40,"resets_at":{reset}}}}}"#),
            at - 10 * 60_000,
            &[(
                at - 20 * 60_000,
                status_line_window(WindowKind::Session, 25.0),
            )],
            at,
        );
        let shown = |kind| row.own(kind).map(|w| w.used_percent);
        assert_eq!(
            (shown(WindowKind::Session), shown(WindowKind::Weekly)),
            (Some(25.0), Some(40.0))
        );
    }

    /// A five-hour limit the saved answer marks reached, then a status line
    /// file at 90 % and a newer one at 100 %: the newest keeps the mark, in
    /// whichever order the files are read.
    #[test]
    fn the_newest_status_line_decides_whatever_order_the_files_are_read_in() {
        let at = now_ms();
        let reset = (at + 3_600_000) / 1000;
        let saved = format!(
            r#"{{"five_hour":{{"utilization":100,"resets_at":{reset},"locked_reason":"synthetic_lock"}}}}"#
        );
        let older = (
            at - 5 * 60_000,
            status_line_window(WindowKind::Session, 90.0),
        );
        let newest = (at - 60_000, status_line_window(WindowKind::Session, 100.0));
        let marked = |files: &[(u64, UsageWindow)]| {
            let row = with_status_lines(&saved, at - 10 * 60_000, files, at);
            let session = row.own(WindowKind::Session).unwrap();
            (
                session.used_percent,
                session.resets_at_ms,
                row.status.limited.clone(),
            )
        };
        let expected = (
            100.0,
            Some(reset * 1000),
            Some("synthetic_lock".to_string()),
        );
        assert_eq!(marked(&[older.clone(), newest.clone()]), expected);
        assert_eq!(marked(&[newest, older]), expected);
    }

    /// A status line record newer than the account cache replaces the
    /// cache's report of the week, also a reached limit the cache marked on
    /// it, in either of the ways Claude marks it.
    #[test]
    fn a_newer_status_line_week_replaces_a_reached_limit_the_cache_marked() {
        let at = now_ms();
        let reset = (at + 30 * 3_600_000) / 1000;
        for utilization in [
            format!(
                r#"{{"seven_day":{{"utilization":100,"resets_at":{reset}}},"locked_reason":"weekly_limit"}}"#
            ),
            format!(
                r#"{{"seven_day":{{"utilization":100,"resets_at":{reset},"locked_reason":"weekly_limit"}}}}"#
            ),
        ] {
            let row = after_a_status_line_week(&utilization, reset * 1000, at);
            let week = row.own(WindowKind::Weekly).unwrap();
            assert_eq!((week.used_percent, week.limited.as_deref()), (3.0, None));
            assert_eq!(row.status.limited, None, "{utilization}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn fifo_and_symlink_cache_paths_are_skipped_without_opening() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let temp = TempDir::new().unwrap();
        let fifo = temp.path().join(".claude.json");
        let path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: path is a valid NUL-terminated synthetic fixture path.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let homes = [home(temp.path(), ".claude")];
        let (rows, _) = AccountUsageCollector::new().rows(
            &mut sign_ins(temp.path()),
            &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
        );
        assert!(rows[0].own(WindowKind::Session).is_none());
        fs::remove_file(&fifo).unwrap();
        fs::write(temp.path().join("synthetic-target"), b"{}").unwrap();
        std::os::unix::fs::symlink(temp.path().join("synthetic-target"), fifo).unwrap();
        let (rows, _) = AccountUsageCollector::new().rows(
            &mut sign_ins(temp.path()),
            &PerProvider::claude_codex(homes.to_vec(), [].to_vec()),
        );
        assert!(rows[0].own(WindowKind::Session).is_none());
    }
}
