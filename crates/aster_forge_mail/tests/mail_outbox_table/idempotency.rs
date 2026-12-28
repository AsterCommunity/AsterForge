//! Idempotent creates: repeated, rebuilt, conflicting, retried and concurrent requests.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// A retry with the same key and request returns the stored row and writes nothing, whatever
/// happened to the row since: still pending, claimed, or sent with its payload cleared.
pub(super) async fn the_same_request_twice_is_one_row(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let first = MailOutboxCreate {
        idempotency_key: "password_reset:42".to_owned(),
        ..request("retry@example.com")
    };
    let created = enqueue(at_time(&store, &clock, at(10, 5)), &db, first.clone())
        .await
        .expect("create")
        .created();
    assert_eq!(created.idempotency_key, key("password_reset:42"));
    let retry = first.clone();
    assert_eq!(
        enqueue(at_time(&store, &clock, at(15, 0)), &db, retry.clone())
            .await
            .expect("retry"),
        MailOutboxCreateOutcome::AlreadyPresent(created.clone())
    );
    assert_eq!(count_rows(&db, TABLE).await, 1);

    // Deliver it: the row is sent and its payload cleared; the retry still matches.
    let stats = at_time(&store, &clock, at(20, 0))
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            send,
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!(stats.sent, 1);
    let MailOutboxCreateOutcome::AlreadyPresent(sent) = enqueue(&store, &db, retry)
        .await
        .expect("retry after the send")
    else {
        panic!("a retry after the send queued the mail again");
    };
    assert_eq!(sent.id, created.id);
    assert_eq!(sent.status, MailOutboxStatus::Sent);
    assert_eq!(sent.payload_json, StoredMailPayload::cleared());
    assert_eq!(sent, fresh_entry(&db, created.id).await);
    assert_eq!(count_rows(&db, TABLE).await, 1);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A different content under a taken key is refused, field by field, and the stored row is
/// unchanged.
pub(super) async fn a_different_request_under_a_taken_key_conflicts(backend: Backend) {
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
    let first = MailOutboxCreate {
        idempotency_key: "verify:7".to_owned(),
        ..request("first@example.com")
    };
    let created = enqueue(&store, &db, first.clone())
        .await
        .expect("create")
        .created();
    for different in [
        MailOutboxCreate {
            template_code: MailTemplateCode::new("password_reset"),
            ..first.clone()
        },
        MailOutboxCreate {
            to_address: "other@example.com".to_owned(),
            ..first.clone()
        },
        MailOutboxCreate {
            to_name: None,
            ..first.clone()
        },
        MailOutboxCreate {
            payload_json: StoredMailPayload::from(r#"{"code":"654321"}"#.to_owned()),
            ..first.clone()
        },
    ] {
        let error = enqueue(&store, &db, different)
            .await
            .expect_err("a conflict");
        assert!(
            matches!(error, MailOutboxStoreError::IdempotencyConflict),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "the mail outbox idempotency key is already used by a different request"
        );
    }
    assert_eq!(count_rows(&db, TABLE).await, 1);
    assert_eq!(fresh_entry(&db, created.id).await, created);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A retry at another time (earlier or later, by a microsecond or by minutes, on the store's
/// clock) is the same mail: `AlreadyPresent` with the stored row, which keeps the first create's
/// times. Only the content is compared, never a time.
pub(super) async fn a_request_rebuilt_at_another_time_is_already_present(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(at(10, 0));
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let first = MailOutboxCreate {
        idempotency_key: "verify:rebuilt".to_owned(),
        ..request("rebuilt@example.com")
    };
    let created = enqueue(&store, &db, first.clone())
        .await
        .expect("create")
        .created();
    for retried_at in [
        at(10, 0) + Duration::microseconds(1),
        at(10, 0) - Duration::microseconds(1),
        at(40, 0),
        at(5, 0),
    ] {
        assert_eq!(
            enqueue(at_time(&store, &clock, retried_at), &db, first.clone())
                .await
                .expect("rebuilt retry"),
            MailOutboxCreateOutcome::AlreadyPresent(created.clone()),
            "a retry at {retried_at} is the same mail"
        );
    }
    assert_eq!(count_rows(&db, TABLE).await, 1);
    let stored = fresh_entry(&db, created.id).await;
    assert_eq!(stored, created);
    assert_eq!(
        (stored.created_at, stored.next_attempt_at),
        (at(10, 0), at(10, 0))
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Keys compare byte for byte on every backend: `Key` and `key` are two rows, even under
/// `MySQL`, whose default collation would fold them together.
pub(super) async fn keys_differing_in_case_are_distinct(backend: Backend) {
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
    for value in ["Key", "key", "KEY"] {
        enqueue(
            &store,
            &db,
            MailOutboxCreate {
                idempotency_key: value.to_owned(),
                ..request("case@example.com")
            },
        )
        .await
        .expect("create")
        .created();
    }
    assert_eq!(count_rows(&db, TABLE).await, 3);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A lost response (#211): the create is cancelled at a pause point after it inserted and
/// stamped its row, so the caller never learns the outcome, and the product's transaction
/// commits all the same (as when only the response to its COMMIT is lost). Retrying the same
/// request returns the row the lost attempt stored, with the times it was stamped with, and
/// there is exactly one.
pub(super) async fn a_retry_after_a_lost_response_finds_the_row(backend: Backend) {
    use aster_forge_db::testing::interleave::{InterleaveError, Scenario};

    let (database, db) = backend.open().await;
    let clock = ManualClock::new(at(40, 0));
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let mail = MailOutboxCreate {
        idempotency_key: "login_code:session-9".to_owned(),
        ..request("lost@example.com")
    };
    let scenario = Scenario::new();
    let stamped = scenario.arm("mail_outbox_create.stamped").expect("arm");
    let txn = std::sync::Arc::new(transaction::begin_write(&db).await.expect("begin"));
    let (writer, writer_txn, lost) = (store.clone(), txn.clone(), mail.clone());
    let create = scenario.spawn("create", async move {
        writer
            .create_in(writer_txn.as_ref(), lost, &mut wake())
            .await
    });
    let paused = stamped.reached().await.expect("paused after the stamp");
    create.abort();
    drop(paused);
    assert!(matches!(
        create.join().await,
        Err(InterleaveError::TaskCancelled { .. })
    ));
    stamped.disarm();
    let txn =
        std::sync::Arc::into_inner(txn).expect("the cancelled create released the transaction");
    transaction::commit(txn).await.expect("commit");

    let MailOutboxCreateOutcome::AlreadyPresent(entry) =
        enqueue(at_time(&store, &clock, at(90, 0)), &db, mail)
            .await
            .expect("the retry")
    else {
        panic!("the retry queued the mail a second time");
    };
    assert_eq!(count_rows(&db, TABLE).await, 1, "exactly one row");
    assert_eq!(entry, fresh_entry(&db, entry.id).await);
    assert_eq!(entry.to_address, "lost@example.com");
    assert_eq!(
        (entry.created_at, entry.next_attempt_at),
        (at(40, 0), at(40, 0)),
        "the lost attempt's stamp"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// What the `create_in` docs warn against: a create cancelled between its insert and its stamp,
/// whose transaction the caller commits anyway, leaves the row with its placeholder times (the
/// Unix epoch), due at once. A retry finds that row. The rule is to roll back after a cancelled
/// or failed `create_in`.
pub(super) async fn a_create_cancelled_before_its_stamp_commits_an_epoch_row(backend: Backend) {
    use aster_forge_db::testing::interleave::{InterleaveError, Scenario};

    let (database, db) = backend.open().await;
    let clock = ManualClock::new(at(40, 0));
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let mail = MailOutboxCreate {
        idempotency_key: "login_code:session-10".to_owned(),
        ..request("unstamped@example.com")
    };
    let scenario = Scenario::new();
    let after_insert = scenario
        .arm("mail_outbox_create.after_insert")
        .expect("arm");
    let txn = std::sync::Arc::new(transaction::begin_write(&db).await.expect("begin"));
    let (writer, writer_txn, cancelled) = (store.clone(), txn.clone(), mail.clone());
    let create = scenario.spawn("create", async move {
        writer
            .create_in(writer_txn.as_ref(), cancelled, &mut wake())
            .await
    });
    let paused = after_insert
        .reached()
        .await
        .expect("paused after the insert");
    create.abort();
    drop(paused);
    assert!(matches!(
        create.join().await,
        Err(InterleaveError::TaskCancelled { .. })
    ));
    after_insert.disarm();
    let txn =
        std::sync::Arc::into_inner(txn).expect("the cancelled create released the transaction");
    transaction::commit(txn)
        .await
        .expect("commit, against the rule");

    let MailOutboxCreateOutcome::AlreadyPresent(entry) =
        enqueue(&store, &db, mail).await.expect("the retry")
    else {
        panic!("the retry queued the mail a second time");
    };
    assert_eq!(
        (entry.created_at, entry.updated_at, entry.next_attempt_at),
        (
            DateTime::UNIX_EPOCH,
            DateTime::UNIX_EPOCH,
            DateTime::UNIX_EPOCH
        ),
        "the placeholder times stay"
    );
    assert_eq!(count_rows(&db, TABLE).await, 1);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A retry inside a transaction that read before the row was committed elsewhere: the insert finds
/// its key taken, and the read after the conflict sees the committed row. (`SQLite` has one
/// writer: the other connection could not commit while this transaction reads.)
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_retry_in_an_older_snapshot_finds_the_row(backend: Backend) {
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
    let mail = MailOutboxCreate {
        idempotency_key: "snapshot:1".to_owned(),
        ..request("snapshot@example.com")
    };
    let other = second_connection(&database).await;
    let txn = transaction::begin_write(&db).await.expect("begin");
    // A read before the row exists.
    assert_eq!(count_rows(&txn, TABLE).await, 0);
    let created = enqueue(&store, &other, mail.clone())
        .await
        .expect("create elsewhere")
        .created();
    let outcome = store
        .create_in(&txn, mail, &mut wake())
        .await
        .expect("the retry");
    transaction::commit(txn).await.expect("commit");
    assert_eq!(outcome, MailOutboxCreateOutcome::AlreadyPresent(created));
    other.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Concurrent creates of one request, each in a transaction on its own connection: exactly one
/// queues the row, every other one returns it. On `PostgreSQL` and `MySQL` the inserts race on
/// the unique key: a loser waits for the winner's transaction, then reads its row. On `SQLite`
/// the transactions begin `IMMEDIATE`, so the writers queue at BEGIN and each later one finds the
/// committed row: the ordering is structural there, the outcome the same.
pub(super) async fn concurrent_creates_of_one_request_queue_one_row(backend: Backend) {
    const WRITERS: usize = 8;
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
    let mail = MailOutboxCreate {
        idempotency_key: "invite:team-3:user-8".to_owned(),
        ..request("race@example.com")
    };
    let mut connections = Vec::new();
    for _ in 0..WRITERS {
        connections.push(second_connection(&database).await);
    }
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(WRITERS));
    let mut writers = Vec::new();
    for connection in &connections {
        let (store, connection, mail, start) = (
            store.clone(),
            connection.clone(),
            mail.clone(),
            start.clone(),
        );
        writers.push(tokio::spawn(async move {
            start.wait().await;
            enqueue(&store, &connection, mail).await
        }));
    }
    let mut created = Vec::new();
    let mut present = Vec::new();
    for writer in writers {
        match writer.await.expect("writer task").expect("create") {
            MailOutboxCreateOutcome::Created(entry) => created.push(entry),
            MailOutboxCreateOutcome::AlreadyPresent(entry) => present.push(entry),
        }
    }
    assert_eq!(created.len(), 1, "exactly one writer queued the row");
    assert_eq!(present.len(), WRITERS - 1);
    assert!(present.iter().all(|entry| *entry == created[0]));
    assert_eq!(count_rows(&db, TABLE).await, 1);
    for connection in connections {
        connection.close().await.expect("close");
    }
    db.close().await.expect("close");
    database.cleanup().await;
}
