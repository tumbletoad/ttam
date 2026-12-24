//! The machine the synthetic samples are read from: a Claude, a Codex, an
//! Antigravity, a Cursor and a Grok home in a temporary user home, filled
//! along one invented timeline, a set of invented processes, and TTAM's own
//! readers over them. Only what a reader takes as input is written here: the
//! records, the process facts (PID, creation token, start time, CPU and
//! memory), and what a provider answers a usage query. Every field a reader
//! or the account query service decides is theirs.
//!
//! The readers see the homes at their temporary paths. Since the home and
//! row IDs depend on those paths, each sample uses the paths and IDs of the
//! platform it depicts. No temporary path may reach a sample.

mod accounts;
mod monitor;
mod processes;
mod script;

use super::{HOUR, MIN, NOW, SESSION, Style, THREADS};
use crate::account_usage::AccountUsageCollector;
use crate::model::*;
use crate::platform::PidDomain;
use crate::providers::{cursor::fixture as cursor_files, database};
use crate::sign_in::SignIns;
use crate::usage::UsageReport;
use accounts::{
    BUSY_EXPIRES, GROK_EXPIRES, antigravity_sign_in, codex_sign_in, cursor_sign_in, grok_sign_in,
    scripted_service,
};
pub(super) use monitor::{Monitor, Pass};
use processes::{ANTIGRAVITY_SERVER, CODEX_SERVER, CURSOR_CLI, GROK, WAITING, processes};
use rusqlite::Connection;
use script::{Step, timeline};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

const RUN: &str = "wf_synthetic-0001";

/// The Antigravity conversation, which T3 Code runs through `agy acp`.
const AGY: &str = "5c0ffee0-1234-4abc-8def-000000000001";

/// The Grok TUI's session, in the folder of its working directory.
const GROK_SESSION: &str = "01a20000-9abc-7def-8123-000000000004";

/// The Cursor CLI's chat, in the folder of its working directory.
const CURSOR_CHAT: &str = "c0ffee00-5678-4abc-8def-000000000003";
const CURSOR_BUCKET: &str = "00112233445566778899aabbccddeeff";

/// The invented account IDs the sign-ins name. Only a hash of one is kept,
/// and none reaches a sample.
const CLAUDE_ACCOUNT: &str = "synthetic-claude-account";
const CLAUDE_ORGANIZATION: &str = "synthetic-claude-organization";
/// The invented token of the Claude sign-in, which no sample may hold.
const CLAUDE_TOKEN: &str = "sk-ant-oat01-synthetic-sample-token";
const CODEX_ACCOUNT: &str = "synthetic-codex-account";
const CODEX_FREE_ACCOUNT: &str = "synthetic-codex-free-account";

/// The reset of the Claude five-hour window.
const CLAUDE_FIVE_HOURS: u64 = NOW + 146 * MIN;

/// A process as the platform's scan gives it, with the CPU rate a scan
/// reads once it has seen the process before.
struct Process {
    info: ProcessInfo,
    cpu: f32,
}

/// A home of the machine: where the readers find it, and how the sample
/// lists it.
struct Place {
    reader: Home,
    sample: HomeInfo,
}

pub(super) struct Machine {
    /// The user home, which holds the default homes.
    dir: tempfile::TempDir,
    style: Style,
    claude: Place,
    codex: Place,
    spare: Place,
    antigravity: Place,
    cursor: Place,
    grok: Place,
    /// The homes only the usage report lists ([`Machine::with_more_accounts`]).
    more: Vec<Place>,
    project: String,
    transcript: PathBuf,
    session_dir: PathBuf,
    state: Connection,
    history: Connection,
    processes: Vec<Process>,
    owners: Vec<SessionOwner>,
    /// The process that holds the Antigravity conversation's database open.
    agy_owners: Vec<SessionOwner>,
    /// The Antigravity home's summary database.
    agy_summaries: Connection,
    /// The Antigravity conversation's database and its next step's index.
    agy_steps: (Connection, i64),
    /// The Cursor CLI that holds the chat's store open once it exists.
    cursor_cli: ProcessKey,
    /// What the platform of the machine's style names as the ownership
    /// evidence of a Cursor chat.
    cursor_evidence: &'static str,
    /// The Cursor chat as its store keeps it.
    cursor_chat: cursor_files::Chat,
    /// The Grok TUI that holds the session's events open once it exists.
    grok_cli: ProcessKey,
    /// What the platform of the machine's style names as the ownership
    /// evidence of a Grok session.
    grok_evidence: &'static str,
    /// Per thread: its rollout and the cumulative input, cached input and
    /// output its token counts reached.
    rollouts: HashMap<usize, (PathBuf, [u64; 3])>,
    script: VecDeque<(u64, Step)>,
}

impl Machine {
    pub(super) fn new(windows: bool) -> Self {
        let style = Style { windows };
        let dir = tempfile::tempdir().unwrap();
        let place = |provider, label: &str, rel: &str, present: bool| {
            let path = dir.path().join(rel);
            if present {
                fs::create_dir_all(&path).unwrap();
            }
            Place {
                reader: Home {
                    label: label.into(),
                    path,
                    origin: crate::model::Origin::Named,
                },
                sample: style.home(provider, label, rel, present),
            }
        };
        let claude = place(Provider::Claude, "claude", ".claude", true);
        let codex = place(Provider::Codex, "codex", ".codex", true);
        let spare = place(Provider::Codex, "spare", ".codex-spare", false);
        let antigravity = place(
            Provider::Antigravity,
            "antigravity-cli",
            ".gemini/antigravity-cli",
            true,
        );
        let cursor = place(Provider::Cursor, "cursor", ".cursor", true);
        let grok = place(Provider::Grok, "grok", ".grok", true);
        codex_sign_in(&codex.reader.path, CODEX_ACCOUNT);
        cursor_sign_in(dir.path());
        grok_sign_in(&grok.reader.path, GROK_EXPIRES);
        // The status line export is installed.
        fs::create_dir_all(statusline(dir.path())).unwrap();
        let project = style.path("projects/synthetic-project");
        // Claude Code names a project's directory after its working
        // directory, every character but a letter or digit a dash.
        let encoded: String = project
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let project_dir = claude.reader.path.join("projects").join(encoded);
        let session_dir = project_dir.join(SESSION);
        fs::create_dir_all(&session_dir).unwrap();
        let state = database::fixture(codex.reader.path.join("state_5.sqlite"));
        state
            .execute_batch(
                "CREATE TABLE threads (
                    id TEXT PRIMARY KEY, cwd TEXT, source TEXT, agent_path TEXT,
                    agent_nickname TEXT, agent_role TEXT, model TEXT, model_provider TEXT,
                    reasoning_effort TEXT, cli_version TEXT, history_mode TEXT,
                    tokens_used INTEGER, updated_at_ms INTEGER, rollout_path TEXT,
                    title TEXT, originator TEXT, first_user_message TEXT
                );
                CREATE TABLE thread_spawn_edges (
                    child_thread_id TEXT PRIMARY KEY, parent_thread_id TEXT, status TEXT
                );",
            )
            .unwrap();
        let history = database::fixture(codex.reader.path.join("thread_history_1.sqlite"));
        history
            .execute_batch(
                "CREATE TABLE thread_turns (
                    thread_id TEXT, turn_id TEXT, rollout_ordinal INTEGER, status TEXT,
                    started_at INTEGER, completed_at INTEGER, root_turn_id TEXT,
                    error_json TEXT, preview TEXT,
                    PRIMARY KEY(thread_id, turn_id)
                );
                CREATE INDEX idx_thread_turns_page ON thread_turns(thread_id, rollout_ordinal);
                CREATE TABLE thread_items (
                    thread_id TEXT, turn_id TEXT, item_id TEXT, rollout_ordinal INTEGER,
                    item_type TEXT, updated_at_ordinal INTEGER, started_at_ms INTEGER,
                    completed_at_ms INTEGER, item_json TEXT,
                    PRIMARY KEY(thread_id, turn_id, item_id)
                );
                CREATE INDEX idx_thread_items_updated_page
                    ON thread_items(thread_id, updated_at_ordinal);",
            )
            .unwrap();
        // agy 1.5.14's tables, with only the columns the reader takes.
        let agy_summaries =
            database::fixture(antigravity.reader.path.join("conversation_summaries.db"));
        agy_summaries
            .execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id text, title text NOT NULL DEFAULT '',
                    step_count integer NOT NULL DEFAULT 0, workspace_uris text NOT NULL,
                    status text NOT NULL DEFAULT '', agent_name text NOT NULL DEFAULT '',
                    parent_conversation_id text NOT NULL DEFAULT '',
                    not_fully_idle numeric NOT NULL DEFAULT false,
                    killed numeric NOT NULL DEFAULT false,
                    PRIMARY KEY (conversation_id));",
            )
            .unwrap();
        let conversations = antigravity.reader.path.join("conversations");
        fs::create_dir_all(&conversations).unwrap();
        let agy_steps = database::fixture(conversations.join(format!("{AGY}.db")));
        agy_steps
            .execute_batch(
                "CREATE TABLE steps (idx integer, step_type integer NOT NULL DEFAULT 0,
                    status integer NOT NULL DEFAULT 0, metadata blob, step_payload blob,
                    PRIMARY KEY (idx));",
            )
            .unwrap();
        let mut processes = processes(&style, &project, &claude.reader.path);
        for process in &mut processes[CURSOR_CLI..WAITING] {
            process.info.provider_home = Some(crate::model::ProcessHome::Resolved(
                cursor.reader.path.clone(),
            ));
        }
        let server = processes[CODEX_SERVER].info.key;
        let agy_server = processes[ANTIGRAVITY_SERVER].info.key;
        let cursor_cli = processes[CURSOR_CLI].info.key;
        processes[GROK].info.provider_home = Some(crate::model::ProcessHome::Resolved(
            grok.reader.path.clone(),
        ));
        let grok_cli = processes[GROK].info.key;
        let grok_evidence = if windows {
            crate::platform::GROK_OWNER_WINDOWS
        } else {
            crate::platform::GROK_OWNER_LINUX
        };
        let evidence = if windows {
            crate::platform::CODEX_WRITER_OWNER_WINDOWS
        } else {
            crate::platform::CODEX_WRITER_OWNER_LINUX
        };
        let agy_owners = vec![SessionOwner {
            session_id: AGY.into(),
            owner: agy_server,
            evidence: if windows {
                crate::platform::ANTIGRAVITY_OWNER_WINDOWS
            } else {
                crate::platform::ANTIGRAVITY_OWNER_LINUX
            }
            .into(),
            rollout_path: None,
        }];
        let cursor_evidence = if windows {
            crate::platform::CURSOR_OWNER_WINDOWS
        } else {
            crate::platform::CURSOR_OWNER_LINUX
        };
        let owners = THREADS
            .iter()
            .map(|thread| SessionOwner {
                session_id: (*thread).into(),
                owner: server,
                evidence: evidence.into(),
                rollout_path: None,
            })
            .collect();
        Self {
            transcript: project_dir.join(format!("{SESSION}.jsonl")),
            dir,
            style,
            claude,
            codex,
            spare,
            antigravity,
            cursor,
            grok,
            more: Vec::new(),
            project,
            session_dir,
            state,
            history,
            processes,
            owners,
            agy_owners,
            agy_summaries,
            agy_steps: (agy_steps, 0),
            cursor_cli,
            cursor_evidence,
            grok_cli,
            grok_evidence,
            cursor_chat: cursor_files::Chat {
                messages: Vec::new(),
                in_flight: None,
                context: None,
                run: Some(cursor_files::Run::new(1, Some(1), None)),
            },
            rollouts: HashMap::new(),
            script: {
                let steps = timeline();
                assert!(
                    steps.is_sorted_by_key(|(at, _)| *at),
                    "the timeline is in time order"
                );
                steps.into()
            },
        }
    }

    /// Everything the timeline makes happen up to `at`.
    pub(super) fn until(&mut self, at: u64) {
        while self.script.front().is_some_and(|(when, _)| *when <= at) {
            let (when, step) = self.script.pop_front().unwrap();
            self.happen(when, step);
        }
    }

    /// The collector's note on the home that is missing.
    pub(super) fn absent(&self) -> Vec<Diagnostic> {
        crate::homes::absent(
            Provider::Codex,
            std::slice::from_ref(&self.spare.reader),
            &mut crate::homes::Looks::default(),
        )
    }

    /// The machine of the usage report: also a Claude home whose own settings
    /// hand Claude Code a gateway, a Codex home on the Free plan,
    /// an Antigravity profile whose sign-in has expired, one whose sign-in
    /// names no account, and a Grok home of the Grok account whose request
    /// the service turns away. TTAM finds none of these, so they are
    /// configured.
    pub(super) fn with_more_accounts(mut self) -> Self {
        let place = |provider, label: &str, rel: &str| {
            let path = self.dir.path().join(rel);
            fs::create_dir_all(&path).unwrap();
            Place {
                reader: Home {
                    label: label.into(),
                    path,
                    origin: crate::model::Origin::Named,
                },
                sample: self.style.home(provider, label, rel, true),
            }
        };
        let hub = place(Provider::Claude, "hub", ".claude-hub");
        crate::claude_settings::tests::save(
            &hub.reader.path,
            &crate::claude_settings::tests::gateway(),
        );
        let free = place(Provider::Codex, "free", ".codex-free");
        codex_sign_in(&free.reader.path, CODEX_FREE_ACCOUNT);
        let expired = place(
            Provider::Antigravity,
            "expired",
            "profiles/expired/antigravity-acp",
        );
        antigravity_sign_in(&expired.reader.path, true, NOW - 2 * HOUR);
        let shared = place(
            Provider::Antigravity,
            "shared",
            "profiles/shared/antigravity-acp",
        );
        antigravity_sign_in(&shared.reader.path, false, NOW - 10 * MIN);
        let busy = place(Provider::Grok, "busy", ".grok-busy");
        grok_sign_in(&busy.reader.path, BUSY_EXPIRES);
        self.more = vec![hub, free, expired, shared, busy];
        self
    }

    /// The homes in the order TTAM lists them: by provider, the configured
    /// homes first. The missing home and those of the usage report are
    /// configured; the default homes are found.
    fn places(&self) -> Vec<&Place> {
        let mut places: Vec<&Place> = std::iter::once(&self.spare).chain(&self.more).collect();
        places.extend([
            &self.claude,
            &self.codex,
            &self.antigravity,
            &self.cursor,
            &self.grok,
        ]);
        places.sort_by_key(|place| {
            Provider::ALL
                .iter()
                .position(|provider| *provider == place.sample.provider)
        });
        places
    }

    /// The homes as a snapshot lists them.
    pub(super) fn homes(&self) -> Vec<HomeInfo> {
        self.places()
            .into_iter()
            .map(|place| place.sample.clone())
            .collect()
    }

    /// The homes as the readers see them.
    fn reader_homes(&self) -> PerProvider<Vec<Home>> {
        let mut homes = PerProvider::<Vec<Home>>::default();
        for place in self.places() {
            homes[place.sample.provider].push(place.reader.clone());
        }
        homes
    }

    /// Who signs in: the user home that holds the default homes, and no
    /// `CLAUDE_CONFIG_DIR`.
    fn sign_ins(&self) -> SignIns {
        SignIns::new(Some(self.dir.path().into()), None)
    }

    /// `usage --json` made at [`NOW`]: it reads the accounts and starts
    /// every home's query a moment before, and the answers come a second
    /// before the report.
    pub(super) fn usage_report(&mut self) -> UsageReport {
        const STARTED: u64 = NOW - 1_500;
        fn answered() -> u64 {
            NOW - 1_000
        }
        self.until(STARTED);
        let mut sign_ins = self.sign_ins();
        let service = scripted_service(self, answered);
        let base = Instant::now();
        // The report reads the clock as it reads the accounts, starts the
        // queries, and is made.
        let reads = std::cell::Cell::new(0);
        let clock = || {
            reads.set(reads.get() + 1);
            if reads.get() <= 2 {
                Moment {
                    at_ms: STARTED,
                    at: base,
                }
            } else {
                Moment {
                    at_ms: NOW,
                    at: base + Duration::from_millis(NOW - STARTED),
                }
            }
        };
        let mut report = crate::usage::report(
            &self.reader_homes(),
            &mut crate::homes::Looks::default(),
            &mut sign_ins,
            AccountUsageCollector::with_cache_home(None),
            Some(service),
            self.absent(),
            &clock,
        );
        let homes = self.places();
        let sample = |provider: Provider, id: &str| {
            homes
                .iter()
                .find(|place| place.sample.provider == provider && place.reader.id(provider) == id)
                .map(|place| place.sample.clone())
                .unwrap_or_else(|| panic!("{id} is no home of the machine"))
        };
        for home in &mut report.homes {
            *home = sample(home.provider, &home.id);
        }
        for account in &mut report.account_usage {
            account.home_id = sample(account.provider, &account.home_id).id;
            account.same_account = account
                .same_account
                .take()
                .map(|id| sample(account.provider, &id).id);
        }
        let text = serde_json::to_string(&report).unwrap();
        self.assert_private_text(&text);
        report
    }

    fn sessions(&self) -> PathBuf {
        let path = self.claude.reader.path.join("sessions");
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn run(&self) -> PathBuf {
        self.session_dir.join("subagents/workflows").join(RUN)
    }

    /// The `pidDomain` Claude Code writes on this style's platform.
    fn pid_domain(&self) -> String {
        if self.style.windows {
            "win32:synthetic-host".into()
        } else {
            "linux:0123456789abcdef0123456789abcdef:pid:[4026531836]".into()
        }
    }

    /// The PID domain of this style's platform, as TTAM reads it there.
    fn domain(&self) -> PidDomain {
        PidDomain {
            platform: if self.style.windows { "win32" } else { "linux" },
            host: None,
            namespace: None,
        }
    }
}

/// The status line export's directory under the user home `user`.
fn statusline(user: &Path) -> PathBuf {
    crate::claude_status::directory(None, user)
}

/// The store of the Cursor chat in the Cursor home `home`.
fn cursor_store(home: &Path) -> PathBuf {
    home.join("chats")
        .join(CURSOR_BUCKET)
        .join(CURSOR_CHAT)
        .join("store.db")
}

impl Machine {
    /// Nothing of the temporary directory or the host reaches a sample: not
    /// its path, not a home ID derived from it, not the host's boot, and no
    /// invented secret or account.
    fn assert_private(&self, s: &Snapshot, verdicts: &[Verdict]) {
        self.assert_private_text(&serde_json::to_string(&(s, verdicts)).unwrap());
    }

    fn assert_private_text(&self, text: &str) {
        let root = self.dir.path();
        let mut forms = vec![
            root.display().to_string(),
            root.display().to_string().replace('\\', "/"),
            serde_json::to_string(&root.display().to_string()).unwrap(),
            crate::antigravity_sign_in::tests::TOKEN.into(),
            crate::antigravity_sign_in::tests::EMAIL.into(),
            crate::token_usage::tests::SIGNATURE.into(),
            crate::grok_sign_in::tests::USER.into(),
            CLAUDE_ACCOUNT.into(),
            CLAUDE_ORGANIZATION.into(),
            CLAUDE_TOKEN.into(),
            CODEX_ACCOUNT.into(),
            CODEX_FREE_ACCOUNT.into(),
        ];
        forms.extend(
            self.places()
                .into_iter()
                .map(|place| place.reader.id(place.sample.provider)),
        );
        // Row IDs on a Linux host name its boot.
        forms.extend(crate::platform::boot_namespace().map(String::from));
        for form in forms {
            let form = form.trim_matches('"');
            assert!(!text.contains(form), "the sample holds {form}");
        }
    }
}

/// Write `text` to `path` as the provider does at `at`, its modification
/// time `at`.
fn write(path: &Path, text: &str, at: u64) {
    fs::write(path, text).unwrap();
    touch(path, at);
}

/// Append the record `line` to `path` at `at`.
fn append(path: &Path, line: &str, at: u64) {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{line}").unwrap();
    drop(file);
    touch(path, at);
}

fn touch(path: &Path, at: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(at))
        .unwrap();
}

fn turn_id(thread: usize, ordinal: i64) -> String {
    format!(
        "019a0000-0000-7000-9000-{:012x}",
        thread as i64 * 0x100 + ordinal
    )
}

/// `ms` as Claude Code and Codex write a moment: RFC 3339 in UTC with
/// milliseconds.
fn iso(ms: u64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).unwrap();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        ms % 1_000
    )
}
