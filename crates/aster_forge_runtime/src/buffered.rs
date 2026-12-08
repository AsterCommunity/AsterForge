//! Caller-owned, failure-aware buffering. Construction never starts work.
//!
//! Records remain in memory until persistence acknowledges them. A sink error pauses the affected
//! lane: the worker retries what the sink classified as safe to write again, with backoff, and
//! leaves every other failure blocked and visible. Dropping the owner cancels/aborts its worker,
//! while `stop` additionally joins it before dependencies may close.

use std::collections::VecDeque;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};

use aster_forge_logging::{FailureEdge, Instrument as _};
use futures::FutureExt;
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

mod error;
mod log;
mod retry;

pub use retry::BufferedWriterRetry;
use retry::{LaneFailure, Turn};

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

/// Whether the writer may write the failed records again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteFailureClass {
    /// Nothing was committed and the records are not the cause (the database is unreachable, a
    /// lock was not free). The writer retries until the write succeeds or the writer drains.
    Retryable,
    /// Writing the same records again is safe, but they may themselves be the cause: the sink was
    /// reachable and then failed on them. Some or all may have committed, so only a sink whose
    /// writes are idempotent returns this. The writer retries like [`Self::Retryable`], but gives
    /// up at the tenth such failure of one write, which then blocks its lane. A write that failed
    /// this way once keeps this class when a later attempt fails as `Retryable`, or as
    /// `Permanent`, which still ends its retries.
    Suspect,
    /// Persistence rejected the records. Never retried.
    Permanent,
    /// Some or all records may have committed, and writing them again may duplicate them. Never
    /// retried; reconcile before any replay.
    UnknownCommit,
}

impl WriteFailureClass {
    /// Returns the stable lowercase name logged as `class`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Retryable => "retryable",
            Self::Suspect => "suspect",
            Self::Permanent => "permanent",
            Self::UnknownCommit => "unknown_commit",
        }
    }
}

/// Original persistence error, or a worker-side interruption with unknown outcome.
#[derive(Debug)]
pub enum WriteFailureCause<E> {
    /// The original error, including its native classification.
    Persistence(Arc<E>),
    /// The sink or worker panicked before completing outcome bookkeeping.
    Panicked,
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
            Self::Cancelled => "cancelled",
            Self::NotAttempted => "not_attempted",
        }
    }
}

/// A failure retained alongside the unconfirmed records.
#[derive(Debug)]
pub struct WriteFailure<E> {
    /// Replay eligibility.
    pub class: WriteFailureClass,
    /// Original failure cause.
    pub cause: WriteFailureCause<E>,
}

impl<E> Clone for WriteFailure<E> {
    fn clone(&self) -> Self {
        Self {
            class: self.class,
            cause: match &self.cause {
                WriteFailureCause::Persistence(error) => {
                    WriteFailureCause::Persistence(error.clone())
                }
                WriteFailureCause::Panicked => WriteFailureCause::Panicked,
                WriteFailureCause::Cancelled => WriteFailureCause::Cancelled,
                WriteFailureCause::NotAttempted => WriteFailureCause::NotAttempted,
            },
        }
    }
}

impl<E> WriteFailure<E> {
    /// Classifies an error without erasing its concrete type.
    #[must_use]
    pub fn new(class: WriteFailureClass, error: E) -> Self {
        Self {
            class,
            cause: WriteFailureCause::Persistence(Arc::new(error)),
        }
    }
}

/// Explicit admission policy when the bounded batch queue is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverflowPolicy {
    /// Reject and return ownership of the record.
    Reject,
    /// Use a separate single-record persistence lane, bounded to one outstanding record.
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
    /// A typed producer rejected a record before admitting it into shared state.
    Invalid {
        /// The rejected record.
        item: T,
        /// Rejection reason produced by the producer.
        error: E,
    },
    /// Admission is closed or startup has not completed.
    NotRunning(T),
    /// The configured queue/direct-lane bound was reached.
    Full(T),
    /// The first attempt of an accepted direct write failed. The record remains unconfirmed in
    /// the writer, which retries it in the background when its class allows.
    DirectFailed(WriteFailure<E>),
}

/// Flush failure; inspect the snapshot and unconfirmed records before recovery.
#[derive(Debug)]
pub enum BufferFlushError<E> {
    /// Start must be called explicitly before flushing records.
    NotStarted,
    /// The worker has stopped with records still awaiting reconciliation.
    Stopped,
    /// A retained batch or direct write failed and is not retried.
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

/// Observable per-instance state. Counts include in-flight, unacknowledged records.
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
    /// Last failure of the front chunk; originals remain in queue order.
    pub batch_failure: Option<WriteFailure<E>>,
    /// The front chunk's scheduled retry. `None` beside a `batch_failure` means the lane is
    /// blocked: its records need reconciliation after `stop`.
    pub batch_retry: Option<BufferedWriterRetry>,
    /// Front records affected by `batch_failure`; later queued records were not attempted.
    pub batch_failure_records: usize,
    /// Last failure of the retained overflow record.
    pub direct_failure: Option<WriteFailure<E>>,
    /// The overflow record's scheduled retry, as `batch_retry`.
    pub direct_retry: Option<BufferedWriterRetry>,
}

/// Drain result. Once returned, the worker is joined and database dependencies may close.
#[derive(Debug)]
pub struct BufferStopReport<E> {
    /// Whether this stop caller exhausted its drain budget.
    pub deadline_elapsed: bool,
    /// Final state after joining the worker; remaining records have no confirmed durability.
    pub snapshot: BufferedWriterSnapshot<E>,
}

struct Direct<T, E> {
    item: T,
    reply: Option<oneshot::Sender<Result<RecordAdmission, WriteFailure<E>>>>,
    failure: Option<LaneFailure<E>>,
}

struct State<T, E> {
    lifecycle: BufferedWriterState,
    queue: VecDeque<T>,
    oldest: Option<Instant>,
    direct: Option<Direct<T, E>>,
    failure: Option<LaneFailure<E>>,
    // Highest batch acknowledgment requested by flush. Only the sole worker advances
    // persisted counters; originals (including in-flight items) remain queued until then.
    flush_through: u64,
    persisted: u64,
    direct_persisted: u64,
    observer_dropped: u64,
}

impl<T, E> State<T, E> {
    fn batch_persisted(&self) -> u64 {
        self.persisted - self.direct_persisted
    }

    fn batch_watermark(&self) -> u64 {
        // Capture admission using batch progress alone: a direct acknowledgment cannot pay for
        // an unacknowledged queued record. Failed records also remain part of this watermark.
        self.batch_persisted() + self.queue.len() as u64
    }

    /// Whether a lane with this failure makes progress without outside help.
    fn proceeds(failure: Option<&LaneFailure<E>>) -> bool {
        failure.is_none_or(|failure| failure.retry.is_some())
    }

    fn draining(&self) -> bool {
        self.lifecycle == BufferedWriterState::Draining
    }

    fn batch_turn(&self, config: &BufferedBatchConfig, now: Instant) -> Turn {
        if self.queue.is_empty() {
            return Turn::Idle;
        }
        if let Some(failure) = &self.failure {
            return failure.turn(self.draining(), now);
        }
        if self.batch_persisted() < self.flush_through
            || self.draining()
            || self.queue.len() >= config.batch_size
        {
            return Turn::Ready;
        }
        match self
            .oldest
            .and_then(|at| at.checked_add(config.delayed_flush_after))
        {
            Some(due) if due <= now => Turn::Ready,
            Some(due) => Turn::At(due),
            None => Turn::Idle,
        }
    }

    fn direct_turn(&self, now: Instant) -> Turn {
        match &self.direct {
            None => Turn::Idle,
            Some(direct) => direct
                .failure
                .as_ref()
                .map_or(Turn::Ready, |failure| failure.turn(self.draining(), now)),
        }
    }

    fn next_batch_size(&self, maximum: usize) -> usize {
        // A retry writes exactly the failed records: its failures are counted per write, and an
        // unconfirmed outcome never spreads to records outside it.
        if let Some(failure) = &self.failure {
            return failure.records;
        }
        // Forced partial batches stop at the captured watermark. Later admissions retain their
        // own threshold/delay instead of being pulled into an earlier flush transaction.
        let remaining = self.flush_through.saturating_sub(self.batch_persisted());
        if remaining == 0 {
            maximum
        } else {
            maximum.min(usize::try_from(remaining).unwrap_or(usize::MAX))
        }
    }
}

type Sink<T, E> = dyn Fn(Vec<T>) -> Pin<Box<dyn Future<Output = Result<(), WriteFailure<E>>> + Send>>
    + Send
    + Sync;

struct Core<T, E> {
    config: BufferedBatchConfig,
    overflow: OverflowPolicy,
    state: Mutex<State<T, E>>,
    wake: Notify,
    changed: Notify,
    cancel: CancellationToken,
    sink: Box<Sink<T, E>>,
    events: Option<mpsc::Sender<BufferedWriterEvent>>,
    // The batch lane's failure run (#294 P3): a failure and its failed retries, until the next
    // persisted batch.
    batch_failures: FailureEdge,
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
/// # Retries
///
/// The worker retries a [`WriteFailureClass::Retryable`] or [`WriteFailureClass::Suspect`] failure
/// itself: after 250 ms, doubling to at most 5 s, with jitter, always the same records, so later
/// batches keep their order behind them. A `Retryable` failure is retried until it succeeds; a
/// write is given up at its tenth `Suspect` failure. Draining ends the wait at once: each failed lane gets one more
/// attempt, and a failure while draining is final, so `stop` never sits out a backoff. The
/// snapshot shows the failure and the scheduled retry.
///
/// Admission keeps its bounds meanwhile: records queue up to the capacity, then follow the
/// [`OverflowPolicy`]. A direct write reports its first failure to its caller and keeps the only
/// overflow slot until a retry succeeds.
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
                state: Mutex::new(State {
                    lifecycle: BufferedWriterState::Created,
                    queue: VecDeque::new(),
                    oldest: None,
                    direct: None,
                    failure: None,
                    flush_through: 0,
                    persisted: 0,
                    direct_persisted: 0,
                    observer_dropped: 0,
                }),
                wake: Notify::new(),
                changed: Notify::new(),
                cancel: CancellationToken::new(),
                sink: Box::new(move |items| Box::pin(sink(items))),
                batch_failures: FailureEdge::new(),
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
        let core = self.core.clone();
        *worker = Some(tokio::spawn(
            async move {
                // Sink panics are handled per write. Also supervise the entire worker: record
                // Clone implementations and other code outside the sink must not strand
                // admission waiters.
                if AssertUnwindSafe(run(core.clone()))
                    .catch_unwind()
                    .await
                    .is_err()
                {
                    core.fail_worker(WriteFailureCause::Panicked);
                }
            }
            .in_current_span()
            .with_current_dispatch(),
        ));
        Ok(())
    }

    /// Admits a record or returns it when rejected. Cancellation of a direct waiter does not
    /// cancel its accepted record: the owned worker still persists or retains it.
    ///
    /// # Errors
    /// Rejection returns the record. A direct persistence failure retains it in the owner.
    pub async fn record(&self, item: T) -> Result<RecordAdmission, RecordError<T, E>> {
        let reply = {
            let mut state = self.core.state();
            if state.lifecycle != BufferedWriterState::Running {
                self.core.event(&mut state, BufferedWriterEvent::Rejected);
                return Err(RecordError::NotRunning(item));
            }
            if state.queue.len() < self.core.config.queue_capacity {
                if state.queue.is_empty() {
                    state.oldest = Some(Instant::now());
                }
                state.queue.push_back(item);
                self.core.event(&mut state, BufferedWriterEvent::Queued);
                self.core.wake.notify_one();
                return Ok(RecordAdmission::Queued);
            }
            if self.core.overflow == OverflowPolicy::Reject || state.direct.is_some() {
                self.core.event(&mut state, BufferedWriterEvent::Rejected);
                return Err(RecordError::Full(item));
            }
            let (send, receive) = oneshot::channel();
            state.direct = Some(Direct {
                item,
                reply: Some(send),
                failure: None,
            });
            receive
        };
        self.core.wake.notify_one();
        reply
            .await
            .unwrap_or_else(|_| {
                Err(WriteFailure {
                    class: WriteFailureClass::UnknownCommit,
                    cause: WriteFailureCause::Cancelled,
                })
            })
            .map_err(RecordError::DirectFailed)
    }

    /// Atomically stops admission. Accepted records remain owned and can still flush.
    pub fn begin_drain(&self) {
        let mut state = self.core.state();
        if state.lifecycle != BufferedWriterState::Stopped {
            state.lifecycle = BufferedWriterState::Draining;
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
                state.direct_persisted + u64::from(state.direct.is_some()),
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
                let work_pending = (batch_pending
                    && State::<T, E>::proceeds(state.failure.as_ref()))
                    || (direct_pending
                        && state
                            .direct
                            .as_ref()
                            .is_some_and(|d| State::<T, E>::proceeds(d.failure.as_ref())));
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

    /// Stops admission, drains until deadline/failure, then cancels and joins the owned worker.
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
            self.core.fail_worker(if error.is_panic() {
                WriteFailureCause::Panicked
            } else {
                WriteFailureCause::Cancelled
            });
        }
        *worker = None;
        {
            let mut state = self.core.state();
            state.lifecycle = BufferedWriterState::Stopped;
        }
        BufferStopReport {
            deadline_elapsed: matches!(result, Err(BufferFlushError::Deadline)),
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
            batch_failure: batch.map(|lane| lane.failure.clone()),
            batch_retry: batch.and_then(|lane| lane.retry),
            batch_failure_records: batch.map_or(0, |lane| lane.records),
            direct_failure: direct.map(|lane| lane.failure.clone()),
            direct_retry: direct.and_then(|lane| lane.retry),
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
            .chain(state.direct.iter().map(|d| &d.item))
            .cloned()
            .collect()
    }
}

async fn run<T: Clone + Send + 'static, E: Send + Sync + 'static>(core: Arc<Core<T, E>>) {
    // Alternate ready lanes so a flood of overflow records cannot starve a queued batch.
    let mut prefer_batch = false;
    loop {
        let wake = core.wake.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        if core.cancel.is_cancelled() {
            break;
        }
        let (work, wake_at) = {
            let state = core.state();
            let now = Instant::now();
            let batch_turn = state.batch_turn(&core.config, now);
            let direct_turn = state.direct_turn(now);
            let batch_ready = batch_turn == Turn::Ready;
            let wake_at = [batch_turn, direct_turn]
                .into_iter()
                .filter_map(Turn::at)
                .min();
            if let Some(direct) = &state.direct
                && direct_turn == Turn::Ready
                && !(prefer_batch && batch_ready)
            {
                (Some((vec![direct.item.clone()], true)), wake_at)
            } else if batch_ready {
                let items = state
                    .queue
                    .iter()
                    .take(state.next_batch_size(core.config.batch_size))
                    .cloned()
                    .collect::<Vec<_>>();
                (Some((items, false)), wake_at)
            } else {
                (None, wake_at)
            }
        };
        let Some((items, direct)) = work else {
            tokio::select! {
                biased;
                () = core.cancel.cancelled() => break,
                () = &mut wake => {},
                () = async { match wake_at { Some(at) => tokio::time::sleep_until(at).await, None => std::future::pending().await } } => {},
            }
            continue;
        };
        prefer_batch = direct;
        let count = items.len();
        let result = tokio::select! {
            biased;
            () = core.cancel.cancelled() => Err(WriteFailure { class: WriteFailureClass::UnknownCommit, cause: WriteFailureCause::Cancelled }),
            result = AssertUnwindSafe(async { (core.sink)(items).await }).catch_unwind() => {
                result.unwrap_or_else(|_| Err(WriteFailure { class: WriteFailureClass::UnknownCommit, cause: WriteFailureCause::Panicked }))
            }
        };
        if direct {
            core.complete_direct(&result);
        } else {
            core.complete_batch(count, &result);
        }
        core.changed.notify_waiters();
        // An immediately-ready sink does not necessarily consume Tokio's cooperative budget.
        // Yield periodically so the owner's deadline and cancellation tasks can run as well.
        tokio::task::consume_budget().await;
    }
    core.finish();
}

impl<T, E> Core<T, E> {
    // An unexpected worker exit has no reliable write boundary. Preserve the native failure of a
    // blocked lane, conservatively quarantine other records (a lane being retried included), and
    // wake every accepted direct waiter.
    fn fail_worker(&self, cause: WriteFailureCause<E>) {
        let failure = WriteFailure {
            class: WriteFailureClass::UnknownCommit,
            cause,
        };
        let quarantined = {
            let mut state = self.state();
            let quarantined = (!state.queue.is_empty()
                && State::<T, E>::proceeds(state.failure.as_ref()))
            .then(|| {
                let records = state.queue.len();
                state.failure = Some(LaneFailure::blocked(failure.clone(), records));
                records
            });
            if let Some(direct) = &mut state.direct {
                if State::<T, E>::proceeds(direct.failure.as_ref()) {
                    direct.failure = Some(LaneFailure::blocked(failure.clone(), 1));
                }
                if let Some(reply) = direct.reply.take() {
                    let _ = reply.send(Err(failure.clone()));
                }
            }
            self.event(&mut state, BufferedWriterEvent::Failed);
            quarantined
        };
        if let Some(batch) = quarantined {
            self.log_batch_failure(batch, &failure, None);
        }
        self.finish();
    }

    // The worker is the sole consumer. Originals are removed only after acknowledgment, while
    // producers may append under the same short-held state lock during sink I/O.
    fn complete_batch(&self, count: usize, result: &Result<(), WriteFailure<E>>) {
        let mut state = self.state();
        match result {
            Ok(()) => {
                state.failure = None;
                state.queue.drain(..count);
                state.persisted += count as u64;
                if state.queue.is_empty() {
                    state.oldest = None;
                }
                self.event(&mut state, BufferedWriterEvent::BatchPersisted);
                drop(state);
                if self.batch_failures.recovered() {
                    aster_forge_logging::info!(
                        batch = count,
                        "buffered writer batch writes recovered"
                    );
                }
            }
            Err(failure) => {
                let draining = state.draining();
                let lane =
                    LaneFailure::after(state.failure.as_ref(), failure.clone(), count, draining);
                let (failure, retry) = (lane.failure.clone(), lane.retry);
                state.failure = Some(lane);
                self.event(&mut state, BufferedWriterEvent::Failed);
                drop(state);
                self.log_batch_failure(count, &failure, retry);
            }
        }
    }

    // Only the first attempt has a caller waiting for it; a retry runs in the background.
    fn complete_direct(&self, result: &Result<(), WriteFailure<E>>) {
        let mut state = self.state();
        let Some(mut pending) = state.direct.take() else {
            return;
        };
        let returned = pending.reply.take().is_some_and(|reply| {
            reply
                .send(
                    result
                        .as_ref()
                        .map(|()| RecordAdmission::DirectPersisted)
                        .map_err(Clone::clone),
                )
                .is_ok()
        });
        match result {
            Ok(()) => {
                state.persisted += 1;
                state.direct_persisted += 1;
                self.event(&mut state, BufferedWriterEvent::DirectPersisted);
                drop(state);
                if pending.failure.is_some() {
                    aster_forge_logging::info!("buffered writer direct write recovered");
                }
            }
            Err(failure) => {
                let draining = state.draining();
                let lane =
                    LaneFailure::after(pending.failure.as_ref(), failure.clone(), 1, draining);
                let (failure, retry) = (lane.failure.clone(), lane.retry);
                pending.failure = Some(lane);
                state.direct = Some(pending);
                self.event(&mut state, BufferedWriterEvent::Failed);
                drop(state);
                if !returned {
                    Self::log_direct_failure(&failure, retry);
                }
            }
        }
    }

    // Wake every direct/flush waiter on exit. An overflow slot not yet attempted is safe to
    // recover; an interrupted sink was already marked UnknownCommit by the worker.
    fn finish(&self) {
        {
            let mut state = self.state();
            // A direct admission may still be waiting behind another in-flight operation.
            if let Some(pending) = &mut state.direct
                && pending.failure.is_none()
            {
                let failure = WriteFailure {
                    class: WriteFailureClass::Retryable,
                    cause: WriteFailureCause::NotAttempted,
                };
                if let Some(reply) = pending.reply.take() {
                    let _ = reply.send(Err(failure.clone()));
                }
                pending.failure = Some(LaneFailure::blocked(failure, 1));
            }
            // No worker is left to run a scheduled retry.
            if let Some(lane) = &mut state.failure {
                lane.retry = None;
            }
            if let Some(lane) = state.direct.as_mut().and_then(|d| d.failure.as_mut()) {
                lane.retry = None;
            }
            state.lifecycle = BufferedWriterState::Stopped;
            self.event(&mut state, BufferedWriterEvent::Stopped);
        }
        self.changed.notify_waiters();
    }
}
