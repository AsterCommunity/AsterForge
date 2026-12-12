//! The regression suite of `testing`'s schema check.
//!
//! - **Capture cases** (`tests/fixtures/schema_cases/<backend>/<id>/`): `expected.sql` captured
//!   twice must be equal (the capture is stable), each `equal-<n>.sql` must capture equal to it and
//!   each `wrong-<n>.sql` different. `cases.toml` lists every case with its origin (the #202 review
//!   finding, or `new`).
//! - **Entity cases** (the functions below named after their `layer = "entity"` id): the
//!   declarations of `EntityTable` and the checks `assert_schema_equals_entities` adds around the
//!   capture.
//!
//! `SQLite` runs always; `PostgreSQL` and `MySQL` with `database-container-tests` (RFC 0002
//! `containers` set). A schema-check bug lands here first, as a case that fails, and its fix
//! turns it green.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::future_not_send,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use aster_forge_db::ExecuteSql as _;
use aster_forge_db_migration::ForgeMigrations;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use aster_forge_db_migration::testing::{
    EntityTable, assert_schema_equals_entities, capture_schema,
};
use aster_forge_test::database::TestDatabase;
#[cfg(feature = "database-container-tests")]
use aster_forge_test::suite::TestContainerSuite;
use sea_orm_migration::sea_orm::DatabaseConnection;
use sea_orm_migration::sea_orm::sea_query::{Alias, Check, Expr, ExprTrait as _};

/// The suite whose shared containers these tests' databases live on.
#[cfg(feature = "database-container-tests")]
const SUITE: &str = "aster-forge-db-migration-forge";

/// The table every capture case creates.
const TABLE: &str = "aster_forge_t";
const BACKENDS: [&str; 3] = ["sqlite", "postgres", "mysql"];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/schema_cases")
}

struct Case {
    id: String,
    backends: Vec<String>,
    entity: bool,
}

fn manifest() -> Vec<Case> {
    let text = std::fs::read_to_string(root().join("cases.toml")).expect("cases.toml");
    let document: toml_edit::DocumentMut = text.parse().expect("cases.toml parses");
    let cases = document["case"]
        .as_array_of_tables()
        .expect("[[case]] tables");
    cases
        .iter()
        .map(|case| {
            let field = |key: &str| {
                case.get(key)
                    .and_then(|value| value.as_str())
                    .unwrap_or_else(|| panic!("a case without {key}: {case}"))
                    .to_owned()
            };
            let id = field("id");
            let origin = field("origin");
            assert!(
                origin == "new" || origin.starts_with("#202 r"),
                "{id}: origin is a #202 finding or new, got {origin}"
            );
            assert!(!field("what").is_empty(), "{id}: what is empty");
            let backends: Vec<String> = case
                .get("backends")
                .and_then(|value| value.as_array())
                .unwrap_or_else(|| panic!("{id}: backends"))
                .iter()
                .map(|backend| backend.as_str().expect("a backend name").to_owned())
                .collect();
            for backend in &backends {
                assert!(
                    BACKENDS.contains(&backend.as_str()),
                    "{id}: backend {backend}"
                );
            }
            let entity = match case.get("layer").map(|value| value.as_str()) {
                None => false,
                Some(Some("entity")) => true,
                Some(layer) => panic!("{id}: layer {layer:?}"),
            };
            Case {
                id,
                backends,
                entity,
            }
        })
        .collect()
}

/// The capture-case directories of `backend`: id → its scripts (`expected.sql` first).
fn scripts(backend: &str) -> BTreeMap<String, Vec<PathBuf>> {
    let mut cases = BTreeMap::new();
    let Ok(directories) = std::fs::read_dir(root().join(backend)) else {
        return cases;
    };
    for directory in directories {
        let directory = directory.expect("case directory").path();
        let id = directory
            .file_name()
            .and_then(|name| name.to_str())
            .expect("case id")
            .to_owned();
        let mut files: Vec<PathBuf> = std::fs::read_dir(&directory)
            .expect("case files")
            .map(|file| file.expect("case file").path())
            .collect();
        files.sort_by_key(|file| file.file_name().map(|name| name != "expected.sql"));
        cases.insert(id, files);
    }
    cases
}

/// Each case's files match the manifest: every directory is listed, every listed capture case has
/// `expected.sql` and at least one variant, entity cases have no files but a test of their name.
#[test]
fn the_manifest_lists_every_case() {
    let cases = manifest();
    let ids: BTreeSet<&str> = cases.iter().map(|case| case.id.as_str()).collect();
    assert_eq!(ids.len(), cases.len(), "ids are unique");
    let source = include_str!("schema_cases.rs");
    for backend in BACKENDS {
        let on_disk = scripts(backend);
        for (id, files) in &on_disk {
            let case = cases
                .iter()
                .find(|case| &case.id == id)
                .unwrap_or_else(|| panic!("{backend}/{id} is not in cases.toml"));
            assert!(!case.entity, "{backend}/{id}: an entity case has no files");
            assert!(
                case.backends.iter().any(|listed| listed == backend),
                "{backend}/{id}: cases.toml does not list {backend}"
            );
            let names: Vec<&str> = files
                .iter()
                .filter_map(|file| file.file_name()?.to_str())
                .collect();
            assert_eq!(names.first(), Some(&"expected.sql"), "{backend}/{id}");
            assert!(
                names.len() > 1,
                "{backend}/{id} has no equal-* or wrong-* script"
            );
            for name in &names[1..] {
                assert!(
                    name.starts_with("equal-") || name.starts_with("wrong-"),
                    "{backend}/{id}/{name}"
                );
            }
        }
        for case in cases.iter().filter(|case| !case.entity) {
            if case.backends.iter().any(|listed| listed == backend) {
                assert!(
                    on_disk.contains_key(&case.id),
                    "{backend}/{} has no files",
                    case.id
                );
            }
        }
    }
    for case in cases.iter().filter(|case| case.entity) {
        let function = format!("fn {}(", case.id.replace('-', "_"));
        assert!(
            source.contains(&function),
            "entity case {} has no test {function}",
            case.id
        );
    }
}

/// Runs every capture case of `backend`; `database()` gives a fresh empty database and a cleanup.
async fn run_capture_cases<D, F, C, CF>(backend: &str, database: D, cleanup: C)
where
    D: Fn() -> F,
    F: std::future::Future<Output = (DatabaseConnection, CF)>,
    C: Fn(CF) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>,
{
    let mut failures = Vec::new();
    let mut checked = 0;
    for (id, files) in scripts(backend) {
        let capture_of = async |file: &PathBuf| {
            let (db, handle) = database().await;
            let sql = std::fs::read_to_string(file).expect("script");
            // A fixture is a script of several statements.
            db.execute_unprepared_sql(&sql, None)
                .await
                .unwrap_or_else(|error| panic!("{backend}/{id}/{}: {error}", file.display()));
            let capture = capture_schema(&db, TABLE).await;
            db.close().await.expect("close");
            cleanup(handle).await;
            capture
        };
        let expected = capture_of(&files[0]).await;
        if capture_of(&files[0]).await != expected {
            failures.push(format!(
                "{backend}/{id}: expected.sql captures differently twice"
            ));
        }
        for file in &files[1..] {
            checked += 1;
            let name = file
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            let capture = capture_of(file).await;
            let must_equal = name.starts_with("equal-");
            if (capture == expected) != must_equal {
                failures.push(format!(
                    "{backend}/{id}/{name}: must {} expected.sql\n{}",
                    if must_equal {
                        "capture equal to"
                    } else {
                        "differ from"
                    },
                    expected.diff(&capture)
                ));
            }
        }
    }
    assert!(checked > 0, "{backend}: no capture cases ran");
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// A fresh file-backed `SQLite` database, removed when its handle is dropped or cleaned up.
async fn sqlite() -> (DatabaseConnection, TestDatabase) {
    let database = TestDatabase::sqlite("schema-case");
    (database.connect().await, database)
}

#[tokio::test]
async fn sqlite_capture_cases() {
    run_capture_cases("sqlite", sqlite, |database| Box::pin(database.cleanup())).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_capture_cases() {
    run_capture_cases(
        "postgres",
        async || {
            let database =
                TestDatabase::postgres(&TestContainerSuite::new(SUITE), "schema_case").await;
            (database.connect().await, database)
        },
        |database| Box::pin(database.cleanup()),
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_capture_cases() {
    run_capture_cases(
        "mysql",
        async || {
            let database =
                TestDatabase::mysql(&TestContainerSuite::new(SUITE), "schema_case").await;
            (database.connect().await, database)
        },
        |database| Box::pin(database.cleanup()),
    )
    .await;
}

// --- Entity cases ------------------------------------------------------------------------------

/// `id`, a timestamp.
mod stamped {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_stamped")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub at: DateTimeUtc,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// `id`, a unique `varchar(64)` key.
mod keyed {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_keyed")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        #[sea_orm(unique, column_type = "String(StringLen::N(64))")]
        pub key: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// `id`, a text body and a `varchar(64)` title.
mod documented {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_documented")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        #[sea_orm(column_type = "Text")]
        pub body: String,
        #[sea_orm(column_type = "String(StringLen::N(64))")]
        pub title: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

const KEY_INDEX: &str = "idx_aster_forge_keyed_key";

/// Whether the check rejects `migrated` against `tables`: it panics on a mismatch.
async fn rejects(
    migrated: &DatabaseConnection,
    expected: &DatabaseConnection,
    tables: fn() -> Vec<EntityTable>,
) -> bool {
    let (migrated, expected) = (migrated.clone(), expected.clone());
    tokio::spawn(async move {
        assert_schema_equals_entities(&migrated, &expected, ForgeMigrations::new(), tables()).await;
    })
    .await
    .is_err_and(|error| error.is_panic())
}

/// Whether the check rejects a `SQLite` database migrated by `sql` against `tables`.
async fn sqlite_rejects(sql: &str, tables: fn() -> Vec<EntityTable>) -> bool {
    let ((migrated, _migrated_database), (expected, _expected_database)) =
        (sqlite().await, sqlite().await);
    migrated.execute_sql(sql).await.expect("migrated");
    rejects(&migrated, &expected, tables).await
}

fn keyed_with_index() -> Vec<EntityTable> {
    vec![EntityTable::of::<keyed::Entity>().unique_index(KEY_INDEX, &["key"])]
}

/// As a migration creates it: sea-query quotes every name (`key` is also a keyword).
const KEYED: &str = "CREATE TABLE aster_forge_keyed (id integer NOT NULL PRIMARY KEY AUTOINCREMENT, \
                     \"key\" varchar(64) NOT NULL); \
                     CREATE UNIQUE INDEX idx_aster_forge_keyed_key ON aster_forge_keyed (\"key\");";

/// An entity's unique column is compared as the migration's declared unique index, and the
/// declaration is required: without it a missing unique key could not be told apart.
#[tokio::test]
async fn unique_column_declared_as_index() {
    assert!(
        !sqlite_rejects(KEYED, keyed_with_index).await,
        "declared and migrated alike"
    );
    // Not declared: refused, whatever the migration did, even with no unique key at all (both
    // sides would otherwise lack it alike).
    assert!(sqlite_rejects(KEYED, || vec![EntityTable::of::<keyed::Entity>()]).await);
    let without_key = KEYED.split(';').next().unwrap_or_default().to_owned();
    assert!(sqlite_rejects(&without_key, || vec![EntityTable::of::<keyed::Entity>()]).await);
    // Declared unique, migrated as a plain index or with no index at all.
    let plain = KEYED.replace("CREATE UNIQUE INDEX", "CREATE INDEX");
    assert!(sqlite_rejects(&plain, keyed_with_index).await);
    assert!(sqlite_rejects(&without_key, keyed_with_index).await);
    // Declared on two columns, or non-unique: not the column's unique key.
    assert!(
        sqlite_rejects(KEYED, || vec![
            EntityTable::of::<keyed::Entity>().unique_index(KEY_INDEX, &["key", "id"])
        ])
        .await
    );
    assert!(
        sqlite_rejects(KEYED, || vec![
            EntityTable::of::<keyed::Entity>().index(KEY_INDEX, &["key"])
        ])
        .await
    );
}

/// A Forge table the migrations created but no `EntityTable` declares is refused; the history
/// table and non-Forge tables are not Forge tables.
#[tokio::test]
async fn undeclared_forge_table() {
    let extra = format!("{KEYED} CREATE TABLE aster_forge_other (id integer PRIMARY KEY);");
    assert!(sqlite_rejects(&extra, keyed_with_index).await);
    let history = format!(
        "{KEYED} CREATE TABLE aster_forge_migrations (version varchar PRIMARY KEY); \
         CREATE TABLE product_table (id integer PRIMARY KEY);"
    );
    assert!(!sqlite_rejects(&history, keyed_with_index).await);
}

/// A declared table the migrations did not create, and declarations naming no entity column,
/// are refused.
#[tokio::test]
async fn declarations_must_fit_the_entity() {
    assert!(
        sqlite_rejects("SELECT 1;", keyed_with_index).await,
        "missing table"
    );
    assert!(
        sqlite_rejects(KEYED, || vec![
            EntityTable::of::<keyed::Entity>()
                .unique_index(KEY_INDEX, &["key"])
                .binary_key("nokey")
        ])
        .await
    );
    assert!(
        sqlite_rejects(KEYED, || vec![
            EntityTable::of::<keyed::Entity>()
                .unique_index(KEY_INDEX, &["key"])
                .index("idx_x", &["nokey"])
        ])
        .await
    );
    // A binary key changes nothing on SQLite (byte-wise already).
    assert!(
        !sqlite_rejects(KEYED, || vec![
            EntityTable::of::<keyed::Entity>()
                .unique_index(KEY_INDEX, &["key"])
                .binary_key("key")
        ])
        .await
    );
}

/// The migration's named check on the keyed table.
fn key_not_empty() -> Check {
    Check::named(
        Alias::new("ck_aster_forge_keyed_key"),
        Expr::col(Alias::new("key")).ne(""),
    )
}

/// A check constraint the migration creates is compared as declared: undeclared, missing, or with
/// another expression, it is refused.
#[tokio::test]
async fn check_constraint_declared() {
    let checked = KEYED.replacen(
        "NOT NULL);",
        "NOT NULL, CONSTRAINT \"ck_aster_forge_keyed_key\" CHECK (\"key\" <> ''));",
        1,
    );
    let declared = || {
        vec![
            EntityTable::of::<keyed::Entity>()
                .unique_index(KEY_INDEX, &["key"])
                .check(key_not_empty()),
        ]
    };
    assert!(
        !sqlite_rejects(&checked, declared).await,
        "declared and migrated alike"
    );
    assert!(
        sqlite_rejects(&checked, keyed_with_index).await,
        "undeclared"
    );
    assert!(
        sqlite_rejects(KEYED, declared).await,
        "declared, not migrated"
    );
    let other = checked.replace("<> ''", "<> 'x'");
    assert!(sqlite_rejects(&other, declared).await, "another expression");
}

/// The capture compares what the server stores, so a different default is refused end to end.
#[tokio::test]
async fn entity_default_end_to_end() {
    let stamped = "CREATE TABLE aster_forge_stamped (id integer NOT NULL PRIMARY KEY AUTOINCREMENT, \
                   at timestamp_with_timezone_text NOT NULL);";
    assert!(!sqlite_rejects(stamped, || vec![EntityTable::of::<stamped::Entity>()]).await);
    let with_default = stamped.replace("NOT NULL);", "NOT NULL DEFAULT 'now');");
    assert!(sqlite_rejects(&with_default, || vec![EntityTable::of::<stamped::Entity>()]).await);
}

/// On `MySQL` an entity timestamp is `timestamp`; the migration must create `datetime(6)`.
#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_entity_timestamp() {
    for (kind, refused) in [
        ("datetime(6)", false),
        ("timestamp", true),
        ("timestamp(6)", true),
        ("datetime", true),
    ] {
        let sql = format!(
            "CREATE TABLE aster_forge_stamped (id bigint NOT NULL AUTO_INCREMENT PRIMARY KEY, \
             at {kind} NOT NULL)"
        );
        assert_eq!(
            mysql_rejects(&sql, || vec![EntityTable::of::<stamped::Entity>()]).await,
            refused,
            "at {kind}"
        );
    }
}

/// On `MySQL` a byte-wise key has the `utf8mb4_0900_bin` collation, which the entity cannot
/// express: `binary_key` declares it. The old catalog reader never compared collations.
#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_binary_key_declaration() {
    let binary = "CREATE TABLE aster_forge_keyed (id bigint NOT NULL AUTO_INCREMENT PRIMARY KEY, \
                  `key` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL, \
                  UNIQUE KEY idx_aster_forge_keyed_key (`key`))";
    let plain = "CREATE TABLE aster_forge_keyed (id bigint NOT NULL AUTO_INCREMENT PRIMARY KEY, \
                 `key` varchar(64) NOT NULL, UNIQUE KEY idx_aster_forge_keyed_key (`key`))";
    let declared = || {
        vec![
            EntityTable::of::<keyed::Entity>()
                .unique_index(KEY_INDEX, &["key"])
                .binary_key("key"),
        ]
    };
    assert!(
        !mysql_rejects(binary, declared).await,
        "declared and migrated byte-wise"
    );
    assert!(
        mysql_rejects(binary, keyed_with_index).await,
        "migrated byte-wise, not declared"
    );
    assert!(
        mysql_rejects(plain, declared).await,
        "declared, migrated case-folding"
    );
    assert!(!mysql_rejects(plain, keyed_with_index).await, "neither");
}

/// On `PostgreSQL` a byte-wise key has the `"C"` collation (byte order; the default collation
/// orders by the database's locale), which the entity cannot express: `binary_key` declares it
/// (#503).
#[cfg(feature = "database-container-tests")]
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture: the plain key is a raw `varchar` on purpose, to show `binary_key` differs (#713)"
)]
async fn postgres_binary_key_declaration() {
    use aster_forge_db_migration::ddl;
    use sea_orm_migration::prelude::{Alias, ColumnDef, Index, PostgresQueryBuilder, Table};
    use sea_orm_migration::sea_orm::DatabaseBackend;

    // The id the way the entity creates it, the key either way.
    let create = |mut key: ColumnDef| {
        let table = Table::create()
            .table(Alias::new("aster_forge_keyed"))
            .col(
                ColumnDef::new(Alias::new("id"))
                    .big_integer()
                    .not_null()
                    .auto_increment()
                    .primary_key(),
            )
            .col(key.not_null().to_owned())
            .to_string(PostgresQueryBuilder);
        let index = Index::create()
            .name(KEY_INDEX)
            .table(Alias::new("aster_forge_keyed"))
            .col(Alias::new("key"))
            .unique()
            .to_string(PostgresQueryBuilder);
        format!("{table}; {index}")
    };
    let binary = create(ddl::binary_key(DatabaseBackend::Postgres, "key", 64));
    let plain = create(ColumnDef::new(Alias::new("key")).string_len(64).to_owned());
    let declared = || {
        vec![
            EntityTable::of::<keyed::Entity>()
                .unique_index(KEY_INDEX, &["key"])
                .binary_key("key"),
        ]
    };
    assert!(
        !postgres_rejects(&binary, declared).await,
        "declared and migrated byte-wise"
    );
    assert!(
        postgres_rejects(&binary, keyed_with_index).await,
        "migrated byte-wise, not declared"
    );
    assert!(
        postgres_rejects(&plain, declared).await,
        "declared, migrated with the default collation"
    );
    assert!(!postgres_rejects(&plain, keyed_with_index).await, "neither");
}

/// Whether the check rejects a `PostgreSQL` database migrated by `sql` against `tables`.
#[cfg(feature = "database-container-tests")]
async fn postgres_rejects(sql: &str, tables: fn() -> Vec<EntityTable>) -> bool {
    let suite = TestContainerSuite::new(SUITE);
    let migrated_database = TestDatabase::postgres(&suite, "schema_entity").await;
    let expected_database = TestDatabase::postgres(&suite, "schema_entity").await;
    let migrated = migrated_database.connect().await;
    let expected = expected_database.connect().await;
    migrated
        .execute_unprepared_sql(sql, None)
        .await
        .expect("migrated");
    let refused = rejects(&migrated, &expected, tables).await;
    migrated.close().await.expect("close");
    expected.close().await.expect("close");
    migrated_database.cleanup().await;
    expected_database.cleanup().await;
    refused
}

/// Whether the check rejects a `MySQL` database migrated by `sql` against `tables`.
#[cfg(feature = "database-container-tests")]
async fn mysql_rejects(sql: &str, tables: fn() -> Vec<EntityTable>) -> bool {
    let suite = TestContainerSuite::new(SUITE);
    let migrated_database = TestDatabase::mysql(&suite, "schema_entity").await;
    let expected_database = TestDatabase::mysql(&suite, "schema_entity").await;
    let migrated = migrated_database.connect().await;
    let expected = expected_database.connect().await;
    migrated.execute_sql(sql).await.expect("migrated");
    let refused = rejects(&migrated, &expected, tables).await;
    migrated.close().await.expect("close");
    expected.close().await.expect("close");
    migrated_database.cleanup().await;
    expected_database.cleanup().await;
    refused
}

/// The documented table as a migration creates it on `backend`: `body` with `ddl::large_text`.
fn documented_sql(backend: sea_orm_migration::sea_orm::DatabaseBackend) -> String {
    use aster_forge_db_migration::ddl;
    use sea_orm_migration::prelude::{
        Alias, ColumnDef, MysqlQueryBuilder, SqliteQueryBuilder, Table,
    };
    use sea_orm_migration::sea_orm::DatabaseBackend;

    let table = Table::create()
        .table(Alias::new("aster_forge_documented"))
        .col(
            ColumnDef::new(Alias::new("id"))
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(ddl::large_text(backend, "body").not_null())
        .col(ddl::short_text("title", 64).not_null())
        .to_owned();
    if backend == DatabaseBackend::MySql {
        table.to_string(MysqlQueryBuilder)
    } else {
        table.to_string(SqliteQueryBuilder)
    }
}

/// The documented table with `body` declared a large text.
fn documented_large() -> Vec<EntityTable> {
    vec![EntityTable::of::<documented::Entity>().large_text("body")]
}

/// `large_text` declares a large text column: the declared table matches what `ddl::large_text`
/// creates. A declaration naming no entity column, or a column that is not a text, is refused.
#[tokio::test]
async fn large_text_declaration() {
    use sea_orm_migration::sea_orm::DatabaseBackend;

    let sql = documented_sql(DatabaseBackend::Sqlite);
    assert!(!sqlite_rejects(&sql, documented_large).await, "declared");
    let refusal = sqlite_refusal(&sql, || {
        vec![EntityTable::of::<documented::Entity>().large_text("summary")]
    })
    .await;
    assert!(
        refusal.contains("large_text(summary) names no entity column"),
        "{refusal}"
    );
    let refusal = sqlite_refusal(&sql, || {
        vec![EntityTable::of::<documented::Entity>().large_text("title")]
    })
    .await;
    assert!(
        refusal.contains("large_text(title) is a") && refusal.contains("column, not a text"),
        "{refusal}"
    );
}

/// The panic message the check refuses a `SQLite` database migrated by `sql` with.
async fn sqlite_refusal(sql: &str, tables: fn() -> Vec<EntityTable>) -> String {
    let ((migrated, _migrated_database), (expected, _expected_database)) =
        (sqlite().await, sqlite().await);
    migrated.execute_sql(sql).await.expect("migrated");
    let error = tokio::spawn(async move {
        assert_schema_equals_entities(&migrated, &expected, ForgeMigrations::new(), tables()).await;
    })
    .await
    .expect_err("refused");
    let payload = error.into_panic();
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| {
            payload
                .downcast_ref::<&str>()
                .map(|text| (*text).to_owned())
        })
        .unwrap_or_default()
}

/// On `MySQL` a large text is `mediumtext`, which the entity cannot express: `large_text`
/// declares it, and the column holds a value over a `text`'s 65,535 bytes.
#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_large_text_declaration() {
    use sea_orm_migration::sea_orm::{ConnectionTrait as _, DatabaseBackend};

    let large = documented_sql(DatabaseBackend::MySql);
    let plain = large.replace("mediumtext", "text");
    assert!(
        !mysql_rejects(&large, documented_large).await,
        "declared and migrated mediumtext"
    );
    assert!(
        mysql_rejects(&large, || vec![EntityTable::of::<documented::Entity>()]).await,
        "migrated mediumtext, not declared"
    );
    assert!(
        mysql_rejects(&plain, documented_large).await,
        "declared, migrated text"
    );

    let suite = TestContainerSuite::new(SUITE);
    let database = TestDatabase::mysql(&suite, "schema_large").await;
    let db = database.connect().await;
    db.execute_sql(&large).await.expect("migrated");
    let body = "x".repeat(70_000);
    db.execute_sql(&format!(
        "INSERT INTO aster_forge_documented (body, title) VALUES ('{body}', 't')"
    ))
    .await
    .expect("70 KB into a mediumtext");
    let stored: String = db
        .query_one_raw(sea_orm_migration::sea_orm::Statement::from_string(
            DatabaseBackend::MySql,
            "SELECT body FROM aster_forge_documented",
        ))
        .await
        .expect("read")
        .expect("row")
        .try_get_by_index(0)
        .expect("body");
    assert_eq!(stored.len(), 70_000);
    db.close().await.expect("close");
    database.cleanup().await;
}
