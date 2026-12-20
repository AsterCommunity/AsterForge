//! Cleanup budget boundaries on a paused clock and, on Unix, against real children.
use crate::{CLEANUP_BUDGET, bounded_cleanup};
#[cfg(unix)]
use crate::{DirectChild, ProcessTree, cleanup};
use std::io;
use std::time::Duration;

/// A test-side bound so a missing cleanup timeout fails an assertion instead of hanging the
/// test process. The paused clock never reaches it while the cleanup budget works.
async fn guarded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("the cleanup budget must end the wait")
}

#[tokio::test(start_paused = true)]
async fn one_budget_covers_every_cleanup_step() {
    let started = tokio::time::Instant::now();
    // The first step (the direct-child re-wait) consumes 1.5s, then the second step (the tree
    // barrier) never finishes: the whole cleanup must stop at the shared 2s budget.
    let outcome = guarded(bounded_cleanup(async {
        tokio::time::sleep(CLEANUP_BUDGET.saturating_sub(Duration::from_millis(500))).await;
        std::future::pending::<io::Result<()>>().await
    }))
    .await;
    let error = outcome.expect_err("the second cleanup step outlives the shared budget");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(started.elapsed(), CLEANUP_BUDGET);
}

#[tokio::test(start_paused = true)]
async fn cleanup_inside_the_budget_returns_its_own_result() {
    bounded_cleanup(async { Ok(()) })
        .await
        .expect("a finished cleanup succeeds");
    let error = bounded_cleanup(async {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "reap failed",
        ))
    })
    .await
    .expect_err("a cleanup failure within the budget is reported as itself");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

#[cfg(unix)]
fn live_tree() -> ProcessTree {
    use std::process::Stdio;

    let mut command = tokio::process::Command::new("/bin/sleep");
    command
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let child = command.spawn().expect("spawn the fixture sleeper");
    let identity = child.id().expect("the fixture child has a PID");
    ProcessTree {
        child: Box::new(child),
        identity,
    }
}

#[cfg(unix)]
async fn stop_tree(mut tree: ProcessTree) {
    tree.start_kill().expect("kill the fixture sleeper");
    tree.wait_direct().await.expect("reap the fixture sleeper");
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_direct_wait_that_never_finishes_is_bounded_by_the_cleanup_budget() {
    let mut tree = live_tree();
    let started = tokio::time::Instant::now();
    let outcome = guarded(cleanup(&mut tree, DirectChild::Unreaped)).await;
    let error = outcome.expect_err("a live child is never reaped within the budget");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(started.elapsed(), CLEANUP_BUDGET);
    stop_tree(tree).await;
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_live_process_group_that_never_empties_is_bounded_by_the_cleanup_budget() {
    let mut tree = live_tree();
    let started = tokio::time::Instant::now();
    let outcome = guarded(cleanup(&mut tree, DirectChild::Reaped)).await;
    let error = outcome.expect_err("a live process group never empties within the budget");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(started.elapsed(), CLEANUP_BUDGET);
    stop_tree(tree).await;
}
