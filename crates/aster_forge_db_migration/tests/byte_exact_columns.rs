//! `ByteExactColumns` and `testing::assert_byte_exact_keys`: on `MySQL` every listed column
//! becomes `utf8mb4_0900_bin` with every other attribute and index kept, case-, accent- and
//! trailing-space-only variants become distinct, a rerun and a resumed run complete the work, and
//! columns it cannot alter (a foreign key, a `FULLTEXT` partner left out, not `utf8mb4`, not a
//! string) are refused before anything changes; on `SQLite` and `PostgreSQL` it checks the names
//! and changes nothing.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use aster_forge_db::ExecuteSql as _;
use aster_forge_db_migration::testing::assert_byte_exact_keys;
use aster_forge_db_migration::{ByteExactColumns, ByteExactColumnsError, ByteExactProblem};
use aster_forge_test::database::TestDatabase;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm_migration::prelude::SchemaManager;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

/// The suite whose shared containers these tests' databases live on.
const SUITE: &str = "aster-forge-db-migration-forge";

/// A product table as an older release created it under `MySQL`'s default collation: a unique
/// name, a column with a default and comment under `utf8mb4_bin`, a nullable unique token, a
/// `FULLTEXT` index over name and body, virtual and stored generated columns, an invisible
/// column, a reserved word with a comment of quotes and backticks, an expression default, one
/// column already byte-exact, and an `enum` in a unique key (not a string column, so
/// `assert_byte_exact_keys` leaves it alone).
const FILES: &str = "CREATE TABLE files (
    id bigint NOT NULL AUTO_INCREMENT PRIMARY KEY,
    name varchar(255) NOT NULL,
    title varchar(64) COLLATE utf8mb4_bin NOT NULL DEFAULT 'it''s new' COMMENT 'shown, not compared',
    token char(32) NULL,
    body text NOT NULL,
    lower_name varchar(255) GENERATED ALWAYS AS (lower(name)) VIRTUAL,
    secret varchar(16) NULL DEFAULT 'x' INVISIBLE,
    tag varchar(8) COLLATE utf8mb4_0900_bin NOT NULL DEFAULT '',
    `rank` varchar(8) NOT NULL DEFAULT 'x' COMMENT 'it''s `ranked` \"high\", a b',
    code varchar(36) NOT NULL DEFAULT (uuid()),
    upper_name varchar(255) GENERATED ALWAYS AS (upper(name)) STORED,
    status enum('open', 'closed') NOT NULL DEFAULT 'open',
    UNIQUE KEY idx_files_name (name),
    UNIQUE KEY idx_files_token (token),
    UNIQUE KEY idx_files_status_id (status, id),
    KEY idx_files_lower_name (lower_name),
    FULLTEXT KEY idx_files_text (name, body)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci";

/// Shares reference files by a string key, so both columns are a foreign key.
const SHARES: &[&str] = &[
    "CREATE TABLE owners (code varchar(32) NOT NULL PRIMARY KEY, label varchar(32) CHARACTER SET \
     latin1 NULL, seats int NULL) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci",
    "CREATE TABLE shares (id bigint NOT NULL AUTO_INCREMENT PRIMARY KEY, owner_code varchar(32) \
     NOT NULL, slug varchar(64) NOT NULL, UNIQUE KEY idx_shares_slug (slug), CONSTRAINT \
     fk_shares_owner FOREIGN KEY (owner_code) REFERENCES owners (code)) ENGINE=InnoDB DEFAULT \
     CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci",
];

const ALL_FILES: &[&str] = &[
    "name",
    "title",
    "token",
    "body",
    "lower_name",
    "secret",
    "tag",
    "rank",
    "code",
    "upper_name",
];

/// Every attribute of a column but its collation, and every index of the table.
async fn shape(db: &DatabaseConnection, table: &str) -> (Vec<Vec<Option<String>>>, Vec<String>) {
    let columns = rows(
        db,
        &format!(
            "SELECT COLUMN_NAME, COLUMN_TYPE, CHARACTER_SET_NAME, IS_NULLABLE, COLUMN_DEFAULT, \
             EXTRA, COLUMN_COMMENT, GENERATION_EXPRESSION, CAST(ORDINAL_POSITION AS CHAR) \
             FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() \
             AND TABLE_NAME = '{table}' ORDER BY ORDINAL_POSITION"
        ),
        9,
    )
    .await;
    let indexes = rows(
        db,
        &format!(
            "SELECT INDEX_NAME, CAST(NON_UNIQUE AS CHAR), INDEX_TYPE, COLUMN_NAME, \
             CAST(SEQ_IN_INDEX AS CHAR) FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}' \
             ORDER BY INDEX_NAME, SEQ_IN_INDEX"
        ),
        5,
    )
    .await
    .into_iter()
    .map(|row| format!("{row:?}"))
    .collect();
    (columns, indexes)
}

async fn collations(db: &DatabaseConnection, table: &str) -> Vec<(String, Option<String>)> {
    rows(
        db,
        &format!(
            "SELECT COLUMN_NAME, COLLATION_NAME FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}' \
             AND COLLATION_NAME IS NOT NULL ORDER BY ORDINAL_POSITION"
        ),
        2,
    )
    .await
    .into_iter()
    .map(|row| {
        let mut row = row.into_iter();
        (
            row.next().flatten().expect("a column name"),
            row.next().flatten(),
        )
    })
    .collect()
}

async fn rows(db: &DatabaseConnection, sql: &str, width: usize) -> Vec<Vec<Option<String>>> {
    db.query_all_raw(Statement::from_string(db.get_database_backend(), sql))
        .await
        .expect("query")
        .iter()
        .map(|row| {
            (0..width)
                .map(|index| {
                    row.try_get_by_index::<Option<String>>(index)
                        .or_else(|_| {
                            row.try_get_by_index::<Option<Vec<u8>>>(index).map(|bytes| {
                                bytes.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                            })
                        })
                        .expect("a text cell")
                })
                .collect()
        })
        .collect()
}

async fn execute(db: &DatabaseConnection, sql: &str) {
    db.execute_sql(sql).await.expect(sql);
}

async fn make_byte_exact(
    db: &DatabaseConnection,
    columns: &ByteExactColumns,
) -> Result<usize, ByteExactColumnsError> {
    let manager = SchemaManager::new(db);
    columns.prepare(&manager).await?.apply(&manager).await
}

fn refused(
    result: Result<usize, ByteExactColumnsError>,
) -> (&'static str, &'static str, ByteExactProblem) {
    match result {
        Err(ByteExactColumnsError::Unsupported {
            table,
            column,
            problem,
        }) => (table, column, problem),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// The listed columns become byte-exact and keep everything else; values that only differ in
/// case, accent or trailing space become distinct; a rerun alters nothing.
async fn mysql_columns_become_byte_exact(db: &DatabaseConnection) {
    execute(db, FILES).await;
    execute(
        db,
        "INSERT INTO files (name, title, token, body) VALUES ('a.txt', 'A', 'tok', 'b')",
    )
    .await;
    for duplicate in ["A.txt", "\u{e1}.txt"] {
        let insert = format!("INSERT INTO files (name, body) VALUES ('{duplicate}', 'b')");
        assert!(
            db.execute_sql(&insert).await.is_err(),
            "{duplicate:?} under the default"
        );
    }
    let before = shape(db, "files").await;
    // The product's schema test sees every key that compares loosely.
    let check = tokio::spawn({
        let db = db.clone();
        async move { assert_byte_exact_keys(&db, &[]).await }
    });
    assert!(check.await.expect_err("loose keys").is_panic());
    assert_byte_exact_keys(db, &[("files", "name"), ("FILES", "Token")]).await;

    let columns = ByteExactColumns::new().table("files", ALL_FILES);
    let prepared = columns
        .prepare(&SchemaManager::new(db))
        .await
        .expect("prepare");
    assert_eq!(prepared.pending_columns(), 9, "tag is byte-exact already");
    assert_eq!(
        collations(db, "files").await[0].1.as_deref(),
        Some("utf8mb4_0900_ai_ci")
    );
    assert_eq!(
        prepared
            .apply(&SchemaManager::new(db))
            .await
            .expect("apply"),
        9
    );
    assert_eq!(shape(db, "files").await, before);
    for (column, collation) in collations(db, "files").await {
        // The enum keeps its collation: it is not a string column and was not listed.
        let expected = if column == "status" {
            "utf8mb4_0900_ai_ci"
        } else {
            "utf8mb4_0900_bin"
        };
        assert_eq!(collation.as_deref(), Some(expected), "{column}");
    }
    // `utf8mb4_0900_bin` is `NO PAD`: a trailing space is a different value too.
    for distinct in ["A.txt", "\u{e1}.txt", "a.txt "] {
        let insert = format!("INSERT INTO files (name, body) VALUES ('{distinct}', 'b')");
        execute(db, &insert).await;
    }
    // A stale allowance fails; no allowance is needed any more.
    let check = tokio::spawn({
        let db = db.clone();
        async move { assert_byte_exact_keys(&db, &[("files", "name")]).await }
    });
    assert!(check.await.expect_err("stale").is_panic());
    assert_byte_exact_keys(db, &[]).await;

    assert_eq!(make_byte_exact(db, &columns).await.expect("rerun"), 0);
}

/// An interrupted run (the first table done, the second not) completes on a rerun.
async fn mysql_a_resumed_run_completes(db: &DatabaseConnection) {
    execute(db, FILES).await;
    for sql in SHARES {
        execute(db, sql).await;
    }
    let first = ByteExactColumns::new().table("files", &["name", "body"]);
    assert_eq!(make_byte_exact(db, &first).await.expect("first table"), 2);
    let both = ByteExactColumns::new()
        .table("files", &["name", "body"])
        .table("shares", &["slug"]);
    assert_eq!(make_byte_exact(db, &both).await.expect("the rest"), 1);
    assert_eq!(make_byte_exact(db, &both).await.expect("rerun"), 0);
}

/// Columns it cannot alter are refused before anything changes, whichever table comes first.
async fn mysql_unsupported_columns_are_refused(db: &DatabaseConnection) {
    execute(db, FILES).await;
    for sql in SHARES {
        execute(db, sql).await;
    }
    let before = (
        shape(db, "files").await,
        collations(db, "files").await,
        collations(db, "shares").await,
        collations(db, "owners").await,
    );
    for (columns, expected) in [
        (
            ByteExactColumns::new().table("shares", &["slug", "owner_code"]),
            ("shares", "owner_code", ByteExactProblem::ForeignKey),
        ),
        (
            ByteExactColumns::new().table("owners", &["code"]),
            ("owners", "code", ByteExactProblem::ForeignKey),
        ),
        (
            ByteExactColumns::new()
                .table("shares", &["slug"])
                .table("files", &["name"]),
            ("files", "name", ByteExactProblem::FulltextPartner),
        ),
        (
            ByteExactColumns::new().table("owners", &["label"]),
            ("owners", "label", ByteExactProblem::NotUtf8mb4),
        ),
        (
            ByteExactColumns::new().table("owners", &["seats"]),
            ("owners", "seats", ByteExactProblem::NotAString),
        ),
    ] {
        assert_eq!(refused(make_byte_exact(db, &columns).await), expected);
    }
    let after = (
        shape(db, "files").await,
        collations(db, "files").await,
        collations(db, "shares").await,
        collations(db, "owners").await,
    );
    assert_eq!(after, before);
}

/// Every backend checks the names and the schema; only `MySQL` alters anything.
async fn names_and_schema_are_checked(db: &DatabaseConnection) {
    execute(
        db,
        "CREATE TABLE tokens (id bigint NOT NULL PRIMARY KEY, token varchar(64) NOT NULL)",
    )
    .await;
    let manager = SchemaManager::new(db);
    assert!(matches!(
        ByteExactColumns::new()
            .table("missing", &["token"])
            .prepare(&manager)
            .await,
        Err(ByteExactColumnsError::TableMissing { table: "missing" })
    ));
    assert!(matches!(
        ByteExactColumns::new()
            .table("tokens", &["token", "missing"])
            .prepare(&manager)
            .await,
        Err(ByteExactColumnsError::ColumnMissing {
            table: "tokens",
            column: "missing"
        })
    ));
    let mysql = db.get_database_backend() == DatabaseBackend::MySql;
    let altered = make_byte_exact(db, &ByteExactColumns::new().table("tokens", &["token"]))
        .await
        .expect("token");
    assert_eq!(altered, usize::from(mysql));
    assert_byte_exact_keys(db, &[]).await;
}

async fn on(handle: TestDatabase, scenario: impl AsyncFnOnce(&DatabaseConnection)) {
    let db = handle.connect().await;
    scenario(&db).await;
    db.close().await.expect("close");
    handle.cleanup().await;
}

async fn mysql() -> TestDatabase {
    TestDatabase::mysql(&TestContainerSuite::new(SUITE), "byte_exact").await
}

#[tokio::test]
async fn mysql_byte_exact_columns() {
    on(mysql().await, mysql_columns_become_byte_exact).await;
}

#[tokio::test]
async fn mysql_resumed_run() {
    on(mysql().await, mysql_a_resumed_run_completes).await;
}

#[tokio::test]
async fn mysql_refusals() {
    on(mysql().await, mysql_unsupported_columns_are_refused).await;
}

#[tokio::test]
async fn mysql_names_and_schema() {
    on(mysql().await, names_and_schema_are_checked).await;
}

#[tokio::test]
async fn postgres_names_and_schema() {
    on(
        TestDatabase::postgres(&TestContainerSuite::new(SUITE), "byte_exact").await,
        names_and_schema_are_checked,
    )
    .await;
}

#[tokio::test]
async fn sqlite_names_and_schema() {
    on(
        TestDatabase::sqlite("byte-exact"),
        names_and_schema_are_checked,
    )
    .await;
}
