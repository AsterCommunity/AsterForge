//! Readiness polling helpers for integration tests.

use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;

/// Polls `check` until it returns `true` or `timeout` elapses.
///
/// Returns whether the condition was observed before the deadline. A check is only started
/// before the deadline, and when the deadline and the check become ready together the deadline
/// wins and the check is dropped. A thread preempted right before the deadline can still poll
/// a check once after it; any result observed at or after the deadline does not count. Cancellation happens at await points, so a check that
/// blocks the thread instead of yielding (for example `std::thread::sleep` or blocking I/O)
/// still delays the return until it yields; its late result is then discarded.
pub async fn wait_until<F, Fut>(timeout: Duration, interval: Duration, mut check: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    wait_for(timeout, interval, || {
        let check = check();
        async move { check.await.then_some(()) }
    })
    .await
    .is_some()
}

/// Polls `attempt` until it yields a value or `timeout` elapses, under the same deadline
/// rules as [`wait_until`]: attempts start only before the deadline, at most one late poll can
/// happen after a preemption, and a value observed at or after the deadline is discarded.
pub(crate) async fn wait_for<T, F, Fut>(
    timeout: Duration,
    interval: Duration,
    mut attempt: F,
) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let outcome = tokio::select! {
            biased;
            () = tokio::time::sleep_until(deadline) => return None,
            outcome = attempt() => outcome,
        };
        if let Some(value) = outcome {
            return (Instant::now() < deadline).then_some(value);
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        tokio::time::sleep(interval.min(deadline - now)).await;
    }
    None
}

/// Runs async cleanup from a synchronous `Drop`, bounded by `timeout`.
///
/// `Drop` may run inside or outside a runtime, and a task spawned onto a test's runtime may
/// never run because the runtime shuts down when the test returns. The cleanup therefore gets
/// its own thread and current-thread runtime, and the caller waits for it at most `timeout`.
/// Every failure (no thread, no runtime, a panic, an error, the timeout) is logged with
/// `what` and never panics, since the caller may already be unwinding. At the deadline the
/// cleanup future is dropped on its own thread, which then ends; a statement the cleanup had
/// already sent to a server may still complete there.
#[cfg(any(
    feature = "redis",
    feature = "redis-native-tls",
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
pub(crate) fn finish_from_drop<F>(what: &str, timeout: Duration, cleanup: F) -> bool
where
    F: Future<Output = Result<(), String>> + Send + 'static,
{
    let (done, finished) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().spawn(move || {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("could not build a cleanup runtime: {error}"))
                .and_then(|runtime| {
                    // The deadline also stops the cleanup itself, so a hung cleanup never
                    // leaves a thread and its state behind.
                    runtime
                        .block_on(async { tokio::time::timeout(timeout, cleanup).await })
                        .unwrap_or_else(|_| {
                            Err(format!("did not finish within {}s", timeout.as_secs()))
                        })
                })
        }))
        .unwrap_or_else(|_| Err("the cleanup panicked".to_owned()));
        let _ = done.send(outcome);
    });
    let outcome = match spawned {
        Ok(_) => finished
            // A little slack over the task's own deadline for it to report its timeout.
            .recv_timeout(timeout + Duration::from_secs(1))
            .unwrap_or_else(|_| Err(format!("did not finish within {}s", timeout.as_secs()))),
        Err(error) => Err(format!("could not spawn a cleanup thread: {error}")),
    };
    match outcome {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, "{what} failed");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::wait_until;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[tokio::test]
    async fn wait_until_returns_true_once_condition_holds() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let ready = wait_until(
            Duration::from_secs(1),
            Duration::from_millis(5),
            move || {
                let counter = counter.clone();
                async move { counter.fetch_add(1, Ordering::SeqCst) + 1 >= 3 }
            },
        )
        .await;

        assert!(ready);
        assert!(attempts.load(Ordering::SeqCst) >= 3);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_until_cancels_a_check_still_pending_at_the_deadline() {
        /// Records that the pending check was dropped (cancelled).
        struct Dropped(Arc<AtomicUsize>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicUsize::new(0));
        let started = tokio::time::Instant::now();
        let ready = wait_until(Duration::from_millis(50), Duration::from_millis(5), || {
            let guard = Dropped(dropped.clone());
            async move {
                let _guard = guard;
                tokio::time::sleep(Duration::from_secs(5)).await;
                true
            }
        })
        .await;

        assert!(!ready, "a late success must not count");
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            1,
            "the pending check was cancelled"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the deadline, not the check, ended the wait"
        );
    }

    #[tokio::test]
    async fn wait_until_rejects_a_success_observed_after_the_deadline() {
        // The check is ready on its first poll but only finishes after the window closed.
        let late = wait_until(
            Duration::from_millis(20),
            Duration::from_millis(5),
            || async {
                std::thread::sleep(Duration::from_millis(40));
                true
            },
        )
        .await;
        assert!(!late, "a success after the deadline must not count");

        let within = wait_until(Duration::from_secs(1), Duration::from_millis(5), || async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            true
        })
        .await;
        assert!(within, "a success inside the window counts");
        assert!(!wait_until(Duration::ZERO, Duration::from_millis(5), || async { true }).await);
    }

    #[tokio::test]
    async fn wait_until_does_not_poll_a_check_once_the_deadline_is_ready() {
        use std::sync::atomic::AtomicBool;
        // The check's timer fires at (or just after) the wait deadline; the deadline must win
        // and the check must never run past its await point.
        let passed_await = Arc::new(AtomicBool::new(false));
        let flag = passed_await.clone();
        let window = Duration::from_millis(30);
        let ready = wait_until(window, Duration::from_millis(5), move || {
            let flag = flag.clone();
            // Taken after `wait_until` fixed its deadline, so this wakes at the same timer tick
            // as the deadline or later, never before it.
            let check_deadline = tokio::time::Instant::now() + window;
            async move {
                tokio::time::sleep_until(check_deadline).await;
                flag.store(true, Ordering::SeqCst);
                true
            }
        })
        .await;

        assert!(!ready);
        assert!(
            !passed_await.load(Ordering::SeqCst),
            "the check must not run past its await point after the deadline"
        );
    }

    #[tokio::test]
    async fn wait_for_returns_a_value_inside_the_window_and_rejects_a_late_one() {
        use super::wait_for;
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let within = wait_for(
            Duration::from_secs(1),
            Duration::from_millis(5),
            move || {
                let counter = counter.clone();
                async move { (counter.fetch_add(1, Ordering::SeqCst) >= 2).then_some(8025_u16) }
            },
        )
        .await;
        assert_eq!(
            within,
            Some(8025),
            "a value found inside the window is returned"
        );

        let late = wait_for(
            Duration::from_millis(20),
            Duration::from_millis(5),
            || async {
                // Ready on its first poll, but only after the window closed.
                std::thread::sleep(Duration::from_millis(40));
                Some(8025_u16)
            },
        )
        .await;
        assert_eq!(
            late, None,
            "a value observed after the deadline is discarded"
        );
    }

    #[tokio::test]
    async fn wait_until_times_out_when_condition_never_holds() {
        let ready = wait_until(
            Duration::from_millis(30),
            Duration::from_millis(5),
            || async { false },
        )
        .await;

        assert!(!ready);
    }

    #[cfg(any(
        feature = "redis",
        feature = "redis-native-tls",
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls"
    ))]
    #[tokio::test]
    async fn drop_cleanup_completes_inside_a_test_runtime_and_is_bounded() {
        use super::finish_from_drop;
        struct Dropped(Arc<AtomicUsize>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let done = Arc::new(AtomicUsize::new(0));
        let counter = done.clone();
        // Called from inside this test's runtime, as a `Drop` in a test would be.
        assert!(finish_from_drop(
            "test cleanup",
            Duration::from_secs(5),
            async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        ));
        assert_eq!(
            done.load(Ordering::SeqCst),
            1,
            "the cleanup ran before returning"
        );
        assert!(!finish_from_drop(
            "failing cleanup",
            Duration::from_secs(5),
            async { Err("refused".to_owned()) }
        ));
        assert!(!finish_from_drop(
            "panicking cleanup",
            Duration::from_secs(5),
            async { panic!("cleanup bug") }
        ));
        // A hung cleanup is dropped at the deadline, not left running.
        let dropped = Arc::new(AtomicUsize::new(0));
        let guard = Dropped(dropped.clone());
        let started = std::time::Instant::now();
        assert!(!finish_from_drop(
            "hanging cleanup",
            Duration::from_millis(100),
            async move {
                let _guard = guard;
                std::future::pending::<Result<(), String>>().await
            }
        ));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the wait is bounded"
        );
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            1,
            "the hung cleanup was dropped"
        );
    }
}
