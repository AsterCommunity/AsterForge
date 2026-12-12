//! The queue's upkeep (#706): the reconcile runs on every pass, whatever the retention, and the
//! purge only when the retention is finite.

use std::sync::Arc;

use aster_forge_config::system::{
    ConfigSource, ConfigValueType, ConfigVisibility, SyncRuntimeConfig, SystemConfigEntry,
};

use super::executor::lane;
use super::quarantine::{corrupt_unreadable, repair};
use super::*;
use crate::{
    RetentionDays, ScheduledEvents, ScheduledRunOutcome, ScheduledTaskDbStore, TaskQueue,
    UpkeepInterval, UpkeepSettings,
};

aster_forge_config::define_config_registry! {
    static REGISTRY: ConfigRegistry<Product> = [Upkeep];
}

aster_forge_config::define_config_group! {
    group Upkeep: ConfigGroup<Product>;
    const INTERVAL: UpkeepInterval = ("upkeep_interval_secs", UpkeepInterval::secs::<3600>);
    const RETENTION: RetentionDays = ("task_retention_days", RetentionDays::new::<1>);
}

pub(super) async fn contract(backend: Backend) {
    the_upkeep_reconciles_on_every_pass_and_purges_only_a_finite_retention(backend).await;
    a_failed_reconcile_fails_the_run(backend).await;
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
        updated_at: DateTime::UNIX_EPOCH,
        updated_by: None,
    }
}

/// The scheduled task events of [`NAMESPACE`] over the same database (the migrations are
/// already applied), as a group of that namespace hands them to the upkeep.
async fn events(db: &DatabaseConnection) -> ScheduledEvents {
    let ready = run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(crate::migrations()),
        &MigrationLockOptions::new("aster-forge-tasks-store-test"),
        aster_forge_db::clock::Clock::new(Arc::new(ManualClock::new(at(0)))),
    )
    .await
    .expect("the tasks migrations are current");
    ScheduledEvents {
        namespace: NAMESPACE,
        store: ScheduledTaskDbStore::connect(&ready, ()).expect("the scheduled store connects"),
    }
}

/// A pending task of `kind` (one per call, so no other task is claimed first) quarantined by a
/// claim, then repaired in place: only a reconcile readmits it.
async fn quarantined_then_repaired(tasks: &Tasks, kind: &str, at_secs: i64) -> i64 {
    let id = tasks.enqueue(at(at_secs), task(kind)).await.row.id;
    corrupt_unreadable(tasks, id).await;
    let claimed = tasks
        .at(at(at_secs))
        .claim(&lane(&[kind], 1, None))
        .await
        .expect("claim")
        .into_tasks();
    assert!(claimed.is_empty(), "{claimed:?}");
    assert!(tasks.quarantined(id).await);
    repair(tasks, id).await;
    id
}

/// Kept forever (0), a pass is the reconcile alone: it readmits a repaired quarantined task and
/// purges nothing, not even a task that finished long ago. With a retention of one day, the
/// same pass also purges that task, and the reconcile still readmits the next repaired one.
async fn the_upkeep_reconciles_on_every_pass_and_purges_only_a_finite_retention(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let finished = tasks.enqueue(at(0), task("render")).await.row.id;
    tasks
        .at(at(10))
        .cancel(&NAMESPACE, finished)
        .await
        .expect("cancel");
    let config: Arc<SyncRuntimeConfig<Product>> =
        SyncRuntimeConfig::load_at_startup(Vec::new()).into_config();
    config.apply(retention("0"));
    let upkeep = TaskQueue::new(tasks.store.clone(), NAMESPACE).upkeep(
        events(&tasks.db).await,
        &UpkeepSettings::new(Arc::clone(&config), &INTERVAL),
        &RETENTION,
    );

    let first = quarantined_then_repaired(&tasks, "first", 20).await;
    tasks.at(at(10 * 86_400));
    assert_eq!((upkeep.run)().await, ScheduledRunOutcome::Idle);
    assert!(
        !tasks.quarantined(first).await,
        "the reconcile readmitted it"
    );
    assert!(
        tasks
            .store
            .find(&NAMESPACE, finished)
            .await
            .expect("find")
            .is_some(),
        "kept forever: no purge"
    );

    config.apply(retention("1"));
    let second = quarantined_then_repaired(&tasks, "second", 10 * 86_400 + 30).await;
    tasks.at(at(11 * 86_400));
    assert_eq!(
        (upkeep.run)().await,
        ScheduledRunOutcome::Worked {
            summary: "deleted 1 finished tasks".to_owned()
        }
    );
    assert!(
        !tasks.quarantined(second).await,
        "the reconcile readmitted it"
    );
    assert!(
        tasks
            .store
            .find(&NAMESPACE, finished)
            .await
            .expect("find")
            .is_none(),
        "a finite retention purges"
    );
    tasks.close().await;
}

/// The reconcile is a step of its own: when it fails (the pool is closed, and kept forever it is
/// the pass's only step), the run fails with its code.
async fn a_failed_reconcile_fails_the_run(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let config: Arc<SyncRuntimeConfig<Product>> =
        SyncRuntimeConfig::load_at_startup(Vec::new()).into_config();
    config.apply(retention("0"));
    let upkeep = TaskQueue::new(tasks.store.clone(), NAMESPACE).upkeep(
        events(&tasks.db).await,
        &UpkeepSettings::new(Arc::clone(&config), &INTERVAL),
        &RETENTION,
    );
    tasks.db.close_by_ref().await.expect("close the pool");
    let outcome = (upkeep.run)().await;
    assert!(
        matches!(
            outcome,
            ScheduledRunOutcome::Failed {
                code: "quarantine",
                ..
            }
        ),
        "{outcome:?}"
    );
    tasks.database.cleanup().await;
}
