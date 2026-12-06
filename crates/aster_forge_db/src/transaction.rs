//! Transaction helpers with consistent error mapping and rollback tracing.
//!
//! Service code can either manually begin/commit/rollback with uniform error conversion or run a
//! callback inside `with_transaction`. The rollback guard logs dropped transactions, which helps
//! catch early-return paths that rely on rollback-on-drop instead of making rollback explicit.
//!
//! Beyond the plain boundary:
//!
//! - [`with_effects`] records side effects outside the database during the transaction and applies
//!   them according to the [`TransactionOutcome`], so an unknown commit outcome never skips a
//!   cache invalidation and a rollback never releases external objects.
//! - [`with_read_snapshot`] runs several reads against one committed snapshot.
//!
//! A commit failure that is not known to have rolled back is always reported as
//! [`DbError::CommitOutcomeUnknown`], whichever helper ran the commit.
//!
//! ## Pattern
//!
//! Standard service-layer transaction usage:
//! ```ignore
//! transaction::with_transaction(db, async |txn| {
//!     repo::operation(txn, ...).await?;
//!     repo::another_operation(txn, ...).await?;
//!     Ok(())
//! })
//! .await?;
//! ```

use crate::ExecuteSql as _;
use crate::{DbError, DriverError, DriverStage, Result};
use aster_forge_logging::{Instrument, Span};
use sea_orm::DbErr;
use std::{future::Future, ops::AsyncFnOnce, panic::Location, pin::Pin, time::Duration};

mod effects;
mod in_transaction;
mod snapshot;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

pub use effects::{TransactionEffects, with_effects, with_effects_retry};
pub(crate) use in_transaction::lend;
pub use in_transaction::{InTransaction, TransactionRef};
pub use snapshot::{begin_read_snapshot, with_read_snapshot};

/// A connection that starts **top-level** transactions.
///
/// Beginning on an existing `DatabaseTransaction` opens a savepoint: its
/// "commit" persists nothing until the outer transaction commits, and its
/// reads see the outer transaction's uncommitted writes. Boundaries whose
/// guarantees depend on a real commit or a committed snapshot
/// ([`with_effects`], [`with_effects_retry`], [`with_read_snapshot`],
/// [`begin_read_snapshot`]) therefore accept only a root connection. Code that
/// takes part in a caller's transaction composes through `*_on(txn, effects)`
/// functions instead of opening a nested boundary.
///
/// Sealed: implemented for `sea_orm::DatabaseConnection` only.
///
/// A nested boundary does not compile:
///
/// ```compile_fail
/// async fn nested(txn: &sea_orm::DatabaseTransaction) {
///     let _ = aster_forge_db::transaction::with_read_snapshot(txn, async |_snapshot| {
///         Ok::<_, aster_forge_db::DbError>(())
///     })
///     .await;
/// }
/// ```
///
/// ```
/// async fn root(db: &sea_orm::DatabaseConnection) {
///     let _ = aster_forge_db::transaction::with_read_snapshot(db, async |_snapshot| {
///         Ok::<_, aster_forge_db::DbError>(())
///     })
///     .await;
/// }
/// ```
pub trait RootConnection: sea_orm::TransactionTrait + sealed::Sealed {}

impl RootConnection for sea_orm::DatabaseConnection {}

mod sealed {
    pub trait Sealed {}
    impl Sealed for sea_orm::DatabaseConnection {}
    #[cfg(all(test, feature = "sqlite"))]
    impl Sealed for super::tests::rollback_failure::Scripted {}
}

/// How a transaction boundary ended, as far as the client can know.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransactionOutcome {
    /// The server acknowledged the commit.
    Committed,
    /// The commit failed without evidence that the server rolled back; it may
    /// have committed. Treat the changes as possibly durable.
    CommitOutcomeUnknown,
    /// Nothing was committed: begin failed, the callback failed, or the commit
    /// failure is known to have rolled the transaction back.
    RolledBack,
}

impl TransactionOutcome {
    /// Whether the commit was acknowledged. Gate irreversible follow-ups such
    /// as deleting external objects on this.
    #[must_use]
    pub const fn is_committed(self) -> bool {
        matches!(self, Self::Committed)
    }

    /// Whether the changes may be durable. Gate idempotent follow-ups such as
    /// cache invalidation on this, so an unknown commit outcome still runs
    /// them.
    #[must_use]
    pub const fn may_have_committed(self) -> bool {
        !matches!(self, Self::RolledBack)
    }
}

/// Per-future stage timing; captures no SQL, connection URL, or callback error text.
struct TransactionObservation {
    attempt: u32,
    phase: &'static str,
    started: std::time::Instant,
    phase_started: std::time::Instant,
    finished: bool,
}

impl TransactionObservation {
    fn new(attempt: u32) -> Self {
        aster_forge_logging::trace!(attempt, phase = "begin", "transaction phase started");
        Self {
            attempt,
            phase: "begin",
            started: std::time::Instant::now(),
            phase_started: std::time::Instant::now(),
            finished: false,
        }
    }
    fn phase(&mut self, phase: &'static str) {
        aster_forge_logging::trace!(
            attempt = self.attempt,
            phase = self.phase,
            elapsed_seconds = self.phase_started.elapsed().as_secs_f64(),
            "transaction phase finished"
        );
        self.phase = phase;
        self.phase_started = std::time::Instant::now();
        aster_forge_logging::trace!(attempt = self.attempt, phase, "transaction phase started");
    }
    fn finish(&mut self, outcome: &'static str) {
        self.finished = true;
        if matches!(
            outcome,
            "committed" | "callback_error_rolled_back" | "read_snapshot_released"
        ) {
            aster_forge_logging::trace!(
                attempt = self.attempt,
                phase = self.phase,
                phase_seconds = self.phase_started.elapsed().as_secs_f64(),
                elapsed_seconds = self.started.elapsed().as_secs_f64(),
                outcome,
                "transaction finished"
            );
        } else {
            aster_forge_logging::warn!(
                attempt = self.attempt,
                phase = self.phase,
                elapsed_seconds = self.started.elapsed().as_secs_f64(),
                outcome,
                "transaction boundary failed"
            );
        }
    }
}

impl Drop for TransactionObservation {
    fn drop(&mut self) {
        if !self.finished {
            aster_forge_logging::warn!(
                attempt = self.attempt,
                phase = self.phase,
                elapsed_seconds = self.started.elapsed().as_secs_f64(),
                outcome = "dropped_outcome_unknown",
                "transaction future dropped before boundary completion"
            );
        }
    }
}

/// Begins and returns a write transaction so the caller can commit or roll it back.
///
/// This centralizes `begin` error mapping, and on `SQLite` it starts the transaction with
/// `BEGIN IMMEDIATE`: the transaction takes the database's writer lock at BEGIN, before its first
/// statement. A deferred transaction would read first and upgrade to a write later, and that
/// upgrade fails with `SQLITE_BUSY_SNAPSHOT` (no busy wait) when another connection committed in
/// between, as another writer pool or process on the same file can. Taking the lock first means
/// a second writer waits at its own BEGIN, for up to the connection's busy timeout, and every
/// read inside the transaction already sees the state its writes apply to. The cost: a
/// transaction that only reads still holds the writer lock until it ends, so read-only work
/// belongs in [`with_read_snapshot`], which takes no writer lock, and a write transaction on
/// `SQLite`'s read-only reader handle fails at BEGIN.
///
/// `PostgreSQL` and `MySQL` ignore the `SQLite` mode. On an existing transaction it begins a
/// savepoint, as before; the mode applies only to the top-level BEGIN.
///
/// # Errors
///
/// Returns an error when transaction setup, execution, or finalization fails. On `SQLite` a
/// writer lock that stays held for the whole busy timeout fails here as
/// [`crate::DatabaseErrorKind::LockTimeout`].
pub async fn begin<C: sea_orm::TransactionTrait>(db: &C) -> Result<C::Transaction> {
    #[expect(
        clippy::disallowed_methods,
        reason = "the transaction boundary primitive that the lint redirects to"
    )]
    db.begin_with_options(sea_orm::TransactionOptions {
        sqlite_transaction_mode: Some(sea_orm::SqliteTransactionMode::Immediate),
        ..sea_orm::TransactionOptions::default()
    })
    .await
    .map_err(|error| driver_error(DriverStage::Begin, error))
}

/// Commits a transaction and maps errors consistently.
///
/// # Errors
///
/// Returns [`DbError::CommitOutcomeUnknown`] when the commit failed without
/// evidence that the server rolled back (it may have committed), and a
/// classified database error when the failure is known to have rolled back
/// (deadlock, serialization failure).
pub async fn commit<T>(txn: T) -> Result<()>
where
    T: sea_orm::TransactionSession + sea_orm::ConnectionTrait,
{
    if let Err(error) = ensure_not_aborted(&txn).await {
        // COMMIT was never sent: the transaction is known not to have committed.
        if let Err(rollback_error) = rollback(txn).await {
            let rollback_error: &dyn std::error::Error = &rollback_error;
            aster_forge_logging::warn!(rollback_error, "rollback of an aborted transaction failed");
        }
        return Err(error);
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "the commit primitive that classifies the outcome for every caller"
    )]
    txn.commit()
        .await
        .map_err(|error| commit_error(DriverError::new(DriverStage::Commit, error)))
}

/// `PostgreSQL` aborts a transaction after any failed statement, and a later
/// COMMIT rolls it back while still completing without an error. A callback
/// that swallowed a database error would therefore look committed. Every
/// statement in an aborted transaction fails (`25P02`), so a trivial probe
/// distinguishes it before COMMIT is sent.
///
/// `MySQL` rolls back the whole transaction on a deadlock and `SQLite` on some
/// failures without a detectable state; callbacks must propagate database
/// errors instead of swallowing them.
async fn ensure_not_aborted<T: sea_orm::ConnectionTrait>(txn: &T) -> Result<()> {
    if txn.get_database_backend() != sea_orm::DatabaseBackend::Postgres {
        return Ok(());
    }
    // The probe fails with `25P02` (in_failed_sql_transaction); the transaction rolls back.
    txn.execute_sql("SELECT 1")
        .await
        .map(|_| ())
        .map_err(|error| driver_error(DriverStage::Commit, error))
}

/// Only a commit failure whose kind proves the server rolled back (deadlock,
/// serialization failure) is a plain driver error; anything else may have
/// committed.
fn commit_error(error: DriverError) -> DbError {
    if commit_outcome_known_rolled_back(error.kind()) {
        DbError::Driver(error)
    } else {
        DbError::CommitOutcomeUnknown(error)
    }
}

/// Rolls back a transaction and maps errors consistently.
///
/// # Errors
///
/// Returns an error when transaction setup, execution, or finalization fails.
pub async fn rollback<T: sea_orm::TransactionSession>(txn: T) -> Result<()> {
    txn.rollback()
        .await
        .map_err(|error| driver_error(DriverStage::Rollback, error))
}

/// A boundary failure at `stage` ([`DriverError::new`] reports a connection failure as
/// [`DriverStage::Connect`]).
fn driver_error(stage: DriverStage, error: DbErr) -> DbError {
    DbError::Driver(DriverError::new(stage, error))
}

fn transaction_delay(config: &crate::retry::RetryConfig, attempt: u32) -> Duration {
    aster_forge_utils::backoff::cap_delay(
        aster_forge_utils::backoff::exponential_delay(
            Duration::from_millis(config.base_delay_ms),
            attempt,
        ),
        Duration::from_millis(config.max_delay_ms),
    )
}

/// Whether a failed attempt may run again: never after an unknown commit
/// outcome, only within the budget, and only for errors the product selects.
/// `retryable` (the product predicate) is consulted only when the first two
/// allow a retry.
fn retry_attempt(
    outcome: TransactionOutcome,
    attempt: u32,
    max_retries: u32,
    retryable: impl FnOnce() -> bool,
) -> bool {
    !matches!(outcome, TransactionOutcome::CommitOutcomeUnknown)
        && attempt < max_retries
        && retryable()
}

fn commit_outcome_known_rolled_back(kind: Option<crate::DatabaseErrorKind>) -> bool {
    matches!(
        kind,
        Some(crate::DatabaseErrorKind::Deadlock | crate::DatabaseErrorKind::SerializationFailure)
    )
}

/// Runs a complete transaction boundary with bounded retries selected by the product.
///
/// The callback is rerun only after rollback or a commit failure known to have rolled back the
/// transaction. Any commit error with an uncertain server-side outcome is returned as
/// `DbError::CommitOutcomeUnknown`, because the server may have committed the transaction even
/// though the client did not receive a success response.
///
/// Use [`crate::retry::RetryConfig::deadlock`] as the config profile: deadlock and
/// serialization conflicts resolve inside short lock-wait windows, so the fast profile fits.
///
/// # Errors
///
/// Returns an error when transaction setup, execution, or finalization fails.
#[track_caller]
pub fn with_transaction_retry<C, F, T, E, P>(
    db: &C,
    config: &crate::retry::RetryConfig,
    mut operation: F,
    should_retry: P,
) -> impl Future<Output = std::result::Result<T, E>>
where
    C: sea_orm::TransactionTrait,
    F: for<'txn> FnMut(
        &'txn C::Transaction,
    )
        -> Pin<Box<dyn Future<Output = std::result::Result<T, E>> + Send + 'txn>>,
    E: From<DbError> + std::fmt::Display,
    P: Fn(&E) -> bool,
{
    let span = boundary_span(BoundaryKind::Retry, Location::caller());
    async move {
        let mut attempt = 0;
        loop {
            aster_forge_logging::trace!(attempt, "transaction retry attempt");
            let (result, outcome) =
                run_transaction(db, attempt, async |txn| operation(txn).await).await;
            match result {
                Ok(value) => return Ok(value),
                Err(error) => {
                    if !retry_attempt(outcome, attempt, config.max_retries, || {
                        should_retry(&error)
                    }) {
                        return Err(error);
                    }
                    tokio::time::sleep(transaction_delay(config, attempt)).await;
                    attempt += 1;
                }
            }
        }
    }
    .instrument(span)
}

/// Runs a transaction callback with consistent tracing and rollback guarding.
///
/// The callback may return a product-specific error type. Forge-created transaction boundary
/// errors are converted through `E: From<DbError>`, while callback errors are preserved unchanged.
///
/// # Errors
///
/// Returns an error when transaction setup, execution, or finalization fails.
#[track_caller]
pub fn with_transaction<C, F, T, E>(
    db: &C,
    operation: F,
) -> impl Future<Output = std::result::Result<T, E>>
where
    C: sea_orm::TransactionTrait,
    F: for<'txn> AsyncFnOnce(&'txn C::Transaction) -> std::result::Result<T, E>,
    E: From<DbError> + std::fmt::Display,
{
    let span = boundary_span(BoundaryKind::Transaction, Location::caller());
    async move { run_transaction(db, 0, operation).await.0 }.instrument(span)
}

#[derive(Clone, Copy)]
enum BoundaryKind {
    Transaction,
    Retry,
    ReadSnapshot,
}

fn boundary_span(kind: BoundaryKind, location: &'static Location<'static>) -> Span {
    match kind {
        BoundaryKind::Transaction => aster_forge_logging::span!(
            INFO,
            "db_transaction",
            transaction_id = %uuid::Uuid::new_v4(),
            caller_file = location.file(),
            caller_line = location.line()
        ),
        BoundaryKind::Retry => aster_forge_logging::span!(
            INFO,
            "db_transaction_retry",
            transaction_id = %uuid::Uuid::new_v4(),
            caller_file = location.file(),
            caller_line = location.line()
        ),
        BoundaryKind::ReadSnapshot => aster_forge_logging::span!(
            INFO,
            "db_read_snapshot",
            transaction_id = %uuid::Uuid::new_v4(),
            caller_file = location.file(),
            caller_line = location.line()
        ),
    }
}

/// Runs one begin -> callback -> commit/rollback boundary and reports how it ended.
///
/// `attempt` only labels the diagnostics of a retried boundary.
async fn run_transaction<C, F, T, E>(
    db: &C,
    attempt: u32,
    operation: F,
) -> (std::result::Result<T, E>, TransactionOutcome)
where
    C: sea_orm::TransactionTrait,
    F: for<'txn> AsyncFnOnce(&'txn C::Transaction) -> std::result::Result<T, E>,
    E: From<DbError>,
{
    let mut observation = TransactionObservation::new(attempt);
    let txn = match begin(db).await {
        Ok(txn) => txn,
        Err(error) => {
            observation.finish("begin_error");
            return (Err(E::from(error)), TransactionOutcome::RolledBack);
        }
    };
    observation.phase("callback");
    match operation(&txn).await {
        Ok(value) => {
            observation.phase("commit");
            match commit(txn).await {
                Ok(()) => {
                    observation.finish("committed");
                    (Ok(value), TransactionOutcome::Committed)
                }
                Err(error) => {
                    let outcome = if error.commit_outcome_is_unknown() {
                        observation.finish("commit_error_outcome_unknown");
                        TransactionOutcome::CommitOutcomeUnknown
                    } else {
                        observation.finish("commit_error_rolled_back");
                        TransactionOutcome::RolledBack
                    };
                    (Err(E::from(error)), outcome)
                }
            }
        }
        Err(error) => {
            observation.phase("rollback");
            if rollback(txn).await.is_err() {
                observation.finish("callback_error_rollback_failed");
            } else {
                observation.finish("callback_error_rolled_back");
            }
            (Err(error), TransactionOutcome::RolledBack)
        }
    }
}

// They open SQLite databases.
#[cfg(all(test, feature = "sqlite"))]
mod tests;
