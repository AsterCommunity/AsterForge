//! Temporary directory layout and helpers for background task artifacts.
//!
//! Task workers often write intermediate files under a token-scoped directory. This module owns
//! that layout (`<temp_root>/tasks/<task_id>/<processing_token>`) together with the prepare and
//! cleanup mechanics, while products keep ownership of when a task is allowed to create or delete
//! artifacts. Generic best-effort cleanup lives in `aster_forge_utils::fs`.

use aster_forge_utils::fs::cleanup_temp_dir;
use aster_forge_utils::paths::join_path;

use crate::{Result, TaskCoreError, TaskLease};

/// Returns the temporary directory for every artifact of one persisted task id.
#[must_use]
pub fn task_temp_dir(temp_root: &str, task_id: i64) -> String {
    join_path(temp_root, &format!("tasks/{task_id}"))
}

/// Returns the temporary directory for one task processing lease.
///
/// The processing token keeps artifacts from separate leases isolated when an old worker wakes up
/// after a newer lease has already started.
#[must_use]
pub fn task_token_temp_dir(temp_root: &str, lease: TaskLease) -> String {
    join_path(
        &task_temp_dir(temp_root, lease.task_id),
        &lease.processing_token.to_string(),
    )
}

/// Prepares the token-scoped temporary directory for one claimed task lease under `temp_root`:
/// removes what an earlier attempt with the same token left, then creates the directory and
/// returns its path. The removal is best effort ([`cleanup_task_temp_dir_for_lease`]): when it
/// fails (logged at WARN), the directory is created over what is left, so the task may find an
/// earlier attempt's files there.
///
/// # Errors
///
/// Returns [`TaskCoreError::Io`] when creating the directory fails.
pub async fn prepare_task_temp_dir(temp_root: &str, lease: TaskLease) -> Result<String> {
    aster_forge_logging::trace!(
        task_id = lease.task_id,
        processing_token = lease.processing_token,
        "preparing background task temp dir"
    );
    cleanup_task_temp_dir_for_lease(temp_root, lease).await;
    let task_temp_dir = task_token_temp_dir(temp_root, lease);
    tokio::fs::create_dir_all(&task_temp_dir)
        .await
        .map_err(|source| TaskCoreError::Io {
            operation: "creating the task temp dir",
            source,
        })?;
    aster_forge_logging::trace!(
        task_id = lease.task_id,
        processing_token = lease.processing_token,
        "prepared background task temp dir"
    );
    Ok(task_temp_dir)
}

/// Removes the token-scoped temporary directory of one claimed task lease under `temp_root`.
///
/// Best effort, like [`aster_forge_utils::fs::cleanup_temp_dir`]: a missing directory is not an
/// error, and any other failure is logged at WARN and leaves the directory for the next cleanup.
pub async fn cleanup_task_temp_dir_for_lease(temp_root: &str, lease: TaskLease) {
    aster_forge_logging::trace!(
        task_id = lease.task_id,
        processing_token = lease.processing_token,
        "cleaning background task temp dir for lease"
    );
    cleanup_temp_dir(task_token_temp_dir(temp_root, lease)).await;
}

/// Removes every temporary artifact directory of one persisted task id under `temp_root`.
///
/// Best effort, like [`cleanup_task_temp_dir_for_lease`].
pub async fn cleanup_task_temp_dir_for_task(temp_root: &str, task_id: i64) {
    aster_forge_logging::trace!(task_id, "cleaning background task temp dir");
    cleanup_temp_dir(task_temp_dir(temp_root, task_id)).await;
}

#[cfg(test)]
mod tests;
