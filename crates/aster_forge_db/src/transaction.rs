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

use crate::{DbError, Result, database_error_kind};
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
    .map_err(|error| database_operation_with_context(&error, "begin transaction"))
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
    txn.commit().await.map_err(|error| commit_error(&error))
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
    txn.execute_unprepared("SELECT 1").await.map(|_| ()).map_err(|error| {
        database_operation_with_context(
            &error,
            "commit transaction: an earlier failed statement aborted the transaction; rolled back",
        )
    })
}

fn commit_error(error: &sea_orm::DbErr) -> DbError {
    commit_error_from_kind(
        format!("commit transaction: {error}"),
        database_error_kind(error),
    )
}

/// Only a commit failure whose kind proves the server rolled back (deadlock,
/// serialization failure) is a plain database error; anything else may have
/// committed.
fn commit_error_from_kind(message: String, kind: Option<crate::DatabaseErrorKind>) -> DbError {
    match kind {
        Some(kind) if commit_outcome_known_rolled_back(Some(kind)) => {
            DbError::database_operation_classified(message, kind)
        }
        kind => DbError::commit_outcome_unknown(message, kind),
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
        .map_err(|error| database_operation_with_context(&error, "rollback transaction"))
}

fn database_operation_with_context(error: &DbErr, context: &str) -> DbError {
    let message = format!("{context}: {error}");
    match (error, database_error_kind(error)) {
        (DbErr::Conn(_) | DbErr::ConnectionAcquire(_), _) => DbError::database_connection(message),
        (_, Some(kind)) => DbError::database_operation_classified(message, kind),
        (_, None) => DbError::database_operation(message),
    }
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
mod tests {
    mod commit_outcome;
    mod effects;
    mod immediate;
    mod in_transaction;
    pub(crate) mod rollback_failure;
    mod snapshot;
    use super::{
        TransactionOutcome, commit_outcome_known_rolled_back, retry_attempt, rollback,
        transaction_delay, with_transaction,
    };
    use crate::{DbError, connection::DatabaseConfig};
    use rollback_failure::FAILING_ROLLBACK;
    use sea_orm::{ConnectionTrait, DatabaseConnection, Statement, TransactionTrait};
    use std::fmt;

    async fn sqlite_db() -> DatabaseConnection {
        crate::Database::connect(&DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 1,
            retry_count: 0,
        })
        .open()
        .await
        .expect("sqlite memory database should connect")
        .writer()
        .clone()
    }

    async fn count_rows(db: &DatabaseConnection) -> i64 {
        let statement = Statement::from_string(
            sea_orm::DbBackend::Sqlite,
            "SELECT COUNT(*) FROM transaction_items",
        );
        let row = db
            .query_one_raw(statement)
            .await
            .expect("count query should succeed")
            .expect("count query should return one row");
        row.try_get_by_index(0).expect("count should decode")
    }

    #[derive(Debug, PartialEq, Eq)]
    enum ProductError {
        Db(String),
        Validation(&'static str),
    }

    impl From<DbError> for ProductError {
        fn from(value: DbError) -> Self {
            Self::Db(value.to_string())
        }
    }

    impl fmt::Display for ProductError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Db(message) => formatter.write_str(message),
                Self::Validation(message) => formatter.write_str(message),
            }
        }
    }

    #[tokio::test]
    async fn with_transaction_commits_successful_callback() {
        let db = sqlite_db().await;
        db.execute_unprepared("CREATE TABLE transaction_items (id INTEGER PRIMARY KEY);")
            .await
            .expect("table should be created");

        let value = with_transaction(&db, async |txn| {
            txn.execute_unprepared("INSERT INTO transaction_items (id) VALUES (1);")
                .await
                .map_err(DbError::from)?;
            Ok::<_, DbError>("committed")
        })
        .await
        .expect("transaction should commit");

        assert_eq!(value, "committed");
        assert_eq!(count_rows(&db).await, 1);
    }

    #[tokio::test]
    async fn with_transaction_rolls_back_callback_error() {
        let db = sqlite_db().await;
        db.execute_unprepared("CREATE TABLE transaction_items (id INTEGER PRIMARY KEY);")
            .await
            .expect("table should be created");

        let error = with_transaction(&db, async |txn| {
            txn.execute_unprepared("INSERT INTO transaction_items (id) VALUES (1);")
                .await
                .map_err(DbError::from)?;
            Err::<(), _>(DbError::database_operation("forced failure"))
        })
        .await
        .expect_err("callback error should propagate");

        assert!(matches!(error, DbError::DatabaseOperation(_)));
        assert_eq!(count_rows(&db).await, 0);
    }

    #[tokio::test]
    async fn with_transaction_preserves_product_callback_errors() {
        let db = sqlite_db().await;
        db.execute_unprepared("CREATE TABLE transaction_items (id INTEGER PRIMARY KEY);")
            .await
            .expect("table should be created");

        let error = with_transaction(&db, async |txn| {
            txn.execute_unprepared("INSERT INTO transaction_items (id) VALUES (1);")
                .await
                .map_err(DbError::from)
                .map_err(ProductError::from)?;
            Err::<(), _>(ProductError::Validation("business validation failed"))
        })
        .await
        .expect_err("callback error should propagate");

        assert_eq!(
            error,
            ProductError::Validation("business validation failed")
        );
        assert_eq!(count_rows(&db).await, 0);
    }

    #[tokio::test]
    async fn with_transaction_retry_restarts_after_callback_failure() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let db = sqlite_db().await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let config = crate::retry::RetryConfig {
            max_retries: 2,
            base_delay_ms: 0,
            max_delay_ms: 0,
        };
        let result = {
            let attempts = Arc::clone(&attempts);
            super::with_transaction_retry(
                &db,
                &config,
                move |_txn| {
                    let attempts = Arc::clone(&attempts);
                    Box::pin(async move {
                        let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                        if attempt < 2 {
                            Err(DbError::database_operation("temporary failure"))
                        } else {
                            Ok::<_, DbError>("ok")
                        }
                    })
                },
                |error| matches!(error, DbError::DatabaseOperation(_)),
            )
            .await
        };

        assert_eq!(result.unwrap(), "ok");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn transaction_delay_doubles_caps_and_handles_boundaries() {
        let config = crate::retry::RetryConfig {
            max_retries: 3,
            base_delay_ms: 100,
            max_delay_ms: 250,
        };
        assert_eq!(
            transaction_delay(&config, 0),
            std::time::Duration::from_millis(100)
        );
        assert_eq!(
            transaction_delay(&config, 1),
            std::time::Duration::from_millis(200)
        );
        assert_eq!(
            transaction_delay(&config, 2),
            std::time::Duration::from_millis(250)
        );
        assert_eq!(
            transaction_delay(&config, u32::MAX),
            std::time::Duration::from_millis(250)
        );

        let zero_max = crate::retry::RetryConfig {
            max_retries: 1,
            base_delay_ms: 100,
            max_delay_ms: 0,
        };
        assert_eq!(transaction_delay(&zero_max, 0), std::time::Duration::ZERO);

        let initial_above_max = crate::retry::RetryConfig {
            max_retries: 1,
            base_delay_ms: 1_000,
            max_delay_ms: 250,
        };
        assert_eq!(
            transaction_delay(&initial_above_max, 0),
            std::time::Duration::from_millis(250)
        );
    }

    #[tokio::test]
    async fn with_transaction_retry_zero_budget_runs_callback_once() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let db = sqlite_db().await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let config = crate::retry::RetryConfig {
            max_retries: 0,
            base_delay_ms: 0,
            max_delay_ms: 0,
        };
        let error = {
            let attempts = attempts.clone();
            super::with_transaction_retry(
                &db,
                &config,
                move |_txn| {
                    let attempts = attempts.clone();
                    Box::pin(async move {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        Err::<(), _>(DbError::database_operation("temporary failure"))
                    })
                },
                |error| matches!(error, DbError::DatabaseOperation(_)),
            )
            .await
            .unwrap_err()
        };

        assert!(matches!(error, DbError::DatabaseOperation(_)));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn retry_never_replays_an_unknown_commit_and_respects_the_budget() {
        use TransactionOutcome::{CommitOutcomeUnknown, RolledBack};
        assert!(retry_attempt(RolledBack, 0, 3, || true));
        assert!(retry_attempt(RolledBack, 2, 3, || true));
        assert!(
            !retry_attempt(RolledBack, 3, 3, || true),
            "budget exhausted"
        );
        assert!(!retry_attempt(RolledBack, 0, 0, || true), "zero budget");
        assert!(!retry_attempt(RolledBack, 0, 3, || false), "not selected");
        assert!(
            !retry_attempt(CommitOutcomeUnknown, 0, 3, || true),
            "may have committed"
        );
        let consulted = std::cell::Cell::new(0);
        let predicate = || {
            consulted.set(consulted.get() + 1);
            true
        };
        assert!(!retry_attempt(RolledBack, 3, 3, predicate));
        assert!(!retry_attempt(CommitOutcomeUnknown, 0, 3, predicate));
        assert_eq!(
            consulted.get(),
            0,
            "the predicate is not consulted when no retry is possible"
        );
        assert!(commit_outcome_known_rolled_back(Some(
            crate::DatabaseErrorKind::Deadlock
        )));
        assert!(commit_outcome_known_rolled_back(Some(
            crate::DatabaseErrorKind::SerializationFailure
        )));
        assert!(!commit_outcome_known_rolled_back(Some(
            crate::DatabaseErrorKind::LockTimeout
        )));
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "builds a raw transaction to exercise the rollback helper in isolation"
    )]
    #[tokio::test]
    async fn rollback_helper_discards_pending_changes() {
        let db = sqlite_db().await;
        db.execute_unprepared("CREATE TABLE transaction_items (id INTEGER PRIMARY KEY);")
            .await
            .expect("table should be created");
        let txn = db.begin().await.expect("transaction should begin");
        txn.execute_unprepared("INSERT INTO transaction_items (id) VALUES (1);")
            .await
            .expect("insert should succeed");

        rollback(txn).await.expect("rollback should succeed");

        assert_eq!(count_rows(&db).await, 0);
    }
    #[tokio::test]
    async fn diagnostics_preserve_caller_operation_and_redact_callback_errors() {
        use aster_forge_logging::{Instrument, span};
        let db = sqlite_db().await;
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        let mut actual_line = 0;
        logs.capture_future(async {
            let parent = span!(TRACE, "product_operation", operation = "quota_claim");
            async {
                actual_line = line!() + 1;
                super::with_transaction(&db, async |_txn| Ok::<_, DbError>(()))
                    .await
                    .unwrap();
                let error = super::with_transaction(&db, async |_txn| {
                    Err::<(), _>(ProductError::Validation("secret-callback-canary"))
                })
                .await
                .unwrap_err();
                assert_eq!(error, ProductError::Validation("secret-callback-canary"));
            }
            .instrument(parent)
            .await;
        })
        .await;
        let text = logs.text();
        let expected = format!("caller_line={actual_line}");
        assert!(text.contains(&expected), "{text}");
        for field in [
            "transaction_id=",
            "operation=\"quota_claim\"",
            "phase=\"begin\"",
            "phase=\"callback\"",
            "phase=\"commit\"",
            "outcome=\"committed\"",
            "outcome=\"callback_error_rolled_back\"",
            "elapsed_seconds=",
        ] {
            assert!(text.contains(field), "missing {field}: {text}");
        }
        assert!(!text.contains("secret-callback-canary"), "{text}");
    }

    #[tokio::test]
    async fn dropping_callback_reports_phase_and_rolls_back_without_logging_error() {
        let db = sqlite_db().await;
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        logs.capture_future(async {
            let entered = tokio::sync::Notify::new();
            let mut future = Box::pin(super::with_transaction(&db, async |_txn| {
                entered.notify_one();
                std::future::pending::<()>().await;
                Ok::<_, DbError>(())
            }));
            tokio::select! {
                result = &mut future => panic!("unexpected completion: {result:?}"),
                () = entered.notified() => {}
            }
            drop(future);
        })
        .await;
        let text = logs.text();
        assert!(text.contains("phase=callback"), "{text}");
        assert!(text.contains("dropped_outcome_unknown"), "{text}");
        // Dropping must release the only SQLite connection.
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            super::with_transaction(&db, async |_txn| Ok::<_, DbError>(())),
        )
        .await
        .unwrap()
        .unwrap();
    }

    #[tokio::test]
    async fn begin_failure_records_boundary_without_raw_database_error() {
        let db = sqlite_db().await;
        db.close_by_ref().await.unwrap();
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        let result = logs
            .capture_future(async {
                super::with_transaction(&db, async |_txn| Ok::<_, DbError>(())).await
            })
            .await;
        assert!(result.is_err());
        let text = logs.text();
        assert!(text.contains("outcome=begin_error"), "{text}");
        assert!(!text.contains("Connection pool closed"), "{text}");
    }
    #[tokio::test]
    async fn deferred_constraint_commit_failure_is_not_reported_as_success() {
        let db = sqlite_db().await;
        db.execute_unprepared("PRAGMA foreign_keys = ON; CREATE TABLE parent (id INTEGER PRIMARY KEY); CREATE TABLE child (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);").await.unwrap();
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        let result = logs
            .capture_future(async {
                super::with_transaction(&db, async |txn| {
                    txn.execute_unprepared("INSERT INTO child VALUES (1, 99)")
                        .await
                        .map_err(DbError::from)?;
                    Ok::<_, DbError>(())
                })
                .await
            })
            .await;
        assert!(result.is_err());
        let text = logs.text();
        assert!(text.contains("commit_error_outcome_unknown"), "{text}");
        assert!(!text.contains("INSERT INTO"), "{text}");
        assert!(!text.contains("outcome=committed"), "{text}");
    }

    #[tokio::test]
    async fn rollback_failure_preserves_original_product_error() {
        let db = FAILING_ROLLBACK;
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        let result = logs
            .capture_future(async {
                super::with_transaction(&db, async |_txn| {
                    Err::<(), _>(ProductError::Validation("secret-callback-canary"))
                })
                .await
            })
            .await;
        assert_eq!(
            result.unwrap_err(),
            ProductError::Validation("secret-callback-canary")
        );
        let text = logs.text();
        assert!(text.contains("callback_error_rollback_failed"), "{text}");
        assert!(!text.contains("secret-callback-canary"), "{text}");
    }
    #[tokio::test]
    async fn retry_begin_failure_records_every_attempt_without_invoking_callback() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let db = sqlite_db().await;
        db.close_by_ref().await.unwrap();
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        let predicates = AtomicUsize::new(0);
        let callbacks = AtomicUsize::new(0);
        let config = crate::retry::RetryConfig {
            max_retries: 2,
            base_delay_ms: 0,
            max_delay_ms: 0,
        };
        let result = logs
            .capture_future(async {
                super::with_transaction_retry(
                    &db,
                    &config,
                    |_txn| {
                        callbacks.fetch_add(1, Ordering::SeqCst);
                        Box::pin(async { Ok::<_, DbError>(()) })
                    },
                    |_| {
                        predicates.fetch_add(1, Ordering::SeqCst);
                        true
                    },
                )
                .await
            })
            .await;
        assert!(result.is_err());
        assert_eq!(callbacks.load(Ordering::SeqCst), 0);
        assert_eq!(predicates.load(Ordering::SeqCst), 2);
        let text = logs.text();
        for attempt in 0..=2 {
            let attempt = format!("attempt={attempt}");
            let matched =
                |line: &str| line.contains(&attempt) && line.contains("outcome=begin_error");
            assert!(text.lines().any(matched), "{text}");
        }
    }

    #[tokio::test]
    async fn retry_commit_unknown_is_never_replayed_even_when_policy_accepts_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let db = sqlite_db().await;
        db.execute_unprepared("PRAGMA foreign_keys=ON; CREATE TABLE parent (id INTEGER PRIMARY KEY); CREATE TABLE child (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);").await.unwrap();
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        let callbacks = AtomicUsize::new(0);
        let config = crate::retry::RetryConfig {
            max_retries: 2,
            base_delay_ms: 0,
            max_delay_ms: 0,
        };
        let result = logs
            .capture_future(async {
                super::with_transaction_retry(
                    &db,
                    &config,
                    |txn| {
                        callbacks.fetch_add(1, Ordering::SeqCst);
                        Box::pin(async move {
                            txn.execute_unprepared("INSERT INTO child VALUES (1,99)")
                                .await
                                .map_err(DbError::from)?;
                            Ok::<_, DbError>(())
                        })
                    },
                    |_| true,
                )
                .await
            })
            .await;
        assert!(matches!(result, Err(DbError::CommitOutcomeUnknown { .. })));
        assert_eq!(callbacks.load(Ordering::SeqCst), 1);
        let text = logs.text();
        assert!(text.contains("commit_error_outcome_unknown"), "{text}");
        assert!(text.contains("attempt=0"), "{text}");
        assert!(!text.contains("INSERT INTO"), "{text}");
    }

    #[tokio::test]
    async fn retry_rollback_failure_retains_callback_error_and_attempt_identity() {
        let db = FAILING_ROLLBACK;
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        let config = crate::retry::RetryConfig {
            max_retries: 0,
            base_delay_ms: 0,
            max_delay_ms: 0,
        };
        let result = logs
            .capture_future(async {
                super::with_transaction_retry(
                    &db,
                    &config,
                    |_txn| {
                        Box::pin(async move {
                            Err::<(), _>(ProductError::Validation("secret-retry-canary"))
                        })
                    },
                    |_| false,
                )
                .await
            })
            .await;
        assert_eq!(
            result.unwrap_err(),
            ProductError::Validation("secret-retry-canary")
        );
        let text = logs.text();
        assert!(text.contains("callback_error_rollback_failed"), "{text}");
        assert!(text.contains("attempt=0"), "{text}");
        assert!(!text.contains("secret-retry-canary"), "{text}");
    }
}
