//! The audit domain's upkeep (#706, feature `tasks`) on every backend: it deletes the rows past
//! the retention the product stores, and keeps every row for 0 or a value that does not read; a
//! backlog larger than one call goes in one run, around a row another transaction holds (#820).

use std::sync::Arc;

use aster_forge_config::system::{
    ConfigSource, ConfigValueType, ConfigVisibility, SyncRuntimeConfig, SystemConfigEntry,
};
use aster_forge_tasks::{
    RetentionDays, ScheduledRunOutcome, UPKEEP_BATCH, UpkeepInterval, UpkeepSettings,
};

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

/// A backlog larger than one call of the upkeep ([`UPKEEP_BATCH`]) is deleted in one run: the
/// first call deletes rows, so the run calls again until a call deletes nothing. On
/// `PostgreSQL` and `MySQL` another transaction holds the oldest row through the run: the run
/// skips it rather than waiting, it stays for a later run, and the call it ends short is no
/// reason to stop (#824: it was).
pub(super) async fn the_audit_upkeep_catches_up_in_one_run(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let start = at(10, 0);
    let backlog = i64::from(UPKEEP_BATCH.get()) + 300;
    let mut rows = vec![(request("login"), start + Duration::days(1))];
    rows.extend(
        (0..backlog).map(|offset| (request("login"), start + Duration::microseconds(offset))),
    );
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
    // Ninety days after the newest of the backlog: every row of it is past the retention.
    store.at(start + Duration::days(90) + Duration::microseconds(backlog));
    let held = !matches!(backend, Backend::Sqlite);
    let outcome = if held {
        let oldest: i64 = db
            .query_one_raw(Statement::from_string(
                db.get_database_backend(),
                format!("SELECT id FROM {TABLE} ORDER BY created_at, id LIMIT 1"),
            ))
            .await
            .expect("read the oldest")
            .expect("a row")
            .try_get_by_index(0)
            .expect("its id");
        let holder = second_connection(&database).await;
        let outcome = transaction::with_transaction(&holder, async |txn| {
            txn.query_one_raw(Statement::from_string(
                txn.get_database_backend(),
                format!("SELECT id FROM {TABLE} WHERE id = {oldest} FOR UPDATE"),
            ))
            .await?;
            let outcome = tokio::time::timeout(std::time::Duration::from_mins(1), (upkeep.run)())
                .await
                .expect("the run does not wait for the held row");
            Ok::<_, aster_forge_db::DbError>(outcome)
        })
        .await
        .expect("the holder commits");
        holder.close().await.expect("close the holder");
        outcome
    } else {
        (upkeep.run)().await
    };
    let deleted = if held { backlog - 1 } else { backlog };
    assert_eq!(
        outcome,
        ScheduledRunOutcome::Worked {
            summary: format!("deleted {deleted} audit log rows")
        }
    );
    let left = if held { 2 } else { 1 };
    assert_eq!(
        count_rows(&db, TABLE).await,
        left,
        "the row inside the retention stays, and a held row waits for a later run"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
