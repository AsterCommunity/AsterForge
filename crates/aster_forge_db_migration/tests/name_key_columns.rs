//! `NameKeyColumns` and `ddl::name_key` on `SQLite`, `PostgreSQL` and `MySQL`: the preflight
//! refuses and lists rows that share a key within their scope without the key column and without
//! changing anything; the fill refuses the same and writes nothing; once the rows are renamed it
//! fills every key in statements of the bind limit, a rerun writes nothing and repairs what
//! differs; the filled key column holds a unique index that refuses a case- or form-only
//! duplicate in the same scope and nowhere else; and `NameKey` reads and writes as an entity
//! field.

use aster_forge_db_migration::{
    NameKeyColumns, NameKeyColumnsError, NameKeyFill, NameKeyTable, ddl,
};
use aster_forge_test::database::TestDatabase;
#[cfg(feature = "database-container-tests")]
use aster_forge_test::suite::TestContainerSuite;
use aster_forge_validation::name_key::{FoldedName, NameKey};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ActiveModelTrait, DatabaseBackend, DatabaseConnection, EntityTrait, QueryOrder, Set, Statement,
};

/// The suite whose shared containers these tests' databases live on.
#[cfg(feature = "database-container-tests")]
const SUITE: &str = "aster-forge-db-migration-forge";

const TABLE: &str = "name_key_probe";
const UNIQUE: &str = "idx_name_key_probe_unique_live_name";

/// A product table after the upgrade: the name as written, its key, and the scope of the unique
/// index (the folder, and `live`, 1 or `NULL`).
mod probe {
    use aster_forge_validation::name_key::NameKey;
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "name_key_probe")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub name: String,
        pub folder_id: i64,
        pub live: Option<i16>,
        pub name_key: Option<NameKey>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

fn names() -> NameKeyColumns {
    NameKeyColumns::new().table(
        NameKeyTable::new(TABLE, "id", "name", "name_key")
            .scope(Expr::col(Alias::new("folder_id")))
            .scope(Expr::col(Alias::new("live"))),
    )
}

/// The table as an old release has it: no key column.
async fn create_old_table(db: &DatabaseConnection) {
    SchemaManager::new(db)
        .create_table(
            Table::create()
                .table(Alias::new(TABLE))
                .col(
                    ColumnDef::new(Alias::new("id"))
                        .big_integer()
                        .not_null()
                        .auto_increment()
                        .primary_key(),
                )
                .col(
                    ColumnDef::new(Alias::new("name"))
                        .string_len(255)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("folder_id"))
                        .big_integer()
                        .not_null(),
                )
                .col(ColumnDef::new(Alias::new("live")).small_integer().null())
                .to_owned(),
        )
        .await
        .expect("create the table");
}

async fn add_key_column(db: &DatabaseConnection) {
    SchemaManager::new(db)
        .alter_table(
            Table::alter()
                .table(Alias::new(TABLE))
                .add_column(ddl::name_key("name_key").null())
                .to_owned(),
        )
        .await
        .expect("add the key column");
}

async fn create_unique_index(db: &DatabaseConnection) -> Result<(), DbErr> {
    SchemaManager::new(db)
        .create_index(
            Index::create()
                .name(UNIQUE)
                .table(Alias::new(TABLE))
                .col(Alias::new("folder_id"))
                .col(Alias::new("name_key"))
                .col(Alias::new("live"))
                .unique()
                .to_owned(),
        )
        .await
}

/// Inserts rows of `(name, folder, live)` through plain SQL (an old writer: no key), in
/// statements of 500 rows.
async fn insert_old(db: &DatabaseConnection, rows: &[(&str, i64, Option<i16>)]) {
    for chunk in rows.chunks(500) {
        let mut insert = Query::insert();
        insert.into_table(Alias::new(TABLE)).columns([
            Alias::new("name"),
            Alias::new("folder_id"),
            Alias::new("live"),
        ]);
        for (name, folder, live) in chunk {
            insert.values_panic([(*name).into(), (*folder).into(), (*live).into()]);
        }
        db.execute_raw(db.get_database_backend().build(&insert))
            .await
            .expect("insert");
    }
}

async fn all(db: &DatabaseConnection) -> Vec<probe::Model> {
    probe::Entity::find()
        .order_by_asc(probe::Column::Id)
        .all(db)
        .await
        .expect("read the rows")
}

fn key(name: &str) -> NameKey {
    FoldedName::new(name).key()
}

fn refused_groups(error: NameKeyColumnsError) -> Vec<(Vec<i64>, Vec<i64>, Vec<String>)> {
    let NameKeyColumnsError::Refused { collisions } = error else {
        panic!("expected a refusal, got {error:?}");
    };
    collisions
        .into_iter()
        .map(|collision| {
            assert_eq!(collision.table, TABLE);
            (
                collision.scope,
                collision.rows.iter().map(|row| row.id).collect(),
                collision.rows.into_iter().map(|row| row.name).collect(),
            )
        })
        .collect()
}

/// The whole upgrade: preflight, key column, fill, rerun, repair and the unique index.
async fn upgrade(db: &DatabaseConnection) {
    preflight_and_refused_fill(db).await;
    rename_and_fill(db).await;
    rerun_and_repair(db).await;
    the_key_holds_the_unique_index(db).await;
}

/// Rows sharing a key in a scope: the preflight lists them without a key column, and the fill
/// refuses the same and writes no key.
async fn preflight_and_refused_fill(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    create_old_table(db).await;
    insert_old(
        db,
        &[
            ("Report.pdf", 1, Some(1)),  // 1
            ("REPORT.PDF", 1, Some(1)),  // 2: same name, same folder
            ("report.pdf", 1, None),     // 3: deleted, conflicts with nothing
            ("report.pdf", 2, Some(1)),  // 4: another folder
            ("caf\u{e9}", 3, Some(1)),   // 5
            ("cafe\u{301}", 3, Some(1)), // 6: NFD of 5
            ("stra\u{df}e", 3, Some(1)), // 7
            ("strasse.txt", 3, Some(1)), // 8: another name
            ("\u{131}ndex", 3, Some(1)), // 9
            ("INDEX", 3, Some(1)),       // 10: dotless ı is i, as on Windows
        ],
    )
    .await;

    // The preflight needs no key column and changes nothing.
    assert!(matches!(
        names().fill(&manager).await,
        Err(NameKeyColumnsError::ColumnMissing {
            table: TABLE,
            column: "name_key"
        })
    ));
    let expected = vec![
        (
            vec![1, 1],
            vec![1, 2],
            vec!["Report.pdf".to_owned(), "REPORT.PDF".to_owned()],
        ),
        (
            vec![3, 1],
            vec![5, 6],
            vec!["caf\u{e9}".to_owned(), "cafe\u{301}".to_owned()],
        ),
        (
            vec![3, 1],
            vec![9, 10],
            vec!["\u{131}ndex".to_owned(), "INDEX".to_owned()],
        ),
    ];
    let error = names().check(&manager).await.expect_err("duplicates");
    assert_eq!(refused_groups(error), expected);

    // The fill refuses the same and writes no key.
    add_key_column(db).await;
    let error = names().fill(&manager).await.expect_err("duplicates");
    assert_eq!(refused_groups(error), expected);
    assert!(all(db).await.iter().all(|row| row.name_key.is_none()));
}

/// Renamed by the operator, the fill writes every key.
async fn rename_and_fill(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    for (id, name) in [
        (2, "REPORT (2).PDF"),
        (6, "cafe\u{301} (2)"),
        (10, "INDEX2"),
    ] {
        let mut row: probe::ActiveModel = probe::Entity::find_by_id(id)
            .one(db)
            .await
            .expect("read")
            .expect("the row")
            .into();
        row.name = Set(name.to_owned());
        row.update(db).await.expect("rename");
    }
    names().check(&manager).await.expect("no duplicates left");
    assert_eq!(
        names().fill(&manager).await.expect("fill"),
        NameKeyFill { written_rows: 10 }
    );
    for row in all(db).await {
        assert_eq!(row.name_key, Some(key(&row.name)), "{row:?}");
    }
}

/// A rerun writes nothing; a key of another folding and a row an old writer added are repaired.
async fn rerun_and_repair(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    assert_eq!(
        names().fill(&manager).await.expect("rerun"),
        NameKeyFill { written_rows: 0 }
    );
    db.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        match db.get_database_backend() {
            DatabaseBackend::Postgres => "UPDATE name_key_probe SET name_key = $1 WHERE id = 4",
            _ => "UPDATE name_key_probe SET name_key = ? WHERE id = 4",
        },
        [vec![0_u8; 16].into()],
    ))
    .await
    .expect("corrupt a key");
    insert_old(db, &[("new.txt", 1, Some(1))]).await;
    assert_eq!(
        names().fill(&manager).await.expect("repair"),
        NameKeyFill { written_rows: 2 }
    );
    for row in all(db).await {
        assert_eq!(row.name_key, Some(key(&row.name)), "{row:?}");
    }
}

/// The key holds the unique index: a case- or form-only duplicate is refused in the same folder
/// among live rows, and allowed in another folder or deleted.
async fn the_key_holds_the_unique_index(db: &DatabaseConnection) {
    create_unique_index(db).await.expect("the unique index");
    let insert = |name: &str, folder_id: i64, live: Option<i16>| probe::ActiveModel {
        name: Set(name.to_owned()),
        folder_id: Set(folder_id),
        live: Set(live),
        name_key: Set(Some(key(name))),
        ..Default::default()
    };
    for (name, folder, live) in [
        ("rEpOrT.pDf", 1, Some(1)),
        ("CAF\u{c9}", 3, Some(1)),
        ("CAFE\u{301}", 3, Some(1)),
        ("STRASSE", 3, Some(1)),
    ] {
        let error = insert(name, folder, live)
            .insert(db)
            .await
            .expect_err("a duplicate name");
        assert_eq!(
            aster_forge_db::database_error_kind(&error),
            Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint),
            "{name:?}"
        );
    }
    for (name, folder, live) in [
        ("rEpOrT.pDf", 9, Some(1)),
        ("rEpOrT.pDf", 1, None),
        ("Report.pdf.bak", 1, Some(1)),
    ] {
        insert(name, folder, live).insert(db).await.expect(name);
    }
}

/// More rows than one statement takes on any backend (32,767 on `PostgreSQL` and `MySQL`, 16,383
/// on `SQLite`): the fill splits its writes and fills every key.
async fn many_rows(db: &DatabaseConnection) {
    create_old_table(db).await;
    add_key_column(db).await;
    let labels: Vec<String> = (0..40_000)
        .map(|index| format!("File {index}.TXT"))
        .collect();
    let rows: Vec<(&str, i64, Option<i16>)> = labels
        .iter()
        .map(|label| (label.as_str(), 1, Some(1)))
        .collect();
    insert_old(db, &rows).await;
    let manager = SchemaManager::new(db);
    assert_eq!(
        names().fill(&manager).await.expect("fill"),
        NameKeyFill {
            written_rows: 40_000
        }
    );
    let stored = all(db).await;
    assert_eq!(stored.len(), 40_000);
    for row in stored {
        assert_eq!(row.name_key, Some(key(&row.name)), "{}", row.id);
    }
    create_unique_index(db).await.expect("the unique index");
}

/// A missing table is refused before anything reads rows.
async fn missing_table(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    assert!(matches!(
        names().check(&manager).await,
        Err(NameKeyColumnsError::TableMissing { table: TABLE })
    ));
}

async fn on(handle: TestDatabase, scenario: impl AsyncFnOnce(&DatabaseConnection)) {
    let db = handle.connect().await;
    scenario(&db).await;
    db.close().await.expect("close");
    handle.cleanup().await;
}

#[cfg(feature = "database-container-tests")]
async fn postgres() -> TestDatabase {
    TestDatabase::postgres(&TestContainerSuite::new(SUITE), "name_key").await
}

#[cfg(feature = "database-container-tests")]
async fn mysql() -> TestDatabase {
    TestDatabase::mysql(&TestContainerSuite::new(SUITE), "name_key").await
}

#[tokio::test]
async fn sqlite_upgrade() {
    on(TestDatabase::sqlite("name-key"), upgrade).await;
}

#[tokio::test]
async fn sqlite_many_rows() {
    on(TestDatabase::sqlite("name-key"), many_rows).await;
}

#[tokio::test]
async fn sqlite_missing_table() {
    on(TestDatabase::sqlite("name-key"), missing_table).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_upgrade() {
    on(postgres().await, upgrade).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_many_rows() {
    on(postgres().await, many_rows).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_missing_table() {
    on(postgres().await, missing_table).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_upgrade() {
    on(mysql().await, upgrade).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_many_rows() {
    on(mysql().await, many_rows).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_missing_table() {
    on(mysql().await, missing_table).await;
}
