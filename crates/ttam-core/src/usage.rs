//! `ttam usage`: the remaining plan usage of each account.
//! It collects no sessions. The passive Codex reader can take cached rate
//! limits from session files. Live, it makes the same account queries as the
//! live view. Passive, it reads only what the passive account readers give.
//! It never acts on a process.

use crate::homes::Looks;
use crate::live_usage::{LiveUsageService, Starts};
use crate::model::{
    AccountUsage, Diagnostic, Home, HomeInfo, Moment, PerProvider, ProcessSnapshot,
};
use crate::settings::Settings;
use crate::sign_in::SignIns;
use serde::Serialize;

/// The exit code of `ttam usage` when at least one account has no reading
/// and no answer that it has no plan usage, or there is no account at all.
pub const EXIT_NO_READING: i32 = 3;

/// `ttam usage --json`.
#[derive(Debug, Clone, Serialize)]
pub struct UsageReport {
    pub schema_version: u32,
    #[serde(with = "crate::wire::safe")]
    pub captured_at_ms: u64,
    /// Every home whose account is read, as in a snapshot's `homes`. A
    /// provider that keeps no usage cache, and is not queried live, has none.
    pub homes: Vec<HomeInfo>,
    /// One entry per home, as in a snapshot's `account_usage`, but with no
    /// `output`: the report has no sessions.
    pub account_usage: Vec<AccountUsage>,
    /// Coverage diagnostics: the configuration, the process scan that finds
    /// homes, and the account readers.
    pub diagnostics: Vec<Diagnostic>,
}

impl UsageReport {
    pub fn new(
        homes: Vec<HomeInfo>,
        mut account_usage: Vec<AccountUsage>,
        mut diagnostics: Vec<Diagnostic>,
        captured_at_ms: u64,
    ) -> Self {
        for account in &mut account_usage {
            account.output = None;
        }
        let mut seen = std::collections::HashSet::new();
        diagnostics.retain(|d| seen.insert((d.source.clone(), d.message.clone())));
        Self {
            schema_version: crate::wire::SCHEMA_VERSION,
            captured_at_ms,
            homes,
            account_usage,
            diagnostics,
        }
    }

    /// Whether there is a home and each home was looked at and has an
    /// account reading, or an answer that its account has no plan usage.
    pub fn complete(&self) -> bool {
        !self.homes.is_empty()
            && self.homes.iter().all(|home| {
                home.present.is_some()
                    && self.account_usage.iter().any(|account| {
                        account.home_id == home.id
                            && (account.observed_at_ms.is_some()
                                || account.status.unavailable.is_some())
                    })
            })
    }
}

/// Read the accounts of `settings`'s homes and of the homes that running
/// provider processes use, which are added to `settings`. The
/// report carries the diagnostics of the configuration and of that scan,
/// such as a process whose home is unknown. See [`read`].
pub fn collect(settings: &mut Settings, live: bool) -> UsageReport {
    collect_from(settings, crate::platform::Platform::new().scan(), live)
}

/// [`collect`] over an already scanned process inventory. Homes that are no
/// longer listed are dropped before the processes' homes are added, as in a
/// pass of the collector.
fn collect_from(settings: &mut Settings, scan: ProcessSnapshot, live: bool) -> UsageReport {
    let mut looks = Looks::default();
    for (provider, homes) in settings.homes.iter_mut() {
        let in_use = crate::homes::in_use(provider, &scan.processes, &scan.missed);
        crate::homes::prune(homes, in_use.as_ref(), &mut looks);
    }
    let adopted = crate::homes::adopt(
        &mut settings.homes,
        &scan.processes,
        crate::settings::user_home().ok().as_deref(),
        &crate::homes::temp_roots(),
        &mut looks,
    );
    let mut diagnostics = settings.diagnostics.clone();
    for (provider, homes) in settings.homes.iter() {
        diagnostics.extend(crate::homes::absent(provider, homes, &mut looks));
    }
    diagnostics.extend(scan.diagnostics);
    diagnostics.extend(adopted.diagnostics);
    read(settings, live, diagnostics, &mut looks)
}

/// Read the accounts of `settings`'s homes. The passive readers always run.
/// With `live`, each home also gets one private account query, overlaid on
/// the passive reading, and the call waits for them up to
/// [`crate::live_usage::ONE_SHOT_WAIT`]. A query that has not finished by
/// then is reported as refreshing, and its process is ended before this
/// returns. `looks` is what the pass saw of the homes.
pub fn read(
    settings: &Settings,
    live: bool,
    diagnostics: Vec<Diagnostic>,
    looks: &mut Looks,
) -> UsageReport {
    let mut sign_ins = SignIns::from_env(settings.keychain);
    let service = live.then(|| {
        LiveUsageService::new(
            sign_ins.user_home().map(Into::into),
            settings.homes.clone(),
            &settings.queries,
        )
    });
    report(
        &settings.homes,
        looks,
        &mut sign_ins,
        crate::account_usage::AccountUsageCollector::new(),
        service,
        diagnostics,
        &Moment::now,
    )
}

/// The report of the accounts of `homes`, read with `service` when there is
/// one, at the moments `clock` gives.
pub(crate) fn report(
    homes: &PerProvider<Vec<Home>>,
    looks: &mut Looks,
    sign_ins: &mut SignIns,
    mut collector: crate::account_usage::AccountUsageCollector,
    service: Option<LiveUsageService>,
    mut diagnostics: Vec<Diagnostic>,
    clock: &dyn Fn() -> Moment,
) -> UsageReport {
    let (passive, found) = collector.collect(sign_ins, homes, looks, clock());
    diagnostics.extend(found);
    let read = PerProvider::from_fn(|provider| {
        if crate::account_usage::reads_passively(provider)
            || service
                .as_ref()
                .is_some_and(|service| service.asks(provider))
        {
            homes[provider].clone()
        } else {
            Vec::new()
        }
    });
    let readings = match service {
        Some(mut service) => {
            let readings = service.finish(sign_ins, looks, clock().at, Starts::Due, &passive);
            service.shutdown();
            readings
        }
        None => passive,
    };
    // The report shows each window as it stands when the report is made.
    let captured_at_ms = clock().at_ms;
    let mut rows: Vec<_> = readings.iter().map(|r| r.resolve(captured_at_ms)).collect();
    sign_ins.same_accounts(homes, looks, &mut rows);
    UsageReport::new(
        crate::collector::home_infos(&read, looks),
        rows,
        diagnostics,
        captured_at_ms,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AccountStatus, Home, Provider};
    use std::time::Duration;

    fn settings(claude: Vec<Home>, codex: Vec<Home>) -> Settings {
        Settings {
            homes: PerProvider::claude_codex(claude, codex),
            interval: Duration::from_secs(1),
            diagnostics: vec![],
            live_usage: Some(false),
            keychain: false,
            requests: true,
            programs: true,
            queries: PerProvider::default(),
        }
    }

    #[test]
    fn passive_usage_lists_every_home_once_and_no_reading_without_caches() {
        let tmp = tempfile::tempdir().unwrap();
        let home = |label: &str| Home {
            label: label.into(),
            path: tmp.path().join(label),
            origin: crate::model::Origin::Named,
        };
        for label in ["claude", "codex"] {
            std::fs::create_dir_all(tmp.path().join(label)).unwrap();
        }
        let report = read(
            &settings(vec![home("claude")], vec![home("codex")]),
            false,
            vec![],
            &mut Looks::default(),
        );
        assert_eq!(report.homes.len(), 2);
        assert_eq!(report.account_usage.len(), 2);
        for (home, account) in report.homes.iter().zip(&report.account_usage) {
            assert_eq!(home.id, account.home_id);
            assert_eq!(home.provider, account.provider);
        }
        assert!(
            report
                .account_usage
                .iter()
                .all(|a| a.observed_at_ms.is_none())
        );
        assert!(!report.complete());
        assert_eq!(report.schema_version, crate::wire::SCHEMA_VERSION);
    }

    /// Homes signed in to one account name the first of them; a home of
    /// another account, and one whose account is not known, name nothing.
    #[test]
    fn homes_of_one_account_name_the_first_of_them() {
        let tmp = tempfile::tempdir().unwrap();
        let home = |label: &str, account: Option<&str>| {
            let path = tmp.path().join(label);
            std::fs::create_dir_all(&path).unwrap();
            if let Some(id) = account {
                let auth = format!(r#"{{"tokens":{{"account_id":"{id}"}}}}"#);
                std::fs::write(path.join("auth.json"), auth).unwrap();
            }
            Home {
                label: label.into(),
                path,
                origin: crate::model::Origin::Named,
            }
        };
        let homes = vec![
            home("first", Some("synthetic-one")),
            home("other", Some("synthetic-two")),
            home("signed-out", None),
            home("second", Some("synthetic-one")),
        ];
        let first = homes[0].id(Provider::Codex);
        let report = read(
            &settings(vec![], homes),
            false,
            vec![],
            &mut Looks::default(),
        );
        let same: Vec<_> = report
            .account_usage
            .iter()
            .map(|a| (a.profile.as_str(), a.same_account.as_deref()))
            .collect();
        assert_eq!(
            same,
            [
                ("first", Some(first.as_str())),
                ("other", None),
                ("signed-out", None),
                ("second", Some(first.as_str())),
            ]
        );
    }

    #[test]
    fn a_found_home_whose_directory_is_gone_is_not_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let home = |label: &str, origin: crate::model::Origin| {
            let path = tmp.path().join(label);
            std::fs::create_dir_all(&path).unwrap();
            Home {
                label: label.into(),
                path,
                origin,
            }
        };
        let (named, found) = (
            home("codex", crate::model::Origin::Named),
            home("codex-found", crate::model::Origin::Sibling),
        );
        let mut settings = settings(vec![], vec![named.clone(), found.clone()]);
        for home in [&named, &found] {
            std::fs::remove_dir(&home.path).unwrap();
        }
        let report = collect_from(&mut settings, ProcessSnapshot::default(), false);
        let ids: Vec<_> = report.homes.iter().map(|home| home.id.clone()).collect();
        assert_eq!(ids, [named.id(Provider::Codex)]);
    }

    #[test]
    fn a_report_is_complete_when_every_home_has_a_reading_or_no_plan_usage() {
        let home = |n: u8| HomeInfo {
            id: format!("codex-000000000000000{n}"),
            provider: Provider::Codex,
            label: format!("codex-{n}"),
            path: format!("/synthetic/{n}"),
            present: Some(true),
        };
        let row = |n: u8, observed: Option<u64>| AccountUsage {
            provider: Provider::Codex,
            home_id: home(n).id,
            profile: home(n).label,
            same_account: None,
            plan: None,
            windows: vec![],
            observed_at_ms: observed,
            source: "synthetic".into(),
            note: None,
            status: AccountStatus::default(),
            reset_credits: None,
            output: None,
            sign_in: None,
        };
        let report = |homes, rows| UsageReport::new(homes, rows, vec![], 1);
        assert!(!report(vec![], vec![]).complete());
        assert!(report(vec![home(1)], vec![row(1, Some(1))]).complete());
        assert!(!report(vec![home(1), home(2)], vec![row(1, Some(1)), row(2, None)]).complete());
        // A home without any entry is not complete either.
        assert!(!report(vec![home(1), home(2)], vec![row(1, Some(1))]).complete());

        // Each live outcome, as `ttam usage --json` prints it and as its exit
        // status says: (row, complete, observed_at_ms, error, unavailable).
        let unavailable = {
            let mut row = row(1, None);
            row.status.unavailable = Some("synthetic API key sign-in".into());
            row
        };
        let failed_with_reading = {
            let mut row = row(1, Some(7));
            row.status.error = Some("synthetic failure".into());
            row
        };
        let failed = {
            let mut row = row(1, None);
            row.status.error = Some("synthetic failure".into());
            row
        };
        let schemas = crate::wire::schema_check::Schemas::load();
        for (row, complete, observed, error, unavailable) in [
            (
                unavailable,
                true,
                None,
                None,
                Some("synthetic API key sign-in"),
            ),
            (
                failed_with_reading,
                true,
                Some(7),
                Some("synthetic failure"),
                None,
            ),
            (failed, false, None, Some("synthetic failure"), None),
        ] {
            let report = report(vec![home(1)], vec![row]);
            assert_eq!(report.complete(), complete, "{error:?} {unavailable:?}");
            let json = serde_json::to_value(&report).unwrap();
            schemas.assert_valid(crate::wire::schema_check::USAGE, None, &json);
            let entry = &json["account_usage"][0];
            assert_eq!(entry["observed_at_ms"], serde_json::json!(observed));
            assert_eq!(entry["status"]["error"], serde_json::json!(error));
            assert_eq!(
                entry["status"]["unavailable"],
                serde_json::json!(unavailable)
            );
        }
        // No home: incomplete, with nothing to report.
        let json = serde_json::to_value(report(vec![], vec![])).unwrap();
        schemas.assert_valid(crate::wire::schema_check::USAGE, None, &json);
        assert_eq!(json["homes"], serde_json::json!([]));
        assert_eq!(json["account_usage"], serde_json::json!([]));
    }

    #[test]
    fn homes_beyond_the_account_cap_keep_an_entry_that_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        let codex: Vec<Home> = (0..17)
            .map(|n| Home {
                label: format!("codex-{n}"),
                path: tmp.path().join(format!("codex-{n}")),
                origin: crate::model::Origin::Named,
            })
            .collect();
        let report = read(
            &settings(vec![], codex),
            false,
            vec![],
            &mut Looks::default(),
        );
        assert_eq!(report.homes.len(), 17);
        assert_eq!(report.account_usage.len(), 17);
        for (n, row) in report.account_usage.iter().enumerate() {
            assert_eq!(row.home_id, report.homes[n].id);
            assert!(row.observed_at_ms.is_none());
            let note = row.note.as_deref().unwrap();
            assert_eq!(note.contains("at most 16 homes"), n == 16, "{note}");
        }
        assert!(!report.complete());
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.message.contains("at most 16 homes"))
        );
    }

    #[test]
    fn live_antigravity_homes_beyond_the_cap_keep_an_entry_that_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        let mut settings = settings(vec![], vec![]);
        settings.homes[Provider::Antigravity] = (0..17)
            .map(|n| {
                let path = tmp.path().join(format!("antigravity-{n}"));
                std::fs::create_dir_all(&path).unwrap();
                Home {
                    label: format!("antigravity-{n}"),
                    path,
                    origin: crate::model::Origin::Named,
                }
            })
            .collect();
        settings.queries = PerProvider::from_fn(|provider| crate::settings::LiveQuery {
            enabled: provider == Provider::Antigravity,
            ..Default::default()
        });
        let report = read(&settings, true, vec![], &mut Looks::default());
        assert_eq!(report.homes.len(), 17);
        assert_eq!(report.account_usage.len(), 17);
        let last = &report.account_usage[16];
        assert_eq!(last.home_id, report.homes[16].id);
        assert!(last.observed_at_ms.is_none() && !last.status.refreshing);
        assert!(last.note.as_deref().unwrap().contains("at most 16 homes"));
    }
}
