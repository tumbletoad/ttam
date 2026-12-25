//! The providers TTAM collects, and the facts about each that are the same
//! kind of fact for every provider. How a provider's sessions are collected
//! is its [`Sessions`]. What else differs in kind, such as how a live query
//! talks to an executable, stays an exhaustive `match` on [`Provider`] where
//! it is used.

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod cursor;
pub(crate) mod database;
pub mod grok;
mod held;
mod listing;
pub(crate) mod t3_code;

use crate::homes::Looks;
use crate::model::{Home, Missed, ProcessInfo, ProcessKey, ProviderResult, Verdict};
use serde::Serialize;
use std::fs;
use std::ops::{Index, IndexMut};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// The most diagnostics that the Codex and the Antigravity reader keep of a
/// home in one pass, besides those of the search for a session's owner.
const MAX_DIAGNOSTICS: usize = 24;

/// Whether a line shows something of `text`. What it shows nothing of names no
/// row.
fn shows(text: &str) -> bool {
    !crate::model::line_text(text).trim().is_empty()
}

/// One provider's session collection, which the collector runs once per
/// pass, the providers in [`Provider::ALL`] order.
pub trait Sessions: Send {
    /// The rows and decisions of each home the pass reads, by home ID.
    /// `processes` is the pass's inventory, in which a provider may settle
    /// the home of its own processes, and `missed` the processes it may have
    /// left out. Once `stop` is set the answer may be incomplete.
    fn collect(
        &mut self,
        homes: &crate::homes::PassHomes,
        processes: &mut [ProcessInfo],
        missed: &Missed,
        stop: &AtomicBool,
    ) -> Vec<(String, ProviderResult)>;

    /// The one decision on a process of this provider that owns no row:
    /// `listed` are all the provider's homes, `present` those collected, and
    /// `looks` what the pass saw of them.
    fn unowned(
        &self,
        process: &ProcessInfo,
        listed: &[Home],
        present: &[Home],
        looks: &mut Looks,
    ) -> Option<Verdict>;

    /// The processes whose home the latest [`Self::collect`] could not tell
    /// because a home it could not read completely may be theirs. Their
    /// previous rows in homes still present are neither shown nor ended.
    fn withheld(&self) -> Vec<ProcessKey> {
        Vec::new()
    }

    /// Forget what is kept for `home`, which is no longer listed, so that a
    /// home made again at its path starts anew.
    fn forget(&mut self, home: &Path);
}

/// An option's name, without its dashes, and the value that follows it after
/// a `=`.
fn option(arg: &str) -> Option<(&str, Option<&str>)> {
    let name = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'))?;
    if name.is_empty() {
        return None;
    }
    Some(match name.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (name, None),
    })
}

/// Where `process` runs when the pass did not read its home because the
/// directory is missing or could not be looked at, as the one decision on
/// the process says it. `None` when its home is there or not known.
pub(crate) fn home_not_read(
    process: &ProcessInfo,
    listed: &[Home],
    looks: &mut Looks,
) -> Option<String> {
    let path = process.home()?;
    let directory = match looks.presence(path) {
        crate::homes::Presence::There => return None,
        crate::homes::Presence::Gone => "is missing",
        crate::homes::Presence::Unknown => "could not be looked at",
    };
    let key = crate::wire::home_key(path);
    Some(
        match listed
            .iter()
            .find(|home| crate::wire::home_key(&home.path) == key)
        {
            Some(home) => format!(
                "in home {:?} ({}), which is not available: its directory {directory}",
                home.label,
                crate::wire::display_path(&home.path)
            ),
            // A found home is no longer listed once its directory is gone.
            None => format!(
                "in home {}, whose directory {directory}",
                crate::wire::display_path(path)
            ),
        },
    )
}

/// Each provider's [`Sessions`], new.
pub fn sessions() -> PerProvider<Box<dyn Sessions>> {
    PerProvider::from_fn(|provider| -> Box<dyn Sessions> {
        match provider {
            Provider::Claude => Box::new(claude::ClaudeCollector::new()),
            Provider::Codex => Box::new(codex::CodexCollector::new()),
            Provider::Antigravity => Box::new(antigravity::AntigravityCollector::new()),
            Provider::Cursor => Box::new(cursor::CursorCollector::new()),
            Provider::Grok => Box::new(grok::GrokCollector::new()),
        }
    })
}

/// The providers, each with its spec, in the order lists, groups and reports
/// show them. The enum, [`Provider::ALL`] and [`Provider::spec`] come from
/// this one list, so no provider can be left out of any of them.
macro_rules! providers {
    ($($variant:ident => $spec:ident),+ $(,)?) => {
        /// The JSON value is [`Spec::id`].
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
        #[serde(rename_all = "snake_case")]
        pub enum Provider {
            $($variant),+
        }

        impl Provider {
            pub const ALL: [Provider; [$(stringify!($variant)),+].len()] =
                [$(Provider::$variant),+];

            pub fn spec(self) -> &'static Spec {
                match self {
                    $(Self::$variant => &$spec),+
                }
            }
        }
    };
}

providers! {
    Claude => CLAUDE,
    Codex => CODEX,
    Antigravity => ANTIGRAVITY,
    Cursor => CURSOR,
    Grok => GROK,
}

impl Provider {
    pub const COUNT: usize = Self::ALL.len();

    /// The position in [`Self::ALL`].
    pub const fn index(self) -> usize {
        self as usize
    }

    pub fn label(self) -> &'static str {
        self.spec().label
    }

    /// The JSON value, also the prefix of home IDs.
    pub fn id(self) -> &'static str {
        self.spec().id
    }

    pub fn from_id(id: &str) -> Option<Provider> {
        Self::ALL.into_iter().find(|provider| provider.id() == id)
    }

    /// Whether a home label reads as this provider's default home, as it is
    /// or after the provider's name (`codex-default`). The views name such a
    /// home after the product alone, so only the default home may have one.
    pub fn is_default_label(self, label: &str) -> bool {
        let reads = |label: &str| {
            let label = label.trim().to_lowercase();
            label.is_empty()
                || label == "default"
                || label == self.id()
                || self.spec().default_aliases.contains(&label.as_str())
        };
        reads(label) || reads(self.label_rest(label))
    }

    /// A name without this provider's name in front (`codex-work` gives
    /// `work`), which is how the views shorten it; else the whole name.
    pub fn label_rest(self, name: &str) -> &str {
        const SEPARATORS: [char; 4] = ['-', '_', ' ', '·'];
        let label = self.label();
        name.get(..label.len())
            .filter(|head| head.eq_ignore_ascii_case(label))
            .map(|_| &name[label.len()..])
            .filter(|rest| rest.starts_with(SEPARATORS))
            .map(|rest| rest.trim_start_matches(SEPARATORS))
            .filter(|rest| !rest.is_empty())
            .unwrap_or(name)
    }

    /// What tells a home label apart from this provider's other labels: two
    /// labels with the same key would show as one account. `None` for a
    /// label that reads as the default home.
    pub fn label_key(self, label: &str) -> Option<String> {
        (!self.is_default_label(label)).then(|| self.label_rest(label).to_lowercase())
    }
}

/// A test's rewrite of a file that a reader caches by its size and time:
/// written until one of the two differs from before, since a rewrite of the
/// same size inside one tick of the file clock keeps both.
#[cfg(test)]
pub(crate) fn rewrite(path: &std::path::Path, contents: &str) {
    let stamp = |path: &std::path::Path| {
        std::fs::metadata(path)
            .ok()
            .map(|file| (file.len(), file.modified().ok()))
    };
    let before = stamp(path);
    loop {
        std::fs::write(path, contents).unwrap();
        if before.is_none() || stamp(path) != before {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Whether `id` has the form of a UUID, as the providers name sessions.
pub(crate) fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(n, b)| match n {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// Every provider's `name`, in [`Provider::ALL`] order, joined as in a
/// sentence: `A or B`, `A, B or C`.
pub fn joined(name: fn(&Spec) -> &'static str, conjunction: &str) -> String {
    joined_where(|_| true, name, conjunction)
}

/// [`joined`] for the providers `keep` keeps.
pub fn joined_where(
    keep: fn(Provider) -> bool,
    name: fn(&Spec) -> &'static str,
    conjunction: &str,
) -> String {
    let names: Vec<&str> = Provider::ALL
        .into_iter()
        .filter(|&p| keep(p))
        .map(|p| name(p.spec()))
        .collect();
    sentence(&names, conjunction)
}

/// `names` joined as in a sentence: `A or B`, `A, B or C`.
pub fn sentence<S: AsRef<str>>(names: &[S], conjunction: &str) -> String {
    let names: Vec<&str> = names.iter().map(AsRef::as_ref).collect();
    match names.split_last() {
        Some((last, rest)) if !rest.is_empty() => {
            format!("{} {conjunction} {last}", rest.join(", "))
        }
        _ => names.concat(),
    }
}

pub struct Spec {
    /// The JSON value, the prefix of home IDs, and the name in options and
    /// configuration tables.
    pub id: &'static str,
    /// The short name: `Claude`.
    pub label: &'static str,
    /// The product a user runs: `Claude Code`.
    pub product: &'static str,
    /// The agents pane's group title.
    pub title: &'static str,
    /// Home labels that read as the default home besides the ID, `default`
    /// and an empty label. Lowercase.
    pub default_aliases: &'static [&'static str],
    /// The environment variable that selects a home, if the provider has one.
    pub home_variable: Option<&'static str>,
    pub default_home: DefaultHome,
    /// Whether a directory is a home rather than, for example, a backup of
    /// the default home or another tool's folder: asked of a sibling, and of
    /// a provider's only home. Only names are looked at; nothing is opened.
    pub looks_like_home: fn(&Path) -> bool,
    /// The executable that answers a live usage query, which `binary` in the
    /// provider's table names. `None`: TTAM asks the provider's usage
    /// endpoint itself, and `binary` does not apply.
    pub executable: Option<&'static str>,
    /// What a Windows process derives its default home from.
    pub windows_base: WindowsBase,
    pub colour: Colour,
}

impl Spec {
    /// Whether homes can be added with `--home` or `homes` in the
    /// provider's table.
    pub fn takes_homes(&self) -> bool {
        !matches!(self.default_home, DefaultHome::Only(_))
    }
}

/// Where the default home is in the user home.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefaultHome {
    /// `~/<dir>`. Its siblings, the directories `~/.*codex*` for `.codex`
    /// (the name as the file system gives it), are homes too when they look
    /// like one.
    WithSiblings(&'static str),
    /// A directory below the user home, by its components, with no sibling
    /// homes.
    Nested(&'static [&'static str]),
    /// `~/<dir>`, the provider's one home: no other is found or can be
    /// added. Another tool may keep its own files in the directory, so it is
    /// a home only when it looks like one.
    Only(&'static str),
}

impl DefaultHome {
    pub fn path(self, user_home: &Path) -> PathBuf {
        match self {
            Self::WithSiblings(dir) | Self::Only(dir) => user_home.join(dir),
            Self::Nested(components) => components
                .iter()
                .fold(user_home.to_path_buf(), |path, part| path.join(part)),
        }
    }

    /// As written in help texts: `~/.claude`.
    pub fn shown(self) -> String {
        match self {
            Self::WithSiblings(dir) | Self::Only(dir) => format!("~/{dir}"),
            Self::Nested(components) => format!("~/{}", components.join("/")),
        }
    }
}

/// On Linux every provider derives its default home from `HOME`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowsBase {
    /// Node's `os.homedir()`: `USERPROFILE`, else the user's profile
    /// directory.
    UserProfile,
    /// The Rust `dirs` home: the profile directory of the process's user,
    /// whatever its environment says.
    Profile,
}

/// The provider's hue on screen.
pub struct Colour {
    /// Truecolor on a dark background.
    pub dark: u32,
    /// Truecolor on a light background.
    pub light: u32,
    /// The ANSI colour number: 0 to 15 the terminal theme's own colours,
    /// above them the fixed 256-colour palette.
    pub ansi: u8,
    /// The provider's letter in the golden frames' style maps.
    pub letter: char,
}

fn is_file(dir: &Path, name: &str) -> bool {
    answered(fs::symlink_metadata(dir.join(name))).is_ok_and(|m| m.is_file())
}

fn is_dir(dir: &Path, name: &str) -> bool {
    answered(fs::symlink_metadata(dir.join(name))).is_ok_and(|m| m.is_dir())
}

/// `answer`, a look at a file that came back: a mark that spans several,
/// such as a folder in discovery, moves with each.
pub(crate) fn answered<T>(answer: T) -> T {
    crate::watch::progress();
    answer
}

static CLAUDE: Spec = Spec {
    id: "claude",
    label: "Claude",
    product: "Claude Code",
    title: "CLAUDE CODE",
    default_aliases: &["claude-code"],
    home_variable: Some("CLAUDE_CONFIG_DIR"),
    default_home: DefaultHome::WithSiblings(".claude"),
    // Claude Code keeps `.claude.json` inside a home selected with
    // CLAUDE_CONFIG_DIR, and beside the default home, not in it.
    looks_like_home: |dir| is_file(dir, ".claude.json"),
    executable: Some("claude"),
    windows_base: WindowsBase::UserProfile,
    colour: Colour {
        dark: 0xe07a50,
        light: 0xb9481d,
        ansi: 1, // red
        letter: 'c',
    },
};

static CODEX: Spec = Spec {
    id: "codex",
    label: "Codex",
    product: "Codex",
    title: "CODEX",
    default_aliases: &[],
    home_variable: Some("CODEX_HOME"),
    default_home: DefaultHome::WithSiblings(".codex"),
    looks_like_home: |dir| {
        is_file(dir, "config.toml") || is_file(dir, "installation_id") || is_dir(dir, "sessions")
    },
    executable: Some("codex"),
    windows_base: WindowsBase::Profile,
    colour: Colour {
        dark: 0x3fbfa8,
        light: 0x0a7666,
        ansi: 6, // cyan
        letter: 'x',
    },
};

static ANTIGRAVITY: Spec = Spec {
    id: "antigravity",
    label: "Antigravity",
    product: "Antigravity",
    title: "ANTIGRAVITY",
    // The default home's directory name, which a found home is labelled after.
    default_aliases: &["antigravity-cli"],
    home_variable: None,
    default_home: DefaultHome::Nested(&[".gemini", "antigravity-cli"]),
    looks_like_home: |dir| {
        is_file(dir, "conversation_summaries.db") && is_dir(dir, "conversations")
    },
    executable: None,
    // Go's `os.UserHomeDir`.
    windows_base: WindowsBase::UserProfile,
    colour: Colour {
        dark: 0xf27aae,
        light: 0xb02a6b,
        // Every ANSI hue already has a role, and blue is next to Codex's
        // cyan. Magenta, the hue nearest this pink, also marks suspended
        // sessions and running tools, in Antigravity's rows too. There the
        // column tells them apart, as it tells Claude's red from errors.
        ansi: 5, // magenta
        letter: 'n',
    },
};

static CURSOR: Spec = Spec {
    id: "cursor",
    label: "Cursor",
    // Its sessions and its plan usage are the CLI's: the IDE's composers
    // are history, and the IDE does not share the CLI's sign-in.
    product: "Cursor CLI",
    title: "CURSOR",
    default_aliases: &[],
    // `CURSOR_CONFIG_DIR` moves the CLI's configuration but not its
    // sign-in, which is one per user: a second home would show the same
    // account again.
    home_variable: None,
    // The IDE keeps its own files in `~/.cursor` too.
    default_home: DefaultHome::Only(".cursor"),
    looks_like_home: |dir| is_file(dir, "cli-config.json") || is_dir(dir, "chats"),
    executable: None,
    // Node's `os.homedir()`.
    windows_base: WindowsBase::UserProfile,
    colour: Colour {
        dark: 0xa6d854,
        light: 0x5a7300,
        // Yellow, the hue nearest this lime, is shared with warnings, which
        // the PLAN pane shows apart from the providers' names.
        ansi: 3, // yellow
        letter: 'u',
    },
};

static GROK: Spec = Spec {
    id: "grok",
    label: "Grok",
    product: "Grok CLI",
    title: "GROK",
    default_aliases: &[],
    home_variable: Some("GROK_HOME"),
    default_home: DefaultHome::WithSiblings(".grok"),
    looks_like_home: |dir| {
        is_file(dir, "auth.json") || is_file(dir, "config.toml") || is_dir(dir, "sessions")
    },
    executable: None,
    // Its documentation names `%USERPROFILE%\.grok`.
    windows_base: WindowsBase::UserProfile,
    colour: Colour {
        dark: 0x9a6bff,
        light: 0x4a28e0,
        // The 16 terminal colours leave no hue free: the bright ones sit too
        // near Claude's red, Codex's cyan, Cursor's yellow, Antigravity's
        // magenta or the state and accent colours, and black, white and grey
        // are no hue. A colour of the 256-colour cube is painted the same in
        // every terminal theme. This violet reads on a dark and on a light
        // background, and a lighter one would come too near magenta.
        ansi: 129,
        letter: 'q',
    },
};

/// One value per provider, iterated in [`Provider::ALL`] order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PerProvider<T>([T; Provider::COUNT]);

impl<T> PerProvider<T> {
    pub fn from_fn(mut value: impl FnMut(Provider) -> T) -> Self {
        Self(std::array::from_fn(|n| value(Provider::ALL[n])))
    }

    pub fn iter(&self) -> impl Iterator<Item = (Provider, &T)> {
        Provider::ALL.into_iter().zip(&self.0)
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (Provider, &mut T)> {
        Provider::ALL.into_iter().zip(&mut self.0)
    }

    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.0.iter()
    }

    pub fn map<U>(self, mut value: impl FnMut(Provider, T) -> U) -> PerProvider<U> {
        let mut values = self.into_iter();
        PerProvider::from_fn(|_| {
            let (provider, old) = values.next().expect("one value per provider");
            value(provider, old)
        })
    }
}

impl<T: Default> Default for PerProvider<T> {
    fn default() -> Self {
        Self::from_fn(|_| T::default())
    }
}

#[cfg(test)]
impl<T: Default> PerProvider<T> {
    /// Claude's and Codex's values, and every other provider's default.
    pub(crate) fn claude_codex(claude: T, codex: T) -> Self {
        let mut values = Self::default();
        values[Provider::Claude] = claude;
        values[Provider::Codex] = codex;
        values
    }
}

impl<T> Index<Provider> for PerProvider<T> {
    type Output = T;
    fn index(&self, provider: Provider) -> &T {
        &self.0[provider.index()]
    }
}

impl<T> IndexMut<Provider> for PerProvider<T> {
    fn index_mut(&mut self, provider: Provider) -> &mut T {
        &mut self.0[provider.index()]
    }
}

impl<T> IntoIterator for PerProvider<T> {
    type Item = (Provider, T);
    type IntoIter = std::iter::Zip<
        std::array::IntoIter<Provider, { Provider::COUNT }>,
        std::array::IntoIter<T, { Provider::COUNT }>,
    >;
    fn into_iter(self) -> Self::IntoIter {
        Provider::ALL.into_iter().zip(self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_json_value_is_the_id() {
        for provider in Provider::ALL {
            assert_eq!(
                serde_json::to_value(provider).unwrap(),
                serde_json::json!(provider.id())
            );
        }
    }

    #[test]
    fn per_provider_values_follow_the_display_order() {
        let mut ids = PerProvider::from_fn(|p| p.id().to_owned());
        ids[Provider::Codex].push('!');
        let listed: Vec<_> = ids.iter().map(|(p, id)| (p, id.as_str())).collect();
        assert_eq!(
            listed,
            [
                (Provider::Claude, "claude"),
                (Provider::Codex, "codex!"),
                (Provider::Antigravity, "antigravity"),
                (Provider::Cursor, "cursor"),
                (Provider::Grok, "grok")
            ]
        );
        assert_eq!(
            ids.into_iter().map(|(p, _)| p).collect::<Vec<_>>(),
            Provider::ALL
        );
    }

    #[test]
    fn names_join_as_in_a_sentence() {
        assert_eq!(
            joined(|s| s.product, "or"),
            "Claude Code, Codex, Antigravity, Cursor CLI or Grok CLI"
        );
        assert_eq!(
            joined_where(|p| p.spec().executable.is_some(), |s| s.label, "and"),
            "Claude and Codex"
        );
    }
}
