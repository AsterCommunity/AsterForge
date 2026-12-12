//! The task temp directory layout and cleanup.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use aster_forge_utils::fs::cleanup_temp_dir;

use super::{cleanup_task_temp_dir_for_task, task_temp_dir};

static TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn unique_temp_path(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "aster-forge-tasks-{label}-{}-{}",
        std::process::id(),
        TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ))
}

#[test]
fn a_tasks_directory_is_under_the_root() {
    let dir = task_temp_dir(std::path::Path::new("data/.tmp"), 42);
    assert_eq!(dir, PathBuf::from("data/.tmp/tasks/42"));
}

#[cfg(feature = "store")]
#[test]
fn an_attempts_directory_nests_under_its_tasks() {
    let path = super::task_token_temp_dir(
        std::path::Path::new("data/.tmp"),
        42,
        crate::ProcessingToken::new(7),
    );
    assert_eq!(path, PathBuf::from("data/.tmp/tasks/42/7"));
}

#[tokio::test]
async fn cleanup_task_temp_dir_for_task_removes_all_token_dirs() {
    let root = unique_temp_path("task-cleanup");
    let root = root.as_path();
    for token in ["7", "8"] {
        tokio::fs::create_dir_all(task_temp_dir(root, 42).join(token))
            .await
            .expect("an attempt's directory");
    }
    cleanup_task_temp_dir_for_task(root, 42).await;
    assert!(!task_temp_dir(root, 42).exists());
    cleanup_temp_dir(root).await;
}
