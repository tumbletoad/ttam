use super::*;

/// The user agent of each request a test transport was asked.
type Asked = Arc<Mutex<Vec<String>>>;

struct Scripted {
    answers: Mutex<Vec<Result<Vec<u8>, HttpError>>>,
    asked: Asked,
}

impl Transport for Scripted {
    fn send(
        &self,
        request: crate::http::Request,
        _: Cancel<'_>,
    ) -> Result<crate::http::Response, HttpError> {
        assert!(request.bearer.is(TOKEN));
        assert!(request.origin == API && request.route == USAGE);
        assert_eq!(request.method, Method::Get);
        self.asked
            .lock()
            .unwrap()
            .push(request.user_agent.to_owned());
        self.answers.lock().unwrap().remove(0).map(Into::into)
    }
}

fn scripted(answers: Vec<Result<Vec<u8>, HttpError>>) -> (Box<dyn Transport>, Asked) {
    let asked = Asked::default();
    (
        Box::new(Scripted {
            answers: Mutex::new(answers),
            asked: Arc::clone(&asked),
        }),
        asked,
    )
}

#[test]
fn one_get_to_the_fixed_address_with_a_truthful_user_agent_reads_the_resets() {
    let body = answer(&program(&[grant("g1", 2, Some(LATER))])).into_bytes();
    let (transport, asked) = scripted(vec![Ok(body.clone()), Ok(body)]);
    let home = home(&valid());
    let reader = ClaudeReader::with_transport(transport).on_clock(|| NOW);
    let query = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
    let Query::Asked(account, Ok(Found::Resets(resets))) = query else {
        panic!("{query:?}");
    };
    assert_eq!(account, id(ACCOUNT));
    assert_eq!(resets.available, 2);
    assert_eq!(
        *asked.lock().unwrap(),
        [concat!("ttam/", env!("CARGO_PKG_VERSION"))]
    );
    // What a query says holds nothing read from the sign-in.
    let shown = format!(
        "{:?}",
        reader.resets(&home.place, Account::Named(id(ACCOUNT)), &[])
    );
    assert!(
        HIDDEN.iter().all(|hidden| !shown.contains(hidden)),
        "{shown}"
    );
}

/// Claude Code 2.1.330 takes a 429, a 403 and a 200 that holds a
/// `rate_limit_error` as a refusal; TTAM does the same. A 503 without a
/// time and any other error stay failures.
#[test]
fn a_rate_limit_or_a_403_in_any_shape_is_a_refusal() {
    let status = |status, seconds: Option<u64>| {
        Err(HttpError::Status {
            status,
            retry_after: seconds.map(std::time::Duration::from_secs),
        })
    };
    let refused = |seen, seconds: Option<u64>| Failure::Refused {
        seen,
        retry_after: seconds.map(std::time::Duration::from_secs),
    };
    let in_band = br#"{"error":{"type":"rate_limit_error","message":"synthetic"}}"#;
    let other_error = br#"{"error":{"type":"api_error","message":"synthetic"}}"#;
    for (answer, failure) in [
        (
            status(429, Some(30)),
            refused(TurnedAway::RateLimit, Some(30)),
        ),
        (status(429, None), refused(TurnedAway::RateLimit, None)),
        (status(403, None), refused(TurnedAway::Forbidden, None)),
        (
            status(403, Some(30)),
            refused(TurnedAway::Forbidden, Some(30)),
        ),
        (
            status(503, Some(30)),
            refused(TurnedAway::ServiceUnavailable, Some(30)),
        ),
        (Ok(in_band.to_vec()), refused(TurnedAway::RateLimit, None)),
        (status(503, None), Failure::Status),
        (status(401, None), Failure::Rejected),
        (Ok(other_error.to_vec()), Failure::NoWindows),
    ] {
        let shown = format!("{answer:?}");
        let (transport, asked) = scripted(vec![answer]);
        let home = home(&valid());
        let reader = ClaudeReader::with_transport(transport).on_clock(|| NOW);
        let query = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
        assert!(
            matches!(query, Query::Asked(_, Err(found)) if found == failure),
            "{shown}: {query:?}"
        );
        assert_eq!(asked.lock().unwrap().len(), 1);
    }
}

#[test]
fn a_sign_in_of_another_account_or_that_names_none_asks_nothing() {
    let home = home(&valid());
    let reader = ClaudeReader::new();
    crate::token_usage::tests::watch(TOKEN);
    let other = Account::of(Some("00000000-0000-4000-8000-00000000c1a1"));
    assert!(matches!(
        reader.resets(&home.place, other, &running()),
        Query::NotAsked(account, NotAsked::Other) if account == Account::Named(id(ACCOUNT))
    ));
    std::fs::write(
        home.dir.path().join(CREDENTIALS_FILE),
        credentials(None, 4_000_000_000_000),
    )
    .unwrap();
    let row = Account::Named(id(ACCOUNT));
    assert!(matches!(
        reader.resets(&home.place, row, &running()),
        Query::NotAsked(account, NotAsked::Unnamed) if account == row
    ));
    std::fs::remove_file(home.dir.path().join(CREDENTIALS_FILE)).unwrap();
    assert!(matches!(
        reader.resets(&home.place, row, &running()),
        Query::NotAsked(account, NotAsked::Unavailable(Unavailable::NoSignIn)) if account == row
    ));
    // An account file that names no account leaves the sign-in unread.
    let reads = crate::secret::tests::reads_under(home.dir.path());
    for unnamed in [Account::Unnamed, Account::Absent] {
        assert!(matches!(
            reader.resets(&home.place, unnamed, &running()),
            Query::NotAsked(account, NotAsked::Unnamed) if account == unnamed
        ));
    }
    // One the check could not read is unreadable, not kept elsewhere.
    assert!(matches!(
        reader.resets(&home.place, Account::NotRead, &running()),
        Query::Unreadable(Failure::SignInUnreadable)
    ));
    assert_eq!(crate::secret::tests::reads_under(home.dir.path()), reads);
    assert_eq!(crate::token_usage::tests::asked_with(TOKEN), 0);
}

/// Claude Code may sign in with something other than the home's
/// credentials file wherever a variable of one of these families is set
/// in TTAM's environment, which it would inherit, or a file says the
/// sign-in is kept elsewhere. Then nothing is read or asked, and the row
/// says why in one sentence. Each family has a name Claude Code 2.1.330
/// reads and one it does not know, which counts as well. A plain
/// environment, also one of an enclosing Claude Code session, is asked.
#[test]
fn where_claude_code_may_use_another_sign_in_nothing_is_read_or_asked() {
    // A variable Claude Code 2.1.330 reads, and an invented one of its
    // family.
    let families = [
        // A token, a key or an account handed over.
        ("ANTHROPIC_API_KEY", "ANTHROPIC_API_KEY_SYNTHETIC"),
        ("ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_AUTH_TOKEN_SYNTHETIC"),
        (
            "ANTHROPIC_IDENTITY_TOKEN_FILE",
            "ANTHROPIC_IDENTITY_TOKEN_SYNTHETIC",
        ),
        ("CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_OAUTH_SYNTHETIC"),
        (
            "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
            "CLAUDE_CODE_API_KEY_SYNTHETIC",
        ),
        (
            "CLAUDE_CODE_GATEWAY_TOKEN",
            "CLAUDE_CODE_GATEWAY_TOKEN_SYNTHETIC",
        ),
        (
            "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
            "CLAUDE_CODE_SESSION_ACCESS_SYNTHETIC",
        ),
        (
            "CLAUDE_CODE_SESSIONS_OAUTH_TOKEN",
            "CLAUDE_CODE_SESSIONS_OAUTH_SYNTHETIC",
        ),
        (
            "CLAUDE_CODE_WEBSOCKET_AUTH_FILE_DESCRIPTOR",
            "CLAUDE_CODE_WEBSOCKET_AUTH_SYNTHETIC",
        ),
        (
            "CLAUDE_SESSION_INGRESS_TOKEN_FILE",
            "CLAUDE_SESSION_INGRESS_SYNTHETIC",
        ),
        (
            "CCR_AGENT_PROXY_TOKEN_FILE_DESCRIPTOR",
            "CCR_AGENT_PROXY_SYNTHETIC",
        ),
        ("CLAUDE_BG_AUTH_SNAPSHOT_PATH", "CLAUDE_BG_SYNTHETIC"),
        ("CLAUDE_CODE_ACCOUNT_UUID", "CLAUDE_CODE_ACCOUNT_SYNTHETIC"),
        (
            "CLAUDE_CODE_ORGANIZATION_UUID",
            "CLAUDE_CODE_ORGANIZATION_SYNTHETIC",
        ),
        ("CLAUDE_CODE_USER_EMAIL", "CLAUDE_CODE_USER_EMAIL_SYNTHETIC"),
        (
            "CLAUDE_CODE_LAUNCHER_RUNS_API_KEY_HELPER",
            "CLAUDE_CODE_LAUNCHER_SYNTHETIC",
        ),
        ("CLAUDE_CODE_HFI_BEARER_TOKEN", "CLAUDE_CODE_HFI_SYNTHETIC"),
        (
            "ANTHROPIC_CUSTOM_HEADERS",
            "ANTHROPIC_CUSTOM_HEADERS_SYNTHETIC",
        ),
        // Another provider or service address.
        ("CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_SYNTHETIC_CLOUD"),
        (
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_BEARER_TOKEN_BEDROCK_SYNTHETIC",
        ),
        ("ANTHROPIC_BEDROCK_BASE_URL", "ANTHROPIC_BEDROCK_SYNTHETIC"),
        ("ANTHROPIC_VERTEX_PROJECT_ID", "ANTHROPIC_VERTEX_SYNTHETIC"),
        ("ANTHROPIC_FOUNDRY_RESOURCE", "ANTHROPIC_FOUNDRY_SYNTHETIC"),
        ("ANTHROPIC_AWS_WORKSPACE_ID", "ANTHROPIC_AWS_SYNTHETIC"),
        (
            "ANTHROPIC_GOOGLE_CLOUD_PROJECT",
            "ANTHROPIC_GOOGLE_CLOUD_SYNTHETIC",
        ),
        ("CLOUD_ML_REGION", "CLOUD_ML_REGION_SYNTHETIC"),
        ("ANTHROPIC_UNIX_SOCKET", "ANTHROPIC_UNIX_SOCKET_SYNTHETIC"),
        ("ANTHROPIC_BASE_URL", "ANTHROPIC_BASE_URL_SYNTHETIC"),
        (
            "CLAUDE_CODE_API_BASE_URL",
            "CLAUDE_CODE_API_BASE_URL_SYNTHETIC",
        ),
        // A profile or a federation.
        ("ANTHROPIC_PROFILE", "ANTHROPIC_PROFILE_SYNTHETIC"),
        ("ANTHROPIC_CONFIG_DIR", "ANTHROPIC_CONFIG_DIR_SYNTHETIC"),
        (
            "ANTHROPIC_FEDERATION_RULE_ID",
            "ANTHROPIC_FEDERATION_SYNTHETIC",
        ),
        (
            "ANTHROPIC_ORGANIZATION_ID",
            "ANTHROPIC_ORGANIZATION_SYNTHETIC",
        ),
        ("ANTHROPIC_WORKSPACE_ID", "ANTHROPIC_WORKSPACE_SYNTHETIC"),
        (
            "ANTHROPIC_SERVICE_ACCOUNT_ID",
            "ANTHROPIC_SERVICE_ACCOUNT_SYNTHETIC",
        ),
        (
            "CLAUDE_CODE_FEDERATION_CACHE_DIR",
            "CLAUDE_CODE_FEDERATION_SYNTHETIC",
        ),
        // The plain mode, which reads no saved login.
        ("CLAUDE_CODE_SIMPLE", "CLAUDE_CODE_SIMPLE_SYNTHETIC"),
        // Another place for the sign-in, or a forced one.
        (
            "CLAUDE_SECURESTORAGE_CONFIG_DIR",
            "CLAUDE_SECURESTORAGE_SYNTHETIC",
        ),
        (
            "CLAUDE_CODE_FORCE_WINDOWS_CREDMAN",
            "CLAUDE_CODE_FORCE_WINDOWS_SYNTHETIC",
        ),
        // Another sign-in address.
        (
            "CLAUDE_CODE_CUSTOM_OAUTH_URL",
            "CLAUDE_CODE_CUSTOM_OAUTH_SYNTHETIC",
        ),
        (
            "CLAUDE_LOCAL_OAUTH_API_BASE",
            "CLAUDE_LOCAL_OAUTH_SYNTHETIC",
        ),
        // A host that manages the sign-in.
        (
            "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
            "CLAUDE_CODE_PROVIDER_SYNTHETIC",
        ),
        (
            "CLAUDE_CODE_HOST_AUTH_ENV_VAR",
            "CLAUDE_CODE_HOST_AUTH_SYNTHETIC",
        ),
        (
            "CLAUDE_CODE_HOST_CREDS_FILE",
            "CLAUDE_CODE_HOST_CREDS_SYNTHETIC",
        ),
        (
            "CLAUDE_CODE_HOST_OWNED_CONFIG_DIR",
            "CLAUDE_CODE_HOST_OWNED_SYNTHETIC",
        ),
        (
            "CLAUDE_CODE_SDK_HAS_OAUTH_REFRESH",
            "CLAUDE_CODE_SDK_HAS_SYNTHETIC",
        ),
        ("CLAUDE_CODE_REMOTE", "CLAUDE_CODE_REMOTE_SYNTHETIC"),
    ];
    let not_read = |environment: &[(&str, &str)], files: &dyn Fn(&Path), store: Unread| {
        let (transport, asked) = scripted(vec![]);
        let home = home_in(&valid(), Environment::of(environment.iter().copied()));
        files(home.dir.path());
        let credentials = home.dir.path().join(CREDENTIALS_FILE);
        let reader = ClaudeReader::with_transport(transport).on_clock(|| NOW);
        let query = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
        let case = format!("{environment:?}");
        assert!(
            matches!(
                query,
                Query::Unreadable(Failure::NotReadHere(found)) if found == store
            ),
            "{case}: {query:?}"
        );
        assert!(asked.lock().unwrap().is_empty(), "{case}");
        assert_eq!(crate::secret::tests::reads_under(&credentials), 0, "{case}");
    };
    for (known, invented) in families {
        for name in [known, invented] {
            not_read(&[(name, "1")], &|_| {}, Unread::Elsewhere);
        }
    }
    // Windows finds a variable under any case of its name, and lists it
    // as it was set.
    not_read(&[("anthropic_api_key", "1")], &|_| {}, Unread::Elsewhere);
    not_read(
        &[("Claude_Code_Use_Bedrock", "1")],
        &|_| {},
        Unread::Elsewhere,
    );
    // The files that say the sign-in is kept elsewhere, looked at for
    // each query.
    not_read(
        &[],
        &|home| {
            std::fs::write(home.join(".config.json"), "{}").unwrap();
        },
        Unread::Elsewhere,
    );
    // The account file says the Credential Manager holds the sign-in.
    #[cfg(windows)]
    not_read(
        &[],
        &|home| {
            std::fs::write(
                home.join(".claude.json"),
                account_file(ACCOUNT, ORGANIZATION, true),
            )
            .unwrap();
        },
        Unread::Keyring,
    );
    #[cfg(target_os = "linux")]
    for remote in [".oauth_token", ".api_key"] {
        not_read(
            &[],
            &|home| {
                std::fs::write(home.join("remote").join(remote), "synthetic").unwrap();
            },
            Unread::Elsewhere,
        );
    }
    assert_eq!(
        RESETS.failure(Failure::NotReadHere(Unread::Elsewhere)),
        "Usage resets are not read here: Claude Code may sign in with something other than this home's credentials file."
    );
    // A plain environment, one of an enclosing session and an empty
    // value of a family are asked.
    let plain: [&[(&str, &str)]; 3] = [
        &[],
        &[
            ("CLAUDECODE", "1"),
            ("CLAUDE_CODE_ENTRYPOINT", "cli"),
            ("CLAUDE_CODE_SSE_PORT", "1"),
            ("CLAUDE_CODE_SESSION_ID", "synthetic"),
            ("CLAUDE_CODE_SESSION_ATTENDED", "1"),
            ("CLAUDE_CODE_MESSAGING_TOKEN", "synthetic"),
            ("CLAUDE_CODE_EXECPATH", "synthetic"),
            ("CLAUDE_CODE_CHILD_SESSION", "1"),
            ("CLAUDE_CONFIG_DIR", "synthetic"),
            ("CLAUDE_CODE_USE_POWERSHELL_TOOL", "1"),
            ("CLAUDE_CODE_USE_NATIVE_FILE_SEARCH", "1"),
            ("claude_code_use_cowork_plugins", "1"),
            ("CLAUDE_CODE_API_KEY_HELPER_TTL_MS", "1"),
            ("CLAUDE_CODE_SIMPLE_SYSTEM_PROMPT", "1"),
            ("ANTHROPIC_MODEL", "synthetic"),
        ],
        &[("ANTHROPIC_API_KEY", "")],
    ];
    for environment in plain {
        let body = answer(&program(&[grant("g1", 1, None)])).into_bytes();
        let (transport, asked) = scripted(vec![Ok(body)]);
        let home = home_in(&valid(), Environment::of(environment.iter().copied()));
        let reader = ClaudeReader::with_transport(transport).on_clock(|| NOW);
        let query = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
        assert!(
            matches!(query, Query::Asked(_, Ok(Found::Resets(_)))),
            "{environment:?}: {query:?}"
        );
        assert_eq!(asked.lock().unwrap().len(), 1);
    }
}

/// Both files are stamped, and the files that say the sign-in is kept
/// elsewhere looked for, before the files are read, again after both
/// reads and right before the request is built, and the same around the
/// read once the answer came: a change of either file between those
/// moments, even one that keeps the account and organization they name,
/// or such a file that appears, sends nothing or takes no answer in that
/// attempt. The next attempt asks once the home is as it was.
#[test]
fn a_file_that_changes_while_the_sign_in_is_read_sends_nothing() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum At {
        /// As the credentials file is opened, after the account file
        /// was read.
        BetweenTheReads,
        /// After both reads, as the request is about to be built.
        BeforeTheRequest,
        /// As the credentials file is opened for the read once the
        /// answer came.
        AfterTheAnswer,
    }
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Change {
        /// The same names, one byte longer: only its stamp tells.
        Grown(&'static str),
        /// A legacy `.config.json` appears.
        Marker,
    }
    let changes = [
        Change::Grown(".claude.json"),
        Change::Grown(CREDENTIALS_FILE),
        Change::Marker,
    ];
    for change in changes {
        for at in [
            At::BetweenTheReads,
            At::BeforeTheRequest,
            At::AfterTheAnswer,
        ] {
            let case = format!("{change:?} {at:?}");
            let body = answer(&program(&[grant("g1", 2, None)])).into_bytes();
            let (transport, asked) = scripted(vec![Ok(body.clone()), Ok(body)]);
            let home = home(&valid());
            let folder = home.dir.path().to_path_buf();
            let apply = move || match change {
                Change::Grown(name) => {
                    let path = folder.join(name);
                    let text = std::fs::read_to_string(&path).unwrap();
                    std::fs::write(&path, format!("{text} ")).unwrap();
                }
                Change::Marker => std::fs::write(folder.join(".config.json"), "{}").unwrap(),
            };
            let opens = std::rc::Rc::new(std::cell::Cell::new(0));
            let reader = ClaudeReader::with_transport(transport).on_clock(|| NOW);
            let reader = if at == At::BeforeTheRequest {
                let apply = apply.clone();
                let once = std::sync::Once::new();
                reader.before_request(move || once.call_once(&apply))
            } else {
                let open = if at == At::BetweenTheReads { 1 } else { 2 };
                let opens = std::rc::Rc::clone(&opens);
                crate::files::tests::set_before_open(Some(Box::new(move |opened: &Path| {
                    if opened.ends_with(CREDENTIALS_FILE) {
                        opens.set(opens.get() + 1);
                        if opens.get() == open {
                            apply();
                        }
                    }
                })));
                reader
            };
            let query = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
            crate::files::tests::set_before_open(None);
            let failure = match change {
                Change::Grown(_) => Failure::SignInUnreadable,
                Change::Marker => Failure::NotReadHere(Unread::Elsewhere),
            };
            let (asks, failed) = match at {
                At::AfterTheAnswer => (1, matches!(query, Query::Unreadable(f) if f == failure)),
                _ => (
                    0,
                    matches!(
                        query,
                        Query::Unreadable(f) | Query::Asked(_, Err(f)) if f == failure
                    ),
                ),
            };
            assert!(failed, "{case}: {query:?}");
            assert_eq!(asked.lock().unwrap().len(), asks, "{case}");
            if change == Change::Marker {
                std::fs::remove_file(home.dir.path().join(".config.json")).unwrap();
            }
            let again = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
            assert!(
                matches!(again, Query::Asked(_, Ok(Found::Resets(_)))),
                "{case}: {again:?}"
            );
        }
    }
    assert_eq!(
        WORDS.failure(Failure::SignInUnreadable),
        "The saved Claude sign-in could not be read, changed while it was read, or names another account or organization than the account file."
    );
}

/// A file that says the sign-in is kept elsewhere and cannot be looked
/// for leaves the sign-in unreadable: nothing is read or asked.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_sign_in_that_cannot_be_looked_for_is_unreadable() {
    use std::os::unix::fs::PermissionsExt;
    let (transport, asked) = scripted(vec![]);
    let home = home(&valid());
    let remote = home.dir.path().join("remote");
    std::fs::set_permissions(&remote, std::fs::Permissions::from_mode(0o000)).unwrap();
    let look = std::fs::symlink_metadata(remote.join(".oauth_token"));
    let denied = look.is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied);
    let query = denied.then(|| {
        ClaudeReader::with_transport(transport)
            .on_clock(|| NOW)
            .resets(&home.place, Account::Named(id(ACCOUNT)), &running())
    });
    std::fs::set_permissions(&remote, std::fs::Permissions::from_mode(0o755)).unwrap();
    // A process that may look into any folder cannot be denied here.
    let Some(query) = query else { return };
    assert!(
        matches!(query, Query::Unreadable(Failure::SignInUnreadable)),
        "{query:?}"
    );
    assert!(asked.lock().unwrap().is_empty());
    let credentials = home.dir.path().join(CREDENTIALS_FILE);
    assert_eq!(crate::secret::tests::reads_under(&credentials), 0);
}

/// The account file is read with the credentials, before the request and
/// once the answer came: when it names another account or organization
/// than the one the row was checked with, or than the credentials, the
/// token is not sent, or the answer not taken.
#[test]
fn an_account_file_that_moved_on_since_the_check_sends_nothing_and_takes_nothing() {
    let switches = [
        ("00000000-0000-4000-8000-00000000c1a1", ORGANIZATION),
        (ACCOUNT, "00000000-0000-4000-8000-00000000c0a1"),
    ];
    for (account, organization) in switches {
        for switched_at in [1, 2] {
            let body = answer(&program(&[grant("g1", 2, None)])).into_bytes();
            let (transport, asked) = scripted(vec![Ok(body)]);
            let home = home(&valid());
            let path = home.dir.path().join(".claude.json");
            let reads = Arc::new(Mutex::new(0));
            let counted = Arc::clone(&reads);
            let reader = ClaudeReader::with_hook(transport, move |_| {
                let mut reads = counted.lock().unwrap();
                *reads += 1;
                if *reads == switched_at {
                    std::fs::write(&path, account_file(account, organization, false)).unwrap();
                }
            });
            let query = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
            let moved = crate::claude_sign_in::identity(Some(account), Some(organization));
            assert!(
                matches!(query, Query::NotAsked(said, NotAsked::Damaged) if said == moved),
                "{switched_at}: {query:?}"
            );
            assert_eq!(asked.lock().unwrap().len(), switched_at - 1);
        }
    }
}

/// A query cancelled before it reads the sign-in reads none.
#[test]
fn a_cancelled_query_reads_no_sign_in() {
    let (transport, asked) = scripted(vec![]);
    let home = home(&valid());
    let reader = ClaudeReader::with_hook(transport, |cancel| {
        cancel[0].store(true, std::sync::atomic::Ordering::Relaxed);
    });
    reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
    assert_eq!(crate::secret::tests::reads_under(home.dir.path()), 0);
    assert!(asked.lock().unwrap().is_empty());
}

/// The sign-in is read again once the answer came: one of another
/// account by then takes nothing of it.
#[test]
fn an_answer_that_came_after_the_sign_in_changed_is_not_taken() {
    let (transport, asked) = scripted(vec![Ok(
        answer(&program(&[grant("g1", 2, None)])).into_bytes()
    )]);
    let home = home(&valid());
    let path = home.dir.path().join(CREDENTIALS_FILE);
    let reads = Arc::new(Mutex::new(0));
    let counted = Arc::clone(&reads);
    let reader = ClaudeReader::with_hook(transport, move |_| {
        let mut reads = counted.lock().unwrap();
        *reads += 1;
        if *reads == 2 {
            std::fs::write(
                &path,
                credentials(
                    Some("00000000-0000-4000-8000-00000000c1a1"),
                    4_000_000_000_000,
                ),
            )
            .unwrap();
        }
    });
    let query = reader.resets(&home.place, Account::Named(id(ACCOUNT)), &running());
    assert!(
        matches!(query, Query::NotAsked(account, NotAsked::Damaged) if account == Account::Named(id(ACCOUNT))),
        "{query:?}"
    );
    assert_eq!(asked.lock().unwrap().len(), 1);
}
