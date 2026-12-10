//! `test_support::run_product_migrations_until`, on `SQLite`, `PostgreSQL` and `MySQL` (the last two
//! need `database-container-tests`): a product's upgrade test stops before or through a named
//! product migration, writes rows in the old shape and finishes with `run_product_migrations`.
//! The Forge entries always run first and in full, the stop names a migration rather than a
//! count, and an unknown or already-applied name is refused.

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::schema::TableSpec;
use aster_forge_db_migration::testing::{
    MigrateUntilError, ProductMigrationStop, run_product_migrations_until,
};
use aster_forge_db_migration::{
    CreateForgeTable, FORGE_MIGRATION_TABLE, ForgeMigrationSet, ForgeMigrations, ForgeTableName,
    MigrationLockOptions, run_product_migrations,
};
use aster_forge_test::database::TestDatabase;
#[cfg(feature = "database-container-tests")]
use aster_forge_test::suite::TestContainerSuite;
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

/// The suite whose shared containers these tests' databases live on.
#[cfg(feature = "database-container-tests")]
const SUITE: &str = "aster-forge-db-migration-forge";

const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.test.stepper");
const FORGE_TABLE: &str = "aster_forge_stepper_probe";

mod probe {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_stepper_probe")]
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

fn forge() -> ForgeMigrations {
    ForgeMigrations::new().extend(
        ForgeMigrationSet::new(DOMAIN, vec![TableSpec::of::<probe::Entity>()]).entry(
            CreateForgeTable::new(
                "m20270101_000001_stepper_probe",
                ForgeTableName::new(FORGE_TABLE),
                create_probe,
                &[],
            ),
        ),
    )
}

fn lock() -> MigrationLockOptions {
    MigrationLockOptions::new("stepper-test")
}

/// The product's migrations, in order: each creates the product table of its name. The second
/// is the data migration an upgrade test stops before: it copies the first table's rows.
const FIRST: &str = "m20260101_000001_create_old";
const SECOND: &str = "m20260101_000002_copy_to_new";
const THIRD: &str = "m20260101_000003_create_later";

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
            .await?;
        if self.0 == SECOND {
            // The data migration: the old shape's rows move to the new table.
            manager
                .get_connection()
                .execute_sql("INSERT INTO product_new (id) SELECT id FROM product_old")
                .await?;
        }
        Ok(())
    }
}

struct Product;

impl MigratorTrait for Product {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(CreateTable(FIRST, "product_old")),
            Box::new(CreateTable(SECOND, "product_new")),
            Box::new(CreateTable(THIRD, "product_later")),
        ]
    }
}

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
}

/// Which of the product tables exist, in migration order.
async fn product_tables(db: &DatabaseConnection) -> [bool; 3] {
    [
        has_table(db, "product_old").await,
        has_table(db, "product_new").await,
        has_table(db, "product_later").await,
    ]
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

/// An upgrade test: stop before the data migration, write the old shape, finish with the
/// production run, and see the data migrated. The Forge entries ran in full on the first call.
async fn an_upgrade_test_stops_before_the_data_migration(db: &DatabaseConnection) {
    run_product_migrations_until::<Product>(
        db,
        forge(),
        &lock(),
        ProductMigrationStop::Before(SECOND),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate before the data migration");
    assert_eq!(product_tables(db).await, [true, false, false]);
    assert!(
        has_table(db, FORGE_TABLE).await,
        "the Forge entries ran first"
    );
    assert_eq!(count(db, FORGE_MIGRATION_TABLE).await, 1);

    db.execute_sql("INSERT INTO product_old (id) VALUES (7), (8)")
        .await
        .expect("rows in the old shape");
    run_product_migrations::<Product>(
        db,
        forge(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("finish with the production run");
    assert_eq!(product_tables(db).await, [true, true, true]);
    assert_eq!(
        count(db, "product_new").await,
        2,
        "the data migration ran on them"
    );
}

/// `Through` applies the named migration too; the first migration as `Before` applies none, and
/// the last as `Through` applies all.
async fn through_and_the_edges(db: &DatabaseConnection) {
    run_product_migrations_until::<Product>(
        db,
        forge(),
        &lock(),
        ProductMigrationStop::Before(FIRST),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("before the first");
    assert_eq!(product_tables(db).await, [false, false, false]);
    assert!(has_table(db, FORGE_TABLE).await);

    run_product_migrations_until::<Product>(
        db,
        forge(),
        &lock(),
        ProductMigrationStop::Through(SECOND),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("through the second");
    assert_eq!(product_tables(db).await, [true, true, false]);

    run_product_migrations_until::<Product>(
        db,
        forge(),
        &lock(),
        ProductMigrationStop::Through(THIRD),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("through the last");
    assert_eq!(product_tables(db).await, [true, true, true]);
}

/// An unknown name is refused before any database access; a name already applied is refused
/// after the Forge entries ran, with no product migration applied.
async fn unknown_and_applied_names_are_refused(db: &DatabaseConnection) {
    let error = run_product_migrations_until::<Product>(
        db,
        forge(),
        &lock(),
        ProductMigrationStop::Before("m20260101_000009_missing"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("an unknown migration");
    assert!(
        matches!(
            error,
            MigrateUntilError::UnknownProductMigration {
                name: "m20260101_000009_missing"
            }
        ),
        "{error:?}"
    );
    assert!(
        !has_table(db, FORGE_MIGRATION_TABLE).await,
        "nothing touched"
    );

    run_product_migrations_until::<Product>(
        db,
        forge(),
        &lock(),
        ProductMigrationStop::Through(FIRST),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("through the first");
    for stop in [
        ProductMigrationStop::Before(FIRST),
        ProductMigrationStop::Through(FIRST),
    ] {
        let error = run_product_migrations_until::<Product>(
            db,
            forge(),
            &lock(),
            stop,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .await
        .expect_err("already applied");
        assert!(
            matches!(error, MigrateUntilError::AlreadyApplied { name } if name == FIRST),
            "{error:?}"
        );
    }
    assert_eq!(
        product_tables(db).await,
        [true, false, false],
        "no product migration ran"
    );
}

async fn every_scenario(databases: [TestDatabase; 3]) {
    let [first, second, third] = databases;
    an_upgrade_test_stops_before_the_data_migration(&first.connect().await).await;
    through_and_the_edges(&second.connect().await).await;
    unknown_and_applied_names_are_refused(&third.connect().await).await;
    for database in [first, second, third] {
        database.cleanup().await;
    }
}

#[tokio::test]
async fn sqlite_migrate_until() {
    #[expect(
        clippy::large_futures,
        reason = "the test owns three databases and runs the whole migration path on each; it runs once, so the future's size costs nothing"
    )]
    every_scenario([
        TestDatabase::sqlite("stepper"),
        TestDatabase::sqlite("stepper"),
        TestDatabase::sqlite("stepper"),
    ])
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_migrate_until() {
    let suite = TestContainerSuite::new(SUITE);
    #[expect(
        clippy::large_futures,
        reason = "the test owns three databases and runs the whole migration path on each; it runs once, so the future's size costs nothing"
    )]
    every_scenario([
        TestDatabase::postgres(&suite, "stepper").await,
        TestDatabase::postgres(&suite, "stepper").await,
        TestDatabase::postgres(&suite, "stepper").await,
    ])
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_migrate_until() {
    let suite = TestContainerSuite::new(SUITE);
    #[expect(
        clippy::large_futures,
        reason = "the test owns three databases and runs the whole migration path on each; it runs once, so the future's size costs nothing"
    )]
    every_scenario([
        TestDatabase::mysql(&suite, "stepper").await,
        TestDatabase::mysql(&suite, "stepper").await,
        TestDatabase::mysql(&suite, "stepper").await,
    ])
    .await;
}
