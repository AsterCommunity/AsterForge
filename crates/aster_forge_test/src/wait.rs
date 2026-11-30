//! Readiness polling helpers for integration tests.

use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;

/// Polls `check` until it returns `true` or `timeout` elapses.
///
/// Returns whether the condition was observed before the deadline. Each check runs with the
/// remaining budget and a check is only started before the deadline. A check still pending at
/// the deadline is cancelled, and a success observed at or after the deadline does not count,
/// so a slow probe can never extend the wait or succeed late.
pub async fn wait_until<F, Fut>(timeout: Duration, interval: Duration, mut check: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        // `timeout_at` polls the check before the timer, so a check that becomes ready after
        // the deadline still returns `Ok`; the clock decides whether the success counts.
        if let Ok(true) = tokio::time::timeout_at(deadline, check()).await {
            return Instant::now() < deadline;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        tokio::time::sleep(interval.min(deadline - now)).await;
    }
    false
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

    #[tokio::test]
    async fn wait_until_cancels_a_check_still_pending_at_the_deadline() {
        let started = std::time::Instant::now();
        let ready = wait_until(
            Duration::from_millis(50),
            Duration::from_millis(5),
            || async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                true
            },
        )
        .await;

        assert!(!ready, "a late success must not count");
        assert!(started.elapsed() < Duration::from_secs(1));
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
    async fn wait_until_times_out_when_condition_never_holds() {
        let ready = wait_until(
            Duration::from_millis(30),
            Duration::from_millis(5),
            || async { false },
        )
        .await;

        assert!(!ready);
    }
}
