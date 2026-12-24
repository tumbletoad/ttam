//! The demo's account readings and the variants for the PLAN pane.

use super::{DAY, HOUR, MIN, S, home_id, snapshot_at, window};
use crate::model::*;

pub(super) fn at(now: u64) -> Vec<AccountUsage> {
    let ago = |ms: u64| now.saturating_sub(ms);
    vec![
        AccountUsage {
            provider: Provider::Claude,
            home_id: home_id(Provider::Claude, "claude"),
            profile: "claude".into(),
            same_account: None,
            plan: Some("Max 20x".into()),
            windows: vec![
                window(None, 6.0, 300, Some(now + 2 * HOUR + 26 * MIN), ago(2 * S)),
                window(
                    None,
                    36.0,
                    10_080,
                    Some(now + 2 * DAY + 18 * HOUR),
                    ago(2 * S),
                ),
                window(
                    Some("Fable"),
                    58.0,
                    10_080,
                    Some(now + 2 * DAY + 18 * HOUR),
                    ago(2 * S),
                ),
            ],
            observed_at_ms: Some(ago(2 * S)),
            source: crate::claude_usage::SOURCE.into(),
            note: None,
            status: AccountStatus {
                live: true,
                extra_usage: Some("extra usage 12%".into()),
                ..AccountStatus::default()
            },
            reset_credits: Some(ResetCredits {
                reading: Some(Resets {
                    available: 2,
                    next_expires_at_ms: Some(now + 4 * DAY + 6 * HOUR),
                    observed_at_ms: ago(40 * S),
                }),
                ..ResetCredits::default()
            }),
            output: None,
            sign_in: None,
        },
        AccountUsage {
            provider: Provider::Codex,
            home_id: home_id(Provider::Codex, "codex-work"),
            profile: "codex-work".into(),
            same_account: None,
            plan: Some("business".into()),
            windows: vec![
                // The window restarted after this cached reading.
                window(None, 88.0, 300, Some(ago(20 * MIN)), ago(3 * HOUR)),
                window(None, 71.0, 10_080, Some(now + 4 * DAY), ago(3 * HOUR)),
            ],
            observed_at_ms: Some(ago(3 * HOUR)),
            source: "cached Codex rollout rate_limits".into(),
            note: Some("Cached observation; current limits may differ.".into()),
            status: AccountStatus::default(),
            reset_credits: None,
            output: None,
            sign_in: None,
        },
        AccountUsage {
            provider: Provider::Codex,
            home_id: home_id(Provider::Codex, "codex-personal"),
            profile: "codex-personal".into(),
            same_account: None,
            plan: Some("plus".into()),
            windows: vec![UsageWindow {
                limited: Some("weekly".into()),
                ..window(
                    None,
                    100.0,
                    10_080,
                    Some(now + 5 * DAY + 15 * HOUR),
                    ago(MIN),
                )
            }],
            observed_at_ms: Some(ago(MIN)),
            source: crate::live_usage::CODEX_LIVE_SOURCE.into(),
            note: None,
            status: AccountStatus {
                live: true,
                limited: Some("weekly".into()),
                limit_from_window: true,
                credits: Some(Credits {
                    has_credits: true,
                    unlimited: false,
                    balance: Some("1,200".into()),
                }),
                ..AccountStatus::default()
            },
            reset_credits: None,
            output: None,
            sign_in: None,
        },
        AccountUsage {
            provider: Provider::Antigravity,
            home_id: home_id(Provider::Antigravity, "antigravity-cli"),
            profile: "antigravity-cli".into(),
            same_account: None,
            plan: None,
            windows: vec![
                // Used faster over the last hour than before it.
                UsageWindow {
                    earlier: Some(EarlierShare {
                        used_percent: 14.0,
                        observed_at_ms: ago(54 * MIN + 20 * S),
                    }),
                    ..window(
                        Some("Gemini Models"),
                        40.0,
                        300,
                        Some(now + 3 * HOUR + 10 * MIN),
                        ago(20 * S),
                    )
                },
                window(
                    Some("Gemini Models"),
                    30.0,
                    10_080,
                    Some(now + 6 * DAY),
                    ago(20 * S),
                ),
                // Untouched: no reset.
                window(Some("Claude and GPT models"), 0.0, 300, None, ago(20 * S)),
                window(
                    Some("Claude and GPT models"),
                    0.0,
                    10_080,
                    None,
                    ago(20 * S),
                ),
                window(Some("Gemini 4 Argon"), 0.0, 10_080, None, ago(20 * S)),
            ],
            observed_at_ms: Some(ago(20 * S)),
            source: "live Antigravity quota summary".into(),
            note: None,
            status: AccountStatus {
                live: true,
                ..AccountStatus::default()
            },
            reset_credits: None,
            output: None,
            sign_in: None,
        },
    ]
}

/// A variant for PLAN: each state of an account's reading, two homes of one
/// account, a line read before its account's reading, a reached limit and
/// an account's own reached limit.
pub fn plan_states_at(now: u64) -> Snapshot {
    let mut s = snapshot_at(now);
    let ago = |ms: u64| now.saturating_sub(ms);
    // Codex's homes are one account; the personal home was read last.
    let work = s.account_usage[1].home_id.clone();
    s.account_usage[1].same_account = Some(work.clone());
    s.account_usage[2].same_account = Some(work);
    s.account_usage[0].windows[2].observed_at_ms = ago(3 * HOUR);
    let base = s.account_usage[1].clone();
    let codex = |label: &str, read: Option<u64>, status: AccountStatus| AccountUsage {
        home_id: crate::wire::home_id_in_style(
            Provider::Codex,
            &format!("/home/demo/profiles/{label}/.codex"),
            false,
        ),
        profile: label.into(),
        same_account: None,
        plan: None,
        windows: match read {
            Some(at) => vec![
                window(None, 22.0, 300, Some(now + 3 * HOUR), at),
                window(None, 64.0, 10_080, Some(now + 2 * DAY), at),
            ],
            None => Vec::new(),
        },
        observed_at_ms: read,
        note: None,
        status,
        ..base.clone()
    };
    let error = |text: &str| Some(text.to_owned());
    let mut capped = codex(
        "codex-team",
        Some(ago(9 * MIN)),
        AccountStatus {
            error: error("The usage service answered 503."),
            limited: Some("spend_cap".into()),
            ..AccountStatus::default()
        },
    );
    capped.plan = Some("team".into());
    let mut unread = codex("codex-new", None, AccountStatus::default());
    unread.note = Some(crate::account_usage::NO_READING.into());
    let unseen = codex(
        "codex-share",
        Some(ago(2 * HOUR)),
        AccountStatus {
            error: Some(crate::account_usage::UNKNOWN_HOME.into()),
            ..AccountStatus::default()
        },
    );
    s.homes.push(HomeInfo {
        id: unseen.home_id.clone(),
        provider: Provider::Codex,
        label: unseen.profile.clone(),
        path: "/home/demo/share/.codex".into(),
        present: None,
    });
    // Antigravity's sign-in in a store TTAM does not read. The note names
    // one store, so the frames are the same on every system.
    let agy = "/home/demo/.gemini/antigravity-cli";
    let elsewhere = AccountUsage {
        provider: Provider::Antigravity,
        home_id: crate::wire::home_id_in_style(Provider::Antigravity, agy, false),
        source: "Antigravity quota summary".into(),
        ..codex(
            "antigravity",
            None,
            AccountStatus {
                unavailable: error(
                    "No token file here: Antigravity keeps its sign-in in the system keyring, which TTAM does not read.",
                ),
                unusable: Some(Unusable::NotReadHere),
                ..AccountStatus::default()
            },
        )
    };
    s.homes.push(HomeInfo {
        id: elsewhere.home_id.clone(),
        provider: Provider::Antigravity,
        label: elsewhere.profile.clone(),
        path: agy.into(),
        present: Some(true),
    });
    let hub = "/home/demo/.claude-hub";
    let overridden = AccountUsage {
        provider: Provider::Claude,
        home_id: crate::wire::home_id_in_style(Provider::Claude, hub, false),
        source: "cached Claude usage".into(),
        ..codex(
            "claude-hub",
            None,
            AccountStatus {
                unavailable: Some(crate::claude_settings::why("ANTHROPIC_AUTH_TOKEN")),
                unusable: Some(Unusable::Overridden),
                ..AccountStatus::default()
            },
        )
    };
    s.homes.push(HomeInfo {
        id: overridden.home_id.clone(),
        provider: Provider::Claude,
        label: overridden.profile.clone(),
        path: hub.into(),
        present: Some(true),
    });
    s.account_usage.extend([
        capped,
        codex(
            "codex-held",
            None,
            AccountStatus {
                error: error("The usage service turned the request away."),
                retry_at_ms: Some(now + 9 * MIN),
                ..AccountStatus::default()
            },
        ),
        codex(
            "codex-old",
            Some(ago(3 * HOUR)),
            AccountStatus {
                unusable: Some(Unusable::Expired),
                ..AccountStatus::default()
            },
        ),
        codex(
            "codex-shared",
            None,
            AccountStatus {
                unusable: Some(Unusable::Unnamed),
                ..AccountStatus::default()
            },
        ),
        codex(
            "codex-key",
            None,
            AccountStatus {
                unavailable: error("An API key sign-in has no plan usage."),
                ..AccountStatus::default()
            },
        ),
        codex(
            "codex-asking",
            None,
            AccountStatus {
                refreshing: true,
                ..AccountStatus::default()
            },
        ),
        unread,
        unseen,
        elsewhere,
        overridden,
    ]);
    s
}

/// More accounts than any PLAN pane has lines: 16 Claude, 16 Codex and one
/// Antigravity account.
pub fn many_accounts() -> PerProvider<usize> {
    PerProvider::from_fn(|provider| match provider {
        Provider::Claude | Provider::Codex => 16,
        Provider::Antigravity => 1,
        _ => 0,
    })
}

/// The demo with `counts` accounts of each provider, each with figures of
/// its own: a PLAN pane with more accounts than lines.
pub fn accounts_at(now: u64, counts: PerProvider<usize>) -> Snapshot {
    let mut s = snapshot_at(now);
    let ago = |ms: u64| now.saturating_sub(ms);
    let base = s.account_usage.clone();
    let template = |provider: Provider| {
        base.iter()
            .find(|a| a.provider == provider && a.status.live)
            .expect("demo account")
            .clone()
    };
    s.account_usage.clear();
    s.homes.clear();
    for (provider, count) in counts {
        let default = provider.spec().default_home.shown();
        let dir = default.trim_start_matches("~/");
        for n in 0..count {
            const NAMES: [&str; 16] = [
                "work", "personal", "team", "lab", "ops", "docs", "build", "qa", "infra", "web",
                "data", "ml", "mobile", "edge", "core", "beta",
            ];
            let label = match n {
                0 => provider.id().to_owned(),
                n => format!("{}-{}", provider.id(), NAMES[(n - 1) % NAMES.len()]),
            };
            let path = if n == 0 {
                format!("/home/demo/{dir}")
            } else {
                format!("/home/demo/profiles/{label}")
            };
            let mut account = template(provider);
            account.home_id = crate::wire::home_id_in_style(provider, &path, false);
            account.profile = label.clone();
            account.output = account.output.filter(|_| n == 0);
            account.observed_at_ms = Some(ago((n as u64 + 1) * 7 * S));
            for (index, window) in account.windows.iter_mut().enumerate() {
                window.used_percent = ((n * 13 + index * 29) % 97) as f64;
                window.observed_at_ms = ago((n as u64 + 1) * 7 * S);
            }
            s.account_usage.push(account);
            s.homes.push(HomeInfo {
                id: crate::wire::home_id_in_style(provider, &path, false),
                provider,
                label,
                path,
                present: Some(true),
            });
        }
    }
    s
}
