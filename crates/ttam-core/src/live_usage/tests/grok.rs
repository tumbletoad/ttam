//! Grok: the weekly share, and a sign-in that expires.

use super::*;

#[test]
fn a_grok_home_shows_the_weekly_share_of_its_cli_sign_in() {
    let temp = TempDir::new().unwrap();
    let (xai, asked) = scripted(vec![grok_billing("16.0")], false);
    let (mut service, home) = grok_service(temp.path(), xai);
    grok_sign_in(&home, "synthetic-grok-one", VALID);
    assert!(service.poll(1000, false, &[])[0].status.refreshing);
    let rows = settle(&mut service, 1000, &[]);
    let row = &rows[0];
    assert_eq!(
        (row.provider, row.home_id.clone()),
        (Provider::Grok, home.id(Provider::Grok))
    );
    assert_eq!(scopes(row), [("", WindowKind::Weekly, 16.0)]);
    assert!(row.status.live && row.status.error.is_none(), "{row:?}");
    assert_eq!(row.source, "live Grok billing");
    assert_eq!(row.plan, None);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    let json = serde_json::to_string(&rows).unwrap();
    for hidden in crate::grok_sign_in::tests::HIDDEN
        .iter()
        .chain(&["synthetic-grok-one"])
    {
        assert!(!json.contains(hidden), "{json}");
    }
}

/// The service answered 503 once while its billing backend was down
/// (2026-11-22): the reading before stays, as cached, with the failure.
#[test]
fn a_grok_server_error_keeps_the_reading_before_as_cached_and_says_so() {
    let temp = TempDir::new().unwrap();
    let (xai, asked) = scripted(
        vec![
            grok_billing("16.0"),
            Err(HttpError::status(503)),
            grok_billing("20"),
        ],
        false,
    );
    let (mut service, home) = grok_service(temp.path(), xai);
    grok_sign_in(&home, "synthetic-grok-one", VALID);
    service.poll(1000, false, &[]);
    let read = settle(&mut service, 1000, &[]).remove(0);
    assert!(read.status.live);
    service.poll(2000, true, &[]);
    let row = settle(&mut service, 2000, &[]).remove(0);
    assert!(row.status.live && row.status.error.is_none(), "{row:?}");
    let row = service.stale(2000, &[]).remove(0);
    assert_eq!(
        row.status.error.as_deref(),
        Some(crate::grok_usage::WORDS.status)
    );
    assert!(!row.status.live, "{row:?}");
    assert!(row.source.starts_with("cached"), "{row:?}");
    assert_eq!(row.observed_at_ms, read.observed_at_ms);
    assert_eq!(scopes(&row), [("", WindowKind::Weekly, 16.0)]);
    service.poll(3000, true, &[]);
    let row = settle(&mut service, 3000, &[]).remove(0);
    assert!(row.status.live && row.status.error.is_none(), "{row:?}");
    assert_eq!(scopes(&row), [("", WindowKind::Weekly, 20.0)]);
    assert_eq!(asked.load(Ordering::SeqCst), 3);
}

#[test]
fn a_grok_account_switch_drops_the_reading_and_an_expired_token_asks_nothing() {
    let temp = TempDir::new().unwrap();
    let (xai, asked) = scripted(vec![grok_billing("16.0")], false);
    let (mut service, home) = grok_service(temp.path(), xai);
    grok_sign_in(&home, "synthetic-grok-one", VALID);
    service.poll(1000, false, &[]);
    assert!(settle(&mut service, 1000, &[])[0].status.live);
    grok_sign_in(&home, "synthetic-grok-two-x", EXPIRED);
    service.sign_ins.forget(Provider::Grok, &home);
    service.poll(2000, true, &[]);
    let row = settle(&mut service, 2000, &[]).remove(0);
    assert_eq!(row.observed_at_ms, None, "{row:?}");
    assert!(row.windows.is_empty() && !row.status.live, "{row:?}");
    assert_eq!(row.status.unusable, Some(Unusable::Expired));
    assert_eq!(
        row.status.unavailable.as_deref(),
        Some(crate::grok_usage::WORDS.expired)
    );
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

/// A token sent just before it expires can reach xAI after: the service
/// refuses it with a 401. The row says that the sign-in was not
/// accepted, and once the expiry has passed, that it expired and that
/// the CLI renews it or asks to sign in again. Neither shows the
/// earlier reading as live.
#[test]
fn a_grok_token_refused_as_it_expires_says_so_and_then_that_it_expired() {
    use std::sync::atomic::AtomicU64;
    const EXPIRY_MS: u64 = 4_000_000_000_000;
    static NOW: AtomicU64 = AtomicU64::new(EXPIRY_MS - 1000);
    fn clock() -> u64 {
        NOW.load(Ordering::Relaxed)
    }
    let temp = TempDir::new().unwrap();
    let (xai, asked) = scripted(
        vec![grok_billing("16.0"), Err(HttpError::status(401))],
        false,
    );
    let (mut service, home) = grok_service(temp.path(), scripted(vec![], false).0);
    service.sources[Provider::Grok] = Some(Ok(Source::Reader(Reader::Grok(Arc::new(
        BillingReader::with_transport(Box::new(xai)).on_clock(clock),
    )))));
    service.wall = clock;
    // The saved expiry, which is earlier than the token's own.
    grok_sign_in(&home, "synthetic-grok-one", "2096-10-02T07:06:40Z");
    service.poll(1000, false, &[]);
    let read = settle(&mut service, 1000, &[]).remove(0);
    assert!(read.status.live, "{read:?}");
    service.poll(2000, true, &[]);
    let row = settle(&mut service, 2000, &[]).remove(0);
    assert_eq!(
        row.status.error.as_deref(),
        Some(crate::grok_usage::WORDS.rejected)
    );
    assert!(!row.status.live && row.status.unusable.is_none(), "{row:?}");
    assert!(row.source.starts_with("cached "), "{row:?}");
    assert_eq!(row.observed_at_ms, read.observed_at_ms);
    NOW.store(EXPIRY_MS, Ordering::Relaxed);
    service.poll(3000, true, &[]);
    let row = settle(&mut service, 3000, &[]).remove(0);
    assert_eq!(row.status.unusable, Some(Unusable::Expired), "{row:?}");
    assert_eq!(row.status.error, None);
    assert!(!row.status.live);
    assert_eq!(row.observed_at_ms, read.observed_at_ms);
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    // The note, not a reason of its own, says what renews the sign-in.
    assert_eq!(row.status.unavailable, None);
    let note = row.note.as_deref();
    assert!(note.unwrap().contains("asks to sign in again"), "{row:?}");
    assert_eq!(
        crate::token_usage::expired_clause(note),
        "sign-in expired: start the Grok CLI"
    );
}
