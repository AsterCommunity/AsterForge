//! The one lock-wait probe for tests (feature `test-support`, #270): whether a session waits for a
//! lock right now, waiting for that, the server's lock evidence when it never comes, short lock
//! waits for a contender, and the assertion that an attempt contends.
//!
//! A test that needs a contender to be blocked before it releases the holder keys the probe by the
//! contender's own session: open the contender on a pool of exactly one connection (session state
//! then applies to every later statement on it), take its [`Session`], start the contended work,
//! and [`wait_for_lock_waiter`] until the server shows it waiting.
//!
//! ```ignore
//! let contender_db = one_connection_pool().await;
//! let session = Session::of(&contender_db).await?.expect("not SQLite");
//! let mut contender = tokio::spawn(async move { store_on(&contender_db).lock(key).await });
//! wait_for_lock_waiter(&observer, &[session], &mut contender, "the contender waits").await;
//! release_holder();
//! contender.await?;
//! ```
//!
//! What the probe reads, and why:
//!
//! - `PostgreSQL`: `pg_stat_activity` by `pid`, `wait_event_type = 'Lock'` (row, table and
//!   advisory waits alike).
//! - `MySQL`: `performance_schema.data_lock_waits` by requesting thread (`InnoDB` row and gap
//!   locks), or `performance_schema.metadata_locks` with `LOCK_STATUS = 'PENDING'` by owner
//!   thread (`LOCK TABLES`, DDL), both through `performance_schema.threads.PROCESSLIST_ID`. Both
//!   are filled live by the lock systems. Never `information_schema.innodb_trx`, nor
//!   `sys.innodb_lock_waits`, which joins it: `InnoDB` serves that table from a cache refreshed
//!   only when its last read is more than 100 ms old, so polls 20 ms apart keep serving the first
//!   poll's snapshot and miss a wait that starts after it (measured in #270; CI once saw the cache
//!   show the previous interleaving 30 s later). `scripts/ci/check-lock-wait-views.py` refuses
//!   those views outside this module.
//! - `SQLite` has no sessions to observe: a writer waits in its busy handler, at
//!   `BEGIN IMMEDIATE`. [`Session::of`] returns `None` there, and a test asserts where `SQLite`
//!   contends with [`short_lock_waits`] and [`assert_contends`] instead.

#![expect(
    clippy::let_underscore_must_use,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use crate::ExecuteSql as _;
use std::fmt::{self, Write as _};
use std::future::Future;
use std::time::{Duration, Instant};

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement};

use crate::{DatabaseErrorKind, DbError};

/// How often [`wait_for_lock_waiter`] asks the server.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// How long a contender may stay invisible before [`wait_for_lock_waiter`] records the server's
/// lock evidence while it is still pending.
const SNAPSHOT_AFTER: Duration = Duration::from_secs(5);

/// How long [`wait_for_lock_waiter`] waits to see every session wait: shorter than `MySQL`'s
/// default 50-second `innodb_lock_wait_timeout`, so the evidence is taken while a contender
/// without [`short_lock_waits`] still waits.
const VISIBLE_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long one [`LockEvidence`] query may take before it is recorded as timed out, so a stuck
/// observer cannot hold a failing test past its bounds.
const EVIDENCE_QUERY_TIMEOUT: Duration = Duration::from_secs(5);

/// The server session of a pool of exactly one connection: `pg_backend_pid()` on `PostgreSQL`,
/// `CONNECTION_ID()` on `MySQL`.
///
/// A pool of more connections has no one session (each statement may run on another), so
/// [`Self::of`] refuses it. The pool keeps the session only while its connection lives; tests
/// take the session after opening the pool and before the contended work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Session {
    backend: DatabaseBackend,
    id: i64,
}

impl Session {
    /// The session of `connection`, a pool of exactly one connection; `None` on `SQLite`, which
    /// has no session to observe.
    ///
    /// # Errors
    ///
    /// Returns an error when `connection` is not a native pool of exactly one connection, or the
    /// session query fails.
    pub async fn of(connection: &DatabaseConnection) -> Result<Option<Self>, DbErr> {
        let backend = connection.get_database_backend();
        let sql = match backend {
            DatabaseBackend::Postgres => "SELECT CAST(pg_backend_pid() AS BIGINT)",
            DatabaseBackend::MySql => "SELECT CAST(CONNECTION_ID() AS SIGNED)",
            _ => return Ok(None),
        };
        one_connection(connection)?;
        let id = connection
            .query_one_raw(Statement::from_string(backend, sql))
            .await?
            .ok_or_else(|| DbErr::Custom("the session query returned no row".to_owned()))?
            .try_get_by_index::<i64>(0)?;
        Ok(Some(Self { backend, id }))
    }

    /// The server's id for this session.
    #[must_use]
    pub const fn id(self) -> i64 {
        self.id
    }
}

impl fmt::Display for Session {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:?} session {}", self.backend, self.id)
    }
}

/// Whether `session` waits for a lock right now, as `observer` (another connection to the same
/// server) sees it live; see the module docs for what each backend reads.
///
/// # Errors
///
/// Returns an error when the query fails, or `observer` is on another backend than `session`.
pub async fn is_waiting(observer: &impl ConnectionTrait, session: Session) -> Result<bool, DbErr> {
    let backend = observer.get_database_backend();
    if backend != session.backend {
        return Err(DbErr::Custom(format!(
            "a {backend:?} observer cannot see the {session}"
        )));
    }
    let (sql, binds) = match backend {
        DatabaseBackend::Postgres => (
            "SELECT COUNT(*)::bigint FROM pg_stat_activity \
             WHERE pid = $1 AND wait_event_type = 'Lock'",
            1,
        ),
        DatabaseBackend::MySql => (
            "SELECT CAST(\
             (SELECT COUNT(*) FROM performance_schema.data_lock_waits w \
              JOIN performance_schema.threads t ON t.THREAD_ID = w.REQUESTING_THREAD_ID \
              WHERE t.PROCESSLIST_ID = ?) + \
             (SELECT COUNT(*) FROM performance_schema.metadata_locks m \
              JOIN performance_schema.threads t ON t.THREAD_ID = m.OWNER_THREAD_ID \
              WHERE t.PROCESSLIST_ID = ? AND m.LOCK_STATUS = 'PENDING') AS SIGNED)",
            2,
        ),
        _ => return Ok(false),
    };
    let waits = observer
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            sql,
            std::iter::repeat_n(session.id.into(), binds),
        ))
        .await?
        .ok_or_else(|| DbErr::Custom("the lock-wait query returned no row".to_owned()))?
        .try_get_by_index::<i64>(0)?;
    Ok(waits > 0)
}

/// How [`wait_for_lock_waiter`] ended without seeing every session wait.
enum Missed {
    /// The contender finished first: it needed no lock the holder held.
    Finished(String),
    /// Not every session waited within [`VISIBLE_WAIT_TIMEOUT`].
    TimedOut,
    /// The probe's own query failed.
    ProbeFailed(DbErr),
}

impl fmt::Display for Missed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Finished(output) => write!(formatter, "the contender finished first: {output}"),
            Self::TimedOut => write!(
                formatter,
                "not every session waited within {VISIBLE_WAIT_TIMEOUT:?}"
            ),
            Self::ProbeFailed(error) => write!(formatter, "the lock-wait query failed: {error}"),
        }
    }
}

/// Polls `contender` until every session in `sessions` waits for a lock, every 20 ms for at most
/// 30 s, as `observer` sees it ([`is_waiting`]).
///
/// `contender` is the contended work itself (its future, or the `JoinHandle` of a task running
/// it); it is polled here, so an unspawned future makes progress, and stays unfinished for the
/// caller to await after releasing the holder. Several sessions are for several contenders, each
/// on a pool of its own. `what` names the expectation in the failure message.
///
/// # Panics
///
/// Panics, with the server's [`LockEvidence`] taken 5 s into a still-invisible wait and at the
/// failure, when the contender finishes first, when not every session waits in time, or when the
/// probe's query fails; and when `sessions` is empty (`SQLite` has none to observe).
#[cfg_attr(
    not(test),
    expect(clippy::panic, reason = "a failed expectation fails the calling test")
)]
pub async fn wait_for_lock_waiter<F>(
    observer: &DatabaseConnection,
    sessions: &[Session],
    contender: &mut F,
    what: &str,
) where
    F: Future + Unpin,
    F::Output: fmt::Debug,
{
    assert!(
        !sessions.is_empty(),
        "{what}: no session to observe (SQLite has none; skip the probe there)"
    );
    let started = Instant::now();
    // A deadline of its own, so a probe query that never returns cannot hold the wait open.
    let deadline = tokio::time::sleep(VISIBLE_WAIT_TIMEOUT);
    tokio::pin!(deadline);
    let mut pending: Option<LockEvidence> = None;
    let missed = loop {
        let waiting = async {
            tokio::time::sleep(POLL_INTERVAL).await;
            all_waiting(observer, sessions).await
        };
        tokio::select! {
            output = &mut *contender => break Missed::Finished(format!("{output:?}")),
            () = &mut deadline => break Missed::TimedOut,
            waiting = waiting => match waiting {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => break Missed::ProbeFailed(error),
            },
        }
        if pending.is_none() && started.elapsed() >= SNAPSHOT_AFTER {
            pending = Some(LockEvidence::capture(observer, sessions).await);
        }
    };
    let at_failure = LockEvidence::capture(observer, sessions).await;
    let pending = pending.map_or_else(|| "<none>".to_owned(), |evidence| evidence.to_string());
    panic!(
        "{what}: {missed}\n== while pending, {SNAPSHOT_AFTER:?} in ==\n{pending}\n== at the failure ==\n{at_failure}"
    );
}

async fn all_waiting(observer: &DatabaseConnection, sessions: &[Session]) -> Result<bool, DbErr> {
    for session in sessions {
        if !is_waiting(observer, *session).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// What the server shows about locks and sessions right now, for a failure message. Every column
/// is read as text, and a query that fails, or takes more than 5 s, is recorded instead of
/// failing the capture.
///
/// - `PostgreSQL`: the observer's database and session, and every session of the database with
///   its state, wait event, blocking sessions (`pg_blocking_pids`) and query.
/// - `MySQL`: the observer's database and session, every row-lock wait (waiter, holder and the
///   lock), the metadata locks on the observer's database (granted and pending, with their
///   owners), the processlist, and the transactions section of `SHOW ENGINE INNODB STATUS`.
#[derive(Clone, Debug)]
pub struct LockEvidence(String);

impl LockEvidence {
    /// Reads the evidence through `observer`; `sessions` are the ones a test expected to wait.
    pub async fn capture(observer: &DatabaseConnection, sessions: &[Session]) -> Self {
        let backend = observer.get_database_backend();
        let queries: &[&str] = match backend {
            DatabaseBackend::Postgres => &[
                "SELECT concat_ws(' | ', current_database(), pg_backend_pid())",
                "SELECT concat_ws(' | ', pid, state, wait_event_type, wait_event, \
                 pg_blocking_pids(pid)::text, left(query, 200)) \
                 FROM pg_stat_activity WHERE datname = current_database()",
            ],
            DatabaseBackend::MySql => &[
                "SELECT CONCAT_WS(' | ', DATABASE(), CONNECTION_ID())",
                "SELECT CONCAT_WS(' | ', waiter.PROCESSLIST_ID, 'waits for', \
                 holder.PROCESSLIST_ID, l.OBJECT_SCHEMA, l.OBJECT_NAME, \
                 IFNULL(l.INDEX_NAME, '-'), l.LOCK_MODE, IFNULL(l.LOCK_DATA, '-')) \
                 FROM performance_schema.data_lock_waits w \
                 JOIN performance_schema.threads waiter \
                 ON waiter.THREAD_ID = w.REQUESTING_THREAD_ID \
                 JOIN performance_schema.threads holder \
                 ON holder.THREAD_ID = w.BLOCKING_THREAD_ID \
                 JOIN performance_schema.data_locks l \
                 ON l.ENGINE_LOCK_ID = w.REQUESTING_ENGINE_LOCK_ID",
                "SELECT CONCAT_WS(' | ', t.PROCESSLIST_ID, m.LOCK_STATUS, m.LOCK_TYPE, \
                 m.LOCK_DURATION, m.OBJECT_TYPE, IFNULL(m.OBJECT_NAME, '-')) \
                 FROM performance_schema.metadata_locks m \
                 JOIN performance_schema.threads t ON t.THREAD_ID = m.OWNER_THREAD_ID \
                 WHERE m.OBJECT_SCHEMA = DATABASE()",
                "SELECT CONCAT_WS(' | ', id, user, IFNULL(db, '-'), command, time, \
                 IFNULL(state, '-'), IFNULL(LEFT(info, 200), '-')) \
                 FROM information_schema.processlist",
            ],
            _ => &[],
        };
        let mut evidence = String::from("expected to wait:");
        for session in sessions {
            let _ = write!(evidence, " {session}");
        }
        for sql in queries {
            let _ = write!(evidence, "\n-- {sql}");
            match tokio::time::timeout(
                EVIDENCE_QUERY_TIMEOUT,
                observer.query_all_raw(Statement::from_string(backend, *sql)),
            )
            .await
            {
                Err(_) => {
                    let _ = write!(evidence, "\n  timed out after {EVIDENCE_QUERY_TIMEOUT:?}");
                }
                Ok(Ok(rows)) => {
                    for row in rows {
                        let text = row
                            .try_get_by_index::<Option<String>>(0)
                            .map_or_else(|error| format!("<{error}>"), Option::unwrap_or_default);
                        let _ = write!(evidence, "\n  {text}");
                    }
                }
                Ok(Err(error)) => {
                    let _ = write!(evidence, "\n  error: {error}");
                }
            }
        }
        if backend == DatabaseBackend::MySql {
            let _ = write!(
                evidence,
                "\n-- SHOW ENGINE INNODB STATUS (TRANSACTIONS){}",
                innodb_transactions(observer).await
            );
        }
        Self(evidence)
    }
}

impl fmt::Display for LockEvidence {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The transactions section of `SHOW ENGINE INNODB STATUS`, or what went wrong reading it.
async fn innodb_transactions(observer: &DatabaseConnection) -> String {
    let query = observer.query_one_raw(Statement::from_string(
        DatabaseBackend::MySql,
        "SHOW ENGINE INNODB STATUS",
    ));
    let Ok(status) = tokio::time::timeout(EVIDENCE_QUERY_TIMEOUT, query).await else {
        return format!("timed out after {EVIDENCE_QUERY_TIMEOUT:?}");
    };
    match status.map(|row| row.and_then(|row| row.try_get::<String>("", "Status").ok())) {
        Ok(Some(status)) => {
            status
                .split_once("TRANSACTIONS\n------------")
                .map_or(status.clone(), |(_, rest)| {
                    rest.split_once("--------\nFILE I/O")
                        .map_or(rest, |(section, _)| section)
                        .to_owned()
                })
        }
        Ok(None) => "<no status>".to_owned(),
        Err(error) => format!("error: {error}"),
    }
}

/// Ends lock waits on `connection`, a pool of exactly one connection, quickly: `SQLite`
/// `busy_timeout` 50 ms; `PostgreSQL` `lock_timeout` 50 ms; `MySQL` both
/// `innodb_lock_wait_timeout` (row locks) and `lock_wait_timeout` (metadata locks, such as
/// `LOCK TABLES`) 1 s, the least each accepts. A wait that ends this way fails with a retryable
/// [`DatabaseErrorKind::LockTimeout`] ([`assert_contends`]).
///
/// # Errors
///
/// Returns an error when `connection` is not a native pool of exactly one connection (the setting
/// would reach only one of its connections), or a statement fails.
pub async fn short_lock_waits(connection: &DatabaseConnection) -> Result<(), DbErr> {
    one_connection(connection)?;
    let statements: &[&str] = match connection.get_database_backend() {
        DatabaseBackend::Sqlite => &["PRAGMA busy_timeout = 50"],
        DatabaseBackend::Postgres => &["SET lock_timeout = '50ms'"],
        DatabaseBackend::MySql => &[
            "SET SESSION innodb_lock_wait_timeout = 1",
            "SET SESSION lock_wait_timeout = 1",
        ],
        other => {
            return Err(DbErr::Custom(format!("no lock-wait setting for {other:?}")));
        }
    };
    for statement in statements {
        connection.execute_sql(statement).await?;
    }
    Ok(())
}

/// Asserts that `attempt`, run on a connection with [`short_lock_waits`] while another
/// transaction holds what it needs, contends: it fails, `database_error` finds a [`DbError`] in
/// the failure, and that error is a retryable [`DatabaseErrorKind::LockTimeout`].
///
/// # Panics
///
/// Panics when the attempt succeeds, when its error holds no [`DbError`], or when that error is
/// another one.
#[cfg_attr(
    not(test),
    expect(clippy::panic, reason = "a failed expectation fails the calling test")
)]
pub async fn assert_contends<T, E>(
    attempt: impl Future<Output = Result<T, E>>,
    database_error: fn(&E) -> Option<&DbError>,
) where
    T: fmt::Debug,
    E: fmt::Debug,
{
    let error = match attempt.await {
        Ok(value) => panic!("the attempt succeeded instead of contending: {value:?}"),
        Err(error) => error,
    };
    let Some(database) = database_error(&error) else {
        panic!("the attempt failed without a database error: {error:?}");
    };
    if database.database_error_kind() != Some(DatabaseErrorKind::LockTimeout)
        || !database.is_retryable()
    {
        panic!("the attempt failed, but not with a retryable lock timeout: {error:?}");
    }
}

/// Refuses a connection that is not a native pool of exactly one connection: session state (a
/// `SET`, a `PRAGMA`) and a session id mean one connection only there.
fn one_connection(connection: &DatabaseConnection) -> Result<(), DbErr> {
    match max_connections(connection) {
        Some(1) => Ok(()),
        Some(max) => Err(DbErr::Custom(format!(
            "the lock-wait probe needs a pool of exactly one connection, this one has up to {max}"
        ))),
        None => Err(DbErr::Custom(
            "the lock-wait probe needs a native SQLx pool".to_owned(),
        )),
    }
}

/// The pool size limit of a native pool. Only the compiled backends have one (#293); other
/// transports (a disconnected handle, `SeaORM`'s mock and proxy connections) have none.
#[cfg_attr(
    not(any(feature = "sqlite", feature = "postgres", feature = "mysql")),
    expect(
        unused_variables,
        reason = "a build without a backend has no native pool"
    )
)]
fn max_connections(connection: &DatabaseConnection) -> Option<u32> {
    #[cfg(feature = "postgres")]
    if let sea_orm::DatabaseConnectionType::SqlxPostgresPoolConnection(_) = &connection.inner {
        return Some(
            connection
                .get_postgres_connection_pool()
                .options()
                .get_max_connections(),
        );
    }
    #[cfg(feature = "mysql")]
    if let sea_orm::DatabaseConnectionType::SqlxMySqlPoolConnection(_) = &connection.inner {
        return Some(
            connection
                .get_mysql_connection_pool()
                .options()
                .get_max_connections(),
        );
    }
    #[cfg(feature = "sqlite")]
    if let sea_orm::DatabaseConnectionType::SqlxSqlitePoolConnection(_) = &connection.inner {
        return Some(
            connection
                .get_sqlite_connection_pool()
                .options()
                .get_max_connections(),
        );
    }
    None
}

#[cfg(all(test, feature = "sqlite"))]
mod tests;
