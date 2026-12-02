//! [`ForgeMigrator`] and [`run_product_migrations`] on every backend: Forge first in its own
//! history, the product after it under one lock, the history classification (empty, current,
//! unknown), a rerun, the startup check, concurrent starters, and a `PostgreSQL` schema other
//! than `public`. `SQLite` always runs; `PostgreSQL` and `MySQL` use the shared test services
//! (`MySQL` runs in CI).

mod common;

use aster_forge_db::RuntimeLeaseDbStore;
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeHistory, ForgeMigrationsError, ForgeMigrator, MigrationLockOptions,
    inspect_forge_history, run_product_migrations, verify_forge_migrations_applied,
};
use aster_forge_runtime::{RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseStore};
use chrono::Utc;
use common::TestDatabase;
use sea_orm_migration::async_trait::async_trait;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, Statement,
};

/// A product with one migration that relies on the Forge tables existing.
struct Product;

struct ProductTable;

impl MigrationName for ProductTable {
    fn name(&self) -> &'static str {
        "m20261202_000001_product_table"
    }
}

#[async_trait]
impl MigrationTrait for ProductTable {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Forge runs first: its tables are already there.
        if !manager.has_table("aster_forge_runtime_leases").await? {
            return Err(DbErr::Migration("the Forge tables are missing".to_owned()));
        }
        manager
            .create_table(
                Table::create()
                    .table(Alias::new("product_items"))
                    .if_not_exists()
                    .col(
                        ColumnDef::new(Alias::new("id"))
                            .big_integer()
                            .not_null()
                            .primary_key(),
                    )
                    .to_owned(),
            )
            .await
    }
}

impl MigratorTrait for Product {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(ProductTable)]
    }
}

fn lock() -> MigrationLockOptions {
    MigrationLockOptions::new("aster-forge-db-migration-test")
}

fn forge_names() -> Vec<String> {
    ForgeMigrator::migrations()
        .iter()
        .map(|migration| migration.name().to_owned())
        .collect()
}

async fn reset(db: &DatabaseConnection) {
    for table in [
        "product_items",
        "aster_forge_runtime_leases",
        "aster_forge_scheduled_tasks",
        "aster_forge_mail_outbox",
        "aster_forge_audit_logs",
        "aster_forge_system_config",
        FORGE_MIGRATION_TABLE,
        "seaql_migrations",
    ] {
        db.execute_unprepared(&format!("DROP TABLE IF EXISTS {table}"))
            .await
            .expect("drop table");
    }
}

async fn history(db: &DatabaseConnection, table: &str) -> Vec<String> {
    let mut names: Vec<String> = db
        .query_all_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT version FROM {table}"),
        ))
        .await
        .expect("history")
        .iter()
        .map(|row| row.try_get_by_index::<String>(0).expect("version"))
        .collect();
    names.sort();
    names
}

async fn acquire(db: &DatabaseConnection, owner: &str) -> RuntimeLeaseAcquire {
    let now = Utc::now();
    RuntimeLeaseDbStore::new(db.clone())
        .try_acquire(RuntimeLeaseClaim {
            lease_id: "forge.migration.test",
            owner_id: owner,
            now,
            expires_at: now + chrono::Duration::seconds(30),
        })
        .await
        .expect("acquire")
}

/// Empty history: everything runs, Forge first; then current with nothing pending.
async fn fresh_database(db: &DatabaseConnection) {
    reset(db).await;
    assert_eq!(
        inspect_forge_history(db).await.expect("inspect"),
        ForgeHistory::Empty
    );
    let error = verify_forge_migrations_applied(db)
        .await
        .expect_err("nothing applied yet");
    let ForgeMigrationsError::Pending(pending) = error else {
        panic!("unexpected error: {error}");
    };
    assert_eq!(pending.not_applied, forge_names());
    run_product_migrations::<Product>(db, &lock())
        .await
        .expect("migrate");
    let mut expected = forge_names();
    expected.sort();
    assert_eq!(history(db, FORGE_MIGRATION_TABLE).await, expected);
    assert_eq!(
        history(db, "seaql_migrations").await,
        vec!["m20261202_000001_product_table".to_owned()]
    );
    assert_eq!(
        inspect_forge_history(db).await.expect("inspect"),
        ForgeHistory::Current {
            pending: Vec::new()
        }
    );
    assert_eq!(
        acquire(db, "node-a").await,
        RuntimeLeaseAcquire::Acquired { generation: 1 },
        "the lease table has its final shape"
    );
    run_product_migrations::<Product>(db, &lock())
        .await
        .expect("a rerun is a no-op");
    assert_eq!(history(db, FORGE_MIGRATION_TABLE).await, expected);
}

/// A history with an entry this release does not know: refused before anything runs, with the
/// recovery advice. Every Forge entry is still pending, so a check moved after
/// `ForgeMigrator::up` would show up as created Forge tables or new history rows.
async fn unknown_history(db: &DatabaseConnection) {
    reset(db).await;
    db.execute_unprepared(&format!(
        "CREATE TABLE {FORGE_MIGRATION_TABLE} (version VARCHAR(255) NOT NULL PRIMARY KEY, \
         applied_at BIGINT NOT NULL)"
    ))
    .await
    .expect("history table only");
    db.execute_unprepared(&format!(
        "INSERT INTO {FORGE_MIGRATION_TABLE} (version, applied_at) \
         VALUES ('m20991231_000999_from_the_future', 0)"
    ))
    .await
    .expect("future entry");
    let error = run_product_migrations::<Product>(db, &lock())
        .await
        .expect_err("unknown history");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("unexpected error: {error}");
    };
    assert_eq!(unknown.unknown, ["m20991231_000999_from_the_future"]);
    let message = error.to_string();
    assert!(message.contains("restore a backup"), "{message}");
    assert!(message.contains("supported release line"), "{message}");
    for table in ["product_items", "aster_forge_runtime_leases"] {
        assert!(
            !SchemaManager::new(db)
                .has_table(table)
                .await
                .expect("table check"),
            "nothing ran: {table}"
        );
    }
    assert_eq!(
        history(db, FORGE_MIGRATION_TABLE).await,
        ["m20991231_000999_from_the_future"],
        "no Forge entry was recorded"
    );
    assert!(matches!(
        verify_forge_migrations_applied(db).await,
        Err(ForgeMigrationsError::UnknownHistory(_))
    ));
}

/// Two instances start at once: they serialize on the lock and both succeed.
async fn concurrent_starts(first: &DatabaseConnection, second: &DatabaseConnection) {
    reset(first).await;
    let lock = lock();
    let (one, two) = tokio::join!(
        run_product_migrations::<Product>(first, &lock),
        run_product_migrations::<Product>(second, &lock),
    );
    one.expect("first starter");
    two.expect("second starter");
    let mut expected = forge_names();
    expected.sort();
    assert_eq!(history(first, FORGE_MIGRATION_TABLE).await, expected);
    assert_eq!(history(first, "seaql_migrations").await.len(), 1);
}

async fn run_all(db: &DatabaseConnection, second: &DatabaseConnection) {
    fresh_database(db).await;
    unknown_history(db).await;
    concurrent_starts(db, second).await;
    reset(db).await;
}

#[tokio::test]
async fn sqlite_forge_migrator() {
    let directory = aster_forge_test::temp::TestTempDir::new("forge-migrator");
    let options = common::sqlite_options(&directory, "forge.db");
    let db = Database::connect(options.clone()).await.expect("sqlite");
    let second = Database::connect(options).await.expect("sqlite");
    run_all(&db, &second).await;
    second.close().await.expect("close");
    db.close().await.expect("close");
}

#[tokio::test]
async fn postgres_forge_migrator() {
    let database = TestDatabase::postgres("forge_migrator").await;
    let db = database.connect().await;
    let second = database.connect().await;
    run_all(&db, &second).await;
    second.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A connection whose `search_path` names another schema: both histories and every table land
/// in that schema, and only that schema verifies.
#[tokio::test]
async fn postgres_runs_and_verifies_in_the_configured_schema() {
    let database = TestDatabase::postgres("forge_schema_path").await;
    let public = database.connect().await;
    public
        .execute_unprepared("CREATE SCHEMA app")
        .await
        .expect("create schema");
    let mut options = ConnectOptions::new(database.url());
    options.set_schema_search_path("app");
    let app = Database::connect(options)
        .await
        .expect("postgres app schema");
    run_product_migrations::<Product>(&app, &lock())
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
    assert!(located("app.aster_forge_runtime_leases").await);
    assert!(located("app.aster_forge_migrations").await);
    assert!(located("app.seaql_migrations").await);
    assert!(!located("public.aster_forge_runtime_leases").await);
    assert!(!located("public.aster_forge_migrations").await);
    let error = verify_forge_migrations_applied(&public)
        .await
        .expect_err("nothing is applied in public");
    assert!(matches!(error, ForgeMigrationsError::Pending(_)), "{error}");
    app.close().await.expect("close");
    public.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_forge_migrator() {
    let database = TestDatabase::mysql("forge_migrator").await;
    let db = database.connect().await;
    let second = database.connect().await;
    run_all(&db, &second).await;
    second.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
