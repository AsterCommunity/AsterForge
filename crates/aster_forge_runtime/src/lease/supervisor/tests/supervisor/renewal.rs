//! Bounded renewal retries before the local deadline (#899), on paused time.

use super::*;

#[tokio::test(start_paused = true)]
async fn transient_renewal_errors_retry_before_the_deadline_without_stopping_work() {
    let store = Arc::new(TestLeaseStore::default());
    store
        .script_renewals([
            RenewStep::Return(Err(TestLeaseError)),
            RenewStep::Return(Err(TestLeaseError)),
            RenewStep::Return(Ok(FencedWrite::Applied)),
        ])
        .await;
    let log = WorkloadLog::default();
    let shutdown = CancellationToken::new();
    let started = Instant::now();
    let handle = spawn_supervisor(
        store.clone(),
        deadline_config(),
        shutdown.clone(),
        log.clone(),
    );

    tokio::time::sleep_until(started + Duration::from_secs(40)).await;
    settle().await;
    assert_eq!(
        log.generations(),
        vec![1],
        "the workload is never restarted"
    );
    assert_eq!(log.cancelled_at(), Vec::<Instant>::new());
    assert_eq!(log.stops.load(Ordering::SeqCst), 0);
    // 10s fails, retries at 11s and 12s, which succeeds and schedules the next regular renewal
    // at 22s and 32s.
    assert_eq!(
        *store.renewal_instants.lock().await,
        vec![
            started + Duration::from_secs(10),
            started + Duration::from_secs(11),
            started + Duration::from_secs(12),
            started + Duration::from_secs(22),
            started + Duration::from_secs(32),
        ]
    );
    assert_eq!(store.renewals.load(Ordering::SeqCst), 5);
    shutdown.cancel();
    handle.await.expect("supervisor should join");
}

#[tokio::test(start_paused = true)]
async fn persistent_renewal_errors_retry_every_retry_interval_until_the_deadline() {
    let store = Arc::new(TestLeaseStore::default());
    store
        .script_renewals((0..32).map(|_| RenewStep::Return(Err(TestLeaseError))))
        .await;
    let log = WorkloadLog::default();
    let shutdown = CancellationToken::new();
    let started = Instant::now();
    let handle = spawn_supervisor(
        store.clone(),
        deadline_config(),
        shutdown.clone(),
        log.clone(),
    );

    tokio::time::sleep_until(started + DEADLINE - TICK).await;
    settle().await;
    assert!(
        log.cancelled_at().is_empty(),
        "one tick before the deadline"
    );
    assert_eq!(log.stops.load(Ordering::SeqCst), 0);
    let instants = store.renewal_instants.lock().await.clone();
    assert_eq!(
        instants,
        (10..24)
            .map(|second| started + Duration::from_secs(second))
            .collect::<Vec<_>>(),
        "one attempt per second from 10s through 23s; the attempt scheduled at the deadline itself is not made"
    );

    tokio::time::sleep_until(started + DEADLINE).await;
    settle().await;
    assert_eq!(log.cancelled_at(), vec![started + DEADLINE]);
    assert_eq!(log.stops.load(Ordering::SeqCst), 1);
    assert_eq!(
        log.generations(),
        vec![1, 2],
        "the same owner reacquires after the deadline stop"
    );
    shutdown.cancel();
    handle.await.expect("supervisor should join");
}

#[tokio::test(start_paused = true)]
async fn a_short_lease_cancels_at_its_margin_between_two_retries() {
    // Match the scheduled group's real-store test. The last retry at 1.8 s fails;
    // waiting for another retry at 1.95 s would miss the 1.9 s local deadline.
    let config = deadline_config()
        .ttl(Duration::from_secs(2))
        .renew_interval(Duration::from_millis(300))
        .safety_margin(Duration::from_millis(100));
    let store = Arc::new(TestLeaseStore::default());
    store
        .script_renewals((0..16).map(|_| RenewStep::Return(Err(TestLeaseError))))
        .await;
    let log = WorkloadLog::default();
    let shutdown = CancellationToken::new();
    let started = Instant::now();
    let deadline = started + Duration::from_millis(1900);
    let handle = spawn_supervisor(store.clone(), config, shutdown.clone(), log.clone());

    tokio::time::sleep_until(deadline - TICK).await;
    settle().await;
    assert_eq!(log.cancelled_at(), Vec::<Instant>::new());
    assert_eq!(log.stops.load(Ordering::SeqCst), 0);
    assert_eq!(
        store.renewal_instants.lock().await.last().copied(),
        Some(started + Duration::from_millis(1800))
    );
    for now in [deadline, deadline + TICK] {
        tokio::time::sleep_until(now).await;
        settle().await;
        assert_eq!(log.cancelled_at(), vec![deadline]);
        assert_eq!(log.stops.load(Ordering::SeqCst), 1);
    }
    shutdown.cancel();
    handle.await.expect("supervisor should join");
}

#[tokio::test(start_paused = true)]
async fn a_fenced_renewal_still_stops_the_workload_immediately_after_a_failure() {
    let store = Arc::new(TestLeaseStore::default());
    store
        .script_renewals([
            RenewStep::Return(Err(TestLeaseError)),
            RenewStep::Return(Ok(FencedWrite::Fenced)),
        ])
        .await;
    let log = WorkloadLog::default();
    let shutdown = CancellationToken::new();
    let started = Instant::now();
    let handle = spawn_supervisor(
        store.clone(),
        deadline_config(),
        shutdown.clone(),
        log.clone(),
    );

    tokio::time::sleep_until(started + Duration::from_secs(12)).await;
    settle().await;
    assert_eq!(
        log.cancelled_at(),
        vec![started + Duration::from_secs(11)],
        "the Fenced answer on the retry stops work at once, not at the deadline"
    );
    assert_eq!(log.stops.load(Ordering::SeqCst), 1);
    assert_eq!(log.generations(), vec![1, 2]);
    shutdown.cancel();
    handle.await.expect("supervisor should join");
}

#[tokio::test(start_paused = true)]
async fn shutdown_during_a_retry_wait_stops_without_another_renewal() {
    let store = Arc::new(TestLeaseStore::default());
    store
        .script_renewals((0..8).map(|_| RenewStep::Return(Err(TestLeaseError))))
        .await;
    let log = WorkloadLog::default();
    let shutdown = CancellationToken::new();
    let started = Instant::now();
    let handle = spawn_supervisor(
        store.clone(),
        deadline_config(),
        shutdown.clone(),
        log.clone(),
    );

    tokio::time::sleep_until(started + Duration::from_millis(10_500)).await;
    shutdown.cancel();
    handle.await.expect("supervisor should join");
    assert_eq!(Instant::now(), started + Duration::from_millis(10_500));
    assert_eq!(store.renewals.load(Ordering::SeqCst), 1);
    assert_eq!(log.stops.load(Ordering::SeqCst), 1);
    assert_eq!(store.releases.lock().await.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn short_ttl_renewal_retries_before_its_shorter_deadline() {
    // TTL 2s: renew every 1s, margin 400ms, deadline 1.6s, retry every 500ms.
    let config = RuntimeLeaseConfig::new(TEST_LEASE.clone(), node('a'))
        .ttl(Duration::from_secs(2))
        .standby_retry_interval(Duration::from_hours(1));
    assert_eq!(
        config.effective_renew_retry_interval(),
        Duration::from_millis(500)
    );
    let store = Arc::new(TestLeaseStore::default());
    store
        .script_renewals([
            RenewStep::Return(Err(TestLeaseError)),
            RenewStep::Return(Ok(FencedWrite::Applied)),
        ])
        .await;
    let log = WorkloadLog::default();
    let shutdown = CancellationToken::new();
    let started = Instant::now();
    let handle = spawn_supervisor(store.clone(), config, shutdown.clone(), log.clone());

    tokio::time::sleep_until(started + Duration::from_millis(4_100)).await;
    settle().await;
    assert!(
        log.cancelled_at().is_empty(),
        "the retry lands before the 1.6s deadline"
    );
    assert_eq!(log.generations(), vec![1]);
    assert_eq!(
        *store.renewal_instants.lock().await,
        vec![
            started + Duration::from_secs(1),
            started + Duration::from_millis(1_500),
            started + Duration::from_millis(2_500),
            started + Duration::from_millis(3_500),
        ]
    );
    shutdown.cancel();
    handle.await.expect("supervisor should join");
}
