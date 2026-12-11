//! Quarantine: a row the candidate condition lets through but the driver cannot read is set
//! aside once, never claimed, and cleared by the next purge once repaired; the executor and the
//! fence quarantine it too; the purge's reconcile survives a failure after its commit.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: `DatabaseBackend` is `#[non_exhaustive]`, and MySQL takes the last arm"
)]

use std::time::Duration;

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::is_row_decode_failure;
use aster_forge_db::testing::interleave::Scenario;
use aster_forge_db::transaction::with_transaction;
use aster_forge_logging::test_support::CapturedLogs;
use sea_orm::{DatabaseBackend, PaginatorTrait as _};

use super::enqueue::claim_one;
use super::executor::lane;
use super::*;
use crate::queue::store::TaskStoreError;
use crate::queue::store::apply::TaskChange;
use crate::queue::store::query::TaskListFilter;

pub(super) async fn contract(backend: Backend) {
    bad_rows_at_the_head_are_quarantined_once(backend).await;
    a_repaired_row_is_cleared_by_the_next_purge(backend).await;
    the_executor_and_the_fence_quarantine_a_bad_row(backend).await;
    a_failed_reconcile_after_the_commit_keeps_the_purge(backend).await;
}

/// Writes into the task `id` a value the candidate condition accepts and the driver cannot read:
/// `SQLite` text `julianday` parses and `chrono` does not, a `PostgreSQL` year past `chrono`'s
/// range, a `MySQL` zero date (written in a session with a non-strict `sql_mode`, put back after).
pub(super) async fn corrupt_past_the_condition(tasks: &Tasks, id: i64) {
    corrupt_where(tasks, &format!("id = {id}")).await;
}

async fn corrupt_where(tasks: &Tasks, rows: &str) {
    let backend = tasks.db.get_database_backend();
    with_transaction(&tasks.db, async |txn| {
        let value = match backend {
            DatabaseBackend::Sqlite => "'2024-01-01'",
            DatabaseBackend::Postgres => "'262144-01-01 00:00:00+00'",
            _ => {
                txn.execute_sql("SET SESSION sql_mode = ''").await?;
                "'0000-00-00 00:00:00'"
            }
        };
        txn.execute_sql(&format!(
            "UPDATE aster_forge_tasks SET created_at = {value} WHERE {rows}"
        ))
        .await?;
        if backend == DatabaseBackend::MySql {
            txn.execute_sql("SET SESSION sql_mode = DEFAULT").await?;
        }
        Ok::<_, aster_forge_db::DbError>(())
    })
    .await
    .expect("a value the driver cannot read");
}

/// Puts a readable time back into the rows `corrupt_where` broke.
async fn repair(tasks: &Tasks, id: i64) {
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET created_at = updated_at WHERE id = {id}"
        ))
        .await
        .expect("repair");
}

/// The quarantine WARNs `logs` holds.
fn quarantine_warnings(logs: &CapturedLogs) -> Vec<String> {
    logs.events()
        .into_iter()
        .filter(|event| event.message.starts_with("quarantined tasks"))
        .map(|event| event.field("tasks").unwrap_or_default().to_owned())
        .collect()
}

/// 300 rows the driver cannot read, due before a healthy one: the driver refuses them as a row
/// decode (not a failed statement), the first claim quarantines all of them and still takes the
/// healthy task, logging one WARN for the 300; the next claim meets none of them (no WARN) and
/// takes the next healthy task; a claim with workers to spare never takes a quarantined task.
async fn bad_rows_at_the_head_are_quarantined_once(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let mut bad = Vec::new();
    for _ in 0..300 {
        bad.push(tasks.enqueue(at(0), task("render")).await.row.id);
    }
    let last = *bad.last().expect("rows");
    corrupt_where(&tasks, &format!("id <= {last}")).await;
    let error = Entity::find_by_id(last)
        .one(&tasks.db)
        .await
        .expect_err("the driver cannot read the row");
    assert!(is_row_decode_failure(&error), "{error:?}");
    let healthy = tasks.enqueue(at(1), task("render")).await;
    let logs = CapturedLogs::new();
    let claimed = logs
        .capture_future(tasks.at(at(5)).claim(&lane(&["render"], 1, None)))
        .await
        .expect("claim");
    assert_eq!(
        claimed.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [healthy.row.id]
    );
    assert_eq!(quarantine_warnings(&logs), ["300"]);
    for id in &bad {
        assert!(tasks.quarantined(*id).await, "{id}");
    }
    let next = tasks.enqueue(at(2), task("render")).await;
    let logs = CapturedLogs::new();
    let claimed = logs
        .capture_future(tasks.at(at(6)).claim(&lane(&["render"], 10, None)))
        .await
        .expect("claim");
    assert_eq!(
        claimed.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [next.row.id]
    );
    assert!(quarantine_warnings(&logs).is_empty(), "{}", logs.text());
    let claimed = tasks
        .at(at(7))
        .claim(&lane(&["render"], 10, None))
        .await
        .expect("claim");
    assert!(claimed.is_empty(), "{claimed:?}");
    tasks.close().await;
}

/// A quarantined row repaired in place: a claim still skips it, the next purge clears the mark
/// (and its reconcile reports none set aside any more), and the claim after takes it, with no
/// restart. A `find` of it before the repair is `CorruptRow`, and a listing reports it.
async fn a_repaired_row_is_cleared_by_the_next_purge(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let broken = tasks.enqueue(at(0), task("render")).await;
    corrupt_past_the_condition(&tasks, broken.row.id).await;
    let claimed = tasks
        .at(at(5))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim");
    assert!(claimed.is_empty(), "{claimed:?}");
    assert!(tasks.quarantined(broken.row.id).await);
    let error = tasks
        .store
        .find(&NAMESPACE, broken.row.id)
        .await
        .expect_err("unreadable");
    assert!(
        matches!(error, TaskStoreError::CorruptRow { id, column: None } if id == broken.row.id),
        "{error:?}"
    );
    let listing = tasks
        .store
        .list(&NAMESPACE, &TaskListFilter::default(), None, 10)
        .await
        .expect("a page with an unreadable task still lists");
    assert!(listing.tasks.is_empty(), "{listing:?}");
    assert_eq!(listing.undecodable.len(), 1);
    let purge = || async {
        tasks
            .at(at(10))
            .purge_finished(&NAMESPACE, Duration::from_secs(1), 10)
            .await
            .expect("purge")
    };
    purge().await;
    assert_eq!(
        tasks.set_aside(&NAMESPACE).quarantined,
        1,
        "still unreadable"
    );
    repair(&tasks, broken.row.id).await;
    let claimed = tasks
        .at(at(11))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim");
    assert!(claimed.is_empty(), "quarantined until a purge clears it");
    let logs = CapturedLogs::new();
    logs.capture_future(purge()).await;
    assert!(!tasks.quarantined(broken.row.id).await);
    assert_eq!(tasks.set_aside(&NAMESPACE).total(), 0);
    let messages: Vec<String> = logs
        .events()
        .into_iter()
        .map(|event| event.message)
        .collect();
    assert!(
        messages
            .iter()
            .any(|message| message == "no task is set aside any more"),
        "{messages:?}"
    );
    let claimed = tasks
        .at(at(12))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim");
    assert_eq!(
        claimed.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [broken.row.id]
    );
    tasks.close().await;
}

/// A claimed task's row broken under its worker, by a value the lifecycle refuses and by one the
/// driver cannot read: a heartbeat (`apply`, its own transaction), a cancellation (`apply_in`)
/// and a fence (`fence_in`), both in a transaction the test commits, are `CorruptRow`, not
/// `Database`, and leave the row quarantined.
async fn the_executor_and_the_fence_quarantine_a_bad_row(backend: Backend) {
    const LEASE: crate::LeaseTtl = crate::LeaseTtl::secs::<60>();
    let tasks = Tasks::open(backend).await;
    tasks.enqueue(at(0), task("render")).await;
    let held = claim_one(&tasks, at(1), "render").await;
    let id = held.row.id;
    let unquarantine = || async {
        tasks
            .db
            .execute_sql(&format!(
                "UPDATE aster_forge_tasks SET quarantined_at = NULL WHERE id = {id}"
            ))
            .await
            .expect("unquarantine");
    };
    for broken_by_driver in [false, true] {
        if broken_by_driver {
            corrupt_past_the_condition(&tasks, id).await;
        } else {
            tasks
                .db
                .execute_sql(&format!(
                    "UPDATE aster_forge_tasks SET attempt_count = -1 WHERE id = {id}"
                ))
                .await
                .expect("corrupt");
        }
        let error = tasks
            .at(at(2))
            .apply(
                &NAMESPACE,
                id,
                &TaskChange::Heartbeat {
                    token: held.state.token,
                    lease_ttl: LEASE,
                },
            )
            .await
            .expect_err("a corrupt row");
        assert!(
            matches!(error, TaskStoreError::CorruptRow { id: found, .. } if found == id),
            "driver: {broken_by_driver}: {error:?}"
        );
        assert!(
            tasks.quarantined(id).await,
            "apply, driver: {broken_by_driver}"
        );
        unquarantine().await;
        let store = tasks.at(at(2));
        let applied = with_transaction(&tasks.db, async |txn| {
            Ok::<_, TaskStoreError>(
                store
                    .apply_in(txn, &NAMESPACE, id, &TaskChange::RequestCancel)
                    .await,
            )
        })
        .await
        .expect("commit");
        assert!(
            matches!(applied, Err(TaskStoreError::CorruptRow { id: found, .. }) if found == id),
            "driver: {broken_by_driver}: {applied:?}"
        );
        assert!(
            tasks.quarantined(id).await,
            "apply_in, driver: {broken_by_driver}"
        );
        unquarantine().await;
        let fenced = with_transaction(&tasks.db, async |txn| {
            Ok::<_, TaskStoreError>(store.fence_in(txn, &NAMESPACE, id, held.state.token).await)
        })
        .await
        .expect("commit");
        assert!(
            matches!(fenced, Err(TaskStoreError::CorruptRow { id: found, .. }) if found == id),
            "driver: {broken_by_driver}: {fenced:?}"
        );
        assert!(
            tasks.quarantined(id).await,
            "fence, driver: {broken_by_driver}"
        );
        unquarantine().await;
        repair(&tasks, id).await;
        tasks
            .db
            .execute_sql(&format!(
                "UPDATE aster_forge_tasks SET attempt_count = 1 WHERE id = {id}"
            ))
            .await
            .expect("repair");
    }
    tasks.close().await;
}

/// The pool closes after the purge committed and before its reconcile: the reconcile's failure is
/// a WARN, the purge still returns what it deleted, and the rows are gone.
async fn a_failed_reconcile_after_the_commit_keeps_the_purge(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let finished = tasks.enqueue(at(0), task("render")).await;
    tasks
        .at(at(1))
        .apply(&NAMESPACE, finished.row.id, &TaskChange::RequestCancel)
        .await
        .expect("cancel");
    let scenario = Scenario::new();
    let committed = scenario.arm("tasks_purge.committed").expect("arm");
    let store = tasks.at(at(100)).clone();
    let logs = CapturedLogs::new();
    let capture = logs.clone();
    let purge = scenario.spawn("purge", async move {
        capture
            .capture_future(store.purge_finished(&NAMESPACE, Duration::from_secs(1), 10))
            .await
    });
    let paused = committed.reached().await.expect("the purge committed");
    tasks.db.close_by_ref().await.expect("close the pool");
    paused.release();
    let purged = purge.join().await.expect("purge task").expect("the purge");
    assert_eq!(purged, 1);
    assert!(
        logs.events().iter().any(|event| event.message
            == "rechecking and counting the tasks set aside failed after a purge"),
        "{}",
        logs.text()
    );
    let reopened = tasks.database.connect().await;
    assert_eq!(
        Entity::find().count(&reopened).await.expect("count"),
        0,
        "the purge committed"
    );
    reopened.close().await.expect("close");
    tasks.database.cleanup().await;
}
