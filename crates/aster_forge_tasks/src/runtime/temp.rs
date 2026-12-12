//! Temporary directory layout and helpers for background task artifacts.
//!
//! A handler writes intermediate files under its attempt's directory
//! (`<temp_root>/tasks/<task_id>/<processing_token>`, `TaskContext::temp_dir`); the consumer
//! removes it after the attempt and the task's whole directory once the task ends. Generic
//! best-effort cleanup lives in `aster_forge_utils::fs`.

use aster_forge_utils::fs::cleanup_temp_dir;
use aster_forge_utils::paths::join_path;

/// Returns the temporary directory for every artifact of one persisted task id.
#[must_use]
pub fn task_temp_dir(temp_root: &str, task_id: i64) -> String {
    join_path(temp_root, &format!("tasks/{task_id}"))
}

/// The scratch directory of one attempt: the claim's processing token keeps an old worker that
/// wakes up after a newer claim out of the newer attempt's files.
#[cfg(feature = "store")]
pub(crate) fn task_token_temp_dir(
    temp_root: &str,
    task_id: i64,
    token: crate::ProcessingToken,
) -> String {
    join_path(&task_temp_dir(temp_root, task_id), &token.get().to_string())
}

/// Removes every temporary artifact directory of one persisted task id under `temp_root`.
///
/// Best effort, like [`aster_forge_utils::fs::cleanup_temp_dir`]: a missing directory is not an
/// error, and any other failure is logged at WARN and leaves the directory for the next cleanup.
pub async fn cleanup_task_temp_dir_for_task(temp_root: &str, task_id: i64) {
    aster_forge_logging::trace!(task_id, "cleaning background task temp dir");
    cleanup_temp_dir(task_temp_dir(temp_root, task_id)).await;
}

#[cfg(test)]
mod tests;
