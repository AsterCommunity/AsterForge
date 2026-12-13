//! The store's DEBUG decision events (#294), on `SQLite` (feature `mfa`, which issues codes): each
//! decision is one event with its classification fields, and no event carries a secret, a code
//! or a subject.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use aster_forge_logging::Level;
use aster_forge_logging::test_support::{CapturedEvent, CapturedLogs};

use super::*;

/// The events with `message`, in order.
fn named<'a>(events: &'a [CapturedEvent], message: &str) -> Vec<&'a CapturedEvent> {
    events
        .iter()
        .filter(|event| event.message == message)
        .collect()
}

#[tokio::test]
async fn issue_check_and_cleanup_decisions_are_debug_events_without_secrets() {
    let (database, db) = Backend::Sqlite.open().await;
    let clock = ManualClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let logs = CapturedLogs::new();

    let (code, link) = logs
        .capture_future(async {
            let code = issue_code(&db, &store, ALICE, 3).await;
            let link = issue_link(&db, &store, ALICE, &RESET, None).await;
            for (input, accepted) in [("000000x", false), (code.code(), true)] {
                let verdict = as_account!(&db, ALICE, |subject, token| store
                    .consume_account_code_in(token, &EMAIL_CODE, &subject, input))
                .expect("consume code");
                assert_eq!(matches!(verdict, CodeVerdict::Accepted(_)), accepted);
            }
            assert!(
                confirm_link(&db, &store, &RESET, link.secret().expose())
                    .await
                    .is_some()
            );
            clock.advance(3_600);
            let deleted = store
                .delete_expired(NonZeroU32::new(10).expect("limit"))
                .await
                .expect("delete");
            assert_eq!(deleted, 2);
            (code.code().to_owned(), link.secret().expose().to_owned())
        })
        .await;

    let events = logs.events();
    let issued = named(&events, "verification token issued");
    assert_eq!(issued.len(), 2);
    assert_eq!(
        issued[0].field("purpose"),
        Some("com.astercosm.test.email-code")
    );
    assert_eq!(issued[0].field("token_kind"), Some("code"));
    assert_eq!(issued[1].field("token_kind"), Some("link"));
    let checked: Vec<_> = named(&events, "verification token checked")
        .iter()
        .map(|event| (event.field("token_kind"), event.field("verdict")))
        .collect();
    assert_eq!(
        checked,
        [
            (Some("code"), Some(CodeVerdict::Rejected.as_str())),
            (Some("code"), Some("accepted")),
            (Some("link"), Some("accepted")),
        ]
    );
    let deleted = named(&events, "expired verification rows deleted");
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0].field("deleted"), Some("2"));
    assert_eq!(deleted[0].field("limit"), Some("10"));
    assert!(
        events
            .iter()
            .filter(|event| event.target.starts_with("aster_forge_auth"))
            .all(|event| event.level == Level::Debug)
    );
    let text = logs.text();
    assert!(!text.contains(&code), "{text}");
    assert!(!text.contains(&link), "{text}");
    assert!(!text.contains("account:7"), "{text}");
    db.close().await.expect("close");
    database.cleanup().await;
}
