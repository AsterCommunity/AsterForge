//! Migration sets that require another domain, and the foreign keys between their tables: the
//! run order on a new database, the upgrade of one migrated before the requirement existed,
//! `ON DELETE RESTRICT`, and the schema checks. `PostgreSQL` and `MySQL` need
//! `database-container-tests`.

use std::sync::Arc;

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::clock::Clock;
use aster_forge_db::schema::TableSpec;
use aster_forge_db_migration::testing::{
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
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::SystemClock;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{DatabaseBackend, DatabaseConnection, Statement};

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
            .to_owned()
    },
    &[],
)
.foreign_keys(&[PARENT_KEY]);
/// The same table without its key.
const CREATE_CHILDREN_WITHOUT_KEY: CreateForgeTable = CREATE_CHILDREN.foreign_keys(&[]);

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

fn child_tables(key: Option<ForgeForeignKey>) -> Vec<EntityTable> {
    let children = EntityTable::of::<children::Entity>();
    vec![
        EntityTable::of::<notes::Entity>(),
        match key {
            Some(key) => children.foreign_key(key),
            None => children,
        },
    ]
}

async fn contract(databases: [TestDatabase; 3]) {
    let [fresh, upgraded, expected] = databases;
    let (fresh_db, upgraded_db) = (fresh.connect().await, upgraded.connect().await);
    let expected_db = expected.connect().await;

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

    // The migrated schema is the declared one, with the key.
    assert_schema_equals_entities(
        &fresh_db,
        &expected_db,
        ForgeMigrations::new().extend(parent_set()),
        child_tables(Some(PARENT_KEY)),
    )
    .await;
    the_key_restricts(&fresh_db).await;
    the_key_restricts(&upgraded_db).await;

    for (db, database) in [
        (fresh_db, fresh),
        (upgraded_db, upgraded),
        (expected_db, expected),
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

/// The message of the assertion `check` fails with; empty when it passes.
async fn failure(check: impl Future<Output = ()> + Send + 'static) -> String {
    match tokio::spawn(check).await {
        Ok(()) => String::new(),
        Err(error) => error
            .into_panic()
            .downcast::<String>()
            .map_or_else(|_| "another panic".to_owned(), |message| *message),
    }
}

/// The schema check compares the key in both directions. `SQLite` stores no name for it; the
/// `foreign-key-action` schema case compares names on the other backends.
#[tokio::test]
async fn a_missing_undeclared_or_different_key_is_a_difference() {
    const OTHER_KEY: ForgeForeignKey =
        ForgeForeignKey::new("fk_aster_forge_req_children_id", "id", PARENTS, "id");
    for (entry, declared, matches) in [
        (CREATE_CHILDREN, Some(PARENT_KEY), true),
        (CREATE_CHILDREN, None, false),
        (CREATE_CHILDREN, Some(OTHER_KEY), false),
        (CREATE_CHILDREN_WITHOUT_KEY, Some(PARENT_KEY), false),
        (CREATE_CHILDREN_WITHOUT_KEY, None, true),
    ] {
        let (migrated, expected) = (sqlite(), sqlite());
        let (migrated_db, expected_db) = (migrated.connect().await, expected.connect().await);
        let set = ForgeMigrationSet::new(CHILD, Vec::new())
            .requires(PARENT)
            .entry(CREATE_NOTES)
            .entry(entry);
        migrate(
            &migrated_db,
            ForgeMigrations::new().extend(set).extend(parent_set()),
        )
        .await
        .expect("migrate");
        let message = failure(async move {
            assert_schema_equals_entities(
                &migrated_db,
                &expected_db,
                ForgeMigrations::new().extend(parent_set()),
                child_tables(declared),
            )
            .await;
        })
        .await;
        if matches {
            assert_eq!(message, "");
        } else {
            assert!(
                message.contains("aster_forge_req_children differs from its entity"),
                "{message}"
            );
        }
    }
}

/// What the snapshot check of `sets` says, with `required` from other crates. No snapshot is
/// committed for these tables, so it always fails.
async fn snapshot_failure(required: ForgeMigrations, sets: Vec<ForgeMigrationSet>) -> String {
    let directory = aster_forge_test::temp::TestTempDir::new("requirements-snapshot");
    let (current, released) = (sqlite(), sqlite());
    let (current_db, released_db) = (current.connect().await, released.connect().await);
    let path = directory.path().to_owned();
    failure(async move {
        assert_schema_snapshot(&current_db, &released_db, required, sets, &path).await;
    })
    .await
}

/// A crate's snapshots, with a required set from another crate: it runs first and has no
/// snapshot of its own.
#[tokio::test]
async fn snapshots_run_the_required_sets_first() {
    let missing = snapshot_failure(ForgeMigrations::new(), vec![child_set()]).await;
    assert!(missing.contains("which is not extended"), "{missing}");
    let parent = ForgeMigrations::new().extend(parent_set());
    let complete = snapshot_failure(parent, vec![child_set()]).await;
    assert!(
        complete.contains("aster_forge_req_children.sql: no snapshot"),
        "{complete}"
    );
    assert!(!complete.contains("aster_forge_req_parents"), "{complete}");
}

/// A key to a domain the set does not require fails the snapshot check, also where the parent's
/// domain sorts first and every backend would accept the order.
#[tokio::test]
async fn a_key_without_its_requirement_fails_the_snapshot_check() {
    const EARLY_PARENT: ReverseDns = ReverseDns::new("com.astercosm.forge.test.a-parent");
    const LATE_CHILD: ReverseDns = ReverseDns::new("com.astercosm.forge.test.b-child");
    let parent = || {
        ForgeMigrationSet::new(EARLY_PARENT, vec![TableSpec::of::<parents::Entity>()])
            .entry(CREATE_PARENTS)
    };
    let child = || {
        ForgeMigrationSet::new(LATE_CHILD, vec![TableSpec::of::<children::Entity>()])
            .entry(CREATE_CHILDREN)
    };
    let undeclared = "aster_forge_req_children has a foreign key to aster_forge_req_parents, but \
                      its set (com.astercosm.forge.test.b-child) does not require";
    // In another crate's set, and in the same crate's.
    let message = snapshot_failure(ForgeMigrations::new().extend(parent()), vec![child()]).await;
    assert!(message.contains(undeclared), "{message}");
    let message = snapshot_failure(ForgeMigrations::new(), vec![child(), parent()]).await;
    assert!(message.contains(undeclared), "{message}");
    // The parent's set is nowhere: `SQLite` creates the key anyway.
    let message = snapshot_failure(ForgeMigrations::new(), vec![child()]).await;
    assert!(message.contains(undeclared), "{message}");
    let declared = vec![child().requires(EARLY_PARENT), parent()];
    let message = snapshot_failure(ForgeMigrations::new(), declared).await;
    assert!(!message.contains("has a foreign key"), "{message}");
}

/// `tables` lists every extended set's tables in run order: the required parent first although
/// its domain sorts last and it is extended last, then the child's in declaration order. A list
/// that skips a set, or follows `extend` or domain order, differs.
#[test]
fn tables_lists_every_set_in_run_order() {
    let run_order = [PARENTS.as_str(), NOTES.as_str(), CHILDREN.as_str()];
    let extended_last = ForgeMigrations::new()
        .extend(child_set())
        .extend(parent_set());
    assert_eq!(extended_last.tables().expect("assembled"), run_order);
    let extended_first = ForgeMigrations::new()
        .extend(parent_set())
        .extend(child_set());
    assert_eq!(extended_first.tables().expect("assembled"), run_order);
    assert_eq!(
        ForgeMigrations::new().tables().expect("assembled"),
        Vec::<&str>::new()
    );
}

/// Sets `run_product_migrations` refuses give no list either, with the same error.
#[test]
fn tables_refuses_sets_assembled_wrong() {
    assert_eq!(
        ForgeMigrations::new().extend(child_set()).tables(),
        Err(ForgeMigrationsAssemblyError::MissingRequiredDomain {
            domain: CHILD,
            required: PARENT,
        })
    );
    assert_eq!(
        ForgeMigrations::new()
            .extend(parent_set())
            .extend(child_set())
            .extend(parent_set())
            .tables(),
        Err(ForgeMigrationsAssemblyError::DuplicateDomain(PARENT))
    );
}

fn sqlite() -> TestDatabase {
    TestDatabase::sqlite("migration-requirements")
}

#[tokio::test]
async fn sqlite_requirements() {
    Box::pin(contract([sqlite(), sqlite(), sqlite()])).await;
    a_new_required_domain(sqlite()).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_requirements() {
    let suite = TestContainerSuite::new(SUITE);
    let database = async || TestDatabase::postgres(&suite, "requirements").await;
    let databases = [database().await, database().await, database().await];
    Box::pin(contract(databases)).await;
    a_new_required_domain(database().await).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_requirements() {
    let suite = TestContainerSuite::new(SUITE);
    let database = async || TestDatabase::mysql(&suite, "requirements").await;
    let databases = [database().await, database().await, database().await];
    Box::pin(contract(databases)).await;
    a_new_required_domain(database().await).await;
}
