//! A stored task as a product presents it (#695).

use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;

use super::kind::TaskKind;
use super::store::row::StoredTask;
use super::store::{TaskField, TaskStoreError};
use crate::{TaskFailureRetry, TaskPhase, TaskState, TaskStepInfo};

/// A stored task, read: what a product's task list, detail page and admin show. The payload,
/// output and saved state are decoded on request, typed by the kind
/// ([`Self::payload`], [`Self::output`], [`Self::saved_state`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskView(StoredTask);

impl TaskView {
    pub(crate) const fn new(task: StoredTask) -> Self {
        Self(task)
    }

    #[cfg(feature = "test-support")]
    pub(crate) const fn stored(&self) -> &StoredTask {
        &self.0
    }

    /// The task's id.
    #[must_use]
    pub const fn id(&self) -> i64 {
        self.0.row.id
    }

    /// The kind's wire value.
    #[must_use]
    pub fn kind(&self) -> &str {
        &self.0.row.kind
    }

    /// Whether the task is of kind `K`.
    #[must_use]
    pub fn is<K: TaskKind>(&self) -> bool {
        self.kind() == K::KIND.as_str()
    }

    /// The task's lifecycle state: its phase (with its due time, lease or finish time), token and
    /// attempts.
    #[must_use]
    pub const fn lifecycle(&self) -> &TaskState {
        &self.0.state
    }

    /// The task's status, the phase's stored wire value.
    #[must_use]
    pub const fn status(&self) -> crate::TaskStatus {
        self.0.state.phase.status()
    }

    /// Whether the task has finished (`Succeeded`, `Failed` or `Canceled`).
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        self.status().is_terminal()
    }

    /// How many attempts counted since the task was queued (or requeued by an operator): failures
    /// that counted; a release, a lost lease and a cancellation do not count.
    #[must_use]
    pub const fn attempt_count(&self) -> u32 {
        self.0.state.attempts
    }

    /// When the task's lease ends, while it is `Processing` or `Canceling`; `None` otherwise.
    #[must_use]
    pub const fn lease_expires_at(&self) -> Option<DateTime<Utc>> {
        self.0.state.phase.lease_expires_at()
    }

    /// The operator-facing name.
    #[must_use]
    pub fn display_name(&self) -> &str {
        &self.0.row.display_name
    }

    /// Who the task belongs to (`user:7`, `team:3`), if set.
    #[must_use]
    pub fn subject(&self) -> Option<&str> {
        self.0.row.subject.as_deref()
    }

    /// The progress reported last: done and total units.
    #[must_use]
    pub const fn progress(&self) -> (i64, i64) {
        (self.0.row.progress_current, self.0.row.progress_total)
    }

    /// The worker's last status text.
    #[must_use]
    pub fn status_text(&self) -> Option<&str> {
        self.0.row.status_text.as_deref()
    }

    /// The steps, if the kind declares any.
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Json`] when the stored steps do not decode.
    pub fn steps(&self) -> Result<Vec<TaskStepInfo>, TaskStoreError> {
        self.0
            .row
            .steps_json
            .as_deref()
            .map_or_else(|| Ok(Vec::new()), |json| from_json(TaskField::Steps, json))
    }

    /// The payload, when the task is of kind `K` (`None` for another kind).
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Json`] when the stored payload does not decode as `K`'s.
    pub fn payload<K: TaskKind>(&self) -> Result<Option<K::Payload>, TaskStoreError> {
        if !self.is::<K>() {
            return Ok(None);
        }
        from_json(TaskField::Payload, &self.0.row.payload_json).map(Some)
    }

    /// The output, when the task is of kind `K` and succeeded (`None` otherwise).
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Json`] when the stored output does not decode as `K`'s.
    pub fn output<K: TaskKind>(&self) -> Result<Option<K::Output>, TaskStoreError> {
        match (self.is::<K>(), self.0.row.result_json.as_deref()) {
            (true, Some(json)) => from_json(TaskField::Output, json).map(Some),
            (true | false, _) => Ok(None),
        }
    }

    /// The state the handler saved last, decoded as `T` (`None` when it saved none).
    ///
    /// # Errors
    ///
    /// [`TaskStoreError::Json`] when the stored state does not decode as `T`.
    pub fn saved_state<T: DeserializeOwned>(&self) -> Result<Option<T>, TaskStoreError> {
        self.0
            .row
            .state_json
            .as_deref()
            .map(|json| from_json(TaskField::State, json))
            .transpose()
    }

    /// The last failure's code and message (operator text), if the last run failed.
    #[must_use]
    pub fn error(&self) -> Option<(&str, &str)> {
        match (
            self.0.row.error_code.as_deref(),
            self.0.row.last_error.as_deref(),
        ) {
            (Some(code), Some(message)) => Some((code, message)),
            (Some(code), None) => Some((code, "")),
            (None, Some(message)) => Some(("", message)),
            (None, None) => None,
        }
    }

    /// Whether an operator may retry a failed task (`None` unless it failed).
    #[must_use]
    pub const fn failure_retry(&self) -> Option<TaskFailureRetry> {
        match self.0.state.phase {
            TaskPhase::Failed { retry, .. } => Some(retry),
            TaskPhase::Pending { .. }
            | TaskPhase::Retry { .. }
            | TaskPhase::Processing { .. }
            | TaskPhase::Canceling { .. }
            | TaskPhase::Succeeded { .. }
            | TaskPhase::Canceled { .. } => None,
        }
    }

    /// When the task was queued.
    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.0.row.created_at
    }

    /// When the task last changed.
    #[must_use]
    pub const fn updated_at(&self) -> DateTime<Utc> {
        self.0.row.updated_at
    }

    /// When a worker first started the task, if one did.
    #[must_use]
    pub const fn started_at(&self) -> Option<DateTime<Utc>> {
        self.0.row.started_at
    }

    /// When the task was set aside because finishing it (its outcome with the kind's
    /// `on_finished_in`) failed on every attempt: no consumer claims it again, its hook does
    /// not run again, and no purge deletes it; [`Self::error`] holds the hook's last error.
    #[must_use]
    pub const fn quarantined_at(&self) -> Option<DateTime<Utc>> {
        self.0.row.quarantined_at
    }
}

/// `json` decoded as `T`, or the `field` that does not decode.
fn from_json<T: DeserializeOwned>(field: TaskField, json: &str) -> Result<T, TaskStoreError> {
    serde_json::from_str(json).map_err(|source| TaskStoreError::Json {
        field,
        source: aster_forge_utils::json::JsonCodecError::decode(source),
    })
}
