//! The probe's `SQLite` side and its refusals; `tests/lock_wait.rs` covers `PostgreSQL` and
//! `MySQL` against real servers.

use super::{Session, assert_contends, short_lock_waits, wait_for_lock_waiter};
use crate::ExecuteSql as _;
use crate::{DatabaseErrorKind, DbError};
use aster_forge_test::temp::SqliteTestDatabase;
use sea_orm::{ConnectOptions, ConnectionTrait as _, Database, DatabaseConnection};

async fn pool(database: &SqliteTestDatabase, max: u32) -> DatabaseConnection {
    let mut options = ConnectOptions::new(database.url());
    options.max_connections(max);
    Database::connect(options).await.expect("sqlite")
}

#[tokio::test]
async fn sqlite_has_no_session_to_observe() {
    let database = SqliteTestDatabase::new("lock-wait-session");
    // Not even a pool of several connections is refused: there is nothing to key by.
    assert_eq!(
        Session::of(&pool(&database, 4).await).await.expect("of"),
        None
    );
    assert_eq!(
        Session::of(&pool(&database, 1).await).await.expect("of"),
        None
    );
}

/// The setting reaches one connection only, so a pool of more is refused, and so is a handle
/// without a native pool.
#[tokio::test]
async fn short_lock_waits_needs_a_pool_of_one_connection() {
    let database = SqliteTestDatabase::new("lock-wait-one-connection");
    let error = short_lock_waits(&pool(&database, 2).await)
        .await
        .expect_err("two connections");
    assert!(error.to_string().contains("up to 2"), "{error}");
    let error = short_lock_waits(&sea_orm::DatabaseConnection::default())
        .await
        .expect_err("no pool");
    assert!(error.to_string().contains("native SQLx pool"), "{error}");

    let one = pool(&database, 1).await;
    short_lock_waits(&one).await.expect("one connection");
    let row = one
        .query_one_raw(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "PRAGMA busy_timeout",
        ))
        .await
        .expect("read")
        .expect("row");
    assert_eq!(row.try_get_by_index::<i64>(0).expect("timeout"), 50);
}

/// A writer with short lock waits contends with a held writer lock at its `BEGIN IMMEDIATE`: a
/// retryable lock timeout, within the busy timeout.
#[tokio::test]
async fn a_writer_contends_with_a_held_writer_lock() {
    let database = SqliteTestDatabase::new("lock-wait-contends");
    let holder = pool(&database, 1).await;
    holder
        .execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY)")
        .await
        .expect("table");
    let held = crate::transaction::begin_write(&holder)
        .await
        .expect("begin");
    let contender = pool(&database, 1).await;
    short_lock_waits(&contender).await.expect("short waits");
    let started = std::time::Instant::now();
    assert_contends(crate::transaction::begin_write(&contender), |error| {
        Some(error)
    })
    .await;
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    crate::transaction::rollback(held).await.expect("rollback");
    let free = crate::transaction::begin_write(&contender)
        .await
        .expect("free again");
    crate::transaction::rollback(free).await.expect("rollback");
}

#[tokio::test]
#[should_panic(expected = "succeeded instead of contending: 7")]
async fn assert_contends_fails_an_attempt_that_succeeds() {
    assert_contends(async { Ok::<_, DbError>(7) }, |error| Some(error)).await;
}

#[tokio::test]
#[should_panic(expected = "not with a retryable lock timeout")]
async fn assert_contends_fails_another_database_error() {
    assert_contends(
        async {
            Err::<(), _>(DbError::Inferred {
                kind: DatabaseErrorKind::UniqueConstraint,
                what: "duplicate",
            })
        },
        |error| Some(error),
    )
    .await;
}

#[tokio::test]
#[should_panic(expected = "without a database error: \"not a database error\"")]
async fn assert_contends_fails_an_error_without_a_database_error() {
    assert_contends(async { Err::<(), _>("not a database error") }, |_| None).await;
}

#[tokio::test]
#[should_panic(expected = "no session to observe")]
async fn waiting_for_no_session_is_refused() {
    let database = SqliteTestDatabase::new("lock-wait-no-session");
    let observer = pool(&database, 1).await;
    let mut contender = std::pin::pin!(std::future::pending::<()>());
    wait_for_lock_waiter(&observer, &[], &mut contender, "nothing").await;
}
