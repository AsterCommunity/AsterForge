//! The `SQLite` writer's per-connection PRAGMAs survive a connection replacement.

use super::*;

/// Replacing the writer's only connection must reapply the connection-local PRAGMAs; otherwise
/// a reopened connection would run with `SQLite`'s defaults (no busy wait, foreign keys off,
/// full sync).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_writer_reapplies_pragmas_after_connection_is_replaced() {
    async fn pragma(db: &sea_orm::DatabaseConnection, sql: &str) -> i64 {
        db.query_one_raw(sea_orm::Statement::from_string(
            sea_orm::DbBackend::Sqlite,
            sql.to_owned(),
        ))
        .await
        .expect("PRAGMA query")
        .expect("PRAGMA row")
        .try_get_by_index::<i64>(0)
        .expect("integer PRAGMA")
    }
    async fn pragmas(db: &sea_orm::DatabaseConnection) -> (i64, i64, i64) {
        (
            pragma(db, "PRAGMA busy_timeout").await,
            pragma(db, "PRAGMA synchronous").await,
            pragma(db, "PRAGMA foreign_keys").await,
        )
    }

    let database = SqliteTestDatabase::new("writer-pragmas");
    let writer = DatabaseConfig {
        url: database.url().into(),
        pool_size: 1,
        retry_count: 0,
    }
    .opener()
    .open()
    .await
    .expect("sqlite writer should connect");
    let db = writer.writer().clone();
    let before = pragmas(&db).await;
    assert_eq!(
        before,
        (15_000, 1, 1),
        "writer connection applies busy_timeout, synchronous=NORMAL and foreign_keys=ON"
    );

    let detached = db
        .get_sqlite_connection_pool()
        .acquire()
        .await
        .expect("the writer's only connection")
        .detach();
    drop(detached);

    let after = pragmas(&db).await;
    assert_eq!(
        after, before,
        "a replaced writer connection reapplies the connection-local PRAGMAs"
    );
    writer.close().await.expect("close writer");
}

/// A permanent writer setup failure is returned at once with its driver cause, not retried by
/// the pool's `after_connect` into an acquire timeout.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_writer_setup_failure_keeps_the_driver_cause() {
    use crate::{DbOpenError, DbOpenErrorKind, DriverStage};

    let directory = aster_forge_test::temp::TestTempDir::new("writer-not-a-database");
    let path = directory.path().join("not-a-database.db");
    std::fs::write(&path, b"this is not a sqlite database").expect("write corrupt file");
    let config = DatabaseConfig {
        url: aster_forge_test::temp::sqlite_database_url(path).into(),
        pool_size: 1,
        retry_count: 0,
    };
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), config.opener().open())
        .await
        .expect("setup failure must not wait for the pool acquire timeout")
        .expect_err("a non-SQLite file must be refused");
    assert_eq!(result.kind(), DbOpenErrorKind::Unreachable);
    let DbOpenError::Connect(driver) = &result else {
        panic!("{result:?}");
    };
    assert_eq!(
        driver.stage(),
        DriverStage::Operation,
        "driver: {:?}",
        driver.driver()
    );
    assert!(
        driver.driver().to_string().contains("not a database"),
        "{:?}",
        driver.driver()
    );
}
