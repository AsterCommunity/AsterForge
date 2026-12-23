//! Transaction boundaries with consistent error mapping and rollback tracing.
//!
//! # Choosing an entry point
//!
//! Every boundary begins its write transactions with `BEGIN IMMEDIATE` on `SQLite`, classifies a
//! failed `COMMIT` the same way ([`commit`]), and reports a commit that may have succeeded as
//! [`DbError::CommitOutcomeUnknown`]. They differ in what runs around the callback:
//!
//! **The default for writes is [`with_transaction_retrying`] with
//! [`RetryConfig::deadlock()`](crate::retry::RetryConfig::deadlock)** (or
//! [`with_transaction_effects_retrying`] when the transaction has work outside the database): on
//! `PostgreSQL` and `MySQL` any write transaction may be chosen as a deadlock victim, and these
//! run it again after the rollback. Plain [`with_transaction`] / [`with_transaction_effects`] are
//! for work that is not safe to run again (it sends something outside the database before it
//! commits, or its input is consumed by the first attempt) and for work that only reads; a
//! deadlock there is returned as the error.
//!
//! The names say what each does: every write boundary is a `with_transaction*` (the read-only
//! [`with_read_snapshot`] is the one other boundary), `_effects` adds work outside the database,
//! `_retrying` reruns the transaction after a known rollback, and [`begin_write`] says it takes
//! the writer lock (`BEGIN IMMEDIATE` on `SQLite`).
//!
//! | Entry point | Use it when | Runs the callback | Guarantees |
//! | --- | --- | --- | --- |
//! | [`with_transaction_retrying`] | the default for database writes: a deadlock or serialization failure may roll the work back, and running it again is correct | until it commits, the budget is spent or the product's predicate refuses | reruns only after a known rollback, never after an unknown commit outcome; optional deadline ([`RetryConfig::within`](crate::retry::RetryConfig::within)) |
//! | [`with_transaction_effects_retrying`] | the default when the transaction also has work outside the database | as `with_transaction_retrying` | each attempt gets fresh effects and its own outcome |
//! | [`with_transaction`] | the work must not run twice, or only reads (and must see the writer's state) | once | commit on `Ok`, rollback on `Err`; a deadlock is returned, not rerun; nested on a transaction it is a savepoint |
//! | [`with_transaction_effects`] | as `with_transaction`, with work outside the database (cache invalidation, object deletion) | once | the [`TransactionEffects`] run once, after the boundary, with its [`TransactionOutcome`]: an unknown outcome never skips an invalidation, a rollback never deletes objects |
//! | [`with_read_snapshot`] | a response reads several queries that must agree | once | one committed snapshot, read-only, always rolled back; no writer lock on `SQLite` |
//! | [`begin_write`] + [`commit`] / [`rollback`] | the transaction outlives one callback (a stream, a guard handed to other code) | — | the caller ends it; dropping it rolls back, with a warning |
//!
//! The rollback guard logs dropped transactions, which catches early-return paths that rely on
//! rollback-on-drop instead of ending the transaction explicitly.
//!
//! A boundary future dropped mid-attempt has an unknown outcome. Its log level is shared
//! across the process, not keyed by caller or connection. Without an intervening completion,
//! the first drop logs WARN and all others DEBUG, even from unrelated callers. The next
//! observed boundary to finish (including a rollback or error) logs one INFO and resets the
//! warning. On a busy process alternating drops and completions can therefore log one WARN
//! and one INFO per drop. INFO says nothing about the dropped transaction's outcome.
//! Pending effects have separate warning runs (see [`with_transaction_effects`]).
//!
//! The callback has one of two shapes, for a reason (#483). A transaction that runs once takes an
//! async closure, the form that reads best. A retry callback runs more than once, so it has to lend
//! the state it uses to each attempt, and an async closure that does so is not `Send`: it would not
//! compile in `tokio::spawn` or an axum handler. The two retry runners therefore take a closure
//! that receives an [`Attempt`] and returns a boxed `Send` future.
//!
//! A commit failure that is not known to have rolled back is always reported as
//! [`DbError::CommitOutcomeUnknown`], whichever helper ran the commit.
//!
//! Between attempts a retry runner waits the jittered exponential backoff of
//! [`crate::retry::RetryConfig`] (the same delay calculation as connection setup retries), so two
//! transactions deadlocked against each other do not retry in step.
//!
//! ## Pattern
//!
//! A service-layer write, the default:
//! ```ignore
//! transaction::with_transaction_retrying(
//!     db,
//!     &RetryConfig::deadlock(),
//!     |Attempt { txn, .. }| {
//!         Box::pin(async move {
//!             repo::operation(txn, ...).await?;
//!             repo::another_operation(txn, ...).await
//!         })
//!     },
//!     AppError::is_retryable,
//! )
//! .await?;
//! ```

use crate::ExecuteSql as _;
use crate::{DbError, DriverError, DriverStage, Result};
use aster_forge_logging::{FailureEdge, FailureRun, Instrument, Recovery, Span};
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use sea_orm::DbErr;
use std::{future::Future, ops::AsyncFnOnce, panic::Location, time::Duration};

mod begin_transaction;
mod deadline;
mod effects;
mod in_transaction;
mod retry;
mod snapshot;
mod source;

pub use begin_transaction::BeginTransaction;
pub use effects::{TransactionEffects, with_transaction_effects};
pub(crate) use in_transaction::lend;
pub use in_transaction::{InTransaction, TransactionRef};
pub use retry::{
    Attempt, AttemptFuture, with_transaction_effects_retrying, with_transaction_retrying,
};
pub use snapshot::{ReadSnapshot, with_read_snapshot};
pub use source::{Fresh, TransactionSource};

/// A connection that starts **top-level** transactions.
///
/// Beginning on an existing `DatabaseTransaction` opens a savepoint: its "commit" persists nothing
/// until the outer transaction commits, and its reads see the outer transaction's uncommitted
/// writes. Boundaries whose guarantees depend on a real commit, a complete rollback or a committed
/// snapshot ([`with_transaction_effects`], [`with_transaction_retrying`],
/// [`with_transaction_effects_retrying`], [`with_read_snapshot`]) therefore begin only on a root
/// connection. Code that takes part in a caller's transaction composes through `*_on(txn, effects)`
/// functions instead of opening a nested boundary.
///
/// Sealed: implemented for `sea_orm::DatabaseConnection` only.
///
/// A nested boundary does not compile:
///
/// ```compile_fail,E0277
/// async fn nested(txn: &sea_orm::DatabaseTransaction) {
///     let _ = aster_forge_db::transaction::with_read_snapshot(txn, async |_snapshot| {
///         Ok::<_, aster_forge_db::DbError>(())
///     })
///     .await;
/// }
/// ```
///
/// Nor does a retry inside a transaction: only the whole outer transaction can run again.
///
/// ```compile_fail,E0277
/// # use aster_forge_db::{DbError, retry::RetryConfig};
/// # use aster_forge_db::transaction::{Attempt, with_transaction_retrying};
/// async fn nested(txn: &sea_orm::DatabaseTransaction, config: &RetryConfig) {
///     let _ = with_transaction_retrying(
///         txn,
///         config,
///         |Attempt { .. }| Box::pin(async move { Ok::<_, DbError>(()) }),
///         DbError::is_retryable,
///     )
///     .await;
/// }
/// ```
///
/// On a connection, both do:
///
/// ```
/// # use aster_forge_db::{DbError, retry::RetryConfig};
/// # use aster_forge_db::transaction::{Attempt, with_transaction_retrying};
/// async fn retried(db: &sea_orm::DatabaseConnection, config: &RetryConfig) {
///     let _ = with_transaction_retrying(
///         db,
///         config,
///         |Attempt { .. }| Box::pin(async move { Ok::<_, DbError>(()) }),
///         DbError::is_retryable,
///     )
///     .await;
/// }
/// async fn root(db: &sea_orm::DatabaseConnection) {
///     let _ = aster_forge_db::transaction::with_read_snapshot(db, async |_snapshot| {
///         Ok::<_, aster_forge_db::DbError>(())
///     })
///     .await;
/// }
/// ```
pub trait RootConnection: BeginTransaction + sealed::Sealed {}

impl RootConnection for sea_orm::DatabaseConnection {}

mod sealed {
    pub trait Sealed {
        /// The pool a deadline's cancel goes through: `None` where nothing can be cancelled.
        fn cancel_pool(&self) -> Option<&sea_orm::DatabaseConnection> {
            None
        }
    }
    impl Sealed for sea_orm::DatabaseConnection {
        fn cancel_pool(&self) -> Option<&sea_orm::DatabaseConnection> {
            Some(self)
        }
    }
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
    /// The outcome as a static `snake_case` string, the `outcome` log field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::CommitOutcomeUnknown => "commit_outcome_unknown",
            Self::RolledBack => "rolled_back",
        }
    }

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

/// How one begin → callback → commit/rollback boundary ended, the `outcome` of its last event.
#[derive(Clone, Copy)]
enum BoundaryEnd<'a> {
    /// The commit was acknowledged.
    Committed,
    /// The callback failed and the rollback succeeded: its error is returned.
    CallbackErrorRolledBack,
    /// A read snapshot was released after its reads.
    ReadSnapshotReleased,
    /// Begin failed; the error is returned.
    BeginError,
    /// The commit failed and is known to have rolled back; the error is returned.
    CommitErrorRolledBack,
    /// The commit failed and may have committed; the error is returned.
    CommitErrorOutcomeUnknown,
    /// The callback failed and so did the rollback: the callback's error is returned, and this
    /// rollback error is logged, nowhere else.
    CallbackErrorRollbackFailed(&'a DbError),
    /// Releasing a read snapshot failed: the callback's result is returned, and this error is
    /// logged, nowhere else.
    ReadSnapshotReleaseFailed(&'a DbError),
}

impl BoundaryEnd<'_> {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::CallbackErrorRolledBack => "callback_error_rolled_back",
            Self::ReadSnapshotReleased => "read_snapshot_released",
            Self::BeginError => "begin_error",
            Self::CommitErrorRolledBack => "commit_error_rolled_back",
            Self::CommitErrorOutcomeUnknown => "commit_error_outcome_unknown",
            Self::CallbackErrorRollbackFailed(_) => "callback_error_rollback_failed",
            Self::ReadSnapshotReleaseFailed(_) => "read_snapshot_release_failed",
        }
    }
}

/// A failure run of boundary futures dropped before completing: the first dropped future of a
/// run logs WARN, repeats log DEBUG, and the next boundary that finishes ends the run (INFO).
static DROPPED_BOUNDARY: FailureEdge = FailureEdge::new();

/// Per-future stage timing; captures no SQL, connection URL, or callback error text.
struct TransactionObservation {
    /// 1-based, counting the attempts of a retried boundary.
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
            elapsed_ms = duration_to_u64_millis_saturating(self.phase_started.elapsed()),
            "transaction phase finished"
        );
        self.phase = phase;
        self.phase_started = std::time::Instant::now();
        aster_forge_logging::trace!(attempt = self.attempt, phase, "transaction phase started");
    }
    /// Logs how the boundary ended: TRACE when it did what was asked, DEBUG when it returns a
    /// failure (the caller decides what to log), WARN for a failure it swallows.
    fn finish(&mut self, end: BoundaryEnd<'_>) {
        self.finished = true;
        if DROPPED_BOUNDARY.recovered() == Recovery::RunEnded {
            aster_forge_logging::info!("transaction boundary completed after a dropped future");
        }
        let attempt = self.attempt;
        let phase = self.phase;
        let outcome = end.as_str();
        // Inside the macros, so a disabled level reads no clock.
        let elapsed = || duration_to_u64_millis_saturating(self.started.elapsed());
        match end {
            BoundaryEnd::Committed
            | BoundaryEnd::CallbackErrorRolledBack
            | BoundaryEnd::ReadSnapshotReleased => aster_forge_logging::trace!(
                attempt,
                phase,
                phase_ms = duration_to_u64_millis_saturating(self.phase_started.elapsed()),
                elapsed_ms = elapsed(),
                outcome,
                "transaction finished"
            ),
            BoundaryEnd::BeginError
            | BoundaryEnd::CommitErrorRolledBack
            | BoundaryEnd::CommitErrorOutcomeUnknown => aster_forge_logging::debug!(
                attempt,
                phase,
                elapsed_ms = elapsed(),
                outcome,
                "transaction boundary failed"
            ),
            BoundaryEnd::CallbackErrorRollbackFailed(error)
            | BoundaryEnd::ReadSnapshotReleaseFailed(error) => {
                let rollback_error: &dyn std::error::Error = error;
                aster_forge_logging::warn!(
                    attempt,
                    phase,
                    elapsed_ms = elapsed(),
                    outcome,
                    rollback_error,
                    "transaction rollback failed"
                );
            }
        }
    }
}

impl Drop for TransactionObservation {
    fn drop(&mut self) {
        // A dropped boundary future is a caller bug. Like any cause that can repeat per call,
        // its warning is edge-triggered across the process: the first dropped future of a run
        // logs WARN, repeats log DEBUG, and the next boundary that finishes ends the run.
        if !self.finished {
            let elapsed_ms = duration_to_u64_millis_saturating(self.started.elapsed());
            match DROPPED_BOUNDARY.failed() {
                FailureRun::Started => aster_forge_logging::warn!(
                    attempt = self.attempt,
                    phase = self.phase,
                    elapsed_ms,
                    outcome = "dropped_outcome_unknown",
                    "transaction future dropped before boundary completion"
                ),
                FailureRun::Continued => aster_forge_logging::debug!(
                    attempt = self.attempt,
                    phase = self.phase,
                    elapsed_ms,
                    outcome = "dropped_outcome_unknown",
                    "transaction future dropped before boundary completion"
                ),
            }
        }
    }
}

/// Begins and returns a write transaction that the caller ends with [`commit`] or [`rollback`]:
/// the escape hatch for a transaction that outlives one callback. Prefer a boundary
/// ([`with_transaction`] and its siblings), which ends the transaction on every path.
///
/// This centralizes the begin error mapping, and on `SQLite` it starts the transaction with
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
/// On a connection it is cancellation-safe: when this future is dropped, the transaction it was
/// beginning is rolled back. A savepoint belongs to its outer transaction: when a nested begin
/// fails, return its error from the outer callback, and cancel only the whole outer boundary,
/// never a nested begin alone. On `MySQL`, a begin dropped while it waits for a pool connection stays in the
/// pool's queue until it gets one, and gives it back, or the pool's acquire timeout ends it.
///
/// `PostgreSQL` and `MySQL` ignore the `SQLite` mode. On both, a top-level write transaction runs
/// at `READ COMMITTED` (#799), set explicitly whatever the server's or a role's default: every
/// statement, a plain `SELECT` included, reads the latest committed rows, so a read that follows
/// a lock sees what the lock's last holder committed, whatever the transaction read before.
/// Product SQL inside these transactions runs at that level too. The setting is one statement
/// more per write transaction (`MySQL` sends `SET TRANSACTION` before `BEGIN`, `PostgreSQL` after
/// it), one more round trip. With binary logging on, `MySQL` refuses writes at that level under
/// `binlog_format=STATEMENT`; opening the database refuses such a server
/// ([`crate::ServerProblem::StatementBinlog`]). On an existing transaction it begins a savepoint,
/// as before; the mode and the level apply only to the top-level BEGIN.
///
/// # Errors
///
/// Returns an error when transaction setup, execution, or finalization fails. On `SQLite` a
/// writer lock that stays held for the whole busy timeout fails here as
/// [`crate::DatabaseErrorKind::LockTimeout`].
pub async fn begin_write<C: BeginTransaction>(db: &C) -> Result<C::Transaction> {
    db.begin_transaction(db.write_options())
        .await
        .map_err(|error| driver_error(DriverStage::Begin, error))
}

/// Commits a transaction and maps errors consistently.
///
/// # Errors
///
/// Returns [`DbError::CommitOutcomeUnknown`] when the commit failed without
/// evidence that the server rolled back (it may have committed), and a
/// classified database error when the failure is known to have rolled back:
/// a deadlock or serialization failure, and, on `PostgreSQL` and `SQLite`, an
/// integrity constraint checked at `COMMIT` (a deferred key, #575). On
/// `PostgreSQL` any error the server answers to `COMMIT` means it did not
/// commit; only a lost connection (no answer) leaves the outcome unknown, so
/// never count `ConnectionLost` as a rollback.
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
    let backend = txn.get_database_backend();
    #[expect(
        clippy::disallowed_methods,
        reason = "the commit primitive that classifies the outcome for every caller"
    )]
    txn.commit()
        .await
        .map_err(|error| commit_error(backend, DriverError::new(DriverStage::Commit, error)))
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

/// Only a commit failure whose kind proves the transaction did not commit
/// ([`commit_outcome_known_rolled_back`]) is a plain driver error; anything
/// else may have committed.
fn commit_error(backend: sea_orm::DatabaseBackend, error: DriverError) -> DbError {
    if commit_outcome_known_rolled_back(backend, error.kind()) {
        DbError::Driver(error)
    } else {
        DbError::CommitOutcomeUnknown(error)
    }
}

/// Rolls back a transaction from [`begin_write`], mapping the failure to a [`DbError`] at
/// [`DriverStage::Rollback`].
///
/// # Errors
///
/// The rollback's driver error.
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

/// Why a failed transaction attempt is not run again, the `reason` log field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RetryRefusal {
    /// The commit may have succeeded: replaying could apply the work twice.
    CommitOutcomeUnknown,
    /// Every retry of the budget ran.
    BudgetSpent,
    /// The product's predicate does not select the error.
    NotRetryable,
}

impl RetryRefusal {
    const fn as_str(self) -> &'static str {
        match self {
            Self::CommitOutcomeUnknown => "commit_outcome_unknown",
            Self::BudgetSpent => "budget_spent",
            Self::NotRetryable => "not_retryable",
        }
    }
}

/// Whether failed attempt `attempt` (1-based) may run again: never after an unknown commit
/// outcome, only within the budget, and only for errors the product selects. `retryable` (the
/// product predicate) is consulted only when the first two allow a retry.
fn retry_refusal(
    outcome: TransactionOutcome,
    attempt: u32,
    max_retries: u32,
    retryable: impl FnOnce() -> bool,
) -> Option<RetryRefusal> {
    if matches!(outcome, TransactionOutcome::CommitOutcomeUnknown) {
        Some(RetryRefusal::CommitOutcomeUnknown)
    } else if attempt > max_retries {
        Some(RetryRefusal::BudgetSpent)
    } else if retryable() {
        None
    } else {
        Some(RetryRefusal::NotRetryable)
    }
}

/// Decides whether failed attempt `attempt` (1-based) runs again and logs the decision at DEBUG
/// (the last error is returned, so it is not logged): the delay before the next attempt, or
/// `None` to return the error.
fn retry_decision(
    config: &crate::retry::RetryConfig,
    attempt: u32,
    outcome: TransactionOutcome,
    retryable: impl FnOnce() -> bool,
) -> Option<Duration> {
    let max_attempts = config.max_retries.saturating_add(1);
    if let Some(refusal) = retry_refusal(outcome, attempt, config.max_retries, retryable) {
        aster_forge_logging::debug!(
            attempt,
            max_attempts,
            outcome = outcome.as_str(),
            reason = refusal.as_str(),
            "transaction not retried"
        );
        return None;
    }
    let delay = crate::retry::calculate_delay(config, attempt.saturating_sub(1));
    aster_forge_logging::debug!(
        attempt,
        max_attempts,
        delay_ms = duration_to_u64_millis_saturating(delay),
        outcome = outcome.as_str(),
        "retrying transaction"
    );
    Some(delay)
}

/// Whether a `COMMIT` that failed with `kind` on `backend` is known not to have committed.
///
/// - A deadlock or a serialization failure: the server rolled the transaction back, on every
///   backend.
/// - An integrity constraint checked at `COMMIT` (a `DEFERRABLE INITIALLY DEFERRED` key or
///   unique constraint, #575):
///   - `PostgreSQL` rolls the transaction back when its `COMMIT` fails;
///   - `SQLite` keeps it open (only a deferred foreign key can fail there), and the failed
///     transaction's drop queues its `ROLLBACK` on the connection ahead of any later statement,
///     so it never commits;
///   - `MySQL` has no deferred constraints, so its `COMMIT` never fails this way; should one,
///     nothing proves the outcome, and it stays unknown.
///
/// Anything else, a lost connection above all, may have committed.
fn commit_outcome_known_rolled_back(
    backend: sea_orm::DatabaseBackend,
    kind: Option<crate::DatabaseErrorKind>,
) -> bool {
    match kind {
        Some(
            crate::DatabaseErrorKind::Deadlock | crate::DatabaseErrorKind::SerializationFailure,
        ) => true,
        Some(kind) if kind.is_integrity_constraint() => matches!(
            backend,
            sea_orm::DatabaseBackend::Postgres | sea_orm::DatabaseBackend::Sqlite
        ),
        _ => false,
    }
}

/// Runs `operation` in one write transaction: commits when it returns `Ok`, rolls back when it
/// returns `Err`, and returns a deadlock as the error without running it again. Writes default to
/// [`with_transaction_retrying`] with
/// [`RetryConfig::deadlock()`](crate::retry::RetryConfig::deadlock) (see the [module
/// documentation](self)); this is for work that must not run twice or that only reads. With work
/// outside the database use [`with_transaction_effects`]. Called on a transaction instead of a
/// connection, it opens a savepoint inside it.
///
/// `db` decides what the callback receives ([`TransactionSource`]): a connection gives
/// `&DatabaseTransaction`.
///
/// The callback may return a product-specific error type. Forge-created transaction boundary
/// errors are converted through `E: From<DbError>`, while callback errors are preserved unchanged.
///
/// # Errors
///
/// Returns an error when transaction setup, execution, or finalization fails.
#[track_caller]
#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the source, the callback, its future, `T` and `E` are, which the caller chooses"
)]
pub fn with_transaction<S, F, T, E>(
    db: &S,
    operation: F,
) -> impl Future<Output = std::result::Result<T, E>>
where
    S: TransactionSource<Connection: BeginTransaction>,
    F: for<'txn> AsyncFnOnce(S::Handle<'txn>) -> std::result::Result<T, E>,
    E: From<DbError>,
{
    let span = boundary_span(BoundaryKind::Transaction, Location::caller());
    async move { run_transaction(db, 1, operation).await.0 }.instrument(span)
}

#[derive(Clone, Copy)]
enum BoundaryKind {
    Transaction,
    Retry,
    ReadSnapshot,
}

/// The DEBUG span of one boundary: at INFO, every transaction would pay for its id and fields.
fn boundary_span(kind: BoundaryKind, location: &'static Location<'static>) -> Span {
    match kind {
        BoundaryKind::Transaction => aster_forge_logging::span!(
            DEBUG,
            "db_transaction",
            transaction_id = %uuid::Uuid::new_v4(),
            caller_file = location.file(),
            caller_line = location.line()
        ),
        BoundaryKind::Retry => aster_forge_logging::span!(
            DEBUG,
            "db_transaction_retry",
            transaction_id = %uuid::Uuid::new_v4(),
            caller_file = location.file(),
            caller_line = location.line()
        ),
        BoundaryKind::ReadSnapshot => aster_forge_logging::span!(
            DEBUG,
            "db_read_snapshot",
            transaction_id = %uuid::Uuid::new_v4(),
            caller_file = location.file(),
            caller_line = location.line()
        ),
    }
}

/// Runs one begin -> callback -> commit/rollback boundary and reports how it ended.
///
/// `attempt` (1-based) only labels the diagnostics of a retried boundary.
#[expect(
    clippy::future_not_send,
    reason = "generic: the future is `Send` when the source, the callback, its future, `T` and `E` are, which the caller chooses"
)]
async fn run_transaction<S, F, T, E>(
    db: &S,
    attempt: u32,
    operation: F,
) -> (std::result::Result<T, E>, TransactionOutcome)
where
    S: TransactionSource<Connection: BeginTransaction>,
    F: for<'txn> AsyncFnOnce(S::Handle<'txn>) -> std::result::Result<T, E>,
    E: From<DbError>,
{
    match OpenBoundary::begin(db.connection(), attempt).await {
        Ok(boundary) => {
            let result = operation(boundary.open::<S>()).await;
            boundary.end(result).await
        }
        Err(error) => (Err(E::from(error)), TransactionOutcome::RolledBack),
    }
}

/// A begun boundary: every runner begins and ends through it, with its callback in between.
struct OpenBoundary<C: BeginTransaction> {
    txn: C::Transaction,
    observation: TransactionObservation,
}

impl<C: BeginTransaction> OpenBoundary<C> {
    async fn begin(db: &C, attempt: u32) -> Result<Self> {
        let mut observation = TransactionObservation::new(attempt);
        match begin_write(db).await {
            Ok(txn) => {
                observation.phase("callback");
                Ok(Self { txn, observation })
            }
            Err(error) => {
                observation.finish(BoundaryEnd::BeginError);
                Err(error)
            }
        }
    }

    /// The callback's handle of the transaction. Called once, before the callback.
    fn open<S: TransactionSource<Connection = C>>(&self) -> S::Handle<'_> {
        S::open(Fresh::new(&self.txn))
    }

    /// Commits after `Ok` and rolls back after `Err`, and reports how the boundary ended.
    ///
    /// The future holds `result` once, as it was passed, and hands it back untouched, or the
    /// commit's error in its place (#836): an `async fn` keeps its argument and a moved copy of it
    /// on some toolchains, and binding the `Ok` value would add another copy beside the commit's
    /// future. Every future that nests a transaction carries them.
    fn end<T, E: From<DbError>>(
        self,
        result: std::result::Result<T, E>,
    ) -> impl Future<Output = (std::result::Result<T, E>, TransactionOutcome)> {
        let Self {
            txn,
            mut observation,
        } = self;
        async move {
            if result.is_ok() {
                observation.phase("commit");
                match commit(txn).await {
                    Ok(()) => {
                        observation.finish(BoundaryEnd::Committed);
                        (result, TransactionOutcome::Committed)
                    }
                    Err(error) => {
                        let outcome = if error.kind() == crate::DbErrorKind::OutcomeUnknown {
                            observation.finish(BoundaryEnd::CommitErrorOutcomeUnknown);
                            TransactionOutcome::CommitOutcomeUnknown
                        } else {
                            observation.finish(BoundaryEnd::CommitErrorRolledBack);
                            TransactionOutcome::RolledBack
                        };
                        (Err(E::from(error)), outcome)
                    }
                }
            } else {
                observation.phase("rollback");
                match rollback(txn).await {
                    Ok(()) => observation.finish(BoundaryEnd::CallbackErrorRolledBack),
                    Err(rollback_error) => {
                        observation
                            .finish(BoundaryEnd::CallbackErrorRollbackFailed(&rollback_error));
                    }
                }
                (result, TransactionOutcome::RolledBack)
            }
        }
    }
}

// They open SQLite databases.
#[cfg(all(test, feature = "sqlite"))]
mod tests;
