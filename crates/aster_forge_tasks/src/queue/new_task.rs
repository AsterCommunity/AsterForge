//! A task to queue, typed by its kind (#695).

use chrono::{DateTime, Utc};

use super::kind::TaskKind;
use super::store::enqueue::NewTaskRow;
use super::store::{TaskField, TaskStoreError};
use crate::initial_task_steps_from_specs;

/// A task of kind `K` to queue: its display name and payload, and optionally a dedupe key (one
/// stored task per key in the namespace until retention purges it), a target (the key
/// [`crate::TaskQueue::ensure`] keeps one active task of the kind for) and a subject (who it
/// belongs to, for listings: `user:7`, `team:3`).
///
/// The product owns the dedupe scope and the target identity; see [`Self::dedupe`] and
/// [`Self::target`]. Forge does not derive either from `K`, the payload or the subject: fields
/// outside the payload, such as a scope or a change period, and the product's choice of what
/// counts as the same work do not reach the queue.
///
/// ```
/// # use aster_forge_tasks::{NewTask, TaskKind, TaskKindName};
/// # struct ArchiveCompress;
/// # impl TaskKind for ArchiveCompress {
/// #     const KIND: TaskKindName = TaskKindName::new("archive_compress");
/// #     type Payload = String;
/// #     type Output = ();
/// # }
/// let task = NewTask::<ArchiveCompress>::new("Compress photos", "photos/".to_owned())
///     .dedupe("archive:42")
///     .subject("user:7");
/// ```
#[derive(Debug)]
#[must_use]
pub struct NewTask<K: TaskKind> {
    display_name: String,
    payload: K::Payload,
    dedupe_key: Option<String>,
    target: Option<String>,
    subject: Option<String>,
}

impl<K: TaskKind> NewTask<K> {
    /// A task named `display_name` (operator text, cut to its column) asking for `payload`.
    pub fn new(display_name: impl Into<String>, payload: K::Payload) -> Self {
        Self {
            display_name: display_name.into(),
            payload,
            dedupe_key: None,
            target: None,
            subject: None,
        }
    }

    /// At most one stored task with `key` in the namespace: a second enqueue returns the task
    /// holding it (an active one stays active; a finished one stays held until retention purges
    /// it).
    ///
    /// The key is the product's scope decision: it must name the logical work that must not be
    /// duplicated, including whatever identifies its scope and change period when those are not
    /// in the payload (for example a parent scope plus a row version). Do not derive it only from
    /// the kind or payload: the same payload may need a new task later, and two scopes may share
    /// a payload. Use a stable external id when one exists; leave the key unset for tasks that
    /// may repeat.
    pub fn dedupe(mut self, key: impl Into<String>) -> Self {
        self.dedupe_key = Some(key.into());
        self
    }

    /// The key [`crate::TaskQueue::ensure`] keeps one active task of the kind for: the
    /// product's identity of the work (its kind plus the business fields that make two requests
    /// the same work, such as the blob and processor, or the file, blob, hash and limit
    /// signature). Which fields belong to that identity, and whether a failed task blocks the
    /// next one, are product semantics; Forge does not derive the target from the payload or
    /// subject.
    pub fn target(mut self, target: impl Into<String>) -> Self {
        self.target = Some(target.into());
        self
    }

    /// Who the task belongs to, for listings (`user:7`, `team:3`).
    pub fn subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = Some(subject.into());
        self
    }

    /// The row to insert, its steps starting at `at`.
    pub(crate) fn row(&self, at: DateTime<Utc>) -> Result<NewTaskRow<'_>, TaskStoreError> {
        let payload_json = to_json(TaskField::Payload, &self.payload)?;
        let steps_json = if K::STEPS.is_empty() {
            None
        } else {
            Some(to_json(
                TaskField::Steps,
                &initial_task_steps_from_specs(K::STEPS, at),
            )?)
        };
        Ok(NewTaskRow {
            kind: K::KIND.as_str(),
            display_name: &self.display_name,
            payload_json,
            steps_json,
            dedupe_key: self.dedupe_key.as_deref(),
            target: self.target.as_deref(),
            subject: self.subject.as_deref(),
        })
    }
}

/// `value` as JSON, or the `field` that does not serialize.
pub(crate) fn to_json(
    field: TaskField,
    value: &impl serde::Serialize,
) -> Result<String, TaskStoreError> {
    serde_json::to_string(value).map_err(|source| TaskStoreError::Json {
        field,
        source: aster_forge_utils::json::JsonCodecError::encode(source),
    })
}
