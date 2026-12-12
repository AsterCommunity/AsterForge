//! At most one live task per target ([`TaskQueue::ensure`](crate::TaskQueue::ensure)) and the
//! statuses a task shows.

/// A task's status, as stored, listed and filtered ([`TaskFilter::statuses`]).
///
/// [`TaskFilter::statuses`]: crate::TaskFilter::statuses
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskStatus {
    /// Queued and waiting for a worker.
    Pending,
    /// Claimed by a worker under a processing lease.
    Processing,
    /// Its cancellation was requested: the worker holding it, or the next consumer to claim it,
    /// finishes it.
    Canceling,
    /// Failed with a retryable error and waiting for the next attempt.
    Retry,
    /// Finished successfully.
    Succeeded,
    /// Finished with a permanent failure.
    Failed,
    /// Stopped by cancellation before completing.
    Canceled,
}

impl TaskStatus {
    /// Every state, in declaration order.
    pub const ALL: [Self; 7] = [
        Self::Pending,
        Self::Processing,
        Self::Canceling,
        Self::Retry,
        Self::Succeeded,
        Self::Failed,
        Self::Canceled,
    ];

    /// Returns whether a task in this state still owns its target, so a new one must not start.
    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self.disposition(), Disposition::Active)
    }
}

/// What [`TaskQueue::ensure`](crate::TaskQueue::ensure) did. Each variant carries the task it was
/// decided on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsuredTask<T> {
    /// This call inserted a new task.
    Enqueued(T),
    /// A task for the target is already pending, running, canceling or waiting to retry.
    AlreadyActive(T),
    /// The latest task for the target failed permanently; nothing was enqueued.
    PreviouslyFailed(T),
    /// The enqueue collided with a dedupe key held by a succeeded or canceled task, so nothing
    /// was enqueued: a dedupe key stays with its task until retention purges it.
    DedupeKeyHeld(T),
}

impl<T> EnsuredTask<T> {
    /// Returns the stable lowercase name of the outcome, logged as `outcome`.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Enqueued(_) => "enqueued",
            Self::AlreadyActive(_) => "already_active",
            Self::PreviouslyFailed(_) => "previously_failed",
            Self::DedupeKeyHeld(_) => "dedupe_key_held",
        }
    }

    /// Returns the task row the outcome was decided on.
    pub fn task(&self) -> &T {
        match self {
            Self::Enqueued(task)
            | Self::AlreadyActive(task)
            | Self::PreviouslyFailed(task)
            | Self::DedupeKeyHeld(task) => task,
        }
    }

    /// Consumes the outcome and returns its task row.
    pub fn into_task(self) -> T {
        match self {
            Self::Enqueued(task)
            | Self::AlreadyActive(task)
            | Self::PreviouslyFailed(task)
            | Self::DedupeKeyHeld(task) => task,
        }
    }
}

/// What an enqueue did: queued the task, or found a live task holding its dedupe key.
#[cfg(feature = "store")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskEnqueueOutcome<T> {
    /// The task was queued.
    Inserted(T),
    /// A live task holds the dedupe key: that task.
    Deduplicated(T),
}

/// Decides an ensure from the latest task for its target and, unless that one stands, an
/// enqueue: an active task is kept, a failed one is reported, and after none, a success or a
/// cancellation a new task is queued.
#[cfg(feature = "store")]
pub(crate) async fn decide_ensured_task<E>(
    latest: Option<crate::queue::store::row::StoredTask>,
    enqueue: impl AsyncFnOnce() -> Result<TaskEnqueueOutcome<crate::queue::store::row::StoredTask>, E>,
) -> Result<EnsuredTask<crate::queue::store::row::StoredTask>, E> {
    if let Some(latest) = latest {
        match latest.state.phase.status().disposition() {
            Disposition::Active => return Ok(EnsuredTask::AlreadyActive(latest)),
            Disposition::Failed => return Ok(EnsuredTask::PreviouslyFailed(latest)),
            Disposition::Rebuildable => {}
        }
    }
    Ok(match enqueue().await? {
        TaskEnqueueOutcome::Inserted(task) => EnsuredTask::Enqueued(task),
        TaskEnqueueOutcome::Deduplicated(holder) => match holder.state.phase.status().disposition()
        {
            Disposition::Active => EnsuredTask::AlreadyActive(holder),
            Disposition::Failed => EnsuredTask::PreviouslyFailed(holder),
            Disposition::Rebuildable => EnsuredTask::DedupeKeyHeld(holder),
        },
    })
}

enum Disposition {
    Active,
    Failed,
    Rebuildable,
}

impl TaskStatus {
    const fn disposition(self) -> Disposition {
        match self {
            Self::Pending | Self::Processing | Self::Canceling | Self::Retry => Disposition::Active,
            Self::Failed => Disposition::Failed,
            Self::Succeeded | Self::Canceled => Disposition::Rebuildable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TaskStatus;

    #[test]
    fn active_statuses_are_the_unfinished_ones() {
        let active = TaskStatus::ALL
            .into_iter()
            .filter(|status| status.is_active())
            .collect::<Vec<_>>();
        assert_eq!(
            active,
            [
                TaskStatus::Pending,
                TaskStatus::Processing,
                TaskStatus::Canceling,
                TaskStatus::Retry,
            ]
        );
    }
}
