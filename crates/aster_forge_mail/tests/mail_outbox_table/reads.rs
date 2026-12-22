//! The test-support reads (`find`, `find_latest`): what a product test inspects after a flow
//! queued a mail or a dispatch pass moved it.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

const ACTIVATION: MailTemplateCode = MailTemplateCode::new("register_activation");
const CONTACT_CHANGE: MailTemplateCode = MailTemplateCode::new("contact_change_confirmation");
const INVITATION: MailTemplateCode = MailTemplateCode::new("user_invitation");

/// A request for `template`; the store dates it when it is queued.
fn templated(template: MailTemplateCode, to_address: &str) -> MailOutboxCreate {
    MailOutboxCreate {
        template_code: template,
        payload_json: StoredMailPayload::from(format!(r#"{{"token":"{to_address}"}}"#)),
        ..request(to_address)
    }
}

/// A dispatch pass at `at` with `max_attempts`: rows sent to an address starting with `ok`
/// are sent, the others fail without sending.
async fn pass(store: &MailOutboxStore, clock: &ManualClock, at: DateTime<Utc>, max_attempts: i32) {
    at_time(store, clock, at)
        .dispatch_due(
            &MailOutboxDispatchConfig::new(
                20,
                1,
                MailOutboxRetryPolicy::new(max_attempts, DEFAULT_ERROR_MAX_LEN)
                    .expect("valid retry policy"),
            )
            .expect("valid dispatch config"),
            &memory_sender(),
            |delivery| async move {
                if delivery.row().to_address.starts_with("ok") {
                    send(delivery).await
                } else {
                    Err(TestDispatchError::Delivery)
                }
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
}

/// The state each row of [`test_support_reads_return_the_stored_rows`] was left in, as `find`
/// returned it.
fn assert_dispatch_states(
    sent: &MailOutboxEntry,
    failed: &MailOutboxEntry,
    retried: &MailOutboxEntry,
    pending: &MailOutboxEntry,
) {
    assert_eq!(sent.status, MailOutboxStatus::Sent);
    assert_eq!(sent.payload_json.as_ref(), StoredMailPayload::CLEARED_JSON);
    assert_eq!(sent.last_error, None);
    assert!(sent.sent_at.is_some());
    assert_eq!(failed.status, MailOutboxStatus::Failed);
    assert_eq!(
        failed.payload_json.as_ref(),
        StoredMailPayload::CLEARED_JSON
    );
    assert_eq!(failed.attempt_count, 1);
    assert!(failed.last_error.is_some());
    assert_eq!(retried.status, MailOutboxStatus::Retry);
    assert_eq!(
        retried.payload_json.as_ref(),
        r#"{"token":"down-retry@example.com"}"#
    );
    assert_eq!(retried.attempt_count, 1);
    assert!(retried.last_error.is_some());
    assert_eq!(pending.status, MailOutboxStatus::Pending);
    assert_eq!(pending.attempt_count, 0);
}

/// `find` returns each row as a fresh SQL read does, in every state dispatch leaves it (sent and
/// failed with the payload cleared, retry with the error and the payload kept, pending as
/// queued), and `None` for an id no row has. `find_latest` returns the highest id among the given
/// template codes whatever its status, `None` for codes no row has or none at all, and ignores
/// rows of other codes.
pub(super) async fn test_support_reads_return_the_stored_rows(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    assert_eq!(store.find(1).await.expect("find"), None);
    assert_eq!(
        store.find_latest(&[ACTIVATION]).await.expect("latest"),
        None
    );

    let due = instant();
    // Queued at `at`, so due then.
    let queue = |request, at| {
        let (store, clock, db) = (&store, &clock, &db);
        async move {
            enqueue(at_time(store, clock, at), db, request)
                .await
                .expect("create")
                .created()
        }
    };
    let sent = queue(templated(ACTIVATION, "ok-sent@example.com"), due).await;
    let failed = queue(templated(CONTACT_CHANGE, "down-failed@example.com"), due).await;
    // The first pass fails on the first attempt: `failed` is final, `sent` is sent.
    pass(&store, &clock, due, 1).await;
    let retried = queue(templated(CONTACT_CHANGE, "down-retry@example.com"), due).await;
    // The second pass allows more attempts: `retried` is scheduled again.
    pass(&store, &clock, due + Duration::seconds(1), 3).await;
    let pending = queue(
        templated(ACTIVATION, "ok-later@example.com"),
        due + Duration::hours(1),
    )
    .await;
    let invitation = queue(
        templated(INVITATION, "ok-invited@example.com"),
        due + Duration::hours(1),
    )
    .await;

    let mut found = Vec::new();
    for queued in [&sent, &failed, &retried, &pending, &invitation] {
        let entry = store.find(queued.id).await.expect("find").expect("the row");
        assert_eq!(entry, fresh_entry(&db, queued.id).await);
        found.push(entry);
    }
    let [sent, failed, retried, pending, invitation] =
        <[MailOutboxEntry; 5]>::try_from(found).expect("five rows");
    assert_dispatch_states(&sent, &failed, &retried, &pending);
    for missing in [0, -1, invitation.id + 1, i64::MAX] {
        assert_eq!(store.find(missing).await.expect("find"), None, "{missing}");
    }

    let latest =
        async |templates: &[MailTemplateCode]| store.find_latest(templates).await.expect("latest");
    assert_eq!(latest(&[ACTIVATION]).await.as_ref(), Some(&pending));
    // The latest contact change is the retried row, not the failed one before it.
    assert_eq!(latest(&[CONTACT_CHANGE]).await.as_ref(), Some(&retried));
    assert_eq!(
        latest(&[ACTIVATION, CONTACT_CHANGE]).await.as_ref(),
        Some(&pending)
    );
    assert_eq!(
        latest(&[CONTACT_CHANGE, ACTIVATION]).await.as_ref(),
        Some(&pending),
        "the order of the codes does not matter"
    );
    assert_eq!(latest(&[INVITATION]).await.as_ref(), Some(&invitation));
    assert_eq!(
        latest(&[INVITATION, ACTIVATION, CONTACT_CHANGE])
            .await
            .as_ref(),
        Some(&invitation)
    );
    assert_eq!(
        latest(&[MailTemplateCode::new("password_reset")]).await,
        None
    );
    assert_eq!(latest(&[]).await, None);
    // A sent row is the latest even though its payload is gone.
    let resent = queue(
        templated(ACTIVATION, "ok-resent@example.com"),
        due + Duration::hours(2),
    )
    .await;
    pass(&store, &clock, due + Duration::hours(2), 3).await;
    let resent = store.find(resent.id).await.expect("find").expect("row");
    assert_eq!(resent.status, MailOutboxStatus::Sent);
    assert_eq!(latest(&[ACTIVATION]).await.as_ref(), Some(&resent));
    db.close().await.expect("close");
    database.cleanup().await;
}
