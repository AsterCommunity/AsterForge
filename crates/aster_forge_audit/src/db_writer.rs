//! Explicitly owned, buffered audit persistence over [`AuditLogStore`].

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use aster_forge_db::{DatabaseErrorKind, DbError, DriverCode, DriverStage};
use aster_forge_runtime::{
    BufferFlushError, BufferStopReport, BufferedBatchConfig, BufferedWriterEvent,
    BufferedWriterSnapshot, BufferedWriterState, ManagedBatchWriter, OverflowPolicy, PhaseError,
    RecordAdmission, RecordError, RuntimeComponentBundle, RuntimeComponentBundleRegistration,
    RuntimeComponentKind, RuntimeComponentRegistry, StartupPhaseFailurePolicy, WriteFailure,
    WriteFailureClass, runtime_component,
};
use tokio::sync::mpsc;
use tokio::time::Instant;

use aster_forge_utils::time::TimestampProblem;

use crate::{
    AUDIT_LOGS_COMPONENT, AUDIT_MANAGER_COMPONENT, AUDIT_MANAGER_FLUSH_SHUTDOWN_PHASE,
    AuditLogCreate, AuditLogField, AuditLogFieldProblem, AuditLogStore, AuditLogStoreError,
    AuditRecord,
};

/// Why [`AuditWriter::record`] did not accept a record.
///
/// Carries no record contents, so logging it (`Debug` or `Display`) never leaks audit details;
/// the rejected record is dropped. Products map the variants to their own logs or metrics.
///
/// `Debug` and `Display` show only the failure class of [`Self::DirectFailed`]: database error
/// text can echo row values (a unique-constraint violation quotes the duplicate key). The original
/// failure stays reachable through the variant: `WriteFailureCause::Persistence` holds the
/// original [`AuditLogStoreError`], any of its variants (an [`AuditLogStoreError::IdempotencyConflict`]
/// included); only [`AuditLogStoreError::Database`] carries a `DbError`. [`Self::Invalid`] names
/// the field and the rule, never the value.
pub enum AuditRecordError {
    /// The record failed validation and was never admitted.
    Invalid {
        /// The refused value.
        field: AuditLogField,
        /// Why it was refused.
        problem: AuditLogFieldProblem,
    },
    /// The store's clock, read to date the record, gives a time no backend stores
    /// (a `Clock` reading: before the Unix epoch, after
    /// [`aster_forge_utils::time::LATEST_STORABLE`], or inside a leap second, a
    /// [`TimeSource`](aster_forge_utils::time::TimeSource) that breaks its contract). The record was not
    /// admitted.
    Clock(TimestampProblem),
    /// The writer has not started or is draining.
    NotRunning,
    /// The queue and the direct-write lane are full.
    Full,
    /// The record was accepted for a direct write, whose first attempt failed. The writer keeps
    /// it unconfirmed and, unless the class is final, retries it in the background; writing the same request (same key) another way is
    /// safe while its stored row exists. The failure keeps the original [`AuditLogStoreError`]
    /// (`WriteFailureCause::Persistence`), which is a `DbError` only for
    /// [`AuditLogStoreError::Database`].
    DirectFailed(WriteFailure<AuditLogStoreError>),
}

impl AuditRecordError {
    /// Maps a runtime admission failure, dropping the rejected record.
    fn from_rejection(error: RecordError<AuditRecord, AuditLogStoreError>) -> Self {
        match error {
            RecordError::Invalid {
                error: AuditLogStoreError::InvalidEntry { field, problem },
                ..
            } => Self::Invalid { field, problem },
            // The batch writer validates nothing itself (`record` validates before admission), so
            // a database error here can only describe a failed write.
            RecordError::Invalid {
                error:
                    error @ (AuditLogStoreError::Database(_)
                    | AuditLogStoreError::IdempotencyConflict
                    | AuditLogStoreError::Clock(_)
                    | AuditLogStoreError::AfterInsert(_)),
                ..
            } => Self::DirectFailed(classify_failure(error)),
            RecordError::NotRunning(_) => Self::NotRunning,
            RecordError::Full(_) => Self::Full,
            RecordError::DirectFailed(failure) => Self::DirectFailed(failure),
        }
    }
}

impl std::fmt::Debug for AuditRecordError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid { field, problem } => formatter
                .debug_struct("Invalid")
                .field("field", field)
                .field("problem", problem)
                .finish(),
            Self::Clock(problem) => formatter.debug_tuple("Clock").field(problem).finish(),
            Self::NotRunning => formatter.write_str("NotRunning"),
            Self::Full => formatter.write_str("Full"),
            Self::DirectFailed(failure) => formatter
                .debug_struct("DirectFailed")
                .field("class", &failure.class)
                .finish_non_exhaustive(),
        }
    }
}

impl std::fmt::Display for AuditRecordError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid { field, problem } => {
                write!(
                    formatter,
                    "audit record rejected as invalid: {field} {problem}"
                )
            }
            Self::Clock(_) => formatter
                .write_str("audit record rejected: the store clock read an unstorable time"),
            Self::NotRunning => formatter.write_str("audit writer is not running"),
            Self::Full => formatter.write_str("audit writer is full"),
            Self::DirectFailed(failure) => write!(
                formatter,
                "audit record direct write failed ({:?})",
                failure.class
            ),
        }
    }
}

impl std::error::Error for AuditRecordError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Clock(problem) => Some(problem),
            Self::Invalid { .. } | Self::NotRunning | Self::Full | Self::DirectFailed(_) => None,
        }
    }
}

/// Default queue capacity; an additional single overflow record can be pending.
pub const DEFAULT_AUDIT_LOG_QUEUE_CAPACITY: usize = 4096;
/// Default immediate-flush threshold.
pub const DEFAULT_AUDIT_LOG_BATCH_SIZE: usize = 100;
/// Default partial-batch delay.
pub const DEFAULT_AUDIT_LOG_DELAYED_FLUSH_AFTER: Duration = Duration::from_secs(1);
/// Explicit writer startup phase, before product lifecycle audit hooks.
pub const AUDIT_WRITER_START_PHASE: &str = "audit_writer_start";

/// Product-neutral audit buffering configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditLogBufferConfig {
    /// Maximum unacknowledged queued records, including an in-flight batch; zero becomes one.
    pub queue_capacity: usize,
    /// Immediate-flush threshold and maximum transaction chunk size; zero becomes one.
    pub batch_size: usize,
    /// Maximum wait from first queued record before a partial batch is attempted.
    pub delayed_flush_after: Duration,
}

impl AuditLogBufferConfig {
    /// Creates bounded audit buffering settings.
    #[must_use]
    pub const fn new(
        queue_capacity: usize,
        batch_size: usize,
        delayed_flush_after: Duration,
    ) -> Self {
        Self {
            queue_capacity,
            batch_size,
            delayed_flush_after,
        }
    }
}

impl Default for AuditLogBufferConfig {
    fn default() -> Self {
        Self::new(
            DEFAULT_AUDIT_LOG_QUEUE_CAPACITY,
            DEFAULT_AUDIT_LOG_BATCH_SIZE,
            DEFAULT_AUDIT_LOG_DELAYED_FLUSH_AFTER,
        )
    }
}

/// Caller-owned audit writer. Construction starts no workers, timers, or database operations.
///
/// Queued admission acknowledges memory only. Mandatory audit should use
/// [`AuditLogStore::create_in`] in the business transaction, or explicitly await `flush` and map
/// failures at the product boundary.
///
/// The writer rides out database failures itself ([`ManagedBatchWriter`] has the backoff): an
/// unreachable or read-only database server or a lock conflict is retried until it ends, a connection or `COMMIT`
/// answer lost during a batch up to its tenth failure. Replaying an unknown commit is safe here
/// because every record carries its idempotency key: rows it stored are found, not written twice,
/// while they exist. If retention ([`AuditLogStore::delete_expired`]) purged one before the retry,
/// the retry stores it again with its original time, and the next pass removes it.
///
/// What is not retried (a record the database rejects, a batch given up, a write interrupted by
/// `stop`) blocks its lane and remains available through `unconfirmed`. A product reconciles by
/// writing the unconfirmed records again through [`AuditLogStore::create_many`] (in chunks within
/// the backend's bind-parameter limit, keeping the chunks written before a failure), which is safe
/// for the same reason (see [`Self::unconfirmed`]). Stop/join this writer before closing the
/// database.
///
/// Two unconfirmed records with one key and different content make the replay an
/// [`AuditLogStoreError::IdempotencyConflict`] that refuses the whole batch before any write,
/// the other records included. Before a replay the product separates such requests, keeps them
/// for manual review and replays the rest; a conflict-free replay is written in chunks and keeps
/// the chunks written before a failure. Nothing is lost meanwhile: the records stay in the writer
/// and in the [`crate::preserve_unconfirmed`] file.
pub struct AuditWriter {
    writer: ManagedBatchWriter<AuditRecord, AuditLogStoreError>,
    /// Dates each record when it is accepted, with the store's clock.
    store: AuditLogStore,
}

impl AuditWriter {
    /// Uses default bounds and a bounded direct-overflow lane.
    #[must_use]
    pub fn new(store: AuditLogStore) -> Self {
        Self::with_config(
            store,
            AuditLogBufferConfig::default(),
            OverflowPolicy::DirectWrite,
            None,
        )
    }

    /// Configures overflow and optional bounded event delivery. Observer code is never invoked
    /// by this writer; a slow, panicking, or absent event consumer cannot block persistence.
    #[must_use]
    pub fn with_config(
        store: AuditLogStore,
        config: AuditLogBufferConfig,
        overflow: OverflowPolicy,
        events: Option<mpsc::Sender<BufferedWriterEvent>>,
    ) -> Self {
        let dating = store.clone();
        let writer = ManagedBatchWriter::new(
            BufferedBatchConfig::new(
                config.queue_capacity,
                config.batch_size,
                config.delayed_flush_after,
            ),
            overflow,
            events,
            move |records: Vec<AuditRecord>| {
                let store = store.clone();
                async move {
                    // One transaction per chunk makes failure atomic and exposes uncertain commit
                    // outcomes; a chunk wider than the backend's bind-parameter limit runs as
                    // several statements inside it. No retries here: the buffered writer
                    // retries by class, and a retry of the same records is idempotent.
                    crate::store::create_rows(store.connection(), &records)
                        .await
                        .map(|_| ())
                        .map_err(classify_failure)
                }
            },
        );
        Self {
            writer,
            store: dating,
        }
    }

    /// Starts the owned worker exactly once; normally called by the runtime component.
    ///
    /// # Errors
    /// Returns the current state when already started, draining, or stopped.
    pub async fn start(&self) -> Result<(), BufferedWriterState> {
        self.writer.start().await
    }
    /// Admits an audit record, dated now with the store's clock: the row keeps that time however
    /// late it is written, a replay of [`Self::unconfirmed`] included. `Queued` acknowledges
    /// memory only; `DirectPersisted` acknowledges just this overflow record. A cancelled direct
    /// waiter does not revoke accepted admission.
    ///
    /// A rejected record is dropped: the error never carries (or prints) its contents. After
    /// [`AuditRecordError::DirectFailed`] the writer still owns the record and may persist it
    /// later; writing the same request (same key) another way is safe while its stored row exists,
    /// since the store finds the entry instead of storing it twice. Callers that need such a retry
    /// clone the request before calling.
    ///
    /// # Errors
    /// [`AuditRecordError`] when the record is invalid, the store's clock reads an unstorable
    /// time, the writer is not running or full, or an accepted direct write failed (the record
    /// then stays unconfirmed in this writer).
    pub async fn record(
        &self,
        request: AuditLogCreate,
    ) -> Result<RecordAdmission, AuditRecordError> {
        if let Some((field, problem)) = request.invalid_field() {
            return Err(AuditRecordError::Invalid { field, problem });
        }
        let created_at = self.store.accepted_at().map_err(AuditRecordError::Clock)?;
        self.writer
            .record(AuditRecord::accepted(request, created_at))
            .await
            .map_err(AuditRecordError::from_rejection)
    }
    /// Atomically closes admission while keeping accepted records available for drain.
    /// Call after all product producers and the server-shutdown audit hook have finished.
    pub fn begin_drain(&self) {
        self.writer.begin_drain();
    }
    /// Awaits persistence of records accepted before this future's first poll, without closing
    /// admission. Batch and direct writes are acknowledged separately; later records and their
    /// failures do not extend this scope. An expired deadline schedules no new forced write,
    /// while an already acknowledged scope succeeds immediately, even with an expired deadline.
    /// A failure being retried is waited for until the deadline. Failed records stay in memory;
    /// cancelling this future leaves persistence owned by the worker.
    ///
    /// # Errors
    /// Returns lifecycle errors, the original classified failure once it is not retried, or
    /// deadline errors (the snapshot then holds the failure being retried, if any).
    pub async fn flush(
        &self,
        deadline: Instant,
    ) -> Result<(), BufferFlushError<AuditLogStoreError>> {
        self.writer.flush(deadline).await
    }
    /// Closes admission, attempts drain, then cancels and joins the worker before returning.
    /// Inspect remaining counts/failures before deciding product exit behavior. Repeated and
    /// concurrent calls are safe; database handles must remain open until this completes.
    pub async fn stop(&self, deadline: Instant) -> BufferStopReport<AuditLogStoreError> {
        self.writer.stop(deadline).await
    }
    /// Returns per-instance state, acknowledgment counters, the original classified failures and
    /// their scheduled retries: a failure without one blocks its lane (a health check reports it).
    #[must_use]
    pub fn snapshot(&self) -> BufferedWriterSnapshot<AuditLogStoreError> {
        self.writer.snapshot()
    }
    /// Copies unacknowledged records for product-controlled reconciliation, each with the time it
    /// was accepted. Stop the writer first for a stable recovery snapshot; these records must not
    /// be assumed absent from DB.
    ///
    /// Writing them again through [`AuditLogStore::create_many`] stores each entry once only
    /// while the row an earlier, unconfirmed attempt stored still exists: the key is checked
    /// against the table, not remembered elsewhere. A record whose row retention
    /// ([`AuditLogStore::delete_expired`]) already purged is created again by the replay, and
    /// retention removes it again on its next pass.
    ///
    /// Two records with one key and different content make the whole replay batch an
    /// [`AuditLogStoreError::IdempotencyConflict`] before any write, the other records
    /// included: separate those requests first, keep them for manual review (they stay in the
    /// [`crate::preserve_unconfirmed`] file), and replay the rest.
    #[must_use]
    pub fn unconfirmed(&self) -> Vec<AuditRecord> {
        self.writer.unconfirmed()
    }
}

/// Stops the writer, preserves any unconfirmed records, and returns the service result.
///
/// # Errors
/// Returns the original service error when drain succeeds. Incomplete drain returns an error
/// including the original service failure and the recovery path or preservation failure.
pub async fn finish_audit<T>(
    result: Result<T, io::Error>,
    writer: &AuditWriter,
    directory: &Path,
    drain_timeout: Duration,
) -> Result<T, io::Error> {
    let now = Instant::now();
    let deadline = now.checked_add(drain_timeout);
    let report = writer.stop(deadline.unwrap_or(now)).await;
    let remaining = report.snapshot.queued + report.snapshot.direct_pending;
    match crate::preserve_unconfirmed(writer, directory) {
        Ok(Some(path)) => Err(io::Error::other(format!(
            "{}; {remaining} unconfirmed audit records saved to {} for database reconciliation",
            result.err().map_or_else(
                || "audit drain incomplete".into(),
                |error| error.to_string()
            ),
            path.display(),
        ))),
        Err(error) => Err(io::Error::other(format!(
            "{}; failed to preserve {remaining} unconfirmed audit records: {error}",
            result.err().map_or_else(
                || "audit drain incomplete".into(),
                |error| error.to_string()
            ),
        ))),
        Ok(None) if deadline.is_none() && result.is_ok() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "audit drain timeout exceeds clock range",
        )),
        Ok(None) => result,
    }
}

fn classify_failure(error: AuditLogStoreError) -> WriteFailure<AuditLogStoreError> {
    // `class` and why: the writer decides retries on the class, so the reason is logged with it.
    let (class, reason) = match &error {
        AuditLogStoreError::Database(error) => classify_database(error),
        AuditLogStoreError::InvalidEntry { .. } => (WriteFailureClass::Permanent, "invalid_entry"),
        // A conflict is a product bug (one key for two entries): retrying cannot fix it.
        AuditLogStoreError::IdempotencyConflict => {
            (WriteFailureClass::Permanent, "idempotency_conflict")
        }
        // Neither reaches the writer, which writes recorded times and reads no clock.
        AuditLogStoreError::Clock(_) => (WriteFailureClass::Permanent, "clock"),
        AuditLogStoreError::AfterInsert(_) => (WriteFailureClass::Permanent, "after_insert"),
    };
    aster_forge_logging::debug!(
        class = class.as_str(),
        reason,
        error = &error as &dyn std::error::Error,
        "audit log write failure classified"
    );
    WriteFailure::new(class, error)
}

/// Only a failure the records cannot have caused is [`WriteFailureClass::Retryable`], which the
/// writer retries without end. The others it may retry are [`WriteFailureClass::Suspect`]: every
/// entry carries its idempotency key, so writing a batch again is safe even when it was committed,
/// but a record the server breaks on would break it every time.
fn classify_database(error: &DbError) -> (WriteFailureClass, &'static str) {
    match error {
        DbError::CommitOutcomeUnknown(_) => (WriteFailureClass::Suspect, "commit_outcome_unknown"),
        // The store inferred a conflict from a key that is taken and has no row. Normally another
        // transaction rolled back in between, but a trigger that drops the row looks the same.
        DbError::Inferred { kind, .. } if kind.is_transient_locking() => {
            (WriteFailureClass::Suspect, "inferred_conflict")
        }
        // Not connected, or a lock conflict.
        _ if error.is_retryable() => (WriteFailureClass::Retryable, "retryable_error"),
        // No record was sent yet.
        DbError::Driver(driver) if driver.stage() == DriverStage::Begin => {
            (WriteFailureClass::Retryable, "begin_failed")
        }
        // The server said so itself and committed nothing: `COMMIT` failures are handled above.
        DbError::Driver(driver) if driver.code().is_some_and(server_refuses_writes) => {
            (WriteFailureClass::Retryable, "server_refuses_writes")
        }
        // The session ended during the batch (a restart, a failover, a network failure): the
        // server ended it, or the socket failed, whatever its error kind.
        DbError::Driver(driver)
            if driver.kind() == Some(DatabaseErrorKind::ConnectionLost)
                || matches!(driver.code(), Some(DriverCode::Io(_))) =>
        {
            (WriteFailureClass::Suspect, "connection_lost")
        }
        _ => (WriteFailureClass::Permanent, "database_error"),
    }
}

/// Whether the server refused a statement for its own state, whatever the records: it is read-only
/// (a failover demoted it) or going away. A server configured read-only by mistake reports the same
/// codes; retrying it is harmless and ends when the operator fixes it.
fn server_refuses_writes(code: DriverCode) -> bool {
    match code {
        // read_only_sql_transaction, admin_shutdown, crash_shutdown, cannot_connect_now.
        DriverCode::SqlState(state) => {
            matches!(state.as_str(), "25006" | "57P01" | "57P02" | "57P03")
        }
        // ER_OPTION_PREVENTS_STATEMENT names the option only in its text, but `read_only` and
        // `super_read_only` are the ones that refuse the store's statements; ER_READ_ONLY_MODE.
        DriverCode::MySql(number) => matches!(number, 1290 | 1836),
        DriverCode::Sqlite(_) | DriverCode::Io(_) => false,
    }
}

/// Registers explicit writer startup and drain/stop on the existing audit graph.
///
/// Register this bundle BEFORE lifecycle audit hooks so startup can record through the writer.
/// `audit_manager` stops after `audit_logs` (and its declared shutdown dependencies); database close
/// must depend on `AUDIT_MANAGER_COMPONENT`. The timeout belongs to the writer, so the runtime
/// must not externally time out this phase before it joins its worker.
/// Drain failures are reported as failed runtime phases, independently of lifecycle-hook policy.
/// An unrepresentable timeout stops immediately and reports a configuration error after joining.
pub fn audit_writer_component(
    writer: Arc<AuditWriter>,
    drain_timeout: Duration,
) -> RuntimeComponentBundleRegistration<impl RuntimeComponentBundle> {
    runtime_component(move |registry: &mut RuntimeComponentRegistry| {
        let startup_writer = writer.clone();
        registry
            .component(AUDIT_MANAGER_COMPONENT)
            .kind(RuntimeComponentKind::Product)
            .depends_on(AUDIT_LOGS_COMPONENT)
            .startup(
                AUDIT_WRITER_START_PHASE,
                StartupPhaseFailurePolicy::Required,
                move || {
                    let writer = startup_writer.clone();
                    async move {
                        writer
                            .start()
                            .await
                            .map_err(|state| AuditWriterPhaseError::NotStartable { state })?;
                        Ok(())
                    }
                },
            )
            .shutdown(AUDIT_MANAGER_FLUSH_SHUTDOWN_PHASE, None, move || {
                let writer = writer.clone();
                async move { stop_writer(&writer, drain_timeout).await }
            });
    })
}

/// Why an audit writer runtime phase ([`audit_writer_component`]) failed.
///
/// Carries counts and failure classes only, never record contents or database text. The shutdown
/// report keeps it as the failed phase's error; reach it with `downcast_ref`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AuditWriterPhaseError {
    /// The startup phase found the writer already started or stopped.
    #[error("audit writer cannot start from state {state:?}")]
    NotStartable {
        /// Writer state when startup ran.
        state: BufferedWriterState,
    },
    /// The drain timeout does not fit the monotonic clock, so the writer stopped without
    /// draining. The worker was joined; the database dependency may close.
    #[error("audit drain timeout exceeds clock range; {remaining} records remain, worker joined")]
    DrainTimeoutOutOfRange {
        /// Records still unconfirmed after the worker stopped.
        remaining: usize,
    },
    /// Records remained unconfirmed after the drain. The worker was joined and the database
    /// dependency may close; reconcile retained records before any replay.
    #[error("audit drain incomplete; {remaining} records remain, worker joined")]
    DrainIncomplete {
        /// Records still unconfirmed after the worker stopped.
        remaining: usize,
        /// Whether the drain budget ran out.
        deadline_elapsed: bool,
        /// Class of the failure blocking the batch lane, if any.
        batch_failure: Option<WriteFailureClass>,
        /// Class of the failure blocking the overflow record, if any.
        direct_failure: Option<WriteFailureClass>,
    },
}

// The component's timeout is internal: dropping an externally timed phase could close the
// database while its worker is still alive. Even an unrepresentable deadline must stop/join.
async fn stop_writer(writer: &AuditWriter, timeout: Duration) -> Result<(), PhaseError> {
    let now = Instant::now();
    let deadline = now.checked_add(timeout);
    let report = writer.stop(deadline.unwrap_or(now)).await;
    let remaining = report.snapshot.queued + report.snapshot.direct_pending;
    if deadline.is_none() {
        return Err(AuditWriterPhaseError::DrainTimeoutOutOfRange { remaining }.into());
    }
    if remaining == 0 {
        return Ok(());
    }
    Err(AuditWriterPhaseError::DrainIncomplete {
        remaining,
        deadline_elapsed: report.deadline_elapsed,
        batch_failure: report.snapshot.batch_failure.map(|failure| failure.class),
        direct_failure: report.snapshot.direct_failure.map(|failure| failure.class),
    }
    .into())
}

/// Composes owned writer startup, product lifecycle hooks, and mandatory shutdown drain.
///
/// Unlike a manual collection of hooks, this bundle always registers writer startup first.
/// Lifecycle records keep their product-defined semantics and error policy. The shutdown record
/// is admitted after every component in `shutdown_dependencies` has shut down (for example
/// `aster_forge_mail::MAIL_OUTBOX_COMPONENT`, so mail drain finishes first; a follower with tasks
/// but no mail outbox names only its producers); the writer stops after that record. Do not also
/// register `audit_component`/`audit_manager_component`, which own the same phase.
pub fn audit_component_with_writer<T, StartFn, StartFut, ShutdownFn, ShutdownFut>(
    resources: T,
    writer: Arc<AuditWriter>,
    drain_timeout: Duration,
    shutdown_dependencies: &'static [&'static str],
    record_server_start: StartFn,
    record_server_shutdown: ShutdownFn,
) -> RuntimeComponentBundleRegistration<impl RuntimeComponentBundle>
where
    T: Clone + Send + 'static,
    StartFn: FnOnce(T) -> StartFut + Send + Sync + 'static,
    StartFut: std::future::Future<Output = Result<(), PhaseError>> + Send + 'static,
    ShutdownFn: FnOnce(T) -> ShutdownFut + Send + Sync + 'static,
    ShutdownFut: std::future::Future<Output = Result<(), PhaseError>> + Send + 'static,
{
    let owner = audit_writer_component(writer, drain_timeout);
    let start = crate::server_start_audit_component(resources.clone(), record_server_start);
    let shutdown = crate::server_shutdown_audit_component(
        resources,
        shutdown_dependencies,
        record_server_shutdown,
    );
    runtime_component(move |registry: &mut RuntimeComponentRegistry| {
        registry
            .register_bundle(owner)
            .register_bundle(start)
            .register_bundle(shutdown);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_forge_runtime::WriteFailureCause;
    use aster_forge_utils::idempotency_key::IdempotencyKey;

    fn key(value: &str) -> IdempotencyKey {
        IdempotencyKey::parse(value).expect("a valid key")
    }

    /// The store's clock errors never come from the writer's own writes, which replay recorded
    /// times and stamp nothing; if one ever did, a broken clock does not mend on a retry, so the
    /// writer would keep the batch rather than retry it.
    #[test]
    fn clock_failures_are_permanent() {
        use aster_forge_db::lock::StampError;
        use aster_forge_utils::time::TimestampProblem;

        for error in [
            AuditLogStoreError::Clock(TimestampProblem::LeapSecond),
            AuditLogStoreError::AfterInsert(StampError::RowGone),
        ] {
            assert_eq!(classify_failure(error).class, WriteFailureClass::Permanent);
        }
    }

    /// A clock refusal keeps its typed problem as the `source()`, not in the message.
    #[test]
    fn clock_refusal_keeps_its_problem_as_the_source() {
        use aster_forge_utils::time::TimestampProblem;
        use std::error::Error as _;

        let error = AuditRecordError::Clock(TimestampProblem::LeapSecond);
        assert_eq!(
            error.to_string(),
            "audit record rejected: the store clock read an unstorable time"
        );
        let source = error.source().expect("a source");
        assert_eq!(
            source.downcast_ref::<TimestampProblem>(),
            Some(&TimestampProblem::LeapSecond)
        );
        assert!(AuditRecordError::Full.source().is_none());
    }

    /// The record error stays small (Clippy's default 128-byte `result_large_err` threshold)
    /// and carries no record.
    #[test]
    fn record_error_stays_small() {
        let size = std::mem::size_of::<AuditRecordError>();
        assert!(size <= 128, "AuditRecordError is {size} bytes");
    }

    /// A direct-write failure prints only its class: the database error text, which can echo
    /// row values, stays inside the variant.
    #[test]
    fn direct_failure_formats_only_its_class() {
        let failure = WriteFailure {
            class: WriteFailureClass::Permanent,
            cause: WriteFailureCause::Persistence(std::sync::Arc::new(
                AuditLogStoreError::Database(DbError::from(sea_orm::DbErr::Custom(
                    "duplicate key value violates unique constraint: (entity_name)=(alice-secret)"
                        .to_owned(),
                ))),
            )),
        };
        let error = AuditRecordError::DirectFailed(failure);
        assert_eq!(
            format!("{error:?}"),
            "DirectFailed { class: Permanent, .. }"
        );
        assert!(!format!("{error}").contains("alice-secret"), "{error}");
        let AuditRecordError::DirectFailed(failure) = error else {
            unreachable!("constructed above");
        };
        let WriteFailureCause::Persistence(cause) = failure.cause else {
            panic!("the original failure stays reachable");
        };
        // The store error's own text hides the driver's, and so does its source (#305): only the
        // never-log accessor returns the driver text.
        assert_eq!(cause.to_string(), "the audit log database operation failed");
        let source = std::error::Error::source(&*cause).expect("the DbError as source");
        assert!(!source.to_string().contains("alice-secret"), "{source}");
        assert!(
            !format!("{source:?}").contains("alice-secret"),
            "{source:?}"
        );
        let AuditLogStoreError::Database(DbError::Driver(driver)) = &*cause else {
            panic!("expected a driver error");
        };
        assert!(driver.driver().to_string().contains("alice-secret"));
    }

    /// Validation errors name the field and the rule, never the value: each over-limit field in
    /// turn is reported exactly.
    #[test]
    fn invalid_record_errors_name_the_field_and_never_echo_values() {
        let mut record = crate::AuditLogCreate {
            idempotency_key: key("invalid-record"),
            user_id: 1,
            action: format!("secret-{}", "x".repeat(80)),
            entity_type: "user".to_owned(),
            entity_id: None,
            entity_name: Some(format!("alice-{}", "y".repeat(300))),
            details: None,
            ip_address: Some(format!("192.0.2.1-{}", "z".repeat(200))),
            user_agent: Some(format!("agent-{}", "w".repeat(2000))),
        };
        for (field, max_bytes) in [
            (AuditLogField::Action, 64),
            (AuditLogField::EntityName, 255),
            (AuditLogField::IpAddress, 128),
            (AuditLogField::UserAgent, 512),
        ] {
            let (found, problem) = record.invalid_field().expect("over the field limits");
            assert_eq!(
                (found, problem),
                (field, AuditLogFieldProblem::TooLong { max_bytes })
            );
            let error = AuditRecordError::Invalid {
                field: found,
                problem,
            };
            let shown = format!("{error} {error:?}");
            for secret in ["secret-", "alice-", "192.0.2.1", "agent-"] {
                assert!(!shown.contains(secret), "{shown}");
            }
            match field {
                AuditLogField::Action => record.action = "ok".to_owned(),
                AuditLogField::EntityName => record.entity_name = None,
                AuditLogField::IpAddress => record.ip_address = None,
                _ => record.user_agent = None,
            }
        }
        assert_eq!(record.invalid_field(), None);
    }

    /// Neither `Debug` nor `Display` can show record contents: the error has none.
    #[test]
    fn record_error_mapping_drops_the_record() {
        let request = crate::AuditLogCreate {
            idempotency_key: key("dropped-record"),
            user_id: 1,
            action: "secret_action".to_owned(),
            entity_type: "user".to_owned(),
            entity_id: None,
            entity_name: Some("alice".to_owned()),
            details: Some(r#"{"token":"s3cr3t"}"#.to_owned()),
            ip_address: Some("192.0.2.1".to_owned()),
            user_agent: None,
        };
        let record = AuditRecord::accepted(
            request,
            chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("time"),
        );
        let invalid = aster_forge_runtime::RecordError::Invalid {
            item: record.clone(),
            error: AuditLogStoreError::InvalidEntry {
                field: AuditLogField::Action,
                problem: AuditLogFieldProblem::TooLong { max_bytes: 64 },
            },
        };
        assert!(matches!(
            AuditRecordError::from_rejection(invalid),
            AuditRecordError::Invalid {
                field: AuditLogField::Action,
                problem: AuditLogFieldProblem::TooLong { max_bytes: 64 }
            }
        ));
        for rejection in [
            aster_forge_runtime::RecordError::NotRunning(record.clone()),
            aster_forge_runtime::RecordError::Full(record.clone()),
            aster_forge_runtime::RecordError::Invalid {
                item: record.clone(),
                error: AuditLogStoreError::Database(DbError::from(sea_orm::DbErr::Custom(
                    "alice".to_owned(),
                ))),
            },
        ] {
            let error = AuditRecordError::from_rejection(rejection);
            let shown = format!("{error} {error:?}");
            for secret in ["secret_action", "alice", "s3cr3t", "192.0.2.1"] {
                assert!(!shown.contains(secret), "{shown}");
            }
        }
    }

    fn classify(error: DbError) -> WriteFailureClass {
        classify_failure(AuditLogStoreError::Database(error)).class
    }

    /// The driver's socket failed with `kind` while it was at `stage`.
    fn socket_error(stage: DriverStage, kind: std::io::ErrorKind) -> aster_forge_db::DriverError {
        aster_forge_db::DriverError::new(
            stage,
            sea_orm::DbErr::Query(sea_orm::RuntimeErr::SqlxError(std::sync::Arc::new(
                sea_orm::sqlx::Error::Io(kind.into()),
            ))),
        )
    }

    /// Retried without end: only what the records cannot have caused.
    #[test]
    fn failures_before_any_record_was_sent_are_retryable() {
        assert_eq!(
            classify(DbError::from(sea_orm::DbErr::ConnectionAcquire(
                sea_orm::ConnAcquireErr::Timeout
            ))),
            WriteFailureClass::Retryable
        );
        for kind in [
            std::io::ErrorKind::UnexpectedEof,
            std::io::ErrorKind::TimedOut,
        ] {
            assert_eq!(
                classify(DbError::Driver(socket_error(DriverStage::Begin, kind))),
                WriteFailureClass::Retryable,
                "{kind:?}"
            );
        }
    }

    /// A read-only or departing server is told by its native code alone; other refusals are not.
    #[test]
    fn a_server_that_refuses_writes_is_known_by_its_code() {
        let state = |code| DriverCode::SqlState(aster_forge_db::SqlState::parse(code).unwrap());
        for code in ["25006", "57P01", "57P02", "57P03"] {
            assert!(server_refuses_writes(state(code)), "{code}");
        }
        // In an aborted transaction, query canceled, database dropped, no privilege, unique.
        for code in ["25P02", "57014", "57P04", "42501", "23505"] {
            assert!(!server_refuses_writes(state(code)), "{code}");
        }
        for number in [1290, 1836] {
            assert!(server_refuses_writes(DriverCode::MySql(number)), "{number}");
        }
        // Table access denied, duplicate entry, server shutdown (a lost connection).
        for number in [1142, 1062, 1053] {
            assert!(
                !server_refuses_writes(DriverCode::MySql(number)),
                "{number}"
            );
        }
        // SQLITE_READONLY is the file's permissions, not a failover.
        assert!(!server_refuses_writes(DriverCode::Sqlite(8)));
    }

    /// Safe to write again because of the idempotency keys, but possibly the records' own fault:
    /// a session lost during the batch, whatever the socket's error kind, a lost `COMMIT` and a
    /// conflict the store inferred.
    #[test]
    fn failures_the_records_may_have_caused_are_suspect() {
        use std::io::ErrorKind;

        for kind in [
            ErrorKind::UnexpectedEof,
            ErrorKind::TimedOut,
            ErrorKind::HostUnreachable,
        ] {
            let lost = DbError::Driver(socket_error(DriverStage::Operation, kind));
            assert!(!lost.is_retryable(), "the writer opts in, not DbError");
            assert_eq!(classify(lost), WriteFailureClass::Suspect, "{kind:?}");
            assert_eq!(
                classify(DbError::CommitOutcomeUnknown(socket_error(
                    DriverStage::Commit,
                    kind
                ))),
                WriteFailureClass::Suspect,
                "{kind:?}"
            );
        }
        assert_eq!(
            classify(DbError::Inferred {
                kind: DatabaseErrorKind::SerializationFailure,
                what: "the key disappeared",
            }),
            WriteFailureClass::Suspect
        );
    }

    /// What the database or the store rejected is never retried, and neither is an unclassified
    /// driver error (#288).
    #[test]
    fn rejected_records_are_permanent_and_keep_the_original_error() {
        for error in [
            // Message text never classifies.
            DbError::from(sea_orm::DbErr::Custom("connection lost".to_owned())),
            DbError::Inferred {
                kind: DatabaseErrorKind::UniqueConstraint,
                what: "constraint",
            },
            DbError::Inferred {
                kind: DatabaseErrorKind::ForeignKeyConstraint,
                what: "constraint",
            },
        ] {
            let shown = format!("{error:?}");
            assert_eq!(classify(error), WriteFailureClass::Permanent, "{shown}");
        }
        assert_eq!(
            classify_failure(AuditLogStoreError::InvalidEntry {
                field: AuditLogField::UserId,
                problem: AuditLogFieldProblem::Negative,
            })
            .class,
            WriteFailureClass::Permanent
        );
        // One key for two entries is a product bug: retrying cannot resolve it.
        let conflict = classify_failure(AuditLogStoreError::IdempotencyConflict);
        assert_eq!(conflict.class, WriteFailureClass::Permanent);
        let WriteFailureCause::Persistence(error) = conflict.cause else {
            panic!("original error missing")
        };
        assert!(matches!(&*error, AuditLogStoreError::IdempotencyConflict));
    }
}
