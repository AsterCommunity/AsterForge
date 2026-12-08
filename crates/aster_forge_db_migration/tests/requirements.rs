//! Migration sets that require another domain, and the foreign keys between their tables: the
//! run order on a new database, the upgrade of one migrated before the requirement existed,
//! `ON DELETE RESTRICT`, and the schema checks. `PostgreSQL` and `MySQL` need
//! `database-container-tests`.

use std::sync::Arc;

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::clock::Clock;
use aster_forge_db::schema::{ReverseDns, TableSpec};
use aster_forge_db_migration::test_support::{
    EntityTable, assert_schema_equals_entities, assert_schema_snapshot,
};
use aster_forge_db_migration::{
    CreateForgeTable, FORGE_MIGRATION_TABLE, ForgeForeignKey, ForgeMigrationSet, ForgeMigrations,
    ForgeMigrationsAssemblyError, ForgeMigrationsError, ForgeMigrationsErrorKind, ForgeTableName,
    MigrationLockOptions, run_product_migrations,
};
use aster_forge_test::database::TestDatabase;
#[cfg(feature = "database-container-tests")]
use aster_forge_test::suite::TestContainerSuite;
use aster_forge_utils::time::SystemClock;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectionTrait as _, DatabaseBackend, DatabaseConnection, Statement,
};

/// The suite whose shared containers these tests' databases live on.
#[cfg(feature = "database-container-tests")]
const SUITE: &str = "aster-forge-db-migration-requirements";

/// Sorts before the domain it requires.
const CHILD: ReverseDns = ReverseDns::new("com.astercosm.forge.test.a-child");
const PARENT: ReverseDns = ReverseDns::new("com.astercosm.forge.test.z-parent");

const PARENTS: ForgeTableName = ForgeTableName::new("aster_forge_req_parents");
const NOTES: ForgeTableName = ForgeTableName::new("aster_forge_req_notes");
const CHILDREN: ForgeTableName = ForgeTableName::new("aster_forge_req_children");
const PARENT_KEY: ForgeForeignKey = ForgeForeignKey::new(
    "fk_aster_forge_req_children_parent_id",
    "parent_id",
    PARENTS,
    "id",
);

mod parents {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_req_parents")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod notes {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_req_notes")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod children {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_req_children")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i64,
        pub parent_id: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

fn id_table(table: ForgeTableName) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(table.as_str()))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new("id"))
                .big_integer()
                .not_null()
                .primary_key(),
        )
        .to_owned()
}

const CREATE_PARENTS: CreateForgeTable =
    CreateForgeTable::new("m1_parents", PARENTS, |_| id_table(PARENTS), &[]);
const CREATE_NOTES: CreateForgeTable =
    CreateForgeTable::new("m1_notes", NOTES, |_| id_table(NOTES), &[]);
const CREATE_CHILDREN: CreateForgeTable = CreateForgeTable::new(
    "m2_children",
    CHILDREN,
    |_| {
        id_table(CHILDREN)
            .col(
                ColumnDef::new(Alias::new("parent_id"))
                    .big_integer()
                    .not_null(),
            )
            .foreign_key(&mut PARENT_KEY.statement(CHILDREN))
            .to_owned()
    },
    &[],
);

fn parent_set() -> ForgeMigrationSet {
    ForgeMigrationSet::new(PARENT, vec![TableSpec::of::<parents::Entity>()]).entry(CREATE_PARENTS)
}

/// The child domain before it referenced another one.
fn child_set_v1() -> ForgeMigrationSet {
    ForgeMigrationSet::new(CHILD, vec![TableSpec::of::<notes::Entity>()]).entry(CREATE_NOTES)
}

fn child_set() -> ForgeMigrationSet {
    ForgeMigrationSet::new(
        CHILD,
        vec![
            TableSpec::of::<notes::Entity>(),
            TableSpec::of::<children::Entity>(),
        ],
    )
    .requires(PARENT)
    .entry(CREATE_NOTES)
    .entry(CREATE_CHILDREN)
}

struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

async fn migrate(
    db: &DatabaseConnection,
    forge: ForgeMigrations,
) -> Result<(), ForgeMigrationsError> {
    run_product_migrations::<NoProduct>(
        db,
        forge,
        &MigrationLockOptions::new("aster-forge-requirements-test"),
        Clock::new(Arc::new(SystemClock)),
    )
    .await
    .map(drop)
}

/// The recorded entries, by name.
async fn history(db: &DatabaseConnection) -> Vec<String> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT version FROM {FORGE_MIGRATION_TABLE} ORDER BY version"),
    ))
    .await
    .expect("history")
    .iter()
    .map(|row| row.try_get_by_index::<String>(0).expect("version"))
    .collect()
}

/// The key holds: a child needs its parent, and a parent with a child cannot be deleted.
async fn the_key_restricts(db: &DatabaseConnection) {
    if db.get_database_backend() == DatabaseBackend::Sqlite {
        db.execute_sql("PRAGMA foreign_keys = ON")
            .await
            .expect("pragma");
    }
    let insert_child = "INSERT INTO aster_forge_req_children (id, parent_id) VALUES (1, 7)";
    assert!(db.execute_sql(insert_child).await.is_err(), "no parent");
    db.execute_sql("INSERT INTO aster_forge_req_parents (id) VALUES (7)")
        .await
        .expect("parent");
    db.execute_sql(insert_child).await.expect("child");
    let delete_parent = "DELETE FROM aster_forge_req_parents WHERE id = 7";
    assert!(db.execute_sql(delete_parent).await.is_err(), "restricted");
    db.execute_sql("DELETE FROM aster_forge_req_children")
        .await
        .expect("delete the child");
    db.execute_sql(delete_parent).await.expect("free now");
}

fn child_tables(with_key: bool) -> Vec<EntityTable> {
    let children = EntityTable::of::<children::Entity>();
    vec![
        EntityTable::of::<notes::Entity>(),
        if with_key {
            children.foreign_key(PARENT_KEY)
        } else {
            children
        },
    ]
}

async fn contract(databases: [TestDatabase; 4]) {
    let [fresh, upgraded, expected, undeclared] = databases;
    let (fresh_db, upgraded_db) = (fresh.connect().await, upgraded.connect().await);
    let (expected_db, undeclared_db) = (expected.connect().await, undeclared.connect().await);

    // A missing required domain is refused before the database is touched.
    let error = migrate(&fresh_db, ForgeMigrations::new().extend(child_set()))
        .await
        .expect_err("the parent domain is missing");
    assert_eq!(error.kind(), ForgeMigrationsErrorKind::Misconfigured);
    assert!(
        matches!(
            &error,
            ForgeMigrationsError::Assembly(
                ForgeMigrationsAssemblyError::MissingRequiredDomain { domain, required }
            ) if *domain == CHILD && *required == PARENT
        ),
        "{error:?}"
    );
    assert!(
        !SchemaManager::new(&fresh_db)
            .has_table(FORGE_MIGRATION_TABLE)
            .await
            .expect("catalog"),
        "not even the history table was created"
    );

    // A new database: the parent's entry runs first although its domain sorts last (PostgreSQL
    // and MySQL refuse a key to a missing table).
    let both = || {
        ForgeMigrations::new()
            .extend(child_set())
            .extend(parent_set())
    };
    migrate(&fresh_db, both()).await.expect("new database");

    // A deployment that ran both sets in domain order before the requirement existed: what ran
    // stays recorded, only the new entry runs, and a rerun changes nothing.
    migrate(
        &upgraded_db,
        ForgeMigrations::new()
            .extend(child_set_v1())
            .extend(parent_set()),
    )
    .await
    .expect("before the requirement");
    let before = history(&upgraded_db).await;
    assert_eq!(before.len(), 2);
    upgraded_db
        .execute_sql("INSERT INTO aster_forge_req_notes (id) VALUES (1)")
        .await
        .expect("existing data");
    migrate(&upgraded_db, both()).await.expect("upgrade");
    let after = history(&upgraded_db).await;
    assert!(before.iter().all(|entry| after.contains(entry)));
    assert_eq!(after.len(), 3);
    migrate(&upgraded_db, both()).await.expect("rerun");
    assert_eq!(history(&upgraded_db).await, after);
    assert_eq!(history(&fresh_db).await, after);
    upgraded_db
        .execute_sql("DELETE FROM aster_forge_req_notes WHERE id = 1")
        .await
        .expect("the existing table was kept");

    // Both databases have the declared schema; an undeclared key is a difference.
    let parent = || ForgeMigrations::new().extend(parent_set());
    assert_schema_equals_entities(&fresh_db, &expected_db, parent(), child_tables(true)).await;
    let (migrated, scratch) = (upgraded_db.clone(), undeclared_db.clone());
    let refused = tokio::spawn(async move {
        assert_schema_equals_entities(&migrated, &scratch, parent(), child_tables(false)).await;
    })
    .await;
    assert!(
        refused.is_err_and(|error| error.is_panic()),
        "the migrated key was not declared"
    );
    the_key_restricts(&fresh_db).await;
    the_key_restricts(&upgraded_db).await;

    for (db, database) in [
        (fresh_db, fresh),
        (upgraded_db, upgraded),
        (expected_db, expected),
        (undeclared_db, undeclared),
    ] {
        db.close().await.expect("close");
        database.cleanup().await;
    }
}

/// A domain that is new in the release that requires it runs before the dependent's new entry.
async fn a_new_required_domain(database: TestDatabase) {
    let db = database.connect().await;
    migrate(&db, ForgeMigrations::new().extend(child_set_v1()))
        .await
        .expect("the child alone");
    migrate(
        &db,
        ForgeMigrations::new()
            .extend(child_set())
            .extend(parent_set()),
    )
    .await
    .expect("upgrade with the new domain");
    assert_eq!(history(&db).await.len(), 3);
    the_key_restricts(&db).await;
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A crate's snapshots, with a required set from another crate: it runs first and has no
/// snapshot of its own.
#[tokio::test]
async fn snapshots_run_the_required_sets_first() {
    let directory = aster_forge_test::temp::TestTempDir::new("requirements-snapshot");
    let backend_directory = directory.path().join("sqlite");
    std::fs::create_dir_all(&backend_directory).expect("directory");
    let check = async |required: ForgeMigrations| {
        let (current, released) = (sqlite(), sqlite());
        let (current_db, released_db) = (current.connect().await, released.connect().await);
        let path = directory.path().to_owned();
        tokio::spawn(async move {
            assert_schema_snapshot(&current_db, &released_db, required, [child_set()], &path).await;
        })
        .await
        .expect_err("no snapshot is committed for these tables")
        .into_panic()
        .downcast::<String>()
        .map_or_else(|_| String::new(), |message| *message)
    };
    let missing = check(ForgeMigrations::new()).await;
    assert!(missing.contains("which is not extended"), "{missing}");
    let complete = check(ForgeMigrations::new().extend(parent_set())).await;
    assert!(
        complete.contains("aster_forge_req_children.sql: no snapshot"),
        "{complete}"
    );
    assert!(!complete.contains("aster_forge_req_parents"), "{complete}");
}

fn sqlite() -> TestDatabase {
    TestDatabase::sqlite("migration-requirements")
}

#[tokio::test]
async fn sqlite_requirements() {
    contract([sqlite(), sqlite(), sqlite(), sqlite()]).await;
    a_new_required_domain(sqlite()).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_requirements() {
    let suite = TestContainerSuite::new(SUITE);
    let database = async || TestDatabase::postgres(&suite, "requirements").await;
    contract([
        database().await,
        database().await,
        database().await,
        database().await,
    ])
    .await;
    a_new_required_domain(database().await).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_requirements() {
    let suite = TestContainerSuite::new(SUITE);
    let database = async || TestDatabase::mysql(&suite, "requirements").await;
    contract([
        database().await,
        database().await,
        database().await,
        database().await,
    ])
    .await;
    a_new_required_domain(database().await).await;
}
