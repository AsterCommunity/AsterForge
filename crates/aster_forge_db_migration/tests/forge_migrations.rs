//! [`run_product_migrations`] on every backend: the Forge sets first in their own history, the
//! product after it under one lock, the history classification (empty, current, unknown,
//! including a history from before the domain-prefixed names), a rerun, the explicit sets
//! (empty, order, a domain not extended), the schema verification and its `ForgeReady`, step
//! attribution of a failed product migration, concurrent starters, and a `PostgreSQL` schema
//! other than `public`. `SQLite` always runs; `PostgreSQL` and `MySQL` use the shared test services
//! (`MySQL` runs in CI).

mod common;

use aster_forge_db::RuntimeLeaseDbStore;
use aster_forge_db::SchemaGap;
use aster_forge_db::schema::{ForgeReady, ReverseDns, SchemaCheckError, TableSpec};
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeHistory, ForgeMigrationSet, ForgeMigrations,
    ForgeMigrationsAssemblyError, ForgeMigrationsError, MigrationLockOptions,
    inspect_forge_history, run_product_migrations, runtime_lease_migrations,
    verify_forge_migrations_applied,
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

/// A product without migrations.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// A product whose migration fails.
struct BrokenProduct;

struct Broken;

impl MigrationName for Broken {
    fn name(&self) -> &'static str {
        "m20261202_000002_broken"
    }
}

#[async_trait]
impl MigrationTrait for Broken {
    async fn up(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration("the product migration fails".to_owned()))
    }
}

impl MigratorTrait for BrokenProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(Broken)]
    }
}

/// Every set of this build, in one `extend` order.
fn forge() -> ForgeMigrations {
    let forge = ForgeMigrations::new().extend(runtime_lease_migrations());
    #[cfg(feature = "scheduled-task")]
    let forge = forge.extend(aster_forge_db_migration::scheduled_task_migrations());
    #[cfg(any(feature = "mail-outbox", feature = "mail-outbox-native-tls"))]
    let forge = forge.extend(aster_forge_db_migration::mail_outbox_migrations());
    #[cfg(feature = "audit-log")]
    let forge = forge.extend(aster_forge_db_migration::audit_log_migrations());
    #[cfg(feature = "system-config")]
    let forge = forge.extend(aster_forge_db_migration::system_config_migrations());
    forge
}

/// A test domain with one entry that creates `forge_test_extra`.
fn extra_set() -> ForgeMigrationSet {
    ForgeMigrationSet::new(ReverseDns::new("com.example.extra"), Vec::new()).entry(ExtraTable)
}

struct ExtraTable;

impl MigrationName for ExtraTable {
    fn name(&self) -> &'static str {
        "m20261203_000001_extra"
    }
}

#[async_trait]
impl MigrationTrait for ExtraTable {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(Alias::new("forge_test_extra"))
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

/// The same sets, extended in the reverse order.
fn forge_reversed() -> ForgeMigrations {
    let forge = ForgeMigrations::new();
    #[cfg(feature = "system-config")]
    let forge = forge.extend(aster_forge_db_migration::system_config_migrations());
    #[cfg(feature = "audit-log")]
    let forge = forge.extend(aster_forge_db_migration::audit_log_migrations());
    #[cfg(any(feature = "mail-outbox", feature = "mail-outbox-native-tls"))]
    let forge = forge.extend(aster_forge_db_migration::mail_outbox_migrations());
    #[cfg(feature = "scheduled-task")]
    let forge = forge.extend(aster_forge_db_migration::scheduled_task_migrations());
    forge.extend(runtime_lease_migrations())
}

fn lock() -> MigrationLockOptions {
    MigrationLockOptions::new("aster-forge-db-migration-test")
}

/// The recorded names of every entry of `forge`, in run order (all of them are pending on an
/// empty database).
async fn forge_names(db: &DatabaseConnection, forge: &ForgeMigrations) -> Vec<String> {
    match verify_forge_migrations_applied(db, forge).await {
        Err(ForgeMigrationsError::Pending(pending)) => pending.not_applied,
        other => panic!("an empty history has every entry pending: {other:?}"),
    }
}

async fn reset(db: &DatabaseConnection) {
    for table in [
        "product_items",
        "forge_test_extra",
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

fn tables(ready: &ForgeReady) -> Vec<&'static str> {
    let mut tables: Vec<&'static str> = ready.tables().iter().map(TableSpec::table).collect();
    tables.sort_unstable();
    tables
}

async fn migrate(db: &DatabaseConnection, forge: ForgeMigrations) -> ForgeReady {
    run_product_migrations::<Product>(db, forge, &lock())
        .await
        .expect("migrate")
}

/// Empty history: everything runs, Forge first, and the ready set lists every extended table;
/// then current with nothing pending, and a rerun is a no-op.
async fn fresh_database(db: &DatabaseConnection) {
    reset(db).await;
    assert_eq!(
        inspect_forge_history(db, &forge()).await.expect("inspect"),
        ForgeHistory::Empty
    );
    let names = forge_names(db, &forge()).await;
    assert!(
        names
            .iter()
            .all(|name| name.starts_with("com.astercosm.forge.")),
        "{names:?}"
    );
    assert!(
        names.contains(&"com.astercosm.forge.runtime/m20261202_000100_runtime_leases".to_owned())
    );
    let ready = migrate(db, forge()).await;
    let mut expected = names.clone();
    expected.sort();
    assert_eq!(history(db, FORGE_MIGRATION_TABLE).await, expected);
    assert_eq!(
        history(db, "seaql_migrations").await,
        vec!["m20261202_000001_product_table".to_owned()]
    );
    assert_eq!(tables(&ready).len(), names.len(), "one table per set");
    assert!(tables(&ready).contains(&"aster_forge_runtime_leases"));
    assert_eq!(
        inspect_forge_history(db, &forge()).await.expect("inspect"),
        ForgeHistory::Current {
            pending: Vec::new()
        }
    );
    assert_eq!(
        acquire(db, "node-a").await,
        RuntimeLeaseAcquire::Acquired { generation: 1 },
        "the lease table has its final shape"
    );
    let again = migrate(db, forge()).await;
    assert_eq!(history(db, FORGE_MIGRATION_TABLE).await, expected);
    assert_eq!(tables(&again), tables(&ready), "a rerun is a no-op");
}

/// The order of `extend` calls changes neither what runs nor what is recorded.
async fn extend_order_does_not_matter(db: &DatabaseConnection) {
    reset(db).await;
    let names = forge_names(db, &forge()).await;
    assert_eq!(forge_names(db, &forge_reversed()).await, names);
    let ready = migrate(db, forge_reversed()).await;
    let mut expected = names;
    expected.sort();
    assert_eq!(history(db, FORGE_MIGRATION_TABLE).await, expected);
    assert_eq!(tables(&migrate(db, forge()).await), tables(&ready));
}

/// No set and an empty set: nothing Forge runs, the ready set is empty, the product still runs.
async fn empty_sets(db: &DatabaseConnection) {
    reset(db).await;
    let ready = run_product_migrations::<NoProduct>(db, ForgeMigrations::new(), &lock())
        .await
        .expect("nothing to run");
    assert_eq!(ready.tables(), []);
    let empty = ForgeMigrations::new().extend(ForgeMigrationSet::new(
        aster_forge_db::schema::runtime_leases::DOMAIN,
        Vec::new(),
    ));
    let ready = run_product_migrations::<NoProduct>(db, empty, &lock())
        .await
        .expect("an empty set");
    assert_eq!(ready.tables(), []);
    assert_eq!(
        history(db, FORGE_MIGRATION_TABLE).await,
        Vec::<String>::new(),
        "no Forge entry was recorded"
    );
}

/// A domain extended twice fails before any database access: not even the history table is
/// created.
async fn duplicate_domain(db: &DatabaseConnection) {
    reset(db).await;
    let error = run_product_migrations::<Product>(
        db,
        ForgeMigrations::new()
            .extend(runtime_lease_migrations())
            .extend(runtime_lease_migrations()),
        &lock(),
    )
    .await
    .expect_err("runtime twice");
    assert!(
        matches!(
            &error,
            ForgeMigrationsError::Assembly(ForgeMigrationsAssemblyError::DuplicateDomain(domain))
                if domain.as_str() == "com.astercosm.forge.runtime"
        ),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .starts_with("assembling the Forge migration sets failed"),
        "{error}"
    );
    assert!(
        !SchemaManager::new(db)
            .has_table(FORGE_MIGRATION_TABLE)
            .await
            .expect("table check")
    );
}

/// Writes a Forge history holding exactly `entries`, and nothing else.
async fn history_only(db: &DatabaseConnection, entries: &[&str]) {
    reset(db).await;
    db.execute_unprepared(&format!(
        "CREATE TABLE {FORGE_MIGRATION_TABLE} (version VARCHAR(255) NOT NULL PRIMARY KEY, \
         applied_at BIGINT NOT NULL)"
    ))
    .await
    .expect("history table only");
    for entry in entries {
        db.execute_unprepared(&format!(
            "INSERT INTO {FORGE_MIGRATION_TABLE} (version, applied_at) VALUES ('{entry}', 0)"
        ))
        .await
        .expect("history entry");
    }
}

/// Refused before anything runs: no table created, no history row added.
async fn assert_refused_unchanged(db: &DatabaseConnection, recorded: &[&str]) {
    let error = run_product_migrations::<Product>(db, forge(), &lock())
        .await
        .expect_err("unknown history");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("unexpected error: {error}");
    };
    let mut expected: Vec<String> = recorded.iter().map(|entry| (*entry).to_owned()).collect();
    expected.sort();
    assert_eq!(unknown.unknown, expected);
    let message = error.to_string();
    assert!(
        message.starts_with("inspecting the Forge migration history"),
        "{message}"
    );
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
        expected,
        "no Forge entry was recorded"
    );
    assert!(matches!(
        verify_forge_migrations_applied(db, &forge()).await,
        Err(ForgeMigrationsError::UnknownHistory(_))
    ));
}

/// A history with an entry from the future, and one from before the domain-prefixed names
/// (unreleased, so it is not migrated: it is refused like any unknown history).
async fn unknown_history(db: &DatabaseConnection) {
    history_only(db, &["m20991231_000999_from_the_future"]).await;
    assert_refused_unchanged(db, &["m20991231_000999_from_the_future"]).await;
    let unprefixed = [
        "m20261202_000100_runtime_leases",
        "m20261202_000103_audit_logs",
    ];
    history_only(db, &unprefixed).await;
    assert_refused_unchanged(db, &unprefixed).await;
}

/// A domain that ran before but is no longer extended is unknown history; extending it again
/// is current.
async fn a_dropped_domain_is_unknown_history(db: &DatabaseConnection) {
    reset(db).await;
    migrate(db, forge().extend(extra_set())).await;
    assert!(
        history(db, FORGE_MIGRATION_TABLE)
            .await
            .contains(&"com.example.extra/m20261203_000001_extra".to_owned())
    );
    let error = run_product_migrations::<Product>(db, forge(), &lock())
        .await
        .expect_err("extra is recorded but not extended");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("unexpected error: {error}");
    };
    assert_eq!(
        unknown.unknown,
        ["com.example.extra/m20261203_000001_extra"]
    );
    assert!(
        error.to_string().contains("extend the missing domain"),
        "{error}"
    );
    migrate(db, forge().extend(extra_set())).await;
}

/// A column dropped after the migrations ran is a schema gap, reported by the verification step.
async fn a_dropped_column_is_a_gap(db: &DatabaseConnection) {
    reset(db).await;
    migrate(db, forge()).await;
    db.execute_unprepared("ALTER TABLE aster_forge_runtime_leases DROP COLUMN last_renewed_at")
        .await
        .expect("drop column");
    let error = run_product_migrations::<Product>(db, forge(), &lock())
        .await
        .expect_err("a column is missing");
    let ForgeMigrationsError::Schema(SchemaCheckError::SchemaOutdated(outdated)) = &error else {
        panic!("unexpected error: {error}");
    };
    assert_eq!(
        outdated.gaps(),
        [SchemaGap::Columns {
            table: "aster_forge_runtime_leases",
            columns: vec!["last_renewed_at"],
        }]
    );
    assert!(
        error
            .to_string()
            .starts_with("verifying the Forge schema failed"),
        "{error}"
    );
}

/// A failing product migration is attributed to its step. With one outer transaction (`SQLite`,
/// `PostgreSQL` by default) the Forge entries of the same run roll back with it; `MySQL` keeps them.
async fn a_failed_product_migration_names_its_step(db: &DatabaseConnection) {
    reset(db).await;
    let error = run_product_migrations::<BrokenProduct>(db, forge(), &lock())
        .await
        .expect_err("the product migration fails");
    assert!(
        matches!(error, ForgeMigrationsError::ProductMigrations(_)),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .starts_with("running the product migrations failed"),
        "{error}"
    );
    if db.get_database_backend() != DatabaseBackend::MySql {
        assert!(
            !SchemaManager::new(db)
                .has_table("aster_forge_runtime_leases")
                .await
                .expect("table check"),
            "rolled back"
        );
    }
}

/// Two instances start at once: they serialize on the lock and both succeed.
async fn concurrent_starts(first: &DatabaseConnection, second: &DatabaseConnection) {
    reset(first).await;
    let lock = lock();
    let (one, two) = tokio::join!(
        run_product_migrations::<Product>(first, forge(), &lock),
        run_product_migrations::<Product>(second, forge_reversed(), &lock),
    );
    let one = one.expect("first starter");
    let two = two.expect("second starter");
    assert_eq!(tables(&one), tables(&two));
    assert_eq!(
        history(first, FORGE_MIGRATION_TABLE).await.len(),
        one.tables().len()
    );
    assert_eq!(history(first, "seaql_migrations").await.len(), 1);
}

async fn run_all(db: &DatabaseConnection, second: &DatabaseConnection) {
    fresh_database(db).await;
    extend_order_does_not_matter(db).await;
    empty_sets(db).await;
    duplicate_domain(db).await;
    unknown_history(db).await;
    a_dropped_domain_is_unknown_history(db).await;
    a_dropped_column_is_a_gap(db).await;
    a_failed_product_migration_names_its_step(db).await;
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
    let ready = run_product_migrations::<Product>(&app, forge(), &lock())
        .await
        .expect("migrate and verify in schema app");
    assert!(tables(&ready).contains(&"aster_forge_runtime_leases"));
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
    let error = verify_forge_migrations_applied(&public, &forge())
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
