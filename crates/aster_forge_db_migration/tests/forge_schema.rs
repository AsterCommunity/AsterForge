//! The two halves of every Forge table agree, on every backend:
//!
//! 1. **Schema equals entity.** An empty database migrated by every Forge migration set this
//!    crate still holds is compared with its entities plus the declared index set below, through
//!    the shared `test_support::assert_schema_equals_entities` (the domain crates run the same
//!    check on their own sets). It checks only the final schema an empty database reaches
//!    through the current entries: an entity changed without a matching entry, or the reverse,
//!    fails here, but an edited released entry that still reaches the same final schema does not.
//!    Released entries stay unchanged by review until the schema snapshot gate (#169).
//! 2. **Facade round trip.** One row per table, written through the public store with every field
//!    populated and edge values (microsecond timestamps, maximum lengths, ids that differ only in
//!    case), reads back equal, field by field.
//!
//! `SQLite` always runs; `PostgreSQL` and `MySQL` use the shared test services (`MySQL` in CI).

mod common;

use std::collections::BTreeSet;

use aster_forge_config::{ConfigRegistry, ConfigVisibility};
use aster_forge_db::schema;
use aster_forge_db::system_config::SystemConfigUpsert;
use aster_forge_db::{
    MailOutboxCreate, MailOutboxDbStore, RuntimeLeaseDbStore, ScheduledTaskDbStore,
    SystemConfigDbStore,
};
use aster_forge_db_migration::test_support::{EntityTable, assert_schema_equals_entities};
use aster_forge_db_migration::{MigrationLockOptions, run_product_migrations};
use aster_forge_mail::{MailTemplateCode, StoredMailPayload};
use aster_forge_runtime::{RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseStore};
use aster_forge_tasks::ScheduledTaskCatalogEntry;
use chrono::{DateTime, TimeZone, Utc};
use common::TestDatabase;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectionTrait, Database, DatabaseConnection, EntityTrait, Statement,
};

/// Every table these sets create, as its entity describes it, plus the indexes its entry
/// creates (what the entities cannot express): named indexes, and the keys created with
/// `ddl::binary_key`. A unique column of the entity (`#[sea_orm(unique)]`) is declared as the
/// migration's unique index.
fn entity_tables() -> Vec<EntityTable> {
    use schema::{
        mail_outbox as mail, runtime_leases as leases, scheduled_tasks as tasks,
        system_config as config,
    };
    vec![
        EntityTable::of::<aster_forge_db::runtime_lease::Entity>().binary_key(leases::ID),
        EntityTable::of::<aster_forge_db::scheduled_task::Entity>()
            .unique_index(
                tasks::NAMESPACE_NAME_UNIQUE_INDEX,
                &[tasks::NAMESPACE, tasks::NAME],
            )
            .index(tasks::NEXT_RUN_INDEX, &[tasks::NEXT_RUN_AT])
            .binary_key(tasks::ID)
            .binary_key(tasks::NAMESPACE)
            .binary_key(tasks::NAME),
        EntityTable::of::<aster_forge_db::mail_outbox::Entity>()
            .index(
                mail::DUE_INDEX,
                &[mail::STATUS, mail::NEXT_ATTEMPT_AT, mail::CREATED_AT],
            )
            .index(
                mail::PROCESSING_INDEX,
                &[mail::STATUS, mail::PROCESSING_STARTED_AT, mail::CREATED_AT],
            )
            .index(mail::SENT_AT_INDEX, &[mail::SENT_AT]),
        EntityTable::of::<aster_forge_db::system_config::Entity>()
            .unique_index(config::KEY_UNIQUE_INDEX, &[config::KEY]),
    ]
}

async fn rows(
    db: &DatabaseConnection,
    sql: &str,
    table: &str,
) -> Vec<sea_orm_migration::sea_orm::QueryResult> {
    db.query_all_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        sql,
        [table.into()],
    ))
    .await
    .unwrap_or_else(|error| panic!("catalog query ({sql}): {error}"))
}

fn text(row: &sea_orm_migration::sea_orm::QueryResult, index: usize) -> Option<String> {
    row.try_get_by_index::<Option<String>>(index)
        .unwrap_or_else(|error| panic!("catalog column {index}: {error}"))
}

/// Every Forge migration set (the test runs with every table feature).
fn every_forge_set() -> aster_forge_db_migration::ForgeMigrations {
    aster_forge_db_migration::ForgeMigrations::new()
        .extend(aster_forge_db_migration::runtime_lease_migrations())
        .extend(aster_forge_db_migration::scheduled_task_migrations())
        .extend(aster_forge_db_migration::mail_outbox_migrations())
        .extend(aster_forge_db_migration::system_config_migrations())
}

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// Test 1 on one backend: `migrated` holds the Forge migrations, `expected` gets the entity
/// tables and the declared indexes.
async fn schema_equals_entities(migrated: &DatabaseConnection, expected: &DatabaseConnection) {
    run_product_migrations::<NoProduct>(
        migrated,
        every_forge_set(),
        &MigrationLockOptions::new("aster-forge-schema-test"),
    )
    .await
    .expect("Forge migrations");
    assert_schema_equals_entities(migrated, expected, entity_tables()).await;
}

fn at_micros(seconds: i64, micros: u32) -> DateTime<Utc> {
    Utc.timestamp_opt(1_780_000_000 + seconds, micros * 1_000)
        .single()
        .expect("timestamp")
}

fn long(prefix: &str, length: usize) -> String {
    let mut value = prefix.to_owned();
    while value.len() < length {
        value.push('x');
    }
    value
}

static REGISTRY: ConfigRegistry = ConfigRegistry::new(&[]);

/// Test 2: one row per table through the public stores, read back field by field.
async fn facade_round_trip(db: &DatabaseConnection) {
    round_trip_runtime_leases(db).await;
    round_trip_scheduled_tasks(db).await;
    round_trip_mail_outbox(db).await;
    round_trip_system_config(db).await;
}

async fn round_trip_runtime_leases(db: &DatabaseConnection) {
    use aster_forge_db::runtime_lease;

    // Runtime leases: maximum-length ids that differ only in case stay two leases.
    let now = at_micros(0, 123_456);
    let leases = RuntimeLeaseDbStore::new(db.clone());
    let upper = long("Lease.", 191);
    let lower = upper.to_ascii_lowercase();
    for lease in [&upper, &lower] {
        assert_eq!(
            leases
                .try_acquire(RuntimeLeaseClaim {
                    lease_id: lease,
                    owner_id: &long("owner-", 191),
                    now,
                    expires_at: at_micros(30, 654_321),
                })
                .await
                .expect("acquire"),
            RuntimeLeaseAcquire::Acquired { generation: 1 }
        );
    }
    let stored = runtime_lease::Entity::find_by_id(upper.clone())
        .one(db)
        .await
        .expect("read lease")
        .expect("lease row");
    assert_eq!(stored.lease_id, upper);
    assert_eq!(stored.owner_id, long("owner-", 191));
    assert_eq!(stored.expires_at, at_micros(30, 654_321));
    assert_eq!(stored.last_renewed_at, now);
    assert_eq!(stored.created_at, now);
    assert_eq!(stored.generation, 1);
    assert!(
        runtime_lease::Entity::find_by_id(lower)
            .one(db)
            .await
            .expect("read lease")
            .is_some(),
        "a case-distinct lease id is its own row"
    );
}

async fn round_trip_scheduled_tasks(db: &DatabaseConnection) {
    use aster_forge_db::scheduled_task;

    // Scheduled tasks: the longest namespace and name, and case-distinct task ids.
    let tasks = ScheduledTaskDbStore::new(db.clone());
    let namespace = long("ns", 64);
    let name = long("Task", 191 - 65);
    for task_name in [name.clone(), name.to_ascii_lowercase()] {
        let written = tasks
            .ensure_task(ScheduledTaskCatalogEntry {
                namespace: &namespace,
                task_name: &task_name,
                display_name: &long("Display ", 191),
                first_run_at: at_micros(60, 999_999),
            })
            .await
            .expect("ensure task");
        let read = scheduled_task::Entity::find_by_id(written.task_id.clone())
            .one(db)
            .await
            .expect("read task")
            .expect("task row");
        assert_eq!(read, written);
        assert_eq!(read.next_run_at, at_micros(60, 999_999));
        assert_eq!(read.display_name, long("Display ", 191));
    }
    assert_eq!(
        scheduled_task::Entity::find()
            .all(db)
            .await
            .expect("tasks")
            .len(),
        2,
        "case-distinct task ids are two rows"
    );
}

async fn round_trip_mail_outbox(db: &DatabaseConnection) {
    use aster_forge_db::mail_outbox;

    // Mail outbox: maximum lengths, a long payload.
    let mail = MailOutboxDbStore::new(db.clone())
        .create(MailOutboxCreate {
            template_code: MailTemplateCode::LoginEmailCode,
            to_address: format!("{}@example.com", long("a", 255 - "@example.com".len())),
            to_name: Some(long("Name ", 255)),
            payload_json: StoredMailPayload::from(format!(
                "{{\"text\":\"{}\"}}",
                long("p", 60_000)
            )),
            next_attempt_at: at_micros(90, 1),
            now: at_micros(0, 2),
        })
        .await
        .expect("mail");
    let read = mail_outbox::Entity::find_by_id(mail.id)
        .one(db)
        .await
        .expect("read mail")
        .expect("mail row");
    assert_eq!(read, mail);
    assert_eq!(read.next_attempt_at, at_micros(90, 1));
    assert_eq!(read.to_address.len(), 255);
}

async fn round_trip_system_config(db: &DatabaseConnection) {
    use aster_forge_db::system_config;

    // System config: a custom key of maximum length with every field set.
    let config = SystemConfigDbStore::new(db.clone(), &REGISTRY, &[])
        .upsert_prevalidated(SystemConfigUpsert {
            key: &long("custom.", 128),
            value: &long("value", 20_000),
            visibility: Some(ConfigVisibility::Public),
            updated_by: Some(i64::MAX),
        })
        .await
        .expect("config");
    let read = system_config::Entity::find_by_id(config.id)
        .one(db)
        .await
        .expect("read config")
        .expect("config row");
    assert_eq!(read, config);
    assert_eq!(read.key, long("custom.", 128));
    assert_eq!(read.updated_by, Some(i64::MAX));
}

/// Forge tables whose store is not a `ForgeStore` yet.
/// TODO(RFC-0001): each table moves to the crate that owns it, with a `ForgeStore`; remove its
/// entry then.
const TABLES_WITHOUT_FORGE_STORE: &[&str] = &[
    schema::runtime_leases::TABLE,
    schema::scheduled_tasks::TABLE,
    schema::mail_outbox::TABLE,
    schema::system_config::TABLE,
];

/// The tables every Forge `ForgeStore` checks at construction: `S::tables()` of each store.
fn forge_store_tables() -> Vec<aster_forge_db::TableSpec> {
    Vec::new()
}

/// Every table the Forge migrations create is checked by some `ForgeStore` (or is on the
/// RFC-0001 exception list), so no Forge table is used without a construction-time schema
/// check. A table listed twice, or an exception for a table that no longer exists, fails too.
async fn every_forge_table_has_a_store(migrated: &DatabaseConnection) {
    let created: BTreeSet<String> = rows(
        migrated,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name <> ?",
        "aster_forge_migrations",
    )
    .await
    .iter()
    .filter_map(|row| text(row, 0))
    .filter(|name| name.starts_with("aster_forge_"))
    .collect();
    let stores = forge_store_tables();
    let mut covered: Vec<&str> = stores
        .iter()
        .map(aster_forge_db::TableSpec::table)
        .chain(TABLES_WITHOUT_FORGE_STORE.iter().copied())
        .collect();
    covered.sort_unstable();
    let distinct: BTreeSet<String> = covered.iter().map(|table| (*table).to_owned()).collect();
    assert_eq!(
        covered.len(),
        distinct.len(),
        "a table is listed twice: {covered:?}"
    );
    assert_eq!(created, distinct, "every Forge table needs a ForgeStore");
}

#[tokio::test]
async fn sqlite_schema_and_facades() {
    let directory = aster_forge_test::temp::TestTempDir::new("forge-schema");
    let migrated = Database::connect(common::sqlite_options(&directory, "migrated.db"))
        .await
        .expect("sqlite");
    let expected = Database::connect(common::sqlite_options(&directory, "expected.db"))
        .await
        .expect("sqlite");
    schema_equals_entities(&migrated, &expected).await;
    every_forge_table_has_a_store(&migrated).await;
    facade_round_trip(&migrated).await;
    migrated.close().await.expect("close");
    expected.close().await.expect("close");
}

async fn container_schema_and_facades(
    migrated_database: TestDatabase,
    expected_database: TestDatabase,
) {
    let migrated = migrated_database.connect().await;
    let expected = expected_database.connect().await;
    schema_equals_entities(&migrated, &expected).await;
    facade_round_trip(&migrated).await;
    migrated.close().await.expect("close");
    expected.close().await.expect("close");
    migrated_database.cleanup().await;
    expected_database.cleanup().await;
}

#[tokio::test]
async fn postgres_schema_and_facades() {
    container_schema_and_facades(
        TestDatabase::postgres("forge_schema_migrated").await,
        TestDatabase::postgres("forge_schema_expected").await,
    )
    .await;
}

#[tokio::test]
async fn mysql_schema_and_facades() {
    container_schema_and_facades(
        TestDatabase::mysql("forge_schema_migrated").await,
        TestDatabase::mysql("forge_schema_expected").await,
    )
    .await;
}
