//! Which account is signed in to each home. One [`SignIns`] answers it for
//! the passive readers and the live queries alike, so they cannot disagree
//! about a home. Of a saved sign-in only the account ID (for Claude with its
//! organization ID, which picks its plan and limits), Antigravity's
//! account email, the subject of Cursor's token or Grok's user, team and
//! principal IDs are read, and only their hash is kept.

use crate::antigravity_sign_in::{self as antigravity, KeyMark, Keyring};
use crate::claude_settings::{self, Told};
use crate::claude_sign_in as claude;
use crate::cursor_sign_in as cursor;
use crate::files::{Stamp, native_stamp, open_regular, same_path};
use crate::grok_sign_in as grok;
use crate::homes::{Looks, Presence};
use crate::keychain::{Item, Keychain};
use crate::model::{AccountUsage, Home, PerProvider, Provider, now_ms};
use crate::wire::home_key;
use serde::Deserialize;
use std::collections::HashMap;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

const CODEX_AUTH_MAX: usize = 64 * 1024;

/// A stretch of time in which checks saw a home's saved sign-in say the same
/// [`Account`]. Every change a check sees starts the next one, so A, B, A are
/// three, and so is A, unnamed, A.
/// Unique within one [`SignIns`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Generation {
    number: u64,
    named: bool,
}

impl Generation {
    /// Whether all that was read for it is of one account. A sign-in that
    /// names none can change to another account unseen.
    pub(crate) fn is_one_account(self) -> bool {
        self.named
    }

    #[cfg(test)]
    pub(crate) fn synthetic(number: u64) -> Self {
        Self {
            number,
            named: true,
        }
    }
}

/// An account a saved sign-in names: a hash of its ID (for Claude within the
/// organization it signed in for), of Antigravity's account email, of the
/// subject of Cursor's token or of Grok's user ID with the team and
/// principal it signed in for. The ID itself is never kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AccountId(u64);

/// What a read of a home's saved sign-in says of its account. For Claude
/// and Codex, whose own executable is asked, every state but `Named` leaves
/// which account is signed in, if any, to the provider's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Account {
    Named(AccountId),
    /// A sign-in is saved and names no account, such as an API key.
    Unnamed,
    /// Nothing is saved where the sign-in is kept.
    Absent,
    /// Something may be saved that is not read: a file larger than its read
    /// bound or that is not a regular file (a link is never followed), or a
    /// keyring this platform does not read. Waiting does not change that.
    NotRead,
}

impl Account {
    /// The account of a sign-in that was read and has the account ID `id`.
    pub(crate) fn of(id: Option<&str>) -> Self {
        Self::within(id, ())
    }

    /// The account of the ID `id` within `scope`, where one ID signs in to
    /// several accounts.
    pub(crate) fn within(id: Option<&str>, scope: impl std::hash::Hash) -> Self {
        use std::hash::{Hash, Hasher};
        match id.filter(|id| !id.is_empty()) {
            Some(id) => {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                id.hash(&mut hasher);
                scope.hash(&mut hasher);
                Self::Named(AccountId(hasher.finish()))
            }
            None => Self::Unnamed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignIn {
    Known {
        account: Account,
        generation: Generation,
        /// A record that does not name its account and was written before
        /// this may be from the generation before. 0 in the first generation
        /// seen, which nothing earlier can be told apart from.
        since_ms: u64,
    },
    /// The Claude home's own settings set this, a known setting or the start
    /// of its name, under which its sessions may sign in with something
    /// else, whatever is saved: no account is the home's, and nothing is
    /// read or asked for one.
    Overridden(&'static str),
    /// Nothing new may be attributed to an account until a check reads the
    /// sign-in again.
    Unknown(Unknown),
}

/// Why a check cannot say which account is signed in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unknown {
    /// The sign-in file could not be read this time, for example while it is
    /// locked or being written.
    Unreadable,
    /// Which file holds a Claude home's account cannot be told
    /// ([`claude::account_file`]). Claude Code may use another sign-in all
    /// the while, so the account found after it starts a generation.
    AccountFile,
    /// The Claude home's own settings, which may hand its sessions another
    /// sign-in, could not be read.
    Settings,
}

impl Unknown {
    /// Why, as a row says it.
    pub(crate) fn why(self) -> &'static str {
        match self {
            Self::Unreadable => {
                "The home's saved sign-in could not be read, so which account is signed in is unknown."
            }
            Self::AccountFile => {
                "TTAM cannot tell which account file Claude Code uses in this home, which holds or held a legacy .config.json, so which account is signed in is unknown."
            }
            Self::Settings => {
                "The home's settings.json could not be read, and it may have Claude Code sign in with something else, so which account is used here is unknown."
            }
        }
    }
}

/// How the Claude Code started for a home is pointed at it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeConfigDir {
    /// `CLAUDE_CONFIG_DIR` unset: the default home, whose account file is
    /// beside it.
    Unset,
    /// `CLAUDE_CONFIG_DIR` set to this home, whose account file is inside it.
    Set(PathBuf),
}

/// The one owner of which account is signed in to each home. Everything that
/// attributes usage to an account asks [`Self::check`].
pub struct SignIns {
    user_home: Option<PathBuf>,
    claude_config_dir: Option<PathBuf>,
    /// Whether this process's environment may give Claude Code another
    /// sign-in than the saved one.
    claude_environment: claude::Environment,
    /// Where the Cursor CLI keeps its sign-in, as this process's
    /// environment says.
    cursor_environment: cursor::Environment,
    /// The macOS keychain, when TTAM reads it.
    keychain: Option<Keychain>,
    /// The user name, which names a Claude home's keychain item.
    user: Option<String>,
    /// What of this process's environment picks the Grok CLI's login, read
    /// once a Grok home is first checked: only a Grok usage query asks, and
    /// the environment may hold a Grok credential.
    grok_environment: std::sync::OnceLock<grok::Environment>,
    /// Whether that is this process's inherited environment, not none.
    inherited_grok: bool,
    /// By [`crate::wire::home_key`], as the home's ID is, so a home is one
    /// home under every spelling of its path.
    homes: HashMap<(Provider, Vec<u8>), Watch>,
    /// Where each Antigravity home's sign-in is saved, decided when the home
    /// is first checked and kept as long as it is listed, so that a link
    /// retargeted later moves neither the checks nor the queries.
    places: HashMap<Vec<u8>, antigravity::Place>,
    generations: u64,
}

/// What tells that a saved sign-in may have changed.
#[derive(Clone, PartialEq, Eq)]
enum Mark {
    File(Stamp),
    /// Antigravity's keyring entry, which has no file to stamp.
    Keyring(KeyMark),
    /// The files the Cursor CLI may keep its sign-in in.
    Cursor(cursor::Mark),
    /// A Grok home's `auth.json` and the configuration that picks its login.
    Grok(grok::Mark),
}

impl Mark {
    fn length(&self) -> u64 {
        match self {
            Self::File(stamp) => stamp.length,
            Self::Keyring(mark) => mark.length,
            Self::Cursor(mark) => mark.length(),
            Self::Grok(mark) => mark.length(),
        }
    }
}

/// Where a home's sign-in is saved.
enum Saved {
    File(PathBuf, Format),
    /// Antigravity's default home: its token file, and without one the
    /// system keyring, or the macOS keychain when TTAM reads that.
    FileOrKeyring(PathBuf, Option<Keychain>),
    /// The Cursor CLI's sign-in of the user.
    Cursor(cursor::Place),
    Grok(grok::Place),
    /// Where the sign-in is kept is not known, or not read.
    NotRead,
    /// Where the sign-in is kept cannot be told now.
    Untold,
}

/// What a sign-in file holds.
#[derive(Clone, Copy)]
enum Format {
    Claude,
    Codex,
    Antigravity,
}

#[derive(Default)]
struct Watch {
    /// The saved sign-in as of the latest successful read. A failed read
    /// clears it, so the next check reads it again.
    stamp: Option<Mark>,
    known: Option<Known>,
    /// The file a check read `known` from, when it is kept in one.
    file: Option<PathBuf>,
    /// Since `known` was confirmed, a check could not tell where the
    /// sign-in is kept, or found it kept in another file: the provider may
    /// have used another sign-in meanwhile, so the next account read starts
    /// a generation at the time it is read, and until then the sign-in
    /// stays untold.
    lost: bool,
    /// The home's folder was gone, or its settings had its sessions sign in
    /// with something else, and its watch was dropped since a check last
    /// read it: another sign-in may have been made or used there meanwhile,
    /// and a record that names no account, such as a Codex rollout, may be
    /// from before, so the next account read starts a generation at the time
    /// it is read.
    interrupted: bool,
    /// A check of this pass told the account.
    told: bool,
    /// Checks failed, and none has read a sign-in yet.
    untold: bool,
    /// The Claude home's own settings.
    settings: claude_settings::Settings,
}

#[derive(Clone, Copy)]
struct Known {
    account: Account,
    generation: Generation,
    since_ms: u64,
    /// From when on what the home writes is counted on the account: `since_ms`,
    /// or when it was read for the first sign-in after checks that failed.
    writes_ms: u64,
}

impl SignIns {
    /// For this process's own user home and environment, which reads the
    /// macOS login keychain when `keychain` is on.
    pub fn from_env(keychain: bool) -> Self {
        let user_home = crate::settings::user_home().ok();
        let mut sign_ins = Self::with(
            user_home.clone(),
            Provider::Claude
                .spec()
                .home_variable
                .and_then(std::env::var_os)
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from),
            claude::Environment::inherited(),
            cursor::Environment::inherited(),
            true,
        );
        sign_ins.keychain = Keychain::login(keychain, user_home.as_deref());
        sign_ins.user = std::env::var("USER").ok();
        sign_ins
    }

    /// These sign-ins as on macOS, where Claude Code and the Cursor CLI keep
    /// them in the keychain, read from `keychain` by the user `user`.
    #[cfg(all(test, unix))]
    pub(crate) fn with_keychain(mut self, keychain: Keychain, user: &str) -> Self {
        self.claude_environment.keychain = true;
        self.cursor_environment.keychain = true;
        Self {
            keychain: Some(keychain),
            user: Some(user.into()),
            ..self
        }
    }

    /// `user_home` holds the default Claude home and its account file.
    /// `claude_config_dir` is `CLAUDE_CONFIG_DIR` as the test sets it. No
    /// variable and no keychain moves a sign-in, on every system.
    #[cfg(test)]
    pub(crate) fn new(user_home: Option<PathBuf>, claude_config_dir: Option<PathBuf>) -> Self {
        Self::with(
            user_home,
            claude_config_dir,
            claude::Environment::default(),
            cursor::Environment::default(),
            false,
        )
    }

    fn with(
        user_home: Option<PathBuf>,
        claude_config_dir: Option<PathBuf>,
        claude_environment: claude::Environment,
        cursor_environment: cursor::Environment,
        inherited_grok: bool,
    ) -> Self {
        Self {
            user_home,
            claude_config_dir,
            claude_environment,
            cursor_environment,
            keychain: None,
            user: None,
            grok_environment: std::sync::OnceLock::new(),
            inherited_grok,
            homes: HashMap::new(),
            places: HashMap::new(),
            generations: 0,
        }
    }

    pub(crate) fn user_home(&self) -> Option<&Path> {
        self.user_home.as_deref()
    }

    /// Which account is signed in to `home` now. The file is read again
    /// whenever it changed, or the read before failed. An unchanged one must
    /// still open: the provider's own executable cannot read a locked file
    /// either, and answers that no account is signed in.
    pub fn check(&mut self, provider: Provider, home: &Home) -> SignIn {
        let subject = crate::watch::Subject::SignIn(provider, &home.label);
        let found = crate::watch::reading(subject, || self.read(provider, home));
        let watch = self.homes.entry((provider, home_key(&home.path)));
        let watch = watch.or_default();
        watch.told = matches!(found, SignIn::Known { .. });
        watch.untold |= !watch.told && watch.known.is_none();
        found
    }

    fn read(&mut self, provider: Provider, home: &Home) -> SignIn {
        if provider == Provider::Claude {
            let key = (provider, home_key(&home.path));
            let watch = self.homes.entry(key).or_default();
            match watch.settings.look(&home.path) {
                Told::Nothing => {}
                Told::Sets(name) => {
                    *watch = Watch {
                        interrupted: true,
                        settings: std::mem::take(&mut watch.settings),
                        ..Watch::default()
                    };
                    return SignIn::Overridden(name);
                }
                Told::Unreadable => return SignIn::Unknown(Unknown::Settings),
            }
        }
        let saved = self.saved(provider, home);
        let at_ms = now_ms();
        let Self {
            homes, generations, ..
        } = self;
        let watch = homes.entry((provider, home_key(&home.path))).or_default();
        let mut file = None;
        let (stamp, found) = match saved {
            Saved::FileOrKeyring(path, keychain)
                if std::fs::symlink_metadata(&path)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                let known = match (watch.known, &watch.stamp) {
                    (Some(_), Some(Mark::Keyring(mark))) => Some(*mark),
                    _ => None,
                };
                let keyring = match keychain {
                    Some(keychain) => antigravity::keychain_account(&keychain),
                    None => antigravity::keyring_account(&path, known),
                };
                match keyring {
                    Keyring::Absent => (None, Some(Account::Absent)),
                    Keyring::NotReadHere => (None, Some(Account::NotRead)),
                    Keyring::Unreadable => (None, None),
                    Keyring::Same(mark) => (
                        Some(Mark::Keyring(mark)),
                        watch.known.map(|known| known.account),
                    ),
                    Keyring::Changed(mark, account) => (Some(Mark::Keyring(mark)), Some(account)),
                    Keyring::Read(account) => (None, Some(account)),
                }
            }
            Saved::File(path, format) => {
                watch.lost |= watch
                    .file
                    .as_ref()
                    .is_some_and(|file| !crate::files::same_path(file, &path));
                let check = file_check(watch, &path, format);
                file = Some(path);
                check
            }
            Saved::FileOrKeyring(path, _) => file_check(watch, &path, Format::Antigravity),
            Saved::NotRead => (None, Some(Account::NotRead)),
            Saved::Untold => {
                watch.stamp = None;
                watch.lost = true;
                return SignIn::Unknown(Unknown::AccountFile);
            }
            Saved::Cursor(place) => {
                let stamp = Some(Mark::Cursor(place.mark()));
                let found = match watch.known {
                    // An unchanged sign-in must still open, as a file does.
                    Some(known) if stamp == watch.stamp && place.keychain().is_none() => {
                        place.opens().then_some(known.account)
                    }
                    _ => cursor::account(&place),
                };
                (stamp, found)
            }
            Saved::Grok(place) => {
                let stamp = Some(Mark::Grok(place.mark()));
                let found = match watch.known {
                    Some(known) if stamp == watch.stamp => place.opens().then_some(known.account),
                    _ => grok::account(&place),
                };
                (stamp, found)
            }
        };
        let Some(account) = found else {
            watch.stamp = None;
            // The file a later read is compared with, also when this is the
            // first check of the home.
            watch.file = file.or(watch.file.take());
            return SignIn::Unknown(match watch.lost {
                true => Unknown::AccountFile,
                false => Unknown::Unreadable,
            });
        };
        let known = match watch.known {
            Some(known) if known.account == account && !watch.lost => known,
            previous => {
                *generations += 1;
                let another = previous.is_some() || watch.lost || watch.interrupted;
                let since = |read: bool| if read { at_ms } else { 0 };
                Known {
                    account,
                    generation: Generation {
                        number: *generations,
                        named: matches!(account, Account::Named(_)),
                    },
                    // A switch is dated when a check finds it: a record that
                    // names no account and was written before may be the
                    // previous account's.
                    since_ms: since(another),
                    writes_ms: since(another || watch.untold),
                }
            }
        };
        *watch = Watch {
            stamp,
            known: Some(known),
            file,
            lost: false,
            interrupted: false,
            told: false,
            untold: false,
            settings: std::mem::take(&mut watch.settings),
        };
        SignIn::Known {
            account,
            generation: known.generation,
            since_ms: known.since_ms,
        }
    }

    /// A new pass knows of no sign-in until a check tells it.
    pub(crate) fn begin_pass(&mut self) {
        for watch in self.homes.values_mut() {
            watch.told = false;
        }
    }

    /// Since when `home` is signed in to its account, if a check of this pass
    /// told which one that is: since a check found it in the place of another
    /// sign-in or after checks that could not tell any, and 0 where neither
    /// was.
    pub(crate) fn signed_in_since(&self, provider: Provider, home: &Home) -> Option<u64> {
        let watch = self.homes.get(&(provider, home_key(&home.path)))?;
        let known = watch.known.filter(|_| watch.told)?;
        matches!(known.account, Account::Named(_)).then_some(known.writes_ms)
    }

    /// Name in each of `rows` the first of `homes` of its provider that is
    /// signed in to the same account, where another home is. A home whose
    /// sign-in could not be read since keeps the account read before, and
    /// one whose directory is gone has none.
    pub fn same_accounts(
        &self,
        homes: &PerProvider<Vec<Home>>,
        looks: &mut Looks,
        rows: &mut [AccountUsage],
    ) {
        let mut account = |provider: Provider, home: &Home| {
            let watch = self.homes.get(&(provider, home_key(&home.path)))?;
            match watch.known? {
                Known {
                    account: Account::Named(id),
                    ..
                } if !watch.lost && looks.presence(&home.path) != Presence::Gone => Some(id),
                _ => None,
            }
        };
        for row in rows {
            let homes = &homes[row.provider];
            let own = homes
                .iter()
                .find(|home| home.id(row.provider) == row.home_id)
                .and_then(|home| account(row.provider, home));
            let mut same = homes
                .iter()
                .filter(|home| own.is_some() && account(row.provider, home) == own);
            row.same_account = match (same.next(), same.next()) {
                (Some(first), Some(_)) => Some(first.id(row.provider)),
                _ => None,
            };
        }
    }

    /// Forget what checks read of `home`'s saved sign-in, so that the next
    /// check reads it again, also when it looks unchanged: a keyring entry
    /// can be replaced with its size and write time kept, and a file
    /// rewritten in place within one step of the platform's clock.
    pub(crate) fn forget(&mut self, provider: Provider, home: &Home) {
        if let Some(watch) = self.homes.get_mut(&(provider, home_key(&home.path))) {
            watch.stamp = None;
        }
    }

    /// Forget the provider's home at `home`, which is no longer listed. A
    /// home made again there is checked as a new one, whose sign-in begins
    /// when it is first read: what the folder held before may be another
    /// account's.
    pub(crate) fn remove(&mut self, provider: Provider, home: &Path) {
        self.homes.insert(
            (provider, home_key(home)),
            Watch {
                interrupted: true,
                ..Watch::default()
            },
        );
        if provider == Provider::Antigravity {
            self.places.remove(&home_key(home));
        }
    }

    /// The file that says which account is signed in to the Claude home
    /// `home`, and that Claude Code reads when the live query points it at
    /// the home. `None` when which file that is cannot be told.
    pub(crate) fn claude_account_file(&self, home: &Home) -> Option<PathBuf> {
        claude::account_file(&home.path, self.claude_main_account_file(home))
    }

    /// The account file of the Claude home `home` without a legacy one.
    fn claude_main_account_file(&self, home: &Home) -> PathBuf {
        match (self.claude_config_dir(home), &self.user_home) {
            (ClaudeConfigDir::Unset, Some(user)) => user.join(".claude.json"),
            _ => home.path.join(".claude.json"),
        }
    }

    /// Where Claude Code keeps the sign-in of the Claude home `home`, which
    /// only a query of its usage resets reads. That reads nothing in a home
    /// with a legacy account file ([`claude::Place::look`]), so the account
    /// file it reads is the main one.
    pub(crate) fn claude_place(&self, home: &Home) -> claude::Place {
        let keychain = self.keychain.as_ref().map(|keychain| {
            let dir = match self.claude_config_dir(home) {
                ClaudeConfigDir::Unset => None,
                ClaudeConfigDir::Set(dir) => Some(dir),
            };
            (
                keychain.clone(),
                Item::claude(dir.as_deref(), self.user.as_deref()),
            )
        });
        claude::Place::of(
            &home.path,
            self.claude_main_account_file(home),
            &self.claude_environment,
        )
        .with_keychain(keychain)
    }

    fn saved(&mut self, provider: Provider, home: &Home) -> Saved {
        match provider {
            Provider::Codex => Saved::File(home.path.join("auth.json"), Format::Codex),
            Provider::Claude => self
                .claude_account_file(home)
                .map_or(Saved::Untold, |path| Saved::File(path, Format::Claude)),
            // Where its usage query reads the token.
            Provider::Antigravity => match self.antigravity_place(home) {
                antigravity::Place::DefaultHome(path, keychain) => {
                    Saved::FileOrKeyring(path, keychain)
                }
                antigravity::Place::File(path) => Saved::File(path, Format::Antigravity),
            },
            Provider::Cursor => self.cursor_place().map_or(Saved::NotRead, Saved::Cursor),
            Provider::Grok => self.grok_place(home).map_or(Saved::NotRead, Saved::Grok),
        }
    }

    /// Where the Grok CLI keeps the sign-in of `home`, for its checks and
    /// its queries alike. `None` when it signs in with something else.
    pub(crate) fn grok_place(&self, home: &Home) -> Option<grok::Place> {
        let environment = self.grok_environment.get_or_init(|| {
            if self.inherited_grok {
                grok::Environment::inherited()
            } else {
                grok::Environment::default()
            }
        });
        grok::Place::of(&home.path, environment)
    }

    /// Where the Cursor CLI keeps the user's sign-in, for the Cursor home's
    /// checks and its queries alike. `None` when that is not known.
    pub(crate) fn cursor_place(&self) -> Option<cursor::Place> {
        let user_home = self.user_home.as_deref()?;
        cursor::Place::of(user_home, &self.cursor_environment)
            .map(|place| place.with_keychain(self.keychain.clone()))
    }

    /// Where the sign-in of the Antigravity home `home` is saved, for its
    /// checks and its queries alike.
    pub(crate) fn antigravity_place(&mut self, home: &Home) -> antigravity::Place {
        let user_home = self.user_home.as_deref();
        let keychain = &self.keychain;
        self.places
            .entry(home_key(&home.path))
            .or_insert_with(|| {
                antigravity::Place::of(&home.path, user_home).with_keychain(keychain.clone())
            })
            .clone()
    }

    /// As Claude Code reads its environment: an inherited `CLAUDE_CONFIG_DIR`
    /// that names `home` selects it, also the default home, and keeps its
    /// spelling. Otherwise the default home goes without the variable, since
    /// naming it would move its account file, and any other home is named.
    pub(crate) fn claude_config_dir(&self, home: &Home) -> ClaudeConfigDir {
        if let Some(dir) = &self.claude_config_dir
            && names(dir, &home.path)
        {
            // The query runs in another directory.
            return ClaudeConfigDir::Set(if dir.is_absolute() {
                dir.clone()
            } else {
                home.path.clone()
            });
        }
        if self.default_claude_home(home) {
            ClaudeConfigDir::Unset
        } else {
            ClaudeConfigDir::Set(home.path.clone())
        }
    }

    /// The read bound of `home`'s sign-in file, when the latest check found
    /// the file larger than it.
    pub(crate) fn over_bound(&self, provider: Provider, home: &Home) -> Option<usize> {
        let limit = read_bound(provider);
        let watch = self.homes.get(&(provider, home_key(&home.path)))?;
        watch
            .stamp
            .as_ref()
            .is_some_and(|stamp| stamp.length() > limit as u64)
            .then_some(limit)
    }

    /// Whether `home` is the Claude home used when `CLAUDE_CONFIG_DIR` is unset.
    pub(crate) fn default_claude_home(&self, home: &Home) -> bool {
        self.user_home.as_deref().is_some_and(|user| {
            names(
                &crate::homes::default_home(Provider::Claude, user),
                &home.path,
            )
        })
    }
}

fn names(dir: &Path, home: &Path) -> bool {
    same_path(dir, home) || std::fs::canonicalize(dir).is_ok_and(|path| path == home)
}

fn read_bound(provider: Provider) -> usize {
    match provider {
        Provider::Codex => Format::Codex.bound(),
        Provider::Claude => Format::Claude.bound(),
        Provider::Antigravity => Format::Antigravity.bound(),
        Provider::Cursor => cursor::SAVED_MAX,
        Provider::Grok => grok::SAVED_MAX,
    }
}

impl Format {
    fn bound(self) -> usize {
        match self {
            Self::Codex => CODEX_AUTH_MAX,
            Self::Claude => claude::CLAUDE_MAX,
            Self::Antigravity => antigravity::SAVED_MAX,
        }
    }
}

/// A check of the sign-in file at `path`: its stamp, and the account it
/// names, read again only when the stamp changed.
fn file_check(watch: &Watch, path: &Path, format: Format) -> (Option<Mark>, Option<Account>) {
    let stamp = native_stamp(path).map(Mark::File);
    let found = match watch.known {
        Some(known) if stamp.is_some() && stamp == watch.stamp => {
            open_regular(path).ok().flatten().map(|_| known.account)
        }
        _ => read_account(format, path, stamp.as_ref()),
    };
    (stamp, found)
}

/// The account of a sign-in file that has no stamp: `Absent` or `NotRead`.
/// `None` when it cannot be told.
pub(crate) fn without_regular_file(path: &Path) -> Option<Account> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => (!metadata.file_type().is_file()).then_some(Account::NotRead),
        Err(error) => (error.kind() == std::io::ErrorKind::NotFound).then_some(Account::Absent),
    }
}

/// `None` when the file cannot be read.
fn read_account(format: Format, path: &Path, stamp: Option<&Mark>) -> Option<Account> {
    let Some(stamp) = stamp else {
        return without_regular_file(path);
    };
    if stamp.length() > format.bound() as u64 {
        return Some(Account::NotRead);
    }
    let reader = || {
        Some(BufReader::new(
            open_regular(path).ok()??.take(stamp.length()),
        ))
    };
    let id = match format {
        Format::Codex => {
            let auth: CodexAuth = serde_json::from_reader(reader()?).ok()?;
            auth.tokens.and_then(|tokens| tokens.account_id)
        }
        Format::Claude => {
            let root: ClaudeRoot = serde_json::from_reader(reader()?).ok()?;
            let saved = root.oauth_account.unwrap_or_default();
            return Some(claude::identity(
                saved.account_uuid.as_deref(),
                saved.organization_uuid.as_deref(),
            ));
        }
        // The token file is read into a buffer that is zeroed after.
        Format::Antigravity => return antigravity::file_account(path),
    };
    Some(Account::of(id.as_deref()))
}

// Only the account ID, and Claude's organization ID, are read. Tokens and
// everything else are skipped unparsed.
#[derive(Deserialize)]
struct CodexAuth {
    tokens: Option<CodexAuthTokens>,
}
#[derive(Deserialize)]
struct CodexAuthTokens {
    account_id: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeRoot {
    oauth_account: Option<ClaudeAccount>,
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeAccount {
    account_uuid: Option<String>,
    /// A home that names none, or one that cannot be read, is known by its
    /// account alone.
    #[serde(default, deserialize_with = "crate::token_usage::lenient")]
    organization_uuid: Option<String>,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn codex_home(dir: &Path) -> Home {
        Home {
            label: "codex".into(),
            path: dir.into(),
            origin: crate::model::Origin::Named,
        }
    }

    #[test]
    fn an_antigravity_home_is_known_by_the_email_its_saved_sign_in_names() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home {
            label: "work".into(),
            path: dir.path().into(),
            origin: crate::model::Origin::Named,
        };
        let file = dir.path().join(antigravity::TOKEN_FILE);
        let save = |token: &str, email: &str| {
            std::fs::write(
                &file,
                format!(
                    r#"{{"token":{{"access_token":"{token}","expiry":"2999-01-01T00:00:00Z"}},"auth_method":"consumer","id_token_email":"{email}"}}"#
                ),
            )
            .unwrap();
        };
        let mut sign_ins = SignIns::new(None, None);
        let mut check = || match sign_ins.check(Provider::Antigravity, &home) {
            SignIn::Known {
                account,
                generation,
                ..
            } => Some((account, generation)),
            SignIn::Unknown(_) | SignIn::Overridden(_) => None,
        };
        let (account, unsigned) = check().unwrap();
        assert_eq!(account, Account::Absent);
        save("ya29.synthetic-one", "one@example.invalid");
        let (account, first) = check().unwrap();
        assert_eq!(account, Account::of(Some("one@example.invalid")));
        assert_ne!(first, unsigned);
        // A renewed token for the same account is the same generation.
        save("ya29.synthetic-one-renewed", "one@example.invalid");
        assert_eq!(check().unwrap().1, first);
        save("ya29.synthetic-two", "two@example.invalid");
        let (account, second) = check().unwrap();
        assert_eq!(account, Account::of(Some("two@example.invalid")));
        assert_ne!(second, first);
        // A sign-in that names no account is another one.
        std::fs::write(
            &file,
            r#"{"token":{"access_token":"ya29.synthetic-three","expiry":"2999-01-01T00:00:00Z"},"auth_method":"consumer"}"#,
        )
        .unwrap();
        let (account, unnamed) = check().unwrap();
        assert_eq!(account, Account::Unnamed);
        assert_ne!(unnamed, second);
        // Half written: which account is signed in cannot be told now.
        std::fs::write(&file, r#"{"token":{"access_tok"#).unwrap();
        assert_eq!(check(), None);
    }

    /// A home whose folder went and came back may hold another sign-in, and
    /// a record that names no account, such as a Codex rollout, may be from
    /// before: its sign-in begins when it is read again, also for the same
    /// account, where a home seen for the first time begins at 0.
    #[test]
    fn a_home_under_another_spelling_of_its_path_keeps_its_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("auth.json"),
            r#"{"tokens":{"account_id":"synthetic-account"}}"#,
        )
        .unwrap();
        let listed = codex_home(dir.path());
        let spelled = dir.path().to_string_lossy().into_owned();
        // A spelling the home's key takes for the same path here.
        let other = if cfg!(windows) {
            spelled.to_uppercase()
        } else {
            format!("{spelled}/")
        };
        let again = codex_home(Path::new(&other));
        assert_eq!(listed.id(Provider::Codex), again.id(Provider::Codex));
        let mut sign_ins = SignIns::new(None, None);
        let first = sign_ins.check(Provider::Codex, &listed);
        assert!(
            matches!(first, SignIn::Known { since_ms: 0, .. }),
            "{first:?}"
        );
        assert_eq!(sign_ins.check(Provider::Codex, &again), first);
    }

    /// While a home's sign-in cannot be read, it is still known by the
    /// account read before, and one whose account was never read is not.
    #[test]
    fn a_home_whose_sign_in_cannot_be_read_keeps_its_account_beside_another_home() {
        let dir = tempfile::tempdir().unwrap();
        let homes: Vec<Home> = ["first", "second", "third"]
            .iter()
            .map(|label| {
                let path = dir.path().join(label);
                std::fs::create_dir_all(&path).unwrap();
                std::fs::write(
                    path.join("auth.json"),
                    r#"{"tokens":{"account_id":"synthetic-account"}}"#,
                )
                .unwrap();
                Home {
                    label: (*label).into(),
                    path,
                    origin: crate::model::Origin::Named,
                }
            })
            .collect();
        let mut sign_ins = SignIns::new(None, None);
        for home in &homes[..2] {
            sign_ins.check(Provider::Codex, home);
        }
        for home in &homes[1..] {
            std::fs::write(home.path.join("auth.json"), "not a sign-in").unwrap();
            let unread = sign_ins.check(Provider::Codex, home);
            assert_eq!(unread, SignIn::Unknown(Unknown::Unreadable));
        }
        let mut rows: Vec<AccountUsage> = homes
            .iter()
            .map(|home| AccountUsage {
                provider: Provider::Codex,
                home_id: home.id(Provider::Codex),
                profile: home.label.clone(),
                same_account: None,
                plan: None,
                windows: vec![],
                observed_at_ms: None,
                source: "synthetic".into(),
                note: None,
                status: Default::default(),
                reset_credits: None,
                output: None,
                sign_in: None,
            })
            .collect();
        let listed = PerProvider::claude_codex(vec![], homes.clone());
        sign_ins.same_accounts(&listed, &mut Looks::default(), &mut rows);
        let first = homes[0].id(Provider::Codex);
        let same: Vec<_> = rows.iter().map(|row| row.same_account.as_deref()).collect();
        assert_eq!(same, [Some(first.as_str()), Some(first.as_str()), None]);
        // A home whose directory is gone shares no account.
        std::fs::remove_dir_all(&homes[0].path).unwrap();
        sign_ins.same_accounts(&listed, &mut Looks::default(), &mut rows);
        assert!(
            rows.iter().all(|row| row.same_account.is_none()),
            "{rows:?}"
        );
    }

    /// An account that took the place of another, or that no check before could
    /// tell, is told apart from one there from the start. A sign-in that names
    /// none, or cannot be read, is of no account.
    #[test]
    fn a_home_is_signed_in_to_its_account_since_nobody_else_can_have_been() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home {
            label: "codex".into(),
            path: dir.path().into(),
            origin: crate::model::Origin::Named,
        };
        let signed_in = |sign_ins: &mut SignIns, saved: &str| {
            std::fs::write(dir.path().join("auth.json"), saved).unwrap();
            sign_ins.check(Provider::Codex, &home);
            sign_ins.signed_in_since(Provider::Codex, &home)
        };
        let one = r#"{"tokens":{"account_id":"synthetic-account"}}"#;
        let other = r#"{"tokens":{"account_id":"another-synthetic-account"}}"#;
        let half_written = r#"{"tokens":{"#;
        let mut first = SignIns::new(None, None);
        assert_eq!(signed_in(&mut first, one), Some(0));
        let changed_ms = now_ms();
        let since_ms = signed_in(&mut first, other);
        assert!(since_ms >= Some(changed_ms), "{since_ms:?}, {changed_ms}");
        assert_eq!(signed_in(&mut first, half_written), None);
        assert_eq!(signed_in(&mut first, other), since_ms);
        assert_eq!(
            signed_in(&mut first, r#"{"OPENAI_API_KEY":"synthetic"}"#),
            None
        );
        assert!(signed_in(&mut first, one).is_some());
        // Whatever kept the next pass from looking, it does not know.
        first.begin_pass();
        assert_eq!(first.signed_in_since(Provider::Codex, &home), None);

        let mut untold = SignIns::new(None, None);
        assert_eq!(signed_in(&mut untold, half_written), None);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let found_ms = now_ms();
        let since_ms = signed_in(&mut untold, one);
        assert!(since_ms >= Some(found_ms), "{since_ms:?}, {found_ms}");
        assert_eq!(signed_in(&mut untold, one), since_ms);
        // A saved reading from before is still of this account.
        let found = untold.check(Provider::Codex, &home);
        assert!(
            matches!(found, SignIn::Known { since_ms: 0, .. }),
            "{found:?}"
        );
    }

    #[test]
    fn a_home_that_went_and_came_back_starts_its_sign_in_when_it_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home {
            label: "codex".into(),
            path: dir.path().into(),
            origin: crate::model::Origin::Process,
        };
        std::fs::write(
            dir.path().join("auth.json"),
            r#"{"tokens":{"account_id":"synthetic-account"}}"#,
        )
        .unwrap();
        let mut sign_ins = SignIns::new(None, None);
        let check = |sign_ins: &mut SignIns| match sign_ins.check(Provider::Codex, &home) {
            SignIn::Known {
                generation,
                since_ms,
                ..
            } => (generation, since_ms),
            other => panic!("{other:?}"),
        };
        let (first, since_ms) = check(&mut sign_ins);
        assert_eq!(since_ms, 0);
        sign_ins.remove(Provider::Codex, &home.path);
        let read_ms = now_ms();
        let (again, since_ms) = check(&mut sign_ins);
        assert_ne!(again, first);
        assert!(since_ms >= read_ms, "{since_ms} before {read_ms}");
        // Read once more without going away: the same sign-in.
        assert_eq!(check(&mut sign_ins), (again, since_ms));
    }

    #[test]
    fn the_cursor_home_is_known_by_the_subject_of_the_users_cli_token() {
        use crate::cursor_sign_in::tests::{auth_file, plain, token_of};
        let user = tempfile::tempdir().unwrap();
        let home = Home {
            label: "cursor".into(),
            path: user.path().join(".cursor"),
            origin: crate::model::Origin::Named,
        };
        let file = auth_file(user.path());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let save = |subject: &str, exp: u64| {
            std::fs::write(&file, plain(&token_of(subject, exp))).unwrap();
        };
        let mut sign_ins = SignIns::new(Some(user.path().into()), None);
        let mut check = || match sign_ins.check(Provider::Cursor, &home) {
            SignIn::Known {
                account,
                generation,
                ..
            } => Some((account, generation)),
            SignIn::Unknown(_) | SignIn::Overridden(_) => None,
        };
        let (account, unsigned) = check().unwrap();
        // On Linux the CLI may keep it in a keyring, which is not read.
        let none = if cfg!(windows) {
            Account::Absent
        } else {
            Account::NotRead
        };
        assert_eq!(account, none);
        save("synthetic|one", 4_000_000_000);
        let (account, first) = check().unwrap();
        assert_eq!(account, Account::of(Some("synthetic|one")));
        assert_ne!(first, unsigned);
        // A renewed token of the same account is the same generation.
        save("synthetic|one", 4_000_000_001);
        assert_eq!(check().unwrap().1, first);
        save("synthetic|second", 4_000_000_000);
        let (account, second) = check().unwrap();
        assert_eq!(account, Account::of(Some("synthetic|second")));
        assert_ne!(second, first);
        // Half written: which account is signed in cannot be told now.
        std::fs::write(&file, r#"{"accessToken":"ey"#).unwrap();
        assert_eq!(check(), None);
    }

    #[test]
    fn a_grok_home_is_known_by_the_user_and_team_of_its_xai_login() {
        use crate::grok_sign_in::tests::{EXPIRY, account as of_user, login, saved, token_of};
        let dir = tempfile::tempdir().unwrap();
        let home = Home {
            label: "grok".into(),
            path: dir.path().into(),
            origin: crate::model::Origin::Named,
        };
        let file = dir.path().join(grok::AUTH_FILE);
        let save = |user: &str, exp: u64| {
            std::fs::write(&file, saved(&login(&token_of(user, exp), user, EXPIRY))).unwrap();
        };
        let mut sign_ins = SignIns::new(None, None);
        let mut check = || match sign_ins.check(Provider::Grok, &home) {
            SignIn::Known {
                account,
                generation,
                ..
            } => Some((account, generation)),
            SignIn::Unknown(_) | SignIn::Overridden(_) => None,
        };
        let (account, unsigned) = check().unwrap();
        assert_eq!(account, Account::Absent);
        save("synthetic-grok-one", 4_000_003_600);
        let (one, first) = check().unwrap();
        assert_eq!(one, of_user("synthetic-grok-one"));
        assert_ne!(first, unsigned);
        // A renewed token of the same account is the same generation.
        save("synthetic-grok-one", 4_000_003_601);
        assert_eq!(check().unwrap().1, first);
        // Another length than the sign-in before it: a rewrite of the same size within one
        // step of the file clock is not seen, and this test does not wait for the clock.
        save("synthetic-grok-second", 4_000_003_600);
        let (two, second) = check().unwrap();
        assert_eq!(two, of_user("synthetic-grok-second"));
        assert_ne!(second, first);
        // The same user signed in for another team is another sign-in.
        std::fs::write(
            &file,
            saved(&login(
                &token_of("synthetic-grok-second", 4_000_003_600),
                "synthetic-grok-second",
                EXPIRY,
            ))
            .replace("synthetic-team", "synthetic-team-two"),
        )
        .unwrap();
        let (team, third) = check().unwrap();
        assert!(matches!(team, Account::Named(_)) && team != two);
        assert_ne!(third, second);
        // Half written: which account is signed in cannot be told now.
        std::fs::write(&file, r#"{"https://auth.x.ai::"#).unwrap();
        assert_eq!(check(), None);
    }

    /// A Claude home's sign-in is the account its account file names within
    /// the organization it names, whose plan, limits and resets they are: a
    /// switch of either starts a generation, and a legacy `.config.json`
    /// beside it changes nothing.
    #[test]
    fn a_claude_homes_generation_follows_its_account_and_its_organization() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, account_file};
        let dir = tempfile::tempdir().unwrap();
        let home = Home {
            label: "claude".into(),
            path: dir.path().into(),
            origin: crate::model::Origin::Named,
        };
        let file = dir.path().join(".claude.json");
        let mut sign_ins = SignIns::new(None, None);
        let mut save = |account: &str, organization: &str| {
            std::fs::write(&file, account_file(account, organization, false)).unwrap();
            sign_ins.forget(Provider::Claude, &home);
            match sign_ins.check(Provider::Claude, &home) {
                SignIn::Known {
                    account,
                    generation,
                    since_ms,
                } => (account, generation, since_ms),
                SignIn::Unknown(_) | SignIn::Overridden(_) => panic!("unknown"),
            }
        };
        let other_organization = "00000000-0000-4000-8000-00000000c0a1";
        let (first, one, since) = save(ACCOUNT, ORGANIZATION);
        assert!(matches!(first, Account::Named(_)));
        assert_eq!(since, 0);
        let (moved, two, since) = save(ACCOUNT, other_organization);
        assert!(matches!(moved, Account::Named(_)) && moved != first);
        assert!(two != one && since > 0);
        let (other, three, _) = save("00000000-0000-4000-8000-00000000c1a1", other_organization);
        assert!(matches!(other, Account::Named(_)) && other != moved);
        assert_ne!(three, two);
    }

    /// Claude Code 2.1.330 takes a non-empty legacy `.config.json` in the
    /// home for its account file, and leaves `.claude.json` unused. Where
    /// TTAM cannot tell which file it takes, the sign-in is unknown, and the
    /// account found after that starts a generation, also the same one.
    #[test]
    fn a_claude_home_with_a_legacy_configuration_file_is_known_by_that_file_or_untold() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, account_file};
        const OTHER: &str = "00000000-0000-4000-8000-00000000c1a1";
        let dir = tempfile::tempdir().unwrap();
        let home = Home {
            label: "claude".into(),
            path: dir.path().into(),
            origin: crate::model::Origin::Named,
        };
        let main = dir.path().join(".claude.json");
        let legacy = dir.path().join(".config.json");
        std::fs::write(&main, account_file(ACCOUNT, ORGANIZATION, false)).unwrap();
        let mut sign_ins = SignIns::new(None, None);
        let mut check = || {
            sign_ins.forget(Provider::Claude, &home);
            match sign_ins.check(Provider::Claude, &home) {
                SignIn::Known {
                    account,
                    generation,
                    since_ms,
                } => Ok((account, generation, since_ms)),
                SignIn::Unknown(why) => Err(why),
                SignIn::Overridden(name) => panic!("{name}"),
            }
        };
        let of = |account| claude::identity(Some(account), Some(ORGANIZATION));
        let (main_account, first, _) = check().unwrap();
        assert_eq!(main_account, of(ACCOUNT));
        // A folder of that name is not a file Claude Code takes.
        std::fs::create_dir(&legacy).unwrap();
        assert_eq!(check().unwrap().1, first);
        std::fs::remove_dir(&legacy).unwrap();
        std::fs::write(&legacy, account_file(OTHER, ORGANIZATION, false)).unwrap();
        let (legacy_account, second, _) = check().unwrap();
        assert_eq!(legacy_account, of(OTHER));
        assert_ne!(second, first);
        // Which file an empty one leaves Claude Code with turns on more than
        // TTAM reads.
        std::fs::write(&legacy, "").unwrap();
        assert_eq!(check(), Err(Unknown::AccountFile));
        std::fs::remove_file(&legacy).unwrap();
        let (again, third, since_ms) = check().unwrap();
        assert_eq!(again, of(ACCOUNT));
        assert!(third != first && third != second && since_ms > 0);
        // On a file system that ignores case, a look finds the name under
        // another spelling, which Claude Code takes before it lists the home
        // when `.claude.json` is missing or empty.
        #[cfg(windows)]
        {
            std::fs::write(
                dir.path().join(".CONFIG.JSON"),
                account_file(OTHER, ORGANIZATION, false),
            )
            .unwrap();
            assert_eq!(check(), Err(Unknown::AccountFile), "beside .claude.json");
            std::fs::write(&main, "").unwrap();
            assert_eq!(check(), Err(Unknown::AccountFile), "beside an empty one");
            std::fs::remove_file(&main).unwrap();
            assert_eq!(check(), Err(Unknown::AccountFile), "alone");
        }
        // Claude Code follows a link, TTAM does not.
        #[cfg(unix)]
        {
            let target = dir.path().join("elsewhere.json");
            std::fs::write(&target, account_file(OTHER, ORGANIZATION, false)).unwrap();
            std::os::unix::fs::symlink(&target, &legacy).unwrap();
            assert_eq!(check(), Err(Unknown::AccountFile));
        }
    }

    /// While TTAM could not tell a Claude home's account file, or once it
    /// finds the account in another file than before, Claude Code may have
    /// used another sign-in. The account read next starts a sign-in at the
    /// time it is read, also the first one of a run and whatever the file's
    /// own write time, and a read that fails before it leaves the sign-in
    /// untold.
    #[test]
    fn a_claude_account_file_that_changed_or_was_untold_starts_a_sign_in_when_it_is_read() {
        use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, account_file};
        const OTHER: &str = "00000000-0000-4000-8000-00000000c1a1";
        let dir = tempfile::tempdir().unwrap();
        let home = Home {
            label: "claude".into(),
            path: dir.path().into(),
            origin: crate::model::Origin::Named,
        };
        let main = dir.path().join(".claude.json");
        let legacy = dir.path().join(".config.json");
        let mut sign_ins = SignIns::new(None, None);
        let mut check = || {
            sign_ins.forget(Provider::Claude, &home);
            match sign_ins.check(Provider::Claude, &home) {
                SignIn::Known { since_ms, .. } => Ok(since_ms),
                SignIn::Unknown(why) => Err(why),
                SignIn::Overridden(name) => panic!("{name}"),
            }
        };
        let pause = || std::thread::sleep(std::time::Duration::from_millis(50));
        // The first check of the run finds a legacy file it cannot read:
        // the account in `.claude.json` after it is of another file.
        std::fs::write(&main, account_file(ACCOUNT, ORGANIZATION, false)).unwrap();
        std::fs::write(&legacy, "{").unwrap();
        assert_eq!(check(), Err(Unknown::Unreadable));
        std::fs::remove_file(&legacy).unwrap();
        pause();
        let read_ms = now_ms();
        assert!(check().unwrap() >= read_ms);
        // Untold.
        std::fs::write(&legacy, "").unwrap();
        assert_eq!(check(), Err(Unknown::AccountFile));
        std::fs::remove_file(&legacy).unwrap();
        // A read that fails leaves it untold, not merely unreadable.
        std::fs::write(&main, "{").unwrap();
        assert_eq!(check(), Err(Unknown::AccountFile));
        std::fs::write(&main, account_file(ACCOUNT, ORGANIZATION, false)).unwrap();
        pause();
        let read_ms = now_ms();
        assert!(check().unwrap() >= read_ms);
        // The account moves from the legacy file to `.claude.json`, which
        // was written while the legacy file still counted.
        std::fs::write(&legacy, account_file(OTHER, ORGANIZATION, false)).unwrap();
        check().unwrap();
        std::fs::write(&main, account_file(ACCOUNT, OTHER, false)).unwrap();
        pause();
        std::fs::remove_file(&legacy).unwrap();
        let read_ms = now_ms();
        assert!(check().unwrap() >= read_ms);
        // In one file, a switch is dated when it is read too, not by the
        // file's write.
        std::fs::write(&main, account_file(OTHER, ORGANIZATION, false)).unwrap();
        pause();
        let read_ms = now_ms();
        assert!(check().unwrap() >= read_ms);
    }

    /// The CLI's configuration decides which login it uses too, so a check
    /// sees a change of it as it sees one of `auth.json`.
    #[test]
    fn a_grok_configuration_that_picks_another_login_is_seen_by_a_check() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home {
            label: "grok".into(),
            path: dir.path().into(),
            origin: crate::model::Origin::Named,
        };
        std::fs::write(
            dir.path().join(grok::AUTH_FILE),
            crate::grok_sign_in::tests::valid(),
        )
        .unwrap();
        let mut sign_ins = SignIns::new(None, None);
        let mut account = || match sign_ins.check(Provider::Grok, &home) {
            SignIn::Known { account, .. } => Some(account),
            SignIn::Unknown(_) | SignIn::Overridden(_) => None,
        };
        assert!(matches!(account(), Some(Account::Named(_))));
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "[auth]\nauth_provider_command = \"/synthetic\"\n").unwrap();
        assert_eq!(account(), Some(Account::NotRead));
        std::fs::write(&config, "[auth]\nauth_provider_label = \"Synthetic\"\n").unwrap();
        assert!(matches!(account(), Some(Account::Named(_))));
    }

    /// TTAM's environment may hold a Grok credential, so it is looked at
    /// only once a Grok home is checked, which only a Grok usage query does.
    #[test]
    fn grok_variables_are_looked_at_only_for_a_grok_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = codex_home(dir.path());
        let mut sign_ins = SignIns::from_env(false);
        sign_ins.check(Provider::Codex, &home);
        sign_ins.check(Provider::Claude, &home);
        assert!(sign_ins.grok_environment.get().is_none());
        sign_ins.check(Provider::Grok, &home);
        assert!(sign_ins.grok_environment.get().is_some());
    }

    /// A variable that makes the CLI sign in with something else leaves the
    /// home's file unread, also when it holds a login.
    #[test]
    fn a_grok_sign_in_given_elsewhere_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home {
            label: "grok".into(),
            path: dir.path().into(),
            origin: crate::model::Origin::Named,
        };
        std::fs::write(
            dir.path().join(grok::AUTH_FILE),
            crate::grok_sign_in::tests::valid(),
        )
        .unwrap();
        let mut sign_ins = SignIns::new(None, None);
        sign_ins.grok_environment =
            grok::Environment::of([("GROK_AUTH_PATH", "/synthetic/auth.json")]).into();
        assert!(matches!(
            sign_ins.check(Provider::Grok, &home),
            SignIn::Known {
                account: Account::NotRead,
                ..
            }
        ));
        assert!(sign_ins.grok_place(&home).is_none());
        assert_eq!(crate::secret::tests::reads_under(dir.path()), 0);
    }

    /// Without a user home, or when the variable the CLI finds its folder
    /// by names another one than the user's own, where the sign-in is kept
    /// is unknown: it is not read, also when the user's own folder has one.
    #[test]
    fn a_cursor_sign_in_kept_where_ttam_does_not_look_is_not_read() {
        use crate::cursor_sign_in::tests::{auth_file, plain, token};
        let user = tempfile::tempdir().unwrap();
        let home = Home {
            label: "cursor".into(),
            path: user.path().join(".cursor"),
            origin: crate::model::Origin::Named,
        };
        let file = auth_file(user.path());
        let account = |sign_ins: &mut SignIns| match sign_ins.check(Provider::Cursor, &home) {
            SignIn::Known { account, .. } => Some(account),
            SignIn::Unknown(_) | SignIn::Overridden(_) => None,
        };
        let mut nowhere = SignIns::new(None, None);
        assert_eq!(account(&mut nowhere), Some(Account::NotRead));
        let elsewhere = tempfile::tempdir().unwrap();
        let mut moved = SignIns::new(Some(user.path().into()), None);
        moved.cursor_environment.base = Some(elsewhere.path().into());
        assert_eq!(account(&mut moved), Some(Account::NotRead));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, plain(&token())).unwrap();
        assert_eq!(account(&mut moved), Some(Account::NotRead));
        assert!(moved.cursor_place().is_none());
        // The variable naming the user's own folder, or empty, moves nothing.
        let own = file.parent().unwrap().parent().unwrap().to_path_buf();
        for base in [own.into_os_string(), std::ffi::OsString::new()] {
            let mut sign_ins = SignIns::new(Some(user.path().into()), None);
            sign_ins.cursor_environment.base = Some(base);
            assert!(
                matches!(account(&mut sign_ins), Some(Account::Named(_))),
                "{:?}",
                sign_ins.cursor_environment
            );
        }
    }

    /// With the macOS keychain read, a check of the Cursor home starts no
    /// tool: until the usage worker's first read the sign-in is not read,
    /// and after it the account that read found begins a generation.
    #[cfg(unix)]
    #[test]
    fn a_check_of_a_sign_in_in_the_macos_keychain_starts_no_tool() {
        use crate::cursor_sign_in::tests::{BEFORE, token};
        use crate::keychain::tests::{holding, runs};
        let user = tempfile::tempdir().unwrap();
        let tool = tempfile::tempdir().unwrap();
        let home = Home {
            label: "cursor".into(),
            path: user.path().join(".cursor"),
            origin: crate::model::Origin::Named,
        };
        let mut sign_ins = SignIns::new(Some(user.path().into()), None)
            .with_keychain(holding(tool.path(), Some(&token())), "synthetic");
        let SignIn::Known {
            account: Account::NotRead,
            generation: first,
            ..
        } = sign_ins.check(Provider::Cursor, &home)
        else {
            panic!("read before the worker read it");
        };
        assert_eq!(runs(tool.path()), 0);
        let place = sign_ins.cursor_place().unwrap();
        assert!(matches!(
            cursor::read(&place, &[], || BEFORE),
            crate::cursor_sign_in::Saved::Valid(_)
        ));
        let SignIn::Known {
            account: Account::Named(_),
            generation,
            ..
        } = sign_ins.check(Provider::Cursor, &home)
        else {
            panic!("the account the read found is not seen");
        };
        assert_ne!(generation, first);
        assert_eq!(runs(tool.path()), 1);
    }

    /// Replace the file at `path` with `content`, keeping its write time:
    /// moved over it, as the Cursor CLI saves its sign-in, or rewritten in
    /// place. The file a move replaces is kept, so that the new one cannot
    /// be given its number.
    pub(crate) fn replace_keeping_time(path: &Path, content: &str, moved: bool) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static REPLACED: AtomicUsize = AtomicUsize::new(0);
        let written = std::fs::metadata(path).unwrap().modified().unwrap();
        let keep_time = |path: &Path| {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(written)
                .unwrap();
        };
        let n = REPLACED.fetch_add(1, Ordering::Relaxed);
        let aside = |what: &str| {
            let mut name = path.file_name().unwrap().to_os_string();
            name.push(format!(".{what}-{n}"));
            path.with_file_name(name)
        };
        if moved {
            std::fs::hard_link(path, aside("replaced")).unwrap();
            let next = aside("next");
            std::fs::write(&next, content).unwrap();
            keep_time(&next);
            std::fs::rename(&next, path).unwrap();
        } else {
            // The change time moves in steps of the system clock (see
            // docs/design.md): a rewrite in place lands in a later step than
            // the write before it.
            std::thread::sleep(std::time::Duration::from_millis(20));
            std::fs::write(path, content).unwrap();
            keep_time(path);
        }
    }

    #[test]
    fn a_replaced_sign_in_file_is_read_again_also_with_its_size_and_write_time_kept() {
        for moved in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let home = codex_home(dir.path());
            let file = dir.path().join("auth.json");
            let content = |id: &str| format!(r#"{{"tokens":{{"account_id":"{id}"}}}}"#);
            std::fs::write(&file, content("synthetic-a")).unwrap();
            let mut sign_ins = SignIns::new(None, None);
            let mut account = || match sign_ins.check(Provider::Codex, &home) {
                SignIn::Known { account, .. } => account,
                SignIn::Unknown(_) | SignIn::Overridden(_) => panic!("unknown"),
            };
            assert_eq!(account(), Account::of(Some("synthetic-a")));
            let stamp = crate::files::regular_stamp(&file);
            replace_keeping_time(&file, &content("synthetic-b"), moved);
            assert!(
                crate::files::regular_stamp(&file) == stamp,
                "the size or write time changed"
            );
            assert_eq!(account(), Account::of(Some("synthetic-b")), "moved {moved}");
        }
    }

    #[test]
    fn a_sign_in_file_that_is_not_a_regular_file_is_not_read_and_not_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let home = codex_home(dir.path());
        let mut sign_ins = SignIns::new(None, None);
        let account = |sign_ins: &mut SignIns| match sign_ins.check(Provider::Codex, &home) {
            SignIn::Known { account, .. } => Some(account),
            SignIn::Unknown(_) | SignIn::Overridden(_) => None,
        };
        assert_eq!(account(&mut sign_ins), Some(Account::Absent));

        std::fs::create_dir(dir.path().join("auth.json")).unwrap();
        assert_eq!(account(&mut sign_ins), Some(Account::NotRead));

        #[cfg(unix)]
        {
            std::fs::remove_dir(dir.path().join("auth.json")).unwrap();
            let target = dir.path().join("elsewhere.json");
            std::fs::write(&target, r#"{"tokens":{"account_id":"synthetic-account"}}"#).unwrap();
            std::os::unix::fs::symlink(&target, dir.path().join("auth.json")).unwrap();
            assert_eq!(account(&mut sign_ins), Some(Account::NotRead));
        }
    }
}
