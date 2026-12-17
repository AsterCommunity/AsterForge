//! `NameKeyColumns` and `ddl::name_key` on `SQLite`, `PostgreSQL` and `MySQL`: the preflight
//! refuses and lists rows that share a key within their scope without the key column and without
//! changing anything; the fill refuses the same and writes nothing; once the rows are renamed it
//! fills every key in statements of the bind limit, a rerun writes nothing and repairs what
//! differs; the filled key column holds a unique index that refuses a case- or form-only
//! duplicate in the same scope and nowhere else; `NameKey` reads and writes as an entity field
//! of a model that derives `serde` as the products' do; a writer waits while `fill` holds the
//! table (`PostgreSQL`, `MySQL`); and an id column that repeats is refused. The preflight runs in
//! a product's upgrade preflight (#874): its refusal comes back typed from the run's error, with
//! the rows only in the operator detail.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "test fixture tables: raw column types on purpose (#713)"
)]

use aster_forge_db::ExecuteSql as _;
use aster_forge_db_migration::{
    ForgeMigrations, ForgeMigrationsError, ForgeMigrationsErrorKind, MigrationLockOptions,
    NameKeyColumns, NameKeyColumnsError, NameKeyFill, NameKeyRefusal, NameKeyTable,
    PendingProductMigrations, PreflightConnection, PreflightFuture, PreflightRefusal, ddl,
    run_product_migrations,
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

/// The same table as a product's entity sees it once the key column is `NOT NULL`: deriving
/// `serde` as the products' entities do.
mod filled {
    use aster_forge_validation::name_key::NameKey;
    use sea_orm::entity::prelude::*;

    #[derive(
        Clone, Debug, PartialEq, Eq, DeriveEntityModel, serde::Serialize, serde::Deserialize,
    )]
    #[sea_orm(table_name = "name_key_probe")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub name: String,
        pub folder_id: i64,
        pub live: Option<i16>,
        pub name_key: NameKey,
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

fn refused_groups(refusal: NameKeyRefusal) -> Vec<(Vec<i64>, Vec<i64>, Vec<String>)> {
    refusal
        .collisions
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
    let refusal = names()
        .check(&PreflightConnection::new(db))
        .await
        .expect("the check")
        .expect("duplicates");
    assert_eq!(refused_groups(refusal), expected);
    the_preflight_hook_refuses(db, &expected).await;

    // The fill refuses the same and writes no key.
    add_key_column(db).await;
    let error = names().fill(&manager).await.expect_err("duplicates");
    let NameKeyColumnsError::Refused(refusal) = error else {
        panic!("expected a refusal, got {error:?}");
    };
    assert_eq!(refused_groups(refusal), expected);
    assert!(all(db).await.iter().all(|row| row.name_key.is_none()));
}

/// The product migration the preflight below guards: it would add the key column.
struct AddNameKeys;

impl MigrationName for AddNameKeys {
    fn name(&self) -> &'static str {
        "m20270101_000001_add_name_keys"
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for AddNameKeys {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        names().fill(manager).await?;
        Ok(())
    }
}

struct Product;

impl MigratorTrait for Product {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(AddNameKeys)]
    }
}

/// A product's preflight, as `AsterYggdrasil` writes it: the check while its migration is
/// pending, its refusal pushed with the others.
fn preflight<'a>(
    db: PreflightConnection<'a>,
    pending: &'a PendingProductMigrations,
) -> PreflightFuture<'a> {
    Box::pin(async move {
        let mut refusal = PreflightRefusal::new();
        if pending.contains("m20270101_000001_add_name_keys")
            && let Some(refused) = names().check(&db).await?
        {
            refusal.push(refused);
        }
        refusal.finish()
    })
}

/// A preflight whose check is configured with a name that is no identifier.
fn misconfigured<'a>(
    db: PreflightConnection<'a>,
    _pending: &'a PendingProductMigrations,
) -> PreflightFuture<'a> {
    Box::pin(async move {
        let mut refusal = PreflightRefusal::new();
        let check = NameKeyColumns::new().table(NameKeyTable::new("bad-name", "id", "name", "key"));
        if let Some(refused) = check.check(&db).await? {
            refusal.push(refused);
        }
        refusal.finish()
    })
}

/// A check that does not fit the database is the product's misconfiguration, typed, not a failed
/// statement: `PreflightUnfit`, of kind `Misconfigured`, holding the check's own error.
async fn a_misconfigured_check_is_unfit(db: &DatabaseConnection) {
    let error = run_product_migrations::<Product>(
        db,
        ForgeMigrations::new(),
        &MigrationLockOptions::new("name-key-preflight").with_preflight(misconfigured),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("the check does not fit");
    let ForgeMigrationsError::PreflightUnfit(unfit) = &error else {
        panic!("expected the check's misconfiguration, got {error:?}");
    };
    assert!(
        matches!(
            unfit.downcast_ref::<NameKeyColumnsError>(),
            Some(NameKeyColumnsError::InvalidName { name: "bad-name" })
        ),
        "{unfit:?}"
    );
    assert_eq!(error.kind(), ForgeMigrationsErrorKind::Misconfigured);
}

/// The run calls the preflight before anything changes: its refusal comes back as the product
/// pushed it, `Display` names no stored name, and the operator detail lists the rows.
async fn the_preflight_hook_refuses(
    db: &DatabaseConnection,
    expected: &[(Vec<i64>, Vec<i64>, Vec<String>)],
) {
    let error = run_product_migrations::<Product>(
        db,
        ForgeMigrations::new(),
        &MigrationLockOptions::new("name-key-preflight").with_preflight(preflight),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("the preflight refuses");
    assert_eq!(error.kind(), ForgeMigrationsErrorKind::RefusedData);
    let ForgeMigrationsError::PreflightRefused(refusal) = &error else {
        panic!("expected the preflight's refusal, got {error:?}");
    };
    let refused: Vec<NameKeyRefusal> = refusal
        .refused()
        .map(|refused| {
            let refused: &(dyn std::error::Error + 'static) = refused;
            refused
                .downcast_ref::<NameKeyRefusal>()
                .expect("the product's own type")
                .clone()
        })
        .collect();
    let [only] = <[NameKeyRefusal; 1]>::try_from(refused).expect("one refusal");
    assert_eq!(refused_groups(only), expected);
    assert!(!error.to_string().contains("REPORT.PDF"), "{error}");
    let detail = error.operator_detail().to_string();
    assert!(detail.contains("id 2 (\"REPORT.PDF\")"), "{detail}");
    assert!(
        !SchemaManager::new(db)
            .has_table("seaql_migrations")
            .await
            .expect("table check"),
        "nothing was created"
    );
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
    assert_eq!(
        names()
            .check(&PreflightConnection::new(db))
            .await
            .expect("the check"),
        None,
        "no duplicates left"
    );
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

/// A missing table is refused before anything reads rows, and an id column that repeats before
/// any key is written.
async fn refusals(db: &DatabaseConnection) {
    a_misconfigured_check_is_unfit(db).await;
    let manager = SchemaManager::new(db);
    assert!(matches!(
        names().check(&PreflightConnection::new(db)).await,
        Err(NameKeyColumnsError::TableMissing { table: TABLE })
    ));
    for sql in [
        "CREATE TABLE name_key_loose (id bigint NOT NULL, name varchar(64) NOT NULL, \
         name_key varchar(16) NULL)",
        "INSERT INTO name_key_loose (id, name) VALUES (1, 'a'), (2, 'b'), (2, 'c'), (3, 'd')",
    ] {
        db.execute_sql(sql).await.expect(sql);
    }
    let loose = || {
        NameKeyColumns::new().table(NameKeyTable::new(
            "name_key_loose",
            "id",
            "name",
            "name_key",
        ))
    };
    for result in [
        loose()
            .check(&PreflightConnection::new(db))
            .await
            .map(|_| ()),
        loose().fill(&manager).await.map(|_| ()),
    ] {
        assert!(
            matches!(
                result,
                Err(NameKeyColumnsError::IdNotUnique {
                    table: "name_key_loose",
                    id: 2
                })
            ),
            "{result:?}"
        );
    }
}

/// A product's entity with a `NOT NULL` key derives `serde`: a filled row writes its key as hex
/// and reads its own output back.
async fn the_model_derives_serde(db: &DatabaseConnection) {
    create_old_table(db).await;
    add_key_column(db).await;
    insert_old(db, &[("STRASSE", 1, Some(1))]).await;
    names().fill(&SchemaManager::new(db)).await.expect("fill");
    let row = filled::Entity::find()
        .one(db)
        .await
        .expect("read")
        .expect("the row");
    assert_eq!(row.name_key, key("straße"));
    let json = serde_json::to_value(&row).expect("serialize");
    assert_eq!(
        json.get("name_key"),
        Some(&serde_json::json!("d58e0cc72230d39cd20af0e05905cb22")),
        "{json}"
    );
    let read: filled::Model = serde_json::from_value(json).expect("deserialize");
    assert_eq!(read, row);
}

/// What an insert does while `fill` holds the table.
#[cfg(feature = "database-container-tests")]
#[derive(Clone, Copy)]
enum InsertDuringFill {
    /// It waits for the commit (`PostgreSQL`'s `LOCK TABLE`).
    Waits,
    /// It goes in at once (`MySQL`: `fill`'s `FOR UPDATE` locks the rows it reads, and Forge's
    /// write transactions are `READ COMMITTED`, #799, so no gap lock holds the insert off).
    GoesIn,
}

/// A writer that adds a row while `fill` holds the table: on `PostgreSQL` it waits for the
/// commit, on `MySQL` it goes in at once. Either way the row is not one `fill` read, so it is left
/// without its key, as a row an old writer adds after `fill` is: only stopping the product's
/// instances keeps rows out until the unique index exists.
#[cfg(feature = "database-container-tests")]
async fn an_insert_during_fill(handle: &TestDatabase, insert: InsertDuringFill) {
    use aster_forge_db::testing::interleave::Scenario;
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use sea_orm_migration::sea_orm::{ConnectOptions, Database};

    let db = handle.connect().await;
    create_old_table(&db).await;
    add_key_column(&db).await;
    insert_old(
        &db,
        &[("Report.pdf", 1, Some(1)), ("notes.txt", 1, Some(1))],
    )
    .await;
    let connect = || async {
        let mut options = ConnectOptions::new(handle.url());
        options.max_connections(1);
        Database::connect(options).await.expect("a connection")
    };

    let scenario = Scenario::new();
    let locked = scenario.arm("name_key_columns.locked").expect("arm");
    let filler_db = connect().await;
    let filler = scenario.spawn("filler", async move {
        let filled = names().fill(&SchemaManager::new(&filler_db)).await;
        filler_db.close().await.expect("close");
        filled
    });
    let holding = locked.reached().await.expect("fill holds the table");

    let writer_db = connect().await;
    let session = Session::of(&writer_db)
        .await
        .expect("session")
        .expect("a network backend");
    let mut writer = tokio::spawn(async move {
        let inserted = writer_db
            .execute_sql(
                "INSERT INTO name_key_probe (name, folder_id, live) VALUES ('REPORT.PDF', 1, 1)",
            )
            .await
            .map(|_| ());
        writer_db.close().await.expect("close");
        inserted
    });
    match insert {
        InsertDuringFill::Waits => {
            wait_for_lock_waiter(&db, &[session], &mut writer, "the insert waits").await;
            holding.release();
            writer
                .await
                .expect("task")
                .expect("the insert goes in after the commit");
        }
        InsertDuringFill::GoesIn => {
            writer
                .await
                .expect("task")
                .expect("the insert goes in while fill holds the table");
            holding.release();
        }
    }
    let outcome = filler.join().await.expect("filler").expect("fill");
    assert_eq!(outcome, NameKeyFill { written_rows: 2 });
    let rows = all(&db).await;
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows.iter()
            .map(|row| row.name_key.is_some())
            .collect::<Vec<_>>(),
        [true, true, false],
        "the row inserted meanwhile was not read by the fill"
    );
    db.close().await.expect("close");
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
async fn sqlite_refusals() {
    on(TestDatabase::sqlite("name-key"), refusals).await;
}

#[tokio::test]
async fn sqlite_serde() {
    on(TestDatabase::sqlite("name-key"), the_model_derives_serde).await;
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
async fn postgres_refusals() {
    on(postgres().await, refusals).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_writers_wait_for_the_fill() {
    let handle = postgres().await;
    an_insert_during_fill(&handle, InsertDuringFill::Waits).await;
    handle.cleanup().await;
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
async fn mysql_refusals() {
    on(mysql().await, refusals).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_inserts_during_fill_stay_keyless() {
    let handle = mysql().await;
    an_insert_during_fill(&handle, InsertDuringFill::GoesIn).await;
    handle.cleanup().await;
}
