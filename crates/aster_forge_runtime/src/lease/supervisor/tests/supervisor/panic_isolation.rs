//! Panic isolation of the workload closures: a panic in `start_workload` or `stop_workload`
//! never unwinds out of the supervisor, is logged without its payload, and still gives the lease
//! back where the release rule applies (A03-2).

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use aster_forge_logging::test_support::{CapturedEvent, CapturedLogs};
use aster_forge_logging::{Instrument as _, Level};

use super::*;

const START_PANICKED: &str = "runtime lease workload start panicked";
const STOP_PANICKED: &str = "runtime lease workload stop panicked";
const PAYLOAD_MARKER: &str = "payload-must-not-be-logged";

fn events_with<'a>(events: &'a [CapturedEvent], message: &str) -> Vec<&'a CapturedEvent> {
    events
        .iter()
        .filter(|event| event.message == message)
        .collect()
}

async fn released_generations(store: &TestLeaseStore) -> Vec<i64> {
    store
        .releases
        .lock()
        .await
        .iter()
        .map(|fence| fence.generation)
        .collect()
}

#[tokio::test(start_paused = true)]
async fn start_panic_is_isolated_releases_the_lease_and_backs_off_until_shutdown() {
    let store = Arc::new(TestLeaseStore::default());
    let config = deadline_config().standby_retry_interval(Duration::from_secs(5));
    let shutdown = CancellationToken::new();
    let starts = Arc::new(AtomicUsize::new(0));
    let stops = Arc::new(AtomicUsize::new(0));
    let logs = CapturedLogs::new();
    let started = Instant::now();

    logs.capture_future(async {
        let starts_in = starts.clone();
        let stops_in = stops.clone();
        let handle = tokio::spawn(
            crate::lease::supervisor::supervise(
                store.clone(),
                config,
                shutdown.clone(),
                move |_, _| -> () {
                    let attempt = starts_in.fetch_add(1, Ordering::SeqCst) + 1;
                    // Stop panicking after a handful of attempts so a missing backoff fails the
                    // attempt-count assertion instead of spinning forever at one paused instant.
                    assert!(attempt > 8, "{PAYLOAD_MARKER}");
                },
                move |()| {
                    stops_in.fetch_add(1, Ordering::SeqCst);
                    async {}
                },
            )
            .with_current_dispatch(),
        );

        settle().await;
        assert!(
            !handle.is_finished(),
            "a start panic must not unwind out of the supervisor"
        );

        tokio::time::sleep_until(started + Duration::from_secs(4)).await;
        settle().await;
        assert_eq!(
            starts.load(Ordering::SeqCst),
            1,
            "one attempt, none before the standby interval"
        );
        assert_eq!(
            released_generations(&store).await,
            vec![1],
            "the panicked start gave its lease back before backing off"
        );

        tokio::time::sleep_until(started + Duration::from_secs(5)).await;
        settle().await;
        assert_eq!(
            starts.load(Ordering::SeqCst),
            2,
            "the supervisor retried at the standby interval"
        );

        tokio::time::sleep_until(started + Duration::from_secs(10)).await;
        settle().await;
        assert_eq!(
            starts.load(Ordering::SeqCst),
            3,
            "every panic backs off again rather than spinning hot"
        );

        tokio::time::sleep_until(started + Duration::from_secs(12)).await;
        shutdown.cancel();
        handle
            .await
            .expect("a start panic must not unwind out of the supervisor");
        assert_eq!(
            Instant::now(),
            started + Duration::from_secs(12),
            "shutdown during the backoff exits without waiting it out"
        );
    })
    .await;

    assert_eq!(starts.load(Ordering::SeqCst), 3);
    assert_eq!(
        stops.load(Ordering::SeqCst),
        0,
        "no workload exists to stop after a start panic"
    );
    assert_eq!(
        released_generations(&store).await,
        vec![1, 2, 3],
        "every panicked start released its lease"
    );
    assert!(store.rows.lock().await["test.background"].released);

    let events = logs.events();
    let panics = events_with(&events, START_PANICKED);
    assert_eq!(panics.len(), 3, "{}", logs.text());
    for event in panics {
        assert_eq!(event.level, Level::Error);
        assert_eq!(event.field("reason"), Some("start_panicked"));
    }
    assert!(
        !logs.text().contains(PAYLOAD_MARKER),
        "the panic payload is not logged: {}",
        logs.text()
    );
}

#[tokio::test(start_paused = true)]
async fn start_panic_release_is_bounded_and_shutdown_interrupts_the_backoff() {
    let store = Arc::new(TestLeaseStore::default());
    // The store's release stalls far past the renewal interval (10s), the release bound.
    store
        .release_delays
        .lock()
        .await
        .push_back(Duration::from_mins(1));
    let shutdown = CancellationToken::new();
    let partial = WorkloadLog::default();
    let logs = CapturedLogs::new();
    let started = Instant::now();

    logs.capture_future(async {
        let work = partial.clone();
        let handle = tokio::spawn(
            crate::lease::supervisor::supervise(
                store.clone(),
                deadline_config().standby_retry_interval(Duration::from_secs(5)),
                shutdown.clone(),
                move |token, fence| -> () {
                    work.start(token, fence);
                    panic!("{PAYLOAD_MARKER}");
                },
                |()| async {},
            )
            .with_current_dispatch(),
        );

        settle().await;
        assert_eq!(partial.generations(), vec![1]);
        assert_eq!(
            partial.cancelled_at(),
            vec![started],
            "work spawned before the panic must be cancelled without waiting for release"
        );
        tokio::time::sleep_until(started + Duration::from_secs(11)).await;
        shutdown.cancel();
        handle
            .await
            .expect("a start panic must not unwind out of the supervisor");
        assert_eq!(
            Instant::now(),
            started + Duration::from_secs(11),
            "the stalled release is abandoned at the renewal interval"
        );
    })
    .await;

    assert_eq!(
        released_generations(&store).await,
        Vec::<i64>::new(),
        "the stalled release never completed"
    );
    let events = logs.events();
    assert_eq!(
        events_with(&events, START_PANICKED).len(),
        1,
        "{}",
        logs.text()
    );
    let timeouts = events_with(&events, "releasing runtime lease timed out");
    assert_eq!(timeouts.len(), 1, "{}", logs.text());
    assert_eq!(timeouts[0].level, Level::Warn);
    assert_eq!(timeouts[0].field("reason"), Some("start_panicked"));
    assert!(!logs.text().contains(PAYLOAD_MARKER));
}

#[tokio::test(start_paused = true)]
async fn start_panic_after_shutdown_is_cancelled_releases_and_exits_at_once() {
    let store = Arc::new(TestLeaseStore::default());
    let shutdown = CancellationToken::new();
    let logs = CapturedLogs::new();
    let started = Instant::now();

    logs.capture_future(async {
        let cancel = shutdown.clone();
        let handle = tokio::spawn(
            crate::lease::supervisor::supervise(
                store.clone(),
                deadline_config(),
                shutdown.clone(),
                move |_, _| -> () {
                    // Shutdown is cancelled between the acquisition and the panic handler.
                    cancel.cancel();
                    panic!("{PAYLOAD_MARKER}");
                },
                |()| async {},
            )
            .with_current_dispatch(),
        );

        handle
            .await
            .expect("a start panic must not unwind out of the supervisor");
        assert_eq!(
            Instant::now(),
            started,
            "a cancelled shutdown exits without waiting the standby interval"
        );
    })
    .await;

    assert_eq!(released_generations(&store).await, vec![1]);
    let events = logs.events();
    assert_eq!(
        events_with(&events, START_PANICKED).len(),
        1,
        "{}",
        logs.text()
    );
    assert!(!logs.text().contains(PAYLOAD_MARKER));
}

#[tokio::test(start_paused = true)]
async fn stop_panic_on_shutdown_still_releases_and_returns_cleanly() {
    let store = Arc::new(TestLeaseStore::default());
    let shutdown = CancellationToken::new();
    let stops = Arc::new(AtomicUsize::new(0));
    let logs = CapturedLogs::new();
    let started = Instant::now();

    logs.capture_future(async {
        let stops_in = stops.clone();
        let handle = tokio::spawn(
            crate::lease::supervisor::supervise(
                store.clone(),
                deadline_config(),
                shutdown.clone(),
                |_, _| (),
                move |()| {
                    stops_in.fetch_add(1, Ordering::SeqCst);
                    async { panic!("{PAYLOAD_MARKER}") }
                },
            )
            .with_current_dispatch(),
        );

        tokio::time::sleep_until(started + Duration::from_secs(12)).await;
        shutdown.cancel();
        handle
            .await
            .expect("a stop panic must not unwind out of the supervisor");
        assert_eq!(Instant::now(), started + Duration::from_secs(12));
    })
    .await;

    assert_eq!(stops.load(Ordering::SeqCst), 1);
    assert_eq!(
        released_generations(&store).await,
        vec![1],
        "the lease is released even though stop panicked"
    );
    assert!(store.rows.lock().await["test.background"].released);

    let events = logs.events();
    let panics = events_with(&events, STOP_PANICKED);
    assert_eq!(panics.len(), 1, "{}", logs.text());
    assert_eq!(panics[0].level, Level::Error);
    assert_eq!(panics[0].field("reason"), Some("stop_panicked"));
    assert_eq!(panics[0].field("exit"), Some("shutdown"));
    assert!(
        events_with(&events, "runtime lease workload stopped")
            .iter()
            .any(|event| event.field("exit") == Some("shutdown")),
        "the workload is still reported stopped: {}",
        logs.text()
    );
    assert!(!logs.text().contains(PAYLOAD_MARKER));
}

#[tokio::test(start_paused = true)]
async fn stop_closure_call_panic_on_shutdown_still_releases() {
    let store = Arc::new(TestLeaseStore::default());
    let shutdown = CancellationToken::new();
    let logs = CapturedLogs::new();
    let started = Instant::now();

    logs.capture_future(async {
        let handle = tokio::spawn(
            crate::lease::supervisor::supervise(
                store.clone(),
                deadline_config(),
                shutdown.clone(),
                |_, _| (),
                |()| -> std::future::Ready<()> { panic!("{PAYLOAD_MARKER}") },
            )
            .with_current_dispatch(),
        );

        tokio::time::sleep_until(started + Duration::from_secs(12)).await;
        shutdown.cancel();
        handle
            .await
            .expect("a stop call panic must not unwind out of the supervisor");
    })
    .await;

    assert_eq!(released_generations(&store).await, vec![1]);
    let events = logs.events();
    assert_eq!(
        events_with(&events, STOP_PANICKED).len(),
        1,
        "{}",
        logs.text()
    );
    assert!(!logs.text().contains(PAYLOAD_MARKER));
}

#[tokio::test(start_paused = true)]
async fn stop_panic_on_a_lost_lease_does_not_release_it() {
    let store = Arc::new(TestLeaseStore::default());
    store
        .script_renewals([RenewStep::Return(Ok(FencedWrite::Fenced))])
        .await;
    let shutdown = CancellationToken::new();
    let stops = Arc::new(AtomicUsize::new(0));
    let logs = CapturedLogs::new();
    let started = Instant::now();

    logs.capture_future(async {
        let stops_in = stops.clone();
        let handle = tokio::spawn(
            crate::lease::supervisor::supervise(
                store.clone(),
                deadline_config(),
                shutdown.clone(),
                |_, _| (),
                move |()| {
                    stops_in.fetch_add(1, Ordering::SeqCst);
                    async { panic!("{PAYLOAD_MARKER}") }
                },
            )
            .with_current_dispatch(),
        );

        tokio::time::sleep_until(started + Duration::from_secs(11)).await;
        settle().await;
        shutdown.cancel();
        handle
            .await
            .expect("a stop panic must not unwind out of the supervisor");
    })
    .await;

    assert_eq!(
        stops.load(Ordering::SeqCst),
        2,
        "lost stop and shutdown stop"
    );
    assert_eq!(
        released_generations(&store).await,
        vec![2],
        "the lost acquisition is never released; only the shutdown one is"
    );
    let events = logs.events();
    let panics = events_with(&events, STOP_PANICKED);
    assert_eq!(panics.len(), 2, "{}", logs.text());
    assert_eq!(panics[0].field("exit"), Some("lost"));
    assert_eq!(panics[1].field("exit"), Some("shutdown"));
    assert!(!logs.text().contains(PAYLOAD_MARKER));
}

#[tokio::test(start_paused = true)]
async fn stop_panic_after_the_local_deadline_does_not_release_it() {
    let store = Arc::new(TestLeaseStore::default());
    store.script_renewals([RenewStep::Stall]).await;
    let shutdown = CancellationToken::new();
    let stops = Arc::new(AtomicUsize::new(0));
    let logs = CapturedLogs::new();
    let started = Instant::now();

    logs.capture_future(async {
        let stops_in = stops.clone();
        let handle = tokio::spawn(
            crate::lease::supervisor::supervise(
                store.clone(),
                deadline_config(),
                shutdown.clone(),
                |_, _| (),
                move |()| {
                    stops_in.fetch_add(1, Ordering::SeqCst);
                    async { panic!("{PAYLOAD_MARKER}") }
                },
            )
            .with_current_dispatch(),
        );

        tokio::time::sleep_until(started + DEADLINE + Duration::from_millis(500)).await;
        settle().await;
        assert_eq!(
            released_generations(&store).await,
            Vec::<i64>::new(),
            "a deadline stop does not release the lease"
        );
        tokio::time::sleep_until(started + DEADLINE + Duration::from_secs(1)).await;
        shutdown.cancel();
        handle
            .await
            .expect("a stop panic must not unwind out of the supervisor");
        assert_eq!(Instant::now(), started + DEADLINE + Duration::from_secs(1));
    })
    .await;

    assert_eq!(
        stops.load(Ordering::SeqCst),
        2,
        "deadline stop and shutdown stop"
    );
    assert_eq!(
        released_generations(&store).await,
        vec![2],
        "only the shutdown acquisition is released"
    );
    let events = logs.events();
    let panics = events_with(&events, STOP_PANICKED);
    assert_eq!(panics.len(), 2, "{}", logs.text());
    assert_eq!(panics[0].field("exit"), Some("deadline_passed"));
    assert_eq!(panics[1].field("exit"), Some("shutdown"));
    assert!(!logs.text().contains(PAYLOAD_MARKER));
}

/// A start closure that spawns work before panicking still loses its workload token: the
/// supervisor cancels it before backing off, so partial work stops and the next acquisition
/// cannot run beside it.
#[tokio::test(start_paused = true)]
async fn start_panic_cancels_the_workload_token() {
    use std::sync::atomic::AtomicBool;

    let store = Arc::new(TestLeaseStore::default());
    let config = deadline_config().standby_retry_interval(Duration::from_mins(1));
    let shutdown = CancellationToken::new();
    let cancelled = Arc::new(AtomicBool::new(false));
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        let cancelled_in = cancelled.clone();
        let handle = tokio::spawn(
            crate::lease::supervisor::supervise(
                store.clone(),
                config,
                shutdown.clone(),
                move |token, _| {
                    let cancelled = cancelled_in.clone();
                    tokio::spawn(async move {
                        token.cancelled().await;
                        cancelled.store(true, Ordering::SeqCst);
                    });
                    panic!("{PAYLOAD_MARKER} after spawning partial work");
                },
                |()| async {},
            )
            .with_current_dispatch(),
        );
        settle().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        settle().await;
        assert!(
            cancelled.load(Ordering::SeqCst),
            "the workload token is cancelled after a panicked start"
        );
        assert_eq!(released_generations(&store).await, vec![1]);
        shutdown.cancel();
        handle
            .await
            .expect("a start panic must not unwind out of the supervisor");
    })
    .await;
    assert!(cancelled.load(Ordering::SeqCst));
    assert_eq!(released_generations(&store).await, vec![1]);
}
