//! Lost connections against real servers (#288): a session the server ends, mid-transaction, is
//! [`DatabaseErrorKind::ConnectionLost`] on the next statement, and the commit after it reports
//! what is known about the outcome. Each `MySQL` error number `database_error_kind` maps to
//! `ConnectionLost` is triggered here for real.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]
#![cfg(feature = "database-container-tests")]

use aster_forge_db::ExecuteSql as _;
use std::time::{Duration, Instant};

use aster_forge_db::testing::lock_wait::Session;
use aster_forge_db::transaction::{self, begin_write};
use aster_forge_db::{DatabaseErrorKind, DbError, DbErrorKind};
use aster_forge_test::mysql::{MysqlTestContainer, MysqlTestDatabase};
use aster_forge_test::postgres::PostgresTestContainer;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm::{ConnectOptions, Database, DatabaseConnection, DbErr, RuntimeErr};

fn suite() -> TestContainerSuite {
    TestContainerSuite::new("asterforge-db-connection-lost")
}

/// A pool of exactly one connection, so the session the test ends is the one it uses.
async fn one_connection(url: &str) -> DatabaseConnection {
    let mut options = ConnectOptions::new(url);
    options.max_connections(1).min_connections(1);
    Database::connect(options).await.expect("connect")
}

/// The `MySQL` error number in a driver error, if the server sent one.
fn mysql_number(error: &DbErr) -> Option<u16> {
    let (DbErr::Exec(RuntimeErr::SqlxError(error)) | DbErr::Query(RuntimeErr::SqlxError(error))) =
        error
    else {
        return None;
    };
    error
        .as_database_error()?
        .try_downcast_ref::<sea_orm::sqlx::mysql::MySqlDatabaseError>()
        .map(sea_orm::sqlx::mysql::MySqlDatabaseError::number)
}

/// The `PostgreSQL` SQLSTATE in a driver error, if the server sent one.
fn postgres_code(error: &DbErr) -> Option<String> {
    let (DbErr::Exec(RuntimeErr::SqlxError(error)) | DbErr::Query(RuntimeErr::SqlxError(error))) =
        error
    else {
        return None;
    };
    error
        .as_database_error()?
        .code()
        .map(std::borrow::Cow::into_owned)
}

/// The I/O error kind in a driver error, if the socket failed.
fn io_kind(error: &DbErr) -> Option<std::io::ErrorKind> {
    let (DbErr::Exec(RuntimeErr::SqlxError(error)) | DbErr::Query(RuntimeErr::SqlxError(error))) =
        error
    else {
        return None;
    };
    match error.as_ref() {
        sea_orm::sqlx::Error::Io(io) => Some(io.kind()),
        _ => None,
    }
}

async fn scalar(db: &impl sea_orm::ConnectionTrait, sql: &str) -> Result<i64, DbErr> {
    db.query_one_raw(sea_orm::Statement::from_string(
        db.get_database_backend(),
        sql,
    ))
    .await?
    .ok_or_else(|| DbErr::Custom("no row".to_owned()))?
    .try_get_by_index::<i64>(0)
}

/// The next statement's error is a lost connection, and not one `DbError` retries. Its
/// [`DbErrorKind`](aster_forge_db::DbErrorKind) is `OutcomeUnknown`: the statement was sent on a
/// connection that broke, and the driver cannot tell whether the server applied it (#611).
fn assert_lost(error: DbErr) {
    let error = DbError::from(error);
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::ConnectionLost),
        "{error:?}"
    );
    assert_eq!(error.kind(), DbErrorKind::OutcomeUnknown, "{error:?}");
    assert!(!error.is_retryable(), "{error:?}");
}

/// `COMMIT` on the lost connection is sent and its answer lost: the outcome is unknown, classified
/// as a lost connection.
async fn assert_commit_outcome_unknown(txn: sea_orm::DatabaseTransaction) {
    let error = transaction::commit(txn)
        .await
        .expect_err("the session is gone");
    assert!(
        matches!(
            error,
            DbError::CommitOutcomeUnknown(ref driver)
                if driver.kind() == Some(DatabaseErrorKind::ConnectionLost)
        ),
        "{error:?}"
    );
    assert!(!error.is_retryable());
}

/// Waits until `observer` no longer sees `session`: the server has closed it.
async fn wait_until_gone(observer: &DatabaseConnection, sql: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while scalar(observer, sql).await.expect("session count") > 0 {
        assert!(Instant::now() < deadline, "the session never ended: {sql}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `pg_terminate_backend` ends the session in its transaction. The next statement fails with
/// SQLSTATE `57P01` (`admin_shutdown`), a lost connection that is not retryable. The commit then
/// never sends `COMMIT`: `transaction::commit` first checks that the transaction is not aborted,
/// that check fails on the dead connection, and the commit is a known failure (the server rolled
/// the transaction back when it ended the session), not an unknown outcome.
#[tokio::test]
async fn postgres_a_terminated_session_is_a_lost_connection() {
    let container = PostgresTestContainer::start(&suite()).await;
    let database = container.create_database("connection_lost").await;
    let observer = database.connect().await;
    let victim = one_connection(database.url()).await;
    let session = Session::of(&victim).await.expect("session").expect("pg");
    let txn = begin_write(&victim).await.expect("begin");
    txn.execute_sql("SELECT 1").await.expect("alive");

    let terminated = scalar(
        &observer,
        &format!(
            "SELECT CAST(pg_terminate_backend({}) AS INTEGER)::bigint",
            session.id()
        ),
    )
    .await
    .expect("terminate");
    assert_eq!(terminated, 1);
    wait_until_gone(
        &observer,
        &format!(
            "SELECT COUNT(*)::bigint FROM pg_stat_activity WHERE pid = {}",
            session.id()
        ),
    )
    .await;

    let lost = txn
        .execute_sql("SELECT 1")
        .await
        .expect_err("the session is gone");
    assert_eq!(postgres_code(&lost).as_deref(), Some("57P01"), "{lost:?}");
    assert_lost(lost);

    let commit = transaction::commit(txn)
        .await
        .expect_err("nothing to commit");
    assert_eq!(
        commit.kind(),
        aster_forge_db::DbErrorKind::RolledBack,
        "{commit:?}"
    );
    assert_eq!(
        commit.database_error_kind(),
        Some(DatabaseErrorKind::ConnectionLost),
        "{commit:?}"
    );
    assert!(!commit.is_retryable(), "{commit:?}");

    victim.close().await.expect("close");
    observer.close().await.expect("close");
    database.cleanup().await;
}

/// Waits until `observer` sees `sql`'s count above zero: the victim's statement is running.
async fn wait_until_running(observer: &DatabaseConnection, sql: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while scalar(observer, sql).await.expect("running count") == 0 {
        assert!(
            Instant::now() < deadline,
            "the statement never started: {sql}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `PostgreSQL` refusing a statement on its own (`statement_timeout`, SQLSTATE `57014`) applied
/// nothing: `RolledBack`. An autocommit statement whose session is terminated while it runs may
/// or may not have applied: `OutcomeUnknown` (#611).
#[tokio::test]
async fn postgres_a_timeout_is_rolled_back_and_an_autocommit_disconnect_unknown() {
    let container = PostgresTestContainer::start(&suite()).await;
    let database = container.create_database("statement_outcomes").await;
    let observer = database.connect().await;
    observer
        .execute_sql("CREATE TABLE outcomes (id BIGINT PRIMARY KEY)")
        .await
        .expect("table");
    let victim = one_connection(database.url()).await;
    let session = Session::of(&victim).await.expect("session").expect("pg");

    victim
        .execute_sql("SET statement_timeout = 100")
        .await
        .expect("timeout");
    let timeout = DbError::from(
        victim
            .execute_sql("INSERT INTO outcomes SELECT 1 FROM pg_sleep(2)")
            .await
            .expect_err("the statement times out"),
    );
    assert_eq!(
        timeout.database_error_kind(),
        Some(DatabaseErrorKind::QueryCancelled),
        "{timeout:?}"
    );
    assert_eq!(timeout.kind(), DbErrorKind::RolledBack, "{timeout:?}");
    assert_eq!(
        scalar(&observer, "SELECT COUNT(*)::bigint FROM outcomes")
            .await
            .expect("count"),
        0,
        "the refused statement applied nothing"
    );
    victim
        .execute_sql("SET statement_timeout = 0")
        .await
        .expect("no timeout");

    let running = tokio::spawn(async move {
        let error = victim
            .execute_sql("INSERT INTO outcomes SELECT 2 FROM pg_sleep(10)")
            .await
            .expect_err("the session is terminated");
        victim.close().await.expect("close");
        error
    });
    wait_until_running(
        &observer,
        &format!(
            "SELECT COUNT(*)::bigint FROM pg_stat_activity WHERE pid = {} AND state = 'active'",
            session.id()
        ),
    )
    .await;
    scalar(
        &observer,
        &format!(
            "SELECT CAST(pg_terminate_backend({}) AS INTEGER)::bigint",
            session.id()
        ),
    )
    .await
    .expect("terminate");
    let lost = DbError::from(running.await.expect("task"));
    assert_eq!(lost.kind(), DbErrorKind::OutcomeUnknown, "{lost:?}");

    observer.close().await.expect("close");
    database.cleanup().await;
}

/// The `MySQL` database for one test (the container's registered lifecycle) and the root
/// connection the test sends `KILL CONNECTION` on.
struct MysqlDatabase {
    _container: MysqlTestContainer,
    database: MysqlTestDatabase,
    root: DatabaseConnection,
}

impl MysqlDatabase {
    async fn new() -> Self {
        let container = MysqlTestContainer::start(&suite()).await;
        let database = container
            .create_database(&format!(
                "connection_lost_{}",
                uuid::Uuid::new_v4().simple()
            ))
            .await;
        let root = Database::connect(container.root_url())
            .await
            .expect("mysql root");
        Self {
            _container: container,
            database,
            root,
        }
    }

    fn url(&self) -> &str {
        self.database.url()
    }

    async fn cleanup(self) {
        self.root.close().await.expect("close");
        self.database.cleanup().await;
    }
}

/// `KILL CONNECTION` ends the session in its transaction. `MySQL` sends nothing: the next
/// statement reads end of file on the socket (`UnexpectedEof`), a lost connection that is not
/// retryable, and the `COMMIT` after it has an unknown outcome, classified as a lost connection.
#[tokio::test]
async fn mysql_an_autocommit_statement_killed_while_it_runs_is_unknown() {
    let database = MysqlDatabase::new().await;
    let victim = one_connection(database.url()).await;
    let running = tokio::spawn(async move {
        let error = victim
            .execute_sql("DO SLEEP(10)")
            .await
            .expect_err("the session is killed");
        victim.close().await.expect("close");
        error
    });
    // The session running the statement, found by its text.
    let running_session = "SELECT CAST(COALESCE(MAX(id), 0) AS SIGNED) FROM \
                           information_schema.processlist WHERE info = 'DO SLEEP(10)'";
    wait_until_running(&database.root, running_session).await;
    let id = scalar(&database.root, running_session)
        .await
        .expect("session id");
    database
        .root
        .execute_sql(&format!("KILL CONNECTION {id}"))
        .await
        .expect("kill");
    let lost = DbError::from(running.await.expect("task"));
    assert_eq!(lost.kind(), DbErrorKind::OutcomeUnknown, "{lost:?}");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_a_killed_session_is_a_lost_connection() {
    let database = MysqlDatabase::new().await;
    let victim = one_connection(database.url()).await;
    let session = Session::of(&victim).await.expect("session").expect("mysql");
    let txn = begin_write(&victim).await.expect("begin");
    txn.execute_sql("SELECT 1").await.expect("alive");

    database
        .root
        .execute_sql(&format!("KILL CONNECTION {}", session.id()))
        .await
        .expect("kill");
    wait_until_gone(
        &database.root,
        &format!(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.processlist WHERE id = {}",
            session.id()
        ),
    )
    .await;

    let lost = txn
        .execute_sql("SELECT 1")
        .await
        .expect_err("the session is gone");
    assert_eq!(mysql_number(&lost), None, "{lost:?}");
    assert_eq!(
        io_kind(&lost),
        Some(std::io::ErrorKind::UnexpectedEof),
        "{lost:?}"
    );
    assert_lost(lost);
    assert_commit_outcome_unknown(txn).await;

    victim.close().await.expect("close");
    database.cleanup().await;
}

/// A session idle past its `wait_timeout` is closed by the server, which first sends error
/// `4031` (`ER_CLIENT_INTERACTION_TIMEOUT`): the next statement reads it.
#[tokio::test]
async fn mysql_an_idle_timeout_is_a_lost_connection() {
    let database = MysqlDatabase::new().await;
    let victim = one_connection(database.url()).await;
    let session = Session::of(&victim).await.expect("session").expect("mysql");
    let txn = begin_write(&victim).await.expect("begin");
    txn.execute_sql("SET SESSION wait_timeout = 1")
        .await
        .expect("short wait timeout");
    wait_until_gone(
        &database.root,
        &format!(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.processlist WHERE id = {}",
            session.id()
        ),
    )
    .await;

    let lost = txn
        .execute_sql("SELECT 1")
        .await
        .expect_err("the server closed the session");
    assert_eq!(mysql_number(&lost), Some(4031), "{lost:?}");
    assert_lost(lost);
    assert_commit_outcome_unknown(txn).await;

    victim.close().await.expect("close");
    database.cleanup().await;
}

/// `SHUTDOWN` on a throwaway server (never the suite's shared one, which other tests use): the
/// server sends `1053` (`ER_SERVER_SHUTDOWN`) to a session idle in its transaction, which the
/// next statement reads.
#[tokio::test]
async fn mysql_a_server_shutdown_is_a_lost_connection() {
    use testcontainers::core::{IntoContainerPort, WaitFor};
    use testcontainers::runners::AsyncRunner;
    use testcontainers::{GenericImage, ImageExt};

    let container = GenericImage::new("mysql", "8.4")
        .with_exposed_port(3306.tcp())
        .with_wait_for(WaitFor::message_on_stderr(
            "port: 3306  MySQL Community Server",
        ))
        .with_env_var("MYSQL_ROOT_PASSWORD", "rootpass")
        .start()
        .await
        .expect("a throwaway MySQL server");
    let port = container
        .get_host_port_ipv4(3306.tcp())
        .await
        .expect("port");
    let url = format!("mysql://root:rootpass@127.0.0.1:{port}/mysql");
    let root = one_connection(&url).await;
    let victim = one_connection(&url).await;
    let sentinel = one_connection(&url).await;
    let txn = begin_write(&victim).await.expect("begin");
    txn.execute_sql("SELECT 1").await.expect("alive");
    let watch = begin_write(&sentinel).await.expect("begin");

    // `SHUTDOWN` is outside the prepared-statement protocol (error 1295).
    root.execute_unprepared_sql("SHUTDOWN", None)
        .await
        .expect("shutdown");
    // `SHUTDOWN` answers before the server closes its sessions, and once the server has exited the
    // port proxy resets the socket, discarding the error the server sent. So the victim reads
    // right after another session idle in a transaction, the sentinel, has been closed: the server
    // closes all its sessions in one pass.
    let deadline = Instant::now() + Duration::from_secs(30);
    while watch.execute_sql("SELECT 1").await.is_ok() {
        assert!(
            Instant::now() < deadline,
            "the server never closed its sessions"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let lost = txn
        .execute_sql("SELECT 1")
        .await
        .expect_err("the server shut down");
    assert_eq!(mysql_number(&lost), Some(1053), "{lost:?}");
    assert_lost(lost);
    assert_commit_outcome_unknown(txn).await;
    drop(container);
}
