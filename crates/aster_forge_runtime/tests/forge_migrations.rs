//! `aster_forge_db_migration`'s [`run_product_migrations`] with this crate's set, a real Forge
//! table, on every backend: the Forge sets first in their own history, the product after it
//! under one lock, the history classification (empty, current, unknown, including a history
//! from before the domain-prefixed names), a rerun, the explicit sets (empty, order, a domain not
//! extended), the schema verification and its `ForgeReady`, step attribution of a failed product
//! migration, concurrent starters, a `PostgreSQL` schema other than `public`, and what a `SQLite`
//! start logs. `SQLite` always runs; `PostgreSQL` and `MySQL` use the shared test services
//! (`MySQL` runs in CI).
//!
//! The runner's suite lives here rather than in `aster_forge_db_migration`: this crate depends on
//! that one, and a dev-dependency back would be a cycle that a release of both crates cannot
//! publish (crates.io needs every versioned dependency, dev ones included, to exist first).

use aster_forge_db::ExecuteSql as _;

use aster_forge_db::SchemaGap;
use aster_forge_db::schema::{ForgeReady, ReverseDns, SchemaCheckError, TableSpec};
use aster_forge_db::schema::{ForgeStore, SchemaPreflight};
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeHistory, ForgeMigrationSet, ForgeMigrations,
    ForgeMigrationsAssemblyError, ForgeMigrationsError, MigrationLockOptions,
    inspect_forge_history, run_product_migrations, verify_forge_migrations_applied,
};
use aster_forge_logging::Level;
use aster_forge_logging::test_support::{CapturedEvent, CapturedLogs};
use aster_forge_runtime::{
    RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseDbStore, RuntimeLeaseStore,
};
use aster_forge_test::database::TestDatabase;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm_migration::async_trait::async_trait;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, Statement,
};

/// The suite whose shared containers these tests' databases live on.
fn suite() -> TestContainerSuite {
    TestContainerSuite::new("aster-forge-runtime-forge-migrations")
}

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
    ForgeMigrations::new().extend(aster_forge_runtime::migrations())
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

fn lock() -> MigrationLockOptions {
    MigrationLockOptions::new("aster-forge-runtime-forge-migrations-test")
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
        FORGE_MIGRATION_TABLE,
        "seaql_migrations",
    ] {
        db.execute_sql(&format!("DROP TABLE IF EXISTS {table}"))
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

async fn acquire(db: &DatabaseConnection) -> RuntimeLeaseAcquire {
    let ready = SchemaPreflight::new(
        db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .require::<RuntimeLeaseDbStore>()
    .run()
    .await
    .expect("preflight");
    RuntimeLeaseDbStore::connect(&ready)
        .expect("store")
        .try_acquire(RuntimeLeaseClaim {
            lease_id: &aster_forge_utils::reverse_dns::ReverseDns::new("forge.migration.test"),
            owner_id: &aster_forge_utils::id::RuntimeId::generate(),
            ttl: std::time::Duration::from_secs(30),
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
    run_product_migrations::<Product>(
        db,
        forge,
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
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
        names.contains(&"com.astercosm.forge.runtime/m20261204_000001_runtime_leases".to_owned())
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
        acquire(db).await,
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
    let runtime_first = || {
        ForgeMigrations::new()
            .extend(aster_forge_runtime::migrations())
            .extend(extra_set())
    };
    let extra_first = || {
        ForgeMigrations::new()
            .extend(extra_set())
            .extend(aster_forge_runtime::migrations())
    };
    let names = forge_names(db, &runtime_first()).await;
    assert_eq!(names.len(), 2, "{names:?}");
    assert_eq!(forge_names(db, &extra_first()).await, names);
    let ready = migrate(db, extra_first()).await;
    let mut expected = names;
    expected.sort();
    assert_eq!(history(db, FORGE_MIGRATION_TABLE).await, expected);
    assert_eq!(tables(&migrate(db, runtime_first()).await), tables(&ready));
}

/// No set and an empty set: nothing Forge runs, the ready set is empty, the product still runs.
async fn empty_sets(db: &DatabaseConnection) {
    reset(db).await;
    let ready = run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("nothing to run");
    assert_eq!(ready.tables(), []);
    let empty = ForgeMigrations::new().extend(ForgeMigrationSet::new(
        aster_forge_runtime::DOMAIN,
        Vec::new(),
    ));
    let ready = run_product_migrations::<NoProduct>(
        db,
        empty,
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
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
            .extend(aster_forge_runtime::migrations())
            .extend(aster_forge_runtime::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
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
    db.execute_sql(&format!(
        "CREATE TABLE {FORGE_MIGRATION_TABLE} (version VARCHAR(255) NOT NULL PRIMARY KEY, \
         applied_at BIGINT NOT NULL)"
    ))
    .await
    .expect("history table only");
    for entry in entries {
        db.execute_sql(&format!(
            "INSERT INTO {FORGE_MIGRATION_TABLE} (version, applied_at) VALUES ('{entry}', 0)"
        ))
        .await
        .expect("history entry");
    }
}

/// Refused before anything runs: no table created, no history row added.
async fn assert_refused_unchanged(db: &DatabaseConnection, recorded: &[&str]) {
    let error = run_product_migrations::<Product>(
        db,
        forge(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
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
        "m20261202_000102_mail_outbox",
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
    let error = run_product_migrations::<Product>(
        db,
        forge(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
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
    db.execute_sql("ALTER TABLE aster_forge_runtime_leases DROP COLUMN last_renewed_at")
        .await
        .expect("drop column");
    let error = run_product_migrations::<Product>(
        db,
        forge(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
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
    let error = run_product_migrations::<BrokenProduct>(
        db,
        forge(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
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
    // The migration's own message reaches the operator, and only through `operator_detail`.
    assert!(
        error
            .operator_detail()
            .to_string()
            .contains("the product migration fails"),
        "{}",
        error.operator_detail()
    );
    assert!(
        !format!("{error} {error:?}").contains("the product migration fails"),
        "{error:?}"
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
        run_product_migrations::<Product>(
            first,
            forge(),
            &lock,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock
            ))
        ),
        run_product_migrations::<Product>(
            second,
            forge(),
            &lock,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock
            ))
        ),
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
    run_all_on(TestDatabase::sqlite("forge-migrator")).await;
}

/// Every scenario on `database`, through two pools.
async fn run_all_on(database: TestDatabase) {
    let db = database.connect().await;
    let second = database.connect().await;
    run_all(&db, &second).await;
    second.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn postgres_forge_migrator() {
    run_all_on(TestDatabase::postgres(&suite(), "forge_migrator").await).await;
}

/// A connection whose `search_path` names another schema: both histories and every table land
/// in that schema, and only that schema verifies.
#[tokio::test]
async fn postgres_runs_and_verifies_in_the_configured_schema() {
    let database = TestDatabase::postgres(&suite(), "forge_schema_path").await;
    let public = database.connect().await;
    public
        .execute_sql("CREATE SCHEMA app")
        .await
        .expect("create schema");
    let mut options = ConnectOptions::new(database.url());
    options.set_schema_search_path("app");
    let app = Database::connect(options)
        .await
        .expect("postgres app schema");
    let ready = run_product_migrations::<Product>(
        &app,
        forge(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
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
    run_all_on(TestDatabase::mysql(&suite(), "forge_migrator").await).await;
}

/// A product start: open the writer, migrate, attach the reader.
async fn start(config: &aster_forge_db::DatabaseConfig) -> aster_forge_db::DbHandles {
    let mut handles = aster_forge_db::Database::connect(config)
        .open()
        .await
        .expect("open");
    run_product_migrations::<Product>(
        handles.writer(),
        forge(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");
    handles.attach_reader().await.expect("attach the reader");
    handles
}

/// The spans around an event, outermost first: `name{field=value ...}`.
fn scope(event: &CapturedEvent) -> Vec<String> {
    event
        .spans
        .iter()
        .map(|span| {
            let fields: Vec<String> = span
                .fields
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect();
            format!("{}{{{}}}", span.name, fields.join(" "))
        })
        .collect()
}

/// At the default level a start logs one Forge INFO line per pool, and nothing else when no
/// migration is pending. sea-orm-migration's own INFO lines are framed by the `migrator` span,
/// which tells the Forge history from the product's.
#[tokio::test]
async fn a_sqlite_start_logs_one_info_line_per_pool() {
    let database = aster_forge_test::temp::SqliteTestDatabase::new("startup-logs");
    let config = aster_forge_db::DatabaseConfig {
        url: database.url().to_owned().into(),
        pool_size: 2,
        retry_count: 0,
    };

    // The first start applies every migration.
    let logs = CapturedLogs::new();
    let handles = logs.capture_future(start(&config)).await;
    handles.close().await.expect("close");
    let text = logs.text();
    let migrators: Vec<Vec<String>> = logs
        .events()
        .iter()
        .filter(|event| event.message == "Applying all pending migrations")
        .map(scope)
        .collect();
    let forge_entries = logs
        .events()
        .iter()
        .filter(|event| {
            event
                .message
                .starts_with("Applying migration 'com.astercosm.forge.")
        })
        .count();
    assert!(forge_entries > 0, "{text}");
    let migrations =
        "migrations{backend=sqlite namespace=aster-forge-runtime-forge-migrations-test}";
    let lock = "migration_lock{backend=sqlite namespace=aster-forge-runtime-forge-migrations-test}";
    assert_eq!(
        migrators,
        [
            vec![
                migrations.to_owned(),
                lock.to_owned(),
                format!("migrator{{migrator=forge pending={forge_entries}}}"),
            ],
            vec![
                migrations.to_owned(),
                lock.to_owned(),
                "migrator{migrator=product pending=1}".to_owned(),
            ],
        ],
        "{text}"
    );
    let applied = logs
        .events()
        .into_iter()
        .find(|event| event.message == "forge migrations applied")
        .unwrap_or_else(|| panic!("{text}"));
    assert_eq!(
        applied.level,
        Level::Info,
        "applied migrations are INFO: {text}"
    );

    // The next start has nothing to apply.
    let logs = CapturedLogs::new();
    let handles = logs.capture_future(start(&config)).await;
    handles.close().await.expect("close");
    let text = logs.text();
    let forge_info: Vec<(String, Option<String>)> = logs
        .events()
        .iter()
        .filter(|event| event.level <= Level::Info && event.target.starts_with("aster_forge"))
        .map(|event| {
            (
                event.message.clone(),
                event.field("role").map(str::to_owned),
            )
        })
        .collect();
    assert_eq!(
        forge_info,
        [
            ("database connected".to_owned(), Some("writer".to_owned())),
            ("database connected".to_owned(), Some("reader".to_owned())),
        ],
        "{text}"
    );
    for event in logs.events() {
        if event.target.starts_with("sea_orm_migration") && event.level == Level::Info {
            assert!(
                event.spans.iter().any(|span| span.name == "migrator"),
                "sea-orm-migration line outside a migrator span: {text}"
            );
        }
    }
}
