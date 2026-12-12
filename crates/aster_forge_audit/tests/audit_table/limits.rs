//! Field limits on every backend, fresh reads, snapshots and driver errors.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// Free text, and the column that marks it, on every backend: values exactly at their limits in
/// four-byte characters are stored whole and unmarked; longer ones, and NULs, are fitted, marked
/// and read back the same. `MySQL` runs in strict mode, so a value too long for its column would
/// fail the insert.
pub(super) async fn free_text_is_fitted_on_every_backend(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    if db.get_database_backend() == DatabaseBackend::MySql {
        let mode: String = db
            .query_one_raw(Statement::from_string(
                DatabaseBackend::MySql,
                "SELECT @@SESSION.sql_mode",
            ))
            .await
            .expect("sql_mode")
            .and_then(|row| row.try_get_by_index::<String>(0).ok())
            .unwrap_or_default();
        assert!(mode.contains("STRICT_TRANS_TABLES"), "{mode}");
    }
    let wide = |count: usize| Some("\u{1D11E}".repeat(count));
    let sized = |extra: usize| AuditLogCreate {
        action: "\u{1D11E}".repeat(64),
        entity_type: "\u{1D11E}".repeat(64),
        entity_name: wide(255 + extra),
        details: Some("d".repeat(65_535 + extra)),
        ip_address: wide(128 + extra),
        user_agent: wide(512 + extra),
        ..request("text")
    };
    let at_limit = create(&store, &db, sized(0)).await.expect("at the limit");
    let at_limit = at_limit.created();
    assert!(at_limit.truncated.is_empty());
    assert_eq!(at_limit.details.as_ref().map(String::len), Some(65_535));
    let over = create(&store, &db, sized(1)).await.expect("fitted");
    let over = over.created();
    assert_eq!(
        over.truncated,
        AuditLogTruncation {
            entity_name: Some(256),
            details: Some(65_536),
            ip_address: Some(129),
            user_agent: Some(513),
        }
    );
    assert_eq!(over.user_agent, at_limit.user_agent);
    // The same for a replay, with NULs.
    let nul = AuditLogCreate {
        entity_name: Some("a\0b".to_owned()),
        details: Some("\0".to_owned()),
        ..request("nul")
    };
    store
        .create_many(accepted([(nul, at(0, 0))]).await)
        .await
        .expect("replay");
    let stored = stored_entries(&store).await;
    assert_eq!(stored.len(), 3);
    assert!(stored.contains(&at_limit) && stored.contains(&over));
    let nul = stored
        .iter()
        .find(|entry| entry.action == "nul")
        .expect("stored");
    assert_eq!(nul.entity_name.as_deref(), Some("a\u{FFFD}b"));
    assert_eq!(nul.details.as_deref(), Some("\u{FFFD}"));
    assert_eq!(
        (nul.truncated.entity_name, nul.truncated.details),
        (Some(3), Some(1))
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A name field and how to set it.
type NameField = (AuditLogField, fn(&mut AuditLogCreate, String));

/// A name the product chose is refused over its limit or with a NUL, alone or inside an atomic
/// batch, and nothing is written.
pub(super) async fn invalid_names_are_refused_on_every_backend(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let names: [NameField; 2] = [
        (AuditLogField::Action, |r, v| r.action = v),
        (AuditLogField::EntityType, |r, v| r.entity_type = v),
    ];
    for (field, set) in names {
        for (value, problem) in [
            (
                "\u{1D11E}".repeat(65),
                AuditLogFieldProblem::TooLong { max_characters: 64 },
            ),
            ("a\0b".to_owned(), AuditLogFieldProblem::ContainsNul),
        ] {
            let mut record = request("name");
            set(&mut record, value);
            let alone = create(&store, &db, record.clone())
                .await
                .map(AuditLogCreateOutcome::into_entry)
                .expect_err("refused");
            let txn = transaction::begin_write(&db).await.expect("begin");
            let batch = store
                .create_many_in(&txn, vec![request("valid"), record])
                .await
                .expect_err("one invalid name refuses the batch");
            assert_eq!(count_rows(&txn, TABLE).await, 0, "refused before any write");
            transaction::rollback(txn).await.expect("rollback");
            for error in [alone, batch] {
                assert!(
                    matches!(
                        error,
                        AuditLogStoreError::InvalidEntry { field: f, problem: p }
                            if f == field && p == problem
                    ),
                    "{field:?} {problem:?}: {error:?}"
                );
            }
        }
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The store's clock read at both ends of what it can store (the Unix epoch, which a store
/// clock never reads before, and `LATEST_STORABLE`) dates a row exactly; one microsecond outside
/// either end fails the create after its insert (`AfterInsert`, the transaction rolls the row
/// back), or an atomic batch before its insert (`Clock`), and nothing is written.
pub(super) async fn created_at_is_limited_on_every_backend(backend: Backend) {
    use aster_forge_db::lock::StampError;
    use aster_forge_utils::time::{LATEST_STORABLE, TimestampProblem};

    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let (min, max) = (DateTime::UNIX_EPOCH, LATEST_STORABLE);
    for created_at in [min, max] {
        let entry = create(store.at(created_at), &db, request("range.edge"))
            .await
            .expect("an edge of the range is stored")
            .created();
        assert_eq!(entry.created_at, created_at);
    }
    let read = store
        .find_with_filters_cursor(by_action("range.edge", 10))
        .await
        .expect("read");
    let stored: Vec<_> = read.items.iter().map(|item| item.created_at).collect();
    assert_eq!(stored, [max, min], "read back exactly, newest first");

    let one = Duration::microseconds(1);
    for (outside, problem) in [
        (min - one, TimestampProblem::BeforeUnixEpoch),
        (max + one, TimestampProblem::AfterYear9999),
    ] {
        let error = create(store.at(outside), &db, request("range.out"))
            .await
            .map(AuditLogCreateOutcome::into_entry)
            .expect_err("outside the range");
        assert!(
            matches!(error, AuditLogStoreError::AfterInsert(StampError::Clock(p)) if p == problem),
            "{outside}: {error:?}"
        );
        let txn = transaction::begin_write(&db).await.expect("begin");
        let error = store
            .create_many_in(&txn, vec![request("range.out")])
            .await
            .expect_err("outside the range");
        assert_eq!(
            count_rows(&txn, TABLE).await,
            2,
            "the chunk wrote nothing, in the transaction"
        );
        transaction::rollback(txn).await.expect("rollback");
        assert!(
            matches!(error, AuditLogStoreError::Clock(p) if p == problem),
            "{outside}: {error:?}"
        );
    }
    assert_eq!(
        count_rows(&db, TABLE).await,
        2,
        "nothing outside was written"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Every entry `create` and `create_in` return equals a fresh read of its row, field by field, on
/// every backend: the store's clock reads `created_at` at microseconds (a reading with
/// sub-microsecond digits is truncated the same way everywhere), including before 2000 (where
/// `PostgreSQL`'s wire format counts from) and at the end of the range. A replay stores its
/// records' times the same way.
pub(super) async fn returned_entries_equal_a_fresh_read(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let sub_micro = Duration::nanoseconds(999);
    let cases = [
        (at(0, 1) + sub_micro, at(0, 1)),
        (
            utc("1999-12-31T23:59:59.999999999Z"),
            utc("1999-12-31T23:59:59.999999Z"),
        ),
        (
            utc("9999-12-31T23:59:59.499999999Z"),
            utc("9999-12-31T23:59:59.499999Z"),
        ),
    ];
    let mut returned = Vec::new();
    for (created_at, stored) in cases {
        let entry = create(store.at(created_at), &db, request("returned"))
            .await
            .expect("create")
            .created();
        assert_eq!(
            entry.created_at, stored,
            "{created_at} truncates to {stored}"
        );
        returned.push(entry);
    }
    let txn = transaction::begin_write(&db).await.expect("begin");
    let in_txn = store
        .at(at(5, 7) + sub_micro)
        .create_in(&txn, request("returned"))
        .await
        .expect("create in the transaction")
        .created();
    transaction::commit(txn).await.expect("commit");
    assert_eq!(in_txn.created_at, at(5, 7));
    returned.push(in_txn);

    // A fresh read, on a connection the creates never used.
    let reader = second_connection(&database).await;
    let fresh_store = AuditLogStore::connect(
        &SchemaPreflight::new(
            &reader,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .require::<AuditLogStore>()
        .run()
        .await
        .expect("preflight"),
        aster_forge_db::DbHandles::single(reader.clone()),
    )
    .expect("reader store");
    let mut fresh = fresh_store
        .find_with_filters_cursor(by_action("returned", 10))
        .await
        .expect("read")
        .items;
    fresh.sort_by_key(|entry| entry.id);
    assert_eq!(fresh, returned, "the returned entries are the stored rows");

    store
        .create_many(
            accepted([
                (request("many"), at(9, 3) + sub_micro),
                (request("many"), utc("1999-12-31T23:59:59.000000001Z")),
            ])
            .await,
        )
        .await
        .expect("create many");
    let many: Vec<DateTime<Utc>> = fresh_store
        .find_with_filters_cursor(by_action("many", 10))
        .await
        .expect("read many")
        .items
        .iter()
        .map(|entry| entry.created_at)
        .collect();
    assert_eq!(many, [at(9, 3), utc("1999-12-31T23:59:59Z")]);
    reader.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The total and the page come from one snapshot. The cursor query is paused between its count
/// and its page read (`audit_log_cursor.after_count`) while another connection commits a newer
/// matching row; the row is then in neither, and `has_more` agrees with the total. Without the
/// snapshot the page would show the row the total did not count, and claim another page.
pub(super) async fn the_total_and_the_page_share_one_snapshot(backend: Backend) {
    use aster_forge_db::testing::interleave::Scenario;

    let (database, db) = backend.open().await;
    if backend_is_sqlite(&db) {
        // A WAL reader keeps its snapshot while another connection commits.
        db.execute_sql("PRAGMA journal_mode=WAL")
            .await
            .expect("wal");
    }
    let store = clocked(&db).await;
    let seeded = accepted((0..3).map(|i| (request("snap"), at(i, 0)))).await;
    store.create_many(seeded).await.expect("seed");

    let scenario = Scenario::new();
    let after_count = scenario.arm("audit_log_cursor.after_count").expect("arm");
    let reader = store.clone();
    let page = scenario.spawn("page", async move {
        reader.find_with_filters_cursor(by_action("snap", 3)).await
    });
    let paused = after_count.reached().await.expect("paused after the count");

    let writer = second_connection(&database).await;
    let second = AuditLogStore::connect(
        &SchemaPreflight::new(
            &writer,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(ManualClock::new(at(100, 0)))),
        )
        .require::<AuditLogStore>()
        .run()
        .await
        .expect("preflight"),
        aster_forge_db::DbHandles::single(writer.clone()),
    )
    .expect("second store");
    let concurrent = create(&second, &writer, request("snap"))
        .await
        .expect("concurrent insert commits")
        .created();
    paused.release();
    let slice = page.join().await.expect("page task").expect("page");

    let ids: Vec<i64> = slice.items.iter().map(|item| item.id).collect();
    assert_eq!(slice.total, 3, "the total predates the insert");
    assert!(
        !ids.contains(&concurrent.id),
        "{ids:?}: the page predates it too"
    );
    assert_eq!(ids.len(), 3);
    assert_eq!(
        slice.next_cursor.is_some(),
        slice.total > <u64 as TryFrom<usize>>::try_from(ids.len()).expect("small"),
        "has_more agrees with the total"
    );
    assert!(slice.next_cursor.is_none());
    // Afterwards both see the row.
    let after = store
        .find_with_filters_cursor(by_action("snap", 3))
        .await
        .expect("after");
    assert_eq!(after.total, 4);
    assert_eq!(after.items[0].id, concurrent.id);
    assert!(after.next_cursor.is_some());
    writer.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

fn backend_is_sqlite(db: &DatabaseConnection) -> bool {
    db.get_database_backend() == DatabaseBackend::Sqlite
}

/// A collision on another unique key is retryable, and the retry stores the row: on `PostgreSQL`
/// a row written with an explicit id leaves the identity sequence behind, so the next create
/// collides on the primary key. The insert skips any taken unique key (`insert_locked`), so the
/// create finds no row under its idempotency key: a retryable serialization failure. The
/// sequence moved on, so the retry gets the next id.
pub(super) async fn driver_errors_keep_their_classification(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    db.execute_sql(&format!(
        "INSERT INTO {TABLE} (id, idempotency_key, request_digest, user_id, action, entity_type, \
         created_at) VALUES (1, 'explicit:1', {digest}, 0, 'explicit', 'test', \
         '2026-01-01 00:00:00')",
        digest = placeholder_digest(db.get_database_backend()),
    ))
    .await
    .expect("explicit id");
    let result = create(&store, &db, request("next")).await;
    if backend_is_postgres(&db) {
        let error = result
            .map(AuditLogCreateOutcome::into_entry)
            .expect_err("the sequence still hands out 1");
        let AuditLogStoreError::Database(error) = error else {
            panic!("expected a database error, got {error:?}");
        };
        assert_eq!(
            error.database_error_kind(),
            Some(DatabaseErrorKind::SerializationFailure)
        );
        assert!(error.is_retryable(), "{error:?}");
        let retried = create(&store, &db, request("next"))
            .await
            .expect("the retry")
            .created();
        assert_eq!(retried.id, 2, "the sequence moved on");
        assert_eq!(count_rows(&db, TABLE).await, 2);
    } else {
        assert_eq!(result.expect("next id").created().id, 2);
    }
    db.close().await.expect("close");
    database.cleanup().await;
}
