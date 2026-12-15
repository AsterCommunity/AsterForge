//! The tasks domain's upkeep (#706) on every backend: it deletes the scheduled task events past
//! the retention the product stores, and for 0 or a value that does not read (kept forever) it
//! deletes none.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::sync::Arc;

use aster_forge_config::system::{
    ConfigSource, ConfigValueType, ConfigVisibility, SyncRuntimeConfig, SystemConfigEntry,
};
use aster_forge_db_migration::{ForgeMigrations, run_product_migrations};
use aster_forge_runtime::{RuntimeLeaseConfig, RuntimeLeaseDbStore};
use aster_forge_tasks::{
    LeasedScheduledRuntimeConfig, RetentionDays, ScheduledRunOutcome, ScheduledRuntimeTaskGroup,
    TaskQueue, TaskStore, UpkeepInterval, UpkeepSettings,
};
use tokio_util::sync::CancellationToken;

use super::*;
use aster_forge_api::PageLimit;

aster_forge_config::define_config_registry! {
    static REGISTRY: ConfigRegistry<Product> = [Upkeep];
}

aster_forge_config::define_config_group! {
    group Upkeep: ConfigGroup<Product>;
    const INTERVAL: UpkeepInterval = ("upkeep_interval_secs", UpkeepInterval::secs::<3600>);
    const RETENTION: RetentionDays = ("task_retention_days", RetentionDays::new::<1>);
}

fn retention(days: &str) -> SystemConfigEntry {
    SystemConfigEntry {
        id: 1,
        key: "task_retention_days".to_owned(),
        value: days.to_owned(),
        value_type: ConfigValueType::Number,
        requires_restart: false,
        is_sensitive: false,
        source: ConfigSource::System,
        visibility: ConfigVisibility::Private,
        category: "maintenance".to_owned(),
        description: "test config".to_owned(),
        namespace: String::new(),
        updated_at: chrono::DateTime::UNIX_EPOCH,
        updated_by: None,
    }
}

/// Three runs of [`KEY`] leave three events (worked, failed, recovered), a minute apart from
/// `at(0)`.
async fn three_events(store: &Tasks) {
    store
        .at(at(0, 0))
        .ensure_scheduled_task(entry())
        .await
        .expect("row");
    for (minute, outcome) in [
        ScheduledRunOutcome::Worked {
            summary: "removed 3 rows".to_owned(),
        },
        ScheduledRunOutcome::Failed {
            code: "storage",
            text: "down".to_owned(),
        },
        ScheduledRunOutcome::Idle,
    ]
    .into_iter()
    .enumerate()
    {
        let when = at(
            <i64 as TryFrom<usize>>::try_from(minute).expect("minute") * 60,
            0,
        );
        let claim = store
            .at(when)
            .claim_scheduled_task(request(&owner("runtime-a")))
            .await
            .expect("claim")
            .expect("due");
        assert_eq!(
            store
                .complete_scheduled_task(ScheduledTaskCompletion {
                    claim,
                    outcome,
                    started_at: when,
                    finished_at: when,
                    interval: Duration::from_mins(1),
                })
                .await
                .expect("complete"),
            FencedWrite::Applied
        );
    }
}

/// Three runs leave three events (worked, failed, recovered), a minute apart. With a retention
/// of one day, a run a day and 90 seconds after the first deletes the two older ones; a retention
/// of 0, or one that does not read, deletes nothing.
pub(super) async fn the_tasks_upkeep_deletes_events_past_the_retention(backend: Backend) {
    let (database, db) = backend.open().await;
    let (clock, process) = Tasks::clock();
    let ready = migrate_tasks(&db, process).await.expect("migrate");
    let store = Tasks::connect(&ready, clock);
    let queue = TaskQueue::new(
        TaskStore::connect(&ready, owner("runtime-a")).expect("task store"),
        NAMESPACE,
    );
    three_events(&store).await;
    let events = |store: Tasks| async move {
        store
            .events(&NAMESPACE, PageLimit::new(10, u64::MAX), None)
            .await
            .expect("events")
            .total
    };
    assert_eq!(events(store.clone()).await, 3);

    let config: Arc<SyncRuntimeConfig<Product>> =
        SyncRuntimeConfig::load_at_startup(Vec::new()).into_config();
    let upkeep = queue.upkeep(
        store.store.events_for(NAMESPACE),
        &UpkeepSettings::new(Arc::clone(&config), &INTERVAL),
        &RETENTION,
    );
    assert_eq!(upkeep.name.as_str(), "com.astercosm.forge.tasks.upkeep");
    store.at(at(86_400 + 90, 0));
    assert_eq!(
        (upkeep.run)().await,
        ScheduledRunOutcome::Worked {
            summary: "deleted 2 scheduled task events".to_owned()
        }
    );
    assert_eq!(events(store.clone()).await, 1);

    // Kept forever, a pass is the quarantine reconcile alone (the store tests cover it): no
    // event goes.
    for kept in ["0", "-3"] {
        config.apply(retention(kept));
        store.at(at(10 * 86_400, 0));
        assert_eq!((upkeep.run)().await, ScheduledRunOutcome::Idle, "{kept}");
        assert_eq!(events(store.clone()).await, 1, "{kept}");
    }

    db.close().await.expect("close");
    database.cleanup().await;
}

/// The queue's namespace and the scheduler's differ: the upkeep, registered through the leased
/// group (`group.events()`), purges the events of the scheduler's namespace, where they are
/// written, so a run a day and 90 seconds after the first deletes the two older ones.
pub(super) async fn the_tasks_upkeep_purges_the_schedulers_events_whatever_the_queues_namespace(
    backend: Backend,
) {
    let (database, db) = backend.open().await;
    let (clock, process) = Tasks::clock();
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new()
            .extend(aster_forge_tasks::migrations())
            .extend(aster_forge_runtime::migrations()),
        &lock(),
        process,
    )
    .await
    .expect("migrate");
    let store = Tasks::connect(&ready, clock);
    three_events(&store).await;
    let leader = owner("runtime-a");
    let queue = TaskQueue::new(
        TaskStore::connect(&ready, leader.clone()).expect("task store"),
        ReverseDns::new("com.astercosm.forge.test.queue"),
    );
    let settings = UpkeepSettings::new(
        SyncRuntimeConfig::<Product>::load_at_startup(Vec::new()).into_config(),
        &INTERVAL,
    );
    store.at(at(86_400 + 90, 0));
    let scheduler = LeasedScheduledRuntimeConfig::new(
        NAMESPACE,
        RuntimeLeaseConfig::new(
            ReverseDns::new("com.astercosm.forge.test.background"),
            leader,
        )
        .ttl(Duration::from_secs(2))
        .renew_interval(Duration::from_millis(500))
        .standby_retry_interval(Duration::from_millis(20))
        .safety_margin(Duration::from_millis(100)),
        RuntimeLeaseDbStore::connect(&ready, ()).expect("lease store"),
        store.store.clone(),
    );
    let shutdown = CancellationToken::new();
    let run = tokio::spawn(scheduler.run(
        shutdown.clone(),
        move |group: &mut ScheduledRuntimeTaskGroup<'_>| {
            group.register(queue.upkeep(group.events(), &settings, &RETENTION));
        },
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let statuses = store.statuses(&NAMESPACE).await.expect("statuses");
            if statuses.iter().any(|status| {
                status.last_summary.as_deref() == Some("deleted 2 scheduled task events")
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the upkeep purged the scheduler's events");
    shutdown.cancel();
    run.await.expect("the group stops");
    db.close().await.expect("close");
    database.cleanup().await;
}
