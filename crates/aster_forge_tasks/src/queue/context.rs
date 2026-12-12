//! What a running handler holds (#695): [`TaskContext`], its view of the worker's lease and the
//! writes it makes while it runs.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aster_forge_db::transaction::InTransaction;
use aster_forge_logging::{FailureEdge, FailureRun, Recovery};
use aster_forge_utils::reverse_dns::ReverseDns;
use serde::Serialize;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::handler::TaskStop;
use super::store::apply::{Applied, ProgressWrite, TaskChange, TaskFence};
use super::store::row::StoredTask;
use super::store::{TaskStore, TaskStoreError};
use crate::{LeaseTtl, ProcessingToken, TaskPhase, TaskRefusal, TaskStepInfo};

/// What a handler reports as it runs ([`TaskContext::progress`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct TaskProgress<'a> {
    /// Progress done.
    pub current: i64,
    /// Progress total.
    pub total: i64,
    /// A short status line, cut to the column; `None` clears it.
    pub text: Option<&'a str>,
    /// The steps, when they changed.
    pub steps: Option<&'a [TaskStepInfo]>,
}

/// The running task's context: whether the worker still holds the task, and the writes the
/// handler makes under its claim. Every write renews the lease, and is refused once the worker
/// no longer holds the task: the handler gets the [`TaskStop`], and Forge does what it requires.
///
/// A write the database fails transiently is not an error for the handler: it is logged (WARN
/// on the first of a run, DEBUG after) and the handler goes on, as after a failed heartbeat,
/// until the lease's renewal deadline stops it ([`TaskStop::RenewalTimedOut`]).
#[derive(Debug, Clone)]
pub struct TaskContext {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    store: TaskStore,
    namespace: ReverseDns,
    id: i64,
    token: ProcessingToken,
    lease_ttl: LeaseTtl,
    renewal_timeout: Duration,
    temp_dir: PathBuf,
    /// The runner's cancellation: the process is shutting down.
    shutdown: CancellationToken,
    /// Cancelled once a stop is recorded, so waiters wake.
    stopped: CancellationToken,
    guard: Mutex<Guard>,
    write_failures: FailureEdge,
}

/// Whether the worker still holds its lease: the heartbeat renews it until the handler returns,
/// unless the lease is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeaseHold {
    /// The worker holds it (whatever stop the handler was told).
    Held,
    /// It is gone: lost, not renewed in time, or not confirmed.
    Ended,
}

#[derive(Debug)]
struct Guard {
    stop: Option<TaskStop>,
    lease: LeaseHold,
    last_renewed: Instant,
    /// Why [`TaskStop::InvalidState`] was recorded.
    invalid_state: Option<String>,
    /// The progress counts and text as last written: a state save or a rename writes them
    /// again unchanged.
    counts: (i64, i64, Option<String>),
}

impl TaskContext {
    pub(crate) fn new(
        store: TaskStore,
        namespace: ReverseDns,
        task: &StoredTask,
        lease: (LeaseTtl, Duration),
        temp_dir: PathBuf,
        shutdown: CancellationToken,
    ) -> Self {
        let (lease_ttl, heartbeat) = lease;
        let row = &task.row;
        Self {
            inner: Arc::new(Inner {
                store,
                namespace,
                id: row.id,
                token: task.state.token,
                lease_ttl,
                renewal_timeout: lease_ttl.renewal_timeout(heartbeat),
                temp_dir,
                shutdown,
                stopped: CancellationToken::new(),
                guard: Mutex::new(Guard {
                    stop: None,
                    lease: LeaseHold::Held,
                    last_renewed: Instant::now(),
                    invalid_state: None,
                    counts: (
                        row.progress_current,
                        row.progress_total,
                        row.status_text.clone(),
                    ),
                }),
                write_failures: FailureEdge::new(),
            }),
        }
    }

    /// The task's id.
    #[must_use]
    pub fn task_id(&self) -> i64 {
        self.inner.id
    }

    /// The scratch directory of this attempt (`<temp root>/tasks/<id>/<token>`). It is not
    /// created: create it when needed. Forge removes it after the attempt, and the task's whole
    /// directory once the task ends.
    #[must_use]
    pub fn temp_dir(&self) -> &Path {
        &self.inner.temp_dir
    }

    /// `Ok` while the worker may go on; the [`TaskStop`] once it must stop.
    ///
    /// # Errors
    ///
    /// The [`TaskStop`]: lease lost or not renewed in time, shutdown, a requested cancellation,
    /// a refused state.
    pub fn ensure_active(&self) -> Result<(), TaskStop> {
        if self.lease() == LeaseHold::Ended {
            return Err(self.stop(TaskStop::RenewalTimedOut));
        }
        let recorded = self.guard().stop;
        if let Some(stop) = recorded {
            return Err(stop);
        }
        if self.inner.shutdown.is_cancelled() {
            return Err(self.stop(TaskStop::Shutdown));
        }
        Ok(())
    }

    /// Whether the worker still holds its lease, ending it once the renewal deadline passed.
    pub(crate) fn lease(&self) -> LeaseHold {
        let guard = self.guard();
        let timed_out = guard.lease == LeaseHold::Held
            && guard.last_renewed.elapsed() >= self.inner.renewal_timeout;
        let lease = guard.lease;
        drop(guard);
        if timed_out {
            self.stop(TaskStop::RenewalTimedOut);
            return LeaseHold::Ended;
        }
        lease
    }

    /// Waits until the worker must stop, and returns why.
    pub async fn stop_requested(&self) -> TaskStop {
        loop {
            if let Err(stop) = self.ensure_active() {
                return stop;
            }
            let budget = self
                .inner
                .renewal_timeout
                .saturating_sub(self.guard().last_renewed.elapsed());
            tokio::select! {
                biased;
                () = self.inner.shutdown.cancelled() => {}
                () = self.inner.stopped.cancelled() => {}
                () = tokio::time::sleep(budget) => {}
            }
        }
    }

    /// Sleeps for `duration`, or less when the worker must stop.
    ///
    /// # Errors
    ///
    /// The [`TaskStop`], as [`Self::ensure_active`].
    pub async fn sleep_or_stop(&self, duration: Duration) -> Result<(), TaskStop> {
        self.ensure_active()?;
        tokio::select! {
            biased;
            stop = self.stop_requested() => Err(stop),
            () = tokio::time::sleep(duration) => self.ensure_active(),
        }
    }

    /// Records `progress`, renewing the lease.
    ///
    /// # Errors
    ///
    /// The [`TaskStop`] when the worker no longer holds the task, or
    /// [`TaskStop::InvalidState`] for steps larger than a task stores.
    pub async fn progress(&self, progress: TaskProgress<'_>) -> Result<(), TaskStop> {
        let steps_json = match progress.steps.map(serde_json::to_string).transpose() {
            Ok(steps) => steps,
            Err(error) => return Err(self.invalid_state(&error)),
        };
        let text = progress.text.map(str::to_owned);
        self.write(ProgressWrite {
            current: progress.current,
            total: progress.total,
            text: text.clone(),
            steps_json,
            ..ProgressWrite::default()
        })
        .await?;
        self.guard().counts = (progress.current, progress.total, text);
        Ok(())
    }

    /// Saves `state` for the next attempt to resume from ([`TaskView::saved_state`]), renewing
    /// the lease. It is serialized before anything is written: a state that does not serialize
    /// (or is larger than a task stores) is a product bug, and ends the attempt failed with code
    /// `state`, whatever the handler then returns. `Ok` after a transient database failure
    /// (logged, as for a heartbeat) does not mean the state was saved: the next save writes it.
    ///
    /// [`TaskView::saved_state`]: crate::TaskView::saved_state
    ///
    /// # Errors
    ///
    /// [`TaskStop::InvalidState`], and the [`TaskStop`] when the worker no longer holds the
    /// task.
    pub async fn save_state<T: Serialize + Sync + ?Sized>(
        &self,
        state: &T,
    ) -> Result<(), TaskStop> {
        let state_json = match serde_json::to_string(state) {
            Ok(json) => json,
            Err(error) => return Err(self.invalid_state(&error)),
        };
        let progress = self.last_progress();
        self.write(ProgressWrite {
            state_json: Some(state_json),
            ..progress
        })
        .await
    }

    /// Renames the task (its operator-facing name, cut to the column), renewing the lease.
    ///
    /// # Errors
    ///
    /// The [`TaskStop`] when the worker no longer holds the task.
    pub async fn rename(&self, name: &str) -> Result<(), TaskStop> {
        let progress = self.last_progress();
        self.write(ProgressWrite {
            display_name: Some(name.to_owned()),
            ..progress
        })
        .await
    }

    /// Checks in the product's transaction `txn` that this worker still holds the task, and
    /// keeps the task's row locked until `txn` ends: the product's writes in `txn` commit only
    /// while the worker holds the task (no other claim, outcome or cancellation can come in
    /// between). Take it before the product's own row locks (task row first).
    ///
    /// # Errors
    ///
    /// [`TaskStop::LeaseLost`] when another worker may hold the task,
    /// [`TaskStop::CancellationRequested`], and [`TaskStop::Unconfirmed`] when the store could
    /// not tell (a database error): in each case the product must not commit `txn`.
    pub async fn fence_in(&self, txn: &impl InTransaction) -> Result<(), TaskStop> {
        self.ensure_active()?;
        let inner = &self.inner;
        match inner
            .store
            .fence_in(txn, &inner.namespace, inner.id, inner.token)
            .await
        {
            Ok(TaskFence::Held) => Ok(()),
            Ok(TaskFence::Refused(refusal)) => Err(self.stop(refused(refusal))),
            Ok(TaskFence::LeaseEnded) => Err(self.stop(TaskStop::LeaseLost)),
            Err(error) => {
                aster_forge_logging::warn!(
                    task_id = inner.id,
                    error = &error as &dyn std::error::Error,
                    "the task's fence could not be checked; the worker stops"
                );
                Err(self.stop(TaskStop::Unconfirmed))
            }
        }
    }

    /// Renews the lease once (the heartbeat); what stops the worker is recorded.
    pub(crate) async fn heartbeat(&self) {
        let change = TaskChange::Heartbeat {
            token: self.inner.token,
            lease_ttl: self.inner.lease_ttl,
        };
        // A stop is recorded by `applied`; the heartbeat has no caller to return it to.
        let _recorded: Result<(), TaskStop> = self.applied(&change).await;
    }

    /// Why the worker stopped, if it did, and the message of a refused state.
    pub(crate) fn outcome(&self) -> (Option<TaskStop>, Option<String>) {
        let guard = self.guard();
        (guard.stop, guard.invalid_state.clone())
    }

    async fn write(&self, progress: ProgressWrite) -> Result<(), TaskStop> {
        self.ensure_active()?;
        let change = TaskChange::Progress {
            token: self.inner.token,
            lease_ttl: self.inner.lease_ttl,
            progress: &progress,
        };
        self.applied(&change).await
    }

    /// Applies a worker's `change` and records what it found: a renewal, a stop, or a
    /// transient failure (then the renewal deadline decides).
    async fn applied(&self, change: &TaskChange<'_>) -> Result<(), TaskStop> {
        let inner = &self.inner;
        match inner.store.apply(&inner.namespace, inner.id, change).await {
            Ok(Applied::Written { task, .. }) => {
                let mut guard = self.guard();
                if guard.lease == LeaseHold::Held {
                    guard.last_renewed = Instant::now();
                }
                drop(guard);
                if inner.write_failures.recovered() == Recovery::RunEnded {
                    aster_forge_logging::info!(task_id = inner.id, "task lease renewal recovered");
                }
                // A heartbeat renews a lease whose cancellation was requested, and reports it.
                if matches!(task.state.phase, TaskPhase::Canceling { .. }) {
                    return Err(self.stop(TaskStop::CancellationRequested));
                }
                Ok(())
            }
            Ok(Applied::Refused { refusal, .. }) => Err(self.stop(refused(refusal))),
            Ok(Applied::Purged | Applied::Missing) => Err(self.stop(TaskStop::LeaseLost)),
            Err(TaskStoreError::InvalidEntry { field, problem }) => {
                Err(self.invalid_state(&format_args!("{field} {problem}")))
            }
            Err(error) => {
                let error = &error as &dyn std::error::Error;
                if inner.write_failures.failed() == FailureRun::Started {
                    aster_forge_logging::warn!(
                        task_id = inner.id,
                        error,
                        "task lease renewal failed; retrying until the renewal deadline"
                    );
                } else {
                    aster_forge_logging::debug!(
                        task_id = inner.id,
                        error,
                        "task lease renewal failed; retrying until the renewal deadline"
                    );
                }
                self.ensure_active()
            }
        }
    }

    /// The progress columns as last written, so a state save or rename leaves them as they are.
    pub(crate) fn last_progress(&self) -> ProgressWrite {
        let (current, total, text) = self.guard().counts.clone();
        ProgressWrite {
            current,
            total,
            text,
            ..ProgressWrite::default()
        }
    }

    fn invalid_state(&self, error: &dyn std::fmt::Display) -> TaskStop {
        let mut guard = self.guard();
        if guard.invalid_state.is_none() {
            guard.invalid_state = Some(error.to_string());
        }
        drop(guard);
        self.stop(TaskStop::InvalidState)
    }

    /// Records `stop` (the first one stands; a stop that means the lease is gone ends it) and wakes
    /// waiters; returns the recorded stop.
    fn stop(&self, stop: TaskStop) -> TaskStop {
        let mut guard = self.guard();
        if matches!(
            stop,
            TaskStop::LeaseLost | TaskStop::RenewalTimedOut | TaskStop::Unconfirmed
        ) {
            guard.lease = LeaseHold::Ended;
        }
        let recorded = *guard.stop.get_or_insert(stop);
        drop(guard);
        self.inner.stopped.cancel();
        recorded
    }

    fn guard(&self) -> MutexGuard<'_, Guard> {
        self.inner
            .guard
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// The stop a refused worker event means.
const fn refused(refusal: TaskRefusal) -> TaskStop {
    match refusal {
        TaskRefusal::CancellationRequested => TaskStop::CancellationRequested,
        TaskRefusal::Stale
        | TaskRefusal::NotDue
        | TaskRefusal::Leased
        | TaskRefusal::NotRequested
        | TaskRefusal::AlreadyRequested
        | TaskRefusal::Finished
        | TaskRefusal::NotRetryable
        | TaskRefusal::NotFailed
        | TaskRefusal::Retained
        | TaskRefusal::TokenExhausted => TaskStop::LeaseLost,
    }
}
