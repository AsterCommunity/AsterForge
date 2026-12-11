//! `run_product_migrations` on `SQLite` is safe for table rebuilds (#402): foreign keys are off
//! for the run and the connection's own setting is restored on every path, `PRAGMA
//! foreign_key_check` runs before the commit and any violation rolls the whole run back, and a
//! pool that may hold more than one connection is refused before the connection is touched.
//! Ported from `AsterDrive`'s and `AsterYggdrasil`'s own product steps.

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::schema::TableSpec;
use aster_forge_db_migration::{
    CreateForgeTable, FORGE_MIGRATION_TABLE, ForeignKeyEnforcement, ForeignKeyViolation,
    ForgeMigrationSet, ForgeMigrations, ForgeMigrationsError, ForgeTableName, MigrationLockOptions,
    run_product_migrations,
};
use aster_forge_test::database::TestDatabase;
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, Statement,
};

const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.test.sqlite_step");
const FORGE_TABLE: &str = "aster_forge_sqlite_step_probe";

mod probe {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_sqlite_step_probe")]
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

/// One Forge entry, so a rolled-back run shows that the Forge entries rolled back too.
fn forge() -> ForgeMigrations {
    ForgeMigrations::new().extend(
        ForgeMigrationSet::new(DOMAIN, vec![TableSpec::of::<probe::Entity>()]).entry(
            CreateForgeTable::new(
                "m20270101_000001_sqlite_step_probe",
                ForgeTableName::new(FORGE_TABLE),
                create_probe,
                &[],
            ),
        ),
    )
}

fn lock() -> MigrationLockOptions {
    MigrationLockOptions::new("sqlite-step-test")
}

const CREATE: &str = "m20260101_000001_parents";
const REBUILD: &str = "m20260101_000002_rebuild_parent";

/// A product migration of raw `SQLite` statements, run in order.
struct Sql(&'static str, &'static [&'static str]);

impl MigrationName for Sql {
    fn name(&self) -> &str {
        self.0
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for Sql {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for statement in self.1 {
            manager.get_connection().execute_sql(statement).await?;
        }
        Ok(())
    }
}

const CREATE_STATEMENTS: &[&str] = &[
    "CREATE TABLE parent (id INTEGER PRIMARY KEY NOT NULL, name TEXT NOT NULL)",
    "CREATE TABLE child (id INTEGER PRIMARY KEY NOT NULL, \
     parent_id INTEGER NOT NULL REFERENCES parent (id))",
];

/// The `SQLite` table rebuild a product writes to change a column: new table, copy, drop the
/// old one (the parent of `child`), rename. With foreign keys on, the drop fails or detaches the
/// children.
const REBUILD_STATEMENTS: &[&str] = &[
    "CREATE TABLE parent_rebuild (id INTEGER PRIMARY KEY NOT NULL, name TEXT NOT NULL DEFAULT '')",
    "INSERT INTO parent_rebuild (id, name) SELECT id, name FROM parent",
    "DROP TABLE parent",
    "ALTER TABLE parent_rebuild RENAME TO parent",
];

/// The release before the rebuild.
struct Parents;

impl MigratorTrait for Parents {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(Sql(CREATE, CREATE_STATEMENTS))]
    }
}

/// The release with the rebuild.
struct Rebuilt;

impl MigratorTrait for Rebuilt {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(Sql(CREATE, CREATE_STATEMENTS)),
            Box::new(Sql(REBUILD, REBUILD_STATEMENTS)),
        ]
    }
}

/// A rebuild that fails after creating its new table.
struct BrokenRebuild;

impl MigratorTrait for BrokenRebuild {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(Sql(CREATE, CREATE_STATEMENTS)),
            Box::new(Sql(
                REBUILD,
                &[
                    "CREATE TABLE parent_rebuild (id INTEGER PRIMARY KEY NOT NULL)",
                    "INSERT INTO parent_rebuild (id) SELECT id FROM parent",
                    "INSERT INTO no_such_table (id) VALUES (1)",
                ],
            )),
        ]
    }
}

/// A first release whose migration leaves an orphan child row behind (foreign keys are off).
struct OrphanOnCreate;

impl MigratorTrait for OrphanOnCreate {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(Sql(
            CREATE,
            &[
                "CREATE TABLE parent (id INTEGER PRIMARY KEY NOT NULL, name TEXT NOT NULL)",
                "CREATE TABLE child (id INTEGER PRIMARY KEY NOT NULL, \
                 parent_id INTEGER NOT NULL REFERENCES parent (id))",
                "INSERT INTO child (id, parent_id) VALUES (5, 99)",
            ],
        ))]
    }
}

async fn foreign_keys(db: &DatabaseConnection) -> ForeignKeyEnforcement {
    if scalar(db, "PRAGMA foreign_keys").await == 0 {
        ForeignKeyEnforcement::Off
    } else {
        ForeignKeyEnforcement::On
    }
}

async fn set_foreign_keys(db: &DatabaseConnection, setting: ForeignKeyEnforcement) {
    db.execute_sql(match setting {
        ForeignKeyEnforcement::On => "PRAGMA foreign_keys = ON",
        ForeignKeyEnforcement::Off => "PRAGMA foreign_keys = OFF",
    })
    .await
    .expect("set foreign keys");
    assert_eq!(foreign_keys(db).await, setting);
}

async fn scalar(db: &DatabaseConnection, sql: &str) -> i64 {
    db.query_one_raw(Statement::from_string(db.get_database_backend(), sql))
        .await
        .expect("query")
        .expect("row")
        .try_get_by_index::<i64>(0)
        .expect("integer")
}

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
}

async fn applied(db: &DatabaseConnection, migration: &str) -> bool {
    scalar(
        db,
        &format!("SELECT COUNT(*) FROM seaql_migrations WHERE version = '{migration}'"),
    )
    .await
        == 1
}

async fn foreign_key_check_rows(db: &DatabaseConnection) -> usize {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        "PRAGMA foreign_key_check",
    ))
    .await
    .expect("foreign_key_check")
    .len()
}

/// The release before the rebuild, with a parent and a child that references it.
async fn before_the_rebuild(db: &DatabaseConnection) {
    run_product_migrations::<Parents>(
        db,
        forge(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("the release before the rebuild");
    db.execute_sql("INSERT INTO parent (id, name) VALUES (1, 'kept')")
        .await
        .expect("parent row");
    db.execute_sql("INSERT INTO child (id, parent_id) VALUES (10, 1)")
        .await
        .expect("child row");
}

/// A parent table rebuilt under a referencing child keeps the child's rows and references, and
/// the connection's foreign-key setting is what it was, either way.
#[tokio::test]
async fn a_parent_table_rebuild_keeps_its_children_and_restores_the_setting() {
    for setting in [ForeignKeyEnforcement::On, ForeignKeyEnforcement::Off] {
        let database = TestDatabase::sqlite("sqlite-step");
        let db = database.connect().await;
        before_the_rebuild(&db).await;
        set_foreign_keys(&db, setting).await;

        run_product_migrations::<Rebuilt>(
            &db,
            forge(),
            &lock(),
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .await
        .expect("the rebuild runs with foreign keys off");

        assert!(applied(&db, REBUILD).await);
        assert_eq!(
            scalar(&db, "SELECT parent_id FROM child WHERE id = 10").await,
            1,
            "the child row survives the rebuild of its parent"
        );
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM parent").await, 1);
        assert_eq!(foreign_key_check_rows(&db).await, 0);
        assert_eq!(foreign_keys(&db).await, setting, "restored");
        drop(db);
        database.cleanup().await;
    }
}

/// A rebuild that fails halfway rolls back with the run: its new table is gone, it is not
/// recorded, and the foreign-key setting is restored.
#[tokio::test]
async fn a_failed_rebuild_rolls_back_and_restores_the_setting() {
    let database = TestDatabase::sqlite("sqlite-step");
    let db = database.connect().await;
    before_the_rebuild(&db).await;
    assert_eq!(
        foreign_keys(&db).await,
        ForeignKeyEnforcement::On,
        "SQLx enables them"
    );

    let error = run_product_migrations::<BrokenRebuild>(
        &db,
        forge(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("the rebuild fails");
    assert!(
        matches!(error, ForgeMigrationsError::ProductMigrations(_)),
        "{error:?}"
    );
    assert!(
        error
            .operator_detail()
            .to_string()
            .contains("no_such_table"),
        "{}",
        error.operator_detail()
    );
    assert!(!has_table(&db, "parent_rebuild").await, "rolled back");
    assert!(!applied(&db, REBUILD).await);
    assert_eq!(
        foreign_keys(&db).await,
        ForeignKeyEnforcement::On,
        "restored"
    );
    drop(db);
    database.cleanup().await;
}

/// A violation the foreign-key check finds after the product migrations (here one already in the
/// data) rolls the rebuild back and is reported row by row; the setting is restored, and once the
/// row is fixed the same run succeeds.
#[tokio::test]
async fn an_existing_violation_rolls_the_run_back_and_is_reported() {
    let database = TestDatabase::sqlite("sqlite-step");
    let db = database.connect().await;
    before_the_rebuild(&db).await;
    set_foreign_keys(&db, ForeignKeyEnforcement::Off).await;
    db.execute_sql("INSERT INTO child (id, parent_id) VALUES (11, 999)")
        .await
        .expect("an orphan child row");
    set_foreign_keys(&db, ForeignKeyEnforcement::On).await;

    let error = run_product_migrations::<Rebuilt>(
        &db,
        forge(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("the foreign-key check refuses the run");
    let ForgeMigrationsError::ForeignKeyViolations(found) = &error else {
        panic!("{error:?}");
    };
    assert_eq!(
        found.violations,
        vec![ForeignKeyViolation {
            table: "child".to_owned(),
            rowid: Some(11),
            parent: "parent".to_owned(),
            foreign_key: 0,
        }]
    );
    assert_eq!(
        error.to_string(),
        "the SQLite foreign-key check after the product migrations found 1 violation(s); the run \
         was rolled back"
    );
    assert!(!applied(&db, REBUILD).await, "the rebuild rolled back");
    assert!(!has_table(&db, "parent_rebuild").await);
    assert_eq!(
        foreign_key_check_rows(&db).await,
        1,
        "the existing violation is left as it was"
    );
    assert_eq!(
        foreign_keys(&db).await,
        ForeignKeyEnforcement::On,
        "restored"
    );

    db.execute_sql("DELETE FROM child WHERE id = 11")
        .await
        .expect("fix the row");
    run_product_migrations::<Rebuilt>(
        &db,
        forge(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("the run succeeds once the data is consistent");
    assert!(applied(&db, REBUILD).await);
    drop(db);
    database.cleanup().await;
}

/// A violation rolls back the whole run, the Forge entries included: on a new database nothing
/// is left, not even the Forge history.
#[tokio::test]
async fn a_violation_rolls_back_the_forge_entries_too() {
    let database = TestDatabase::sqlite("sqlite-step");
    let db = database.connect().await;

    let error = run_product_migrations::<OrphanOnCreate>(
        &db,
        forge(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("the orphan row is refused");
    assert!(
        matches!(error, ForgeMigrationsError::ForeignKeyViolations(_)),
        "{error:?}"
    );
    for table in [FORGE_TABLE, FORGE_MIGRATION_TABLE, "parent", "child"] {
        assert!(!has_table(&db, table).await, "{table} rolled back");
    }
    assert_eq!(
        foreign_keys(&db).await,
        ForeignKeyEnforcement::On,
        "restored"
    );
    drop(db);
    database.cleanup().await;
}

/// A start that applies no product migration does not run the check: a violation unrelated to
/// any migration does not stop the service from starting.
#[tokio::test]
async fn no_product_migration_no_foreign_key_check() {
    let database = TestDatabase::sqlite("sqlite-step");
    let db = database.connect().await;
    run_product_migrations::<Rebuilt>(
        &db,
        forge(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("current");
    set_foreign_keys(&db, ForeignKeyEnforcement::Off).await;
    db.execute_sql("INSERT INTO child (id, parent_id) VALUES (12, 999)")
        .await
        .expect("an orphan child row");
    set_foreign_keys(&db, ForeignKeyEnforcement::On).await;

    run_product_migrations::<Rebuilt>(
        &db,
        forge(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("nothing to apply, nothing checked");
    assert_eq!(foreign_key_check_rows(&db).await, 1);
    assert_eq!(foreign_keys(&db).await, ForeignKeyEnforcement::On);
    drop(db);
    database.cleanup().await;
}

/// A pool of more than one connection is refused before the connection is touched: no history
/// table.
#[tokio::test]
async fn a_multi_connection_pool_is_refused_before_anything_runs() {
    let database = TestDatabase::sqlite("sqlite-step");
    let mut options = ConnectOptions::new(database.url());
    options.max_connections(2).min_connections(1);
    let db = Database::connect(options).await.expect("connect");

    let error = run_product_migrations::<Rebuilt>(
        &db,
        forge(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("two connections");
    assert!(
        matches!(
            error,
            ForgeMigrationsError::SqliteWriterPool {
                max_connections: Some(2)
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "SQLite migrations need a writer pool of exactly one connection"
    );
    assert!(!has_table(&db, "seaql_migrations").await);
    assert!(!has_table(&db, FORGE_MIGRATION_TABLE).await);
    drop(db);
    database.cleanup().await;
}
