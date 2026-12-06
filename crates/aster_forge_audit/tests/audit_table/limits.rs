//! Field limits on every backend, fresh reads, snapshots and driver errors.

use super::*;

/// `details` is limited to 65,535 bytes (`MySQL`'s `TEXT`) on every backend: exactly the limit
/// is stored and read back whole, one byte more is `InvalidEntry` before any write. `MySQL` runs
/// in strict mode, so an oversized value could not be truncated silently either.
pub(super) async fn details_are_limited_on_every_backend(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    if database.backend() == DatabaseBackend::MySql {
        let mode: String = database
            .db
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
    let at_limit = create(
        &store,
        &database.db,
        AuditLogCreate {
            details: Some("d".repeat(65_535)),
            ..request("details.limit", product_time())
        },
    )
    .await
    .expect("exactly 65,535 bytes")
    .created();
    let read = store
        .find_with_filters_cursor(AuditLogQuery {
            action: Some("details.limit"),
            ..query(1)
        })
        .await
        .expect("read");
    assert_eq!(read.items, std::slice::from_ref(&at_limit));
    assert_eq!(at_limit.details.map(|details| details.len()), Some(65_535));

    let error = create(
        &store,
        &database.db,
        AuditLogCreate {
            details: Some("d".repeat(65_536)),
            ..request("details.over", product_time())
        },
    )
    .await
    .map(AuditLogCreateOutcome::into_entry)
    .expect_err("one byte over is refused, never stored");
    assert!(
        matches!(
            error,
            AuditLogStoreError::InvalidEntry {
                field: AuditLogField::Details,
                problem: AuditLogFieldProblem::TooLong { max_bytes: 65_535 }
            }
        ),
        "{error:?}"
    );
    assert_eq!(count_rows(&database.db, TABLE).await, 1, "nothing written");
    database.cleanup().await;
}

/// A string field and how to set it.
type StringField = (AuditLogField, fn(&mut AuditLogCreate, String));

/// A NUL at the start, middle or end of any stored string is `InvalidEntry { field, ContainsNul }`
/// on every backend (`PostgreSQL` cannot store it, so all three refuse it the same way), alone or
/// inside a batch, and nothing is written.
pub(super) async fn a_nul_in_any_string_is_refused_on_every_backend(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let fields: [StringField; 6] = [
        (AuditLogField::Action, |r, v| r.action = v),
        (AuditLogField::EntityType, |r, v| r.entity_type = v),
        (AuditLogField::EntityName, |r, v| r.entity_name = Some(v)),
        (AuditLogField::Details, |r, v| r.details = Some(v)),
        (AuditLogField::IpAddress, |r, v| r.ip_address = Some(v)),
        (AuditLogField::UserAgent, |r, v| r.user_agent = Some(v)),
    ];
    for (field, set) in fields {
        for value in ["\0ab", "a\0b", "ab\0"] {
            let mut record = request("nul", product_time());
            set(&mut record, value.to_owned());
            let error = create(&store, &database.db, record.clone())
                .await
                .map(AuditLogCreateOutcome::into_entry)
                .expect_err("a NUL is refused");
            assert!(
                matches!(
                    error,
                    AuditLogStoreError::InvalidEntry { field: f, problem: AuditLogFieldProblem::ContainsNul }
                        if f == field
                ),
                "{field:?} {value:?}: {error:?}"
            );
            let error = store
                .create_many(vec![request("valid", product_time()), record])
                .await
                .expect_err("one NUL refuses the batch")
                .error;
            assert!(
                matches!(
                    error,
                    AuditLogStoreError::InvalidEntry { field: f, problem: AuditLogFieldProblem::ContainsNul }
                        if f == field
                ),
                "{field:?} {value:?}: {error:?}"
            );
        }
    }
    assert_eq!(count_rows(&database.db, TABLE).await, 0, "nothing written");
    database.cleanup().await;
}

/// `created_at` at both ends of the range every backend stores round-trips exactly; one
/// microsecond outside either end is `InvalidEntry { CreatedAt, OutOfRange }` and nothing is written.
pub(super) async fn created_at_is_limited_on_every_backend(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let min = utc("1000-01-01T00:00:00Z");
    let max = utc("9999-12-31T23:59:59.999999Z");
    for created_at in [min, max] {
        let entry = create(&store, &database.db, request("range.edge", created_at))
            .await
            .expect("an edge of the range is stored")
            .created();
        assert_eq!(entry.created_at, created_at);
    }
    let read = store
        .find_with_filters_cursor(AuditLogQuery {
            action: Some("range.edge"),
            ..query(10)
        })
        .await
        .expect("read");
    let stored: Vec<_> = read.items.iter().map(|item| item.created_at).collect();
    assert_eq!(stored, [max, min], "read back exactly, newest first");

    let one = Duration::microseconds(1);
    for created_at in [min - one, max + one] {
        let error = create(&store, &database.db, request("range.out", created_at))
            .await
            .map(AuditLogCreateOutcome::into_entry)
            .expect_err("outside the range");
        assert!(
            matches!(
                error,
                AuditLogStoreError::InvalidEntry {
                    field: AuditLogField::CreatedAt,
                    problem: AuditLogFieldProblem::OutOfRange
                }
            ),
            "{created_at}: {error:?}"
        );
    }
    assert_eq!(
        count_rows(&database.db, TABLE).await,
        2,
        "nothing outside was written"
    );
    database.cleanup().await;
}

/// Every entry `create` and `create_in` return equals a fresh read of its row, field by field, on
/// every backend: `created_at` is truncated to microseconds the same way everywhere, including
/// before 1970 and 2000 (where `PostgreSQL`'s wire format counts from) and at both ends of the
/// range. `create_many` stores the same truncated values.
pub(super) async fn returned_entries_equal_a_fresh_read(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let sub_micro = Duration::nanoseconds(999);
    let cases = [
        (at(0, 1) + sub_micro, at(0, 1)),
        (
            utc("1999-12-31T23:59:59.999999999Z"),
            utc("1999-12-31T23:59:59.999999Z"),
        ),
        (
            utc("1969-12-31T23:59:59.000000001Z"),
            utc("1969-12-31T23:59:59Z"),
        ),
        (
            utc("1000-01-01T00:00:00.000000999Z"),
            utc("1000-01-01T00:00:00Z"),
        ),
        (
            utc("9999-12-31T23:59:59.999999999Z"),
            utc("9999-12-31T23:59:59.999999Z"),
        ),
    ];
    let mut returned = Vec::new();
    for (created_at, stored) in cases {
        let entry = create(&store, &database.db, request("returned", created_at))
            .await
            .expect("create")
            .created();
        assert_eq!(
            entry.created_at, stored,
            "{created_at} truncates to {stored}"
        );
        returned.push(entry);
    }
    let txn = transaction::begin(&database.db).await.expect("begin");
    let in_txn = store
        .create_in(&txn, request("returned", at(5, 7) + sub_micro))
        .await
        .expect("create in the transaction")
        .created();
    transaction::commit(txn).await.expect("commit");
    assert_eq!(in_txn.created_at, at(5, 7));
    returned.push(in_txn);

    // A fresh read, on a connection the creates never used.
    let reader = database.second_connection().await;
    let fresh_store = AuditLogStore::connect(
        &SchemaPreflight::new(&reader)
            .require::<AuditLogStore>()
            .run()
            .await
            .expect("preflight"),
    )
    .expect("reader store");
    let mut fresh = fresh_store
        .find_with_filters_cursor(AuditLogQuery {
            action: Some("returned"),
            ..query(10)
        })
        .await
        .expect("read")
        .items;
    fresh.sort_by_key(|entry| entry.id);
    assert_eq!(fresh, returned, "the returned entries are the stored rows");

    store
        .create_many(vec![
            request("many", at(9, 3) + sub_micro),
            request("many", utc("1969-12-31T23:59:59.000000001Z")),
        ])
        .await
        .expect("create many");
    let many: Vec<DateTime<Utc>> = fresh_store
        .find_with_filters_cursor(AuditLogQuery {
            action: Some("many"),
            ..query(10)
        })
        .await
        .expect("read many")
        .items
        .iter()
        .map(|entry| entry.created_at)
        .collect();
    assert_eq!(many, [at(9, 3), utc("1969-12-31T23:59:59Z")]);
    reader.close().await.expect("close");
    database.cleanup().await;
}

/// The total and the page come from one snapshot. The cursor query is paused between its count
/// and its page read (`audit_log_cursor.after_count`) while another connection commits a newer
/// matching row; the row is then in neither, and `has_more` agrees with the total. Without the
/// snapshot the page would show the row the total did not count, and claim another page.
pub(super) async fn the_total_and_the_page_share_one_snapshot(backend: Backend) {
    use aster_forge_db::interleave::Scenario;

    let database = TestDatabase::new(backend).await;
    if backend_is_sqlite(&database.db) {
        // A WAL reader keeps its snapshot while another connection commits.
        database
            .db
            .execute_sql("PRAGMA journal_mode=WAL")
            .await
            .expect("wal");
    }
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let seeded: Vec<AuditLogCreate> = (0..3).map(|i| request("snap", at(i, 0))).collect();
    store.create_many(seeded).await.expect("seed");

    let scenario = Scenario::new();
    let after_count = scenario.arm("audit_log_cursor.after_count").expect("arm");
    let reader = store.clone();
    let page = scenario.spawn("page", async move {
        reader
            .find_with_filters_cursor(AuditLogQuery {
                action: Some("snap"),
                ..query(3)
            })
            .await
    });
    let paused = after_count.reached().await.expect("paused after the count");

    let writer = database.second_connection().await;
    let second = AuditLogStore::connect(
        &SchemaPreflight::new(&writer)
            .require::<AuditLogStore>()
            .run()
            .await
            .expect("preflight"),
    )
    .expect("second store");
    let concurrent = create(&second, &writer, request("snap", at(100, 0)))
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
        slice.has_more,
        slice.total > <u64 as TryFrom<usize>>::try_from(ids.len()).expect("small"),
        "has_more agrees with the total"
    );
    assert!(!slice.has_more);
    // Afterwards both see the row.
    let after = store
        .find_with_filters_cursor(AuditLogQuery {
            action: Some("snap"),
            ..query(3)
        })
        .await
        .expect("after");
    assert_eq!(after.total, 4);
    assert_eq!(after.items[0].id, concurrent.id);
    assert!(after.has_more);
    writer.close().await.expect("close");
    database.cleanup().await;
}

fn backend_is_sqlite(db: &DatabaseConnection) -> bool {
    db.get_database_backend() == DatabaseBackend::Sqlite
}

/// A failed insert keeps the driver's classification: on `PostgreSQL` a row written with an
/// explicit id leaves the identity sequence behind, so the next create collides on the key.
pub(super) async fn driver_errors_keep_their_classification(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let store = AuditLogStore::connect(&migrate_audit(db).await.expect("migrate")).expect("store");
    db.execute_sql(&format!(
        "INSERT INTO {TABLE} (id, idempotency_key, request_digest, user_id, action, entity_type, \
         created_at) VALUES (1, 'explicit:1', {digest}, 0, 'explicit', 'test', \
         '2026-01-01 00:00:00')",
        digest = placeholder_digest(db.get_database_backend()),
    ))
    .await
    .expect("explicit id");
    let result = create(&store, &database.db, request("next", product_time())).await;
    if backend_is_postgres(db) {
        let error = result.expect_err("the sequence still hands out 1");
        let AuditLogStoreError::Database(error) = error else {
            panic!("expected a database error, got {error:?}");
        };
        assert_eq!(
            error.database_error_kind(),
            Some(DatabaseErrorKind::UniqueConstraint)
        );
    } else {
        assert_eq!(result.expect("next id").created().id, 2);
    }
    database.cleanup().await;
}
