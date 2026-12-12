//! Reads, and rows written outside the store.

#![expect(
    clippy::too_many_lines,
    reason = "test code: a panic fails the test, and each scenario reads top to bottom"
)]

use aster_forge_db::ExecuteSql as _;

use super::executor::lane;
use super::*;
use crate::TaskLifecycleState;
use crate::queue::store::TaskStoreError;
use crate::queue::store::apply::TaskChange;
use crate::queue::store::query::TaskListFilter;
use crate::queue::store::row::UndecodableTask;

pub(super) async fn contract(backend: Backend) {
    listings_filter_and_page(backend).await;
    a_row_written_outside_the_store_is_left_out(backend).await;
    a_page_is_at_most_the_list_ceiling(backend).await;
}

/// A listing asked for more than `TASK_LIST_LIMIT_CEILING` tasks returns that many, and its
/// cursor goes on below the last.
async fn a_page_is_at_most_the_list_ceiling(backend: Backend) {
    use crate::queue::store::query::TASK_LIST_LIMIT_CEILING;

    let tasks = Tasks::open(backend).await;
    let first = tasks.enqueue(at(0), task("render")).await;
    let copies = tasks
        .insert_copies(
            &first.row,
            usize::try_from(TASK_LIST_LIMIT_CEILING.get()).expect("ceiling"),
        )
        .await;
    let page = tasks
        .store
        .list(&NAMESPACE, &TaskListFilter::default(), None, page(u64::MAX))
        .await
        .expect("list");
    assert_eq!(
        u64::try_from(page.tasks().len()).expect("length"),
        TASK_LIST_LIMIT_CEILING.get()
    );
    assert_eq!(
        page.total,
        TASK_LIST_LIMIT_CEILING.get() + 1,
        "the total counts every match"
    );
    assert_eq!(page.next_before, copies.first().copied());
    tasks.close().await;
}

/// A listing is newest first, filtered by kind, subject and status, and pages by id.
async fn listings_filter_and_page(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let a = tasks
        .enqueue(
            at(0),
            NewTaskRow {
                subject: Some("user:1"),
                ..task("render")
            },
        )
        .await;
    let b = tasks
        .enqueue(
            at(0),
            NewTaskRow {
                subject: Some("user:2"),
                ..task("render")
            },
        )
        .await;
    let c = tasks
        .enqueue(
            at(0),
            NewTaskRow {
                subject: Some("user:1"),
                ..task("thumbnail")
            },
        )
        .await;
    tasks
        .at(at(1))
        .apply(&NAMESPACE, b.row.id, &TaskChange::RequestCancel)
        .await
        .expect("cancel");
    let ids = |listed: Vec<StoredTask>| {
        listed
            .into_iter()
            .map(|task| task.row.id)
            .collect::<Vec<_>>()
    };
    let list = |filter: TaskListFilter<'static>, before: Option<i64>, limit: u64| {
        let store = &tasks.store;
        async move {
            store
                .list(&NAMESPACE, &filter, before, page(limit))
                .await
                .expect("list")
                .tasks()
        }
    };
    assert_eq!(
        ids(list(TaskListFilter::default(), None, 10).await),
        [c.row.id, b.row.id, a.row.id]
    );
    assert_eq!(
        ids(list(TaskListFilter::default(), None, 2).await),
        [c.row.id, b.row.id]
    );
    assert_eq!(
        ids(list(TaskListFilter::default(), Some(b.row.id), 2).await),
        [a.row.id]
    );
    assert_eq!(
        ids(list(
            TaskListFilter {
                kind: Some("render"),
                ..TaskListFilter::default()
            },
            None,
            10
        )
        .await),
        [b.row.id, a.row.id]
    );
    assert_eq!(
        ids(list(
            TaskListFilter {
                subject: Some("user:1"),
                ..TaskListFilter::default()
            },
            None,
            10
        )
        .await),
        [c.row.id, a.row.id]
    );
    assert_eq!(
        ids(list(
            TaskListFilter {
                statuses: &[TaskLifecycleState::Canceled],
                ..TaskListFilter::default()
            },
            None,
            10
        )
        .await),
        [b.row.id]
    );
    let other = tasks
        .store
        .list(&OTHER_NAMESPACE, &TaskListFilter::default(), None, page(10))
        .await
        .expect("list")
        .tasks();
    assert!(other.is_empty(), "{other:?}");
    assert_eq!(
        tasks
            .store
            .find(&NAMESPACE, a.row.id)
            .await
            .expect("find")
            .map(|task| task.row),
        Some(a.row.clone())
    );
    assert_eq!(
        tasks
            .store
            .find(&OTHER_NAMESPACE, a.row.id)
            .await
            .expect("find"),
        None
    );
    tasks.close().await;
}

/// A status or attempt count no Forge version writes fails the read of that task; a claim
/// quarantines it, so it takes no slot, a listing reports it and lists the rest, and once repaired
/// in place the next purge readmits it and the claim after takes it.
async fn a_row_written_outside_the_store_is_left_out(backend: Backend) {
    let tasks = Tasks::open(backend).await;
    let broken = tasks.enqueue(at(0), task("render")).await;
    let healthy = tasks.enqueue(at(1), task("render")).await;
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET attempt_count = -1 WHERE id = {}",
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
        matches!(error, TaskStoreError::CorruptRow { id, column: Some("attempt_count") } if id == broken.row.id),
        "{error:?}"
    );
    // One worker, a quota of one: the undecodable oldest task takes neither, every poll.
    for poll in [5, 6] {
        let claimed = tasks
            .at(at(poll))
            .claim(&lane(&["render"], 1, Some(1)))
            .await
            .expect("claim");
        let expected: &[i64] = if poll == 5 { &[healthy.row.id] } else { &[] };
        assert_eq!(
            claimed.iter().map(|task| task.row.id).collect::<Vec<_>>(),
            expected,
            "poll {poll}"
        );
    }
    let listing = tasks
        .store
        .list(&NAMESPACE, &TaskListFilter::default(), None, page(10))
        .await
        .expect("a page with a corrupt task still lists");
    assert_eq!(
        listing
            .entries
            .iter()
            .map(|entry| entry
                .as_ref()
                .map(|task| task.row.id)
                .map_err(|broken| *broken))
            .collect::<Vec<_>>(),
        [
            Ok(healthy.row.id),
            Err(UndecodableTask {
                id: broken.row.id,
                column: Some("attempt_count")
            })
        ],
        "the undecodable task keeps its place, newest first"
    );
    assert_eq!(listing.next_before, None, "the page was not full");
    let first = tasks
        .store
        .list(&NAMESPACE, &TaskListFilter::default(), None, page(1))
        .await
        .expect("list");
    assert_eq!(
        first.next_before,
        Some(healthy.row.id),
        "a full page goes on below its last row"
    );
    let second = tasks
        .store
        .list(
            &NAMESPACE,
            &TaskListFilter::default(),
            first.next_before,
            page(1),
        )
        .await
        .expect("list");
    assert!(second.tasks().is_empty(), "{second:?}");
    assert_eq!(
        second.undecodable().len(),
        1,
        "the corrupt task is on its page"
    );

    // Repaired in place, the next purge's recheck clears the quarantine, and the claim after takes
    // it: nothing else reads it first.
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET attempt_count = 0 WHERE id = {}",
            broken.row.id
        ))
        .await
        .expect("repair");
    tasks
        .at(at(70))
        .purge_finished(
            &NAMESPACE,
            EVERY_TASK,
            std::time::Duration::from_secs(1),
            10,
        )
        .await
        .expect("purge");
    let repaired = tasks
        .at(at(70))
        .claim(&lane(&["render"], 1, Some(2)))
        .await
        .expect("claim");
    assert_eq!(
        repaired.iter().map(|task| task.row.id).collect::<Vec<_>>(),
        [broken.row.id]
    );
    tasks
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_tasks SET status = 'paused' WHERE id = {}",
            healthy.row.id
        ))
        .await
        .expect("corrupt");
    let error = tasks
        .store
        .find(&NAMESPACE, healthy.row.id)
        .await
        .expect_err("corrupt");
    assert!(
        matches!(
            error,
            TaskStoreError::CorruptRow {
                column: Some("status"),
                ..
            }
        ),
        "{error:?}"
    );
    tasks.close().await;
}
