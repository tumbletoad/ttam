#[cfg(test)]
mod tests;

use super::read::{
    Budget, CYCLE_BYTES, MAX_ENTRIES, MAX_FILES, MAX_RECORD, Stamp, file_stamp, listing,
    malformed_metadata, metadata_bytes,
};
use super::{ClaudeCollector, Scalar, Unplaced};
use crate::model::{
    Home, ProcessInfo, ProcessKey, Provider, ProviderResult, Verdict, VerdictStatus,
};
use crate::platform::PidDomain;
use crate::providers::is_uuid as uuid;
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::PathBuf;

/// The evidence a registration gives in the process domain `domain`. Its
/// `procStart` is the decimal native creation token that `ProcessKey.started`
/// also holds: Linux start ticks, or on Windows the process creation FILETIME
/// (qualified 2026-11-13 against GetProcessTimes on live Claude Code
/// 2.1.322/2.1.323 processes: all equal, as decimal strings). On macOS it
/// names the start to the second ([`registered_start`]).
pub(super) fn registration_evidence(domain: &PidDomain) -> &'static str {
    match domain.platform {
        "linux" => "Linux registration PID and exact start ticks",
        "win32" => "Windows registration PID and exact creation FILETIME",
        "darwin" => "macOS registration PID and start time to the second",
        _ => "registration PID and exact native creation identity",
    }
}

/// The start a registration's `procStart` names and the same of a process
/// whose native creation token is `token`, in the terms of the platform the
/// registration's `pidDomain` names. Claude Code 2.1.337 on macOS 27 writes
/// `ps -o lstart` text in UTC, to the second (`Mon Dec  7 01:15:48 2026`,
/// observed 2026-12-07), and the token there is microseconds since the
/// epoch. Elsewhere, and without a domain, it is the token itself.
fn registered_start(proc_start: &Scalar, platform: Option<&str>, token: u64) -> Option<(u64, u64)> {
    match platform {
        Some("darwin") => {
            let Scalar::Text(text) = proc_start else {
                return None;
            };
            Some((lstart_seconds(text)?, token / 1_000_000))
        }
        _ => Some((proc_start.number()?, token)),
    }
}

/// Unix seconds of a UTC time written as `ps -o lstart` writes it.
fn lstart_seconds(text: &str) -> Option<u64> {
    let [weekday, month, day, clock, year] = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .try_into()
        .ok()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|name| *name == month)?;
    let date = time::Date::from_calendar_date(
        year.parse().ok()?,
        time::Month::try_from(u8::try_from(month + 1).ok()?).ok()?,
        day.parse().ok()?,
    )
    .ok()?;
    let [hour, minute, second] = clock
        .split(':')
        .map(|part| part.parse().ok())
        .collect::<Option<Vec<u8>>>()?
        .try_into()
        .ok()?;
    let time = time::Time::from_hms(hour, minute, second).ok()?;
    if !date.weekday().to_string().starts_with(weekday) || weekday.len() != 3 {
        return None;
    }
    u64::try_from(date.with_time(time).assume_utc().unix_timestamp()).ok()
}

/// What a home's registration pass read this cycle, and its allowance and
/// findings so far.
#[derive(Default)]
pub(super) struct Pass {
    pub(super) budget: Budget,
    pub(super) out: ProviderResult,
    /// Registrations in native filename order.
    pub(super) read: Vec<(OsString, Registration)>,
    /// Whether `read` is every registration of the home: the listing was
    /// whole and each file could be read. An incomplete pass proves nothing
    /// by absence, so placement and the startup-argument fallback consult it.
    pub(super) complete: bool,
}

#[derive(Default)]
pub(super) struct RegistrationCache {
    /// Only complete reads. None means malformed, never evidence of absence.
    files: HashMap<PathBuf, (Stamp, Option<Registration>)>,
    retry: usize,
}

impl RegistrationCache {
    /// Recheck one malformed file in turn, even if a repair kept its stamp.
    fn retry_one(&mut self, paths: &[PathBuf]) {
        if self.files.values().all(|(_, reg)| reg.is_some()) {
            return;
        }
        let start = self.retry.min(paths.len());
        let mut order = (start..paths.len()).chain(0..start);
        if let Some(i) = order.find(|&i| matches!(self.files.get(&paths[i]), Some((_, None)))) {
            self.files.remove(&paths[i]);
            self.retry = i + 1;
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Registration {
    pub(super) pid: u32,
    pub(super) session_id: String,
    proc_start: Option<Scalar>,
    #[serde(default)]
    pid_domain: Option<serde_json::Value>,
    pub(super) cwd: Option<String>,
    pub(super) name: Option<String>,
    pub(super) version: Option<String>,
    pub(super) kind: Option<String>,
    pub(super) entrypoint: Option<String>,
    pub(super) status: Option<String>,
    #[serde(default)]
    pub(super) waiting_for: Option<serde_json::Value>,
    pub(super) started_at: Option<Scalar>,
    status_updated_at: Option<Scalar>,
}

impl Registration {
    /// When it got its status, which it keeps while nothing changes: a time
    /// long ago is no doubt about it.
    pub(super) fn status_at(&self) -> Option<u64> {
        self.status_updated_at.as_ref().and_then(Scalar::timestamp)
    }
}

impl ClaudeCollector {
    /// The registration pass of `home` for this cycle: its `sessions/`
    /// registrations within the home's allowance, reusing unchanged files.
    /// Collection continues with the same allowance. Run for every home
    /// before [`Self::place`].
    pub fn read_registrations(&mut self, home: &Home, processes: &[ProcessInfo]) {
        let pass = self.registration_pass(home, processes);
        self.passes.insert(home.path.clone(), pass);
    }

    pub(super) fn registration_pass(&mut self, home: &Home, processes: &[ProcessInfo]) -> Pass {
        let mut pass = Pass::default();
        let paths = registration_paths(home, processes, &mut pass);
        let cache = self
            .registration_cache
            .entry(home.path.clone())
            .or_default();
        cache.retry_one(&paths);
        let mut previous = std::mem::take(&mut cache.files);
        for path in paths {
            let name = path.file_name().unwrap_or_default().to_owned();
            let stamp = file_stamp(&path);
            let record = match previous.remove(&path) {
                Some((old, parsed)) if Some(old) == stamp => Ok(parsed),
                _ => metadata_bytes(&path, &mut pass.budget, &mut pass.out)
                    .map(|bytes| serde_json::from_slice(&bytes).ok()),
            };
            let result = record.and_then(|parsed| {
                if let Some(stamp) = stamp {
                    cache.files.insert(path, (stamp, parsed.clone()));
                }
                parsed.ok_or_else(|| malformed_metadata(&mut pass.out))
            });
            match result {
                Ok(reg) => pass.read.push((name, reg)),
                Err(reason) => {
                    pass.complete = false;
                    pass.out.verdict(Verdict::new(
                        Provider::Claude,
                        registration_subject(&name),
                        VerdictStatus::Unknown,
                        format!("registration not usable: {reason}"),
                    ));
                }
            }
        }
        // Read priority must not change the order of the evidence.
        pass.read.sort_by(|a, b| a.0.cmp(&b.0));
        pass
    }

    /// Give each Claude Code CLI one home for this cycle, from what the
    /// homes' registration passes read: one process incarnation belongs to
    /// exactly one home. A process whose environment named its home keeps
    /// it. Otherwise the homes with a registration of this incarnation (PID
    /// and creation identity), whatever its session, decide: one such home
    /// becomes its home, and with several it is shown in none. Absence proves
    /// something only when every listed home that may hold a registration was
    /// read completely: otherwise, also while a home could not be looked at,
    /// a process with fewer than two registering homes stays unknown this
    /// cycle. Returns the processes left without a home and why.
    pub fn place(
        &mut self,
        homes: &crate::homes::PassHomes,
        processes: &mut [ProcessInfo],
    ) -> HashMap<ProcessKey, Unplaced> {
        self.stale.clear();
        let homes_read = &homes.read;
        let complete = homes_read.iter().all(|home| {
            self.passes
                .get(&home.path)
                .is_some_and(|pass| pass.complete)
        });
        let mut unplaced = HashMap::new();
        for process in processes
            .iter_mut()
            .filter(|p| coding_cli(p) && p.provider_home.is_none() && p.key.started != 0)
        {
            let registering: Vec<&Home> = homes_read
                .iter()
                .filter(|home| {
                    self.passes.get(&home.path).is_some_and(|pass| {
                        pass.read.iter().any(|(_, reg)| {
                            reg.pid == process.key.pid
                                && match_registration(reg, Some(process), &self.domain).is_ok()
                        })
                    })
                })
                .collect();
            match registering.as_slice() {
                [] | [_] if !homes.unknown.is_empty() => {
                    unplaced.insert(process.key, Unplaced::HomeNotLookedAt);
                }
                [] if complete => {}
                [home] if complete => {
                    process.provider_home =
                        Some(crate::model::ProcessHome::Resolved(home.path.clone()));
                }
                [] | [_] => {
                    unplaced.insert(process.key, Unplaced::Incomplete);
                }
                many => {
                    unplaced.insert(process.key, Unplaced::Several(many.len()));
                }
            }
        }
        self.unplaced = unplaced.clone();
        unplaced
    }

    /// Stale registrations of an unplaced process's PID, for the details of
    /// the one decision on it. Complete once every home was collected.
    pub fn stale_registrations(&self, key: ProcessKey) -> &[String] {
        self.stale.get(&key).map_or(&[], Vec::as_slice)
    }

    /// The one decision on a Claude Code CLI that owns no row and that no
    /// collected home decided on.
    pub(super) fn unowned_decision(
        &self,
        process: &ProcessInfo,
        listed: &[Home],
        present: &[Home],
        looks: &mut crate::homes::Looks,
    ) -> Option<Verdict> {
        let unplaced = self.unplaced.get(&process.key);
        if unplaced.is_none()
            && process
                .home()
                .is_some_and(|home| crate::homes::listed(present, home))
        {
            return None;
        }
        let reason = match (unplaced, process.home()) {
            (Some(Unplaced::Several(homes)), _) => format!(
                "live Claude Code CLI that {homes} homes register, while its environment does not say which it uses; shown in none"
            ),
            (Some(Unplaced::Incomplete), _) => "live Claude Code CLI whose environment does not say its home, while the registration evidence is incomplete this cycle: a home's registration pass did not read every registration".into(),
            (Some(Unplaced::HomeNotLookedAt), _) => "live Claude Code CLI whose environment does not say its home, while a listed home that could register it could not be looked at this cycle".into(),
            (None, Some(_)) => match crate::providers::home_not_read(process, listed, looks) {
                Some(home) => format!("live Claude Code CLI {home}"),
                None => "live Claude Code CLI in a home that is not collected".into(),
            },
            (None, None) => "live Claude Code CLI whose home is unknown: its environment could not be read, and no session registration in a collected home names it".into(),
        };
        let verdict = Verdict::new(Provider::Claude, "process", VerdictStatus::Unknown, reason)
            .process(process.key);
        Some(
            self.stale_registrations(process.key)
                .iter()
                .fold(verdict, |verdict, stale| verdict.detail(stale.clone())),
        )
    }
}

pub(super) fn registration_subject(name: &OsStr) -> String {
    format!("registration {}", name.to_string_lossy())
}

/// Claude writes `sessions/<pid>.json`. Use that name only to schedule reads:
/// the contents still have to match the live process and its creation time.
fn registration_paths(home: &Home, processes: &[ProcessInfo], pass: &mut Pass) -> Vec<PathBuf> {
    let dir = home.path.join("sessions");
    let (mut paths, complete) = listing(&dir, &mut pass.budget, &mut pass.out);
    pass.complete = complete;
    paths.retain(|path| path.extension().is_some_and(|ext| ext == "json"));
    let limited = pass.budget.entries == MAX_ENTRIES;
    // No scheduling work when even the largest records would all fit.
    if !limited && paths.len() <= MAX_FILES.min(CYCLE_BYTES / MAX_RECORD) {
        return paths;
    }
    // Keep the first names independently of process enumeration order.
    let mut wanted = BTreeSet::new();
    for p in processes {
        if p.key.started != 0 && coding_cli(p) && uses_home(p, home) {
            wanted.insert(dir.join(format!("{}.json", p.key.pid)));
            if wanted.len() > MAX_FILES {
                wanted.pop_last();
            }
        }
    }
    let (mut first, rest): (Vec<_>, Vec<_>) =
        paths.into_iter().partition(|path| wanted.remove(path));
    if limited {
        // Look up at most MAX_FILES exact names outside the prefix, without
        // extending the listing or treating it as proof of absence.
        first.extend(
            wanted
                .into_iter()
                .filter(|path| fs::symlink_metadata(path).is_ok_and(|m| m.is_file())),
        );
        first.sort_unstable();
    }
    first.extend(rest);
    first.truncate(MAX_ENTRIES);
    first
}

/// Why a registration was not accepted as a root's identity.
pub(super) enum Mismatch {
    NoProcess,
    NotClaude,
    NoCreationIdentity,
    InvalidSession,
    NoProcStart,
    ProcStart { registered: u64, actual: u64 },
    Domain(&'static str),
}

impl Mismatch {
    pub(super) fn status(&self) -> VerdictStatus {
        match self {
            Self::NoCreationIdentity => VerdictStatus::Unknown,
            _ => VerdictStatus::Rejected,
        }
    }
    pub(super) fn reason(&self) -> String {
        match self {
            Self::NoProcess => "no live Claude Code session candidate has this PID (stale registration, PID reused by an unrelated process, or a usage query of TTAM's)".into(),
            Self::NotClaude => "the PID belongs to a process that is not a Claude Code CLI (PID reuse or desktop helper)".into(),
            Self::NoCreationIdentity => "process creation identity is unavailable".into(),
            Self::InvalidSession => "registration has an invalid session UUID".into(),
            Self::NoProcStart => "registration has no procStart in its platform's form, so its process identity cannot be verified".into(),
            Self::ProcStart { registered, actual } => format!(
                "registration procStart {registered} differs from the process creation identity {actual} (PID reused or stale registration)"
            ),
            Self::Domain(component) => format!("registration pidDomain is from {component}"),
        }
    }
    pub(super) fn diagnostic(&self) -> Option<&'static str> {
        match self {
            Self::NoProcess | Self::NotClaude => None,
            Self::NoCreationIdentity => {
                Some("process creation identity is unavailable; owner omitted")
            }
            Self::InvalidSession => Some("registration has an invalid session UUID"),
            Self::NoProcStart | Self::ProcStart { .. } => {
                Some("registration process creation identity does not match")
            }
            Self::Domain(_) => {
                Some("registration pidDomain is from another machine, host or PID namespace")
            }
        }
    }
}

/// Exact identity only: live Claude CLI PID, the same decimal native creation
/// token, and a matching (or absent) process domain.
pub(super) fn match_registration<'a>(
    reg: &Registration,
    process: Option<&'a ProcessInfo>,
    domain: &PidDomain,
) -> Result<&'a ProcessInfo, Mismatch> {
    let p = process.ok_or(Mismatch::NoProcess)?;
    if !coding_cli(p) {
        return Err(Mismatch::NotClaude);
    }
    if p.key.started == 0 {
        return Err(Mismatch::NoCreationIdentity);
    }
    if !uuid(&reg.session_id) {
        return Err(Mismatch::InvalidSession);
    }
    let pid_domain = match &reg.pid_domain {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err(Mismatch::Domain("an unrecognized pidDomain format")),
    };
    domain.check(pid_domain).map_err(Mismatch::Domain)?;
    let platform = pid_domain.map(|domain| domain.split(':').next().unwrap_or(domain));
    let (registered, actual) = reg
        .proc_start
        .as_ref()
        .and_then(|start| registered_start(start, platform, p.key.started))
        .ok_or(Mismatch::NoProcStart)?;
    if registered != actual {
        return Err(Mismatch::ProcStart { registered, actual });
    }
    Ok(p)
}

pub(super) fn coding_cli(p: &ProcessInfo) -> bool {
    crate::platform::provider_for_process(p) == Some(Provider::Claude)
}

/// Whether a process uses `home`. Both are resolved paths once they exist
/// (see [`crate::homes::settle`]); a process whose home is unknown, and that
/// [`ClaudeCollector::place`] could not place, uses none.
pub(super) fn uses_home(p: &ProcessInfo, home: &Home) -> bool {
    p.home()
        .is_some_and(|path| crate::wire::home_key(path) == crate::wire::home_key(&home.path))
}

pub(super) fn argument_session(args: &[String]) -> Option<(String, bool)> {
    let mut found: Option<(String, bool)> = None;
    for (i, arg) in args.iter().enumerate() {
        for (flag, resumed) in [("--session-id", false), ("--resume", true)] {
            let value = if arg == flag {
                args.get(i + 1).map(String::as_str)
            } else {
                arg.strip_prefix(&format!("{flag}="))
            };
            if let Some(value) = value.filter(|s| uuid(s)) {
                match &mut found {
                    Some((old, was_resumed)) if old == value => *was_resumed |= resumed,
                    Some(_) => return None,
                    None => found = Some((value.into(), resumed)),
                }
            }
        }
    }
    found
}

/// Whether a registration shows a turn of the session it names now, else
/// what it shows. Claude Code 2.1.330 writes `idle` as the process starts,
/// with `statusUpdatedAt` a few ms before `startedAt`, `busy` when a prompt
/// arrives and `idle` with a later update at the end of a turn. It keeps the
/// status when `/clear` gives the process another session, and writes it
/// again with a fresh time when a dialog opens or closes, so a later `idle`
/// shows a turn only for a process that keeps no transcript
/// (docs/design.md).
pub(super) fn turn_shown(reg: &Registration, keeps_transcript: bool) -> Result<(), &'static str> {
    let at = |value: &Option<Scalar>| value.as_ref().and_then(Scalar::timestamp);
    let later = matches!(
        (at(&reg.started_at), at(&reg.status_updated_at)),
        (Some(started), Some(updated)) if updated > started
    );
    match reg.status.as_deref() {
        Some("busy") => Ok(()),
        Some("idle") if later && !keeps_transcript => Ok(()),
        Some("idle") if later => {
            Err("registration: shows no turn (a later idle shows one only without a transcript)")
        }
        _ => Err("registration: shows no turn"),
    }
}
