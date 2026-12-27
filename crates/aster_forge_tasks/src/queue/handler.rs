//! How a kind runs (#695): [`TaskHandler`], what it receives ([`TaskRun`]), how it fails
//! ([`TaskFailure`]), why it stops ([`TaskStop`]) and how it ended ([`TaskEnd`]).

use std::fmt;
use std::future::Future;
use std::num::NonZeroU32;

use aster_forge_db::transaction::TransactionRef;

use super::context::TaskContext;
use super::kind::{TaskKind, TaskLaneName};
use super::view::TaskView;
use crate::TaskRetryClass;

/// How a kind runs: the product implements it on a value holding its state
/// (`TexturePreview { state: AppState }`) and registers it on the lane `LANE` of its queue's
/// consumers. One method is required; the others have defaults.
///
/// Forge decodes the payload before [`Self::run`] (a payload that does not decode fails the task
/// for good, code `payload`), writes the output on `Ok`, and decides lease loss, shutdown and
/// cancellation from its own lease guard: a handler checks [`TaskContext`] and returns its error
/// (from [`TaskStop`]) when told to stop.
///
/// A task runs at least once, not exactly once: a worker that loses its lease, a finish whose
/// hook fails, and a crash before the outcome commits each mean the handler may run again for
/// the same task. Make its effects idempotent, or commit them with the outcome in
/// [`Self::on_finished_in`].
pub trait TaskHandler: TaskKind {
    /// The lane whose consumers run this kind.
    const LANE: TaskLaneName;

    /// How many attempts count before a failure of an automatic class is final: by default one.
    /// A failed finish ([`Self::on_finished_in`]) counts as an attempt too. A constant, so a
    /// product that shows "attempt 2 of 3" next to a stored task reads it without a handler.
    const MAX_ATTEMPTS: NonZeroU32 = NonZeroU32::MIN;

    /// The handler's error. A [`TaskStop`] converts into it, so `ctx.ensure_active()?` stops the
    /// handler. Its text is the task's operator-facing error ([`Self::failure`]).
    type Error: std::error::Error + From<TaskStop> + Send + Sync + 'static;

    /// Runs the task once.
    fn run(
        &self,
        task: TaskRun<'_, Self::Payload>,
        ctx: &TaskContext,
    ) -> impl Future<Output = Result<Self::Output, Self::Error>> + Send;

    /// How `error` is recorded and retried. By default a failure an operator may retry, with
    /// code `failed` and the error's text.
    fn failure(&self, error: &Self::Error) -> TaskFailure {
        TaskFailure::new(TaskRetryClass::Manual, "failed", error)
    }

    /// Runs in the transaction that writes the task's end, before it commits: the product's own
    /// rows change with the outcome, or not at all. Only the writes of the transaction that
    /// commits count: one finish may run this hook up to four times, since a deadlock, a
    /// serialization failure, or an error [`Self::failure`] classifies as
    /// [`TaskRetryClass::Auto`] rolls the transaction back and runs it again (three times at
    /// most). Any other error (or a panic) rolls it back and the attempt counts as failed: the
    /// task is claimed again after the retry delay (a cancellation is finished again, without
    /// running the handler), until the attempts are spent. Then it is set aside
    /// ([`TaskView::quarantined_at`]): no consumer claims it, and this hook does not run for it
    /// until an operator's retry (`TaskQueue::retry_in`) readmits it.
    fn on_finished_in(
        &self,
        txn: TransactionRef<'_>,
        task: &TaskView,
        end: TaskEnd<'_, Self::Output>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        let _ = (txn, task, end);
        async { Ok(()) }
    }
}

/// What [`TaskHandler::run`] receives: the task as claimed and its decoded payload.
#[derive(Debug)]
pub struct TaskRun<'a, P> {
    task: &'a TaskView,
    payload: P,
}

impl<'a, P> TaskRun<'a, P> {
    pub(crate) const fn new(task: &'a TaskView, payload: P) -> Self {
        Self { task, payload }
    }

    /// The task as claimed.
    #[must_use]
    pub const fn task(&self) -> &'a TaskView {
        self.task
    }

    /// The payload.
    #[must_use]
    pub const fn payload(&self) -> &P {
        &self.payload
    }

    /// The payload, owned.
    #[must_use]
    pub fn into_payload(self) -> P {
        self.payload
    }
}

/// How a task ended, as [`TaskHandler::on_finished_in`] sees it.
#[derive(Debug)]
pub enum TaskEnd<'a, O> {
    /// The handler returned this output.
    Succeeded(&'a O),
    /// The task failed for good with this failure.
    Failed(&'a TaskFailure),
    /// The task was canceled.
    Canceled,
}

// Copied by hand: a derive would require `O: Copy`, and the variants hold only references.
impl<O> Clone for TaskEnd<'_, O> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<O> Copy for TaskEnd<'_, O> {}

/// A failure as the task records it: how it may be retried, a stable code and operator text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskFailure {
    class: TaskRetryClass,
    code: &'static str,
    operator_text: String,
}

impl TaskFailure {
    /// A failure of `class`, with the stable `code` (cut to the column) and `text` as the
    /// operator text the task stores (`last_error`): it may hold what the error quotes, so the
    /// task's readers see it, never the logs.
    #[must_use]
    pub fn new(class: TaskRetryClass, code: &'static str, text: impl fmt::Display) -> Self {
        Self {
            class,
            code,
            operator_text: text.to_string(),
        }
    }

    /// How it may be retried.
    #[must_use]
    pub const fn class(&self) -> TaskRetryClass {
        self.class
    }

    /// The stable code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        self.code
    }

    /// The operator text.
    #[must_use]
    pub fn operator_text(&self) -> &str {
        &self.operator_text
    }
}

/// Why a handler must stop. Each converts into the handler's error, so `?` stops it; Forge then
/// does what the stop requires, whatever the handler returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum TaskStop {
    /// Another worker may hold the task now: this one's lease ended or its token was replaced.
    /// Nothing more is written for this attempt.
    #[error("the task's lease was lost")]
    LeaseLost,
    /// The lease could not be renewed in time (the heartbeats did not reach the store): the
    /// worker stops before another one may claim the task.
    #[error("the task's lease could not be renewed in time")]
    RenewalTimedOut,
    /// The store could not confirm that this worker still holds the task (a database error in
    /// [`TaskContext::fence_in`]): the product must not commit the transaction it fenced.
    #[error("the store could not confirm the worker still holds the task")]
    Unconfirmed,
    /// The process is shutting down: the task is given back, not counted as an attempt.
    #[error("the worker is shutting down")]
    Shutdown,
    /// A cancellation was requested: the task ends canceled.
    #[error("the task's cancellation was requested")]
    CancellationRequested,
    /// The state passed to [`TaskContext::save_state`] did not serialize: a product bug. The
    /// attempt ends failed (code `state`, the serializer's message), whatever the handler
    /// returns.
    #[error("the task's state did not serialize")]
    InvalidState,
}

impl TaskStop {
    /// The stable lowercase name of the stop, for logs, labels and product error codes: one of
    /// `lease_lost`, `renewal_timed_out`, `unconfirmed`, `shutdown`, `cancellation_requested` or
    /// `invalid_state`.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::LeaseLost => "lease_lost",
            Self::RenewalTimedOut => "renewal_timed_out",
            Self::Unconfirmed => "unconfirmed",
            Self::Shutdown => "shutdown",
            Self::CancellationRequested => "cancellation_requested",
            Self::InvalidState => "invalid_state",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TaskStop;

    #[test]
    fn stop_names_are_stable_lowercase_wire_values() {
        let cases = [
            (TaskStop::LeaseLost, "lease_lost"),
            (TaskStop::RenewalTimedOut, "renewal_timed_out"),
            (TaskStop::Unconfirmed, "unconfirmed"),
            (TaskStop::Shutdown, "shutdown"),
            (TaskStop::CancellationRequested, "cancellation_requested"),
            (TaskStop::InvalidState, "invalid_state"),
        ];
        let mut names: Vec<&str> = cases.iter().map(|(_, name)| *name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), cases.len(), "every stop has its own name");
        for (stop, expected) in cases {
            assert_eq!(stop.as_str(), expected);
        }
    }
}
