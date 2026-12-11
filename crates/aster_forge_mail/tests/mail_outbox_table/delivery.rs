//! Dispatch marks rows sent or retried, message ids and product template codes.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// One dispatch pass: the delivered row is marked sent with its payload cleared, the failing one
/// goes to retry with the delivery error; neither stays due.
pub(super) async fn dispatch_marks_sent_and_retry(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = MailOutboxStore::connect(
        &migrate_mail(
            &db,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .await
        .expect("migrate"),
        instance(),
    )
    .expect("store");
    let sent = enqueue(&store, &db, request("ok@example.com"))
        .await
        .expect("row")
        .created();
    enqueue(&store, &db, request("down@example.com"))
        .await
        .expect("row")
        .created();
    let config = threshold_config();
    let stats = store
        .dispatch_due(
            &config,
            &memory_sender(),
            |delivery| async move {
                if delivery.row().to_address == "ok@example.com" {
                    assert_eq!(delivery.row().payload_json.as_ref(), r#"{"code":"123456"}"#);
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
    assert_eq!(stats.claimed, 2);
    assert_eq!(stats.sent, 1);
    assert_eq!(stats.retried, 1);
    assert_eq!(store.count_active().await.expect("count"), 1, "the retry");
    let payload: String = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT payload_json FROM {TABLE} WHERE id = {}", sent.id),
        ))
        .await
        .expect("payload")
        .expect("row")
        .try_get_by_index(0)
        .expect("text");
    assert_eq!(payload, StoredMailPayload::CLEARED_JSON);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Every message of an outbox row carries the row's idempotency key, and so one stable
/// `Message-ID` (#239). The first send is accepted by the server but fails locally (the reply was
/// lost, RFC 5321 §4.5.3.2.6), so the row is retried and delivered again: both messages carry
/// the row's key and the same id.
pub(super) async fn every_delivery_of_a_row_carries_its_message_id(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let due = instant();
    let row = enqueue(&store, &db, request("message-id@example.com"))
        .await
        .expect("row")
        .created();
    let sender = test_sender(std::time::Duration::from_secs(15), 1);
    let stats = at_time(&store, &clock, due)
        .dispatch_due(
            &threshold_config(),
            &sender,
            send,
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("first dispatch");
    assert_eq!((stats.claimed, stats.retried), (1, 1));
    let retry_at = due + Duration::seconds(threshold_config().retry_policy.retry_delay_secs(1));
    let stats = at_time(&store, &clock, retry_at)
        .dispatch_due(
            &threshold_config(),
            &sender,
            send,
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("redelivery");
    assert_eq!((stats.claimed, stats.sent), (1, 1));

    let messages = captured(&sender);
    assert_eq!(messages.len(), 2, "the delivery and the redelivery");
    for message in &messages {
        assert_eq!(
            message.idempotency_key.as_ref(),
            Some(&row.idempotency_key),
            "the message carries the row's key"
        );
        assert_eq!(message.to.address, row.to_address);
        assert_eq!(message.from.address, mail_settings().from_address);
    }
    let message_id = messages[0]
        .message_id()
        .expect("an outbox message has a Message-ID");
    assert_eq!(
        messages[1].message_id(),
        Some(message_id),
        "a redelivery carries the same Message-ID"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Only the row's own successful send marks it sent: a `deliver` that returns `Ok(())` without
/// sending (one that kept an earlier row's outcome, for example) leaves the row for a retry with
/// the unsent error and its payload.
pub(super) async fn a_delivery_that_did_not_send_is_not_marked_sent(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let due = instant();
    let row = enqueue(&store, &db, request("unsent@example.com"))
        .await
        .expect("row")
        .created();
    let sender = memory_sender();
    let stats = at_time(&store, &clock, due)
        .dispatch_due(
            &threshold_config(),
            &sender,
            |_delivery| async { Ok::<(), TestDispatchError>(()) },
            |_context, _attempt, _subject| async { panic!("nothing was sent") },
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!((stats.claimed, stats.sent, stats.retried), (1, 0, 1));
    let stored = fresh_entry(&db, row.id).await;
    assert_eq!(stored.status, MailOutboxStatus::Retry);
    assert_eq!(
        stored.last_error.as_deref(),
        Some("mail outbox delivery returned without sending the mail")
    );
    assert_eq!(stored.payload_json, row.payload_json, "the payload is kept");
    assert!(captured(&sender).is_empty(), "no mail went out");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A product code outside the codes Forge used to enumerate goes through enqueue, claim and
/// delivery unchanged, and is stored as written.
pub(super) async fn a_product_template_code_round_trips(backend: Backend) {
    const QUOTA_WARNING: MailTemplateCode = MailTemplateCode::new("quota_warning_90");
    let (database, db) = backend.open().await;
    let store = MailOutboxStore::connect(
        &migrate_mail(
            &db,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .await
        .expect("migrate"),
        instance(),
    )
    .expect("store");
    let row = enqueue(
        &store,
        &db,
        MailOutboxCreate {
            template_code: QUOTA_WARNING,
            ..request("quota@example.com")
        },
    )
    .await
    .expect("row")
    .created();
    assert_eq!(stored_template_code(&db, row.id).await, "quota_warning_90");
    let delivered = std::sync::Mutex::new(Vec::new());
    let sent = std::sync::Mutex::new(Vec::new());
    let stats = store
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            |delivery| async {
                delivered
                    .lock()
                    .expect("delivered")
                    .push(delivery.row().template_code.clone());
                send(delivery).await
            },
            |context, _attempt, _subject| async {
                sent.lock().expect("sent").push(context.template_code);
            },
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!((stats.claimed, stats.sent), (1, 1));
    assert_eq!(*delivered.lock().expect("delivered"), [QUOTA_WARNING]);
    assert_eq!(*sent.lock().expect("sent"), ["quota_warning_90"]);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A row whose stored code breaks the rules (written outside the store) fails the listing with
/// a database error instead of reaching delivery as an unchecked code.
pub(super) async fn a_stored_code_breaking_the_rules_fails_the_listing(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = MailOutboxStore::connect(
        &migrate_mail(
            &db,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .await
        .expect("migrate"),
        instance(),
    )
    .expect("store");
    let row = enqueue(&store, &db, request("tampered@example.com"))
        .await
        .expect("row")
        .created();
    db.execute_sql(&format!(
        "UPDATE {TABLE} SET template_code = 'Login-Code' WHERE id = {}",
        row.id
    ))
    .await
    .expect("tamper");
    let error = store
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            send,
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect_err("an invalid stored code");
    assert!(
        matches!(
            error,
            TestDispatchError::Store(MailOutboxStoreError::Database(_))
        ),
        "{error:?}"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

async fn stored_template_code(db: &DatabaseConnection, id: i64) -> String {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT template_code FROM {TABLE} WHERE id = {id}"),
    ))
    .await
    .expect("code query")
    .expect("row")
    .try_get_by_index(0)
    .expect("text")
}
