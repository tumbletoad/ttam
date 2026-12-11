//! Finding provider homes without configuration: the provider default, the
//! home variable in this process's environment, sibling directories in the
//! user home that look like a home, and the home each running provider
//! process names in its environment. Configured homes come first and keep
//! their labels; found homes are added to them. docs/design.md records what
//! marks a home.

use crate::model::{
    Diagnostic, Home, Missed, Origin, PerProvider, ProcessHome, ProcessInfo, Provider,
};
use crate::platform::provider_for_process;
use crate::watch::Subject;
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

/// At most this many homes per provider.
pub const HOMES_MAX: usize = 32;
/// Entries of the user home looked at for sibling homes.
const SIBLINGS_SCANNED: usize = 4096;
/// The longest label.
pub const LABEL_MAX: usize = 64;

/// The option that adds a home, and the configuration table that lists them.
pub(crate) fn how_to_add(provider: Provider) -> String {
    format!("--home {0}:LABEL=PATH or homes in [{0}]", provider.id())
}

pub fn default_home(provider: Provider, user_home: &Path) -> PathBuf {
    provider.spec().default_home.path(user_home)
}

/// The home a process names, from the value of its home variable. An unset
/// or empty value means the default home in `user_home`, the process's own
/// home directory; a relative one is taken against the process's working
/// directory. `None` when the one it is taken against is unknown.
pub fn process_home(
    provider: Provider,
    value: Option<&OsStr>,
    cwd: Option<&Path>,
    user_home: Option<&Path>,
) -> Option<PathBuf> {
    let path = match value.filter(|value| !value.is_empty()) {
        None => default_home(provider, user_home?),
        Some(value) => {
            let path = Path::new(value);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd?.join(path)
            }
        }
    };
    Some(path)
}

/// The home a process names, resolved where it can be.
pub fn resolve(path: PathBuf) -> ProcessHome {
    match crate::watch::reading(Subject::Folder(&path), || fs::canonicalize(&path)) {
        Ok(resolved) => ProcessHome::Resolved(resolved),
        Err(_) => ProcessHome::Spelled(path),
    }
}

/// The value of the provider's home variable in TTAM's own environment.
pub fn own_variable(provider: Provider) -> Option<std::ffi::OsString> {
    provider.spec().home_variable.and_then(std::env::var_os)
}

pub fn canonical(path: PathBuf) -> PathBuf {
    crate::watch::reading(Subject::Folder(&path), || fs::canonicalize(&path)).unwrap_or(path)
}

/// A home found without configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Canonical.
    pub path: PathBuf,
    /// The name its label derives from: the sibling's own name for a link,
    /// otherwise the directory's.
    pub name: String,
    /// A sibling found by its name in the user home, not the default home or
    /// the one this process's environment selects.
    pub sibling: bool,
}

/// Whether `path` is a folder that looks like a home of `provider`: one
/// look at it, whose every answer moves the pass.
fn looks_like_home(provider: Provider, path: &Path) -> bool {
    crate::watch::reading(Subject::Folder(path), || {
        crate::providers::answered(path.is_dir()) && (provider.spec().looks_like_home)(path)
    })
}

/// The homes found without configuration, most certain first: the default
/// home, the home this process's own environment selects (`own`), and the
/// sibling directories `~/.*claude*` that look like a home, by name, also
/// through a link. Only existing directories, each once.
pub fn discover(provider: Provider, user_home: &Path, own: Option<&OsStr>) -> Vec<Found> {
    let spec = provider.spec();
    let mut found = vec![(default_home(provider, user_home), None)];
    let looked = |path: &Path| looks_like_home(provider, path);
    if let crate::providers::DefaultHome::Only(_) = spec.default_home {
        found.retain(|(path, _)| looked(path));
    } else {
        let cwd = std::env::current_dir().ok();
        found.extend(
            process_home(provider, own, cwd.as_deref(), Some(user_home)).map(|p| (p, None)),
        );
    }
    let mut siblings = Vec::new();
    if let crate::providers::DefaultHome::WithSiblings(dir) = spec.default_home
        && let Ok(entries) = fs::read_dir(user_home)
    {
        let word = dir.trim_start_matches('.');
        for entry in entries.take(SIBLINGS_SCANNED).flatten() {
            // Each entry is an answer of the user folder.
            crate::watch::progress();
            let name = entry.file_name();
            let named = name.to_str().is_some_and(|name| {
                name != dir && name.strip_prefix('.').is_some_and(|rest| rest.contains(word))
            });
            // A link counts by what it points to.
            if named && looked(&entry.path()) {
                siblings.push((entry.path(), Some(name.to_string_lossy().into_owned())));
            }
        }
    }
    siblings.sort();
    found.extend(siblings);
    let mut seen = BTreeSet::new();
    found
        .into_iter()
        .filter(|(path, _)| crate::watch::reading(Subject::Folder(path), || path.is_dir()))
        .map(|(path, name)| {
            let path = canonical(path);
            let sibling = name.is_some();
            let name = name.unwrap_or_else(|| file_name(&path));
            Found {
                path,
                name,
                sibling,
            }
        })
        .filter(|found| seen.insert(crate::wire::home_key(&found.path)))
        .collect()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The listed homes whose directory does not exist yet, by their spelling.
pub fn pending(homes: &[Home]) -> Vec<PathBuf> {
    homes
        .iter()
        .filter(|home| !crate::watch::reading(Subject::Folder(&home.path), || home.path.is_dir()))
        .map(|home| home.path.clone())
        .collect()
}

/// Resolve the `pending` homes whose directory exists now. A listed home is
/// resolved once, at the first cycle in which its directory exists, and
/// keeps that path and ID until TTAM exits; one that existed at start was
/// resolved when it was loaded. At that moment, and only then, it becomes
/// one home with a listed home it resolves to: the first in the list keeps
/// its place and label, configured before found. A home that exists is never
/// resolved again, so a link retargeted or a home moved while running is not
/// followed.
pub fn settle(homes: &mut Vec<Home>, pending: &mut Vec<PathBuf>, looks: &mut Looks) {
    pending.retain(|spelled| {
        let Some(at) = homes.iter().position(|home| home.path == *spelled) else {
            return false;
        };
        if looks.presence(spelled) != Presence::There {
            return true;
        }
        let resolved = canonical(spelled.clone());
        let key = crate::wire::home_key(&resolved);
        let same = homes
            .iter()
            .enumerate()
            .position(|(n, home)| n != at && crate::wire::home_key(&home.path) == key);
        match same {
            Some(other) => {
                let (first, second) = (at.min(other), at.max(other));
                homes[first].path = resolved;
                homes[first].origin = homes[first].origin.min(homes[second].origin);
                homes.remove(second);
            }
            None => homes[at].path = resolved,
        }
        false
    });
}

/// A coverage note for each of `provider`'s listed homes whose directory is
/// not there now, so it follows the home as it appears or goes. Its source
/// names the provider, as two providers may list homes of one label.
pub fn absent(provider: Provider, homes: &[Home], looks: &mut Looks) -> Vec<Diagnostic> {
    homes
        .iter()
        .filter_map(|home| {
            let source = format!("{}:{}", provider.id(), home.label);
            match looks.presence(&home.path) {
                Presence::There => None,
                Presence::Gone => Some(Diagnostic::info(source, "Home directory is not present.")),
                Presence::Unknown => Some(Diagnostic::warning(source, NOT_LOOKED_AT)),
            }
        })
        .collect()
}

/// What a pass does with a home whose presence is [`Presence::Unknown`].
pub const NOT_LOOKED_AT: &str = "This home's directory could not be looked at, so its sessions and account are not read this time.";

/// A provider's listed homes as one pass sees them. A home that is gone is
/// in neither list.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PassHomes {
    /// The homes whose directory is there, which the pass reads.
    pub read: Vec<Home>,
    /// The homes whose directory could not be looked at. The pass does not
    /// read them, so what was last seen in them is neither confirmed nor
    /// ended.
    pub unknown: Vec<Home>,
}

impl PassHomes {
    pub fn of(homes: &[Home], looks: &mut Looks) -> Self {
        let mut pass = Self::default();
        for home in homes {
            match looks.presence(&home.path) {
                Presence::There => pass.read.push(home.clone()),
                Presence::Unknown => pass.unknown.push(home.clone()),
                Presence::Gone => {}
            }
        }
        pass
    }
}

/// What TTAM can tell of a home's directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    There,
    /// Nothing, or no directory, at its path, while the folder that should
    /// hold it is there: a directory, or a file that cannot hold one.
    Gone,
    /// The home or the folder that holds it could not be looked at. A share
    /// that stopped answering, a drive that is gone and a parent without
    /// search permission all fail like a deleted folder.
    Unknown,
}

impl Presence {
    /// As the JSON `homes[].present` says it: `None` when it cannot be told.
    pub fn known(self) -> Option<bool> {
        match self {
            Self::There => Some(true),
            Self::Gone => Some(false),
            Self::Unknown => None,
        }
    }
}

/// What one look at a path gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Look {
    Directory,
    Other,
    Absent,
    Failed,
}

fn look(path: &Path) -> Look {
    match crate::watch::reading(Subject::Folder(path), || fs::metadata(path)) {
        Ok(metadata) if metadata.is_dir() => Look::Directory,
        Ok(_) => Look::Other,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Look::Absent
        }
        Err(_) => Look::Failed,
    }
}

/// The looks of one pass at homes and the folders that hold them. Each path
/// is looked at once a pass, so a share that stops answering is asked once
/// and every part of the pass gets the same answer.
#[derive(Debug, Default)]
pub struct Looks(HashMap<Vec<u8>, Look>);

impl Looks {
    fn look(&mut self, path: &Path) -> Look {
        *self
            .0
            .entry(crate::wire::home_key(path))
            .or_insert_with(|| look(path))
    }

    /// Whether the home at `path` is there, gone or cannot be told.
    pub fn presence(&mut self, path: &Path) -> Presence {
        match self.look(path) {
            Look::Directory => Presence::There,
            // Whatever its parent shows, this cannot be told.
            Look::Failed => Presence::Unknown,
            own => decide(own, path.parent().map(|parent| self.look(parent))),
        }
    }
}

/// A home that could be looked at and is no directory is gone only when the
/// folder that should hold it could be looked at and is there: a missing
/// drive or share reports its paths as not found too.
fn decide(own: Look, parent: Option<Look>) -> Presence {
    match (own, parent) {
        (Look::Directory, _) => Presence::There,
        (Look::Absent | Look::Other, Some(Look::Directory | Look::Other)) => Presence::Gone,
        _ => Presence::Unknown,
    }
}

/// The homes that `provider`'s processes in a scan use, by the key home IDs
/// derive from, when the scan tells every one: `None` when it may have
/// missed a process, lists one whose provider cannot be told (see
/// [`crate::platform::classified`]), or one of the provider's whose home is
/// unknown or did not resolve, as its files may be in any listed home. Such
/// a pass proves no home unused, so a home does not leave and come back
/// with one partial scan.
pub fn in_use(
    provider: Provider,
    processes: &[ProcessInfo],
    missed: &Missed,
) -> Option<BTreeSet<Vec<u8>>> {
    if missed.any() {
        return None;
    }
    let mut used = BTreeSet::new();
    for process in processes {
        if !crate::platform::classified(process) {
            return None;
        }
        if provider_for_process(process) == Some(provider) {
            let Some(ProcessHome::Resolved(home)) = &process.provider_home else {
                return None;
            };
            used.insert(crate::wire::home_key(home));
        }
    }
    Some(used)
}

/// Take out the homes that are no longer listed: a found home whose
/// directory is [`Presence::Gone`], and a home found from a process that
/// [`in_use`] says no process uses, also when its directory cannot be looked
/// at: a temporary home deleted with the folder that held it looks so. Any
/// other home whose presence cannot be told stays.
pub fn prune(
    homes: &mut Vec<Home>,
    in_use: Option<&BTreeSet<Vec<u8>>>,
    looks: &mut Looks,
) -> Vec<Home> {
    homes
        .extract_if(.., |home| match (home.origin, looks.presence(&home.path)) {
            (Origin::Named, _) | (Origin::Sibling, Presence::There | Presence::Unknown) => false,
            (_, Presence::Gone) => true,
            (Origin::Process, Presence::There | Presence::Unknown) => {
                in_use.is_some_and(|used| !used.contains(&crate::wire::home_key(&home.path)))
            }
        })
        .collect()
}

/// Whether `path`, as homes are recorded, is the provider's default home.
pub fn is_default_home(provider: Provider, path: &Path, user_home: &Path) -> bool {
    crate::wire::home_key(&canonical(default_home(provider, user_home)))
        == crate::wire::home_key(path)
}

/// Whether `homes` lists the home at `path`, by the key home IDs derive
/// from. A listed home that exists carries its resolved path, as does a
/// process's home that exists.
pub fn listed(homes: &[Home], path: &Path) -> bool {
    let key = crate::wire::home_key(path);
    homes
        .iter()
        .any(|home| crate::wire::home_key(&home.path) == key)
}

/// A label for a found home: its name without leading dots, in the label
/// alphabet, and apart from every other label (see [`Provider::label_key`]).
/// A label that reads as the provider's default is kept for the default
/// home, so two accounts never both show as the product alone.
fn label_for(provider: Provider, name: &str, default: bool, homes: &[Home]) -> String {
    let mut base: String = name
        .trim_start_matches('.')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .take(LABEL_MAX - 4)
        .collect();
    if base.is_empty() {
        base = provider.id().into();
    }
    let free = |label: &str| {
        let key = provider.label_key(label);
        (default || key.is_some())
            && !homes
                .iter()
                .any(|home| provider.label_key(&home.label) == key)
    };
    if free(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|label| free(label))
        .expect("fewer homes than numbers")
}

/// The outcome of [`add`].
#[derive(Debug, PartialEq)]
pub enum Added {
    Added(Home),
    /// A home at this path is listed already.
    Listed,
    /// [`HOMES_MAX`] homes are listed.
    Full,
    /// It is outside the folder a test build is bounded to.
    Outside,
}

/// The one way a home enters a list. A test build bounded to a folder
/// ([`crate::test_support::HOMES`]) lists no home outside it, whatever found
/// or named it.
pub(crate) fn enter(homes: &mut Vec<Home>, home: Home) -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if !crate::test_support::admitted(&home.path) {
        return false;
    }
    homes.push(home);
    true
}

/// Add a home found without configuration at `path`, labelled after `name`
/// or else its directory, unless it is listed. It has `origin`, unless it
/// is the default home, which is [`Origin::Named`].
pub fn add(
    provider: Provider,
    homes: &mut Vec<Home>,
    path: PathBuf,
    name: Option<&str>,
    user_home: Option<&Path>,
    origin: Origin,
) -> Added {
    if listed(homes, &path) {
        return Added::Listed;
    }
    if homes.len() >= HOMES_MAX {
        return Added::Full;
    }
    let default = user_home.is_some_and(|user| is_default_home(provider, &path, user));
    let home = Home {
        label: label_for(
            provider,
            &name.map_or_else(|| file_name(&path), str::to_owned),
            default,
            homes,
        ),
        path,
        origin: if default { Origin::Named } else { origin },
    };
    if !enter(homes, home.clone()) {
        return Added::Outside;
    }
    Added::Added(home)
}

/// What [`adopt`] changed and found.
#[derive(Debug, Default)]
pub struct Adopted {
    /// Homes added to the lists.
    pub added: Vec<(Provider, Home)>,
    /// Provider processes whose home is unknown or not collected.
    pub diagnostics: Vec<Diagnostic>,
}

/// The system's temporary folders, canonical, beneath which a process alone
/// adds no home (see [`adopt`]): TTAM's own, and the shared ones another
/// process's `TMPDIR` may name, such as `/private/tmp` while TTAM's own is
/// beneath `/private/var/folders` on macOS.
pub fn temp_roots() -> Vec<PathBuf> {
    let mut roots = vec![std::env::temp_dir()];
    if cfg!(unix) {
        roots.extend(["/tmp", "/var/tmp"].map(PathBuf::from));
    }
    if cfg!(target_os = "macos") {
        roots.push("/var/folders".into());
    }
    roots.into_iter().map(canonical).collect()
}

/// Add process-discovered homes outside `temp_roots`, canonical, which are
/// [`temp_roots`] but in tests.
pub fn adopt(
    homes: &mut PerProvider<Vec<Home>>,
    processes: &[ProcessInfo],
    user_home: Option<&Path>,
    temp_roots: &[PathBuf],
    looks: &mut Looks,
) -> Adopted {
    let cwd = std::env::current_dir().ok();
    let selected = PerProvider::from_fn(|provider| {
        let own = own_variable(provider)?;
        process_home(provider, Some(&own), cwd.as_deref(), user_home)
    });
    adopt_outside_temp(homes, processes, user_home, temp_roots, &selected, looks)
}

/// `selected` is the home TTAM's own environment selects, which a process
/// may create after TTAM started: it is named, never found, and taken also
/// in the temporary folder.
fn adopt_outside_temp(
    homes: &mut PerProvider<Vec<Home>>,
    processes: &[ProcessInfo],
    user_home: Option<&Path>,
    temp_roots: &[PathBuf],
    selected: &PerProvider<Option<PathBuf>>,
    looks: &mut Looks,
) -> Adopted {
    let mut adopted = Adopted::default();
    let temp_keys: Vec<Vec<u8>> = temp_roots
        .iter()
        .map(|root| crate::wire::home_key(root))
        .collect();
    for (provider, homes) in homes.iter_mut() {
        let selected = selected[provider]
            .clone()
            .map(|path| crate::wire::home_key(&canonical(path)));
        let mut unknown = 0;
        let mut missed = BTreeSet::new();
        for process in processes
            .iter()
            .filter(|process| provider_for_process(process) == Some(provider))
        {
            let Some(path) = process.provider_home.as_ref().map(ProcessHome::path) else {
                unknown += 1;
                continue;
            };
            if listed(homes, path) {
                continue;
            }
            let named = selected.as_ref() == Some(&crate::wire::home_key(path));
            // Test and diagnostic processes point the real provider CLI at disposable
            // homes. A process alone cannot turn one into a monitored account.
            if !named
                && path
                    .ancestors()
                    .any(|p| temp_keys.contains(&crate::wire::home_key(p)))
            {
                continue;
            }
            let shown = crate::wire::display_path(path);
            match looks.presence(path) {
                Presence::There => {}
                Presence::Gone => {
                    missed.insert(format!("{shown}, which is not a directory"));
                    continue;
                }
                Presence::Unknown => {
                    missed.insert(format!("{shown}, which could not be looked at"));
                    continue;
                }
            }
            // Its one home is found without a process, and another would
            // show the same sign-in again.
            if !provider.spec().takes_homes() {
                missed.insert(shown);
                continue;
            }
            let origin = if named {
                Origin::Named
            } else {
                Origin::Process
            };
            match add(provider, homes, path.to_path_buf(), None, user_home, origin) {
                Added::Added(home) => adopted.added.push((provider, home)),
                Added::Listed | Added::Outside => {}
                Added::Full => {
                    missed.insert(format!("{shown}, beyond the {HOMES_MAX} homes collected"));
                }
            }
        }
        let name = provider.spec().product;
        if unknown > 0 {
            adopted.diagnostics.push(Diagnostic::info(
                "homes",
                format!(
                    "The environment of {unknown} {name} process{} could not be read, so {} home is unknown. A home that was not found otherwise is not collected; add it with {}.",
                    if unknown == 1 { "" } else { "es" },
                    if unknown == 1 { "its" } else { "their" },
                    how_to_add(provider),
                ),
            ));
        }
        for home in missed {
            adopted.diagnostics.push(Diagnostic::warning(
                "homes",
                format!("A running {name} process uses the home {home}. It is not collected."),
            ));
        }
    }
    adopted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ProcessKey;

    /// Discovery looks at a folder with several answers: whether it is a
    /// folder, then each file that marks a home. The answers move the pass,
    /// so answers that each take nearly the limit never read as a stall of
    /// the folder.
    #[test]
    fn the_answers_of_a_look_at_a_folder_move_the_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let watch = crate::watch::Watch::new();
        let _watched = watch.install();
        let before = watch.moves();
        assert!(!looks_like_home(Provider::Codex, tmp.path()));
        // More than entering and leaving the folder's mark.
        assert!(watch.moves() - before > 2);
    }

    fn mkdir(path: &Path) -> PathBuf {
        fs::create_dir_all(path).unwrap();
        fs::canonicalize(path).unwrap()
    }

    fn touch(path: &Path) {
        fs::write(path, "").unwrap();
    }

    fn paths(found: Vec<Found>) -> Vec<PathBuf> {
        found.into_iter().map(|found| found.path).collect()
    }

    #[test]
    fn discovery_finds_defaults_the_own_environment_and_siblings_that_look_like_homes() {
        let tmp = tempfile::tempdir().unwrap();
        let user = mkdir(&tmp.path().join("user"));
        let claude = mkdir(&user.join(".claude"));
        // The default home's account file is beside it, named with the word.
        touch(&user.join(".claude.json"));
        let second = mkdir(&user.join(".claude-2"));
        touch(&second.join(".claude.json"));
        let mine = mkdir(&user.join(".my_claude"));
        touch(&mine.join(".claude.json"));
        // A backup of the default home, other tools' folders and a file.
        mkdir(&user.join(".claude-backup").join("projects"));
        mkdir(&user.join(".claude-router").join("logs"));
        mkdir(&user.join(".router-claude"));
        touch(&user.join(".claude-file"));
        // Not in the user home's dot folders.
        touch(&mkdir(&user.join("claude-work")).join(".claude.json"));
        // Two providers' words: a home of the one whose files it holds.
        let both = mkdir(&user.join(".claude-codex"));
        touch(&both.join(".claude.json"));
        let elsewhere = mkdir(&tmp.path().join("elsewhere").join("work"));
        assert_eq!(
            paths(discover(
                Provider::Claude,
                &user,
                Some(elsewhere.as_os_str())
            )),
            [
                claude.clone(),
                elsewhere.clone(),
                second.clone(),
                both.clone(),
                mine.clone()
            ]
        );
        // Unset, empty or naming a missing directory: nothing more.
        for own in [
            None,
            Some(OsStr::new("")),
            Some(OsStr::new("/missing/ttam-test")),
        ] {
            assert_eq!(
                paths(discover(Provider::Claude, &user, own)),
                [claude.clone(), second.clone(), both.clone(), mine.clone()]
            );
        }

        mkdir(&user.join(".codex-cache"));
        touch(&user.join(".codexrc"));
        // No default home: only what exists.
        assert!(discover(Provider::Codex, &user, None).is_empty());
        let codex = mkdir(&user.join(".codex"));
        touch(&codex.join("config.toml"));
        let found = |name: &str, marker: &str| {
            let dir = mkdir(&user.join(name));
            touch(&dir.join(marker));
            dir
        };
        let siblings = [
            mkdir(&user.join(".codex-old").join("sessions"))
                .parent()
                .unwrap()
                .to_path_buf(),
            found(".codex-work", "installation_id"),
            found(".codex.work", "config.toml"),
            found(".codex2", "config.toml"),
            found(".codex_default", "config.toml"),
            found(".work-codex-2", "installation_id"),
        ];
        let found = discover(Provider::Codex, &user, None);
        assert_eq!(found[0].path, codex);
        assert!(!found[0].sibling);
        assert!(found[1..].iter().all(|found| found.sibling));
        assert_eq!(paths(found[1..].to_vec()), siblings);
        let mut homes = Vec::new();
        for found in found {
            add(
                Provider::Codex,
                &mut homes,
                found.path,
                Some(&found.name),
                Some(&user),
                Origin::Sibling,
            );
        }
        let labels: Vec<_> = homes.iter().map(|home| home.label.as_str()).collect();
        // A label that reads as the default stays with the default home.
        assert_eq!(
            labels,
            [
                "codex",
                "codex-old",
                "codex-work",
                "codex.work",
                "codex2",
                "codex_default-2",
                "work-codex-2"
            ]
        );
    }

    #[test]
    fn antigravitys_default_home_is_nested_and_has_no_siblings() {
        let tmp = tempfile::tempdir().unwrap();
        let user = mkdir(&tmp.path().join("user"));
        assert!(discover(Provider::Antigravity, &user, None).is_empty());
        let default = mkdir(&user.join(".gemini").join("antigravity-cli"));
        // Not a home of its own: a directory beside it that would look like
        // one, and another tool's folder in `~/.gemini`.
        let beside = mkdir(&user.join(".gemini").join("antigravity-cli-old"));
        touch(&beside.join("conversation_summaries.db"));
        mkdir(&beside.join("conversations"));
        mkdir(&user.join(".gemini").join("antigravity"));
        let found = discover(Provider::Antigravity, &user, None);
        assert_eq!(paths(found.clone()), std::slice::from_ref(&default));
        let mut homes = Vec::new();
        let Added::Added(home) = add(
            Provider::Antigravity,
            &mut homes,
            found[0].path.clone(),
            Some(&found[0].name),
            Some(&user),
            Origin::Named,
        ) else {
            panic!("not added");
        };
        // The label reads as the default home, which is named after the
        // provider alone.
        assert_eq!(home.label, "antigravity-cli");
        assert!(Provider::Antigravity.is_default_label(&home.label));
    }

    #[test]
    fn grok_homes_are_the_default_the_variable_and_siblings_that_look_like_one() {
        let tmp = tempfile::tempdir().unwrap();
        let user = mkdir(&tmp.path().join("user"));
        assert!(discover(Provider::Grok, &user, None).is_empty());
        let default = mkdir(&user.join(".grok"));
        let work = mkdir(&user.join(".grok-work"));
        touch(&work.join("auth.json"));
        let lab = mkdir(&user.join(".grok_lab").join("sessions"))
            .parent()
            .unwrap()
            .to_path_buf();
        let mine = mkdir(&user.join(".my-grok"));
        touch(&mine.join("config.toml"));
        // Not a home: a folder with none of the CLI's files, and a file.
        mkdir(&user.join(".grok-cache"));
        touch(&user.join(".grok2"));
        let elsewhere = mkdir(&tmp.path().join("elsewhere"));
        assert_eq!(
            paths(discover(Provider::Grok, &user, Some(elsewhere.as_os_str()))),
            [default, elsewhere, work, lab, mine]
        );
    }

    #[test]
    fn cursors_one_home_is_the_folder_the_cli_shares_with_the_ide_once_the_cli_used_it() {
        let tmp = tempfile::tempdir().unwrap();
        let user = mkdir(&tmp.path().join("user"));
        assert!(discover(Provider::Cursor, &user, None).is_empty());
        // The IDE's own files only.
        let default = mkdir(&user.join(".cursor"));
        mkdir(&default.join("extensions"));
        touch(&default.join("argv.json"));
        touch(&default.join("ide_state.json"));
        assert!(discover(Provider::Cursor, &user, None).is_empty());
        // A folder beside it that would look like one is no home of its own.
        let beside = mkdir(&user.join(".cursor-old"));
        touch(&beside.join("cli-config.json"));
        for marker in ["cli-config.json", "chats"] {
            if marker == "chats" {
                fs::remove_file(default.join("cli-config.json")).unwrap();
                mkdir(&default.join(marker));
            } else {
                touch(&default.join(marker));
            }
            assert_eq!(
                paths(discover(Provider::Cursor, &user, None)),
                std::slice::from_ref(&default),
                "{marker}"
            );
        }
    }

    #[test]
    fn labels_come_from_the_directory_and_stay_unique() {
        let tmp = tempfile::tempdir().unwrap();
        let user = mkdir(&tmp.path().join("user"));
        let mut homes = vec![Home {
            label: "work".into(),
            path: tmp.path().join("configured"),
            origin: Origin::Named,
        }];
        let mut add_dir = |path: PathBuf| match add(
            Provider::Claude,
            &mut homes,
            mkdir(&path),
            None,
            Some(&user),
            Origin::Named,
        ) {
            Added::Added(home) => home.label,
            other => panic!("{other:?}"),
        };
        assert_eq!(add_dir(user.join(".claude")), "claude");
        assert_eq!(add_dir(user.join(".claude-2")), "claude-2");
        // Another `.claude` elsewhere does not read as the default.
        assert_eq!(
            add_dir(tmp.path().join("other").join(".claude")),
            "claude-3"
        );
        assert_eq!(
            add_dir(tmp.path().join("x").join("claude-code")),
            "claude-code-2"
        );
        assert_eq!(add_dir(tmp.path().join("y").join("work")), "work-2");
        assert_eq!(
            add_dir(tmp.path().join("z").join("Team Account")),
            "Team-Account"
        );
        // The same path again, also spelled differently, is listed once.
        assert_eq!(
            add(
                Provider::Claude,
                &mut homes,
                user.join(".claude-2"),
                None,
                Some(&user),
                Origin::Named
            ),
            Added::Listed
        );
        assert_eq!(homes.len(), 7);
    }

    #[test]
    fn at_most_the_cap_is_added() {
        let tmp = tempfile::tempdir().unwrap();
        let mut homes = Vec::new();
        for n in 0..HOMES_MAX {
            let added = add(
                Provider::Codex,
                &mut homes,
                tmp.path().join(format!("h{n}")),
                None,
                None,
                Origin::Named,
            );
            assert!(matches!(added, Added::Added(_)));
        }
        assert_eq!(
            add(
                Provider::Codex,
                &mut homes,
                tmp.path().join("one-more"),
                None,
                None,
                Origin::Named
            ),
            Added::Full
        );
    }

    fn process(executable: &str, home: Option<PathBuf>) -> ProcessInfo {
        ProcessInfo {
            key: ProcessKey {
                pid: 4242,
                started: 1,
            },
            parent_pid: None,
            launcher: None,
            executable: PathBuf::from(executable),
            args: vec![],
            cwd: None,
            started_at_ms: 1,
            start_uncertainty_ms: 0,
            cpu_percent: None,
            rss_bytes: 1,
            suspended: false,
            provider_home: home.map(ProcessHome::Resolved),
        }
    }

    /// A directory link, or `false` where this system does not allow one. On
    /// Windows a junction, which needs no privilege, when a symbolic link is
    /// not allowed.
    fn link_dir(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_dir(target, link).is_ok()
                || std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(link)
                    .arg(target)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success())
        }
    }

    #[test]
    fn a_linked_sibling_is_found_once_under_its_own_name() {
        let tmp = tempfile::tempdir().unwrap();
        let user = mkdir(&tmp.path().join("user"));
        let codex = mkdir(&user.join(".codex"));
        let real = mkdir(&tmp.path().join("elsewhere").join("work"));
        touch(&real.join("installation_id"));
        touch(&codex.join("config.toml"));
        if !link_dir(&real, &user.join(".work-codex"))
            || !link_dir(&codex, &user.join(".codex.alias"))
        {
            eprintln!("skipped: directory links are not allowed here");
            return;
        }
        // A link to a directory that is no home, and a dangling link.
        let plain = mkdir(&tmp.path().join("plain"));
        assert!(link_dir(&plain, &user.join(".plain-codex")));
        assert!(link_dir(&tmp.path().join("gone"), &user.join(".codex2")));
        let found = discover(Provider::Codex, &user, None);
        assert_eq!(
            found,
            [
                Found {
                    path: codex,
                    name: ".codex".into(),
                    sibling: false,
                },
                Found {
                    path: real.clone(),
                    name: ".work-codex".into(),
                    sibling: true,
                },
            ]
        );
        let mut homes = Vec::new();
        for found in found {
            add(
                Provider::Codex,
                &mut homes,
                found.path,
                Some(&found.name),
                Some(&user),
                if found.sibling {
                    Origin::Sibling
                } else {
                    Origin::Named
                },
            );
        }
        assert_eq!(homes[1].label, "work-codex");
        assert_eq!(homes[1].path, real);
    }

    #[test]
    fn a_missing_home_is_resolved_once_when_it_appears_and_then_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let user = mkdir(&tmp.path().join("user"));
        // Configured while missing, so its spelling was kept.
        let configured = tmp.path().join("accounts").join("team");
        let mut claude = vec![Home {
            label: "team".into(),
            path: configured.clone(),
            origin: Origin::Named,
        }];
        let mut pending = pending(&claude);
        settle(&mut claude, &mut pending, &mut Looks::default());
        assert_eq!(claude[0].path, configured);
        let real = mkdir(&tmp.path().join("storage").join("team"));
        fs::create_dir_all(configured.parent().unwrap()).unwrap();
        if !link_dir(&real, &configured) {
            eprintln!("skipped: directory links are not allowed here");
            return;
        }
        // Once it exists, the home is its resolved path, and a process in it
        // adds nothing.
        settle(&mut claude, &mut pending, &mut Looks::default());
        let settled = vec![Home {
            label: "team".into(),
            path: real.clone(),
            origin: Origin::Named,
        }];
        assert_eq!(claude, settled);
        assert!(pending.is_empty());
        let process = process("/tools/claude", Some(real.clone()));
        let mut homes = PerProvider::default();
        homes[Provider::Claude] = claude;
        let adopted = adopt(
            &mut homes,
            &[process],
            Some(&user),
            &temp_roots(),
            &mut Looks::default(),
        );
        assert!(adopted.added.is_empty(), "{:?}", adopted.added);
        assert!(adopted.diagnostics.is_empty());
        let mut claude = homes[Provider::Claude].clone();
        // A link retargeted while running is not followed.
        let elsewhere = mkdir(&tmp.path().join("elsewhere"));
        fs::remove_dir(&configured)
            .or_else(|_| fs::remove_file(&configured))
            .unwrap();
        assert!(link_dir(&elsewhere, &configured));
        settle(&mut claude, &mut pending, &mut Looks::default());
        assert_eq!(claude, settled);
    }

    #[test]
    fn two_listed_homes_that_become_one_are_one_home_under_the_first_label() {
        let tmp = tempfile::tempdir().unwrap();
        // A configured home missing at start, and a found one.
        let configured = tmp.path().join("accounts").join("team");
        let found = mkdir(&tmp.path().join("user").join(".claude-team"));
        let mut homes = vec![
            Home {
                label: "team".into(),
                path: configured.clone(),
                origin: Origin::Named,
            },
            Home {
                label: "claude-team".into(),
                path: found.clone(),
                origin: Origin::Sibling,
            },
        ];
        let mut pending = pending(&homes);
        let before = homes.clone();
        settle(&mut homes, &mut pending, &mut Looks::default());
        assert_eq!(homes, before);
        // The configured path appears as a link to the found home.
        fs::create_dir_all(configured.parent().unwrap()).unwrap();
        if !link_dir(&found, &configured) {
            eprintln!("skipped: directory links are not allowed here");
            return;
        }
        // One home: the found one, by its resolved path and ID, under the
        // configured label, and named, so it stays when its directory goes.
        settle(&mut homes, &mut pending, &mut Looks::default());
        let one = [Home {
            label: "team".into(),
            path: found.clone(),
            origin: Origin::Named,
        }];
        assert_eq!(homes, one);
        fs::remove_dir(&found).unwrap();
        prune(&mut homes, None, &mut Looks::default());
        assert_eq!(homes, one);
    }

    #[test]
    fn running_processes_add_their_homes_and_unknown_ones_are_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let temp_dir = mkdir(&tmp.path().join("scratch"));
        let user = mkdir(&tmp.path().join("user"));
        let listed_home = mkdir(&user.join(".claude"));
        let other = mkdir(&tmp.path().join("accounts").join("team"));
        let mut homes = PerProvider::default();
        homes[Provider::Claude] = vec![Home {
            label: "claude".into(),
            path: listed_home.clone(),
            origin: Origin::Named,
        }];
        let exe = "/tools/claude";
        let processes = [
            process(exe, Some(listed_home)),
            process(exe, Some(other.clone())),
            process(exe, Some(other.clone())),
            process(exe, Some(tmp.path().join("gone"))),
            process(exe, None),
            // Not a provider process: its home is never looked at.
            process("/usr/bin/sleep", Some(tmp.path().join("sleep"))),
        ];
        let adopted = adopt_outside_temp(
            &mut homes,
            &processes,
            Some(&user),
            std::slice::from_ref(&temp_dir),
            &PerProvider::default(),
            &mut Looks::default(),
        );
        assert_eq!(
            adopted.added,
            [(
                Provider::Claude,
                Home {
                    label: "team".into(),
                    path: other,
                    origin: Origin::Process,
                }
            )]
        );
        assert_eq!(homes[Provider::Claude].len(), 2);
        assert!(homes[Provider::Codex].is_empty());
        let messages: Vec<&str> = adopted
            .diagnostics
            .iter()
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(
            messages[0].starts_with("The environment of 1 Claude Code process could not be read")
                && messages[0]
                    .ends_with("add it with --home claude:LABEL=PATH or homes in [claude]."),
            "{messages:?}"
        );
        assert!(
            messages[1].contains("which is not a directory"),
            "{messages:?}"
        );
        // A second pass adds nothing new.
        let again = adopt_outside_temp(
            &mut homes,
            &processes,
            Some(&user),
            std::slice::from_ref(&temp_dir),
            &PerProvider::default(),
            &mut Looks::default(),
        );
        assert!(again.added.is_empty());
    }

    #[test]
    fn a_found_home_goes_with_its_directory_and_is_found_again_when_used() {
        let tmp = tempfile::tempdir().unwrap();
        let temp_dir = mkdir(&tmp.path().join("scratch"));
        let user = mkdir(&tmp.path().join("user"));
        let configured = Home {
            label: "work".into(),
            path: mkdir(&tmp.path().join("work")),
            origin: Origin::Named,
        };
        let default = mkdir(&user.join(".claude"));
        let other = mkdir(&tmp.path().join("accounts").join("team"));
        let mut homes = PerProvider::default();
        homes[Provider::Claude] = vec![configured.clone()];
        let processes = [
            process("/tools/claude", Some(default.clone())),
            process("/tools/claude", Some(other.clone())),
        ];
        adopt_outside_temp(
            &mut homes,
            &processes,
            Some(&user),
            std::slice::from_ref(&temp_dir),
            &PerProvider::default(),
            &mut Looks::default(),
        );
        let before = homes[Provider::Claude].clone();
        assert_eq!(before.len(), 3, "{before:?}");
        for path in [&configured.path, &default, &other] {
            fs::remove_dir(path).unwrap();
        }
        // The user named the configured and the default home.
        prune(&mut homes[Provider::Claude], None, &mut Looks::default());
        assert_eq!(homes[Provider::Claude], before[..2]);
        let adopted = adopt_outside_temp(
            &mut homes,
            &processes,
            Some(&user),
            std::slice::from_ref(&temp_dir),
            &PerProvider::default(),
            &mut Looks::default(),
        );
        assert!(adopted.added.is_empty());
        assert!(
            adopted.diagnostics[0]
                .message
                .contains("which is not a directory"),
            "{:?}",
            adopted.diagnostics
        );
        mkdir(&other);
        prune(&mut homes[Provider::Claude], None, &mut Looks::default());
        adopt_outside_temp(
            &mut homes,
            &processes,
            Some(&user),
            std::slice::from_ref(&temp_dir),
            &PerProvider::default(),
            &mut Looks::default(),
        );
        assert_eq!(homes[Provider::Claude], before);
    }

    /// A file at the home's path, or at the folder that should hold it.
    #[test]
    fn a_found_home_that_a_file_replaced_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("file");
        touch(&file);
        for path in [file.clone(), file.join("found")] {
            let mut homes = vec![Home {
                label: "found".into(),
                path,
                origin: Origin::Sibling,
            }];
            let gone = prune(&mut homes, None, &mut Looks::default());
            assert!(homes.is_empty(), "{gone:?}");
            assert_eq!(gone.len(), 1);
        }
    }

    /// A pass asks each path once and keeps the answer.
    #[test]
    fn a_pass_sees_a_home_as_it_first_looked() {
        let tmp = tempfile::tempdir().unwrap();
        let home = mkdir(&tmp.path().join("home"));
        let mut looks = Looks::default();
        assert_eq!(looks.presence(&home), Presence::There);
        fs::remove_dir(&home).unwrap();
        assert_eq!(looks.presence(&home), Presence::There);
        assert_eq!(Looks::default().presence(&home), Presence::Gone);
    }

    /// The home's look and its parent's decide. A drive that is gone, a
    /// share that stopped answering and an unmounted parent's mount point
    /// that was removed report the home and its parent as not found; a parent
    /// without search permission fails the look at the home.
    #[test]
    fn a_home_is_gone_only_when_its_parent_could_be_looked_at() {
        use Look::*;
        let looks = [Directory, Other, Absent, Failed];
        for own in looks {
            for parent in looks.map(Some).into_iter().chain([None]) {
                let expected = match (own, parent) {
                    (Directory, _) => Presence::There,
                    (Other | Absent, Some(Directory | Other)) => Presence::Gone,
                    _ => Presence::Unknown,
                };
                assert_eq!(decide(own, parent), expected, "{own:?} in {parent:?}");
            }
        }
    }

    #[test]
    fn a_found_home_whose_parent_is_missing_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = mkdir(&tmp.path().join("share"));
        let home = Home {
            label: "found".into(),
            path: mkdir(&parent.join("found")),
            origin: Origin::Sibling,
        };
        assert_eq!(Looks::default().presence(&home.path), Presence::There);
        fs::remove_dir_all(&parent).unwrap();
        assert_eq!(Looks::default().presence(&home.path), Presence::Unknown);
        let mut homes = vec![home.clone()];
        prune(&mut homes, None, &mut Looks::default());
        assert_eq!(homes, [home]);
    }

    /// Also in the temporary folder, where a process alone adds no home.
    #[test]
    fn the_home_ttams_environment_selects_is_never_found() {
        let tmp = tempfile::tempdir().unwrap();
        let temp_dir = mkdir(&tmp.path().join("scratch"));
        let user = mkdir(&tmp.path().join("user"));
        for folder in [tmp.path().join("accounts"), temp_dir.clone()] {
            // Selected at start, before it exists.
            let spelled = folder.join("new");
            let mut selected = PerProvider::default();
            selected[Provider::Codex] = Some(spelled.clone());
            let mut homes = PerProvider::default();
            let made = mkdir(&spelled);
            let processes = [
                process("/tools/codex", Some(made.clone())),
                process("/tools/codex", Some(mkdir(&temp_dir.join("other")))),
            ];
            adopt_outside_temp(
                &mut homes,
                &processes,
                Some(&user),
                std::slice::from_ref(&temp_dir),
                &selected,
                &mut Looks::default(),
            );
            let listed = homes[Provider::Codex].clone();
            let expected = Home {
                label: "new".into(),
                path: made,
                origin: Origin::Named,
            };
            assert_eq!(listed, [expected], "{folder:?}");
            fs::remove_dir(&spelled).unwrap();
            prune(&mut homes[Provider::Codex], None, &mut Looks::default());
            assert_eq!(homes[Provider::Codex], listed);
        }
    }

    /// A home in a folder without search permission cannot be looked at, so
    /// it is not known to be gone. One in a folder that can be searched but
    /// not listed is looked at. A privileged user is denied neither.
    #[cfg(unix)]
    #[test]
    fn a_found_home_in_a_closed_folder_stays() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let parent = mkdir(&tmp.path().join("closed"));
        let home = Home {
            label: "found".into(),
            path: mkdir(&parent.join("found")),
            origin: Origin::Sibling,
        };
        let mode = |mode: u32| fs::set_permissions(&parent, fs::Permissions::from_mode(mode));
        let mut homes = vec![home.clone()];
        mode(0o000).unwrap();
        let denied = fs::metadata(&home.path).is_err();
        let mut looks = Looks::default();
        let closed = looks.presence(&home.path);
        prune(&mut homes, None, &mut looks);
        mode(0o700).unwrap();
        if denied {
            assert_eq!(closed, Presence::Unknown);
        }
        assert_eq!(homes, std::slice::from_ref(&home));
        fs::remove_dir(&home.path).unwrap();
        mode(0o100).unwrap();
        let mut looks = Looks::default();
        let searchable = looks.presence(&home.path);
        prune(&mut homes, None, &mut looks);
        mode(0o700).unwrap();
        assert_eq!(searchable, Presence::Gone);
        assert!(homes.is_empty());
    }

    #[test]
    fn scratch_homes_require_an_independent_selection_for_both_providers() {
        let tmp = tempfile::tempdir().unwrap();
        let temp_dir = mkdir(&tmp.path().join("scratch"));
        let selected = Home {
            label: "selected".into(),
            path: mkdir(&temp_dir.join("selected")),
            origin: Origin::Named,
        };
        let scratch = mkdir(&temp_dir.join("run").join(".claude"));
        let durable = mkdir(&tmp.path().join("scratch-accounts").join("team"));
        let mut homes = PerProvider::from_fn(|_| vec![selected.clone()]);
        let mut processes = vec![];
        for exe in ["/tools/claude", "/tools/codex", "/tools/agy", "/tools/grok"] {
            for path in [&scratch, &selected.path, &durable] {
                processes.push(process(exe, Some(path.clone())));
            }
        }
        let cursor = |home: &Path| ProcessInfo {
            args: vec![
                "node".into(),
                "/opt/cursor-agent/versions/2026.11.22-e9042b2/index.js".into(),
            ],
            ..process(
                "/opt/cursor-agent/versions/2026.11.22-e9042b2/node",
                Some(home.to_path_buf()),
            )
        };
        processes.push(cursor(&selected.path));
        processes.push(cursor(&durable));
        let adopted = adopt_outside_temp(
            &mut homes,
            &processes,
            None,
            std::slice::from_ref(&temp_dir),
            &PerProvider::default(),
            &mut Looks::default(),
        );
        // Cursor's one home takes no other: a CLI that keeps its chats
        // elsewhere is reported.
        let shown = crate::wire::display_path(&durable);
        assert_eq!(
            adopted
                .diagnostics
                .iter()
                .map(|d| d.message.as_str())
                .collect::<Vec<_>>(),
            [format!(
                "A running Cursor CLI process uses the home {shown}. It is not collected."
            )],
        );
        for (provider, homes) in homes {
            let mut expected = vec![selected.clone()];
            // A provider with one home takes no other.
            if provider.spec().takes_homes() {
                expected.push(Home {
                    label: "team".into(),
                    path: durable.clone(),
                    origin: Origin::Process,
                });
            }
            assert_eq!(homes, expected, "{provider:?}");
        }
    }

    /// Another process's `TMPDIR` may point at a shared temporary folder
    /// that TTAM's own is not beneath, as on macOS.
    #[test]
    fn a_process_adds_no_home_under_any_temporary_root() {
        #[cfg(unix)]
        {
            let roots = temp_roots();
            assert!(roots.contains(&canonical("/tmp".into())), "{roots:?}");
            #[cfg(target_os = "macos")]
            assert!(
                roots.contains(&canonical("/var/folders".into())),
                "{roots:?}"
            );
        }
        let tmp = tempfile::tempdir().unwrap();
        let own = mkdir(&tmp.path().join("own-temp"));
        let shared = mkdir(&tmp.path().join("shared-temp"));
        let durable = mkdir(&tmp.path().join("accounts").join("team"));
        let mut homes = PerProvider::default();
        let processes = [
            process("/tools/codex", Some(mkdir(&own.join("a")))),
            process("/tools/codex", Some(mkdir(&shared.join("run").join("b")))),
            process("/tools/codex", Some(durable.clone())),
        ];
        let adopted = adopt_outside_temp(
            &mut homes,
            &processes,
            None,
            &[own, shared],
            &PerProvider::default(),
            &mut Looks::default(),
        );
        assert!(adopted.diagnostics.is_empty(), "{:?}", adopted.diagnostics);
        assert_eq!(
            homes[Provider::Codex],
            [Home {
                label: "team".into(),
                path: durable,
                origin: Origin::Process,
            }]
        );
    }

    #[test]
    fn a_process_home_is_its_variable_or_the_default() {
        let tmp = tempfile::tempdir().unwrap();
        let user = mkdir(&tmp.path().join("user"));
        let default = mkdir(&user.join(".codex"));
        let cwd = mkdir(&tmp.path().join("cwd"));
        let named = mkdir(&cwd.join("home"));
        let home = |value: Option<&str>, cwd: Option<&Path>| {
            process_home(Provider::Codex, value.map(OsStr::new), cwd, Some(&user))
        };
        assert_eq!(home(None, None), Some(default.clone()));
        assert_eq!(home(Some(""), None), Some(default));
        assert_eq!(
            home(Some(named.to_str().unwrap()), None),
            Some(named.clone())
        );
        assert_eq!(home(Some("home"), Some(&cwd)), Some(named));
        assert_eq!(home(Some("home"), None), None);
        assert_eq!(process_home(Provider::Codex, None, None, None), None);
    }

    /// Only a scan that tells every process of the provider, and the home
    /// of each, says which homes are used.
    #[test]
    fn a_scan_tells_the_homes_in_use_only_when_it_saw_every_process_and_home() {
        let tmp = tempfile::tempdir().unwrap();
        let used = mkdir(&tmp.path().join("used"));
        let codex = process("/tools/codex", Some(used.clone()));
        let node = |args: &[&str]| ProcessInfo {
            args: args.iter().map(|arg| arg.to_string()).collect(),
            ..process("/usr/bin/node", None)
        };
        let mut cut = vec!["node"];
        cut.resize(crate::platform::MAX_ARGUMENTS, "--trace-warnings");
        let complete = Missed::default();
        let expected = BTreeSet::from([crate::wire::home_key(&used)]);
        assert_eq!(
            in_use(Provider::Codex, std::slice::from_ref(&codex), &complete),
            Some(expected.clone())
        );
        assert_eq!(
            in_use(Provider::Codex, &[], &complete),
            Some(BTreeSet::new())
        );
        // Another provider's process whose home is unknown says nothing of
        // Codex homes, nor does a process of no provider, such as a runtime
        // whose whole arguments name another script, or none.
        let others = [
            codex.clone(),
            process("/tools/claude", None),
            process("/usr/bin/sleep", None),
            node(&["node", "/srv/app/server.js"]),
            node(&["node"]),
        ];
        assert_eq!(in_use(Provider::Codex, &others, &complete), Some(expected));
        assert_eq!(in_use(Provider::Claude, &others, &complete), None);
        // A missed process, any process, a Codex process whose environment
        // could not be read or whose home did not resolve, and a process
        // whose provider cannot be told: its executable, or a runtime's
        // script, could not be read.
        let missed = Missed::Pids(BTreeSet::from([7]));
        let spelled = ProcessInfo {
            provider_home: Some(ProcessHome::Spelled(tmp.path().join("link"))),
            ..codex.clone()
        };
        for (processes, missed) in [
            (vec![codex.clone()], missed),
            (vec![codex.clone()], Missed::All),
            (
                vec![codex.clone(), process("/tools/codex", None)],
                complete.clone(),
            ),
            (vec![codex.clone(), spelled], complete.clone()),
            (vec![codex.clone(), process("", None)], complete.clone()),
            (vec![codex.clone(), node(&[])], complete.clone()),
            (vec![codex.clone(), node(&cut)], complete.clone()),
        ] {
            assert_eq!(
                in_use(Provider::Codex, &processes, &missed),
                None,
                "{processes:?} {missed:?}"
            );
        }
    }

    /// A process that reached a home through a link that is gone since
    /// names a path that resolves nowhere, while its files are still in the
    /// home: the pass proves no home unused.
    #[test]
    fn a_home_reached_through_a_link_that_is_gone_proves_no_home_unused() {
        let tmp = tempfile::tempdir().unwrap();
        let home = mkdir(&tmp.path().join("home"));
        let alias = tmp.path().join("alias");
        if !link_dir(&home, &alias) {
            eprintln!("skipped: directory links are not allowed here");
            return;
        }
        let codex = || ProcessInfo {
            provider_home: Some(resolve(alias.clone())),
            ..process("/tools/codex", None)
        };
        let complete = Missed::default();
        assert_eq!(
            in_use(Provider::Codex, &[codex()], &complete),
            Some(BTreeSet::from([crate::wire::home_key(&home)]))
        );
        fs::remove_dir(&alias)
            .or_else(|_| fs::remove_file(&alias))
            .unwrap();
        assert!(home.is_dir());
        let codex = codex();
        assert_eq!(
            codex.provider_home,
            Some(ProcessHome::Spelled(alias.clone()))
        );
        assert_eq!(in_use(Provider::Codex, &[codex], &complete), None);
    }

    /// A home found from a process goes once a pass proves no process uses
    /// it, also when its directory cannot be looked at, as a temporary home
    /// deleted with its folder. A pass that proves nothing keeps it, as every
    /// pass keeps a home that is not found from a process.
    #[test]
    fn a_home_found_from_a_process_goes_once_no_process_is_shown_to_use_it() {
        let tmp = tempfile::tempdir().unwrap();
        let home = |label: &str, origin| Home {
            label: label.into(),
            path: mkdir(&tmp.path().join(label)),
            origin,
        };
        let named = home("named", Origin::Named);
        let sibling = home("sibling", Origin::Sibling);
        let used = home("used", Origin::Process);
        let unused = home("unused", Origin::Process);
        let all = vec![named.clone(), sibling.clone(), used.clone(), unused.clone()];
        let in_use = BTreeSet::from([crate::wire::home_key(&used.path)]);
        let mut homes = all.clone();
        assert!(prune(&mut homes, None, &mut Looks::default()).is_empty());
        assert_eq!(homes, all);
        let gone = prune(&mut homes, Some(&in_use), &mut Looks::default());
        assert_eq!(gone, [unused]);
        assert_eq!(homes, [named, sibling, used]);
        // Deleted with the folder that held it, so it cannot be looked at:
        // kept while a process uses it or a pass proves nothing, gone once a
        // pass proves no process does. A sibling there stays.
        let parent = mkdir(&tmp.path().join("share"));
        let behind = home("share/behind", Origin::Process);
        let beside = home("share/beside", Origin::Sibling);
        fs::remove_dir_all(&parent).unwrap();
        let all = vec![behind.clone(), beside.clone()];
        let mut homes = all.clone();
        let used = BTreeSet::from([crate::wire::home_key(&behind.path)]);
        assert!(prune(&mut homes, Some(&used), &mut Looks::default()).is_empty());
        assert!(prune(&mut homes, None, &mut Looks::default()).is_empty());
        assert_eq!(homes, all);
        let gone = prune(&mut homes, Some(&BTreeSet::new()), &mut Looks::default());
        assert_eq!(gone, [behind]);
        assert_eq!(homes, [beside]);
    }
}
