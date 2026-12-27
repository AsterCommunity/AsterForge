//! The product's upgrade preflight (#874), on `SQLite`, `PostgreSQL` and `MySQL` (the last two need
//! `database-container-tests`): `run_product_migrations` calls it under the migration lock after
//! both histories are classified and before the first Forge entry, with the product migrations
//! the run applies. A refusal leaves every table's schema and rows as they were, creates no Forge
//! table and records no history row, on every backend (on `MySQL`, whose DDL commits statement by
//! statement, only because nothing ran). The refused rows reach only the operator detail. A run
//! that applies no product migration does not call it, and
//! `testing::run_product_migrations_until` passes it only the migrations its run applies.
//!
//! `PreflightConnection` offers no way to write besides the text of a statement. A product's
//! statement that writes is found as `a_refusal_changes_nothing` finds one here: by comparing the
//! database's contents before and after a refused run.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::clock::Clock;
use aster_forge_db::schema::TableSpec;
use aster_forge_db_migration::testing::{
    MigrateUntilError, ProductMigrationStop, SchemaCapture, capture_schema,
    run_product_migrations_until,
};
use aster_forge_db_migration::{
    CreateForgeTable, FORGE_MIGRATION_TABLE, ForgeMigrationSet, ForgeMigrations,
    ForgeMigrationsError, ForgeMigrationsErrorKind, ForgeTableName, MigrationLockOptions,
    PendingProductMigrations, PreflightConnection, PreflightError, PreflightFuture,
    PreflightRefusal, ProductContext, RefusalReport, RefusedCheck, ddl, run_product_migrations,
};
use aster_forge_test::database::TestDatabase;
#[cfg(feature = "database-container-tests")]
use aster_forge_test::suite::TestContainerSuite;
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{DatabaseBackend, DatabaseConnection, QueryResult, Statement};

/// The suite whose shared containers these tests' databases live on.
#[cfg(feature = "database-container-tests")]
const SUITE: &str = "aster-forge-db-migration-preflight";

const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.test.preflight");
const FORGE_TABLE: &str = "aster_forge_preflight_probe";

mod probe {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_preflight_probe")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

fn create_probe(_: sea_orm::DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(FORGE_TABLE))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new("id"))
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .to_owned()
}

/// One Forge entry, pending in every scenario's upgrade: a refused run shows it did not run.
fn forge() -> ForgeMigrations {
    ForgeMigrations::new().extend(
        ForgeMigrationSet::new(DOMAIN, vec![TableSpec::of::<probe::Entity>()]).entry(
            CreateForgeTable::new(
                "m20270101_000001_preflight_probe",
                ForgeTableName::new(FORGE_TABLE),
                create_probe,
                &[],
            ),
        ),
    )
}

fn clock() -> Clock {
    Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock))
}

fn options() -> MigrationLockOptions {
    MigrationLockOptions::new("preflight-test")
}

/// The release before the upgrade creates `items`; the upgrade reshapes it (the migration the
/// preflight guards) and adds a table.
const CREATE_ITEMS: &str = "m20260101_000001_create_items";
const RESHAPE_ITEMS: &str = "m20260201_000001_reshape_items";
const ADD_LATER: &str = "m20260301_000001_add_later";

fn id() -> ColumnDef {
    ColumnDef::new(Alias::new("id"))
        .big_integer()
        .not_null()
        .primary_key()
        .to_owned()
}

struct Step(&'static str);

impl MigrationName for Step {
    fn name(&self) -> &str {
        self.0
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for Step {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        match self.0 {
            CREATE_ITEMS => {
                manager
                    .create_table(
                        Table::create()
                            .table(Alias::new("items"))
                            .col(id())
                            .col(ddl::short_text("name", 32).not_null())
                            .to_owned(),
                    )
                    .await?;
            }
            RESHAPE_ITEMS => {
                manager
                    .alter_table(
                        Table::alter()
                            .table(Alias::new("items"))
                            .add_column(ddl::short_text("name_lower", 32).null())
                            .to_owned(),
                    )
                    .await?;
                let lowered = || Func::lower(Expr::col(Alias::new("name")));
                #[expect(
                    clippy::disallowed_methods,
                    reason = "a migration rewriting its whole table, with no other writer"
                )]
                let update = Query::update()
                    .table(Alias::new("items"))
                    .value(Alias::new("name_lower"), lowered())
                    .value(Alias::new("name"), lowered())
                    .to_owned();
                manager.execute(update).await?;
            }
            _ => {
                manager
                    .create_table(
                        Table::create()
                            .table(Alias::new("later"))
                            .col(id())
                            .to_owned(),
                    )
                    .await?;
            }
        }
        Ok(())
    }
}

/// The release before the upgrade.
struct Previous;

impl MigratorTrait for Previous {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(Step(CREATE_ITEMS))]
    }
}

/// The upgrade.
struct Current;

impl MigratorTrait for Current {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(Step(CREATE_ITEMS)),
            Box::new(Step(RESHAPE_ITEMS)),
            Box::new(Step(ADD_LATER)),
        ]
    }
}

/// The product's refusal, of its own type: the rows the check read through the run's connection,
/// and which of the product's migrations the preflight saw pending.
#[derive(Debug, thiserror::Error)]
#[error("{rows} items would collide once lowercased")]
struct ItemsCollide {
    rows: usize,
    pending: Vec<&'static str>,
}

impl ItemsCollide {
    fn new(rows: usize, pending: &PendingProductMigrations) -> Self {
        Self {
            rows,
            pending: [CREATE_ITEMS, RESHAPE_ITEMS, ADD_LATER]
                .into_iter()
                .filter(|name| pending.contains(name))
                .collect(),
        }
    }
}

impl RefusedCheck for ItemsCollide {
    fn report(&self) -> RefusalReport {
        RefusalReport::new(format!("{self}; rename them, pending {:?}", self.pending))
            .list("- ", ["item 2 \"Widget\""])
    }
}

/// Refuses while the reshape is pending and `items` holds names that collide once lowercased.
fn refuse_collisions<'a>(
    db: PreflightConnection<'a>,
    pending: &'a PendingProductMigrations,
    _context: &'a ProductContext,
) -> PreflightFuture<'a> {
    Box::pin(async move {
        let mut refusal = PreflightRefusal::new();
        if pending.contains(RESHAPE_ITEMS) && !pending.contains(CREATE_ITEMS) {
            let rows = db
                .query_all(Statement::from_string(
                    db.backend(),
                    // A derived table: `MySQL` refuses the grouping inside `IN (...)` under
                    // `ONLY_FULL_GROUP_BY`.
                    "SELECT i.id FROM items i JOIN (SELECT LOWER(name) AS lowered FROM items \
                     GROUP BY LOWER(name) HAVING COUNT(*) > 1) g ON LOWER(i.name) = g.lowered",
                ))
                .await?
                .len();
            if rows > 0 {
                refusal.push(ItemsCollide::new(rows, pending));
            }
        }
        refusal.finish()
    })
}

/// Refuses whenever it is called.
fn refuse_always<'a>(
    _db: PreflightConnection<'a>,
    pending: &'a PendingProductMigrations,
    _context: &'a ProductContext,
) -> PreflightFuture<'a> {
    Box::pin(async move {
        let mut refusal = PreflightRefusal::new();
        refusal.push(ItemsCollide::new(0, pending));
        refusal.finish()
    })
}

/// Reads a table that does not exist.
fn fail_reading<'a>(
    db: PreflightConnection<'a>,
    _pending: &'a PendingProductMigrations,
    _context: &'a ProductContext,
) -> PreflightFuture<'a> {
    Box::pin(async move {
        db.query_all(Statement::from_string(
            db.backend(),
            "SELECT id FROM missing",
        ))
        .await?;
        PreflightRefusal::new().finish()
    })
}

/// What the product's context carries in the context test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Marker(u32);

/// The product's refusal when the upgrade run has no context of its type.
#[derive(Debug, thiserror::Error)]
#[error("the upgrade run has no product context")]
struct MissingMarker;

/// Refuses unless the run carries `Marker(7)`.
fn needs_marker<'a>(
    _db: PreflightConnection<'a>,
    _pending: &'a PendingProductMigrations,
    context: &'a ProductContext,
) -> PreflightFuture<'a> {
    Box::pin(async move {
        if context.get::<Marker>() == Some(&Marker(7)) {
            Ok(())
        } else {
            Err(PreflightError::Unfit(Box::new(MissingMarker)))
        }
    })
}

const CONTEXT_STEP: &str = "m20260401_000001_context_check";

/// Runs only when the run carries `Marker(7)`; leaves `context_ran` to observe it.
struct ContextStep;

impl MigrationName for ContextStep {
    fn name(&self) -> &str {
        CONTEXT_STEP
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for ContextStep {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if ProductContext::current::<Marker>().map(|marker| marker.0) != Some(7) {
            return Err(DbErr::Custom(
                "the migration run has no product context".to_owned(),
            ));
        }
        manager
            .create_table(
                Table::create()
                    .table(Alias::new("context_ran"))
                    .col(id())
                    .to_owned(),
            )
            .await?;
        Ok(())
    }
}

struct ContextProduct;

impl MigratorTrait for ContextProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(ContextStep)]
    }
}

/// The product's context reaches the preflight (its argument) and the product migration
/// (`ProductContext::current`); without one, the preflight sees an empty context and refuses,
/// and nothing runs.
async fn the_product_context_reaches_the_preflight_and_the_migrations(db: &DatabaseConnection) {
    let context = ProductContext::new(Marker(7));
    assert_eq!(format!("{context:?}"), "ProductContext(..)");
    assert!(context.get::<u32>().is_none(), "another type is none");
    assert!(
        ProductContext::current::<Marker>().is_none(),
        "no run is in progress"
    );

    let error = run_product_migrations::<ContextProduct>(
        db,
        ForgeMigrations::new(),
        &options().with_preflight(needs_marker),
        clock(),
    )
    .await
    .expect_err("the preflight refuses without the context");
    assert!(
        matches!(&error, ForgeMigrationsError::PreflightUnfit(unfit) if unfit.is::<MissingMarker>()),
        "{error:?}"
    );
    assert!(
        !tables(db).await.iter().any(|table| table == "context_ran"),
        "nothing ran"
    );

    run_product_migrations::<ContextProduct>(
        db,
        ForgeMigrations::new(),
        &options()
            .with_preflight(needs_marker)
            .with_product_context(context),
        clock(),
    )
    .await
    .expect("the context reaches the preflight and the migration");
    assert!(
        tables(db).await.iter().any(|table| table == "context_ran"),
        "the migration saw the context"
    );
    assert!(
        ProductContext::current::<Marker>().is_none(),
        "the context ends with the run"
    );
}

/// The run was refused by `refuse_collisions` alone: two colliding rows, with exactly `pending`
/// pending.
fn assert_items_collide(error: &ForgeMigrationsError, pending: &[&str]) {
    assert!(
        matches!(error, ForgeMigrationsError::PreflightRefused(_)),
        "expected the preflight's refusal, got {error:?}"
    );
    let detail = error.operator_detail().to_string();
    assert!(
        detail.ends_with(&format!(
            ": 2 items would collide once lowercased; rename them, pending {pending:?}\n- item 2 \
             \"Widget\""
        )),
        "the operator detail lists the check's report, with {pending:?} pending: {detail}"
    );
}

/// Every table of the database, sorted.
async fn tables(db: &DatabaseConnection) -> Vec<String> {
    let sql = match db.get_database_backend() {
        DatabaseBackend::Postgres => {
            "SELECT tablename::text FROM pg_tables WHERE schemaname = current_schema() \
             ORDER BY 1"
        }
        DatabaseBackend::MySql => {
            "SELECT CAST(TABLE_NAME AS CHAR) FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = DATABASE() ORDER BY 1"
        }
        _ => "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY 1",
    };
    db.query_all_raw(Statement::from_string(db.get_database_backend(), sql))
        .await
        .expect("tables")
        .iter()
        .map(|row| row.try_get_by_index::<String>(0).expect("table name"))
        .collect()
}

fn text(rows: &[QueryResult], columns: usize) -> Vec<Vec<String>> {
    rows.iter()
        .map(|row| {
            (0..columns)
                .map(|index| {
                    row.try_get_by_index::<String>(index)
                        .expect("a column cast to text")
                })
                .collect()
        })
        .collect()
}

/// What the database holds: every table, the schema of each, and the rows of `items`, of the
/// product history and of the Forge history, as text.
#[derive(Debug, PartialEq, Eq)]
struct Contents {
    tables: Vec<String>,
    schemas: Vec<SchemaCapture>,
    items: Vec<Vec<String>>,
    history: Vec<Vec<String>>,
    forge_history: Vec<Vec<String>>,
}

async fn contents(db: &DatabaseConnection) -> Contents {
    let tables = tables(db).await;
    let mut schemas = Vec::new();
    for table in &tables {
        schemas.push(capture_schema(db, table).await);
    }
    let backend = db.get_database_backend();
    let as_text = match backend {
        DatabaseBackend::MySql => "CHAR",
        _ => "TEXT",
    };
    let items = db
        .query_all_raw(Statement::from_string(
            backend,
            format!("SELECT CAST(id AS {as_text}), name FROM items ORDER BY id"),
        ))
        .await
        .expect("items");
    let history = db
        .query_all_raw(Statement::from_string(
            backend,
            format!(
                "SELECT version, CAST(applied_at AS {as_text}) FROM seaql_migrations \
                 ORDER BY version"
            ),
        ))
        .await
        .expect("history");
    // The previous release's run installed the (empty) Forge history table.
    let forge_history = db
        .query_all_raw(Statement::from_string(
            backend,
            format!("SELECT version FROM {FORGE_MIGRATION_TABLE} ORDER BY version"),
        ))
        .await
        .expect("Forge history");
    Contents {
        tables,
        schemas,
        items: text(&items, 2),
        history: text(&history, 2),
        forge_history: text(&forge_history, 1),
    }
}

/// The previous release, migrated, with names that collide once lowercased.
async fn previous_release(db: &DatabaseConnection) {
    run_product_migrations::<Previous>(db, ForgeMigrations::new(), &options(), clock())
        .await
        .expect("the previous release");
    db.execute_sql("INSERT INTO items (id, name) VALUES (1, 'widget'), (2, 'Widget'), (3, 'gear')")
        .await
        .expect("rows");
}

/// A refusing preflight leaves the database exactly as it was: no Forge table, no history row,
/// no product migration. The refusal carries what the check read and the pending migrations it
/// saw; `Display` holds no stored value, the operator detail the report.
async fn a_refusal_changes_nothing(db: &DatabaseConnection) {
    previous_release(db).await;
    let before = contents(db).await;
    let error = run_product_migrations::<Current>(
        db,
        forge(),
        &options().with_preflight(refuse_collisions),
        clock(),
    )
    .await
    .expect_err("the preflight refuses");
    assert_eq!(error.kind(), ForgeMigrationsErrorKind::RefusedData);
    assert_items_collide(&error, &[RESHAPE_ITEMS, ADD_LATER]);
    let after = contents(db).await;
    assert!(
        !after.tables.iter().any(|table| table == FORGE_TABLE),
        "no Forge entry ran: {:?}",
        after.tables
    );
    assert!(after.forge_history.is_empty(), "no Forge history row");
    assert_eq!(after, before, "nothing changed");
    assert_eq!(
        error.to_string(),
        "the upgrade was refused before anything changed: 2 items would collide once \
         lowercased. The operator detail lists what to fix; fix it, then start the upgrade again"
    );

    // Fixed, the upgrade runs, the preflight passing.
    db.execute_sql("UPDATE items SET name = 'widget 2' WHERE id = 2")
        .await
        .expect("rename");
    run_product_migrations::<Current>(
        db,
        forge(),
        &options().with_preflight(refuse_collisions),
        clock(),
    )
    .await
    .expect("the fixed upgrade");
    let upgraded = tables(db).await;
    for table in [FORGE_TABLE, "later"] {
        assert!(upgraded.iter().any(|name| name == table), "{upgraded:?}");
    }
}

/// A run that applies no product migration does not call the preflight: a database that is
/// current starts, and the stepper stopped at a migration that already ran reports that.
async fn nothing_pending_is_not_checked(db: &DatabaseConnection) {
    run_product_migrations::<Current>(db, forge(), &options(), clock())
        .await
        .expect("the upgrade");
    run_product_migrations::<Current>(
        db,
        forge(),
        &options().with_preflight(refuse_always),
        clock(),
    )
    .await
    .expect("nothing pending: the preflight is not called");
    let error = run_product_migrations_until::<Current>(
        db,
        forge(),
        &options().with_preflight(refuse_always),
        ProductMigrationStop::Through(RESHAPE_ITEMS),
        clock(),
    )
    .await
    .expect_err("already applied");
    assert!(
        matches!(error, MigrateUntilError::AlreadyApplied { name } if name == RESHAPE_ITEMS),
        "{error:?}"
    );
}

/// The stepper takes the same hook, with the migrations its run applies: stopped before the
/// reshape, the preflight sees none it guards; through it, only the reshape.
async fn the_stepper_passes_its_run(db: &DatabaseConnection) {
    run_product_migrations_until::<Current>(
        db,
        ForgeMigrations::new(),
        &options().with_preflight(refuse_collisions),
        ProductMigrationStop::Before(RESHAPE_ITEMS),
        clock(),
    )
    .await
    .expect("before the reshape, nothing to refuse");
    db.execute_sql("INSERT INTO items (id, name) VALUES (1, 'widget'), (2, 'Widget')")
        .await
        .expect("rows");
    let error = run_product_migrations_until::<Current>(
        db,
        ForgeMigrations::new(),
        &options().with_preflight(refuse_collisions),
        ProductMigrationStop::Through(RESHAPE_ITEMS),
        clock(),
    )
    .await
    .expect_err("through the reshape");
    let MigrateUntilError::Migrations(error) = error else {
        panic!("expected the run's refusal, got {error:?}");
    };
    assert_items_collide(&error, &[RESHAPE_ITEMS]);
}

/// A failing statement in the preflight is a failure of the run, not a refusal.
async fn a_failing_statement_is_a_failure(db: &DatabaseConnection) {
    let error = run_product_migrations::<Current>(
        db,
        forge(),
        &options().with_preflight(fail_reading),
        clock(),
    )
    .await
    .expect_err("the preflight fails");
    assert!(
        matches!(error, ForgeMigrationsError::Preflight(_)),
        "{error:?}"
    );
    assert_eq!(error.kind(), ForgeMigrationsErrorKind::Failed);
    assert!(
        !tables(db).await.iter().any(|table| table == FORGE_TABLE),
        "no Forge entry ran"
    );
}

async fn on(handle: TestDatabase, scenario: impl AsyncFnOnce(&DatabaseConnection)) {
    let db = handle.connect().await;
    scenario(&db).await;
    db.close().await.expect("close");
    handle.cleanup().await;
}

#[cfg(feature = "database-container-tests")]
async fn postgres() -> TestDatabase {
    TestDatabase::postgres(&TestContainerSuite::new(SUITE), "preflight").await
}

#[cfg(feature = "database-container-tests")]
async fn mysql() -> TestDatabase {
    TestDatabase::mysql(&TestContainerSuite::new(SUITE), "preflight").await
}

#[tokio::test]
async fn sqlite_a_refusal_changes_nothing() {
    on(TestDatabase::sqlite("preflight"), a_refusal_changes_nothing).await;
}

#[tokio::test]
async fn sqlite_nothing_pending_is_not_checked() {
    on(
        TestDatabase::sqlite("preflight"),
        nothing_pending_is_not_checked,
    )
    .await;
}

#[tokio::test]
async fn sqlite_the_stepper_passes_its_run() {
    on(
        TestDatabase::sqlite("preflight"),
        the_stepper_passes_its_run,
    )
    .await;
}

#[tokio::test]
async fn sqlite_a_failing_statement_is_a_failure() {
    on(
        TestDatabase::sqlite("preflight"),
        a_failing_statement_is_a_failure,
    )
    .await;
}

#[tokio::test]
async fn sqlite_the_product_context_reaches_the_preflight_and_the_migrations() {
    on(
        TestDatabase::sqlite("preflight"),
        the_product_context_reaches_the_preflight_and_the_migrations,
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_a_refusal_changes_nothing() {
    on(postgres().await, a_refusal_changes_nothing).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_nothing_pending_is_not_checked() {
    on(postgres().await, nothing_pending_is_not_checked).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_the_stepper_passes_its_run() {
    on(postgres().await, the_stepper_passes_its_run).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_a_failing_statement_is_a_failure() {
    on(postgres().await, a_failing_statement_is_a_failure).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_the_product_context_reaches_the_preflight_and_the_migrations() {
    on(
        postgres().await,
        the_product_context_reaches_the_preflight_and_the_migrations,
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_a_refusal_changes_nothing() {
    on(mysql().await, a_refusal_changes_nothing).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_nothing_pending_is_not_checked() {
    on(mysql().await, nothing_pending_is_not_checked).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_the_stepper_passes_its_run() {
    on(mysql().await, the_stepper_passes_its_run).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_a_failing_statement_is_a_failure() {
    on(mysql().await, a_failing_statement_is_a_failure).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_the_product_context_reaches_the_preflight_and_the_migrations() {
    on(
        mysql().await,
        the_product_context_reaches_the_preflight_and_the_migrations,
    )
    .await;
}
