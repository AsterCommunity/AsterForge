//! Idempotent creates: repeated, conflicting, cancelled and concurrent requests.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
#![cfg_attr(
    feature = "database-container-tests",
    expect(
        clippy::wildcard_enum_match_arm,
        reason = "test code: a panic fails the test"
    )
)]

use super::*;

/// A retry with the same key and content returns the stored row and writes nothing, on the
/// store's connection and in a product transaction, at whatever time the store's clock reads
/// then: the stored row keeps the first attempt's timestamp.
pub(super) async fn the_same_request_twice_is_one_row(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let first = AuditLogCreate {
        idempotency_key: key("user.login:request-42"),
        ..request("user.login")
    };
    let created = create(store.at(at(10, 5)), &db, first.clone())
        .await
        .expect("create")
        .created();
    assert_eq!(created.idempotency_key, key("user.login:request-42"));
    for retried_at in [
        at(10, 5),
        at(10, 5) + Duration::microseconds(1),
        at(10, 5) - Duration::microseconds(1),
        at(600, 0),
    ] {
        let retry = first.clone();
        assert_eq!(
            create(store.at(retried_at), &db, retry.clone())
                .await
                .expect("retry"),
            AuditLogCreateOutcome::AlreadyPresent(created.clone()),
            "a retry at {retried_at} is the same entry"
        );
        let txn = transaction::begin_write(&db).await.expect("begin");
        assert_eq!(
            store
                .create_in(&txn, retry)
                .await
                .expect("retry in a transaction"),
            AuditLogCreateOutcome::AlreadyPresent(created.clone())
        );
        transaction::commit(txn).await.expect("commit");
    }
    assert_eq!(stored_entries(&store).await, std::slice::from_ref(&created));
    assert_eq!(created.created_at, at(10, 5), "the first timestamp stays");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The same request with any one content field changed, under a taken key, is refused as a
/// conflict naming no value, alone or in an atomic batch, and nothing is written. A replay stores
/// each of them under a derived key of its own.
pub(super) async fn a_different_request_under_a_taken_key_conflicts(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let first = AuditLogCreate {
        idempotency_key: key("team.invite:7"),
        ..request("team.invite")
    };
    let created = create(&store, &db, first.clone())
        .await
        .expect("create")
        .created();
    let changes: [fn(&mut AuditLogCreate); 12] = [
        |r| r.user_id = 43,
        |r| "team.invite.resent".clone_into(&mut r.action),
        |r| "team".clone_into(&mut r.entity_type),
        |r| r.entity_id = None,
        |r| r.entity_id = Some(8),
        |r| r.entity_name = None,
        |r| r.entity_name = Some(String::new()),
        |r| r.details = Some(r#"{"ok":false}"#.to_owned()),
        |r| r.details = None,
        |r| r.ip_address = Some("127.0.0.2".to_owned()),
        |r| r.user_agent = None,
        |r| r.user_agent = Some("Test".to_owned()),
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let mut different = first.clone();
        change(&mut different);
        let error = create(&store, &db, different.clone())
            .await
            .map(AuditLogCreateOutcome::into_entry)
            .expect_err("a conflict");
        assert!(
            matches!(error, AuditLogStoreError::IdempotencyConflict),
            "change {index}: {error:?}"
        );
        assert_eq!(
            error.to_string(),
            "the audit log idempotency key is already used by a different request"
        );
        let outcome = store
            .create_many(accepted([(different.clone(), at(1, 0))]).await)
            .await
            .expect("a replay");
        assert_eq!((outcome.entries, outcome.key_conflicts), (1, 1));
        let stored = count_rows(&db, TABLE).await;
        let txn = transaction::begin_write(&db).await.expect("begin");
        let error = store
            .create_many_in(&txn, vec![request("other"), different])
            .await
            .expect_err("a conflict in an atomic batch");
        // A key repeated inside the batch is refused before any write; a conflict with the
        // stored row may leave the batch's other row in the transaction, which rolls back.
        assert!(count_rows(&txn, TABLE).await <= stored + 1);
        transaction::rollback(txn).await.expect("rollback");
        assert!(
            matches!(error, AuditLogStoreError::IdempotencyConflict),
            "change {index} in an atomic batch: {error:?}"
        );
    }
    let stored = stored_entries(&store).await;
    assert_eq!(stored[0], created, "the stored row is unchanged");
    assert_eq!(stored.len(), 13, "one row per change, from its replay");
    let keys: std::collections::HashSet<_> = stored[1..]
        .iter()
        .map(|entry| entry.idempotency_key.as_str())
        .collect();
    assert_eq!(keys.len(), 12, "each content has its own derived key");
    assert!(keys.iter().all(|key| key.starts_with("conflict:")));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Keys compare byte for byte on every backend: `Key`, `key` and `KEY` are three rows, even
/// under `MySQL`, whose default collation would fold them together.
pub(super) async fn keys_differing_in_case_are_distinct(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    for value in ["Key", "key", "KEY"] {
        create(
            &store,
            &db,
            AuditLogCreate {
                idempotency_key: key(value),
                ..request("case")
            },
        )
        .await
        .expect("create")
        .created();
    }
    let outcome = store
        .create_many(
            accepted(["Batch", "batch"].map(|value| {
                (
                    AuditLogCreate {
                        idempotency_key: key(value),
                        ..request("case")
                    },
                    at(0, 0),
                )
            }))
            .await,
        )
        .await
        .expect("batch");
    assert_eq!(batch_entries(outcome), 2);
    assert_eq!(count_rows(&db, TABLE).await, 5);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An atomic create cancelled right after its insert (the pause point
/// `audit_log_create.after_insert`), before the product's transaction commits: the transaction
/// rolls back with it, so nothing is stored and a retry records exactly one entry. A retry after
/// a commit whose response was lost finds the row instead (`the_same_request_twice_is_one_row`).
pub(super) async fn a_cancelled_create_stores_nothing_and_a_retry_one_row(backend: Backend) {
    use aster_forge_db::testing::interleave::{InterleaveError, Scenario};

    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let entry = AuditLogCreate {
        idempotency_key: key("file.delete:request-9"),
        ..request("file.delete")
    };
    let scenario = Scenario::new();
    let after_insert = scenario.arm("audit_log_create.after_insert").expect("arm");
    let (writer, writer_db, lost) = (store.clone(), db.clone(), entry.clone());
    let cancelled = scenario.spawn(
        "create",
        async move { create(&writer, &writer_db, lost).await },
    );
    let paused = after_insert
        .reached()
        .await
        .expect("paused after the insert");
    cancelled.abort();
    drop(paused);
    assert!(matches!(
        cancelled.join().await,
        Err(InterleaveError::TaskCancelled { .. })
    ));
    after_insert.disarm();
    assert_eq!(count_rows(&db, TABLE).await, 0, "rolled back");

    let recorded = create(&store, &db, entry.clone())
        .await
        .expect("the retry")
        .created();
    assert_eq!(
        create(&store, &db, entry).await.expect("again"),
        AuditLogCreateOutcome::AlreadyPresent(recorded.clone())
    );
    assert_eq!(
        stored_entries(&store).await,
        std::slice::from_ref(&recorded)
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A retry inside a repeatable-read transaction whose snapshot predates the row (a plain count
/// in it still sees nothing after the other connection committed). The dialects differ, and both
/// are handled explicitly (`SQLite` has one writer: the other connection could not commit while
/// this transaction reads):
///
/// - `MySQL` (repeatable read by default, asserted): the insert finds the key taken, and the read
///   after the conflict is a locking read, which sees the latest committed row: `AlreadyPresent`
///   for one entry, the stored batch for a batch.
/// - `PostgreSQL` (repeatable read set explicitly): `INSERT ... ON CONFLICT DO NOTHING` against a
///   row the snapshot cannot see is a retryable serialization failure, for one entry and for a
///   batch, and aborts the transaction. The product rolls back and reruns its transaction, and
///   the retry in a fresh snapshot finds the rows.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_retry_in_an_older_snapshot(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let other = second_connection(&database).await;
    let other_store = AuditLogStore::connect(
        &SchemaPreflight::new(
            &other,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .require::<AuditLogStore>()
        .run()
        .await
        .expect("preflight"),
        aster_forge_db::DbHandles::single(other.clone()),
    )
    .expect("other store");
    let entry = AuditLogCreate {
        idempotency_key: key("snapshot:1"),
        ..request("snapshot")
    };
    let entries = vec![
        AuditLogCreate {
            idempotency_key: key("snapshot:2"),
            ..request("snapshot")
        },
        AuditLogCreate {
            idempotency_key: key("snapshot:3"),
            ..request("snapshot")
        },
    ];
    // One transaction for the single retry, one for the batch: the first read starts each
    // transaction's snapshot, before the rows exist.
    let txn = repeatable_read(&db).await;
    assert_eq!(count_rows(&txn, TABLE).await, 0);
    let batch_txn = repeatable_read(&db).await;
    assert_eq!(count_rows(&batch_txn, TABLE).await, 0);
    let created = create(&other_store, &other, entry.clone())
        .await
        .expect("create elsewhere")
        .created();
    other_store
        .create_many(accepted(entries.iter().cloned().map(|entry| (entry, at(0, 0)))).await)
        .await
        .expect("batch elsewhere");
    for snapshot in [&txn, &batch_txn] {
        assert_eq!(
            count_rows(snapshot, TABLE).await,
            0,
            "the snapshot predates the rows"
        );
    }
    match db.get_database_backend() {
        DatabaseBackend::MySql => {
            let outcome = store.create_in(&txn, entry).await.expect("the retry");
            // Committed first: its locks would hold the batch's lock waits otherwise. The
            // batch's snapshot is still the old one.
            transaction::commit(txn).await.expect("commit");
            let stored = store
                .create_many_in(&batch_txn, entries)
                .await
                .expect("the batch retry");
            transaction::commit(batch_txn).await.expect("commit");
            assert_eq!(outcome, AuditLogCreateOutcome::AlreadyPresent(created));
            assert_eq!(batch_entries(stored), 2);
        }
        DatabaseBackend::Postgres => {
            serialization_failure(
                store
                    .create_in(&txn, entry.clone())
                    .await
                    .map(AuditLogCreateOutcome::into_entry)
                    .expect_err("the retry in the old snapshot"),
            );
            serialization_failure(
                store
                    .create_many_in(&batch_txn, entries.clone())
                    .await
                    .expect_err("the batch in the old snapshot"),
            );
            // Each failed statement aborted its transaction: the product rolls back.
            transaction::rollback(txn).await.expect("rollback");
            transaction::rollback(batch_txn).await.expect("rollback");
            // The product reruns its transaction: a fresh snapshot finds the rows.
            let txn = repeatable_read(&db).await;
            let outcome = store.create_in(&txn, entry).await.expect("the rerun");
            let stored = store
                .create_many_in(&txn, entries)
                .await
                .expect("the batch rerun");
            transaction::commit(txn).await.expect("commit");
            assert_eq!(outcome, AuditLogCreateOutcome::AlreadyPresent(created));
            assert_eq!(batch_entries(stored), 2);
        }
        other => panic!("no snapshot scenario for {other:?}"),
    }
    assert_eq!(count_rows(&db, TABLE).await, 3);
    other.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A retryable serialization failure, what `PostgreSQL` reports for a retry in an old snapshot.
#[cfg(feature = "database-container-tests")]
fn serialization_failure(error: AuditLogStoreError) {
    let AuditLogStoreError::Database(error) = error else {
        panic!("expected a database error, got {error:?}");
    };
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::SerializationFailure)
    );
    assert!(error.is_retryable());
}

/// A transaction at repeatable read: set explicitly on `PostgreSQL` (whose default is read
/// committed), asserted as `MySQL`'s default.
#[cfg(feature = "database-container-tests")]
async fn repeatable_read(db: &DatabaseConnection) -> sea_orm::DatabaseTransaction {
    let txn = transaction::begin_write(db).await.expect("begin");
    match db.get_database_backend() {
        DatabaseBackend::Postgres => {
            txn.execute_sql("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                .await
                .expect("repeatable read");
        }
        DatabaseBackend::MySql => {
            let level: String = txn
                .query_one_raw(Statement::from_string(
                    DatabaseBackend::MySql,
                    "SELECT @@transaction_isolation",
                ))
                .await
                .expect("isolation level")
                .expect("row")
                .try_get_by_index(0)
                .expect("text");
            assert_eq!(level, "REPEATABLE-READ");
        }
        other => panic!("no snapshot scenario for {other:?}"),
    }
    txn
}

/// Concurrent creates of one request, each on its own connection: exactly one stores the row,
/// every other one returns it.
pub(super) async fn concurrent_creates_of_one_request_store_one_row(backend: Backend) {
    const WRITERS: usize = 8;
    let (database, db) = backend.open().await;
    migrate_audit(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");
    let entry = AuditLogCreate {
        idempotency_key: key("role.grant:request-3"),
        ..request("role.grant")
    };
    let mut connections = Vec::new();
    for _ in 0..WRITERS {
        let connection = second_connection(&database).await;
        let store = AuditLogStore::connect(
            &SchemaPreflight::new(
                &connection,
                aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                    aster_forge_utils::time::SystemClock,
                )),
            )
            .require::<AuditLogStore>()
            .run()
            .await
            .expect("preflight"),
            aster_forge_db::DbHandles::single(connection.clone()),
        )
        .expect("store");
        connections.push((connection, store));
    }
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(WRITERS));
    let mut writers = Vec::new();
    for (connection, store) in &connections {
        let (store, connection, entry, start) = (
            store.clone(),
            connection.clone(),
            entry.clone(),
            start.clone(),
        );
        writers.push(tokio::spawn(async move {
            start.wait().await;
            create(&store, &connection, entry).await
        }));
    }
    let mut created = Vec::new();
    let mut present = Vec::new();
    for writer in writers {
        match writer.await.expect("writer task").expect("create") {
            AuditLogCreateOutcome::Created(entry) => created.push(entry),
            AuditLogCreateOutcome::AlreadyPresent(entry) => present.push(entry),
        }
    }
    assert_eq!(created.len(), 1, "exactly one writer stored the row");
    assert_eq!(present.len(), WRITERS - 1);
    assert!(present.iter().all(|entry| *entry == created[0]));
    assert_eq!(count_rows(&db, TABLE).await, 1);
    for (connection, _) in connections {
        connection.close().await.expect("close");
    }
    db.close().await.expect("close");
    database.cleanup().await;
}
