//! What a Claude home's own `settings.json` says of its sign-in. Claude Code
//! applies the file to every session it starts in the home, so a token, a
//! key, a helper, a provider or an address set there may take the place of
//! the sign-in saved in the home (docs/design.md).
//!
//! The file can hold a token. It is read into a buffer that is zeroed after,
//! and of it only which known setting is set is kept: never a value, nor a
//! name as the file spells it.

use crate::account_usage::{Stamp, native_stamp};
use crate::claude_sign_in::{Family, family};
use crate::secret::{Raw, file};
use crate::token_usage::Object;
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::value::RawValue;
use std::fmt;
use std::io::ErrorKind;
use std::path::Path;

const SETTINGS_FILE: &str = "settings.json";
/// The largest settings file read. Long lists of permissions stay far below.
const SETTINGS_MAX: usize = 1024 * 1024;
/// The setting that names a command whose output Claude Code sends as a key.
const HELPER: &str = "apiKeyHelper";

/// What the file says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Told {
    /// It sets nothing TTAM knows to pick a sign-in, or there is none.
    Nothing,
    /// It sets this one: [`HELPER`], or a family of variables by the start
    /// of their names.
    Sets(&'static str),
    /// It is there, or may be, and cannot be read.
    Unreadable,
}

/// The settings file of one home, read again only when it changed.
#[derive(Default)]
pub(crate) struct Settings(Option<(Stamp, Told)>);

impl Settings {
    pub(crate) fn look(&mut self, home: &Path) -> Told {
        let path = home.join(SETTINGS_FILE);
        // A settings file kept elsewhere behind a link is common. Where the
        // link leads is followed anew each time.
        let path = match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => std::fs::canonicalize(&path),
            Ok(_) => Ok(path),
            Err(error) => Err(error),
        };
        let path = match path {
            Ok(path) => path,
            Err(error) if error.kind() == ErrorKind::NotFound => return Told::Nothing,
            Err(_) => return Told::Unreadable,
        };
        let stamp = native_stamp(&path);
        if let Some((read, told)) = &self.0
            && stamp.as_ref() == Some(read)
        {
            return *told;
        }
        let told = match file(&path, SETTINGS_MAX) {
            Raw::Found(secret) => told(secret.bytes()),
            Raw::Missing => Told::Nothing,
            Raw::NotRead => Told::Unreadable,
            // For the moment: read again at the next look.
            Raw::Failed => {
                self.0 = None;
                return Told::Unreadable;
            }
        };
        self.0 = stamp.map(|stamp| (stamp, told));
        told
    }
}

// A value stays the JSON text it is, in the zeroed buffer.
#[derive(serde::Deserialize)]
struct File<'a> {
    #[serde(default)]
    env: Object<Env>,
    #[serde(borrow, default, rename = "apiKeyHelper")]
    helper: Option<&'a RawValue>,
}

/// The first family of which the file's `env` sets a variable. Each name is
/// reduced to its family as it is read: one can be a token pasted with it.
struct Env(Option<Family>);

impl<'de> Deserialize<'de> for Env {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EnvVisitor;
        impl<'de> Visitor<'de> for EnvVisitor {
            type Value = Env;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("variables")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut env: A) -> Result<Env, A::Error> {
                let mut first = None;
                while let Some((Name(family), value)) = env.next_entry::<_, &RawValue>()? {
                    first = first.into_iter().chain(family.filter(|_| set(value))).min();
                }
                Ok(Env(first))
            }
        }
        deserializer.deserialize_map(EnvVisitor)
    }
}

struct Name(Option<Family>);

impl<'de> Deserialize<'de> for Name {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NameVisitor;
        impl Visitor<'_> for NameVisitor {
            type Value = Name;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a variable's name")
            }
            fn visit_str<E>(self, name: &str) -> Result<Name, E> {
                Ok(Name(family(name)))
            }
        }
        deserializer.deserialize_str(NameVisitor)
    }
}

/// Claude Code takes an empty variable as unset.
fn set(value: &RawValue) -> bool {
    !matches!(value.get(), "\"\"" | "null")
}

fn told(bytes: &[u8]) -> Told {
    // As some editors on Windows save a file.
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    // The parser's error can hold text of the file, so it goes unread.
    let Ok(Object(Some(File {
        env: Object(env),
        helper,
    }))) = serde_json::from_slice(bytes)
    else {
        return Told::Unreadable;
    };
    env.and_then(|Env(first)| first)
        .map(|family| family.1)
        .or_else(|| helper.is_some_and(set).then_some(HELPER))
        .map_or(Told::Nothing, Told::Sets)
}

/// What a row says of a home whose settings file sets `name`.
pub(crate) fn why(name: &str) -> String {
    // A family named only by the start of its variables.
    let rest = if name.ends_with('_') { "*" } else { "" };
    format!(
        "Its settings.json sets {name}{rest}: Claude Code here may not use the home's saved sign-in."
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A value, and the end of a name, that nothing may show.
    pub(crate) const HIDDEN: &str = "PRIVATE123";

    /// A settings file that hands Claude Code a gateway's address and a token.
    pub(crate) fn gateway() -> String {
        format!(
            r#"{{"model":"synthetic","env":{{"ANTHROPIC_BASE_URL":"http://127.0.0.1:1/{HIDDEN}","ANTHROPIC_AUTH_TOKEN":"{HIDDEN}"}}}}"#
        )
    }

    pub(crate) fn save(home: &Path, text: &str) {
        std::fs::write(home.join(SETTINGS_FILE), text).unwrap();
    }

    fn env(name: &str, value: &str) -> Told {
        told(format!(r#"{{"env":{{"{name}":{value}}}}}"#).as_bytes())
    }

    #[test]
    fn a_setting_that_hands_over_a_sign_in_is_told_by_its_known_name() {
        for (name, known) in [
            ("ANTHROPIC_BASE_URL", "ANTHROPIC_BASE_URL"),
            ("ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_AUTH_TOKEN"),
            ("ANTHROPIC_API_KEY", "ANTHROPIC_API_KEY"),
            ("CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_OAUTH_"),
        ] {
            assert_eq!(env(name, r#""1""#), Told::Sets(known), "{name}");
            for unset in [r#""""#, "null"] {
                assert_eq!(env(name, unset), Told::Nothing, "{name} {unset}");
            }
        }
        for other in [
            "ANTHROPIC_MODEL",
            "CLAUDE_CODE_USE_POWERSHELL_TOOL",
            "CLAUDE_CODE_SIMPLE_SYSTEM_PROMPT",
            "CLAUDE_CODE_API_KEY_HELPER_TTL_MS",
        ] {
            assert_eq!(env(other, r#""1""#), Told::Nothing, "{other}");
        }
        let helper = |value: &str| told(format!(r#"{{"apiKeyHelper":{value}}}"#).as_bytes());
        assert_eq!(helper(r#""/bin/synthetic""#), Told::Sets(HELPER));
        assert_eq!(helper(r#""""#), Told::Nothing);
        // Of several, the token before the address.
        assert_eq!(
            told(gateway().as_bytes()),
            Told::Sets("ANTHROPIC_AUTH_TOKEN")
        );
        assert!(why("CLAUDE_CODE_USE_").starts_with("Its settings.json sets CLAUDE_CODE_USE_*: "));
    }

    /// Neither a value nor what the file adds to a known name leaves the
    /// reader, also where a JSON escape spells it.
    #[test]
    fn nothing_the_file_supplies_is_told() {
        for text in [
            gateway(),
            format!(r#"{{"env":{{"ANTHROPIC_API_KEY":"\u0041{HIDDEN}"}}}}"#),
            format!(r#"{{"env":{{"\u0041NTHROPIC_API_KEY={HIDDEN}":"1"}}}}"#),
            format!(r#"{{"env":{{"ANTHROPIC_API_KEY_{HIDDEN}":"1"}}}}"#),
            format!(r#"{{"env":{{"ANTHROPIC_API_KEY={HIDDEN}":"1"}}}}"#),
            format!(r#"{{"env":{{"CLAUDE_CODE_USE_{HIDDEN}":"1"}}}}"#),
            format!(r#"{{"apiKeyHelper":"/bin/{HIDDEN}"}}"#),
        ] {
            let Told::Sets(name) = told(text.as_bytes()) else {
                panic!("nothing told of {text}");
            };
            assert!(!why(name).contains(HIDDEN), "{name}");
        }
    }

    #[test]
    fn only_a_file_that_is_not_there_sets_nothing_unread() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = Settings::default();
        assert_eq!(settings.look(dir.path()), Told::Nothing);
        for damaged in ["", "{", "[]", r#"{"env":{"#] {
            save(dir.path(), damaged);
            assert_eq!(settings.look(dir.path()), Told::Unreadable, "{damaged:?}");
        }
        save(
            dir.path(),
            &format!(r#"{{"pad":"{}"}}"#, "x".repeat(SETTINGS_MAX)),
        );
        assert_eq!(settings.look(dir.path()), Told::Unreadable);
        // A value of another kind than Claude Code expects sets nothing.
        save(dir.path(), r#"{"env":"synthetic","apiKeyHelper":null}"#);
        assert_eq!(settings.look(dir.path()), Told::Nothing);
        save(dir.path(), "\u{feff}{}");
        assert_eq!(settings.look(dir.path()), Told::Nothing);
        std::fs::remove_file(dir.path().join(SETTINGS_FILE)).unwrap();
        std::fs::create_dir(dir.path().join(SETTINGS_FILE)).unwrap();
        assert_eq!(settings.look(dir.path()), Told::Unreadable);
    }

    #[test]
    fn a_file_is_read_again_only_once_it_changed() {
        let dir = tempfile::tempdir().unwrap();
        let reads = || crate::secret::tests::reads_under(dir.path());
        let mut settings = Settings::default();
        save(dir.path(), "{}");
        for _ in 0..3 {
            assert_eq!(settings.look(dir.path()), Told::Nothing);
        }
        assert_eq!(reads(), 1);
        save(dir.path(), &gateway());
        assert!(matches!(settings.look(dir.path()), Told::Sets(_)));
        assert_eq!(reads(), 2);
    }

    /// A link is followed at each look, so that an edit of its target and a
    /// link moved to another file are both seen.
    #[cfg(unix)]
    #[test]
    fn a_linked_file_is_read_through_its_link() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let kept = tempfile::tempdir().unwrap();
        let link = dir.path().join(SETTINGS_FILE);
        let target = |name: &str| kept.path().join(name);
        std::fs::write(target("one"), "{}").unwrap();
        std::fs::write(target("two"), "{}").unwrap();
        symlink(target("one"), &link).unwrap();
        let mut settings = Settings::default();
        assert_eq!(settings.look(dir.path()), Told::Nothing);
        std::fs::write(target("one"), gateway()).unwrap();
        assert!(matches!(settings.look(dir.path()), Told::Sets(_)));
        std::fs::remove_file(&link).unwrap();
        symlink(target("two"), &link).unwrap();
        assert_eq!(settings.look(dir.path()), Told::Nothing);
        // Claude Code finds nothing behind it either.
        std::fs::remove_file(target("two")).unwrap();
        assert_eq!(settings.look(dir.path()), Told::Nothing);
    }
}
