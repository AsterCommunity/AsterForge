//! Batches: retries, conflicts, bind-parameter limits and failed chunks.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// A replay retried after its response was lost creates nothing new, even with the records
/// accepted again later; an atomic batch of the same requests finds them too; a replay
/// overlapping stored entries creates only the missing ones; a key repeated inside a replay with
/// the same content is one entry, stored with the first record's time.
pub(super) async fn a_retried_batch_creates_nothing_new(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let requests: Vec<AuditLogCreate> = (0..3)
        .map(|index| AuditLogCreate {
            idempotency_key: key(&format!("export:{index}")),
            entity_id: Some(index),
            ..request("export")
        })
        .collect();
    let records = accepted(
        requests
            .iter()
            .cloned()
            .zip((0..).map(|index| at(index, 0))),
    )
    .await;
    let outcome = store.create_many(records).await.expect("batch");
    assert_eq!(batch_entries(outcome), 3);
    let stored = stored_entries(&store).await;
    assert_eq!(stored.len(), 3);
    assert_eq!(
        stored
            .iter()
            .map(|entry| entry.created_at)
            .collect::<Vec<_>>(),
        [at(0, 0), at(1, 0), at(2, 0)],
        "each row has its record's time"
    );

    let rebuilt = accepted(
        requests
            .iter()
            .cloned()
            .map(|request| (request, at(900, 0))),
    )
    .await;
    let outcome = store.create_many(rebuilt.clone()).await.expect("the retry");
    assert_eq!(batch_entries(outcome), 3);
    assert_eq!(
        stored_entries(&store).await,
        stored,
        "the retry created nothing and changed nothing"
    );

    let txn = transaction::begin_write(&db).await.expect("begin");
    let outcome = store
        .at(at(950, 0))
        .create_many_in(&txn, requests.clone())
        .await
        .expect("the retry in a transaction");
    assert_eq!(batch_entries(outcome), 3);
    transaction::commit(txn).await.expect("commit");
    assert_eq!(stored_entries(&store).await, stored);

    let new = AuditLogCreate {
        idempotency_key: key("export:3"),
        ..request("export")
    };
    let overlapping = accepted([
        (requests[0].clone(), at(900, 0)),
        (new.clone(), at(3, 0)),
        (new.clone(), at(4, 0)),
        (requests[2].clone(), at(900, 0)),
    ])
    .await;
    let outcome = store
        .create_many(overlapping)
        .await
        .expect("an overlapping batch");
    assert_eq!(batch_entries(outcome), 3);
    let after = stored_entries(&store).await;
    assert_eq!(after.len(), 4, "only the missing entry was created");
    assert_eq!(&after[..3], stored.as_slice());
    assert_eq!(after[3].idempotency_key, new.idempotency_key);
    assert_eq!(after[3].created_at, at(3, 0), "the first record of the key");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The statements of a one-chunk batch (its transaction's `BEGIN` and `COMMIT` are not in the
/// log): the insert alone when it wrote every entry, otherwise the locking read of every key's
/// digest after it. `MySQL` does not tell how many rows the insert wrote, so it always reads. On
/// `PostgreSQL` the last statement is the `SELECT 1` of `aster_forge_db::transaction::commit`.
pub(super) async fn a_batch_runs_the_fewest_statements(backend: Backend) {
    use aster_forge_db::DbQueryKind::{Insert, Select};
    use aster_forge_db::testing::statement_log::LoggedStatement::Succeeded;

    let (database, db) = backend.open().await;
    let clock = aster_forge_db::clock::Clock::new(std::sync::Arc::new(
        aster_forge_utils::time::SystemClock,
    ));
    migrate_audit(&db, clock.clone()).await.expect("migrate");
    let log = std::sync::Arc::new(aster_forge_db::testing::statement_log::StatementLog::default());
    let handles = recorded_connection(&database, log.clone()).await;
    let ready = SchemaPreflight::new(handles.writer(), clock)
        .require::<AuditLogStore>()
        .run()
        .await
        .expect("preflight");
    let store = AuditLogStore::connect(&ready, aster_forge_db::DbHandles::single(db.clone()))
        .expect("store");
    let new = |name: &str| AuditLogCreate {
        idempotency_key: key(name),
        ..request("export")
    };
    let (insert, read) = (Succeeded(Insert), Succeeded(Select));
    let (all_new, verified) = match db.get_database_backend() {
        DatabaseBackend::MySql => (vec![insert, read], vec![insert, read]),
        DatabaseBackend::Postgres => (vec![insert, read], vec![insert, read, read]),
        _ => (vec![insert], vec![insert, read]),
    };
    for (case, requests, expected) in [
        ("one new entry", vec![new("a")], &all_new),
        ("new entries", vec![new("b"), new("c")], &all_new),
        ("a key repeated", vec![new("d"), new("d")], &all_new),
        ("one stored entry", vec![new("a"), new("e")], &verified),
        ("only stored entries", vec![new("a"), new("b")], &verified),
    ] {
        let records = accepted(requests.into_iter().map(|request| (request, at(0, 0)))).await;
        log.clear();
        store.create_many(records).await.expect(case);
        assert_eq!(&log.take(), expected, "{case}");
    }
    assert_eq!(stored_entries(&store).await.len(), 5);
    handles.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A key that belongs to a different entry, stored or in the same batch. A replay stores its entry
/// once under a derived key, however often it runs (a retry after a lost commit answer). In a
/// product transaction (here a lent `TransactionRef`) it is an `IdempotencyConflict`: one with a stored row may leave rows of the batch behind, so the
/// product rolls back; a key repeated inside the batch is refused before any write, so the
/// product's own entry may still commit.
pub(super) async fn a_conflicting_batch_is_refused_or_separated(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let stored = AuditLogCreate {
        idempotency_key: key("payment.refund:1"),
        ..request("payment.refund")
    };
    let first = create(store.at(at(0, 0)), &db, stored.clone())
        .await
        .expect("create")
        .created();
    let taken = AuditLogCreate {
        details: Some(r#"{"amount":2}"#.to_owned()),
        ..stored
    };
    let repeated_differently = AuditLogCreate {
        idempotency_key: key("payment.refund:2"),
        ..request("payment.refund")
    };
    let batches = [
        vec![request("new"), taken.clone(), request("new")],
        vec![
            request("new"),
            repeated_differently.clone(),
            AuditLogCreate {
                user_id: 1,
                ..repeated_differently
            },
        ],
    ];
    let mut expected = vec![first];
    for (index, requests) in batches.iter().cloned().enumerate() {
        // In a product transaction, lent as a `TransactionRef` (no savepoint possible).
        let txn = transaction::begin_write(&db).await.expect("begin");
        let product = store
            .at(at(5, 0))
            .create_in(&txn, request("product.write"))
            .await
            .expect("the product's own entry")
            .created();
        let error = store
            .create_many_in(&transaction::TransactionRef::new(&txn), requests)
            .await
            .expect_err("a conflict in the product transaction");
        assert!(
            matches!(error, AuditLogStoreError::IdempotencyConflict),
            "batch {index}: {error:?}"
        );
        if index == 0 {
            // A conflict with a stored row may leave the batch's rows in the transaction: the
            // product rolls back.
            transaction::rollback(txn)
                .await
                .expect("the product rolls back");
        } else {
            // A key repeated inside the batch is refused before any write: the transaction
            // holds only the product's entry and may commit.
            assert_eq!(count_rows(&txn, TABLE).await, 2, "batch {index}");
            transaction::commit(txn).await.expect("the product commits");
            expected.push(product);
        }
        assert_eq!(
            stored_entries(&store).await,
            expected,
            "batch {index}: nothing of the batch committed"
        );
    }
    for (index, requests) in batches.into_iter().enumerate() {
        let before = stored_entries(&store).await.len();
        let reused = &requests[if index == 0 { 1 } else { 2 }];
        let records = accepted(requests.iter().cloned().map(|request| (request, at(2, 0)))).await;
        for attempt in 0..3 {
            let outcome = store.create_many(records.clone()).await.expect("a replay");
            assert_eq!(
                (outcome.entries, outcome.key_conflicts),
                (3, 1),
                "batch {index}, attempt {attempt}"
            );
            let stored = stored_entries(&store).await;
            assert_eq!(stored.len(), before + 3, "batch {index}, attempt {attempt}");
            let separated: Vec<_> = stored[before..]
                .iter()
                .filter(|entry| entry.idempotency_key.as_str().starts_with("conflict:"))
                .collect();
            assert_eq!(separated.len(), 1);
            assert_eq!(
                (separated[0].user_id, &separated[0].details),
                (reused.user_id, &reused.details)
            );
        }
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// More requests than one statement can bind on any backend (6,000 rows of 13 columns, past
/// `PostgreSQL`'s and `MySQL`'s 65,535 values and twice past `SQLite`'s 32,766): small requests
/// like a writer's recovery queue.
fn above_every_bind_limit(prefix: &str) -> Vec<AuditLogCreate> {
    (0..6_000)
        .map(|index| AuditLogCreate {
            idempotency_key: key(&format!("{prefix}:{index}")),
            entity_id: Some(index),
            entity_name: None,
            details: None,
            user_agent: None,
            ..request("replay")
        })
        .collect()
}

/// [`above_every_bind_limit`] as a writer accepted it, one record a second.
async fn replay_above_every_bind_limit(prefix: &str) -> Vec<AuditRecord> {
    accepted(
        above_every_bind_limit(prefix)
            .into_iter()
            .zip((0..).map(|index| at(index, 0))),
    )
    .await
}

/// A batch above every backend's bind-parameter limit is stored whole, on the store's
/// connection (in chunks) and in a product transaction, and a replay of it
/// creates nothing new.
pub(super) async fn a_batch_above_the_bind_parameter_limit_is_stored(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let requests = replay_above_every_bind_limit("replay").await;
    let outcome = store
        .create_many(requests.clone())
        .await
        .expect("a large batch");
    assert_eq!(batch_entries(outcome), 6_000);
    assert_eq!(count_rows(&db, TABLE).await, 6_000);
    let outcome = store.create_many(requests).await.expect("the replay");
    assert_eq!(batch_entries(outcome), 6_000);
    assert_eq!(count_rows(&db, TABLE).await, 6_000, "nothing new");

    let txn = transaction::begin_write(&db).await.expect("begin");
    let outcome = store
        .create_many_in(&txn, above_every_bind_limit("in-transaction"))
        .await
        .expect("a large batch in a transaction");
    assert_eq!(batch_entries(outcome), 6_000);
    transaction::commit(txn).await.expect("commit");
    assert_eq!(count_rows(&db, TABLE).await, 12_000);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A chunk that fails stops the batch but keeps every chunk committed before it: the error
/// names exactly the requests left unconfirmed, a suffix of the batch here, and writing them
/// again once the cause is gone completes it.
pub(super) async fn a_failed_chunk_keeps_the_chunks_before_it(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let requests = replay_above_every_bind_limit("progress").await;
    let last = requests.last().expect("a record").request().entity_id;
    create(
        &store,
        &db,
        AuditLogCreate {
            entity_id: last,
            ..request("taken")
        },
    )
    .await
    .expect("the entity id the last request needs")
    .created();
    db.execute_sql(&format!(
        "CREATE UNIQUE INDEX audit_entity_unique ON {TABLE} (entity_id)"
    ))
    .await
    .expect("index");
    let failure = store
        .create_many(requests.clone())
        .await
        .expect_err("the last chunk is refused");
    assert!(
        matches!(failure.error, AuditLogStoreError::Database(_)),
        "{failure:?}"
    );
    let unconfirmed = failure.unconfirmed;
    let confirmed = requests.len() - unconfirmed.len();
    assert!(confirmed > 0, "the chunks before the failure committed");
    assert_eq!(
        unconfirmed.as_slice(),
        &requests[confirmed..],
        "the unconfirmed records are the failed chunk and everything after it"
    );
    assert_eq!(
        count_rows(&db, TABLE).await,
        <i64 as TryFrom<usize>>::try_from(confirmed + 1).expect("small"),
        "the confirmed chunks and the row in the way, nothing of the failed chunk"
    );
    let on = if db.get_database_backend() == DatabaseBackend::MySql {
        format!(" ON {TABLE}")
    } else {
        String::new()
    };
    db.execute_sql(&format!("DROP INDEX audit_entity_unique{on}"))
        .await
        .expect("drop the index");
    store.create_many(unconfirmed).await.expect("the rest");
    assert_eq!(count_rows(&db, TABLE).await, 6_001);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Concurrent batches of one set of requests, each on its own connection: each entry is stored
/// exactly once, and every call succeeds, at the latest when it retries. `MySQL` and `PostgreSQL`
/// may resolve the overlapping batches' conflicting inserts with a deadlock; that error is
/// retryable and a retry of the batch is safe, which is what the writers here do.
pub(super) async fn concurrent_batches_store_each_entry_once(backend: Backend) {
    const WRITERS: usize = 4;
    let (database, db) = backend.open().await;
    migrate_audit(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");
    let requests = accepted((0..5).map(|index| {
        (
            AuditLogCreate {
                idempotency_key: key(&format!("import:{index}")),
                ..request("import")
            },
            at(index, 0),
        )
    }))
    .await;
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
    for (_, store) in &connections {
        let (store, requests, start) = (store.clone(), requests.clone(), start.clone());
        writers.push(tokio::spawn(async move {
            start.wait().await;
            let mut attempts = 0;
            loop {
                attempts += 1;
                match store.create_many(requests.clone()).await {
                    Err(AuditLogBatchError {
                        error: AuditLogStoreError::Database(error),
                        ..
                    }) if error.is_retryable() && attempts < 20 => {
                        assert_eq!(
                            error.database_error_kind(),
                            Some(DatabaseErrorKind::Deadlock),
                            "{error:?}"
                        );
                    }
                    result => break result,
                }
            }
        }));
    }
    for writer in writers {
        let outcome = writer.await.expect("writer task").expect("batch");
        assert_eq!(batch_entries(outcome), 5);
    }
    assert_eq!(count_rows(&db, TABLE).await, 5);
    for (connection, _) in connections {
        connection.close().await.expect("close");
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A stored batch is one DEBUG event: its distinct entries, and how many an earlier attempt had
/// stored, where the backend tells (`MySQL` counts a skipped duplicate as written, so it does
/// not); never a key or a record value.
pub(super) async fn a_stored_batch_logs_entries_and_already_present(backend: Backend) {
    use aster_forge_logging::Level;
    use aster_forge_logging::test_support::CapturedLogs;

    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let logged = |index: i64| {
        (
            AuditLogCreate {
                idempotency_key: key(&format!("logged:{index}")),
                ..request("logged-action")
            },
            at(index, 0),
        )
    };
    let requests = accepted((0..3).map(logged)).await;
    store.create_many(requests).await.expect("batch");
    let retried = accepted((0..4).map(logged)).await;
    let logs = CapturedLogs::new();
    logs.capture_future(store.create_many(retried))
        .await
        .expect("the retry");
    let events = logs.events();
    let stored: Vec<_> = events
        .iter()
        .filter(|event| event.message == "audit log batch stored")
        .collect();
    assert_eq!(stored.len(), 1, "{}", logs.text());
    assert_eq!(stored[0].level, Level::Debug);
    assert_eq!(stored[0].field("entries"), Some("4"));
    let expected = (db.get_database_backend() != DatabaseBackend::MySql).then_some("3");
    assert_eq!(stored[0].field("already_present"), expected, "{backend:?}");
    let text = logs.text();
    assert!(!text.contains("logged:"), "{text}");
    assert!(!text.contains("logged-action"), "{text}");
    db.close().await.expect("close");
    database.cleanup().await;
}
