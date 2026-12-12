//! `AddForgeColumns` on `SQLite`, `PostgreSQL` and `MySQL`: a table created by a create entry and
//! extended by an add entry equals its entity whether both ran together or the add entry ran
//! later; a rerun is a no-op; an interrupted add entry completes; and a writer that only knows the
//! pre-add columns still inserts and reads afterwards (rolling deploys). `PostgreSQL` and `MySQL`
//! need `database-container-tests`.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
#![expect(
    clippy::disallowed_methods,
    reason = "test fixture tables: raw column types on purpose (#713)"
)]

use aster_forge_db::schema::TableSpec;

use aster_forge_db_migration::testing::{
    EntityTable, assert_expand_only, assert_forge_identifiers, assert_schema_equals_entities,
};
use aster_forge_db_migration::{
    AddForgeColumns, AddedColumn, CreateForgeTable, FORGE_MIGRATION_TABLE, ForgeIndex,
    ForgeMigrationSet, ForgeMigrations, ForgeTableName, MigrationLockOptions, ddl,
    run_product_migrations,
};
use aster_forge_test::database::TestDatabase;
#[cfg(feature = "database-container-tests")]
use aster_forge_test::suite::TestContainerSuite;
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait, Set,
    Statement,
};

/// The suite whose shared containers these tests' databases live on.
#[cfg(feature = "database-container-tests")]
const SUITE: &str = "aster-forge-db-migration-forge";

const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.test.addcolumns");
const TABLE: &str = "aster_forge_add_probe";
const STATUS_INDEX: &str = "idx_aster_forge_add_probe_status";

/// The table before the add entry: what an old binary knows.
mod v1 {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_add_probe")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        #[sea_orm(column_type = "String(StringLen::N(64))")]
        pub name: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// The table after the add entry: what the new binary knows.
mod v2 {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_add_probe")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        #[sea_orm(column_type = "String(StringLen::N(64))")]
        pub name: String,
        #[sea_orm(column_type = "Text", nullable)]
        pub note: Option<String>,
        #[sea_orm(column_type = "String(StringLen::N(16))", default_value = "new")]
        pub status: String,
        #[sea_orm(default_value = 0)]
        pub tries: i32,
        pub seen_at: Option<DateTimeUtc>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    let _ = backend;
    Table::create()
        .table(Alias::new(TABLE))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new("id"))
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(ColumnDef::new(Alias::new("name")).string_len(64).not_null())
        .to_owned()
}

const CREATE: CreateForgeTable = CreateForgeTable::new(
    "m20270101_000001_add_probe",
    ForgeTableName::new(TABLE),
    create,
    &[],
);

fn columns(backend: DatabaseBackend) -> Vec<AddedColumn> {
    vec![
        AddedColumn::nullable("note", ColumnType::Text),
        AddedColumn::with_default("status", ColumnType::String(StringLen::N(16)), "new"),
        AddedColumn::with_default("tries", ColumnType::Integer, 0),
        AddedColumn::nullable("seen_at", ddl::timestamp_type(backend)),
    ]
}

const ADD: AddForgeColumns = AddForgeColumns::new(
    "m20270101_000002_add_probe_status",
    ForgeTableName::new(TABLE),
    columns,
    &[ForgeIndex::new(STATUS_INDEX, &["status"])],
);

fn before() -> ForgeMigrations {
    ForgeMigrations::new()
        .extend(ForgeMigrationSet::new(DOMAIN, vec![TableSpec::of::<v1::Entity>()]).entry(CREATE))
}

fn after() -> ForgeMigrations {
    ForgeMigrations::new().extend(
        ForgeMigrationSet::new(DOMAIN, vec![TableSpec::of::<v2::Entity>()])
            .entry(CREATE)
            .entry(ADD),
    )
}

struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

async fn migrate(db: &DatabaseConnection, forge: ForgeMigrations) {
    run_product_migrations::<NoProduct>(
        db,
        forge,
        &MigrationLockOptions::new("add-columns-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("Forge migrations");
}

fn v2_table() -> Vec<EntityTable> {
    vec![EntityTable::of::<v2::Entity>().index(STATUS_INDEX, &["status"])]
}

fn v1_table() -> Vec<EntityTable> {
    vec![EntityTable::of::<v1::Entity>()]
}

async fn history_rows(db: &DatabaseConnection) -> i64 {
    let row = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT COUNT(*) FROM {FORGE_MIGRATION_TABLE}"),
        ))
        .await
        .expect("history")
        .expect("a count");
    row.try_get_by_index::<i64>(0).expect("count")
}

async fn insert_old(db: &DatabaseConnection, name: &str) -> i64 {
    v1::ActiveModel {
        name: Set(name.to_owned()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("an old writer inserts")
    .id
}

/// Three fresh file-backed `SQLite` databases for `scenario`.
async fn on_sqlite(scenario: impl AsyncFnOnce(&[DatabaseConnection; 3])) {
    let handles = (0..3)
        .map(|_| TestDatabase::sqlite("add-columns"))
        .collect();
    on_databases(handles, scenario).await;
}

/// `scenario` on a connection to each of the three `handles`, which are dropped afterwards.
async fn on_databases(
    handles: Vec<TestDatabase>,
    scenario: impl AsyncFnOnce(&[DatabaseConnection; 3]),
) {
    let mut databases = Vec::new();
    for handle in &handles {
        databases.push(handle.connect().await);
    }
    let databases: [DatabaseConnection; 3] = databases.try_into().expect("three databases");
    scenario(&databases).await;
    for db in databases {
        db.close().await.expect("close");
    }
    for handle in handles {
        handle.cleanup().await;
    }
}

/// Three fresh databases on a shared container for `scenario`, dropped afterwards.
#[cfg(feature = "database-container-tests")]
async fn on_container(
    backend: DatabaseBackend,
    scenario: impl AsyncFnOnce(&[DatabaseConnection; 3]),
) {
    let suite = TestContainerSuite::new(SUITE);
    let mut handles = Vec::new();
    for _ in 0..3 {
        handles.push(if backend == DatabaseBackend::Postgres {
            TestDatabase::postgres(&suite, "add_columns").await
        } else {
            TestDatabase::mysql(&suite, "add_columns").await
        });
    }
    on_databases(handles, scenario).await;
}

/// Fresh: both entries together equal the new entity, and a rerun records nothing.
async fn fresh([migrated, expected, _]: &[DatabaseConnection; 3]) {
    migrate(migrated, after()).await;
    assert_schema_equals_entities(migrated, expected, ForgeMigrations::new(), v2_table()).await;
    let recorded = history_rows(migrated).await;
    migrate(migrated, after()).await;
    assert_eq!(
        history_rows(migrated).await,
        recorded,
        "a rerun records nothing"
    );
}

/// Upgrade: the create entry ran in an earlier release, with rows; the add entry runs now. Old
/// rows get NULL or the default; a writer that only knows the pre-add columns still inserts and
/// reads (a rolling deploy); the new writer writes the new columns.
async fn upgrade_with_an_old_writer([migrated, expected, _]: &[DatabaseConnection; 3]) {
    let db = migrated;
    migrate(db, before()).await;
    let old = insert_old(db, "before the add entry").await;
    migrate(db, after()).await;
    assert_schema_equals_entities(db, expected, ForgeMigrations::new(), v2_table()).await;
    let row = v2::Entity::find_by_id(old)
        .one(db)
        .await
        .expect("read")
        .expect("the existing row");
    assert_eq!(
        (row.note, row.status.as_str(), row.tries, row.seen_at),
        (None, "new", 0, None),
        "existing rows get NULL or the default"
    );
    let written = insert_old(db, "an old writer, after the add entry").await;
    let read = v1::Entity::find_by_id(written)
        .one(db)
        .await
        .expect("an old reader reads")
        .expect("its row");
    assert_eq!(read.name, "an old writer, after the add entry");
    let new_view = v2::Entity::find_by_id(written)
        .one(db)
        .await
        .expect("read")
        .expect("the row");
    assert_eq!((new_view.status.as_str(), new_view.tries), ("new", 0));
    let mut model: v2::ActiveModel = new_view.into();
    model.status = Set("seen".to_owned());
    model.note = Set(Some("a note".to_owned()));
    let updated = model.update(db).await.expect("the new writer");
    assert_eq!(
        (updated.status.as_str(), updated.note.as_deref()),
        ("seen", Some("a note"))
    );
}

/// Interrupted after the first column, before the entry was recorded: the rerun adds only what is
/// missing. `down` then restores the old shape.
async fn interrupted_after_a_column_then_down(
    [migrated, expected, expected_v1]: &[DatabaseConnection; 3],
) {
    migrate(migrated, before()).await;
    let first = &columns(migrated.get_database_backend())[0];
    migrated
        .execute(&ADD.add_column_statement(first))
        .await
        .expect("the first column, as an interrupted run left it");
    migrate(migrated, after()).await;
    assert_schema_equals_entities(migrated, expected, ForgeMigrations::new(), v2_table()).await;
    ADD.down(&SchemaManager::new(migrated)).await.expect("down");
    assert_schema_equals_entities(migrated, expected_v1, ForgeMigrations::new(), v1_table()).await;
}

/// Interrupted after every column and the index: the rerun finds them all and only records the
/// entry (`MySQL` would refuse a second index of the same name).
async fn interrupted_after_everything([migrated, expected, _]: &[DatabaseConnection; 3]) {
    migrate(migrated, before()).await;
    for column in columns(migrated.get_database_backend()) {
        migrated
            .execute(&ADD.add_column_statement(&column))
            .await
            .expect("a column, as an interrupted run left it");
    }
    for index in ADD.indexes() {
        migrated
            .execute(&ADD.index_statement(index))
            .await
            .expect("the index, as an interrupted run left it");
    }
    migrate(migrated, after()).await;
    assert_schema_equals_entities(migrated, expected, ForgeMigrations::new(), v2_table()).await;
}

#[test]
fn the_entries_are_expand_only_with_forge_identifiers() {
    assert_expand_only(&ADD);
    assert_forge_identifiers(&ADD);
    assert_forge_identifiers(&CREATE);
}

#[tokio::test]
async fn sqlite_fresh() {
    on_sqlite(fresh).await;
}

#[tokio::test]
async fn sqlite_upgrade_with_an_old_writer() {
    on_sqlite(upgrade_with_an_old_writer).await;
}

#[tokio::test]
async fn sqlite_interrupted_after_a_column_then_down() {
    on_sqlite(interrupted_after_a_column_then_down).await;
}

#[tokio::test]
async fn sqlite_interrupted_after_everything() {
    on_sqlite(interrupted_after_everything).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_fresh() {
    on_container(DatabaseBackend::Postgres, fresh).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_upgrade_with_an_old_writer() {
    on_container(DatabaseBackend::Postgres, upgrade_with_an_old_writer).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_interrupted_after_a_column_then_down() {
    on_container(
        DatabaseBackend::Postgres,
        interrupted_after_a_column_then_down,
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_interrupted_after_everything() {
    on_container(DatabaseBackend::Postgres, interrupted_after_everything).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_fresh() {
    on_container(DatabaseBackend::MySql, fresh).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_upgrade_with_an_old_writer() {
    on_container(DatabaseBackend::MySql, upgrade_with_an_old_writer).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_interrupted_after_a_column_then_down() {
    on_container(DatabaseBackend::MySql, interrupted_after_a_column_then_down).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_interrupted_after_everything() {
    on_container(DatabaseBackend::MySql, interrupted_after_everything).await;
}
