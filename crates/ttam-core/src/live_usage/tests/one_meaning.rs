//! What `live` means for every provider TTAM asks other than Claude,
//! whose own rules `claude.rs` tests: a reading under five minutes old at
//! the output's clock that nothing stands against.

use super::*;

/// The wall clock a test starts at.
const T0: u64 = 1_800_000_000_000;

/// What one query of TTAM's finds. Codex, asked through its
/// executable, has only `Read`, `Fail` and `SignedOut`.
#[derive(Clone, Copy, Debug)]
enum Outcome {
    Read,
    /// A server error, or for Codex an answer that is not one.
    Fail,
    /// The service turns the request away.
    Refuse,
    /// The service does not accept the credential: a 401.
    Reject,
    /// No answer in time.
    TimedOut,
    /// The service cannot be reached.
    Unreachable,
    /// An answer that is not a usage report.
    Garbled,
    /// Codex finds no signed-in account.
    SignedOut,
}

/// One home of `provider` in `root`, whose sign-in names one
/// account, asked through a script of `outcomes` on the clock
/// `wall`, which also shows the rows; with how often it was asked.
fn edge(
    provider: Provider,
    root: &Path,
    wall: fn() -> u64,
    outcomes: &[Outcome],
) -> (Live, Home, Arc<std::sync::atomic::AtomicUsize>) {
    let body = |outcome: &Outcome| match outcome {
        Outcome::Read => match provider {
            Provider::Antigravity => summary(),
            Provider::Cursor => period_usage(),
            Provider::Grok => grok_billing("16.0"),
            Provider::Claude | Provider::Codex => unreachable!(),
        },
        Outcome::Fail => Err(HttpError::status(500)),
        Outcome::Refuse => refused(429, Some(30)),
        Outcome::Reject => Err(HttpError::status(401)),
        Outcome::TimedOut => Err(HttpError::TimedOut),
        Outcome::Unreachable => Err(HttpError::Unreachable),
        Outcome::Garbled => Ok(b"not a usage report".to_vec()),
        Outcome::SignedOut => unreachable!("Codex only"),
    };
    let answers = || scripted(outcomes.iter().map(body).collect(), false);
    let (mut service, home, asked) = match provider {
        Provider::Codex => {
            let home = home(root, ".codex");
            sign_in(&home.path, "synthetic-edge");
            let queue: std::sync::Mutex<std::collections::VecDeque<Outcome>> =
                std::sync::Mutex::new(outcomes.iter().copied().collect());
            let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = Arc::clone(&asked);
            let lines: Lines = Arc::new(move |_, _| {
                counted.fetch_add(1, Ordering::SeqCst);
                match queue.lock().unwrap().pop_front() {
                Some(Outcome::Read) => vec![
                    r#"{"id":0,"result":{"userAgent":"codex_app_server/0.167.1"}}"#.into(),
                    r#"{"id":1,"result":{"account":{"type":"chatgpt","planType":"plus"}}}"#.into(),
                    r#"{"id":2,"result":{"rateLimitsByLimitId":{"codex":{"limitId":"codex","primary":{"usedPercent":12,"windowDurationMins":300}}}}}"#.into(),
                ],
                Some(Outcome::SignedOut) => vec![
                    r#"{"id":0,"result":{"userAgent":"codex_app_server/0.167.1"}}"#.into(),
                    r#"{"id":1,"result":{"account":null}}"#.into(),
                ],
                _ => vec!["not an answer".into()],
            }
            });
            let mut service = Live::new(LiveUsageService::new(
                None,
                PerProvider::claude_codex(Vec::new(), vec![home.clone()]),
                &PerProvider::default(),
            ));
            service.sources[Provider::Codex] = Some(Ok(Source::Script {
                child: Executable::Codex,
                lines,
                at: wall,
            }));
            (service, home, asked)
        }
        Provider::Antigravity => {
            let home = home(root, "antigravity");
            agy_sign_in(
                &home.path,
                "ya29.synthetic-edge",
                "edge@example.invalid",
                VALID,
            );
            let mut service = agy_service(vec![home.clone()], scripted(vec![], false).0);
            let (answers, asked) = answers();
            service.sources[provider] = Some(Ok(Source::Reader(Reader::Antigravity(Arc::new(
                QuotaReader::with_transport(Box::new(answers)).on_clock(wall),
            )))));
            (service, home, asked)
        }
        Provider::Cursor => {
            cursor_sign_in(root, "synthetic|cursor-edge", 4_000_000_000);
            let (mut service, home) = cursor_service(root, scripted(vec![], false).0);
            let (answers, asked) = answers();
            service.sources[provider] = Some(Ok(Source::Reader(Reader::Cursor(Arc::new(
                UsageReader::with_transport(Box::new(answers)).on_clock(wall),
            )))));
            (service, home, asked)
        }
        Provider::Grok => {
            let (mut service, home) = grok_service(root, scripted(vec![], false).0);
            grok_sign_in(&home, "synthetic-grok-edge", VALID);
            let (answers, asked) = answers();
            service.sources[provider] = Some(Ok(Source::Reader(Reader::Grok(Arc::new(
                BillingReader::with_transport(Box::new(answers)).on_clock(wall),
            )))));
            (service, home, asked)
        }
        Provider::Claude => unreachable!("Claude has rules of its own"),
    };
    service.wall = wall;
    service.clock = wall;
    service.jitter = || 0.0;
    (service, home, asked)
}

const PROVIDERS: [Provider; 4] = [
    Provider::Codex,
    Provider::Antigravity,
    Provider::Cursor,
    Provider::Grok,
];

/// The row after a query started at `at_ms` on the steady clock.
fn ask(service: &mut Live, at_ms: u64) -> AccountUsage {
    service.poll(at_ms, true, &[]);
    settle(service, at_ms, &[]).remove(0)
}

/// The row a pass at `at_ms` that starts nothing shows.
fn look(service: &mut Live, at_ms: u64) -> AccountUsage {
    service.poll_starting(at_ms, Starts::Nothing, &[]).remove(0)
}

#[test]
fn a_reading_is_live_under_five_minutes_before_the_outputs_clock_and_not_after_it() {
    static WALL: AtomicU64 = AtomicU64::new(T0);
    fn wall() -> u64 {
        WALL.load(Ordering::SeqCst)
    }
    for provider in PROVIDERS {
        let temp = TempDir::new().unwrap();
        WALL.store(T0, Ordering::SeqCst);
        let (mut service, _, _) = edge(provider, temp.path(), wall, &[Outcome::Read]);
        let read = ask(&mut service, 1000);
        assert_eq!(read.observed_at_ms, Some(T0), "{provider:?}: {read:?}");
        for (shown, live) in [
            (T0, true),
            (T0 + 299_999, true),
            (T0 + 300_000, false),
            (T0 + 3_600_000, false),
            // Dated after the output's clock, as after the wall
            // clock stepped back.
            (T0 - 1, false),
        ] {
            WALL.store(shown, Ordering::SeqCst);
            let row = look(&mut service, 1000);
            assert_eq!(row.status.live, live, "{provider:?} at {shown}: {row:?}");
            let prefix = if live { "live " } else { "cached " };
            assert!(row.source.starts_with(prefix), "{provider:?}: {row:?}");
            assert_eq!(row.status.error, None, "{provider:?}: {row:?}");
            if !live {
                assert_eq!(row.note.as_deref(), Some(STALE_NOTE), "{provider:?}");
            }
            assert_eq!(row.observed_at_ms, Some(T0));
        }
    }
}

#[test]
fn a_failed_or_refused_query_says_nothing_of_a_reading_under_five_minutes_old() {
    static WALL: AtomicU64 = AtomicU64::new(T0);
    fn wall() -> u64 {
        WALL.load(Ordering::SeqCst)
    }
    for provider in PROVIDERS {
        let mut cases = vec![(Outcome::Fail, None)];
        if provider != Provider::Codex {
            cases.push((Outcome::Refuse, Some(T0 + 60_000 + 30_000)));
        }
        for (outcome, retry) in cases {
            let temp = TempDir::new().unwrap();
            WALL.store(T0, Ordering::SeqCst);
            let (mut service, _, _) = edge(provider, temp.path(), wall, &[Outcome::Read, outcome]);
            assert!(ask(&mut service, 1000).status.live, "{provider:?}");
            WALL.store(T0 + 60_000, Ordering::SeqCst);
            let row = ask(&mut service, 61_000);
            assert!(
                row.status.live && row.status.error.is_none(),
                "{provider:?}: {row:?}"
            );
            assert!(row.source.starts_with("live "), "{provider:?}: {row:?}");
            WALL.store(T0 + 299_999, Ordering::SeqCst);
            assert!(look(&mut service, 61_000).status.live, "{provider:?}");
            WALL.store(T0 + 300_000, Ordering::SeqCst);
            let row = look(&mut service, 61_000);
            assert!(!row.status.live, "{provider:?}: {row:?}");
            assert!(row.source.starts_with("cached "), "{provider:?}: {row:?}");
            assert_eq!(row.observed_at_ms, Some(T0));
            assert!(row.status.error.is_some(), "{provider:?}: {row:?}");
            assert_eq!(row.status.retry_at_ms, retry, "{provider:?}");
        }
    }
}

/// Every outcome of a query of each provider, a minute after a
/// reading: one that says the reading may not be the account's, a
/// rejected sign-in among them where TTAM alone asks with it, ends
/// its liveness and says why at once; any other leaves it live and
/// silent. Either kind leaves
/// the next query when it went before: two minutes after a failure,
/// and after a refusal once the wait the service asked for is over.
/// An answer then makes the row live again.
#[test]
fn every_outcome_leaves_a_fresh_reading_live_and_silent_or_says_at_once_what_questions_it() {
    static WALL: AtomicU64 = AtomicU64::new(T0);
    fn wall() -> u64 {
        WALL.load(Ordering::SeqCst)
    }
    for provider in PROVIDERS {
        let cases: Vec<(Outcome, Option<&str>)> = match provider {
            Provider::Codex => vec![
                (Outcome::Fail, None),
                (Outcome::SignedOut, Some(SIGNED_OUT_CONTRADICTED)),
            ],
            _ => vec![
                (Outcome::Fail, None),
                (Outcome::TimedOut, None),
                (Outcome::Unreachable, None),
                (Outcome::Garbled, None),
                (Outcome::Refuse, None),
                (Outcome::Reject, Some(Words::of(provider).unwrap().rejected)),
            ],
        };
        for (outcome, questions) in cases {
            let case = format!("{provider:?} {outcome:?}");
            let temp = TempDir::new().unwrap();
            WALL.store(T0, Ordering::SeqCst);
            let script = [Outcome::Read, outcome, Outcome::Read];
            let (mut service, _, asked) = edge(provider, temp.path(), wall, &script);
            assert!(ask(&mut service, 1000).status.live, "{case}");
            WALL.store(T0 + 60_000, Ordering::SeqCst);
            let row = ask(&mut service, 61_000);
            assert_eq!(row.observed_at_ms, Some(T0), "{case}: {row:?}");
            assert_eq!(row.status.live, questions.is_none(), "{case}: {row:?}");
            let prefix = if questions.is_none() {
                "live "
            } else {
                "cached "
            };
            assert!(row.source.starts_with(prefix), "{case}: {row:?}");
            assert_eq!(row.status.error.as_deref(), questions, "{case}");
            let next = 61_000
                + match outcome {
                    Outcome::Refuse => 30_000,
                    _ => 2 * CADENCE_MS,
                };
            let before = asked.load(Ordering::SeqCst);
            service.poll(next - 1, false, &[]);
            settle(&mut service, next - 1, &[]);
            assert_eq!(asked.load(Ordering::SeqCst), before, "{case}");
            service.poll(next, false, &[]);
            let row = settle(&mut service, next, &[]).remove(0);
            assert_eq!(asked.load(Ordering::SeqCst), before + 1, "{case}");
            assert!(
                row.status.live && row.status.error.is_none(),
                "{case}: {row:?}"
            );
        }
    }
    claude_web_outcomes();
}

/// When the one Claude home in `service` is asked next for its usage
/// and for its resets, and how, at `now_ms` on the steady clock: what
/// an attempt's outcome leaves of the scheduling, which the meaning
/// of `live` does not touch.
fn plan(service: &Live, now_ms: u64) -> Vec<String> {
    let since = |instant: Instant| instant.saturating_duration_since(at(0)).as_millis();
    service
        .service
        .slots
        .iter()
        .map(|slot| {
            let mode = &slot.state.mode;
            let child = mode.child.map(|child| match child {
                ChildMode::SignIn => "sign-in".to_owned(),
                ChildMode::Unreachable { web_at } => format!("web at {}", since(web_at)),
            });
            format!(
                "usage due {:?} failures {} resets due {:?} failures {} held {} renew {} child {child:?} renewal held {}",
                slot.usage_due().map(since),
                slot.state.usage.failures,
                slot.resets_due().map(since),
                slot.state.resets.failures,
                slot.state.holds(at(now_ms)),
                mode.renew.is_some(),
                mode.holds(at(now_ms)),
            )
        })
        .collect()
}

/// Each outcome of an attempt of a Claude home, by its name, a
/// minute after TTAM's own reading and, but for one case, half a
/// minute after a newer one Claude Code saved. One that proves the
/// token or its answer another account's or organization's ends the
/// liveness of the reading shown and says why at once, beside the
/// resets. A rejected token is renewed: TTAM's own reading, kept
/// beside the sign-in TTAM then finds expired and not renewed, is
/// not live and says why at once, while Claude Code's saved answer
/// stays live. Any other outcome only says why TTAM could not ask
/// again: the reading stays live and silent, and the row says it
/// once the reading is five minutes old. When each slot is asked
/// next, and how, is what it was before `live` had one meaning.
fn claude_web_outcomes() {
    use crate::account_usage::AccountUsageCollector;
    use crate::claude_sign_in::tests::{ACCOUNT, ORGANIZATION, TOKEN, credentials, hold};
    use crate::claude_usage::{NOT_RENEWED, OTHER_ACCOUNT, OTHER_ORGANIZATION, UNTIED, WORDS};
    static WALL: AtomicU64 = AtomicU64::new(0);
    fn wall() -> u64 {
        WALL.load(Ordering::SeqCst)
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Case {
        /// The service answers 401; Claude Code, started to renew
        /// the token, leaves it as it was.
        Rejected,
        /// The same, with TTAM's own reading the one shown.
        RejectedOwn,
        /// Credentials that are not JSON: Claude Code is asked, and
        /// gives no answer.
        Damaged,
        /// The same, and Claude Code answers.
        DamagedAnswered,
        /// Read through Claude Code after three misses of the
        /// service, the credentials name another account.
        OtherAccountInFallback,
        /// The same, with the credentials file held by another
        /// process.
        LockedInFallback,
        /// An answer without the organization header.
        NoOrganization,
        /// A new token, whose profile names another account.
        OtherProfile,
        /// An answer for another organization.
        OtherOrganization,
    }
    let other = "00000000-0000-4000-8000-00000000c1a1";
    let w0 = claude_clock();
    let saved = w0 + 30_000;
    let mut plans: Vec<(Case, &str, Vec<String>)> = Vec::new();
    for case in [
        Case::Rejected,
        Case::RejectedOwn,
        Case::Damaged,
        Case::DamagedAnswered,
        Case::OtherAccountInFallback,
        Case::LockedInFallback,
        Case::NoOrganization,
        Case::OtherProfile,
        Case::OtherOrganization,
    ] {
        let temp = TempDir::new().unwrap();
        let home = claude_home(temp.path(), ACCOUNT);
        let file = home.path.join(crate::claude_sign_in::CREDENTIALS_FILE);
        WALL.store(w0, Ordering::SeqCst);
        let (mut service, anthropic, code) = claude_web_on(temp.path(), &home, wall);
        let mut collector = AccountUsageCollector::with_cache_home(None);
        let row = watch(&mut service, &mut collector, &home, 0, false);
        assert!(row.status.live, "{case:?}: {row:?}");
        if matches!(case, Case::OtherAccountInFallback | Case::LockedInFallback) {
            anthropic.then_usage([
                Err(HttpError::Unreachable),
                Err(HttpError::Unreachable),
                Err(HttpError::Unreachable),
            ]);
            for step in 1..=3 {
                watch(&mut service, &mut collector, &home, step * 1000, true);
            }
            assert_eq!(code.started(), 1, "{case:?}");
        }
        WALL.store(w0 + 60_000, Ordering::SeqCst);
        let shown = if case == Case::RejectedOwn {
            w0
        } else {
            save_answer(&home, ORGANIZATION, ACCOUNT, saved, 0);
            saved
        };
        let row = super::look(&mut service, &mut collector, &home, 60_000, Starts::Nothing);
        assert!(row.status.live, "{case:?}: {row:?}");
        assert_eq!(row.observed_at_ms, Some(shown), "{case:?}: {row:?}");
        // What questions the reading, said at once.
        let mut held = None;
        let questions = match case {
            Case::Rejected | Case::RejectedOwn => {
                anthropic.then_usage([Err(HttpError::status(401))]);
                None
            }
            Case::Damaged | Case::DamagedAnswered => {
                fs::write(&file, r#"{"claudeAiOauth":"#).unwrap();
                code.fails(case == Case::Damaged);
                None
            }
            Case::OtherAccountInFallback => {
                fs::write(&file, credentials(Some(other), 4_000_000_000_000)).unwrap();
                None
            }
            Case::LockedInFallback => {
                held = Some(hold(&file));
                None
            }
            Case::NoOrganization => {
                *anthropic.0.organization.lock().unwrap() = None;
                None
            }
            Case::OtherProfile => {
                let token = credentials(Some(ACCOUNT), 4_000_000_000_000)
                    .replace(TOKEN, "sk-ant-oat01-synthetic-other");
                fs::write(&file, token).unwrap();
                *anthropic.0.owner.lock().unwrap() = (other.into(), ORGANIZATION.into());
                Some(OTHER_ACCOUNT)
            }
            Case::OtherOrganization => {
                *anthropic.0.organization.lock().unwrap() =
                    Some("00000000-0000-4000-8000-00000000c0a1".into());
                Some(OTHER_ORGANIZATION)
            }
        };
        let started = code.started();
        super::look(&mut service, &mut collector, &home, 60_000, Starts::All);
        service.settle();
        // Read through Claude Code, the resets are asked once it
        // answered.
        super::look(&mut service, &mut collector, &home, 60_000, Starts::Nothing);
        service.settle();
        let row = super::look(&mut service, &mut collector, &home, 60_000, Starts::Nothing);
        drop(held);
        plans.push((case, "attempt", plan(&service, 60_000)));
        assert_eq!(code.started(), started, "{case:?}");
        let check = |row: &AccountUsage, said: Option<&str>, when: &str| {
            assert_eq!(row.observed_at_ms, Some(shown), "{case:?} {when}: {row:?}");
            assert_eq!(row.status.live, said.is_none(), "{case:?} {when}: {row:?}");
            let prefix = if said.is_none() { "live " } else { "cached " };
            assert!(row.source.starts_with(prefix), "{case:?} {when}: {row:?}");
            assert_eq!(row.status.error.as_deref(), said, "{case:?} {when}");
            if let Some(said) = said {
                let resets = row.reset_credits.as_ref().expect("said");
                assert_eq!(resets.error.as_deref(), Some(said), "{case:?} {when}");
            }
        };
        // TTAM's own reading, kept beside the sign-in it found
        // unusable, says why at once.
        let kept = |row: &AccountUsage, note: &str, when: &str| {
            assert_eq!(row.observed_at_ms, Some(shown), "{case:?} {when}: {row:?}");
            assert!(!row.status.live, "{case:?} {when}: {row:?}");
            assert!(
                row.source.starts_with("cached "),
                "{case:?} {when}: {row:?}"
            );
            assert_eq!(row.status.error, None, "{case:?} {when}");
            assert_eq!(row.note.as_deref(), Some(note), "{case:?} {when}");
            assert_eq!(
                row.status.unusable,
                Some(Unusable::Expired),
                "{case:?} {when}"
            );
        };
        if case == Case::RejectedOwn {
            kept(&row, WORDS.expired, "attempt");
        } else {
            check(&row, questions, "attempt");
        }
        // What TTAM does next: renew the token, or ask Claude Code.
        match case {
            Case::Rejected | Case::RejectedOwn | Case::Damaged | Case::DamagedAnswered => {
                let row = watch(&mut service, &mut collector, &home, 60_000, false);
                assert_eq!(code.started(), started + 1, "{case:?}");
                plans.push((case, "next", plan(&service, 60_000)));
                if case == Case::DamagedAnswered {
                    // Claude Code's own answer, of now.
                    assert!(row.status.live, "{case:?}: {row:?}");
                    assert_eq!(row.status.error, None, "{case:?}");
                    continue;
                }
                if case == Case::RejectedOwn {
                    kept(&row, NOT_RENEWED, "next");
                } else {
                    check(&row, None, "next");
                }
            }
            Case::OtherAccountInFallback
            | Case::LockedInFallback
            | Case::NoOrganization
            | Case::OtherProfile
            | Case::OtherOrganization => {}
        }
        // Once the reading is five minutes old, the row says why
        // TTAM could not ask again.
        let (error, note) = match case {
            Case::Rejected | Case::RejectedOwn => (None, Some(NOT_RENEWED)),
            Case::Damaged => (
                Some("Account server closed before the account query completed."),
                None,
            ),
            Case::OtherAccountInFallback | Case::LockedInFallback => (Some(UNTIED), None),
            Case::NoOrganization => (Some(WORDS.failure(Failure::Answer)), None),
            Case::OtherProfile | Case::OtherOrganization => (questions, None),
            Case::DamagedAnswered => unreachable!(),
        };
        WALL.store(shown + 300_000, Ordering::SeqCst);
        let row = super::look(&mut service, &mut collector, &home, 60_000, Starts::Nothing);
        assert_eq!(row.observed_at_ms, Some(shown), "{case:?}: {row:?}");
        assert!(!row.status.live, "{case:?}: {row:?}");
        assert!(row.source.starts_with("cached "), "{case:?}: {row:?}");
        assert_eq!(row.status.error.as_deref(), error, "{case:?}");
        if note.is_some() {
            assert_eq!(row.note.as_deref(), note, "{case:?}");
            assert_eq!(row.status.unusable, Some(Unusable::Expired), "{case:?}");
        }
    }
    // As on main: a renewal at once after a 401, Claude Code at
    // once after damaged credentials, each failure counted as before.
    // The resets are asked ten minutes after the attempt, whatever
    // it found.
    let plan = |due: u64, failures: u32, renew: bool, child: &str, held: bool, resets: u32| {
        let child = match child {
            "" => "None".to_owned(),
            child => format!("Some({child:?})"),
        };
        format!(
            "usage due Some({due}) failures {failures} resets due Some(660000) failures {resets} held false renew {renew} child {child} renewal held {held}"
        )
    };
    let expected: Vec<(Case, &str, Vec<String>)> = vec![
        (
            Case::Rejected,
            "attempt",
            vec![plan(60_000, 0, true, "", false, 0)],
        ),
        (
            Case::Rejected,
            "next",
            vec![plan(360_000, 0, true, "", true, 0)],
        ),
        (
            Case::RejectedOwn,
            "attempt",
            vec![plan(60_000, 0, true, "", false, 0)],
        ),
        (
            Case::RejectedOwn,
            "next",
            vec![plan(360_000, 0, true, "", true, 0)],
        ),
        (
            Case::Damaged,
            "attempt",
            vec![plan(60_000, 1, false, "sign-in", false, 1)],
        ),
        (
            Case::Damaged,
            "next",
            vec![plan(360_000, 2, false, "sign-in", false, 1)],
        ),
        (
            Case::DamagedAnswered,
            "attempt",
            vec![plan(60_000, 1, false, "sign-in", false, 1)],
        ),
        (
            Case::DamagedAnswered,
            "next",
            vec![plan(360_000, 0, false, "sign-in", false, 1)],
        ),
        (
            Case::OtherAccountInFallback,
            "attempt",
            vec![plan(360_000, 1, false, "web at 1803000", false, 4)],
        ),
        (
            Case::LockedInFallback,
            "attempt",
            vec![plan(360_000, 1, false, "web at 1803000", false, 4)],
        ),
        (
            Case::NoOrganization,
            "attempt",
            vec![plan(360_000, 1, false, "", false, 1)],
        ),
        (
            Case::OtherProfile,
            "attempt",
            vec![plan(360_000, 1, false, "", false, 1)],
        ),
        (
            Case::OtherOrganization,
            "attempt",
            vec![plan(360_000, 1, false, "", false, 1)],
        ),
    ];
    assert_eq!(plans, expected);
}

/// A failure leaves a fresh reading live; a home that could not be
/// looked at, a sign-in its check cannot read and one TTAM finds
/// expired do not, and say why at once.
#[test]
fn nothing_that_stands_against_a_fresh_reading_leaves_it_live() {
    static WALL: AtomicU64 = AtomicU64::new(T0);
    fn wall() -> u64 {
        WALL.load(Ordering::SeqCst)
    }
    for provider in PROVIDERS {
        let temp = TempDir::new().unwrap();
        let share = temp.path().join("share");
        let away = temp.path().join("away");
        fs::create_dir_all(&share).unwrap();
        WALL.store(T0, Ordering::SeqCst);
        let script = [Outcome::Read, Outcome::Fail, Outcome::Read];
        let (mut service, home, _) = edge(provider, &share, wall, &script);
        assert!(ask(&mut service, 1000).status.live, "{provider:?}");
        assert!(ask(&mut service, 2000).status.live, "{provider:?}");
        // The home cannot be looked at.
        fs::rename(&share, &away).unwrap();
        let row = look(&mut service, 2000);
        assert!(!row.status.live, "{provider:?}: {row:?}");
        assert_eq!(
            row.status.error.as_deref(),
            Some(crate::account_usage::UNKNOWN_HOME),
            "{provider:?}"
        );
        fs::rename(&away, &share).unwrap();
        assert!(look(&mut service, 2000).status.live, "{provider:?}");
        // The sign-in cannot be read.
        let file = match provider {
            Provider::Codex => home.path.join("auth.json"),
            Provider::Antigravity => home.path.join(crate::antigravity_sign_in::TOKEN_FILE),
            Provider::Cursor => crate::cursor_sign_in::tests::auth_file(&share),
            Provider::Grok => home.path.join(crate::grok_sign_in::AUTH_FILE),
            Provider::Claude => unreachable!(),
        };
        let saved = fs::read(&file).unwrap();
        fs::write(&file, "x".repeat(saved.len() + 1)).unwrap();
        service.sign_ins.forget(provider, &home);
        let row = look(&mut service, 2000);
        assert!(
            !row.status.live && row.status.error.is_some(),
            "{provider:?}: {row:?}"
        );
        fs::write(&file, &saved).unwrap();
        service.sign_ins.forget(provider, &home);
        assert!(look(&mut service, 2000).status.live, "{provider:?}");
        // The sign-in has expired. Codex, asked through its
        // executable, has no sign-in TTAM finds unusable.
        match provider {
            Provider::Codex => continue,
            Provider::Antigravity => agy_sign_in(
                &home.path,
                "ya29.synthetic-edge",
                "edge@example.invalid",
                EXPIRED,
            ),
            Provider::Cursor => cursor_sign_in(&share, "synthetic|cursor-edge", 1),
            Provider::Grok => grok_sign_in(&home, "synthetic-grok-edge", EXPIRED),
            Provider::Claude => unreachable!(),
        }
        service.sign_ins.forget(provider, &home);
        let row = ask(&mut service, 3000);
        assert!(!row.status.live, "{provider:?}: {row:?}");
        assert_eq!(row.status.unusable, Some(Unusable::Expired), "{provider:?}");
        assert_eq!(row.observed_at_ms, Some(T0), "{provider:?}");
        let expired = Words::of(provider).unwrap().expired;
        assert_eq!(row.note.as_deref(), Some(expired), "{provider:?}");
    }
}
