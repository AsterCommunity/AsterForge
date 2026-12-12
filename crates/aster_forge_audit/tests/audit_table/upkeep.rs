//! The audit domain's upkeep (#706, feature `tasks`) on every backend: it deletes the rows past
//! the retention the product stores, and keeps every row for 0 or a value that does not read.

use std::sync::Arc;

use aster_forge_config::system::{
    ConfigSource, ConfigValueType, ConfigVisibility, SyncRuntimeConfig, SystemConfigEntry,
};
use aster_forge_tasks::{RetentionDays, ScheduledRunOutcome, UpkeepInterval, UpkeepSettings};

use super::*;

aster_forge_config::define_config_registry! {
    static REGISTRY: ConfigRegistry<Product> = [Upkeep];
}

aster_forge_config::define_config_group! {
    group Upkeep: ConfigGroup<Product>;
    const INTERVAL: UpkeepInterval = ("upkeep_interval_secs", UpkeepInterval::secs::<3600>);
    const RETENTION: RetentionDays = ("audit_log_retention_days", RetentionDays::new::<90>);
}

fn retention(days: &str) -> SystemConfigEntry {
    SystemConfigEntry {
        id: 1,
        key: "audit_log_retention_days".to_owned(),
        value: days.to_owned(),
        value_type: ConfigValueType::Number,
        requires_restart: false,
        is_sensitive: false,
        source: ConfigSource::System,
        visibility: ConfigVisibility::Private,
        category: "audit".to_owned(),
        description: "test config".to_owned(),
        namespace: String::new(),
        updated_at: chrono::DateTime::UNIX_EPOCH,
        updated_by: None,
    }
}

/// Ninety days after `start`, the default retention (90 days) deletes the row created before
/// `start` and keeps the one at it; a retention of 0, or one that does not read, deletes nothing.
pub(super) async fn the_audit_upkeep_deletes_rows_past_the_retention(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let start = at(10, 0);
    let rows = vec![
        (request("login"), start - Duration::microseconds(1)),
        (request("login"), start - Duration::microseconds(2)),
        (request("login"), start),
    ];
    store
        .create_many(accepted(rows).await)
        .await
        .expect("fixtures");

    let config: Arc<SyncRuntimeConfig<Product>> =
        SyncRuntimeConfig::load_at_startup(Vec::new()).into_config();
    let upkeep = store.upkeep(
        &UpkeepSettings::new(Arc::clone(&config), &INTERVAL),
        &RETENTION,
    );
    assert_eq!(upkeep.name.as_str(), "com.astercosm.forge.audit.upkeep");
    for kept in ["0", "forever"] {
        config.apply(retention(kept));
        store.at(start + Duration::days(400));
        assert_eq!((upkeep.run)().await, ScheduledRunOutcome::Idle, "{kept}");
        assert_eq!(count_rows(&db, TABLE).await, 3, "{kept}");
    }
    config.apply(retention("90"));
    store.at(start + Duration::days(90));
    assert_eq!(
        (upkeep.run)().await,
        ScheduledRunOutcome::Worked {
            summary: "deleted 2 audit log rows".to_owned()
        }
    );
    assert_eq!(
        count_rows(&db, TABLE).await,
        1,
        "the row at the cutoff stays"
    );
    assert_eq!((upkeep.run)().await, ScheduledRunOutcome::Idle);

    db.close().await.expect("close");
    database.cleanup().await;
}
