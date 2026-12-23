//! Cursor: one account of the user's, and a sign-in that expires.

use super::*;

#[test]
fn a_cursor_home_shows_the_usage_of_the_users_cli_sign_in() {
    let temp = TempDir::new().unwrap();
    cursor_sign_in(temp.path(), "synthetic|cursor-one", 4_000_000_000);
    let (cursor, asked) = scripted(vec![period_usage()], false);
    let (mut service, home) = cursor_service(temp.path(), cursor);
    assert!(service.poll(1000, false, &[])[0].status.refreshing);
    let rows = settle(&mut service, 1000, &[]);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.provider, Provider::Cursor);
    assert_eq!(row.home_id, home.id(Provider::Cursor));
    assert_eq!(
        scopes(row),
        [
            ("", WindowKind::Monthly, 6.0),
            ("Auto and Composer", WindowKind::Monthly, 12.5),
            ("Other models", WindowKind::Monthly, 0.25),
        ]
    );
    assert!(row.status.live && row.status.error.is_none(), "{row:?}");
    assert_eq!(row.source, "live Cursor period usage");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    let json = serde_json::to_string(&rows).unwrap();
    assert!(!json.contains("cursor-one") && !json.contains("synthetic.invalid"));
}

#[test]
fn a_cursor_account_switch_drops_the_reading_and_an_expired_token_asks_nothing() {
    let temp = TempDir::new().unwrap();
    cursor_sign_in(temp.path(), "synthetic|cursor-one", 4_000_000_000);
    let (cursor, asked) = scripted(vec![period_usage(), period_usage()], false);
    let (mut service, _) = cursor_service(temp.path(), cursor);
    service.poll(1000, false, &[]);
    assert!(settle(&mut service, 1000, &[])[0].status.live);
    // Another account signs in, whose token has expired: nothing of the
    // first account is shown, and nothing is asked.
    cursor_sign_in(temp.path(), "synthetic|cursor-two-x", 1);
    service
        .sign_ins
        .forget(Provider::Cursor, &service.service.slots[0].home);
    service.poll(2000, true, &[]);
    let rows = settle(&mut service, 2000, &[]);
    let row = &rows[0];
    assert_eq!(row.observed_at_ms, None, "{row:?}");
    assert!(row.windows.is_empty() && !row.status.live, "{row:?}");
    assert_eq!(row.status.unusable, Some(Unusable::Expired));
    assert_eq!(
        row.status.unavailable.as_deref(),
        Some(crate::cursor_usage::WORDS.expired)
    );
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

/// A token sent just before it expires can reach Cursor after: Cursor
/// refuses it with a 401. The row says that the sign-in was not
/// accepted, and once the expiry has passed, that it expired. Neither
/// shows the earlier reading as live.
#[test]
fn a_cursor_token_refused_as_it_expires_says_so_and_then_that_it_expired() {
    use std::sync::atomic::AtomicU64;
    const EXPIRY_S: u64 = 4_000_000_000;
    static NOW: AtomicU64 = AtomicU64::new(EXPIRY_S * 1000 - 1000);
    fn clock() -> u64 {
        NOW.load(Ordering::Relaxed)
    }
    let temp = TempDir::new().unwrap();
    cursor_sign_in(temp.path(), "synthetic|cursor-one", EXPIRY_S);
    let (cursor, asked) = scripted(vec![period_usage(), Err(HttpError::status(401))], false);
    let (mut service, _) = cursor_service(temp.path(), scripted(vec![], false).0);
    service.sources[Provider::Cursor] = Some(Ok(Source::Reader(Reader::Cursor(Arc::new(
        UsageReader::with_transport(Box::new(cursor)).on_clock(clock),
    )))));
    service.wall = clock;
    service.poll(1000, false, &[]);
    let read = settle(&mut service, 1000, &[]).remove(0);
    assert!(read.status.live, "{read:?}");
    service.poll(2000, true, &[]);
    let row = settle(&mut service, 2000, &[]).remove(0);
    assert_eq!(
        row.status.error.as_deref(),
        Some(crate::cursor_usage::WORDS.rejected)
    );
    assert!(!row.status.live && row.status.unusable.is_none(), "{row:?}");
    assert!(row.source.starts_with("cached "), "{row:?}");
    assert_eq!(row.observed_at_ms, read.observed_at_ms);
    NOW.store(EXPIRY_S * 1000, Ordering::Relaxed);
    service.poll(3000, true, &[]);
    let row = settle(&mut service, 3000, &[]).remove(0);
    assert_eq!(row.status.unusable, Some(Unusable::Expired), "{row:?}");
    assert_eq!(row.status.error, None);
    assert!(!row.status.live);
    assert_eq!(row.observed_at_ms, read.observed_at_ms);
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

/// Not knowing where the CLI keeps the sign-in is neither a damaged one
/// nor none at all.
#[test]
fn a_cursor_sign_in_ttam_does_not_read_is_neither_failed_nor_missing_and_asks_nothing() {
    let temp = TempDir::new().unwrap();
    cursor_sign_in(temp.path(), "synthetic|cursor-one", 4_000_000_000);
    let (cursor, asked) = scripted(vec![period_usage()], false);
    let (mut service, home) = cursor_service(temp.path(), cursor);
    service.sign_ins = SignIns::new(None, None);
    service.poll(1000, false, &[]);
    let rows = settle(&mut service, 1000, &[]);
    let row = &rows[0];
    assert_eq!(row.observed_at_ms, None);
    assert_eq!(row.status.unusable, Some(Unusable::NotReadHere), "{row:?}");
    assert_eq!(row.status.error, None);
    assert_eq!(
        row.status.unavailable.as_deref(),
        Some(crate::cursor_usage::WORDS.elsewhere)
    );
    assert_eq!(asked.load(Ordering::SeqCst), 0);
    let report = crate::usage::UsageReport::new(
        vec![crate::model::HomeInfo::of(
            Provider::Cursor,
            &home,
            crate::homes::Presence::There,
        )],
        rows.clone(),
        vec![],
        1000,
    );
    assert!(report.complete());
}

#[test]
fn switched_off_cursor_usage_reads_no_sign_in_and_asks_nothing() {
    const SUBJECT: &str = "synthetic|cursor-switched-off";
    let temp = TempDir::new().unwrap();
    cursor_sign_in(temp.path(), SUBJECT, 4_000_000_000);
    let home = home(temp.path(), ".cursor");
    let mut homes = PerProvider::<Vec<Home>>::default();
    homes[Provider::Cursor] = vec![home];
    // `[cursor] usage = false`: the service gives its homes no slot.
    let mut queries = PerProvider::<LiveQuery>::default();
    queries[Provider::Cursor].enabled = false;
    let mut service = Live::new(LiveUsageService::new(None, homes.clone(), &queries));
    service.sign_ins = SignIns::new(Some(temp.path().into()), None);
    service.set_homes(Provider::Cursor, &homes[Provider::Cursor]);
    assert!(service.poll(1000, true, &[]).is_empty());
    assert!(service.finish(&[]).is_empty());
    assert_eq!(crate::secret::tests::reads_under(temp.path()), 0);
}
