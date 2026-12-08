//! The product's upgrade floor (#401), on `SQLite`, `PostgreSQL` and `MySQL` (the last two need
//! `database-container-tests`): `run_product_migrations` refuses, before any change, a database
//! whose product history is not empty and lacks the floor migration; a new database and one at
//! or past the floor migrate; a floor that names no product migration is refused before any
//! database access.

use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrations, ForgeMigrationsError, MigrationLockOptions,
    UpgradeFloor, run_product_migrations,
};
use aster_forge_test::database::TestDatabase;
#[cfg(feature = "database-container-tests")]
use aster_forge_test::suite::TestContainerSuite;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

/// The suite whose shared containers these tests' databases live on.
#[cfg(feature = "database-container-tests")]
const SUITE: &str = "aster-forge-db-migration-floor";

/// A migration of an old release that the current one squashed away.
const SQUASHED: &str = "m20250101_000001_old_schema";
/// The current release's first migration: the floor. A database that applied it came from a
/// supported release.
const BASELINE: &str = "m20260101_000001_baseline";
const LATER: &str = "m20260201_000001_later";

const FLOOR: UpgradeFloor = UpgradeFloor::new(BASELINE, "v1.2.0");

fn with_floor(floor: UpgradeFloor) -> MigrationLockOptions {
    MigrationLockOptions::new("upgrade-floor-test").with_upgrade_floor(floor)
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

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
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

/// A new database (no product history) migrates under the floor.
async fn a_new_database_is_not_held_by_the_floor(db: &DatabaseConnection) {
    run_product_migrations::<Current>(db, ForgeMigrations::new(), &with_floor(FLOOR))
        .await
        .expect("a new database");
    assert_eq!(history(db).await, [BASELINE, LATER]);
}

/// A database from the floor release upgrades.
async fn the_floor_release_upgrades(db: &DatabaseConnection) {
    run_product_migrations::<FloorRelease>(db, ForgeMigrations::new(), &with_floor(FLOOR))
        .await
        .expect("the floor release");
    run_product_migrations::<Current>(db, ForgeMigrations::new(), &with_floor(FLOOR))
        .await
        .expect("an upgrade from the floor release");
    assert_eq!(history(db).await, [BASELINE, LATER]);
}

/// A database from before the floor is refused with the release to upgrade to first, before any
/// change: the product history, the product tables and the Forge history are as they were.
async fn a_database_below_the_floor_is_refused(db: &DatabaseConnection) {
    run_product_migrations::<OldRelease>(
        db,
        ForgeMigrations::new(),
        &MigrationLockOptions::new("upgrade-floor-test"),
    )
    .await
    .expect("the old release");
    let error = run_product_migrations::<Current>(db, ForgeMigrations::new(), &with_floor(FLOOR))
        .await
        .expect_err("below the floor");
    assert!(
        matches!(error, ForgeMigrationsError::BelowUpgradeFloor(floor) if floor == FLOOR),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "the database was migrated by a release older than v1.2.0, the oldest this release \
         upgrades from: upgrade to v1.2.0 and start it once, then upgrade to this release"
    );
    assert_eq!(history(db).await, [SQUASHED], "nothing migrated");
    assert!(!has_table(db, "baseline").await);
    assert!(
        !has_table(db, FORGE_MIGRATION_TABLE).await,
        "no Forge entry ran"
    );
}

/// A floor that names none of the product's migrations is refused before any database access.
async fn an_unknown_floor_is_refused_before_any_access(db: &DatabaseConnection) {
    let unknown = UpgradeFloor::new("m20260101_000009_missing", "v1.2.0");
    let error = run_product_migrations::<Current>(db, ForgeMigrations::new(), &with_floor(unknown))
        .await
        .expect_err("an unknown floor");
    assert!(
        matches!(error, ForgeMigrationsError::UnknownUpgradeFloor(floor) if floor == unknown),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "the upgrade floor names \"m20260101_000009_missing\", which is not one of the product's \
         migrations"
    );
    assert!(!has_table(db, "seaql_migrations").await, "nothing touched");
}

async fn every_scenario(databases: [TestDatabase; 4]) {
    let [new, floor, below, unknown] = databases;
    a_new_database_is_not_held_by_the_floor(&new.connect().await).await;
    the_floor_release_upgrades(&floor.connect().await).await;
    a_database_below_the_floor_is_refused(&below.connect().await).await;
    an_unknown_floor_is_refused_before_any_access(&unknown.connect().await).await;
    for database in [new, floor, below, unknown] {
        database.cleanup().await;
    }
}

#[tokio::test]
async fn sqlite_upgrade_floor() {
    #[expect(
        clippy::large_futures,
        reason = "the test owns four databases and runs the whole migration path on each; it runs once, so the future's size costs nothing"
    )]
    every_scenario([
        TestDatabase::sqlite("floor"),
        TestDatabase::sqlite("floor"),
        TestDatabase::sqlite("floor"),
        TestDatabase::sqlite("floor"),
    ])
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_upgrade_floor() {
    let suite = TestContainerSuite::new(SUITE);
    #[expect(
        clippy::large_futures,
        reason = "the test owns four databases and runs the whole migration path on each; it runs once, so the future's size costs nothing"
    )]
    every_scenario([
        TestDatabase::postgres(&suite, "floor").await,
        TestDatabase::postgres(&suite, "floor").await,
        TestDatabase::postgres(&suite, "floor").await,
        TestDatabase::postgres(&suite, "floor").await,
    ])
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_upgrade_floor() {
    let suite = TestContainerSuite::new(SUITE);
    #[expect(
        clippy::large_futures,
        reason = "the test owns four databases and runs the whole migration path on each; it runs once, so the future's size costs nothing"
    )]
    every_scenario([
        TestDatabase::mysql(&suite, "floor").await,
        TestDatabase::mysql(&suite, "floor").await,
        TestDatabase::mysql(&suite, "floor").await,
        TestDatabase::mysql(&suite, "floor").await,
    ])
    .await;
}
