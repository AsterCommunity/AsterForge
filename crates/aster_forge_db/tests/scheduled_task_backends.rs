//! Real-driver coverage for releasing an unstarted scheduled task claim: the
//! ownership predicate (owner + claim timestamp, including timestamp
//! precision) and handing the same firing to the next runtime.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use aster_forge_db::scheduled_task::{Entity, ScheduledTaskDbStore};
use aster_forge_db::{DatabaseConfig, connect};
use aster_forge_tasks::{ScheduledTaskCatalogEntry, ScheduledTaskClaimRequest};
use aster_forge_test::{
    mysql::MysqlTestContainer, postgres::PostgresTestContainer, suite::TestContainerSuite,
};
use chrono::Utc;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Schema, Statement};

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-db-scheduled-tasks"))
}

async fn pool(url: &str) -> DatabaseConnection {
    connect(&DatabaseConfig {
        url: url.into(),
        pool_size: 4,
        retry_count: 0,
    })
    .await
    .expect("test database should connect")
}

fn request(owner_id: &str, now: chrono::DateTime<Utc>) -> ScheduledTaskClaimRequest<'_> {
    ScheduledTaskClaimRequest {
        namespace: "aster_forge",
        task_name: "cleanup",
        owner_id,
        now,
        claim_ttl: std::time::Duration::from_secs(30),
    }
}

/// Creates the current `aster_forge_scheduled_tasks` shape.
async fn migrate(db: &DatabaseConnection) {
    // The current shape; the migration path itself is covered by
    // aster_forge_db_migration's container tests.
    db.execute(&Schema::new(db.get_database_backend()).create_table_from_entity(Entity))
        .await
        .expect("scheduled tasks table");
    if db.get_database_backend() == DatabaseBackend::MySql {
        // The entity maps `DateTimeUtc` to `TIMESTAMP`, which keeps whole seconds; the Forge
        // migration stores `DATETIME(6)`, which keeps the microseconds the claim predicate
        // compares.
        let columns = db
            .query_all_raw(Statement::from_string(
                DatabaseBackend::MySql,
                "SELECT column_name, is_nullable FROM information_schema.columns \
                 WHERE table_schema = DATABASE() AND table_name = 'aster_forge_scheduled_tasks' \
                 AND data_type = 'timestamp'",
            ))
            .await
            .expect("timestamp columns");
        for column in columns {
            let name: String = column.try_get_by_index(0).expect("column name");
            let nullable: String = column.try_get_by_index(1).expect("nullability");
            let null = if nullable == "YES" {
                "NULL"
            } else {
                "NOT NULL"
            };
            db.execute_unprepared(&format!(
                "ALTER TABLE aster_forge_scheduled_tasks MODIFY `{name}` DATETIME(6) {null}"
            ))
            .await
            .expect("datetime(6) column");
        }
    }
}

async fn assert_unstarted_claim_is_released_to_the_next_runtime(db: &DatabaseConnection) {
    migrate(db).await;
    let store = ScheduledTaskDbStore::new(db.clone());
    // Sub-microsecond timestamps exercise the backends' datetime precision.
    let now = Utc::now();
    store
        .ensure_task(ScheduledTaskCatalogEntry {
            namespace: "aster_forge",
            task_name: "cleanup",
            display_name: "Cleanup",
            first_run_at: now,
        })
        .await
        .expect("catalog row");
    let claim = store
        .claim_due(request("runtime-a", now))
        .await
        .expect("claim")
        .expect("due");

    let mut wrong_owner = claim.clone();
    wrong_owner.owner_id = "runtime-b".to_string();
    assert!(
        !store
            .release_claim(&wrong_owner, now)
            .await
            .expect("release")
    );
    assert!(
        store
            .claim_due(request("runtime-b", now))
            .await
            .expect("claim")
            .is_none(),
        "a stale release leaves the live claim alone"
    );

    assert!(store.release_claim(&claim, now).await.expect("release"));
    let taken = store
        .claim_due(request("runtime-b", now + chrono::Duration::seconds(1)))
        .await
        .expect("claim")
        .expect("released firing is claimable at once");
    assert_eq!(
        taken.scheduled_at, claim.scheduled_at,
        "next_run_at was kept"
    );
    assert!(
        !store.release_claim(&claim, now).await.expect("release"),
        "the old owner's late release cannot clear the new claim"
    );
}

#[tokio::test]
async fn postgres_scheduled_task_claim_release() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let database = container.create_database("forge_scheduled_tasks").await;
    let db = pool(database.url()).await;
    assert_unstarted_claim_is_released_to_the_next_runtime(&db).await;
    db.close().await.expect("pool should close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_scheduled_task_claim_release() {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let container = MysqlTestContainer::start(test_suite()).await;
    let name = format!(
        "forge_scheduled_tasks_{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    container.remember_resource(&name);
    let root = sea_orm::Database::connect(container.root_url())
        .await
        .expect("mysql root");
    root.execute_unprepared(&format!("CREATE DATABASE `{name}`"))
        .await
        .expect("create database");
    let db = pool(&container.database_url(&name)).await;
    assert_unstarted_claim_is_released_to_the_next_runtime(&db).await;
    db.close().await.expect("pool should close");
    root.execute_unprepared(&format!("DROP DATABASE IF EXISTS `{name}`"))
        .await
        .expect("drop database");
    root.close().await.expect("close root");
    container.forget_resource(&name);
}
