//! The leased scheduled group over the real stores on `SQLite` (#640): the scheduled task table
//! and the runtime lease table, migrated as a product does.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::schema::ForgeStore;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_runtime::{
    RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseConfig, RuntimeLeaseDbStore,
};
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::ManualClock;
use sea_orm::{ConnectOptions, Database, DatabaseConnection};
use sea_orm_migration::{MigrationTrait, MigratorTrait};
use tokio_util::sync::CancellationToken;

use super::tests::{owner, test_interval, test_start};
use super::{LeasedScheduledRuntimeConfig, ScheduledRuntimeTaskGroup, ScheduledTaskClaim};
use crate::{RegisteredRuntimeTaskKind, ScheduledTaskDbStore, ScheduledTaskName};

/// The group's one scheduled task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestRuntimeTask {
    Cleanup,
}

impl RegisteredRuntimeTaskKind for TestRuntimeTask {
    fn wire_value(self) -> &'static ScheduledTaskName {
        static CLEANUP: ScheduledTaskName = ScheduledTaskName::new("cleanup");
        &CLEANUP
    }

    fn display_name(self) -> &'static str {
        "Cleanup"
    }

    fn from_wire_value(value: &str) -> Option<Self> {
        (value == "cleanup").then_some(Self::Cleanup)
    }
}

const LEASE_ID: ReverseDns = ReverseDns::new("com.astercosm.test.background");

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// One in-memory `SQLite` database with the scheduled task and runtime lease tables, and the
/// two stores over it.
async fn stores() -> (
    DatabaseConnection,
    ScheduledTaskDbStore,
    RuntimeLeaseDbStore,
) {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options).await.expect("sqlite");
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new()
            .extend(crate::migrations())
            .extend(aster_forge_runtime::migrations()),
        &MigrationLockOptions::new("aster-forge-tasks-leased-test"),
        aster_forge_db::clock::Clock::new(Arc::new(ManualClock::new(test_start()))),
    )
    .await
    .expect("migrations");
    let tasks = ScheduledTaskDbStore::connect(&ready).expect("tasks store");
    let leases = RuntimeLeaseDbStore::connect(&ready).expect("lease store");
    (db, tasks, leases)
}

fn lease(owner_name: &str) -> RuntimeLeaseConfig {
    RuntimeLeaseConfig::new(LEASE_ID, owner(owner_name))
        .ttl(Duration::from_secs(30))
        .renew_interval(Duration::from_secs(10))
        .standby_retry_interval(Duration::from_millis(20))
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

/// The leader runs its singleton worker and its scheduled task, records the run, and releases
/// the lease at shutdown: another owner acquires it at once.
#[tokio::test]
async fn the_leader_runs_its_workers_and_releases_the_lease() {
    let (_db, tasks, leases) = stores().await;
    let worker_runs = Arc::new(AtomicUsize::new(0));
    let scheduled_runs = Arc::new(AtomicUsize::new(0));
    let recorded_runs = Arc::new(AtomicUsize::new(0));
    let shutdown = CancellationToken::new();
    let (recorded, stop) = (Arc::clone(&recorded_runs), shutdown.clone());
    let config = LeasedScheduledRuntimeConfig::new(
        ReverseDns::new("com.astercosm.test"),
        lease("leader"),
        leases.clone(),
        tasks,
        (),
        |_| "panic",
        move |(), _name, claim: ScheduledTaskClaim, _started_at, _finished_at, outcome| {
            let (recorded, stop) = (Arc::clone(&recorded), stop.clone());
            async move {
                assert_eq!(claim.key.name().as_str(), "cleanup");
                assert_eq!(outcome, "ok");
                recorded.fetch_add(1, Ordering::SeqCst);
                stop.cancel();
            }
        },
    )
    .claim_ttl(Duration::from_secs(30));
    let status = config.status();
    let fences = Arc::new(Mutex::new(Vec::new()));
    let (group_fences, group_workers, group_scheduled) = (
        Arc::clone(&fences),
        Arc::clone(&worker_runs),
        Arc::clone(&scheduled_runs),
    );
    config
        .run(
            shutdown.clone(),
            move |group: &mut ScheduledRuntimeTaskGroup<
                '_,
                TestRuntimeTask,
                (),
                _,
                _,
                &'static str,
            >| {
                group_fences.lock().unwrap().push(group.lease_fence());
                let worker_runs = Arc::clone(&group_workers);
                group.singleton_worker(move |shutdown_token, ()| async move {
                    worker_runs.fetch_add(1, Ordering::SeqCst);
                    shutdown_token.cancelled().await;
                });
                let scheduled_runs = Arc::clone(&group_scheduled);
                group.scheduled(TestRuntimeTask::Cleanup, test_interval, None, move |()| {
                    let scheduled_runs = Arc::clone(&scheduled_runs);
                    async move {
                        scheduled_runs.fetch_add(1, Ordering::SeqCst);
                        "ok"
                    }
                });
            },
        )
        .await;

    assert!(!status.is_running());
    assert!(!status.ready());
    let fences = fences.lock().unwrap().clone();
    assert_eq!(fences.len(), 1);
    assert_eq!(fences[0].lease_id, LEASE_ID);
    assert_eq!(fences[0].owner_id, owner("leader"));
    assert_eq!(fences[0].generation, 1);
    assert_eq!(worker_runs.load(Ordering::SeqCst), 1);
    assert_eq!(scheduled_runs.load(Ordering::SeqCst), 1);
    assert_eq!(recorded_runs.load(Ordering::SeqCst), 1);
    let next = leases
        .try_acquire(RuntimeLeaseClaim {
            lease_id: &LEASE_ID,
            owner_id: &owner("successor"),
            ttl: Duration::from_secs(30),
        })
        .await
        .expect("acquire");
    assert!(next.acquired(), "the leader released the lease at shutdown");
}

/// A standby whose lease store answers is ready without owning the lease, while another owner
/// holds it (#640: the status reads the supervisor's `RuntimeLeaseHealth`). When the store stops
/// answering, it is not ready; once the group stops, it is neither running nor ready.
#[tokio::test]
async fn a_healthy_standby_is_ready_and_a_failing_store_is_not() {
    let (db, tasks, leases) = stores().await;
    let held = leases
        .try_acquire(RuntimeLeaseClaim {
            lease_id: &LEASE_ID,
            owner_id: &owner("holder"),
            ttl: Duration::from_hours(1),
        })
        .await
        .expect("acquire");
    assert!(matches!(held, RuntimeLeaseAcquire::Acquired { .. }));

    let worker_runs = Arc::new(AtomicUsize::new(0));
    let config = LeasedScheduledRuntimeConfig::new(
        ReverseDns::new("com.astercosm.test"),
        lease("standby"),
        leases,
        tasks,
        (),
        |_| "panic",
        |(), _name: TestRuntimeTask, _claim, _started_at, _finished_at, _outcome: &'static str| async {
        },
    );
    let status = config.status();
    assert!(
        !status.ready(),
        "not ready before the supervisor reached the store"
    );
    let shutdown = CancellationToken::new();
    let group_workers = Arc::clone(&worker_runs);
    let run = tokio::spawn(config.run(
        shutdown.clone(),
        move |group: &mut ScheduledRuntimeTaskGroup<
            '_,
            TestRuntimeTask,
            (),
            _,
            _,
            &'static str,
        >| {
            let worker_runs = Arc::clone(&group_workers);
            group.singleton_worker(move |shutdown_token, ()| async move {
                worker_runs.fetch_add(1, Ordering::SeqCst);
                shutdown_token.cancelled().await;
            });
        },
    ));

    until("the standby is ready", || status.ready()).await;
    assert_eq!(
        worker_runs.load(Ordering::SeqCst),
        0,
        "a standby runs no worker"
    );

    db.execute_sql("DROP TABLE aster_forge_runtime_leases")
        .await
        .expect("drop");
    until("a failing lease store makes the standby not ready", || {
        !status.ready()
    })
    .await;

    shutdown.cancel();
    run.await.expect("the group stops");
    assert!(!status.is_running());
    assert!(!status.ready());
}
