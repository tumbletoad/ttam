//! In web mode the profile proves who owns the token. One usage response
//! then supplies both the plan windows and the resets.

use super::*;

fn web(reader: &ClaudeReader, home: &Home, proof: Option<Proof>) -> Web {
    let row = crate::model::AccountUsage {
        provider: crate::model::Provider::Claude,
        home_id: "synthetic".into(),
        profile: "default".into(),
        same_account: None,
        plan: None,
        windows: Vec::new(),
        observed_at_ms: None,
        source: String::new(),
        note: None,
        status: Default::default(),
        reset_credits: None,
        output: None,
        sign_in: None,
    };
    reader.web(
        &home.place,
        Account::Named(id(ACCOUNT)),
        proof,
        row,
        &running(),
    )
}

fn asked(web: &Web) -> &Halves {
    match &web.outcome {
        Outcome::Query(Query::Asked(account, Ok(halves))) if *account == id(ACCOUNT) => halves,
        outcome => panic!("{outcome:?}"),
    }
}

/// A sign-in saved without the account it is for is proven by the
/// profile, asked once; then only the usage is asked, until the token is
/// another. Of the profile only the two IDs are read: an email of
/// another type does not matter. Nothing shown holds a secret.
#[test]
fn the_profile_proves_a_token_once_and_the_usage_is_asked_with_it() {
    let service = Service::default();
    let home = home(&credentials(None, 4_000_000_000_000));
    let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
    let first = web(&reader, &home, None);
    let halves = asked(&first);
    let usage = halves.usage.as_ref().unwrap();
    assert_eq!(usage.row.source, SOURCE);
    assert_eq!(
        (usage.row.observed_at_ms, usage.row.note.as_deref()),
        (Some(NOW), None)
    );
    assert!(
        matches!(halves.resets, Ok(Found::Resets(resets)) if resets.available == 2 && resets.observed_at_ms == NOW)
    );
    assert_eq!(first.reached, [Reached::Answered, Reached::Answered]);
    assert_eq!(service.asked(), ["profile", "usage"]);
    assert!(service.0.bearers.lock().unwrap().iter().all(|sent| *sent));
    let proof = first.proof.expect("proven");
    let second = web(&reader, &home, Some(proof));
    asked(&second);
    assert_eq!(second.proof, Some(proof));
    assert_eq!(service.asked(), ["profile", "usage", "usage"]);
    // Another token of the same account: proven again before the usage.
    let other =
        credentials(None, 4_000_000_000_000).replace(TOKEN, "sk-ant-oat01-synthetic-access-0002");
    std::fs::write(home.dir.path().join(CREDENTIALS_FILE), other).unwrap();
    *service.0.token.lock().unwrap() = "sk-ant-oat01-synthetic-access-0002".into();
    let third = web(&reader, &home, Some(proof));
    asked(&third);
    assert_ne!(third.proof, Some(proof));
    assert_eq!(
        service.asked(),
        ["profile", "usage", "usage", "profile", "usage"]
    );
    let shown = format!("{first:?}{second:?}{third:?}");
    assert!(
        HIDDEN.iter().all(|hidden| !shown.contains(hidden)),
        "{shown}"
    );
    // An email that is not a string, and every other field, is skipped.
    let odd = String::from_utf8(profile_body(ACCOUNT, ORGANIZATION))
        .unwrap()
        .replace(r#""someone@example.invalid""#, r#"{"not":["a","string"]}"#);
    service.then_profile([Ok(odd.into_bytes())]);
    asked(&web(&reader, &home, None));
}

/// A token whose profile names another account than the account file
/// reads no usage, also with a proof kept from before; a profile without
/// both IDs, or not an object, proves nothing.
#[test]
fn a_profile_of_another_account_or_without_its_ids_asks_no_usage() {
    let service = Service::default();
    *service.0.owner.lock().unwrap() = (
        "00000000-0000-4000-8000-00000000c1a1".into(),
        ORGANIZATION.into(),
    );
    let home = home(&valid());
    let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
    let first = web(&reader, &home, None);
    assert!(matches!(first.outcome, Outcome::OtherAccount), "{first:?}");
    let again = web(&reader, &home, first.proof);
    assert!(matches!(again.outcome, Outcome::OtherAccount));
    assert_eq!(service.asked(), ["profile"]);
    let other_organization = String::from_utf8(profile_body(
        ACCOUNT,
        "00000000-0000-4000-8000-00000000c0a1",
    ))
    .unwrap();
    for body in [
        other_organization,
        r#"{"account":{"uuid":"00000000-0000-4000-8000-00000000c1a0"}}"#.to_owned(),
        r#"{"account":{"uuid":""},"organization":{"uuid":"00000000-0000-4000-8000-00000000c0a0"}}"#
            .to_owned(),
        r#"{"account":"00000000-0000-4000-8000-00000000c1a0"}"#.to_owned(),
        "[]".to_owned(),
        "<html>".to_owned(),
    ] {
        let service = Service::default();
        service.then_profile([Ok(body.clone().into_bytes())]);
        let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
        let web = web(&reader, &home, None);
        assert!(
            matches!(
                web.outcome,
                Outcome::OtherAccount | Outcome::Query(Query::Asked(_, Err(Failure::Answer)))
            ),
            "{body}: {web:?}"
        );
        assert_eq!(service.asked(), ["profile"], "{body}");
    }
}

/// An answer for another organization than the proven one is not
/// taken, and the proof goes with it.
#[test]
fn an_answer_of_another_organization_is_discarded_with_the_proof() {
    let service = Service::default();
    *service.0.organization.lock().unwrap() = Some("00000000-0000-4000-8000-00000000c0a1".into());
    let home = home(&valid());
    let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
    let web = web(&reader, &home, None);
    assert!(matches!(web.outcome, Outcome::OtherOrganization), "{web:?}");
    assert_eq!(
        (web.proof, web.reached),
        (None, vec![Reached::Answered, Reached::Answered])
    );
    assert_eq!(service.asked(), ["profile", "usage"]);
}

/// An answer that does not say its organization names none: it is an
/// answer that cannot be taken, and the proof of the token stays.
#[test]
fn an_answer_without_its_organization_is_not_taken_and_keeps_the_proof() {
    let service = Service::default();
    *service.0.organization.lock().unwrap() = None;
    let home = home(&valid());
    let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
    let web = web(&reader, &home, None);
    assert!(
        matches!(
            web.outcome,
            Outcome::Query(Query::Asked(account, Err(Failure::Answer))) if account == id(ACCOUNT)
        ),
        "{web:?}"
    );
    assert!(web.proof.is_some(), "{web:?}");
    assert_eq!(web.reached, vec![Reached::Answered, Reached::Answered]);
    assert_eq!(service.asked(), ["profile", "usage"]);
    // The next attempt asks with the proof it kept.
    *service.0.organization.lock().unwrap() = Some(ORGANIZATION.into());
    asked(&self::web(&reader, &home, web.proof));
    assert_eq!(service.asked(), ["profile", "usage", "usage"]);
}

/// The saved scopes: both that Claude Code requires, or no list, are
/// asked; a list without one is unavailable and asks nothing.
#[test]
fn a_sign_in_without_the_usage_scopes_asks_nothing_and_without_a_list_asks() {
    let both = valid();
    let scopes = r#""scopes":["user:inference","user:profile"]"#;
    assert!(both.contains(scopes));
    for (credentials, asks) in [
        (both.clone(), true),
        (both.replace(scopes, r#""scopes":"user:inference""#), true),
        (both.replace(&format!("{scopes},"), ""), true),
        (
            both.replace(scopes, r#""scopes":["user:inference"]"#),
            false,
        ),
        (both.replace(scopes, r#""scopes":["user:profile"]"#), false),
        (both.replace(scopes, r#""scopes":[]"#), false),
    ] {
        let service = Service::default();
        let home = home(&credentials);
        let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
        let web = web(&reader, &home, None);
        if asks {
            asked(&web);
        } else {
            assert!(
                matches!(
                    web.outcome,
                    Outcome::Query(Query::NotAsked(
                        _,
                        NotAsked::Unavailable(crate::token_usage::Unavailable::WithoutQuota)
                    ))
                ),
                "{credentials}: {web:?}"
            );
            assert!(service.asked().is_empty(), "{credentials}");
        }
    }
}

/// What each answer of the service makes of an attempt: a refusal, a
/// failure, a renewal, or an unreachable service.
#[test]
fn each_answer_of_the_service_is_a_refusal_a_failure_or_a_renewal() {
    let status = |status, seconds: Option<u64>| {
        Err(HttpError::Status {
            status,
            retry_after: seconds.map(Duration::from_secs),
        })
    };
    let refused = |seen, seconds: Option<u64>| {
        Some(Failure::Refused {
            seen,
            retry_after: seconds.map(Duration::from_secs),
        })
    };
    let in_band = br#"{"error":{"type":"rate_limit_error","message":"synthetic"}}"#.to_vec();
    let answered = Some(Reached::Answered);
    type Case = (Result<Vec<u8>, HttpError>, Option<Failure>, Option<Reached>);
    let cases: Vec<Case> = vec![
        (
            status(429, Some(30)),
            refused(TurnedAway::RateLimit, Some(30)),
            answered,
        ),
        (
            status(429, None),
            refused(TurnedAway::RateLimit, None),
            answered,
        ),
        (Ok(in_band), refused(TurnedAway::RateLimit, None), answered),
        (
            status(403, None),
            refused(TurnedAway::Forbidden, None),
            answered,
        ),
        (
            status(503, Some(30)),
            refused(TurnedAway::ServiceUnavailable, Some(30)),
            answered,
        ),
        (status(503, None), Some(Failure::Status), answered),
        (status(500, None), Some(Failure::Status), answered),
        (status(404, None), Some(Failure::Status), answered),
        (Err(HttpError::Redirected), Some(Failure::Answer), answered),
        (Err(HttpError::TooLarge), Some(Failure::Answer), answered),
        // Its head came before its body broke off.
        (Err(HttpError::Unfinished), Some(Failure::Answer), answered),
        (Err(HttpError::TimedOut), Some(Failure::Unreachable), None),
        (
            Err(HttpError::Unreachable),
            Some(Failure::Unreachable),
            Some(Reached::Unreachable),
        ),
        (status(401, None), None, answered),
    ];
    for (profile_first, (answer, failure, reached)) in [false, true]
        .into_iter()
        .flat_map(|first| cases.iter().map(move |case| (first, case.clone())))
    {
        let case = format!("{profile_first} {answer:?}");
        let service = Service::default();
        if profile_first {
            // A 200 of the profile is a profile; the in-band refusal is
            // the usage's.
            if answer.as_ref().is_ok() {
                continue;
            }
            service.then_profile([answer]);
        } else {
            service.then_usage([answer]);
        }
        let home = home(&valid());
        let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
        let web = web(&reader, &home, None);
        match failure {
            Some(failure) => assert!(
                matches!(web.outcome, Outcome::Query(Query::Asked(_, Err(found))) if found == failure),
                "{case}: {web:?}"
            ),
            None => assert!(
                matches!(web.outcome, Outcome::Renew(_, token) if token == crate::claude_sign_in::fingerprint(TOKEN.as_bytes())),
                "{case}: {web:?}"
            ),
        }
        // Each request in order: the profile's answer, when it came
        // first, ends a row of misses before the usage's.
        let profile = (!profile_first).then_some(Reached::Answered);
        let expected: Vec<Reached> = profile.into_iter().chain(reached).collect();
        assert_eq!(web.reached, expected, "{case}");
        assert_eq!(
            service.asked().len(),
            if profile_first { 1 } else { 2 },
            "{case}"
        );
    }
}

/// An expired sign-in, or one that expires within a minute, asks nothing
/// and is renewed by Claude Code.
#[test]
fn a_sign_in_that_expires_within_a_minute_asks_nothing() {
    for expires in [NOW - 1, NOW, NOW + 60_000, NOW + 60_001] {
        let service = Service::default();
        let home = home(&credentials(Some(ACCOUNT), expires));
        let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
        let web = web(&reader, &home, None);
        if expires > NOW + 60_000 {
            asked(&web);
        } else {
            assert!(
                matches!(web.outcome, Outcome::Renew(_, _)),
                "{expires}: {web:?}"
            );
            assert!(service.asked().is_empty());
        }
    }
}

/// A home whose sign-in TTAM may not use is read through Claude Code:
/// where Claude Code may sign in with something else, where no sign-in
/// is saved or it cannot be read, and where the account file names no
/// account and organization. A read that changed while it ran is a
/// failure, which says nothing of that.
#[test]
fn a_home_that_may_not_use_its_sign_in_is_read_through_claude_code() {
    let service = Service::default();
    let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
    let child = |home: &Home, expected: Account| {
        let web = reader.web(
            &home.place,
            expected,
            None,
            crate::model::AccountUsage {
                provider: crate::model::Provider::Claude,
                home_id: String::new(),
                profile: String::new(),
                same_account: None,
                plan: None,
                windows: Vec::new(),
                observed_at_ms: None,
                source: String::new(),
                note: None,
                status: Default::default(),
                reset_credits: None,
                output: None,
                sign_in: None,
            },
            &running(),
        );
        matches!(web.outcome, Outcome::Child)
    };
    let named = Account::Named(id(ACCOUNT));
    let elsewhere = home_in(&valid(), Environment::of([("ANTHROPIC_API_KEY", "1")]));
    assert!(child(&elsewhere, named));
    let legacy = home(&valid());
    std::fs::write(legacy.dir.path().join(".config.json"), "{}").unwrap();
    assert!(child(&legacy, named));
    let missing = home(&valid());
    std::fs::remove_file(missing.dir.path().join(CREDENTIALS_FILE)).unwrap();
    assert!(child(&missing, named));
    assert!(child(&home("{\"claudeAiOauth\":"), named));
    assert!(child(&home(r#"{"mcpOAuth":{}}"#), named));
    let unnamed = home(&valid());
    std::fs::write(
        unnamed.dir.path().join(".claude.json"),
        account_file(ACCOUNT, ORGANIZATION, false).replace(ORGANIZATION, ""),
    )
    .unwrap();
    assert!(child(&unnamed, named));
    for expected in [Account::Unnamed, Account::Absent, Account::NotRead] {
        assert!(child(&home(&valid()), expected));
    }
    // Credentials that name another account are not used, and are not
    // a reason to ask Claude Code.
    let other = home(&credentials(
        Some("00000000-0000-4000-8000-00000000c1a1"),
        4_000_000_000_000,
    ));
    assert!(!child(&other, named));
    assert!(service.asked().is_empty());
    // A file that changes while it is read.
    let changing = home(&valid());
    let grown = changing.dir.path().join(CREDENTIALS_FILE);
    crate::files::tests::set_before_open(Some(Box::new(move |opened: &Path| {
        if opened == grown {
            let text = std::fs::read_to_string(&grown).unwrap();
            std::fs::write(&grown, format!("{text} ")).unwrap();
        }
    })));
    let web = web(&reader, &changing, None);
    crate::files::tests::set_before_open(None);
    assert!(
        matches!(
            web.outcome,
            Outcome::Query(Query::Unreadable(Failure::SignInUnreadable))
        ),
        "{web:?}"
    );
    assert!(service.asked().is_empty());
}

/// The usage and the resets of one answer are read each on its own: one
/// that cannot be read leaves the other.
#[test]
fn the_usage_and_the_resets_of_one_answer_are_read_each_on_its_own() {
    let service = Service::default();
    service.then_usage([
        Ok(answer(r#"{"eligible":"yes"}"#).into_bytes()),
        Ok(format!(
            r#"{{"five_hour":"soon","cedar_ember":{}}}"#,
            program(&[grant("g1", 1, None)])
        )
        .into_bytes()),
    ]);
    let home = home(&valid());
    let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
    let first = web(&reader, &home, None);
    let halves = asked(&first);
    assert!(
        halves.usage.is_ok() && halves.resets == Err(Failure::Answer),
        "{halves:?}"
    );
    let second = web(&reader, &home, first.proof);
    let halves = asked(&second);
    assert!(
        matches!(halves.usage, Err(Failure::NoWindows | Failure::Answer))
            && matches!(halves.resets, Ok(Found::Resets(_))),
        "{halves:?}"
    );
}

/// A refusal is read before the answer's organization: one that names
/// none is a refusal with its own wait, and the proof stays. An answer
/// that is no refusal still needs exactly the proven organization.
#[test]
fn a_refusal_without_the_organization_header_is_a_refusal_and_keeps_the_proof() {
    let in_band = br#"{"error":{"type":"rate_limit_error","message":"synthetic"}}"#.to_vec();
    let service = Service::default();
    *service.0.organization.lock().unwrap() = None;
    *service.0.retry_after.lock().unwrap() = Some("120");
    service.then_usage([Ok(in_band)]);
    let home = home(&valid());
    let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
    let web = web(&reader, &home, None);
    assert!(
        matches!(
            web.outcome,
            Outcome::Query(Query::Asked(_, Err(Failure::Refused {
                seen: TurnedAway::RateLimit,
                retry_after: Some(wait),
            }))) if wait == Duration::from_secs(120)
        ),
        "{web:?}"
    );
    assert!(web.proof.is_some());
}

/// An expired token that the profile proved another account's is not
/// renewed for this one: renewed, it would still be that account's.
#[test]
fn an_expired_token_proven_another_accounts_is_not_renewed() {
    let service = Service::default();
    *service.0.owner.lock().unwrap() = (
        "00000000-0000-4000-8000-00000000c1a1".into(),
        ORGANIZATION.into(),
    );
    let home = home(&credentials(None, 4_000_000_000_000));
    let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
    let proof = web(&reader, &home, None).proof;
    assert!(proof.is_some());
    std::fs::write(
        home.dir.path().join(CREDENTIALS_FILE),
        credentials(None, NOW + 60_000),
    )
    .unwrap();
    let expired = web(&reader, &home, proof);
    assert!(
        matches!(expired.outcome, Outcome::OtherAccount),
        "{expired:?}"
    );
    // Without that proof it is renewed.
    assert!(matches!(
        web(&reader, &home, None).outcome,
        Outcome::Renew(_, _)
    ));
    assert_eq!(service.asked(), ["profile"]);
}

/// A credentials file that cannot be opened for the moment is a failed
/// attempt, retried, and not a home that may not use its sign-in.
#[test]
fn a_credentials_file_that_cannot_be_opened_for_now_is_a_failure() {
    let service = Service::default();
    let home = home(&valid());
    let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
    let held = crate::claude_sign_in::tests::hold(&home.dir.path().join(CREDENTIALS_FILE));
    let web = web(&reader, &home, None);
    drop(held);
    assert!(
        matches!(
            web.outcome,
            Outcome::Query(Query::Unreadable(Failure::SignInUnreadable))
        ),
        "{web:?}"
    );
    assert!(service.asked().is_empty());
}

/// The sign-in Claude Code answers with is tied to an account by its
/// credentials, or by a proof of its token; another token, or a proof of
/// another account, ties nothing.
#[test]
fn a_sign_in_is_tied_by_the_ids_it_names_or_a_proof_of_its_token() {
    let service = Service::default();
    let reader = ClaudeReader::with_transport(Box::new(service.clone())).on_clock(|| NOW);
    let account = id(ACCOUNT);
    let named = home(&valid());
    assert!(reader.tied(&named.place, account, None, &running()));
    let unnamed = home(&credentials(None, 4_000_000_000_000));
    assert!(!reader.tied(&unnamed.place, account, None, &running()));
    let proof = web(&reader, &unnamed, None).proof.expect("proven");
    assert!(reader.tied(&unnamed.place, account, Some(proof), &running()));
    // Expired, the token is still the one proven.
    std::fs::write(
        unnamed.dir.path().join(CREDENTIALS_FILE),
        credentials(None, NOW - 1),
    )
    .unwrap();
    assert!(reader.tied(&unnamed.place, account, Some(proof), &running()));
    std::fs::write(
        unnamed.dir.path().join(CREDENTIALS_FILE),
        credentials(None, 4_000_000_000_000).replace(TOKEN, "sk-ant-oat01-synthetic-other"),
    )
    .unwrap();
    assert!(!reader.tied(&unnamed.place, account, Some(proof), &running()));
    let other = id("00000000-0000-4000-8000-00000000c1a1");
    assert!(!reader.tied(&named.place, other, None, &running()));
    // A proof of the very token wins over the IDs the credentials name.
    *service.0.owner.lock().unwrap() = (
        "00000000-0000-4000-8000-00000000c1a1".into(),
        ORGANIZATION.into(),
    );
    let elsewhere = web(&reader, &named, None).proof.expect("proven");
    assert!(!reader.tied(&named.place, account, Some(elsewhere), &running()));
}

/// A renewal starts only while the sign-in holds the token it is for, of
/// its account, whatever its expiry; nothing else is a reason to start.
#[test]
fn a_renewal_is_due_only_while_the_sign_in_holds_its_token() {
    let reader = ClaudeReader::with_transport(Box::new(Service::default())).on_clock(|| NOW);
    let home = home(&credentials(Some(ACCOUNT), NOW - 1));
    let file = home.dir.path().join(CREDENTIALS_FILE);
    let from = crate::claude_sign_in::fingerprint(TOKEN.as_bytes());
    let account = Account::Named(id(ACCOUNT));
    let holds = || {
        reader
            .holds(&home.place, account, from, &running())
            .is_some()
    };
    assert!(holds());
    // The same token saved again, with a later expiry.
    std::fs::write(&file, valid()).unwrap();
    assert!(holds());
    let other = id("00000000-0000-4000-8000-00000000c1a1");
    assert!(
        reader
            .holds(&home.place, Account::Named(other), from, &running())
            .is_none()
    );
    std::fs::write(
        &file,
        credentials(Some(ACCOUNT), NOW - 1).replace(TOKEN, "sk-ant-oat01-synthetic-other"),
    )
    .unwrap();
    assert!(!holds(), "another token, also an expired one");
    std::fs::write(&file, r#"{"mcpOAuth":{}}"#).unwrap();
    assert!(!holds(), "no sign-in");
    std::fs::write(
        &file,
        credentials(Some("00000000-0000-4000-8000-00000000c1a1"), NOW - 1),
    )
    .unwrap();
    assert!(!holds(), "credentials that contradict the account file");
    std::fs::remove_file(&file).unwrap();
    assert!(!holds(), "no credentials file");
}

/// A web reading, its usage and its resets, is dated by the wall clock
/// when its answer came, not when the attempt began.
#[test]
fn a_web_reading_is_dated_when_its_answer_came() {
    static CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(NOW);
    struct Slow(Service);
    impl Transport for Slow {
        fn send(
            &self,
            request: crate::http::Request,
            cancel: Cancel<'_>,
        ) -> Result<crate::http::Response, HttpError> {
            let usage = request.route == USAGE;
            let answer = self.0.send(request, cancel);
            if usage {
                CLOCK.fetch_add(5_000, std::sync::atomic::Ordering::SeqCst);
            }
            answer
        }
    }
    let home = home(&valid());
    let reader = ClaudeReader::with_transport(Box::new(Slow(Service::default())))
        .on_clock(|| CLOCK.load(std::sync::atomic::Ordering::SeqCst));
    let web = web(&reader, &home, None);
    let halves = asked(&web);
    let arrived = NOW + 5_000;
    assert_eq!(
        halves.usage.as_ref().unwrap().row.observed_at_ms,
        Some(arrived)
    );
    assert!(
        matches!(halves.resets, Ok(Found::Resets(resets)) if resets.observed_at_ms == arrived),
        "{halves:?}"
    );
}
