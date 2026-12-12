#![expect(
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]
use std::time::Duration;

use chrono::Utc;
use std::sync::{Arc, Barrier};
use tokio_util::sync::CancellationToken;

use super::{LeaseTtl, TaskExecutionContext, TaskLease, TaskLeaseGuard};

#[test]
fn lease_guard_reports_lost_lease_after_mark_lost() {
    let guard = TaskLeaseGuard::new(TaskLease::new(7, 2), Duration::from_mins(1));

    let error = guard.mark_lost();

    assert!(error.is_task_lease_lost());
    assert!(
        guard
            .ensure_active()
            .is_err_and(|error| error.is_task_lease_lost())
    );
}

#[test]
fn lease_guard_reports_renewal_timeout() {
    let guard = TaskLeaseGuard::new(TaskLease::new(7, 2), Duration::ZERO);

    let error = guard.ensure_active().expect_err("lease should time out");

    assert!(error.is_task_lease_renewal_timed_out());
}

#[test]
fn lease_guard_observes_shutdown_token() {
    let shutdown_token = CancellationToken::new();
    let guard = TaskLeaseGuard::with_shutdown_token(
        TaskLease::new(7, 2),
        Duration::from_mins(1),
        shutdown_token.clone(),
    );

    shutdown_token.cancel();

    assert!(
        guard
            .ensure_active()
            .is_err_and(|error| error.is_task_worker_shutdown_requested())
    );
}

#[tokio::test]
async fn execution_context_sleep_returns_on_shutdown() {
    let shutdown_token = CancellationToken::new();
    let context = TaskExecutionContext::new(
        TaskLease::new(7, 2),
        Duration::from_mins(1),
        shutdown_token.clone(),
    );

    shutdown_token.cancel();
    let error = context
        .sleep_or_shutdown(Duration::from_mins(1))
        .await
        .expect_err("sleep should stop for shutdown");

    assert!(error.is_task_worker_shutdown_requested());
}

#[test]
fn lease_timing_matches_yggdrasil_and_drive_policy() {
    let now = chrono::DateTime::<Utc>::from_timestamp(1_800_000_000, 0).expect("a valid time");
    let minute = LeaseTtl::secs::<60>();

    assert_eq!(minute.expires_at(now), now + chrono::Duration::seconds(60));
    assert_eq!(
        minute.stale_before(now),
        now - chrono::Duration::seconds(60)
    );
    assert_eq!(
        minute.renewal_timeout(Duration::from_secs(10)),
        Duration::from_secs(50)
    );
    let second = LeaseTtl::secs::<1>();
    assert_eq!(
        second.renewal_timeout(Duration::from_secs(10)),
        Duration::from_secs(1)
    );
}

/// The compile-time constructor builds the same lease as the run-time one, at both ends of
/// the range (#435); one second past a day is refused at run time.
#[test]
fn a_constant_lease_equals_the_run_time_one() {
    const MINUTE: LeaseTtl = LeaseTtl::secs::<60>();
    assert_eq!(MINUTE.as_duration(), Duration::from_mins(1));
    let secs = |secs: u32| LeaseTtl::from_secs(std::num::NonZeroU32::new(secs).expect("not zero"));
    assert_eq!(Ok(LeaseTtl::secs::<1>()), secs(1));
    assert_eq!(Ok(LeaseTtl::secs::<86_400>()), secs(86_400));
    assert_eq!(secs(86_401), Err(super::LeaseTooLong { max_secs: 86_400 }));
    assert_eq!(
        LeaseTtl::from_secs(std::num::NonZeroU32::MAX),
        Err(super::LeaseTooLong { max_secs: 86_400 })
    );
}

#[test]
fn lease_times_saturate_inside_the_stored_range() {
    let longest = LeaseTtl::secs::<86_400>();
    assert_eq!(
        longest.expires_at(aster_forge_utils::time::LATEST_STORABLE),
        aster_forge_utils::time::LATEST_STORABLE
    );
    assert_eq!(
        longest.stale_before(chrono::DateTime::<Utc>::MIN_UTC),
        chrono::DateTime::<Utc>::MIN_UTC
    );
}
#[tokio::test]
async fn user_cancellation_interrupts_sleep_and_pending_io_waits() {
    let context = super::TaskExecutionContext::new(
        TaskLease::new(1, 1),
        Duration::from_mins(1),
        CancellationToken::new(),
    );
    let sleeping = context.clone();
    let waiting = context.clone();
    let sleep =
        tokio::spawn(async move { sleeping.sleep_or_shutdown(Duration::from_hours(1)).await });
    let io = tokio::spawn(async move { waiting.stop_requested().await });
    let _ = context.lease_guard().mark_cancel_requested();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), sleep)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err()
            .is_task_cancellation_requested()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(1), io)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err()
            .is_task_cancellation_requested()
    );
}

#[tokio::test(start_paused = true)]
async fn renewal_timeout_interrupts_sleep_and_pending_io_waits() {
    let context = super::TaskExecutionContext::new(
        TaskLease::new(2, 1),
        Duration::from_millis(20),
        CancellationToken::new(),
    );
    let sleeping = context.clone();
    let waiting = context.clone();
    let sleep =
        tokio::spawn(async move { sleeping.sleep_or_shutdown(Duration::from_secs(1)).await });
    let io = tokio::spawn(async move { waiting.stop_requested().await });
    let sleep_error = tokio::time::timeout(Duration::from_secs(1), sleep)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    let io_error = tokio::time::timeout(Duration::from_secs(1), io)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(sleep_error.is_task_lease_renewal_timed_out());
    assert!(io_error.is_task_lease_renewal_timed_out());
}

#[tokio::test(start_paused = true)]
async fn renewal_wait_timer_restarts_after_a_concurrent_heartbeat() {
    let context = super::TaskExecutionContext::new(
        TaskLease::new(3, 2),
        Duration::from_millis(80),
        CancellationToken::new(),
    );
    let waiting = context.clone();
    let io = tokio::spawn(async move { waiting.stop_requested().await });
    tokio::task::yield_now().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    context.lease_guard().record_renewed();
    tokio::time::sleep(Duration::from_millis(50)).await;
    tokio::task::yield_now().await;
    assert!(
        !io.is_finished(),
        "renewal must keep the original I/O wait alive"
    );
    let error = tokio::time::timeout(Duration::from_secs(1), io)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.is_task_lease_renewal_timed_out());
}

#[tokio::test]
async fn poisoned_lease_state_lock_recovers_and_clears_pending_io() {
    let context = super::TaskExecutionContext::new(
        TaskLease::new(4, 2),
        Duration::from_secs(1),
        CancellationToken::new(),
    );
    let guard = context.lease_guard().clone();
    let failed = Arc::new(Barrier::new(2));
    let thread_failed = failed.clone();
    let lock = guard.state.clone();
    let thread = std::thread::spawn(move || {
        let _ = std::panic::catch_unwind(|| {
            let _state = lock.lock().unwrap();
            thread_failed.wait();
            panic!("poison the lease state lock");
        });
    });
    failed.wait();
    thread.join().unwrap();
    assert!(guard.ensure_active().is_ok());
    let error = guard.mark_lost();
    assert!(error.is_task_lease_lost());
    assert!(
        context
            .stop_requested()
            .await
            .unwrap_err()
            .is_task_lease_lost()
    );
}
#[tokio::test(start_paused = true)]
async fn renewed_lease_preserves_original_sleep_deadline_and_explicit_stop_wakes_io() {
    let context = TaskExecutionContext::new(
        TaskLease::new(5, 2),
        Duration::from_millis(80),
        CancellationToken::new(),
    );
    let sleeping = context.clone();
    let waiting = context.clone();
    let started = tokio::time::Instant::now();
    let sleep =
        tokio::spawn(async move { sleeping.sleep_or_shutdown(Duration::from_millis(110)).await });
    let io = tokio::spawn(async move { waiting.stop_requested().await });
    tokio::task::yield_now().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    context.lease_guard().record_renewed();
    assert!(sleep.await.unwrap().is_ok());
    assert_eq!(started.elapsed(), Duration::from_millis(110));
    assert!(!io.is_finished());
    assert!(
        context
            .lease_guard()
            .mark_shutdown_requested()
            .is_task_worker_shutdown_requested()
    );
    assert!(
        io.await
            .unwrap()
            .unwrap_err()
            .is_task_worker_shutdown_requested()
    );
}
#[tokio::test(start_paused = true)]
async fn pending_heartbeat_rpc_cannot_keep_an_expired_handler_alive() {
    struct PendingStore {
        entered: std::sync::Arc<tokio::sync::Notify>,
        dropped: CancellationToken,
    }
    #[async_trait::async_trait]
    impl crate::TaskHeartbeatStore for PendingStore {
        type Error = crate::TaskCoreError;
        async fn touch_task_heartbeat(
            &self,
            _lease: TaskLease,
            _lease_ttl: LeaseTtl,
        ) -> crate::Result<crate::TaskHeartbeatOutcome> {
            let _rpc_dropped = self.dropped.clone().drop_guard();
            self.entered.notify_one();
            std::future::pending().await
        }
    }
    let context = TaskExecutionContext::new(
        TaskLease::new(6, 2),
        Duration::from_millis(50),
        CancellationToken::new(),
    );
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let dropped = CancellationToken::new();
    let stop = CancellationToken::new();
    let handle = crate::spawn_task_heartbeat_with_interval(
        PendingStore {
            entered: entered.clone(),
            dropped: dropped.clone(),
        },
        context.lease_guard().clone(),
        stop.clone(),
        Duration::from_millis(10),
        LeaseTtl::secs::<60>(),
    );
    entered.notified().await;
    let error = tokio::time::timeout(Duration::from_secs(1), context.stop_requested())
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.is_task_lease_renewal_timed_out());
    assert!(
        !dropped.is_cancelled(),
        "the heartbeat store is still pending when the handler stops"
    );
    crate::queue::heartbeat::stop_task_heartbeat(stop, handle).await;
    assert!(
        dropped.is_cancelled(),
        "shutdown joins and drops the pending heartbeat RPC"
    );
}
