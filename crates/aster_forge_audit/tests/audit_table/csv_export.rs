//! The CSV export (#143) on every backend: chunks bounded by `AUDIT_CSV_BATCH_SIZE`, the shared
//! filters, every order across page boundaries, the snapshot bound, product columns and their
//! failures, the byte order mark, and an empty result.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aster_forge_api::SortOrder;
use aster_forge_audit::{
    AUDIT_CSV_BATCH_SIZE, AuditCsvExport, AuditCsvExportError, AuditCsvLayout,
    AuditCsvProductColumns, AuditLogColumn, AuditLogOrder, AuditLogSortKey, NoProductColumns,
};
use aster_forge_utils::csv::{ByteOrderMark, CsvCell, UTF8_BOM};

use super::*;

/// Every Forge column, labelled with its recommended name.
fn forge_layout<C>(byte_order_mark: ByteOrderMark) -> AuditCsvLayout<C> {
    AuditCsvLayout::new(byte_order_mark)
        .forge("id", AuditLogColumn::Id)
        .forge("created_at", AuditLogColumn::CreatedAt)
        .forge("actor_user_id", AuditLogColumn::UserId)
        .forge("action", AuditLogColumn::Action)
        .forge("entity_type", AuditLogColumn::EntityType)
        .forge("entity_id", AuditLogColumn::EntityId)
        .forge("entity_name", AuditLogColumn::EntityName)
        .forge("ip_address", AuditLogColumn::IpAddress)
        .forge("user_agent", AuditLogColumn::UserAgent)
}

fn filter(action: &'static str) -> AuditLogFilter<'static> {
    AuditLogFilter {
        action: Some(action),
        ..AuditLogFilter::default()
    }
}

/// Pulls every chunk; each call after the last returns `None` again.
async fn chunks<P: AuditCsvProductColumns>(export: &mut AuditCsvExport<P>) -> Vec<Vec<u8>> {
    let mut chunks = Vec::new();
    while let Some(chunk) = export.next_chunk().await.expect("chunk") {
        chunks.push(chunk);
    }
    assert!(export.next_chunk().await.expect("after the end").is_none());
    chunks
}

/// The records of `bytes`, header included, as an independent RFC 4180 reader reads them.
fn records(bytes: &[u8]) -> Vec<Vec<String>> {
    csv::ReaderBuilder::new()
        .has_headers(false)
        .from_reader(bytes)
        .records()
        .map(|record| {
            record
                .expect("an RFC 4180 record")
                .iter()
                .map(str::to_owned)
                .collect()
        })
        .collect()
}

/// The ids of a file whose first column is the id, header skipped.
fn ids(bytes: &[u8]) -> Vec<i64> {
    records(bytes)
        .iter()
        .skip(1)
        .map(|record| record[0].parse().expect("id"))
        .collect()
}

/// Records the size of every page the export hands the product, and writes the page's index.
#[derive(Clone, Default)]
struct CountingPages {
    pages: Arc<Mutex<Vec<usize>>>,
}

impl AuditCsvProductColumns for CountingPages {
    type Column = ();
    type Batch = i64;
    type Row = i64;
    type Error = std::convert::Infallible;

    fn load_batch(
        &self,
        entries: &[AuditLogEntry],
    ) -> impl std::future::Future<Output = Result<i64, Self::Error>> + Send {
        let mut pages = self.pages.lock().expect("pages");
        pages.push(entries.len());
        std::future::ready(Ok(
            <i64 as TryFrom<_>>::try_from(pages.len()).expect("small")
        ))
    }

    fn lookup<'a>(&self, page: &'a i64, _entry: &AuditLogEntry) -> Option<&'a i64> {
        Some(page)
    }

    fn cell<'a>(&'a self, (): (), _: &'a AuditLogEntry, page: Option<&'a i64>) -> CsvCell<'a> {
        page.map_or(CsvCell::Empty, |page| CsvCell::Integer(*page))
    }
}

/// Bounded memory: every page the export reads, and so every chunk, holds at most
/// `AUDIT_CSV_BATCH_SIZE` rows, at the boundaries 0, 1, the batch size and one above it, and on
/// a run of more than two pages. Rows come newest first, each exactly once.
pub(super) async fn csv_export_streams_in_bounded_chunks(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let batch = <usize as TryFrom<_>>::try_from(AUDIT_CSV_BATCH_SIZE).expect("batch size");
    for (action, rows) in [
        ("one", 1),
        ("exact", batch),
        ("above", batch + 1),
        ("pages", 2 * batch + 7),
    ] {
        let requests: Vec<(AuditLogCreate, DateTime<Utc>)> = (0..rows)
            .map(|index| {
                (
                    request(action),
                    at(<i64 as TryFrom<_>>::try_from(index % 40).expect("small"), 0),
                )
            })
            .collect();
        store
            .create_many(accepted(requests).await)
            .await
            .expect("fixtures");
    }
    store
        .create_many(accepted(vec![(request("other"), at(0, 0))]).await)
        .await
        .expect("a row no filter below matches");

    for (action, pages) in [
        ("none", Vec::new()),
        ("one", vec![1]),
        ("exact", vec![batch]),
        ("above", vec![batch, 1]),
        ("pages", vec![batch, batch, 7]),
    ] {
        let counting = CountingPages::default();
        let seen = counting.pages.clone();
        let mut export = store
            .export_csv(
                filter(action),
                AuditLogOrder::default(),
                forge_layout(ByteOrderMark::Omit).product("page", ()),
                counting,
            )
            .await
            .expect("export");
        let expected_rows: usize = pages.iter().sum();
        let expected_total = <u64 as TryFrom<_>>::try_from(expected_rows).expect("small");
        assert_eq!(export.total(), expected_total, "{action}");
        let chunks = chunks(&mut export).await;
        assert_eq!(export.rows_written(), expected_total, "{action}");
        assert_eq!(*seen.lock().expect("pages"), pages, "{action}: page sizes");
        assert_eq!(
            chunks.len(),
            1 + pages.len(),
            "{action}: header, then a chunk per page"
        );
        for (chunk, rows) in chunks.iter().skip(1).zip(&pages) {
            assert_eq!(records(chunk).len(), *rows, "{action}: a chunk is one page");
        }
        let file = chunks.concat();
        let read = records(&file);
        assert_eq!(read.len(), 1 + expected_rows, "{action}");
        assert!(read.iter().all(|record| record.len() == 10), "{action}");
        // The page column numbers the pages in order.
        for (index, record) in read.iter().skip(1).enumerate() {
            assert_eq!(record[9], (index / batch + 1).to_string(), "{action}");
        }

        let listed = listed_ids(&store, filter(action)).await;
        assert_eq!(
            ids(&file),
            listed,
            "{action}: the listing's order, each row once"
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Every id the cursor listing returns for `filter`, newest first.
async fn listed_ids(store: &AuditLogStore, filter: AuditLogFilter<'static>) -> Vec<i64> {
    list_all(store, filter, AuditLogOrder::default(), 200)
        .await
        .iter()
        .map(|entry| entry.id)
        .collect()
}

pub(super) const SORT_KEYS: [AuditLogSortKey; 7] = [
    AuditLogSortKey::Id,
    AuditLogSortKey::CreatedAt,
    AuditLogSortKey::UserId,
    AuditLogSortKey::Action,
    AuditLogSortKey::EntityType,
    AuditLogSortKey::EntityName,
    AuditLogSortKey::IpAddress,
];

/// `ordering` in `direction`.
fn directed(ordering: Ordering, direction: SortOrder) -> Ordering {
    match direction {
        SortOrder::Asc => ordering,
        SortOrder::Desc => ordering.reverse(),
    }
}

/// A nullable key: values in `direction`, `None` last either way.
fn nulls_last(a: Option<&str>, b: Option<&str>, direction: SortOrder) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => directed(a.cmp(b), direction),
    }
}

/// The ids of `entries` in `order`, computed here.
pub(super) fn expected_order(entries: &[AuditLogEntry], order: AuditLogOrder) -> Vec<i64> {
    let direction = order.direction;
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| {
        let key = match order.key {
            AuditLogSortKey::Id => Ordering::Equal,
            AuditLogSortKey::CreatedAt => directed(a.created_at.cmp(&b.created_at), direction),
            AuditLogSortKey::UserId => directed(a.user_id.cmp(&b.user_id), direction),
            AuditLogSortKey::Action => directed(a.action.cmp(&b.action), direction),
            AuditLogSortKey::EntityType => directed(a.entity_type.cmp(&b.entity_type), direction),
            AuditLogSortKey::EntityName => nulls_last(
                a.entity_name.as_deref(),
                b.entity_name.as_deref(),
                direction,
            ),
            AuditLogSortKey::IpAddress => {
                nulls_last(a.ip_address.as_deref(), b.ip_address.as_deref(), direction)
            }
        };
        key.then_with(|| directed(a.id.cmp(&b.id), direction))
    });
    sorted.iter().map(|entry| entry.id).collect()
}

/// Every sort key in both directions, over more than two pages of rows with many ties and
/// `NULL`s, so the keyset continues correctly from every kind of page end. The values are
/// lowercase ASCII, which every backend's default collation orders like Rust.
pub(super) async fn csv_export_orders_by_every_key(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let actions = ["order.alpha", "order.bravo", "order.charlie"];
    let rows = 2 * AUDIT_CSV_BATCH_SIZE + 101;
    let requests: Vec<(AuditLogCreate, DateTime<Utc>)> = (0..rows)
        .map(|index| {
            let small =
                |modulus: u64| <i64 as TryFrom<_>>::try_from(index % modulus).expect("small");
            (
                AuditLogCreate {
                    user_id: small(3),
                    action: actions[<usize as TryFrom<_>>::try_from(index / 7 % 3).expect("small")]
                        .to_owned(),
                    entity_type: ["file", "team"]
                        [<usize as TryFrom<_>>::try_from(index % 2).expect("small")]
                    .to_owned(),
                    entity_name: (index % 5 != 0).then(|| format!("name{}", index % 4)),
                    ip_address: (index % 4 != 0).then(|| format!("10.0.0.{}", index % 3)),
                    ..request("unused")
                },
                at(small(50), 0),
            )
        })
        .collect();
    store
        .create_many(accepted(requests).await)
        .await
        .expect("fixtures");
    let mut entries = Vec::new();
    for action in actions {
        entries.extend(all_entries(&store, filter(action)).await);
    }
    assert_eq!(
        entries.len(),
        <usize as TryFrom<_>>::try_from(rows).expect("small")
    );

    for key in SORT_KEYS {
        for direction in [SortOrder::Asc, SortOrder::Desc] {
            let order = AuditLogOrder { key, direction };
            let mut export = store
                .export_csv(
                    AuditLogFilter::default(),
                    order,
                    forge_layout(ByteOrderMark::Omit),
                    NoProductColumns,
                )
                .await
                .expect("export");
            let file = chunks(&mut export).await.concat();
            assert_eq!(
                ids(&file),
                expected_order(&entries, order),
                "{key:?} {direction:?}"
            );
        }
    }
    assert_eq!(
        AuditLogOrder::default(),
        AuditLogOrder {
            key: AuditLogSortKey::CreatedAt,
            direction: SortOrder::Desc,
        },
        "the default is the listing's order"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Every entry the cursor listing returns for `filter`.
async fn all_entries(store: &AuditLogStore, filter: AuditLogFilter<'static>) -> Vec<AuditLogEntry> {
    list_all(store, filter, AuditLogOrder::default(), 200).await
}

/// Each filter alone and all together select exactly what the cursor listing selects with the
/// same `AuditLogFilter`; the time bounds are inclusive.
pub(super) async fn csv_export_applies_the_listing_filters(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let mut fixtures = Vec::new();
    for index in 0..12_i64 {
        fixtures.push((
            AuditLogCreate {
                user_id: index % 3,
                entity_type: if index % 2 == 0 { "file" } else { "team" }.to_owned(),
                entity_id: Some(index % 4),
                ..request(if index % 3 == 0 {
                    "filter.a"
                } else {
                    "filter.b"
                })
            },
            at(index, 0),
        ));
    }
    store
        .create_many(accepted(fixtures).await)
        .await
        .expect("fixtures");
    let filters = [
        AuditLogFilter::default(),
        AuditLogFilter {
            user_id: Some(1),
            ..AuditLogFilter::default()
        },
        filter("filter.a"),
        AuditLogFilter {
            entity_type: Some("team"),
            ..AuditLogFilter::default()
        },
        AuditLogFilter {
            entity_id: Some(2),
            ..AuditLogFilter::default()
        },
        AuditLogFilter {
            after: Some(at(4, 0)),
            ..AuditLogFilter::default()
        },
        AuditLogFilter {
            before: Some(at(4, 0)),
            ..AuditLogFilter::default()
        },
        AuditLogFilter {
            after: Some(at(4, 0)),
            before: Some(at(4, 0)),
            ..AuditLogFilter::default()
        },
        AuditLogFilter {
            user_id: Some(0),
            action: Some("filter.a"),
            entity_type: Some("file"),
            entity_id: Some(0),
            after: Some(at(0, 0)),
            before: Some(at(11, 0)),
        },
        AuditLogFilter {
            action: Some("filter.none"),
            ..AuditLogFilter::default()
        },
    ];
    let mut sizes = Vec::new();
    for filter in filters {
        let mut export = store
            .export_csv(
                filter,
                AuditLogOrder::default(),
                forge_layout(ByteOrderMark::Omit),
                NoProductColumns,
            )
            .await
            .expect("export");
        let listed = listed_ids(&store, filter).await;
        assert_eq!(
            export.total(),
            <u64 as TryFrom<_>>::try_from(listed.len()).expect("small")
        );
        assert_eq!(
            ids(&chunks(&mut export).await.concat()),
            listed,
            "{filter:?}"
        );
        sizes.push(listed.len());
    }
    assert_eq!(
        sizes,
        [12, 4, 4, 6, 3, 8, 5, 1, 1, 0],
        "every filter narrows as expected"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An export that matches nothing is the header alone; with a byte order mark the file starts
/// with it. Labels are the product's, localized or not, and encoded like any cell.
pub(super) async fn csv_export_of_nothing_is_the_header(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    for (byte_order_mark, prefix) in [
        (ByteOrderMark::Omit, &[][..]),
        (ByteOrderMark::Utf8, &UTF8_BOM[..]),
    ] {
        let layout = AuditCsvLayout::<std::convert::Infallible>::new(byte_order_mark)
            .forge("编号", AuditLogColumn::Id)
            .forge(String::from("=label"), AuditLogColumn::Action)
            .forge("a,b", AuditLogColumn::CreatedAt);
        let mut export = store
            .export_csv(
                AuditLogFilter::default(),
                AuditLogOrder::default(),
                layout,
                NoProductColumns,
            )
            .await
            .expect("export");
        assert_eq!(export.total(), 0);
        let chunks = chunks(&mut export).await;
        assert_eq!(chunks.len(), 1, "the header alone");
        let mut expected = prefix.to_vec();
        expected.extend_from_slice("编号,'=label,\"a,b\"\r\n".as_bytes());
        assert_eq!(chunks[0], expected, "{byte_order_mark:?}");
        assert_eq!(export.rows_written(), 0);
    }

    let empty = store
        .export_csv(
            AuditLogFilter::default(),
            AuditLogOrder::default(),
            AuditCsvLayout::new(ByteOrderMark::Omit),
            NoProductColumns,
        )
        .await;
    assert!(matches!(empty, Err(AuditCsvExportError::NoColumns)));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The product's columns of the tests: an actor name looked up once per page, and details the
/// product redacts.
#[derive(Clone, Copy, Debug)]
enum ProductColumn {
    ActorName,
    Details,
}

#[derive(Debug, thiserror::Error)]
#[error("the actor lookup failed")]
struct LookupFailed;

struct Actors {
    names: HashMap<i64, String>,
    lookups: Arc<Mutex<Vec<Vec<i64>>>>,
    fail_on_lookup: Option<usize>,
}

impl AuditCsvProductColumns for Actors {
    type Column = ProductColumn;
    type Batch = HashMap<i64, String>;
    type Row = String;
    type Error = LookupFailed;

    fn load_batch(
        &self,
        entries: &[AuditLogEntry],
    ) -> impl std::future::Future<Output = Result<Self::Batch, LookupFailed>> + Send {
        let mut lookups = self.lookups.lock().expect("lookups");
        let mut ids: Vec<i64> = entries.iter().map(|entry| entry.user_id).collect();
        ids.sort_unstable();
        ids.dedup();
        lookups.push(ids.clone());
        let result = if self.fail_on_lookup == Some(lookups.len()) {
            Err(LookupFailed)
        } else {
            Ok(ids
                .into_iter()
                .filter_map(|id| self.names.get(&id).map(|name| (id, name.clone())))
                .collect())
        };
        std::future::ready(result)
    }

    fn lookup<'a>(
        &self,
        names: &'a HashMap<i64, String>,
        entry: &AuditLogEntry,
    ) -> Option<&'a String> {
        names.get(&entry.user_id)
    }

    fn cell<'a>(
        &'a self,
        column: ProductColumn,
        entry: &'a AuditLogEntry,
        row: Option<&'a String>,
    ) -> CsvCell<'a> {
        match column {
            ProductColumn::ActorName => CsvCell::from(row.map(String::as_str)),
            ProductColumn::Details => CsvCell::from(
                entry
                    .details
                    .as_deref()
                    .map(|details| details.replace("hunter2", "[redacted]")),
            ),
        }
    }
}

/// Product columns interleave with Forge columns, load once per page, and are encoded by Forge:
/// a hostile value is neutralized and quoted like a Forge cell. A failed load ends the export
/// with the product's error; the export returns nothing after it.
pub(super) async fn csv_export_writes_product_columns(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    store
        .create_many(
            accepted(vec![
                (
                    AuditLogCreate {
                        user_id: 1,
                        details: Some(r#"{"password":"hunter2","note":"a;b"}"#.to_owned()),
                        ip_address: Some("-1+1".to_owned()),
                        user_agent: Some("Mozilla/5.0 (X11; Linux x86_64)".to_owned()),
                        ..request("product")
                    },
                    at(1, 0),
                ),
                (
                    AuditLogCreate {
                        user_id: 2,
                        details: None,
                        entity_name: Some("猫,\"admin\"\nname".to_owned()),
                        ..request("product")
                    },
                    at(2, 0),
                ),
            ])
            .await,
        )
        .await
        .expect("fixtures");
    let lookups = Arc::new(Mutex::new(Vec::new()));
    let actors = Actors {
        names: HashMap::from([(1, "=HYPERLINK(\"x\")".to_owned()), (2, "ada".to_owned())]),
        lookups: lookups.clone(),
        fail_on_lookup: None,
    };
    let layout = AuditCsvLayout::new(ByteOrderMark::Omit)
        .forge("id", AuditLogColumn::Id)
        .product("actor", ProductColumn::ActorName)
        .forge("entity_name", AuditLogColumn::EntityName)
        .product("detail", ProductColumn::Details)
        .forge("ip_address", AuditLogColumn::IpAddress)
        .forge("user_agent", AuditLogColumn::UserAgent);
    let mut export = store
        .export_csv(
            filter("product"),
            AuditLogOrder::default(),
            layout.clone(),
            actors,
        )
        .await
        .expect("export");
    let file = String::from_utf8(chunks(&mut export).await.concat()).expect("utf-8");
    let ids = listed_ids(&store, filter("product")).await;
    assert_eq!(
        file,
        format!(
            "id,actor,entity_name,detail,ip_address,user_agent\r\n\
             {},ada,\"猫,\"\"admin\"\"\nname\",,127.0.0.1,test\r\n\
             {},\"'=HYPERLINK(\"\"x\"\")\",server,\"{{\"\"password\"\":\"\"[redacted]\"\",\"\"note\"\":\"\"a;b\"\"}}\",'-1+1,Mozilla/5.0 (X11; Linux x86_64)\r\n",
            ids[0], ids[1]
        )
    );
    assert_eq!(
        *lookups.lock().expect("lookups"),
        [vec![1, 2]],
        "one lookup per page"
    );

    let failing = Actors {
        names: HashMap::new(),
        lookups: Arc::new(Mutex::new(Vec::new())),
        fail_on_lookup: Some(1),
    };
    let mut export = store
        .export_csv(filter("product"), AuditLogOrder::default(), layout, failing)
        .await
        .expect("export");
    assert!(export.next_chunk().await.expect("header").is_some());
    let error = export.next_chunk().await.expect_err("the lookup fails");
    assert!(matches!(error, AuditCsvExportError::Product(LookupFailed)));
    assert_eq!(
        error.to_string(),
        "the audit CSV export's product columns failed"
    );
    assert!(
        export
            .next_chunk()
            .await
            .expect("after the failure")
            .is_none()
    );
    assert_eq!(export.rows_written(), 0);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The snapshot bounds the export: a row committed after it is not exported, and a row deleted
/// during the export is skipped (`rows_written` then falls short of `total`).
pub(super) async fn csv_export_is_bounded_by_its_snapshot(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let rows = AUDIT_CSV_BATCH_SIZE + 10;
    let requests: Vec<(AuditLogCreate, DateTime<Utc>)> = (0..rows)
        .map(|index| {
            (
                request("bound"),
                at(<i64 as TryFrom<_>>::try_from(index).expect("small"), 0),
            )
        })
        .collect();
    store
        .create_many(accepted(requests).await)
        .await
        .expect("fixtures");

    let mut export = store
        .export_csv(
            filter("bound"),
            AuditLogOrder::default(),
            forge_layout(ByteOrderMark::Omit),
            NoProductColumns,
        )
        .await
        .expect("export");
    assert_eq!(export.total(), rows);
    let later = create(store.at(at(10_000, 0)), &db, request("bound"))
        .await
        .expect("a later row")
        .created();
    let header = export.next_chunk().await.expect("header").expect("chunk");
    let first = export.next_chunk().await.expect("page").expect("chunk");
    // The oldest ten rows, on the second page, are purged in between.
    let deleted = store
        .at(at(10, 0) + Duration::days(1))
        .delete_expired(
            std::time::Duration::from_hours(24),
            std::num::NonZeroU32::MAX,
        )
        .await
        .expect("purge");
    assert_eq!(deleted, 10);
    let rest = chunks(&mut export).await;
    assert!(rest.is_empty(), "the second page was empty: {rest:?}");
    let exported = ids(&[header, first].concat());
    assert_eq!(exported.len(), 500);
    assert!(
        !exported.contains(&later.id),
        "the later row is beyond the snapshot"
    );
    assert_eq!(export.total(), rows);
    assert_eq!(export.rows_written(), AUDIT_CSV_BATCH_SIZE);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The bound and the total come from one read snapshot: a row committed between them is in
/// neither.
pub(super) async fn csv_export_reads_its_bound_and_total_in_one_snapshot(backend: Backend) {
    use aster_forge_db::testing::interleave::Scenario;

    let (database, db) = backend.open().await;
    if db.get_database_backend() == DatabaseBackend::Sqlite {
        // A WAL reader keeps its snapshot while another connection commits.
        db.execute_sql("PRAGMA journal_mode=WAL")
            .await
            .expect("wal");
    }
    let store = clocked(&db).await;
    let seeded: Vec<(AuditLogCreate, DateTime<Utc>)> =
        (0..3).map(|i| (request("snapshot"), at(i, 0))).collect();
    store
        .create_many(accepted(seeded).await)
        .await
        .expect("seed");

    let scenario = Scenario::new();
    let after_max_id = scenario.arm("audit_log_export.after_max_id").expect("arm");
    let reader = store.clone();
    let export = scenario.spawn("export", async move {
        let mut export = reader
            .export_csv(
                filter("snapshot"),
                AuditLogOrder::default(),
                forge_layout(ByteOrderMark::Omit),
                NoProductColumns,
            )
            .await?;
        let total = export.total();
        let mut file = Vec::new();
        while let Some(chunk) = export.next_chunk().await? {
            file.extend(chunk);
        }
        Ok::<_, AuditCsvExportError<std::convert::Infallible>>((total, file))
    });
    let paused = after_max_id
        .reached()
        .await
        .expect("paused after the bound");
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
    let concurrent = create(&second, &writer, request("snapshot"))
        .await
        .expect("concurrent insert commits")
        .created();
    paused.release();
    let (total, file) = export.join().await.expect("export task").expect("export");
    assert_eq!(total, 3, "the total predates the insert");
    let exported = ids(&file);
    assert_eq!(exported.len(), 3);
    assert!(!exported.contains(&concurrent.id));
    writer.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The documented exception, pinned: a row whose id was allocated before the snapshot but whose
/// transaction commits after it is exported although the total missed it. `SQLite` has one
/// writer, so it cannot interleave this way.
#[cfg(feature = "database-container-tests")]
pub(super) async fn csv_export_includes_a_lower_id_committed_late(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let writer = second_connection(&database).await;
    let late = transaction::begin_write(&writer).await.expect("begin");
    let low = store
        .at(at(1, 0))
        .create_in(&late, request("late"))
        .await
        .expect("insert, uncommitted")
        .created();
    let high = create(store.at(at(2, 0)), &db, request("late"))
        .await
        .expect("a higher id commits first")
        .created();
    assert!(low.id < high.id);
    let mut export = store
        .export_csv(
            filter("late"),
            AuditLogOrder::default(),
            forge_layout(ByteOrderMark::Omit),
            NoProductColumns,
        )
        .await
        .expect("export");
    assert_eq!(
        export.total(),
        1,
        "the snapshot sees only the committed row"
    );
    transaction::commit(late).await.expect("commit");
    let exported = ids(&chunks(&mut export).await.concat());
    assert_eq!(exported, [high.id, low.id]);
    assert_eq!(export.rows_written(), 2);
    writer.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The export logs at DEBUG when it finishes and when it is dropped before that, with counts
/// only, never a value.
pub(super) async fn csv_export_logs_counts_only(backend: Backend) {
    use aster_forge_logging::Level;
    use aster_forge_logging::test_support::CapturedLogs;

    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    store
        .create_many(accepted(vec![(request("logged.export"), at(1, 0))]).await)
        .await
        .expect("fixture");

    let logs = CapturedLogs::new();
    logs.capture_future(async {
        let mut finished = store
            .export_csv(
                filter("logged.export"),
                AuditLogOrder::default(),
                forge_layout(ByteOrderMark::Omit),
                NoProductColumns,
            )
            .await
            .expect("export");
        chunks(&mut finished).await;
        drop(finished);
        let mut dropped = store
            .export_csv(
                filter("logged.export"),
                AuditLogOrder::default(),
                forge_layout(ByteOrderMark::Omit),
                NoProductColumns,
            )
            .await
            .expect("export");
        dropped.next_chunk().await.expect("header");
        drop(dropped);
    })
    .await;
    let events = logs.events();
    let of = |message: &str| {
        events
            .iter()
            .filter(|event| event.message == message)
            .collect::<Vec<_>>()
    };
    let finished = of("audit CSV export finished");
    assert_eq!(finished.len(), 1, "{}", logs.text());
    assert_eq!(finished[0].level, Level::Debug);
    assert_eq!(finished[0].field("total"), Some("1"));
    assert_eq!(finished[0].field("rows_written"), Some("1"));
    let dropped = of("audit CSV export dropped before it finished");
    assert_eq!(dropped.len(), 1, "{}", logs.text());
    assert_eq!(dropped[0].level, Level::Debug);
    assert_eq!(dropped[0].field("rows_written"), Some("0"));
    let text = logs.text();
    assert!(!text.contains("logged.export"), "{text}");
    assert!(!text.contains("127.0.0.1"), "{text}");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Stalls its first batch load forever, after saying so; later loads succeed.
#[derive(Clone, Default)]
struct StallsOnce {
    stalled: Arc<std::sync::atomic::AtomicBool>,
    entered: Arc<tokio::sync::Notify>,
}

impl AuditCsvProductColumns for StallsOnce {
    type Column = std::convert::Infallible;
    type Batch = ();
    type Row = ();
    type Error = std::convert::Infallible;

    fn load_batch(
        &self,
        _entries: &[AuditLogEntry],
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
        let stall = !self.stalled.swap(true, std::sync::atomic::Ordering::SeqCst);
        let entered = self.entered.clone();
        async move {
            if stall {
                entered.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    fn lookup<'a>(&self, (): &'a (), _entry: &AuditLogEntry) -> Option<&'a ()> {
        None
    }

    fn cell<'a>(
        &'a self,
        column: Self::Column,
        _entry: &'a AuditLogEntry,
        _row: Option<&'a ()>,
    ) -> CsvCell<'a> {
        match column {}
    }
}

/// A `next_chunk` cancelled while the product loads its batch (a product timeout) moves nothing:
/// the next call reads the same page again, and every row is exported exactly once. The
/// export's `Debug` shows progress and counts, never a row.
pub(super) async fn csv_export_survives_a_cancelled_chunk(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let rows = AUDIT_CSV_BATCH_SIZE + 1;
    let requests: Vec<(AuditLogCreate, DateTime<Utc>)> = (0..rows)
        .map(|index| {
            (
                AuditLogCreate {
                    details: Some(r#"{"secret_detail":"hunter2"}"#.to_owned()),
                    ..request("cancelled")
                },
                at(<i64 as TryFrom<_>>::try_from(index).expect("small"), 0),
            )
        })
        .collect();
    store
        .create_many(accepted(requests).await)
        .await
        .expect("fixtures");
    let product = StallsOnce::default();
    let entered = product.entered.clone();
    let mut export = store
        .export_csv(
            filter("cancelled"),
            AuditLogOrder::default(),
            forge_layout(ByteOrderMark::Omit),
            product,
        )
        .await
        .expect("export");
    let header = export.next_chunk().await.expect("header").expect("chunk");
    tokio::select! {
        biased;
        chunk = export.next_chunk() => panic!("the first load stalls: {chunk:?}"),
        () = entered.notified() => {}
    }
    assert_eq!(export.rows_written(), 0, "the cancelled page did not count");
    let mut file = header;
    file.extend(chunks(&mut export).await.concat());
    assert_eq!(ids(&file), listed_ids(&store, filter("cancelled")).await);
    assert_eq!(export.rows_written(), rows);

    let debug = format!("{export:?}");
    assert!(debug.starts_with("AuditCsvExport {"), "{debug}");
    assert!(debug.contains("rows_written: 501"), "{debug}");
    for leaked in ["hunter2", "secret_detail", "cancelled", "127.0.0.1"] {
        assert!(!debug.contains(leaked), "{leaked} in {debug}");
    }
    db.close().await.expect("close");
    database.cleanup().await;
}
