//! Explicitly owned, buffered audit persistence over [`AuditLogStore`].

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use aster_forge_db::DbError;
use aster_forge_runtime::{
    BufferFlushError, BufferStopReport, BufferedBatchConfig, BufferedWriterEvent,
    BufferedWriterSnapshot, BufferedWriterState, ManagedBatchWriter, OverflowPolicy,
    RecordAdmission, RecordError, SinkReplay, WriteFailure, WriteFailureClass,
};
use tokio::sync::mpsc;
use tokio::time::Instant;

use aster_forge_utils::time::TimestampProblem;

use crate::{
    AuditLogDraft, AuditLogField, AuditLogFieldProblem, AuditLogStore, AuditLogStoreError,
    AuditRecord,
};

mod checkpoint;
mod connection;
#[cfg(feature = "test-support")]
mod faults;

pub use checkpoint::{AuditWriterCheckpoint, AuditWriterDelta};
use connection::WriterConnection;
#[cfg(feature = "test-support")]
use faults::FaultState;
#[cfg(feature = "test-support")]
pub use faults::{AuditWriterFault, AuditWriterFaults};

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
    refused_invalid: u64,
    /// Records refused with [`AuditRecordError::Clock`].
    refused_clock: u64,
    /// Records whose free text was changed to fit ([`crate::AuditLogTruncation`]).
    pub truncated: u64,
    /// Records stored under a key of their own, because theirs belongs to a different entry.
    pub key_conflicts: u64,
}

impl AuditWriterSnapshot {
    /// Every record refused at admission, by reason, including the buffered writer's `Full` and
    /// `NotRunning` counters (the `refused` field of [`Self::writer`]): the one place a health
    /// check reads them from.
    #[must_use]
    pub const fn refusals(&self) -> AuditWriterRefusals {
        AuditWriterRefusals {
            full: self.writer.refused.full,
            not_running: self.writer.refused.not_running,
            invalid: self.refused_invalid,
            clock: self.refused_clock,
        }
    }
}

/// Records refused at admission by an [`AuditWriter`], by reason.
///
/// [`AuditWriterSnapshot::refusals`] returns the cumulative counts and
/// [`AuditWriterDelta::refused`] the change since a [`AuditWriterCheckpoint`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuditWriterRefusals {
    /// Records refused with [`AuditRecordError::Full`].
    pub full: u64,
    /// Records refused with [`AuditRecordError::NotRunning`].
    pub not_running: u64,
    /// Records refused with [`AuditRecordError::Invalid`].
    pub invalid: u64,
    /// Records refused with [`AuditRecordError::Clock`].
    pub clock: u64,
}

impl AuditWriterRefusals {
    /// Whether any record was refused.
    #[must_use]
    pub const fn any(&self) -> bool {
        self.full > 0 || self.not_running > 0 || self.invalid > 0 || self.clock > 0
    }

    /// The total number of refused records, saturating.
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.full
            .saturating_add(self.not_running)
            .saturating_add(self.invalid)
            .saturating_add(self.clock)
    }
}

/// What the writer counts itself.
struct Counters {
    /// Identifies this writer instance ([`AuditWriterCheckpoint`] belongs to it), so a checkpoint
    /// held across a rebuilt writer is not mistaken for this writer's baseline.
    id: u128,
    refused_invalid: AtomicU64,
    refused_clock: AtomicU64,
    truncated: AtomicU64,
    key_conflicts: AtomicU64,
    key_conflict_logged: Mutex<Option<Instant>>,
}

impl Counters {
    fn new() -> Self {
        Self {
            id: uuid::Uuid::new_v4().as_u128(),
            refused_invalid: AtomicU64::new(0),
            refused_clock: AtomicU64::new(0),
            truncated: AtomicU64::new(0),
            key_conflicts: AtomicU64::new(0),
            key_conflict_logged: Mutex::new(None),
        }
    }

    /// Counts a batch's key conflicts; an ERROR at the first one, then every five minutes at most.
    fn count_key_conflicts(&self, conflicts: u64) {
        const ERROR_EVERY: Duration = Duration::from_mins(5);
        if conflicts == 0 {
            return;
        }
        let total = self
            .key_conflicts
            .fetch_add(conflicts, Ordering::Relaxed)
            .saturating_add(conflicts);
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
/// (the upkeep, `AuditLogStore::upkeep`) purged one before the retry, the retry stores it again with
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
/// addition to `pool_size`** ([`DbHandles::open_dedicated`](aster_forge_db::DbHandles::open_dedicated)), so a stuck attempt never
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
    /// Edge-triggered log of admission refusals while the writer is not running: the usual
    /// cause is a producer registered before the audit component, or a record after it stopped.
    not_running: aster_forge_logging::FailureEdge,
    #[cfg(feature = "test-support")]
    faults: Arc<FaultState>,
}

impl AuditWriter {
    /// Uses default bounds and a bounded direct-overflow lane. The writer opens its own
    /// connection from the store's handles ([`AuditLogStore`] is connected with them).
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
    /// by this writer; a slow, panicking, or absent event consumer cannot block persistence. The
    /// batch size is capped at what one statement can carry on the store's server.
    #[must_use]
    pub fn with_config(
        store: AuditLogStore,
        config: AuditLogBufferConfig,
        overflow: OverflowPolicy,
        events: Option<mpsc::Sender<BufferedWriterEvent>>,
    ) -> Self {
        let rows = store.rows_per_statement();
        let connection = Arc::new(WriterConnection::new(
            store.connection().clone(),
            store.handles().clone(),
        ));
        let counters = Arc::new(Counters::new());
        #[cfg(feature = "test-support")]
        let faults = Arc::new(FaultState::default());
        let (sink_connection, sink_counters) = (connection.clone(), counters.clone());
        #[cfg(feature = "test-support")]
        let sink_faults = faults.clone();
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
                #[cfg(feature = "test-support")]
                let faults = sink_faults.clone();
                async move {
                    // Test support (#913): an armed write fault fails the attempt before the
                    // database sees it.
                    #[cfg(feature = "test-support")]
                    if let Some(failure) = faults.sink_failure() {
                        return Err(failure);
                    }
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
            not_running: aster_forge_logging::FailureEdge::new(),
            #[cfg(feature = "test-support")]
            faults,
        }
    }

    /// The fault control of this writer (feature `test-support`, #913; enable it in
    /// `[dev-dependencies]` only): a handle that arms [`AuditWriterFault::Full`],
    /// [`AuditWriterFault::NotRunning`] or a failing write on demand.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn faults(&self) -> AuditWriterFaults {
        AuditWriterFaults::new(self.faults.clone())
    }

    /// Starts the owned worker exactly once; normally called by the runtime component.
    ///
    /// # Errors
    /// Returns the current state when already started, draining, or stopped.
    pub async fn start(&self) -> Result<(), BufferedWriterState> {
        self.writer.start().await
    }
    /// Admits one audit event, dating it with the store's clock: the row keeps that time however
    /// late it is written, a replay of [`Self::unconfirmed`] included. `Queued` acknowledges
    /// memory only; `DirectPersisted` acknowledges just this overflow record. A cancelled direct
    /// waiter does not revoke accepted admission.
    ///
    /// The writer mints the event's idempotency key once, here at admission
    /// ([`aster_forge_utils::idempotency_key::IdempotencyKey::mint`]), and keeps it with the
    /// accepted [`AuditRecord`] for its own buffered retries, direct retries and recovery replay.
    /// Every `record` call is therefore a new event: calling `record` again for the same event is
    /// a second entry, not an idempotent retry. An event that must be idempotent across its
    /// product retries, or must commit with product data, uses
    /// [`crate::AuditLogStore::create_in`] with a stable event key ([`crate::AuditLogCreate`]).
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
    /// owns the record and may persist it later; do not call `record` again for it. Use
    /// [`Self::unconfirmed`] (or `flush`) to observe what the writer kept.
    ///
    /// A refusal because the writer is not running is logged at WARN once per failure run,
    /// repeats at DEBUG, and recovery at INFO. Startup phases run in registration order, so the
    /// usual cause is a producer component registered before the audit component; a record after
    /// the writer stopped is the other cause.
    ///
    /// # Errors
    /// [`AuditRecordError`] when the record is invalid, the store's clock reads an unstorable
    /// time, the writer is not running or full, or an accepted direct write failed or had not
    /// ended within five seconds (the record then stays unconfirmed in this writer).
    pub async fn record(&self, draft: AuditLogDraft) -> Result<RecordAdmission, AuditRecordError> {
        let request = draft.with_key(aster_forge_utils::idempotency_key::IdempotencyKey::mint());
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
        // Test support (#913): an armed refusal fault answers admission like the buffered writer
        // would, counted in the injected refusal counters `snapshot` adds to its own.
        #[cfg(feature = "test-support")]
        if let Some(refusal) = self.faults.refuse() {
            return Err(refusal);
        }
        let record = AuditRecord::accepted(request, created_at);
        let truncated = !record.truncated().is_empty();
        let result = self.writer.record(record).await;
        self.log_not_running(&result);
        // Full and NotRunning refuse the record before the writer takes it: nothing truncated
        // was stored or retained, so counting them would report truncations that never happened.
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

    /// Makes admission refusals while the writer is not running visible: the first is a WARN,
    /// repeats are DEBUG, and the first record accepted afterwards ends the run at INFO.
    fn log_not_running(
        &self,
        result: &Result<RecordAdmission, RecordError<AuditRecord, AuditLogStoreError>>,
    ) {
        if matches!(result, Err(RecordError::NotRunning(_))) {
            match self.not_running.failed() {
                aster_forge_logging::FailureRun::Started => {
                    aster_forge_logging::warn!(
                        "audit writer refused a record because it is not running; register the \
                         audit component before components that record audit entries at startup, \
                         and record nothing after the writer stops"
                    );
                }
                aster_forge_logging::FailureRun::Continued => {
                    aster_forge_logging::debug!(
                        "audit writer refused another record because it is not running"
                    );
                }
            }
        } else if result.is_ok()
            && self.not_running.recovered() == aster_forge_logging::Recovery::RunEnded
        {
            aster_forge_logging::info!(
                "audit writer accepted a record again after refusing records as not running"
            );
        }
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
    ///
    /// Every counter is cumulative since the writer was built; [`Self::snapshot_since`] reports
    /// how much each grew since a [`AuditWriterCheckpoint`] (#914). With the `test-support`
    /// feature, refusal faults injected through the writer's `faults()` handle count in
    /// `writer.refused.full` and `writer.refused.not_running` exactly like the buffered writer's
    /// own refusals.
    #[must_use]
    pub fn snapshot(&self) -> AuditWriterSnapshot {
        let count = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        #[cfg(feature = "test-support")]
        let writer = {
            let mut writer = self.writer.snapshot();
            let injected = self.faults.injected_refusals();
            writer.refused.full = writer.refused.full.saturating_add(injected.full);
            writer.refused.not_running = writer
                .refused
                .not_running
                .saturating_add(injected.not_running);
            writer
        };
        #[cfg(not(feature = "test-support"))]
        let writer = self.writer.snapshot();
        AuditWriterSnapshot {
            writer,
            refused_invalid: count(&self.counters.refused_invalid),
            refused_clock: count(&self.counters.refused_clock),
            truncated: count(&self.counters.truncated),
            key_conflicts: count(&self.counters.key_conflicts),
        }
    }
    /// Captures the writer's counters as a baseline for [`Self::snapshot_since`] (#914): a health
    /// check keeps one checkpoint and reads only what changed since.
    #[must_use]
    pub fn checkpoint(&self) -> AuditWriterCheckpoint {
        AuditWriterCheckpoint::new(self.counters.id, &self.snapshot())
    }
    /// Reads what changed since `checkpoint`: the growth (saturating) of each refusal counter
    /// ([`AuditWriterSnapshot::refusals`]) and of `truncated` and `key_conflicts`, with the
    /// writer's current state and lane failures ([`AuditWriterDelta`]). Each event is counted in exactly
    /// one delta: `checkpoint` advances to this read, so consecutive deltas add up to the
    /// cumulative change without the consumer diffing snapshots itself (#914).
    ///
    /// A `checkpoint` from another writer (the product rebuilt the writer) counts that writer's
    /// totals so far from zero and adopts it, instead of treating a foreign baseline as this
    /// writer's history.
    #[must_use]
    pub fn snapshot_since(&self, checkpoint: &mut AuditWriterCheckpoint) -> AuditWriterDelta {
        checkpoint.advance(self.counters.id, &self.snapshot())
    }
    /// Copies unacknowledged records for product-controlled reconciliation, each with the time it
    /// was accepted. Stop the writer first for a stable recovery snapshot; these records must not
    /// be assumed absent from DB.
    ///
    /// Writing them again through [`AuditLogStore::create_many`] stores each entry once only
    /// while the row an earlier, unconfirmed attempt stored still exists: the key is checked
    /// against the table, not remembered elsewhere. A record whose row retention
    /// (the upkeep, `AuditLogStore::upkeep`) already purged is created again by the replay, and
    /// retention removes it again on its next pass.
    #[must_use]
    pub fn unconfirmed(&self) -> Vec<AuditRecord> {
        self.writer.unconfirmed()
    }
}

/// Why [`finish_audit`] did not return the service's value. Every variant keeps the service's own
/// error, with its type, when the service failed.
///
/// `Display` is fixed text; the counts and the path are fields, never rendered into it.
#[derive(Debug, thiserror::Error)]
pub enum AuditFinishError<E: std::error::Error + 'static> {
    /// The service failed; every audit record was stored.
    #[error("the service failed")]
    Service(#[source] E),
    /// Records were still unconfirmed after the drain; they were saved to `path` for database
    /// reconciliation ([`crate::recovered`]).
    #[error("audit records were left unconfirmed and saved for reconciliation")]
    Preserved {
        /// The recovery file.
        path: PathBuf,
        /// How many records it holds.
        remaining: usize,
        /// The service's own error, if it failed too.
        #[source]
        service: Option<E>,
    },
    /// Records were still unconfirmed after the drain and could not be saved.
    #[error("audit records were left unconfirmed and could not be saved")]
    PreserveFailed {
        /// How many records were lost.
        remaining: usize,
        /// Why saving them failed.
        #[source]
        source: io::Error,
        /// The service's own error, if it failed too.
        service: Option<E>,
    },
    /// The drain timeout does not fit the monotonic clock, so the writer stopped without draining
    /// (it had nothing left to save). Only reported for a service that succeeded.
    #[error("the audit drain timeout exceeds the clock range")]
    DrainTimeoutOutOfRange,
}

/// Stops the writer, preserves any unconfirmed records in `directory`, and returns the service
/// result.
///
/// # Errors
/// [`AuditFinishError::Service`] with the service's error when the drain stored everything; the
/// other variants, holding the service's error if any, when records were left over or the timeout
/// was out of range.
pub async fn finish_audit<T, E: std::error::Error + 'static>(
    result: Result<T, E>,
    writer: &AuditWriter,
    directory: &Path,
    drain_timeout: Duration,
) -> Result<T, AuditFinishError<E>> {
    let now = Instant::now();
    let deadline = now.checked_add(drain_timeout);
    let report = writer.stop(deadline.unwrap_or(now)).await;
    let remaining = report
        .snapshot
        .queued
        .saturating_add(report.snapshot.direct_pending);
    match crate::preserve_unconfirmed(writer, directory) {
        Ok(Some(path)) => Err(AuditFinishError::Preserved {
            path,
            remaining,
            service: result.err(),
        }),
        Err(source) => Err(AuditFinishError::PreserveFailed {
            remaining,
            source,
            service: result.err(),
        }),
        Ok(None) if deadline.is_none() && result.is_ok() => {
            Err(AuditFinishError::DrainTimeoutOutOfRange)
        }
        Ok(None) => result.map_err(AuditFinishError::Service),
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
                DbError::PastDeadline { .. } | DbError::Inferred { .. } => {
                    (WriteFailureClass::NotCommitted, None)
                }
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

#[cfg(test)]
mod tests;
