//! A mail enqueued with `MailSupersede::Unsent` supersedes the unsent mails of its purpose to its
//! recipient (#149), and every delivery of a row carries its idempotency key, the correlation
//! with the request that enqueued it (#158).

use std::sync::Mutex;

use aster_forge_db::testing::interleave::Scenario;

use super::*;

const RESET: MailTemplateCode = MailTemplateCode::new("password_reset");

/// A password reset mail to `to_address` under `idempotency_key`, superseding as `supersede`
/// says.
fn reset(to_address: &str, idempotency_key: &str, supersede: MailSupersede) -> MailOutboxCreate {
    MailOutboxCreate {
        idempotency_key: key(idempotency_key),
        template_code: RESET,
        supersede,
        ..request(to_address)
    }
}

async fn state_version(db: &DatabaseConnection, id: i64) -> i64 {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT state_version FROM {TABLE} WHERE id = {id}"),
    ))
    .await
    .expect("version query")
    .expect("row")
    .try_get_by_index::<i64>(0)
    .expect("version")
}

/// The status of each of `rows`, read fresh.
async fn statuses(db: &DatabaseConnection, rows: &[&MailOutboxEntry]) -> Vec<MailOutboxStatus> {
    let mut statuses = Vec::new();
    for row in rows {
        statuses.push(fresh_entry(db, row.id).await.status);
    }
    statuses
}

/// The idempotency keys the product's `on_sent` saw.
type SentKeys = Arc<Mutex<Vec<IdempotencyKey>>>;

/// One pass at `at` that delivers through `sender` and records the keys `on_sent` saw in
/// `sent_keys`.
async fn pass_recording(
    store: &MailOutboxStore,
    clock: &ManualClock,
    sender: &Arc<dyn MailSender>,
    sent_keys: &SentKeys,
    at: DateTime<Utc>,
) -> DispatchStats {
    at_time(store, clock, at)
        .dispatch_due(
            &threshold_config(),
            sender,
            send,
            |context, _attempt, _subject| {
                let sent_keys = sent_keys.clone();
                async move {
                    sent_keys
                        .lock()
                        .expect("sent keys")
                        .push(context.idempotency_key);
                }
            },
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch")
}

/// The unsent mail of the same purpose to the same recipient, in any spelling of the address, is
/// superseded in the enqueue: its payload cleared, its version moved, stamped at the enqueue,
/// never counted, claimed or sent. A mail of another purpose or to another recipient, and one
/// enqueued with `Never` (it has no supersede key), stays.
pub(super) async fn an_enqueue_supersedes_the_unsent_mail_before_it(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(&db, &clock).await, instance()).expect("store");
    let older = enqueue(
        &store,
        &db,
        reset("José@Example.com", "reset:1", MailSupersede::Unsent),
    )
    .await
    .expect("older")
    .created();
    let other_purpose = enqueue(
        &store,
        &db,
        MailOutboxCreate {
            template_code: MailTemplateCode::new("email_change"),
            ..reset("jose\u{301}@example.com", "change:1", MailSupersede::Unsent)
        },
    )
    .await
    .expect("other purpose")
    .created();
    let other_recipient = enqueue(
        &store,
        &db,
        reset("someone@example.com", "reset:2", MailSupersede::Unsent),
    )
    .await
    .expect("other recipient")
    .created();
    let never = enqueue(
        &store,
        &db,
        reset("josé@example.com", "reset:3", MailSupersede::Never),
    )
    .await
    .expect("never")
    .created();
    let version_before = state_version(&db, older.id).await;

    let superseded_at = instant() + Duration::seconds(5);
    clock.set(superseded_at);
    let newer = enqueue(
        &store,
        &db,
        reset(" jose\u{301}@EXAMPLE.COM", "reset:4", MailSupersede::Unsent),
    )
    .await
    .expect("newer")
    .created();

    let superseded = fresh_entry(&db, older.id).await;
    assert_eq!(
        (
            superseded.status,
            superseded.payload_json.as_ref(),
            superseded.updated_at,
            superseded.processing_started_at,
            superseded.claim_stale_at,
            superseded.attempt_count,
        ),
        (
            MailOutboxStatus::Superseded,
            StoredMailPayload::CLEARED_JSON,
            superseded_at,
            None,
            None,
            0,
        )
    );
    assert_ne!(
        state_version(&db, older.id).await,
        version_before,
        "a claim listed before the supersede is fenced out"
    );
    assert_eq!(
        statuses(&db, &[&other_purpose, &other_recipient, &never, &newer]).await,
        [MailOutboxStatus::Pending; 4]
    );
    assert_eq!(store.count_active().await.expect("count"), 4);

    let sender = memory_sender();
    let sent_keys = SentKeys::default();
    let stats = pass_recording(&store, &clock, &sender, &sent_keys, superseded_at).await;
    assert_eq!((stats.claimed, stats.sent), (4, 4), "{stats:?}");
    let mut sent = sent_keys.lock().expect("sent keys").clone();
    sent.sort();
    assert_eq!(
        sent,
        [
            key("change:1"),
            key("reset:2"),
            key("reset:3"),
            key("reset:4")
        ],
        "the superseded mail is never sent"
    );
    assert_eq!(
        fresh_entry(&db, older.id).await.status,
        MailOutboxStatus::Superseded
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A mail waiting for its retry is unsent too: superseded, its last error kept.
pub(super) async fn a_mail_waiting_for_a_retry_is_superseded(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(&db, &clock).await, instance()).expect("store");
    let older = enqueue(
        &store,
        &db,
        reset("retry@example.com", "reset:1", MailSupersede::Unsent),
    )
    .await
    .expect("older")
    .created();
    let stats = at_time(&store, &clock, instant())
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            |_delivery| async { Err(TestDispatchError::Delivery) },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!(stats.retried, 1, "{stats:?}");
    let failed = fresh_entry(&db, older.id).await;
    assert_eq!(failed.status, MailOutboxStatus::Retry);

    enqueue(
        &store,
        &db,
        reset("retry@example.com", "reset:2", MailSupersede::Unsent),
    )
    .await
    .expect("newer")
    .created();
    let superseded = fresh_entry(&db, older.id).await;
    assert_eq!(
        (
            superseded.status,
            superseded.payload_json.as_ref(),
            superseded.attempt_count,
            superseded.last_error.is_some(),
            superseded.last_error,
        ),
        (
            MailOutboxStatus::Superseded,
            StoredMailPayload::CLEARED_JSON,
            1,
            true,
            failed.last_error,
        )
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A mail a dispatcher already claimed is not recalled: the pass is paused right before its send
/// (`mail_outbox_delivery.before_send`) while a newer mail is enqueued; the claimed mail stays
/// processing and goes out, and the newer one goes out after it.
pub(super) async fn a_claimed_mail_is_not_superseded(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(&db, &clock).await, instance()).expect("store");
    let older = enqueue(
        &store,
        &db,
        reset("claimed@example.com", "reset:1", MailSupersede::Unsent),
    )
    .await
    .expect("older")
    .created();
    let sender = memory_sender();
    let sent_keys = SentKeys::default();
    let scenario = Scenario::new();
    let before_send = scenario
        .arm("mail_outbox_delivery.before_send")
        .expect("arm");
    let pass = {
        let (store, clock, sender, sent_keys) = (
            store.clone(),
            clock.clone(),
            sender.clone(),
            sent_keys.clone(),
        );
        scenario.spawn("dispatch", async move {
            pass_recording(&store, &clock, &sender, &sent_keys, instant()).await
        })
    };
    let paused = before_send
        .reached()
        .await
        .expect("claimed, before its send");
    let newer = enqueue(
        &store,
        &db,
        reset("claimed@example.com", "reset:2", MailSupersede::Unsent),
    )
    .await
    .expect("newer")
    .created();
    assert_eq!(
        statuses(&db, &[&older, &newer]).await,
        [MailOutboxStatus::Processing, MailOutboxStatus::Pending]
    );
    before_send.disarm();
    paused.release();
    let stats = pass.join().await.expect("pass task");
    assert_eq!((stats.claimed, stats.sent), (1, 1), "{stats:?}");
    let stats = pass_recording(&store, &clock, &sender, &sent_keys, instant()).await;
    assert_eq!((stats.claimed, stats.sent), (1, 1), "{stats:?}");
    assert_eq!(
        *sent_keys.lock().expect("sent keys"),
        [key("reset:1"), key("reset:2")]
    );
    assert_eq!(
        statuses(&db, &[&older, &newer]).await,
        [MailOutboxStatus::Sent, MailOutboxStatus::Sent]
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A row listed before it was superseded is not claimed: the pass is paused between its listing
/// and its claim (`mail_outbox_claim.read`) while a newer mail supersedes the row; the claim's
/// fence (status and version) matches nothing, and nothing is sent.
pub(super) async fn a_row_listed_before_it_was_superseded_is_not_claimed(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(&db, &clock).await, instance()).expect("store");
    let older = enqueue(
        &store,
        &db,
        reset("listed@example.com", "reset:1", MailSupersede::Unsent),
    )
    .await
    .expect("older")
    .created();
    let sender = memory_sender();
    let sent_keys = SentKeys::default();
    let scenario = Scenario::new();
    let read = scenario.arm("mail_outbox_claim.read").expect("arm");
    let pass = {
        let (store, clock, sender, sent_keys) = (
            store.clone(),
            clock.clone(),
            sender.clone(),
            sent_keys.clone(),
        );
        scenario.spawn("dispatch", async move {
            pass_recording(&store, &clock, &sender, &sent_keys, instant()).await
        })
    };
    let paused = read.reached().await.expect("listed, before its claim");
    enqueue(
        &store,
        &db,
        reset("listed@example.com", "reset:2", MailSupersede::Unsent),
    )
    .await
    .expect("newer")
    .created();
    read.disarm();
    paused.release();
    let stats = pass.join().await.expect("pass task");
    assert_eq!(
        (stats.claimed, stats.sent, stats.retried, stats.claims_lost),
        (0, 0, 0, 0),
        "{stats:?}"
    );
    assert!(captured(&sender).is_empty(), "nothing sent");
    assert_eq!(
        fresh_entry(&db, older.id).await.status,
        MailOutboxStatus::Superseded
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A retry of a create (the same idempotency key and request) finds its row and supersedes
/// nothing: not the newer mail when the older request is retried, and not anything when the
/// newest is.
pub(super) async fn a_retry_with_the_same_key_supersedes_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(&db, &clock).await, instance()).expect("store");
    let first = reset("again@example.com", "reset:1", MailSupersede::Unsent);
    let second = reset("again@example.com", "reset:2", MailSupersede::Unsent);
    let older = enqueue(&store, &db, first.clone())
        .await
        .expect("older")
        .created();
    let newer = enqueue(&store, &db, second.clone())
        .await
        .expect("newer")
        .created();
    let newer_version = state_version(&db, newer.id).await;

    for retry in [second, first] {
        match enqueue(&store, &db, retry).await.expect("retry") {
            MailOutboxCreateOutcome::AlreadyPresent(_) => {}
            MailOutboxCreateOutcome::Created(entry) => panic!("queued row {} again", entry.id),
        }
        assert_eq!(
            statuses(&db, &[&older, &newer]).await,
            [MailOutboxStatus::Superseded, MailOutboxStatus::Pending]
        );
    }
    assert_eq!(state_version(&db, newer.id).await, newer_version);
    assert_eq!(store.count_active().await.expect("count"), 1);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The supersede key is the normalized address, so a mail that supersedes must have one that
/// normalizes: anything else is refused before anything is written, and the problem does not
/// carry the address. A mail that supersedes nothing keeps its address as given.
pub(super) async fn a_superseding_mail_needs_an_address_that_normalizes(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(&db, &clock).await, instance()).expect("store");
    let refused = enqueue(
        &store,
        &db,
        reset("not-an-address", "reset:1", MailSupersede::Unsent),
    )
    .await;
    assert!(
        matches!(
            refused,
            Err(MailOutboxStoreError::InvalidEntry {
                field: MailOutboxField::RecipientAddress,
                problem: MailOutboxFieldProblem::NotAnEmailAddress,
            })
        ),
        "{refused:?}"
    );
    assert_eq!(count_rows(&db, TABLE).await, 0);
    enqueue(
        &store,
        &db,
        reset("not-an-address", "reset:1", MailSupersede::Never),
    )
    .await
    .expect("a mail that supersedes nothing")
    .created();
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Every delivery of a row carries the key it was created with (#158): the product's `on_sent`
/// sees it after a retry, as on a first attempt, so it can link the mail's audit entry to the
/// request's.
pub(super) async fn the_dispatch_context_carries_the_idempotency_key(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(&db, &clock).await, instance()).expect("store");
    let row = enqueue(
        &store,
        &db,
        reset(
            "audit@example.com",
            "password-reset:41",
            MailSupersede::Unsent,
        ),
    )
    .await
    .expect("row")
    .created();
    let stats = at_time(&store, &clock, instant())
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            |_delivery| async { Err(TestDispatchError::Delivery) },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!(stats.retried, 1, "{stats:?}");
    let retry_at = fresh_entry(&db, row.id).await.next_attempt_at;

    let sender = memory_sender();
    let sent_keys = SentKeys::default();
    let stats = pass_recording(&store, &clock, &sender, &sent_keys, retry_at).await;
    assert_eq!(stats.sent, 1, "{stats:?}");
    assert_eq!(
        *sent_keys.lock().expect("sent keys"),
        [key("password-reset:41")]
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
