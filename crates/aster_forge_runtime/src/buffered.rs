//! Caller-owned, failure-aware buffering. Construction never starts work.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use aster_forge_logging::Instrument as _;
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

mod error;
mod log;
mod retry;
mod state;
mod worker;

pub use retry::BufferedWriterRetry;
use retry::LaneFailure;
use state::{Admitted, Direct, State};

/// Bounded in-memory buffering policy. Zero capacities normalize to one.
#[derive(Debug, Clone, Copy)]
pub struct BufferedBatchConfig {
    /// Maximum unacknowledged batch records, including the batch currently being written.
    pub queue_capacity: usize,
    /// Immediate-flush threshold and maximum records passed to a batch sink call.
    pub batch_size: usize,
    /// Maximum delay from the first queued record before attempting a partial batch.
    pub delayed_flush_after: std::time::Duration,
}

impl BufferedBatchConfig {
    /// Creates a policy; the writer normalizes zero capacity and batch size to one.
    #[must_use]
    pub const fn new(
        queue_capacity: usize,
        batch_size: usize,
        delayed_flush_after: std::time::Duration,
    ) -> Self {
        Self {
            queue_capacity,
            batch_size,
            delayed_flush_after,
        }
    }
}

/// What a failed write left behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteFailureClass {
    /// Nothing was committed. The writer writes the records again until that succeeds.
    NotCommitted,
    /// Some or all records may have committed. [`SinkReplay`] decides whether the writer writes
    /// them again.
    UnknownCommit,
}

impl WriteFailureClass {
    /// Returns the stable lowercase name logged as `class`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotCommitted => "not_committed",
            Self::UnknownCommit => "unknown_commit",
        }
    }
}

/// Whether the sink may be given records it may already have stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkReplay {
    /// Storing a record again changes nothing: the sink finds it, for example by an idempotency
    /// key. Every failure is retried, an unknown commit included, and an attempt that takes
    /// longer than a minute is dropped and retried. The dropped attempt may still commit while
    /// the retry runs.
    Idempotent,
    /// Storing a record again may duplicate it. An unknown commit, a sink panic included, blocks
    /// its lane until `stop`; attempts have no time limit.
    NotIdempotent,
}

/// Original persistence error, or a worker-side interruption with unknown outcome.
#[derive(Debug)]
pub enum WriteFailureCause<E> {
    /// The original error, including its native classification.
    Persistence(Arc<E>),
    /// The sink or worker panicked before completing outcome bookkeeping.
    Panicked,
    /// The attempt took too long and was dropped ([`SinkReplay::Idempotent`] only).
    TimedOut,
    /// The sink future was cancelled before acknowledgment.
    Cancelled,
    /// Accepted overflow was cancelled while waiting; persistence was never invoked.
    NotAttempted,
}

impl<E> WriteFailureCause<E> {
    /// Returns the stable lowercase name of the variant, logged as `cause`. It never includes
    /// the persistence error, whose type need not implement `Error`.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Persistence(_) => "persistence",
            Self::Panicked => "panicked",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::NotAttempted => "not_attempted",
        }
    }
}

impl<E> Clone for WriteFailureCause<E> {
    fn clone(&self) -> Self {
        match self {
            Self::Persistence(error) => Self::Persistence(error.clone()),
            Self::Panicked => Self::Panicked,
            Self::TimedOut => Self::TimedOut,
            Self::Cancelled => Self::Cancelled,
            Self::NotAttempted => Self::NotAttempted,
        }
    }
}

/// A failure retained alongside the unconfirmed records.
#[derive(Debug)]
pub struct WriteFailure<E> {
    /// What the write left behind.
    pub class: WriteFailureClass,
    /// Original failure cause.
    pub cause: WriteFailureCause<E>,
    /// The sink's own static name for the failure, logged as `reason`.
    pub reason: Option<&'static str>,
    /// The storage's native error code, logged as `native_code`; never message text.
    pub native_code: Option<String>,
}

impl<E> Clone for WriteFailure<E> {
    fn clone(&self) -> Self {
        Self {
            class: self.class,
            cause: self.cause.clone(),
            reason: self.reason,
            native_code: self.native_code.clone(),
        }
    }
}

impl<E> WriteFailure<E> {
    /// Classifies an error without erasing its concrete type.
    #[must_use]
    pub fn new(class: WriteFailureClass, error: E) -> Self {
        Self::without_error(class, WriteFailureCause::Persistence(Arc::new(error)))
    }

    const fn without_error(class: WriteFailureClass, cause: WriteFailureCause<E>) -> Self {
        Self {
            class,
            cause,
            reason: None,
            native_code: None,
        }
    }
}

/// Explicit admission policy when the bounded batch queue is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverflowPolicy {
    /// Reject and return ownership of the record.
    Reject,
    /// Use a separate single-record persistence lane, bounded to one outstanding record. Its
    /// caller waits for the record's first attempt at most [`DIRECT_WAIT`], however slow the
    /// storage; then [`RecordError::DirectPending`].
    DirectWrite,
}

/// Writer lifecycle. A stopped writer cannot be restarted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferedWriterState {
    /// Construction has completed without creating a worker.
    Created,
    /// Admission and background persistence are enabled.
    Running,
    /// Admission is closed; accepted records can still be persisted.
    Draining,
    /// The worker has terminated; unconfirmed records require explicit recovery.
    Stopped,
}

/// Successful admission does not imply batch durability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordAdmission {
    /// Accepted into memory only.
    Queued,
    /// Only this overflow record was acknowledged by persistence.
    DirectPersisted,
}

/// Admission failure. Rejected records are returned; accepted failed direct writes stay in memory.
#[derive(Debug)]
pub enum RecordError<T, E> {
    /// Admission is closed or startup has not completed.
    NotRunning(T),
    /// The configured queue/direct-lane bound was reached.
    Full(T),
    /// The first attempt of an accepted direct write failed. The record remains unconfirmed in
    /// the writer, which retries it in the background, except an unknown commit of a
    /// [`SinkReplay::NotIdempotent`] sink and a write the writer's stop ended.
    DirectFailed(WriteFailure<E>),
    /// The first attempt of an accepted direct write had not ended after [`DIRECT_WAIT`]: it may
    /// wait behind a slow batch, or take long itself. Nothing failed yet, so there is no
    /// [`WriteFailure`]. The writer owns the record and writes it as if its caller still waited:
    /// a failure it meets is retried and logged, as one no caller received.
    DirectPending,
}

/// How long [`ManagedBatchWriter::record`] waits for a direct write. A request that takes the
/// overflow slot is held at most this long, not for the write in flight plus its own attempt.
pub const DIRECT_WAIT: Duration = Duration::from_secs(5);

/// Flush failure; inspect the snapshot and unconfirmed records before recovery.
#[derive(Debug)]
pub enum BufferFlushError<E> {
    /// Start must be called explicitly before flushing records.
    NotStarted,
    /// The worker has stopped with records still awaiting reconciliation.
    Stopped,
    /// A retained batch or direct write failed and is not retried: the writer stopped, or the
    /// write may have committed and the sink is [`SinkReplay::NotIdempotent`].
    Write(WriteFailure<E>),
    /// The caller's deadline elapsed. No durability is implied.
    Deadline,
}

/// Low-cardinality events delivered with `try_send`; persistence never calls observer code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferedWriterEvent {
    /// A record was accepted into the batch queue.
    Queued,
    /// One overflow record was acknowledged.
    DirectPersisted,
    /// One batch was acknowledged.
    BatchPersisted,
    /// A sink failed or was interrupted.
    Failed,
    /// Admission was rejected.
    Rejected,
    /// The worker has exited.
    Stopped,
}

/// Records refused at admission since construction, by reason.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecordRefusals {
    /// [`RecordError::Full`].
    pub full: u64,
    /// [`RecordError::NotRunning`].
    pub not_running: u64,
}

/// Observable per-instance state. Alert on [`Self::oldest_pending_age`]: it grows whatever keeps
/// records from being stored.
///
/// Counts include in-flight, unacknowledged records.
#[derive(Debug)]
pub struct BufferedWriterSnapshot<E> {
    /// Current admission/worker lifecycle.
    pub state: BufferedWriterState,
    /// Unacknowledged batch records, including any in-flight chunk.
    pub queued: usize,
    /// Unacknowledged overflow records (zero or one).
    pub direct_pending: usize,
    /// Total acknowledged records across both lanes.
    pub persisted: u64,
    /// Acknowledged overflow records only; does not imply batch durability.
    pub direct_persisted: u64,
    /// Events dropped because the bounded observer channel was full or closed.
    pub observer_events_dropped: u64,
    /// How long the oldest unacknowledged record has waited since its admission.
    pub oldest_pending_age: Option<Duration>,
    /// Attempts that wrote failed records again, both lanes.
    pub retries: u64,
    /// Records refused at admission.
    pub refused: RecordRefusals,
    /// Last failure of the front chunk; originals remain in queue order.
    pub batch_failure: Option<WriteFailure<E>>,
    /// The front chunk's scheduled retry. `None` beside a `batch_failure` means the lane is
    /// blocked: its records need reconciliation after `stop`.
    pub batch_retry: Option<BufferedWriterRetry>,
    /// How long `batch_failure` and the failures before it have held the lane.
    pub batch_held_for: Option<Duration>,
    /// Records of the last failed attempt. Each failure halves the next attempt, down to one.
    pub batch_failure_records: usize,
    /// Front records some attempt may have committed, whatever the last failure says.
    pub batch_may_have_committed: usize,
    /// Last failure of the retained overflow record.
    pub direct_failure: Option<WriteFailure<E>>,
    /// The overflow record's scheduled retry, as `batch_retry`.
    pub direct_retry: Option<BufferedWriterRetry>,
    /// As `batch_held_for`.
    pub direct_held_for: Option<Duration>,
    /// Whether some attempt may have committed the overflow record.
    pub direct_commit: CommitRisk,
}

/// Whether a failed write may have committed: a sink attempt whose outcome is unknown
/// ([`WriteFailureClass::UnknownCommit`]) leaves its records possibly in the database.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CommitRisk {
    /// No attempt may have committed (or none failed).
    #[default]
    None,
    /// Some attempt may have committed, whatever the last failure says.
    MayHaveCommitted,
}

/// Whether a stop's drain ran out of its budget ([`BufferStopReport::drain`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainDeadline {
    /// The drain ended before its deadline.
    Met,
    /// The deadline passed before the drain ended.
    Elapsed,
}

/// Drain result. Once returned, the worker is joined and database dependencies may close.
#[derive(Debug)]
pub struct BufferStopReport<E> {
    /// Whether this stop caller exhausted its drain budget.
    pub drain: DrainDeadline,
    /// Final state after joining the worker; remaining records have no confirmed durability.
    pub snapshot: BufferedWriterSnapshot<E>,
}

type Sink<T, E> = dyn Fn(Vec<T>) -> Pin<Box<dyn Future<Output = Result<(), WriteFailure<E>>> + Send>>
    + Send
    + Sync;

struct Core<T, E> {
    config: BufferedBatchConfig,
    overflow: OverflowPolicy,
    replay: SinkReplay,
    state: Mutex<State<T, E>>,
    wake: Notify,
    changed: Notify,
    cancel: CancellationToken,
    sink: Box<Sink<T, E>>,
    events: Option<mpsc::Sender<BufferedWriterEvent>>,
}

impl<T, E> Core<T, E> {
    fn state(&self) -> MutexGuard<'_, State<T, E>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn event(&self, state: &mut State<T, E>, event: BufferedWriterEvent) {
        if let Some(events) = &self.events
            && events.try_send(event).is_err()
        {
            state.observer_dropped = state.observer_dropped.saturating_add(1);
            if state.observer_dropped == 1 {
                aster_forge_logging::debug!(
                    "buffered writer observer event dropped; later drops are only counted"
                );
            }
        }
    }
}

/// Explicitly started and stopped buffering with one owned worker and bounded overflow.
///
/// The sink must be cancellation-safe: interruption means an unknown commit, not a safe retry.
/// `T: Clone` permits retaining originals while an owned copy is passed to persistence.
/// Observers receive a bounded channel created by the caller; callbacks run outside persistence.
///
/// Records remain in memory until persistence acknowledges them. A sink error holds the affected
/// lane: the worker writes its records again, with backoff, until the write succeeds. Nothing is
/// set aside: a batch write does not say which record it refused. Dropping the owner
/// cancels/aborts its worker, while `stop` additionally joins it before dependencies may close.
///
/// # Failures
///
/// A failed write holds its lane: the worker writes the records again after 250 ms, doubling to
/// at most 5 s, with jitter, without end, so the writer recovers once the cause is fixed and later
/// records keep their order. Only an unknown commit of a [`SinkReplay::NotIdempotent`] sink is
/// never written again. Whatever the storage refuses for one record's content therefore holds the
/// batch lane too: validate records before admission.
///
/// Each failed batch is halved, down to one record, in case its size is the cause; eight stored
/// batches in a row double it again. A hold logs one WARN, then, once it has lasted a minute and
/// a single record failed too, an ERROR every five minutes. A sink panic is an ERROR at once.
///
/// Draining makes every retry due at once and repeats a failed write every 250 ms, so `stop` uses
/// the whole time up to its deadline while the storage fails. What is left then logs one WARN per
/// lane.
///
/// Admission keeps its bounds meanwhile: records queue up to the capacity, then follow the
/// [`OverflowPolicy`]. A direct write reports its first failure to its caller (who waits at most
/// [`DIRECT_WAIT`]) and keeps the only
/// overflow slot until a retry succeeds; meanwhile every further record is [`RecordError::Full`].
pub struct ManagedBatchWriter<T, E> {
    core: Arc<Core<T, E>>,
    worker: AsyncMutex<Option<JoinHandle<()>>>,
}

impl<T, E> Drop for ManagedBatchWriter<T, E> {
    fn drop(&mut self) {
        self.core.cancel.cancel();
        if let Some(worker) = self.worker.get_mut().take() {
            worker.abort();
        }
    }
}

impl<T: Clone + Send + 'static, E: Send + Sync + 'static> ManagedBatchWriter<T, E> {
    /// Constructs an idle owner. Call `start` from the runtime startup phase.
    #[must_use]
    pub fn new<F, Fut>(
        config: BufferedBatchConfig,
        overflow: OverflowPolicy,
        replay: SinkReplay,
        events: Option<mpsc::Sender<BufferedWriterEvent>>,
        sink: F,
    ) -> Self
    where
        F: Fn(Vec<T>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), WriteFailure<E>>> + Send + 'static,
    {
        let config = BufferedBatchConfig {
            queue_capacity: config.queue_capacity.max(1),
            batch_size: config.batch_size.max(1),
            ..config
        };
        Self {
            core: Arc::new(Core {
                config,
                overflow,
                events,
                replay,
                state: Mutex::new(State::new(config.batch_size)),
                wake: Notify::new(),
                changed: Notify::new(),
                cancel: CancellationToken::new(),
                sink: Box::new(move |items| Box::pin(sink(items))),
            }),
            worker: AsyncMutex::new(None),
        }
    }

    /// Starts exactly once. Returns the current state if startup has already been attempted.
    ///
    /// # Errors
    /// Returns the current state unless this is the first start from `Created`.
    pub async fn start(&self) -> Result<(), BufferedWriterState> {
        let mut worker = self.worker.lock().await;
        let mut state = self.core.state();
        if state.lifecycle != BufferedWriterState::Created {
            return Err(state.lifecycle);
        }
        state.lifecycle = BufferedWriterState::Running;
        *worker = Some(tokio::spawn(
            worker::supervise(self.core.clone())
                .in_current_span()
                .with_current_dispatch(),
        ));
        Ok(())
    }

    /// Admits a record or returns it when rejected. A direct write is waited for at most
    /// [`DIRECT_WAIT`]. Neither that limit nor cancelling the caller cancels its accepted record:
    /// the owned worker still persists or retains it.
    ///
    /// # Errors
    /// Rejection returns the record. A direct write that failed, or that had not ended after
    /// [`DIRECT_WAIT`], stays in the owner.
    pub async fn record(&self, item: T) -> Result<RecordAdmission, RecordError<T, E>> {
        let reply = {
            let mut state = self.core.state();
            if state.lifecycle != BufferedWriterState::Running {
                state.refused.not_running = state.refused.not_running.saturating_add(1);
                self.core.event(&mut state, BufferedWriterEvent::Rejected);
                return Err(RecordError::NotRunning(item));
            }
            if state.queue.len() < self.core.config.queue_capacity {
                state.queue.push_back(Admitted::now(item));
                self.core.event(&mut state, BufferedWriterEvent::Queued);
                self.core.wake.notify_one();
                return Ok(RecordAdmission::Queued);
            }
            if self.core.overflow == OverflowPolicy::Reject || state.direct.is_some() {
                state.refused.full = state.refused.full.saturating_add(1);
                self.core.event(&mut state, BufferedWriterEvent::Rejected);
                return Err(RecordError::Full(item));
            }
            let (send, receive) = oneshot::channel();
            state.direct = Some(Direct {
                record: Admitted::now(item),
                reply: Some(send),
                failure: None,
                commit: CommitRisk::None,
            });
            receive
        };
        self.core.wake.notify_one();
        // Giving up drops the receiver, as a cancelled caller does: the worker keeps the record.
        let Ok(answer) = tokio::time::timeout(DIRECT_WAIT, reply).await else {
            return Err(RecordError::DirectPending);
        };
        answer
            .unwrap_or_else(|_| {
                Err(WriteFailure::without_error(
                    WriteFailureClass::UnknownCommit,
                    WriteFailureCause::Cancelled,
                ))
            })
            .map_err(RecordError::DirectFailed)
    }

    /// Atomically stops admission. Accepted records remain owned and can still flush.
    pub fn begin_drain(&self) {
        let mut state = self.core.state();
        if !matches!(
            state.lifecycle,
            BufferedWriterState::Draining | BufferedWriterState::Stopped
        ) {
            state.lifecycle = BufferedWriterState::Draining;
            state.failures().for_each(|(_, failure)| failure.hurry());
        }
        self.core.wake.notify_one();
    }

    /// Flushes records admitted before this future's first poll, using a caller deadline.
    /// Later admissions cannot extend the captured scope or satisfy it through another lane.
    /// Dropping this future leaves accepted writes owned by the worker. A failed lane does not
    /// prevent draining other records in this scope, and a write that is being retried is waited
    /// for until the deadline. An expired deadline starts no new flush work.
    /// An already acknowledged scope succeeds even after the deadline. Normal threshold/timer
    /// writes and other flush callers proceed independently of this future's scope and deadline.
    ///
    /// # Errors
    /// Returns a lifecycle error, the original in-scope write failure once no retry is left, or
    /// deadline exhaustion (the snapshot then holds the failure being retried, if any).
    pub async fn flush(&self, deadline: Instant) -> Result<(), BufferFlushError<E>> {
        let (batch_target, direct_target) = {
            let state = self.core.state();
            if state.lifecycle == BufferedWriterState::Created {
                return Err(BufferFlushError::NotStarted);
            }
            (
                state.batch_watermark(),
                state
                    .direct_persisted
                    .saturating_add(u64::from(state.direct.is_some())),
            )
        };
        loop {
            let changed = self.core.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut state = self.core.state();
                let batch_pending = state.batch_persisted() < batch_target;
                let direct_pending = state.direct_persisted < direct_target;
                if !batch_pending && !direct_pending {
                    return Ok(());
                }
                let work_pending = (batch_pending && LaneFailure::proceeds(state.failure.as_ref()))
                    || (direct_pending
                        && state
                            .direct
                            .as_ref()
                            .is_some_and(|d| LaneFailure::proceeds(d.failure.as_ref())));
                if !work_pending
                    && let Some(failure) =
                        state
                            .failure
                            .as_ref()
                            .filter(|_| batch_pending)
                            .or_else(|| {
                                state
                                    .direct
                                    .as_ref()
                                    .filter(|_| direct_pending)
                                    .and_then(|d| d.failure.as_ref())
                            })
                {
                    return Err(BufferFlushError::Write(failure.failure.clone()));
                }
                if state.lifecycle == BufferedWriterState::Stopped {
                    return Err(BufferFlushError::Stopped);
                }
                // Check before scheduling too: Tokio timeout polls a ready inner future first,
                // so repeated progress notifications alone must not bypass the caller deadline.
                if Instant::now() >= deadline {
                    return Err(BufferFlushError::Deadline);
                }
                if batch_pending {
                    state.flush_through = state.flush_through.max(batch_target);
                }
            }
            self.core.wake.notify_one();
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return Err(BufferFlushError::Deadline);
            }
        }
    }

    /// Stops admission, drains until the deadline, or until only blocked lanes are left, then
    /// cancels and joins the owned worker.
    /// Repeated/concurrent calls share the same handle; cancelling a stop caller leaves the handle
    /// available for another caller. Dependencies must close only after this future returns.
    pub async fn stop(&self, deadline: Instant) -> BufferStopReport<E> {
        self.begin_drain();
        let result = self.flush(deadline).await;
        self.core.cancel.cancel();
        let mut worker = self.worker.lock().await;
        if let Some(task) = worker.as_mut()
            && let Err(error) = task.await
        {
            self.core.fail_lanes(&if error.is_panic() {
                WriteFailureCause::Panicked
            } else {
                WriteFailureCause::Cancelled
            });
            self.core.finish();
        }
        *worker = None;
        {
            let mut state = self.core.state();
            state.lifecycle = BufferedWriterState::Stopped;
        }
        BufferStopReport {
            drain: if matches!(result, Err(BufferFlushError::Deadline)) {
                DrainDeadline::Elapsed
            } else {
                DrainDeadline::Met
            },
            snapshot: self.snapshot(),
        }
    }

    /// Captures independent state and counters, without invoking observer code.
    #[must_use]
    pub fn snapshot(&self) -> BufferedWriterSnapshot<E> {
        let state = self.core.state();
        let batch = state.failure.as_ref();
        let direct = state.direct.as_ref().and_then(|d| d.failure.as_ref());
        BufferedWriterSnapshot {
            state: state.lifecycle,
            queued: state.queue.len(),
            direct_pending: usize::from(state.direct.is_some()),
            persisted: state.persisted,
            direct_persisted: state.direct_persisted,
            observer_events_dropped: state.observer_dropped,
            oldest_pending_age: state.oldest_pending().map(|at| at.elapsed()),
            retries: state.retries,
            refused: state.refused,
            batch_failure: batch.map(|lane| lane.failure.clone()),
            batch_retry: batch.and_then(|lane| lane.retry),
            batch_held_for: batch.map(|lane| lane.since.elapsed()),
            batch_failure_records: batch.map_or(0, |lane| lane.records),
            batch_may_have_committed: state.may_have_committed,
            direct_failure: direct.map(|lane| lane.failure.clone()),
            direct_retry: direct.and_then(|lane| lane.retry),
            direct_held_for: direct.map(|lane| lane.since.elapsed()),
            direct_commit: state
                .direct
                .as_ref()
                .map_or(CommitRisk::None, |direct| direct.commit),
        }
    }

    /// Copies all unacknowledged records for reconciliation; never implicitly replays them.
    /// Stop first to obtain a stable recovery snapshot.
    #[must_use]
    pub fn unconfirmed(&self) -> Vec<T> {
        let state = self.core.state();
        state
            .queue
            .iter()
            .chain(state.direct.iter().map(|direct| &direct.record))
            .map(|record| record.item.clone())
            .collect()
    }
}
