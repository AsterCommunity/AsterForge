//! `migrations::CanonicalColumns` on `AsterDrive`'s schema, on every backend (`SQLite` always;
//! `PostgreSQL` and `MySQL` with `database-container-tests`): `users` with `username`
//! varchar(64), `email` and `pending_email` varchar(255), each with a unique index, and
//! `user_email_claims` (#791) whose unique `email` claims both kinds of address; on `MySQL` the
//! server's case- and accent-folding default collation and a `FULLTEXT` index over `username`
//! and `email`. One call covers both tables, as Drive's adoption makes it.
//!
//! - **Rewrite** (`rewrite`): non-canonical rows of both tables become canonical, only rows that
//!   differ are written, `NULL` stays, a rerun changes nothing; on `MySQL` every column becomes
//!   `utf8mb4_0900_bin` keeping its type, length, nullability, comment and indexes, and `Alice`
//!   and `alice` compare unequal afterwards.
//! - **Check** (`CanonicalColumns::check`, in `rewrite` and `refusal`): passes where `run` succeeds
//!   and refuses with the same lists where `run` refuses, changing nothing (rows, and on `MySQL`
//!   the catalog); uniqueness comes from the `unique`/`column` declarations, not the catalog.
//! - **Refusal** (`refusal`): every unparsable value and every canonical value shared in a
//!   unique column, in either table, is listed and nothing changes in either table (rows, and on
//!   `MySQL` the collation); a pending case twin is refused, never a unique-index failure; a key
//!   that is not unique, a `MySQL` column with a default and missing schema are typed errors.
//! - **Product migration and locking** (`product`): a refusal under `run_product_migrations`
//!   reaches the operator detail; a writer waits until the rewrite commits (`PostgreSQL`,
//!   `MySQL`).

// Every item of the shared support module is used here except `independent_connections`,
// which only the container tests need.
#[cfg_attr(
    not(feature = "database-container-tests"),
    expect(
        dead_code,
        reason = "independent_connections serves the container tests only"
    )
)]
mod database_support;

use aster_forge_auth::migrations::{
    CanonicalColumns, CanonicalColumnsError, CanonicalForm, CanonicalTable, CanonicalizeOutcome,
};
use aster_forge_db::ExecuteSql as _;
use aster_forge_db_migration::big_integer_primary_key;
use aster_forge_test::database::TestDatabase;
use aster_forge_validation::username::UsernamePolicy;
use database_support::Backend;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement, Value};
use sea_orm_migration::prelude::*;

const USERNAME: CanonicalForm = CanonicalForm::Username(UsernamePolicy::ASCII_4_TO_16);
/// The `FULLTEXT` index `AsterDrive` keeps over `username` and `email` on `MySQL`.
const MYSQL_SEARCH_INDEX: &str = "ftx_users_search";

/// One `users` row: id, username, email, pending email.
type UserRow = (i64, String, String, Option<String>);
/// One `user_email_claims` row: id, user id, email, kind.
type ClaimRow = (i64, i64, String, String);

/// Drive's call: both tables in one run.
fn drive() -> CanonicalColumns {
    CanonicalColumns::new()
        .table(
            CanonicalTable::new("users", "id")
                .unique("username", USERNAME)
                .unique("email", CanonicalForm::Email)
                .unique("pending_email", CanonicalForm::Email),
        )
        .table(CanonicalTable::new("user_email_claims", "id").unique("email", CanonicalForm::Email))
}

/// Drive's `users` (baseline) and `user_email_claims` (#791) as its migrations create them.
async fn create_drive_schema(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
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
    manager
        .create_index(
            Index::create()
                .name("idx_users_pending_email")
                .table(Alias::new("users"))
                .col(Alias::new("pending_email"))
                .unique()
                .to_owned(),
        )
        .await?;
    manager
        .create_table(
            Table::create()
                .table(Alias::new("user_email_claims"))
                .col(big_integer_primary_key(Alias::new("id")))
                .col(
                    ColumnDef::new(Alias::new("user_id"))
                        .big_integer()
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("email"))
                        .string_len(255)
                        .not_null(),
                )
                .col(ColumnDef::new(Alias::new("kind")).string_len(16).not_null())
                .foreign_key(
                    ForeignKey::create()
                        .from(Alias::new("user_email_claims"), Alias::new("user_id"))
                        .to(Alias::new("users"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .to_owned(),
        )
        .await?;
    for (name, columns) in [
        ("idx_user_email_claims_email", &["email"][..]),
        ("idx_user_email_claims_user_kind", &["user_id", "kind"][..]),
    ] {
        let mut index = Index::create();
        index
            .name(name)
            .table(Alias::new("user_email_claims"))
            .unique();
        for column in columns {
            index.col(Alias::new(*column));
        }
        manager.create_index(index).await?;
    }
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

/// One empty database on a backend and its main pool. `cleanup` closes the pool, then drops the
/// database.
struct Fixture {
    database: TestDatabase,
    db: DatabaseConnection,
}

impl Fixture {
    async fn open(backend: Backend) -> Self {
        let (database, db) = backend.open().await;
        Self { database, db }
    }

    /// `n` more connections to the same database, each a pool of one.
    #[cfg(feature = "database-container-tests")]
    async fn independent_connections(&self, n: usize) -> Vec<DatabaseConnection> {
        database_support::independent_connections(&self.database, n).await
    }

    async fn cleanup(self) {
        self.db.close().await.expect("close");
        self.database.cleanup().await;
    }
}

async fn new_drive_database(backend: Backend) -> Fixture {
    let database = Fixture::open(backend).await;
    create_drive_schema(&SchemaManager::new(&database.db))
        .await
        .expect("create Drive's tables");
    database
}

fn placeholders(backend: DatabaseBackend, count: usize) -> String {
    (1..=count)
        .map(|index| match backend {
            DatabaseBackend::Postgres => format!("${index}"),
            _ => "?".to_owned(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

async fn try_insert_user(
    db: &DatabaseConnection,
    id: i64,
    username: &str,
    email: &str,
    pending: Option<&str>,
) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    db.execute_raw(Statement::from_sql_and_values(
        backend,
        format!(
            "INSERT INTO users (id, username, email, pending_email) VALUES ({})",
            placeholders(backend, 4)
        ),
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

async fn insert_claim(db: &DatabaseConnection, id: i64, user_id: i64, email: &str, kind: &str) {
    let backend = db.get_database_backend();
    db.execute_raw(Statement::from_sql_and_values(
        backend,
        format!(
            "INSERT INTO user_email_claims (id, user_id, email, kind) VALUES ({})",
            placeholders(backend, 4)
        ),
        [id.into(), user_id.into(), email.into(), kind.into()],
    ))
    .await
    .expect("insert a claim");
}

/// A user and its claims, as Drive writes them: claim `2 * id - 1` for the email, `2 * id` for
/// the pending address.
async fn add_user(
    db: &DatabaseConnection,
    id: i64,
    username: &str,
    email: &str,
    pending: Option<&str>,
) {
    try_insert_user(db, id, username, email, pending)
        .await
        .expect("insert a user");
    insert_claim(db, 2 * id - 1, id, email, "email").await;
    if let Some(pending) = pending {
        insert_claim(db, 2 * id, id, pending, "pending_email").await;
    }
}

async fn users(db: &DatabaseConnection) -> Vec<UserRow> {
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

async fn claims(db: &DatabaseConnection) -> Vec<ClaimRow> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        "SELECT id, user_id, email, kind FROM user_email_claims ORDER BY id",
    ))
    .await
    .expect("read claims")
    .iter()
    .map(|row| {
        (
            row.try_get_by_index(0).expect("id"),
            row.try_get_by_index(1).expect("user_id"),
            row.try_get_by_index(2).expect("email"),
            row.try_get_by_index(3).expect("kind"),
        )
    })
    .collect()
}

fn user(id: i64, username: &str, email: &str, pending: Option<&str>) -> UserRow {
    (
        id,
        username.to_owned(),
        email.to_owned(),
        pending.map(str::to_owned),
    )
}

fn claim(id: i64, user_id: i64, email: &str, kind: &str) -> ClaimRow {
    (id, user_id, email.to_owned(), kind.to_owned())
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

fn backend_is_mysql(db: &DatabaseConnection) -> bool {
    db.get_database_backend() == DatabaseBackend::MySql
}

/// `MySQL`'s description of `table`: every column (name, type, nullability, comment, collation)
/// and every index (name, uniqueness, type, columns).
type MysqlCatalog = (Vec<Vec<Option<String>>>, Vec<Vec<Option<String>>>);

async fn mysql_catalog(db: &DatabaseConnection, table: &str) -> MysqlCatalog {
    let read = async |sql: String, width: usize| -> Vec<Vec<Option<String>>> {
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
        format!(
            "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_COMMENT, COLLATION_NAME \
             FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}' ORDER BY ORDINAL_POSITION"
        ),
        5,
    )
    .await;
    let indexes = read(
        format!(
            "SELECT INDEX_NAME, CAST(NON_UNIQUE AS CHAR), INDEX_TYPE, \
             GROUP_CONCAT(COLUMN_NAME ORDER BY SEQ_IN_INDEX) \
             FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}' \
             GROUP BY INDEX_NAME, NON_UNIQUE, INDEX_TYPE ORDER BY INDEX_NAME"
        ),
        4,
    )
    .await;
    (columns, indexes)
}

/// Both tables' `MySQL` catalogs, `None` elsewhere.
async fn mysql_catalogs(db: &DatabaseConnection) -> Option<(MysqlCatalog, MysqlCatalog)> {
    if backend_is_mysql(db) {
        Some((
            mysql_catalog(db, "users").await,
            mysql_catalog(db, "user_email_claims").await,
        ))
    } else {
        None
    }
}

// --- Backends --------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    rewrite::non_canonical_rows_are_rewritten(backend).await;
    refusal::offenders_of_both_tables_are_listed_and_nothing_changes(backend).await;
    refusal::a_pending_twin_is_refused_not_a_unique_failure(backend).await;
    refusal::declarations_decide_uniqueness_not_the_catalog(backend).await;
    refusal::keys_and_missing_schema_are_refused(backend).await;
    product::a_product_migration_reports_every_row_to_the_operator(backend).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_canonical_columns() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_canonical_columns() {
    contract(Backend::Postgres).await;
    refusal::a_value_too_long_once_canonical_is_refused(Backend::Postgres).await;
    product::writers_wait_for_the_rewrite(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_canonical_columns() {
    contract(Backend::MySql).await;
    refusal::a_value_too_long_once_canonical_is_refused(Backend::MySql).await;
    refusal::mysql_columns_it_cannot_rewrite_are_refused(Backend::MySql).await;
    product::writers_wait_for_the_rewrite(Backend::MySql).await;
}

#[path = "canonicalize/product.rs"]
mod product;
#[path = "canonicalize/refusal.rs"]
mod refusal;
#[path = "canonicalize/rewrite.rs"]
mod rewrite;
