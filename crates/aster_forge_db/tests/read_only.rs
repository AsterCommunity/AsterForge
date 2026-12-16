//! A read-only server is `ReadOnly` (#457), which nothing retries: a `SQLite` file opened
//! read-only and a `PostgreSQL` session whose transactions are read-only. (`MySQL`'s `1290` and
//! `1836` need `super_read_only` on the shared server, so they are covered by the code table's
//! unit test only.)

#![cfg(feature = "database-container-tests")]

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_test::postgres::PostgresTestContainer;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm::{ConnectOptions, ConnectionTrait, Database};

/// `sql` fails as `ReadOnly`, which nothing retries.
async fn refused(db: &impl ConnectionTrait, sql: &str) {
    let error = DbError::from(db.execute_sql(sql).await.expect_err(sql));
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::ReadOnly),
        "{sql}: {error:?}"
    );
    assert!(!error.is_retryable(), "{sql}");
}

const TABLE: &str = "CREATE TABLE rows_written (id INTEGER PRIMARY KEY)";
const INSERT: &str = "INSERT INTO rows_written VALUES (1)";

// `database-container-tests` brings the network drivers only: the SQLite case needs `sqlite`.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_a_read_only_file() {
    let database = aster_forge_test::temp::SqliteTestDatabase::new("read-only");
    let db = Database::connect(database.url()).await.expect("connect");
    db.execute_sql(TABLE).await.unwrap();
    db.close().await.unwrap();
    let read_only = Database::connect(database.url().replace("mode=rwc", "mode=ro"))
        .await
        .expect("connect read-only");
    refused(&read_only, INSERT).await;
    read_only.close().await.unwrap();
}

#[tokio::test]
async fn postgres_a_read_only_session() {
    let container =
        PostgresTestContainer::start(&TestContainerSuite::new("asterforge-db-read-only")).await;
    let database = container.create_database("read_only").await;
    let mut options = ConnectOptions::new(database.url());
    options.max_connections(1).min_connections(1);
    let db = Database::connect(options).await.expect("connect");
    db.execute_sql(TABLE).await.unwrap();
    db.execute_sql("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY")
        .await
        .unwrap();
    refused(&db, INSERT).await;
    db.close().await.unwrap();
    database.cleanup().await;
}
