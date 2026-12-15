//! Round trips, counts, retention, cursor pages, invalid requests and product transactions.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use std::num::NonZeroU32;

use super::*;

/// Every field at its limit and extreme ids read back unchanged, each row dated with the store
/// clock's reading at its create (microseconds).
pub(super) async fn facade_round_trip(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let full = AuditLogCreate {
        idempotency_key: key(&long("full:", 191)),
        user_id: i64::MAX,
        action: long("action.", 64),
        entity_type: long("entity", 64),
        entity_id: Some(i64::MIN),
        entity_name: Some(long("Entity ", 255)),
        details: Some(format!("{{\"d\":\"{}\"}}", long("d", 10_000))),
        ip_address: Some(long("2001:db8::", 128)),
        user_agent: Some(long("Agent/", 512)),
    };
    let sparse = AuditLogCreate {
        idempotency_key: key("s"),
        user_id: 0,
        action: "a".to_owned(),
        entity_type: "t".to_owned(),
        entity_id: None,
        entity_name: None,
        details: None,
        ip_address: None,
        user_agent: None,
    };
    let mut written = Vec::new();
    for (requested, created_at) in [(full.clone(), at(120, 500_001)), (sparse.clone(), at(0, 1))] {
        let entry = create(store.at(created_at), &db, requested.clone())
            .await
            .expect("create")
            .created();
        assert_eq!(entry.created_at, created_at, "the store's reading");
        assert_eq!(
            AuditLogCreate {
                idempotency_key: entry.idempotency_key.clone(),
                user_id: entry.user_id,
                action: entry.action.clone(),
                entity_type: entry.entity_type.clone(),
                entity_id: entry.entity_id,
                entity_name: entry.entity_name.clone(),
                details: entry.details.clone(),
                ip_address: entry.ip_address.clone(),
                user_agent: entry.user_agent.clone(),
            },
            requested
        );
        written.push(entry);
    }
    let read: Vec<AuditLogEntry> = store
        .find_with_filters_cursor(query(10))
        .await
        .expect("read")
        .items;
    assert_eq!(read, written, "newest first, field by field");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Counts are over `[start, end)`; action filters with no actions count nothing; distinct users
/// leave out the system actor `0`.
pub(super) async fn counts_at_their_bounds(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let start = at(10, 0);
    let end = at(20, 0);
    let one_micro = Duration::microseconds(1);
    let mut rows = Vec::new();
    for (user_id, action, created_at) in [
        (1, "login", start - one_micro),
        (1, "login", start),
        (2, "login", start + Duration::seconds(1)),
        (0, "login", start + Duration::seconds(2)),
        (3, "update", end - one_micro),
        (4, "login", end),
    ] {
        rows.push((
            AuditLogCreate {
                user_id,
                ..request(action)
            },
            created_at,
        ));
    }
    store
        .create_many(accepted(rows).await)
        .await
        .expect("fixtures");

    assert_eq!(
        store
            .count_created_between(start, end)
            .await
            .expect("count"),
        4
    );
    assert_eq!(
        store
            .count_created_between(start, start)
            .await
            .expect("empty window"),
        0
    );
    assert_eq!(
        store
            .count_created_between_with_actions(start, end, &["login"])
            .await
            .expect("count login"),
        3
    );
    assert_eq!(
        store
            .count_created_between_with_actions(start, end, &["login", "update"])
            .await
            .expect("count both"),
        4
    );
    assert_eq!(
        store
            .count_created_between_with_actions(start, end, &[])
            .await
            .expect("no actions"),
        0
    );
    assert_eq!(
        store
            .count_distinct_users_created_between_with_actions(start, end, &["login", "update"])
            .await
            .expect("distinct"),
        3,
        "users 1, 2 and 3; the system actor 0 does not count"
    );
    assert_eq!(
        store
            .count_distinct_users_created_between_with_actions(start, end, &[])
            .await
            .expect("distinct, no actions"),
        0
    );
    assert_eq!(
        store
            .count_distinct_users_created_between_with_actions(end, end, &["login"])
            .await
            .expect("distinct, empty window"),
        0
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Retention deletes the rows created strictly before the store's reading minus the retention;
/// a retention reaching back before the Unix epoch deletes nothing, and a
/// reading no backend stores deletes nothing and is `Clock`.
pub(super) async fn retention_deletes_strictly_older_rows(backend: Backend) {
    use chrono::TimeZone as _;

    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let start = at(10, 0);
    let rows = vec![
        (request("login"), start - Duration::microseconds(1)),
        (request("login"), start),
    ];
    store
        .create_many(accepted(rows).await)
        .await
        .expect("fixtures");

    // A reading before the Unix epoch, which no store accepts.
    let before_epoch = Utc.with_ymd_and_hms(1969, 12, 31, 23, 59, 59).unwrap();
    assert!(matches!(
        store
            .at(before_epoch)
            .delete_expired(std::time::Duration::ZERO, NonZeroU32::MAX)
            .await,
        Err(AuditLogStoreError::Clock(_))
    ));
    assert_eq!(
        store
            .at(start + Duration::days(1))
            .delete_expired(std::time::Duration::MAX, NonZeroU32::MAX)
            .await
            .expect("delete nothing"),
        0,
        "a retention reaching back before the Unix epoch"
    );
    // Ninety days after `start`, a ninety-day retention reaches back exactly to `start`.
    let retention = std::time::Duration::from_hours(90 * 24);
    let later = store.at(start + Duration::days(90));
    assert_eq!(
        later
            .delete_expired(retention, NonZeroU32::MAX)
            .await
            .expect("delete"),
        1
    );
    assert_eq!(
        later
            .delete_expired(retention, NonZeroU32::MAX)
            .await
            .expect("again"),
        0
    );
    assert_eq!(
        count_rows(&db, TABLE).await,
        1,
        "the row exactly at the cutoff stays"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Pages are newest first by `(created_at, id)`: rows sharing a timestamp page by id, the
/// cursor continues exactly after the last row, filters combine, and the limit is clamped to
/// `1..=PAGE_LIMIT_MAX`.
pub(super) async fn cursor_pages_filter_and_clamp(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let same = at(50, 0);
    let mut fixtures = Vec::new();
    for index in 0..5 {
        fixtures.push((
            AuditLogCreate {
                user_id: 1,
                ..request("login")
            },
            same,
        ));
        fixtures.push((
            AuditLogCreate {
                user_id: 2,
                entity_type: "profile".to_owned(),
                entity_id: Some(index),
                ..request("update")
            },
            at(index, 0),
        ));
    }
    store
        .create_many(accepted(fixtures).await)
        .await
        .expect("fixtures");

    let seen: Vec<i64> = list_all(
        &store,
        by_action("login", 2).filter,
        AuditLogOrder::default(),
        2,
    )
    .await
    .iter()
    .map(|item| item.id)
    .collect();
    assert_eq!(seen.len(), 5, "every row exactly once: {seen:?}");
    assert!(seen.windows(2).all(|pair| pair[0] > pair[1]), "{seen:?}");

    let filtered = store
        .find_with_filters_cursor(AuditLogQuery {
            filter: AuditLogFilter {
                user_id: Some(2),
                action: Some("update"),
                entity_type: Some("profile"),
                entity_id: Some(3),
                after: Some(at(3, 0)),
                before: Some(at(3, 0)),
            },
            ..query(10)
        })
        .await
        .expect("filtered");
    assert_eq!(filtered.total, 1, "after and before are inclusive");
    assert_eq!(filtered.items[0].entity_id, Some(3));

    let zero = store
        .find_with_filters_cursor(query(0))
        .await
        .expect("zero");
    assert_eq!(zero.items.len(), 1, "a zero limit is one");
    assert!(zero.next_cursor.is_some());
    let many = accepted((0..=PAGE_LIMIT_MAX).map(|_| (request("bulk"), at(100, 0)))).await;
    store.create_many(many).await.expect("bulk");
    let capped = store
        .find_with_filters_cursor(query(500))
        .await
        .expect("cap");
    assert_eq!(
        <u64 as TryFrom<usize>>::try_from(capped.items.len()).expect("small"),
        PAGE_LIMIT_MAX,
        "the limit is capped at PAGE_LIMIT_MAX"
    );
    assert_eq!(capped.limit, PAGE_LIMIT_MAX);
    assert_eq!(capped.total, PAGE_LIMIT_MAX + 11);
    assert!(capped.next_cursor.is_some());
    let one_over = store
        .find_with_filters_cursor(query(PAGE_LIMIT_MAX + 1))
        .await
        .expect("one over");
    assert_eq!(
        (
            one_over.limit,
            <u64 as TryFrom<usize>>::try_from(one_over.items.len()).expect("small")
        ),
        (PAGE_LIMIT_MAX, PAGE_LIMIT_MAX),
        "one over the cap is the cap"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Invalid requests insert nothing, even inside a batch; an empty batch is accepted.
pub(super) async fn invalid_requests_write_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let error = create(
        &store,
        &db,
        AuditLogCreate {
            action: String::new(),
            ..request("x")
        },
    )
    .await
    .expect_err("empty action");
    assert!(
        matches!(
            error,
            AuditLogStoreError::InvalidEntry {
                field: AuditLogField::Action,
                problem: AuditLogFieldProblem::Empty
            }
        ),
        "{error:?}"
    );
    store.create_many(Vec::new()).await.expect("empty batch");
    let txn = transaction::begin_write(&db).await.expect("begin");
    store
        .create_many_in(&txn, Vec::new())
        .await
        .expect("empty atomic batch");
    let error = store
        .create_many_in(
            &txn,
            vec![
                request("valid"),
                AuditLogCreate {
                    action: long("a", 65),
                    ..request("x")
                },
            ],
        )
        .await
        .expect_err("one invalid request");
    assert_eq!(
        count_rows(&txn, TABLE).await,
        0,
        "refused before any write, in the transaction"
    );
    transaction::rollback(txn).await.expect("rollback");
    assert!(
        matches!(
            error,
            AuditLogStoreError::InvalidEntry {
                field: AuditLogField::Action,
                problem: AuditLogFieldProblem::TooLong { max_characters: 64 }
            }
        ),
        "{error:?}"
    );
    assert_eq!(count_rows(&db, TABLE).await, 0);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The `_in` variants commit and roll back with the product's transaction, taken as the
/// transaction itself or lent through a `TransactionRef` (as `aster_forge_auth`'s witness lends
/// it).
pub(super) async fn writes_follow_the_product_transaction(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let txn = transaction::begin_write(&db).await.expect("begin");
    store
        .create_in(&txn, request("rolled_back"))
        .await
        .expect("write")
        .created();
    store
        .create_many_in(
            &transaction::TransactionRef::new(&txn),
            vec![request("rolled_back")],
        )
        .await
        .expect("write many");
    transaction::rollback(txn).await.expect("rollback");
    assert_eq!(count_rows(&db, TABLE).await, 0);

    let txn = transaction::begin_write(&db).await.expect("begin");
    let entry = store
        .at(at(7, 0))
        .create_in(&txn, request("committed"))
        .await
        .expect("write")
        .created();
    store
        .create_many_in(
            &transaction::TransactionRef::new(&txn),
            vec![request("committed"), request("committed")],
        )
        .await
        .expect("write many");
    transaction::commit(txn).await.expect("commit");
    assert_eq!(count_rows(&db, TABLE).await, 3);
    assert_eq!(entry.action, "committed");
    assert!(
        stored_entries(&store)
            .await
            .iter()
            .all(|entry| entry.created_at == at(7, 0)),
        "each dated by the store's clock"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The clock is read for a new row only after its insert (D1, #286): a create paused right after
/// the insert, while the clock moves on, is dated with the later reading.
pub(super) async fn a_create_is_stamped_after_its_insert(backend: Backend) {
    use aster_forge_db::testing::interleave::Scenario;

    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    store.clock.set(at(10, 0));
    let scenario = Scenario::new();
    let inserted = scenario.arm("audit_log_create.after_insert").expect("arm");
    let (creator, creator_db) = (store.store.clone(), db.clone());
    let pending = scenario.spawn("create", async move {
        create(&creator, &creator_db, request("late")).await
    });
    let paused = inserted.reached().await.expect("the insert ran");
    store.clock.set(at(25, 7));
    paused.release();
    let entry = pending
        .join()
        .await
        .expect("join")
        .expect("create")
        .created();
    assert_eq!(
        entry.created_at,
        at(25, 7),
        "read after the insert, not when the create started"
    );
    assert_eq!(stored_entries(&store).await, [entry]);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Retention deletes at most `limit` rows per call, oldest first by `created_at` (not by id), in
/// batches of 256 keys: a call over more than one batch deletes them all, a call that deletes
/// fewer than `limit` has left no expired row, and the rows inside the retention stay.
pub(super) async fn retention_deletes_in_bounded_batches(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let start = at(10, 0);
    // One fresh row, then 300 expired rows (more than one batch) one microsecond apart, inserted
    // newest first: ids run opposite to `created_at`, so deleting by id would take the newest.
    let mut rows = vec![(request("login"), start + Duration::days(2))];
    rows.extend(
        (0..300_i64)
            .rev()
            .map(|offset| (request("login"), start + Duration::microseconds(offset))),
    );
    store
        .create_many(accepted(rows).await)
        .await
        .expect("fixtures");
    let retention = std::time::Duration::from_hours(24);
    let later = store.at(start + Duration::days(2));
    let limit = |rows: u32| NonZeroU32::new(rows).expect("non-zero");

    // The limit holds, and the oldest rows go first.
    assert_eq!(
        later
            .delete_expired(retention, limit(10))
            .await
            .expect("ten"),
        10
    );
    let oldest = later
        .count_created_between_with_actions(start, start + Duration::microseconds(10), &["login"])
        .await
        .expect("count the oldest");
    assert_eq!(oldest, 0, "the ten oldest rows went first");
    // Past one batch: 256 then 34, in one call.
    assert_eq!(
        later
            .delete_expired(retention, limit(1000))
            .await
            .expect("the rest"),
        290
    );
    assert_eq!(
        later
            .delete_expired(retention, limit(1000))
            .await
            .expect("none left"),
        0
    );
    assert_eq!(
        count_rows(&db, TABLE).await,
        1,
        "the row inside the retention stays"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A row another transaction holds is skipped, not waited for: the call deletes every other
/// expired row, including those after it in the order and past the first batch (a full batch
/// that skipped a row is not the end), and the held row stays for a later tick.
/// `PostgreSQL` and `MySQL` only: on `SQLite` a held write lock blocks every writer.
#[cfg(feature = "database-container-tests")]
pub(super) async fn retention_skips_a_held_row(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let start = at(10, 0);
    let rows: Vec<_> = (0..300_i64)
        .map(|offset| (request("login"), start + Duration::microseconds(offset)))
        .collect();
    store
        .create_many(accepted(rows).await)
        .await
        .expect("fixtures");
    let oldest: i64 = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT id FROM {TABLE} ORDER BY created_at, id LIMIT 1"),
        ))
        .await
        .expect("read the oldest")
        .expect("a row")
        .try_get_by_index(0)
        .expect("its id");
    let holder = second_connection(&database).await;
    let later = store.at(start + Duration::days(2));
    let retention = std::time::Duration::from_hours(24);
    let deleted = transaction::with_transaction(&holder, async |txn| {
        txn.query_one_raw(Statement::from_string(
            txn.get_database_backend(),
            format!("SELECT id FROM {TABLE} WHERE id = {oldest} FOR UPDATE"),
        ))
        .await?;
        let deleted = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            later.delete_expired(retention, NonZeroU32::MAX),
        )
        .await
        .expect("the cleanup does not wait for the held row")
        .expect("delete");
        Ok::<_, aster_forge_db::DbError>(deleted)
    })
    .await
    .expect("the holder commits");
    assert_eq!(deleted, 299, "every expired row but the held one");
    assert_eq!(count_rows(&db, TABLE).await, 1, "the held row stays");
    holder.close().await.expect("close the holder");
    db.close().await.expect("close");
    database.cleanup().await;
}
