//! Round trips, counts and deletes, cursor pages, invalid requests and product transactions.

use super::*;

/// Every field at its limit, microsecond timestamps and extreme ids read back unchanged.
pub(super) async fn facade_round_trip(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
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
        created_at: at(120, 500_001),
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
        created_at: at(0, 1),
    };
    let mut written = Vec::new();
    for requested in [full.clone(), sparse.clone()] {
        let entry = create(&store, &database.db, requested.clone())
            .await
            .expect("create")
            .created();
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
                created_at: entry.created_at,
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
    database.cleanup().await;
}

/// Counts are over `[start, end)`; action filters with no actions count nothing; distinct users
/// leave out the system actor `0`; deletion is strictly before the cutoff.
pub(super) async fn counts_and_deletes_at_their_bounds(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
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
        rows.push(AuditLogCreate {
            user_id,
            ..request(action, created_at)
        });
    }
    store.create_many(rows).await.expect("fixtures");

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

    assert_eq!(store.delete_before(start).await.expect("delete"), 1);
    assert_eq!(store.delete_before(start).await.expect("again"), 0);
    assert_eq!(
        store
            .count_created_between(start - Duration::days(1), end + Duration::days(1))
            .await
            .expect("remaining"),
        5,
        "the row exactly at the cutoff stays"
    );
    database.cleanup().await;
}

/// Pages are newest first by `(created_at, id)`: rows sharing a timestamp page by id, the
/// cursor continues exactly after the last row, filters combine, and the limit is clamped to
/// `1..=200`.
pub(super) async fn cursor_pages_filter_and_clamp(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let same = at(50, 0);
    let mut fixtures = Vec::new();
    for index in 0..5 {
        fixtures.push(AuditLogCreate {
            user_id: 1,
            ..request("login", same)
        });
        fixtures.push(AuditLogCreate {
            user_id: 2,
            entity_type: "profile".to_owned(),
            entity_id: Some(index),
            ..request("update", at(index, 0))
        });
    }
    store.create_many(fixtures).await.expect("fixtures");

    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let page = store
            .find_with_filters_cursor(AuditLogQuery {
                cursor,
                ..by_action("login", 2)
            })
            .await
            .expect("page");
        assert_eq!(page.total, 5, "the total ignores the cursor");
        assert!(page.items.len() <= 2);
        seen.extend(page.items.iter().map(|item| item.id));
        cursor = page.items.last().map(|item| (item.created_at, item.id));
        if !page.has_more {
            break;
        }
    }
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
    assert!(zero.has_more);
    let many: Vec<AuditLogCreate> = (0..201).map(|_| request("bulk", at(100, 0))).collect();
    store.create_many(many).await.expect("bulk");
    let capped = store
        .find_with_filters_cursor(query(500))
        .await
        .expect("cap");
    assert_eq!(capped.items.len(), 200, "the limit is capped at 200");
    assert_eq!(capped.total, 211);
    assert!(capped.has_more);
    database.cleanup().await;
}

/// Invalid requests insert nothing, even inside a batch; an empty batch is accepted.
pub(super) async fn invalid_requests_write_nothing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let error = create(
        &store,
        &database.db,
        AuditLogCreate {
            action: String::new(),
            ..request("x", product_time())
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
    let error = store
        .create_many(vec![
            request("valid", product_time()),
            AuditLogCreate {
                action: long("a", 65),
                ..request("x", product_time())
            },
        ])
        .await
        .expect_err("one invalid request");
    assert_eq!(error.unconfirmed.len(), 2, "refused before any write");
    let error = error.error;
    assert!(
        matches!(
            error,
            AuditLogStoreError::InvalidEntry {
                field: AuditLogField::Action,
                problem: AuditLogFieldProblem::TooLong { max_bytes: 64 }
            }
        ),
        "{error:?}"
    );
    assert_eq!(count_rows(&database.db, TABLE).await, 0);
    database.cleanup().await;
}

/// The `_in` variants commit and roll back with the product's transaction, taken as the
/// transaction itself or lent through a `TransactionRef` (as `aster_forge_auth`'s witness lends
/// it).
pub(super) async fn writes_follow_the_product_transaction(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = AuditLogStore::connect(&migrate_audit(&database.db).await.expect("migrate"))
        .expect("store");
    let txn = transaction::begin(&database.db).await.expect("begin");
    store
        .create_in(&txn, request("rolled_back", product_time()))
        .await
        .expect("write")
        .created();
    store
        .create_many_in(
            &transaction::TransactionRef::new(&txn),
            vec![request("rolled_back", product_time())],
        )
        .await
        .expect("write many");
    transaction::rollback(txn).await.expect("rollback");
    assert_eq!(count_rows(&database.db, TABLE).await, 0);

    let txn = transaction::begin(&database.db).await.expect("begin");
    let entry = store
        .create_in(&txn, request("committed", product_time()))
        .await
        .expect("write")
        .created();
    store
        .create_many_in(
            &transaction::TransactionRef::new(&txn),
            vec![
                request("committed", product_time()),
                request("committed", product_time()),
            ],
        )
        .await
        .expect("write many");
    transaction::commit(txn).await.expect("commit");
    assert_eq!(count_rows(&database.db, TABLE).await, 3);
    assert_eq!(entry.action, "committed");
    database.cleanup().await;
}
