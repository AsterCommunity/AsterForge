//! A transaction past its deadline (`RetryConfig::within`) lets its locks go at the deadline, not
//! when the lock it waits for is released: on `PostgreSQL` and `MySQL` the runner cancels the
//! statement in flight on the server, so while the other holder still holds its row, the
//! transaction's own row can be locked at once. `SQLite` has no cancel: the transaction is dropped
//! at the deadline, waiting holds no lock, and the next writer goes as soon as the holder ends.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::let_underscore_must_use,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::time::{Duration, Instant};

use aster_forge_db::retry::RetryConfig;
use aster_forge_db::transaction::{Attempt, with_transaction_retrying};
use aster_forge_db::{DatabaseErrorKind, DbError, DeadlineCut, ExecuteSql as _};
use aster_forge_test::mysql::MysqlTestContainer;
use aster_forge_test::postgres::PostgresTestContainer;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, Statement,
};

const DEADLINE: Duration = Duration::from_millis(500);

/// Runs a transaction-control statement (`BEGIN`, `ROLLBACK`) outside the prepared-statement
/// protocol, which `MySQL` refuses them through (1295).
async fn control(db: &DatabaseConnection, sql: &str) {
    db.execute_unprepared_sql(sql, None).await.expect(sql);
}

/// One connection, so the statements below run on one session.
async fn session(url: &str) -> DatabaseConnection {
    let mut options = ConnectOptions::new(url);
    options.max_connections(1).min_connections(1);
    Database::connect(options).await.expect("connect")
}

async fn tables(db: &DatabaseConnection) {
    for sql in [
        "CREATE TABLE accounts (id INTEGER NOT NULL PRIMARY KEY)",
        "CREATE TABLE profiles (id INTEGER NOT NULL PRIMARY KEY)",
        "INSERT INTO accounts (id) VALUES (1), (2)",
        "INSERT INTO profiles (id) VALUES (1)",
    ] {
        db.execute_sql(sql).await.expect(sql);
    }
}

/// A transaction within [`DEADLINE`] that locks the account, then waits for `wait` (a statement
/// another session blocks). It ends past its deadline, never retried, and it took less than the
/// deadline plus `slack`.
async fn cut(db: &DatabaseConnection, wait: &'static str, slack: Duration) {
    cut_account(db, 1, wait, slack).await;
}

/// [`cut`], locking `account`.
async fn cut_account(db: &DatabaseConnection, account: i64, wait: &'static str, slack: Duration) {
    let started = Instant::now();
    let lock = format!("UPDATE accounts SET id = id WHERE id = {account}");
    let lock = lock.as_str();
    let result = with_transaction_retrying(
        db,
        &RetryConfig::deadlock().within(DEADLINE),
        |Attempt { txn, .. }| {
            Box::pin(async move {
                txn.execute_sql(lock).await?;
                txn.execute_sql(wait).await?;
                Ok::<_, DbError>(())
            })
        },
        |_: &DbError| true,
    )
    .await;
    assert!(
        matches!(
            result,
            Err(DbError::PastDeadline {
                deadline: DEADLINE,
                cut: DeadlineCut::Statement,
            })
        ),
        "{result:?}"
    );
    assert!(
        started.elapsed() < DEADLINE + slack,
        "cut at the deadline: {:?}",
        started.elapsed()
    );
}

/// On a server: the holder keeps the profile row; the cut transaction locked the account row and
/// waited for the profile's. While the holder still holds it, the account row locks at once.
async fn on_a_server(url: &str) {
    let db = Database::connect(url).await.expect("connect");
    tables(&db).await;
    let holder = session(url).await;
    control(&holder, "BEGIN").await;
    holder
        .execute_sql("SELECT id FROM profiles WHERE id = 1 FOR UPDATE")
        .await
        .expect("hold the profile");
    // The cancel, not the grace period's backstop, ends it.
    cut(
        &db,
        "SELECT id FROM profiles WHERE id = 1 FOR UPDATE",
        Duration::from_secs(2),
    )
    .await;
    let probe = session(url).await;
    control(&probe, "BEGIN").await;
    probe
        .execute_sql("SELECT id FROM accounts WHERE id = 1 FOR UPDATE NOWAIT")
        .await
        .expect("the account row is free while the holder still holds the profile");
    control(&probe, "ROLLBACK").await;
    control(&holder, "ROLLBACK").await;
    for connection in [probe, holder, db] {
        connection.close().await.expect("close");
    }
    an_exhausted_pool_still_cancels(url).await;
    the_cut_attempt_never_commits(url).await;
    a_cancel_of_an_idle_session_changes_nothing(url).await;
}

/// Every connection of the pool waits on the holder's lock: the cancels come from fresh
/// connections outside it, so both transactions end at the deadline, not after the pool's acquire
/// timeout, and their rows are free while the holder still holds.
async fn an_exhausted_pool_still_cancels(url: &str) {
    let mut options = ConnectOptions::new(url);
    options.max_connections(2).min_connections(2);
    let db = Database::connect(options).await.expect("connect");
    let holder = session(url).await;
    control(&holder, "BEGIN").await;
    holder
        .execute_sql("SELECT id FROM profiles WHERE id = 1 FOR UPDATE")
        .await
        .expect("hold the profile");
    let wait = "SELECT id FROM profiles WHERE id = 1 FOR UPDATE";
    tokio::join!(
        cut_account(&db, 1, wait, Duration::from_secs(2)),
        cut_account(&db, 2, wait, Duration::from_secs(2)),
    );
    let probe = session(url).await;
    control(&probe, "BEGIN").await;
    probe
        .execute_sql("SELECT id FROM accounts WHERE id IN (1, 2) FOR UPDATE NOWAIT")
        .await
        .expect("both rows are free while the holder still holds");
    control(&probe, "ROLLBACK").await;
    control(&holder, "ROLLBACK").await;
    for connection in [probe, holder, db] {
        connection.close().await.expect("close");
    }
}

/// Past the deadline, an attempt never commits, whatever its callback makes of the cancel: one
/// that waits off the database (idle in its transaction) and one that swallows the cancelled
/// statement's error both return `Ok`, and both roll back with `PastDeadline`.
async fn the_cut_attempt_never_commits(url: &str) {
    let db = Database::connect(url).await.expect("connect");
    let holder = session(url).await;
    control(&holder, "BEGIN").await;
    holder
        .execute_sql("SELECT id FROM profiles WHERE id = 1 FOR UPDATE")
        .await
        .expect("hold the profile");
    for (id, swallow) in [(10, false), (11, true)] {
        let result = with_transaction_retrying(
            &db,
            &RetryConfig::deadlock().within(DEADLINE),
            |Attempt { txn, .. }| {
                Box::pin(async move {
                    txn.execute_sql(&format!("INSERT INTO accounts (id) VALUES ({id})"))
                        .await?;
                    if swallow {
                        let _ = txn
                            .execute_sql("SELECT id FROM profiles WHERE id = 1 FOR UPDATE")
                            .await;
                    } else {
                        tokio::time::sleep(DEADLINE * 3).await;
                    }
                    Ok::<_, DbError>(())
                })
            },
            |_: &DbError| true,
        )
        .await;
        assert!(
            matches!(result, Err(DbError::PastDeadline { .. })),
            "{id}: {result:?}"
        );
        let rows = db
            .query_all_raw(Statement::from_string(
                db.get_database_backend(),
                format!("SELECT id FROM accounts WHERE id = {id}"),
            ))
            .await
            .expect("read");
        assert!(rows.is_empty(), "{id}: rolled back, never committed");
    }
    control(&holder, "ROLLBACK").await;
    for connection in [holder, db] {
        connection.close().await.expect("close");
    }
}

/// A cancel that finds its session idle does nothing: `PostgreSQL` discards it, and `KILL QUERY`
/// has no statement to end. The session's next statement runs.
async fn a_cancel_of_an_idle_session_changes_nothing(url: &str) {
    let idle = session(url).await;
    let other = session(url).await;
    let backend = idle.get_database_backend();
    let (id_sql, cancel) = match backend {
        DatabaseBackend::Postgres => ("SELECT pg_backend_pid()", "SELECT pg_cancel_backend"),
        _ => ("SELECT CONNECTION_ID()", "KILL QUERY"),
    };
    let row = idle
        .query_one_raw(Statement::from_string(backend, id_sql))
        .await
        .expect("id")
        .expect("a row");
    let id = match backend {
        DatabaseBackend::Postgres => i64::from(row.try_get_by_index::<i32>(0).expect("pid")),
        _ => i64::try_from(row.try_get_by_index::<u64>(0).expect("id")).expect("id"),
    };
    let sql = match backend {
        DatabaseBackend::Postgres => format!("{cancel}({id})"),
        _ => format!("{cancel} {id}"),
    };
    other
        .execute_unprepared_sql(&sql, None)
        .await
        .expect("the cancel");
    tokio::time::sleep(Duration::from_millis(100)).await;
    idle.execute_sql("SELECT 1")
        .await
        .expect("the idle session's next statement runs");
    for connection in [idle, other] {
        connection.close().await.expect("close");
    }
}

#[tokio::test]
async fn postgres_a_cut_transaction_frees_its_locks() {
    let container =
        PostgresTestContainer::start(&TestContainerSuite::new("asterforge-db-deadline")).await;
    let database = container.create_database("transaction_deadline").await;
    on_a_server(database.url()).await;
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_a_cut_transaction_frees_its_locks() {
    let container =
        MysqlTestContainer::start(&TestContainerSuite::new("asterforge-db-deadline")).await;
    let database = container
        .create_database(&format!("forge_deadline_{}", uuid::Uuid::new_v4().simple()))
        .await;
    on_a_server(database.url()).await;
    database.cleanup().await;
}

// `database-container-tests` brings the network drivers only: the SQLite case needs `sqlite`.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_a_cut_transaction_holds_nothing() {
    let database = aster_forge_test::temp::SqliteTestDatabase::new("transaction-deadline");
    let db = Database::connect(database.url()).await.expect("connect");
    tables(&db).await;
    let holder = session(database.url()).await;
    holder
        .execute_sql("BEGIN IMMEDIATE")
        .await
        .expect("hold the database");
    // Its BEGIN IMMEDIATE waits for the holder's write lock: dropped at the deadline.
    cut(
        &db,
        "UPDATE profiles SET id = id WHERE id = 1",
        Duration::from_millis(500),
    )
    .await;
    control(&holder, "ROLLBACK").await;
    let started = Instant::now();
    let writer = session(database.url()).await;
    writer
        .execute_sql("UPDATE accounts SET id = id WHERE id = 1")
        .await
        .expect("the next writer goes");
    assert!(started.elapsed() < Duration::from_secs(2));
    for connection in [writer, holder, db] {
        connection.close().await.expect("close");
    }
}

#[test]
fn a_cancelled_statement_is_query_cancelled_and_not_retried() {
    let error = DbError::PastDeadline {
        deadline: DEADLINE,
        cut: DeadlineCut::Statement,
    };
    assert!(!error.is_retryable());
    assert_eq!(error.kind(), aster_forge_db::DbErrorKind::RolledBack);
    assert_eq!(
        DbError::PastDeadline {
            deadline: DEADLINE,
            cut: DeadlineCut::Commit,
        }
        .kind(),
        aster_forge_db::DbErrorKind::OutcomeUnknown
    );
    assert!(!DatabaseErrorKind::QueryCancelled.is_transient_locking());
}
