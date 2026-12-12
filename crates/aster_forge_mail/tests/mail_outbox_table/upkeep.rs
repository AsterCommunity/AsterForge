//! The mail outbox's upkeep (#706) on every backend: it deletes the finished rows past the
//! retention the product stores, and keeps every row for 0 or a value that does not read.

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
    const RETENTION: RetentionDays = ("mail_outbox_retention_days", RetentionDays::new::<90>);
}

fn retention(days: &str) -> SystemConfigEntry {
    SystemConfigEntry {
        id: 1,
        key: "mail_outbox_retention_days".to_owned(),
        value: days.to_owned(),
        value_type: ConfigValueType::Number,
        requires_restart: false,
        is_sensitive: false,
        source: ConfigSource::System,
        visibility: ConfigVisibility::Private,
        category: "mail".to_owned(),
        description: "test config".to_owned(),
        namespace: String::new(),
        updated_at: chrono::DateTime::UNIX_EPOCH,
        updated_by: None,
    }
}

/// Two sent rows and a pending one: past the default retention (90 days) the upkeep deletes the
/// sent rows and keeps the pending one; a retention of 0, or one that does not read, deletes
/// nothing.
pub(super) async fn the_outbox_upkeep_deletes_finished_rows_past_the_retention(backend: Backend) {
    let (database, db) = backend.open().await;
    let start = instant();
    let (store, clock) = dispatcher(&db, start).await;
    for _ in 0..2 {
        let id = enqueue(
            at_time(&store, &clock, start),
            &db,
            request("old@example.com"),
        )
        .await
        .expect("row")
        .created()
        .id;
        db.execute_raw(Statement::from_string(
            db.get_database_backend(),
            format!("UPDATE {TABLE} SET status = 'sent' WHERE id = {id}"),
        ))
        .await
        .expect("sent");
    }
    let _pending = enqueue(
        at_time(&store, &clock, start),
        &db,
        request("new@example.com"),
    )
    .await
    .expect("pending row")
    .created();

    let config: Arc<SyncRuntimeConfig<Product>> =
        SyncRuntimeConfig::load_at_startup(Vec::new()).into_config();
    let upkeep = store.upkeep(
        &UpkeepSettings::new(Arc::clone(&config), &INTERVAL),
        &RETENTION,
    );
    assert_eq!(upkeep.name.as_str(), "com.astercosm.forge.mail.upkeep");
    let later = start + Duration::days(400);
    for kept in ["0", "-1"] {
        config.apply(retention(kept));
        clock.set(later);
        assert_eq!((upkeep.run)().await, ScheduledRunOutcome::Idle, "{kept}");
    }
    config.apply(retention("90"));
    clock.set(later);
    assert_eq!(
        (upkeep.run)().await,
        ScheduledRunOutcome::Worked {
            summary: "deleted 2 finished mail outbox rows".to_owned()
        }
    );
    assert_eq!(
        store.count_active().await.expect("count"),
        1,
        "the pending row stays"
    );

    db.close().await.expect("close");
    database.cleanup().await;
}
