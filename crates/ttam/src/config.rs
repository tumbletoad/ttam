mod edit;
mod layout;
mod parse;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail};
pub use edit::{SettingValue, edit_config_text};
pub use layout::{COLUMN_WIDTHS, LayoutSettings, Pane, Panes, SPACING};
use parse::{Parsed, parse_file};
use std::{
    fs,
    path::{Path, PathBuf},
};
use ttam_core::model::PerProvider;
use ttam_core::settings::{self, Env, Given, LiveQuery, Settings};

/// The settings file and the views' settings, around what collection reads.
#[derive(Debug, Clone)]
pub struct Config {
    pub settings: Settings,
    pub theme: String,
    /// Whether the live view rings the terminal's bell when a session starts
    /// to wait for you or fails.
    pub bell: bool,
    /// Pane visibility and layout of the live view.
    pub layout: LayoutSettings,
    /// The configuration file that was read, if one existed.
    pub loaded_from: Option<PathBuf>,
    /// Where a saved change goes: the file that was read, or the default
    /// path when none existed. `None` when settings must not be saved, as in
    /// the demo.
    pub save_path: Option<PathBuf>,
    /// Where the file came from and its text, for the settings page.
    pub file: ConfigFile,
}

/// How the configuration file was chosen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConfigOrigin {
    /// `~/.ttam/config.toml`.
    #[default]
    Default,
    /// Given with `--config`.
    Explicit,
}

/// The configuration file as the settings page starts from it.
#[derive(Clone, Debug, Default)]
pub struct ConfigFile {
    pub origin: ConfigOrigin,
    /// The text that was read. Empty when no file was read.
    pub text: String,
}

/// The largest configuration file that is read or written.
pub const CONFIG_MAX_BYTES: usize = 64 * 1024;

/// `~/.ttam/config.toml`.
pub fn default_config_path() -> Result<PathBuf> {
    Ok(settings::user_home()?.join(".ttam").join("config.toml"))
}

/// The configuration file to read, if any, and where saves go.
#[derive(Debug)]
struct Source {
    read: Option<PathBuf>,
    save: PathBuf,
    origin: ConfigOrigin,
}

/// `--config` wins over the default file.
fn config_source(explicit: Option<&Path>, default: &Path) -> Source {
    if let Some(path) = explicit {
        return Source {
            read: Some(path.to_path_buf()),
            save: path.to_path_buf(),
            origin: ConfigOrigin::Explicit,
        };
    }
    // Anything but a missing file is read, so a file that cannot be opened
    // is an error rather than silently skipped.
    let exists = |path: &Path| !matches!(fs::metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    Source {
        read: exists(default).then(|| default.to_path_buf()),
        save: default.to_path_buf(),
        origin: ConfigOrigin::Default,
    }
}

const TOO_LARGE: &str = "Config must be a regular file smaller than 64 KiB";

fn read_text(path: &Path) -> Result<String> {
    let meta = fs::metadata(path).context("Cannot open configuration file")?;
    if !meta.is_file() || meta.len() > CONFIG_MAX_BYTES as u64 {
        bail!(TOO_LARGE);
    }
    let mut text = String::new();
    fs::File::open(path)
        .and_then(|file| {
            use std::io::Read as _;
            file.take(CONFIG_MAX_BYTES as u64 + 1)
                .read_to_string(&mut text)
        })
        .context("Cannot read config file")?;
    if text.len() > CONFIG_MAX_BYTES {
        bail!(TOO_LARGE);
    }
    Ok(text)
}

impl Config {
    /// `settings` with the views' defaults, from no file and saved nowhere.
    pub fn unsaved(settings: Settings) -> Self {
        Self {
            settings,
            theme: "auto".into(),
            bell: false,
            layout: LayoutSettings::default(),
            loaded_from: None,
            save_path: None,
            file: ConfigFile::default(),
        }
    }
    /// Load the configuration with the `--home` and `--binary` values
    /// `given`.
    pub fn load(file: Option<&Path>, given: &Given, seconds: Option<f64>) -> Result<Self> {
        ttam_core::watch::reading(ttam_core::watch::Subject::Config, || {
            let source = config_source(file, &default_config_path()?);
            Self::load_from(source, &Env::current()?, given, seconds)
        })
    }
    fn load_from(source: Source, env: &Env, given: &Given, seconds: Option<f64>) -> Result<Self> {
        let text = match &source.read {
            Some(path) => read_text(path)?,
            None => String::new(),
        };
        let Parsed {
            theme,
            bell,
            layout,
            written,
        } = parse_file(&text)?;
        // The app reads the macOS keychain unless told not to. The core
        // leaves that choice to the program that hosts it.
        let keychain = written.keychain.unwrap_or(cfg!(target_os = "macos"));
        let mut settings = Settings::resolve(written, given, seconds, env)?;
        settings.keychain = keychain;
        Ok(Self {
            settings,
            theme: theme.unwrap_or_else(|| "auto".into()),
            bell,
            layout,
            loaded_from: source.read,
            save_path: Some(source.save),
            file: ConfigFile {
                origin: source.origin,
                text,
            },
        })
    }
}
/// The settings a configuration file holds, checked with the loader's rules.
/// Keys that are not set are `None`. The layout is resolved with its defaults,
/// so the default value is an empty file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FileSettings {
    pub theme: Option<String>,
    pub bell: bool,
    pub interval_seconds: Option<f64>,
    pub layout: LayoutSettings,
    pub live_usage: Option<bool>,
    pub keychain: Option<bool>,
    pub requests: Option<bool>,
    pub programs: Option<bool>,
    /// Each binary as written, not expanded, and each provider's own
    /// `requests` and `programs` without those of `[usage]`.
    pub queries: PerProvider<LiveQuery>,
    pub homes: PerProvider<Vec<(String, PathBuf)>>,
}

impl FileSettings {
    /// Parse a configuration file's text and check it as the loader does.
    pub fn parse(text: &str) -> Result<Self> {
        if text.len() > CONFIG_MAX_BYTES {
            bail!(TOO_LARGE);
        }
        let Parsed {
            theme,
            bell,
            layout,
            written,
        } = parse_file(text)?;
        if let Some(seconds) = written.interval_seconds {
            settings::interval(seconds)?;
        }
        let mut homes = PerProvider::<Vec<(String, PathBuf)>>::default();
        let mut queries = PerProvider::<LiveQuery>::default();
        for (provider, table) in written.providers {
            table.check(provider)?;
            queries[provider] = table.query();
            homes[provider] = table.homes.into_iter().collect();
        }
        Ok(Self {
            queries,
            theme,
            bell,
            interval_seconds: written.interval_seconds,
            layout,
            live_usage: written.live_usage,
            keychain: written.keychain,
            requests: written.requests,
            programs: written.programs,
            homes,
        })
    }
}

/// The outcome of a saved change.
#[derive(Debug)]
pub struct Saved {
    /// The file's new text.
    pub text: String,
    /// Settings already checked before the write.
    pub values: FileSettings,
    /// Whether the file exists after this change.
    pub exists: bool,
}

/// Apply one change to the configuration file at `path`, as
/// [`edit_config_text`] does, and write it atomically: a temporary file in
/// the same directory is renamed over the old one. The file is read first,
/// so a change made on disk by hand is kept. The directory and the file are
/// created when missing. Nothing is written when the file cannot be read or
/// parsed, or the change would not load.
pub fn save_setting(path: &Path, key: &str, value: Option<&SettingValue>) -> Result<Saved> {
    // A linked file is updated in place of the link.
    let target = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            fs::canonicalize(path).context("Cannot follow the configuration file link")?
        }
        _ => path.to_path_buf(),
    };
    let (current, missing) = match fs::metadata(&target) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), true),
        _ => (read_text(&target)?, false),
    };
    let (text, values) = edit_config_text(&current, key, value)?;
    let write = text != current;
    if write {
        write_atomically(&target, &text)?;
    }
    Ok(Saved {
        text,
        values,
        exists: !missing || write,
    })
}

fn write_atomically(path: &Path, text: &str) -> Result<()> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(dir).with_context(|| format!("Cannot create {}", dir.display()))?;
    let id = getrandom::u64().context("Cannot name the temporary settings file")?;
    let temp = dir.join(format!(".ttam-{id:016x}.tmp"));
    replace_via(path, &temp, text).with_context(|| format!("Cannot write {}", path.display()))
}

fn replace_via(path: &Path, temp: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    // Only a file we created is ours to remove on failure.
    let mut file = options.write(true).create_new(true).open(temp)?;
    let result = (|| {
        #[cfg(unix)]
        if let Ok(meta) = fs::metadata(path) {
            file.set_permissions(meta.permissions())?;
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}
