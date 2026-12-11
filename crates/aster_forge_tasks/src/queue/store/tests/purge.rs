//! Retention: finished tasks older than the retention go, through the executor's `Purge`.

#![expect(
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test, and each scenario reads top to bottom"
)]

use std::time::Duration;

use super::enqueue::claim_one;
use super::*;
use crate::queue::store::apply::{Applied, ProgressWrite, TaskChange};
use crate::queue::store::query::TaskListFilter;

pub(super) async fn contract(backend: Backend) {
    retention_removes_only_old_finished_tasks(backend).await;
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
            .apply(&NAMESPACE, queued.row.id, &TaskChange::RequestCancel)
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
        .apply(&OTHER_NAMESPACE, other.row.id, &TaskChange::RequestCancel)
        .await
        .expect("cancel");

    // At 1030 with a retention of 1000 s, the boundary is 30: 10, 15 and 20 are before it.
    let purged = tasks
        .at(at(1030))
        .purge_finished(&NAMESPACE, Duration::from_secs(1000), 2)
        .await
        .expect("purge");
    assert_eq!(purged, 2, "the limit");
    let left: Vec<i64> = tasks
        .store
        .list(&NAMESPACE, &TaskListFilter::default(), None, 10)
        .await
        .expect("list")
        .tasks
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
        .purge_finished(&NAMESPACE, Duration::from_secs(1000), 10)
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
