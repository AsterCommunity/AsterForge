//! The product's migration history (#401, #423), on `SQLite`, `PostgreSQL` and `MySQL` (the last
//! two need `database-container-tests`): `inspect_product_history` classifies it read-only, and
//! `run_product_migrations` refuses what it refuses, under the lock and before the Forge entries
//! run: an empty history over an existing installation, one below the upgrade floor, one with
//! versions the product does not know, and one with a gap. A new database and one at or past the
//! floor migrate; a floor that names no product migration is refused before any database access.

use aster_forge_db::schema::TableSpec;

use aster_forge_db_migration::{
    CreateForgeTable, FORGE_MIGRATION_TABLE, ForgeMigrationSet, ForgeMigrations,
    ForgeMigrationsError, ForgeMigrationsErrorKind, ForgeTableName, MigrationLockOptions,
    ProductHistory, ProductHistoryGap, UnanchoredProductHistory, UnknownProductMigrations,
    UpgradeFloor, inspect_product_history, run_product_migrations,
};
use aster_forge_test::database::TestDatabase;
#[cfg(feature = "database-container-tests")]
use aster_forge_test::suite::TestContainerSuite;
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

/// The suite whose shared containers these tests' databases live on.
#[cfg(feature = "database-container-tests")]
const SUITE: &str = "aster-forge-db-migration-history";

/// A migration of an old release that the current one squashed away.
const SQUASHED: &str = "m20250101_000001_old_schema";
/// The current release's first migration: the floor. A database that applied it came from a
/// supported release.
const BASELINE: &str = "m20260101_000001_baseline";
const MIDDLE: &str = "m20260115_000001_middle";
const LATER: &str = "m20260201_000001_later";
/// A migration another build of the product applied.
const FOREIGN: &str = "m20260120_000001_other_build";

const FLOOR: UpgradeFloor = UpgradeFloor::new(BASELINE, "v1.2.0");

const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.test.floor");
const FORGE_TABLE: &str = "aster_forge_floor_probe";

mod probe {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_floor_probe")]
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

/// One Forge entry, so a refused run shows the Forge entries did not run either.
fn forge() -> ForgeMigrations {
    ForgeMigrations::new().extend(
        ForgeMigrationSet::new(DOMAIN, vec![TableSpec::of::<probe::Entity>()]).entry(
            CreateForgeTable::new(
                "m20270101_000001_floor_probe",
                ForgeTableName::new(FORGE_TABLE),
                create_probe,
                &[],
            ),
        ),
    )
}

fn options() -> MigrationLockOptions {
    MigrationLockOptions::new("product-history-test")
}

fn with_floor(floor: UpgradeFloor) -> MigrationLockOptions {
    options().with_upgrade_floor(floor)
}

/// A product migration that creates the table of its name.
struct CreateTable(&'static str, &'static str);

impl MigrationName for CreateTable {
    fn name(&self) -> &str {
        self.0
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for CreateTable {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(Alias::new(self.1))
                    .col(ColumnDef::new(Alias::new("id")).big_integer().not_null())
                    .to_owned(),
            )
            .await
    }
}

/// A release before the floor, whose migration the current release squashed.
struct OldRelease;

impl MigratorTrait for OldRelease {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(CreateTable(SQUASHED, "old_schema"))]
    }
}

/// The floor release.
struct FloorRelease;

impl MigratorTrait for FloorRelease {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(CreateTable(BASELINE, "baseline"))]
    }
}

/// The current release.
struct Current;

impl MigratorTrait for Current {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(CreateTable(BASELINE, "baseline")),
            Box::new(CreateTable(LATER, "later")),
        ]
    }
}

/// Another build of the product, with a migration this one does not have.
struct OtherBuild;

impl MigratorTrait for OtherBuild {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(CreateTable(BASELINE, "baseline")),
            Box::new(CreateTable(FOREIGN, "other_build")),
        ]
    }
}

/// A build with a migration inserted before one `Current` already applied.
struct WithMiddle;

impl MigratorTrait for WithMiddle {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(CreateTable(BASELINE, "baseline")),
            Box::new(CreateTable(MIDDLE, "middle")),
            Box::new(CreateTable(LATER, "later")),
        ]
    }
}

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
}

async fn count(db: &DatabaseConnection, table: &str) -> i64 {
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

async fn history(db: &DatabaseConnection) -> Vec<String> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        "SELECT version FROM seaql_migrations ORDER BY version",
    ))
    .await
    .expect("history")
    .iter()
    .map(|row| row.try_get_by_index::<String>(0).expect("version"))
    .collect()
}

/// A new database (no product history) is inspected as empty without creating anything, and
/// migrates under the floor; afterwards nothing is pending.
async fn a_new_database_is_not_held_by_the_floor(db: &DatabaseConnection) {
    assert_eq!(
        inspect_product_history::<Current, _>(db, &with_floor(FLOOR))
            .await
            .expect("inspect a new database"),
        ProductHistory::Empty {
            pending: vec![BASELINE.to_owned(), LATER.to_owned()]
        }
    );
    let empty = inspect_product_history::<Current, _>(db, &with_floor(FLOOR))
        .await
        .expect("inspect a new database");
    assert_eq!(empty.applied(), &[] as &[String]);
    assert!(
        !has_table(db, "seaql_migrations").await,
        "inspection creates nothing"
    );
    run_product_migrations::<Current>(
        db,
        ForgeMigrations::new(),
        &with_floor(FLOOR),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("a new database");
    assert_eq!(history(db).await, [BASELINE, LATER]);
    let current = inspect_product_history::<Current, _>(db, &with_floor(FLOOR))
        .await
        .expect("inspect the migrated database");
    assert_eq!(
        current,
        ProductHistory::Current {
            applied: vec![BASELINE.to_owned(), LATER.to_owned()],
            pending: vec![]
        }
    );
    assert_eq!(current.pending(), &[] as &[String]);
    // The recorded versions, in run order, as the history table holds them.
    assert_eq!(current.applied(), history(db).await);
}

/// A database from the floor release is inspected with the later migration pending, and
/// upgrades.
async fn the_floor_release_upgrades(db: &DatabaseConnection) {
    run_product_migrations::<FloorRelease>(
        db,
        ForgeMigrations::new(),
        &with_floor(FLOOR),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("the floor release");
    assert_eq!(
        inspect_product_history::<Current, _>(db, &with_floor(FLOOR))
            .await
            .expect("inspect the floor release"),
        ProductHistory::Current {
            applied: vec![BASELINE.to_owned()],
            pending: vec![LATER.to_owned()]
        }
    );
    run_product_migrations::<Current>(
        db,
        ForgeMigrations::new(),
        &with_floor(FLOOR),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("an upgrade from the floor release");
    assert_eq!(history(db).await, [BASELINE, LATER]);
}

/// A database from before the floor (and before it adopted Forge's tables) is refused with the
/// release to upgrade to first, before any change: the product history and tables are as they
/// were, and no Forge entry ran.
async fn a_database_below_the_floor_is_refused(db: &DatabaseConnection) {
    run_product_migrations::<OldRelease>(
        db,
        ForgeMigrations::new(),
        &options(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("the old release");
    let inspected = inspect_product_history::<Current, _>(db, &with_floor(FLOOR))
        .await
        .expect_err("inspected below the floor");
    assert!(
        matches!(inspected, ForgeMigrationsError::BelowUpgradeFloor(floor) if floor == FLOOR),
        "{inspected:?}"
    );
    let error = run_product_migrations::<Current>(
        db,
        forge(),
        &with_floor(FLOOR),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("below the floor");
    assert!(
        matches!(error, ForgeMigrationsError::BelowUpgradeFloor(floor) if floor == FLOOR),
        "{error:?}"
    );
    assert_eq!(inspected.kind(), ForgeMigrationsErrorKind::RefusedHistory);
    assert_eq!(error.kind(), ForgeMigrationsErrorKind::RefusedHistory);
    assert_eq!(
        error.to_string(),
        "the database was migrated by a release older than v1.2.0, the oldest this release \
         upgrades from: upgrade to v1.2.0 and start it once, then upgrade to this release"
    );
    assert_eq!(history(db).await, [SQUASHED], "nothing migrated");
    assert!(!has_table(db, "baseline").await);
    assert!(!has_table(db, FORGE_TABLE).await, "no Forge entry ran");
    assert_eq!(
        count(db, FORGE_MIGRATION_TABLE).await,
        0,
        "no Forge entry recorded"
    );
}

/// A floor that names none of the product's migrations is refused before any database access.
async fn an_unknown_floor_is_refused_before_any_access(db: &DatabaseConnection) {
    let unknown = UpgradeFloor::new("m20260101_000009_missing", "v1.2.0");
    let error = run_product_migrations::<Current>(
        db,
        ForgeMigrations::new(),
        &with_floor(unknown),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("an unknown floor");
    assert!(
        matches!(error, ForgeMigrationsError::UnknownUpgradeFloor(floor) if floor == unknown),
        "{error:?}"
    );
    assert_eq!(error.kind(), ForgeMigrationsErrorKind::Misconfigured);
    assert_eq!(
        error.to_string(),
        "the upgrade floor names \"m20260101_000009_missing\", which is not one of the product's \
         migrations"
    );
    assert!(!has_table(db, "seaql_migrations").await, "nothing touched");
}

/// After a refused run: the product history is `history`, and no Forge entry ran or was
/// recorded.
async fn nothing_changed(db: &DatabaseConnection, history_before: &[&str]) {
    assert_eq!(history(db).await, history_before, "nothing migrated");
    assert!(!has_table(db, FORGE_TABLE).await, "no Forge entry ran");
    assert_eq!(
        count(db, FORGE_MIGRATION_TABLE).await,
        0,
        "no Forge entry recorded"
    );
}

/// A history with a version another build applied is refused by the inspection and by the run,
/// before the Forge entries (on `MySQL` their DDL would already be committed).
async fn unknown_versions_are_refused_before_the_forge_entries(db: &DatabaseConnection) {
    run_product_migrations::<OtherBuild>(
        db,
        ForgeMigrations::new(),
        &options(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("another build");
    let expected = UnknownProductMigrations {
        unknown: vec![FOREIGN.to_owned()],
    };
    let inspected = inspect_product_history::<Current, _>(db, &options())
        .await
        .expect_err("inspected unknown versions");
    assert!(
        matches!(&inspected, ForgeMigrationsError::UnknownProductHistory(found) if *found == expected),
        "{inspected:?}"
    );
    let error = run_product_migrations::<Current>(
        db,
        forge(),
        &options(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("unknown versions");
    assert!(
        matches!(&error, ForgeMigrationsError::UnknownProductHistory(found) if *found == expected),
        "{error:?}"
    );
    assert_eq!(inspected.kind(), ForgeMigrationsErrorKind::RefusedHistory);
    assert_eq!(error.kind(), ForgeMigrationsErrorKind::RefusedHistory);
    assert_eq!(
        error.to_string(),
        "the product migration history records migrations this build does not know: \
         [\"m20260120_000001_other_build\"]. A newer or another build migrated the database; run \
         that build, or restore a backup taken before"
    );
    nothing_changed(db, &[BASELINE, FOREIGN]).await;
}

/// A history that lacks a migration before one it records is refused the same way.
async fn a_gap_is_refused_before_the_forge_entries(db: &DatabaseConnection) {
    run_product_migrations::<Current>(
        db,
        ForgeMigrations::new(),
        &options(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("a build without the middle migration");
    let expected = ProductHistoryGap {
        missing: vec![MIDDLE.to_owned()],
    };
    let inspected = inspect_product_history::<WithMiddle, _>(db, &options())
        .await
        .expect_err("inspected a gap");
    assert!(
        matches!(&inspected, ForgeMigrationsError::ProductHistoryGap(found) if *found == expected),
        "{inspected:?}"
    );
    let error = run_product_migrations::<WithMiddle>(
        db,
        forge(),
        &options(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("a gap");
    assert!(
        matches!(&error, ForgeMigrationsError::ProductHistoryGap(found) if *found == expected),
        "{error:?}"
    );
    assert_eq!(inspected.kind(), ForgeMigrationsErrorKind::RefusedHistory);
    assert_eq!(error.kind(), ForgeMigrationsErrorKind::RefusedHistory);
    assert_eq!(
        error.to_string(),
        "the product migration history lacks migrations before ones it records: \
         [\"m20260115_000001_middle\"]; it is not a history this product writes, so restore a \
         backup taken before"
    );
    nothing_changed(db, &[BASELINE, LATER]).await;
}

/// An empty history over a table the product declared as an install marker is refused before
/// anything is created; without markers the same database is new.
async fn an_existing_installation_without_history_is_refused(db: &DatabaseConnection) {
    SchemaManager::new(db)
        .create_table(
            Table::create()
                .table(Alias::new("users"))
                .col(ColumnDef::new(Alias::new("id")).big_integer().not_null())
                .to_owned(),
        )
        .await
        .expect("an installation's table");
    let markers = options().with_existing_install_markers(&["accounts", "users"]);
    let expected = UnanchoredProductHistory {
        markers: vec!["users"],
    };
    let inspected = inspect_product_history::<Current, _>(db, &markers)
        .await
        .expect_err("inspected an unanchored installation");
    assert!(
        matches!(&inspected, ForgeMigrationsError::UnanchoredProductHistory(found) if *found == expected),
        "{inspected:?}"
    );
    let error = run_product_migrations::<Current>(
        db,
        forge(),
        &markers,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("an unanchored installation");
    assert!(
        matches!(&error, ForgeMigrationsError::UnanchoredProductHistory(found) if *found == expected),
        "{error:?}"
    );
    assert_eq!(inspected.kind(), ForgeMigrationsErrorKind::RefusedHistory);
    assert_eq!(error.kind(), ForgeMigrationsErrorKind::RefusedHistory);
    assert_eq!(
        error.to_string(),
        "the database has no product migration history but holds tables of an existing \
         installation ([\"users\"]): restore its migration history or a backup, or use an empty \
         database"
    );
    for table in ["seaql_migrations", FORGE_MIGRATION_TABLE, FORGE_TABLE] {
        assert!(!has_table(db, table).await, "{table} not created");
    }
    assert!(
        matches!(
            inspect_product_history::<Current, _>(db, &options()).await,
            Ok(ProductHistory::Empty { .. })
        ),
        "markers are the product's declaration"
    );
}

/// How many databases [`every_scenario`] takes.
const SCENARIOS: usize = 7;

async fn every_scenario(databases: Vec<TestDatabase>) {
    let Ok(used): Result<[TestDatabase; SCENARIOS], _> = databases.try_into() else {
        panic!("one database per scenario");
    };
    let [new, floor, below, unknown_floor, unknown, gap, unanchored] = &used;
    a_new_database_is_not_held_by_the_floor(&new.connect().await).await;
    the_floor_release_upgrades(&floor.connect().await).await;
    a_database_below_the_floor_is_refused(&below.connect().await).await;
    an_unknown_floor_is_refused_before_any_access(&unknown_floor.connect().await).await;
    unknown_versions_are_refused_before_the_forge_entries(&unknown.connect().await).await;
    a_gap_is_refused_before_the_forge_entries(&gap.connect().await).await;
    an_existing_installation_without_history_is_refused(&unanchored.connect().await).await;
    for database in used {
        database.cleanup().await;
    }
}

#[tokio::test]
async fn sqlite_product_history() {
    let databases = (0..SCENARIOS)
        .map(|_| TestDatabase::sqlite("history"))
        .collect();
    #[expect(
        clippy::large_futures,
        reason = "the test owns a database per scenario and runs the whole migration path on each; it runs once, so the future's size costs nothing"
    )]
    every_scenario(databases).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_product_history() {
    let suite = TestContainerSuite::new(SUITE);
    let mut databases = Vec::new();
    for _ in 0..SCENARIOS {
        databases.push(TestDatabase::postgres(&suite, "history").await);
    }
    #[expect(
        clippy::large_futures,
        reason = "the test owns a database per scenario and runs the whole migration path on each; it runs once, so the future's size costs nothing"
    )]
    every_scenario(databases).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_product_history() {
    let suite = TestContainerSuite::new(SUITE);
    let mut databases = Vec::new();
    for _ in 0..SCENARIOS {
        databases.push(TestDatabase::mysql(&suite, "history").await);
    }
    #[expect(
        clippy::large_futures,
        reason = "the test owns a database per scenario and runs the whole migration path on each; it runs once, so the future's size costs nothing"
    )]
    every_scenario(databases).await;
}
