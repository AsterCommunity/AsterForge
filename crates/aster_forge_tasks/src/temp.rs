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

/// Prepares the token-scoped temporary directory for one claimed task lease.
///
/// # Errors
///
/// Returns [`TaskCoreError`] when the lease path is invalid or directory creation fails.
pub async fn prepare_task_temp_dir_in_root(temp_root: &str, lease: TaskLease) -> Result<String> {
    aster_forge_logging::debug!(
        task_id = lease.task_id,
        processing_token = lease.processing_token,
        "preparing background task temp dir"
    );
    cleanup_task_temp_dir_for_lease_in_root(temp_root, lease).await?;
    let task_temp_dir = task_token_temp_dir(temp_root, lease);
    tokio::fs::create_dir_all(&task_temp_dir)
        .await
        .map_err(|source| TaskCoreError::Io {
            operation: "creating the task temp dir",
            source,
        })?;
    aster_forge_logging::debug!(
        task_id = lease.task_id,
        processing_token = lease.processing_token,
        "prepared background task temp dir"
    );
    Ok(task_temp_dir)
}

/// Cleans the token-scoped temporary directory for one claimed task lease.
///
/// # Errors
///
/// Returns [`TaskCoreError`] when the lease path is invalid or cleanup fails.
pub async fn cleanup_task_temp_dir_for_lease_in_root(
    temp_root: &str,
    lease: TaskLease,
) -> Result<()> {
    aster_forge_logging::debug!(
        task_id = lease.task_id,
        processing_token = lease.processing_token,
        "cleaning background task temp dir for lease"
    );
    cleanup_temp_dir(task_token_temp_dir(temp_root, lease)).await;
    Ok(())
}

/// Cleans every temporary artifact directory for one persisted task id.
///
/// # Errors
///
/// Returns [`TaskCoreError`] when the task path is invalid or cleanup fails.
pub async fn cleanup_task_temp_dir_for_task_in_root(temp_root: &str, task_id: i64) -> Result<()> {
    aster_forge_logging::debug!(task_id, "cleaning background task temp dir in root");
    cleanup_temp_dir(task_temp_dir(temp_root, task_id)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use aster_forge_utils::fs::cleanup_temp_dir;

    use crate::TaskLease;

    use super::{
        cleanup_task_temp_dir_for_lease_in_root, cleanup_task_temp_dir_for_task_in_root,
        prepare_task_temp_dir_in_root, task_temp_dir, task_token_temp_dir,
    };

    static TEMP_ID: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_path(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "aster-forge-tasks-{label}-{}-{}",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn assert_no_double_slash(path: &str) {
        assert!(
            !path.contains("//"),
            "path should not contain double slashes: {path}"
        );
    }

    #[test]
    fn task_temp_dir_does_not_emit_double_slashes() {
        let dir = task_temp_dir("data/.tmp///", 42);
        assert_eq!(dir, "data/.tmp/tasks/42");
        assert_no_double_slash(&dir);
    }

    #[test]
    fn task_token_temp_dir_nests_under_task_root() {
        let path = task_token_temp_dir("data/.tmp///", TaskLease::new(42, 7));
        assert_eq!(path, "data/.tmp/tasks/42/7");
        assert_no_double_slash(&path);
    }

    #[tokio::test]
    async fn prepare_task_temp_dir_creates_token_scoped_directory() {
        let root = unique_temp_path("prepare");
        let lease = TaskLease::new(42, 7);

        let prepared = prepare_task_temp_dir_in_root(root.to_str().unwrap(), lease)
            .await
            .expect("task temp dir should be prepared");

        assert_eq!(prepared, task_token_temp_dir(root.to_str().unwrap(), lease));
        assert!(PathBuf::from(&prepared).is_dir());
        cleanup_temp_dir(&root).await;
    }

    #[tokio::test]
    async fn cleanup_task_temp_dir_for_lease_removes_only_token_dir() {
        let root = unique_temp_path("lease-cleanup");
        let lease = TaskLease::new(42, 7);
        let keep = task_token_temp_dir(root.to_str().unwrap(), TaskLease::new(42, 8));
        let remove = prepare_task_temp_dir_in_root(root.to_str().unwrap(), lease)
            .await
            .expect("task temp dir should be prepared");
        tokio::fs::create_dir_all(&keep).await.unwrap();

        cleanup_task_temp_dir_for_lease_in_root(root.to_str().unwrap(), lease)
            .await
            .expect("lease cleanup should succeed");

        assert!(!PathBuf::from(remove).exists());
        assert!(PathBuf::from(&keep).is_dir());
        cleanup_temp_dir(&root).await;
    }

    #[tokio::test]
    async fn cleanup_task_temp_dir_for_task_removes_all_token_dirs() {
        let root = unique_temp_path("task-cleanup");
        let lease = TaskLease::new(42, 7);
        prepare_task_temp_dir_in_root(root.to_str().unwrap(), lease)
            .await
            .expect("task temp dir should be prepared");

        cleanup_task_temp_dir_for_task_in_root(root.to_str().unwrap(), 42)
            .await
            .expect("task cleanup should succeed");

        assert!(!PathBuf::from(task_temp_dir(root.to_str().unwrap(), 42)).exists());
        cleanup_temp_dir(&root).await;
    }
}
