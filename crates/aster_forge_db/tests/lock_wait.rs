//! The lock-wait probe (`aster_forge_db::lock_wait`, #270) against real servers: it sees a row
//! writer and a table-lock waiter blocked, including one whose wait starts late, never sees a
//! session that is not blocked, fails with the server's evidence when the contender finishes
//! first, and `short_lock_waits` makes a contender fail fast with a retryable lock timeout that
//! `assert_contends` accepts (and refuses a success). The `SQLite` side is in the module's unit
//! tests.

#![cfg(feature = "database-container-tests")]

use aster_forge_db::ExecuteSql as _;
use std::time::{Duration, Instant};

use aster_forge_db::DbError;
use aster_forge_db::lock_wait::{
    Session, assert_contends, is_waiting, short_lock_waits, wait_for_lock_waiter,
};
use aster_forge_db::transaction::{self, with_transaction};
use aster_forge_test::mysql::MysqlTestContainer;
use aster_forge_test::postgres::PostgresTestContainer;
use aster_forge_test::suite::TestContainerSuite;
use futures::FutureExt as _;
use sea_orm::{ConnectOptions, Database, DatabaseBackend, DatabaseConnection, DatabaseTransaction};

fn suite() -> TestContainerSuite {
    TestContainerSuite::new("asterforge-db-lock-wait")
}

/// One database: `observer` (a pool of several connections) reads the lock views, and every
/// holder and contender gets a pool of exactly one connection from [`Self::one`].
struct Fixture {
    observer: DatabaseConnection,
    url: String,
}

impl Fixture {
    async fn new(observer: DatabaseConnection, url: String) -> Self {
        for sql in [
            "CREATE TABLE probe_rows (id BIGINT PRIMARY KEY, value BIGINT NOT NULL)",
            "INSERT INTO probe_rows (id, value) VALUES (1, 0), (2, 0)",
        ] {
            observer.execute_sql(sql).await.expect("fixture");
        }
        Self { observer, url }
    }

    fn backend(&self) -> DatabaseBackend {
        self.observer.get_database_backend()
    }

    async fn one(&self) -> DatabaseConnection {
        let mut options = ConnectOptions::new(&self.url);
        options.max_connections(1).min_connections(1);
        Database::connect(options).await.expect("one connection")
    }

    /// A pool of one connection and its session.
    async fn session(&self) -> (DatabaseConnection, Session) {
        let db = self.one().await;
        let session = Session::of(&db)
            .await
            .expect("session")
            .expect("not SQLite");
        (db, session)
    }
}

/// A transaction on `holder` that holds row 1 (`FOR UPDATE`).
async fn hold_row(holder: &DatabaseConnection) -> DatabaseTransaction {
    let txn = transaction::begin(holder).await.expect("begin");
    txn.execute_sql("SELECT value FROM probe_rows WHERE id = 1 FOR UPDATE")
        .await
        .expect("lock row 1");
    txn
}

/// Locks the whole table on `holder`: `LOCK TABLE ... ACCESS EXCLUSIVE` in a transaction on
/// `PostgreSQL`; `LOCK TABLES ... WRITE` on the session on `MySQL`, a metadata lock that
/// `InnoDB`'s row-lock view never shows. Returns the transaction to end, if any.
async fn hold_table(holder: &DatabaseConnection) -> Option<DatabaseTransaction> {
    if holder.get_database_backend() == DatabaseBackend::MySql {
        holder
            // Outside the prepared-statement protocol.
            .execute_unprepared_sql("LOCK TABLES probe_rows WRITE", None)
            .await
            .expect("lock tables");
        return None;
    }
    let txn = transaction::begin(holder).await.expect("begin");
    txn.execute_sql("LOCK TABLE probe_rows IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("lock table");
    Some(txn)
}

async fn release_table(holder: &DatabaseConnection, txn: Option<DatabaseTransaction>) {
    match txn {
        Some(txn) => transaction::rollback(txn).await.expect("rollback"),
        None => {
            holder
                .execute_unprepared_sql("UNLOCK TABLES", None)
                .await
                .expect("unlock tables");
        }
    }
}

/// Spawns an update of row 1 on `contender`, after `delay`.
fn update_row(
    contender: DatabaseConnection,
    delay: Duration,
) -> tokio::task::JoinHandle<Result<(), DbError>> {
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        with_transaction(&contender, async |txn| {
            txn.execute_sql("UPDATE probe_rows SET value = value + 1 WHERE id = 1")
                .await
                .map_err(DbError::from)?;
            Ok::<_, DbError>(())
        })
        .await
    })
}

/// Case 1: A writer blocked on a row lock is seen, and finishes once the holder ends.
async fn a_blocked_row_writer_is_seen(fixture: &Fixture) {
    let holder = fixture.one().await;
    let held = hold_row(&holder).await;
    let (contender, session) = fixture.session().await;
    let mut writer = update_row(contender, Duration::ZERO);
    wait_for_lock_waiter(
        &fixture.observer,
        &[session],
        &mut writer,
        "a blocked row writer",
    )
    .await;
    assert!(!writer.is_finished());
    transaction::rollback(held).await.expect("rollback");
    writer.await.expect("task").expect("the writer updates");
}

/// Case 2: A writer whose wait starts 300 ms after polling began is still seen: the views are live,
/// not a snapshot of the first poll.
async fn a_late_waiter_is_seen(fixture: &Fixture) {
    let holder = fixture.one().await;
    let held = hold_row(&holder).await;
    let (contender, session) = fixture.session().await;
    let started = Instant::now();
    let mut writer = update_row(contender, Duration::from_millis(300));
    wait_for_lock_waiter(&fixture.observer, &[session], &mut writer, "a late writer").await;
    assert!(started.elapsed() >= Duration::from_millis(300));
    transaction::rollback(held).await.expect("rollback");
    writer.await.expect("task").expect("the writer updates");
}

/// Case 3: Neither an idle session nor the holder itself reads as waiting, for a whole second.
async fn a_session_that_is_not_blocked_never_waits(fixture: &Fixture) {
    let holder = fixture.one().await;
    let holder_session = Session::of(&holder)
        .await
        .expect("session")
        .expect("not SQLite");
    let held = hold_row(&holder).await;
    let (_idle, idle_session) = fixture.session().await;
    let until = Instant::now() + Duration::from_secs(1);
    while Instant::now() < until {
        for session in [idle_session, holder_session] {
            assert!(
                !is_waiting(&fixture.observer, session).await.expect("probe"),
                "{session} waits for nothing"
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    transaction::rollback(held).await.expect("rollback");
}

/// Case 4: A reader waiting for a table lock is seen (a metadata lock on `MySQL`).
async fn a_table_lock_waiter_is_seen(fixture: &Fixture) {
    let holder = fixture.one().await;
    let held = hold_table(&holder).await;
    let (contender, session) = fixture.session().await;
    let mut reader = tokio::spawn(async move {
        contender
            .execute_sql("SELECT COUNT(*) FROM probe_rows")
            .await
            .map(|_| ())
    });
    wait_for_lock_waiter(
        &fixture.observer,
        &[session],
        &mut reader,
        "a table-lock waiter",
    )
    .await;
    release_table(&holder, held).await;
    reader.await.expect("task").expect("the reader reads");
}

/// Case 5: A contender that finishes first fails the wait, with the server's evidence in the message.
async fn a_contender_that_finishes_first_fails_with_evidence(fixture: &Fixture) {
    let (contender, session) = fixture.session().await;
    let mut writer = update_row(contender, Duration::ZERO);
    let panic = std::panic::AssertUnwindSafe(wait_for_lock_waiter(
        &fixture.observer,
        &[session],
        &mut writer,
        "nothing holds the row",
    ))
    .catch_unwind()
    .await
    .expect_err("the writer finishes without waiting");
    let message = panic
        .downcast_ref::<String>()
        .expect("a formatted panic message");
    for expected in [
        "nothing holds the row: the contender finished first: Ok(Ok(()))",
        &format!("expected to wait: {session}"),
        "== at the failure ==",
        "-- SELECT",
    ] {
        assert!(message.contains(expected), "{expected:?} in:\n{message}");
    }
}

/// Case 6: A contender with short lock waits fails fast with a retryable lock timeout, on a row lock
/// and on a table lock (`LOCK TABLES` on `MySQL`, which only `lock_wait_timeout` ends).
async fn short_lock_waits_make_a_contender_fail_fast(fixture: &Fixture) {
    let holder = fixture.one().await;
    let contender = fixture.one().await;
    short_lock_waits(&contender).await.expect("short waits");

    let held = hold_row(&holder).await;
    let started = Instant::now();
    assert_contends(
        with_transaction(&contender, async |txn| {
            txn.execute_sql("SELECT value FROM probe_rows WHERE id = 1 FOR UPDATE")
                .await
                .map_err(DbError::from)
        }),
        |error| Some(error),
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(10), "row lock");
    transaction::rollback(held).await.expect("rollback");

    let held = hold_table(&holder).await;
    let started = Instant::now();
    assert_contends(
        async {
            contender
                .execute_sql("SELECT COUNT(*) FROM probe_rows")
                .await
                .map_err(DbError::from)
        },
        |error| Some(error),
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(10), "table lock");
    release_table(&holder, held).await;
}

/// Case 7: `assert_contends` refuses an attempt that succeeds: nothing holds the row.
async fn an_attempt_that_succeeds_does_not_contend(fixture: &Fixture) {
    let contender = fixture.one().await;
    short_lock_waits(&contender).await.expect("short waits");
    let panic = std::panic::AssertUnwindSafe(assert_contends(
        with_transaction(&contender, async |txn| {
            txn.execute_sql("SELECT value FROM probe_rows WHERE id = 1 FOR UPDATE")
                .await
                .map(|_| ())
                .map_err(DbError::from)
        }),
        |error| Some(error),
    ))
    .catch_unwind()
    .await
    .expect_err("the lock is free");
    let message = panic.downcast_ref::<String>().expect("a message");
    assert!(
        message.contains("succeeded instead of contending"),
        "{message}"
    );
}

/// Case 8: a session that never waits fails the wait at its 30-second deadline, even with a
/// contender that never finishes, with the evidence in the message.
async fn a_session_that_never_waits_times_out(fixture: &Fixture) {
    let (_idle, session) = fixture.session().await;
    let mut never = std::pin::pin!(std::future::pending::<()>());
    let started = Instant::now();
    let panic = std::panic::AssertUnwindSafe(wait_for_lock_waiter(
        &fixture.observer,
        &[session],
        &mut never,
        "an idle session",
    ))
    .catch_unwind()
    .await
    .expect_err("the session never waits");
    assert!(started.elapsed() < Duration::from_mins(1));
    let message = panic.downcast_ref::<String>().expect("a message");
    for expected in [
        "an idle session: not every session waited within 30s",
        "== while pending, 5s in ==\nexpected to wait:",
    ] {
        assert!(message.contains(expected), "{expected:?} in:\n{message}");
    }
}

/// A pool of several connections has no one session, and short waits would reach one of them.
async fn a_pool_of_several_connections_is_refused(fixture: &Fixture) {
    let error = Session::of(&fixture.observer)
        .await
        .expect_err("several connections");
    assert!(
        error.to_string().contains("exactly one connection"),
        "{error}"
    );
    short_lock_waits(&fixture.observer)
        .await
        .expect_err("several connections");
}

async fn probe(fixture: &Fixture) {
    a_pool_of_several_connections_is_refused(fixture).await;
    a_blocked_row_writer_is_seen(fixture).await;
    a_late_waiter_is_seen(fixture).await;
    a_session_that_is_not_blocked_never_waits(fixture).await;
    a_table_lock_waiter_is_seen(fixture).await;
    a_contender_that_finishes_first_fails_with_evidence(fixture).await;
    short_lock_waits_make_a_contender_fail_fast(fixture).await;
    an_attempt_that_succeeds_does_not_contend(fixture).await;
    a_session_that_never_waits_times_out(fixture).await;
    assert_ne!(fixture.backend(), DatabaseBackend::Sqlite);
}

#[tokio::test]
async fn postgres_lock_wait_probe() {
    let container = PostgresTestContainer::start(&suite()).await;
    let database = container.create_database("lock_wait").await;
    let fixture = Fixture::new(database.connect().await, database.url().to_owned()).await;
    probe(&fixture).await;
    fixture.observer.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_lock_wait_probe() {
    let container = MysqlTestContainer::start(&suite()).await;
    let name = format!("lock_wait_{}", uuid::Uuid::new_v4().simple());
    container.remember_resource(&name);
    let root = Database::connect(container.root_url())
        .await
        .expect("mysql root");
    root.execute_sql(&format!("CREATE DATABASE `{name}`"))
        .await
        .expect("database");
    let url = container.database_url(&name);
    let observer = Database::connect(&url).await.expect("mysql");
    let fixture = Fixture::new(observer, url).await;
    probe(&fixture).await;
    fixture.observer.close().await.expect("close");
    root.execute_sql(&format!("DROP DATABASE `{name}`"))
        .await
        .expect("drop");
    root.close().await.expect("close");
    container.forget_resource(&name);
}
