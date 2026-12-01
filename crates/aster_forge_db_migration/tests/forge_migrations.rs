//! `forge_migrations()` against every backend: fresh databases, the original
//! `runtime_leases` shape with rows, repeated runs, down/up, a product
//! Migrator that created the table under its own name, and the lease store's
//! startup schema check. `SQLite` always runs; `PostgreSQL` and `MySQL` use
//! test containers (`MySQL` runs in CI).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use aster_forge_db::runtime_lease::{
    FORGE_RUNTIME_LEASE_GENERATION_MIGRATION, FORGE_RUNTIME_LEASES_MIGRATION, RuntimeLeaseDbStore,
    RuntimeLeaseStoreError, create_runtime_leases_table,
};
use aster_forge_db_migration::{
    ForgeMigrationsError, MigrationLockOptions, forge_migrations, run_product_migrations,
    verify_forge_migrations_applied,
};
use aster_forge_runtime::{RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseStore};
use aster_forge_test::mysql::MysqlTestContainer;
use aster_forge_test::postgres::PostgresTestContainer;
use aster_forge_test::suite::TestContainerSuite;
use chrono::Utc;
use sea_orm_migration::async_trait::async_trait;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, Statement,
};

const LEASE: &str = "forge.migration.test";

/// A product that only registers Forge's list.
struct ForgeOnly;

impl MigratorTrait for ForgeOnly {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        forge_migrations()
    }
}

/// A product that created `runtime_leases` under its own migration name
/// (like `AsterYggdrasil`'s `m20260626_000001_runtime_leases`), then appends
/// Forge's list.
struct DownstreamProduct;

struct ProductRuntimeLeases;

impl MigrationName for ProductRuntimeLeases {
    fn name(&self) -> &'static str {
        "m20260626_000001_runtime_leases"
    }
}

#[async_trait]
impl MigrationTrait for ProductRuntimeLeases {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(create_runtime_leases_table(manager.get_database_backend()))
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(aster_forge_db::drop_runtime_leases_table())
            .await
    }
}

impl MigratorTrait for DownstreamProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        let mut migrations: Vec<Box<dyn MigrationTrait>> = vec![Box::new(ProductRuntimeLeases)];
        migrations.extend(forge_migrations());
        migrations
    }
}

/// A product that forgot to append Forge's list.
struct ForgetsForge;

impl MigratorTrait for ForgetsForge {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(ProductRuntimeLeases)]
    }
}

/// Names of `forge_migrations()` as the history lists them (sorted). With the
/// table features enabled the list also carries the table groups.
fn forge_history() -> Vec<String> {
    let mut names: Vec<String> = forge_migrations()
        .iter()
        .map(|migration| migration.name().to_owned())
        .collect();
    names.sort();
    names
}

async fn reset(db: &DatabaseConnection) {
    for table in [
        "runtime_leases",
        "scheduled_tasks",
        "mail_outbox",
        "audit_logs",
        "system_config",
        "seaql_migrations",
    ] {
        db.execute_unprepared(&format!("DROP TABLE IF EXISTS {table}"))
            .await
            .expect("drop table");
    }
}

async fn scalar(db: &DatabaseConnection, sql: &str) -> i64 {
    db.query_one_raw(Statement::from_string(db.get_database_backend(), sql))
        .await
        .expect("scalar query")
        .expect("scalar row")
        .try_get_by_index::<i64>(0)
        .expect("scalar value")
}

async fn has_generation(db: &DatabaseConnection) -> bool {
    SchemaManager::new(db)
        .has_column("runtime_leases", "generation")
        .await
        .expect("column check")
}

async fn applied(db: &DatabaseConnection) -> Vec<String> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        "SELECT version FROM seaql_migrations ORDER BY version",
    ))
    .await
    .expect("migration history")
    .iter()
    .map(|row| row.try_get_by_index::<String>(0).expect("version"))
    .collect()
}

async fn acquire(db: &DatabaseConnection, owner: &str) -> RuntimeLeaseAcquire {
    let now = Utc::now();
    RuntimeLeaseDbStore::new(db.clone())
        .try_acquire(RuntimeLeaseClaim {
            lease_id: LEASE,
            owner_id: owner,
            now,
            expires_at: now + chrono::Duration::seconds(30),
        })
        .await
        .expect("acquire")
}

async fn insert_old_rows(db: &DatabaseConnection) {
    // Expired rows written by an old binary, before the generation column, in
    // the timestamp format each backend's column stores.
    let at = match db.get_database_backend() {
        DatabaseBackend::Sqlite => "2000-01-01T00:00:00+00:00",
        DatabaseBackend::Postgres => "2000-01-01 00:00:00+00",
        _ => "2000-01-01 00:00:00",
    };
    for (lease, owner) in [(LEASE, "old-node"), ("forge.other", "old-node")] {
        db.execute_unprepared(&format!(
            "INSERT INTO runtime_leases (lease_id, owner_id, expires_at, last_renewed_at, \
             created_at, updated_at) VALUES ('{lease}', '{owner}', '{at}', '{at}', '{at}', '{at}')"
        ))
        .await
        .expect("old row");
    }
}

/// Fresh database: the list creates the complete table and the store works.
async fn fresh_database(db: &DatabaseConnection) {
    reset(db).await;
    let check = RuntimeLeaseDbStore::new(db.clone()).verify_schema().await;
    assert!(
        matches!(
            check,
            Err(RuntimeLeaseStoreError::SchemaOutdated {
                migration: FORGE_RUNTIME_LEASES_MIGRATION,
                ..
            })
        ),
        "{check:?}"
    );
    ForgeOnly::up(db, None).await.expect("forge migrations");
    assert!(has_generation(db).await);
    assert_eq!(applied(db).await, forge_history());
    RuntimeLeaseDbStore::new(db.clone())
        .verify_schema()
        .await
        .expect("schema check passes");
    assert_eq!(
        acquire(db, "node-a").await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
}

/// The original shape with rows: the store refuses it, the migration keeps
/// the rows at generation 0 and the next acquisition moves to 1.
async fn old_shape_with_rows(db: &DatabaseConnection) {
    reset(db).await;
    db.execute(&create_runtime_leases_table(db.get_database_backend()))
        .await
        .expect("old shape");
    insert_old_rows(db).await;
    let check = RuntimeLeaseDbStore::new(db.clone()).verify_schema().await;
    assert!(
        matches!(
            check,
            Err(RuntimeLeaseStoreError::SchemaOutdated {
                missing: "column `runtime_leases.generation`",
                migration: FORGE_RUNTIME_LEASE_GENERATION_MIGRATION,
            })
        ),
        "{check:?}"
    );

    ForgeOnly::up(db, None).await.expect("forge migrations");
    assert_eq!(
        scalar(
            db,
            "SELECT COUNT(*) FROM runtime_leases WHERE generation = 0"
        )
        .await,
        2,
        "existing rows keep their data at generation 0"
    );
    assert_eq!(
        acquire(db, "node-a").await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
}

/// Running every migration again, directly and through the Migrator, changes nothing.
async fn idempotent(db: &DatabaseConnection) {
    reset(db).await;
    ForgeOnly::up(db, None).await.expect("first run");
    acquire(db, "node-a").await;
    let manager = SchemaManager::new(db);
    for _ in 0..2 {
        for migration in forge_migrations() {
            migration.up(&manager).await.expect("re-run is a no-op");
        }
    }
    ForgeOnly::up(db, None).await.expect("nothing pending");
    assert_eq!(applied(db).await, forge_history());
    assert_eq!(
        scalar(db, "SELECT generation FROM runtime_leases").await,
        1,
        "re-running does not touch rows"
    );
}

/// Down drops the column and keeps the table and rows; up restores the column.
async fn down_then_up(db: &DatabaseConnection) {
    reset(db).await;
    ForgeOnly::up(db, None).await.expect("up");
    acquire(db, "node-a").await;
    ForgeOnly::down(db, None).await.expect("down");
    assert_eq!(applied(db).await, Vec::<String>::new());
    assert!(!has_generation(db).await);
    assert_eq!(
        scalar(db, "SELECT COUNT(*) FROM runtime_leases").await,
        1,
        "the table may belong to a product migration and stays"
    );
    // Down is idempotent too.
    let manager = SchemaManager::new(db);
    for migration in forge_migrations().iter().rev() {
        migration.down(&manager).await.expect("repeat down");
    }
    ForgeOnly::up(db, None).await.expect("up again");
    assert!(has_generation(db).await);
    assert_eq!(scalar(db, "SELECT generation FROM runtime_leases").await, 0);
}

/// A product Migrator that created the table under its own name, with rows,
/// then appends `forge_migrations()`.
async fn downstream_product(db: &DatabaseConnection) {
    reset(db).await;
    DownstreamProduct::up(db, Some(1))
        .await
        .expect("product migration");
    insert_old_rows(db).await;
    DownstreamProduct::up(db, None)
        .await
        .expect("forge list appended");
    let mut history = forge_history();
    history.push("m20260626_000001_runtime_leases".to_owned());
    history.sort();
    assert_eq!(applied(db).await, history);
    assert_eq!(
        scalar(
            db,
            "SELECT COUNT(*) FROM runtime_leases WHERE generation = 0"
        )
        .await,
        2
    );
    assert_eq!(
        acquire(db, "node-a").await,
        RuntimeLeaseAcquire::Acquired { generation: 1 }
    );
    // A fresh database of the same product runs both creators; the Forge one is a no-op.
    reset(db).await;
    DownstreamProduct::up(db, None)
        .await
        .expect("fresh product");
    assert!(has_generation(db).await);
}

/// The one startup call: migrates under the lock and verifies, and a
/// Migrator without the Forge list fails with the unregistered names.
async fn product_startup(db: &DatabaseConnection) {
    reset(db).await;
    let lock = MigrationLockOptions::new("aster-forge-db-migration-test");
    run_product_migrations::<DownstreamProduct>(db, &lock)
        .await
        .expect("migrate and verify");
    run_product_migrations::<DownstreamProduct>(db, &lock)
        .await
        .expect("second start is a no-op");
    reset(db).await;
    let error = run_product_migrations::<ForgetsForge>(db, &lock)
        .await
        .expect_err("Forge list not appended");
    let ForgeMigrationsError::Pending(pending) = error else {
        panic!("unexpected error: {error}");
    };
    let mut not_registered = pending.not_registered;
    not_registered.sort();
    assert_eq!(not_registered, forge_history());
    assert_eq!(pending.not_applied, Vec::<String>::new());
}

async fn run_all(db: &DatabaseConnection) {
    fresh_database(db).await;
    old_shape_with_rows(db).await;
    idempotent(db).await;
    down_then_up(db).await;
    downstream_product(db).await;
    product_startup(db).await;
}

#[tokio::test]
async fn sqlite_forge_migrations() {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options).await.expect("sqlite");
    run_all(&db).await;
}

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("aster-forge-db-migration-forge"))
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
async fn postgres_forge_migrations() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let database = container
        .create_database(&unique_name("forge_migrations"))
        .await;
    let db = Database::connect(database.url()).await.expect("postgres");
    run_all(&db).await;
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A connection whose `search_path` names another schema: the locked runner and the
/// verification both use it, so the migrations land in that schema and only that schema
/// verifies.
#[tokio::test]
async fn postgres_runs_and_verifies_in_the_configured_schema() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let database = container
        .create_database(&unique_name("forge_schema"))
        .await;
    let public = Database::connect(database.url()).await.expect("postgres");
    public
        .execute_unprepared("CREATE SCHEMA app")
        .await
        .expect("create schema");
    let mut options = ConnectOptions::new(database.url());
    options.set_schema_search_path("app");
    let app = Database::connect(options)
        .await
        .expect("postgres app schema");
    let lock = MigrationLockOptions::new("aster-forge-db-migration-schema-test");
    run_product_migrations::<ForgeOnly>(&app, &lock)
        .await
        .expect("migrate and verify in schema app");
    let located = |relation: &'static str| {
        let public = public.clone();
        async move {
            public
                .query_one_raw(Statement::from_string(
                    DatabaseBackend::Postgres,
                    format!("SELECT to_regclass('{relation}') IS NOT NULL"),
                ))
                .await
                .expect("to_regclass")
                .expect("row")
                .try_get_by_index::<bool>(0)
                .expect("bool")
        }
    };
    assert!(located("app.runtime_leases").await);
    assert!(located("app.seaql_migrations").await);
    assert!(!located("public.runtime_leases").await);
    assert!(!located("public.seaql_migrations").await);
    let error = verify_forge_migrations_applied::<ForgeOnly, _>(&public)
        .await
        .expect_err("nothing is applied in public");
    assert!(matches!(error, ForgeMigrationsError::Pending(_)), "{error}");
    app.close().await.expect("close");
    public.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_forge_migrations() {
    let container = MysqlTestContainer::start(test_suite()).await;
    // Process-scoped resource with a unique name: a failed run leaves nothing a
    // rerun collides with, and the container reaps it.
    let name = unique_name("forge_migrations");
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
