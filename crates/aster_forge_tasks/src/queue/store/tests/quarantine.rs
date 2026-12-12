//! Quarantine: a row the driver cannot read is quarantined by the claim or purge that meets it,
//! never claimed, and cleared by a purge's recheck once repaired; the executor and the fence only
//! refuse it; a walk quarantines at most its cap; the recheck rotates; the purge's reconcile
//! survives a failure after its commit.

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
    the_executor_and_the_fence_refuse_a_bad_row(backend).await;
    a_walk_quarantines_at_most_its_cap(backend).await;
    the_recheck_rotates_past_a_batch(backend).await;
    enqueue_and_ensure_name_an_unreadable_holder(backend).await;
    a_new_store_reports_quarantined_rows_once(backend).await;
    a_failed_reconcile_after_the_commit_keeps_the_purge(backend).await;
}

/// Writes into the task `id` a value the driver cannot read:
/// `SQLite` text `julianday` parses and `chrono` does not, a `PostgreSQL` year past `chrono`'s
/// range, a `MySQL` zero date (written in a session with a non-strict `sql_mode`, put back after).
pub(super) async fn corrupt_unreadable(tasks: &Tasks, id: i64) {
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
        .expect("claim")
        .into_tasks();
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
        .expect("claim")
        .into_tasks();
    assert_eq!(
        claimed.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [next.row.id]
    );
    assert!(quarantine_warnings(&logs).is_empty(), "{}", logs.text());
    let claimed = tasks
        .at(at(7))
        .claim(&lane(&["render"], 10, None))
        .await
        .expect("claim")
        .into_tasks();
    assert!(claimed.is_empty(), "{claimed:?}");
    tasks.close().await;
}

/// A quarantined row repaired in place: a claim still skips it, the next purge clears the mark
/// (and its reconcile reports none quarantined any more), and the claim after takes it, with no
/// restart. A `find` of it before the repair is `CorruptRow`, and a listing reports it.
async fn a_repaired_row_is_cleared_by_the_next_purge(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let broken = tasks.enqueue(at(0), task("render")).await;
    corrupt_unreadable(&tasks, broken.row.id).await;
    let claimed = tasks
        .at(at(5))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim")
        .into_tasks();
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
        .list(&NAMESPACE, &TaskListFilter::default(), None, page(10))
        .await
        .expect("a page with an unreadable task still lists");
    assert!(listing.tasks().is_empty(), "{listing:?}");
    assert_eq!(listing.undecodable().len(), 1);
    let purge = || async {
        tasks
            .at(at(10))
            .purge_finished(&NAMESPACE, EVERY_TASK, Duration::from_secs(1), 10)
            .await
            .expect("purge")
    };
    purge().await;
    assert_eq!(tasks.quarantined_count(&NAMESPACE), 1, "still unreadable");
    repair(&tasks, broken.row.id).await;
    let claimed = tasks
        .at(at(11))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim")
        .into_tasks();
    assert!(claimed.is_empty(), "quarantined until a purge clears it");
    let logs = CapturedLogs::new();
    logs.capture_future(purge()).await;
    assert!(!tasks.quarantined(broken.row.id).await);
    assert_eq!(tasks.quarantined_count(&NAMESPACE), 0);
    let messages: Vec<String> = logs
        .events()
        .into_iter()
        .map(|event| event.message)
        .collect();
    assert!(
        messages
            .iter()
            .any(|message| message == "no task is quarantined any more"),
        "{messages:?}"
    );
    let claimed = tasks
        .at(at(12))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(
        claimed.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [broken.row.id]
    );
    tasks.close().await;
}

/// A claimed task's row broken under its worker, by a value the lifecycle refuses and by one the
/// driver cannot read: a heartbeat (`apply`, its own transaction), a cancellation (`apply_in`) and
/// a fence (`fence_in`), both in a transaction the test commits, are `CorruptRow`, not `Database`,
/// and write nothing (no quarantine: the next claim or purge that meets the row does that).
async fn the_executor_and_the_fence_refuse_a_bad_row(backend: Backend) {
    const LEASE: crate::LeaseTtl = crate::LeaseTtl::secs::<60>();
    let tasks = Tasks::open(backend).await;
    tasks.enqueue(at(0), task("render")).await;
    let held = claim_one(&tasks, at(1), "render").await;
    let id = held.row.id;
    let corrupt_row = |found: &TaskStoreError| matches!(found, TaskStoreError::CorruptRow { id: corrupt, .. } if *corrupt == id);
    for broken_by_driver in [false, true] {
        if broken_by_driver {
            corrupt_unreadable(&tasks, id).await;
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
            corrupt_row(&error),
            "apply, driver {broken_by_driver}: {error:?}"
        );
        let store = tasks.at(at(2));
        let (applied, fenced) = with_transaction(&tasks.db, async |txn| {
            let applied = store
                .apply_in(txn, &NAMESPACE, id, &TaskChange::RequestCancel)
                .await;
            let fenced = store.fence_in(txn, &NAMESPACE, id, held.state.token).await;
            Ok::<_, TaskStoreError>((applied, fenced))
        })
        .await
        .expect("commit");
        assert!(
            applied.as_ref().is_err_and(corrupt_row),
            "apply_in, driver {broken_by_driver}: {applied:?}"
        );
        assert!(
            fenced.as_ref().is_err_and(corrupt_row),
            "fence_in, driver {broken_by_driver}: {fenced:?}"
        );
        assert!(!tasks.quarantined(id).await, "driver {broken_by_driver}");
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

/// More bad rows than one walk quarantines (1,100 ahead of a healthy task): the first claim
/// quarantines exactly `MAX_QUARANTINED` and stops, the second the rest and takes the healthy task.
async fn a_walk_quarantines_at_most_its_cap(backend: Backend) {
    use crate::queue::store::walk::MAX_QUARANTINED;

    let tasks = Tasks::open(backend).await;
    let first = tasks.enqueue(at(0), task("render")).await;
    let copies = tasks.insert_copies(&first.row, 1_099).await;
    let last = *copies.last().expect("copies");
    corrupt_where(&tasks, &format!("id <= {last}")).await;
    let healthy = tasks.enqueue(at(1), task("render")).await;
    let logs = CapturedLogs::new();
    let claimed = logs
        .capture_future(tasks.at(at(5)).claim(&lane(&["render"], 1, None)))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(claimed, Vec::new(), "the cap ends the claim");
    let claimed = logs
        .capture_future(tasks.at(at(6)).claim(&lane(&["render"], 1, None)))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(
        claimed.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [healthy.row.id]
    );
    assert_eq!(
        quarantine_warnings(&logs),
        [
            MAX_QUARANTINED.to_string(),
            (1_100 - MAX_QUARANTINED).to_string()
        ]
    );
    tasks.close().await;
}

/// More quarantined rows than one recheck reads (300): a row repaired past the first batch is
/// cleared by the second purge, not the first; the count reports every quarantined row.
async fn the_recheck_rotates_past_a_batch(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let first = tasks.enqueue(at(0), task("render")).await;
    let copies = tasks.insert_copies(&first.row, 299).await;
    let last = *copies.last().expect("copies");
    corrupt_where(&tasks, &format!("id <= {last}")).await;
    let claimed = tasks
        .at(at(5))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim")
        .into_tasks();
    assert_eq!(claimed, Vec::new());
    repair(&tasks, last).await;
    let purge = || async {
        tasks
            .at(at(10))
            .purge_finished(&NAMESPACE, EVERY_TASK, Duration::from_secs(1), 10)
            .await
            .expect("purge")
    };
    purge().await;
    assert!(tasks.quarantined(last).await, "past the first batch");
    assert_eq!(tasks.quarantined_count(&NAMESPACE), 300);
    purge().await;
    assert!(
        !tasks.quarantined(last).await,
        "the second batch reaches it"
    );
    assert_eq!(tasks.quarantined_count(&NAMESPACE), 299);
    tasks.close().await;
}

/// The pool closes after the purge committed and before its reconcile: the reconcile's failure is
/// a WARN, the purge still returns what it deleted, and the rows are gone.
async fn a_failed_reconcile_after_the_commit_keeps_the_purge(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let finished = tasks.enqueue(at(0), task("render")).await;
    tasks
        .at(at(1))
        .cancel(&NAMESPACE, finished.row.id)
        .await
        .expect("cancel");
    let scenario = Scenario::new();
    let committed = scenario.arm("tasks_purge.committed").expect("arm");
    let store = tasks.at(at(100)).clone();
    let logs = CapturedLogs::new();
    let capture = logs.clone();
    let purge = scenario.spawn("purge", async move {
        capture
            .capture_future(store.purge_finished(
                &NAMESPACE,
                EVERY_TASK,
                Duration::from_secs(1),
                10,
            ))
            .await
    });
    let paused = committed.reached().await.expect("the purge committed");
    tasks.db.close_by_ref().await.expect("close the pool");
    paused.release();
    let purged = purge.join().await.expect("purge task").expect("the purge");
    assert_eq!(purged, 1);
    assert!(
        logs.events().iter().any(|event| event.message
            == "rechecking and counting the quarantined tasks failed after a purge"),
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

/// A dedupe key or a target held by a task the driver cannot read: a second enqueue with the key
/// and an ensure for the target are `CorruptRow` naming that task, not `Database`.
async fn enqueue_and_ensure_name_an_unreadable_holder(backend: Backend) {
    use crate::queue::store::enqueue::NewTaskRow;

    let tasks = Tasks::open(backend).await;
    let held = || NewTaskRow {
        dedupe_key: Some("render:1"),
        target: Some("file:1"),
        ..task("render")
    };
    let holder = tasks.enqueue(at(0), held()).await;
    corrupt_unreadable(&tasks, holder.row.id).await;
    let unreadable = |error: &TaskStoreError| matches!(error, TaskStoreError::CorruptRow { id, column: None } if *id == holder.row.id);
    let store = tasks.at(at(1));
    let enqueued = with_transaction(&tasks.db, async |txn| {
        store.enqueue_in(txn, &NAMESPACE, held()).await
    })
    .await;
    assert!(
        enqueued.as_ref().is_err_and(unreadable),
        "enqueue: {enqueued:?}"
    );
    let ensured = store.ensure(&NAMESPACE, held()).await;
    assert!(
        ensured.as_ref().is_err_and(unreadable),
        "ensure: {ensured:?}"
    );
    tasks.close().await;
}

/// A store started over a database that already holds quarantined tasks (quarantined before this
/// process): its first purge logs one WARN for them, its second none.
async fn a_new_store_reports_quarantined_rows_once(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let broken = tasks.enqueue(at(0), task("render")).await;
    corrupt_unreadable(&tasks, broken.row.id).await;
    tasks
        .at(at(5))
        .claim(&lane(&["render"], 1, None))
        .await
        .expect("claim")
        .into_tasks();
    assert!(tasks.quarantined(broken.row.id).await);
    let (restarted, clock) = super::connect(&tasks.db).await;
    clock.set(at(10));
    let logs = CapturedLogs::new();
    for _ in 0..2 {
        logs.capture_future(restarted.purge_finished(
            &NAMESPACE,
            EVERY_TASK,
            Duration::from_secs(1),
            10,
        ))
        .await
        .expect("purge");
    }
    let warnings: Vec<String> = logs
        .events()
        .into_iter()
        .filter(|event| {
            event
                .message
                .starts_with("tasks of this namespace are quarantined")
        })
        .map(|event| event.field("tasks").unwrap_or_default().to_owned())
        .collect();
    assert_eq!(warnings, ["1"], "{}", logs.text());
    tasks.close().await;
}
