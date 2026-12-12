//! Retention: finished tasks older than the retention go, through the executor's `Purge`.

#![expect(
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test, and each scenario reads top to bottom"
)]

use std::time::Duration;

use super::enqueue::claim_one;
use super::*;
use crate::queue::store::TaskStoreError;
use crate::queue::store::apply::{Applied, ProgressWrite, TaskChange};
use crate::queue::store::query::TaskListFilter;

pub(super) async fn contract(backend: Backend) {
    a_finished_task_without_a_finish_time_is_inert(backend).await;
    retention_removes_only_old_finished_tasks(backend).await;
    a_retention_reaching_before_the_epoch_purges_nothing(backend).await;
    a_purge_commits_batch_by_batch(backend).await;
    undecodable_tasks_take_no_place_in_the_purge(backend).await;
    many_undecodable_tasks_never_stop_the_purge(backend).await;
}

/// A retention reaching back before the Unix epoch has nothing older than its cutoff: one that
/// overflows the subtraction (`Duration::MAX`) and one that does not but lands before any time
/// `PostgreSQL` or `MySQL` stores both delete nothing and leave the finished task, on every
/// backend.
async fn a_retention_reaching_before_the_epoch_purges_nothing(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let queued = tasks.enqueue(at(0), task("render")).await;
    tasks
        .at(at(10))
        .cancel(&NAMESPACE, queued.row.id)
        .await
        .expect("cancel");
    // 100,000 years: a valid `TimeDelta`, so the cutoff is a time chrono holds (year -98,000).
    let long_ago = Duration::from_hours(876_000_000);
    for retention in [Duration::MAX, long_ago] {
        let purged = tasks
            .at(at(1_000))
            .purge_finished(&NAMESPACE, EVERY_TASK, retention, 10)
            .await
            .expect("purge");
        assert_eq!(purged, 0, "{retention:?}");
    }
    assert!(
        tasks
            .store
            .find(&NAMESPACE, queued.row.id)
            .await
            .expect("find")
            .is_some()
    );
    tasks.close().await;
}

/// More finished tasks than one batch (300 over 256): the purge commits each batch on its own.
/// The pool closes once the first batch committed: the purge fails, and the first batch stays
/// deleted.
async fn a_purge_commits_batch_by_batch(backend: Backend) {
    use aster_forge_db::testing::interleave::Scenario;
    use sea_orm::PaginatorTrait as _;

    let tasks = Tasks::open(backend).await;
    let first = tasks.enqueue(at(0), task("render")).await;
    tasks
        .at(at(10))
        .cancel(&NAMESPACE, first.row.id)
        .await
        .expect("cancel");
    let finished = tasks.row(first.row.id).await;
    tasks.insert_copies(&finished, 299).await;
    let scenario = Scenario::new();
    let committed = scenario.arm("tasks_purge.batch_committed").expect("arm");
    let store = tasks.at(at(1_000)).clone();
    let purge = scenario.spawn("purge", async move {
        store
            .purge_finished(&NAMESPACE, EVERY_TASK, Duration::from_secs(1), 1_000)
            .await
    });
    let paused = committed
        .reached()
        .await
        .expect("the first batch committed");
    tasks.db.close_by_ref().await.expect("close the pool");
    paused.release();
    let failed = purge.join().await.expect("purge task");
    assert!(failed.is_err(), "the second batch fails: {failed:?}");
    let reopened = tasks.database.connect().await;
    assert_eq!(
        Entity::find().count(&reopened).await.expect("count"),
        300 - 256,
        "the first batch stayed deleted"
    );
    reopened.close().await.expect("close");
    tasks.database.cleanup().await;
}

/// Undecodable finished tasks older than the healthy ones take no place in `limit`: the purge
/// quarantines them and deletes healthy tasks up to the limit. The reconcile counts them; a row
/// repaired in place stays out of the purge until the reconcile's recheck clears it, and the
/// purge after that deletes it.
async fn undecodable_tasks_take_no_place_in_the_purge(backend: Backend) {
    use aster_forge_db::ExecuteSql as _;

    let tasks = Tasks::open(backend).await;
    let mut corrupt = Vec::new();
    let mut healthy = Vec::new();
    for second in 0..6 {
        let queued = tasks.enqueue(at(0), task("render")).await;
        tasks
            .at(at(10 + second))
            .cancel(&NAMESPACE, queued.row.id)
            .await
            .expect("cancel");
        if second < 3 {
            corrupt.push(queued.row.id);
        } else {
            healthy.push(queued.row.id);
        }
    }
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET attempt_count = -1 WHERE id <= {}",
            corrupt[2]
        ))
        .await
        .expect("corrupt");
    let purged = tasks
        .at(at(1_000))
        .purge_finished(&NAMESPACE, EVERY_TASK, Duration::from_secs(1), 2)
        .await
        .expect("purge");
    assert_eq!(purged, 2, "the limit is spent on healthy tasks only");
    let purged = tasks
        .at(at(1_000))
        .purge_finished(&NAMESPACE, EVERY_TASK, Duration::from_secs(1), 2)
        .await
        .expect("purge");
    assert_eq!(purged, 1, "the last healthy task");
    for id in &healthy {
        assert!(
            tasks
                .store
                .find(&NAMESPACE, *id)
                .await
                .expect("find")
                .is_none()
        );
    }
    let reconcile = || async {
        tasks
            .at(at(1_000))
            .reconcile(&NAMESPACE)
            .await
            .expect("reconcile");
    };
    reconcile().await;
    let quarantined = || tasks.quarantined_count(&NAMESPACE);
    assert_eq!(quarantined(), 3, "the reconcile counts them");
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET attempt_count = 0 WHERE id = {}",
            corrupt[0]
        ))
        .await
        .expect("repair");
    let purge = || async {
        tasks
            .at(at(1_000))
            .purge_finished(&NAMESPACE, EVERY_TASK, Duration::from_secs(1), 10)
            .await
            .expect("purge")
    };
    assert_eq!(
        purge().await,
        0,
        "still quarantined: a purge never rechecks"
    );
    reconcile().await;
    assert_eq!(quarantined(), 2, "the recheck cleared the repaired task");
    assert_eq!(
        purge().await,
        1,
        "the repaired task is purged after the recheck"
    );
    tasks
        .db
        .execute_sql(&format!(
            "DELETE FROM aster_forge_tasks WHERE id IN ({}, {})",
            corrupt[1], corrupt[2]
        ))
        .await
        .expect("delete");
    reconcile().await;
    assert_eq!(quarantined(), 0, "none is left");
    tasks.close().await;
}

/// Tasks that finished before now − retention go, oldest first and at most `limit`; a task that
/// finished at the boundary, an active task and another namespace's task stay.
async fn retention_removes_only_old_finished_tasks(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let mut finished = Vec::new();
    for second in [10, 20, 30] {
        let queued = tasks.enqueue(at(0), task("render")).await;
        let applied = tasks
            .at(at(second))
            .cancel(&NAMESPACE, queued.row.id)
            .await
            .expect("cancel");
        assert!(matches!(applied, Applied::Written { .. }));
        finished.push(queued.row.id);
    }
    let done = tasks.enqueue(at(0), task("render")).await;
    let claimed = claim_one(&tasks, at(1), "render").await;
    assert_eq!(claimed.row.id, done.row.id);
    tasks
        .at(at(15))
        .apply(
            &NAMESPACE,
            done.row.id,
            &TaskChange::Succeed {
                token: claimed.state.token,
                output_json: "{}",
                progress: &ProgressWrite::default(),
            },
        )
        .await
        .expect("succeed");
    let active = tasks.enqueue(at(0), task("render")).await;
    let store = tasks.at(at(0));
    let other = aster_forge_db::transaction::with_transaction(&tasks.db, async |txn| {
        store
            .enqueue_in(txn, &OTHER_NAMESPACE, task("render"))
            .await
    })
    .await
    .expect("enqueue");
    let TaskEnqueueOutcome::Inserted(other) = other else {
        panic!("{other:?}")
    };
    tasks
        .at(at(1))
        .cancel(&OTHER_NAMESPACE, other.row.id)
        .await
        .expect("cancel");

    // At 1030 with a retention of 1000 s, the boundary is 30: 10, 15 and 20 are before it.
    let purged = tasks
        .at(at(1030))
        .purge_finished(&NAMESPACE, EVERY_TASK, Duration::from_secs(1000), 2)
        .await
        .expect("purge");
    assert_eq!(purged, 2, "the limit");
    let left: Vec<i64> = tasks
        .store
        .list(&NAMESPACE, &TaskListFilter::default(), None, page(10))
        .await
        .expect("list")
        .tasks()
        .into_iter()
        .map(|task| task.row.id)
        .collect();
    assert_eq!(
        left,
        [active.row.id, finished[2], finished[1]],
        "the oldest two went"
    );
    let purged = tasks
        .at(at(1030))
        .purge_finished(&NAMESPACE, EVERY_TASK, Duration::from_secs(1000), 10)
        .await
        .expect("purge");
    assert_eq!(purged, 1, "20 goes, 30 is at the boundary");
    assert!(
        tasks
            .store
            .find(&NAMESPACE, finished[2])
            .await
            .expect("find")
            .is_some()
    );
    assert!(
        tasks
            .store
            .find(&NAMESPACE, active.row.id)
            .await
            .expect("find")
            .is_some()
    );
    assert!(
        tasks
            .store
            .find(&OTHER_NAMESPACE, other.row.id)
            .await
            .expect("find")
            .is_some()
    );
    tasks.close().await;
}

/// More undecodable finished tasks (300) than a purge passes over, all older than a healthy one:
/// the purge quarantines them without spending its pass-over budget, and deletes the healthy task.
async fn many_undecodable_tasks_never_stop_the_purge(backend: Backend) {
    use aster_forge_db::ExecuteSql as _;

    let tasks = Tasks::open(backend).await;
    let template = tasks.enqueue(at(0), task("render")).await;
    let canceled = tasks
        .at(at(10))
        .cancel(&NAMESPACE, template.row.id)
        .await
        .expect("cancel");
    let Applied::Written { task: canceled, .. } = canceled else {
        panic!("{canceled:?}")
    };
    let mut corrupt = canceled.row.clone();
    corrupt.attempt_count = -1;
    tasks.insert_copies(&corrupt, 300).await;
    let healthy = tasks.enqueue(at(0), task("render")).await;
    tasks
        .at(at(20))
        .cancel(&NAMESPACE, healthy.row.id)
        .await
        .expect("cancel");
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET attempt_count = -1 WHERE id = {}",
            template.row.id
        ))
        .await
        .expect("corrupt the first too");
    let purged = tasks
        .at(at(1_000))
        .purge_finished(&NAMESPACE, EVERY_TASK, Duration::from_secs(1), 1)
        .await
        .expect("purge");
    assert_eq!(purged, 1);
    assert!(
        tasks
            .store
            .find(&NAMESPACE, healthy.row.id)
            .await
            .expect("find")
            .is_none(),
        "the healthy task was purged"
    );
    tasks.close().await;
}

/// A finished task without a finish time (written outside the store; the import fills it) does
/// not decode, and no purge or claim ever meets it (accepted limit: it is not counted); a read of
/// it fails, a listing reports it, and the purge goes on with the rest.
async fn a_finished_task_without_a_finish_time_is_inert(backend: Backend) {
    use aster_forge_db::ExecuteSql as _;

    let tasks = Tasks::open(backend).await;
    let broken = tasks.enqueue(at(0), task("render")).await;
    let healthy = tasks.enqueue(at(0), task("render")).await;
    for id in [broken.row.id, healthy.row.id] {
        tasks
            .at(at(10))
            .cancel(&NAMESPACE, id)
            .await
            .expect("cancel");
    }
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET finished_at = NULL WHERE id = {}",
            broken.row.id
        ))
        .await
        .expect("corrupt");
    let error = tasks
        .store
        .find(&NAMESPACE, broken.row.id)
        .await
        .expect_err("corrupt");
    assert!(
        matches!(
            error,
            TaskStoreError::CorruptRow {
                column: Some("finished_at"),
                ..
            }
        ),
        "{error:?}"
    );
    let purged = tasks
        .at(at(1_000))
        .purge_finished(&NAMESPACE, EVERY_TASK, Duration::from_secs(1), 10)
        .await
        .expect("purge");
    assert_eq!(purged, 1, "the healthy task");
    tasks.store.reconcile(&NAMESPACE).await.expect("reconcile");
    assert_eq!(
        tasks.quarantined_count(&NAMESPACE),
        0,
        "never met, never counted"
    );
    let listing = tasks
        .store
        .list(&NAMESPACE, &TaskListFilter::default(), None, page(10))
        .await
        .expect("list");
    assert_eq!(
        listing
            .undecodable()
            .iter()
            .map(|task| task.id)
            .collect::<Vec<_>>(),
        [broken.row.id]
    );
    tasks.close().await;
}

/// Each namespace's count is its own: a namespace with an undecodable finished task and one
/// without, purged and reconciled in turn twice, log one WARN (the first purge quarantining it)
/// and no INFO, instead of flipping one shared count on every reconcile.
pub(super) async fn each_namespace_keeps_its_own_count(backend: Backend) {
    use aster_forge_db::ExecuteSql as _;
    use aster_forge_logging::test_support::CapturedLogs;

    let tasks = Tasks::open(backend).await;
    let broken = tasks.enqueue(at(0), task("render")).await;
    tasks
        .at(at(10))
        .cancel(&NAMESPACE, broken.row.id)
        .await
        .expect("cancel");
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET attempt_count = -1 WHERE id = {}",
            broken.row.id
        ))
        .await
        .expect("corrupt");
    let logs = CapturedLogs::new();
    for namespace in [NAMESPACE, OTHER_NAMESPACE, NAMESPACE, OTHER_NAMESPACE] {
        let store = tasks.at(at(1_000));
        logs.capture_future(async {
            store
                .purge_finished(&namespace, EVERY_TASK, Duration::from_secs(1), 10)
                .await
                .expect("purge");
            store.reconcile(&namespace).await.expect("reconcile");
        })
        .await;
    }
    let reports: Vec<(String, String)> = logs
        .events()
        .into_iter()
        .filter(|event| {
            event.message.starts_with("quarantined tasks")
                || event
                    .message
                    .starts_with("tasks of this namespace are quarantined")
                || event.message == "no task is quarantined any more"
        })
        .map(|event| {
            (
                event.message.clone(),
                event.field("namespace").unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert_eq!(reports.len(), 1, "{}", logs.text());
    assert_eq!(
        reports.first().map(|(_, namespace)| namespace.as_str()),
        Some(NAMESPACE.as_str())
    );
    assert_eq!(tasks.quarantined_count(&NAMESPACE), 1);
    assert_eq!(tasks.quarantined_count(&OTHER_NAMESPACE), 0);
    tasks.close().await;
}
