//! `migrations::CanonicalColumns` on a product's `users` table, on every backend (`SQLite`
//! always; `PostgreSQL` and `MySQL` with `database-container-tests`), shaped like the products'
//! (`AsterDrive`: `username` varchar(64) and `email` varchar(255), both unique, a nullable
//! `pending_email`, and on `MySQL` the server's case- and accent-folding default collation and a
//! `FULLTEXT` index over `username` and `email`).
//!
//! - **Rewrite**: mixed-case, padded and otherwise non-canonical rows become canonical; only rows
//!   that differ are written; `NULL` stays `NULL`; a rerun changes nothing.
//! - **Refusal**: unparsable values and canonical values shared in a unique column are all
//!   listed and nothing changes (rows, and on `MySQL` the collation); once the operator fixes
//!   them, the run goes through.
//! - **`MySQL`**: every column becomes `utf8mb4_0900_bin` in one statement (the `FULLTEXT` index
//!   requires it), keeping its type, length, nullability, comment and indexes; `Alice` and `alice`
//!   then compare unequal; a column with a default is refused before anything changes.
//! - **Product migration**: called from a product migration under `run_product_migrations`, a
//!   refusal reaches the operator detail with every listed row and the migration is not recorded.
//! - **Locking** (`PostgreSQL` and `MySQL`): a writer waits until the rewrite commits.
//! - **Names and schema**: missing tables and columns are typed errors; names that are not plain
//!   identifiers are refused before any statement.

#[expect(
    dead_code,
    reason = "the shared support module serves the other store targets too"
)]
mod database_support;

use aster_forge_auth::migrations::{
    CanonicalColumns, CanonicalColumnsError, CanonicalForm, CanonicalizeOutcome,
};
use aster_forge_db::ExecuteSql as _;
use aster_forge_db_migration::{
    ForgeMigrations, ForgeMigrationsError, big_integer_primary_key, run_product_migrations,
};
use aster_forge_validation::ValidationErrorKind;
use aster_forge_validation::username::UsernamePolicy;
use database_support::{Backend, TestDatabase, lock};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement, Value};
use sea_orm_migration::prelude::*;

const USERNAME: CanonicalForm = CanonicalForm::Username(UsernamePolicy::ASCII_4_TO_16);
/// The `FULLTEXT` index `AsterDrive` keeps over `username` and `email` on `MySQL`.
const MYSQL_SEARCH_INDEX: &str = "ftx_users_search";

/// One `users` row: id, username, email, pending email.
type Row = (i64, String, String, Option<String>);

fn users() -> CanonicalColumns {
    CanonicalColumns::new("users", "id")
        .unique("username", USERNAME)
        .unique("email", CanonicalForm::Email)
        .column("pending_email", CanonicalForm::Email)
}

/// The product's `users` table as its own migration creates it.
async fn create_users(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table(Alias::new("users"))
                .col(big_integer_primary_key(Alias::new("id")))
                .col(
                    ColumnDef::new(Alias::new("username"))
                        .string_len(64)
                        .not_null()
                        .unique_key(),
                )
                .col(
                    ColumnDef::new(Alias::new("email"))
                        .string_len(255)
                        .not_null()
                        .unique_key(),
                )
                .col(
                    ColumnDef::new(Alias::new("pending_email"))
                        .string_len(255)
                        .null()
                        .comment("awaiting verification"),
                )
                .to_owned(),
        )
        .await?;
    if manager.get_database_backend() == DatabaseBackend::MySql {
        let sql = aster_forge_db_migration::mysql_fulltext_index_sql(
            MYSQL_SEARCH_INDEX,
            "users",
            &["username", "email"],
        )?;
        manager.get_connection().execute_sql(&sql).await?;
    }
    Ok(())
}

async fn new_users_table(backend: Backend) -> TestDatabase {
    let database = TestDatabase::new(backend).await;
    create_users(&SchemaManager::new(&database.db))
        .await
        .expect("create users");
    database
}

async fn insert(
    db: &DatabaseConnection,
    id: i64,
    username: &str,
    email: &str,
    pending: Option<&str>,
) {
    try_insert(db, id, username, email, pending)
        .await
        .expect("insert a user");
}

async fn try_insert(
    db: &DatabaseConnection,
    id: i64,
    username: &str,
    email: &str,
    pending: Option<&str>,
) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    let sql = match backend {
        DatabaseBackend::Postgres => {
            "INSERT INTO users (id, username, email, pending_email) VALUES ($1, $2, $3, $4)"
        }
        _ => "INSERT INTO users (id, username, email, pending_email) VALUES (?, ?, ?, ?)",
    };
    db.execute_raw(Statement::from_sql_and_values(
        backend,
        sql,
        [
            id.into(),
            username.into(),
            email.into(),
            Value::from(pending.map(str::to_owned)),
        ],
    ))
    .await
    .map(|_| ())
}

async fn rows(db: &DatabaseConnection) -> Vec<Row> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        "SELECT id, username, email, pending_email FROM users ORDER BY id",
    ))
    .await
    .expect("read users")
    .iter()
    .map(|row| {
        (
            row.try_get_by_index(0).expect("id"),
            row.try_get_by_index(1).expect("username"),
            row.try_get_by_index(2).expect("email"),
            row.try_get_by_index(3).expect("pending_email"),
        )
    })
    .collect()
}

fn row(id: i64, username: &str, email: &str, pending: Option<&str>) -> Row {
    (
        id,
        username.to_owned(),
        email.to_owned(),
        pending.map(str::to_owned),
    )
}

async fn count(db: &DatabaseConnection, sql: &str) -> i64 {
    db.query_one_raw(Statement::from_string(db.get_database_backend(), sql))
        .await
        .expect("count")
        .expect("one row")
        .try_get_by_index(0)
        .expect("a count")
}

async fn run(
    db: &DatabaseConnection,
    columns: &CanonicalColumns,
) -> Result<CanonicalizeOutcome, CanonicalColumnsError> {
    columns.run(&SchemaManager::new(db)).await
}

/// `MySQL`'s description of every `users` column (name, type, nullability, comment,
/// collation) and every index (name, uniqueness, type, columns).
async fn mysql_catalog(
    db: &DatabaseConnection,
) -> (Vec<Vec<Option<String>>>, Vec<Vec<Option<String>>>) {
    let read = async |sql: &str, width: usize| -> Vec<Vec<Option<String>>> {
        db.query_all_raw(Statement::from_string(DatabaseBackend::MySql, sql))
            .await
            .expect("catalog")
            .iter()
            .map(|row| {
                (0..width)
                    .map(|index| row.try_get_by_index::<Option<String>>(index).expect("text"))
                    .collect()
            })
            .collect()
    };
    let columns = read(
        "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_COMMENT, COLLATION_NAME \
         FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'users' ORDER BY ORDINAL_POSITION",
        5,
    )
    .await;
    let indexes = read(
        "SELECT INDEX_NAME, CAST(NON_UNIQUE AS CHAR), INDEX_TYPE, \
         GROUP_CONCAT(COLUMN_NAME ORDER BY SEQ_IN_INDEX) \
         FROM information_schema.STATISTICS \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'users' \
         GROUP BY INDEX_NAME, NON_UNIQUE, INDEX_TYPE ORDER BY INDEX_NAME",
        4,
    )
    .await;
    (columns, indexes)
}

fn collations(columns: &[Vec<Option<String>>]) -> Vec<(String, Option<String>)> {
    columns
        .iter()
        .filter(|column| column[0].as_deref() != Some("id"))
        .map(|column| (column[0].clone().expect("name"), column[4].clone()))
        .collect()
}

// --- Rewrite ---------------------------------------------------------------------------------

/// Non-canonical rows become canonical, only rows that differ are written, `NULL` stays, and a
/// rerun changes nothing. On `MySQL` every column becomes byte-exact in one statement, keeping
/// its type, nullability, comment and indexes (the unique ones and the `FULLTEXT` one), and
/// `Alice` and `alice` compare unequal afterwards.
async fn non_canonical_rows_are_rewritten(backend: Backend) {
    let database = new_users_table(backend).await;
    let db = &database.db;
    insert(db, 1, "Alice-01", "Alice@Example.COM", None).await;
    insert(db, 2, "bob_02", "bob@example.com", Some("Bob@New.Example")).await;
    insert(db, 3, " CAROL ", "carol@example.com", None).await;
    insert(db, 4, "dave", "dave@example.com", None).await;
    let mysql = backend_is_mysql(db);
    let before = if mysql {
        Some(mysql_catalog(db).await)
    } else {
        None
    };
    if mysql {
        assert_eq!(
            count(db, "SELECT COUNT(*) FROM users WHERE username = 'ALICE-01'").await,
            1,
            "the server default collation folds case before the run"
        );
    }

    let outcome = run(db, &users()).await.expect("canonicalize");
    assert_eq!(
        outcome,
        CanonicalizeOutcome {
            rewritten_rows: 3,
            columns_made_byte_exact: if mysql { 3 } else { 0 },
        }
    );
    assert_eq!(
        rows(db).await,
        [
            row(1, "alice-01", "alice@example.com", None),
            row(2, "bob_02", "bob@example.com", Some("bob@new.example")),
            row(3, "carol", "carol@example.com", None),
            row(4, "dave", "dave@example.com", None),
        ]
    );
    assert_eq!(
        count(db, "SELECT COUNT(*) FROM users WHERE username = 'ALICE-01'").await,
        0,
        "a canonical value compares byte for byte"
    );

    let snapshot = rows(db).await;
    assert_eq!(
        run(db, &users()).await.expect("rerun"),
        CanonicalizeOutcome {
            rewritten_rows: 0,
            columns_made_byte_exact: 0,
        },
        "a rerun changes nothing"
    );
    assert_eq!(rows(db).await, snapshot);

    if let Some((columns_before, indexes_before)) = before {
        let (columns_after, indexes_after) = mysql_catalog(db).await;
        assert_eq!(
            collations(&columns_after),
            [
                ("username".to_owned(), Some("utf8mb4_0900_bin".to_owned())),
                ("email".to_owned(), Some("utf8mb4_0900_bin".to_owned())),
                (
                    "pending_email".to_owned(),
                    Some("utf8mb4_0900_bin".to_owned())
                ),
            ]
        );
        assert_ne!(collations(&columns_before), collations(&columns_after));
        let shape = |columns: &[Vec<Option<String>>]| -> Vec<Vec<Option<String>>> {
            columns.iter().map(|column| column[..4].to_vec()).collect()
        };
        assert_eq!(
            shape(&columns_before),
            shape(&columns_after),
            "type, length, nullability and comment are kept"
        );
        assert_eq!(indexes_before, indexes_after, "every index is kept");
        assert!(
            indexes_after
                .iter()
                .any(|index| index[0].as_deref() == Some(MYSQL_SEARCH_INDEX)
                    && index[2].as_deref() == Some("FULLTEXT")),
            "{indexes_after:?}"
        );
        assert!(
            indexes_after
                .iter()
                .any(|index| index[1].as_deref() == Some("0")
                    && index[3].as_deref() == Some("username")),
            "the unique index on username stays: {indexes_after:?}"
        );
    }
    // The unique index compares bytes: a case variant is a different value now (the product
    // stores only parsed values, so it never writes one).
    let variant = try_insert(db, 9, "ALICE-01", "other@example.com", None).await;
    assert!(variant.is_ok(), "{variant:?}");
    let duplicate = try_insert(db, 10, "alice-01", "another@example.com", None).await;
    assert!(duplicate.is_err(), "the unique index holds");
    database.cleanup().await;
}

fn backend_is_mysql(db: &DatabaseConnection) -> bool {
    db.get_database_backend() == DatabaseBackend::MySql
}
// --- Refusal ---------------------------------------------------------------------------------

/// Unparsable values and canonical values shared in a unique column are all listed, and nothing
/// changes: not the rows, and on `MySQL` not the collation (the DDL runs only after the check).
/// A leading space survives `MySQL`'s padding collation, so ` bob-2` and `Bob-2` coexist on every
/// backend; case twins only where the old column compared case (`SQLite`, `PostgreSQL`). Once
/// the operator fixes the listed rows, the run goes through.
async fn offenders_are_all_listed_and_nothing_changes(backend: Backend) {
    let database = new_users_table(backend).await;
    let db = &database.db;
    let mysql = backend_is_mysql(db);
    insert(db, 1, "Alice Smith", "alice@example.com", None).await;
    insert(db, 2, " bob-2", "bob@example.com", None).await;
    insert(db, 3, "Bob-2", "b2@example.com", Some("not an address")).await;
    insert(db, 4, "abc", "abc@example.com", None).await;
    insert(db, 5, "erin", "Erin@Example.com", None).await;
    if !mysql {
        insert(db, 6, "frank", "erin@example.com", None).await;
    }
    insert(db, 7, "grace", "grace@example.com", None).await;
    let snapshot = rows(db).await;
    let catalog = if mysql {
        Some(mysql_catalog(db).await)
    } else {
        None
    };

    let error = run(db, &users()).await.expect_err("refused");
    assert_every_offender_listed(&error, mysql);
    assert_eq!(rows(db).await, snapshot, "no row changed");
    if let Some(catalog) = catalog {
        assert_eq!(mysql_catalog(db).await, catalog, "no column was altered");
    }

    // The operator renames and corrects the listed rows, then starts again.
    for sql in [
        "UPDATE users SET username = 'alice-smith' WHERE id = 1",
        "UPDATE users SET username = 'bob-3' WHERE id = 2",
        "UPDATE users SET pending_email = NULL WHERE id = 3",
        "UPDATE users SET username = 'abcd' WHERE id = 4",
        "DELETE FROM users WHERE id = 6",
    ] {
        db.execute_sql(sql).await.expect("fix");
    }
    run(db, &users())
        .await
        .expect("the fixed table goes through");
    assert_eq!(
        rows(db).await,
        [
            row(1, "alice-smith", "alice@example.com", None),
            row(2, "bob-3", "bob@example.com", None),
            row(3, "bob-2", "b2@example.com", None),
            row(4, "abcd", "abc@example.com", None),
            row(5, "erin", "erin@example.com", None),
            row(7, "grace", "grace@example.com", None),
        ]
    );
    database.cleanup().await;
}

/// The refusal of `offenders_are_all_listed_and_nothing_changes`, in order: the unparsable
/// values by column then key, then the collisions by column (the email twins only where the old
/// column compared case).
fn assert_every_offender_listed(error: &CanonicalColumnsError, mysql: bool) {
    let CanonicalColumnsError::Refused {
        table,
        unparsable,
        collisions,
    } = error
    else {
        panic!("{error:?}");
    };
    assert_eq!(*table, "users");
    assert_eq!(
        unparsable
            .iter()
            .map(|value| (
                value.column,
                value.key,
                value.stored.as_str(),
                value.problem.kind()
            ))
            .collect::<Vec<_>>(),
        [
            (
                "username",
                1,
                "Alice Smith",
                ValidationErrorKind::ForbiddenChar
            ),
            ("username", 4, "abc", ValidationErrorKind::TooShort),
            (
                "pending_email",
                3,
                "not an address",
                ValidationErrorKind::Malformed
            ),
        ]
    );
    let mut expected = vec![(
        "username",
        "bob-2".to_owned(),
        vec![(2, " bob-2".to_owned()), (3, "Bob-2".to_owned())],
    )];
    if !mysql {
        expected.push((
            "email",
            "erin@example.com".to_owned(),
            vec![
                (5, "Erin@Example.com".to_owned()),
                (6, "erin@example.com".to_owned()),
            ],
        ));
    }
    assert_eq!(
        collisions
            .iter()
            .map(|collision| (
                collision.column,
                collision.canonical.clone(),
                collision
                    .rows
                    .iter()
                    .map(|row| (row.key, row.stored.clone()))
                    .collect::<Vec<_>>(),
            ))
            .collect::<Vec<_>>(),
        expected
    );
}

/// A `MySQL` column whose definition the rewrite would lose (here a default) is refused, before
/// anything changes; so is one that is not a `varchar`.
#[cfg(feature = "database-container-tests")]
async fn mysql_columns_it_cannot_rewrite_are_refused(backend: Backend) {
    let database = new_users_table(backend).await;
    let db = &database.db;
    for sql in [
        "ALTER TABLE users ADD COLUMN nickname varchar(64) NOT NULL DEFAULT 'anon'",
        "ALTER TABLE users ADD COLUMN handle text NULL",
    ] {
        db.execute_sql(sql).await.expect("add a column");
    }
    insert(db, 1, "Alice", "alice@example.com", None).await;
    let snapshot = rows(db).await;
    let catalog = mysql_catalog(db).await;
    for (column, problem) in [
        (
            "nickname",
            aster_forge_auth::migrations::MysqlColumnProblem::HasDefault,
        ),
        (
            "handle",
            aster_forge_auth::migrations::MysqlColumnProblem::NotVarchar,
        ),
    ] {
        let error = run(db, &users().column(column, USERNAME))
            .await
            .expect_err("refused");
        assert!(
            matches!(
                error,
                CanonicalColumnsError::UnsupportedMysqlColumn { table: "users", column: refused, problem: found }
                    if refused == column && found == problem
            ),
            "{error:?}"
        );
    }
    assert_eq!(rows(db).await, snapshot);
    assert_eq!(mysql_catalog(db).await, catalog);
    database.cleanup().await;
}

// --- Product migration -----------------------------------------------------------------------

struct CreateUsers;

impl MigrationName for CreateUsers {
    fn name(&self) -> &'static str {
        "m20261201_000001_create_users"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for CreateUsers {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        create_users(manager).await
    }
}

struct CanonicalUsers;

impl MigrationName for CanonicalUsers {
    fn name(&self) -> &'static str {
        "m20261209_000001_canonical_users"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for CanonicalUsers {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        users().run(manager).await?;
        Ok(())
    }
}

/// The release before adoption.
struct Before;

impl MigratorTrait for Before {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(CreateUsers)]
    }
}

/// The adoption release: one more migration, calling the helper.
struct Adoption;

impl MigratorTrait for Adoption {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(CreateUsers), Box::new(CanonicalUsers)]
    }
}

async fn recorded(db: &DatabaseConnection) -> i64 {
    count(
        db,
        "SELECT COUNT(*) FROM seaql_migrations WHERE version = 'm20261209_000001_canonical_users'",
    )
    .await
}

/// Called from a product migration under `run_product_migrations` (inside the migration's own
/// transaction on `SQLite` and `PostgreSQL`), a refusal stops the startup with every listed row in
/// the operator detail, changes nothing and leaves the migration unrecorded; after the fix the
/// next start applies it.
async fn a_product_migration_reports_every_row_to_the_operator(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    run_product_migrations::<Before>(db, ForgeMigrations::new(), &lock())
        .await
        .expect("the release before adoption");
    insert(db, 1, "Alice", "alice@example.com", None).await;
    insert(db, 2, " alice", "a2@example.com", None).await;
    insert(db, 3, "Carol\u{7}", "carol@example.com", None).await;
    let snapshot = rows(db).await;

    let error = run_product_migrations::<Adoption>(db, ForgeMigrations::new(), &lock())
        .await
        .expect_err("refused");
    assert!(
        matches!(
            error,
            ForgeMigrationsError::Lock(_) | ForgeMigrationsError::ProductMigrations(_)
        ),
        "{error:?}"
    );
    let detail = error.operator_detail().to_string();
    for expected in [
        "users holds 1 values that do not parse and 1 canonical values several rows share",
        "- username of key 3: \"Carol\\u{7}\" does not parse (control_char:",
        "- username \"alice\" is the canonical value of key 1 (\"Alice\"), key 2 (\" alice\")",
    ] {
        assert!(detail.contains(expected), "{expected} not in {detail}");
    }
    assert!(!error.to_string().contains("Alice"), "{error}");
    assert_eq!(rows(db).await, snapshot);
    assert_eq!(recorded(db).await, 0);

    db.execute_sql("UPDATE users SET username = 'alice2' WHERE id = 2")
        .await
        .expect("rename");
    db.execute_sql("UPDATE users SET username = 'carol' WHERE id = 3")
        .await
        .expect("correct");
    run_product_migrations::<Adoption>(db, ForgeMigrations::new(), &lock())
        .await
        .expect("the adoption release");
    assert_eq!(recorded(db).await, 1);
    assert_eq!(
        rows(db).await,
        [
            row(1, "alice", "alice@example.com", None),
            row(2, "alice2", "a2@example.com", None),
            row(3, "carol", "carol@example.com", None),
        ]
    );
    database.cleanup().await;
}

// --- Names and schema ------------------------------------------------------------------------

/// A missing table or column is a typed error, and a name that is not a plain identifier is
/// refused before any statement (the table it would have dropped is still there).
async fn names_and_missing_schema_are_refused(backend: Backend) {
    let database = new_users_table(backend).await;
    let db = &database.db;
    insert(db, 1, "Alice", "alice@example.com", None).await;
    let error = run(
        db,
        &CanonicalColumns::new("accounts", "id").unique("username", USERNAME),
    )
    .await
    .expect_err("no table");
    assert!(
        matches!(
            error,
            CanonicalColumnsError::TableMissing { table: "accounts" }
        ),
        "{error:?}"
    );
    let error = run(db, &users().unique("login", USERNAME))
        .await
        .expect_err("no column");
    assert!(
        matches!(
            error,
            CanonicalColumnsError::ColumnMissing {
                table: "users",
                column: "login"
            }
        ),
        "{error:?}"
    );
    let error = run(
        db,
        &CanonicalColumns::new("users", "uid").unique("username", USERNAME),
    )
    .await
    .expect_err("no key");
    assert!(
        matches!(
            error,
            CanonicalColumnsError::ColumnMissing {
                table: "users",
                column: "uid"
            }
        ),
        "{error:?}"
    );
    let error = run(
        db,
        &CanonicalColumns::new("users; DROP TABLE users", "id").unique("username", USERNAME),
    )
    .await
    .expect_err("not an identifier");
    assert!(
        matches!(error, CanonicalColumnsError::InvalidName { .. }),
        "{error:?}"
    );
    assert_eq!(rows(db).await, [row(1, "Alice", "alice@example.com", None)]);
    database.cleanup().await;
}

// --- Locking ---------------------------------------------------------------------------------

/// A writer that arrives while the rewrite holds the table (paused after its locking read)
/// waits until the rewrite commits: the read, the check and the writes see one state.
#[cfg(feature = "database-container-tests")]
async fn writers_wait_for_the_rewrite(backend: Backend) {
    use aster_forge_db::interleave::Scenario;
    use aster_forge_db::lock_wait::{Session, wait_for_lock_waiter};

    let database = new_users_table(backend).await;
    insert(&database.db, 1, "Alice", "alice@example.com", None).await;
    let mut connections = database.independent_connections(2).await;
    let scenario = Scenario::new();
    let locked = scenario.arm("canonical_columns.locked").expect("arm");
    let rewriter_db = connections.remove(0);
    let rewriter = scenario.spawn("rewriter", async move {
        let outcome = run(&rewriter_db, &users()).await;
        rewriter_db.close().await.expect("close");
        outcome
    });
    let holding = locked.reached().await.expect("the rewrite holds the table");

    let writer_db = connections.remove(0);
    let session = Session::of(&writer_db)
        .await
        .expect("session")
        .expect("a network backend");
    let mut writer = tokio::spawn(async move {
        let inserted = try_insert(&writer_db, 2, "Zed-2", "zed@example.com", None).await;
        writer_db.close().await.expect("close");
        inserted
    });
    wait_for_lock_waiter(&database.db, &[session], &mut writer, "the insert waits").await;
    holding.release();
    let outcome = rewriter
        .join()
        .await
        .expect("rewriter")
        .expect("canonicalize");
    assert_eq!(outcome.rewritten_rows, 1);
    writer
        .await
        .expect("task")
        .expect("the insert goes in after the commit");
    assert_eq!(
        rows(&database.db).await,
        [
            row(1, "alice", "alice@example.com", None),
            row(2, "Zed-2", "zed@example.com", None),
        ],
        "the row inserted after the commit was not read by the rewrite"
    );
    database.cleanup().await;
}

// --- Backends --------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    non_canonical_rows_are_rewritten(backend).await;
    offenders_are_all_listed_and_nothing_changes(backend).await;
    a_product_migration_reports_every_row_to_the_operator(backend).await;
    names_and_missing_schema_are_refused(backend).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_canonical_columns() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_canonical_columns() {
    contract(Backend::Postgres).await;
    writers_wait_for_the_rewrite(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_canonical_columns() {
    contract(Backend::MySql).await;
    mysql_columns_it_cannot_rewrite_are_refused(Backend::MySql).await;
    writers_wait_for_the_rewrite(Backend::MySql).await;
}
