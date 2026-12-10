//! The task temp directory layout, prepare and cleanup.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use aster_forge_utils::fs::cleanup_temp_dir;

use crate::TaskLease;

use super::{
    cleanup_task_temp_dir_for_lease, cleanup_task_temp_dir_for_task, prepare_task_temp_dir,
    task_temp_dir, task_token_temp_dir,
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

    let prepared = prepare_task_temp_dir(root.to_str().unwrap(), lease)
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
    let remove = prepare_task_temp_dir(root.to_str().unwrap(), lease)
        .await
        .expect("task temp dir should be prepared");
    tokio::fs::create_dir_all(&keep).await.unwrap();

    cleanup_task_temp_dir_for_lease(root.to_str().unwrap(), lease).await;

    assert!(!PathBuf::from(remove).exists());
    assert!(PathBuf::from(&keep).is_dir());
    cleanup_temp_dir(&root).await;
}

#[tokio::test]
async fn cleanup_task_temp_dir_for_task_removes_all_token_dirs() {
    let root = unique_temp_path("task-cleanup");
    let lease = TaskLease::new(42, 7);
    prepare_task_temp_dir(root.to_str().unwrap(), lease)
        .await
        .expect("task temp dir should be prepared");

    cleanup_task_temp_dir_for_task(root.to_str().unwrap(), 42).await;

    assert!(!PathBuf::from(task_temp_dir(root.to_str().unwrap(), 42)).exists());
    cleanup_temp_dir(&root).await;
}
