//! The handles of a scenario's tasks: [`Paused`], a task claimed at a point, and
//! [`ScenarioTask`], a spawned task the test joins or aborts.

use super::shared::Shared;
use super::{AbortedFuture, InterleaveError, TaskSpawn};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;

/// A task paused at a point, claimed through [`PausePoint::reached`](super::PausePoint::reached).
///
/// The task stays paused until [`Paused::release`] or until this guard is
/// dropped, provided the paused future itself is not dropped first (see the
/// module docs on `select!`).
#[derive(Debug)]
#[must_use = "dropping a `Paused` guard releases the task immediately"]
pub struct Paused {
    pub(super) shared: Arc<Shared>,
    pub(super) hit: u64,
    pub(super) point: &'static str,
    pub(super) task: Arc<str>,
    pub(super) number: usize,
}

impl Paused {
    /// Name of the point the task waits at.
    #[must_use]
    pub fn point(&self) -> &'static str {
        self.point
    }

    /// Label of the paused task.
    #[must_use]
    pub fn task(&self) -> &str {
        &self.task
    }

    /// Which hit of the point's current arming this is, starting at 1.
    #[must_use]
    pub fn hit(&self) -> usize {
        self.number
    }

    /// Lets the task continue. Releasing a task that was cancelled meanwhile
    /// is a no-op.
    pub fn release(self) {
        drop(self);
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        self.shared.release(self.hit);
    }
}

/// What a [`ScenarioTask`] knows about its task besides the join handle.
#[derive(Debug)]
pub(super) struct Registration {
    pub(super) task: u64,
    pub(super) label: Arc<str>,
    pub(super) spawned: TaskSpawn,
    pub(super) shared: Arc<Shared>,
    pub(super) timeout: Duration,
}

/// A task spawned by [`Scenario::spawn`](super::Scenario::spawn) or
/// [`Scenario::spawn_local`](super::Scenario::spawn_local).
///
/// Dropping the handle aborts the task, so no paused task outlives the test.
/// Both kinds behave the same; a local task makes progress only while its
/// `LocalSet` runs (see [`Scenario::spawn_local`](super::Scenario::spawn_local)).
#[derive(Debug)]
#[must_use = "dropping a `ScenarioTask` aborts the task"]
pub struct ScenarioTask<T> {
    pub(super) handle: JoinHandle<T>,
    pub(super) registration: Registration,
}

impl<T> ScenarioTask<T> {
    /// Label the task was spawned with.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.registration.label
    }

    /// Whether the task has finished, in any way.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }

    /// Aborts the task, releasing any hit it is paused at.
    ///
    /// The task stops counting as running at once: its hits are no longer
    /// returned by [`PausePoint::reached`](super::PausePoint::reached), although
    /// Tokio drops the future only at its next poll.
    pub fn abort(&self) {
        self.registration.shared.cancel(self.registration.task);
        self.handle.abort();
    }

    /// Waits for the task to finish and returns its output.
    ///
    /// # Errors
    ///
    /// - [`InterleaveError::TaskTimeout`] when the task does not finish within
    ///   the scenario timeout. The error lists the paused tasks, which usually
    ///   shows what it waited for. The task is then aborted, and `join` waits
    ///   up to the timeout again for the abort to drop its future. The error's
    ///   `future` field says whether that happened; only then are the
    ///   resources the task held released. A task stuck in a poll that does
    ///   not yield (blocking code) cannot be dropped and reports
    ///   [`AbortedFuture::NotDropped`](super::AbortedFuture::NotDropped), and
    ///   so does a local task whose `LocalSet` is not running: join a
    ///   [`Scenario::spawn_local`](super::Scenario::spawn_local) task inside its `LocalSet`.
    /// - [`InterleaveError::TaskPanicked`] when the task panicked (the panic hook printed the
    ///   message).
    /// - [`InterleaveError::TaskCancelled`] when the task was aborted.
    ///
    /// # Panics
    ///
    /// Panics when the Tokio runtime has no time driver, like
    /// `tokio::time::timeout`.
    pub async fn join(mut self) -> Result<T, InterleaveError> {
        match tokio::time::timeout(self.registration.timeout, &mut self.handle).await {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(error)) if error.is_panic() => Err(InterleaveError::TaskPanicked {
                task: self.registration.label.to_string(),
            }),
            Ok(Err(_)) => Err(InterleaveError::TaskCancelled {
                task: self.registration.label.to_string(),
            }),
            Err(_) => {
                let paused = self.registration.shared.lock().paused_tasks();
                self.abort();
                // An abort takes effect when the task next yields; wait for
                // that, bounded, and report whether it happened.
                let future = if tokio::time::timeout(self.registration.timeout, &mut self.handle)
                    .await
                    .is_ok()
                {
                    AbortedFuture::Dropped
                } else {
                    AbortedFuture::NotDropped
                };
                Err(InterleaveError::TaskTimeout {
                    task: self.registration.label.to_string(),
                    timeout: self.registration.timeout,
                    paused,
                    spawned: self.registration.spawned,
                    future,
                })
            }
        }
    }
}

impl<T> Drop for ScenarioTask<T> {
    fn drop(&mut self) {
        self.abort();
    }
}
