//! The table groups of `forge_migrations()` (`scheduled_tasks`, `mail_outbox`,
//! `audit_logs`, `system_config`) and `verify_forge_migrations_applied`, on
//! every backend: a fresh database, tables a product already created under its
//! own migration names with only some of the indexes, repeated runs, down/up,
//! and the startup check for unregistered, partially applied and
//! product-created states. `SQLite` always runs; `PostgreSQL` and `MySQL` use
//! test containers (`MySQL` runs in CI).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use aster_forge_db::audit_log::{
    AUDIT_LOG_ACTION_CREATED_ID_INDEX, AUDIT_LOG_ACTION_CREATED_USER_INDEX, AUDIT_LOG_ACTION_INDEX,
    AUDIT_LOG_CREATED_AT_INDEX, AUDIT_LOG_CREATED_ID_INDEX, AUDIT_LOG_ENTITY_TYPE_CREATED_ID_INDEX,
    AUDIT_LOG_USER_CREATED_ID_INDEX, AUDIT_LOG_USER_ID_INDEX, AUDIT_LOGS_TABLE, AuditLogCreate,
    AuditLogDbStore, FORGE_AUDIT_LOGS_MIGRATION, create_audit_logs_base_indexes,
    create_audit_logs_table,
};
use aster_forge_db::mail_outbox::{
    FORGE_MAIL_OUTBOX_MIGRATION, MAIL_OUTBOX_DUE_INDEX, MAIL_OUTBOX_PROCESSING_INDEX,
    MAIL_OUTBOX_SENT_AT_INDEX, MAIL_OUTBOX_TABLE, MailOutboxCreate, MailOutboxDbStore,
    create_mail_outbox_due_index, create_mail_outbox_table,
};
use aster_forge_db::runtime_lease::{
    FORGE_RUNTIME_LEASE_GENERATION_MIGRATION, FORGE_RUNTIME_LEASES_MIGRATION,
};
use aster_forge_db::scheduled_task::{
    FORGE_SCHEDULED_TASKS_MIGRATION, SCHEDULED_TASK_NAMESPACE_NAME_UNIQUE_INDEX,
    SCHEDULED_TASK_NEXT_RUN_INDEX, SCHEDULED_TASKS_TABLE, ScheduledTaskDbStore,
    create_scheduled_tasks_namespace_name_unique_index, create_scheduled_tasks_table,
};
use aster_forge_db::system_config::{
    FORGE_SYSTEM_CONFIG_MIGRATION, SYSTEM_CONFIG_KEY_UNIQUE_INDEX, SYSTEM_CONFIG_TABLE,
    create_system_config_table,
};
use aster_forge_db_migration::{
    ForgeMigrationsError, ForgeMigrationsPending, forge_migrations, verify_forge_migrations_applied,
};
use aster_forge_mail::{MailTemplateCode, StoredMailPayload};
use aster_forge_tasks::ScheduledTaskCatalogEntry;
use aster_forge_test::mysql::MysqlTestContainer;
use aster_forge_test::postgres::PostgresTestContainer;
use aster_forge_test::suite::TestContainerSuite;
use chrono::Utc;
use sea_orm_migration::async_trait::async_trait;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, Statement,
};

const TABLE_MIGRATIONS: [&str; 4] = [
    FORGE_SCHEDULED_TASKS_MIGRATION,
    FORGE_MAIL_OUTBOX_MIGRATION,
    FORGE_AUDIT_LOGS_MIGRATION,
    FORGE_SYSTEM_CONFIG_MIGRATION,
];

const TABLES: [&str; 5] = [
    "runtime_leases",
    SCHEDULED_TASKS_TABLE,
    MAIL_OUTBOX_TABLE,
    AUDIT_LOGS_TABLE,
    SYSTEM_CONFIG_TABLE,
];

/// Every Forge index, by table.
const INDEXES: [(&str, &str); 14] = [
    (
        SCHEDULED_TASKS_TABLE,
        SCHEDULED_TASK_NAMESPACE_NAME_UNIQUE_INDEX,
    ),
    (SCHEDULED_TASKS_TABLE, SCHEDULED_TASK_NEXT_RUN_INDEX),
    (MAIL_OUTBOX_TABLE, MAIL_OUTBOX_DUE_INDEX),
    (MAIL_OUTBOX_TABLE, MAIL_OUTBOX_PROCESSING_INDEX),
    (MAIL_OUTBOX_TABLE, MAIL_OUTBOX_SENT_AT_INDEX),
    (AUDIT_LOGS_TABLE, AUDIT_LOG_CREATED_AT_INDEX),
    (AUDIT_LOGS_TABLE, AUDIT_LOG_ACTION_INDEX),
    (AUDIT_LOGS_TABLE, AUDIT_LOG_USER_ID_INDEX),
    (AUDIT_LOGS_TABLE, AUDIT_LOG_ACTION_CREATED_USER_INDEX),
    (AUDIT_LOGS_TABLE, AUDIT_LOG_CREATED_ID_INDEX),
    (AUDIT_LOGS_TABLE, AUDIT_LOG_USER_CREATED_ID_INDEX),
    (AUDIT_LOGS_TABLE, AUDIT_LOG_ACTION_CREATED_ID_INDEX),
    (AUDIT_LOGS_TABLE, AUDIT_LOG_ENTITY_TYPE_CREATED_ID_INDEX),
    (SYSTEM_CONFIG_TABLE, SYSTEM_CONFIG_KEY_UNIQUE_INDEX),
];

/// A product that only registers Forge's list.
struct ForgeOnly;

impl MigratorTrait for ForgeOnly {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        forge_migrations()
    }
}

/// A product that forgot to append Forge's list.
struct ForgetsForge;

impl MigratorTrait for ForgetsForge {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(ProductTables)]
    }
}

/// A product that created the Forge tables under its own migration name with
/// the Forge builders, but only some of the indexes (as `AsterDrive` and
/// `AsterYggdrasil` did before the tables moved into Forge), then appends
/// Forge's list.
struct DownstreamProduct;

struct ProductTables;

impl MigrationName for ProductTables {
    fn name(&self) -> &'static str {
        "m20260606_000001_foundation_schema"
    }
}

#[async_trait]
impl MigrationTrait for ProductTables {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        manager
            .create_table(create_scheduled_tasks_table(backend))
            .await?;
        manager
            .create_index(create_scheduled_tasks_namespace_name_unique_index())
            .await?;
        manager
            .create_table(create_mail_outbox_table(backend))
            .await?;
        manager.create_index(create_mail_outbox_due_index()).await?;
        manager
            .create_table(create_audit_logs_table(backend))
            .await?;
        for index in create_audit_logs_base_indexes() {
            manager.create_index(index).await?;
        }
        // A product-only index on a Forge table stays untouched.
        manager
            .create_index(
                Index::create()
                    .name("idx_audit_logs_entity")
                    .table(Alias::new(AUDIT_LOGS_TABLE))
                    .col(Alias::new("entity_type"))
                    .col(Alias::new("entity_id"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_table(create_system_config_table(backend))
            .await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}

impl MigratorTrait for DownstreamProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        let mut migrations: Vec<Box<dyn MigrationTrait>> = vec![Box::new(ProductTables)];
        migrations.extend(forge_migrations());
        migrations
    }
}

fn all_forge_names() -> Vec<String> {
    let mut names = vec![
        FORGE_RUNTIME_LEASES_MIGRATION.to_owned(),
        FORGE_RUNTIME_LEASE_GENERATION_MIGRATION.to_owned(),
    ];
    names.extend(TABLE_MIGRATIONS.iter().map(|name| (*name).to_owned()));
    names
}

async fn reset(db: &DatabaseConnection) {
    for table in TABLES.iter().copied().chain(["seaql_migrations"]) {
        db.execute_unprepared(&format!("DROP TABLE IF EXISTS {table}"))
            .await
            .expect("drop table");
    }
}

async fn count(db: &DatabaseConnection, table: &str) -> i64 {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT COUNT(*) FROM {table}"),
    ))
    .await
    .expect("count query")
    .expect("count row")
    .try_get_by_index::<i64>(0)
    .expect("count value")
}

async fn assert_complete_schema(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    for table in TABLES {
        assert!(
            manager.has_table(table).await.expect("table check"),
            "{table}"
        );
    }
    for (table, index) in INDEXES {
        assert!(
            manager.has_index(table, index).await.expect("index check"),
            "{table}.{index}"
        );
    }
}

/// One row per store, through the stores, so the created schema matches what
/// the stores read and write.
async fn write_rows(db: &DatabaseConnection, suffix: &str) {
    let now = Utc::now();
    ScheduledTaskDbStore::new(db.clone())
        .ensure_task(ScheduledTaskCatalogEntry {
            namespace: "forge_tables",
            task_name: suffix,
            display_name: "Forge tables",
            first_run_at: now,
        })
        .await
        .expect("scheduled task row");
    MailOutboxDbStore::new(db.clone())
        .create(MailOutboxCreate {
            template_code: MailTemplateCode::LoginEmailCode,
            to_address: format!("{suffix}@example.com"),
            to_name: None,
            payload_json: StoredMailPayload::from("{}".to_owned()),
            next_attempt_at: now,
            now,
        })
        .await
        .expect("mail outbox row");
    AuditLogDbStore::new(db.clone())
        .create(AuditLogCreate {
            user_id: 0,
            action: "forge_tables".to_owned(),
            entity_type: "test".to_owned(),
            entity_id: None,
            entity_name: Some(suffix.to_owned()),
            details: None,
            ip_address: None,
            user_agent: None,
            created_at: now,
        })
        .await
        .expect("audit row");
    aster_forge_db::system_config::find_all(db)
        .await
        .expect("system config reads through the entity");
}

async fn assert_rows(db: &DatabaseConnection, expected: i64) {
    for table in [SCHEDULED_TASKS_TABLE, MAIL_OUTBOX_TABLE, AUDIT_LOGS_TABLE] {
        assert_eq!(count(db, table).await, expected, "{table}");
    }
}

fn pending(not_registered: &[&str], not_applied: &[String]) -> ForgeMigrationsPending {
    ForgeMigrationsPending {
        not_registered: not_registered
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
        not_applied: not_applied.to_vec(),
    }
}

async fn verify<M: MigratorTrait>(db: &DatabaseConnection) -> Option<ForgeMigrationsPending> {
    match verify_forge_migrations_applied::<M, _>(db).await {
        Ok(()) => None,
        Err(ForgeMigrationsError::Pending(pending)) => Some(pending),
        Err(error) => panic!("history read failed: {error}"),
    }
}

/// Fresh database: the list creates every table with every index, and the
/// startup check moves from "nothing applied" to clean.
async fn fresh_database(db: &DatabaseConnection) {
    reset(db).await;
    assert_eq!(
        verify::<ForgeOnly>(db).await,
        Some(pending(&[], &all_forge_names())),
        "no history table yet: every Forge entry is unapplied"
    );
    ForgeOnly::up(db, None).await.expect("forge migrations");
    assert_complete_schema(db).await;
    assert_eq!(verify::<ForgeOnly>(db).await, None);
    write_rows(db, "fresh").await;
    assert_rows(db, 1).await;
}

/// Partially applied history: the check names exactly the entries that have
/// not run yet, in list order.
async fn partially_applied(db: &DatabaseConnection) {
    reset(db).await;
    ForgeOnly::up(db, Some(3)).await.expect("first three");
    let names = all_forge_names();
    assert_eq!(
        verify::<ForgeOnly>(db).await,
        Some(pending(&[], &names[3..])),
    );
    ForgeOnly::up(db, None).await.expect("the rest");
    assert_eq!(verify::<ForgeOnly>(db).await, None);
}

/// A Migrator that never appended the list: every Forge entry is reported as
/// not registered (even when the tables exist).
async fn not_registered(db: &DatabaseConnection) {
    reset(db).await;
    ForgetsForge::up(db, None).await.expect("product only");
    let names = all_forge_names();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    assert_eq!(verify::<ForgetsForge>(db).await, Some(pending(&names, &[])));
}

/// Tables a product created under its own migration name with only some
/// indexes: the startup check requires the Forge entries to run, and running
/// them adds the missing indexes and keeps rows and product-only indexes.
async fn downstream_product(db: &DatabaseConnection) {
    reset(db).await;
    DownstreamProduct::up(db, Some(1))
        .await
        .expect("product migration");
    write_rows(db, "product").await;
    assert_eq!(
        verify::<DownstreamProduct>(db).await,
        Some(pending(&[], &all_forge_names())),
        "a product-created table does not stand in for the Forge entry"
    );
    DownstreamProduct::up(db, None)
        .await
        .expect("forge list appended");
    assert_complete_schema(db).await;
    assert!(
        SchemaManager::new(db)
            .has_index(AUDIT_LOGS_TABLE, "idx_audit_logs_entity")
            .await
            .expect("index check"),
        "product-only index kept"
    );
    assert_rows(db, 1).await;
    assert_eq!(verify::<DownstreamProduct>(db).await, None);
    write_rows(db, "after").await;
    assert_rows(db, 2).await;
}

/// Running every entry again, directly and through the Migrator, changes nothing.
async fn idempotent(db: &DatabaseConnection) {
    reset(db).await;
    ForgeOnly::up(db, None).await.expect("first run");
    write_rows(db, "once").await;
    let manager = SchemaManager::new(db);
    for _ in 0..2 {
        for migration in forge_migrations() {
            migration.up(&manager).await.expect("re-run is a no-op");
        }
    }
    ForgeOnly::up(db, None).await.expect("nothing pending");
    assert_complete_schema(db).await;
    assert_rows(db, 1).await;
}

/// Down keeps the tables, which may belong to a product migration, and their
/// rows; up again finds them.
async fn down_then_up(db: &DatabaseConnection) {
    reset(db).await;
    ForgeOnly::up(db, None).await.expect("up");
    write_rows(db, "kept").await;
    ForgeOnly::down(db, None).await.expect("down");
    assert_rows(db, 1).await;
    assert_eq!(
        verify::<ForgeOnly>(db).await,
        Some(pending(&[], &all_forge_names()))
    );
    ForgeOnly::up(db, None).await.expect("up again");
    assert_complete_schema(db).await;
    assert_rows(db, 1).await;
    assert_eq!(verify::<ForgeOnly>(db).await, None);
}

async fn run_all(db: &DatabaseConnection) {
    let names: Vec<String> = forge_migrations()
        .iter()
        .map(|migration| migration.name().to_owned())
        .collect();
    assert_eq!(names, all_forge_names(), "list order is a stable contract");
    fresh_database(db).await;
    partially_applied(db).await;
    not_registered(db).await;
    downstream_product(db).await;
    idempotent(db).await;
    down_then_up(db).await;
    reset(db).await;
}

#[tokio::test]
async fn sqlite_forge_tables() {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options).await.expect("sqlite");
    run_all(&db).await;
}

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("aster-forge-db-migration-tables"))
}

fn unique_name(prefix: &str) -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    format!(
        "{prefix}_{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

#[tokio::test]
async fn postgres_forge_tables() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let database = container
        .create_database(&unique_name("forge_tables"))
        .await;
    let db = Database::connect(database.url()).await.expect("postgres");
    run_all(&db).await;
    db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_forge_tables() {
    let container = MysqlTestContainer::start(test_suite()).await;
    let name = unique_name("forge_tables");
    container.remember_resource(&name);
    let root = Database::connect(container.root_url())
        .await
        .expect("mysql root");
    root.execute_unprepared(&format!("CREATE DATABASE `{name}`"))
        .await
        .expect("create database");
    let db = Database::connect(container.database_url(&name))
        .await
        .expect("mysql");
    run_all(&db).await;
    db.close().await.expect("close");
    root.execute_unprepared(&format!("DROP DATABASE IF EXISTS `{name}`"))
        .await
        .expect("drop database");
    root.close().await.expect("close root");
    container.forget_resource(&name);
}
