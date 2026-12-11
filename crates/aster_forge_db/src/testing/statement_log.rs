//! Counts the statements a store runs, for tests (feature `test-support`, #449).
//!
//! [`StatementLog`] is a [`DbMetricsRecorder`] that keeps every query its handles report, in
//! order. Open the handles with it, connect the store, [`clear`](StatementLog::clear) what setup
//! ran, call the store, and compare [`take`](StatementLog::take) with the statements the call
//! should run:
//!
//! ```ignore
//! let log = Arc::new(StatementLog::default());
//! let db = config.opener().metrics(log.clone()).open().await?.attach_reader().await?;
//! log.clear();
//! store.renew(&fence, ttl).await?;
//! assert_eq!(log.take(), [LoggedStatement::Succeeded(DbQueryKind::Update)]);
//! ```
//!
//! The log holds statements, not network round trips. The hook behind it misses:
//!
//! - transaction control (`BEGIN`, `COMMIT`, `ROLLBACK`, savepoints), which `SeaORM` sends through
//!   the driver: add two round trips for a committed transaction (the `SELECT 1` that
//!   [`commit`](crate::transaction::commit) runs before `COMMIT` on `PostgreSQL` is in the log);
//! - `ConnectionTrait::execute_unprepared`, except through
//!   [`ExecuteSql::execute_unprepared_sql`](crate::ExecuteSql::execute_unprepared_sql) when it is
//!   given this recorder; a script counts as one statement;
//! - the pool's liveness ping before a connection is handed out, the driver's own statements when
//!   it connects, and the extra `PREPARE` exchange the first time a connection runs a statement.

use std::sync::{Mutex, PoisonError};

use crate::metrics::{DbMetricsRecorder, DbQueryKind, DbQueryMetric, DbQueryOutcome};

/// One statement a [`StatementLog`] recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoggedStatement {
    /// The server ran it.
    Succeeded(DbQueryKind),
    /// It returned an error: on `PostgreSQL`, one ERROR line in the server's log.
    Failed(DbQueryKind),
}

/// Records every query of the handles it is given to, in order (see the
/// [module documentation](self)).
#[derive(Debug, Default)]
pub struct StatementLog(Mutex<Vec<LoggedStatement>>);

impl StatementLog {
    /// The statements recorded since the last call, oldest first.
    #[must_use]
    pub fn take(&self) -> Vec<LoggedStatement> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Drops what was recorded so far, such as a test's setup.
    pub fn clear(&self) {
        drop(self.take());
    }
}

impl DbMetricsRecorder for StatementLog {
    fn enabled(&self) -> bool {
        true
    }

    fn record_db_query(&self, metric: &DbQueryMetric) {
        let statement = match metric.outcome {
            DbQueryOutcome::Failed => LoggedStatement::Failed(metric.kind),
            DbQueryOutcome::Succeeded => LoggedStatement::Succeeded(metric.kind),
        };
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(statement);
    }
}

// They open SQLite databases.
#[cfg(all(test, feature = "sqlite"))]
mod tests;
