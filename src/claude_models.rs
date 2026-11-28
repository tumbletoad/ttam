//! Documented Claude context windows, used only when no provider measurement
//! (the statusline cache) gives a session's capacity.
//!
//! Claude Code transcripts record the API model ID (for example
//! `claude-opus-5-5`), never the CLI alias suffix `[1m]`. A model that the
//! table does not list keeps an unknown capacity. A window that is smaller
//! than the observed context means the session uses a different (for example
//! beta 1M) window, so capacity is left unknown rather than shown above 100%.

/// Anthropic model table, cached 2026-11-03 (Claude API documentation).
const WINDOWS: &[(&str, u64)] = &[
    ("claude-fable-5-2", 1_000_000),
    ("claude-fable-5-1", 1_000_000),
    ("claude-fable-5", 1_000_000),
    ("claude-mythos-5-2", 1_000_000),
    ("claude-mythos-5-1", 1_000_000),
    ("claude-mythos-5", 1_000_000),
    ("claude-mythos-preview", 1_000_000),
    ("claude-opus-5-5", 1_000_000),
    ("claude-opus-5", 1_000_000),
    ("claude-opus-4-8", 1_000_000),
    ("claude-opus-4-7", 1_000_000),
    ("claude-opus-4-6", 1_000_000),
    ("claude-opus-4-5", 200_000),
    ("claude-opus-4-1", 200_000),
    ("claude-opus-4", 200_000),
    ("claude-sonnet-5-5", 1_000_000),
    ("claude-sonnet-5", 1_000_000),
    ("claude-sonnet-4-6", 1_000_000),
    ("claude-sonnet-4-5", 200_000),
    ("claude-sonnet-4", 200_000),
    ("claude-haiku-5-5", 1_000_000),
    ("claude-haiku-4-5", 200_000),
];

pub const ONE_MILLION_SUFFIX: &str = "[1m]";

/// Capacity and its source for a model ID, before the observed-context guard.
pub fn documented_window(model: &str) -> Option<(u64, String)> {
    let model = model.trim();
    if model.ends_with(ONE_MILLION_SUFFIX) {
        return Some((1_000_000, "model [1m] suffix (1,000,000 tokens)".into()));
    }
    let base = normalize(model)?;
    WINDOWS
        .iter()
        .find(|(id, _)| *id == base)
        .map(|(id, window)| (*window, format!("documented model table: {id} (2026-11)")))
}

/// Strip provider prefixes and date/version suffixes that do not change the
/// window: `us.anthropic.` (Bedrock), `-20250929`, `@20250929`, `-v1:0`.
fn normalize(model: &str) -> Option<&str> {
    let mut base = model;
    if let Some(index) = base.find("anthropic.") {
        base = &base[index + "anthropic.".len()..];
    }
    if let Some(index) = base.rfind("-v")
        && base[index + 2..]
            .split(':')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        base = &base[..index];
    }
    for separator in ['@', '-'] {
        if let Some((head, tail)) = base.rsplit_once(separator)
            && tail.len() == 8
            && tail.bytes().all(|b| b.is_ascii_digit())
        {
            base = head;
            break;
        }
    }
    base.starts_with("claude-").then_some(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_ids_suffix_and_dated_or_prefixed_ids_resolve() {
        assert_eq!(documented_window("claude-opus-5-5").unwrap().0, 1_000_000);
        assert_eq!(documented_window("claude-fable-5-2").unwrap().0, 1_000_000);
        assert_eq!(
            documented_window("claude-haiku-4-5-20251001").unwrap().0,
            200_000
        );
        assert_eq!(
            documented_window("claude-sonnet-4-5@20250929").unwrap().0,
            200_000
        );
        assert_eq!(
            documented_window("us.anthropic.claude-sonnet-4-5-20250929-v1:0")
                .unwrap()
                .0,
            200_000
        );
        let (window, source) = documented_window("claude-sonnet-4-5[1m]").unwrap();
        assert_eq!(window, 1_000_000);
        assert!(source.contains("[1m]"));
        assert!(
            documented_window("claude-opus-5-5")
                .unwrap()
                .1
                .contains("model table")
        );
    }

    #[test]
    fn unknown_synthetic_and_lookalike_models_stay_unknown() {
        for model in [
            "",
            "<synthetic>",
            "synthetic-model",
            "claude-opus-9",
            "claude-opus-5-5-extra",
            "gpt-5",
        ] {
            assert!(documented_window(model).is_none(), "{model}");
        }
    }
}
