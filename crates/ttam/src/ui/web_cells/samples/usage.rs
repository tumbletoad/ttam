use super::{account, accounts_only};
use ttam_core::demo::{FROZEN_NOW_MS as NOW, HOME};
use ttam_core::model::{AccountUsage, EventKind, Provider, Snapshot};

/// Each limit cell's forms, and the CREDITS, RESETS and EXTRA cells: an
/// account read 2 s ago with a scoped window read 3 h ago and resets whose
/// latest read failed, a refused and a refreshing query with older
/// readings, a live reading 20 minutes old with no resets left, no reading
/// with resets of which one has expired since, no plan usage, a reached
/// limit read from a cache, other periods and odd lengths.
pub(super) fn usage_states() -> Snapshot {
    use ttam_core::demo::window;
    use ttam_core::model::{Credits, EarlierShare, ResetCredits, Resets};
    const MIN: u64 = 60_000;
    const HOUR: u64 = 60 * MIN;
    let ago = |ms: u64| NOW - ms;
    let ahead = |ms: u64| Some(NOW + ms);
    let mut lagging = account(
        Provider::Claude,
        "claude",
        Some(2_000),
        vec![
            window(None, 40.0, 300, ahead(2 * HOUR), ago(2_000)),
            window(None, 20.0, 10_080, ahead(50 * HOUR), ago(2_000)),
            window(Some("Fable"), 30.0, 10_080, ahead(50 * HOUR), ago(3 * HOUR)),
            // Longer than any account's name: cut scope lines give room back.
            window(
                Some("Haiku with a long family name"),
                99.0,
                300,
                ahead(HOUR),
                ago(2_000),
            ),
        ],
    );
    // Two points in 15 minutes give no forecast, also as floating point has
    // them.
    lagging.windows[3].used_percent = (1.0 - 0.028) * 100.0;
    lagging.windows[3].earlier = Some(EarlierShare {
        used_percent: (1.0 - 0.048) * 100.0,
        observed_at_ms: ago(15 * MIN + 2_000),
    });
    // Some use in the last hour, though it rounds to none.
    lagging.windows[0].earlier = Some(EarlierShare {
        used_percent: 39.96,
        observed_at_ms: ago(30 * MIN + 2_000),
    });
    lagging.plan = Some("max".into());
    lagging.status.live = true;
    let resets = |available, next_expires_at_ms, read| Resets {
        available,
        next_expires_at_ms,
        observed_at_ms: ago(read),
    };
    lagging.reset_credits = Some(ResetCredits {
        reading: Some(resets(12, ahead(239 * HOUR + 30 * MIN), HOUR)),
        error: Some("the usage service answered 500".into()),
        unavailable: None,
    });
    let mut failed = account(
        Provider::Codex,
        "codex-error",
        Some(3 * HOUR),
        vec![
            window(None, 30.0, 300, ahead(HOUR), ago(3 * HOUR)),
            window(None, 50.0, 10_080, ahead(70 * HOUR), ago(3 * HOUR)),
        ],
    );
    failed.status.error = Some("the usage endpoint answered 503".into());
    failed.status.retry_at_ms = ahead(2 * MIN + 5_000);
    failed.plan = Some("pro_lite".into());
    let mut refreshing = account(
        Provider::Codex,
        "work",
        Some(10 * MIN),
        vec![window(None, 12.0, 10_080, ahead(90 * HOUR), ago(10 * MIN))],
    );
    refreshing.status.refreshing = true;
    refreshing.windows[0].earlier = Some(EarlierShare {
        used_percent: 9.5,
        observed_at_ms: ago(50 * MIN),
    });
    let mut old = account(
        Provider::Claude,
        "claude-2",
        Some(20 * MIN),
        vec![
            window(None, 150.0, 240, ahead(HOUR), ago(20 * MIN)),
            window(None, 64.5, 10_080, None, ago(20 * MIN)),
        ],
    );
    old.status.live = true;
    old.reset_credits = Some(ResetCredits {
        reading: Some(resets(0, None, 20 * MIN)),
        ..ResetCredits::default()
    });
    let mut none = account(Provider::Claude, "claude-3", None, Vec::new());
    none.reset_credits = Some(ResetCredits {
        reading: Some(resets(1, Some(ago(MIN)), HOUR)),
        ..ResetCredits::default()
    });
    let mut unavailable = account(Provider::Cursor, "cursor", None, Vec::new());
    unavailable.status.unavailable = Some("an API key sign-in has no plan usage".into());
    let mut limited = account(
        Provider::Codex,
        "codex-limited",
        Some(HOUR),
        vec![
            window(None, 100.0, 300, ahead(2 * HOUR), ago(HOUR)),
            window(None, 80.0, 10_080, ahead(30 * HOUR), ago(HOUR)),
        ],
    );
    // Not all of it, though it rounds to that.
    limited.windows[0].earlier = Some(EarlierShare {
        used_percent: 0.02,
        observed_at_ms: ago(HOUR + 40 * MIN),
    });
    limited.status.limited = Some("five_hour".into());
    limited.plan = Some("Team annual prepaid".into());
    limited.status.credits = Some(Credits {
        has_credits: false,
        unlimited: true,
        balance: None,
    });
    limited.status.extra_usage = Some("extra usage disabled".into());
    let mut daily = window(None, 91.0, 1_440, ahead(5 * HOUR), ago(2_000));
    daily.label = Some("Daily tokens".into());
    let mut other = account(
        Provider::Grok,
        "grok",
        Some(2_000),
        vec![
            daily,
            window(None, 33.0, 43_200, ahead(400 * HOUR), ago(2_000)),
        ],
    );
    other.status.live = true;
    other.status.credits = Some(Credits {
        has_credits: true,
        unlimited: false,
        balance: None,
    });
    other.status.extra_usage = Some("extra usage enabled".into());
    let mut lone = account(
        Provider::Antigravity,
        "work",
        Some(2_000),
        vec![window(
            Some("Gemini Models"),
            45.0,
            43_200,
            ahead(300 * HOUR),
            ago(2 * HOUR),
        )],
    );
    lone.status.live = true;
    let mut s = accounts_only(vec![
        lagging,
        failed,
        refreshing,
        old,
        none,
        unavailable,
        limited,
        other,
        lone,
    ]);
    // The state changes EVENTS words in its own way, the events it cannot
    // name a row or a provider for, a model without an effort, and an age
    // over a day that widens every line's age.
    let event = |ms: u64, kind, provider, label: &str, message: &str| ttam_core::model::Event {
        at_ms: NOW - ms,
        message: message.into(),
        kind,
        provider,
        label: label.into(),
        row_id: None,
        model: None,
        effort: None,
    };
    let modelled = |ms, model: &str, effort: &str, label| ttam_core::model::Event {
        model: Some(model.into()),
        effort: Some(effort.into()),
        ..event(ms, EventKind::Started, Some(Provider::Codex), label, label)
    };
    s.events = vec![
        event(
            5_000,
            EventKind::State,
            Some(Provider::Claude),
            "notes",
            "notes: suspended",
        ),
        event(
            9_000,
            EventKind::State,
            Some(Provider::Codex),
            "Release",
            "Release: compacting",
        ),
        event(
            70_000,
            EventKind::State,
            Some(Provider::Grok),
            "",
            "a state change without a row",
        ),
        event(
            4 * HOUR,
            EventKind::Started,
            None,
            "  ",
            "Started: an unnamed session",
        ),
        event(
            26 * HOUR,
            EventKind::Ended,
            Some(Provider::Cursor),
            "Composer",
            "Composer ended",
        ),
        modelled(30 * HOUR, "gpt-6.1-sol", " ", "Blank effort"),
        modelled(36 * HOUR, "gpt-6.1-sol", "xhigh", "Release"),
    ];
    s
}

/// What the resolver decides: two homes of one account where the newer
/// shows, a tie that shows the first, a home without a reading beside one
/// with, and a home of another account apart; each state of a home, a hold
/// under a live reading and a query beside a cached one; scopes read 4:59
/// and 5:00 before the reading; a reached window, one read well before the
/// reading, one restarted since, and an account's own reason beside a window
/// it names and without one.
pub(super) fn resolved() -> Snapshot {
    use ttam_core::demo::window;
    use ttam_core::model::{HomeInfo, ResetCredits, Resets};
    const MIN: u64 = 60_000;
    const HOUR: u64 = 60 * MIN;
    let ahead = |ms: u64| Some(NOW + ms);
    let codex = |profile: &str, read: Option<u64>, week: f64| {
        let at = NOW - read.unwrap_or(0);
        account(
            Provider::Codex,
            profile,
            read,
            vec![
                window(None, 10.0, 300, ahead(HOUR), at),
                window(None, week, 10_080, ahead(50 * HOUR), at),
            ],
        )
    };
    let joined = |rows: &mut [&mut AccountUsage]| {
        let id = rows[0].home_id.clone();
        for row in rows {
            row.same_account = Some(id.clone());
        }
    };
    let mut older = codex("older", Some(10 * MIN), 20.0);
    let mut partial = codex("partial", Some(MIN), 99.99);
    partial.windows[0].used_percent = 0.01;
    partial.windows[0].resets_at_ms = None;
    let mut newer = codex("newer", Some(MIN), 30.0);
    newer.status.live = true;
    joined(&mut [&mut older, &mut newer]);
    let mut tie_a = codex("tie-a", Some(3 * MIN), 40.0);
    let mut tie_b = codex("tie-b", Some(3 * MIN), 60.0);
    joined(&mut [&mut tie_a, &mut tie_b]);
    let mut unread = codex("unread", None, 0.0);
    unread.windows.clear();
    let mut read = codex("read", Some(2 * MIN), 50.0);
    joined(&mut [&mut unread, &mut read]);
    // Beside the home that shows: a refusal, a sign-in that has expired, and
    // of the usage resets a reading, a reason and an error.
    let resets = |reading, error: Option<&str>| {
        Some(ResetCredits {
            reading,
            error: error.map(Into::into),
            unavailable: None,
        })
    };
    let mut shown = codex("shown", Some(MIN), 50.0);
    shown.reset_credits = resets(None, Some("the resets were not answered"));
    let mut turned_away = codex("turned-away", Some(3 * MIN), 45.0);
    turned_away.status.error = Some("the usage service answered 429".into());
    turned_away.status.retry_at_ms = ahead(4 * MIN);
    turned_away.reset_credits = resets(
        Some(Resets {
            available: 2,
            next_expires_at_ms: ahead(30 * HOUR),
            observed_at_ms: NOW - 3 * MIN,
        }),
        None,
    );
    let mut ended = codex("ended", None, 0.0);
    ended.windows.clear();
    ended.status.unusable = Some(ttam_core::model::Unusable::Expired);
    ended.note = Some("A synthetic sign-in expired: start the app.".into());
    ended.reset_credits = Some(ResetCredits {
        unavailable: Some("not asked: a synthetic sign-in expired".into()),
        ..ResetCredits::default()
    });
    joined(&mut [&mut turned_away, &mut shown, &mut ended]);
    let mut apart = codex("apart", Some(4 * MIN), 70.0);
    apart.same_account = Some("codex:elsewhere".into());
    let unseen = codex("unseen", Some(25 * MIN), 10.0);
    let mut refused = codex("refused", Some(6 * MIN), 10.0);
    refused.status.error = Some("the usage service turned the request away".into());
    refused.status.retry_at_ms = ahead(2 * MIN);
    let mut held = codex("held", Some(18_000), 10.0);
    held.status.live = true;
    // A wait that is over.
    held.status.retry_at_ms = Some(NOW - 5_000);
    let mut asked = codex("asked", Some(14 * MIN), 10.0);
    asked.status.refreshing = true;
    let mut asking = codex("asking", None, 0.0);
    asking.windows.clear();
    asking.status.refreshing = true;
    let mut unused = codex("unused", Some(3 * HOUR), 10.0);
    unused.status.unusable = Some(ttam_core::model::Unusable::Expired);
    let mut elsewhere = codex("elsewhere", None, 0.0);
    elsewhere.windows.clear();
    elsewhere.status.unusable = Some(ttam_core::model::Unusable::NotReadHere);
    elsewhere.status.unavailable =
        Some("The sign-in is kept in a synthetic vault, which TTAM does not read.".into());
    let mut overridden = codex("overridden", None, 0.0);
    overridden.windows.clear();
    overridden.status.unusable = Some(ttam_core::model::Unusable::Overridden);
    overridden.status.unavailable = Some("Its settings.json sets a synthetic name.".into());
    let mut reached = codex("reached", Some(MIN), 100.0);
    reached.windows[1].limited = Some("weekly_limit".into());
    reached.windows[0].limited = Some("five_hour".into());
    reached.windows[0].resets_at_ms = Some(NOW - MIN);
    // A reached week read ten minutes before the reading: the mark, and the
    // week's own age.
    let mut reached_older = codex("reached-older", Some(MIN), 100.0);
    reached_older.status.live = true;
    reached_older.windows[1].limited = Some("weekly_limit".into());
    reached_older.windows[1].observed_at_ms = NOW - 11 * MIN;
    let mut named = codex("named", Some(MIN), 100.0);
    named.status.limited = Some("seven_day".into());
    // The account record named the week but had no window. The week
    // came from another record and cannot clear the account's limit.
    let mut separate = codex("separate", Some(30 * MIN), 70.0);
    separate.status.limited = Some("weekly_limit".into());
    separate.windows[1].resets_at_ms = Some(NOW - 10 * MIN);
    // Fast weeks: one whose use a reached five-hour limit only pauses, one
    // that would run out within that pause, one that its account's own limit
    // stops, and one that would run out when exactly nine tenths of it have
    // passed, as five hours in `exact` would. A reached week stops the fast
    // five hours beside it, as does a model family's week in `family`, whose
    // provider only says that all of it is used.
    let mut paused = codex("paused", Some(MIN), 90.0);
    paused.windows[0].used_percent = 100.0;
    paused.windows[0].limited = Some("five_hour".into());
    paused.status.limited = Some("five_hour".into());
    paused.status.limit_from_window = true;
    let mut within = codex("within", Some(MIN), 99.9);
    within.windows[0] = paused.windows[0].clone();
    within.status = paused.status.clone();
    let mut exact = codex("exact", Some(0), 10.0);
    exact.windows[0].used_percent = 32.0;
    exact.windows[0].resets_at_ms = Some(NOW + 300 * MIN - 5_184_000);
    let mut family = codex("family", Some(0), 100.0);
    family.windows[0].used_percent = 70.0;
    family.windows[0].resets_at_ms = ahead(2 * HOUR);
    for window in &mut family.windows {
        window.scope = Some("Gemini".into());
    }
    let mut stopped = codex("stopped", Some(MIN), 100.0);
    stopped.windows[0].used_percent = 90.0;
    stopped.windows[0].resets_at_ms = ahead(2 * HOUR);
    stopped.windows[1].limited = Some("weekly_limit".into());
    let mut edge = codex("edge", Some(0), 50.0);
    edge.windows[1].resets_at_ms = ahead(55 * 10_080 * MIN / 100);
    // Five hours just begun and a week about to reset, each with half a
    // percent of its time behind or before it, and a millisecond more.
    let ends = |label, more| {
        let mut ends = codex(label, Some(0), 20.0);
        ends.windows[0].resets_at_ms = ahead(300 * MIN - 300 * MIN / 200 - more);
        ends.windows[1].resets_at_ms = ahead(10_080 * MIN / 200 + more);
        ends
    };
    let mut own = codex("own", Some(MIN), 90.0);
    own.status.limited = Some("spend_cap".into());
    own.status.credits = Some(ttam_core::model::Credits {
        has_credits: true,
        unlimited: false,
        balance: None,
    });
    // The entry repeats a window's reason that names no period, and the
    // window has reset since: the reason was the window's.
    let mut repeated = codex("repeated", Some(MIN), 40.0);
    repeated.windows[0].limited = Some("synthetic_lock".into());
    repeated.windows[0].resets_at_ms = Some(NOW - MIN);
    repeated.status.limited = Some("synthetic_lock".into());
    repeated.status.limit_from_window = true;
    // Same words, but the account's own policy survives the reset.
    let mut policy = codex("policy", Some(MIN), 40.0);
    policy.windows.clone_from(&repeated.windows);
    policy.status.limited.clone_from(&repeated.status.limited);
    // The independent restriction heads the note even with a reached scope.
    let mut scoped_week = window(Some("Fable"), 100.0, 10_080, ahead(HOUR), NOW - MIN);
    scoped_week.limited = Some("weekly_limit".into());
    policy.windows.push(scoped_week);
    let mut scoped_five = window(Some("FABLE"), 100.0, 300, ahead(HOUR), NOW - MIN);
    scoped_five.limited = Some("five_hour_limit".into());
    policy.windows.push(scoped_five);
    // Names that share their words: each label still says which one it is.
    let mut families = codex("families", Some(0), 40.0);
    families.windows = ["Gemini Argon", "Gemini", "Gemini 5 Argon"]
        .map(|scope| window(Some(scope), 40.0, 10_080, ahead(50 * HOUR), NOW))
        .into();
    let mut scoped = account(
        Provider::Claude,
        "claude",
        Some(2_000),
        vec![
            window(None, 40.0, 300, ahead(2 * HOUR), NOW - 2_000),
            window(
                Some("Fable"),
                30.0,
                10_080,
                ahead(50 * HOUR),
                NOW - 2_000 - 299_000,
            ),
            window(
                Some("Haiku"),
                50.0,
                10_080,
                ahead(50 * HOUR),
                NOW - 2_000 - 300_000,
            ),
            // A whole period elapsed without a reported reset time.
            window(Some("Tools"), 25.0, 300, None, NOW - 6 * HOUR),
        ],
    );
    scoped.status.live = true;
    let mut s = accounts_only(vec![
        scoped,
        partial,
        older,
        tie_a,
        unread,
        turned_away,
        shown,
        ended,
        apart,
        newer,
        tie_b,
        read,
        unseen,
        refused,
        held,
        asked,
        asking,
        unused,
        elsewhere,
        overridden,
        reached,
        reached_older,
        named,
        separate,
        paused,
        within,
        exact,
        family,
        stopped,
        edge,
        ends("ends", 0),
        ends("inner", 1),
        own,
        repeated,
        policy,
        families,
    ]);
    s.homes = s
        .account_usage
        .iter()
        .map(|row| HomeInfo {
            id: row.home_id.clone(),
            provider: row.provider,
            label: row.profile.clone(),
            path: format!("{HOME}/{}", row.profile),
            present: (row.profile != "unseen").then_some(true),
        })
        .collect();
    s
}

/// One account of each provider on its default home, none of them read:
/// which periods each provider's card shows without a reading. COVERAGE
/// names a home by the home's name, and keeps the source of a provider TTAM
/// does not know as it is.
pub(super) fn every_provider() -> Snapshot {
    let mut s = accounts_only(
        Provider::ALL
            .into_iter()
            .map(|provider| account(provider, provider.id(), None, Vec::new()))
            .collect(),
    );
    s.diagnostics = Provider::ALL
        .into_iter()
        .flat_map(|provider| {
            let id = provider.id();
            [
                ttam_core::model::Diagnostic::info(format!("{id}:{id}"), "the default home"),
                ttam_core::model::Diagnostic::info(
                    format!("{id}:{id}-work"),
                    "a home that repeats it",
                ),
                ttam_core::model::Diagnostic::info(format!("{id}:Team"), "a home of its own name"),
            ]
        })
        .chain([
            ttam_core::model::Diagnostic::warning("example:work", "a provider TTAM does not know"),
            ttam_core::model::Diagnostic::warning("collector:", "a source of no home"),
        ])
        .collect();
    s
}
