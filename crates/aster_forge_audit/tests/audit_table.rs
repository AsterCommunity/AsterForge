//! The audit table through its public API, on every backend (`SQLite` always; `PostgreSQL` and
//! `MySQL` with `database-container-tests`). Tables are created only by this crate's migrations,
//! through `run_product_migrations`.
//!
//! - **Startup contract**: the audit set yields a `ForgeReady` the store connects from; without
//!   it, or with a column missing, startup fails naming exactly the gap; extending the domain
//!   twice is refused before any database access; history entries the build does not know are
//!   refused as unknown.
//! - **Facade**: a round trip at the field limits, and every store operation at its boundaries.
//! - **Returned entries**: what a create returns is the stored row, and a failure after the insert
//!   cannot report a stored row as failed (#211).
//! - **Idempotent creates** (#232): a retry with the same key and content finds the stored row,
//!   alone, in a batch, after a lost response and concurrently; a different content conflicts
//!   and writes nothing.
//! - **Ordered pages**: the cursor listing in every sort key and direction across page ends on
//!   ties and `NULL`s, a cursor refused under another order, and the created-at range scan's
//!   half-open bounds and limit.
//! - **CSV export** (#143): bounded chunks, the listing's filters, every order across pages, the
//!   snapshot bound, product columns, the byte order mark and an empty result.
//! - **Adoption**: the legacy `audit_logs` table imported by `legacy::import()`, with derived
//!   `legacy:<id>` keys.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_db::ExecuteSql as _;
/// A 32-byte `request_digest` literal for rows a test writes with SQL.
fn placeholder_digest(backend: DatabaseBackend) -> String {
    let hex = "00".repeat(32);
    match backend {
        DatabaseBackend::Postgres => format!("'\\x{hex}'::bytea"),
        _ => format!("X'{hex}'"),
    }
}

fn backend_is_postgres(db: &DatabaseConnection) -> bool {
    db.get_database_backend() == DatabaseBackend::Postgres
}

mod common;

use aster_forge_api::PageLimit;
use aster_forge_audit::testing::AuditLogRetention as _;
use aster_forge_audit::{
    AuditLogBatchError, AuditLogBatchOutcome, AuditLogBufferConfig, AuditLogCreate,
    AuditLogCreateOutcome, AuditLogCursor, AuditLogEntry, AuditLogField, AuditLogFieldProblem,
    AuditLogFilter, AuditLogOrder, AuditLogQuery, AuditLogStore, AuditLogStoreError,
    AuditLogTruncation, AuditRecord, AuditWriter, DOMAIN, PAGE_LIMIT_MAX, legacy, migrations,
};
use aster_forge_db::schema::{
    ForgeStore, SchemaCheckError, SchemaGap, SchemaPreflight, SchemaPreflightError,
};
use aster_forge_db::{DatabaseErrorKind, transaction};
use aster_forge_db_migration::legacy::{LegacyImportError, LegacyImportOutcome};
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrations, ForgeMigrationsAssemblyError, ForgeMigrationsError,
    run_product_migrations,
};
use aster_forge_utils::idempotency_key::IdempotencyKey;
use aster_forge_utils::time::ManualClock;
use chrono::{DateTime, Duration, Utc};
use common::{Backend, NoProduct, at, lock, migrate_audit, recorded_connection, second_connection};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;

const TABLE: &str = "aster_forge_audit_logs";

/// A fresh idempotency key: every call records its own entry.
fn fresh_key() -> IdempotencyKey {
    IdempotencyKey::parse(&uuid::Uuid::new_v4().to_string()).expect("a UUID is a valid key")
}

fn key(value: &str) -> IdempotencyKey {
    IdempotencyKey::parse(value).expect("a valid key")
}

/// The entry of an outcome that must have created it.
trait Created {
    fn created(self) -> AuditLogEntry;
}

impl Created for AuditLogCreateOutcome {
    fn created(self) -> AuditLogEntry {
        match self {
            Self::Created(entry) => entry,
            Self::AlreadyPresent(entry) => {
                panic!("expected a new row, the key was taken by row {}", entry.id)
            }
        }
    }
}

/// Atomic audit as a product records it (#272): `create_in` in the product's transaction, here
/// one of its own on `db`, committed when the create succeeds.
async fn create(
    store: &AuditLogStore,
    db: &DatabaseConnection,
    request: AuditLogCreate,
) -> Result<AuditLogCreateOutcome, AuditLogStoreError> {
    transaction::with_transaction(db, async |txn| store.create_in(txn, request).await).await
}

/// The time the store's clock reads unless a test sets it: fixed, so a test pins the
/// `created_at` the store writes.
fn product_time() -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000, 0).expect("a valid time")
}

/// A store and the clock it dates rows with (#394), which a test sets per create.
struct Clocked {
    store: AuditLogStore,
    clock: ManualClock,
}

impl std::ops::Deref for Clocked {
    type Target = AuditLogStore;

    fn deref(&self) -> &AuditLogStore {
        &self.store
    }
}

impl Clocked {
    /// The store, its clock set to `now`: `create(store.at(t), ...)` dates the row `t`.
    fn at(&self, now: DateTime<Utc>) -> &AuditLogStore {
        self.clock.set(now);
        &self.store
    }
}

/// The audit set migrated on `db` and the store connected from it, its clock at
/// [`product_time`].
async fn clocked(db: &DatabaseConnection) -> Clocked {
    let clock = ManualClock::new(product_time());
    let ready = migrate_audit(
        db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(clock.clone())),
    )
    .await
    .expect("migrate");
    Clocked {
        store: AuditLogStore::connect(&ready, aster_forge_db::DbHandles::single(db.clone()))
            .expect("store"),
        clock,
    }
}

/// Records as a product's writer hands them back for a replay (`AuditWriter::unconfirmed`):
/// each request accepted at its time. A writer over a throwaway `SQLite` store, its clock set
/// before each record, accepts them all and writes none of them while they are read.
async fn accepted(
    records: impl IntoIterator<Item = (AuditLogCreate, DateTime<Utc>)>,
) -> Vec<AuditRecord> {
    let records: Vec<_> = records.into_iter().collect();
    let throwaway = aster_forge_test::temp::SqliteTestDatabase::new("audit-accepted");
    let db = sea_orm::Database::connect(throwaway.url())
        .await
        .expect("sqlite");
    let store = clocked(&db).await;
    // Nothing can be stored, so every record stays unconfirmed however many fill a batch.
    db.execute_sql(&format!("DROP TABLE {TABLE}"))
        .await
        .expect("drop");
    let writer = AuditWriter::with_config(
        store.store.clone(),
        AuditLogBufferConfig::new(
            records.len() + 1,
            records.len() + 1,
            std::time::Duration::from_hours(1),
        ),
        aster_forge_runtime::OverflowPolicy::Reject,
        None,
    );
    writer.start().await.expect("start");
    for (request, at) in records {
        store.clock.set(at);
        writer.record(request).await.expect("accepted");
    }
    let records = writer.unconfirmed();
    let _ = writer.stop(tokio::time::Instant::now()).await;
    db.close().await.expect("close");
    records
}

/// A request for `action` with a fresh key; the store dates it.
fn request(action: &str) -> AuditLogCreate {
    AuditLogCreate {
        idempotency_key: fresh_key(),
        user_id: 42,
        action: action.to_owned(),
        entity_type: "system".to_owned(),
        entity_id: Some(7),
        entity_name: Some("server".to_owned()),
        details: Some(r#"{"ok":true}"#.to_owned()),
        ip_address: Some("127.0.0.1".to_owned()),
        user_agent: Some("test".to_owned()),
    }
}

fn long(prefix: &str, length: usize) -> String {
    let mut value = prefix.to_owned();
    while value.len() < length {
        value.push('x');
    }
    value
}

fn query(limit: u64) -> AuditLogQuery<'static> {
    AuditLogQuery {
        filter: AuditLogFilter::default(),
        order: AuditLogOrder::default(),
        limit: PageLimit::new(limit, u64::MAX),
        cursor: None,
    }
}

/// Every row the cursor listing returns for `filter` in `order`, page by page through
/// `next_cursor`: each page holds at most `limit` rows, has a cursor exactly when another page
/// follows, and reports the same total.
async fn list_all(
    store: &AuditLogStore,
    filter: AuditLogFilter<'_>,
    order: AuditLogOrder,
    limit: u64,
) -> Vec<AuditLogEntry> {
    let mut entries = Vec::new();
    let mut cursor: Option<AuditLogCursor> = None;
    let mut total = None;
    for _ in 0..=10_000 {
        let page = store
            .find_with_filters_cursor(AuditLogQuery {
                filter,
                order,
                limit: PageLimit::new(limit, u64::MAX),
                cursor: cursor.as_ref(),
            })
            .await
            .expect("list");
        assert!(
            <u64 as TryFrom<usize>>::try_from(page.items.len()).expect("small") <= limit,
            "{order:?}"
        );
        assert_eq!(*total.get_or_insert(page.total), page.total, "{order:?}");
        entries.extend(page.items.iter().cloned());
        assert!(
            <u64 as TryFrom<usize>>::try_from(entries.len()).expect("small") <= page.total,
            "{order:?}: more rows listed than match"
        );
        let Some(next) = page.next_cursor else {
            assert_eq!(
                <u64 as TryFrom<usize>>::try_from(entries.len()).expect("small"),
                page.total,
                "{order:?}: the last page completes the total"
            );
            return entries;
        };
        assert_eq!(next.order(), order, "the cursor is a position in the order");
        assert_eq!(next.id, page.items.last().expect("a full page").id);
        cursor = Some(next);
    }
    panic!("{order:?}: the listing never ended")
}

/// The first `limit` rows of `action`, newest first.
fn by_action(action: &'static str, limit: u64) -> AuditLogQuery<'static> {
    AuditLogQuery {
        filter: AuditLogFilter {
            action: Some(action),
            ..AuditLogFilter::default()
        },
        ..query(limit)
    }
}

fn utc(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("timestamp")
        .to_utc()
}

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
}

async fn count_rows(db: &impl ConnectionTrait, table: &str) -> i64 {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT COUNT(*) FROM {table}"),
    ))
    .await
    .expect("count")
    .expect("row")
    .try_get_by_index::<i64>(0)
    .expect("count value")
}

// --- Startup contract -------------------------------------------------------------------------

// --- Facade -----------------------------------------------------------------------------------

// --- Idempotent creates (#232) ------------------------------------------------------------------

/// Every stored row, oldest id first, read fresh through the store.
async fn stored_entries(store: &AuditLogStore) -> Vec<AuditLogEntry> {
    let mut entries = store
        .find_with_filters_cursor(query(200))
        .await
        .expect("read")
        .items;
    entries.sort_by_key(|entry| entry.id);
    entries
}

/// The entries a batch reports stored.
fn batch_entries(outcome: AuditLogBatchOutcome) -> u64 {
    outcome.entries
}

// --- Adoption of the legacy table -------------------------------------------------------------

// --- Returned entries -------------------------------------------------------------------------

// --- Snapshot ---------------------------------------------------------------------------------

// --- Driver errors ----------------------------------------------------------------------------

// --- Backends -----------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_audit_set_makes_the_store_ready(backend).await;
    without_the_audit_set_the_table_is_missing(backend).await;
    a_dropped_column_fails_startup_with_that_column(backend).await;
    extending_audit_twice_is_refused(backend).await;
    unknown_audit_history_is_refused(backend).await;
    facade_round_trip(backend).await;
    counts_at_their_bounds(backend).await;
    retention_deletes_strictly_older_rows(backend).await;
    retention_deletes_in_bounded_batches(backend).await;
    #[cfg(feature = "tasks")]
    upkeep::the_audit_upkeep_deletes_rows_past_the_retention(backend).await;
    #[cfg(feature = "tasks")]
    upkeep::the_audit_upkeep_catches_up_in_one_run(backend).await;
    #[cfg(feature = "database-container-tests")]
    if !matches!(backend, Backend::Sqlite) {
        retention_skips_a_held_row(backend).await;
    }
    cursor_pages_filter_and_clamp(backend).await;
    cursor_pages_follow_every_order(backend).await;
    a_rebuilt_cursor_continues_the_order(backend).await;
    a_cursor_from_another_order_is_refused(backend).await;
    the_range_scan_is_half_open_and_ordered(backend).await;
    the_range_scan_limit_is_bounded(backend).await;
    invalid_requests_write_nothing(backend).await;
    writes_follow_the_product_transaction(backend).await;
    a_create_is_stamped_after_its_insert(backend).await;
    the_same_request_twice_is_one_row(backend).await;
    a_different_request_under_a_taken_key_conflicts(backend).await;
    keys_differing_in_case_are_distinct(backend).await;
    a_cancelled_create_stores_nothing_and_a_retry_one_row(backend).await;
    #[cfg(feature = "database-container-tests")]
    if !matches!(backend, Backend::Sqlite) {
        a_retry_in_an_older_snapshot(backend).await;
    }
    concurrent_creates_of_one_request_store_one_row(backend).await;
    a_retried_batch_creates_nothing_new(backend).await;
    a_stored_batch_logs_entries_and_already_present(backend).await;
    a_batch_runs_the_fewest_statements(backend).await;
    a_conflicting_batch_is_refused_or_separated(backend).await;
    concurrent_batches_store_each_entry_once(backend).await;
    a_batch_above_the_bind_parameter_limit_is_stored(backend).await;
    a_failed_chunk_keeps_the_chunks_before_it(backend).await;
    adoption_on_a_fresh_install(backend).await;
    adoption_moves_rows_and_ids(backend).await;
    ids_below_one_restart_the_sequence(backend).await;
    an_unexpected_legacy_column_is_refused(backend).await;
    an_interrupted_import_resumes(backend).await;
    adoption_refuses_a_taken_legacy_key(backend).await;
    driver_errors_keep_their_classification(backend).await;
    the_total_and_the_page_share_one_snapshot(backend).await;
    free_text_is_fitted_on_every_backend(backend).await;
    invalid_names_are_refused_on_every_backend(backend).await;
    created_at_is_limited_on_every_backend(backend).await;
    returned_entries_equal_a_fresh_read(backend).await;
    csv_export_streams_in_bounded_chunks(backend).await;
    csv_export_orders_by_every_key(backend).await;
    csv_export_applies_the_listing_filters(backend).await;
    csv_export_of_nothing_is_the_header(backend).await;
    csv_export_writes_product_columns(backend).await;
    csv_export_is_bounded_by_its_snapshot(backend).await;
    csv_export_reads_its_bound_and_total_in_one_snapshot(backend).await;
    #[cfg(feature = "database-container-tests")]
    if !matches!(backend, Backend::Sqlite) {
        csv_export_includes_a_lower_id_committed_late(backend).await;
    }
    csv_export_logs_counts_only(backend).await;
    csv_export_survives_a_cancelled_chunk(backend).await;
    csv_export_looks_up_each_entry_once_for_all_its_columns(backend).await;
    lookups_find_stored_rows_by_key_and_record(backend).await;
}

#[tokio::test]
async fn sqlite_audit_table() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_audit_table() {
    contract(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_audit_table() {
    contract(Backend::MySql).await;
}

/// The store's domain is the set's: the one constant.
#[test]
fn the_store_and_the_set_share_the_domain() {
    assert_eq!(<AuditLogStore as ForgeStore>::DOMAIN, DOMAIN);
    assert_eq!(migrations().domain(), &DOMAIN);
}

/// The release schema snapshot of the audit table (`schema/<backend>/aster_forge_audit_logs.sql`,
/// #169): it matches what the set creates, and released entries never change. Regenerate with
/// `ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1`.
async fn schema_snapshot(backend: Backend) {
    let (current, current_db) = backend.open().await;
    let (released, released_db) = backend.open().await;
    aster_forge_db_migration::testing::assert_schema_snapshot(
        &current_db,
        &released_db,
        aster_forge_db_migration::ForgeMigrations::new(),
        [migrations()],
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/schema")),
    )
    .await;
    current_db.close().await.expect("close");
    current.cleanup().await;
    released_db.close().await.expect("close");
    released.cleanup().await;
}

#[tokio::test]
async fn sqlite_schema_snapshot() {
    schema_snapshot(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_schema_snapshot() {
    schema_snapshot(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_schema_snapshot() {
    schema_snapshot(Backend::MySql).await;
}

#[path = "audit_table/adoption.rs"]
mod adoption;
#[path = "audit_table/batches.rs"]
mod batches;
#[path = "audit_table/csv_export.rs"]
mod csv_export;
#[path = "audit_table/csv_lookup.rs"]
mod csv_lookup;
#[path = "audit_table/facade.rs"]
mod facade;
#[path = "audit_table/idempotency.rs"]
mod idempotency;
#[path = "audit_table/limits.rs"]
mod limits;
#[path = "audit_table/lookup.rs"]
mod lookup;
#[path = "audit_table/pages.rs"]
mod pages;
#[path = "audit_table/startup.rs"]
mod startup;
#[cfg(feature = "tasks")]
#[path = "audit_table/upkeep.rs"]
mod upkeep;

use adoption::{
    adoption_moves_rows_and_ids, adoption_on_a_fresh_install, adoption_refuses_a_taken_legacy_key,
    an_interrupted_import_resumes, an_unexpected_legacy_column_is_refused,
    ids_below_one_restart_the_sequence,
};
use batches::{
    a_batch_above_the_bind_parameter_limit_is_stored, a_batch_runs_the_fewest_statements,
    a_conflicting_batch_is_refused_or_separated, a_failed_chunk_keeps_the_chunks_before_it,
    a_retried_batch_creates_nothing_new, a_stored_batch_logs_entries_and_already_present,
    concurrent_batches_store_each_entry_once,
};
#[cfg(feature = "database-container-tests")]
use csv_export::csv_export_includes_a_lower_id_committed_late;
use csv_export::{
    csv_export_applies_the_listing_filters, csv_export_is_bounded_by_its_snapshot,
    csv_export_logs_counts_only, csv_export_of_nothing_is_the_header,
    csv_export_orders_by_every_key, csv_export_reads_its_bound_and_total_in_one_snapshot,
    csv_export_streams_in_bounded_chunks, csv_export_survives_a_cancelled_chunk,
    csv_export_writes_product_columns,
};
use csv_lookup::csv_export_looks_up_each_entry_once_for_all_its_columns;
#[cfg(feature = "database-container-tests")]
use facade::retention_skips_a_held_row;
use facade::{
    a_create_is_stamped_after_its_insert, counts_at_their_bounds, cursor_pages_filter_and_clamp,
    facade_round_trip, invalid_requests_write_nothing, retention_deletes_in_bounded_batches,
    retention_deletes_strictly_older_rows, writes_follow_the_product_transaction,
};
#[cfg(feature = "database-container-tests")]
use idempotency::a_retry_in_an_older_snapshot;
use idempotency::{
    a_cancelled_create_stores_nothing_and_a_retry_one_row,
    a_different_request_under_a_taken_key_conflicts,
    concurrent_creates_of_one_request_store_one_row, keys_differing_in_case_are_distinct,
    the_same_request_twice_is_one_row,
};
use limits::{
    created_at_is_limited_on_every_backend, driver_errors_keep_their_classification,
    free_text_is_fitted_on_every_backend, invalid_names_are_refused_on_every_backend,
    returned_entries_equal_a_fresh_read, the_total_and_the_page_share_one_snapshot,
};
use lookup::lookups_find_stored_rows_by_key_and_record;
use pages::{
    a_cursor_from_another_order_is_refused, a_rebuilt_cursor_continues_the_order,
    cursor_pages_follow_every_order, the_range_scan_is_half_open_and_ordered,
    the_range_scan_limit_is_bounded,
};
use startup::{
    a_dropped_column_fails_startup_with_that_column, extending_audit_twice_is_refused,
    the_audit_set_makes_the_store_ready, unknown_audit_history_is_refused,
    without_the_audit_set_the_table_is_missing,
};
