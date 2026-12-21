//! End-to-end: the public lease supervisor over `RuntimeLeaseDbStore` on a real database, with a
//! guarded transaction holding the lease row while renewal runs (#899). The renewal hits a
//! retryable lock timeout, the supervisor retries, the retry succeeds before the local deadline,
//! and the workload is never stopped or handed a new generation.

use super::*;
use aster_forge_runtime::{RuntimeLeaseConfig, RuntimeLeaseHealth, run_runtime_lease_supervisor};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;

/// Upper bound for the whole coordinated scenario.
const SCENARIO_TIMEOUT: Duration = Duration::from_secs(30);
/// Poll interval while waiting for a health transition.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

async fn wait_until(deadline: Instant, what: &str, condition: impl Fn() -> bool) {
    loop {
        if condition() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        sleep(POLL_INTERVAL).await;
    }
}

/// A running supervisor and the facts its workload exposed.
struct Supervised {
    health: RuntimeLeaseHealth,
    shutdown: CancellationToken,
    starts: Arc<AtomicUsize>,
    stops: Arc<AtomicUsize>,
    token_slot: Arc<Mutex<Option<CancellationToken>>>,
    handle: JoinHandle<()>,
}

impl Supervised {
    async fn start(
        store: RuntimeLeaseDbStore,
        config: RuntimeLeaseConfig,
    ) -> (Self, RuntimeLeaseFence) {
        let health = RuntimeLeaseHealth::default();
        let shutdown = CancellationToken::new();
        let starts = Arc::new(AtomicUsize::new(0));
        let stops = Arc::new(AtomicUsize::new(0));
        let token_slot = Arc::new(Mutex::new(None::<CancellationToken>));
        let (fence_tx, fence_rx) = oneshot::channel();
        let mut fence_tx = Some(fence_tx);
        let handle = {
            let health = health.clone();
            let shutdown = shutdown.clone();
            let starts = starts.clone();
            let stops = stops.clone();
            let token_slot = token_slot.clone();
            tokio::spawn(async move {
                run_runtime_lease_supervisor(
                    store,
                    config,
                    &health,
                    shutdown,
                    move |token, fence| {
                        starts.fetch_add(1, Ordering::SeqCst);
                        *token_slot.lock().expect("token slot") = Some(token);
                        if let Some(tx) = fence_tx.take() {
                            assert!(tx.send(fence).is_ok(), "the fence receiver waits");
                        }
                    },
                    move |()| {
                        stops.fetch_add(1, Ordering::SeqCst);
                        async {}
                    },
                )
                .await;
            })
        };
        let fence = tokio::time::timeout(SCENARIO_TIMEOUT, fence_rx)
            .await
            .expect("the supervisor acquires")
            .expect("the fence is sent");
        let supervised = Self {
            health,
            shutdown,
            starts,
            stops,
            token_slot,
            handle,
        };
        wait_until(
            Instant::now() + Duration::from_secs(2),
            "health available after acquisition",
            || supervised.health.available(),
        )
        .await;
        (supervised, fence)
    }

    fn running(&self) -> bool {
        let slot = self.token_slot.lock().expect("token slot");
        slot.as_ref().is_some_and(|token| !token.is_cancelled())
    }

    fn starts(&self) -> usize {
        self.starts.load(Ordering::SeqCst)
    }

    fn stops(&self) -> usize {
        self.stops.load(Ordering::SeqCst)
    }

    async fn shutdown(self) {
        let Self {
            shutdown,
            stops,
            token_slot,
            handle,
            ..
        } = self;
        shutdown.cancel();
        tokio::time::timeout(SCENARIO_TIMEOUT, handle)
            .await
            .expect("the supervisor stops")
            .expect("the supervisor joins");
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        assert!(
            token_slot
                .lock()
                .expect("token slot")
                .as_ref()
                .expect("workload token")
                .is_cancelled()
        );
    }
}

/// Opens a guarded transaction on `guard_db` that holds the lease row until the returned
/// [`Notify`] is signalled; resolves when that transaction commits.
async fn hold_lease_row(
    guard_db: &DatabaseConnection,
    guard_store: RuntimeLeaseDbStore,
    fence: &RuntimeLeaseFence,
) -> (JoinHandle<Result<(), RuntimeLeaseFenceError>>, Arc<Notify>) {
    let locked = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let guard_db = guard_db.clone();
    let fence = fence.clone();
    let mut task = {
        let locked = locked.clone();
        let release = release.clone();
        tokio::spawn(async move {
            with_transaction(&guard_db, async |txn| {
                let _fenced = guard_store.check_fence_in(txn, &fence).await?;
                locked.notify_one();
                release.notified().await;
                Ok::<_, RuntimeLeaseFenceError>(())
            })
            .await
        })
    };
    let locked_in_time = tokio::time::timeout(SCENARIO_TIMEOUT, async {
        tokio::select! {
            biased;
            outcome = &mut task => Err(outcome.expect("the guarded task joins")),
            () = locked.notified() => Ok(()),
        }
    })
    .await
    .expect("the guarded transaction locks the lease row in time");
    if let Err(error) = locked_in_time {
        panic!("the guarded transaction ended before locking the lease row: {error:?}");
    }
    (task, release)
}

pub(super) async fn supervisor_retries_a_transient_renewal_error(backend: Backend) {
    let (database, db) = backend.open().await;
    migrate_runtime(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");
    db.execute_sql("CREATE TABLE guarded_writes (id BIGINT PRIMARY KEY)")
        .await
        .expect("guarded writes table");

    // The store's connection ends lock waits quickly (50ms on SQLite/PostgreSQL, 1s on MySQL), so
    // a renewal blocked by the guarded transaction fails with a retryable LockTimeout.
    let store_db = second_connection(&database).await;
    aster_forge_db::testing::lock_wait::short_lock_waits(&store_db)
        .await
        .expect("short lock waits");
    let store = store_on(&store_db).await.store;
    let guard_db = second_connection(&database).await;
    let guard_store = store_on(&guard_db).await.store;

    // TTL 12s, renew every 4s, margin TTL/5 = 2.4s: local deadline 9.6s after each send; a
    // failed renewal retries every second (half the tick capped at 1s).
    let config = RuntimeLeaseConfig::new(LEASE_ID, owner("node-a"))
        .ttl(Duration::from_secs(12))
        .renew_interval(Duration::from_secs(4))
        .standby_retry_interval(Duration::from_secs(1));
    let (supervised, fence) = Supervised::start(store, config).await;
    assert_eq!(fence.generation, 1);
    assert_eq!(supervised.starts(), 1);

    let (guard, release) = hold_lease_row(&guard_db, guard_store, &fence).await;
    // The first renewal is due at 4s; the guarded transaction holds the row so it fails with a
    // retryable lock timeout (the store reports Unavailable), well before the 9.6s deadline.
    wait_until(
        Instant::now() + Duration::from_secs(12),
        "the renewal error observed through health",
        || !supervised.health.available(),
    )
    .await;
    assert_eq!(supervised.starts(), 1);
    assert_eq!(supervised.stops(), 0);
    assert!(supervised.running(), "the workload is still running");

    release.notify_one();
    tokio::time::timeout(SCENARIO_TIMEOUT, guard)
        .await
        .expect("the guarded transaction finishes")
        .expect("the guarded task joins")
        .expect("the guarded transaction commits");

    // The next retry is one second later; the next regular renewal tick is four seconds away.
    // Recovery within three seconds therefore proves the retry path succeeded.
    wait_until(
        Instant::now() + Duration::from_secs(3),
        "the renewal retry succeeds before the next regular tick",
        || supervised.health.available(),
    )
    .await;
    assert_eq!(supervised.starts(), 1, "the workload was never restarted");
    assert_eq!(supervised.stops(), 0, "the workload was never stopped");
    assert!(supervised.running());
    let row = stored_lease(&db).await;
    assert_eq!(
        (row.owner_id.as_str(), row.generation),
        (owner("node-a").as_str(), 1),
        "the same acquisition kept the lease"
    );

    supervised.shutdown().await;
    guard_db.close().await.expect("close guard connection");
    store_db.close().await.expect("close store connection");
    db.close().await.expect("close");
    database.cleanup().await;
}
