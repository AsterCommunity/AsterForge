//! The parent keys of [`LegacyImport`] ([`ParentKey`]), on every backend: legacy rows whose parent
//! is not in the parent table yet are refused before anything changes, listing every missing
//! parent id once; a missing parent table misses them all; with the parents in place the import
//! runs. `SQLite` always runs (in this container test target); `PostgreSQL` and `MySQL` use the
//! shared test services.

use aster_forge_db::ExecuteSql as _;

use aster_forge_db_migration::legacy::{
    DerivedColumn, DerivedValue, LegacyImport, LegacyImportError, LegacyImportOutcome, ParentKey,
};
use aster_forge_test::database::TestDatabase;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

/// The suite whose shared containers these tests' databases live on.
const SUITE: &str = "aster-forge-db-migration-forge";

/// The parent table (a Forge table in the products: the account table).
const OWNERS: &str = "aster_forge_owners";
/// A legacy table whose rows name an owner as `owner`.
const CHILDREN: &str = "legacy_children";
/// Its Forge table, which names the owner as `owner_id`.
const FORGE_CHILDREN: &str = "aster_forge_children";

fn children_import() -> LegacyImport {
    LegacyImport::new(CHILDREN, FORGE_CHILDREN, &["id"], &["id"])
        .derived_columns(&[DerivedColumn {
            column: "owner_id",
            value: DerivedValue::Column { from: "owner" },
        }])
        .parents(&[ParentKey {
            column: "owner_id",
            table: OWNERS,
            parent_column: "id",
        }])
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

fn id_column() -> ColumnDef {
    ColumnDef::new(Alias::new("id"))
        .big_integer()
        .not_null()
        .primary_key()
        .to_owned()
}

/// Whether [`create_tables`] creates the owners table too.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Owners {
    Created,
    Missing,
}

async fn create_tables(db: &DatabaseConnection, owners: Owners) {
    let manager = SchemaManager::new(db);
    if owners == Owners::Created {
        manager
            .create_table(
                Table::create()
                    .table(Alias::new(OWNERS))
                    .col(id_column())
                    .to_owned(),
            )
            .await
            .expect("owners");
    }
    manager
        .create_table(
            Table::create()
                .table(Alias::new(CHILDREN))
                .col(id_column())
                .col(ColumnDef::new(Alias::new("owner")).big_integer().null())
                .to_owned(),
        )
        .await
        .expect("legacy children");
    manager
        .create_table(
            Table::create()
                .table(Alias::new(FORGE_CHILDREN))
                .col(id_column())
                .col(ColumnDef::new(Alias::new("owner_id")).big_integer().null())
                .to_owned(),
        )
        .await
        .expect("forge children");
    // Children 1 to 5: owners 1, 3, 2, 3 and none.
    for (id, owner) in [
        (1, Some(1_i64)),
        (2, Some(3)),
        (3, Some(2)),
        (4, Some(3)),
        (5, None),
    ] {
        db.execute(
            Query::insert()
                .into_table(Alias::new(CHILDREN))
                .columns(["id", "owner"].map(Alias::new))
                .values_panic([id.into(), owner.into()]),
        )
        .await
        .expect("legacy child");
    }
}

async fn add_owners(db: &DatabaseConnection, ids: &[i64]) {
    for id in ids {
        db.execute_sql(&format!("INSERT INTO {OWNERS} (id) VALUES ({id})"))
            .await
            .expect("owner");
    }
}

async fn drop_tables(db: &DatabaseConnection) {
    for table in [CHILDREN, FORGE_CHILDREN, OWNERS] {
        db.execute_sql(&format!("DROP TABLE IF EXISTS {table}"))
            .await
            .expect("drop");
    }
}

/// Each missing parent is listed once, ascending; a row without a parent needs none; nothing is
/// copied and the legacy table stays. With every parent present, the import copies all rows.
async fn missing_parents_are_refused_first(db: &DatabaseConnection) {
    create_tables(db, Owners::Created).await;
    add_owners(db, &[2]).await;
    let manager = SchemaManager::new(db);
    let error = children_import()
        .run(&manager)
        .await
        .expect_err("owners missing");
    assert!(
        matches!(
            &error,
            LegacyImportError::MissingParents { legacy_table, column: "owner_id", parent_table: OWNERS, ids }
                if legacy_table == CHILDREN && ids == &[1, 3]
        ),
        "{error}"
    );
    assert_eq!(count(db, FORGE_CHILDREN).await, 0, "nothing copied");
    assert_eq!(count(db, CHILDREN).await, 5, "the legacy table stays");
    add_owners(db, &[1, 3]).await;
    assert_eq!(
        children_import().run(&manager).await.expect("import"),
        LegacyImportOutcome::Imported {
            inserted: 5,
            already_present: 0
        }
    );
    drop_tables(db).await;
}

/// Without the parent table every parent is missing.
async fn a_missing_parent_table_misses_every_parent(db: &DatabaseConnection) {
    create_tables(db, Owners::Missing).await;
    let error = children_import()
        .run(&SchemaManager::new(db))
        .await
        .expect_err("no owners table");
    assert!(
        matches!(&error, LegacyImportError::MissingParents { ids, .. } if ids == &[1, 2, 3]),
        "{error}"
    );
    drop_tables(db).await;
}

async fn parents_on(database: TestDatabase) {
    let db = database.connect().await;
    missing_parents_are_refused_first(&db).await;
    a_missing_parent_table_misses_every_parent(&db).await;
    db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn sqlite_parents() {
    parents_on(TestDatabase::sqlite("forge-legacy-parents")).await;
}

#[tokio::test]
async fn postgres_parents() {
    parents_on(TestDatabase::postgres(&TestContainerSuite::new(SUITE), "forge_parents").await)
        .await;
}

#[tokio::test]
async fn mysql_parents() {
    parents_on(TestDatabase::mysql(&TestContainerSuite::new(SUITE), "forge_parents").await).await;
}
