//! A transaction past its deadline (`RetryConfig::within`) lets its locks go at the deadline, not
//! when the lock it waits for is released: on `PostgreSQL` and `MySQL` the runner cancels the
//! statement in flight on the server, so while the other holder still holds its row, the
//! transaction's own row can be locked at once. `SQLite` has no cancel: the transaction is dropped
//! at the deadline, waiting holds no lock, and the next writer goes as soon as the holder ends.

use std::time::{Duration, Instant};

use aster_forge_db::retry::RetryConfig;
use aster_forge_db::transaction::{Attempt, with_transaction_retry};
use aster_forge_db::{DatabaseErrorKind, DbError, ExecuteSql as _};
use aster_forge_test::mysql::MysqlTestContainer;
use aster_forge_test::postgres::PostgresTestContainer;
use aster_forge_test::suite::TestContainerSuite;
use aster_forge_test::temp::SqliteTestDatabase;
use sea_orm::{ConnectOptions, Database, DatabaseConnection};

const DEADLINE: Duration = Duration::from_millis(500);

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
        "INSERT INTO accounts (id) VALUES (1)",
        "INSERT INTO profiles (id) VALUES (1)",
    ] {
        db.execute_sql(sql).await.expect(sql);
    }
}

/// A transaction within [`DEADLINE`] that locks the account, then waits for `wait` (a statement
/// another session blocks). It ends past its deadline, never retried, and it took less than the
/// deadline plus `slack`.
async fn cut(db: &DatabaseConnection, wait: &'static str, slack: Duration) {
    let started = Instant::now();
    let result = with_transaction_retry(
        db,
        &RetryConfig::deadlock().within(DEADLINE),
        |Attempt { txn, .. }| {
            Box::pin(async move {
                txn.execute_sql("UPDATE accounts SET id = id WHERE id = 1")
                    .await?;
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
                commit_in_flight: false,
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
    holder.execute_sql("BEGIN").await.expect("begin");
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
    probe.execute_sql("BEGIN").await.expect("begin");
    probe
        .execute_sql("SELECT id FROM accounts WHERE id = 1 FOR UPDATE NOWAIT")
        .await
        .expect("the account row is free while the holder still holds the profile");
    probe.execute_sql("ROLLBACK").await.expect("rollback");
    holder.execute_sql("ROLLBACK").await.expect("rollback");
    for connection in [probe, holder, db] {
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

#[tokio::test]
async fn sqlite_a_cut_transaction_holds_nothing() {
    let database = SqliteTestDatabase::new("transaction-deadline");
    let db = Database::connect(database.url()).await.expect("connect");
    tables(&db).await;
    let holder = session(database.url()).await;
    holder
        .execute_sql("BEGIN IMMEDIATE")
        .await
        .expect("hold the database");
    // Its first write waits for the holder's write lock: dropped at the deadline.
    cut(
        &db,
        "UPDATE profiles SET id = id WHERE id = 1",
        Duration::from_millis(500),
    )
    .await;
    holder.execute_sql("ROLLBACK").await.expect("rollback");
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
        commit_in_flight: false,
    };
    assert!(!error.is_retryable());
    assert!(!error.commit_outcome_is_unknown());
    assert!(
        DbError::PastDeadline {
            deadline: DEADLINE,
            commit_in_flight: true,
        }
        .commit_outcome_is_unknown()
    );
    assert!(!DatabaseErrorKind::QueryCancelled.is_transient_locking());
}
