//! The JSON wire contract: identity derivation and the serialization rules
//! shared by `--json`, `explain --json`, `usage --json` and the lines of
//! `query` and `stream`. The field reference is docs/json-schema.md; the
//! machine-readable schemas are in schemas/.
//!
//! Two rules hold for every document:
//!
//! - Every JSON integer is within JavaScript's safe range (at most 2^53 − 1).
//!   Identities that might not be, such as native process creation tokens,
//!   are canonical decimal strings.
//! - Every documented field is always present. Unknown values are `null`,
//!   never omitted.

use crate::model::{Conversation, ProcessKey, Provider};
use serde::Serializer;
use std::path::Path;

#[cfg(test)]
pub(crate) mod samples;
#[cfg(any(test, feature = "test-support"))]
pub mod schema_check;

/// The JSON schema version of every document. Until 1.0.0 every breaking
/// change of the output raises it; an added field does not.
pub const SCHEMA_VERSION: u32 = 8;

/// 2^53 − 1, the largest integer a JavaScript `Number` holds exactly.
pub const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// A `u64` identity as a canonical decimal string: ASCII digits, no sign,
/// no leading zeros (except `"0"`).
pub mod decimal {
    use super::*;

    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }
}

/// A count, size or timestamp that is always present. Values above
/// [`MAX_SAFE_INTEGER`] saturate; none occur in practice.
pub mod safe {
    use super::*;

    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64((*value).min(MAX_SAFE_INTEGER))
    }
}

/// An optional count, size or timestamp. A value above [`MAX_SAFE_INTEGER`]
/// comes from damaged provider data and is reported as unknown (`null`).
pub mod safe_opt {
    use super::*;

    pub fn serialize<S: Serializer>(value: &Option<u64>, serializer: S) -> Result<S::Ok, S::Error> {
        match value.filter(|v| *v <= MAX_SAFE_INTEGER) {
            Some(v) => serializer.serialize_some(&v),
            None => serializer.serialize_none(),
        }
    }
}

/// The stable ID of a provider home: the provider, a dash and 16
/// hex digits of a 64-bit FNV-1a hash of the provider and the home's
/// normalized absolute path. The label is not part of it. Opaque to
/// consumers; they map a home through its `path`.
pub fn home_id(provider: Provider, path: &Path) -> String {
    hash_home(provider, &home_key(path))
}

/// The normalized path a home ID is derived from. Configuration
/// deduplicates homes on this key, so two configured homes of one provider
/// never share a home ID.
pub fn home_key(path: &Path) -> Vec<u8> {
    path_key_bytes(path)
}

/// [`home_id`] as it is on Windows (`windows`) or elsewhere, on any
/// platform. Synthetic data uses it so its home IDs are the same everywhere.
pub fn home_id_in_style(provider: Provider, path: &str, windows: bool) -> String {
    let key = if windows {
        windows_key(&strip_verbatim(path))
    } else {
        posix_key(path)
    };
    hash_home(provider, key.as_bytes())
}

fn hash_home(provider: Provider, key: &[u8]) -> String {
    let hash = fnv1a(&[provider.id().as_bytes(), b"\0", key]);
    format!("{}-{hash:016x}", provider.id())
}

fn fnv1a(parts: &[&[u8]]) -> u64 {
    parts
        .iter()
        .copied()
        .flatten()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// The boot namespace of a Linux boot ID
/// (`/proc/sys/kernel/random/boot_id`): 12 hex digits of its 64-bit FNV-1a
/// hash. Linux creation tokens are start ticks since boot, so a PID and
/// token can recur after a reboot; row IDs name the boot to stay unique.
pub fn boot_namespace_of(boot_id: &str) -> String {
    format!("{:012x}", fnv1a(&[boot_id.trim().as_bytes()]) >> 16)
}

/// A home path as consumers see it: absolute, and on Windows without the
/// `\\?\` verbatim prefix that canonicalization adds.
pub fn display_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        strip_verbatim(&text)
    } else {
        text.into_owned()
    }
}

/// A Windows path without its verbatim prefix: `\\?\C:\dir` becomes `C:\dir`
/// and `\\?\UNC\server\share` becomes `\\server\share`. Other text is
/// returned as it is. Provider metadata goes through it on every platform,
/// because Codex on Windows stores working directories in verbatim form.
pub fn strip_verbatim(text: &str) -> String {
    if let Some(unc) = text.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{unc}")
    } else {
        text.strip_prefix("\\\\?\\").unwrap_or(text).to_owned()
    }
}

/// A comparison key for paths on this platform. On Windows: display form,
/// backslashes, no trailing separator, case-folded. Elsewhere: the path as
/// given without a trailing slash.
pub fn path_key(path: &Path) -> String {
    if cfg!(windows) {
        windows_key(&display_path(path))
    } else {
        posix_key(&path.to_string_lossy())
    }
}

fn path_key_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        let trimmed = match bytes.iter().rposition(|b| *b != b'/') {
            Some(last) => &bytes[..=last],
            None => &bytes[..bytes.len().min(1)],
        };
        trimmed.to_vec()
    }
    #[cfg(not(unix))]
    {
        path_key(path).into_bytes()
    }
}

fn windows_key(text: &str) -> String {
    let text = text.replace('/', "\\");
    text.trim_end_matches('\\').to_lowercase()
}

fn posix_key(text: &str) -> String {
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() && text.starts_with('/') {
        "/".into()
    } else {
        trimmed.into()
    }
}

/// A row ID: unique within a snapshot and stable across snapshots for the
/// same row. It names the conversation (home and session), the hosting
/// process incarnation and, for a child agent, its provider-local identity.
/// Opaque to consumers.
///
/// Format, for TTAM's own use (a future `kill` verifies it):
/// `<home_id>:<session_id>:<pid>:<started>[@<boot>][:<child>]`. The `@boot`
/// part is [`crate::platform::boot_namespace`]: present on Linux, where
/// creation tokens restart at every boot, and absent on Windows, where the
/// creation FILETIME is absolute. No component contains `:` or `@`.
pub fn row_id(conversation: &Conversation, owner: ProcessKey, child: Option<&str>) -> String {
    row_id_in(
        crate::platform::boot_namespace(),
        conversation,
        owner,
        child,
    )
}

/// [`row_id`] for an explicit boot namespace. Synthetic data uses it so its
/// row IDs are the same on every machine.
pub fn row_id_in(
    boot: Option<&str>,
    conversation: &Conversation,
    owner: ProcessKey,
    child: Option<&str>,
) -> String {
    let mut id = format!(
        "{}:{}:{}:{}",
        conversation.home_id, conversation.session_id, owner.pid, owner.started
    );
    if let Some(boot) = boot {
        id.push('@');
        id.push_str(boot);
    }
    if let Some(child) = child {
        id.push(':');
        id.push_str(child);
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Home, ProcessKey};
    use std::path::PathBuf;

    #[test]
    fn home_ids_are_stable_label_free_and_distinct_per_path_and_provider() {
        let a = Home {
            label: "work".into(),
            path: PathBuf::from("/home/u/.codex-work"),
            origin: crate::model::Origin::Named,
        };
        let relabelled = Home {
            label: "renamed".into(),
            path: a.path.clone(),
            origin: crate::model::Origin::Named,
        };
        // The same label pattern in two places must not collide.
        let lookalike = Home {
            label: "work".into(),
            path: PathBuf::from("/home/u/.codex_work"),
            origin: crate::model::Origin::Named,
        };
        let nested = Home {
            label: "work".into(),
            path: PathBuf::from("/srv/u/.codex-work"),
            origin: crate::model::Origin::Named,
        };
        let id = a.id(Provider::Codex);
        assert_eq!(id, a.id(Provider::Codex));
        assert_eq!(id, relabelled.id(Provider::Codex));
        assert_ne!(id, lookalike.id(Provider::Codex));
        assert_ne!(id, nested.id(Provider::Codex));
        assert_ne!(id, a.id(Provider::Claude));
        assert!(id.starts_with("codex-") && id.len() == "codex-".len() + 16);
        assert!(id[6..].bytes().all(|b| b.is_ascii_hexdigit()));
        // Trailing separators do not change a home's identity.
        let trailing = PathBuf::from("/home/u/.codex-work/");
        if cfg!(unix) {
            assert_eq!(home_id(Provider::Codex, &trailing), id);
        }
    }

    #[test]
    fn styled_home_ids_match_native_ones() {
        for text in ["/home/u/.claude", "C:\\Users\\Example\\.claude"] {
            let native = home_id(Provider::Claude, Path::new(text));
            assert_eq!(
                home_id_in_style(Provider::Claude, text, cfg!(windows)),
                native
            );
        }
        assert_eq!(
            home_id_in_style(Provider::Codex, "C:\\Users\\Example\\.codex", true),
            home_id_in_style(Provider::Codex, "\\\\?\\c:\\users\\example\\.codex\\", true)
        );
        assert_ne!(
            home_id_in_style(Provider::Codex, "/home/u/.Codex", false),
            home_id_in_style(Provider::Codex, "/home/u/.codex", false)
        );
    }

    #[test]
    fn verbatim_prefixes_are_stripped_from_provider_paths_on_every_platform() {
        assert_eq!(
            strip_verbatim("\\\\?\\C:\\Users\\u\\Projects\\thing"),
            "C:\\Users\\u\\Projects\\thing"
        );
        assert_eq!(
            strip_verbatim("\\\\?\\UNC\\server\\share\\thing"),
            "\\\\server\\share\\thing"
        );
        for unchanged in ["C:\\Users\\u", "\\\\server\\share", "/home/u/thing", ""] {
            assert_eq!(strip_verbatim(unchanged), unchanged);
        }
    }

    #[test]
    fn process_keys_serialize_started_as_a_string_on_both_platform_sizes() {
        // Linux start ticks are small; a Windows FILETIME is about 1.3e17,
        // beyond 2^53, and loses digits as a JavaScript number.
        for started in [98_765_432, 134_388_558_001_234_567, u64::MAX, 0] {
            let key = ProcessKey { pid: 4242, started };
            let value = serde_json::to_value(key).unwrap();
            assert_eq!(value["started"], serde_json::json!(started.to_string()));
            assert_eq!(value["pid"], serde_json::json!(4242));
        }
        const { assert!(134_388_558_001_234_567 > MAX_SAFE_INTEGER) };
    }

    #[cfg(windows)]
    #[test]
    fn windows_home_ids_ignore_case_separators_and_verbatim_prefix() {
        let plain = home_id(Provider::Claude, Path::new("C:\\Users\\Example\\.claude"));
        for spelling in [
            "c:\\users\\example\\.claude",
            "C:/Users/Example/.claude/",
            "\\\\?\\C:\\Users\\Example\\.claude",
        ] {
            assert_eq!(home_id(Provider::Claude, Path::new(spelling)), plain);
        }
        assert_eq!(
            display_path(Path::new("\\\\?\\C:\\Users\\Example\\.claude")),
            "C:\\Users\\Example\\.claude"
        );
        assert_eq!(
            display_path(Path::new("\\\\?\\UNC\\server\\share\\.codex")),
            "\\\\server\\share\\.codex"
        );
    }

    #[test]
    fn row_ids_separate_conversation_process_and_child() {
        let conversation = Conversation::new(Provider::Claude, "claude-0123456789abcdef", "s");
        let owner = ProcessKey {
            pid: 7,
            started: 133_456_789_012_345_678,
        };
        let root = row_id_in(None, &conversation, owner, None);
        assert_eq!(root, "claude-0123456789abcdef:s:7:133456789012345678");
        let child = row_id_in(None, &conversation, owner, Some("a1"));
        assert_eq!(child, format!("{root}:a1"));
        let restarted = ProcessKey {
            started: owner.started + 1,
            ..owner
        };
        assert_ne!(row_id_in(None, &conversation, restarted, None), root);
        // The native form adds this machine's boot namespace, if it has one.
        let native = row_id(&conversation, owner, Some("a1"));
        let boot = crate::platform::boot_namespace();
        if !cfg!(target_os = "linux") {
            assert_eq!(boot, None, "only Linux creation tokens are boot-relative");
        }
        match boot {
            Some(boot) => assert_eq!(native, format!("{root}@{boot}:a1")),
            None => assert_eq!(native, child),
        }
    }

    #[test]
    fn linux_row_ids_differ_across_boots_for_the_same_pid_and_ticks() {
        // Start ticks restart at every boot: the same PID and ticks after a
        // reboot is another process and must give another row ID.
        let conversation = Conversation::new(Provider::Claude, "claude-0123456789abcdef", "s");
        let owner = ProcessKey {
            pid: 812,
            started: 4_321,
        };
        let first = boot_namespace_of("aaaaaaaa-1111-4111-8111-111111111111\n");
        let second = boot_namespace_of("bbbbbbbb-2222-4222-8222-222222222222");
        assert_ne!(first, second);
        assert_eq!(
            first,
            boot_namespace_of("aaaaaaaa-1111-4111-8111-111111111111")
        );
        assert_eq!(first.len(), 12);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        let before = row_id_in(Some(&first), &conversation, owner, Some("a1"));
        let after = row_id_in(Some(&second), &conversation, owner, Some("a1"));
        assert_ne!(before, after);
        assert_eq!(
            before,
            format!("claude-0123456789abcdef:s:812:4321@{first}:a1")
        );
    }
}
