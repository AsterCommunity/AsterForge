//! A transaction's deadline ([`RetryConfig::within`](crate::retry::RetryConfig::within)): the
//! session a transaction runs on, and the cancel of its statement in flight.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

use crate::{DbError, ExecuteSql as _};

/// How long a transaction whose statement was cancelled gets to fail and roll back before the
/// runner drops it: the backstop for a cancel that did not arrive.
pub(super) const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// The server session a transaction runs on, as a cancel names it.
#[derive(Clone, Copy, Debug)]
pub(super) enum Session {
    /// `pg_backend_pid()`.
    Postgres(i32),
    /// `CONNECTION_ID()`.
    MySql(u64),
}

impl Session {
    /// The session of `txn`, read inside it: one round trip, only for a transaction with a
    /// deadline. `None` on `SQLite`, which has no cancel.
    pub(super) async fn of(txn: &impl ConnectionTrait) -> Result<Option<Self>, DbError> {
        let backend = txn.get_database_backend();
        let sql = match backend {
            DatabaseBackend::Postgres => "SELECT pg_backend_pid()",
            DatabaseBackend::MySql => "SELECT CONNECTION_ID()",
            _ => return Ok(None),
        };
        let Some(row) = txn
            .query_one_raw(Statement::from_string(backend, sql))
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(match backend {
            DatabaseBackend::Postgres => Self::Postgres(row.try_get_by_index::<i32>(0)?),
            _ => Self::MySql(row.try_get_by_index::<u64>(0)?),
        }))
    }

    /// Cancels the statement in flight on this session, from another connection of `pool`. The
    /// user's own sessions need no extra privilege: `PostgreSQL` allows `pg_cancel_backend` on a
    /// backend of the calling role (Server Signaling Functions), `MySQL` allows `KILL` on the
    /// user's own threads (the `KILL` statement).
    pub(super) async fn cancel(self, pool: &DatabaseConnection) -> Result<(), DbError> {
        let sql = match self {
            Self::Postgres(pid) => format!("SELECT pg_cancel_backend({pid})"),
            // `KILL` is outside the prepared-statement protocol on some servers.
            Self::MySql(id) => format!("KILL QUERY {id}"),
        };
        pool.execute_unprepared_sql(&sql, None).await?;
        Ok(())
    }
}

/// What the deadline knows of the attempt in flight, shared between the attempts and the
/// deadline that may cut them. The attempts are not polled while the deadline cancels, so the
/// session it reads is still the attempt's: a cancel never reaches a connection back in the pool.
#[derive(Debug, Default)]
pub(super) struct Cut {
    session: Mutex<Option<Session>>,
    fired: AtomicBool,
    committing: AtomicBool,
}

impl Cut {
    /// The attempt in flight runs on `session` (`None` between attempts).
    pub(super) fn attempt_on(&self, session: Option<Session>) {
        *self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = session;
    }

    /// The attempt in flight is committing (`true`) or not.
    pub(super) fn committing(&self, committing: bool) {
        self.committing.store(committing, Ordering::Relaxed);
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

    /// The error of a transaction the deadline cut.
    pub(super) fn past(&self, deadline: Duration) -> DbError {
        DbError::PastDeadline {
            deadline,
            commit_in_flight: self.committing.load(Ordering::Relaxed),
        }
    }
}
