//! Registering tasks: the first entry and display-name validation and refresh.

use super::*;

#[tokio::test]
async fn the_migrated_table_takes_the_first_entry() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();

    store
        .at(now)
        .ensure_scheduled_task(entry())
        .await
        .expect("scheduled task should insert into the migrated table");

    assert_eq!(
        stored_task(&store).await.task_id,
        "com.astercosm.yggdrasil:audit-cleanup"
    );
}

/// The key is valid by construction; the display name is the one catalog value the store checks.
#[tokio::test]
async fn ensure_task_rejects_invalid_display_names() {
    let store = sqlite_store().await;

    let empty = store
        .ensure_scheduled_task(ScheduledTaskCatalogEntry {
            display_name: " ",
            ..entry()
        })
        .await
        .expect_err("an empty display name is rejected");
    assert!(matches!(
        empty,
        ScheduledTaskStoreError::InvalidEntry {
            field: ScheduledTaskField::DisplayName,
            problem: ScheduledTaskFieldProblem::Empty,
        }
    ));
    assert_eq!(
        empty.to_string(),
        "scheduled task display name must not be empty"
    );

    let too_long = store
        .ensure_scheduled_task(ScheduledTaskCatalogEntry {
            display_name: "x".repeat(192).as_str(),
            ..entry()
        })
        .await
        .expect_err("a 192-byte display name is rejected");
    assert!(matches!(
        too_long,
        ScheduledTaskStoreError::InvalidEntry {
            field: ScheduledTaskField::DisplayName,
            problem: ScheduledTaskFieldProblem::TooLong { max_bytes: 191 },
        }
    ));
    store
        .ensure_scheduled_task(ScheduledTaskCatalogEntry {
            display_name: "x".repeat(191).as_str(),
            ..entry()
        })
        .await
        .expect("a 191-byte display name fits");
}

#[tokio::test]
async fn ensure_task_inserts_and_refreshes_display_name_without_resetting_schedule() {
    let store = sqlite_store().await;
    let first_run_at = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();

    store
        .at(first_run_at)
        .ensure_scheduled_task(entry())
        .await
        .expect("scheduled task should insert");
    let inserted = stored_task(&store).await;
    assert_eq!(inserted.task_id, "com.astercosm.yggdrasil:audit-cleanup");
    assert_eq!(inserted.next_run_at, first_run_at);

    assert_eq!(inserted.created_at, first_run_at);
    assert_eq!(inserted.updated_at, first_run_at);

    let refreshed_at = first_run_at + ChronoDuration::hours(1);
    store
        .at(refreshed_at)
        .ensure_scheduled_task(ScheduledTaskCatalogEntry {
            display_name: "Audit cleanup v2",
            ..entry()
        })
        .await
        .expect("scheduled task should refresh");
    let refreshed = stored_task(&store).await;
    assert_eq!(refreshed.display_name, "Audit cleanup v2");
    assert_eq!(refreshed.next_run_at, first_run_at);
    assert_eq!(refreshed.created_at, first_run_at);
    assert_eq!(refreshed.updated_at, refreshed_at);
}
