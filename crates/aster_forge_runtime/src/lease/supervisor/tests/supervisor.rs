#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::lease::supervisor::{
    FencedWrite, RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseConfig, RuntimeLeaseFence,
    RuntimeLeaseOwner, RuntimeLeaseStore, runtime_lease_expires_at,
};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::time::ManualClock;

use super::{TEST_LEASE, node, start};

#[derive(Debug, Clone)]
struct TestLeaseError;
impl fmt::Display for TestLeaseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("test lease error")
    }
}
impl std::error::Error for TestLeaseError {}

#[derive(Debug, Clone)]
struct TestLeaseRow {
    owner_id: RuntimeId,
    expires_at: DateTime<Utc>,
    generation: i64,
    /// Set by release; renewals of a released row fail, like the DB marker.
    released: bool,
}

/// Scripted behavior for the next renewal call.
enum RenewStep {
    Return(Result<FencedWrite, TestLeaseError>),
    /// Waits on the (paused) runtime clock, then renews normally.
    Delay(Duration),
    /// Never returns, like a renewal blocked on a locked database.
    Stall,
    /// Blocks the thread (real time) and then renews in the same poll, so
    /// the renewal resolves after the deadline elapsed but before its
    /// timer could fire.
    BlockThread(Duration),
}

struct TestLeaseStore {
    /// The store's own clock, as a `RuntimeLeaseDbStore` has the `ForgeReady`'s.
    clock: ManualClock,
    /// The handle over `clock` the store reads, as a `RuntimeLeaseDbStore` reads its own.
    handle: aster_forge_db::clock::Clock,
    rows: Mutex<HashMap<String, TestLeaseRow>>,
    renew_steps: Mutex<VecDeque<RenewStep>>,
    /// Paused-clock delay before each scripted acquisition is applied.
    acquire_delays: Mutex<VecDeque<Duration>>,
    /// Paused-clock delay before each scripted release is applied.
    release_delays: Mutex<VecDeque<Duration>>,
    renewals: AtomicUsize,
    /// When each renewal call started, on the (paused) runtime clock.
    renewal_instants: Mutex<Vec<Instant>>,
    /// Renewals that blocked their thread and then succeeded in the store.
    blocked_successes: AtomicUsize,
    releases: Mutex<Vec<RuntimeLeaseFence>>,
}

impl Default for TestLeaseStore {
    fn default() -> Self {
        let clock = ManualClock::new(start());
        Self {
            clock: clock.clone(),
            handle: aster_forge_db::clock::Clock::new(Arc::new(clock)),
            rows: Mutex::default(),
            renew_steps: Mutex::default(),
            acquire_delays: Mutex::default(),
            release_delays: Mutex::default(),
            renewals: AtomicUsize::default(),
            renewal_instants: Mutex::default(),
            blocked_successes: AtomicUsize::default(),
            releases: Mutex::default(),
        }
    }
}

impl TestLeaseStore {
    /// The store's reading, as a `RuntimeLeaseDbStore` takes it before its one statement.
    fn now(&self) -> DateTime<Utc> {
        self.handle
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .expect("a storable test time")
    }

    async fn hold(&self, lease_id: &str, owner_id: &RuntimeId, expires_at: DateTime<Utc>) {
        self.rows.lock().await.insert(
            lease_id.to_string(),
            TestLeaseRow {
                owner_id: owner_id.clone(),
                expires_at,
                generation: 1,
                released: false,
            },
        );
    }

    async fn script_renewals(&self, steps: impl IntoIterator<Item = RenewStep>) {
        self.renew_steps.lock().await.extend(steps);
    }
}

#[async_trait::async_trait]
impl RuntimeLeaseStore for Arc<TestLeaseStore> {
    type Error = TestLeaseError;

    async fn try_acquire(
        &self,
        claim: RuntimeLeaseClaim<'_>,
    ) -> Result<RuntimeLeaseAcquire, Self::Error> {
        let delay = self.acquire_delays.lock().await.pop_front();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let now = self.now();
        let mut rows = self.rows.lock().await;
        let previous = rows.get(claim.lease_id.as_str()).cloned();
        match previous {
            Some(row)
                if row.owner_id != *claim.owner_id && !row.released && row.expires_at > now =>
            {
                Ok(RuntimeLeaseAcquire::Standby {
                    owner: Some(RuntimeLeaseOwner {
                        lease_id: claim.lease_id.clone(),
                        owner_id: row.owner_id.clone(),
                        generation: row.generation,
                        expires_at: row.expires_at,
                    }),
                })
            }
            previous => {
                let generation = previous.map_or(1, |row| row.generation + 1);
                let expires_at = runtime_lease_expires_at(now, claim.ttl);
                rows.insert(
                    claim.lease_id.to_string(),
                    TestLeaseRow {
                        owner_id: claim.owner_id.clone(),
                        expires_at,
                        generation,
                        released: false,
                    },
                );
                Ok(RuntimeLeaseAcquire::Acquired {
                    owner: RuntimeLeaseOwner {
                        lease_id: claim.lease_id.clone(),
                        owner_id: claim.owner_id.clone(),
                        generation,
                        expires_at,
                    },
                })
            }
        }
    }

    async fn renew(
        &self,
        fence: &RuntimeLeaseFence,
        ttl: Duration,
    ) -> Result<FencedWrite, Self::Error> {
        self.renewals.fetch_add(1, Ordering::SeqCst);
        self.renewal_instants.lock().await.push(Instant::now());
        let step = self.renew_steps.lock().await.pop_front();
        let blocked = matches!(step, Some(RenewStep::BlockThread(_)));
        match step {
            Some(RenewStep::Return(result)) => return result,
            Some(RenewStep::Delay(delay)) => tokio::time::sleep(delay).await,
            Some(RenewStep::Stall) => std::future::pending::<()>().await,
            Some(RenewStep::BlockThread(duration)) => std::thread::sleep(duration),
            None => {}
        }

        let mut rows = self.rows.lock().await;
        match rows.get_mut(fence.lease_id.as_str()) {
            Some(row)
                if row.owner_id == fence.owner_id
                    && row.generation == fence.generation
                    && !row.released =>
            {
                row.expires_at = runtime_lease_expires_at(self.now(), ttl);
                if blocked {
                    self.blocked_successes.fetch_add(1, Ordering::SeqCst);
                }
                Ok(FencedWrite::Applied)
            }
            _ => Ok(FencedWrite::Fenced),
        }
    }

    async fn release(&self, fence: &RuntimeLeaseFence) -> Result<(), Self::Error> {
        let delay = self.release_delays.lock().await.pop_front();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let mut rows = self.rows.lock().await;
        if let Some(row) = rows.get_mut(fence.lease_id.as_str())
            && row.owner_id == fence.owner_id
            && row.generation == fence.generation
        {
            row.expires_at = DateTime::UNIX_EPOCH;
            row.released = true;
            self.releases.lock().await.push(fence.clone());
        }
        Ok(())
    }
}

/// Records every workload start (its fence) and the instant its token was cancelled.
#[derive(Clone, Default)]
struct WorkloadLog {
    starts: Arc<std::sync::Mutex<Vec<RuntimeLeaseFence>>>,
    cancelled_at: Arc<std::sync::Mutex<Vec<Instant>>>,
    stops: Arc<AtomicUsize>,
}

impl WorkloadLog {
    fn start(&self, token: CancellationToken, fence: RuntimeLeaseFence) {
        self.starts.lock().unwrap().push(fence);
        let cancelled_at = self.cancelled_at.clone();
        tokio::spawn(async move {
            token.cancelled().await;
            cancelled_at.lock().unwrap().push(Instant::now());
        });
    }

    fn generations(&self) -> Vec<i64> {
        self.starts
            .lock()
            .unwrap()
            .iter()
            .map(|fence| fence.generation)
            .collect()
    }

    fn cancelled_at(&self) -> Vec<Instant> {
        self.cancelled_at.lock().unwrap().clone()
    }
}

fn spawn_supervisor(
    store: Arc<TestLeaseStore>,
    config: RuntimeLeaseConfig,
    shutdown: CancellationToken,
    log: WorkloadLog,
) -> tokio::task::JoinHandle<()> {
    let stops = log.stops.clone();
    tokio::spawn(crate::lease::supervisor::supervise(
        store,
        config,
        shutdown,
        move |token, fence| log.start(token, fence),
        move |()| {
            stops.fetch_add(1, Ordering::SeqCst);
            async {}
        },
    ))
}

/// TTL 30s, renewal every 10s, default margin 6s: local deadline 24s after each send.
fn deadline_config() -> RuntimeLeaseConfig {
    RuntimeLeaseConfig::new(TEST_LEASE.clone(), node('a'))
        .ttl(Duration::from_secs(30))
        .renew_interval(Duration::from_secs(10))
        .standby_retry_interval(Duration::from_hours(1))
}

const DEADLINE: Duration = Duration::from_secs(24);
const TICK: Duration = Duration::from_millis(1);

/// Lets spawned tasks observe everything due at the current paused instant.
async fn settle() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn supervisor_starts_workload_after_acquire_and_releases_on_shutdown() {
    let store = Arc::new(TestLeaseStore::default());
    let log = WorkloadLog::default();
    let shutdown = CancellationToken::new();
    let handle = spawn_supervisor(
        store.clone(),
        deadline_config(),
        shutdown.clone(),
        log.clone(),
    );

    tokio::time::sleep(Duration::from_secs(35)).await;
    shutdown.cancel();
    handle.await.expect("supervisor should join");

    assert_eq!(log.generations(), vec![1]);
    assert_eq!(log.stops.load(Ordering::SeqCst), 1);
    assert_eq!(store.renewals.load(Ordering::SeqCst), 3);
    let releases = store.releases.lock().await;
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].generation, 1);
    // Release makes the row acquirable but keeps its generation.
    assert_eq!(store.rows.lock().await["test.background"].generation, 1);
}

#[tokio::test(start_paused = true)]
async fn supervisor_stays_standby_when_another_owner_holds_the_lease() {
    let store = Arc::new(TestLeaseStore::default());
    store
        .hold(
            "test.background",
            &node('b'),
            start() + chrono::Duration::seconds(60),
        )
        .await;
    let log = WorkloadLog::default();
    let shutdown = CancellationToken::new();
    let handle = spawn_supervisor(
        store,
        deadline_config().standby_retry_interval(Duration::from_secs(5)),
        shutdown.clone(),
        log.clone(),
    );

    tokio::time::sleep(Duration::from_secs(20)).await;
    shutdown.cancel();
    handle.await.expect("supervisor should join");

    assert_eq!(log.generations(), Vec::<i64>::new());
}

#[tokio::test(start_paused = true)]
async fn supervisor_stops_workload_when_renewal_loses_ownership() {
    let store = Arc::new(TestLeaseStore::default());
    store
        .script_renewals([RenewStep::Return(Ok(FencedWrite::Fenced))])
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

    tokio::time::sleep(Duration::from_secs(11)).await;
    settle().await;
    assert_eq!(log.cancelled_at(), vec![started + Duration::from_secs(10)]);
    assert_eq!(log.stops.load(Ordering::SeqCst), 1);
    shutdown.cancel();
    handle.await.expect("supervisor should join");
    // Losing ownership never releases that acquisition; the supervisor
    // reacquired (generation 2) and only that one is released on shutdown.
    assert_eq!(log.generations(), vec![1, 2]);
    let released: Vec<i64> = store
        .releases
        .lock()
        .await
        .iter()
        .map(|fence| fence.generation)
        .collect();
    assert_eq!(released, vec![2]);
}

#[tokio::test(start_paused = true)]
async fn stalled_renewal_stops_new_work_exactly_at_the_local_deadline() {
    let store = Arc::new(TestLeaseStore::default());
    store.script_renewals([RenewStep::Stall]).await;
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
    assert_eq!(
        store.renewals.load(Ordering::SeqCst),
        1,
        "renewal is in flight"
    );
    assert!(
        log.cancelled_at().is_empty(),
        "one tick before the deadline"
    );
    assert_eq!(log.stops.load(Ordering::SeqCst), 0);

    tokio::time::sleep_until(started + DEADLINE).await;
    settle().await;
    assert_eq!(log.cancelled_at(), vec![started + DEADLINE]);
    assert_eq!(log.stops.load(Ordering::SeqCst), 1);

    // One tick after the deadline nothing more happens: the old workload is
    // stopped exactly once and the stalled renewal is never awaited again.
    tokio::time::sleep_until(started + DEADLINE + TICK).await;
    settle().await;
    assert_eq!(log.cancelled_at(), vec![started + DEADLINE]);
    assert_eq!(log.stops.load(Ordering::SeqCst), 1);
    assert_eq!(store.renewals.load(Ordering::SeqCst), 1);

    // Back in the acquire loop the same owner reacquires its own row,
    // which is a new acquisition with a new generation and a new workload.
    assert_eq!(log.generations(), vec![1, 2]);
    shutdown.cancel();
    handle.await.expect("supervisor should join");
}

#[tokio::test(start_paused = true)]
async fn successful_renewal_moves_the_deadline_from_the_renewal_send_time() {
    let store = Arc::new(TestLeaseStore::default());
    // Sent at 10s, answered at 15s; the next renewal (25s) stalls.
    store
        .script_renewals([RenewStep::Delay(Duration::from_secs(5)), RenewStep::Stall])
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

    let renewed_deadline = started + Duration::from_secs(10) + DEADLINE;
    tokio::time::sleep_until(renewed_deadline - TICK).await;
    settle().await;
    assert!(
        log.cancelled_at().is_empty(),
        "renewal extended past the first deadline"
    );
    assert_eq!(store.renewals.load(Ordering::SeqCst), 2);

    tokio::time::sleep_until(renewed_deadline).await;
    settle().await;
    assert_eq!(
        log.cancelled_at(),
        vec![renewed_deadline],
        "deadline counts from when the renewal was sent, not when it returned"
    );
    shutdown.cancel();
    handle.await.expect("supervisor should join");
}

/// Renew interval at or above the TTL is clamped to TTL/2 (5s for a 10s
/// TTL) and the default margin is TTL/5 (2s), so the deadline is 8s.
fn clamped_config() -> RuntimeLeaseConfig {
    RuntimeLeaseConfig::new(TEST_LEASE.clone(), node('a'))
        .ttl(Duration::from_secs(10))
        .renew_interval(Duration::from_secs(20))
        .standby_retry_interval(Duration::from_hours(1))
}

#[tokio::test(start_paused = true)]
async fn clamped_renew_interval_still_renews_before_the_deadline() {
    let store = Arc::new(TestLeaseStore::default());
    let log = WorkloadLog::default();
    let shutdown = CancellationToken::new();
    let started = Instant::now();
    let handle = spawn_supervisor(
        store.clone(),
        clamped_config(),
        shutdown.clone(),
        log.clone(),
    );

    tokio::time::sleep_until(started + Duration::from_mins(1)).await;
    settle().await;
    assert_eq!(log.cancelled_at(), Vec::<Instant>::new());
    assert_eq!(
        store.renewals.load(Ordering::SeqCst),
        12,
        "one renewal every 5s"
    );
    assert_eq!(log.generations(), vec![1]);
    shutdown.cancel();
    handle.await.expect("supervisor should join");
}

#[tokio::test(start_paused = true)]
async fn clamped_renew_interval_deadline_is_enforced_at_ttl_minus_margin() {
    let store = Arc::new(TestLeaseStore::default());
    store.script_renewals([RenewStep::Stall]).await;
    let log = WorkloadLog::default();
    let shutdown = CancellationToken::new();
    let started = Instant::now();
    let handle = spawn_supervisor(
        store.clone(),
        clamped_config(),
        shutdown.clone(),
        log.clone(),
    );
    let deadline = started + Duration::from_secs(8);

    tokio::time::sleep_until(deadline - TICK).await;
    settle().await;
    assert_eq!(log.cancelled_at(), Vec::<Instant>::new());
    tokio::time::sleep_until(deadline + TICK).await;
    settle().await;
    assert_eq!(log.cancelled_at(), vec![deadline]);
    shutdown.cancel();
    handle.await.expect("supervisor should join");
}

#[tokio::test(start_paused = true)]
async fn slow_renewals_are_scheduled_from_the_previous_send() {
    let store = Arc::new(TestLeaseStore::default());
    // Every renewal takes 8s. Sent at 10s, 20s, 30s, ... each one lands
    // before the deadline it has to beat (send + 24s); scheduling from
    // the reply (18s, 36s) would let the second one miss 34s.
    store
        .script_renewals((0..20).map(|_| RenewStep::Delay(Duration::from_secs(8))))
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

    tokio::time::sleep_until(started + Duration::from_secs(105)).await;
    settle().await;
    assert_eq!(log.cancelled_at(), Vec::<Instant>::new());
    assert_eq!(
        store.renewals.load(Ordering::SeqCst),
        10,
        "sent at 10s, 20s, ..., 100s"
    );
    assert_eq!(log.generations(), vec![1]);
    shutdown.cancel();
    handle.await.expect("supervisor should join");
}

#[tokio::test(start_paused = true)]
async fn acquisition_returning_at_or_after_its_deadline_starts_no_workload() {
    let standby = Duration::from_secs(5);
    for (delay, started_now, released) in [
        (DEADLINE.saturating_sub(TICK), vec![1], vec![]),
        (DEADLINE, vec![], vec![1]),
        (DEADLINE + TICK, vec![], vec![1]),
    ] {
        let store = Arc::new(TestLeaseStore::default());
        store.acquire_delays.lock().await.push_back(delay);
        let log = WorkloadLog::default();
        let shutdown = CancellationToken::new();
        let started = Instant::now();
        let handle = spawn_supervisor(
            store.clone(),
            deadline_config().standby_retry_interval(standby),
            shutdown.clone(),
            log.clone(),
        );

        // Sample at the reply instant, before a started workload's own
        // deadline could fire.
        tokio::time::sleep_until(started + delay).await;
        settle().await;
        assert_eq!(
            log.generations(),
            started_now,
            "acquire answered after {delay:?}"
        );
        let released_now: Vec<i64> = store
            .releases
            .lock()
            .await
            .iter()
            .map(|fence| fence.generation)
            .collect();
        assert_eq!(released_now, released, "a late acquisition is released");
        if started_now.is_empty() {
            // It backs off like a standby, then acquires on time.
            tokio::time::sleep_until(started + delay + standby - TICK).await;
            settle().await;
            assert!(
                log.generations().is_empty(),
                "no retry before the standby interval"
            );
            tokio::time::sleep_until(started + delay + standby).await;
            settle().await;
            assert_eq!(log.generations(), vec![2]);
        }
        shutdown.cancel();
        handle.await.expect("supervisor should join");
    }
}

#[tokio::test(start_paused = true)]
async fn persistently_late_acquisitions_release_each_time_and_never_start_work() {
    let store = Arc::new(TestLeaseStore::default());
    store
        .acquire_delays
        .lock()
        .await
        .extend((0..10).map(|_| Duration::from_secs(25)));
    let log = WorkloadLog::default();
    let shutdown = CancellationToken::new();
    let started = Instant::now();
    let handle = spawn_supervisor(
        store.clone(),
        deadline_config().standby_retry_interval(Duration::from_secs(5)),
        shutdown.clone(),
        log.clone(),
    );

    // Attempts reply at 25s, 55s and 85s (25s each, 5s back-off between).
    tokio::time::sleep_until(started + Duration::from_secs(89)).await;
    settle().await;
    assert_eq!(log.generations(), Vec::<i64>::new());
    let released: Vec<i64> = store
        .releases
        .lock()
        .await
        .iter()
        .map(|fence| fence.generation)
        .collect();
    assert_eq!(
        released,
        vec![1, 2, 3],
        "every late acquisition is given back"
    );
    // Released, so a healthy standby can take the lease in between.
    assert!(store.rows.lock().await["test.background"].released);
    shutdown.cancel();
    handle.await.expect("supervisor should join");
}

/// Real clock on purpose: every renewal blocks its thread past the
/// deadline and then succeeds in the same poll, before the deadline timer
/// can fire. Pausing the clock cannot produce that interleaving, because
/// advancing it yields and fires the timer first. Robust to CI pauses:
/// if a pause lets the deadline win instead, the next generation's
/// renewal exercises the same path, and the assertions only count what
/// the store and the supervisor actually did.
#[tokio::test]
async fn a_renewal_resolving_after_the_deadline_does_not_extend_it() {
    // TTL 2s: renew every 1s, margin 400ms, deadline 1.6s after each send.
    let config = RuntimeLeaseConfig::new(TEST_LEASE.clone(), node('a'))
        .ttl(Duration::from_secs(2))
        .standby_retry_interval(Duration::from_hours(1));
    let store = Arc::new(TestLeaseStore::default());
    // Every renewal answers 1s after it is sent, 400ms past its deadline.
    store
        .script_renewals((0..20).map(|_| RenewStep::BlockThread(Duration::from_secs(1))))
        .await;
    let log = WorkloadLog::default();
    let shutdown = CancellationToken::new();
    let handle = spawn_supervisor(store.clone(), config, shutdown.clone(), log.clone());

    tokio::time::sleep(Duration::from_millis(4500)).await;
    settle().await;
    shutdown.cancel();
    handle.await.expect("supervisor should join");

    let late_successes = store.blocked_successes.load(Ordering::SeqCst);
    assert!(
        late_successes >= 1,
        "at least one renewal succeeded in the store after its deadline"
    );
    // Every late success stopped its workload; none kept it running.
    assert!(
        log.cancelled_at().len() >= late_successes,
        "{} late successes, {} stops",
        late_successes,
        log.cancelled_at().len()
    );
    assert!(
        log.generations().len() >= 2,
        "each stop is followed by a new acquisition"
    );
}

#[tokio::test(start_paused = true)]
async fn shutdown_during_an_acquisition_releases_it_without_starting_work() {
    let store = Arc::new(TestLeaseStore::default());
    store
        .acquire_delays
        .lock()
        .await
        .push_back(Duration::from_secs(5));
    let log = WorkloadLog::default();
    let shutdown = CancellationToken::new();
    let started = Instant::now();
    let handle = spawn_supervisor(
        store.clone(),
        deadline_config(),
        shutdown.clone(),
        log.clone(),
    );

    tokio::time::sleep_until(started + Duration::from_secs(2)).await;
    shutdown.cancel();
    handle.await.expect("supervisor should join");
    assert_eq!(Instant::now(), started + Duration::from_secs(5));
    assert!(log.generations().is_empty(), "no workload after shutdown");
    let released: Vec<i64> = store
        .releases
        .lock()
        .await
        .iter()
        .map(|fence| fence.generation)
        .collect();
    assert_eq!(released, vec![1], "the late acquisition is released");
}

#[tokio::test(start_paused = true)]
async fn sub_second_ttl_renews_before_its_deadline() {
    // TTL 500ms with the default 10s interval: renew every 250ms, margin
    // 100ms, deadline 400ms after each send.
    let config = RuntimeLeaseConfig::new(TEST_LEASE.clone(), node('a'))
        .ttl(Duration::from_millis(500))
        .standby_retry_interval(Duration::from_hours(1));
    assert_eq!(
        config.effective_renew_interval(),
        Duration::from_millis(250)
    );
    assert_eq!(config.effective_safety_margin(), Duration::from_millis(100));
    let store = Arc::new(TestLeaseStore::default());
    let log = WorkloadLog::default();
    let shutdown = CancellationToken::new();
    let started = Instant::now();
    let handle = spawn_supervisor(store.clone(), config, shutdown.clone(), log.clone());

    tokio::time::sleep_until(started + Duration::from_secs(10)).await;
    settle().await;
    assert!(
        log.cancelled_at().is_empty(),
        "the workload is never restarted"
    );
    assert_eq!(log.generations(), vec![1]);
    assert_eq!(store.renewals.load(Ordering::SeqCst), 40);
    shutdown.cancel();
    handle.await.expect("supervisor should join");
}

#[tokio::test(start_paused = true)]
async fn shutdown_during_a_deadline_stop_still_releases_the_lease() {
    let store = Arc::new(TestLeaseStore::default());
    store.script_renewals([RenewStep::Stall]).await;
    let started_at = Instant::now();
    let shutdown = CancellationToken::new();
    let handle = tokio::spawn(crate::lease::supervisor::supervise(
        store.clone(),
        deadline_config(),
        shutdown.clone(),
        |_token, _fence| {},
        // Stopping the workload takes 2s, so shutdown arrives mid-stop.
        |()| tokio::time::sleep(Duration::from_secs(2)),
    ));

    tokio::time::sleep_until(started_at + DEADLINE + Duration::from_secs(1)).await;
    shutdown.cancel();
    handle.await.expect("supervisor should join");
    let released: Vec<i64> = store
        .releases
        .lock()
        .await
        .iter()
        .map(|fence| fence.generation)
        .collect();
    assert_eq!(
        released,
        vec![1],
        "the deadline-stopped lease is released on shutdown"
    );
}

#[tokio::test]
async fn test_store_hands_over_a_released_lease_whatever_the_claimant_clock() {
    fn claim(owner: &RuntimeId) -> RuntimeLeaseClaim<'_> {
        RuntimeLeaseClaim {
            lease_id: &TEST_LEASE,
            owner_id: owner,
            ttl: Duration::from_secs(30),
        }
    }
    let store = Arc::new(TestLeaseStore::default());
    let (node_a, node_b) = (node('a'), node('b'));
    let acquired = store.try_acquire(claim(&node_a)).await.expect("acquire");
    assert_eq!(
        acquired,
        RuntimeLeaseAcquire::Acquired {
            owner: RuntimeLeaseOwner {
                lease_id: TEST_LEASE.clone(),
                owner_id: node_a.clone(),
                generation: 1,
                expires_at: store.now() + chrono::Duration::seconds(30),
            },
        }
    );
    let fence_a = RuntimeLeaseFence {
        lease_id: TEST_LEASE.clone(),
        owner_id: node_a.clone(),
        generation: 1,
    };
    store.release(&fence_a).await.expect("release");
    // The clock steps back 1s: the released lease is still free for B.
    store.clock.advance(chrono::Duration::seconds(-1));
    assert_eq!(
        store.try_acquire(claim(&node_b)).await.expect("acquire"),
        RuntimeLeaseAcquire::Acquired {
            owner: RuntimeLeaseOwner {
                lease_id: TEST_LEASE.clone(),
                owner_id: node_b.clone(),
                generation: 2,
                expires_at: store.now() + chrono::Duration::seconds(30),
            },
        }
    );
    assert_eq!(
        store
            .renew(&fence_a, Duration::from_secs(30))
            .await
            .expect("renew"),
        FencedWrite::Fenced,
        "A's late renewal cannot revive the lease"
    );
}

#[tokio::test(start_paused = true)]
async fn healthy_renewals_never_reach_the_deadline() {
    let store = Arc::new(TestLeaseStore::default());
    let log = WorkloadLog::default();
    let shutdown = CancellationToken::new();
    let handle = spawn_supervisor(
        store.clone(),
        deadline_config(),
        shutdown.clone(),
        log.clone(),
    );

    tokio::time::sleep(Duration::from_mins(5)).await;
    settle().await;
    assert_eq!(log.cancelled_at(), Vec::<Instant>::new());
    assert_eq!(
        log.generations(),
        vec![1],
        "renewal never changes the generation"
    );
    assert_eq!(store.rows.lock().await["test.background"].generation, 1);
    shutdown.cancel();
    handle.await.expect("supervisor should join");
}

#[tokio::test(start_paused = true)]
async fn renewal_answering_after_the_deadline_does_not_resume_the_old_workload() {
    let store = Arc::new(TestLeaseStore::default());
    // Sent at 10s, would succeed at 30s, after the 24s deadline.
    store
        .script_renewals([RenewStep::Delay(Duration::from_secs(20))])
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

    tokio::time::sleep_until(started + Duration::from_secs(31)).await;
    settle().await;
    assert_eq!(log.cancelled_at(), vec![started + DEADLINE]);
    assert_eq!(log.stops.load(Ordering::SeqCst), 1);
    // The only workload after the deadline belongs to a new acquisition.
    assert_eq!(log.generations(), vec![1, 2]);
    shutdown.cancel();
    handle.await.expect("supervisor should join");
}

#[tokio::test(start_paused = true)]
async fn shutdown_during_a_stalled_renewal_stops_and_releases_without_waiting() {
    let store = Arc::new(TestLeaseStore::default());
    store.script_renewals([RenewStep::Stall]).await;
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
    shutdown.cancel();
    handle.await.expect("supervisor should join");
    assert_eq!(Instant::now(), started + Duration::from_secs(12));
    assert_eq!(log.stops.load(Ordering::SeqCst), 1);
    assert_eq!(store.releases.lock().await.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn takeover_after_a_stalled_leader_gets_the_next_generation() {
    let store = Arc::new(TestLeaseStore::default());
    store.script_renewals([RenewStep::Stall]).await;
    let leader = WorkloadLog::default();
    let shutdown_a = CancellationToken::new();
    let started = Instant::now();
    let handle_a = spawn_supervisor(
        store.clone(),
        deadline_config(),
        shutdown_a.clone(),
        leader.clone(),
    );
    tokio::time::sleep_until(started + DEADLINE).await;
    settle().await;
    shutdown_a.cancel();
    handle_a.await.expect("leader should join");

    // Simulate wall-clock expiry of A's row, then let B take over.
    store
        .rows
        .lock()
        .await
        .get_mut("test.background")
        .unwrap()
        .expires_at = start() - chrono::Duration::seconds(1);
    let follower = WorkloadLog::default();
    let shutdown_b = CancellationToken::new();
    let handle_b = spawn_supervisor(
        store.clone(),
        RuntimeLeaseConfig::new(TEST_LEASE.clone(), node('b')),
        shutdown_b.clone(),
        follower.clone(),
    );
    settle().await;
    let leader_last = *leader.generations().last().unwrap();
    assert_eq!(follower.generations(), vec![leader_last + 1]);
    shutdown_b.cancel();
    handle_b.await.expect("follower should join");
}

mod panic_isolation;
mod renewal;
