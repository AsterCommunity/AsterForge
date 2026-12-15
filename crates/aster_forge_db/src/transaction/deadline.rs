//! A transaction's deadline ([`RetryConfig::within`](crate::retry::RetryConfig::within)): the
//! session a transaction runs on, and the cancel of its statement in flight.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aster_forge_logging::Instrument as _;
use sea_orm::{ConnectionTrait, DatabaseConnection};

use crate::{DbError, DeadlineCut};

/// How long a transaction whose statement was cancelled gets to fail and roll back before the
/// runner drops it: the backstop for a cancel that did not arrive.
pub(super) const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// The server session a transaction runs on, as a cancel names it.
#[derive(Clone, Copy, Debug)]
pub(super) enum Session {
    /// `pg_backend_pid()`.
    #[cfg(feature = "postgres")]
    Postgres(i32),
    /// `CONNECTION_ID()`.
    #[cfg(feature = "mysql")]
    MySql(u64),
}

/// Why a cancel did not reach its session.
#[derive(Debug, thiserror::Error)]
pub(super) enum CancelError {
    /// The server had no free connection slot for the cancel (`PostgreSQL` `53300`
    /// `too_many_connections`, `MySQL` `1040` `ER_CON_COUNT_ERROR`): leave headroom above the sum
    /// of the pools' sizes.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    #[error("no free server connection slot for the cancel")]
    NoServerSlot(#[source] sea_orm::sqlx::Error),
    /// The fresh connection or the cancel statement failed otherwise.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    #[error("the cancel connection or statement failed")]
    Driver(#[source] sea_orm::sqlx::Error),
    /// The pool is of another backend than the session: nothing was sent.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    #[error("the cancel pool is of another backend")]
    OtherBackend,
    /// `pg_cancel_backend` answered false: no such backend, or not one the role may signal.
    #[cfg(feature = "postgres")]
    #[error("the server did not signal the session")]
    NotSignalled,
    /// The cancel did not finish within the grace period, and its task was stopped (or its
    /// runtime shut down first).
    #[error("the cancel did not finish within the grace period")]
    Late,
    /// The cancel's task panicked (the panic hook reports the panic itself).
    #[error("the cancel task panicked")]
    Panicked,
}

/// The first column of `sql`'s first row, inside `txn`.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn first<T: sea_orm::TryGetable>(
    txn: &impl ConnectionTrait,
    sql: &str,
) -> Result<Option<T>, DbError> {
    let row = txn
        .query_one_raw(sea_orm::Statement::from_string(
            txn.get_database_backend(),
            sql,
        ))
        .await?;
    Ok(row.map(|row| row.try_get_by_index::<T>(0)).transpose()?)
}

/// A failed connect for a cancel: no free server slot, or another failure.
#[cfg(any(feature = "postgres", feature = "mysql"))]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`sqlx::Error` is `#[non_exhaustive]` with feature-gated variants; only a database error can refuse for want of a server slot"
)]
fn connect_error(error: sea_orm::sqlx::Error) -> CancelError {
    let no_slot = match &error {
        sea_orm::sqlx::Error::Database(database) => {
            #[cfg(feature = "postgres")]
            let postgres = database.code().as_deref() == Some("53300");
            #[cfg(not(feature = "postgres"))]
            let postgres = false;
            #[cfg(feature = "mysql")]
            let mysql = database
                .try_downcast_ref::<sea_orm::sqlx::mysql::MySqlDatabaseError>()
                .is_some_and(|error| error.number() == 1040);
            #[cfg(not(feature = "mysql"))]
            let mysql = false;
            postgres || mysql
        }
        _ => false,
    };
    if no_slot {
        CancelError::NoServerSlot(error)
    } else {
        CancelError::Driver(error)
    }
}

impl Session {
    /// The session of `txn`, read inside it: one round trip, only for a transaction with a
    /// deadline. `None` on `SQLite`, which has no cancel. (A session id names one live
    /// connection; the runner holds it, so it cannot be another connection's by the cancel.)
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    pub(super) async fn of(txn: &impl ConnectionTrait) -> Result<Option<Self>, DbError> {
        #[cfg(feature = "postgres")]
        if txn.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
            return Ok(first::<i32>(txn, "SELECT pg_backend_pid()")
                .await?
                .map(Self::Postgres));
        }
        #[cfg(feature = "mysql")]
        if txn.get_database_backend() == sea_orm::DatabaseBackend::MySql {
            return Ok(first::<u64>(txn, "SELECT CONNECTION_ID()")
                .await?
                .map(Self::MySql));
        }
        let _ = txn;
        Ok(None)
    }

    /// Without a network backend there is no session to cancel.
    #[cfg(not(any(feature = "postgres", feature = "mysql")))]
    pub(super) fn of(
        _txn: &impl ConnectionTrait,
    ) -> std::future::Ready<Result<Option<Self>, DbError>> {
        std::future::ready(Ok(None))
    }

    /// Without a network backend there is no session, so nothing calls it.
    #[cfg(not(any(feature = "postgres", feature = "mysql")))]
    pub(super) fn cancel(
        self,
        _pool: &DatabaseConnection,
    ) -> std::future::Ready<Result<(), CancelError>> {
        match self {}
    }

    /// Cancels the statement in flight on this session, from a fresh connection with `pool`'s
    /// connect options, outside the pool: a pool whose connections all wait on locks still
    /// cancels them. The user's own sessions need no extra privilege: `PostgreSQL` allows
    /// `pg_cancel_backend` on a backend of the calling role (Server Signaling Functions), `MySQL`
    /// allows `KILL` on the user's own threads (the `KILL` statement). A cancel that finds the
    /// session idle does nothing: `PostgreSQL` discards it, and `KILL QUERY` has no statement to
    /// end. Behind a pooler, the cancel must reach the server session: `PgBouncer` passes it on;
    /// `ProxySQL` rewrites `KILL`, so the transaction is then dropped after the grace period
    /// instead, which does not free its locks on the server. Each cancel needs a free server
    /// connection slot: with the pools' sizes summing to the server's limit, a pile-up's cancels
    /// find none (`NoServerSlot`) and fall back to the drop.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    pub(super) async fn cancel(self, pool: &DatabaseConnection) -> Result<(), CancelError> {
        match self {
            #[cfg(feature = "postgres")]
            Self::Postgres(pid) => {
                use sea_orm::sqlx::{Connection as _, Row as _};

                if pool.get_database_backend() != sea_orm::DatabaseBackend::Postgres {
                    return Err(CancelError::OtherBackend);
                }
                let options = pool.get_postgres_connection_pool().connect_options();
                let mut connection = sea_orm::sqlx::PgConnection::connect_with(&options)
                    .await
                    .map_err(connect_error)?;
                let signalled = sea_orm::sqlx::raw_sql(sea_orm::sqlx::AssertSqlSafe(format!(
                    "SELECT pg_cancel_backend({pid})"
                )))
                .fetch_one(&mut connection)
                .await
                .and_then(|row| row.try_get::<bool, _>(0))
                .map_err(CancelError::Driver);
                // Closed in the background: the grace period is the rollback's, not the close's.
                tokio::spawn(connection.close());
                if signalled? {
                    Ok(())
                } else {
                    Err(CancelError::NotSignalled)
                }
            }
            #[cfg(feature = "mysql")]
            Self::MySql(id) => {
                use sea_orm::sqlx::Connection as _;

                if pool.get_database_backend() != sea_orm::DatabaseBackend::MySql {
                    return Err(CancelError::OtherBackend);
                }
                let options = pool.get_mysql_connection_pool().connect_options();
                let mut connection = sea_orm::sqlx::MySqlConnection::connect_with(&options)
                    .await
                    .map_err(connect_error)?;
                // `KILL` is outside the prepared-statement protocol on some servers.
                let killed = sea_orm::sqlx::raw_sql(sea_orm::sqlx::AssertSqlSafe(format!(
                    "KILL QUERY {id}"
                )))
                .execute(&mut connection)
                .await
                .map_err(CancelError::Driver);
                tokio::spawn(connection.close());
                killed.map(drop)
            }
        }
    }
}

/// A cancel running as a task of its own (#844), so the runner's future holds this handle and
/// not the cancel's connect future (about 2–4 KiB by toolchain and backends): every transaction
/// future would otherwise carry that space for a path that runs only past a deadline.
///
/// The cancel is stopped when the grace period ends first ([`Self::within`] aborts the task and
/// waits until it has stopped) and when the runner is dropped mid-grace (dropping this aborts the
/// task without waiting: a poll in progress on another worker still ends). It is not left to
/// finish: a late cancel could still free the attempt's locks, but the runner drops the attempt at
/// the grace period's end, its connection goes back to the pool once its statement ends, and a
/// `pg_cancel_backend` or `KILL QUERY` sent later would reach whichever transaction runs on that
/// session next. So, as when the cancel was awaited in place, nothing is sent after the runner
/// gives the attempt up.
#[derive(Debug)]
pub(super) struct CancelTask(tokio::task::JoinHandle<Result<(), CancelError>>);

impl CancelTask {
    /// Starts the cancel of `session` with `pool`'s connect options, in the caller's span.
    pub(super) fn start(session: Session, pool: &DatabaseConnection) -> Self {
        // A clone of the pool's handles (reference counts), for the task's `'static`.
        let pool = pool.clone();
        Self(tokio::spawn(
            async move { session.cancel(&pool).await }
                .in_current_span()
                .with_current_dispatch(),
        ))
    }

    /// The cancel's answer by `grace_end`: past it, the task is aborted and awaited, so it has
    /// stopped before the runner drops the attempt (an abort takes effect at the task's next
    /// await; a poll in progress on another worker ends first).
    pub(super) async fn within(
        mut self,
        grace_end: tokio::time::Instant,
    ) -> Result<(), CancelError> {
        let joined = if let Ok(joined) = tokio::time::timeout_at(grace_end, &mut self.0).await {
            joined
        } else {
            self.0.abort();
            (&mut self.0).await
        };
        match joined {
            // Also a cancel that finished between the grace period's end and the abort.
            Ok(cancelled) => cancelled,
            Err(error) if error.is_panic() => Err(CancelError::Panicked),
            // Aborted at the grace period's end, or its runtime shut down.
            Err(_) => Err(CancelError::Late),
        }
    }
}

impl Drop for CancelTask {
    fn drop(&mut self) {
        // A no-op for a finished task.
        self.0.abort();
    }
}

/// What the deadline knows of the attempt in flight, shared between the attempts and the
/// deadline that may cut them. The attempts are not polled while the deadline cancels, so the
/// session it reads is still the attempt's: a cancel never reaches a connection back in the pool.
#[derive(Debug)]
pub(super) struct Cut {
    deadline: Duration,
    session: Mutex<Option<Session>>,
    fired: AtomicBool,
    committing: AtomicBool,
}

impl Cut {
    /// The state of a transaction with `deadline`.
    pub(super) fn new(deadline: Duration) -> Self {
        Self {
            deadline,
            session: Mutex::new(None),
            fired: AtomicBool::new(false),
            committing: AtomicBool::new(false),
        }
    }

    /// The attempt in flight runs on `session` (`None` between attempts).
    pub(super) fn attempt_on(&self, session: Option<Session>) {
        *self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = session;
    }

    /// What the deadline would cut now: the attempt's `COMMIT` or one of its statements.
    pub(super) fn at(&self, stage: DeadlineCut) {
        self.committing
            .store(stage == DeadlineCut::Commit, Ordering::Relaxed);
    }

    /// The deadline passed: marks it, and gives the session to cancel.
    pub(super) fn fire(&self) -> Option<Session> {
        self.fired.store(true, Ordering::Relaxed);
        *self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the deadline passed.
    pub(super) fn fired(&self) -> bool {
        self.fired.load(Ordering::Relaxed)
    }

    /// The error of an attempt the deadline cut before its commit: it rolls back.
    pub(super) fn past_rolled_back(&self) -> DbError {
        DbError::PastDeadline {
            deadline: self.deadline,
            cut: DeadlineCut::Statement,
        }
    }

    /// The error of a transaction the deadline cut.
    pub(super) fn past(&self) -> DbError {
        DbError::PastDeadline {
            deadline: self.deadline,
            cut: if self.committing.load(Ordering::Relaxed) {
                DeadlineCut::Commit
            } else {
                DeadlineCut::Statement
            },
        }
    }
}

#[cfg(all(test, feature = "postgres"))]
mod tests;
