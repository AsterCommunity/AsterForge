//! The one worker: it picks the next write, runs it within its time limit, and records the
//! outcome.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::FutureExt;
use tokio::time::Instant;

use super::log::FailureReport;
use super::retry::{Alert, LaneEnd, LaneFailure, Reported, RetryPace, Turn, delay};
use super::{
    BufferedWriterEvent, BufferedWriterState, CommitRisk, Core, RecordAdmission, SinkReplay,
    WriteFailure, WriteFailureCause, WriteFailureClass,
};

/// How long one attempt of an idempotent sink may take. A dead connection reports nothing, so
/// without a limit it would hold its lane with no failure, retry or log.
const ATTEMPT_LIMIT: Duration = Duration::from_mins(1);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Lane {
    Batch,
    Direct,
}

impl Lane {
    /// The other lane: the one a writer prefers after this one ran.
    pub(super) const fn other(self) -> Self {
        match self {
            Self::Batch => Self::Direct,
            Self::Direct => Self::Batch,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Batch => "batch",
            Self::Direct => "direct",
        }
    }
}

/// Runs the worker until it is cancelled. Sink panics are handled per write; a panic anywhere
/// else (a record's `Clone`) fails both lanes like a panicked write, and the worker goes on.
pub(super) async fn supervise<T: Clone + Send + 'static, E: Send + Sync + 'static>(
    core: Arc<Core<T, E>>,
) {
    let mut panics = 0;
    while AssertUnwindSafe(run(&core)).catch_unwind().await.is_err() {
        core.fail_lanes(&WriteFailureCause::Panicked);
        panics = u32::saturating_add(panics, 1);
        // A lane's own backoff spaces its writes; this covers a panic with nothing queued.
        tokio::select! {
            () = core.cancel.cancelled() => {},
            () = core.drain_begins() => {},
            () = tokio::time::sleep(delay(panics)) => {},
        }
    }
    core.finish();
}

async fn run<T: Clone + Send + 'static, E: Send + Sync + 'static>(core: &Core<T, E>) {
    // Alternate ready lanes so a flood of overflow records cannot starve a queued batch.
    let mut preferred = Lane::Direct;
    loop {
        let wake = core.wake.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        if core.cancel.is_cancelled() {
            break;
        }
        let (work, wake_at) = core.next_work(preferred);
        let Some((items, lane)) = work else {
            tokio::select! {
                biased;
                () = core.cancel.cancelled() => break,
                () = &mut wake => {},
                () = sleep_until(wake_at) => {},
            }
            continue;
        };
        preferred = lane.other();
        let count = items.len();
        let limit = match core.replay {
            // No limit only past the end of time, which a monotonic clock never reaches.
            SinkReplay::Idempotent => Instant::now().checked_add(ATTEMPT_LIMIT),
            SinkReplay::NotIdempotent => None,
        };
        let entered = AtomicBool::new(false);
        let attempt = async {
            entered.store(true, Ordering::Relaxed);
            (core.sink)(items).await
        };
        let interrupted = |cause| {
            Err(WriteFailure::without_error(
                WriteFailureClass::UnknownCommit,
                cause,
            ))
        };
        let result = tokio::select! {
            biased;
            () = core.cancel.cancelled() => if entered.load(Ordering::Relaxed) {
                interrupted(WriteFailureCause::Cancelled)
            } else {
                Err(WriteFailure::without_error(
                    WriteFailureClass::NotCommitted,
                    WriteFailureCause::NotAttempted,
                ))
            },
            result = AssertUnwindSafe(attempt).catch_unwind() => {
                result.unwrap_or_else(|_| interrupted(WriteFailureCause::Panicked))
            }
            () = sleep_until(limit) => interrupted(WriteFailureCause::TimedOut),
        };
        match lane {
            Lane::Direct => core.complete_direct(&result),
            Lane::Batch => core.complete_batch(count, &result),
        }
        core.changed.notify_waiters();
        // An immediately-ready sink does not necessarily consume Tokio's cooperative budget.
        // Yield periodically so the owner's deadline and cancellation tasks can run as well.
        tokio::task::consume_budget().await;
    }
}

fn log_recovered(lane: Lane) {
    let lane = lane.as_str();
    aster_forge_logging::info!(lane, "buffered writer lane recovered");
}

/// Sleeps until `at`, or forever.
async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

impl<T: Clone, E> Core<T, E> {
    /// The next write and its lane, or when to look again. When both lanes are ready, the
    /// `preferred` one goes first.
    fn next_work(&self, preferred: Lane) -> (Option<(Vec<T>, Lane)>, Option<Instant>) {
        let mut state = self.state();
        let now = Instant::now();
        let batch_turn = state.batch_turn(&self.config, now);
        let direct_turn = state.direct_turn(now);
        let wake_at = [batch_turn, direct_turn]
            .into_iter()
            .filter_map(Turn::at)
            .min();
        let batch_ready = batch_turn == Turn::Ready;
        let (work, retried) = if let Some(direct) = &state.direct
            && direct_turn == Turn::Ready
            && !(preferred == Lane::Batch && batch_ready)
        {
            let items = vec![direct.record.item.clone()];
            (Some((items, Lane::Direct)), direct.failure.is_some())
        } else if batch_ready {
            let items = state
                .queue
                .iter()
                .take(state.next_batch_size())
                .map(|record| record.item.clone())
                .collect();
            (Some((items, Lane::Batch)), state.failure.is_some())
        } else {
            (None, false)
        };
        state.retries = state.retries.saturating_add(u64::from(retried));
        (work, wake_at)
    }
}

impl<T, E> Core<T, E> {
    /// Waits for a wake-up that finds the writer draining.
    #[expect(
        clippy::future_not_send,
        reason = "generic: the future is `Send` when `T` and `E` are, as `supervise` requires"
    )]
    async fn drain_begins(&self) {
        loop {
            self.wake.notified().await;
            if self.state().draining() {
                return;
            }
        }
    }

    /// Fails every lane with records as an unknown commit: the worker ended outside a write, so
    /// no write boundary is reliable. A lane that is not retried keeps its own failure.
    pub(super) fn fail_lanes(&self, cause: &WriteFailureCause<E>) {
        let failure = Err(WriteFailure::without_error(
            WriteFailureClass::UnknownCommit,
            cause.clone(),
        ));
        let (batch, direct) = {
            let state = self.state();
            (
                (!state.queue.is_empty() && LaneFailure::proceeds(state.failure.as_ref()))
                    .then(|| state.next_batch_size()),
                state
                    .direct
                    .as_ref()
                    .is_some_and(|direct| LaneFailure::proceeds(direct.failure.as_ref())),
            )
        };
        if let Some(records) = batch {
            self.complete_batch(records, &failure);
        }
        if direct {
            self.complete_direct(&failure);
        }
        self.changed.notify_waiters();
    }

    // The worker is the sole consumer. Originals are removed only after acknowledgment, while
    // producers may append under the same short-held state lock during sink I/O.
    fn complete_batch(&self, count: usize, result: &Result<(), WriteFailure<E>>) {
        let mut state = self.state();
        match result {
            Ok(()) => {
                let held = state.failure.take();
                // Dropped last: a record's `Drop` may panic, and the write is acknowledged.
                let acknowledged: Vec<_> = state.queue.drain(..count).collect();
                state.persisted = state.persisted.saturating_add(count as u64);
                state.may_have_committed = state.may_have_committed.saturating_sub(count);
                state.limit.stored();
                self.event(&mut state, BufferedWriterEvent::BatchPersisted);
                drop(state);
                if held.is_some_and(|held| held.announced) {
                    log_recovered(Lane::Batch);
                }
                drop(acknowledged);
            }
            Err(failure) => {
                let lifecycle = state.lifecycle;
                let mut lane = LaneFailure::after(
                    state.failure.as_ref(),
                    failure.clone(),
                    count,
                    self.replay,
                    RetryPace::of(lifecycle),
                );
                if failure.class == WriteFailureClass::UnknownCommit {
                    state.may_have_committed = state.may_have_committed.max(count);
                }
                // The rest of a halved batch is as due as the batch was.
                let owed = state.batch_persisted().saturating_add(count as u64);
                state.flush_through = state.flush_through.max(owed);
                let alert = lane.alert(state.limit.reported(), lifecycle);
                state.limit.failed(count);
                let report = FailureReport::new(alert, Lane::Batch.as_str(), &lane);
                state.failure = Some(lane);
                self.event(&mut state, BufferedWriterEvent::Failed);
                drop(state);
                report.log();
            }
        }
    }

    // Only the first attempt can have a caller waiting for it, for at most `DIRECT_WAIT`; a retry
    // runs in the background.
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
                state.persisted = state.persisted.saturating_add(1);
                state.direct_persisted = state.direct_persisted.saturating_add(1);
                self.event(&mut state, BufferedWriterEvent::DirectPersisted);
                drop(state);
                if pending.failure.as_ref().is_some_and(|held| held.announced) {
                    log_recovered(Lane::Direct);
                }
            }
            Err(failure) => {
                let lifecycle = state.lifecycle;
                let mut lane = LaneFailure::after(
                    pending.failure.as_ref(),
                    failure.clone(),
                    1,
                    self.replay,
                    RetryPace::of(lifecycle),
                );
                if failure.class == WriteFailureClass::UnknownCommit {
                    pending.commit = CommitRisk::MayHaveCommitted;
                }
                // A returned failure is the caller's to log (#294 P1), unless it is a panic or
                // blocks the lane.
                let alert = lane.alert(
                    if returned {
                        Reported::Elsewhere
                    } else {
                        Reported::NotYet
                    },
                    lifecycle,
                );
                let report = FailureReport::new(alert, Lane::Direct.as_str(), &lane);
                pending.failure = Some(lane);
                state.direct = Some(pending);
                self.event(&mut state, BufferedWriterEvent::Failed);
                drop(state);
                report.log();
            }
        }
    }

    // Wake every direct/flush waiter on exit. An overflow slot not yet attempted is safe to
    // recover; an interrupted sink was already marked UnknownCommit by the worker.
    pub(super) fn finish(&self) {
        let reports = {
            let mut state = self.state();
            // A direct admission may still be waiting behind another in-flight operation.
            if let Some(pending) = &mut state.direct
                && pending.failure.is_none()
            {
                let failure = WriteFailure::without_error(
                    WriteFailureClass::NotCommitted,
                    WriteFailureCause::NotAttempted,
                );
                if let Some(reply) = pending.reply.take() {
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "a closed receiver means the caller stopped waiting: no one is left to tell"
                    )]
                    let _ = reply.send(Err(failure.clone()));
                }
                pending.failure = Some(LaneFailure::after(
                    None,
                    failure,
                    1,
                    self.replay,
                    RetryPace::Soon,
                ));
            }
            // No worker is left to run a scheduled retry.
            let reports = state
                .failures()
                .filter_map(|(lane, failure)| {
                    (failure.end() == LaneEnd::News)
                        .then(|| FailureReport::new(Alert::Warn, lane.as_str(), failure))
                })
                .collect::<Vec<_>>();
            state.lifecycle = BufferedWriterState::Stopped;
            self.event(&mut state, BufferedWriterEvent::Stopped);
            reports
        };
        for report in reports {
            report.log();
        }
        self.changed.notify_waiters();
    }
}
