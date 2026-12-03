//! The mail outbox table through its public API, on every backend (`SQLite` always; `PostgreSQL`
//! and `MySQL` with `database-container-tests`). Tables are created only by this crate's
//! migrations, through `run_product_migrations`.
//!
//! - **Startup contract**: the mail set yields a `ForgeReady` the store connects from; without
//!   it, or with a column missing, startup fails naming exactly the gap; extending the domain
//!   twice is refused before any database access; history entries the build does not know are
//!   refused as unknown.
//! - **Facade**: a round trip at the field limits, invalid requests, `create_in` following the
//!   product transaction, and a dispatch pass end to end.
//! - **Injected clock**: a row is due exactly at `next_attempt_at` and a processing row can be
//!   taken over exactly `processing_stale_secs` after its claim, each a tick either side.
//! - **Adoption**: the legacy `mail_outbox` table imported by `legacy::import()`.

mod common;

use aster_forge_db::schema::{
    ForgeStore, SchemaCheckError, SchemaGap, SchemaPreflight, SchemaPreflightError,
};
use aster_forge_db::transaction;
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrations, ForgeMigrationsAssemblyError, ForgeMigrationsError,
    run_product_migrations,
};
use aster_forge_mail::{
    DEFAULT_ERROR_MAX_LEN, DOMAIN, MailOutboxClock, MailOutboxCreate, MailOutboxDispatchConfig,
    MailOutboxField, MailOutboxFieldProblem, MailOutboxRetryPolicy, MailOutboxStatus,
    MailOutboxStore, MailOutboxStoreError, MailTemplateCode, StoredMailPayload, legacy, migrations,
};
use chrono::{DateTime, Duration, Utc};
use common::{Backend, NoProduct, TestDatabase, at, lock, migrate_mail};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;

const TABLE: &str = "aster_forge_mail_outbox";

fn request(to_address: &str, now: DateTime<Utc>) -> MailOutboxCreate {
    MailOutboxCreate {
        template_code: MailTemplateCode::LoginEmailCode,
        to_address: to_address.to_owned(),
        to_name: Some("Operator".to_owned()),
        payload_json: StoredMailPayload::from(r#"{"code":"123456"}"#.to_owned()),
        next_attempt_at: now,
        now,
    }
}

fn long(prefix: &str, length: usize) -> String {
    let mut value = prefix.to_owned();
    while value.len() < length {
        value.push('x');
    }
    value
}

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
}

async fn count_rows(db: &DatabaseConnection, table: &str) -> i64 {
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

/// An empty database plus the mail set gives a `ForgeReady` the store connects from, and the
/// store works; a runtime that runs no migrations gets the same proof from the preflight.
async fn the_mail_set_makes_the_store_ready(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = migrate_mail(&database.db).await.expect("migrate");
    assert_eq!(
        ready
            .tables()
            .iter()
            .map(aster_forge_db::TableSpec::table)
            .collect::<Vec<_>>(),
        [TABLE]
    );
    let store = MailOutboxStore::connect(&ready).expect("store");
    store
        .create(request("operator@example.com", Utc::now()))
        .await
        .expect("write");
    assert_eq!(store.count_active().await.expect("count"), 1);
    let preflight = SchemaPreflight::new(&database.db)
        .require::<MailOutboxStore>()
        .run()
        .await
        .expect("preflight");
    MailOutboxStore::connect(&preflight).expect("store from the preflight");
    database.cleanup().await;
}

/// Without the mail set, the store refuses to connect and names exactly the missing table and
/// the domain to extend; the preflight reports the same table missing on the database.
async fn without_the_mail_set_the_table_is_missing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect("no domain");
    let error = MailOutboxStore::connect(&ready).expect_err("mail not extended");
    assert_eq!(error.domain(), &DOMAIN);
    assert_eq!(error.unverified(), [SchemaGap::Table(TABLE)]);
    assert!(
        error.store().ends_with("MailOutboxStore"),
        "{}",
        error.store()
    );
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.mail`'s migrations"),
        "{error}"
    );

    let error = SchemaPreflight::new(&database.db)
        .require::<MailOutboxStore>()
        .run()
        .await
        .expect_err("no table");
    let SchemaPreflightError::Check(SchemaCheckError::SchemaOutdated(outdated)) = error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(outdated.gaps(), [SchemaGap::Table(TABLE)]);
    database.cleanup().await;
}

/// A column dropped after the migrations ran fails the next startup with exactly that column.
async fn a_dropped_column_fails_startup_with_that_column(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    migrate_mail(&database.db).await.expect("migrate");
    database
        .db
        .execute_unprepared(&format!("ALTER TABLE {TABLE} DROP COLUMN last_error"))
        .await
        .expect("drop column");
    let error = migrate_mail(&database.db).await.expect_err("column gone");
    let ForgeMigrationsError::Schema(SchemaCheckError::SchemaOutdated(outdated)) = &error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(
        outdated.gaps(),
        [SchemaGap::Columns {
            table: TABLE,
            columns: vec!["last_error"],
        }]
    );
    database.cleanup().await;
}

/// Extending the mail domain twice is an assembly error before any database access.
async fn extending_mail_twice_is_refused(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let error = run_product_migrations::<NoProduct>(
        &database.db,
        ForgeMigrations::new()
            .extend(migrations())
            .extend(migrations()),
        &lock(),
    )
    .await
    .expect_err("mail twice");
    assert!(
        matches!(
            &error,
            ForgeMigrationsError::Assembly(ForgeMigrationsAssemblyError::DuplicateDomain(domain))
                if domain == &DOMAIN
        ),
        "{error:?}"
    );
    assert!(
        !has_table(&database.db, FORGE_MIGRATION_TABLE).await,
        "nothing touched the database"
    );
    assert!(!has_table(&database.db, TABLE).await);
    database.cleanup().await;
}

/// History entries this build does not know stop startup before any change: the mail entries
/// when the domain is no longer extended, and a mail entry from a newer build.
async fn unknown_mail_history_is_refused(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    migrate_mail(&database.db).await.expect("migrate");

    let error = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect_err("mail dropped from the build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(
        unknown.unknown,
        ["com.astercosm.forge.mail/m20261204_000001_mail_outbox"]
    );

    let future = "com.astercosm.forge.mail/m20991231_000001_future";
    database
        .db
        .execute_raw(Statement::from_sql_and_values(
            database.backend(),
            match database.backend() {
                DatabaseBackend::Postgres => {
                    "INSERT INTO aster_forge_migrations (version, applied_at) VALUES ($1, 0)"
                }
                _ => "INSERT INTO aster_forge_migrations (version, applied_at) VALUES (?, 0)",
            },
            [future.into()],
        ))
        .await
        .expect("record a future entry");
    let error = migrate_mail(&database.db)
        .await
        .expect_err("entry from a newer build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(unknown.unknown, [future]);
    database.cleanup().await;
}

// --- Facade -----------------------------------------------------------------------------------

/// Every field at its limit and microsecond timestamps read back unchanged.
async fn facade_round_trip(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let address = format!("{}@example.com", long("a", 255 - "@example.com".len()));
    let full = MailOutboxCreate {
        template_code: MailTemplateCode::ExternalAuthEmailVerification,
        to_address: address.clone(),
        to_name: Some(long("Name ", 255)),
        payload_json: StoredMailPayload::from(format!("{{\"text\":\"{}\"}}", long("p", 60_000))),
        next_attempt_at: at(90, 1),
        now: at(0, 2),
    };
    let entry = store.create(full.clone()).await.expect("create");
    assert_eq!(entry.template_code, full.template_code);
    assert_eq!(entry.to_address, address);
    assert_eq!(entry.to_address.len(), 255);
    assert_eq!(entry.to_name, full.to_name);
    assert_eq!(entry.payload_json, full.payload_json);
    assert_eq!(entry.status, MailOutboxStatus::Pending);
    assert_eq!(entry.attempt_count, 0);
    assert_eq!(entry.next_attempt_at, at(90, 1));
    assert_eq!(entry.processing_started_at, None);
    assert_eq!(entry.sent_at, None);
    assert_eq!(entry.last_error, None);
    assert_eq!(entry.created_at, at(0, 2));
    assert_eq!(entry.updated_at, at(0, 2));
    // Not due yet: nothing is active-and-due, but the row counts as active.
    assert_eq!(store.count_active().await.expect("count"), 1);
    database.cleanup().await;
}

/// Invalid requests are refused before anything is written, exactly one byte past each limit.
async fn invalid_requests_write_nothing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let now = Utc::now();
    for (invalid, field, problem) in [
        (
            MailOutboxCreate {
                to_address: " ".to_owned(),
                ..request("x@example.com", now)
            },
            MailOutboxField::RecipientAddress,
            MailOutboxFieldProblem::Empty,
        ),
        (
            MailOutboxCreate {
                to_address: long("a", 256),
                ..request("x@example.com", now)
            },
            MailOutboxField::RecipientAddress,
            MailOutboxFieldProblem::TooLong { max_bytes: 255 },
        ),
        (
            MailOutboxCreate {
                to_name: Some(long("n", 256)),
                ..request("x@example.com", now)
            },
            MailOutboxField::RecipientName,
            MailOutboxFieldProblem::TooLong { max_bytes: 255 },
        ),
    ] {
        let error = store.create(invalid).await.expect_err("invalid");
        assert!(
            matches!(
                error,
                MailOutboxStoreError::InvalidEntry { field: f, problem: p } if f == field && p == problem
            ),
            "{error:?}"
        );
    }
    assert_eq!(count_rows(&database.db, TABLE).await, 0);
    database.cleanup().await;
}

/// `create_in` commits and rolls back with the product's transaction.
async fn create_in_follows_the_product_transaction(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let txn = transaction::begin(&database.db).await.expect("begin");
    store
        .create_in(&txn, request("rolled-back@example.com", Utc::now()))
        .await
        .expect("write");
    transaction::rollback(txn).await.expect("rollback");
    assert_eq!(count_rows(&database.db, TABLE).await, 0);

    let txn = transaction::begin(&database.db).await.expect("begin");
    let entry = store
        .create_in(&txn, request("committed@example.com", Utc::now()))
        .await
        .expect("write");
    transaction::commit(txn).await.expect("commit");
    assert_eq!(count_rows(&database.db, TABLE).await, 1);
    assert_eq!(entry.to_address, "committed@example.com");
    database.cleanup().await;
}

/// One dispatch pass: the delivered row is marked sent with its payload cleared, the failing one
/// goes to retry with the delivery error; neither stays due.
async fn dispatch_marks_sent_and_retry(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let due = Utc::now() - Duration::seconds(5);
    let sent = store
        .create(request("ok@example.com", due))
        .await
        .expect("row");
    store
        .create(request("down@example.com", due))
        .await
        .expect("row");
    let config = MailOutboxDispatchConfig::new(
        20,
        60,
        1,
        MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN),
    );
    let stats = store
        .dispatch_due(
            &aster_forge_mail::SystemMailOutboxClock,
            &config,
            |row| async move {
                if row.to_address == "ok@example.com" {
                    assert_eq!(row.payload_json.as_ref(), r#"{"code":"123456"}"#);
                    Ok("Subject".to_owned())
                } else {
                    Err(TestDispatchError::Delivery)
                }
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!(stats.claimed, 2);
    assert_eq!(stats.sent, 1);
    assert_eq!(stats.retried, 1);
    assert_eq!(store.count_active().await.expect("count"), 1, "the retry");
    let payload: String = database
        .db
        .query_one_raw(Statement::from_string(
            database.backend(),
            format!("SELECT payload_json FROM {TABLE} WHERE id = {}", sent.id),
        ))
        .await
        .expect("payload")
        .expect("row")
        .try_get_by_index(0)
        .expect("text");
    assert_eq!(payload, StoredMailPayload::CLEARED_JSON);
    database.cleanup().await;
}

/// A clock fixed at one instant: the tests' injected time.
struct At(DateTime<Utc>);

impl MailOutboxClock for At {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

/// The smallest step every backend stores: a microsecond.
const TICK: Duration = Duration::microseconds(1);

/// An instant with all six fractional digits set, so every backend keeps it exactly.
fn instant() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-03T10:00:00.123456Z")
        .expect("instant")
        .with_timezone(&Utc)
}

fn threshold_config() -> MailOutboxDispatchConfig {
    MailOutboxDispatchConfig::new(
        20,
        60,
        1,
        MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN),
    )
}

/// One pass at `clock` that delivers successfully; returns how many rows it claimed.
async fn claimed_at(store: &MailOutboxStore, clock: DateTime<Utc>) -> usize {
    store
        .dispatch_due(
            &At(clock),
            &threshold_config(),
            |_row| async { Ok::<_, TestDispatchError>("Subject".to_owned()) },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch")
        .claimed
}

/// A row is due exactly at `next_attempt_at` on the injected clock, not a tick before; a failed
/// delivery schedules the retry from the same clock, due exactly `retry_delay_secs(1)` later.
async fn a_row_is_due_exactly_at_its_next_attempt(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let due = instant();
    store
        .create(MailOutboxCreate {
            now: due - Duration::seconds(1),
            ..request("due@example.com", due)
        })
        .await
        .expect("row");
    assert_eq!(claimed_at(&store, due - TICK).await, 0, "a tick early");
    // Exactly due: claimed, and the failed delivery is scheduled from this same instant.
    let failed_at = due;
    let stats = store
        .dispatch_due(
            &At(failed_at),
            &threshold_config(),
            |_row| async { Err::<String, _>(TestDispatchError::Delivery) },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!((stats.claimed, stats.retried), (1, 1), "exactly due");
    let retry_due = failed_at
        + Duration::seconds(
            MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN).retry_delay_secs(1),
        );
    assert_eq!(
        claimed_at(&store, retry_due - TICK).await,
        0,
        "a tick before the retry"
    );
    assert_eq!(
        claimed_at(&store, retry_due).await,
        1,
        "exactly at the retry"
    );
    assert_eq!(store.count_active().await.expect("count"), 0, "sent");
    database.cleanup().await;
}

/// A processing row can be taken over exactly `processing_stale_secs` after its claim on the
/// injected clock, not a tick before.
async fn a_processing_row_is_taken_over_exactly_when_stale(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let claimed = instant();
    store
        .create(request("stuck@example.com", claimed - Duration::seconds(1)))
        .await
        .expect("row");
    let stale = claimed + Duration::seconds(threshold_config().processing_stale_secs);
    let seen = std::sync::Mutex::new(Vec::new());
    let (store_ref, seen_ref) = (&store, &seen);
    let stats = store
        .dispatch_due(
            &At(claimed),
            &threshold_config(),
            // While this claim is still processing, a second dispatcher looks at the row.
            |_row| async move {
                let early = claimed_at(store_ref, stale - TICK).await;
                let takeover = claimed_at(store_ref, stale).await;
                seen_ref.lock().expect("seen").extend([early, takeover]);
                Ok::<_, TestDispatchError>("Subject".to_owned())
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!(stats.claimed, 1, "the first claim");
    assert_eq!(
        seen.into_inner().expect("seen"),
        [0, 1],
        "no takeover a tick before stale, a takeover exactly at it"
    );
    database.cleanup().await;
}

/// The product error of the dispatch test: a store failure or a failed delivery.
#[derive(Debug)]
enum TestDispatchError {
    Store(MailOutboxStoreError),
    Delivery,
}

impl From<MailOutboxStoreError> for TestDispatchError {
    fn from(error: MailOutboxStoreError) -> Self {
        Self::Store(error)
    }
}

impl std::fmt::Display for TestDispatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => error.fmt(formatter),
            Self::Delivery => formatter.write_str("smtp down"),
        }
    }
}

// --- Adoption of the legacy table -------------------------------------------------------------

/// A shipped product migration creating the legacy table with the frozen builders.
struct LegacyMailOutbox;

impl MigrationName for LegacyMailOutbox {
    fn name(&self) -> &'static str {
        "m20260101_000001_mail_outbox"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for LegacyMailOutbox {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(legacy::create_mail_outbox_table(
                manager.get_database_backend(),
            ))
            .await?;
        for index in [
            legacy::create_mail_outbox_due_index(),
            legacy::create_mail_outbox_processing_index(),
            legacy::create_mail_outbox_sent_at_index(),
        ] {
            manager.create_index(index).await?;
        }
        Ok(())
    }
}

/// The adoption migration.
struct ImportMailOutbox;

impl MigrationName for ImportMailOutbox {
    fn name(&self) -> &'static str {
        "m20261204_000001_import_mail_outbox"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for ImportMailOutbox {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        legacy::import().run(manager).await?;
        Ok(())
    }
}

struct PreAdoption;

impl MigratorTrait for PreAdoption {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(LegacyMailOutbox)]
    }
}

struct Adopted;

impl MigratorTrait for Adopted {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(LegacyMailOutbox), Box::new(ImportMailOutbox)]
    }
}

async fn adopt(
    db: &DatabaseConnection,
) -> Result<aster_forge_db::ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<Adopted>(db, ForgeMigrations::new().extend(migrations()), &lock())
        .await
}

/// A fresh install: the legacy migration creates an empty table, the import drops it, and the
/// first row gets id 1.
async fn adoption_on_a_fresh_install(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = adopt(&database.db).await.expect("fresh install");
    assert!(!has_table(&database.db, "mail_outbox").await);
    let store = MailOutboxStore::connect(&ready).expect("store");
    assert_eq!(
        store
            .create(request("first@example.com", Utc::now()))
            .await
            .expect("write")
            .id,
        1
    );
    database.cleanup().await;
}

/// An upgrade moves pending and sent rows with their ids, drops the legacy table, and new rows
/// get ids past the imported ones.
async fn adoption_moves_rows_and_ids(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    PreAdoption::up(db, None).await.expect("legacy schema");
    for (id, status) in [(3, "pending"), (40, "sent")] {
        let mut insert = Query::insert();
        insert
            .into_table(Alias::new("mail_outbox"))
            .columns(
                [
                    "id",
                    "template_code",
                    "to_address",
                    "payload_json",
                    "status",
                    "attempt_count",
                    "next_attempt_at",
                    "created_at",
                    "updated_at",
                ]
                .map(Alias::new),
            )
            .values_panic([
                i64::from(id).into(),
                "login_email_code".into(),
                format!("legacy{id}@example.com").into(),
                "{}".into(),
                status.into(),
                0.into(),
                at(i64::from(id), 7).into(),
                at(i64::from(id), 7).into(),
                at(i64::from(id), 7).into(),
            ]);
        db.execute(&insert).await.expect("seed legacy row");
    }
    let store = MailOutboxStore::connect(&adopt(db).await.expect("adopt")).expect("store");
    assert!(!has_table(db, "mail_outbox").await);
    assert_eq!(count_rows(db, TABLE).await, 2);
    assert_eq!(
        store.count_active().await.expect("count"),
        1,
        "the pending row"
    );
    let next = store
        .create(request("after@example.com", Utc::now()))
        .await
        .expect("new row")
        .id;
    assert!(next > 40, "new ids continue past the imported ones: {next}");
    database.cleanup().await;
}

// --- Backends -----------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_mail_set_makes_the_store_ready(backend).await;
    without_the_mail_set_the_table_is_missing(backend).await;
    a_dropped_column_fails_startup_with_that_column(backend).await;
    extending_mail_twice_is_refused(backend).await;
    unknown_mail_history_is_refused(backend).await;
    facade_round_trip(backend).await;
    invalid_requests_write_nothing(backend).await;
    create_in_follows_the_product_transaction(backend).await;
    dispatch_marks_sent_and_retry(backend).await;
    a_row_is_due_exactly_at_its_next_attempt(backend).await;
    a_processing_row_is_taken_over_exactly_when_stale(backend).await;
    adoption_on_a_fresh_install(backend).await;
    adoption_moves_rows_and_ids(backend).await;
}

#[tokio::test]
async fn sqlite_mail_outbox_table() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_mail_outbox_table() {
    contract(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_mail_outbox_table() {
    contract(Backend::MySql).await;
}

/// The store's domain is the set's: the one constant.
#[test]
fn the_store_and_the_set_share_the_domain() {
    assert_eq!(<MailOutboxStore as ForgeStore>::DOMAIN, DOMAIN);
    assert_eq!(migrations().domain(), &DOMAIN);
}

/// The release schema snapshot of the outbox table (`schema/<backend>/aster_forge_mail_outbox.sql`,
/// #169): it matches what the set creates, and released entries never change. Regenerate with
/// `ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1`.
async fn schema_snapshot(backend: Backend) {
    let current = TestDatabase::new(backend).await;
    let released = TestDatabase::new(backend).await;
    aster_forge_db_migration::test_support::assert_schema_snapshot(
        &current.db,
        &released.db,
        [aster_forge_mail::migrations()],
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/schema")),
    )
    .await;
    current.cleanup().await;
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
