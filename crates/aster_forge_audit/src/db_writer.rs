//! Explicitly owned, buffered audit persistence over [`AuditLogStore`].

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use aster_forge_db::{DbError, DbHandles};
use aster_forge_runtime::{
    BufferFlushError, BufferStopReport, BufferedBatchConfig, BufferedWriterEvent,
    BufferedWriterSnapshot, BufferedWriterState, ManagedBatchWriter, OverflowPolicy, PhaseError,
    RecordAdmission, RecordError, RuntimeComponentBundle, RuntimeComponentBundleRegistration,
    RuntimeComponentKind, RuntimeComponentRegistry, SinkReplay, StartupPhaseFailurePolicy,
    WriteFailure, WriteFailureClass, runtime_component,
};
use tokio::sync::mpsc;
use tokio::time::Instant;

use aster_forge_utils::time::TimestampProblem;

use crate::{
    AUDIT_LOGS_COMPONENT, AUDIT_MANAGER_COMPONENT, AUDIT_MANAGER_FLUSH_SHUTDOWN_PHASE,
    AuditLogCreate, AuditLogField, AuditLogFieldProblem, AuditLogStore, AuditLogStoreError,
    AuditRecord,
};

mod connection;

use connection::WriterConnection;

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
    /// it unconfirmed and retries it in the background until it is stored or the writer stops;
    /// writing the same request (same key) another way is safe while its stored row exists. The failure keeps the original [`AuditLogStoreError`]
    /// (`WriteFailureCause::Persistence`), which is a `DbError` only for
    /// [`AuditLogStoreError::Database`].
    DirectFailed(WriteFailure<AuditLogStoreError>),
    /// The record was accepted for a direct write that had not ended after five seconds
    /// ([`aster_forge_runtime::DIRECT_WAIT`]): a slow database. Nothing failed yet. The writer
    /// keeps it and writes it in the background, as after [`Self::DirectFailed`].
    DirectPending,
}

impl AuditRecordError {
    /// Maps a runtime admission failure, dropping the rejected record.
    fn from_rejection(error: RecordError<AuditRecord, AuditLogStoreError>) -> Self {
        match error {
            RecordError::NotRunning(_) => Self::NotRunning,
            RecordError::Full(_) => Self::Full,
            RecordError::DirectFailed(failure) => Self::DirectFailed(failure),
            RecordError::DirectPending => Self::DirectPending,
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
            Self::DirectPending => formatter.write_str("DirectPending"),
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
            Self::DirectPending => {
                formatter.write_str("audit record direct write not confirmed yet")
            }
        }
    }
}

impl std::error::Error for AuditRecordError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Clock(problem) => Some(problem),
            Self::Invalid { .. }
            | Self::NotRunning
            | Self::Full
            | Self::DirectFailed(_)
            | Self::DirectPending => None,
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

/// What [`AuditWriter::snapshot`] reports. Alert on
/// [`BufferedWriterSnapshot::oldest_pending_age`], the age of the oldest record not yet stored.
#[derive(Debug)]
pub struct AuditWriterSnapshot {
    /// The lanes, their counters and failures, and the records refused because the writer was
    /// full or not running.
    pub writer: BufferedWriterSnapshot<AuditLogStoreError>,
    /// Records refused with [`AuditRecordError::Invalid`].
    pub refused_invalid: u64,
    /// Records refused with [`AuditRecordError::Clock`].
    pub refused_clock: u64,
    /// Records whose free text was changed to fit ([`crate::AuditLogTruncation`]).
    pub truncated: u64,
    /// Records stored under a key of their own, because theirs belongs to a different entry.
    pub key_conflicts: u64,
}

/// What the writer counts itself.
#[derive(Default)]
struct Counters {
    refused_invalid: AtomicU64,
    refused_clock: AtomicU64,
    truncated: AtomicU64,
    key_conflicts: AtomicU64,
    key_conflict_logged: Mutex<Option<Instant>>,
}

impl Counters {
    /// Counts a batch's key conflicts; an ERROR at the first one, then every five minutes at most.
    fn count_key_conflicts(&self, conflicts: u64) {
        const ERROR_EVERY: Duration = Duration::from_mins(5);
        if conflicts == 0 {
            return;
        }
        let total = self.key_conflicts.fetch_add(conflicts, Ordering::Relaxed) + conflicts;
        {
            let mut logged = self
                .key_conflict_logged
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if logged.is_some_and(|at| at.elapsed() < ERROR_EVERY) {
                return;
            }
            *logged = Some(Instant::now());
        }
        aster_forge_logging::error!(
            conflicts,
            total,
            "audit idempotency keys were reused for different entries; the entries are stored under derived keys"
        );
    }
}

/// Caller-owned audit writer. Construction starts no workers, timers, or database operations.
///
/// Queued admission acknowledges memory only. Mandatory audit should use
/// [`AuditLogStore::create_in`] in the business transaction, or explicitly await `flush` and map
/// failures at the product boundary.
///
/// # Failures
///
/// The writer rides out every database failure itself ([`ManagedBatchWriter`] has the backoff):
/// the records wait in memory and are written again until that succeeds, so auditing resumes once
/// the cause is fixed, without a restart. No record is set aside: admission refuses what the table
/// cannot hold, so a refused write is the database's state. A change to the table that refuses
/// particular records (a trigger, a constraint) therefore holds the batch lane until it is undone.
///
/// Writing an unknown commit again is safe because every record carries its idempotency key: rows
/// it stored are found, not written twice, while they exist. If retention
/// ([`AuditLogStore::delete_expired`]) purged one before the retry, the retry stores it again with
/// its original time, and the next pass removes it. A record whose key belongs to a different
/// entry is stored under a key derived from its key and content, counted and logged.
///
/// - **Full:** records queue up to `queue_capacity`, then go one at a time through the overflow
///   slot, then [`AuditRecordError::Full`]. The product decides whether the operation goes on
///   without its entry. What an operator needs to repair the database (signing in, health checks,
///   configuration) must not depend on it.
/// - **Memory:** the queue is bounded by count: 4,096 records (the default) with the largest
///   `details` (64 KB each) are about 270 MB.
/// - **Stop:** failed writes are repeated until the deadline, so a stop during an outage takes all
///   of it; what is left stays in [`Self::unconfirmed`] for [`crate::preserve_unconfirmed`].
/// - **Crash:** the queue is memory. A process that dies loses every record not yet stored:
///   usually the last `delayed_flush_after`, during an outage everything since it began.
///
/// On the writer's own connection a statement that waits for a lock longer than 20 seconds fails,
/// on `PostgreSQL` also one that runs longer than 30, and an attempt without an answer after a
/// minute counts as failed. A slow database therefore gets smaller batches, down to one record;
/// on `PostgreSQL` an insert of one record that always takes longer than 30 seconds never succeeds.
///
/// # Connections
///
/// On `PostgreSQL` and `MySQL` the writer uses **one connection of its own per process, in
/// addition to `pool_size`** ([`DbHandles::open_dedicated`]), so a stuck attempt never
/// occupies a connection of the product's pool. The first write opens it, so a server
/// without a free connection holds the records instead of failing the startup.
///
/// An attempt the server leaves unanswered keeps that connection, and the next one waits for it
/// instead of opening another. After five minutes the writer closes it and connects again, which
/// ends a connection whose peer vanished; each further close in a row waits twice as long, up to
/// an hour, because a server that is alive but stuck may keep the closed session until it recovers. `SQLite`, and
/// handles built by `DbHandles::single` (tests), use the store's connection.
///
/// A product reconciles unconfirmed records by writing them again through
/// [`AuditLogStore::create_many`] (in chunks, keeping the chunks written before a failure), which
/// is safe for the same reason (see [`Self::unconfirmed`]). Stop/join this writer before closing
/// the database.
pub struct AuditWriter {
    writer: ManagedBatchWriter<AuditRecord, AuditLogStoreError>,
    /// Dates each record when it is accepted, with the store's clock.
    store: AuditLogStore,
    connection: Arc<WriterConnection>,
    counters: Arc<Counters>,
}

impl AuditWriter {
    /// Uses default bounds and a bounded direct-overflow lane. `handles` are the ones `store` was
    /// connected over: the writer opens its own connection from them.
    #[must_use]
    pub fn new(store: AuditLogStore, handles: &DbHandles) -> Self {
        Self::with_config(
            store,
            handles,
            AuditLogBufferConfig::default(),
            OverflowPolicy::DirectWrite,
            None,
        )
    }

    /// Configures overflow and optional bounded event delivery. Observer code is never invoked
    /// by this writer; a slow, panicking, or absent event consumer cannot block persistence. The
    /// batch size is capped at what one statement can carry on the store's server.
    #[must_use]
    pub fn with_config(
        store: AuditLogStore,
        handles: &DbHandles,
        config: AuditLogBufferConfig,
        overflow: OverflowPolicy,
        events: Option<mpsc::Sender<BufferedWriterEvent>>,
    ) -> Self {
        let rows = store.rows_per_statement();
        let connection = Arc::new(WriterConnection::new(
            store.connection().clone(),
            handles.clone(),
        ));
        let counters = Arc::new(Counters::default());
        let (sink_connection, sink_counters) = (connection.clone(), counters.clone());
        let writer = ManagedBatchWriter::new(
            BufferedBatchConfig::new(
                config.queue_capacity,
                config.batch_size.min(rows.get()),
                config.delayed_flush_after,
            ),
            overflow,
            // Every record carries its idempotency key.
            SinkReplay::Idempotent,
            events,
            move |records: Vec<AuditRecord>| {
                let (connection, counters) = (sink_connection.clone(), sink_counters.clone());
                async move {
                    // One transaction per batch makes failure atomic and exposes uncertain commit
                    // outcomes. No retries here: the buffered writer retries.
                    let outcome = connection
                        .run(move |database, limits| async move {
                            crate::store::create_rows(&database, limits, rows, &records).await
                        })
                        .await
                        .map_err(classify_failure)?;
                    counters.count_key_conflicts(outcome.key_conflicts);
                    Ok(())
                }
            },
        );
        Self {
            writer,
            store,
            connection,
            counters,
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
    /// With a full queue and [`OverflowPolicy::DirectWrite`], the call that takes the free overflow
    /// slot waits for its own first attempt at most five seconds, then returns
    /// [`AuditRecordError::DirectPending`]. While the slot is taken, other calls return
    /// [`AuditRecordError::Full`] at once. No call holds a request longer.
    ///
    /// Only what the product controls is refused as invalid; the optional text is fitted into its
    /// columns and the entry marked ([`crate::AuditLogTruncation`]).
    ///
    /// A rejected record is dropped: the error never carries (or prints) its contents. After
    /// [`AuditRecordError::DirectFailed`] or [`AuditRecordError::DirectPending`] the writer still
    /// owns the record and may persist it later; writing the same request (same key) another way is safe while its stored row exists,
    /// since the store finds the entry instead of storing it twice. Callers that need such a retry
    /// clone the request before calling.
    ///
    /// # Errors
    /// [`AuditRecordError`] when the record is invalid, the store's clock reads an unstorable
    /// time, the writer is not running or full, or an accepted direct write failed or had not
    /// ended within five seconds (the record then stays unconfirmed in this writer).
    pub async fn record(
        &self,
        request: AuditLogCreate,
    ) -> Result<RecordAdmission, AuditRecordError> {
        if let Some((field, problem)) = request.invalid_field() {
            self.counters
                .refused_invalid
                .fetch_add(1, Ordering::Relaxed);
            return Err(AuditRecordError::Invalid { field, problem });
        }
        let created_at = self.store.accepted_at().map_err(|problem| {
            self.counters.refused_clock.fetch_add(1, Ordering::Relaxed);
            AuditRecordError::Clock(problem)
        })?;
        let record = AuditRecord::accepted(request, created_at);
        let truncated = !record.truncated().is_empty();
        let result = self.writer.record(record).await;
        if truncated
            && !matches!(
                result,
                Err(RecordError::Full(_) | RecordError::NotRunning(_))
            )
        {
            self.counters.truncated.fetch_add(1, Ordering::Relaxed);
        }
        result.map_err(AuditRecordError::from_rejection)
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
        let report = self.writer.stop(deadline).await;
        self.connection.close().await;
        report
    }
    /// Returns per-instance state, counters, the original failures and their scheduled retries.
    #[must_use]
    pub fn snapshot(&self) -> AuditWriterSnapshot {
        let count = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        AuditWriterSnapshot {
            writer: self.writer.snapshot(),
            refused_invalid: count(&self.counters.refused_invalid),
            refused_clock: count(&self.counters.refused_clock),
            truncated: count(&self.counters.truncated),
            key_conflicts: count(&self.counters.key_conflicts),
        }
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

/// Only a lost `COMMIT` answer leaves the outcome unknown: every batch is one transaction, so any
/// other failure committed nothing.
fn classify_failure(error: AuditLogStoreError) -> WriteFailure<AuditLogStoreError> {
    let (class, reason, code) = match &error {
        AuditLogStoreError::Database(error) => {
            let (class, code) = match error {
                DbError::CommitOutcomeUnknown(driver) => {
                    (WriteFailureClass::UnknownCommit, driver.code())
                }
                DbError::Driver(driver) => (WriteFailureClass::NotCommitted, driver.code()),
                _ => (WriteFailureClass::NotCommitted, None),
            };
            let reason = match (error, error.database_error_kind()) {
                // The insert skipped a row whose key no stored row holds.
                (DbError::Inferred { .. }, _) => "inferred_conflict",
                (_, Some(kind)) => kind.as_str(),
                (_, None) => "database_error",
            };
            (class, reason, code)
        }
        // None of these reaches the writer: admission validated the records, key conflicts are
        // resolved, and it writes recorded times.
        AuditLogStoreError::InvalidEntry { .. } => {
            (WriteFailureClass::NotCommitted, "invalid_entry", None)
        }
        AuditLogStoreError::IdempotencyConflict => (
            WriteFailureClass::NotCommitted,
            "idempotency_conflict",
            None,
        ),
        AuditLogStoreError::Clock(_) => (WriteFailureClass::NotCommitted, "clock", None),
        AuditLogStoreError::AfterInsert(_) => {
            (WriteFailureClass::NotCommitted, "after_insert", None)
        }
    };
    aster_forge_logging::debug!(
        class = class.as_str(),
        reason,
        error = &error as &dyn std::error::Error,
        "audit log write failure classified"
    );
    WriteFailure {
        reason: Some(reason),
        native_code: code.map(|code| code.to_string()),
        ..WriteFailure::new(class, error)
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
        /// What the batch lane's failed attempts left behind, if any failed.
        batch_failure: Option<WriteFailureClass>,
        /// What the overflow record's failed attempts left behind, if any failed.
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
        batch_failure: if report.snapshot.batch_may_have_committed > 0 {
            Some(WriteFailureClass::UnknownCommit)
        } else {
            report.snapshot.batch_failure.map(|failure| failure.class)
        },
        direct_failure: if report.snapshot.direct_may_have_committed {
            Some(WriteFailureClass::UnknownCommit)
        } else {
            report.snapshot.direct_failure.map(|failure| failure.class)
        },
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
mod tests;
