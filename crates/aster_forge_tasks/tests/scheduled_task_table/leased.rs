//! The leased scheduled group over the real stores (#640): the scheduled task table and the
//! runtime lease table, migrated as a product does, on every backend.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::schema::ForgeStore as _;
use aster_forge_db_migration::{ForgeMigrations, run_product_migrations};
use aster_forge_runtime::{
    RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseConfig, RuntimeLeaseDbStore,
};
use aster_forge_tasks::{
    LeasedScheduledRuntimeConfig, ScheduledRunOutcome, ScheduledRuntimeTaskGroup, ScheduledTask,
    ScheduledTaskDbStore, ScheduledTaskKey, ScheduledTaskName, TaskCoreError, TaskRuntimeStatus,
};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::ManualClock;
use sea_orm::DatabaseConnection;
use tokio_util::sync::CancellationToken;

use super::common::{Backend, NoProduct, at, lock};

const NAMESPACE: ReverseDns = ReverseDns::new("com.astercosm.test");
const LEASE_ID: ReverseDns = ReverseDns::new("com.astercosm.test.background");

/// The group's one scheduled task.
const CLEANUP: ScheduledTaskName = ScheduledTaskName::new("cleanup");

/// Called by each run of the group's scheduled task.
type Record = Arc<dyn Fn() + Send + Sync>;

/// The two stores over `db`, migrated with the tasks and runtime sets, reading `clock`.
async fn stores(
    db: &DatabaseConnection,
    clock: &ManualClock,
) -> (ScheduledTaskDbStore, RuntimeLeaseDbStore) {
    let ready = run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new()
            .extend(aster_forge_tasks::migrations())
            .extend(aster_forge_runtime::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(Arc::new(clock.clone())),
    )
    .await
    .expect("migrations");
    (
        ScheduledTaskDbStore::connect(&ready, ()).expect("tasks store"),
        RuntimeLeaseDbStore::connect(&ready, ()).expect("lease store"),
    )
}

fn owner() -> RuntimeId {
    RuntimeId::generate()
}

/// A lease with a short TTL (2 s), renewed every `renew` and retried every 20 ms on standby,
/// with a 100 ms margin, so the local deadline is 1.9 s after a send.
fn lease(owner_id: RuntimeId, renew: Duration) -> RuntimeLeaseConfig {
    RuntimeLeaseConfig::new(LEASE_ID, owner_id)
        .ttl(Duration::from_secs(2))
        .renew_interval(renew)
        .standby_retry_interval(Duration::from_millis(20))
        .safety_margin(Duration::from_millis(100))
}

/// Waits (real time, bounded) until `done` holds.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

async fn acquire(leases: &RuntimeLeaseDbStore, owner_id: &RuntimeId) -> RuntimeLeaseAcquire {
    leases
        .try_acquire(RuntimeLeaseClaim {
            lease_id: &LEASE_ID,
            owner_id,
            ttl: Duration::from_secs(2),
        })
        .await
        .expect("acquire")
}

/// A running group with one scheduled task, which counts the group's starts (lease acquisitions)
/// and stops (its runner ending), and its status.
struct Group {
    status: TaskRuntimeStatus,
    shutdown: CancellationToken,
    run: tokio::task::JoinHandle<()>,
    starts: Arc<AtomicUsize>,
    stops: Arc<AtomicUsize>,
}

/// Counts a group's stop when its scheduled task's runner ends (it owns the task's closures).
struct Stopped(Arc<AtomicUsize>);

impl Drop for Stopped {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn start(
    tasks: ScheduledTaskDbStore,
    leases: RuntimeLeaseDbStore,
    lease: RuntimeLeaseConfig,
    record: Record,
) -> Group {
    let config = LeasedScheduledRuntimeConfig::new(NAMESPACE, lease, leases, tasks);
    let status = config.status();
    let shutdown = CancellationToken::new();
    let (starts, stops) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (group_starts, group_stops) = (Arc::clone(&starts), Arc::clone(&stops));
    let run = tokio::spawn(config.run(
        shutdown.clone(),
        // Built on each lease acquisition: one start per leadership, one stop when its runner
        // ends with the lease.
        move |group: &mut ScheduledRuntimeTaskGroup<'_>| {
            group_starts.fetch_add(1, Ordering::SeqCst);
            let stopped = Stopped(Arc::clone(&group_stops));
            let record = Arc::clone(&record);
            group.register(ScheduledTask {
                name: CLEANUP,
                display_name: "Cleanup",
                interval: move || {
                    let _owned = &stopped;
                    Duration::from_hours(1)
                },
                jitter_cap: None,
                run: move || {
                    let record = Arc::clone(&record);
                    async move {
                        record();
                        ScheduledRunOutcome::Worked {
                            summary: "cleaned".to_owned(),
                        }
                    }
                },
            });
        },
    ));
    Group {
        status,
        shutdown,
        run,
        starts,
        stops,
    }
}

impl Group {
    async fn stop(self) {
        self.shutdown.cancel();
        self.run.await.expect("the group stops");
        assert!(!self.status.is_running());
        assert!(!self.status.ready());
    }
}

/// Hold the body open so the catalog shows the runner's actual claim, not a completed run.
/// The clock stays fixed, so a renewal cannot move the expiry during the read.
async fn stored_claim_ttl(
    config: LeasedScheduledRuntimeConfig,
    tasks: &ScheduledTaskDbStore,
) -> Duration {
    let shutdown = CancellationToken::new();
    let entered = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&entered);
    let run = config.run(shutdown.clone(), move |group| {
        let signal = Arc::clone(&signal);
        group.register(ScheduledTask {
            name: CLEANUP,
            display_name: "Cleanup",
            interval: || Duration::from_hours(1),
            jitter_cap: None,
            run: move || {
                signal.notify_one();
                std::future::pending::<ScheduledRunOutcome>()
            },
        });
    });
    let observe = async {
        entered.notified().await;
        let row = tasks
            .find(&ScheduledTaskKey::new(NAMESPACE, CLEANUP))
            .await
            .expect("catalog")
            .expect("row");
        shutdown.cancel();
        let claim = row.claim.expect("the running body holds a claim");
        claim
            .claim_expires_at
            .signed_duration_since(claim.claimed_at)
            .to_std()
            .expect("positive TTL")
    };
    let ((), ttl) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run, observe)
    })
    .await
    .expect("the group claims and releases the firing");
    ttl
}

/// Compare the full duration, not its whole seconds or the store's rounded microseconds.
pub(super) async fn claim_ttl_bounds_are_checked_at_construction(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(at(0, 0));
    let (tasks, leases) = stores(&db, &clock).await;
    let config = || {
        LeasedScheduledRuntimeConfig::new(
            NAMESPACE,
            lease(owner(), Duration::from_millis(500)),
            leases.clone(),
            tasks.clone(),
        )
    };
    let min = Duration::from_secs(1);
    let max = Duration::from_hours(366 * 24);
    let step = Duration::from_nanos(1);
    for refused in [
        Duration::ZERO,
        Duration::from_millis(999),
        min.saturating_sub(step),
    ] {
        match config().claim_ttl(refused) {
            Err(TaskCoreError::ScheduledClaimTtlTooShort) => {}
            Err(other) => panic!("unexpected error for {refused:?}: {other:?}"),
            Ok(_) => panic!("a {refused:?} claim TTL must be refused"),
        }
    }
    assert_eq!(
        stored_claim_ttl(config(), &tasks).await,
        Duration::from_mins(2)
    );
    for (ttl, stored) in [
        (min, min),
        (
            min.saturating_add(step),
            min.saturating_add(Duration::from_micros(1)),
        ),
        (max.saturating_sub(step), max),
        (max, max),
    ] {
        let accepted = config()
            .claim_ttl(ttl)
            .expect("within the inclusive bounds");
        assert!(!accepted.status().is_running(), "{ttl:?}");
        assert_eq!(stored_claim_ttl(accepted, &tasks).await, stored, "{ttl:?}");
    }
    for refused in [max.saturating_add(step), Duration::MAX] {
        let Err(error) = config().claim_ttl(refused) else {
            panic!("a {refused:?} claim TTL must be refused");
        };
        assert!(matches!(
            error,
            TaskCoreError::ScheduledClaimTtlTooLong {
                max_secs: 31_622_400
            }
        ));
        assert_eq!(
            error.to_string(),
            "a scheduled task claim TTL must be at most 31622400 seconds"
        );
    }
    assert_eq!(
        TaskCoreError::ScheduledClaimTtlTooShort.to_string(),
        "a scheduled task claim TTL must be at least one second"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The leader runs its scheduled task, records the run as its run status, and releases the lease at
/// shutdown: another owner acquires it at once.
pub(super) async fn the_leader_runs_its_workers_and_releases_the_lease(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(at(0, 0));
    let (tasks, leases) = stores(&db, &clock).await;
    let recorded = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&recorded);
    let leader = owner();
    let catalog = tasks.clone();
    let group = start(
        tasks,
        leases.clone(),
        lease(leader.clone(), Duration::from_millis(500)),
        Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        }),
    );
    until("the scheduled run is recorded", || {
        recorded.load(Ordering::SeqCst) == 1
    })
    .await;
    // The run's outcome is the task's run status, under the display name it registered.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let statuses = catalog.statuses(&NAMESPACE).await.expect("statuses");
            if let [status] = statuses.as_slice()
                && status.last_summary.as_deref() == Some("cleaned")
            {
                assert_eq!(status.display_name, "Cleanup");
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the run's outcome is recorded");
    assert!(
        group.status.ready(),
        "a leader whose store answers is ready"
    );
    assert_eq!(group.starts.load(Ordering::SeqCst), 1);
    let holder = leases
        .current_holder(&LEASE_ID)
        .await
        .expect("holder")
        .expect("held");
    assert_eq!(holder.owner_id, leader.as_str());
    assert_eq!(holder.generation, 1);
    let stops = Arc::clone(&group.stops);
    group.stop().await;
    assert_eq!(stops.load(Ordering::SeqCst), 1);

    assert!(
        acquire(&leases, &owner()).await.acquired(),
        "the leader released the lease at shutdown"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A standby whose lease store answers is ready without owning the lease, while another owner
/// holds it, and runs no task; once the lease table fails it is not ready.
pub(super) async fn a_healthy_standby_is_ready_and_a_failing_store_is_not(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(at(0, 0));
    let (tasks, leases) = stores(&db, &clock).await;
    assert!(
        acquire(&leases, &owner()).await.acquired(),
        "another owner holds it"
    );

    let group = start(
        tasks,
        leases,
        lease(owner(), Duration::from_millis(500)),
        Arc::new(|| {}),
    );
    until("the standby is ready", || group.status.ready()).await;
    assert_eq!(
        group.starts.load(Ordering::SeqCst),
        0,
        "a standby runs no task"
    );

    db.execute_sql("DROP TABLE aster_forge_runtime_leases")
        .await
        .expect("drop");
    until("a failing lease store makes the standby not ready", || {
        !group.status.ready()
    })
    .await;
    group.stop().await;
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A failed renewal makes the real group unready and stops its worker. The supervisor's
/// paused-clock test checks the exact 1.9 s cancellation deadline: polling after the worker
/// has finished cleaning up cannot measure the instant the token was cancelled.
pub(super) async fn a_leader_whose_store_fails_stops_and_is_not_ready(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(at(0, 0));
    let (tasks, leases) = stores(&db, &clock).await;
    let group = start(
        tasks,
        leases,
        lease(owner(), Duration::from_millis(300)),
        Arc::new(|| {}),
    );
    until("the leader runs its task", || {
        group.starts.load(Ordering::SeqCst) == 1
    })
    .await;
    assert!(group.status.ready());

    db.execute_sql("DROP TABLE aster_forge_runtime_leases")
        .await
        .expect("drop");
    until("the leader is not ready", || !group.status.ready()).await;
    until("the leader's task stopped", || {
        group.stops.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(group.starts.load(Ordering::SeqCst), 1, "no second leader");
    assert!(group.status.is_running(), "the supervisor stays alive");
    assert!(!group.status.ready(), "not ready while the store fails");
    group.stop().await;
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A leader whose lease another owner took over after it expired loses it at its next renewal:
/// its workload stops, the new owner keeps the lease, and the old leader goes on as a healthy
/// standby (ready, no task).
pub(super) async fn a_leader_taken_over_stops_and_stands_by(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(at(0, 0));
    let (tasks, leases) = stores(&db, &clock).await;
    // Renews 1.4 s after each send, so the takeover below happens between two renewals.
    let group = start(
        tasks,
        leases.clone(),
        lease(owner(), Duration::from_millis(1400)),
        Arc::new(|| {}),
    );
    until("the leader runs its task", || {
        group.starts.load(Ordering::SeqCst) == 1
    })
    .await;

    clock.set(at(10, 0));
    let successor = owner();
    let RuntimeLeaseAcquire::Acquired { generation } = acquire(&leases, &successor).await else {
        panic!("the expired lease is taken over");
    };
    assert_eq!(generation, 2);
    until("the old leader's task stopped", || {
        group.stops.load(Ordering::SeqCst) == 1
    })
    .await;
    until("the old leader stands by", || group.status.ready()).await;
    assert_eq!(
        group.starts.load(Ordering::SeqCst),
        1,
        "it did not start again"
    );
    let holder = leases
        .current_holder(&LEASE_ID)
        .await
        .expect("holder")
        .expect("held");
    assert_eq!(holder.owner_id, successor.as_str());
    group.stop().await;
    db.close().await.expect("close");
    database.cleanup().await;
}
