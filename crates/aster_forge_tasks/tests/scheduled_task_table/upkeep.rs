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
use aster_forge_tasks::{
    RetentionDays, ScheduledRunOutcome, TaskQueue, TaskStore, UpkeepInterval, UpkeepSettings,
};

use super::*;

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
    let events = |store: Tasks| async move {
        store
            .events(&NAMESPACE, 10, None)
            .await
            .expect("events")
            .total
    };
    assert_eq!(events(store.clone()).await, 3);

    let config: Arc<SyncRuntimeConfig<Product>> =
        SyncRuntimeConfig::load_at_startup(Vec::new()).into_config();
    let upkeep = queue.upkeep(
        store.store.clone(),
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
