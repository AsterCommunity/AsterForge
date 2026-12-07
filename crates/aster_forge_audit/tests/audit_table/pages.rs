//! The cursor listing in every order and the created-at range scan, on every backend: page
//! boundaries on ties and `NULL`s, the cursor tied to its order, combined filters, the half-open
//! range and the limit bounds.

use aster_forge_audit::{AuditLogQueryError, AuditLogSortKey, AuditLogSortValue};
use aster_forge_db::sort::SortOrder;

use super::csv_export::{SORT_KEYS, expected_order};
use super::*;

/// Rows with many ties on every key and `NULL`s in both nullable keys.
fn ordered_fixtures(rows: u64) -> Vec<AuditLogCreate> {
    let actions = ["pages.alpha", "pages.bravo", "pages.charlie"];
    (0..rows)
        .map(|index| {
            let small =
                |modulus: u64| <i64 as TryFrom<_>>::try_from(index % modulus).expect("small");
            AuditLogCreate {
                user_id: small(3),
                action: actions[<usize as TryFrom<_>>::try_from(index / 5 % 3).expect("small")]
                    .to_owned(),
                entity_type: ["file", "team"]
                    [<usize as TryFrom<_>>::try_from(index % 2).expect("small")]
                .to_owned(),
                entity_name: (index % 5 != 0).then(|| format!("name{}", index % 4)),
                ip_address: (index % 4 != 0).then(|| format!("10.0.0.{}", index % 3)),
                ..request("unused", at(small(9), 0))
            }
        })
        .collect()
}

/// Every sort key in both directions, paged 7 rows at a time through `next_cursor`: the rows come
/// in exactly the order computed here, each once, with page ends on ties and among the trailing
/// `NULL`s. A filter combined with an order selects the filtered rows in that order.
pub(super) async fn cursor_pages_follow_every_order(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let store = AuditLogStore::connect(&migrate_audit(&db).await.expect("migrate")).expect("store");
    store
        .create_many(ordered_fixtures(61))
        .await
        .expect("fixtures");
    let entries = list_all(
        &store,
        AuditLogFilter::default(),
        AuditLogOrder::default(),
        200,
    )
    .await;
    assert_eq!(entries.len(), 61);
    let bravo = AuditLogFilter {
        action: Some("pages.bravo"),
        entity_type: Some("team"),
        ..AuditLogFilter::default()
    };
    let bravo_entries: Vec<AuditLogEntry> = entries
        .iter()
        .filter(|entry| entry.action == "pages.bravo" && entry.entity_type == "team")
        .cloned()
        .collect();
    assert!(bravo_entries.len() > 7, "the filtered rows span pages");

    for key in SORT_KEYS {
        for direction in [SortOrder::Asc, SortOrder::Desc] {
            let order = AuditLogOrder { key, direction };
            let listed: Vec<i64> = list_all(&store, AuditLogFilter::default(), order, 7)
                .await
                .iter()
                .map(|entry| entry.id)
                .collect();
            assert_eq!(listed, expected_order(&entries, order), "{order:?}");
            let filtered: Vec<i64> = list_all(&store, bravo, order, 7)
                .await
                .iter()
                .map(|entry| entry.id)
                .collect();
            assert_eq!(
                filtered,
                expected_order(&bravo_entries, order),
                "{order:?} filtered"
            );
        }
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A cursor a product rebuilt from its wire form continues exactly where the store's did, also
/// from a position among the trailing `NULL`s.
pub(super) async fn a_rebuilt_cursor_continues_the_order(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let store = AuditLogStore::connect(&migrate_audit(&db).await.expect("migrate")).expect("store");
    store
        .create_many(ordered_fixtures(30))
        .await
        .expect("fixtures");
    let order = AuditLogOrder {
        key: AuditLogSortKey::EntityName,
        direction: SortOrder::Asc,
    };
    let all = list_all(&store, AuditLogFilter::default(), order, 200).await;
    // The second of the trailing rows without an entity name.
    let nulls: Vec<&AuditLogEntry> = all
        .iter()
        .filter(|entry| entry.entity_name.is_none())
        .collect();
    assert!(nulls.len() > 2);
    let position = nulls[1];
    let rebuilt = AuditLogCursor {
        direction: SortOrder::Asc,
        value: AuditLogSortValue::EntityName(None),
        id: position.id,
    };
    let page = store
        .find_with_filters_cursor(AuditLogQuery {
            order,
            cursor: Some(&rebuilt),
            ..query(200)
        })
        .await
        .expect("page");
    let expected: Vec<i64> = nulls[2..].iter().map(|entry| entry.id).collect();
    let ids: Vec<i64> = page.items.iter().map(|entry| entry.id).collect();
    assert_eq!(ids, expected, "only the later NULL rows remain");
    assert_eq!(page.total, 30, "the cursor does not change the total");
    assert!(!page.has_more());
    assert_eq!(page.next_cursor, None);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A cursor is valid only in its own order: another key or the other direction is refused,
/// before the database is read, naming both orders.
pub(super) async fn a_cursor_from_another_order_is_refused(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let store = AuditLogStore::connect(&migrate_audit(&db).await.expect("migrate")).expect("store");
    store
        .create_many(ordered_fixtures(5))
        .await
        .expect("fixtures");
    let first = store
        .find_with_filters_cursor(query(2))
        .await
        .expect("first page");
    let cursor = first.next_cursor.expect("another page");
    assert_eq!(cursor.order(), AuditLogOrder::default());

    let other_key = AuditLogOrder {
        key: AuditLogSortKey::Action,
        direction: SortOrder::Desc,
    };
    let other_direction = AuditLogOrder {
        key: AuditLogSortKey::CreatedAt,
        direction: SortOrder::Asc,
    };
    for order in [other_key, other_direction] {
        let error = store
            .find_with_filters_cursor(AuditLogQuery {
                order,
                cursor: Some(&cursor),
                ..query(2)
            })
            .await
            .expect_err("another order");
        assert!(
            matches!(
                error,
                AuditLogQueryError::CursorOrderMismatch { cursor: made, query: asked }
                    if made == AuditLogOrder::default() && asked == order
            ),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "the audit log cursor belongs to a different order than the query"
        );
    }
    let next = store
        .find_with_filters_cursor(AuditLogQuery {
            cursor: Some(&cursor),
            ..query(2)
        })
        .await
        .expect("its own order");
    assert_eq!(next.items.len(), 2);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The range scan reads `[start, end)` oldest first by `(created_at, id)`: a row exactly at
/// `start` is in, one a microsecond before is out, one exactly at `end` is out, one a
/// microsecond before it is in. Pages continue after the last entry, also between rows sharing a
/// timestamp, and an empty page ends the scan.
pub(super) async fn the_range_scan_is_half_open_and_ordered(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let store = AuditLogStore::connect(&migrate_audit(&db).await.expect("migrate")).expect("store");
    let (start, end) = (at(10, 0), at(20, 0));
    let times = [
        at(9, 999_999),
        at(21, 0),
        at(15, 0),
        start,
        end,
        at(19, 999_999),
        start,
        at(15, 0),
        start,
    ];
    let mut created = Vec::new();
    for time in times {
        created.push(
            create(&store, &db, request("scan", time))
                .await
                .expect("fixture")
                .created(),
        );
    }
    let mut expected: Vec<&AuditLogEntry> = created
        .iter()
        .filter(|entry| entry.created_at >= start && entry.created_at < end)
        .collect();
    expected.sort_by_key(|entry| (entry.created_at, entry.id));
    let expected: Vec<i64> = expected.iter().map(|entry| entry.id).collect();
    assert_eq!(expected.len(), 6);

    let mut scanned = Vec::new();
    let mut last: Option<AuditLogEntry> = None;
    let mut pages = 0;
    while pages <= expected.len() {
        let page = store
            .find_created_between(start, end, last.as_ref(), 2)
            .await
            .expect("page");
        assert!(page.len() <= 2);
        pages += 1;
        scanned.extend(page.iter().map(|entry| entry.id));
        match page.into_iter().next_back() {
            Some(entry) => last = Some(entry),
            None => break,
        }
    }
    assert_eq!(scanned, expected, "each row in the range once, in order");
    assert_eq!(pages, 4, "three full pages, then the empty one");

    // After the first of the rows at `start`: the other two remain, then the rest.
    let first = store
        .find_created_between(start, end, None, 1)
        .await
        .expect("first");
    let rest = store
        .find_created_between(start, end, first.first(), 1000)
        .await
        .expect("rest");
    let rest: Vec<i64> = rest.iter().map(|entry| entry.id).collect();
    assert_eq!(rest, expected[1..]);

    for (from, to) in [(start, start), (end, start), (at(30, 0), at(40, 0))] {
        assert!(
            store
                .find_created_between(from, to, None, 10)
                .await
                .expect("empty")
                .is_empty(),
            "[{from}, {to}) holds nothing"
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The range scan's limit is clamped to `1..=1000`.
pub(super) async fn the_range_scan_limit_is_bounded(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let store = AuditLogStore::connect(&migrate_audit(&db).await.expect("migrate")).expect("store");
    let rows: Vec<AuditLogCreate> = (0..1001).map(|_| request("bulk", at(5, 0))).collect();
    store.create_many(rows).await.expect("fixtures");
    let (start, end) = (at(0, 0), at(10, 0));
    let zero = store
        .find_created_between(start, end, None, 0)
        .await
        .expect("zero");
    assert_eq!(zero.len(), 1, "a zero limit is one");
    let capped = store
        .find_created_between(start, end, None, u64::MAX)
        .await
        .expect("capped");
    assert_eq!(capped.len(), 1000, "the limit is capped at 1000");
    let tail = store
        .find_created_between(start, end, capped.last(), u64::MAX)
        .await
        .expect("tail");
    assert_eq!(tail.len(), 1);
    db.close().await.expect("close");
    database.cleanup().await;
}
