//! One attempt of a claimed task: its handler's run beside the heartbeat, and the transaction that
//! writes how it ended with the kind's `on_finished_in`.

use std::panic::AssertUnwindSafe;
use std::time::Duration;

use aster_forge_db::DbError;
use aster_forge_db::retry::RetryConfig;
use aster_forge_db::transaction::{Attempt, TransactionRef, with_transaction_retrying};
use aster_forge_utils::fs::cleanup_temp_dir;
use futures::FutureExt as _;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use super::RunShared;
use crate::queue::context::{LeaseHold, TaskContext};
use crate::queue::handler::{TaskEnd, TaskFailure, TaskHandler, TaskRun, TaskStop};
use crate::queue::metrics::TaskMetric;
use crate::queue::store::TaskStoreError;
use crate::queue::store::apply::{Applied, FailureWrite, ProgressWrite, TaskChange};
use crate::queue::store::row::StoredTask;
use crate::queue::view::TaskView;
use crate::runtime::temp::task_token_temp_dir;
use crate::{
    TaskDispatchOutcome, TaskOutcome, TaskPhase, TaskQuarantine, TaskRefusal, TaskRetryClass,
    cleanup_task_temp_dir_for_task, default_task_retry_delay_secs,
};

/// How an attempt ended, for the metrics and the runner's counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ended {
    Succeeded,
    Failed,
    Retry,
    Canceled,
    Released,
    /// The worker no longer held the task, or its outcome could not be written: nothing more is
    /// written, and the task is claimed again once its lease ends.
    Lost,
    FinishFailed,
    SetAside,
}

impl Ended {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Retry => "retry",
            Self::Canceled => "canceled",
            Self::Released => "released",
            Self::Lost => "lost",
            Self::FinishFailed => "finish_failed",
            Self::SetAside => "set_aside",
        }
    }

    pub(super) fn dispatch(self) -> TaskDispatchOutcome {
        let mut outcome = TaskDispatchOutcome::default();
        match self {
            Self::Succeeded => outcome.succeeded = 1,
            Self::Failed | Self::SetAside => outcome.failed = 1,
            Self::Retry | Self::FinishFailed => outcome.retried = 1,
            Self::Canceled => outcome.canceled = 1,
            Self::Released | Self::Lost => {}
        }
        outcome
    }
}

/// One claimed task about to run.
pub(super) struct Execution<'a> {
    pub(super) run: &'a RunShared,
    pub(super) task: StoredTask,
    pub(super) shutdown: CancellationToken,
}

/// Runs one attempt of `task` and writes how it ended.
pub(super) async fn attempt<H: TaskHandler>(handler: &H, execution: Execution<'_>) -> Ended {
    let Execution {
        run,
        task,
        shutdown,
    } = execution;
    let queue = &run.queue;
    let temp_root = run.config.temp_root.as_path();
    let temp_dir = task_token_temp_dir(temp_root, task.row.id, task.state.token);
    let ctx = TaskContext::new(
        queue.store.clone(),
        queue.namespace.clone(),
        &task,
        (run.config.lease_ttl, run.config.heartbeat),
        temp_dir.clone(),
        shutdown,
    );
    let finisher = Finisher {
        handler,
        run,
        task: &task,
    };
    let ended = if matches!(task.state.phase, TaskPhase::Canceling { .. }) {
        // A requested cancellation nobody acknowledged: finish it, without running the handler.
        finisher.cancel().await
    } else {
        let view = TaskView::new(task.clone());
        if let Ok(Some(payload)) = view.payload::<H>() {
            run_handler(handler, &finisher, &ctx, &view, payload).await
        } else {
            let failure = TaskFailure::new(
                TaskRetryClass::Never,
                "payload",
                "the payload does not decode as the kind's",
            );
            finisher.fail(&failure).await
        }
    };
    if matches!(
        ended,
        Ended::Succeeded | Ended::Failed | Ended::Canceled | Ended::SetAside
    ) {
        cleanup_task_temp_dir_for_task(temp_root, task.row.id).await;
    } else {
        cleanup_temp_dir(temp_dir).await;
    }
    ended
}

async fn run_handler<H: TaskHandler>(
    handler: &H,
    finisher: &Finisher<'_, H>,
    ctx: &TaskContext,
    view: &TaskView,
    payload: H::Payload,
) -> Ended {
    let run = finisher.run;
    run.record(TaskMetric::HandlerStarted { kind: H::KIND });
    let started = Instant::now();
    let done = CancellationToken::new();
    let running = async {
        let result = AssertUnwindSafe(handler.run(TaskRun::new(view, payload), ctx))
            .catch_unwind()
            .await;
        done.cancel();
        result
    };
    let (result, ()) = tokio::join!(running, heartbeat(ctx, run.config.heartbeat, &done));
    let (stop, invalid_state) = ctx.outcome();
    run.record(TaskMetric::HandlerFinished {
        kind: H::KIND,
        result: match (&result, stop) {
            (Err(_), _) => "panic",
            (Ok(_), Some(_)) => "stopped",
            (Ok(Ok(_)), None) => "ok",
            (Ok(Err(_)), None) => "error",
        },
        duration: started.elapsed(),
    });
    if let Some(message) = invalid_state {
        return finisher
            .fail(&TaskFailure::new(TaskRetryClass::Manual, "state", message))
            .await;
    }
    match stop {
        Some(TaskStop::LeaseLost | TaskStop::RenewalTimedOut | TaskStop::Unconfirmed) => {
            Ended::Lost
        }
        Some(TaskStop::Shutdown) => finisher.release().await,
        Some(TaskStop::CancellationRequested) => finisher.cancel().await,
        // Recorded with its message, handled above.
        Some(TaskStop::InvalidState) | None => match result {
            Ok(Ok(output)) => finisher.succeed(&output, &ctx.last_progress()).await,
            Ok(Err(error)) => finisher.fail(&handler.failure(&error)).await,
            Err(_panic) => {
                let failure = TaskFailure::new(
                    TaskRetryClass::Manual,
                    "panic",
                    "the task's handler panicked",
                );
                finisher.fail(&failure).await
            }
        },
    }
}

/// Renews the lease every `interval` until the handler returns (`done`), whatever stop it was
/// told: a handler that has not returned keeps its lease, so no second worker runs the task
/// beside it. It ends early only once the lease is gone (lost, not renewed in time, or not
/// confirmed).
async fn heartbeat(ctx: &TaskContext, interval: Duration, done: &CancellationToken) {
    let mut ticks = tokio::time::interval(interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticks.tick().await;
    loop {
        tokio::select! {
            biased;
            () = done.cancelled() => return,
            _ = ticks.tick() => {
                if ctx.lease() == LeaseHold::Ended {
                    return;
                }
                ctx.heartbeat().await;
            }
        }
    }
}

/// Writes how an attempt ended: an outcome and, when it ends the task, the kind's
/// `on_finished_in`, in one transaction.
struct Finisher<'a, H> {
    handler: &'a H,
    run: &'a RunShared,
    task: &'a StoredTask,
}

/// Why a finishing transaction rolled back.
enum FinishError<E> {
    Store(TaskStoreError),
    Hook(E),
    HookPanicked,
}

impl<E> From<DbError> for FinishError<E> {
    fn from(error: DbError) -> Self {
        Self::Store(TaskStoreError::Database(error))
    }
}

impl<H: TaskHandler> Finisher<'_, H> {
    const fn token(&self) -> crate::ProcessingToken {
        self.task.state.token
    }

    fn retry_delay(&self) -> Duration {
        let attempt = i32::try_from(self.task.state.attempts.saturating_add(1)).unwrap_or(i32::MAX);
        Duration::from_secs(u64::try_from(default_task_retry_delay_secs(attempt)).unwrap_or(0))
    }

    async fn succeed(&self, output: &H::Output, progress: &ProgressWrite) -> Ended {
        let output_json = match serde_json::to_string(output) {
            Ok(json) => json,
            Err(error) => {
                let failure = TaskFailure::new(TaskRetryClass::Manual, "output", error);
                return self.fail(&failure).await;
            }
        };
        let change = TaskChange::Succeed {
            token: self.token(),
            output_json: &output_json,
            progress,
        };
        self.finish(&change, TaskEnd::Succeeded(output)).await
    }

    async fn fail(&self, failure: &TaskFailure) -> Ended {
        let change = TaskChange::Fail {
            token: self.token(),
            class: failure.class(),
            max_attempts: self.handler.max_attempts(),
            retry_delay: self.retry_delay(),
            failure: FailureWrite {
                code: failure.code(),
                message: failure.operator_text(),
                steps_json: None,
            },
        };
        self.finish(&change, TaskEnd::Failed(failure)).await
    }

    async fn cancel(&self) -> Ended {
        let change = TaskChange::AcknowledgeCancel {
            token: self.token(),
        };
        self.finish(&change, TaskEnd::Canceled).await
    }

    async fn release(&self) -> Ended {
        let queue = &self.run.queue;
        let change = TaskChange::Release {
            token: self.token(),
        };
        match queue
            .store
            .apply(&queue.namespace, self.task.row.id, &change)
            .await
        {
            Ok(applied @ Applied::Written { .. }) => {
                self.run.notify(&applied);
                Ended::Released
            }
            Ok(Applied::Refused {
                refusal: TaskRefusal::CancellationRequested,
                ..
            }) => Box::pin(self.cancel()).await,
            Ok(Applied::Refused { .. } | Applied::Purged | Applied::Missing) => Ended::Lost,
            Err(error) => self.unwritten(&error),
        }
    }

    /// Writes `change` and, when it ends the task, runs the kind's `on_finished_in` in the same
    /// transaction, run again (within the deadlock budget) after a deadlock or a serialization
    /// failure, and after a hook error the kind classifies as automatically retryable, before
    /// anything counts. A worker outcome refused for a requested cancellation finishes the
    /// cancellation instead; any other hook error (or panic) rolls back and counts as a failed
    /// finish.
    async fn finish(&self, change: &TaskChange<'_>, end: TaskEnd<'_, H::Output>) -> Ended {
        let queue = &self.run.queue;
        let id = self.task.row.id;
        let handler = self.handler;
        let finished = with_transaction_retrying(
            &queue.store.db,
            &RetryConfig::deadlock(),
            |Attempt { txn, .. }| {
                Box::pin(async move {
                    let applied = queue
                        .store
                        .apply_in(txn, &queue.namespace, id, change)
                        .await
                        .map_err(FinishError::Store)?;
                    if let Applied::Written { task, effects } = &applied
                        && effects.outcome.is_some()
                    {
                        let view = TaskView::new(task.clone());
                        let hook = AssertUnwindSafe(handler.on_finished_in(
                            TransactionRef::new(txn),
                            &view,
                            end,
                        ))
                        .catch_unwind()
                        .await;
                        match hook {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => return Err(FinishError::Hook(error)),
                            Err(_panic) => return Err(FinishError::HookPanicked),
                        }
                    }
                    Ok::<_, FinishError<H::Error>>(applied)
                })
            },
            |error| match error {
                FinishError::Store(error) => error.is_retryable(),
                FinishError::Hook(error) => handler.failure(error).class() == TaskRetryClass::Auto,
                FinishError::HookPanicked => false,
            },
        )
        .await;
        match finished {
            Ok(applied @ Applied::Written { .. }) => {
                self.run.notify(&applied);
                let Applied::Written { effects, .. } = applied else {
                    return Ended::Lost;
                };
                match effects.outcome {
                    Some(TaskOutcome::Succeeded) => Ended::Succeeded,
                    Some(TaskOutcome::Failed) => Ended::Failed,
                    Some(TaskOutcome::Canceled) => Ended::Canceled,
                    None => Ended::Retry,
                }
            }
            Ok(Applied::Refused {
                refusal: TaskRefusal::CancellationRequested,
                ..
            }) => Box::pin(self.cancel()).await,
            Ok(Applied::Refused { .. } | Applied::Purged | Applied::Missing) => Ended::Lost,
            Err(FinishError::Hook(error)) => {
                self.finish_failed(&self.handler.failure(&error)).await
            }
            Err(FinishError::HookPanicked) => {
                let failure = TaskFailure::new(
                    TaskRetryClass::Manual,
                    "panic",
                    "the kind's on_finished_in panicked",
                );
                self.finish_failed(&failure).await
            }
            Err(FinishError::Store(error)) => self.unwritten(&error),
        }
    }

    /// The finishing transaction rolled back on `failure`: record it, count the attempt, and
    /// requeue (or set the task aside once its attempts are spent).
    async fn finish_failed(&self, failure: &TaskFailure) -> Ended {
        let queue = &self.run.queue;
        let change = TaskChange::FinishFailed {
            token: self.token(),
            max_attempts: self.handler.max_attempts(),
            retry_delay: self.retry_delay(),
            failure: FailureWrite {
                code: failure.code(),
                message: failure.operator_text(),
                steps_json: None,
            },
        };
        match queue
            .store
            .apply(&queue.namespace, self.task.row.id, &change)
            .await
        {
            Ok(applied @ Applied::Written { .. }) => {
                self.run.notify(&applied);
                let set_aside = matches!(
                    &applied,
                    Applied::Written { effects, .. } if effects.quarantine == TaskQuarantine::SetAside
                );
                if set_aside {
                    aster_forge_logging::warn!(
                        task_id = self.task.row.id,
                        task_kind = H::KIND.as_str(),
                        error_code = failure.code(),
                        "finishing the task failed on every attempt; it is set aside and \
                         its on_finished_in does not run again"
                    );
                    Ended::SetAside
                } else {
                    aster_forge_logging::info!(
                        task_id = self.task.row.id,
                        task_kind = H::KIND.as_str(),
                        error_code = failure.code(),
                        "finishing the task failed; it runs again after the retry delay"
                    );
                    Ended::FinishFailed
                }
            }
            Ok(Applied::Refused { .. } | Applied::Purged | Applied::Missing) => Ended::Lost,
            Err(error) => self.unwritten(&error),
        }
    }

    /// The outcome could not be written: the task is claimed again once its lease ends.
    fn unwritten(&self, error: &TaskStoreError) -> Ended {
        aster_forge_logging::warn!(
            task_id = self.task.row.id,
            task_kind = H::KIND.as_str(),
            error = error as &dyn std::error::Error,
            "writing the task's outcome failed; it runs again once its lease ends"
        );
        Ended::Lost
    }
}
